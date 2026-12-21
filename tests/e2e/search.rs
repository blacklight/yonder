//! Epic-17 search integration tests — categorized results, filtering,
//! visibility, autocomplete, remote lookup gating and caching.
//! Runs against Postgres + Redis in testcontainers; skipped (with a
//! message, never silently green) when no container runtime is
//! reachable.

#![allow(clippy::result_large_err)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::Config,
    http::{build_router, AppState},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";
const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(mut config: Config) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    // High ceilings — the per-bucket tests need requests to pass.
    let rl = yonder::config::RateLimit {
        limit: 10_000,
        period_seconds: 60,
        authenticated_limit: None,
    };
    config.rate_limit.search = rl.clone();
    config.rate_limit.authentication = rl.clone();
    config.rate_limit.account_creation = rl;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-int-{}", uuid::Uuid::new_v4()))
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

async fn register(app: &Router, username: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/accounts")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "username": username,
                        "email": format!("{username}@test.local"),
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
) -> (StatusCode, Value) {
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
            req.body(Body::from(body.unwrap_or(json!({})).to_string()))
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

async fn post(app: &Router, token: &str, text: &str, visibility: &str) -> String {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({"status": text, "visibility": visibility})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "post failed: {body}");
    body["id"].as_str().unwrap().to_string()
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

/// `(Activity, raw JSON)` for a remote activity — the shape
/// `posts::remote::handle` consumes (same helper `tests/interactions.rs`
/// uses for inbound materialization).
fn activity(ty: &str, actor: &str, object: Value) -> (pubby_sdk::Activity, Value) {
    let a = pubby_sdk::Activity {
        id: format!("{}/activities/{}", actor, uuid::Uuid::new_v4()),
        activity_type: ty.into(),
        actor: actor.into(),
        object: object.clone(),
        to: vec![PUBLIC.into()],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    let raw = json!({
        "@context": PUBLIC,
        "id": a.id,
        "type": ty,
        "actor": actor,
        "to": [PUBLIC],
        "object": object,
    });
    (a, raw)
}

/// Loopback mock AP server — the relaxed federation client
/// (`allow_private_targets`) reaches it over plain HTTP, so the
/// signed-GET fetch path is exercised without external network.
/// Returns the URL prefix (`http://localhost:{port}`) the search must
/// fetch. Routes: `/objects/m1` (trusted Note), `/objects/spoof` (id
/// on another origin), `/users/mallory` (actor doc),
/// `/activities/audio-1` (Audio doc served under its activity URL,
/// like Songhive — the object `id` lives on a different path),
/// `/activities/listen-1` (a `Listen` activity wrapping an inline
/// Audio), anything else 404.
async fn mock_remote() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://localhost:{port}");
    let note_base = base.clone();
    let actor_base = base.clone();
    let alias_base = base.clone();
    let audio_base = base.clone();
    let listen_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/objects/m1",
            axum::routing::get(move || {
                let b = note_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/objects/m1"),
                        "type": "Note",
                        "attributedTo": format!("{b}/users/eve"),
                        "content": "<p>moonglow fetch marker</p>",
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/objects/spoof",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "@context": PUBLIC,
                    "id": "https://victim.example/notes/9",
                    "type": "Note",
                    "attributedTo": "https://victim.example/users/eve",
                    "content": "<p>stolen post</p>",
                    "to": [PUBLIC],
                }))
            }),
        )
        .route(
            "/users/mallory",
            axum::routing::get(move || {
                let b = actor_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/users/mallory"),
                        "type": "Person",
                        "preferredUsername": "mallory",
                        "inbox": format!("{b}/users/mallory/inbox"),
                    }))
                }
            }),
        )
        // A renamed actor's stale profile URL serving the canonical
        // document (WriteFreely: `/@old` redirects to the renamed
        // collection's actor). The doc `id` is `/users/eve` — NOT the
        // requested path — the shape that poisons a bare `accounts`
        // row keyed on the fetched URI.
        .route(
            "/@oldname",
            axum::routing::get(move || {
                let b = alias_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/users/eve"),
                        "type": "Person",
                        "preferredUsername": "eve",
                        "inbox": format!("{b}/users/eve/inbox"),
                    }))
                }
            }),
        )
        .route(
            "/activities/audio-1",
            axum::routing::get(move || {
                let b = audio_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/objects/track-1"),
                        "type": "Audio",
                        "attributedTo": [
                            format!("{b}/users/eve"),
                            format!("{b}/artists/eve"),
                        ],
                        "name": "eve - aurora",
                        "content": "<p>aurorafield fetch marker</p>",
                        "url": [
                            {"type": "Link", "href": format!("{b}/files/track-1.mp3"),
                             "mediaType": "audio/mp3"},
                            {"type": "Link", "href": format!("{b}/tracks/track-1"),
                             "mediaType": "text/html"},
                        ],
                        "attachment": [{
                            "type": "Document",
                            "mediaType": "audio/mp3",
                            "url": format!("{b}/files/track-1.mp3"),
                            "name": "aurora",
                        }],
                        "image": {
                            "type": "Image",
                            "url": format!("{b}/art/track-1.png"),
                        },
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/activities/listen-1",
            axum::routing::get(move || {
                let b = listen_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/activities/listen-1"),
                        "type": "Listen",
                        "actor": format!("{b}/users/eve"),
                        "object": {
                            "id": format!("{b}/objects/track-2"),
                            "type": "Audio",
                            "attributedTo": format!("{b}/users/eve"),
                            "name": "eve - tidepull",
                            "content": "<p>tidepull fetch marker</p>",
                            "to": [PUBLIC],
                            "published": "2025-01-01T00:00:00Z",
                        },
                        "to": [PUBLIC],
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn names(body: &Value, key: &str) -> Vec<String> {
    body[key]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    e["username"]
                        .as_str()
                        .or_else(|| e["name"].as_str())
                        .or_else(|| e.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Categorized results, pagination, shapes
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn categorized_results_and_type_filter() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    post(&env.app, &alice, "hello world #cats", "public").await;
    let bob = register(&env.app, "bob").await;
    post(&env.app, &bob, "hello again from bob", "public").await;

    // Text search populates the statuses bucket ("hello" isn't a
    // username substring, so accounts stay empty here).
    let (status, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=hello",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["statuses"].as_array().unwrap().len(), 2);
    assert_eq!(body["hashtags"].as_array().unwrap().len(), 0);
    // `type` restricts to one bucket.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=alice&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(names(&body, "accounts"), vec!["alice".to_string()]);
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0);
    assert_eq!(body["hashtags"].as_array().unwrap().len(), 0);

    // Hashtag match lands in the hashtags bucket (v2 Tag shape).
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%23cats",
        Some(&alice),
        None,
    )
    .await;
    let tags = body["hashtags"].as_array().unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0]["name"], "cats");
    assert_eq!(tags[0]["history"].as_array().unwrap().len(), 0);
    // v1 hashtag shape is the bare string.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v1/search?q=%23cats",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["hashtags"][0], json!("cats"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pagination_offset_and_limit() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    for i in 0..3 {
        post(&env.app, &alice, &format!("paged content {i}"), "public").await;
    }
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=paged&type=statuses&limit=1",
        Some(&alice),
        None,
    )
    .await;
    let first = body["statuses"][0]["id"].as_str().unwrap().to_string();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=paged&type=statuses&limit=1&offset=1",
        Some(&alice),
        None,
    )
    .await;
    let second = body["statuses"][0]["id"].as_str().unwrap().to_string();
    assert_ne!(first, second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_search_scoped_by_account_id() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let bob = register(&env.app, "bob").await;
    post(&env.app, &alice, "scoped alice post", "public").await;
    post(&env.app, &bob, "scoped bob post", "public").await;
    let alice_id = account_id(&env.state.db, "alice").await;

    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q=scoped&type=statuses&account_id={alice_id}"),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0]["account"]["username"], "alice");

    let (status, _) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=scoped&account_id=99999999",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Visibility and filtering
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn visibility_rules_for_anonymous_and_followers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    post(&env.app, &alice, "vis public post", "public").await;
    post(&env.app, &alice, "vis followers post", "followers_only").await;

    // Anonymous sees public only.
    let (status, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=vis&type=statuses",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = body["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("public"));

    // A non-follower sees the same as anonymous.
    let bob = register(&env.app, "bob").await;
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=vis&type=statuses",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1);

    // Follow → followers_only appears.
    let alice_id = account_id(&env.state.db, "alice").await;
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{alice_id}/follow"),
        Some(&bob),
        None,
    )
    .await;
    assert!(status.is_success());
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=vis&type=statuses",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 2);

    // The author always sees their own posts regardless of visibility.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=vis&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn author_opt_out_hides_posts_from_others() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    post(&env.app, &alice, "optout marker post", "public").await;
    sqlx::query("UPDATE users SET include_public_posts_in_search = false")
        .execute(&env.state.db)
        .await
        .unwrap();

    let bob = register(&env.app, "bob").await;
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=optout&type=statuses",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0);

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=optout&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noindex_does_not_hide_posts_from_status_search() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    post(&env.app, &alice, "noindexmarker post", "public").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    sqlx::query("UPDATE users SET indexable = false WHERE account_id = $1")
        .bind(alice_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Internal search is unaffected — `indexable` only governs
    // search-engine indexing surfaces (robots meta, feeds).
    let bob = register(&env.app, "bob").await;
    for token in [Some(bob.as_str()), None] {
        let (_, body) = request(
            &env.app,
            "GET",
            "/api/v2/search?q=noindexmarker&type=statuses",
            token,
            None,
        )
        .await;
        assert_eq!(body["statuses"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_suspended_and_undiscoverable_are_excluded() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let carol = register(&env.app, "carol").await;
    post(&env.app, &carol, "evil marker post", "public").await;
    let carol_id = account_id(&env.state.db, "carol").await;

    // Block hides carol's account and statuses from alice.
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{carol_id}/block"),
        Some(&alice),
        None,
    )
    .await;
    assert!(status.is_success());
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=carol&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=evil&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0);
    // …but not from other viewers.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=evil&type=statuses",
        Some(&carol),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1);

    // Suspension hides carol from everyone.
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(carol_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=carol&type=accounts",
        Some(&carol),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discoverability_opt_outs_and_exceptions() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let _bob = register(&env.app, "bob").await;
    let bob_id = account_id(&env.state.db, "bob").await;

    // discoverable=false hides bob from text search.
    sqlx::query("UPDATE accounts SET discoverable = false WHERE id = $1")
        .bind(bob_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=bob&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);

    // …but a follower still finds them.
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        None,
    )
    .await;
    assert!(status.is_success());
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=bob&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 1);

    // A non-discoverable remote account is still returned on exact
    // FQN match.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, discoverable) \
         VALUES ('remote.example', 'hidden', $1, $1, '', false)",
    )
    .bind("https://remote.example/ap/users/hidden")
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40hidden%40remote.example&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(names(&body, "accounts"), vec!["hidden".to_string()]);

    // indexable=false does NOT hide a local account from the
    // instance's own text search — it is the search-engine opt-out
    // (robots meta/feeds), while `discoverable` governs discovery.
    sqlx::query("UPDATE accounts SET discoverable = true WHERE id = $1")
        .bind(bob_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET indexable = false WHERE account_id = $1")
        .bind(bob_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let dave = register(&env.app, "dave").await;
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=bob&type=accounts",
        Some(&dave),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn following_param_restricts_accounts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let _carla = register(&env.app, "carla").await;
    let _carol = register(&env.app, "carol").await;
    let carol_id = account_id(&env.state.db, "carol").await;
    // alice follows carol but not carla — "car" prefixes both, the
    // following filter must drop carla.
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{carol_id}/follow"),
        Some(&alice),
        None,
    )
    .await;
    assert!(status.is_success());

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=car&type=accounts&following=true",
        Some(&alice),
        None,
    )
    .await;
    let found = names(&body, "accounts");
    assert_eq!(found, vec!["carol".to_string()], "{found:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_shaped_query_matches_instance_exactly() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) VALUES \
         ('example.com', 'amy', 'https://example.com/ap/users/amy', \
          'https://example.com/ap/users/amy', ''), \
         ('example.com', 'ben', 'https://example.com/ap/users/ben', \
          'https://example.com/ap/users/ben', ''), \
         ('example.org', 'zed', 'https://example.org/ap/users/zed', \
          'https://example.org/ap/users/zed', '')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    // A bare plausible domain exact-matches the home instance — it does
    // not pull in other domains or rely on username/display substrings.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=example.com",
        Some(&alice),
        None,
    )
    .await;
    let mut found = names(&body, "accounts");
    found.sort();
    assert_eq!(
        found,
        vec!["amy".to_string(), "ben".to_string()],
        "{found:?}"
    );

    // Without the dot there is no domain match at all: 'example' is not
    // a username/display substring of any seeded account.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=example",
        Some(&alice),
        None,
    )
    .await;
    assert!(names(&body, "accounts").is_empty());
}

