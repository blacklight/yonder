//! Remote thread-context fetch ("lazy thread expansion") e2e tests —
//! a mock remote AP server on loopback serves status objects with
//! `inReplyTo` chains and `replies` collections;
//! `POST /api/v1/statuses/{id}/fetch_remote_context` must walk them
//! and materialize the thread through the normal ingest path.
//!
//! Skipped when no container runtime is reachable (same heuristic as
//! `tests/db.rs`).

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    extract::RawQuery,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::Dispatcher,
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env() -> Option<Env> {
    test_env_with_config(|_| {}).await
}

async fn test_env_with_config(configure: impl FnOnce(&mut Config)) -> Option<Env> {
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
        &mut config.rate_limit.timeline,
        &mut config.rate_limit.remote_context,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.remote_context.quick_budget_ms = 30_000;
    configure(&mut config);
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-rs-{}", uuid::Uuid::new_v4()))
        .display()
        .to_string();

    let dispatcher = Dispatcher::new(&redis_handle, &config.jobs);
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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn register(app: &Router, username: &str, email: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username, "email": email,
                        "password": "hunter2-password", "agreement": true, "locale": "en",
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
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    (status, headers, body)
}

/// A mock remote instance: serves the JSON documents `docs` maps
/// (`/objects/leaf`, `/replies/leaf`, …) on an ephemeral loopback
/// port for the lifetime of the test. Returns the base URL.
async fn serve_docs(build: impl FnOnce(&str) -> Vec<(&'static str, Value)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, doc) in build(&base) {
        app = app.route(
            path,
            get(move || {
                let doc = doc.clone();
                async move { Json(doc) }
            }),
        );
    }
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn serve_docs_lemmy_negotiation(
    build: impl FnOnce(&str) -> Vec<(&'static str, Value)>,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, doc) in build(&base) {
        app = app.route(
            path,
            get(move |headers: HeaderMap| {
                let doc = doc.clone();
                async move {
                    let accept = headers
                        .get(axum::http::header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    if accept == "application/activity+json" {
                        Json(doc).into_response()
                    } else {
                        Response::builder()
                            .header("content-type", "text/html; charset=utf-8")
                            .body(Body::from("<!doctype html><title>Lemmy</title>"))
                            .unwrap()
                    }
                }
            }),
        );
    }
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A raw-response route, rebuilt per request so closures can carry
/// per-call state. Receives the request's raw query string.
type RawRoute = Arc<dyn Fn(Option<String>) -> Response + Send + Sync>;

/// A mock remote instance serving raw responses (error statuses,
/// redirects, malformed bodies) for negative-path REST tests.
async fn serve_raw(build: impl FnOnce(&str) -> Vec<(&'static str, RawRoute)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, make) in build(&base) {
        app = app.route(
            path,
            get(move |RawQuery(query): RawQuery| async move { make(query) }),
        );
    }
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn actor_doc(base: &str, name: &str) -> Value {
    json!({
        "@context": ["https://www.w3.org/ns/activitystreams", "https://w3id.org/security/v1"],
        "id": format!("{base}/{name}"),
        "type": "Person",
        "preferredUsername": name,
        "name": "Remote User",
        "inbox": format!("{base}/inbox"),
        "outbox": format!("{base}/outbox"),
        "followers": format!("{base}/followers"),
        "publicKey": {
            "id": format!("{base}/{name}#main-key"),
            "owner": format!("{base}/{name}"),
            "publicKeyPem": "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtest\n-----END PUBLIC KEY-----",
        },
    })
}

/// A `Note` served by the mock remote. `reply_to`/`replies` shape the
/// thread; `author` picks the actor doc it was authored by.
fn note(base: &str, name: &str, author: &str, reply_to: Option<&str>, replies: Value) -> Value {
    let mut doc = json!({
        "id": format!("{base}/objects/{name}"),
        "type": "Note",
        "attributedTo": format!("{base}/{author}"),
        "content": format!("<p>{name} content</p>"),
        "published": "2026-10-30T10:00:00Z",
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
    });
    if let Some(parent) = reply_to {
        doc["inReplyTo"] = json!(format!("{base}/objects/{parent}"));
    }
    if !replies.is_null() {
        doc["replies"] = replies;
    }
    doc
}

/// The thread served by the mock remote:
///
/// ```text
/// root ── replies → [parent]          (bare-URL collection)
///  └─ parent ── replies → [leaf]      (inline items on `replies`)
///      └─ leaf ── replies → [r1, r2]  (Collection.first inline page:
///                                    r1 a bare URI, r2 an inline
///                                    cross-author object)
///          └─ r1 ── replies → [r3]    (linked collection doc)
/// ```
///
/// `/objects/leaf` is pre-seeded locally with a NULL `in_reply_to_id`
/// — the broken state the fetch repairs.
fn remote_docs(base: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("/actor", actor_doc(base, "actor")),
        ("/actor2", actor_doc(base, "actor2")),
        (
            "/objects/root",
            note(
                base,
                "root",
                "actor",
                None,
                json!(format!("{base}/replies/root")),
            ),
        ),
        (
            "/objects/parent",
            note(
                base,
                "parent",
                "actor",
                Some("root"),
                // Inline `items` right on the replies object.
                json!({"items": [format!("{base}/objects/leaf")]}),
            ),
        ),
        (
            "/objects/leaf",
            note(
                base,
                "leaf",
                "actor",
                Some("parent"),
                // `Collection.first` → inline page: one bare URI item
                // and one inline cross-author object.
                json!({
                    "id": format!("{base}/replies/leaf"),
                    "type": "Collection",
                    "first": {
                        "type": "CollectionPage",
                        "items": [
                            format!("{base}/objects/r1"),
                            {
                                "id": format!("{base}/objects/r2"),
                                "type": "Note",
                                "attributedTo": format!("{base}/actor2"),
                                "content": "<p>r2 content</p>",
                                "published": "2026-10-30T11:00:00Z",
                                "inReplyTo": format!("{base}/objects/leaf"),
                                "to": ["https://www.w3.org/ns/activitystreams#Public"],
                            },
                        ],
                    },
                }),
            ),
        ),
        (
            "/objects/r1",
            note(
                base,
                "r1",
                "actor",
                Some("leaf"),
                json!(format!("{base}/replies/r1")),
            ),
        ),
        (
            "/objects/r3",
            note(base, "r3", "actor2", Some("r1"), Value::Null),
        ),
        (
            "/replies/root",
            json!({
                "id": format!("{base}/replies/root"),
                "type": "OrderedCollection",
                "items": [format!("{base}/objects/parent")],
            }),
        ),
        (
            "/replies/r1",
            json!({
                "id": format!("{base}/replies/r1"),
                "type": "OrderedCollection",
                "items": [format!("{base}/objects/r3")],
            }),
        ),
    ]
}

/// Seed the remote account row and a `/objects/{name}` status row
/// with a NULL `in_reply_to_id` — how a remote status sits locally
/// before its thread is expanded. Returns the local status id.
async fn seed_remote_status(db: &PgPool, base: &str, name: &str) -> i64 {
    let actor = format!("{base}/actor");
    let domain = base.trim_start_matches("http://").to_string();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind(&domain)
    .bind("actor")
    .bind(&actor)
    .execute(db)
    .await
    .unwrap();
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor)
        .fetch_one(db)
        .await
        .unwrap();
    let uri = format!("{base}/objects/{name}");
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, created_at) \
         VALUES ($1,'remote leaf','<p>remote leaf</p>','public',false,$2,$2,now()) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&uri)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Seed `/objects/leaf` — the remote reply the shared `remote_docs`
/// thread is anchored on.
async fn seed_remote_leaf(db: &PgPool, base: &str) -> i64 {
    seed_remote_status(db, base, "leaf").await
}

async fn status_id_by_uri(db: &PgPool, uri: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT id FROM statuses WHERE uri = $1 AND NOT tombstone")
        .bind(uri)
        .fetch_optional(db)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_remote_context_expands_thread() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs_lemmy_negotiation(remote_docs).await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "expander", "expander@example.com").await;

    // Before: the leaf is orphaned — `in_reply_to_id` is NULL. (A
    // plain `GET /context` would itself expand the thread now, so the
    // orphan state is only visible in the stored row.)
    let orphan: Option<i64> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id = $1")
            .bind(leaf_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(orphan.is_none(), "leaf starts unlinked");

    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{leaf_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // parent + root (ancestors) + r1 + r2 (leaf replies) + r3 (r1's
    // reply) = 5 new statuses; the already-local items in the
    // collections are scanned but skipped.
    assert_eq!(body["imported"].as_i64().unwrap(), 5, "{body}");
    assert!(body["complete"].as_bool().unwrap(), "{body}");

    // The chain is repaired end to end.
    let leaf: Option<i64> = sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id = $1")
        .bind(leaf_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let parent = status_id_by_uri(&env.state.db, &format!("{base}/objects/parent"))
        .await
        .expect("parent materialized");
    assert_eq!(leaf, Some(parent), "leaf's parent link not repaired");

    // The context now renders the whole remote thread.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ancestors = body["ancestors"].as_array().unwrap();
    let descendants = body["descendants"].as_array().unwrap();
    assert_eq!(ancestors.len(), 2, "{body}"); // root, parent
    assert_eq!(descendants.len(), 3, "{body}"); // r1, r2, r3

    // Idempotent: a second fetch finds everything already local.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{leaf_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["imported"].as_i64().unwrap(), 0, "{body}");
    assert!(body["complete"].as_bool().unwrap(), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetched_group_root_reconciles_stored_announce_and_admits_reply() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let group_actor = "https://lemmy.example/c/rust";
    let group_followers = "https://lemmy.example/c/rust/followers";
    let group_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type, actor_data)
         VALUES ('lemmy.example','rust',$1,$1,'','Group',$2) RETURNING id"#,
    )
    .bind(group_actor)
    .bind(json!({
        "id": group_actor,
        "type": "Group",
        "preferredUsername": "rust",
        "inbox": "https://lemmy.example/c/rust/inbox",
        "followers": group_followers,
    }))
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let base = serve_docs_lemmy_negotiation(|base| {
        let mut docs = remote_docs(base);
        for (path, doc) in &mut docs {
            if *path == "/objects/root" {
                doc["audience"] = json!(group_actor);
            }
        }
        docs
    })
    .await;
    let root_uri = format!("{base}/objects/root");
    let author_actor = format!("{base}/actor");
    let announce_id = "https://lemmy.example/activities/announce/create/fetched-root";
    let announce = json!({
        "id": announce_id,
        "type": "Announce",
        "actor": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [group_followers],
        "object": {
            "id": format!("{base}/activities/create/root"),
            "type": "Create",
            "actor": author_actor,
            "object": {
                "id": root_uri,
                "type": "Note",
                "attributedTo": author_actor,
                "audience": group_actor,
            },
        },
    });
    sqlx::query(
        r#"INSERT INTO activities (activity_id, type, actor_id, object, local, processed_at)
         VALUES ($1,'Announce',$2,$3,false,now())"#,
    )
    .bind(announce_id)
    .bind(group_actor)
    .bind(&announce)
    .execute(&env.state.db)
    .await
    .unwrap();

    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "groupfetcher", "groupfetcher@example.com").await;
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{leaf_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let root_id = status_id_by_uri(&env.state.db, &root_uri)
        .await
        .expect("root materialized");
    let source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(root_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(source, "announce");
    let boosted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE uri=$1 AND reblog_of_id=$2)",
    )
    .bind(announce_id)
    .bind(root_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(boosted, "reconciliation must restore the group boost");

    let (status, _, reply) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&token),
        Some(json!({
            "status": "reply into the fetched community thread",
            "in_reply_to_id": leaf_id,
            "group_id": group_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

/// Akkoma/Pleroma shape: `replies` is a bare collection ref — an
/// `{id, type, totalItems}` object with no `first` and no inline
/// items (and a stale `totalItems: 0` to boot, matching the real
/// Akkoma rendering). The collection's own `id` is the fetch URL;
/// the served collection root yields `first`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_remote_context_expands_bare_replies_ref() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/objects/root",
                note(
                    base,
                    "root",
                    "actor",
                    None,
                    json!({
                        "id": format!("{base}/replies/root"),
                        "type": "OrderedCollection",
                        "totalItems": 0,
                    }),
                ),
            ),
            (
                "/objects/r1",
                note(base, "r1", "actor", Some("root"), Value::Null),
            ),
            (
                "/objects/r2",
                note(base, "r2", "actor", Some("root"), Value::Null),
            ),
            (
                "/replies/root",
                json!({
                    "id": format!("{base}/replies/root"),
                    "type": "OrderedCollection",
                    "first": {
                        "type": "OrderedCollectionPage",
                        "orderedItems": [
                            format!("{base}/objects/r1"),
                            format!("{base}/objects/r2"),
                        ],
                    },
                }),
            ),
        ]
    })
    .await;
    let root_id = seed_remote_status(&env.state.db, &base, "root").await;
    let token = register(&env.app, "akkomareader", "akkomareader@example.com").await;

    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{root_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["imported"].as_i64().unwrap(), 2, "{body}");
    assert!(body["complete"].as_bool().unwrap(), "{body}");

    // Both replies materialized and linked under the root.
    for name in ["r1", "r2"] {
        let reply_to: Option<i64> = sqlx::query_scalar(
            "SELECT in_reply_to_id FROM statuses WHERE uri = $1 AND NOT tombstone",
        )
        .bind(format!("{base}/objects/{name}"))
        .fetch_one(&env.state.db)
        .await
        .unwrap_or_else(|_| panic!("{name} should materialize"));
        assert_eq!(reply_to, Some(root_id), "{name} should link to root");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_remote_context_guards() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(remote_docs).await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "guardian", "guardian@example.com").await;

    // Missing token → 401.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{leaf_id}/fetch_remote_context"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unknown status → 404.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/statuses/999999/fetch_remote_context",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A local status → 422 (the context is already complete).
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&token),
        Some(json!({"status": "local post", "visibility": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let local_id = body["id"].as_str().unwrap().to_string();
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{local_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A suspended author instance → 403, no remote requests at all.
    let domain = base.trim_start_matches("http://").to_string();
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ($1, 'suspend')")
        .bind(&domain)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{leaf_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Request-counting variant of [`serve_docs`] — the grace-period
/// assertion needs to prove the second `/context` read makes *no*
/// remote calls.
async fn serve_docs_counted(
    build: impl FnOnce(&str) -> Vec<(&'static str, Value)>,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, doc) in build(&base) {
        let counter = counter.clone();
        app = app.route(
            path,
            get(move || {
                let doc = doc.clone();
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(doc)
                }
            }),
        );
    }
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, counter)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_context_expands_remote_status_and_grace_suppresses_refetch() {
    let Some(env) = test_env().await else { return };
    let (base, counter) = serve_docs_counted(remote_docs).await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "viewer", "viewer@test.local").await;

    // A plain GET /context — no Yonder-specific call — expands the
    // remote thread inline: ancestors materialize, first-level
    // replies land, counters/expansion state get recorded.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ancestors = body["ancestors"].as_array().unwrap();
    let descendants = body["descendants"].as_array().unwrap();
    assert!(
        ancestors.len() >= 2,
        "root + parent should materialize: {body}"
    );
    assert!(
        !descendants.is_empty(),
        "replies should materialize: {body}"
    );
    let fetches_after_first = counter.load(std::sync::atomic::Ordering::SeqCst);
    assert!(fetches_after_first > 0, "expansion should fetch remotely");

    // The expansion row and the pruning recency marker were written.
    assert!(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT status_id FROM status_expansions WHERE status_id = $1"
    )
    .bind(leaf_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap()
    .is_some());
    assert!(
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT last_selected_at FROM statuses WHERE id = $1"
        )
        .bind(leaf_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap()
        .is_some()
    );

    // Within the grace window the same read issues no remote calls.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        counter.load(std::sync::atomic::Ordering::SeqCst),
        fetches_after_first,
        "grace-period read must not fetch remotely"
    );
    assert_eq!(body["ancestors"].as_array().unwrap().len(), ancestors.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_parent_arrival_relinks_orphan_reply() {
    let Some(env) = test_env().await else { return };
    let base = serve_docs(remote_docs).await;
    let token = register(&env.app, "relinker", "relinker@test.local").await;

    // Seed a remote reply whose parent (`leaf`) is not stored yet —
    // `in_reply_to_uri` parked, `in_reply_to_id` NULL.
    let actor = format!("{base}/actor");
    let domain = base.trim_start_matches("http://").to_string();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind(&domain)
    .bind("actor")
    .bind(&actor)
    .execute(&env.state.db)
    .await
    .unwrap();
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let child_uri = format!("{base}/objects/child");
    let leaf_uri = format!("{base}/objects/leaf");
    let child_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, in_reply_to_uri, created_at) \
         VALUES ($1,'orphan reply','<p>orphan reply</p>','public',false,$2,$2,$3,now()) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&child_uri)
    .bind(&leaf_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    // Seed the parent `leaf` row itself (same account — no duplicate
    // actor insert), still with NULL `in_reply_to_id`.
    let leaf_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, created_at) \
         VALUES ($1,'remote leaf','<p>remote leaf</p>','public',false,$2,$2,now()) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&leaf_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    // Opening the leaf's context expands it — the re-ingest links the
    // parked child reply back via `backfill_pending_replies`.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The parked reply is now linked and the parent's counter moved.
    let (reply_to, parent_count): (Option<i64>, i32) = sqlx::query_as(
        "SELECT s.in_reply_to_id, p.replies_count FROM statuses s \
         JOIN statuses p ON p.uri = $2 WHERE s.id = $1",
    )
    .bind(child_id)
    .bind(&leaf_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(reply_to, Some(leaf_id), "orphan reply should relink");
    assert!(parent_count >= 1, "parent replies_count should bump");
}

// ---------------------------------------------------------------------------
// Post-grace refresh: a re-expansion materializes only the new replies.
// ---------------------------------------------------------------------------

/// Mock server whose `/objects/leaf` gains reply `r4` once `added`
/// flips — proves the post-grace refresh is incremental.
async fn serve_docs_growing_reply(
    added: Arc<std::sync::atomic::AtomicBool>,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    let tick = |counter: &Arc<std::sync::atomic::AtomicUsize>| {
        let c = counter.clone();
        move || {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    };
    for (path, doc) in remote_docs(&base) {
        if path == "/objects/leaf" {
            continue;
        }
        let count = tick(&counter);
        app = app.route(
            path,
            get(move || {
                let doc = doc.clone();
                let count = count.clone();
                async move {
                    count();
                    Json(doc)
                }
            }),
        );
    }
    let r4 = note(&base, "r4", "actor2", Some("leaf"), Value::Null);
    let count = tick(&counter);
    app = app.route(
        "/objects/r4",
        get(move || {
            let doc = r4.clone();
            let count = count.clone();
            async move {
                count();
                Json(doc)
            }
        }),
    );
    let count = tick(&counter);
    let leaf_base = base.clone();
    let leaf_added = added.clone();
    app = app.route(
        "/objects/leaf",
        get(move || {
            let doc = note(&leaf_base, "leaf", "actor", Some("parent"), Value::Null);
            let added = leaf_added.clone();
            let count = count.clone();
            let base = leaf_base.clone();
            async move {
                count();
                let mut items = vec![
                    json!(format!("{base}/objects/r1")),
                    json!({
                        "id": format!("{base}/objects/r2"),
                        "type": "Note",
                        "attributedTo": format!("{base}/actor2"),
                        "content": "<p>r2 content</p>",
                        "published": "2026-10-30T11:00:00Z",
                        "inReplyTo": format!("{base}/objects/leaf"),
                        "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    }),
                ];
                if added.load(std::sync::atomic::Ordering::SeqCst) {
                    items.push(json!(format!("{base}/objects/r4")));
                }
                let mut doc = doc;
                doc["replies"] = json!({
                    "id": format!("{base}/replies/leaf"),
                    "type": "Collection",
                    "first": {"type": "CollectionPage", "items": items},
                });
                Json(doc)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, counter)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_refresh_after_grace_is_incremental() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let added = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (base, counter) = serve_docs_growing_reply(added.clone()).await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "refresher", "refresher@test.local").await;

    let (status, _, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_count = counter.load(std::sync::atomic::Ordering::SeqCst);
    assert!(first_count > 0);

    // Expire the grace marker, then the remote "posts" a new reply.
    sqlx::query("UPDATE status_expansions SET subtree_done_at = now() - interval '1 hour'")
        .execute(&env.state.db)
        .await
        .unwrap();
    added.store(true, std::sync::atomic::Ordering::SeqCst);

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The refresh is incremental: the leaf doc plus the new reply —
    // ancestors and already-local replies are not re-fetched.
    let r4_uri = format!("{base}/objects/r4");
    assert!(
        status_id_by_uri(&env.state.db, &r4_uri).await.is_some(),
        "post-grace refresh should materialize the new reply: {body}"
    );
    let delta = counter.load(std::sync::atomic::Ordering::SeqCst) - first_count;
    assert_eq!(
        delta, 2,
        "refresh should cost exactly the target doc + the new reply"
    );
}

// ---------------------------------------------------------------------------
// Remote engagement counters (Section 5)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_expansion_records_remote_counts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let (base, counter) = serve_docs_counted(|base| {
        remote_docs(base)
            .into_iter()
            .map(|(p, mut doc)| {
                if p == "/objects/leaf" {
                    doc["likes"] = json!({"id": format!("{base}/likes/leaf"), "totalItems": 7});
                    doc["shares"] = json!({"id": format!("{base}/shares/leaf"), "totalItems": 3});
                }
                (p, doc)
            })
            .collect()
    })
    .await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    let token = register(&env.app, "counter", "counter@test.local").await;

    let (status, _, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Inline `totalItems` needs no collection GET.
    let (likes, shares, fetched_at): (
        Option<i32>,
        Option<i32>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT remote_likes_count, remote_shares_count, remote_counts_fetched_at \
             FROM statuses WHERE id = $1",
    )
    .bind(leaf_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(likes, Some(7));
    assert_eq!(shares, Some(3));
    assert!(fetched_at.is_some());

    // The entity renders GREATEST(local, remote).
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["favourites_count"].as_i64(), Some(7), "{body}");
    assert_eq!(body["reblogs_count"].as_i64(), Some(3), "{body}");

    // A read inside `counts_grace` doesn't refetch the collections.
    let n = counter.load(std::sync::atomic::Ordering::SeqCst);
    let _ = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), n);
}

// ---------------------------------------------------------------------------
// Liker proxy (Section 7): origin `likes` collection pages fill
// favourited_by past the local rows, with mid-page cursor resume.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favourited_by_proxies_remote_likes_pages() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let (base, counter) = serve_docs_counted(|base| {
        let mut docs = remote_docs(base);
        for (p, doc) in docs.iter_mut() {
            if *p == "/objects/leaf" {
                doc["likes"] = json!({
                    "id": format!("{base}/likes/leaf"),
                    "type": "OrderedCollection",
                    "totalItems": 3,
                    "first": format!("{base}/likes/leaf?page=1"),
                });
            }
        }
        docs.push((
            "/likes/leaf",
            json!({
                "id": format!("{base}/likes/leaf?page=1"),
                "type": "OrderedCollectionPage",
                "partOf": format!("{base}/likes/leaf"),
                "orderedItems": [
                    format!("{base}/actor"),
                    format!("{base}/actor2"),
                ],
                "next": format!("{base}/likes/leaf2"),
            }),
        ));
        docs.push((
            "/likes/leaf2",
            json!({
                "id": format!("{base}/likes/leaf2"),
                "type": "OrderedCollectionPage",
                "partOf": format!("{base}/likes/leaf"),
                "orderedItems": [format!("{base}/actor3")],
            }),
        ));
        docs
    })
    .await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    sqlx::query("UPDATE statuses SET remote_likes_count = 3 WHERE id = $1")
        .bind(leaf_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let token = register(&env.app, "liker", "liker@test.local").await;

    // First page: two proxied likers fill the (empty) local page.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/favourited_by?limit=2"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page1 = body.as_array().unwrap();
    assert_eq!(page1.len(), 2, "{body}");

    // Continuation via the negative cursor: page 2 serves the
    // remainder without losing mid-page items or refetching the
    // status doc (the collection resolution is cached).
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/favourited_by?limit=2&max_id=-2"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page2 = body.as_array().unwrap();
    assert_eq!(page2.len(), 1, "{body}");
    let usernames: std::collections::HashSet<String> = page1
        .iter()
        .chain(page2.iter())
        .filter_map(|a| a["acct"].as_str().map(str::to_string))
        .collect();
    assert_eq!(usernames.len(), 3, "{usernames:?}");
    // Status doc + page 1 + page 2 — the second request only fetched
    // the second page.
    assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 3);
}

/// A viewer-blocked remote liker must not consume the proxied page:
/// the fill skips it and still returns a full page with `rel="next"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favourited_by_remote_fill_skips_blocked_accounts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let (base, _counter) = serve_docs_counted(|base| {
        let mut docs = remote_docs(base);
        for (p, doc) in docs.iter_mut() {
            if *p == "/objects/leaf" {
                doc["likes"] = json!({
                    "id": format!("{base}/likes/leaf"),
                    "type": "OrderedCollection",
                    "totalItems": 3,
                    "first": format!("{base}/likes/leaf?page=1"),
                });
            }
        }
        docs.push((
            "/likes/leaf",
            json!({
                "id": format!("{base}/likes/leaf?page=1"),
                "type": "OrderedCollectionPage",
                "partOf": format!("{base}/likes/leaf"),
                "orderedItems": [
                    format!("{base}/actor2"),
                    format!("{base}/actor3"),
                    format!("{base}/actor4"),
                ],
            }),
        ));
        docs
    })
    .await;
    let leaf_id = seed_remote_leaf(&env.state.db, &base).await;
    sqlx::query("UPDATE statuses SET remote_likes_count = 3 WHERE id = $1")
        .bind(leaf_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let token = register(&env.app, "liker", "liker@test.local").await;
    let viewer_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'liker' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    // Pre-seed the first remote liker so the viewer can block exactly
    // that account without hiding the status author (which would 404
    // the status itself).
    let hidden_domain = base
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap()
        .to_string();
    let hidden_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1, 'actor2', $2, $2, '') RETURNING id",
    )
    .bind(&hidden_domain)
    .bind(format!("{base}/actor2"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
        .bind(viewer_id)
        .bind(hidden_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, headers, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{leaf_id}/favourited_by?limit=2"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page = body.as_array().unwrap();
    assert_eq!(page.len(), 2, "{body}");
    let link = headers.get("link").expect("Link header").to_str().unwrap();
    assert!(link.contains("rel=\"next\""), "{link}");
    let accts: Vec<&str> = page.iter().filter_map(|a| a["acct"].as_str()).collect();
    assert!(
        accts.iter().all(|a| !a.contains("actor2")),
        "blocked remote liker leaked: {accts:?}"
    );
}

// ---------------------------------------------------------------------------
// Pruning (Section 8): the sweep deletes eligible context-only rows,
// keeps local anchors and whole ancestor chains of kept rows.
// ---------------------------------------------------------------------------

fn job_ctx(env: &Env) -> yonder::jobs::JobContext {
    yonder::jobs::JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    }
}

/// A remote status row aged past the retention window (`fetched_at`
/// 40 days back — retention is 30).
async fn seed_old_remote(db: &PgPool, account_id: i64, uri: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, created_at, fetched_at) \
         VALUES ($1,'ctx','<p>ctx</p>','public',false,$2,$2,now(),\
                 now() - interval '40 days') \
         RETURNING id",
    )
    .bind(account_id)
    .bind(uri)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn row_exists(db: &PgPool, id: i64) -> bool {
    sqlx::query_scalar::<_, Option<i64>>("SELECT id FROM statuses WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_prunes_context_only_rows() {
    use yonder::jobs::JobHandler;

    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let _token = register(&env.app, "pruner", "pruner@test.local").await;
    let local_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'pruner' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    // Remote author account (not followed yet).
    let base = "http://remote.example";
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind("remote.example")
    .bind("author")
    .bind(format!("{base}/author"))
    .execute(&env.state.db)
    .await
    .unwrap();
    let remote_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/author"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let db = &env.state.db;
    let uri = |n: &str| format!("{base}/objects/{n}");

    // Eligible rows — pruned.
    let gone = seed_old_remote(db, remote_id, &uri("gone")).await;
    let gone_remote_mention = seed_old_remote(db, remote_id, &uri("gone-mention")).await;
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1,$2)")
        .bind(gone_remote_mention)
        .bind(remote_id)
        .execute(db)
        .await
        .unwrap();

    // Kept rows — local anchors.
    let keep_mention = seed_old_remote(db, remote_id, &uri("keep-mention")).await;
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1,$2)")
        .bind(keep_mention)
        .bind(local_id)
        .execute(db)
        .await
        .unwrap();
    let keep_fav = seed_old_remote(db, remote_id, &uri("keep-fav")).await;
    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1,$2)")
        .bind(local_id)
        .bind(keep_fav)
        .execute(db)
        .await
        .unwrap();
    let keep_selected = seed_old_remote(db, remote_id, &uri("keep-selected")).await;
    sqlx::query("UPDATE statuses SET last_selected_at = now() WHERE id = $1")
        .bind(keep_selected)
        .execute(db)
        .await
        .unwrap();
    // A whole ancestor chain survives when the leaf is kept: g ← p ← r
    // (r has a local favourite; under a single-pass block, g would be
    // deleted — the fixpoint keep-set must retain it).
    let g = seed_old_remote(db, remote_id, &uri("g")).await;
    let p = seed_old_remote(db, remote_id, &uri("p")).await;
    let r = seed_old_remote(db, remote_id, &uri("r")).await;
    sqlx::query("UPDATE statuses SET in_reply_to_id = $2 WHERE id = $1")
        .bind(p)
        .bind(g)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET in_reply_to_id = $2 WHERE id = $1")
        .bind(r)
        .bind(p)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1,$2)")
        .bind(local_id)
        .bind(r)
        .execute(db)
        .await
        .unwrap();
    // A *fresh* parked reply keeps its (old, eligible) parent.
    let keep_parked = seed_old_remote(db, remote_id, &uri("parked-parent")).await;
    sqlx::query(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, in_reply_to_uri, created_at) \
         VALUES ($1,'fresh reply','<p>fresh</p>','public',false,$2,$2,$3,now())",
    )
    .bind(remote_id)
    .bind(uri("parked-reply"))
    .bind(uri("parked-parent"))
    .execute(db)
    .await
    .unwrap();
    // A followed author's row is never context-only — authored by a
    // *second* remote account so the author-follow exclusion doesn't
    // taint the rest of the fixtures.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind("followed.example")
    .bind("followed")
    .bind("http://followed.example/followed")
    .execute(db)
    .await
    .unwrap();
    let followed_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind("http://followed.example/followed")
        .fetch_one(db)
        .await
        .unwrap();
    let keep_followed = seed_old_remote(db, followed_id, &uri("keep-followed")).await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(local_id)
        .bind(followed_id)
        .execute(db)
        .await
        .unwrap();
    // A local parent's reply: deleted, counter decremented.
    let local_parent: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, created_at, replies_count) \
         VALUES ($1,'local','<p>local</p>','public',true,now(),1) RETURNING id",
    )
    .bind(local_id)
    .fetch_one(db)
    .await
    .unwrap();
    let dead_reply = seed_old_remote(db, remote_id, &uri("dead-reply")).await;
    sqlx::query("UPDATE statuses SET in_reply_to_id = $2 WHERE id = $1")
        .bind(dead_reply)
        .bind(local_parent)
        .execute(db)
        .await
        .unwrap();
    // A tombstone is left alone.
    let tomb = seed_old_remote(db, remote_id, &uri("tomb")).await;
    sqlx::query("UPDATE statuses SET tombstone = true WHERE id = $1")
        .bind(tomb)
        .execute(db)
        .await
        .unwrap();

    yonder::posts::cleanup::CleanupRemoteActivitiesJob
        .run(&job_ctx(&env), &json!({}))
        .await
        .unwrap();

    assert!(!row_exists(db, gone).await, "eligible row should prune");
    assert!(
        !row_exists(db, gone_remote_mention).await,
        "a remote-only mention must not block pruning"
    );
    assert!(
        !row_exists(db, dead_reply).await,
        "context reply should prune"
    );
    assert!(row_exists(db, keep_mention).await, "local mention keeps");
    assert!(row_exists(db, keep_fav).await, "local favourite keeps");
    assert!(
        row_exists(db, keep_selected).await,
        "recent selection keeps"
    );
    assert!(row_exists(db, keep_followed).await, "followed author keeps");
    assert!(
        row_exists(db, keep_parked).await,
        "parked reference keeps parent"
    );
    assert!(row_exists(db, r).await);
    assert!(row_exists(db, p).await, "parent of kept reply survives");
    assert!(
        row_exists(db, g).await,
        "grandparent of kept reply survives via the fixpoint"
    );
    assert!(row_exists(db, tomb).await, "tombstones are not pruned");
    assert!(row_exists(db, local_parent).await);
    let count: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(local_parent)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(count, 0, "deleted reply must decrement replies_count");
}

