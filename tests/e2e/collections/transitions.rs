//! Collection transition, retention and archive integration tests.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use redis::AsyncCommands;
use serde_json::{json, Value};
use sqlx::PgPool;
use yonder::{
    activitypub::{self, actors},
    collections::{
        federation,
        jobs::{FollowersSweepJob, ReconcileJob},
        model::CollectionRef,
        store::{self, CollectionUpdate, RemoteCollectionUpsert},
    },
    config::Config,
    http::AppState,
    jobs::{queue, JobContext, JobEnvelope, JobHandler},
    posts::{self, cleanup::CleanupRemoteActivitiesJob, StatusRow},
    users::transfer,
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    state: Arc<AppState>,
}

async fn test_env() -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let mut config = Config::default();
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    config.collections.enabled = true;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!(
            "yonder-collections-transitions-{}",
            uuid::Uuid::new_v4()
        ))
        .display()
        .to_string();

    let dispatcher = yonder::jobs::Dispatcher::new(&redis_handle, &config.jobs);
    let mut state = AppState::new(config, pool, redis_handle);
    let ap = activitypub::build(
        state.config().as_ref(),
        &state.db,
        &state.redis,
        &dispatcher,
        &state.bus,
    )
    .await
    .unwrap();
    state.ap = Some(ap);
    Some(Env {
        state: Arc::new(state),
    })
}

fn job_ctx(state: &AppState) -> JobContext {
    JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config(),
        media: state.media.clone(),
    }
}

async fn insert_local_account(db: &PgPool, username: &str) -> i64 {
    let actor_id = format!("{BASE}/ap/users/{username}");
    let id = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES (NULL, $1, $2, $2, '') RETURNING id",
    )
    .bind(username)
    .bind(&actor_id)
    .fetch_one(db)
    .await
    .unwrap();
    actors::provision_local_actor(db, BASE, id, username)
        .await
        .unwrap();
    id
}

async fn insert_remote_actor(db: &PgPool, domain: &str, username: &str) -> (i64, String, String) {
    let actor_id = format!("https://{domain}/users/{username}");
    let inbox = format!("{}/inbox", actor_id.trim_end_matches('/'));
    let shared_inbox = format!("https://{domain}/inbox");
    let actor_data = json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": shared_inbox},
    });
    let id = sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, shared_inbox, actor_type, actor_data) \
         VALUES ($1,$2,$3,$3,$4,$5,'Person',$6) RETURNING id",
    )
    .bind(domain)
    .bind(username)
    .bind(&actor_id)
    .bind(&inbox)
    .bind(&shared_inbox)
    .bind(&actor_data)
    .fetch_one(db)
    .await
    .unwrap();
    (id, actor_id, inbox)
}

async fn insert_status(db: &PgPool, account_id: i64, visibility: &str, local: bool) -> StatusRow {
    let uri = format!("https://objects.example/statuses/{}", uuid::Uuid::new_v4());
    let id = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility, local, uri, url) \
         VALUES ($1, 'hello', $2, $3, $4, $4) RETURNING id",
    )
    .bind(account_id)
    .bind(visibility)
    .bind(local)
    .bind(&uri)
    .fetch_one(db)
    .await
    .unwrap();
    posts::load_any(db, id).await.unwrap().unwrap()
}

async fn insert_follow(db: &PgPool, follower: i64, target: i64) {
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, inbox, shared_inbox) \
         SELECT $1, $2, COALESCE(a.inbox, ''), COALESCE(a.shared_inbox, '') \
         FROM accounts a WHERE a.id = $1",
    )
    .bind(follower)
    .bind(target)
    .execute(db)
    .await
    .unwrap();
}

async fn delivery_rows(db: &PgPool, kind: &str) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, Value)>(
        "SELECT d.inbox_url, a.object FROM deliveries d \
         JOIN activities a ON a.id = d.activity_id \
         WHERE a.type = $1 ORDER BY d.inbox_url",
    )
    .bind(kind)
    .fetch_all(db)
    .await
    .unwrap()
}

