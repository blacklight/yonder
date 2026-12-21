//! Collection subscription and follow-tier integration tests.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use redis::AsyncCommands;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub::{self, incoming::FederationIncomingJob},
    collections::{
        follows as collection_follows,
        model::CollectionRef,
        store::{self, RemoteCollectionUpsert},
    },
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobEnvelope, JobHandler},
    social,
    timelines::jobs::TimelineFanOutJob,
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
    for bucket in [
        &mut config.rate_limit.authentication,
        &mut config.rate_limit.account_creation,
        &mut config.rate_limit.relation,
        &mut config.rate_limit.status,
        &mut config.rate_limit.media,
        &mut config.rate_limit.timeline,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.collections.enabled = collections_enabled;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!(
            "yonder-collection-follows-{}",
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
    let state = Arc::new(state);
    Some(Env {
        app: build_router(state.clone()),
        state,
    })
}

fn job_ctx(state: &AppState) -> JobContext {
    JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    }
}

async fn register(app: &Router, username: &str, email: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "email": email,
                        "password": "hunter2-password",
                        "agreement": true,
                        "locale": "en",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(body.unwrap_or(json!({})).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, headers, json)
}

async fn post(app: &Router, token: &str, body: Value) -> String {
    let mut payload = json!({"status": "hello"});
    if let Value::Object(map) = body {
        for (key, value) in map {
            payload[key] = value;
        }
    }
    let (status, _, entity) =
        request(app, "POST", "/api/v1/statuses", Some(token), Some(payload)).await;
    assert_eq!(status, StatusCode::OK, "post failed: {entity}");
    entity["id"].as_str().unwrap().to_string()
}

async fn timeline_ids(app: &Router, token: &str) -> Vec<i64> {
    let (status, _, body) = request(app, "GET", "/api/v1/timelines/home", Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.as_array()
        .unwrap()
        .iter()
        .map(|status| status["id"].as_str().unwrap().parse().unwrap())
        .collect()
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn insert_remote_actor(db: &PgPool, username: &str) -> (i64, String, String) {
    let actor_id = format!("https://remote.example/users/{username}");
    let inbox = format!("{actor_id}/inbox");
    let actor_data = json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": "https://remote.example/inbox"},
    });
    let id = sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, shared_inbox, actor_data) \
         VALUES ('remote.example', $1, $2, $2, $3, 'https://remote.example/inbox', $4) \
         RETURNING id",
    )
    .bind(username)
    .bind(&actor_id)
    .bind(&inbox)
    .bind(&actor_data)
    .fetch_one(db)
    .await
    .unwrap();
    (id, actor_id, inbox)
}

