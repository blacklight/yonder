//! Epic-15 timeline integration tests — home (Redis index + SQL),
//! local/federated public, list and tag timelines, pagination,
//! moderation filters, streaming events and the `timeline` rate
//! limit — against testcontainers Postgres+Redis.
//!
//! Skipped when no container runtime is reachable (same heuristic as
//! `tests/db.rs`).

#![allow(clippy::result_large_err)]

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{JobContext, JobHandler},
    timelines::{self, fanout, jobs::TimelineFanOutJob},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(config: Config) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let mut config = config;
    let pool = harness::provision_db(infra, &slug).await;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    Some(build_env(config, pool, redis_handle).await)
}

/// Config tweaks + `AppState`/AP wiring shared by `test_env` and the
/// outage test that brings its own killable Redis.
async fn build_env(mut config: Config, pool: PgPool, redis_handle: yonder::cache::Redis) -> Env {
    config.rate_limit.authentication = RateLimit {
        limit: 10_000,
        period_seconds: 60,
        authenticated_limit: None,
    };
    config.rate_limit.account_creation = config.rate_limit.authentication.clone();
    config.rate_limit.relation = config.rate_limit.authentication.clone();
    config.rate_limit.status = config.rate_limit.authentication.clone();
    config.rate_limit.media = config.rate_limit.authentication.clone();
    // Raised like the rest — unless the caller customized it (the
    // rate-limit test sets limit=1 and needs it to stick).
    if config.rate_limit.timeline.limit == 5 && config.rate_limit.timeline.period_seconds == 10 {
        config.rate_limit.timeline = config.rate_limit.authentication.clone();
    }
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-tl-{}", uuid::Uuid::new_v4()))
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
    Env {
        app: build_router(state.clone()),
        state,
    }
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

/// Post a status, return its entity id (string form).
async fn post(app: &Router, token: &str, body: Value) -> String {
    let mut payload = json!({"status": "hello"});
    if let Value::Object(m) = body {
        for (k, v) in m {
            payload[k] = v;
        }
    }
    let (status, _, entity) = request(
        &app.clone(),
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "post failed: {entity}");
    entity["id"].as_str().unwrap().to_string()
}

async fn timeline_ids(
    app: &Router,
    path: &str,
    token: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<i64>) {
    let (status, headers, body) = request(app, "GET", path, token, None).await;
    let ids = body
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|s| s["id"].as_str().and_then(|i| i.parse::<i64>().ok()))
                .collect()
        })
        .unwrap_or_default();
    (status, headers, ids)
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn user_id(db: &PgPool, account_id: i64) -> i64 {
    sqlx::query_scalar("SELECT id FROM users WHERE account_id = $1")
        .bind(account_id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// A remote `accounts` row — the minimum a federated status needs.
async fn insert_remote_account(db: &PgPool, username: &str, domain: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO accounts (username, domain, actor_id) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(username)
    .bind(domain)
    .bind(format!("https://{domain}/users/{username}"))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_remote_status(
    db: &PgPool,
    account_id: i64,
    content: &str,
    visibility: &str,
) -> i64 {
    insert_remote_status_at(db, account_id, content, visibility, chrono::Utc::now()).await
}

/// A remote status with an explicit `created_at` — the shape a
/// late-fetched object materializes with (`published`, not ingest
/// time, in the column timelines order by).
async fn insert_remote_status_at(
    db: &PgPool,
    account_id: i64,
    content: &str,
    visibility: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility, local, uri, created_at) \
         VALUES ($1, $2, $3, false, $4, $5) RETURNING id",
    )
    .bind(account_id)
    .bind(content)
    .bind(visibility)
    .bind(format!(
        "https://remote.example/statuses/{}",
        uuid::Uuid::new_v4()
    ))
    .bind(created_at)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Run the fan-out job inline — the worker isn't started in tests.
async fn run_fanout(state: &AppState, status_id: i64) {
    let ctx = JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    };
    TimelineFanOutJob
        .run(&ctx, &json!({ "status_id": status_id }))
        .await
        .unwrap();
}

async fn run_backfill(state: &AppState, follower: i64, followee: i64) {
    let ctx = JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    };
    TimelineFanOutJob
        .run(&ctx, &json!({ "backfill_for": follower, "of": followee }))
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Home timeline
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_shows_own_and_followed_newest_first() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let bob_id = account_id(&env.state.db, "bob").await;

    // Alice follows Bob (not Carol); Bob posts twice, Carol once.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let own = post(&env.app, &alice, json!({"status": "from alice"})).await;
    let b1 = post(&env.app, &bob, json!({"status": "b1"})).await;
    let b2 = post(&env.app, &bob, json!({"status": "b2"})).await;
    post(&env.app, &carol, json!({"status": "from carol"})).await;

    for id in [b1.parse::<i64>().unwrap(), b2.parse::<i64>().unwrap()] {
        run_fanout(&env.state, id).await;
    }
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    let expected: Vec<i64> = [b2, b1, own].iter().map(|s| s.parse().unwrap()).collect();
    assert_eq!(ids, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_paginates_with_link_headers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let mut ids = Vec::new();
    for i in 0..4 {
        ids.push(
            post(&env.app, &alice, json!({"status": format!("post {i}")}))
                .await
                .parse::<i64>()
                .unwrap(),
        );
    }
    // limit=2 → first page = newest two, Link rel=next + rel=prev.
    let (status, headers, page1) =
        timeline_ids(&env.app, "/api/v1/timelines/home?limit=2", Some(&alice)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1, vec![ids[3], ids[2]]);
    let link = headers
        .get(header::LINK)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(link.contains("rel=\"next\""), "missing next: {link}");
    assert!(link.contains("rel=\"prev\""), "missing prev: {link}");
    let max_id = link
        .split("max_id=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .and_then(|s| s.split('>').next())
        .unwrap()
        .to_string();
    let (_, _, page2) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/home?limit=2&max_id={max_id}"),
        Some(&alice),
    )
    .await;
    assert_eq!(page2, vec![ids[1], ids[0]]);
    // min_id returns the immediately-newer page, still newest-first.
    let (_, _, newer) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/home?limit=2&min_id={}", ids[0]),
        Some(&alice),
    )
    .await;
    assert_eq!(newer, vec![ids[2], ids[1]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_hides_boosts_when_show_reblogs_off() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let dave = register(&env.app, "dave", "d@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id = account_id(&env.state.db, "bob").await;

    let target = post(&env.app, &dave, json!({"status": "boost me"})).await;
    let boost_status = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{target}/reblog"),
        Some(&bob),
        Some(json!({})),
    )
    .await;
    assert_eq!(boost_status.0, StatusCode::OK);
    let boost_id: i64 = boost_status.2["id"].as_str().unwrap().parse().unwrap();

    // Alice follows Bob with boosts hidden; Dave follows Bob normally.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({"reblogs": false})),
    )
    .await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&dave),
        Some(json!({})),
    )
    .await;
    run_fanout(&env.state, boost_id).await;

    let (_, _, alice_ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert!(
        !alice_ids.contains(&boost_id),
        "alice must not see the boost"
    );
    let (_, _, dave_ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&dave)).await;
    assert!(dave_ids.contains(&boost_id), "dave sees the boost");
}

