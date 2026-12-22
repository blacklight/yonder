//! Outbound collection federation and AP document serving tests.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use redis::AsyncCommands;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub::{self, actors},
    collections::{
        federation::{self, UpdateDebounceJob},
        ingest::InboundJob,
        model::{CollectionRef, Lifecycle},
        store,
    },
    config::Config,
    http::AppState,
    jobs::{JobContext, JobEnvelope, JobHandler, JobKind},
    posts::{self, StatusRow},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(collections_enabled: bool) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let mut config = Config::default();
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    config.collections.enabled = collections_enabled;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-collections-test-{}", uuid::Uuid::new_v4()))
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
    let state = Arc::new(state);
    Some(Env {
        app: activitypub::router(&state).with_state(state.clone()),
        state,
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

async fn insert_remote_actor(
    db: &PgPool,
    domain: &str,
    username: &str,
    actor_type: &str,
) -> (i64, String, String) {
    let actor_id = if actor_type == "Application" {
        format!("https://{domain}/actor")
    } else {
        format!("https://{domain}/users/{username}")
    };
    let inbox = format!("{}/inbox", actor_id.trim_end_matches('/'));
    let shared_inbox = format!("https://{domain}/inbox");
    let actor_data = json!({
        "id": actor_id,
        "type": actor_type,
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": shared_inbox},
    });
    let id = sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, shared_inbox, actor_type, actor_data) \
         VALUES ($1,$2,$3,$3,$4,$5,$6,$7) RETURNING id",
    )
    .bind(domain)
    .bind(username)
    .bind(&actor_id)
    .bind(&inbox)
    .bind(&shared_inbox)
    .bind(actor_type)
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

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("accept", "application/activity+json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

struct TestSigner {
    account_id: i64,
    key_id: String,
    private_key: rsa::RsaPrivateKey,
}

async fn seed_signer(db: &PgPool, username: &str, actor_type: &str) -> TestSigner {
    let (account_id, actor_id, inbox) =
        insert_remote_actor(db, "remote.example", username, actor_type).await;
    let key_id = format!("{actor_id}#main-key");
    let (private_key, public_key) = pubby_sdk::crypto::generate_rsa_keypair(2048).unwrap();
    let pem = pubby_sdk::crypto::export_public_key_pem(&public_key).unwrap();
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) VALUES ($1, $2, now())",
    )
    .bind(&actor_id)
    .bind(json!({
        "id": actor_id,
        "type": actor_type,
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": "https://remote.example/inbox"},
        "publicKey": {"id": key_id, "owner": actor_id, "publicKeyPem": pem},
    }))
    .execute(db)
    .await
    .unwrap();
    TestSigner {
        account_id,
        key_id,
        private_key,
    }
}