fn inboxes(rows: &[(String, Value)]) -> Vec<String> {
    rows.iter().map(|(inbox, _)| inbox.clone()).collect()
}

async fn run_reconcile(env: &Env, payload: Value) {
    ReconcileJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &payload)
        .await
        .unwrap();
}

async fn drain_queue(env: &Env, name: &str) -> Vec<JobEnvelope> {
    let key = env.state.redis.key(&format!("queue:{name}"));
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    let mut out = Vec::new();
    for entry in reply.ids {
        if let Some(value) = entry.map.get("job") {
            let body: String = redis::from_redis_value(value).unwrap();
            out.push(queue::decode(&body).unwrap());
        }
        let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
    }
    out
}

async fn create_count(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(DISTINCT a.id) FROM activities a WHERE a.type = 'Create'")
        .fetch_one(db)
        .await
        .unwrap()
}

/// Owner + public collection + remote followers on two shared inboxes.
async fn recipient_fixture(env: &Env) -> (i64, yonder::collections::model::CollectionRow) {
    let owner = insert_local_account(&env.state.db, "owner").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "shared",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let (first, _, _) = insert_remote_actor(&env.state.db, "one.example", "first").await;
    let (third, _, _) = insert_remote_actor(&env.state.db, "two.example", "third").await;
    insert_follow(&env.state.db, first, owner).await;
    insert_follow(&env.state.db, third, owner).await;
    (owner, collection)
}