// ---------------------------------------------------------------------------
// ThreadPath (Section 6): a followed author's orphan reply gets an
// ancestor-path job; a stranger's doesn't.
// ---------------------------------------------------------------------------

/// Decode every job envelope on every queue — remote work is spread
/// across dedicated lanes (`ThreadPath` rides `remote_bulk`).
async fn default_queue(env: &Env) -> Vec<yonder::jobs::JobEnvelope> {
    use redis::AsyncCommands;
    let mut conn = env.state.redis.conn().await.unwrap();
    let mut out = Vec::new();
    for queue_name in yonder::jobs::Queue::ALL {
        let key = env
            .state
            .redis
            .key(&format!("queue:{}", queue_name.as_str()));
        let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
        for entry in reply.ids {
            if let Some(v) = entry.map.get("job") {
                let body: String = redis::from_redis_value(v).unwrap();
                out.push(yonder::jobs::queue::decode(&body).unwrap());
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_path_job_relinks_followed_author_reply() {
    use yonder::jobs::{JobHandler, JobKind};

    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(remote_docs).await;
    let _token = register(&env.app, "follower", "follower@test.local").await;
    let local_id: i64 = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE username = 'follower' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // Two remote authors — one followed, one a stranger.
    for (name, actor) in [("actor", "actor"), ("actor2", "actor2")] {
        sqlx::query(
            "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
             VALUES ($1,$2,$3,$3,'')",
        )
        .bind(base.trim_start_matches("http://"))
        .bind(name)
        .bind(format!("{base}/{actor}"))
        .execute(&env.state.db)
        .await
        .unwrap();
    }
    let followed_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/actor"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(local_id)
        .bind(followed_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let ap = env.state.ap.clone().unwrap();
    let deliver = |actor: &str, obj: Value| {
        let raw = json!({
            "id": format!("{}/objects/{}#activity", base, obj["id"].as_str().unwrap().rsplit('/').next().unwrap()),
            "type": "Create",
            "actor": format!("{base}/{actor}"),
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "object": obj,
        });
        let activity = pubby_sdk::Activity::from_json(&raw);
        (activity, raw)
    };
    let note_obj = |name: &str, author: &str, reply_to: &str| {
        json!({
            "id": format!("{base}/objects/{name}"),
            "type": "Note",
            "attributedTo": format!("{base}/{author}"),
            "content": format!("<p>{name}</p>"),
            "published": "2026-10-30T12:00:00Z",
            "inReplyTo": reply_to,
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
        })
    };

    // Followed author's reply to an unstored parent → ThreadPath.
    let reply_uri = format!("{base}/objects/freply");
    let (activity, raw) = deliver(
        "actor",
        note_obj("freply", "actor", &format!("{base}/objects/parent")),
    );
    assert!(yonder::posts::remote::handle(&ap.core, &activity, &raw).await);
    let reply_id = status_id_by_uri(&env.state.db, &reply_uri).await.unwrap();
    let thread_jobs = default_queue(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::ThreadPath)
        .count();
    assert_eq!(
        thread_jobs, 1,
        "followed author's orphan reply should enqueue ThreadPath"
    );

    // Stranger's reply to an unstored parent → nothing.
    let stranger_uri = format!("{base}/objects/sreply");
    let (activity, raw) = deliver(
        "actor2",
        note_obj("sreply", "actor2", &format!("{base}/objects/nowhere")),
    );
    assert!(yonder::posts::remote::handle(&ap.core, &activity, &raw).await);
    assert!(status_id_by_uri(&env.state.db, &stranger_uri)
        .await
        .is_some());
    let thread_jobs = default_queue(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::ThreadPath)
        .count();
    assert_eq!(thread_jobs, 1, "stranger reply must not enqueue ThreadPath");

    // The job materializes the parent and relinks.
    yonder::activitypub::thread::ThreadPathJob::new(ap)
        .run(&job_ctx(&env), &json!({"status_id": reply_id}))
        .await
        .unwrap();
    let (reply_to, parent_count): (Option<i64>, i32) = sqlx::query_as(
        "SELECT s.in_reply_to_id, p.replies_count FROM statuses s \
         JOIN statuses p ON p.id = s.in_reply_to_id WHERE s.id = $1",
    )
    .bind(reply_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(reply_to.is_some(), "path job must relink the reply");
    assert_eq!(parent_count, 1, "relink bumps replies_count");
}

// ---------------------------------------------------------------------------
// Lemmy-compatible REST hydration (groups Section 13)
// ---------------------------------------------------------------------------

fn group_actor_doc(base: &str, name: &str) -> Value {
    json!({
        "@context": ["https://www.w3.org/ns/activitystreams", "https://w3id.org/security/v1"],
        "id": format!("{base}/c/{name}"),
        "type": "Group",
        "preferredUsername": name,
        "name": "Rust community",
        "inbox": format!("{base}/c/{name}/inbox"),
        "outbox": format!("{base}/c/{name}/outbox"),
        "followers": format!("{base}/c/{name}/followers"),
        "publicKey": {
            "id": format!("{base}/c/{name}#main-key"),
            "owner": format!("{base}/c/{name}"),
            "publicKeyPem": "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtest\n-----END PUBLIC KEY-----",
        },
    })
}

/// Seed a `/post/{n}` row — the shape Lemmy uses for top-level thread
/// objects, distinct from the generic `/objects/{name}` helper above.
async fn seed_remote_lemmy_post(db: &PgPool, base: &str, post_id: u64) -> i64 {
    let actor = format!("{base}/actor");
    let domain = base.trim_start_matches("http://").to_string();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind(&domain)
    .bind("actor")
    .bind(&actor)
    .execute(db)
    .await
    .unwrap();
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor)
        .fetch_one(db)
        .await
        .unwrap();
    let uri = format!("{base}/post/{post_id}");
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, created_at, remote_counts_fetched_at, remote_counts_stale) \
         VALUES ($1,'remote post','<p>remote post</p>','public',false,$2,$2,now(),now(),true) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&uri)
    .fetch_one(db)
    .await
    .unwrap()
}

fn lemmy_comment_view(
    local_id: u64,
    ap_id: String,
    creator: String,
    community: String,
    content: &str,
    path: &str,
) -> Value {
    json!({
        "comment": {
            "id": local_id,
            "ap_id": ap_id,
            "content": content,
            "published": "2026-10-30T12:00:00Z",
            "path": path,
        },
        "creator": {"actor_id": creator},
        "community": {"actor_id": community},
        "counts": {"upvotes": 1, "downvotes": 0, "score": 1},
    })
}

/// A Lemmy post with no AP `replies` collection hydrates through the
/// REST backend. Same-host rows materialize from the payload, a
/// foreign row is only an AP index entry (its forged REST content is
/// ignored), and a mixed-origin row is rejected. The stale marker
/// forces the lazy vote-count refresh even though `fetched_at` is new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_hydration_materializes_same_host_and_dereferences_foreign_comments() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    // The foreign origin is a separate loopback server: same host name
    // but a different port is a different AP origin.
    let foreign_base = serve_docs(|foreign| {
        vec![
            ("/foreignactor", actor_doc(foreign, "foreignactor")),
            (
                "/comment/201",
                json!({
                    "id": format!("{foreign}/comment/201"),
                    "type": "Note",
                    "attributedTo": format!("{foreign}/foreignactor"),
                    "content": "<p>foreign AP content</p>",
                    "published": "2026-10-30T12:05:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
        ]
    })
    .await;

    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        let foreign_comment = format!("{foreign_base}/comment/201");
        let foreign_actor = format!("{foreign_base}/foreignactor");
        vec![
            ("/actor", actor_doc(base, "actor")),
            ("/c/rust", group_actor_doc(base, "rust")),
            (
                "/post/42",
                json!({
                    "id": format!("{base}/post/42"),
                    "type": "Page",
                    "name": "Lemmy post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "audience": community,
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "cc": [community],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [
                    lemmy_comment_view(
                        101,
                        format!("{base}/comment/101"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>first local comment</p>",
                        "0.101",
                    ),
                    lemmy_comment_view(
                        102,
                        format!("{base}/comment/102"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>child local comment</p>",
                        "0.101.102",
                    ),
                    lemmy_comment_view(
                        201,
                        foreign_comment.clone(),
                        foreign_actor.clone(),
                        community.clone(),
                        "<p>FORGED REST CONTENT</p>",
                        "0.201",
                    ),
                    lemmy_comment_view(
                        202,
                        format!("{base}/comment/202"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>local child of foreign</p>",
                        "0.201.202",
                    ),
                    lemmy_comment_view(
                        301,
                        format!("{base}/comment/301"),
                        foreign_actor,
                        community.clone(),
                        "<p>mismatched creator</p>",
                        "0.301",
                    ),
                    lemmy_comment_view(
                        401,
                        "https://object-origin.example/comment/999".to_string(),
                        "https://creator-origin.example/u/bob".to_string(),
                        community.clone(),
                        "<p>rejected foreign parent</p>",
                        "0.401",
                    ),
                    lemmy_comment_view(
                        402,
                        format!("{base}/comment/402"),
                        format!("{base}/actor"),
                        community,
                        "<p>child of rejected parent</p>",
                        "0.401.402",
                    ),
                ]}),
            ),
            (
                "/api/v3/post",
                json!({"post_view": {"counts": {"upvotes": 12, "downvotes": 2, "score": 10}}}),
            ),
        ]
    })
    .await;

    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 42).await;
    let token = register(&env.app, "lemmyreader", "lemmyreader@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (uri, expected) in [
        (format!("{base}/comment/101"), "<p>first local comment</p>"),
        (format!("{base}/comment/102"), "<p>child local comment</p>"),
        (
            format!("{base}/comment/202"),
            "<p>local child of foreign</p>",
        ),
        (
            format!("{base}/comment/402"),
            "<p>child of rejected parent</p>",
        ),
        (
            format!("{foreign_base}/comment/201"),
            "<p>foreign AP content</p>",
        ),
    ] {
        let content: Option<String> =
            sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
                .bind(&uri)
                .fetch_optional(&env.state.db)
                .await
                .unwrap();
        assert_eq!(content.as_deref(), Some(expected), "{uri}");
    }
    assert!(
        status_id_by_uri(&env.state.db, &format!("{base}/comment/301"))
            .await
            .is_none(),
        "mixed object/creator origins must be rejected"
    );
    let rejected_child_parent: Option<String> =
        sqlx::query_scalar("SELECT in_reply_to_uri FROM statuses WHERE uri = $1")
            .bind(format!("{base}/comment/402"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        rejected_child_parent,
        Some(format!("{base}/comment/401")),
        "a rejected index row must not supply the parent AP id"
    );
    assert!(
        status_id_by_uri(&env.state.db, "https://object-origin.example/comment/999")
            .await
            .is_none(),
        "the rejected parent row itself must not materialize"
    );
    let forged: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1")
            .bind(format!("{foreign_base}/comment/201"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_ne!(forged.as_deref(), Some("<p>FORGED REST CONTENT</p>"));

    // Parent links make the post context recursive: the post sees its
    // direct replies, and selecting one reply exposes the child —
    // the shape Raccoon recursively walks.
    let local_root_id = status_id_by_uri(&env.state.db, &format!("{base}/comment/101"))
        .await
        .unwrap();
    let local_child_id = status_id_by_uri(&env.state.db, &format!("{base}/comment/102"))
        .await
        .unwrap();
    let root_parent: Option<i64> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id=$1")
            .bind(local_root_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(root_parent, Some(post_status_id));
    let child_parent: Option<i64> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id=$1")
            .bind(local_child_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(child_parent, Some(local_root_id));
    let foreign_id = status_id_by_uri(&env.state.db, &format!("{foreign_base}/comment/201"))
        .await
        .unwrap();
    let local_under_foreign_id = status_id_by_uri(&env.state.db, &format!("{base}/comment/202"))
        .await
        .unwrap();
    let under_foreign_parent: Option<i64> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id=$1")
            .bind(local_under_foreign_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        under_foreign_parent,
        Some(foreign_id),
        "path parent ids must resolve to the indexed canonical AP id"
    );
    let (comment_up, comment_down, comment_counted): (Option<i32>, Option<i32>, bool) =
        sqlx::query_as(
            "SELECT remote_likes_count, remote_downvotes_count, remote_counts_fetched_at IS NOT NULL \
             FROM statuses WHERE id=$1",
        )
        .bind(local_root_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(comment_up, Some(1));
    assert_eq!(comment_down, Some(0));
    assert!(
        comment_counted,
        "comment-list counts are display-only snapshots"
    );

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let descendants = body["descendants"].as_array().unwrap();
    assert!(
        descendants.iter().any(|s| s["content"]
            .as_str()
            .is_some_and(|c| c.contains("first local comment"))),
        "post context should include the same-host REST comment: {body}"
    );
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{local_root_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["descendants"].as_array().unwrap().iter().any(|s| {
            s["content"]
                .as_str()
                .is_some_and(|c| c.contains("child local comment"))
        }),
        "recursive context should expose the child reply: {body}"
    );

    let (likes, downvotes, stale, fetched): (Option<i32>, Option<i32>, bool, bool) =
        sqlx::query_as(
            "SELECT remote_likes_count, remote_downvotes_count, remote_counts_stale, \
             remote_counts_fetched_at IS NOT NULL FROM statuses WHERE id=$1",
        )
        .bind(post_status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(likes, Some(12));
    assert_eq!(downvotes, Some(2));
    assert!(!stale, "a successful count write clears the stale marker");
    assert!(fetched);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_deleted_and_removed_comments_do_not_overwrite_content() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        let mut deleted = lemmy_comment_view(
            101,
            format!("{base}/comment/101"),
            format!("{base}/actor"),
            community.clone(),
            "",
            "0.101",
        );
        deleted["comment"]["deleted"] = json!(true);
        let mut removed = lemmy_comment_view(
            102,
            format!("{base}/comment/102"),
            format!("{base}/actor"),
            community.clone(),
            "<p>removed comment</p>",
            "0.102",
        );
        removed["comment"]["removed"] = json!(true);
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/43",
                json!({
                    "id": format!("{base}/post/43"),
                    "type": "Page",
                    "name": "Moderated Lemmy post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [
                    deleted,
                    removed,
                    lemmy_comment_view(
                        103,
                        format!("{base}/comment/103"),
                        format!("{base}/actor"),
                        community,
                        "<p>live comment</p>",
                        "0.103",
                    ),
                ]}),
            ),
            (
                "/api/v3/post",
                json!({"post_view": {"counts": {"upvotes": 2, "downvotes": 1}}}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 43).await;
    let actor = format!("{base}/actor");
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let comment_uri = format!("{base}/comment/101");
    sqlx::query(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, created_at) \
         VALUES ($1,'original','<p>original</p>','public',false,$2,$2,now())",
    )
    .bind(account_id)
    .bind(&comment_uri)
    .execute(&env.state.db)
    .await
    .unwrap();
    let token = register(&env.app, "lemmymoderation", "lemmymoderation@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let existing: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri = $1 AND NOT tombstone")
            .bind(&comment_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(existing.as_deref(), Some("<p>original</p>"));
    assert!(
        status_id_by_uri(&env.state.db, &format!("{base}/comment/102"))
            .await
            .is_none(),
        "removed rows must not materialize from REST"
    );
    let live: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri = $1 AND NOT tombstone")
            .bind(format!("{base}/comment/103"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(live.as_deref(), Some("<p>live comment</p>"));
}

/// Announced votes are only a hint that the cached REST snapshot may be
/// stale. They must never increment display counters (a later snapshot
/// may already include the vote), and they must never touch local rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_votes_only_mark_remote_counts_stale() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let group_actor = "https://lemmy.example/c/rust";
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('lemmy.example','rust',$1,$1,'','Group')",
    )
    .bind(group_actor)
    .execute(&env.state.db)
    .await
    .unwrap();
    let author_actor = "https://lemmy.example/u/author";
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('lemmy.example','author',$1,$1,'')",
    )
    .bind(author_actor)
    .execute(&env.state.db)
    .await
    .unwrap();
    let author_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id=$1")
        .bind(author_actor)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let target_uri = "https://lemmy.example/post/42";
    let target_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, \
             created_at, remote_likes_count, remote_downvotes_count, remote_counts_fetched_at) \
         VALUES ($1,'remote','<p>remote</p>','public',false,$2,$2,now(),8,3,now()) RETURNING id",
    )
    .bind(author_id)
    .bind(target_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let voter = "https://lemmy.example/u/voter";
    for inner in [
        json!({"type":"Like", "actor": voter, "object": target_uri}),
        json!({"type":"Dislike", "actor": voter, "object": target_uri}),
        json!({
            "type":"Undo", "actor": voter,
            "object": {"type":"Dislike", "actor": voter, "object": target_uri}
        }),
    ] {
        sqlx::query("UPDATE statuses SET remote_counts_stale=false WHERE id=$1")
            .bind(target_id)
            .execute(&env.state.db)
            .await
            .unwrap();
        let raw = json!({
            "id": format!("https://lemmy.example/activities/{}", uuid::Uuid::new_v4()),
            "type": "Announce",
            "actor": group_actor,
            "object": inner,
        });
        let activity = pubby_sdk::Activity::from_json(&raw);
        assert!(
            yonder::groups::announce::ingest_announce(
                &env.state.ap.clone().unwrap().core,
                &activity
            )
            .await
            .unwrap(),
            "group vote Announce should be handled"
        );
        let (likes, downvotes, stale, stale_at): (Option<i32>, Option<i32>, bool, bool) =
            sqlx::query_as(
                "SELECT remote_likes_count, remote_downvotes_count, remote_counts_stale, \
                 remote_counts_stale_at IS NOT NULL \
                 FROM statuses WHERE id=$1",
            )
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert_eq!(likes, Some(8), "announced votes never increment");
        assert_eq!(downvotes, Some(3), "announced votes never increment");
        assert!(stale, "announced vote should mark the snapshot stale");
        assert!(stale_at, "the stale mark records when it was set");
    }

    let local_account: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (username, actor_id, url, inbox) \
         VALUES ('localauthor','http://localhost:4000/ap/users/localauthor','', '') RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let local_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, created_at) \
         VALUES ($1,'local','<p>local</p>','public',true,'local-vote-target','',now()) RETURNING id",
    )
    .bind(local_account)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let raw = json!({
        "id": format!("https://lemmy.example/activities/{}", uuid::Uuid::new_v4()),
        "type": "Announce",
        "actor": group_actor,
        "object": {"type":"Dislike", "actor": voter, "object": "local-vote-target"},
    });
    let activity = pubby_sdk::Activity::from_json(&raw);
    assert!(yonder::groups::announce::ingest_announce(
        &env.state.ap.clone().unwrap().core,
        &activity
    )
    .await
    .unwrap());
    let (stale, favourites, downvotes): (bool, i32, i32) = sqlx::query_as(
        "SELECT remote_counts_stale, favourites_count, downvotes_count FROM statuses WHERE id=$1",
    )
    .bind(local_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!stale, "local targets are outside the remote-count cache");
    assert_eq!(favourites, 0);
    assert_eq!(downvotes, 0);
}

/// A double capability probe: v3 404 falls through to v4, whose bare
/// array shape is accepted. This is the Lemmy-1.0 compatibility path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_v4_fallback_accepts_bare_comment_array() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/7",
                json!({
                    "id": format!("{base}/post/7"),
                    "type": "Page",
                    "name": "Lemmy v4 post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
            (
                "/api/v4/comment/list",
                json!([lemmy_comment_view(
                    11,
                    format!("{base}/comment/11"),
                    format!("{base}/actor"),
                    String::new(),
                    "<p>v4 bare-array comment</p>",
                    "0.11",
                ),]),
            ),
            (
                "/api/v4/post",
                json!({"post_view": {"counts": {"upvotes": 4, "downvotes": 1, "score": 3}}}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 7).await;
    let token = register(&env.app, "lemmyv4", "lemmyv4@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{base}/comment/11"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(content.as_deref(), Some("<p>v4 bare-array comment</p>"));
    let (likes, downvotes): (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT remote_likes_count, remote_downvotes_count FROM statuses WHERE id=$1",
    )
    .bind(post_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(likes, Some(4));
    assert_eq!(downvotes, Some(1));
}

/// When both REST API versions are absent the Lemmy-looking host is
/// only capability-negative, not unusable: expansion falls back to the
/// ordinary AP `replies` collection when one exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_double_404_falls_back_to_ap_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/9",
                json!({
                    "id": format!("{base}/post/9"),
                    "type": "Page",
                    "name": "Capability-negative post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "replies": {
                        "items": [{
                            "id": format!("{base}/comment/21"),
                            "type": "Note",
                            "attributedTo": format!("{base}/actor"),
                            "content": "<p>AP fallback comment</p>",
                            "published": "2026-10-30T11:00:00Z",
                            "inReplyTo": format!("{base}/post/9"),
                            "to": ["https://www.w3.org/ns/activitystreams#Public"],
                        }],
                    },
                }),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 9).await;
    let token = register(&env.app, "lemmyfallback", "lemmyfallback@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{base}/comment/21"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(content.as_deref(), Some("<p>AP fallback comment</p>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_budget_shortfall_falls_back_to_ap_replies_and_defers_counts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env_with_config(|config| {
        config.remote_context.quick_max_fetches = 2;
    })
    .await
    else {
        return;
    };

    let replies_base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/51",
                json!({
                    "id": format!("{base}/post/51"),
                    "type": "Page",
                    "name": "Budgeted reply fallback post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "replies": format!("{base}/replies/post51"),
                }),
            ),
            (
                "/replies/post51",
                json!({
                    "type": "Collection",
                    "items": [{
                        "id": format!("{base}/comment/21"),
                        "type": "Note",
                        "attributedTo": format!("{base}/actor"),
                        "content": "<p>budget fallback reply</p>",
                        "published": "2026-10-30T11:00:00Z",
                        "inReplyTo": format!("{base}/post/51"),
                        "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    }],
                }),
            ),
        ]
    })
    .await;
    let counts_base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/52",
                json!({
                    "id": format!("{base}/post/52"),
                    "type": "Page",
                    "name": "Budgeted count fallback post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "likes": format!("{base}/likes/post52"),
                }),
            ),
            (
                "/likes/post52",
                json!({"type": "Collection", "totalItems": 7}),
            ),
        ]
    })
    .await;

    for base in [&replies_base, &counts_base] {
        let host = base.trim_start_matches("http://");
        yonder::cache::RedisCache::new(env.state.redis.clone())
            .set(
                &format!("nodeinfo:software:{host}"),
                &json!({"s": "lemmy"}),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
    }
    let replies_status_id = seed_remote_lemmy_post(&env.state.db, &replies_base, 51).await;
    let counts_status_id = seed_remote_lemmy_post(&env.state.db, &counts_base, 52).await;
    let token = register(&env.app, "lemmybudget", "lemmybudget@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{replies_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{replies_base}/comment/21"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(content.as_deref(), Some("<p>budget fallback reply</p>"));

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{counts_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (likes, stale): (Option<i32>, bool) =
        sqlx::query_as("SELECT remote_likes_count, remote_counts_stale FROM statuses WHERE id=$1")
            .bind(counts_status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    // Lemmy-like rows never take AP `likes` totals: the REST probe was
    // budget-skipped, so the counts stay unset and stale for a retry.
    assert_eq!(likes, None);
    assert!(stale);
}

/// Seed a remote status row at an arbitrary URI, creating the author
/// account it needs.
async fn seed_remote_status_at(db: &PgPool, base: &str, username: &str, uri: &str) -> i64 {
    let actor = format!("{base}/{username}");
    let domain = base.trim_start_matches("http://").to_string();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'')",
    )
    .bind(&domain)
    .bind(username)
    .bind(&actor)
    .execute(db)
    .await
    .unwrap();
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor)
        .fetch_one(db)
        .await
        .unwrap();
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, \
             created_at, remote_counts_fetched_at, remote_counts_stale) \
         VALUES ($1,'remote post','<p>remote post</p>','public',false,$2,$2,now(),now(),true) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(uri)
    .fetch_one(db)
    .await
    .unwrap()
}

/// A document whose `id` claims a `/post/{n}` on another host must not
/// become the REST anchor: neither backend selection nor the unsigned
/// REST GETs may follow an unverified claimed origin (review-05 W-A).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_unverified_anchor_id_does_not_trigger_rest_calls() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    // The claimed origin advertises Lemmy and serves REST endpoints
    // that would materialize a hijacked comment if the anchor were
    // trusted on its claimed id alone.
    let claimed_base = serve_docs(|base| {
        vec![
            (
                "/api/v3/comment/list",
                json!({"comments": [lemmy_comment_view(
                    5,
                    format!("{base}/comment/5"),
                    format!("{base}/u/voter"),
                    String::new(),
                    "<p>REST HIJACK</p>",
                    "0.5",
                )]}),
            ),
            (
                "/api/v3/post",
                json!({"post_view": {"counts": {"upvotes": 9, "downvotes": 0}}}),
            ),
        ]
    })
    .await;

    // The fetch origin is a plain AP host; its post document claims the
    // Lemmy host's `/post/99` id.
    let base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/objects/evil",
                json!({
                    "id": format!("{claimed_base}/post/99"),
                    "type": "Page",
                    "name": "Cross-host anchor post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "replies": {
                        "items": [{
                            "id": format!("{base}/comment/21"),
                            "type": "Note",
                            "attributedTo": format!("{base}/actor"),
                            "content": "<p>AP fallback comment</p>",
                            "published": "2026-10-30T11:00:00Z",
                            "inReplyTo": format!("{base}/objects/evil"),
                            "to": ["https://www.w3.org/ns/activitystreams#Public"],
                        }],
                    },
                }),
            ),
        ]
    })
    .await;

    for (base_url, software) in [(&claimed_base, "lemmy"), (&base, "mastodon")] {
        let host = base_url.trim_start_matches("http://");
        yonder::cache::RedisCache::new(env.state.redis.clone())
            .set(
                &format!("nodeinfo:software:{host}"),
                &json!({"s": software}),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
    }
    let post_status_id = seed_remote_status_at(
        &env.state.db,
        &base,
        "actor",
        &format!("{base}/objects/evil"),
    )
    .await;
    let token = register(&env.app, "lemmyanchor", "lemmyanchor@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert!(
        status_id_by_uri(&env.state.db, &format!("{claimed_base}/comment/5"))
            .await
            .is_none(),
        "an unverified anchor id must not trigger REST hydration on the claimed host"
    );
    let content: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{base}/comment/21"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        content.as_deref(),
        Some("<p>AP fallback comment</p>"),
        "the walk still completes through the AP replies collection"
    );
    let (likes, downvotes): (Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT remote_likes_count, remote_downvotes_count FROM statuses WHERE id=$1",
    )
    .bind(post_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        likes, None,
        "no REST count probe may fire against the claimed host"
    );
    assert_eq!(downvotes, None);
}

