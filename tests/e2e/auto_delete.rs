//! Retroactive auto-delete integration tests: the daily sweep stamps
//! eligible old posts of opted-in users into
//! `statuses.scheduled_deletion_at`, keep rules hold in both the sweep
//! and the per-status `StatusDeletion` re-check, and the re-check
//! clears the stamp instead of tombstoning.
//!
//! Same harness conventions as `tests/posting.rs`; skipped when no
//! container runtime is reachable.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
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
    posts::{auto_delete::AutoDeletePostsSweepJob, jobs::StatusDeletionJob},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(mut config: Config) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    config.rate_limit.authentication = RateLimit {
        limit: 10_000,
        period_seconds: 60,
        authenticated_limit: None,
    };
    config.rate_limit.account_creation = config.rate_limit.authentication.clone();
    config.rate_limit.status = config.rate_limit.authentication.clone();
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-auto-delete-{}", uuid::Uuid::new_v4()))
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
                        "username": username, "email": format!("{username}@example.com"),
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

fn job_ctx(env: &Env) -> JobContext {
    JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    }
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Create a status and return its row id.
async fn post(env: &Env, token: &str, body: Value) -> i64 {
    let (status, resp) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    resp["id"].as_str().unwrap().parse().unwrap()
}

/// Backdate rows so the sweep's age predicate sees them as old.
async fn backdate(db: &PgPool, ids: &[i64], days: i64) {
    sqlx::query(
        "UPDATE statuses SET created_at = now() - ($1::int * interval '1 day') WHERE id = ANY($2)",
    )
    .bind(days as i32)
    .bind(ids.to_vec())
    .execute(db)
    .await
    .unwrap();
}