async fn item_count(db: &PgPool, collection_id: i64, status_id: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM collection_items WHERE collection_id = $1 AND status_id = $2",
    )
    .bind(collection_id)
    .bind(status_id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn narrowed_to_private_removes_exactly_the_ledger_and_is_idempotent() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (owner, collection) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();
    let mut ledger = store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
        .await
        .unwrap();
    ledger.sort();
    assert_eq!(
        ledger,
        vec![
            "https://one.example/inbox".to_string(),
            "https://two.example/inbox".to_string()
        ]
    );

    store::update(
        &env.state.db,
        owner,
        collection.id,
        &CollectionUpdate {
            visibility: Some("private".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let payload = json!({"kind": "collection_narrowed", "collection_id": collection.id});
    run_reconcile(&env, payload.clone()).await;

    let rows = delivery_rows(&env.state.db, "Remove").await;
    assert_eq!(
        inboxes(&rows),
        vec![
            "https://one.example/inbox".to_string(),
            "https://two.example/inbox".to_string()
        ]
    );
    assert_eq!(rows[0].1["object"], status.uri.clone().unwrap());
    assert!(store::ledger_inboxes(&env.state.db, collection.id, None)
        .await
        .unwrap()
        .is_empty());

    // A redelivered job finds an empty ledger and sends nothing more.
    let removes = delivery_rows(&env.state.db, "Remove").await.len();
    run_reconcile(&env, payload).await;
    assert_eq!(delivery_rows(&env.state.db, "Remove").await.len(), removes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn narrowed_public_to_followers_only_drops_only_non_audience_inboxes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (owner, collection) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();
    // `two.example` stops following the owner: its inbox is in the
    // ledger but no longer in the follower audience.
    sqlx::query(
        "DELETE FROM follows WHERE account_id IN (SELECT id FROM accounts WHERE domain = 'two.example')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    store::update(
        &env.state.db,
        owner,
        collection.id,
        &CollectionUpdate {
            visibility: Some("followers_only".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let payload = json!({"kind": "collection_narrowed", "collection_id": collection.id});
    run_reconcile(&env, payload.clone()).await;

    let rows = delivery_rows(&env.state.db, "Remove").await;
    assert_eq!(
        inboxes(&rows),
        vec!["https://two.example/inbox".to_string()]
    );
    assert_eq!(
        store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
            .await
            .unwrap(),
        vec!["https://one.example/inbox".to_string()]
    );

    // The surviving audience learns the narrower document at once;
    // otherwise its cache keeps the pre-narrowing visibility and items.
    let updates = delivery_rows(&env.state.db, "Update").await;
    assert_eq!(
        inboxes(&updates),
        vec!["https://one.example/inbox".to_string()]
    );
    assert_eq!(
        updates[0].1["object"]["collectionVisibility"],
        json!("followers_only")
    );

    let removes = delivery_rows(&env.state.db, "Remove").await.len();
    let update_count = delivery_rows(&env.state.db, "Update").await.len();
    run_reconcile(&env, payload).await;
    assert_eq!(delivery_rows(&env.state.db, "Remove").await.len(), removes);
    assert_eq!(
        delivery_rows(&env.state.db, "Update").await.len(),
        update_count,
        "a redelivered reconcile must not republish the same revision"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widened_emits_one_create_and_never_adds_existing_items() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (owner, _) = recipient_fixture(&env).await;
    let collection = store::create(
        &env.state.db,
        owner,
        "late",
        None,
        "private",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    store::update(
        &env.state.db,
        owner,
        collection.id,
        &CollectionUpdate {
            visibility: Some("public".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let payload = json!({"kind": "collection_widened", "collection_id": collection.id});
    run_reconcile(&env, payload.clone()).await;
    assert_eq!(create_count(&env.state.db).await, 1);
    assert_eq!(delivery_rows(&env.state.db, "Add").await.len(), 0);
    let published: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT published_at FROM collections WHERE id = $1")
            .bind(collection.id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(published.is_some());

    // A redelivery never re-Creates and still sends no Add — at most
    // a refresh Update of the document.
    run_reconcile(&env, payload).await;
    assert_eq!(create_count(&env.state.db).await, 1);
    assert_eq!(delivery_rows(&env.state.db, "Add").await.len(), 0);

    // Widening replicates existing items through the document rather
    // than an Add, but it must still ledger those items for the document
    // recipients. Otherwise a later owner removal has no delivery set.
    let ledger = store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
        .await
        .unwrap();
    assert!(!ledger.is_empty(), "widening did not ledger existing items");
    federation::publish_remove(env.state.ap.as_ref().unwrap(), &collection, &status)
        .await
        .unwrap();
    assert!(!delivery_rows(&env.state.db, "Remove").await.is_empty());
    assert!(
        store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_hidden_removes_tombstoned_and_overwide_items() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (owner, collection) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let tombstoned = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, tombstoned.id, owner)
        .await
        .unwrap();
    federation::publish_add(ap, &collection, &tombstoned)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET tombstone = true WHERE id = $1")
        .bind(tombstoned.id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let payload = json!({"kind": "status_hidden", "status_id": tombstoned.id});
    run_reconcile(&env, payload.clone()).await;
    assert_eq!(
        item_count(&env.state.db, collection.id, tombstoned.id).await,
        0
    );
    assert_eq!(delivery_rows(&env.state.db, "Remove").await.len(), 2);
    assert!(
        store::ledger_inboxes(&env.state.db, collection.id, Some(tombstoned.id))
            .await
            .unwrap()
            .is_empty()
    );
    let removes = delivery_rows(&env.state.db, "Remove").await.len();
    run_reconcile(&env, payload).await;
    assert_eq!(delivery_rows(&env.state.db, "Remove").await.len(), removes);

    // A visibility narrowing that no longer fits the collection is
    // the same shape: a private post cannot sit in a public one.
    let narrowed = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, narrowed.id, owner)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET visibility = 'private' WHERE id = $1")
        .bind(narrowed.id)
        .execute(&env.state.db)
        .await
        .unwrap();
    run_reconcile(
        &env,
        json!({"kind": "status_hidden", "status_id": narrowed.id}),
    )
    .await;
    assert_eq!(
        item_count(&env.state.db, collection.id, narrowed.id).await,
        0
    );

    // A fitting item is left alone.
    let fitting = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, fitting.id, owner)
        .await
        .unwrap();
    run_reconcile(
        &env,
        json!({"kind": "status_hidden", "status_id": fitting.id}),
    )
    .await;
    assert_eq!(
        item_count(&env.state.db, collection.id, fitting.id).await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_visibility_narrowing_enqueues_reconcile_and_evicts_item() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (_owner, collection) = recipient_fixture(&env).await;
    let (author, author_actor, _) =
        insert_remote_actor(&env.state.db, "author.example", "narrower").await;
    let followers = format!("{author_actor}/followers");
    let mut actor_data: Value = sqlx::query_scalar("SELECT actor_data FROM accounts WHERE id = $1")
        .bind(author)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    actor_data["followers"] = json!(followers);
    sqlx::query("UPDATE accounts SET actor_data = $2 WHERE id = $1")
        .bind(author)
        .bind(&actor_data)
        .execute(&env.state.db)
        .await
        .unwrap();
    let status = insert_status(&env.state.db, author, "public", false).await;
    store::add_item(&env.state.db, collection.id, status.id, author)
        .await
        .unwrap();

    let object_uri = status.uri.clone().unwrap();
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>narrowed by the remote author</p>",
        "attributedTo": author_actor,
        "to": [followers],
        "cc": [],
        "updated": "2999-01-01T00:00:00Z"
    });
    let update = pubby_sdk::Activity {
        id: format!("{author_actor}/activities/{}", uuid::Uuid::new_v4()),
        activity_type: "Update".into(),
        actor: author_actor.clone(),
        object: object.clone(),
        to: object["to"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        cc: Vec::new(),
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    let raw = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": update.id,
        "type": "Update",
        "actor": author_actor,
        "object": object,
        "to": update.to,
        "cc": [],
    });
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(posts::remote::handle(&core, &update, &raw).await);
    let visibility: String = sqlx::query_scalar("SELECT visibility FROM statuses WHERE id = $1")
        .bind(status.id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(visibility, "followers_only");

    let jobs = drain_queue(&env, "federation").await;
    assert!(
        jobs.iter().any(|job| {
            job.kind == yonder::jobs::JobKind::CollectionReconcile
                && job.payload["kind"] == json!("status_hidden")
                && job.payload["status_id"] == json!(status.id)
        }),
        "remote visibility narrowing did not enqueue status_hidden: {jobs:?}"
    );
    run_reconcile(
        &env,
        json!({"kind": "status_hidden", "status_id": status.id}),
    )
    .await;
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn can_collect_tightening_evicts_items_and_notifies_once() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let (author, _, _) = insert_remote_actor(&env.state.db, "author.example", "author").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "shared",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, author, "public", false).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET can_collect = 'nobody' WHERE id = $1")
        .bind(author)
        .execute(&env.state.db)
        .await
        .unwrap();

    let payload = json!({"kind": "can_collect", "author_id": author});
    run_reconcile(&env, payload.clone()).await;
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
    let notifications = drain_queue(&env, "notifications").await;
    assert!(
        notifications
            .iter()
            .any(|job| job.payload["type"] == "update"
                && job.payload["account_id"] == json!(owner)
                && job.payload["status_id"] == json!(status.id)),
        "owner notification missing: {notifications:?}"
    );

    // Idempotent: the item is already gone, so no second notification.
    run_reconcile(&env, payload).await;
    assert!(drain_queue(&env, "notifications").await.is_empty());

    // Consent that still holds keeps the item: `followers` with the
    // owner following the author.
    let kept = insert_status(&env.state.db, author, "public", false).await;
    store::add_item(&env.state.db, collection.id, kept.id, owner)
        .await
        .unwrap();
    insert_follow(&env.state.db, owner, author).await;
    sqlx::query("UPDATE accounts SET can_collect = 'followers' WHERE id = $1")
        .bind(author)
        .execute(&env.state.db)
        .await
        .unwrap();
    run_reconcile(&env, json!({"kind": "can_collect", "author_id": author})).await;
    assert_eq!(item_count(&env.state.db, collection.id, kept.id).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn followers_sweep_evicts_after_the_owner_unfollows() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let (author, _, _) = insert_remote_actor(&env.state.db, "author.example", "author").await;
    sqlx::query("UPDATE accounts SET can_collect = 'followers' WHERE id = $1")
        .bind(author)
        .execute(&env.state.db)
        .await
        .unwrap();
    let collection = store::create(
        &env.state.db,
        owner,
        "shared",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, author, "public", false).await;
    insert_follow(&env.state.db, owner, author).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();

    // While the follow holds the sweep is a no-op.
    FollowersSweepJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({}))
        .await
        .unwrap();
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 1);

    sqlx::query("DELETE FROM follows WHERE account_id = $1 AND target_account_id = $2")
        .bind(owner)
        .bind(author)
        .execute(&env.state.db)
        .await
        .unwrap();
    FollowersSweepJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({}))
        .await
        .unwrap();
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
    FollowersSweepJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({}))
        .await
        .unwrap();
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdraw_local_and_remote_collections() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let author = insert_local_account(&env.state.db, "author").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "shared",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, author, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();

    // Only the author may withdraw.
    let wrong = yonder::collections::jobs::withdraw(
        &env.state,
        owner,
        CollectionRef::Local(collection.id),
        status.id,
    )
    .await;
    assert!(wrong.is_err());
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 1);

    yonder::collections::jobs::withdraw(
        &env.state,
        author,
        CollectionRef::Local(collection.id),
        status.id,
    )
    .await
    .unwrap();
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
    // Idempotent replay.
    yonder::collections::jobs::withdraw(
        &env.state,
        author,
        CollectionRef::Local(collection.id),
        status.id,
    )
    .await
    .unwrap();

    // Remote collection: the owner gets a Remove and the cached item
    // row is gone.
    let (remote_owner, _, owner_inbox) =
        insert_remote_actor(&env.state.db, "remote.example", "curator").await;
    let remote = store::remote_collection_upsert(
        &env.state.db,
        &RemoteCollectionUpsert {
            uri: "https://remote.example/collections/1".into(),
            owner_account_id: remote_owner,
            doc_type: "OrderedCollection".into(),
            title: Some("remote".into()),
            summary: None,
            sensitive: false,
            visibility_hint: "public".into(),
            total_items: None,
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO remote_collection_items \
             (remote_collection_id, status_id, remote_status_uri, position) \
         VALUES ($1, $2, $3, 0)",
    )
    .bind(remote.id)
    .bind(status.id)
    .bind(status.uri.as_deref().unwrap())
    .execute(&env.state.db)
    .await
    .unwrap();

    yonder::collections::jobs::withdraw(
        &env.state,
        author,
        CollectionRef::Remote(remote.uri.clone()),
        status.id,
    )
    .await
    .unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM remote_collection_items WHERE remote_collection_id = $1",
    )
    .bind(remote.id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    let removes = delivery_rows(&env.state.db, "Remove").await;
    // `actor_inbox` prefers the shared inbox when the actor advertises
    // one; the personal inbox is only the fallback.
    let shared_inbox = "https://remote.example/inbox";
    assert!(
        removes.iter().any(|(inbox, object)| inbox == shared_inbox
            && object["object"] == json!(status.uri.as_deref().unwrap())
            && object["target"] == json!(remote.uri)),
        "remote Remove missing (personal inbox {owner_inbox} is the fallback): {removes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_collected_post_enqueues_reconcile_and_removes_the_item() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let (owner, collection) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();

    let ctx = yonder::posts::PostContext::new(&env.state);
    yonder::posts::create::delete_status(&ctx, owner, status.id)
        .await
        .unwrap();

    // The post-commit hook enqueued the reconciliation on the
    // federation queue; running it evicts the item with the
    // ledger-exact `Remove`.
    let jobs = drain_queue(&env, "federation").await;
    let reconcile = jobs.iter().find(|job| {
        job.kind == yonder::jobs::JobKind::CollectionReconcile
            && job.payload["kind"] == "status_hidden"
            && job.payload["status_id"] == json!(status.id)
    });
    assert!(
        reconcile.is_some(),
        "status_hidden enqueue missing: {jobs:?}"
    );
    run_reconcile(
        &env,
        json!({"kind": "status_hidden", "status_id": status.id}),
    )
    .await;
    assert_eq!(item_count(&env.state.db, collection.id, status.id).await, 0);
    assert_eq!(delivery_rows(&env.state.db, "Remove").await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collected_remote_post_survives_the_prune() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let (author, _, _) = insert_remote_actor(&env.state.db, "remote.example", "author").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "kept",
        None,
        "private",
        "closed",
        false,
    )
    .await
    .unwrap();
    let kept = insert_status(&env.state.db, author, "public", false).await;
    let control = insert_status(&env.state.db, author, "public", false).await;
    store::add_item(&env.state.db, collection.id, kept.id, owner)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET fetched_at = now() - interval '400 days' WHERE id = ANY($1)")
        .bind(vec![kept.id, control.id])
        .execute(&env.state.db)
        .await
        .unwrap();

    CleanupRemoteActivitiesJob
        .run(&job_ctx(&env.state), &json!({}))
        .await
        .unwrap();

    let surviving: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM statuses WHERE id = ANY($1) ORDER BY id")
            .bind(vec![kept.id, control.id])
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        surviving,
        vec![kept.id],
        "the collected remote post must survive; the unreferenced one is pruned"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_export_import_round_trip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else { return };
    let exporter = insert_local_account(&env.state.db, "exporter").await;
    let collection = store::create(
        &env.state.db,
        exporter,
        "Reading list",
        Some("things worth reading"),
        "public",
        "closed",
        true,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, exporter, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, exporter)
        .await
        .unwrap();

    let export_id: i64 = sqlx::query_scalar(
        "INSERT INTO archive_exports (account_id, kind) VALUES ($1, 'archive') RETURNING id",
    )
    .bind(exporter)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    transfer::ExportJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({ "export_id": export_id }))
        .await
        .unwrap();
    let file_key: String = sqlx::query_scalar("SELECT file_key FROM archive_exports WHERE id = $1")
        .bind(export_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let bytes = env.state.media.get(&file_key).await.unwrap();

    let importer = insert_local_account(&env.state.db, "importer").await;
    // A pre-existing shared collection with the same title must not
    // receive restored items: a restore never widens federation consent.
    let existing_shared = store::create(
        &env.state.db,
        importer,
        "Reading list",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let key = format!("imports/{importer}/round-trip.zip");
    env.state
        .media
        .put(&key, &bytes, "application/zip")
        .await
        .unwrap();
    let import_id: i64 = sqlx::query_scalar(
        "INSERT INTO archive_imports (account_id, kind, mode, file_key, options) \
         VALUES ($1, 'archive', 'merge', $2, '{}') RETURNING id",
    )
    .bind(importer)
    .bind(&key)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    transfer::ImportJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({ "import_id": import_id }))
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM archive_imports WHERE id = $1")
        .bind(import_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "done");

    let shared_items: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_items WHERE collection_id = $1")
            .bind(existing_shared.id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        shared_items, 0,
        "restore must not reuse a shared collection"
    );
    let row: Option<(String, bool, Option<String>)> = sqlx::query_as(
        "SELECT visibility, sensitive, description FROM collections \
         WHERE account_id = $1 AND title = 'Reading list' AND visibility = 'private'",
    )
    .bind(importer)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let (visibility, sensitive, description) = row.expect("restored collection exists");
    assert_eq!(visibility, "private", "restores never carry consent");
    assert!(sensitive);
    assert_eq!(description.as_deref(), Some("things worth reading"));

    let restored_items: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_items ci \
         JOIN collections c ON c.id = ci.collection_id \
         JOIN statuses s ON s.id = ci.status_id \
         WHERE c.account_id = $1 AND c.title = 'Reading list' AND c.visibility = 'private' \
           AND s.account_id = $1 AND s.original_id = $2",
    )
    .bind(importer)
    .bind(status.uri.as_deref().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(restored_items, 1);
    // No subscriptions travel in the archive.
    let subscriptions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_follows WHERE account_id = $1")
            .bind(importer)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(subscriptions, 0);
}