// ---------------------------------------------------------------------------
// Public timelines
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_local_and_federated_scopes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    post(&env.app, &alice, json!({"status": "local public"})).await;
    post(
        &env.app,
        &alice,
        json!({"status": "local unlisted", "visibility": "unlisted"}),
    )
    .await;
    let remote = insert_remote_account(&env.state.db, "eve", "remote.example").await;
    let remote_public =
        insert_remote_status(&env.state.db, remote, "remote public", "public").await;
    let remote_unlisted =
        insert_remote_status(&env.state.db, remote, "remote unlisted", "unlisted").await;
    let local_public: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE account_id = $1 AND visibility = 'public' ORDER BY id DESC LIMIT 1",
    )
    .bind(account_id(&env.state.db, "alice").await)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    // Federated (anonymous) — local + remote public only.
    let (status, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ids.contains(&local_public) && ids.contains(&remote_public));
    assert!(!ids.contains(&remote_unlisted));

    // local=true — remote excluded.
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public?local=true", None).await;
    assert!(ids.contains(&local_public));
    assert!(!ids.contains(&remote_public));

    // remote=true — local excluded.
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public?remote=true", None).await;
    assert!(ids.contains(&remote_public));
    assert!(!ids.contains(&local_public));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderation_filters_apply_to_viewer_and_scope() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    let bob_post = post(&env.app, &bob, json!({"status": "bob post"})).await;
    let bob_status_id: i64 = bob_post.parse().unwrap();

    // Mute hides the author for the muted viewer only.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/mute"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", Some(&alice)).await;
    assert!(!ids.contains(&bob_status_id), "muted author must be absent");
    // Anonymous viewers don't inherit user mutes.
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert!(ids.contains(&bob_status_id));

    // Unmute, block instead — blocks hide in both directions.
    request(
        &env.app,
        "DELETE",
        &format!("/api/v1/accounts/{bob_id}/mute"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/block"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", Some(&alice)).await;
    assert!(
        !ids.contains(&bob_status_id),
        "blocked author must be absent"
    );
    request(
        &env.app,
        "DELETE",
        &format!("/api/v1/accounts/{bob_id}/block"),
        Some(&alice),
        Some(json!({})),
    )
    .await;

    // Suspended authors vanish everywhere.
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(bob_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert!(
        !ids.contains(&bob_status_id),
        "suspended author must be absent"
    );

    // Instance domain blocks (suspend) remove remote authors everywhere.
    let remote = insert_remote_account(&env.state.db, "spammer", "spam.example").await;
    let spam = insert_remote_status(&env.state.db, remote, "spam", "public").await;
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('spam.example','suspend')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert!(
        !ids.contains(&spam),
        "domain-suspended author must be absent"
    );

    // A per-user domain block hides the domain for that user.
    let remote2 = insert_remote_account(&env.state.db, "ned", "ned.example").await;
    let ned_post = insert_remote_status(&env.state.db, remote2, "ned", "public").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    sqlx::query(
        "INSERT INTO account_domain_blocks (account_id, domain) VALUES ($1, 'ned.example')",
    )
    .bind(alice_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", Some(&alice)).await;
    assert!(!ids.contains(&ned_post));
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert!(ids.contains(&ned_post));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_languages_hides_posts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    post(
        &env.app,
        &bob,
        json!({"status": "bonjour", "language": "fr"}),
    )
    .await;
    let en = post(&env.app, &bob, json!({"status": "hello", "language": "en"})).await;
    let en_id: i64 = en.parse().unwrap();
    let alice_id = account_id(&env.state.db, "alice").await;
    sqlx::query("UPDATE users SET filter_languages = ARRAY['fr'] WHERE account_id = $1")
        .bind(alice_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", Some(&alice)).await;
    assert_eq!(ids, vec![en_id]);
    // Anonymous viewers carry no language filter.
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert_eq!(ids.len(), 2);
}

/// Regression: `a.domain = ANY(SELECT …)` is NULL — not false — for
/// local accounts (`domain IS NULL`), so a non-empty `domain_blocks`
/// used to hide every local status from every timeline scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_blocks_do_not_hide_local_statuses() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let sid = post(&env.app, &alice, json!({"status": "still here"})).await;
    let sid: i64 = sid.parse().unwrap();
    let alice_id = account_id(&env.state.db, "alice").await;
    sqlx::query(
        "INSERT INTO domain_blocks (domain, severity, created_by_account_id) \
         VALUES ('suspended.example', 'suspend', $1)",
    )
    .bind(alice_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (_, _, ids) = timeline_ids(
        &env.app,
        &format!("/api/v1/accounts/{alice_id}/statuses"),
        Some(&alice),
    )
    .await;
    assert!(ids.contains(&sid), "local status hidden: {ids:?}");
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", Some(&alice)).await;
    assert!(ids.contains(&sid), "local status hidden publicly: {ids:?}");
}

// ---------------------------------------------------------------------------
// List & tag timelines
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_timeline_membership_policy_and_ownership() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (bob_id, carol_id) = (
        account_id(&env.state.db, "bob").await,
        account_id(&env.state.db, "carol").await,
    );

    // Lists require membership follows.
    for target in [bob_id, carol_id] {
        request(
            &env.app,
            "POST",
            &format!("/api/v1/accounts/{target}/follow"),
            Some(&alice),
            Some(json!({})),
        )
        .await;
    }
    let (_, _, list) = request(
        &env.app,
        "POST",
        "/api/v1/lists",
        Some(&alice),
        Some(json!({"title": "crew", "replies_policy": "none"})),
    )
    .await;
    let list_id = list["id"].as_str().unwrap().to_string();
    request(
        &env.app,
        "POST",
        &format!("/api/v1/lists/{list_id}/accounts"),
        Some(&alice),
        Some(json!({"account_ids": [bob_id.to_string()]})),
    )
    .await;

    let b1 = post(&env.app, &bob, json!({"status": "member post"})).await;
    post(&env.app, &carol, json!({"status": "non-member post"})).await;
    let reply = post(
        &env.app,
        &bob,
        json!({"status": "a reply", "in_reply_to_id": b1}),
    )
    .await;
    let reply_id: i64 = reply.parse().unwrap();
    let b1_id: i64 = b1.parse().unwrap();

    // members only; replies_policy=none hides the reply.
    let (status, _, ids) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/list/{list_id}"),
        Some(&alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids, vec![b1_id], "expected member post only");
    assert!(!ids.contains(&reply_id));

    // Foreign list → 404.
    let (status, _, _) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/list/{list_id}"),
        Some(&bob),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exclusive_list_removes_member_from_home() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let b1 = post(&env.app, &bob, json!({"status": "exclusive member"}))
        .await
        .parse::<i64>()
        .unwrap();

    let (_, _, list) = request(
        &env.app,
        "POST",
        "/api/v1/lists",
        Some(&alice),
        Some(json!({"title": "x", "exclusive": true})),
    )
    .await;
    let list_id = list["id"].as_str().unwrap().to_string();
    request(
        &env.app,
        "POST",
        &format!("/api/v1/lists/{list_id}/accounts"),
        Some(&alice),
        Some(json!({"account_ids": [bob_id.to_string()]})),
    )
    .await;

    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert!(
        !ids.contains(&b1),
        "exclusive list member must not appear in home"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tag_timeline_matches_public_only() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let tagged = post(&env.app, &alice, json!({"status": "love #Rust"})).await;
    let tagged_id: i64 = tagged.parse().unwrap();
    post(&env.app, &alice, json!({"status": "untagged"})).await;
    post(
        &env.app,
        &alice,
        json!({"status": "quiet #rust", "visibility": "unlisted"}),
    )
    .await;

    let (status, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/tag/rust", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids, vec![tagged_id], "case-insensitive public match only");

    // local=true restricts to local authors.
    let remote = insert_remote_account(&env.state.db, "eve", "remote.example").await;
    let remote_tagged = insert_remote_status(&env.state.db, remote, "#rust remote", "public").await;
    sqlx::query(
        "INSERT INTO status_tags (status_id, tag_id) \
         SELECT $1, t.id FROM tags t WHERE lower(t.name) = 'rust'",
    )
    .bind(remote_tagged)
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/tag/rust?local=true", None).await;
    assert_eq!(ids, vec![tagged_id]);
}

// ---------------------------------------------------------------------------
// Fan-out, fallback and streaming
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fanout_populates_index_and_trims() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (alice_id, bob_id) = (
        account_id(&env.state.db, "alice").await,
        account_id(&env.state.db, "bob").await,
    );
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({})),
    )
    .await;

    let s = post(&env.app, &bob, json!({"status": "fanned"}))
        .await
        .parse::<i64>()
        .unwrap();
    run_fanout(&env.state, s).await;
    let ids = fanout::index_ids(&env.state.redis, alice_id).await.unwrap();
    assert_eq!(ids, vec![s]);
    // The author's own feed gets it too.
    assert!(fanout::index_ids(&env.state.redis, bob_id)
        .await
        .unwrap()
        .contains(&s));

    // Trimming: lower the cap and fan a burst through `add` directly.
    let cfg = yonder::config::TimelinesConfig {
        home_max_entries: 3,
        ..Default::default()
    };
    let mut posted = Vec::new();
    for i in 0..5 {
        let id = post(&env.app, &bob, json!({"status": format!("burst {i}")}))
            .await
            .parse::<i64>()
            .unwrap();
        fanout::add(&env.state.db, &env.state.redis, &cfg, id, bob_id)
            .await
            .unwrap();
        posted.push(id);
    }
    let ids = fanout::index_ids(&env.state.redis, alice_id).await.unwrap();
    assert_eq!(ids.len(), 3, "index trimmed to cap: {ids:?}");
    assert_eq!(ids, posted[2..].iter().rev().cloned().collect::<Vec<_>>());
}

/// Remote authors head no home index: fan-out writes only their local
/// followers' feeds. A `home:v2:{remote_id}` index is pure garbage —
/// nobody can ever read it, and on a well-connected instance remote
/// authors outnumber locals by orders of magnitude.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_author_gets_no_home_index() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let remote = insert_remote_account(&env.state.db, "eve", "remote.example").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(alice_id)
        .bind(remote)
        .execute(&env.state.db)
        .await
        .unwrap();

    let s = insert_remote_status(&env.state.db, remote, "hi from eve", "public").await;
    run_fanout(&env.state, s).await;

    assert_eq!(
        fanout::index_ids(&env.state.redis, alice_id).await.unwrap(),
        vec![s]
    );
    assert!(
        fanout::index_ids(&env.state.redis, remote)
            .await
            .unwrap()
            .is_empty(),
        "remote author must not own a home index"
    );

    // Backfill is guarded the same way — a remote "follower" (e.g.
    // Accept processing for a remote follow) owns no index either.
    let local = post(&env.app, &alice, json!({"status": "alice post"}))
        .await
        .parse::<i64>()
        .unwrap();
    fanout::backfill(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        remote,
        alice_id,
    )
    .await
    .unwrap();
    assert!(
        fanout::index_ids(&env.state.redis, remote)
            .await
            .unwrap()
            .is_empty(),
        "backfill must not index a remote follower's feed"
    );
    let _ = local;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_index_falls_back_to_sql_and_repopulates() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (alice_id, bob_id) = (
        account_id(&env.state.db, "alice").await,
        account_id(&env.state.db, "bob").await,
    );
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let s = post(&env.app, &bob, json!({"status": "sql only"}))
        .await
        .parse::<i64>()
        .unwrap();
    // No fan-out ran — the index is cold. Home still answers.
    assert!(fanout::index_ids(&env.state.redis, alice_id)
        .await
        .unwrap()
        .is_empty());
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert!(ids.contains(&s), "SQL fallback must cover a cold index");
    // …and the miss repopulated the index for next time.
    assert!(fanout::index_ids(&env.state.redis, alice_id)
        .await
        .unwrap()
        .contains(&s));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backfill_on_follow_seeds_index() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (alice_id, bob_id) = (
        account_id(&env.state.db, "alice").await,
        account_id(&env.state.db, "bob").await,
    );
    let older = post(&env.app, &bob, json!({"status": "pre-follow"}))
        .await
        .parse::<i64>()
        .unwrap();
    // The REST follow enqueues the backfill job; run it inline.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    run_backfill(&env.state, alice_id, bob_id).await;
    assert_eq!(
        fanout::index_ids(&env.state.redis, alice_id).await.unwrap(),
        vec![older]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_receives_update_and_delete() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let mut rx = env.state.bus.subscribe();
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (alice_id, bob_id) = (
        account_id(&env.state.db, "alice").await,
        account_id(&env.state.db, "bob").await,
    );
    let bob_uid = user_id(&env.state.db, bob_id).await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{alice_id}/follow"),
        Some(&bob),
        Some(json!({})),
    )
    .await;

    let id = post(&env.app, &alice, json!({"status": "stream me #rust"})).await;
    let mut streams = std::collections::HashSet::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "update" {
            streams.insert(ev.stream);
        }
    }
    assert!(streams.contains("public"), "public stream: {streams:?}");
    assert!(streams.contains("public:local"));
    assert!(streams.contains("hashtag:rust"));
    assert!(
        streams.contains(&format!("user:{bob_uid}")),
        "follower user stream: {streams:?}"
    );

    // Delete → `delete` on the same streams.
    request(
        &env.app,
        "DELETE",
        &format!("/api/v1/statuses/{id}"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let mut deleted = std::collections::HashSet::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "delete" {
            deleted.insert(ev.stream);
        }
    }
    assert!(deleted.contains("public"));
    assert!(deleted.contains(&format!("user:{bob_uid}")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeline_rate_limit_bucket() {
    let mut config = Config::default();
    config.rate_limit.timeline = RateLimit {
        limit: 1,
        period_seconds: 60,
        authenticated_limit: None,
    };
    let _permit = harness::acquire().await;
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (s1, _, _) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, _, _) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert_eq!(s2, StatusCode::TOO_MANY_REQUESTS);
    // Anonymous hits the same bucket on the public timeline.
    let mut config = Config::default();
    config.rate_limit.timeline = RateLimit {
        limit: 1,
        period_seconds: 60,
        authenticated_limit: None,
    };
    let Some(env) = test_env(config).await else {
        return;
    };
    let (s1, _, _) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, _, _) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    assert_eq!(s2, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redis_outage_falls_back_to_sql() {
    // A dedicated Redis we can kill mid-test — the shared container
    // must stay up for everyone else.
    let _permit = harness::acquire().await;
    let Some(infra) = harness::infra().await else {
        return;
    };
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let mut config = Config::default();
    let Some((redis_handle, kill_switch)) =
        harness::dedicated_redis(&mut config.redis, &slug).await
    else {
        return;
    };
    let env = build_env(config, pool, redis_handle).await;
    let alice = register(&env.app, "alice", "a@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let s = post(&env.app, &alice, json!({"status": "durable"}))
        .await
        .parse::<i64>()
        .unwrap();

    // Kill Redis — read_home must degrade to the SQL page, not 5xx.
    drop(kill_switch);
    let filters = timelines::Filters {
        viewer: Some(alice_id),
        ..Default::default()
    };
    let page = yonder::http::paginate::Page {
        max_id: None,
        since_id: None,
        limit: 20,
    };
    let rows = tokio::time::timeout(
        Duration::from_secs(30),
        fanout::read_home(
            &env.state.db,
            &env.state.redis,
            &env.state.config().timelines,
            &filters,
            &page,
        ),
    )
    .await
    .expect("read_home timed out on dead redis")
    .unwrap();
    assert!(rows.iter().any(|r| r.id == s));
}

// ---------------------------------------------------------------------------
// Review-fix regressions
// ---------------------------------------------------------------------------

/// `direct` statuses are DMs: they stream only to the mentioned local
/// users and the author — never to public, hashtag, list, or an
/// unmentioned follower's `user` stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_status_streams_only_to_recipients() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let mut rx = env.state.bus.subscribe();
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    let (alice_uid, bob_uid, carol_uid) = (
        user_id(&env.state.db, alice_id).await,
        user_id(&env.state.db, bob_id).await,
        user_id(&env.state.db, account_id(&env.state.db, "carol").await).await,
    );
    // Bob and Carol both follow Alice; only Bob is mentioned.
    for token in [&bob, &carol] {
        request(
            &env.app,
            "POST",
            &format!("/api/v1/accounts/{alice_id}/follow"),
            Some(token),
            Some(json!({})),
        )
        .await;
    }
    // Drain the follow-time events before the interesting write.
    while rx.try_recv().is_ok() {}

    let id = post(
        &env.app,
        &alice,
        json!({"status": "@bob secret", "visibility": "direct"}),
    )
    .await;
    let mut streams = std::collections::HashSet::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "update" {
            streams.insert(ev.stream);
        }
    }
    assert!(
        streams.contains(&format!("user:{bob_uid}")),
        "mentioned user stream: {streams:?}"
    );
    assert!(
        streams.contains(&format!("user:{alice_uid}")),
        "author's own stream: {streams:?}"
    );
    assert!(
        !streams.contains("public"),
        "DM leaked to public: {streams:?}"
    );
    assert!(
        !streams.contains(&format!("user:{carol_uid}")),
        "DM leaked to unmentioned follower: {streams:?}"
    );
    assert!(
        !streams
            .iter()
            .any(|s| s.starts_with("hashtag") || s.starts_with("list")),
        "DM leaked to tag/list stream: {streams:?}"
    );

    // Same audience for the `delete` event.
    request(
        &env.app,
        "DELETE",
        &format!("/api/v1/statuses/{id}"),
        Some(&alice),
        Some(json!({})),
    )
    .await;
    let mut deleted = std::collections::HashSet::new();
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "delete" {
            deleted.insert(ev.stream);
        }
    }
    assert!(deleted.contains(&format!("user:{bob_uid}")));
    assert!(!deleted.contains("public"));
    assert!(!deleted.contains(&format!("user:{carol_uid}")));
}

/// A remote `Create` redelivered for an already-materialized object
/// must not re-publish `update` events (the upsert is idempotent; the
/// notification isn't, unless gated on "new row").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_create_redelivery_does_not_restream() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let mut rx = env.state.bus.subscribe();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let activity = pubby_sdk::Activity {
        id: format!("{BASE}/ap/activities/tl1"),
        activity_type: "Create".into(),
        actor: "https://remote.test/users/eve".into(),
        object: json!({
            "id": "https://remote.test/objects/tl1",
            "type": "Note",
            "attributedTo": "https://remote.test/users/eve",
            "content": "<p>hi from remote</p>",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        }),
        to: vec!["https://www.w3.org/ns/activitystreams#Public".into()],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    assert!(yonder::posts::remote::handle(&core, &activity, &activity.to_json()).await);
    // The same Create delivered again (relay retry, second inbox).
    assert!(yonder::posts::remote::handle(&core, &activity, &activity.to_json()).await);

    let mut updates = 0;
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "update" {
            updates += 1;
        }
    }
    assert_eq!(updates, 1, "redelivered Create re-published `update`");
}