/// The auto-delete stamp, if any.
async fn stamp(db: &PgPool, id: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar("SELECT scheduled_deletion_at FROM statuses WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn tombstoned(db: &PgPool, id: i64) -> bool {
    sqlx::query_scalar("SELECT tombstone FROM statuses WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn run_sweep(env: &Env) {
    AutoDeletePostsSweepJob
        .run(&job_ctx(env), &json!({}))
        .await
        .unwrap();
}

async fn run_status_deletion(env: &Env, payload: Value) {
    StatusDeletionJob::new(env.state.ap.clone())
        .run(&job_ctx(env), &payload)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sweep_stamps_only_eligible_old_posts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let db = &env.state.db;
    let author = register(&env.app, "retro").await;
    // The saver only seeds keep-rule rows directly in SQL — no API
    // calls, so the token is unused.
    let _saver = register(&env.app, "saver").await;
    let author_id = account_id(db, "retro").await;
    let saver_id = account_id(db, "saver").await;

    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 1, "auto_delete_min_favourites": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let eligible = post(&env, &author, json!({"status": "old and plain"})).await;
    let recent = post(&env, &author, json!({"status": "too young"})).await;
    let dm = post(
        &env,
        &author,
        json!({"status": "dm", "visibility": "direct"}),
    )
    .await;
    let article = post(&env, &author, json!({"status": "long-form"})).await;
    let pinned = post(&env, &author, json!({"status": "pinned"})).await;
    let bookmarked = post(&env, &author, json!({"status": "saved"})).await;
    let collected = post(&env, &author, json!({"status": "collected"})).await;
    let followed = post(&env, &author, json!({"status": "followed collection"})).await;
    let at_threshold = post(&env, &author, json!({"status": "five favs"})).await;
    let under_threshold = post(&env, &author, json!({"status": "four favs"})).await;
    let boost = post(&env, &author, json!({"status": "boost target"})).await;

    backdate(
        db,
        &[
            eligible,
            dm,
            article,
            pinned,
            bookmarked,
            collected,
            followed,
            at_threshold,
            under_threshold,
            boost,
        ],
        10,
    )
    .await;

    // Keep-rule holds, seeded the way the production writers would.
    sqlx::query("UPDATE statuses SET object_type = 'Article' WHERE id = $1")
        .bind(article)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO status_pins (account_id, status_id) VALUES ($1, $2)")
        .bind(author_id)
        .bind(pinned)
        .execute(db)
        .await
        .unwrap();
    // Another local account's save protects the post too.
    sqlx::query("INSERT INTO bookmarks (account_id, status_id) VALUES ($1, $2)")
        .bind(saver_id)
        .bind(bookmarked)
        .execute(db)
        .await
        .unwrap();
    let collection: i64 = sqlx::query_scalar(
        "INSERT INTO collections (account_id, title, visibility) \
         VALUES ($1, 'keep', 'public') RETURNING id",
    )
    .bind(saver_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO collection_items (collection_id, status_id, added_by_account_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(collection)
    .bind(collected)
    .bind(saver_id)
    .execute(db)
    .await
    .unwrap();
    let remote_collection: i64 = sqlx::query_scalar(
        "INSERT INTO remote_collections (uri, owner_account_id, doc_type) \
         VALUES ('https://remote.example/collections/1', $1, 'OrderedCollection') RETURNING id",
    )
    .bind(author_id)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO remote_collection_items \
         (remote_collection_id, status_id, remote_status_uri, position) \
         VALUES ($1, $2, 'https://remote.example/statuses/1', 0)",
    )
    .bind(remote_collection)
    .bind(followed)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO collection_follows (account_id, remote_collection_id, transport) \
         VALUES ($1, $2, 'pull')",
    )
    .bind(saver_id)
    .bind(remote_collection)
    .execute(db)
    .await
    .unwrap();
    // Threshold met (`>=`) keeps the post; one under does not.
    sqlx::query("UPDATE statuses SET favourites_count = 5 WHERE id = $1")
        .bind(at_threshold)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE statuses SET favourites_count = 4 WHERE id = $1")
        .bind(under_threshold)
        .execute(db)
        .await
        .unwrap();
    // A boost is not a post the feature retracts: the author's own
    // boost row (reblog_of_id set) is never a candidate.
    let (status, resp) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{boost}/reblog"),
        Some(&author),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let boost_row: i64 = resp["id"].as_str().unwrap().parse().unwrap();
    // A remote row is never a candidate.
    sqlx::query("UPDATE statuses SET local = false WHERE id = $1")
        .bind(recent)
        .execute(db)
        .await
        .unwrap();
    backdate(db, &[recent, boost_row], 10).await;

    run_sweep(&env).await;

    // Eligible: stamped at `created_at + days` (already in the past,
    // so the hourly pipeline drains it oldest-first).
    assert!(stamp(db, eligible).await.is_some(), "eligible must stamp");
    let stamped_at_created: bool = sqlx::query_scalar(
        "SELECT scheduled_deletion_at = created_at + interval '1 day' \
         FROM statuses WHERE id = $1",
    )
    .bind(eligible)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(stamped_at_created);
    // Under threshold: stamped.
    assert!(stamp(db, under_threshold).await.is_some());
    // Every keep rule and exclusion holds: the sweep must not make the
    // row *due*. (Posts created while the setting was enabled already
    // carry a future creation-time stamp — the sweep leaves that alone
    // rather than re-stamping to the past.)
    for id in [
        recent,
        dm,
        article,
        pinned,
        bookmarked,
        collected,
        followed,
        at_threshold,
        boost_row,
    ] {
        let content: String = sqlx::query_scalar("SELECT content FROM statuses WHERE id = $1")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap();
        let due: bool = sqlx::query_scalar(
            "SELECT COALESCE(scheduled_deletion_at <= now(), false) \
             FROM statuses WHERE id = $1",
        )
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
        assert!(!due, "status {id} ({content}) must not be due");
        assert!(!tombstoned(db, id).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lowering_the_setting_restamps() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let db = &env.state.db;
    let author = register(&env.app, "lowerer").await;
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 30})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let post_id = post(&env, &author, json!({"status": "five days old"})).await;
    backdate(db, &[post_id], 5).await;

    // Not old enough under 30 days — the creation-time stamp (now +
    // 30 days) is in the future, and the sweep leaves it there.
    run_sweep(&env).await;
    let due: bool =
        sqlx::query_scalar("SELECT scheduled_deletion_at <= now() FROM statuses WHERE id = $1")
            .bind(post_id)
            .fetch_one(db)
            .await
            .unwrap();
    assert!(!due, "a too-young post must not be due");

    // Lowering the age makes the already-existing post eligible.
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    run_sweep(&env).await;
    assert!(stamp(db, post_id).await.is_some());
}

/// The full pipeline: sweep stamps, the hourly `StatusDeletion` job
/// tombstones — unless the current settings keep the post, in which
/// case the stamp is cleared and the row survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_deletion_tombstones_then_recheck_skips() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let db = &env.state.db;
    let author = register(&env.app, "pipeline").await;
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let doomed = post(&env, &author, json!({"status": "delete me"})).await;
    let kept = post(&env, &author, json!({"status": "keep me"})).await;
    backdate(db, &[doomed, kept], 10).await;

    run_sweep(&env).await;
    assert!(stamp(db, doomed).await.is_some());
    assert!(stamp(db, kept).await.is_some());

    // The per-status job drains the stamp through the full tombstone
    // path (media reclamation, AP Delete, …).
    run_status_deletion(&env, json!({"status_id": doomed})).await;
    assert!(tombstoned(db, doomed).await);

    // The setting was disabled after stamping: the re-check must skip
    // and clear, never tombstone.
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    run_status_deletion(&env, json!({"status_id": kept})).await;
    assert!(!tombstoned(db, kept).await);
    assert!(stamp(db, kept).await.is_none(), "skip must clear the stamp");

    // The CLI's `force` payload bypasses the re-check.
    sqlx::query(
        "UPDATE statuses SET scheduled_deletion_at = now() - interval '1 minute' \
         WHERE id = $1",
    )
    .bind(kept)
    .execute(db)
    .await
    .unwrap();
    run_status_deletion(&env, json!({"status_id": kept, "force": true})).await;
    assert!(tombstoned(db, kept).await);
}

/// Keep rules evaluated at deletion time against the *current*
/// settings: a pin or a threshold met after stamping protects the
/// post, and a raised age does too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_holds_current_keep_rules() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let db = &env.state.db;
    let author = register(&env.app, "current").await;
    let author_id = account_id(db, "current").await;
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pinned = post(&env, &author, json!({"status": "pinned later"})).await;
    let popular = post(&env, &author, json!({"status": "went viral"})).await;
    let aged = post(&env, &author, json!({"status": "not so old"})).await;
    backdate(db, &[pinned, popular, aged], 10).await;

    run_sweep(&env).await;
    for id in [pinned, popular, aged] {
        assert!(stamp(db, id).await.is_some());
    }

    // Holds added after the stamp — the re-check must keep the posts
    // even though the age setting (1 day, posts 10 days old) would
    // still delete them.
    sqlx::query("INSERT INTO status_pins (account_id, status_id) VALUES ($1, $2)")
        .bind(author_id)
        .bind(pinned)
        .execute(db)
        .await
        .unwrap();
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"auto_delete_min_favourites": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("UPDATE statuses SET favourites_count = 5 WHERE id = $1")
        .bind(popular)
        .execute(db)
        .await
        .unwrap();

    for id in [pinned, popular] {
        run_status_deletion(&env, json!({"status_id": id})).await;
        assert!(!tombstoned(db, id).await, "status {id} must be kept");
        assert!(stamp(db, id).await.is_none(), "status {id} stamp cleared");
    }

    // Raised age: the post is no longer old enough under 30 days.
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&author),
        Some(json!({"scheduled_deletion_days": 30})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    run_status_deletion(&env, json!({"status_id": aged})).await;
    assert!(!tombstoned(db, aged).await, "status {aged} must be kept");
    assert!(
        stamp(db, aged).await.is_none(),
        "status {aged} stamp cleared"
    );
}