/// A 5xx or malformed comment-list response is a failed backend pass:
/// the walk falls back to the AP `replies` collection instead of
/// dropping the thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_failed_comment_list_falls_back_to_ap_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_raw(|base| {
        let actor = actor_doc(base, "actor");
        let post61 = json!({
            "id": format!("{base}/post/61"),
            "type": "Page",
            "name": "Failed REST post",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>post body</p>",
            "published": "2026-10-30T10:00:00Z",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "replies": {
                "items": [{
                    "id": format!("{base}/comment/611"),
                    "type": "Note",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>AP fallback for 5xx</p>",
                    "published": "2026-10-30T11:00:00Z",
                    "inReplyTo": format!("{base}/post/61"),
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }],
            },
        });
        let post62 = json!({
            "id": format!("{base}/post/62"),
            "type": "Page",
            "name": "Malformed REST post",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>post body</p>",
            "published": "2026-10-30T10:00:00Z",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "replies": {
                "items": [{
                    "id": format!("{base}/comment/621"),
                    "type": "Note",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>AP fallback for malformed</p>",
                    "published": "2026-10-30T11:00:00Z",
                    "inReplyTo": format!("{base}/post/62"),
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }],
            },
        });
        vec![
            (
                "/actor",
                Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
            ),
            (
                "/post/61",
                Arc::new(move |_| Json(post61.clone()).into_response()) as RawRoute,
            ),
            (
                "/post/62",
                Arc::new(move |_| Json(post62.clone()).into_response()) as RawRoute,
            ),
            (
                "/api/v3/comment/list",
                Arc::new(move |query: Option<String>| {
                    if query.as_deref().is_some_and(|q| q.contains("post_id=61")) {
                        (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
                    } else {
                        (StatusCode::OK, "<this is not json").into_response()
                    }
                }) as RawRoute,
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post61_id = seed_remote_lemmy_post(&env.state.db, &base, 61).await;
    // The second post shares the mock origin's actor account.
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/actor"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let post62_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, \
             local, uri, url, created_at, remote_counts_fetched_at, remote_counts_stale) \
         VALUES ($1,'remote post','<p>remote post</p>','public',false,$2,$2,now(),now(),true) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(format!("{base}/post/62"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let token = register(&env.app, "lemmyfailed", "lemmyfailed@test.local").await;

    for (post_id, comment_uri, expected) in [
        (
            post61_id,
            format!("{base}/comment/611"),
            "<p>AP fallback for 5xx</p>",
        ),
        (
            post62_id,
            format!("{base}/comment/621"),
            "<p>AP fallback for malformed</p>",
        ),
    ] {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/statuses/{post_id}/context"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let content: Option<String> =
            sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
                .bind(&comment_uri)
                .fetch_optional(&env.state.db)
                .await
                .unwrap();
        assert_eq!(content.as_deref(), Some(expected), "{comment_uri}");
    }
}

/// A comment-list redirect that leaves the post's origin fails closed:
/// the redirect target's payload is ignored and the AP `replies`
/// fallback runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_cross_origin_list_redirect_fails_closed() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let hijack_base = serve_docs(|base| {
        vec![(
            "/api/v3/comment/list",
            json!({"comments": [lemmy_comment_view(
                7,
                format!("{base}/comment/7"),
                format!("{base}/u/voter"),
                String::new(),
                "<p>REDIRECT HIJACK</p>",
                "0.7",
            )]}),
        )]
    })
    .await;

    let base = serve_raw(|base| {
        let actor = actor_doc(base, "actor");
        let post = json!({
            "id": format!("{base}/post/71"),
            "type": "Page",
            "name": "Redirecting REST post",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>post body</p>",
            "published": "2026-10-30T10:00:00Z",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "replies": {
                "items": [{
                    "id": format!("{base}/comment/71"),
                    "type": "Note",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>AP fallback after redirect</p>",
                    "published": "2026-10-30T11:00:00Z",
                    "inReplyTo": format!("{base}/post/71"),
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }],
            },
        });
        let redirect_target = format!("{hijack_base}/api/v3/comment/list");
        vec![
            (
                "/actor",
                Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
            ),
            (
                "/post/71",
                Arc::new(move |_| Json(post.clone()).into_response()) as RawRoute,
            ),
            (
                "/api/v3/comment/list",
                Arc::new(move |_| {
                    axum::response::Redirect::temporary(&redirect_target).into_response()
                }) as RawRoute,
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 71).await;
    let token = register(&env.app, "lemmyredirect", "lemmyredirect@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert!(
        status_id_by_uri(&env.state.db, &format!("{hijack_base}/comment/7"))
            .await
            .is_none(),
        "a cross-origin redirect must not serve the hijacked comment list"
    );
    let content: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{base}/comment/71"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        content.as_deref(),
        Some("<p>AP fallback after redirect</p>")
    );
}

/// A full REST page is conservatively truncated to the shallowest
/// comments — the API has no reliable cursor contract across the
/// supported versions, so a full page marks the walk partial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_full_page_truncates_to_shallowest_comments() {
    let _permit = harness::acquire().await;
    // limit = breadth * (depth + 1) = 2 * 3 = 6
    let Some(env) = test_env_with_config(|config| {
        config.remote_context.descendant_breadth = 2;
    })
    .await
    else {
        return;
    };

    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        let paths = [
            "0.101",
            "0.102",
            "0.103",
            "0.101.104",
            "0.102.105",
            "0.103.106",
            "0.101.107",
        ];
        let comments: Vec<Value> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                lemmy_comment_view(
                    101 + i as u64,
                    format!("{base}/comment/{}", 101 + i),
                    format!("{base}/actor"),
                    community.clone(),
                    &format!("<p>comment {}</p>", 101 + i),
                    path,
                )
            })
            .collect();
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/81",
                json!({
                    "id": format!("{base}/post/81"),
                    "type": "Page",
                    "name": "Overflowing REST post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
            ("/api/v3/comment/list", json!({"comments": comments})),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 81).await;
    let token = register(&env.app, "lemmytruncate", "lemmytruncate@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for id in 101..=106 {
        let content: Option<String> =
            sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
                .bind(format!("{base}/comment/{id}"))
                .fetch_optional(&env.state.db)
                .await
                .unwrap();
        assert_eq!(
            content.as_deref(),
            Some(format!("<p>comment {id}</p>").as_str()),
            "{base}/comment/{id}"
        );
    }
    assert!(
        status_id_by_uri(&env.state.db, &format!("{base}/comment/107"))
            .await
            .is_none(),
        "the deepest comment of a full page must be truncated away"
    );
}