async fn insert_remote_collection(db: &PgPool, owner: i64, slug: &str) -> (i64, String) {
    let uri = format!("https://remote.example/collections/{slug}");
    let row = store::remote_collection_upsert(
        db,
        &RemoteCollectionUpsert {
            uri: uri.clone(),
            owner_account_id: owner,
            doc_type: "PostCollection".into(),
            title: Some(slug.into()),
            summary: None,
            sensitive: false,
            visibility_hint: "public".into(),
            total_items: Some(0),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();
    (row.id, uri)
}

async fn run_incoming(state: &AppState, username: &str, raw: Value) {
    let activity_id = raw["id"].as_str().unwrap().to_string();
    let actor = match raw.get("actor") {
        Some(Value::String(actor)) => actor.clone(),
        Some(Value::Object(actor)) => actor
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,$2,$3,$4,false) ON CONFLICT (activity_id) DO NOTHING",
    )
    .bind(&activity_id)
    .bind(raw["type"].as_str().unwrap())
    .bind(&actor)
    .bind(&raw)
    .execute(&state.db)
    .await
    .unwrap();
    let payload = json!({
        "activity": raw,
        "activity_id": activity_id,
        "username": username,
        "path": format!("/ap/users/{username}/inbox"),
        "headers": {},
        "body_hex": "",
        "verified": true,
    });
    FederationIncomingJob::new(state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(state), &payload)
        .await
        .unwrap();
}

async fn run_fanout(state: &AppState, status_id: i64) {
    TimelineFanOutJob
        .run(&job_ctx(state), &json!({ "status_id": status_id }))
        .await
        .unwrap();
}

async fn run_backfill(state: &AppState, follower: i64, followee: i64) {
    TimelineFanOutJob
        .run(
            &job_ctx(state),
            &json!({ "backfill_for": follower, "of": followee }),
        )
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

async fn collection_row_exists(
    db: &PgPool,
    account_id: i64,
    collection_id: i64,
) -> Option<(String, bool)> {
    sqlx::query_as::<_, (String, bool)>(
        "SELECT transport, accepted_at IS NOT NULL FROM collection_follows \
         WHERE account_id = $1 AND collection_id = $2",
    )
    .bind(account_id)
    .bind(collection_id)
    .fetch_optional(db)
    .await
    .unwrap()
}

async fn local_delivery_types(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT type FROM activities WHERE local AND type IN ('Accept', 'Reject', 'Follow', 'Undo') \
         ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_tier_a_access_matrix_and_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "owner", "owner@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let (signer_id, signer_actor, _) = insert_remote_actor(&env.state.db, "subscriber").await;

    let mut collections = Vec::new();
    for visibility in ["public", "local", "private", "followers_only"] {
        collections.push((
            visibility,
            store::create(
                &env.state.db,
                owner_id,
                &format!("c-{visibility}"),
                None,
                visibility,
                "closed",
                false,
            )
            .await
            .unwrap(),
        ));
    }

    for (visibility, collection) in &collections {
        let uri = format!("{BASE}/ap/users/owner/collections/{}", collection.id);
        let follow = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("https://remote.example/activities/follow-{visibility}"),
            "type": "Follow",
            "actor": signer_actor.clone(),
            "object": uri,
            "to": [format!("{BASE}/ap/users/owner")],
        });
        run_incoming(&env.state, "owner", follow).await;
    }

    let mut count = 0;
    for (visibility, collection) in &collections {
        let row = collection_row_exists(&env.state.db, signer_id, collection.id).await;
        match *visibility {
            // Tier A is itself the collection audience: a followers-only
            // collection can be followed without following the owner actor.
            "public" | "followers_only" => {
                assert_eq!(row, Some(("yonder".to_string(), true)));
                count += 1;
            }
            _ => assert_eq!(row, None, "{visibility} must be refused"),
        }
    }
    assert_eq!(count, 2);

    let followers_collection = collections
        .iter()
        .find(|(visibility, _)| *visibility == "followers_only")
        .map(|(_, collection)| collection)
        .unwrap();

    let types = local_delivery_types(&env.state.db).await;
    assert_eq!(types.iter().filter(|kind| *kind == "Accept").count(), 2);
    assert_eq!(types.iter().filter(|kind| *kind == "Reject").count(), 2);

    let undo = json!({
        "id": "https://remote.example/activities/undo-tier-a",
        "type": "Undo",
        "actor": signer_actor.clone(),
        "object": {
            "type": "Follow",
            "actor": signer_actor.clone(),
            "object": format!("{BASE}/ap/users/owner/collections/{}", followers_collection.id),
        },
    });
    run_incoming(&env.state, "owner", undo).await;
    assert_eq!(
        collection_row_exists(&env.state.db, signer_id, followers_collection.id).await,
        None
    );

    // Pixelfed-style Undo may reference the original Follow only by
    // activity id, and every actor value may use the object-with-id
    // form. The stored activity is the resolution oracle; neither form
    // is a reason to leave the Tier-A row behind.
    let public_collection = collections
        .iter()
        .find(|(visibility, _)| *visibility == "public")
        .map(|(_, collection)| collection)
        .unwrap();
    let undo_by_id = json!({
        "id": "https://remote.example/activities/undo-tier-a-by-id",
        "type": "Undo",
        "actor": {"id": signer_actor.clone()},
        "object": "https://remote.example/activities/follow-public",
    });
    run_incoming(&env.state, "owner", undo_by_id).await;
    assert_eq!(
        collection_row_exists(&env.state.db, signer_id, public_collection.id).await,
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_tier_a_settles_on_accept_and_is_deleted_on_reject() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (remote_owner_id, owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) =
        insert_remote_collection(&env.state.db, remote_owner_id, "accepts").await;
    let target = CollectionRef::Remote(uri.clone());

    let pending =
        collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "yonder")
            .await
            .unwrap();
    assert!(pending.accepted_at.is_none());

    let follow_doc: Value = sqlx::query_scalar(
        "SELECT object FROM activities WHERE local AND type = 'Follow' AND object_id = $1",
    )
    .bind(&uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let accept = json!({
        "id": "https://remote.example/activities/accept-collection",
        "type": "Accept",
        "actor": owner_actor.clone(),
        "object": follow_doc,
    });
    run_incoming(&env.state, "subscriber", accept).await;
    let accepted = store::follow_for(&env.state.db, subscriber_id, &target)
        .await
        .unwrap()
        .unwrap();
    assert!(accepted.accepted_at.is_some());

    let (_remote_id, reject_uri) =
        insert_remote_collection(&env.state.db, remote_owner_id, "rejects").await;
    let reject_target = CollectionRef::Remote(reject_uri.clone());
    collection_follows::subscribe(&env.state, subscriber_id, reject_target.clone(), "yonder")
        .await
        .unwrap();
    let reject_follow: Value = sqlx::query_scalar(
        "SELECT object FROM activities WHERE local AND type = 'Follow' AND object_id = $1",
    )
    .bind(&reject_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let reject = json!({
        "id": "https://remote.example/activities/reject-collection",
        "type": "Reject",
        "actor": owner_actor.clone(),
        "object": reject_follow,
    });
    run_incoming(&env.state, "subscriber", reject).await;
    assert!(
        store::follow_for(&env.state.db, subscriber_id, &reject_target)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_tier_b_accept_preserves_collection_only() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "tier-b-accept").await;

    collection_follows::subscribe(
        &env.state,
        subscriber_id,
        CollectionRef::Remote(uri),
        "actor",
    )
    .await
    .unwrap();
    let pending_collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follow_requests          WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(pending_collection_only);

    let follow_doc: Value = sqlx::query_scalar(
        "SELECT object FROM activities          WHERE local AND type = 'Follow' AND actor_id = $1 AND object_id = $2          ORDER BY id DESC LIMIT 1",
    )
    .bind(format!("{BASE}/ap/users/subscriber"))
    .bind(&owner_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let accept = json!({
        "id": "https://remote.example/activities/accept-actor-follow",
        "type": "Accept",
        "actor": owner_actor.clone(),
        "object": follow_doc.clone(),
    });
    run_incoming(&env.state, "subscriber", accept).await;

    let landed: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(landed, Some(true));

    // Redelivery is the regression case for settlement failure windows:
    // the request row is gone, but the already-landed edge must keep its
    // collection-only intent rather than degenerating into a full follow.
    run_incoming(
        &env.state,
        "subscriber",
        json!({
            "id": "https://remote.example/activities/accept-actor-follow-redelivery",
            "type": "Accept",
            "actor": owner_actor,
            "object": follow_doc,
        }),
    )
    .await;
    let replayed: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(replayed, Some(true));

    let pending_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follow_requests          WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!pending_exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_tier_b_reject_removes_inert_collection_subscription() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner_token = register(&env.app, "lockedowner", "lockedowner@example.com").await;
    register(&env.app, "localsub", "localsub@example.com").await;
    let owner_id = account_id(&env.state.db, "lockedowner").await;
    let subscriber_id = account_id(&env.state.db, "localsub").await;
    sqlx::query("UPDATE accounts SET locked = true WHERE id = $1")
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let collection = store::create(
        &env.state.db,
        owner_id,
        "locked picks",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    let target = CollectionRef::Local(collection.id);

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "actor")
        .await
        .unwrap();
    assert!(store::follow_for(&env.state.db, subscriber_id, &target)
        .await
        .unwrap()
        .is_some());
    let pending_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follow_requests          WHERE account_id = $1 AND target_account_id = $2 AND collection_only)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(pending_exists);

    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/follow_requests/{subscriber_id}/reject"),
        Some(&owner_token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    assert!(
        store::follow_for(&env.state.db, subscriber_id, &target)
            .await
            .unwrap()
            .is_none(),
        "a rejected collection-only owner edge cannot leave a dead actor subscription"
    );
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follow_requests          WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!edge_exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_tier_b_reject_removes_inert_collection_subscription() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "tier-b-reject").await;
    let target = CollectionRef::Remote(uri);

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "actor")
        .await
        .unwrap();
    assert!(store::follow_for(&env.state.db, subscriber_id, &target)
        .await
        .unwrap()
        .is_some());

    let follow_doc: Value = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE local AND type = 'Follow' AND actor_id = $1 AND object_id = $2 \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(format!("{BASE}/ap/users/subscriber"))
    .bind(&owner_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    run_incoming(
        &env.state,
        "subscriber",
        json!({
            "id": "https://remote.example/activities/reject-actor-follow",
            "type": "Reject",
            "actor": owner_actor,
            "object": follow_doc,
        }),
    )
    .await;

    assert!(
        store::follow_for(&env.state.db, subscriber_id, &target)
            .await
            .unwrap()
            .is_none(),
        "a rejected collection-only owner edge cannot leave a dead actor subscription"
    );
    let pending_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!pending_exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier_b_excludes_home_and_notifications_and_normal_transitions() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner_token = register(&env.app, "owner", "owner@example.com").await;
    let subscriber_token = register(&env.app, "subscriber", "subscriber@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let collection = store::create(
        &env.state.db,
        owner_id,
        "collection",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();

    collection_follows::subscribe(
        &env.state,
        subscriber_id,
        CollectionRef::Local(collection.id),
        "actor",
    )
    .await
    .unwrap();
    let collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(collection_only);
    sqlx::query(
        "UPDATE follows SET notify = true WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let status_id = post(&env.app, &owner_token, json!({"status": "ordinary post"}))
        .await
        .parse::<i64>()
        .unwrap();
    run_fanout(&env.state, status_id).await;
    assert!(!timeline_ids(&env.app, &subscriber_token)
        .await
        .contains(&status_id));
    let notification_jobs = drain_queue(&env, "notifications").await;
    assert!(!notification_jobs.iter().any(|job| {
        job.payload.get("type").and_then(Value::as_str) == Some("status")
            && job.payload.get("account_id").and_then(Value::as_i64) == Some(subscriber_id)
    }));

    // A normal follow on top of the derived edge clears the flag and
    // ordinary backfill can merge the owner's earlier posts.
    social::follows::follow(
        &env.state,
        subscriber_id,
        owner_id,
        social::FollowOpts::default(),
    )
    .await
    .unwrap();
    let collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!collection_only);
    run_backfill(&env.state, subscriber_id, owner_id).await;
    assert!(timeline_ids(&env.app, &subscriber_token)
        .await
        .contains(&status_id));

    // Unfollowing while the Tier-B subscription remains flips the edge
    // back instead of deleting it, and the home index is unmerged.
    assert!(
        social::follows::unfollow(&env.state, subscriber_id, owner_id)
            .await
            .unwrap()
    );
    let collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(collection_only);
    assert!(!timeline_ids(&env.app, &subscriber_token)
        .await
        .contains(&status_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_actor_to_yonder_transition_cleans_collection_only_edge() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "owner", "owner@example.com").await;
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let collection = store::create(
        &env.state.db,
        owner_id,
        "transport transition",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let target = CollectionRef::Local(collection.id);

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "actor")
        .await
        .unwrap();
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(edge_exists);

    collection_follows::subscribe(&env.state, subscriber_id, target, "yonder")
        .await
        .unwrap();
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!edge_exists, "stale collection-only owner edge survived");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_actor_subscription_transitions_control_undo_delivery() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, _owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) = insert_remote_collection(&env.state.db, owner_id, "transitions").await;
    let target = CollectionRef::Remote(uri);

    // On a normal edge, removing the subscription only removes the
    // subscription: no unfollow and no Undo.
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, collection_only) \
         VALUES ($1,$2,false)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "actor")
        .await
        .unwrap();
    collection_follows::unsubscribe(&env.state, subscriber_id, target.clone())
        .await
        .unwrap();
    let edge: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(edge, Some(false));
    assert!(!local_delivery_types(&env.state.db)
        .await
        .iter()
        .any(|kind| kind == "Undo"));

    // Resubscribe, then make the user unfollow normally: the edge
    // flips to collection-only and still sends no Undo. Removing the
    // final actor subscription is what severs the edge and sends it.
    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "actor")
        .await
        .unwrap();
    assert!(
        social::follows::unfollow(&env.state, subscriber_id, owner_id)
            .await
            .unwrap()
    );
    let edge: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(edge, Some(true));
    assert!(!local_delivery_types(&env.state.db)
        .await
        .iter()
        .any(|kind| kind == "Undo"));

    collection_follows::unsubscribe(&env.state, subscriber_id, target)
        .await
        .unwrap();
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!edge_exists);
    assert!(local_delivery_types(&env.state.db)
        .await
        .iter()
        .any(|kind| kind == "Undo"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_server_nonboostable_items_reach_home_without_boosts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner_token = register(&env.app, "owner", "owner@example.com").await;
    let local_token = register(&env.app, "localsub", "localsub@example.com").await;
    let follower_token = register(&env.app, "followersub", "followersub@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let local_sub = account_id(&env.state.db, "localsub").await;
    let follower_sub = account_id(&env.state.db, "followersub").await;

    let local_collection = store::create(
        &env.state.db,
        owner_id,
        "instance notes",
        None,
        "local",
        "closed",
        false,
    )
    .await
    .unwrap();
    let followers_collection = store::create(
        &env.state.db,
        owner_id,
        "follower notes",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    collection_follows::subscribe(
        &env.state,
        local_sub,
        CollectionRef::Local(local_collection.id),
        "yonder",
    )
    .await
    .unwrap();
    collection_follows::subscribe(
        &env.state,
        follower_sub,
        CollectionRef::Local(followers_collection.id),
        "actor",
    )
    .await
    .unwrap();

    let local_status = post(
        &env.app,
        &owner_token,
        json!({"status": "instance-only collected post", "visibility": "local"}),
    )
    .await;
    let followers_status = post(
        &env.app,
        &owner_token,
        json!({"status": "follower-only collected post", "visibility": "followers_only"}),
    )
    .await;
    let local_status_id = local_status.parse::<i64>().unwrap();
    let followers_status_id = followers_status.parse::<i64>().unwrap();
    run_fanout(&env.state, local_status_id).await;
    run_fanout(&env.state, followers_status_id).await;
    assert!(!timeline_ids(&env.app, &local_token)
        .await
        .contains(&local_status_id));
    assert!(!timeline_ids(&env.app, &follower_token)
        .await
        .contains(&followers_status_id));

    for (collection, status) in [
        (local_collection.id, &local_status),
        (followers_collection.id, &followers_status),
    ] {
        let (code, _, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/yonder/collections/{collection}/statuses/{status}"),
            Some(&owner_token),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }

    assert!(
        timeline_ids(&env.app, &local_token)
            .await
            .contains(&local_status_id),
        "local collection item missing from the Tier-A subscriber's home"
    );
    assert!(
        timeline_ids(&env.app, &follower_token)
            .await
            .contains(&followers_status_id),
        "followers-only collection item missing from the Tier-B subscriber's home"
    );
    let mut redis = env.state.redis.conn().await.unwrap();
    for (subscriber, status_id) in [
        (local_sub, local_status_id),
        (follower_sub, followers_status_id),
    ] {
        let key = yonder::timelines::fanout::home_key(&env.state.redis, subscriber);
        let score: Option<f64> = redis.zscore(&key, status_id).await.unwrap();
        assert!(
            score.is_some(),
            "non-boostable item was not written directly to home index {key}"
        );
        let boosts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM statuses \
             WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
        )
        .bind(subscriber)
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(
            boosts, 0,
            "non-boostable delivery must not synthesize a boost"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_visibility_has_no_active_subscribers_for_boosts_or_home_reads() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner_token = register(&env.app, "owner", "owner@example.com").await;
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let collection = store::create(
        &env.state.db,
        owner_id,
        "narrows later",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let target = CollectionRef::Local(collection.id);
    collection_follows::subscribe(&env.state, subscriber_id, target, "yonder")
        .await
        .unwrap();
    assert_eq!(
        store::accepted_subscribers(&env.state.db, collection.id)
            .await
            .unwrap()
            .len(),
        1
    );

    sqlx::query("UPDATE collections SET visibility = 'private' WHERE id = $1")
        .bind(collection.id)
        .execute(&env.state.db)
        .await
        .unwrap();
    assert!(
        store::accepted_subscribers(&env.state.db, collection.id)
            .await
            .unwrap()
            .is_empty(),
        "a private collection must not leak curation through stale subscriptions"
    );

    let status = post(
        &env.app,
        &owner_token,
        json!({"status": "collected after narrowing", "visibility": "public"}),
    )
    .await;
    let status_id = status.parse::<i64>().unwrap();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!(
            "/api/v1/yonder/collections/{}/statuses/{status}",
            collection.id
        ),
        Some(&owner_token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let item_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_items WHERE collection_id = $1 AND status_id = $2)",
    )
    .bind(collection.id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(item_exists);
    assert!(
        boost_missing(&env.state.db, subscriber_id, status_id).await,
        "a stale subscription must not synthesize a public boost for private curation"
    );
    let key = yonder::timelines::fanout::home_key(&env.state.redis, subscriber_id);
    let mut redis = env.state.redis.conn().await.unwrap();
    let home_score: Option<f64> = redis.zscore(&key, status_id).await.unwrap();
    assert!(home_score.is_none());
}

async fn boost_missing(db: &PgPool, subscriber_id: i64, status_id: i64) -> bool {
    !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM statuses \
         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone)",
    )
    .bind(subscriber_id)
    .bind(status_id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_block_severs_pair_subscriptions_and_closes_resubscribe() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner_token = register(&env.app, "owner", "owner@example.com").await;
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let owner_collection = store::create(
        &env.state.db,
        owner_id,
        "owner collection",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    let subscriber_collection = store::create(
        &env.state.db,
        subscriber_id,
        "subscriber collection",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();

    collection_follows::subscribe(
        &env.state,
        subscriber_id,
        CollectionRef::Local(owner_collection.id),
        "yonder",
    )
    .await
    .unwrap();
    collection_follows::subscribe(
        &env.state,
        owner_id,
        CollectionRef::Local(subscriber_collection.id),
        "yonder",
    )
    .await
    .unwrap();

    social::blocks::block(&env.state, owner_id, subscriber_id)
        .await
        .unwrap();
    assert_eq!(
        collection_row_exists(&env.state.db, subscriber_id, owner_collection.id).await,
        None
    );
    assert_eq!(
        collection_row_exists(&env.state.db, owner_id, subscriber_collection.id).await,
        None
    );
    assert!(
        collection_follows::subscribe(
            &env.state,
            subscriber_id,
            CollectionRef::Local(owner_collection.id),
            "yonder",
        )
        .await
        .is_err(),
        "a blocked subscriber must not re-open the collection audience"
    );

    // Blocks close even otherwise-public collection reads in both
    // directions; without the viewer-fact gate this would remain 200.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{}", subscriber_collection.id),
        Some(&owner_token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_block_severs_tier_a_and_local_block_rejects_refollow() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "owner", "owner@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let (signer_id, signer_actor, _) = insert_remote_actor(&env.state.db, "subscriber").await;
    let collection = store::create(
        &env.state.db,
        owner_id,
        "remote tier a",
        None,
        "followers_only",
        "closed",
        false,
    )
    .await
    .unwrap();
    let collection_uri = format!("{BASE}/ap/users/owner/collections/{}", collection.id);
    let owner_actor = format!("{BASE}/ap/users/owner");
    let follow = |suffix: &str| {
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("https://remote.example/activities/follow-{suffix}"),
            "type": "Follow",
            "actor": signer_actor.clone(),
            "object": collection_uri.clone(),
            "to": [owner_actor.clone()],
        })
    };

    run_incoming(&env.state, "owner", follow("initial")).await;
    assert_eq!(
        collection_row_exists(&env.state.db, signer_id, collection.id).await,
        Some(("yonder".to_string(), true))
    );

    run_incoming(
        &env.state,
        "owner",
        json!({
            "id": "https://remote.example/activities/block-owner",
            "type": "Block",
            "actor": signer_actor.clone(),
            "object": owner_actor.clone(),
        }),
    )
    .await;
    assert_eq!(
        collection_row_exists(&env.state.db, signer_id, collection.id).await,
        None,
        "an inbound block must sever the signer's collection subscription"
    );

    // A local block in either direction is authoritative for future
    // collection Follows too: the response is a Reject and no row lands.
    social::blocks::block(&env.state, owner_id, signer_id)
        .await
        .unwrap();
    let rejects_before = local_delivery_types(&env.state.db)
        .await
        .iter()
        .filter(|kind| *kind == "Reject")
        .count();
    run_incoming(&env.state, "owner", follow("after-block")).await;
    assert_eq!(
        collection_row_exists(&env.state.db, signer_id, collection.id).await,
        None
    );
    let rejects_after = local_delivery_types(&env.state.db)
        .await
        .iter()
        .filter(|kind| *kind == "Reject")
        .count();
    assert_eq!(rejects_after, rejects_before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_block_of_remote_owner_severs_tier_a_with_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, _owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) = insert_remote_collection(&env.state.db, owner_id, "blocked").await;
    let target = CollectionRef::Remote(uri);

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "yonder")
        .await
        .unwrap();
    assert!(store::follow_for(&env.state.db, subscriber_id, &target)
        .await
        .unwrap()
        .is_some());
    let CollectionRef::Remote(target_uri) = &target else {
        unreachable!();
    };
    let pending_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE d.state = 'pending' AND a.type = 'Follow' AND a.object_id = $1",
    )
    .bind(target_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        pending_before > 0,
        "test setup requires a queued collection Follow"
    );

    social::blocks::block(&env.state, subscriber_id, owner_id)
        .await
        .unwrap();
    assert!(
        store::follow_for(&env.state.db, subscriber_id, &target)
            .await
            .unwrap()
            .is_none(),
        "the safety row must be deleted even if federation is unavailable"
    );
    assert!(
        local_delivery_types(&env.state.db)
            .await
            .iter()
            .any(|kind| kind == "Undo"),
        "severing an outbound Tier-A subscription should publish Undo(Follow)"
    );
    let pending_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE d.state = 'pending' AND a.type = 'Follow' AND a.object_id = $1",
    )
    .bind(target_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        pending_after, 0,
        "a queued Follow wire copy must not resurrect a severed subscription"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_tier_a_response_does_not_mutate_replacement_transport() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor, _) = insert_remote_actor(&env.state.db, "owner").await;
    let (_remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "stale-response").await;
    let target = CollectionRef::Remote(uri.clone());

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "yonder")
        .await
        .unwrap();
    let follow_doc: Value = sqlx::query_scalar(
        "SELECT object FROM activities WHERE local AND type = 'Follow' AND object_id = $1",
    )
    .bind(&uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    collection_follows::subscribe(&env.state, subscriber_id, target.clone(), "pull")
        .await
        .unwrap();
    assert_eq!(
        store::follow_for(&env.state.db, subscriber_id, &target)
            .await
            .unwrap()
            .map(|row| row.transport),
        Some("pull".to_string())
    );

    run_incoming(
        &env.state,
        "subscriber",
        json!({
            "id": "https://remote.example/activities/stale-reject-collection",
            "type": "Reject",
            "actor": owner_actor,
            "object": follow_doc,
        }),
    )
    .await;
    assert_eq!(
        store::follow_for(&env.state.db, subscriber_id, &target)
            .await
            .unwrap()
            .map(|row| row.transport),
        Some("pull".to_string()),
        "a stale Tier-A Reject must not delete the replacement pull subscription"
    );
}
