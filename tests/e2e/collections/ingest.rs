//! Inbound collection activity, pull ingest, boost annotation and
//! remote `canCollect` reconciliation tests.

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
    activitypub::{self, incoming::FederationIncomingJob, storage::upsert_remote_actor_row},
    collections::{
        ingest::{fetch_remote_collection, InboundJob, PullRefreshJob},
        model::CollectionRef,
        store::{self, RemoteCollectionUpsert},
    },
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobEnvelope, JobHandler, JobKind},
    posts::{self, PostContext, StatusRow},
    social,
};

use super::{collection_doc, collection_page, seed_pull_owner, serve_docs, spread_items};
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
        .join(format!("yonder-collection-ingest-{}", uuid::Uuid::new_v4()))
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
) -> (StatusCode, Value) {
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
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, json)
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn insert_remote_actor(db: &PgPool, username: &str) -> (i64, String) {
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
    (id, actor_id)
}

async fn insert_remote_collection(
    db: &PgPool,
    owner: i64,
    slug: &str,
    doc_type: &str,
) -> (i64, String) {
    let uri = format!("https://remote.example/collections/{slug}");
    let row = store::remote_collection_upsert(
        db,
        &RemoteCollectionUpsert {
            uri: uri.clone(),
            owner_account_id: owner,
            doc_type: doc_type.into(),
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

async fn insert_remote_status(
    db: &PgPool,
    account_id: i64,
    visibility: &str,
    slug: &str,
) -> StatusRow {
    let uri = format!("https://remote.example/objects/{slug}");
    let id = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility, local, uri, url) \
         VALUES ($1, 'remote post', $2, false, $3, $3) RETURNING id",
    )
    .bind(account_id)
    .bind(visibility)
    .bind(&uri)
    .fetch_one(db)
    .await
    .unwrap();
    posts::load_any(db, id).await.unwrap().unwrap()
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

/// Run every queued `CollectionInbound` job. Returns how many ran.
async fn run_inbound_jobs(env: &Env) -> usize {
    let jobs = drain_queue(env, "federation").await;
    let inbound: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionInbound)
        .collect();
    let count = inbound.len();
    for job in inbound {
        InboundJob::new(env.state.ap.clone())
            .run(&job_ctx(&env.state), &job.payload)
            .await
            .unwrap();
    }
    count
}

fn add_activity(actor: &str, object: &str, target: &str, slug: &str) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("https://remote.example/activities/add-{slug}"),
        "type": "Add",
        "actor": actor,
        "object": object,
        "target": target,
    })
}