/// Remote inline images: an `<img>` in `content` that the same object
/// also delivers as an image `attachment` stays inline and does NOT
/// also become a `media_attachments` row; unattached `<img>`s are
/// dropped; converted (Article) objects keep content images
/// unconditionally (Friendica articles carry them only in `content`);
/// attachment-only images still materialize normally, including
/// SocialHome/PyFed `type: "Image"` entries without `mediaType`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_inline_images_preserved_and_deduped() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let img = "https://remote.test/media/pic.png";
    let note = |id: &str, content: &str, attachment: Value| {
        json!({
            "id": format!("https://remote.test/objects/{id}"),
            "type": "Note",
            "attributedTo": "https://remote.test/users/eve",
            "content": content,
            "attachment": attachment,
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        })
    };
    let image_att = |url: &str| json!([{"type": "Image", "mediaType": "image/png", "url": url, "name": "a cat"}]);

    // 1. Inline `<img>` backed by an attachment → inline, no media row.
    ingest_create(
        &core,
        "ri1",
        note(
            "ri1",
            &format!("<p>look <img src=\"{img}\" alt=\"a cat\"></p>"),
            image_att(img),
        ),
    )
    .await;
    // 2. `<img>` with no matching attachment → dropped.
    ingest_create(
        &core,
        "ri2",
        note(
            "ri2",
            "<p><img src=\"https://remote.test/media/other.png\"></p>",
            json!([]),
        ),
    )
    .await;
    // 3. Article (converted) image with no attachment → kept inline.
    ingest_create(
        &core,
        "ri3",
        json!({
            "id": "https://remote.test/objects/ri3",
            "type": "Article",
            "attributedTo": "https://remote.test/users/eve",
            "content": "<p>story <img src=\"https://remote.test/media/art.png\" alt=\"art\"></p>",
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        }),
    )
    .await;
    // 4. Attachment-only image → normal media_attachments row.
    ingest_create(
        &core,
        "ri4",
        note(
            "ri4",
            "<p>pic</p>",
            image_att("https://remote.test/media/only.png"),
        ),
    )
    .await;
    // 5. SocialHome/PyFed: `type: "Image"` + `pyfed:inlineImage`, no
    // mediaType — the inline `<img>` is attachment-backed.
    let social_img = "https://remote.test/media/socialhome.jpg";
    ingest_create(
        &core,
        "ri5",
        note(
            "ri5",
            &format!("<p>look <img src=\"{social_img}\" alt=\"space shuttle\"/></p>"),
            json!([{
                "type": "Image",
                "pyfed:inlineImage": true,
                "name": "space shuttle",
                "url": social_img,
            }]),
        ),
    )
    .await;
    // 6. The same type-only attachment without an inline `<img>` still
    // materializes as fallback media.
    ingest_create(
        &core,
        "ri6",
        note(
            "ri6",
            "<p>fallback</p>",
            json!([{
                "type": "Image",
                "pyfed:inlineImage": true,
                "name": "fallback",
                "url": "https://remote.test/media/fallback.jpg",
            }]),
        ),
    )
    .await;

    let h1 = status_html(&env.state.db, "https://remote.test/objects/ri1").await;
    assert!(h1.contains("data-yonder-inline-image"), "{h1}");
    assert!(h1.contains(&format!("src=\"{img}\"")), "{h1}");
    assert!(h1.contains("a cat"), "{h1}");
    assert_eq!(
        status_media_count(&env.state.db, "https://remote.test/objects/ri1").await,
        0
    );

    let h2 = status_html(&env.state.db, "https://remote.test/objects/ri2").await;
    assert!(!h2.contains("<img"), "{h2}");
    assert_eq!(
        status_media_count(&env.state.db, "https://remote.test/objects/ri2").await,
        0
    );

    let h3 = status_html(&env.state.db, "https://remote.test/objects/ri3").await;
    assert!(h3.contains("data-yonder-inline-image"), "{h3}");
    assert!(h3.contains("art.png"), "{h3}");

    let h4 = status_html(&env.state.db, "https://remote.test/objects/ri4").await;
    assert!(!h4.contains("<img"), "{h4}");
    assert_eq!(
        status_media_count(&env.state.db, "https://remote.test/objects/ri4").await,
        1
    );

    let h5 = status_html(&env.state.db, "https://remote.test/objects/ri5").await;
    assert!(h5.contains("data-yonder-inline-image"), "{h5}");
    assert!(h5.contains(&format!("src=\"{social_img}\"")), "{h5}");
    assert!(h5.contains("space shuttle"), "{h5}");
    assert_eq!(
        status_media_count(&env.state.db, "https://remote.test/objects/ri5").await,
        0
    );

    let h6 = status_html(&env.state.db, "https://remote.test/objects/ri6").await;
    assert!(!h6.contains("<img"), "{h6}");
    assert_eq!(
        status_media_count(&env.state.db, "https://remote.test/objects/ri6").await,
        1
    );
}