async fn get_signed(app: &Router, signer: &TestSigner, path: &str) -> (StatusCode, Value) {
    let headers = pubby_sdk::crypto::sign_request(
        &signer.private_key,
        &signer.key_id,
        "GET",
        &format!("{BASE}{path}"),
        None,
        &pubby_sdk::crypto::signatures::SignOptions {
            headers: Default::default(),
            signed_headers: None,
        },
    )
    .unwrap();
    let mut builder = Request::builder()
        .method("GET")
        .uri(path)
        .header("accept", "application/activity+json");
    for (name, value) in &headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let resp = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_document_shape_paging_and_item_filtering() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "alice").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "Reading list",
        Some("things worth reading"),
        "public",
        "closed",
        true,
    )
    .await
    .unwrap();
    let mut first_uri = String::new();
    let mut last_uri = String::new();
    for idx in 0..21 {
        let status = insert_status(&env.state.db, owner, "public", true).await;
        let uri = status.uri.clone().unwrap();
        if idx == 0 {
            first_uri = uri.clone();
        }
        if idx == 20 {
            last_uri = uri.clone();
        }
        store::add_item(&env.state.db, collection.id, status.id, owner)
            .await
            .unwrap();
    }
    let hidden = insert_status(&env.state.db, owner, "direct", true).await;
    store::add_item(&env.state.db, collection.id, hidden.id, owner)
        .await
        .unwrap();

    let path = format!("/ap/users/alice/collections/{}", collection.id);
    let (status, doc) = get(&env.app, &path).await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["type"], "OrderedCollection");
    assert_eq!(doc["id"], format!("{BASE}{path}"));
    assert_eq!(doc["attributedTo"], format!("{BASE}/ap/users/alice"));
    assert_eq!(doc["name"], "Reading list");
    assert_eq!(doc["summary"], "things worth reading");
    assert_eq!(doc["sensitive"], true);
    assert!(doc["published"].as_str().is_some());
    assert!(doc["updated"].as_str().is_some());
    assert_eq!(doc["totalItems"], 21);
    assert_eq!(doc["curation"], "closed");
    assert_eq!(doc["first"], format!("{BASE}{path}?page=1"));
    assert_eq!(doc["last"], format!("{BASE}{path}?page=2"));

    let (status, page1) = get(&env.app, &format!("{path}?page=1")).await;
    assert_eq!(status, StatusCode::OK, "{page1}");
    assert_eq!(page1["type"], "OrderedCollectionPage");
    assert_eq!(page1["partOf"], format!("{BASE}{path}"));
    assert_eq!(page1["totalItems"], 21);
    assert_eq!(page1["orderedItems"].as_array().unwrap().len(), 20);
    assert_eq!(page1["orderedItems"][0], last_uri);
    assert_eq!(page1["next"], format!("{BASE}{path}?page=2"));
    assert!(page1.get("prev").is_none());

    let (status, page2) = get(&env.app, &format!("{path}?page=2")).await;
    assert_eq!(status, StatusCode::OK, "{page2}");
    assert_eq!(page2["orderedItems"].as_array().unwrap().len(), 1);
    assert_eq!(page2["orderedItems"][0], first_uri);
    assert_eq!(page2["prev"], format!("{BASE}{path}?page=1"));
    assert!(page2.get("next").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_access_matrix_and_remote_item_filtering() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "shared",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    let public_status = insert_status(&env.state.db, owner, "public", true).await;
    let follower_status = insert_status(&env.state.db, owner, "followers_only", true).await;
    for status in [&public_status, &follower_status] {
        store::add_item(&env.state.db, collection.id, status.id, owner)
            .await
            .unwrap();
    }
    let path = format!("/ap/users/alice/collections/{}", collection.id).replace("alice", "owner");

    let (status, _) = get(&env.app, &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let follower = seed_signer(&env.state.db, "follower", "Person").await;
    insert_follow(&env.state.db, follower.account_id, owner).await;
    let (status, doc) = get_signed(&env.app, &follower, &path).await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    // Even an accepted remote follower never dereferences followers-only
    // items through the collection document.
    assert_eq!(doc["totalItems"], json!(1));

    let stranger = seed_signer(&env.state.db, "stranger", "Person").await;
    let (status, _) = get_signed(&env.app, &stranger, &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let tier_a = seed_signer(&env.state.db, "tiera", "Person").await;
    store::upsert_follow(
        &env.state.db,
        tier_a.account_id,
        &CollectionRef::Local(collection.id),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let (status, _) = get_signed(&env.app, &tier_a, &path).await;
    assert_eq!(status, StatusCode::OK);

    let instance = seed_signer(&env.state.db, "instance", "Application").await;
    insert_follow(&env.state.db, instance.account_id, owner).await;
    let (status, _) = get_signed(&env.app, &instance, &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for visibility in ["local", "private"] {
        let title = format!("hidden-{visibility}");
        let hidden = store::create(
            &env.state.db,
            owner,
            &title,
            None,
            visibility,
            "closed",
            false,
        )
        .await
        .unwrap();
        let (status, _) = get(
            &env.app,
            &format!("/ap/users/owner/collections/{}", hidden.id),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{visibility}");
    }

    let public = store::create(
        &env.state.db,
        owner,
        "public",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let (status, _) = get(
        &env.app,
        &format!("/ap/users/owner/collections/{}", public.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_advertises_can_collect_and_public_collections_index() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "alice").await;
    let public = store::create(
        &env.state.db,
        owner,
        "public",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let followers = store::create(
        &env.state.db,
        owner,
        "followers",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();

    let (status, actor) = get(&env.app, "/ap/users/alice").await;
    assert_eq!(status, StatusCode::OK, "{actor}");
    let actor_id = format!("{BASE}/ap/users/alice");
    assert_eq!(actor["collections"], format!("{actor_id}/collections"));
    assert_eq!(
        actor["interactionPolicy"]["canCollect"]["automaticApproval"],
        json!([pubby_sdk::AS_PUBLIC])
    );
    assert!(actor["@context"].as_array().unwrap().iter().any(|value| {
        value
            .as_object()
            .is_some_and(|terms| terms.contains_key("yonder") && terms.contains_key("canCollect"))
    }));

    sqlx::query("UPDATE accounts SET can_collect = 'followers' WHERE id = $1")
        .bind(owner)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, actor) = get(&env.app, "/ap/users/alice").await;
    assert_eq!(
        actor["interactionPolicy"]["canCollect"]["automaticApproval"],
        json!([format!("{actor_id}/followers")])
    );
    sqlx::query("UPDATE accounts SET can_collect = 'nobody' WHERE id = $1")
        .bind(owner)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, actor) = get(&env.app, "/ap/users/alice").await;
    assert_eq!(
        actor["interactionPolicy"]["canCollect"]["automaticApproval"],
        json!([actor_id])
    );

    let (status, index) = get(&env.app, "/ap/users/alice/collections").await;
    assert_eq!(status, StatusCode::OK, "{index}");
    assert_eq!(index["type"], "OrderedCollection");
    assert_eq!(index["totalItems"], 1);
    let items = index["orderedItems"].as_array().unwrap();
    assert_eq!(
        items[0],
        format!("{BASE}/ap/users/alice/collections/{}", public.id)
    );
    assert!(!items.iter().any(|item| {
        item.as_str()
            .is_some_and(|uri| uri.ends_with(&format!("/{}", followers.id)))
    }));
}

async fn recipient_fixture(env: &Env) -> (i64, yonder::collections::model::CollectionRow, String) {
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
    let (first, _, _) = insert_remote_actor(&env.state.db, "one.example", "first", "Person").await;
    let (second, _, _) =
        insert_remote_actor(&env.state.db, "one.example", "second", "Person").await;
    let (third, _, _) = insert_remote_actor(&env.state.db, "two.example", "third", "Person").await;
    insert_follow(&env.state.db, first, owner).await;
    insert_follow(&env.state.db, second, owner).await;
    insert_follow(&env.state.db, third, owner).await;
    (owner, collection, "https://one.example/inbox".to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_recipients_ledger_and_shared_inbox_dedupe() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (owner, collection, shared) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;

    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();

    let rows = delivery_rows(&env.state.db, "Add").await;
    assert_eq!(
        inboxes(&rows),
        vec![shared.clone(), "https://two.example/inbox".to_string()]
    );
    assert_eq!(rows[0].1["object"], status.uri.clone().unwrap());
    assert_eq!(
        rows[0].1["target"],
        format!("{BASE}/ap/users/owner/collections/{}", collection.id)
    );
    let mut ledger = store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
        .await
        .unwrap();
    ledger.sort();
    assert_eq!(ledger, inboxes(&rows));

    let followers_only = insert_status(&env.state.db, owner, "followers_only", true).await;
    federation::publish_add(ap, &collection, &followers_only)
        .await
        .unwrap();
    assert_eq!(delivery_rows(&env.state.db, "Add").await.len(), 2);
    assert!(
        store::ledger_inboxes(&env.state.db, collection.id, Some(followers_only.id))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn author_inbox_follows_the_audience_rule() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let (regular_follower, _, _) =
        insert_remote_actor(&env.state.db, "fan.example", "fan", "Person").await;
    insert_follow(&env.state.db, regular_follower, owner).await;
    let (author, _, _) =
        insert_remote_actor(&env.state.db, "author.example", "author", "Person").await;
    // Directed author delivery is still collapsed to the shared inbox,
    // like every other collection recipient.
    let author_inbox = "https://author.example/inbox".to_string();
    let public = store::create(
        &env.state.db,
        owner,
        "public",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let followers = store::create(
        &env.state.db,
        owner,
        "followers",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_status(&env.state.db, author, "public", false).await;
    let ap = env.state.ap.as_ref().unwrap();

    federation::publish_add(ap, &public, &status).await.unwrap();
    assert!(inboxes(&delivery_rows(&env.state.db, "Add").await).contains(&author_inbox));

    federation::publish_add(ap, &followers, &status)
        .await
        .unwrap();
    assert_eq!(
        inboxes(&delivery_rows(&env.state.db, "Add").await)
            .iter()
            .filter(|inbox| *inbox == &author_inbox)
            .count(),
        1,
        "the author must not learn about a followers-only collection they are outside of"
    );

    insert_follow(&env.state.db, author, owner).await;
    federation::publish_add(ap, &followers, &status)
        .await
        .unwrap();
    assert_eq!(
        inboxes(&delivery_rows(&env.state.db, "Add").await)
            .iter()
            .filter(|inbox| *inbox == &author_inbox)
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eleventh_add_is_debounced_and_the_update_is_sent_once() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (_owner, collection, shared) = recipient_fixture(&env).await;
    let owner = collection.account_id;
    let ap = env.state.ap.as_ref().unwrap();

    let mut status_ids = Vec::new();
    let mut status_uris = Vec::new();
    for _ in 0..12 {
        let status = insert_status(&env.state.db, owner, "public", true).await;
        status_ids.push(status.id);
        status_uris.push(status.uri.clone().unwrap());
        store::add_item(&env.state.db, collection.id, status.id, owner)
            .await
            .unwrap();
        federation::publish_add(ap, &collection, &status)
            .await
            .unwrap();
    }

    assert_eq!(delivery_rows(&env.state.db, "Add").await.len(), 20);
    let distinct_ledger = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT status_id) FROM collection_federation WHERE collection_id = $1",
    )
    .bind(collection.id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(distinct_ledger, 12);

    let mut conn = env.state.redis.conn().await.unwrap();
    let delayed: Vec<String> = conn
        .zrange(env.state.redis.key("jobs:delayed"), 0, -1)
        .await
        .unwrap();
    drop(conn);
    let envelopes: Vec<JobEnvelope> = delayed
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .filter(|envelope: &JobEnvelope| envelope.kind == JobKind::CollectionUpdateDebounce)
        .collect();
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].payload["collection_id"], collection.id);
    assert!(envelopes[0].payload["revision"].as_str().is_some());

    UpdateDebounceJob::new(Some((*ap).clone()))
        .run(&job_ctx(&env.state), &envelopes[0].payload)
        .await
        .unwrap();
    let updates = delivery_rows(&env.state.db, "Update").await;
    assert_eq!(
        inboxes(&updates),
        vec![shared.clone(), "https://two.example/inbox".to_string()]
    );
    assert_eq!(updates[0].1["object"]["totalItems"], 12);
    assert_eq!(
        updates[0].1["object"]["orderedItems"]
            .as_array()
            .unwrap()
            .len(),
        12,
        "the debounced document is the replication artifact for folded adds"
    );
    assert_eq!(updates.len(), 2);
    let first_update_id = updates[0].1["id"].as_str().unwrap().to_string();
    assert!(updates
        .iter()
        .all(|(_, activity)| activity["id"] == first_update_id));

    // Feed the exact sender-generated document through the receiver-side
    // ingestion job. The remote-collection row represents the receiver's
    // cache from the earlier lifecycle activity; the folded items must
    // materialize from the pushed document rather than a pull refresh.
    let folded_update = updates[0].1.clone();
    let receiver = insert_local_account(&env.state.db, "receiver").await;
    let collection_uri = folded_update["object"]["id"].as_str().unwrap().to_string();
    store::remote_collection_upsert(
        &env.state.db,
        &store::RemoteCollectionUpsert {
            uri: collection_uri.clone(),
            owner_account_id: owner,
            doc_type: "OrderedCollection".into(),
            title: Some(collection.title.clone()),
            summary: collection.description.clone(),
            sensitive: collection.sensitive,
            visibility_hint: "public".into(),
            total_items: Some(12),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();
    store::upsert_follow(
        &env.state.db,
        receiver,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    InboundJob::new(Some((*ap).clone()))
        .run(&job_ctx(&env.state), &json!({"activity": folded_update}))
        .await
        .unwrap();
    let remote_row = store::get_by_uri(&env.state.db, &collection_uri)
        .await
        .unwrap()
        .expect("receiver cache row");
    let replicated_items = store::remote_items(&env.state.db, remote_row.id)
        .await
        .unwrap();
    assert_eq!(replicated_items.len(), 12);
    let replicated_uris: Vec<&str> = replicated_items
        .iter()
        .map(|item| item.remote_status_uri.as_str())
        .collect();
    let expected_uris: Vec<&str> = status_uris.iter().rev().map(String::as_str).collect();
    assert_eq!(
        replicated_uris, expected_uris,
        "inline replication preserves the pushed document order"
    );
    let folded_boosts: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT reblog_of_id) FROM statuses          WHERE account_id = $1 AND reblog_of_id = ANY($2) AND NOT tombstone",
    )
    .bind(receiver)
    .bind(&status_ids)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(folded_boosts, 12);

    // Claiming a later, distinct debounce window must not collapse into
    // the first activity id. `updated_at` is advanced exactly once when
    // the window is claimed, while retries of the same window reuse it.
    let mut conn = env.state.redis.conn().await.unwrap();
    let _: i64 = conn.del(env.state.redis.key("jobs:delayed")).await.unwrap();
    drop(conn);
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::add_item(&env.state.db, collection.id, status.id, owner)
        .await
        .unwrap();
    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();

    let mut conn = env.state.redis.conn().await.unwrap();
    let delayed: Vec<String> = conn
        .zrange(env.state.redis.key("jobs:delayed"), 0, -1)
        .await
        .unwrap();
    drop(conn);
    let envelopes: Vec<JobEnvelope> = delayed
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .filter(|envelope: &JobEnvelope| envelope.kind == JobKind::CollectionUpdateDebounce)
        .collect();
    assert_eq!(envelopes.len(), 1);
    UpdateDebounceJob::new(Some((*ap).clone()))
        .run(&job_ctx(&env.state), &envelopes[0].payload)
        .await
        .unwrap();

    let updates = delivery_rows(&env.state.db, "Update").await;
    assert_eq!(
        updates.len(),
        4,
        "the second window must create new deliveries"
    );
    let update_ids: std::collections::HashSet<String> = updates
        .iter()
        .map(|(_, activity)| activity["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(update_ids.len(), 2);
    assert!(update_ids.contains(&first_update_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debounced_update_revision_survives_a_content_edit_race() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (_owner, collection, _shared) = recipient_fixture(&env).await;
    let owner = collection.account_id;
    let ap = env.state.ap.as_ref().unwrap();

    for _ in 0..11 {
        let status = insert_status(&env.state.db, owner, "public", true).await;
        store::add_item(&env.state.db, collection.id, status.id, owner)
            .await
            .unwrap();
        federation::publish_add(ap, &collection, &status)
            .await
            .unwrap();
    }

    let mut conn = env.state.redis.conn().await.unwrap();
    let delayed: Vec<String> = conn
        .zrange(env.state.redis.key("jobs:delayed"), 0, -1)
        .await
        .unwrap();
    drop(conn);
    let envelopes: Vec<JobEnvelope> = delayed
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .filter(|envelope: &JobEnvelope| envelope.kind == JobKind::CollectionUpdateDebounce)
        .collect();
    assert_eq!(envelopes.len(), 1);
    let revision = envelopes[0].payload["revision"]
        .as_str()
        .unwrap()
        .to_string();

    // A synchronous title update can land after the debounce window was
    // claimed but before its delayed job runs. It must not steal the
    // window's activity id through the mutated `updated_at` row value.
    sqlx::query("UPDATE collections SET title = 'edited', updated_at = now() WHERE id = $1")
        .bind(collection.id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let edited = store::get(&env.state.db, collection.id)
        .await
        .unwrap()
        .unwrap();
    federation::publish_collection(ap, &edited, Lifecycle::Update)
        .await
        .unwrap();
    let content_update_id = delivery_rows(&env.state.db, "Update").await[0].1["id"]
        .as_str()
        .unwrap()
        .to_string();

    UpdateDebounceJob::new(Some((*ap).clone()))
        .run(&job_ctx(&env.state), &envelopes[0].payload)
        .await
        .unwrap();
    let updates = delivery_rows(&env.state.db, "Update").await;
    assert_eq!(updates.len(), 4);
    let ids: std::collections::HashSet<String> = updates
        .iter()
        .map(|(_, activity)| activity["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "the debounced Update must not be deduped away"
    );
    assert!(ids.contains(&content_update_id));
    assert!(ids.iter().any(|id| id.ends_with(&revision)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_reaches_exactly_the_ledger_inboxes_and_clears_them() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (owner, collection, shared) = recipient_fixture(&env).await;
    let ap = env.state.ap.as_ref().unwrap();
    let status = insert_status(&env.state.db, owner, "public", true).await;
    federation::publish_add(ap, &collection, &status)
        .await
        .unwrap();
    let ledger = store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
        .await
        .unwrap();

    federation::publish_remove(ap, &collection, &status)
        .await
        .unwrap();

    let rows = delivery_rows(&env.state.db, "Remove").await;
    assert_eq!(inboxes(&rows), ledger);
    assert_eq!(rows[0].1["object"], status.uri.clone().unwrap());
    assert_eq!(
        rows[0].1["target"],
        format!("{BASE}/ap/users/owner/collections/{}", collection.id)
    );
    assert!(
        store::ledger_inboxes(&env.state.db, collection.id, Some(status.id))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!inboxes(&rows).contains(&"https://unrelated.example/inbox".to_string()));
    assert!(inboxes(&rows).contains(&shared));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_addressing_create_delete_and_published_stamp() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let (follower, _, _) = insert_remote_actor(&env.state.db, "one.example", "fan", "Person").await;
    insert_follow(&env.state.db, follower, owner).await;
    let ap = env.state.ap.as_ref().unwrap();
    let public = store::create(
        &env.state.db,
        owner,
        "public",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let followers = store::create(
        &env.state.db,
        owner,
        "followers",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();

    federation::publish_collection(ap, &public, Lifecycle::Create)
        .await
        .unwrap();
    federation::publish_collection(ap, &followers, Lifecycle::Create)
        .await
        .unwrap();

    let rows = sqlx::query_as::<_, (String, Value)>(
        "SELECT object->>'type', object FROM activities \
         WHERE type = 'Create' ORDER BY id",
    )
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    let public_activity = rows
        .iter()
        .map(|(_, activity)| activity)
        .find(|activity| activity["object"]["name"] == "public")
        .unwrap();
    let followers_activity = rows
        .iter()
        .map(|(_, activity)| activity)
        .find(|activity| activity["object"]["name"] == "followers")
        .unwrap();
    assert_eq!(public_activity["to"][0], pubby_sdk::AS_PUBLIC);
    assert_eq!(
        followers_activity["to"][0],
        format!("{BASE}/ap/users/owner/followers")
    );
    assert_eq!(public_activity["object"]["type"], "OrderedCollection");
    let stamped: bool =
        sqlx::query_scalar("SELECT published_at IS NOT NULL FROM collections WHERE id = $1")
            .bind(public.id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(stamped);

    let status = insert_status(&env.state.db, owner, "public", true).await;
    store::ledger_record(
        &env.state.db,
        public.id,
        status.id,
        &["https://ledger-only.example/inbox".to_string()],
    )
    .await
    .unwrap();
    federation::publish_collection(ap, &public, Lifecycle::Delete)
        .await
        .unwrap();
    assert!(inboxes(&delivery_rows(&env.state.db, "Delete").await)
        .contains(&"https://ledger-only.example/inbox".to_string()));
    assert!(store::ledger_inboxes(&env.state.db, public.id, None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_gate_hides_documents() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(false).await else {
        return;
    };
    let owner = insert_local_account(&env.state.db, "owner").await;
    let collection = store::create(
        &env.state.db,
        owner,
        "public",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let (status, _) = get(
        &env.app,
        &format!("/ap/users/owner/collections/{}", collection.id),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&env.app, "/ap/users/owner/collections").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