async fn boost_of(db: &PgPool, account_id: i64, target_id: i64) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT id FROM statuses \
         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
    )
    .bind(account_id)
    .bind(target_id)
    .fetch_optional(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_add_boosts_for_yonder_and_actor_subscribers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token_a = register(&env.app, "suba", "suba@example.com").await;
    register(&env.app, "subb", "subb@example.com").await;
    let token_c = register(&env.app, "subc", "subc@example.com").await;
    let sub_a = account_id(&env.state.db, "suba").await;
    let sub_b = account_id(&env.state.db, "subb").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "owner").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "picks", "OrderedCollection").await;
    sqlx::query("UPDATE remote_collections SET visibility_hint = 'followers_only' WHERE id = $1")
        .bind(remote_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let status = insert_remote_status(&env.state.db, owner_id, "public", "one").await;
    let target = CollectionRef::Remote(uri.clone());
    store::upsert_follow(&env.state.db, sub_a, &target, "yonder", true)
        .await
        .unwrap();
    store::upsert_follow(&env.state.db, sub_b, &target, "actor", true)
        .await
        .unwrap();
    // Tier-B intent only activates once the underlying owner-actor edge
    // is itself active; collection-only follows are still real follows.
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, collection_only) \
         VALUES ($1, $2, true)",
    )
    .bind(sub_b)
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let add = add_activity(&owner_actor, status.uri.as_deref().unwrap(), &uri, "one");
    run_incoming(&env.state, "suba", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    for subscriber in [sub_a, sub_b] {
        let boost = boost_of(&env.state.db, subscriber, status.id).await;
        assert!(boost.is_some(), "subscriber {subscriber} must boost");
        let refs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM status_collection_refs \
             WHERE status_id = $1 AND remote_collection_id = $2",
        )
        .bind(boost.unwrap())
        .bind(remote_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(refs, 1);
    }
    // The item itself is cached against the remote collection.
    let item: Option<i64> = sqlx::query_scalar(
        "SELECT status_id FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND remote_status_uri = $2",
    )
    .bind(remote_id)
    .bind(status.uri.as_deref().unwrap())
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(item, Some(status.id));

    // The boost entity annotates its source collection for the viewer.
    let boost = boost_of(&env.state.db, sub_a, status.id).await.unwrap();
    let (code, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&token_a),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    let collections = entity["yonder"]["collections"].as_array().unwrap();
    assert_eq!(collections.len(), 1);
    assert_eq!(collections[0]["uri"].as_str().unwrap(), uri);
    assert_eq!(collections[0]["title"].as_str().unwrap(), "picks");

    // A viewer outside the collection audience can still see the public
    // boost, but not the source-collection title or URI annotation.
    let (code, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&token_c),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    assert!(entity["yonder"].get("collections").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_annotation_disappears_after_a_pair_block() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "collectionowner").await;
    let (author_id, _author_actor) = insert_remote_actor(&env.state.db, "statusauthor").await;
    let (_remote_id, uri) = insert_remote_collection(
        &env.state.db,
        owner_id,
        "blocked-annotation",
        "OrderedCollection",
    )
    .await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let status = insert_remote_status(&env.state.db, author_id, "public", "blocked-source").await;
    let add = add_activity(
        &owner_actor,
        status.uri.as_deref().unwrap(),
        &uri,
        "blocked-source",
    );
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let boost = boost_of(&env.state.db, subscriber_id, status.id)
        .await
        .expect("subscription boost");

    let (code, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    assert!(entity["yonder"]["collections"].as_array().is_some());

    social::blocks::block(&env.state, subscriber_id, owner_id)
        .await
        .unwrap();
    let (code, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    assert!(
        entity["yonder"].get("collections").is_none(),
        "a block must revoke collection-source annotations: {entity}"
    );

    // Owner unavailability is the same revocation fact even without a
    // pairwise block. The boost itself remains visible because its
    // status author is a different account.
    social::blocks::unblock(&env.state, subscriber_id, owner_id)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (code, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    assert!(
        entity["yonder"].get("collections").is_none(),
        "a suspended collection owner must revoke source annotations: {entity}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_add_skips_plain_followers_and_nonpublic_targets() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "owner").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "picks", "OrderedCollection").await;

    // A plain owner follow never auto-boosts.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(subscriber_id)
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let public = insert_remote_status(&env.state.db, owner_id, "public", "plain").await;
    let add = add_activity(&owner_actor, public.uri.as_deref().unwrap(), &uri, "plain");
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, public.id).await,
        None
    );

    // A followers-only target cannot be boosted even with a
    // subscription — the item is still cached.
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let private = insert_remote_status(&env.state.db, owner_id, "private", "restricted").await;
    let add = add_activity(
        &owner_actor,
        private.uri.as_deref().unwrap(),
        &uri,
        "restricted",
    );
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, private.id).await,
        None
    );
    let item: Option<i64> = sqlx::query_scalar(
        "SELECT status_id FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND status_id = $2",
    )
    .bind(remote_id)
    .bind(private.id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(item, Some(private.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_add_from_non_owner_or_unknown_collection_not_applied() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "owner").await;
    let (_other_id, other_actor) = insert_remote_actor(&env.state.db, "other").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "picks", "OrderedCollection").await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let status = insert_remote_status(&env.state.db, owner_id, "public", "spoofed").await;
    let status_uri = status.uri.clone().unwrap();

    // A non-owner's Add never enters the collection pipeline.
    let add = add_activity(&other_actor, &status_uri, &uri, "spoofed");
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 0);

    // Neither does an Add for an unknown collection.
    let add = add_activity(
        &owner_actor,
        &status_uri,
        "https://remote.example/collections/unknown",
        "unknown",
    );
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 0);

    let items: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM remote_collection_items WHERE remote_collection_id = $1",
    )
    .bind(remote_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(items, 0);
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, status.id).await,
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_push_items_obey_collection_and_author_caps() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "capsub", "capsub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "capsub").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "capowner").await;

    // Per-author cap: one hundred cached rows may all point at the same
    // already-materialized status; uniqueness is on the item URI.
    let (author_capped_id, author_capped_uri) = insert_remote_collection(
        &env.state.db,
        owner_id,
        "author-capped",
        "OrderedCollection",
    )
    .await;
    let existing = insert_remote_status(&env.state.db, owner_id, "public", "cap-existing").await;
    sqlx::query(
        "INSERT INTO remote_collection_items \
             (remote_collection_id, status_id, remote_status_uri, position) \
         SELECT $1, $2, format('https://remote.example/items/author-%s', g), g \
         FROM generate_series(1, 100) g",
    )
    .bind(author_capped_id)
    .bind(existing.id)
    .execute(&env.state.db)
    .await
    .unwrap();
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(author_capped_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let rejected = insert_remote_status(&env.state.db, owner_id, "public", "cap-rejected").await;
    let add = add_activity(
        &owner_actor,
        rejected.uri.as_deref().unwrap(),
        &author_capped_uri,
        "author-capped",
    );
    run_incoming(&env.state, "capsub", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND remote_status_uri = $2)",
    )
    .bind(author_capped_id)
    .bind(rejected.uri.as_deref().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!present);
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, rejected.id).await,
        None
    );

    // Total-collection cap: rows without a materialized status still
    // count, since they consume cache space exactly like resolved rows.
    let (full_id, full_uri) =
        insert_remote_collection(&env.state.db, owner_id, "full", "OrderedCollection").await;
    sqlx::query(
        "INSERT INTO remote_collection_items \
             (remote_collection_id, status_id, remote_status_uri, position) \
         SELECT $1, NULL, format('https://remote.example/items/full-%s', g), g \
         FROM generate_series(1, 200) g",
    )
    .bind(full_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let overflow = insert_remote_status(&env.state.db, owner_id, "public", "cap-overflow").await;
    let add = add_activity(
        &owner_actor,
        overflow.uri.as_deref().unwrap(),
        &full_uri,
        "collection-capped",
    );
    run_incoming(&env.state, "capsub", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM remote_collection_items WHERE remote_collection_id = $1",
    )
    .bind(full_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(count, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_collection_update_creates_no_boost() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "owner").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "picks", "OrderedCollection").await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let status = insert_remote_status(&env.state.db, owner_id, "public", "preseed").await;

    let update = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/update-picks",
        "type": "Update",
        "actor": owner_actor,
        "object": {
            "id": uri.clone(),
            "type": "OrderedCollection",
            "attributedTo": owner_actor,
            "name": "Renamed picks",
            "collectionVisibility": "followers_only",
            "totalItems": 1,
        },
    });
    run_incoming(&env.state, "subscriber", update).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    let title: Option<String> =
        sqlx::query_scalar("SELECT title FROM remote_collections WHERE id = $1")
            .bind(remote_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("Renamed picks"));
    let visibility_hint: String =
        sqlx::query_scalar("SELECT visibility_hint FROM remote_collections WHERE id = $1")
            .bind(remote_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(visibility_hint, "followers_only");
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, status.id).await,
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_author_remove_withdraws_local_item_non_author_ignored() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "owner", "owner@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let (author_id, author_actor) = insert_remote_actor(&env.state.db, "author").await;
    let (_other_id, other_actor) = insert_remote_actor(&env.state.db, "other").await;
    let collection = store::create(
        &env.state.db,
        owner_id,
        "shared",
        None,
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    let status = insert_remote_status(&env.state.db, author_id, "public", "collected").await;
    store::add_item(&env.state.db, collection.id, status.id, owner_id)
        .await
        .unwrap();
    let collection_url = format!("{BASE}/ap/users/owner/collections/{}", collection.id);
    let remove = |actor: &str, slug: &str| {
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("https://remote.example/activities/remove-{slug}"),
            "type": "Remove",
            "actor": actor,
            "object": status.uri.as_deref().unwrap(),
            "target": collection_url,
        })
    };

    // A non-author's Remove is routed but ignored.
    run_incoming(&env.state, "owner", remove(&other_actor, "other")).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    assert!(
        store::get_item(&env.state.db, collection.id, status.id)
            .await
            .unwrap()
            .is_some(),
        "non-author withdrawal must be ignored"
    );

    // The author's own Remove withdraws the item.
    run_incoming(&env.state, "owner", remove(&author_actor, "author")).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    assert!(
        store::get_item(&env.state.db, collection.id, status.id)
            .await
            .unwrap()
            .is_none(),
        "author withdrawal must remove the item"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_ingest_walks_pages_within_caps_and_skips_unchanged_hash() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    // 3 pages of 90 items — 270 candidates, capped at 200.
    let base = serve_docs(|base| {
        vec![
            ("/collections/picks", collection_doc(base, 270)),
            (
                "/collections/picks/pages/1",
                collection_page(base, 1, spread_items(0, 90), true),
            ),
            (
                "/collections/picks/pages/2",
                collection_page(base, 2, spread_items(90, 90), true),
            ),
            (
                "/collections/picks/pages/3",
                collection_page(base, 3, spread_items(180, 90), false),
            ),
        ]
    })
    .await;
    seed_pull_owner(&env.state.db, &base).await;
    let ap = env.state.ap.clone().unwrap();
    let uri = format!("{base}/collections/picks");

    let row = fetch_remote_collection(&ap, None, &uri).await.unwrap();
    assert_eq!(row.title.as_deref(), Some("Picks"));
    assert_eq!(row.total_items, Some(270));
    let items = store::remote_items(&env.state.db, row.id).await.unwrap();
    assert_eq!(items.len(), 200, "the 200-item cap must fire");
    assert!(row.remote_hash.is_some());
    // Every item is unknown — each got a fetch job.
    let fetches = drain_queue(&env, "remote_status").await;
    assert_eq!(fetches.len(), 200);
    assert!(items.iter().all(|item| item.status_id.is_none()));

    // A refetch of an unchanged document neither replaces items nor
    // re-enqueues fetches.
    sqlx::query(
        "DELETE FROM remote_collection_items WHERE remote_collection_id = $1 AND position < 5",
    )
    .bind(row.id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let row = fetch_remote_collection(&ap, None, &uri).await.unwrap();
    let items = store::remote_items(&env.state.db, row.id).await.unwrap();
    assert_eq!(
        items.len(),
        195,
        "unchanged hash must skip the item replacement"
    );
    assert!(
        row.fetched_at.is_some(),
        "the upsert still stamps the fetch"
    );
    let fetches = drain_queue(&env, "remote_status").await;
    assert!(fetches.is_empty(), "unchanged hash must skip the fan-out");

    // A `first` link may use the valid object-with-id form rather
    // than a bare URI string; it must still dereference the page.
    let object_first = serve_docs(|base| {
        let mut doc = collection_doc(base, 1);
        doc["first"] = json!({"id": format!("{base}/collections/picks/pages/1")});
        vec![
            ("/collections/picks", doc),
            (
                "/collections/picks/pages/1",
                collection_page(base, 1, spread_items(0, 1), false),
            ),
        ]
    })
    .await;
    seed_pull_owner(&env.state.db, &object_first).await;
    let row = fetch_remote_collection(&ap, None, &format!("{object_first}/collections/picks"))
        .await
        .unwrap();
    let items = store::remote_items(&env.state.db, row.id).await.unwrap();
    assert_eq!(items.len(), 1, "object-form first link was not followed");
    drain_queue(&env, "remote_status").await;

    // A document on one origin cannot make the pull walk dereference
    // pages on another origin; page links are part of the same trust root.
    let foreign_page = serve_docs(|base| {
        let mut doc = collection_doc(base, 1);
        doc["first"] = json!("https://evil.example/collections/picks/pages/1");
        vec![("/collections/picks", doc)]
    })
    .await;
    seed_pull_owner(&env.state.db, &foreign_page).await;
    assert!(
        fetch_remote_collection(&ap, None, &format!("{foreign_page}/collections/picks"))
            .await
            .is_err()
    );

    // An off-origin or non-public document is refused.
    let evil = serve_docs(|base| {
        let mut doc = collection_doc(base, 0);
        doc["attributedTo"] = json!("https://elsewhere.example/users/owner");
        vec![("/collections/evil", doc)]
    })
    .await;
    assert!(
        fetch_remote_collection(&ap, None, &format!("{evil}/collections/evil"))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_item_references_match_status_url_forms() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "urlowner").await;
    let status = insert_remote_status(&env.state.db, owner_id, "public", "url-form").await;
    let canonical_uri = status.uri.clone().unwrap();
    let web_url = "https://remote.example/@urlowner/12345".to_string();
    sqlx::query("UPDATE statuses SET url = $1 WHERE id = $2")
        .bind(&web_url)
        .bind(status.id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Pull documents can carry the web URL rather than the canonical
    // object id (Pixelfed does this in collection item lists).
    let base = serve_docs(|base| {
        let mut page = collection_page(base, 1, vec![web_url.clone()], false);
        page["orderedItems"] = json!([web_url.clone()]);
        vec![
            ("/collections/picks", collection_doc(base, 1)),
            ("/collections/picks/pages/1", page),
        ]
    })
    .await;
    seed_pull_owner(&env.state.db, &base).await;
    let ap = env.state.ap.clone().unwrap();
    let pulled = fetch_remote_collection(&ap, None, &format!("{base}/collections/picks"))
        .await
        .unwrap();
    let items = store::remote_items(&env.state.db, pulled.id).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status_id, Some(status.id));
    assert!(
        drain_queue(&env, "remote_status").await.is_empty(),
        "a URL-form hit must not enqueue a redundant remote fetch"
    );

    // The same alternate reference form is accepted for pushed Add and
    // later Remove activities.
    let (remote_id, collection_uri) =
        insert_remote_collection(&env.state.db, owner_id, "pushed-urls", "OrderedCollection").await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let add = add_activity(&owner_actor, &web_url, &collection_uri, "url-form");
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let stored_uri: String = sqlx::query_scalar(
        "SELECT remote_status_uri FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND status_id = $2",
    )
    .bind(remote_id)
    .bind(status.id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(stored_uri, web_url);
    assert!(
        boost_of(&env.state.db, subscriber_id, status.id)
            .await
            .is_some(),
        "the resolved status should still drive the subscription boost"
    );

    let remove = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/remove-url-form",
        "type": "Remove",
        "actor": owner_actor,
        "object": canonical_uri,
        "target": collection_uri,
    });
    run_incoming(&env.state, "subscriber", remove).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let item_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND status_id = $2)",
    )
    .bind(remote_id)
    .bind(status.id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !item_exists,
        "the canonical-id Remove must match the item stored under its URL form"
    );
    assert_ne!(canonical_uri, stored_uri);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_update_inline_items_materialize_and_boost_folded_adds() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "foldowner").await;
    let (remote_id, collection_uri) =
        insert_remote_collection(&env.state.db, owner_id, "folded", "OrderedCollection").await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();

    let mut item_uris = Vec::new();
    let mut status_ids = Vec::new();
    for index in 0..12 {
        let status = insert_remote_status(
            &env.state.db,
            owner_id,
            "public",
            &format!("folded-{index}"),
        )
        .await;
        item_uris.push(status.uri.clone().unwrap());
        status_ids.push(status.id);
    }

    run_incoming(
        &env.state,
        "subscriber",
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": "https://remote.example/activities/update-folded-collection",
            "type": "Update",
            "actor": owner_actor,
            "object": {
                "id": collection_uri,
                "type": "OrderedCollection",
                "attributedTo": owner_actor,
                "name": "Folded adds",
                "to": [pubby_sdk::AS_PUBLIC],
                "totalItems": 12,
                "orderedItems": item_uris.clone(),
            },
        }),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    let items = store::remote_items(&env.state.db, remote_id).await.unwrap();
    assert_eq!(items.len(), 12);
    assert!(items.iter().all(|item| item.status_id.is_some()));
    let boosted: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT reblog_of_id) FROM statuses          WHERE account_id = $1 AND reblog_of_id = ANY($2) AND NOT tombstone",
    )
    .bind(subscriber_id)
    .bind(&status_ids)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosted, 12);
    let annotated: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM status_collection_refs scr          JOIN statuses boost ON boost.id = scr.status_id          WHERE boost.account_id = $1 AND scr.remote_collection_id = $2",
    )
    .bind(subscriber_id)
    .bind(remote_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(annotated, 12);

    // Replaying the same membership with new metadata must not reflood
    // subscriber home timelines; only previously unseen materializations boost.
    run_incoming(
        &env.state,
        "subscriber",
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": "https://remote.example/activities/update-folded-collection-metadata",
            "type": "Update",
            "actor": owner_actor,
            "object": {
                "id": collection_uri,
                "type": "OrderedCollection",
                "attributedTo": owner_actor,
                "name": "Folded adds renamed",
                "to": [pubby_sdk::AS_PUBLIC],
                "totalItems": 12,
                "orderedItems": item_uris,
            },
        }),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let boosted_after_replay: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT reblog_of_id) FROM statuses          WHERE account_id = $1 AND reblog_of_id = ANY($2) AND NOT tombstone",
    )
    .bind(subscriber_id)
    .bind(&status_ids)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosted_after_replay, 12);
    let row = store::get_by_uri(&env.state.db, &collection_uri)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.title.as_deref(), Some("Folded adds renamed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_update_retries_until_inline_items_materialize() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "retrysub", "retrysub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "retrysub").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "retryowner").await;
    let (remote_id, collection_uri) =
        insert_remote_collection(&env.state.db, owner_id, "retry-picks", "OrderedCollection").await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let item_uri = "https://remote.example/objects/late";

    run_incoming(
        &env.state,
        "retrysub",
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": "https://remote.example/activities/update-retry-picks",
            "type": "Update",
            "actor": owner_actor,
            "object": {
                "id": collection_uri,
                "type": "OrderedCollection",
                "attributedTo": owner_actor,
                "name": "Retry picks",
                "to": [pubby_sdk::AS_PUBLIC],
                "totalItems": 1,
                "orderedItems": [item_uri],
            },
        }),
    )
    .await;
    let jobs = drain_queue(&env, "federation").await;
    let inbound: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionInbound)
        .collect();
    assert_eq!(inbound.len(), 1);
    let first = InboundJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &inbound[0].payload)
        .await;
    assert!(
        first.is_err(),
        "an unresolved inline item must keep the job retryable"
    );
    let cached_status: Option<i64> = sqlx::query_scalar(
        "SELECT status_id FROM remote_collection_items          WHERE remote_collection_id = $1 AND remote_status_uri = $2",
    )
    .bind(remote_id)
    .bind(item_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(cached_status, None, "the item row itself is committed");

    // Once the fetch has landed, retrying the same job payload links the
    // committed row and emits the subscriber boost exactly then.
    let late = insert_remote_status(&env.state.db, owner_id, "public", "late").await;
    InboundJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &inbound[0].payload)
        .await
        .unwrap();
    let linked_status: Option<i64> = sqlx::query_scalar(
        "SELECT status_id FROM remote_collection_items          WHERE remote_collection_id = $1 AND remote_status_uri = $2",
    )
    .bind(remote_id)
    .bind(item_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(linked_status, Some(late.id));
    assert!(boost_of(&env.state.db, subscriber_id, late.id)
        .await
        .is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_refresh_job_refreshes_stale_collections() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "subscriber", "subscriber@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let base = serve_docs(|base| {
        vec![
            ("/collections/picks", collection_doc(base, 3)),
            (
                "/collections/picks/pages/1",
                collection_page(base, 1, spread_items(0, 3), false),
            ),
        ]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let uri = format!("{base}/collections/picks");
    let row = store::remote_collection_upsert(
        &env.state.db,
        &RemoteCollectionUpsert {
            uri: uri.clone(),
            owner_account_id: owner_id,
            doc_type: "OrderedCollection".into(),
            title: Some("picks".into()),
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
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "pull",
        true,
    )
    .await
    .unwrap();

    // Fresh rows are not refreshed.
    let handler = PullRefreshJob::new(env.state.ap.clone());
    handler.run(&job_ctx(&env.state), &json!({})).await.unwrap();
    let sweep_jobs = drain_queue(&env, "cleanup").await;
    assert!(
        !sweep_jobs
            .iter()
            .any(|job| job.kind == JobKind::CollectionPullRefresh),
        "a fresh collection must not be re-fetched"
    );

    // Stale rows fan out one per-collection refresh, which materializes.
    sqlx::query(
        "UPDATE remote_collections SET fetched_at = now() - interval '25 hours' WHERE id = $1",
    )
    .bind(row.id)
    .execute(&env.state.db)
    .await
    .unwrap();
    handler.run(&job_ctx(&env.state), &json!({})).await.unwrap();
    let sweep_jobs = drain_queue(&env, "cleanup").await;
    let refresh: Vec<_> = sweep_jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionPullRefresh)
        .collect();
    assert_eq!(refresh.len(), 1);
    handler
        .run(&job_ctx(&env.state), &refresh[0].payload)
        .await
        .unwrap();
    let items = store::remote_items(&env.state.db, row.id).await.unwrap();
    assert_eq!(items.len(), 3);

    // Pull refreshes never create boosts.
    let boosts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses WHERE account_id = $1 AND reblog_of_id IS NOT NULL",
    )
    .bind(subscriber_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stricter_remote_can_collect_enqueues_reconcile() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let actor_id = "https://remote.example/users/picky";
    let followers = format!("{actor_id}/followers");
    let dispatcher = yonder::jobs::Dispatcher::new(&env.state.redis, &env.state.config().jobs);
    let doc = |policy: Value| {
        json!({
            "id": actor_id,
            "type": "Person",
            "preferredUsername": "picky",
            "inbox": format!("{actor_id}/inbox"),
            "followers": followers,
            "interactionPolicy": {"canCollect": policy},
        })
    };

    // Public automatic approval maps to `everyone` — no reconcile.
    upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &doc(json!({"automaticApproval": ["https://www.w3.org/ns/activitystreams#Public"]})),
        &dispatcher,
    )
    .await
    .unwrap();
    let account: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(actor_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(policy, "everyone");
    let jobs = drain_queue(&env, "federation").await;
    assert!(
        !jobs
            .iter()
            .any(|job| job.kind == JobKind::CollectionReconcile),
        "no tightening yet"
    );

    // Tightening to followers-only consent enqueues the reconcile.
    upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &doc(json!({"automaticApproval": [followers.clone()]})),
        &dispatcher,
    )
    .await
    .unwrap();
    let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(policy, "followers");
    let jobs = drain_queue(&env, "federation").await;
    let reconcile: Vec<_> = jobs
        .iter()
        .filter(|job| job.kind == JobKind::CollectionReconcile)
        .collect();
    assert_eq!(reconcile.len(), 1, "tightening must enqueue the reconcile");
    assert_eq!(
        reconcile[0].payload,
        json!({"kind": "can_collect", "author_id": account})
    );

    // manualApproval-only maps to `nobody` — again a tightening.
    upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &doc(json!({"manualApproval": ["https://www.w3.org/ns/activitystreams#Public"]})),
        &dispatcher,
    )
    .await
    .unwrap();
    let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(policy, "nobody");

    // A document without the key leaves the column unchanged.
    let mut bare =
        doc(json!({"automaticApproval": ["https://www.w3.org/ns/activitystreams#Public"]}));
    bare.as_object_mut().unwrap().remove("interactionPolicy");
    upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &bare,
        &dispatcher,
    )
    .await
    .unwrap();
    let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(policy, "nobody", "absent key must not reset the column");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_collection_update_cannot_hijack_owner_and_actor_objects_work() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "inboxuser", "inboxuser@example.com").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "realowner").await;
    let (_attacker_id, attacker_actor) = insert_remote_actor(&env.state.db, "attacker").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "owned", "OrderedCollection").await;

    // Same-origin is necessary but not sufficient: an existing cached
    // row remains owned by its stored owner, even when the attacking
    // document is self-consistent. The object-shaped actor also covers
    // the valid ActivityStreams form job handlers must normalize.
    let hostile = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/update-hijack",
        "type": "Update",
        "actor": {"id": attacker_actor},
        "object": {
            "id": uri.clone(),
            "type": "OrderedCollection",
            "attributedTo": attacker_actor,
            "name": "Hijacked",
        },
    });
    run_incoming(&env.state, "inboxuser", hostile).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let row = store::get_by_uri(&env.state.db, &uri)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.owner_account_id, owner_id);
    assert_eq!(row.title.as_deref(), Some("owned"));

    // A legitimate object-shaped actor is accepted and applied.
    let legitimate = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/update-legitimate",
        "type": "Update",
        "actor": {"id": owner_actor},
        "object": {
            "id": uri,
            "type": "OrderedCollection",
            "attributedTo": owner_actor,
            "name": "Legitimately renamed",
        },
    });
    run_incoming(&env.state, "inboxuser", legitimate).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    let title: Option<String> =
        sqlx::query_scalar("SELECT title FROM remote_collections WHERE id = $1")
            .bind(remote_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("Legitimately renamed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_bare_delete_uses_cached_owner_and_type() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "deleteinbox", "deleteinbox@example.com").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "delowner").await;
    let (_remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "gone", "OrderedCollection").await;
    let delete = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/delete-bare-collection",
        "type": "Delete",
        "actor": owner_actor,
        "object": uri.clone(),
    });
    run_incoming(&env.state, "deleteinbox", delete).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    assert!(store::get_by_uri(&env.state.db, &uri)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postcollection_lifecycle_is_ignored_while_pixelfed_push_is_disabled() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "pixelowner").await;
    let (remote_id, uri) =
        insert_remote_collection(&env.state.db, owner_id, "pix", "PostCollection").await;
    let update = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/update-postcollection",
        "type": "Update",
        "actor": owner_actor,
        "object": {
            "id": uri.clone(),
            "type": "PostCollection",
            "attributedTo": owner_actor,
            "name": "Pixelfed rename",
        },
    });
    run_incoming(&env.state, "pixelowner", update).await;
    assert_eq!(
        run_inbound_jobs(&env).await,
        0,
        "the push gate must leave Pixelfed lifecycle activities unclaimed"
    );
    let title: Option<String> =
        sqlx::query_scalar("SELECT title FROM remote_collections WHERE id = $1")
            .bind(remote_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("pix"));
}