/// Entering a Lemmy thread through a foreign-hosted comment anchors the
/// REST backend on the climbed `/post/{n}` ancestor, and the lazy count
/// refresh probes the comment's own origin (`/comment?id=`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_comment_target_refreshes_counts_from_its_own_origin() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let post_base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/91",
                json!({
                    "id": format!("{base}/post/91"),
                    "type": "Page",
                    "name": "Anchored REST post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "audience": community,
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "cc": [community],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [lemmy_comment_view(
                    92,
                    format!("{base}/comment/92"),
                    format!("{base}/actor"),
                    format!("{base}/c/rust"),
                    "<p>same-host comment</p>",
                    "0.92",
                )]}),
            ),
        ]
    })
    .await;

    // The comment lives on its author's instance; the count probe must
    // go back to this origin, not the post's.
    let comment_base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "author")),
            (
                "/comment/33",
                json!({
                    "id": format!("{base}/comment/33"),
                    "type": "Note",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>foreign comment</p>",
                    "published": "2026-10-30T12:00:00Z",
                    "inReplyTo": format!("{post_base}/post/91"),
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
            (
                "/api/v3/comment",
                json!({"comment_view": {"counts": {"upvotes": 5, "downvotes": 1, "score": 4}}}),
            ),
        ]
    })
    .await;

    let post_host = post_base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{post_host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    seed_remote_lemmy_post(&env.state.db, &post_base, 91).await;
    let comment_status_id = seed_remote_status_at(
        &env.state.db,
        &comment_base,
        "author",
        &format!("{comment_base}/comment/33"),
    )
    .await;
    let token = register(&env.app, "lemmycomment", "lemmycomment@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{comment_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (likes, downvotes, stale): (Option<i32>, Option<i32>, bool) = sqlx::query_as(
        "SELECT remote_likes_count, remote_downvotes_count, remote_counts_stale \
         FROM statuses WHERE id=$1",
    )
    .bind(comment_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(likes, Some(5), "the comment's own origin supplies counts");
    assert_eq!(downvotes, Some(1));
    assert!(!stale, "an authoritative probe clears the stale marker");
    let hydrated: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
            .bind(format!("{post_base}/comment/92"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        hydrated.as_deref(),
        Some("<p>same-host comment</p>"),
        "the climbed post anchor still drives REST hydration"
    );
}

/// A stale mark set while the count probe is in flight (simulated by a
/// future `remote_counts_stale_at`) survives the refresh: the snapshot
/// write is skipped and the row stays due (review-05 W-B).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_count_refresh_does_not_clear_a_concurrent_stale_mark() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_docs(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/95",
                json!({
                    "id": format!("{base}/post/95"),
                    "type": "Page",
                    "name": "Racing REST post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
            (
                "/api/v3/post",
                json!({"post_view": {"counts": {"upvotes": 12, "downvotes": 2}}}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 95).await;
    // A stale mark dated after the probe started — the deterministic
    // stand-in for a vote announced mid-probe.
    sqlx::query(
        "UPDATE statuses SET remote_counts_stale_at = now() + interval '1 hour' WHERE id = $1",
    )
    .bind(post_status_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let token = register(&env.app, "lemmyrace", "lemmyrace@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (likes, downvotes, stale): (Option<i32>, Option<i32>, bool) = sqlx::query_as(
        "SELECT remote_likes_count, remote_downvotes_count, remote_counts_stale \
         FROM statuses WHERE id=$1",
    )
    .bind(post_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        likes, None,
        "a snapshot fetched while a vote was announced must not be cached"
    );
    assert_eq!(downvotes, None);
    assert!(
        stale,
        "the concurrent stale mark must survive the refresh write"
    );
}

/// Backend selection is gated on a Lemmy-shaped object id: a plain
/// Mastodon-style thread never pays the NodeInfo probe, even when the
/// host would advertise `lemmy` (review-05 W-1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mastodon_walk_does_not_probe_nodeinfo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let nodeinfo_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let base = serve_raw(|base| {
        let actor = actor_doc(base, "actor");
        let root = json!({
            "id": format!("{base}/objects/root"),
            "type": "Note",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>root</p>",
            "published": "2026-10-30T10:00:00Z",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "replies": {"items": [format!("{base}/objects/leaf")]},
        });
        let leaf = json!({
            "id": format!("{base}/objects/leaf"),
            "type": "Note",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>leaf</p>",
            "published": "2026-10-30T11:00:00Z",
            "inReplyTo": format!("{base}/objects/root"),
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
        });
        let well_known = json!({
            "links": [{
                "rel": "http://nodeinfo.diaspora.software/ns/schema/2.1",
                "href": format!("{base}/nodeinfo/2.1"),
            }],
        });
        let nodeinfo_doc = json!({"software": {"name": "lemmy", "version": "0.19.0"}});
        let mut routes: Vec<(&'static str, RawRoute)> = vec![
            (
                "/actor",
                Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
            ),
            (
                "/objects/root",
                Arc::new(move |_| Json(root.clone()).into_response()) as RawRoute,
            ),
            (
                "/objects/leaf",
                Arc::new(move |_| Json(leaf.clone()).into_response()) as RawRoute,
            ),
        ];
        for (path, doc) in [
            ("/.well-known/nodeinfo", well_known),
            ("/nodeinfo/2.1", nodeinfo_doc),
        ] {
            let hits = nodeinfo_hits.clone();
            routes.push((
                path,
                Arc::new(move |_| {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(doc.clone()).into_response()
                }) as RawRoute,
            ));
        }
        routes
    })
    .await;

    let root_id = seed_remote_status(&env.state.db, &base, "root").await;
    let token = register(&env.app, "apwalker", "apwalker@test.local").await;
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{root_id}/fetch_remote_context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["imported"].as_i64().unwrap(), 1, "{body}");
    assert!(
        status_id_by_uri(&env.state.db, &format!("{base}/objects/leaf"))
            .await
            .is_some(),
        "the AP replies walk must still materialize the leaf"
    );
    assert_eq!(
        nodeinfo_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a thread with no Lemmy-shaped object id must not pay the NodeInfo probe"
    );
}

/// A cross-origin redirect on the *count* probe fails closed exactly
/// like the comment list: the forged totals are never stored and the
/// stale mark survives (review-05 I-9 test gap).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_cross_origin_count_redirect_is_not_trusted() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let hijack_base = serve_docs(|_| {
        vec![(
            "/api/v3/post",
            json!({"post_view": {"counts": {"upvotes": 9999, "downvotes": 0, "score": 9999}}}),
        )]
    })
    .await;

    let base = serve_raw(|base| {
        let actor = actor_doc(base, "actor");
        let post = json!({
            "id": format!("{base}/post/73"),
            "type": "Page",
            "name": "Redirecting count probe",
            "attributedTo": format!("{base}/actor"),
            "content": "<p>post body</p>",
            "published": "2026-10-30T10:00:00Z",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
        });
        let redirect_target = format!("{hijack_base}/api/v3/post");
        vec![
            (
                "/actor",
                Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
            ),
            (
                "/post/73",
                Arc::new(move |_| Json(post.clone()).into_response()) as RawRoute,
            ),
            (
                "/api/v3/comment/list",
                Arc::new(move |_| Json(json!({"comments": []})).into_response()) as RawRoute,
            ),
            (
                "/api/v3/post",
                Arc::new(move |_| {
                    axum::response::Redirect::temporary(&redirect_target).into_response()
                }) as RawRoute,
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 73).await;
    let token = register(&env.app, "countredirect", "countredirect@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let row: (Option<i32>, bool) = sqlx::query_as(
        "SELECT remote_likes_count, remote_counts_stale FROM statuses WHERE id = $1",
    )
    .bind(post_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        row.0, None,
        "a cross-origin count redirect must not store the forged totals"
    );
    assert!(
        row.1,
        "the stale mark survives because no authoritative refresh completed"
    );
}

/// Depth is enforced locally even when the remote API ignores
/// `max_depth`: rows deeper than the configured descendant depth are
/// not materialized (review-05 test gap 3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_enforces_depth_locally() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        vec![
            ("/actor", actor_doc(base, "actor")),
            ("/c/rust", group_actor_doc(base, "rust")),
            (
                "/post/74",
                json!({
                    "id": format!("{base}/post/74"),
                    "type": "Page",
                    "name": "Deep thread",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "audience": community,
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "cc": [community],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [
                    lemmy_comment_view(
                        101,
                        format!("{base}/comment/101"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>depth one</p>",
                        "0.101",
                    ),
                    lemmy_comment_view(
                        102,
                        format!("{base}/comment/102"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>depth two</p>",
                        "0.101.102",
                    ),
                    lemmy_comment_view(
                        103,
                        format!("{base}/comment/103"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>depth three</p>",
                        "0.101.102.103",
                    ),
                ]}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 74).await;
    let token = register(&env.app, "depthreader", "depthreader@test.local").await;

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // `descendant_depth` defaults to 2: the depth-3 row the server
    // wrongly included must not materialize.
    for uri in [format!("{base}/comment/101"), format!("{base}/comment/102")] {
        assert!(
            status_id_by_uri(&env.state.db, &uri).await.is_some(),
            "{uri} should materialize"
        );
    }
    assert!(
        status_id_by_uri(&env.state.db, &format!("{base}/comment/103"))
            .await
            .is_none(),
        "a row deeper than the configured depth must not materialize"
    );
}

/// An already-local comment whose parent link landed is not rewritten
/// by the REST payload — only orphans are re-ingested so their parent
/// link is repaired (review-05 W-2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_linked_rows_not_rewritten_orphans_repaired() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        vec![
            ("/actor", actor_doc(base, "actor")),
            ("/c/rust", group_actor_doc(base, "rust")),
            (
                "/post/75",
                json!({
                    "id": format!("{base}/post/75"),
                    "type": "Page",
                    "name": "Rewalked thread",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "audience": community,
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "cc": [community],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [
                    lemmy_comment_view(
                        101,
                        format!("{base}/comment/101"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>REST rewrite 101</p>",
                        "0.101",
                    ),
                    lemmy_comment_view(
                        102,
                        format!("{base}/comment/102"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>REST rewrite 102</p>",
                        "0.101.102",
                    ),
                ]}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 75).await;
    let account_id: i64 = sqlx::query_scalar("SELECT account_id FROM statuses WHERE id = $1")
        .bind(post_status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    // Comment 101 already exists with its parent link landed; comment
    // 102 exists as an orphan (`in_reply_to_id` NULL).
    let comment_101: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, \
             created_at, in_reply_to_id) \
         VALUES ($1,'original 101','<p>original 101</p>','public',false,$2,$2,now(),$3) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(format!("{base}/comment/101"))
    .bind(post_status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, \
             created_at) \
         VALUES ($1,'original 102','<p>original 102</p>','public',false,$2,$2,now())",
    )
    .bind(account_id)
    .bind(format!("{base}/comment/102"))
    .execute(&env.state.db)
    .await
    .unwrap();

    let token = register(&env.app, "rewalkreader", "rewalkreader@test.local").await;
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let content_101: String = sqlx::query_scalar("SELECT content_html FROM statuses WHERE id = $1")
        .bind(comment_101)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        content_101, "<p>original 101</p>",
        "a linked row must not be rewritten by the REST payload"
    );
    let orphan: (String, Option<i64>) = sqlx::query_as(
        "SELECT content_html, in_reply_to_id FROM statuses \
         WHERE uri = $1 AND NOT tombstone",
    )
    .bind(format!("{base}/comment/102"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        orphan.0, "<p>REST rewrite 102</p>",
        "an orphan is still re-ingested from the REST payload"
    );
    assert_eq!(
        orphan.1,
        Some(comment_101),
        "the re-ingest repairs the orphan's parent link"
    );
}

/// A 2xx `comment/list` body with an unrecognised envelope, a bare
/// `null`, or a non-empty page with no usable row is remote drift. It
/// must fail the probe and fall back to the AP `replies` collection,
/// not read as an empty thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_unrecognised_list_shape_falls_back_to_ap_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_raw(|base| {
        let actor = actor_doc(base, "actor");
        let post_with_reply = |post_id: u64, reply_id: u64| {
            json!({
                "id": format!("{base}/post/{post_id}"),
                "type": "Page",
                "name": "Drifted REST post",
                "attributedTo": format!("{base}/actor"),
                "content": "<p>post body</p>",
                "published": "2026-10-30T10:00:00Z",
                "to": ["https://www.w3.org/ns/activitystreams#Public"],
                "replies": {
                    "items": [{
                        "id": format!("{base}/comment/{reply_id}"),
                        "type": "Note",
                        "attributedTo": format!("{base}/actor"),
                        "content": format!("<p>AP fallback {reply_id}</p>"),
                        "published": "2026-10-30T11:00:00Z",
                        "inReplyTo": format!("{base}/post/{post_id}"),
                        "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    }],
                },
            })
        };
        let posts = [
            (63, 631, post_with_reply(63, 631)),
            (64, 641, post_with_reply(64, 641)),
            (65, 651, post_with_reply(65, 651)),
        ];
        let mut routes: Vec<(&'static str, RawRoute)> = vec![(
            "/actor",
            Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
        )];
        for (path, doc) in [
            ("/post/63", posts[0].2.clone()),
            ("/post/64", posts[1].2.clone()),
            ("/post/65", posts[2].2.clone()),
        ] {
            routes.push((
                path,
                Arc::new(move |_| Json(doc.clone()).into_response()) as RawRoute,
            ));
        }
        routes.push((
            "/api/v3/comment/list",
            Arc::new(move |query: Option<String>| {
                let query = query.unwrap_or_default();
                let body = if query.contains("post_id=63") {
                    json!({"data": "unexpected"})
                } else if query.contains("post_id=64") {
                    Value::Null
                } else {
                    json!({"comments": [{"foo": 1}]})
                };
                Json(body).into_response()
            }) as RawRoute,
        ));
        routes
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post63_id = seed_remote_lemmy_post(&env.state.db, &base, 63).await;
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/actor"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let mut post_ids = vec![(63, post63_id)];
    for post_id in [64, 65] {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO statuses (account_id, content, content_html, visibility, \
                 local, uri, url, created_at, remote_counts_fetched_at, remote_counts_stale) \
             VALUES ($1,'remote post','<p>remote post</p>','public',false,$2,$2,now(),now(),true) \
             RETURNING id",
        )
        .bind(account_id)
        .bind(format!("{base}/post/{post_id}"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        post_ids.push((post_id, id));
    }
    let token = register(&env.app, "lemmydrift", "lemmydrift@test.local").await;

    for (post_id, status_id) in post_ids {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/statuses/{status_id}/context"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let comment_uri = format!("{base}/comment/{post_id}1");
        let content: Option<String> =
            sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri=$1 AND NOT tombstone")
                .bind(&comment_uri)
                .fetch_optional(&env.state.db)
                .await
                .unwrap();
        assert_eq!(
            content.as_deref(),
            Some(format!("<p>AP fallback {post_id}1</p>").as_str()),
            "{comment_uri}"
        );
    }
}

/// An orphan whose parent never materializes is not rewritten on every
/// walk: the REST payload would bump its `updated_at` without ever
/// repairing the parent link. Its resolvable sibling still hydrates.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_unresolved_orphan_is_not_rewritten() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let base = serve_docs(|base| {
        let community = format!("{base}/c/rust");
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/76",
                json!({
                    "id": format!("{base}/post/76"),
                    "type": "Page",
                    "name": "Orphan thread",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "audience": community,
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "cc": [community],
                }),
            ),
            (
                "/api/v3/comment/list",
                json!({"comments": [
                    lemmy_comment_view(
                        761,
                        format!("{base}/comment/761"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>REST 761</p>",
                        "0.761",
                    ),
                    // Parent 760 is absent from the page and never local.
                    lemmy_comment_view(
                        762,
                        format!("{base}/comment/762"),
                        format!("{base}/actor"),
                        community.clone(),
                        "<p>REST 762</p>",
                        "0.760.762",
                    ),
                ]}),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 76).await;
    let account_id: i64 = sqlx::query_scalar("SELECT account_id FROM statuses WHERE id = $1")
        .bind(post_status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO statuses (account_id, content, content_html, visibility, local, uri, url, \
             created_at, updated_at) \
         VALUES ($1,'original 762','<p>original 762</p>','public',false,$2,$2,now(), \
             '2020-01-01T00:00:00Z')",
    )
    .bind(account_id)
    .bind(format!("{base}/comment/762"))
    .execute(&env.state.db)
    .await
    .unwrap();

    let token = register(&env.app, "orphanreader", "orphanreader@test.local").await;
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sibling: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE uri = $1 AND NOT tombstone")
            .bind(format!("{base}/comment/761"))
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    assert_eq!(sibling.as_deref(), Some("<p>REST 761</p>"));
    let (orphan_content, untouched): (String, bool) = sqlx::query_as(
        "SELECT content_html, updated_at = '2020-01-01T00:00:00Z'::timestamptz \
         FROM statuses WHERE uri = $1 AND NOT tombstone",
    )
    .bind(format!("{base}/comment/762"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(orphan_content, "<p>original 762</p>");
    assert!(untouched, "an unresolved orphan must not be rewritten");
}

/// List-row display counts are not rewritten on every walk: an
/// unchanged row inside the counts grace window keeps its
/// `remote_counts_fetched_at` (no read-path write churn), a snapshot
/// past grace re-confirms and advances the timestamp, and changed
/// totals always land.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_display_counts_not_rewritten_when_unchanged() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    let upvotes = Arc::new(std::sync::atomic::AtomicI64::new(5));
    let base = {
        let upvotes = upvotes.clone();
        serve_raw(move |base| {
            let community = format!("{base}/c/rust");
            let actor = actor_doc(base, "actor");
            let post = json!({
                "id": format!("{base}/post/77"),
                "type": "Page",
                "name": "Count rewalk thread",
                "attributedTo": format!("{base}/actor"),
                "content": "<p>post body</p>",
                "published": "2026-10-30T10:00:00Z",
                "audience": community,
                "to": ["https://www.w3.org/ns/activitystreams#Public"],
                "cc": [community],
            });
            let comment_view = lemmy_comment_view(
                771,
                format!("{base}/comment/771"),
                format!("{base}/actor"),
                community.clone(),
                "<p>counted comment</p>",
                "0.771",
            );
            let list_upvotes = upvotes.clone();
            vec![
                (
                    "/actor",
                    Arc::new(move |_| Json(actor.clone()).into_response()) as RawRoute,
                ),
                (
                    "/post/77",
                    Arc::new(move |_| Json(post.clone()).into_response()) as RawRoute,
                ),
                (
                    "/api/v3/comment/list",
                    Arc::new(move |_| {
                        let mut view = comment_view.clone();
                        view["counts"]["upvotes"] =
                            json!(list_upvotes.load(std::sync::atomic::Ordering::SeqCst));
                        Json(json!({"comments": [view]})).into_response()
                    }) as RawRoute,
                ),
            ]
        })
        .await
    };
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 77).await;
    let token = register(&env.app, "countrewalker", "countrewalker@test.local").await;
    let comment_uri = format!("{base}/comment/771");
    async fn read_counts(
        db: &PgPool,
        uri: &str,
    ) -> (
        Option<i32>,
        Option<i32>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) {
        sqlx::query_as(
            "SELECT remote_likes_count, remote_downvotes_count, remote_counts_fetched_at \
             FROM statuses WHERE uri = $1",
        )
        .bind(uri)
        .fetch_one(db)
        .await
        .unwrap()
    }

    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = read_counts(&env.state.db, &comment_uri).await;
    assert_eq!(first.0, Some(5));
    assert_eq!(first.1, Some(0));
    let t1 = first.2.expect("the first walk writes the snapshot time");

    // Unchanged payload, still inside the counts grace window: the
    // re-walk must not touch the row at all.
    sqlx::query("UPDATE status_expansions SET subtree_done_at = now() - interval '1 hour'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = read_counts(&env.state.db, &comment_uri).await;
    assert_eq!(
        second.2,
        Some(t1),
        "an unchanged row inside the grace window must not be rewritten"
    );

    // A snapshot past grace re-confirms: totals unchanged but the
    // fetch time advances.
    sqlx::query(
        "UPDATE statuses SET remote_counts_fetched_at = now() - interval '2 hours' \
         WHERE uri = $1",
    )
    .bind(&comment_uri)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE status_expansions SET subtree_done_at = now() - interval '1 hour'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let third = read_counts(&env.state.db, &comment_uri).await;
    assert_eq!(third.0, Some(5));
    assert!(
        third.2 > Some(t1),
        "a past-grace snapshot re-confirms and refreshes the fetch time"
    );

    // Changed totals always land, even inside the grace window.
    upvotes.store(9, std::sync::atomic::Ordering::SeqCst);
    sqlx::query("UPDATE status_expansions SET subtree_done_at = now() - interval '1 hour'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{post_status_id}/context"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fourth = read_counts(&env.state.db, &comment_uri).await;
    assert_eq!(fourth.0, Some(9));
    assert!(fourth.2 > Some(t1));
}

/// Like [`serve_docs`], but every unknown path answers 404 and `/api/`
/// hits are counted — the capability probes the negative-cache test observes.
async fn serve_docs_counting_api(
    build: impl FnOnce(&str) -> Vec<(&'static str, Value)>,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut app = Router::new();
    for (path, doc) in build(&base) {
        app = app.route(path, get(move || async move { Json(doc) }));
    }
    let api = counter.clone();
    app = app.fallback(move |uri: axum::http::Uri| {
        let api = api.clone();
        async move {
            if uri.path().starts_with("/api/") {
                api.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            StatusCode::NOT_FOUND
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, counter)
}

/// A double-404 capability negative is remembered per object: once both
/// API versions have answered 404 for the post's comment list and vote
/// counts, a later walk makes no further REST probes and still falls
/// back to AP replies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_rest_double_404_is_cached_across_walks() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let (base, api_hits) = serve_docs_counting_api(|base| {
        vec![
            ("/actor", actor_doc(base, "actor")),
            (
                "/post/12",
                json!({
                    "id": format!("{base}/post/12"),
                    "type": "Page",
                    "name": "Negative cache post",
                    "attributedTo": format!("{base}/actor"),
                    "content": "<p>post body</p>",
                    "published": "2026-10-30T10:00:00Z",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                }),
            ),
        ]
    })
    .await;
    let host = base.trim_start_matches("http://");
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            &format!("nodeinfo:software:{host}"),
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let post_status_id = seed_remote_lemmy_post(&env.state.db, &base, 12).await;
    let token = register(&env.app, "negcache", "negcache@test.local").await;
    let path = format!("/api/v1/statuses/{post_status_id}/context");

    let (status, _, body) = request(&env.app, "GET", &path, Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = api_hits.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        first, 4,
        "first walk probes v3+v4 for the list and the counts"
    );

    sqlx::query("UPDATE status_expansions SET subtree_done_at = now() - interval '1 hour'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, body) = request(&env.app, "GET", &path, Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        api_hits.load(std::sync::atomic::Ordering::SeqCst),
        first,
        "a cached double-404 must not re-probe the REST API"
    );
}