// ---------------------------------------------------------------------------
// Autocomplete
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn autocomplete_prefix_matching() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let _albert = register(&env.app, "albert").await;
    let _bob = register(&env.app, "bob").await;
    post(&env.app, &alice, "one #cats and also #catnip", "public").await;

    // Prefix: "al" matches alice + albert, not bob.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=al&type=accounts&limit=5",
        Some(&alice),
        None,
    )
    .await;
    let mut found = names(&body, "accounts");
    found.sort();
    assert_eq!(found, vec!["albert".to_string(), "alice".to_string()]);

    // Prefix (not substring): "be" matches neither albert nor alice.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=be&type=accounts&limit=5",
        Some(&alice),
        None,
    )
    .await;
    assert!(!names(&body, "accounts").contains(&"albert".to_string()));

    // Hashtag prefix for autocomplete.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=cat&type=hashtags&limit=5",
        Some(&alice),
        None,
    )
    .await;
    let mut tags = names(&body, "hashtags");
    tags.sort();
    assert_eq!(tags, vec!["catnip".to_string(), "cats".to_string()]);
}

// ---------------------------------------------------------------------------
// Auth gates
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anonymous_search_gate() {
    // Enabled (default): anonymous search works.
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    post(&env.app, &alice, "anon searchable post", "public").await;
    let (status, _) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=anon&type=statuses",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Disabled: anonymous is rejected, authenticated still works.
    let mut config = Config::default();
    config.search.unauthenticated_enabled = false;
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let (status, _) = request(&env.app, "GET", "/api/v2/search?q=anon", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = request(&env.app, "GET", "/api/v2/search?q=anon", Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK);

    // Missing q is a validation error (422 in this codebase).
    let (status, _) = request(&env.app, "GET", "/api/v2/search", Some(&alice), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---------------------------------------------------------------------------
// FQN / URL lookup
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_lookup_finds_local_status_and_account() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let id = post(&env.app, &alice, "url lookup target", "public").await;

    // Local status URL `{base}/@{user}/{id}`.
    let url = format!("{BASE}/@alice/{id}");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["id"], id);

    // Local actor URL `{base}/@{user}` and the AP path.
    for path in [format!("{BASE}/@alice"), format!("{BASE}/ap/users/alice")] {
        let encoded = url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>();
        let (_, body) = request(
            &env.app,
            "GET",
            &format!("/api/v2/search?q={encoded}"),
            Some(&alice),
            None,
        )
        .await;
        assert_eq!(
            body["accounts"][0]["username"], "alice",
            "lookup failed for {path}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fqn_lookup_miss_is_negatively_cached() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // Without resolve, nothing is fetched and no row is created.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40ghost%40remote.example",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);

    // remote.example doesn't resolve: pubby's fabricated
    // `https://{d}/@{u}` answer is a miss, not an actor — no stub row,
    // and the failure is negatively cached for the TTL window.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40ghost%40remote.example&resolve=true",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE username = 'ghost' AND domain = 'remote.example')",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists, "unresolvable FQN must not leave a stub account");
    let cached = env
        .state
        .cache
        .get("search:neglookup:acct:ghost@remote.example")
        .await
        .unwrap();
    assert!(
        cached.is_some(),
        "failed FQN lookup was not negatively cached"
    );

    // A repeat within the TTL is answered by the negative cache.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40ghost%40remote.example&resolve=true",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fetch_disabled_gates_lookup() {
    let mut config = Config::default();
    config.search.remote_fetch = false;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40ghost%40remote.example&resolve=true",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE username = 'ghost' AND domain = 'remote.example')",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_url_fetch_is_negatively_cached() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = mock_remote().await;
    let url = format!("{base}/objects/missing");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0);
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0);
    let cached = env
        .state
        .cache
        .get(&format!("search:neglookup:url:{url}"))
        .await
        .unwrap();
    assert!(cached.is_some(), "failed lookup was not negatively cached");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_lookup_respects_blocks_and_offset() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let _carol = register(&env.app, "carol").await;
    let _dave = register(&env.app, "dave").await;
    let carol_id = account_id(&env.state.db, "carol").await;
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{carol_id}/block"),
        Some(&alice),
        None,
    )
    .await;
    assert!(status.is_success());

    // A blocked actor's URL returns nothing — the social-graph
    // exclusions apply to exact lookups too.
    let encoded = url::form_urlencoded::byte_serialize(format!("{BASE}/@carol").as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");

    // A non-blocked actor's URL still resolves.
    let encoded = url::form_urlencoded::byte_serialize(format!("{BASE}/@dave").as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"][0]["username"], "dave", "{body}");

    // Lookups are single-hit: an offset page returns empty.
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&offset=1"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_status_text_search_and_url_lookup() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    // A remote Note with HTML content and no `source` — most servers
    // send none. Materialization must derive searchable plain text.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/m1",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>zebrafrost remote <strong>marker</strong></p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: String = sqlx::query_scalar("SELECT content FROM statuses WHERE uri = $1")
        .bind("https://remote.test/objects/m1")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(stored, "zebrafrost remote marker");

    // Text search finds the remote post.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=zebrafrost&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");

    // Its remote URL resolves through the cached row — no fetch needed.
    let encoded = url::form_urlencoded::byte_serialize("https://remote.test/objects/m1".as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowlist_filters_search_results_and_remote_lookup() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();

    // Materialize one cached remote post/account before activating the
    // allowlist — exactly the pre-existing-content case.
    let remote_actor = "https://remote.test/users/eve";
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/m1",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>zebrafrost allowlist marker</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;

    // Activate allowlist mode after the rows exist.
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&env.state.db)
        .await
        .unwrap();

    // Cached text and URL hits are filtered.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=zebrafrost&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");
    let encoded = url::form_urlencoded::byte_serialize("https://remote.test/objects/m1".as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");

    // A cached account FQN is filtered too.
    let (status, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40eve%40remote.test&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["accounts"].as_array().unwrap_or(&Vec::new()).len(),
        0,
        "{body}"
    );

    // An allowed remote post remains searchable.
    let allowed_actor = "https://friend.example/users/pal";
    let (act, raw) = activity(
        "Create",
        allowed_actor,
        json!({
            "id": "https://friend.example/objects/m1",
            "type": "Note",
            "attributedTo": allowed_actor,
            "content": "<p>sunbeam allowed marker</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=sunbeam&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fetch_materializes_trusted_objects() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = mock_remote().await;

    // A fetched Note on its own origin materializes — URL lookup and
    // text search both find it.
    let url = format!("{base}/objects/m1");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=moonglow&type=statuses",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");

    // An actor document whose `id` is the fetched URL becomes an account.
    let url = format!("{base}/users/mallory");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"][0]["username"], "mallory", "{body}");

    // A document claiming another host's `id` is rejected — no
    // materialization, and the miss is negatively cached.
    let url = format!("{base}/objects/spoof");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert!(body["statuses"].as_array().unwrap().is_empty(), "{body}");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE uri = 'https://victim.example/notes/9')",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists, "spoofed remote object must not materialize");
    let cached = env
        .state
        .cache
        .get(&format!("search:neglookup:url:{url}"))
        .await
        .unwrap();
    assert!(cached.is_some(), "spoofed fetch was not negatively cached");
}

/// WriteFreely shape: a stale profile URL and the canonical actor URI
/// serve the same document, whose `id` is the canonical URI. A stale
/// `accounts` row keyed on the alias used to poison ingest: the bare
/// stub INSERT collided on `uix_accounts_username_domain` and aborted
/// the whole materialization — remote posts unresolvable by URL,
/// quote targets parked forever. The stub must disambiguate, and a
/// later fetch of the alias must merge the duplicate row into the
/// canonical one (they are the same actor — leaving both live is the
/// phantom-pair shape migration 0073 cleans up).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fetch_survives_stale_actor_alias() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = mock_remote().await;

    // The stale alias row: keyed on the fetched URI `/@oldname`, but
    // already renamed to the document's claimed `preferredUsername` —
    // it owns `eve@localhost`, so the real actor's stub can't claim it.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('localhost','eve',$1,$1,'')",
    )
    .bind(format!("{base}/@oldname"))
    .execute(&env.state.db)
    .await
    .unwrap();

    // The post materializes — the author's stub insert disambiguates
    // the username instead of dying on the unique index.
    let url = format!("{base}/objects/m1");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");
    let stub_name: String = sqlx::query_scalar("SELECT username FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/users/eve"))
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(stub_name, "eve.2");

    // Fetching the stale alias merges the duplicate row into the
    // canonical one: the document served at the alias claims the
    // canonical `id`, so both rows are the same actor. The merge
    // releases the claimed `eve` name, the canonical row wins the
    // guarded rename, and the alias URL resolves to the canonical
    // account.
    let ap = env.state.ap.clone().unwrap();
    let job = yonder::activitypub::incoming::RemoteActorFetchJob::new(ap);
    let ctx = yonder::jobs::JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    };
    yonder::jobs::JobHandler::run(
        &job,
        &ctx,
        &json!({"actor_url": format!("{base}/@oldname")}),
    )
    .await
    .unwrap();
    let canonical_name: String =
        sqlx::query_scalar("SELECT username FROM accounts WHERE actor_id = $1")
            .bind(format!("{base}/users/eve"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(canonical_name, "eve");
    let alias_row: Option<i64> = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(format!("{base}/@oldname"))
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
    assert_eq!(alias_row, None, "alias row must be merged away");

    // The alias URL still resolves — through a re-fetch that
    // canonicalizes onto the document `id` — to the canonical account,
    // not a crash, a miss, or a phantom duplicate.
    let encoded = url::form_urlencoded::byte_serialize(format!("{base}/@oldname").as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"][0]["username"], "eve", "{body}");
}

/// Songhive/Funkwhale `/activities/…` URLs resolve: the doc can be a
/// bare `Audio` object served at its activity URL, or an activity
/// (`Listen`) wrapping one. Both materialize a status with an `audio`
/// attachment and a `text/html` permalink as `url`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fetch_materializes_audio_objects() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = mock_remote().await;

    // Bare `Audio` doc at its `/activities/` URL — the object `id`
    // lives on a different path of the same origin (the Songhive
    // shape). Same-origin trust holds, so it materializes.
    let url = format!("{base}/activities/audio-1");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["media_attachments"][0]["type"], "audio");
    // The object's `image` surfaces as the attachment `preview_url`
    // (cover art), not the mp3.
    assert_eq!(
        statuses[0]["media_attachments"][0]["preview_url"],
        format!("{base}/art/track-1.png"),
        "{body}"
    );
    // The `text/html` Link becomes `statuses.url`, so the track's web
    // permalink also resolves through the cached row.
    let permalink = format!("{base}/tracks/track-1");
    assert_eq!(statuses[0]["url"], permalink);
    let encoded = url::form_urlencoded::byte_serialize(permalink.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");

    // An activity document (`Listen`) wraps the object — the resolver
    // descends one level under the same trust rules.
    let url = format!("{base}/activities/listen-1");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(
        statuses[0]["uri"],
        format!("{base}/objects/track-2"),
        "{body}"
    );
}

/// Domain-split servers (a web domain redirecting to the canonical
/// ActivityPub domain, e.g. blog.fabiomanganiello.com → manganiello.blog)
/// serve the object from the *redirected* origin — the trust check must
/// compare the object's `id` against the post-redirect URL, and the web
/// permalink then resolves through `statuses.url`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_fetch_follows_redirect_to_ap_domain() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // Two loopback origins — the port makes them distinct origins for
    // the same-origin trust check.
    let ap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ap_base = format!(
        "http://localhost:{}",
        ap_listener.local_addr().unwrap().port()
    );
    let web_base = format!(
        "http://localhost:{}",
        web_listener.local_addr().unwrap().port()
    );

    let note_base = ap_base.clone();
    let note_web = web_base.clone();
    let actor_base = ap_base.clone();
    let ap_app = axum::Router::new()
        .route(
            "/article/kite",
            axum::routing::get(move || {
                let b = note_base.clone();
                let w = note_web.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/article/kite"),
                        "type": "Note",
                        "attributedTo": format!("{b}/users/eve"),
                        "name": "Split domain post",
                        "content": "<p>splitdomain fetch marker</p>",
                        "url": format!("{w}/article/kite"),
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/users/eve",
            axum::routing::get(move || {
                let b = actor_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/users/eve"),
                        "type": "Person",
                        "preferredUsername": "eve",
                        "inbox": format!("{b}/users/eve/inbox"),
                    }))
                }
            }),
        );

    // The "web domain" answers every fetch with a 302 to the AP origin.
    let redirect_base = ap_base.clone();
    let web_app = axum::Router::new().route(
        "/article/kite",
        axum::routing::get(move || {
            let b = redirect_base.clone();
            async move { axum::response::Redirect::temporary(&format!("{b}/article/kite")) }
        }),
    );
    tokio::spawn(async move { axum::serve(ap_listener, ap_app).await.unwrap() });
    tokio::spawn(async move { axum::serve(web_listener, web_app).await.unwrap() });

    // Searching the *web* permalink fetches through the redirect and
    // materializes the AP-domain object.
    let url = format!("{web_base}/article/kite");
    let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}&resolve=true"),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["uri"], format!("{ap_base}/article/kite"));
    assert_eq!(statuses[0]["url"], url);

    // Both spellings now resolve through the cached row.
    for u in [&url, &format!("{ap_base}/article/kite")] {
        let encoded = url::form_urlencoded::byte_serialize(u.as_bytes()).collect::<String>();
        let (_, body) = request(
            &env.app,
            "GET",
            &format!("/api/v2/search?q={encoded}"),
            Some(&alice),
            None,
        )
        .await;
        assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{u}: {body}");
    }
}