fn inline_update(
    id: &str,
    owner_actor: &str,
    collection_uri: &str,
    updated: &str,
    items: &[&str],
) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": id,
        "type": "Update",
        "actor": owner_actor,
        "object": {
            "id": collection_uri,
            "type": "OrderedCollection",
            "attributedTo": owner_actor,
            "name": "Picks",
            "updated": updated,
            "to": [pubby_sdk::AS_PUBLIC],
            "totalItems": items.len(),
            "orderedItems": items,
        },
    })
}

async fn collection_item_uris(db: &PgPool, remote_id: i64) -> Vec<String> {
    store::remote_items(db, remote_id)
        .await
        .unwrap()
        .into_iter()
        .map(|item| item.remote_status_uri)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_cached_backlog_is_not_boosted_by_a_later_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "backlogsub", "backlogsub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "backlogsub").await;
    let backlog_item = "https://remote.example/objects/backlog-1";
    let base = serve_docs(|base| {
        vec![(
            "/collections/backlog",
            json!({
                "@context": "https://www.w3.org/ns/activitystreams",
                "id": format!("{base}/collections/backlog"),
                "type": "OrderedCollection",
                "attributedTo": format!("{base}/users/owner"),
                "name": "Backlog",
                "updated": "2026-01-01T00:00:00Z",
                "to": [pubby_sdk::AS_PUBLIC],
                "totalItems": 1,
                "orderedItems": [backlog_item],
            }),
        )]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let owner_actor = format!("{base}/users/owner");
    let uri = format!("{base}/collections/backlog");
    let ap = env.state.ap.clone().unwrap();
    // Pull while the backlog item is still unknown, as a new subscription does.
    let row = fetch_remote_collection(&ap, None, &uri).await.unwrap();
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let backlog = insert_remote_status(&env.state.db, owner_id, "public", "backlog-1").await;

    run_incoming(
        &env.state,
        "backlogsub",
        inline_update(
            "https://remote.example/activities/update-backlog",
            &owner_actor,
            &uri,
            "2026-02-01T00:00:00Z",
            &[backlog_item],
        ),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    assert_eq!(
        store::remote_items(&env.state.db, row.id).await.unwrap()[0].status_id,
        Some(backlog.id),
    );
    assert_eq!(
        boost_of(&env.state.db, subscriber_id, backlog.id).await,
        None,
        "backlog already cached by a pull must not boost on a later update"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_retry_does_not_resurrect_a_removed_item() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "removesub", "removesub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "removesub").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "removeowner").await;
    let (remote_id, collection_uri) = insert_remote_collection(
        &env.state.db,
        owner_id,
        "removed-picks",
        "OrderedCollection",
    )
    .await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let kept = insert_remote_status(&env.state.db, owner_id, "public", "kept").await;
    let kept_uri = kept.uri.clone().unwrap();
    let late_uri = "https://remote.example/objects/late-removed";

    run_incoming(
        &env.state,
        "removesub",
        inline_update(
            "https://remote.example/activities/update-removed-picks",
            &owner_actor,
            &collection_uri,
            "2026-03-01T00:00:00Z",
            &[&kept_uri, late_uri],
        ),
    )
    .await;
    let jobs = drain_queue(&env, "federation").await;
    let inbound: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionInbound)
        .collect();
    assert_eq!(inbound.len(), 1);
    let ctx = job_ctx(&env.state);
    let ap = env.state.ap.clone();
    assert!(InboundJob::new(ap.clone())
        .run(&ctx, &inbound[0].payload)
        .await
        .is_err());
    assert!(
        boost_of(&env.state.db, subscriber_id, kept.id)
            .await
            .is_some(),
        "the resolved pending item boosts on the first attempt"
    );

    // The owner withdraws the still-unresolved item before the retry runs.
    run_incoming(
        &env.state,
        "removesub",
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": "https://remote.example/activities/remove-late",
            "type": "Remove",
            "actor": owner_actor,
            "object": late_uri,
            "target": collection_uri,
        }),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    InboundJob::new(ap.clone())
        .run(&ctx, &inbound[0].payload)
        .await
        .unwrap();
    assert_eq!(
        collection_item_uris(&env.state.db, remote_id).await,
        vec![kept_uri.clone()],
        "a retry of the applied revision must not re-add the removed item"
    );

    let late = insert_remote_status(&env.state.db, owner_id, "public", "late-removed").await;
    InboundJob::new(ap)
        .run(&ctx, &inbound[0].payload)
        .await
        .unwrap();
    assert_eq!(boost_of(&env.state.db, subscriber_id, late.id).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_inline_update_cannot_roll_back_membership() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "stalesub", "stalesub@example.com").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "staleowner").await;
    let (remote_id, collection_uri) =
        insert_remote_collection(&env.state.db, owner_id, "stale-picks", "OrderedCollection").await;
    let newer = "https://remote.example/objects/newer";
    let older = "https://remote.example/objects/older";

    run_incoming(
        &env.state,
        "stalesub",
        inline_update(
            "https://remote.example/activities/update-stale-newer",
            &owner_actor,
            &collection_uri,
            "2026-03-02T00:00:00Z",
            &[newer],
        ),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);
    run_incoming(
        &env.state,
        "stalesub",
        inline_update(
            "https://remote.example/activities/update-stale-older",
            &owner_actor,
            &collection_uri,
            "2026-03-01T00:00:00Z",
            &[older],
        ),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    assert_eq!(
        collection_item_uris(&env.state.db, remote_id).await,
        vec![newer.to_string()],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_items_without_subscribers_enqueue_no_status_fetch() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "lonelysub", "lonelysub@example.com").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "lonelyowner").await;
    let (remote_id, collection_uri) =
        insert_remote_collection(&env.state.db, owner_id, "unfollowed", "OrderedCollection").await;
    let item = "https://remote.example/objects/unfollowed-1";

    run_incoming(
        &env.state,
        "lonelysub",
        inline_update(
            "https://remote.example/activities/update-unfollowed",
            &owner_actor,
            &collection_uri,
            "2026-04-01T00:00:00Z",
            &[item],
        ),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    assert_eq!(
        collection_item_uris(&env.state.db, remote_id).await,
        vec![item.to_string()],
    );
    assert!(drain_queue(&env, "remote_status").await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_items_fetch_for_pull_followers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "pullsub", "pullsub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "pullsub").await;
    let (owner_id, owner_actor) = insert_remote_actor(&env.state.db, "pullfollow").await;
    let (remote_id, collection_uri) = insert_remote_collection(
        &env.state.db,
        owner_id,
        "pull-followed",
        "OrderedCollection",
    )
    .await;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "pull",
        true,
    )
    .await
    .unwrap();
    let item = "https://remote.example/objects/pull-followed-1";

    run_incoming(
        &env.state,
        "pullsub",
        inline_update(
            "https://remote.example/activities/update-pull-followed",
            &owner_actor,
            &collection_uri,
            "2026-05-01T00:00:00Z",
            &[item],
        ),
    )
    .await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    assert_eq!(
        collection_item_uris(&env.state.db, remote_id).await,
        vec![item.to_string()],
    );
    let fetches = drain_queue(&env, "remote_status").await;
    assert_eq!(
        fetches.len(),
        1,
        "a pull follower is local interest: the unknown item is fetched"
    );
    let boosts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses \
         WHERE account_id = $1 AND reblog_of_id IS NOT NULL",
    )
    .bind(subscriber_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosts, 0, "a pull follower never boosts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_refresh_settles_pending_boosts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    register(&env.app, "settlesub", "settlesub@example.com").await;
    let subscriber_id = account_id(&env.state.db, "settlesub").await;
    let backlog_item = "https://remote.example/objects/settle-backlog";
    let late_item = "https://remote.example/objects/settle-late";
    let base = serve_docs(|base| {
        vec![(
            "/collections/picks",
            json!({
                "@context": "https://www.w3.org/ns/activitystreams",
                "id": format!("{base}/collections/picks"),
                "type": "OrderedCollection",
                "attributedTo": format!("{base}/users/owner"),
                "name": "Picks",
                "updated": "2026-06-01T00:00:00Z",
                "to": [pubby_sdk::AS_PUBLIC],
                "totalItems": 2,
                "orderedItems": [backlog_item, late_item],
            }),
        )]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let owner_actor = format!("{base}/users/owner");
    let collection_uri = format!("{base}/collections/picks");
    // Cache the row without a pull so the pushed update below introduces
    // both items as new membership.
    let remote_id = store::remote_collection_upsert(
        &env.state.db,
        &RemoteCollectionUpsert {
            uri: collection_uri.clone(),
            owner_account_id: owner_id,
            doc_type: "OrderedCollection".into(),
            title: Some("Picks".into()),
            summary: None,
            sensitive: false,
            visibility_hint: "public".into(),
            total_items: Some(2),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap()
    .id;
    store::upsert_follow(
        &env.state.db,
        subscriber_id,
        &CollectionRef::Remote(collection_uri.clone()),
        "yonder",
        true,
    )
    .await
    .unwrap();
    let backlog = insert_remote_status(&env.state.db, owner_id, "public", "settle-backlog").await;

    run_incoming(
        &env.state,
        "settlesub",
        inline_update(
            &format!("{base}/activities/update-settle"),
            &owner_actor,
            &collection_uri,
            "2026-06-02T00:00:00Z",
            &[backlog_item, late_item],
        ),
    )
    .await;
    let jobs = drain_queue(&env, "federation").await;
    let inbound: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionInbound)
        .collect();
    assert_eq!(inbound.len(), 1);
    let ctx = job_ctx(&env.state);
    let ap = env.state.ap.clone().unwrap();
    assert!(InboundJob::new(env.state.ap.clone())
        .run(&ctx, &inbound[0].payload)
        .await
        .is_err());
    assert!(
        boost_of(&env.state.db, subscriber_id, backlog.id)
            .await
            .is_some(),
        "the resolved pending item boosts at push time"
    );

    // The pull document carries the same membership, so the refresh takes
    // the unchanged-hash path: heal the late item, then settle its boost.
    let late = insert_remote_status(&env.state.db, owner_id, "public", "settle-late").await;
    let post_ctx = PostContext::new(&env.state);
    fetch_remote_collection(&ap, Some(&post_ctx), &collection_uri)
        .await
        .unwrap();
    assert!(
        boost_of(&env.state.db, subscriber_id, late.id)
            .await
            .is_some(),
        "the pending boost lands on the next pull refresh"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND boost_pending",
    )
    .bind(remote_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(pending, 0);
}