/// Remote math: `$…$`/`$$…$$` in federated `content` render through
/// the configured command into `media_attachments` rows just like
/// local posts; an Update reusing the same formula keeps its row,
/// and dropping it detaches the attachment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_math_formulas_render_and_update() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.math.enabled = true;
    config.math.command = harness::fake_math_command();
    let Some(env) = test_env(config).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let uri = "https://remote.test/objects/rm1";
    let activity = |ty: &str, content: &str, updated: Option<&str>| pubby_sdk::Activity {
        id: format!("{BASE}/ap/activities/rm{ty}"),
        activity_type: ty.into(),
        actor: "https://remote.test/users/eve".into(),
        object: json!({
            "id": uri,
            "type": "Note",
            "attributedTo": "https://remote.test/users/eve",
            "content": content,
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
            "updated": updated,
        }),
        to: vec!["https://www.w3.org/ns/activitystreams#Public".into()],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };

    let create = activity("Create", "<p>remote $x^2$ math</p>", None);
    assert!(yonder::posts::remote::handle(&core, &create, &create.to_json()).await);
    let h = status_html(&env.state.db, uri).await;
    assert!(h.contains("data-yonder-math-image=\"inline\""), "{h}");
    assert_eq!(status_media_count(&env.state.db, uri).await, 1);
    let math_id: i64 = sqlx::query_scalar(
        "SELECT ma.id FROM media_attachments ma \
         JOIN statuses s ON s.id = ma.status_id \
         WHERE s.uri = $1 AND ma.math_source IS NOT NULL",
    )
    .bind(uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    // Update keeps the same formula → same attachment row.
    let update = activity(
        "Update",
        "<p>remote $x^2$ math, edited</p>",
        Some("2100-01-01T00:00:00Z"),
    );
    assert!(yonder::posts::remote::handle(&core, &update, &update.to_json()).await);
    let h = status_html(&env.state.db, uri).await;
    assert!(h.contains("data-yonder-math-image=\"inline\""), "{h}");
    assert_eq!(status_media_count(&env.state.db, uri).await, 1);
    let kept: i64 = sqlx::query_scalar(
        "SELECT ma.id FROM media_attachments ma \
         JOIN statuses s ON s.id = ma.status_id \
         WHERE s.uri = $1 AND ma.math_source IS NOT NULL",
    )
    .bind(uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(kept, math_id, "identical formula must reuse its row");

    // Update dropping the formula → attachment detached.
    let update = activity(
        "Update",
        "<p>remote math, gone</p>",
        Some("2100-01-02T00:00:00Z"),
    );
    assert!(yonder::posts::remote::handle(&core, &update, &update.to_json()).await);
    let h = status_html(&env.state.db, uri).await;
    assert!(!h.contains("data-yonder-math-image"), "{h}");
    assert_eq!(status_media_count(&env.state.db, uri).await, 0);
}

/// A remote `Question`'s `replies.totalItems` seeds the option
/// tallies, and the entity's `votes_count` is their sum — counting
/// only local `poll_votes` rows would report 0 (remote ballots never
/// materialize rows). A tally re-ingest keeps local votes on top:
/// ballots never federate, so the stored count is remote tally +
/// local votes. `voters_count` is `multiple`-only (Mastodon parity).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_poll_tallies_sum_and_refresh_preserves_local_votes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let voter = register(&env.app, "gwen", "gwen@example.com").await;
    let question = |a: i64, b: i64| {
        json!({
            "id": "https://remote.test/objects/poll1",
            "type": "Question",
            "attributedTo": "https://remote.test/users/eve",
            "content": "<p>pick one</p>",
            "endTime": "2099-01-01T00:00:00Z",
            "oneOf": [
                {"name": "a", "replies": {"type": "Collection", "totalItems": a}},
                {"name": "b", "replies": {"type": "Collection", "totalItems": b}},
            ],
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        })
    };
    ingest_create(&core, "poll1", question(3, 5)).await;

    let status_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/poll1'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (s, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["poll"]["votes_count"], 8);
    assert_eq!(body["poll"]["options"][0]["votes_count"], 3);
    assert_eq!(body["poll"]["options"][1]["votes_count"], 5);
    assert_eq!(body["poll"]["voters_count"], Value::Null);

    // A local ballot lands on top of the remote tally.
    let poll_id = body["poll"]["id"].as_str().unwrap().to_string();
    let (s, _, poll) = request(
        &env.app,
        "POST",
        &format!("/api/v1/polls/{poll_id}/votes"),
        Some(&voter),
        Some(json!({"choices": [1]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{poll}");
    assert_eq!(poll["votes_count"], 9);
    assert_eq!(poll["options"][1]["votes_count"], 6);

    // A re-ingest with fresh remote tallies keeps the local vote.
    ingest_create(&core, "poll1", question(10, 20)).await;
    let (s, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["poll"]["votes_count"], 31);
    assert_eq!(body["poll"]["options"][0]["votes_count"], 10);
    assert_eq!(body["poll"]["options"][1]["votes_count"], 21);

    // `multiple` (`anyOf`) polls surface the locally-known voter
    // count — `voters_count` is only null for single-choice.
    ingest_create(
        &core,
        "poll2",
        json!({
            "id": "https://remote.test/objects/poll2",
            "type": "Question",
            "attributedTo": "https://remote.test/users/eve",
            "content": "<p>pick many</p>",
            "endTime": "2099-01-01T00:00:00Z",
            "anyOf": [
                {"name": "x", "replies": {"type": "Collection", "totalItems": 7}},
                {"name": "y", "replies": {"type": "Collection", "totalItems": 11}},
            ],
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        }),
    )
    .await;
    let status_id2: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/poll2'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (s, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id2}"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["poll"]["multiple"], true);
    assert_eq!(body["poll"]["votes_count"], 18);
    assert_eq!(body["poll"]["voters_count"], 0);
}

/// A federated poll answer (Mastodon-shaped `Create` of a content-less
/// `Note` naming an option, `inReplyTo` the poll) is tallied as a vote
/// and never materializes as a reply; a second single-choice ballot
/// from the same voter is consumed without changing the tally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_poll_answers_are_tallied_not_stored_as_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let voter = register(&env.app, "gwen", "gwen@example.com").await;
    ingest_create(
        &core,
        "poll3",
        json!({
            "id": "https://remote.test/objects/poll3",
            "type": "Question",
            "attributedTo": "https://remote.test/users/eve",
            "content": "<p>pick one</p>",
            "endTime": "2099-01-01T00:00:00Z",
            "oneOf": [
                {"name": "a", "replies": {"type": "Collection", "totalItems": 3}},
                {"name": "b", "replies": {"type": "Collection", "totalItems": 5}},
            ],
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
        }),
    )
    .await;
    let vote = |id: &str, title: &str| pubby_sdk::Activity {
        id: format!("{BASE}/ap/activities/{id}"),
        activity_type: "Create".into(),
        actor: "https://remote.test/users/mallory".into(),
        object: json!({
            "id": format!("https://remote.test/users/mallory#votes/{id}"),
            "type": "Note",
            "name": title,
            "inReplyTo": "https://remote.test/objects/poll3",
            "to": ["https://remote.test/users/eve"],
        }),
        to: vec![],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    for (id, title) in [("v1", "b"), ("v2", "a")] {
        let activity = vote(id, title);
        assert!(
            yonder::posts::remote::handle(&core, &activity, &activity.to_json()).await,
            "{id} was not consumed"
        );
    }

    let replies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses WHERE uri LIKE 'https://remote.test/users/mallory#votes/%'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(replies, 0);
    let status_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/poll3'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (s, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["poll"]["votes_count"], 9);
    assert_eq!(body["poll"]["options"][0]["votes_count"], 3);
    assert_eq!(body["poll"]["options"][1]["votes_count"], 6);
}

async fn ingest_create(core: &yonder::activitypub::ApCore, id: &str, object: Value) {
    let activity = pubby_sdk::Activity {
        id: format!("{BASE}/ap/activities/{id}"),
        activity_type: "Create".into(),
        actor: "https://remote.test/users/eve".into(),
        object,
        to: vec!["https://www.w3.org/ns/activitystreams#Public".into()],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    assert!(
        yonder::posts::remote::handle(core, &activity, &activity.to_json()).await,
        "{id} was not ingested"
    );
}

async fn status_html(db: &PgPool, uri: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT content_html FROM statuses WHERE uri = $1")
        .bind(uri)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn status_media_count(db: &PgPool, uri: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM media_attachments ma \
         JOIN statuses s ON s.id = ma.status_id WHERE s.uri = $1",
    )
    .bind(uri)
    .fetch_one(db)
    .await
    .unwrap()
}

/// An existing index key with an empty *window* must not trigger a
/// rebuild — only a missing key (cold index) does. Detectable because
/// a rebuild would pull in statuses whose fan-out never ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_index_empty_window_not_repopulated() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{alice_id}/follow"),
        Some(&bob),
        Some(json!({})),
    )
    .await;
    let s1 = post(&env.app, &alice, json!({"status": "s1"})).await;
    let s2 = post(&env.app, &alice, json!({"status": "s2"})).await;
    for id in [s1, s2].iter().map(|s| s.parse::<i64>().unwrap()) {
        run_fanout(&env.state, id).await;
    }
    // s3 is enqueued but never fanned out (no worker in tests) — a
    // repopulate would add it to the index.
    post(&env.app, &alice, json!({"status": "s3"})).await;

    let before = fanout::index_ids(&env.state.redis, bob_id).await.unwrap();
    assert_eq!(before.len(), 2);
    let filters = timelines::Filters {
        viewer: Some(bob_id),
        ..Default::default()
    };
    let page = yonder::http::paginate::Page {
        // Window strictly below the oldest member → empty.
        max_id: Some(*before.last().unwrap()),
        since_id: None,
        limit: 20,
    };
    let rows = fanout::read_home(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        &filters,
        &page,
    )
    .await
    .unwrap();
    assert!(rows.is_empty());
    let after = fanout::index_ids(&env.state.redis, bob_id).await.unwrap();
    assert_eq!(before, after, "empty window triggered a repopulate");
}

/// A *missing* key does repopulate — and the rebuild trims to
/// `home_max_entries`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_index_repopulates_and_trims() {
    let mut config = Config::default();
    config.timelines.home_max_entries = 5;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{alice_id}/follow"),
        Some(&bob),
        Some(json!({})),
    )
    .await;
    let mut posted = Vec::new();
    for i in 0..8 {
        posted.push(
            post(&env.app, &alice, json!({"status": format!("s{i}")}))
                .await
                .parse::<i64>()
                .unwrap(),
        );
    }
    let filters = timelines::Filters {
        viewer: Some(bob_id),
        ..Default::default()
    };
    let page = yonder::http::paginate::Page {
        max_id: None,
        since_id: None,
        limit: 20,
    };
    let rows = fanout::read_home(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        &filters,
        &page,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 8);
    let index = fanout::index_ids(&env.state.redis, bob_id).await.unwrap();
    assert_eq!(index.len(), 5, "rebuild must trim to home_max_entries");
    assert_eq!(index[0], *posted.last().unwrap(), "newest first");
}

// ---------------------------------------------------------------------------
// Chronological ordering — remote objects sort by `published`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_fetched_remote_sorts_by_published_not_ingestion() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    // Two fresh local posts — newer than the remote status by
    // `published`, older than it by insertion id.
    let fresh1 = post(&env.app, &alice, json!({"status": "fresh one"}))
        .await
        .parse::<i64>()
        .unwrap();
    let fresh2 = post(&env.app, &alice, json!({"status": "fresh two"}))
        .await
        .parse::<i64>()
        .unwrap();
    // A remote status published days ago but materialized just now —
    // like one fetched through a URL search; it gets the *largest* id,
    // which used to put it on top of every timeline.
    let remote = insert_remote_account(&env.state.db, "old", "remote.example").await;
    let stale = insert_remote_status_at(
        &env.state.db,
        remote,
        "days-old remote",
        "public",
        chrono::Utc::now() - chrono::Duration::days(3),
    )
    .await;
    assert!(stale > fresh2, "the late insert must hold the biggest id");

    // Federated: `stale` sorts at its real (published) position — below
    // the fresh posts, not on top.
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/public", None).await;
    let pos = |ids: &[i64], id| ids.iter().position(|x| *x == id).unwrap_or(usize::MAX);
    assert!(ids.contains(&stale) && ids.contains(&fresh2), "{ids:?}");
    assert!(pos(&ids, stale) > pos(&ids, fresh2), "{ids:?}");

    // `max_id` on the newest local post still reaches `stale` even
    // though stale.id > max_id — the cursor translates to the
    // `(created_at, id)` position, not raw id order.
    let (_, _, ids) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/public?max_id={fresh2}"),
        None,
    )
    .await;
    assert!(
        ids.contains(&stale),
        "older page must include the backdated status: {ids:?}"
    );
    assert!(!ids.contains(&fresh2));

    // `since_id` on `stale` returns everything published after it.
    let (_, _, ids) = timeline_ids(
        &env.app,
        &format!("/api/v1/timelines/public?since_id={stale}"),
        None,
    )
    .await;
    assert!(ids.contains(&fresh1) && ids.contains(&fresh2), "{ids:?}");
    assert!(!ids.contains(&stale));

    // Home: alice follows the remote author and the stale post fans
    // out — its `created_at` score lands it below the fresh posts in
    // the Redis index too.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(alice_id)
        .bind(remote)
        .execute(&env.state.db)
        .await
        .unwrap();
    run_fanout(&env.state, fresh1).await;
    run_fanout(&env.state, fresh2).await;
    run_fanout(&env.state, stale).await;
    let (_, _, ids) = timeline_ids(&env.app, "/api/v1/timelines/home", Some(&alice)).await;
    assert!(ids.contains(&stale) && ids.contains(&fresh2), "{ids:?}");
    assert!(pos(&ids, stale) > pos(&ids, fresh2), "{ids:?}");
}