/// Threadiverse permalink mock — Lemmy-shaped routes:
/// `/post/123/456` is the HTML-only comment permalink (404 for AP
/// fetches, like Lemmy), `/comment/456` serves the comment object,
/// `/post/789` serves a top-level post object directly,
/// `/page/1` answers every GET with HTML declaring a
/// `<link rel="alternate">` AP object, `/page/cross` declares one on
/// another origin, `/objects/page-1` is a trusted `Page` with a group
/// `audience`, and `/c/testgroup` serves the Group actor document.
async fn lemmy_mock() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let comment_base = base.clone();
    let post_base = base.clone();
    let object_base = base.clone();
    let group_base = base.clone();
    let page_object_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/post/789",
            axum::routing::get(move || {
                let b = post_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/post/789"),
                        "type": "Page",
                        "attributedTo": format!("{b}/users/eve"),
                        "name": "Thread permalink",
                        "content": "<p>postpermalink fetch marker</p>",
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/comment/456",
            axum::routing::get(move || {
                let b = comment_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/comment/456"),
                        "type": "Note",
                        "attributedTo": format!("{b}/users/eve"),
                        "inReplyTo": format!("{b}/post/123"),
                        "content": "<p>nestedreply fetch marker</p>",
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/page/1",
            axum::routing::get(|| async {
                axum::response::Html(
                    r#"<!doctype html><html><head>
                     <link rel="alternate" type="application/activity+json" href="/objects/m1"/>
                     <title>permalink page</title></head><body>community page</body></html>"#
                        .to_string(),
                )
            }),
        )
        .route(
            "/page/cross",
            axum::routing::get(|| async {
                axum::response::Html(
                    "<!doctype html><html><head>\
                     <link rel=\"alternate\" type=\"application/activity+json\" \
                     href=\"https://other.example/objects/evil\"/>\
                     <title>cross-origin page</title></head><body>cross</body></html>"
                        .to_string(),
                )
            }),
        )
        .route(
            "/objects/m1",
            axum::routing::get(move || {
                let b = object_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/objects/m1"),
                        "type": "Note",
                        "attributedTo": format!("{b}/users/eve"),
                        "content": "<p>htmlalternate fetch marker</p>",
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/objects/page-1",
            axum::routing::get(move || {
                let b = page_object_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/objects/page-1"),
                        "type": "Page",
                        "attributedTo": format!("{b}/users/eve"),
                        "name": "Group audience page",
                        "content": "<p>audiencepage fetch marker</p>",
                        "audience": format!("{b}/c/testgroup"),
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        )
        .route(
            "/c/testgroup",
            axum::routing::get(move || {
                let b = group_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/c/testgroup"),
                        "type": "Group",
                        "preferredUsername": "testgroup",
                        "inbox": format!("{b}/c/testgroup/inbox"),
                        "followers": format!("{b}/c/testgroup/followers"),
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn encoded(url: &str) -> String {
    url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_comment_permalink_resolves_via_rewrite() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = lemmy_mock().await;

    // `/post/123/456` serves no AP document (the mock has no such
    // route at all, like Lemmy's 404): resolution must go through the
    // `/comment/456` rewrite.
    let url = format!("{base}/post/123/456");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["uri"], format!("{base}/comment/456"));
    assert!(
        statuses[0]["content"]
            .as_str()
            .unwrap()
            .contains("nestedreply fetch marker"),
        "{statuses:?}"
    );

    // The AP spelling now resolves from the cached row without
    // `resolve` — the row keys on the object's own `uri`, not the
    // HTML permalink (same rule as any non-canonical remote URL).
    let rewritten = format!("{base}/comment/456");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}", encoded(&rewritten)),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 1, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_exhausted_url_lookup_is_not_negatively_cached() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // First lookup: the rewritten `/comment/456` candidate hangs long
    // enough to consume the shared interactive budget. The original
    // `/post/123/456` candidate would resolve, but must not get a real
    // attempt in that first lookup. Because the chain was cut short,
    // the miss must not enter the negative cache.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let comment_attempts = Arc::new(AtomicUsize::new(0));
    let comment_attempts_handler = comment_attempts.clone();
    let object_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/comment/456",
            axum::routing::get(move || {
                let attempts = comment_attempts_handler.clone();
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                    StatusCode::NOT_FOUND
                }
            }),
        )
        .route(
            "/post/123/456",
            axum::routing::get(move || {
                let b = object_base.clone();
                async move {
                    axum::Json(json!({
                        "@context": PUBLIC,
                        "id": format!("{b}/post/123/456"),
                        "type": "Note",
                        "attributedTo": format!("{b}/users/eve"),
                        "inReplyTo": format!("{b}/post/123"),
                        "content": "<p>budgetretry fetch marker</p>",
                        "to": [PUBLIC],
                        "published": "2025-01-01T00:00:00Z",
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("{base}/post/123/456");
    let path = format!("/api/v2/search?q={}&resolve=true", encoded(&url));
    let (_, body) = request(&env.app, "GET", &path, Some(&alice), None).await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(comment_attempts.load(Ordering::SeqCst), 1);
    let cached = env
        .state
        .cache
        .get(&format!("search:neglookup:url:{url}"))
        .await
        .unwrap();
    assert!(
        cached.is_none(),
        "deadline-truncated lookup must not be negatively cached"
    );

    // Immediate retry: a negative-cached miss would answer empty without
    // touching the remote. Instead the rewrite fails fast, the original
    // permalink is finally tried, and its object materializes.
    let (_, body) = request(&env.app, "GET", &path, Some(&alice), None).await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["uri"], url);
    assert!(
        statuses[0]["content"]
            .as_str()
            .unwrap()
            .contains("budgetretry fetch marker"),
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn html_alternate_fallback_resolves_object() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = lemmy_mock().await;

    // `/page/1` answers even signed AP fetches with HTML — not a JSON
    // document — so resolution only succeeds through the relative
    // `<link rel="alternate">` fallback pointing at `/objects/m1`.
    let url = format!("{base}/page/1");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["uri"], format!("{base}/objects/m1"));
    assert!(
        statuses[0]["content"]
            .as_str()
            .unwrap()
            .contains("htmlalternate fetch marker"),
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn html_alternate_cross_origin_is_rejected() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = lemmy_mock().await;

    // The page declares an alternate on a *different* origin — an HTML
    // page must not redirect resolution across hosts.
    let url = format!("{base}/page/cross");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE uri LIKE '%other.example%')",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists, "cross-origin alternate must never materialize");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetched_page_with_audience_writes_status_groups() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = lemmy_mock().await;

    let url = format!("{base}/objects/page-1");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    let status_id: i64 = statuses[0]["id"].as_str().unwrap().parse().unwrap();

    // The fetched Page's `audience` group was confirmed by a bounded
    // synchronous fetch of the actor document and recorded as the
    // weakest (author-claimed) association.
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT sg.source, a.actor_id FROM status_groups sg \
         JOIN accounts a ON a.id = sg.group_id WHERE sg.status_id = $1",
    )
    .bind(status_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let Some((source, group_actor)) = row else {
        panic!("fetched Page with audience must write status_groups");
    };
    assert_eq!(source, "audience");
    assert_eq!(group_actor, format!("{base}/c/testgroup"));
    // The group actor materialized as a Group account.
    let actor_type: String =
        sqlx::query_scalar("SELECT actor_type FROM accounts WHERE actor_id = $1")
            .bind(format!("{base}/c/testgroup"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(actor_type, "Group");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_fqn_exact_match_finds_group() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // A known remote group — the exact-match path answers from the DB
    // without WebFinger (which is unchanged from `@` resolution).
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('lemmy.ml', 'selfhost', $1, $1, 'https://lemmy.ml/c/selfhost/inbox', 'Group')",
    )
    .bind("https://lemmy.ml/c/selfhost")
    .execute(&env.state.db)
    .await
    .unwrap();

    for q in ["%21selfhost%40lemmy.ml", "!selfhost%40lemmy.ml"] {
        let (_, body) = request(
            &env.app,
            "GET",
            &format!("/api/v2/search?q={q}&type=accounts"),
            Some(&alice),
            None,
        )
        .await;
        let accounts = body["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 1, "{q}: {body}");
        assert_eq!(accounts[0]["username"], "selfhost");
        assert_eq!(accounts[0]["acct"], "selfhost@lemmy.ml");
        assert_eq!(accounts[0]["yonder"]["group"]["is_local"], false);
        assert!(
            accounts[0]["yonder"]["group"]
                .as_object()
                .unwrap()
                .get("note")
                .is_none(),
            "remote groups must not expose the local-edit raw bio field: {body}"
        );
    }
}

/// Review-09 W-A: community intent must never surface a same-named
/// user. A `!` exact-match query against a cached *person* returns
/// nothing — both the index exact match and the resolution path fail
/// closed — while the plain `@` form still resolves the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_fqn_exact_match_never_returns_a_user() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('lemmy.ml', 'shared', $1, $1, 'https://lemmy.ml/u/shared/inbox', 'Person')",
    )
    .bind("https://lemmy.ml/u/shared")
    .execute(&env.state.db)
    .await
    .unwrap();

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%21shared%40lemmy.ml&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert!(
        body["accounts"].as_array().unwrap().is_empty(),
        "a `!` query must not bind the same-named user: {body}"
    );

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40shared%40lemmy.ml&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(
        accounts.len(),
        1,
        "@ control must still find the user: {body}"
    );
    assert_eq!(accounts[0]["acct"], "shared@lemmy.ml");
}

/// Composer autocomplete issues partial `!name` queries. The sigil is
/// an operator, not part of the username: strip it for matching and
/// keep community intent group-only even before the query becomes an
/// exact FQN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_partial_account_search_matches_groups_without_the_sigil() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type)          VALUES ('lemmy.ml', 'rustaceans', $1, $1, 'https://lemmy.ml/c/rustaceans/inbox', 'Group')",
    )
    .bind("https://lemmy.ml/c/rustaceans")
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type)          VALUES ('example.com', 'rustafarian', $1, $1, 'https://example.com/users/rustafarian/inbox', 'Person')",
    )
    .bind("https://example.com/users/rustafarian")
    .execute(&env.state.db)
    .await
    .unwrap();

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%21ru&type=accounts&limit=5",
        Some(&alice),
        None,
    )
    .await;
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 1, "{body}");
    assert_eq!(accounts[0]["username"], "rustaceans");
    assert_eq!(accounts[0]["group"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_groups_returns_only_groups() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // Same substring in a group and a person name — the filter must
    // keep the group only.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('lemmy.ml', 'rustaceans', $1, $1, 'https://lemmy.ml/c/rustaceans/inbox', 'Group')",
    )
    .bind("https://lemmy.ml/c/rustaceans")
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('example.com', 'rustafarian', $1, $1, 'https://example.com/users/rustafarian/inbox', 'Person')",
    )
    .bind("https://example.com/users/rustafarian")
    .execute(&env.state.db)
    .await
    .unwrap();

    // Control: unfiltered text search returns both.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=rust&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 2, "{body}");

    // `type=groups` — the Yonder extension — keeps only the group.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=rust&type=groups",
        Some(&alice),
        None,
    )
    .await;
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 1, "{body}");
    assert_eq!(accounts[0]["username"], "rustaceans");

    // `group=true` is the boolean-param spelling of the same filter.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=rust&type=accounts&group=true",
        Some(&alice),
        None,
    )
    .await;
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 1, "{body}");
    assert_eq!(accounts[0]["username"], "rustaceans");

    // The exact-FQN lookup composes with the filter: a non-group at
    // the same handle is not returned by a groups-only search.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type) \
         VALUES ('lemmy.ml', 'selfhost', $1, $1, 'x', 'Person')",
    )
    .bind("https://lemmy.ml/u/selfhost")
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%21selfhost%40lemmy.ml&type=groups",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
    // …while the plain `@` exact match still finds the person. A `!`
    // query with `type=accounts` returns nothing: the community sigil
    // is explicit intent and never surfaces a same-named user
    // (review-09 W-A).
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%21selfhost%40lemmy.ml&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40selfhost%40lemmy.ml&type=accounts",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 1, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_groups_filters_resolved_accounts() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    // A dotted own-domain lets the FQN grammar exercise the local
    // resolution branch (`localhost` is deliberately not a plausible
    // remote-looking domain).
    config.instance.domain = "example.com".to_string();
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // Own-domain FQN resolution returns the local Person, but the
    // post-resolution visibility check must still apply the group
    // filter. The unfiltered control proves the resolution path itself
    // works.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%21alice%40example.com&type=groups&resolve=true",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=%40alice%40example.com&type=accounts&resolve=true",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 1, "{body}");

    // A remote actor URL materializing as a Person is filtered too;
    // a Group actor URL remains visible. The negative case runs first
    // so the filter is exercised on freshly resolved output rather
    // than only on the database query.
    let base = mock_remote().await;
    let person = format!("{base}/users/mallory");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!(
            "/api/v2/search?q={}&type=groups&resolve=true",
            encoded(&person)
        ),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!(
            "/api/v2/search?q={}&type=accounts&resolve=true",
            encoded(&person)
        ),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["accounts"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["accounts"][0]["username"], "mallory", "{body}");

    let base = lemmy_mock().await;
    let group = format!("{base}/c/testgroup");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!(
            "/api/v2/search?q={}&type=groups&resolve=true",
            encoded(&group)
        ),
        Some(&alice),
        None,
    )
    .await;
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 1, "{body}");
    assert_eq!(accounts[0]["username"], "testgroup", "{body}");
    assert_eq!(accounts[0]["group"], true, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lemmy_post_permalink_resolves_without_rewrite() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;
    let base = lemmy_mock().await;

    // `/post/{id}` is already the object's AP spelling: it passes
    // through the rewrite table unchanged and materializes directly.
    let url = format!("{base}/post/789");
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    let statuses = body["statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 1, "{body}");
    assert_eq!(statuses[0]["uri"], url);
    assert!(
        statuses[0]["content"]
            .as_str()
            .unwrap()
            .contains("postpermalink fetch marker"),
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn html_alternate_transport_failure_is_a_miss() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    // A closed localhost port makes both the AP fetch and the HTML
    // fallback fail fast at the transport layer. The fallback is
    // best-effort: the search response is an empty 200, never a 500.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("http://localhost:{port}/page/transport-miss");
    let (status, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(body["accounts"].as_array().unwrap().len(), 0, "{body}");
}

/// Review carry-over N-1: an open bulk circuit suppresses the whole
/// remote URL lookup chain before any signed or unsigned fetch. The
/// hit-counting server proves the search did not probe the domain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_lookup_skips_fetch_when_domain_circuit_is_open() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice").await;

    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_hits = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let server_hits = server_hits.clone();
        async move {
            server_hits.fetch_add(1, Ordering::SeqCst);
            StatusCode::NOT_FOUND
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let config = env.state.config();
    for _ in 0..config.jobs.remote_circuit_failure_threshold {
        yonder::jobs::remote_gate::record_failure(
            &env.state.redis,
            &config.jobs,
            "localhost",
            yonder::jobs::remote_gate::GateClass::Bulk,
        )
        .await;
    }
    assert!(
        yonder::jobs::remote_gate::circuit_open(
            &env.state.redis,
            "localhost",
            yonder::jobs::remote_gate::GateClass::Bulk,
        )
        .await,
        "the test failed to trip the bulk circuit"
    );

    let url = format!("http://localhost:{port}/posts/circuit-open");
    let (status, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={}&resolve=true", encoded(&url)),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["statuses"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "an open circuit still allowed a remote URL fetch"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_search_respects_visibility() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.collections.enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "curator").await;
    let stranger = register(&env.app, "onlooker").await;

    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&owner),
        Some(json!({"title": "Aurora chases", "visibility": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let public_id = body["id"].as_str().unwrap().to_string();
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&owner),
        Some(json!({"title": "Aurora secrets", "visibility": "private"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Anonymous callers see only the public collection.
    let (status, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=aurora&type=collections",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], json!(public_id));
    assert_eq!(hits[0]["title"], json!("Aurora chases"));
    assert_eq!(hits[0]["account"]["acct"], json!("curator"));

    // The owner sees both; a stranger only the public one.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=aurora&type=collections",
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(body["collections"].as_array().unwrap().len(), 2);
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=aurora&type=collections",
        Some(&stranger),
        None,
    )
    .await;
    assert_eq!(body["collections"].as_array().unwrap().len(), 1);

    // Untyped text search populates the collections bucket too.
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=aurora",
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(body["collections"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_search_and_reads_hide_suspended_owners() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.collections.enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "suspendme").await;
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&owner),
        Some(json!({"title": "Lantern index", "visibility": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=lantern&type=collections",
        None,
        None,
    )
    .await;
    assert_eq!(body["collections"].as_array().unwrap().len(), 1, "{body}");

    let owner_id: i64 = sqlx::query_scalar(
        "UPDATE accounts SET suspended_at = now() \
         WHERE username = 'suspendme' AND domain IS NULL RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    for token in [None, Some(owner.as_str())] {
        let (_, body) = request(
            &env.app,
            "GET",
            "/api/v2/search?q=lantern&type=collections",
            token,
            None,
        )
        .await;
        assert!(body["collections"].as_array().unwrap().is_empty(), "{body}");
    }
    let (status, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/accounts/{owner_id}/collections"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.as_array().unwrap().is_empty(), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_search_matches_wildcards_literally() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.collections.enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "wildcards").await;
    for title in [
        "Rust_ports guide",
        "RustXports guide",
        "100% legit",
        "100 legit",
    ] {
        let (status, body) = request(
            &env.app,
            "POST",
            "/api/v1/yonder/collections",
            Some(&owner),
            Some(json!({"title": title, "visibility": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=rust_ports&type=collections",
        None,
        None,
    )
    .await;
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["title"], json!("Rust_ports guide"));

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=100%25&type=collections",
        None,
        None,
    )
    .await;
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["title"], json!("100% legit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_search_pages_past_hidden_candidates() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.collections.enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "sieveowner").await;
    let stranger = register(&env.app, "sievestranger").await;
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&owner),
        Some(json!({"title": "Sieve public", "visibility": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Newer private matches fill more than one candidate page: the one
    // visible match is older than all of them.
    let owner_id: i64 = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE username = 'sieveowner' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO collections (account_id, title, visibility) \
         SELECT $1, 'Sieve private ' || g, 'private' FROM generate_series(1, 250) g",
    )
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=sieve&type=collections",
        Some(&stranger),
        None,
    )
    .await;
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["title"], json!("Sieve public"));
}
