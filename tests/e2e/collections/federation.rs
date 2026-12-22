//! Cross-section end-to-end scenarios: HTTP API or inbox input through
//! to the observable federation result. Combines the outbound,
//! follow-tier, transition, ingest and API surfaces in single flows.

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
        ingest::InboundJob,
        jobs::ReconcileJob,
        model::CollectionRef,
        store::{self, RemoteCollectionUpsert},
    },
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobEnvelope, JobHandler, JobKind},
    posts::{self, StatusRow},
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
            "yonder-collection-federation-{}",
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

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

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

/// Post a status through the API; returns `(id, uri)`.
async fn post_status(app: &Router, token: &str, visibility: &str) -> (String, String) {
    let (code, _, entity) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({"status": "hello", "visibility": visibility})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "post failed: {entity}");
    (
        entity["id"].as_str().unwrap().to_string(),
        entity["uri"].as_str().unwrap().to_string(),
    )
}

async fn create_collection(app: &Router, token: &str, visibility: &str) -> Value {
    let (code, _, body) = request(
        app,
        "POST",
        "/api/v1/yonder/collections",
        Some(token),
        Some(json!({"title": "scenario", "visibility": visibility})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "create failed: {body}");
    body
}

async fn add_item(app: &Router, token: &str, collection: &str, status: &str) {
    let (code, _, body) = request(
        app,
        "POST",
        &format!("/api/v1/yonder/collections/{collection}/statuses/{status}"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "add failed: {body}");
}

async fn set_visibility(app: &Router, token: &str, collection: &str, visibility: &str) {
    let (code, _, body) = request(
        app,
        "PUT",
        &format!("/api/v1/yonder/collections/{collection}"),
        Some(token),
        Some(json!({"visibility": visibility})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "PUT visibility failed: {body}");
}

// ---------------------------------------------------------------------------
// Database fixtures
// ---------------------------------------------------------------------------

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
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

async fn insert_remote_collection(db: &PgPool, owner: i64, slug: &str) -> (i64, String) {
    let uri = format!("https://remote.example/collections/{slug}");
    let row = store::remote_collection_upsert(
        db,
        &RemoteCollectionUpsert {
            uri: uri.clone(),
            owner_account_id: owner,
            doc_type: "OrderedCollection".into(),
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

// ---------------------------------------------------------------------------
// Federation plumbing: deliveries, signed GETs, inbox runs, jobs
// ---------------------------------------------------------------------------

/// `(inbox_url, activity_id, object)` rows for one activity type.
async fn delivery_rows(db: &PgPool, kind: &str) -> Vec<(String, i64, Value)> {
    sqlx::query_as::<_, (String, i64, Value)>(
        "SELECT d.inbox_url, a.id, a.object FROM deliveries d \
         JOIN activities a ON a.id = d.activity_id \
         WHERE a.type = $1 ORDER BY d.inbox_url",
    )
    .bind(kind)
    .fetch_all(db)
    .await
    .unwrap()
}

struct TestSigner {
    account_id: i64,
    key_id: String,
    private_key: rsa::RsaPrivateKey,
}

async fn seed_signer(db: &PgPool, username: &str) -> TestSigner {
    let (account_id, actor_id, inbox) = insert_remote_actor(db, "remote.example", username).await;
    let key_id = format!("{actor_id}#main-key");
    let (private_key, public_key) = pubby_sdk::crypto::generate_rsa_keypair(2048).unwrap();
    let pem = pubby_sdk::crypto::export_public_key_pem(&public_key).unwrap();
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) VALUES ($1, $2, now())",
    )
    .bind(&actor_id)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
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

async fn run_incoming(state: &AppState, username: &str, raw: Value) {
    let activity_id = raw["id"].as_str().unwrap().to_string();
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,$2,$3,$4,false) ON CONFLICT (activity_id) DO NOTHING",
    )
    .bind(&activity_id)
    .bind(raw["type"].as_str().unwrap())
    .bind(raw["actor"].as_str().unwrap())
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

async fn run_reconcile(env: &Env, payload: Value) {
    ReconcileJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &payload)
        .await
        .unwrap();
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

// ---------------------------------------------------------------------------
// Scenario 1: public collection lifecycle — Create, Add, narrowing
// Remove, and no re-Add when widening again.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_collection_create_add_remove_and_no_readd_on_rewidening() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "owner", "owner@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;

    // A plain remote follower and a remote Tier-A subscriber, on
    // distinct shared inboxes.
    let (follower, _, _) = insert_remote_actor(&env.state.db, "one.example", "fan").await;
    insert_follow(&env.state.db, follower, owner_id).await;
    let (subscriber, _, _) = insert_remote_actor(&env.state.db, "two.example", "sub").await;
    let inboxes = [
        "https://one.example/inbox".to_string(),
        "https://two.example/inbox".to_string(),
    ];

    // The owner creates a public collection through the API.
    let collection = create_collection(&env.app, &token, "public").await;
    let collection_id: i64 = collection["id"].as_str().unwrap().parse().unwrap();
    store::upsert_follow(
        &env.state.db,
        subscriber,
        &CollectionRef::Local(collection_id),
        "yonder",
        true,
    )
    .await
    .unwrap();

    // The enqueued widening reconciliation publishes the Create.
    run_reconcile(
        &env,
        json!({"kind": "collection_widened", "collection_id": collection_id}),
    )
    .await;
    let creates = delivery_rows(&env.state.db, "Create").await;
    for inbox in &inboxes {
        assert!(
            creates.iter().any(|(target, _, _)| target == inbox),
            "Create missing for {inbox}: {creates:?}"
        );
    }

    // Adding a post through the API pushes the Add to the same inboxes,
    // after the Create.
    let (status_id, status_uri) = post_status(&env.app, &token, "public").await;
    add_item(
        &env.app,
        &token,
        collection["id"].as_str().unwrap(),
        &status_id,
    )
    .await;
    let adds = delivery_rows(&env.state.db, "Add").await;
    for inbox in &inboxes {
        let add = adds
            .iter()
            .find(|(target, _, _)| target == inbox)
            .unwrap_or_else(|| panic!("Add missing for {inbox}: {adds:?}"));
        assert_eq!(add.2["object"], json!(status_uri));
        let create = creates
            .iter()
            .find(|(target, _, _)| target == inbox)
            .unwrap();
        assert!(
            create.1 < add.1,
            "Create (activity {}) must precede Add (activity {}) for {inbox}",
            create.1,
            add.1
        );
    }

    // Narrowing to private sends exactly one Remove per ledger inbox.
    set_visibility(
        &env.app,
        &token,
        collection["id"].as_str().unwrap(),
        "private",
    )
    .await;
    run_reconcile(
        &env,
        json!({"kind": "collection_narrowed", "collection_id": collection_id}),
    )
    .await;
    let removes = delivery_rows(&env.state.db, "Remove").await;
    for inbox in &inboxes {
        let matching: Vec<_> = removes
            .iter()
            .filter(|(target, _, object)| target == inbox && object["object"] == json!(status_uri))
            .collect();
        assert_eq!(matching.len(), 1, "Remove for {inbox}: {removes:?}");
    }
    assert!(
        store::ledger_inboxes(&env.state.db, collection_id, None)
            .await
            .unwrap()
            .is_empty(),
        "narrowing must clear the ledger"
    );

    // Widening again re-publishes the document but never re-Adds the
    // existing item.
    set_visibility(
        &env.app,
        &token,
        collection["id"].as_str().unwrap(),
        "public",
    )
    .await;
    run_reconcile(
        &env,
        json!({"kind": "collection_widened", "collection_id": collection_id}),
    )
    .await;
    assert_eq!(
        delivery_rows(&env.state.db, "Add").await.len(),
        adds.len(),
        "widening must not re-Add existing items"
    );
    // The document is the replication artifact, but remove-time
    // delivery still needs the same ledger an Add would have written.
    let ledger = store::ledger_inboxes(&env.state.db, collection_id, None)
        .await
        .unwrap();
    for inbox in &inboxes {
        assert!(
            ledger.contains(inbox),
            "rewidening must ledger-record the document item for {inbox}: {ledger:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 2: a remote Tier-A follower of a followers-only collection
// neither receives nor dereferences a followers-only item.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier_a_followers_only_item_is_neither_delivered_nor_served() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "owner", "owner@example.com").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let signer = seed_signer(&env.state.db, "subscriber").await;
    // A followers-only collection accepts a Tier-A follow only from an
    // accepted follower of the owner.
    insert_follow(&env.state.db, signer.account_id, owner_id).await;

    let collection = create_collection(&env.app, &token, "followers_only").await;
    let collection_id: i64 = collection["id"].as_str().unwrap().parse().unwrap();
    let collection_url = format!("{BASE}/ap/users/owner/collections/{collection_id}");
    let owner_url = format!("{BASE}/ap/users/owner");

    // The remote Yonder actor follows the collection (Tier A).
    let follow = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/follow-collection",
        "type": "Follow",
        "actor": "https://remote.example/users/subscriber",
        "object": collection_url,
        "to": [owner_url],
    });
    run_incoming(&env.state, "owner", follow).await;
    let accepted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND collection_id = $2 \
           AND transport = 'yonder' AND accepted_at IS NOT NULL)",
    )
    .bind(signer.account_id)
    .bind(collection_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(accepted, "Tier-A follow must be accepted");

    // The owner adds a public post and a followers-only post.
    let collection_api_id = collection["id"].as_str().unwrap().to_string();
    let (public_id, public_uri) = post_status(&env.app, &token, "public").await;
    add_item(&env.app, &token, &collection_api_id, &public_id).await;
    let (private_id, private_uri) = post_status(&env.app, &token, "private").await;
    add_item(&env.app, &token, &collection_api_id, &private_id).await;

    // The public item is pushed to the subscriber; the followers-only
    // one produces no delivery at all.
    let adds = delivery_rows(&env.state.db, "Add").await;
    assert!(
        adds.iter()
            .any(|(_, _, object)| object["object"] == json!(public_uri)),
        "public Add missing: {adds:?}"
    );
    assert!(
        !adds
            .iter()
            .any(|(_, _, object)| object["object"] == json!(private_uri)),
        "followers-only item must never be delivered: {adds:?}"
    );

    // The signed document omits the followers-only item even for the
    // accepted Tier-A subscriber.
    let path = format!("/ap/users/owner/collections/{collection_id}");
    let (status, doc) = get_signed(&env.app, &signer, &path).await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["totalItems"], json!(1));
    let (status, page) = get_signed(&env.app, &signer, &format!("{path}?page=1")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let items = page["orderedItems"].as_array().unwrap();
    assert_eq!(items, &vec![json!(public_uri)]);
    assert!(!items.contains(&json!(private_uri)));
}

// ---------------------------------------------------------------------------
// Scenario 3: actor-transport follow of a remote collection — ordinary
// posts stay home-filtered, a verified Add boosts with the annotation,
// and a plain follower boosts nothing.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_transport_home_filtering_boost_and_plain_follower() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let subscriber_token = register(&env.app, "subscriber", "subscriber@example.com").await;
    register(&env.app, "plain", "plain@example.com").await;
    let subscriber_id = account_id(&env.state.db, "subscriber").await;
    let plain_id = account_id(&env.state.db, "plain").await;
    let (owner_id, owner_actor, _) =
        insert_remote_actor(&env.state.db, "remote.example", "owner").await;
    let (_remote_id, uri) = insert_remote_collection(&env.state.db, owner_id, "picks").await;

    // The local user follows the remote collection with actor transport.
    collection_follows::subscribe(
        &env.state,
        subscriber_id,
        CollectionRef::Remote(uri.clone()),
        "actor",
    )
    .await
    .unwrap();
    // Settle the derived owner follow through the inbound Accept.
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
    let accept = json!({
        "id": "https://remote.example/activities/accept-actor-follow",
        "type": "Accept",
        "actor": owner_actor,
        "object": follow_doc,
    });
    run_incoming(&env.state, "subscriber", accept).await;
    let collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(subscriber_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        collection_only,
        "the derived edge must stay collection-only"
    );

    // The other local user holds only a plain follow of the owner.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(plain_id)
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // The remote owner's ordinary post does not reach the subscriber's
    // home timeline.
    let status = insert_remote_status(&env.state.db, owner_id, "public", "ordinary").await;
    TimelineFanOutJob
        .run(&job_ctx(&env.state), &json!({"status_id": status.id}))
        .await
        .unwrap();
    let (code, _, home) = request(
        &env.app,
        "GET",
        "/api/v1/timelines/home",
        Some(&subscriber_token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{home}");
    assert!(
        !home
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(status.id.to_string())),
        "collection-only owner posts must stay out of home: {home}"
    );

    // A verified inbound Add creates the boost with the annotation for
    // the actor-transport subscriber — and nothing for the plain
    // follower.
    let add = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/add-ordinary",
        "type": "Add",
        "actor": owner_actor,
        "object": status.uri.as_deref().unwrap(),
        "target": uri,
    });
    run_incoming(&env.state, "subscriber", add).await;
    assert_eq!(run_inbound_jobs(&env).await, 1);

    let boost: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses \
         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
    )
    .bind(subscriber_id)
    .bind(status.id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let boost = boost.expect("the actor-transport subscriber must boost");
    let plain_boost: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses \
         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
    )
    .bind(plain_id)
    .bind(status.id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(plain_boost, None, "a plain follow never auto-boosts");

    let (code, _, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost}"),
        Some(&subscriber_token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    let collections = entity["yonder"]["collections"]
        .as_array()
        .unwrap_or_else(|| panic!("boost annotation missing: {entity}"));
    assert_eq!(collections.len(), 1);
    assert_eq!(collections[0]["uri"], json!(uri));
    assert_eq!(collections[0]["title"], json!("picks"));
}

// ---------------------------------------------------------------------------
// Scenario 4: can_collect=nobody evicts shared items, keeps private
// ones, and notifies the owner.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn can_collect_nobody_evicts_shared_keeps_private_and_notifies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author_token = register(&env.app, "author", "author@example.com").await;
    let owner_token = register(&env.app, "owner", "owner@example.com").await;
    let author_id = account_id(&env.state.db, "author").await;
    let owner_id = account_id(&env.state.db, "owner").await;

    let (status_id, _) = post_status(&env.app, &author_token, "public").await;
    let shared = create_collection(&env.app, &owner_token, "public").await;
    let private = create_collection(&env.app, &owner_token, "private").await;
    for collection in [&shared, &private] {
        add_item(
            &env.app,
            &owner_token,
            collection["id"].as_str().unwrap(),
            &status_id,
        )
        .await;
    }

    // The author retracts collection consent through the settings API.
    // Drop the widen-transition jobs the collection creates enqueued.
    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author_token),
        Some(json!({"can_collect": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["can_collect"], json!("nobody"), "{body}");

    // The enqueued reconcile lands: run it from the real queue payload.
    let jobs = drain_queue(&env, "federation").await;
    let reconcile: Vec<_> = jobs
        .into_iter()
        .filter(|job| job.kind == JobKind::CollectionReconcile)
        .collect();
    assert_eq!(reconcile.len(), 1, "reconcile enqueue missing");
    assert_eq!(reconcile[0].payload["kind"], json!("can_collect"));
    assert_eq!(reconcile[0].payload["author_id"], json!(author_id));
    ReconcileJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &reconcile[0].payload)
        .await
        .unwrap();

    let status_db_id: i64 = status_id.parse().unwrap();
    let shared_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_items WHERE collection_id = $1 AND status_id = $2",
    )
    .bind(shared["id"].as_str().unwrap().parse::<i64>().unwrap())
    .bind(status_db_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(shared_count, 0, "the shared collection must drop the item");
    let private_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_items WHERE collection_id = $1 AND status_id = $2",
    )
    .bind(private["id"].as_str().unwrap().parse::<i64>().unwrap())
    .bind(status_db_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(private_count, 1, "private collections keep the item");

    // The owner is notified once about the consent-driven removal.
    let notifications = drain_queue(&env, "notifications").await;
    assert!(
        notifications
            .iter()
            .any(|job| job.payload["type"] == "update"
                && job.payload["account_id"] == json!(owner_id)
                && job.payload["status_id"] == json!(status_db_id)),
        "owner notification missing: {notifications:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 5: feature gate off — API 404, AP route 404, inbound Add
// falls back to the unhandled-interaction recording, nothing scheduled.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_off_api_and_ap_404_and_inbound_add_is_unhandled() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(false).await else {
        return;
    };
    let token = register(&env.app, "gateuser", "gate@example.com").await;

    let (code, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&token),
        Some(json!({"title": "x", "visibility": "public"})),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // The AP document route is off too.
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::get("/ap/users/gateuser/collections/1")
                .header("accept", "application/activity+json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // An inbound Add is not routed to the collection pipeline: it lands
    // in the generic unhandled-interaction recording and nothing is
    // scheduled.
    let add = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/add-gated",
        "type": "Add",
        "actor": "https://remote.example/users/owner",
        "object": "https://remote.example/objects/1",
        "target": "https://remote.example/collections/picks",
    });
    run_incoming(&env.state, "gateuser", add).await;

    let unhandled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM interactions WHERE metadata->>'ap_type' = 'Add'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(unhandled, 1, "the Add must be recorded as unhandled");

    let federation_jobs = drain_queue(&env, "federation").await;
    assert!(
        !federation_jobs.iter().any(|job| matches!(
            job.kind,
            JobKind::CollectionInbound | JobKind::CollectionReconcile
        )),
        "no collection job may be scheduled with the gate off: {federation_jobs:?}"
    );
}