/// A local edit streams `status.update` — Mastodon's edit event —
/// never `update` (which would surface as a new pending post).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_edit_streams_status_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let mut rx = env.state.bus.subscribe();
    let alice = register(&env.app, "alice", "a@x.com").await;
    let id = post(&env.app, &alice, json!({"status": "before edit"})).await;
    while rx.try_recv().is_ok() {}

    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{id}"),
        Some(&alice),
        Some(json!({"status": "after edit"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let mut edits = Vec::new();
    let mut news = 0;
    while let Ok(ev) = rx.try_recv() {
        match ev.event.as_str() {
            "status.update" => edits.push(ev),
            "update" => news += 1,
            _ => {}
        }
    }
    assert_eq!(news, 0, "an edit must not stream as a new post");
    assert!(
        edits
            .iter()
            .any(|e| e.stream == "public" && e.payload["id"].as_str() == Some(id.as_str())),
        "expected status.update on public for {id}: {edits:?}"
    );
}

/// An accepted remote `Update` streams `status.update` on the
/// streams the status occupies — remote edits reach live timelines
/// like Mastodon's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_update_streams_status_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let mut rx = env.state.bus.subscribe();
    let core = env.state.ap.as_ref().unwrap().core.clone();

    let activity = |ty: &str, content: &str, updated: Option<&str>| pubby_sdk::Activity {
        id: format!("{BASE}/ap/activities/upd{}", ty),
        activity_type: ty.into(),
        actor: "https://remote.test/users/eve".into(),
        object: json!({
            "id": "https://remote.test/objects/upd1",
            "type": "Note",
            "attributedTo": "https://remote.test/users/eve",
            "content": content,
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "published": "2025-01-01T00:00:00Z",
            "updated": updated,
        }),
        to: vec!["https://www.w3.org/ns/activitystreams#Public".into()],
        cc: vec![],
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    let create = activity("Create", "<p>original</p>", None);
    assert!(yonder::posts::remote::handle(&core, &create, &create.to_json()).await);
    while rx.try_recv().is_ok() {}

    let update = activity(
        "Update",
        "<p>edited remote</p>",
        Some("2100-01-01T00:00:00Z"),
    );
    assert!(yonder::posts::remote::handle(&core, &update, &update.to_json()).await);

    let mut edits = Vec::new();
    let mut news = 0;
    while let Ok(ev) = rx.try_recv() {
        match ev.event.as_str() {
            "status.update" => edits.push(ev),
            "update" => news += 1,
            _ => {}
        }
    }
    assert_eq!(news, 0, "a remote edit must not stream as a new post");
    assert!(
        edits.iter().any(|e| {
            e.stream == "public"
                && e.payload["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("edited remote"))
        }),
        "expected status.update on public carrying the edit: {edits:?}"
    );

    // A stale Update (older `updated`) produces no event at all.
    let stale = activity("Update", "<p>stale</p>", Some("2025-06-01T00:00:00Z"));
    assert!(yonder::posts::remote::handle(&core, &stale, &stale.to_json()).await);
    let mut any = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.event == "update" || ev.event == "status.update" {
            any = true;
        }
    }
    assert!(!any, "a stale Update must not stream");
}
