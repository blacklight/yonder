//! Webmention send/receive e2e tests — a mock remote site serves an
//! `h-entry` source page (incoming) and a page advertising a
//! Webmention endpoint that captures deliveries (outgoing). The
//! worker drains the real job handlers end to end.
//!
//! Skipped when no container runtime is reachable (same heuristic as
//! `tests/db.rs`).

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::Form,
    http::{HeaderMap, Request, StatusCode},
    response::Html,
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{Dispatcher, JobContext, JobHandler, Registry},
};

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

/// Wall-clock budget for job-pipeline assertions. The worker drains
/// real queues end to end; on the shared CI host (coverage-
/// instrumented, many tests in parallel) the enqueue→drain→persist
/// chain can lag far past a few seconds, so waits get minutes.
const ASYNC_BUDGET: Duration = Duration::from_secs(120);

struct Env {
    app: Router,
    state: Arc<AppState>,
    registry: Arc<Registry>,
}

async fn test_env() -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let mut config = Config::default();
    // The worker's blocking consumers each hold a pooled Redis
    // connection for the duration of `XREADGROUP BLOCK`; the default
    // pool (10) is smaller than `queues × concurrency`, so enqueues
    // and pub/sub queue behind readers. Size the pool for the extra
    // consumers below.
    config.redis.pool_size = 64;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    for bucket in [
        &mut config.rate_limit.authentication,
        &mut config.rate_limit.account_creation,
        &mut config.rate_limit.status,
        &mut config.rate_limit.webmention,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.jobs.poll_interval_ms = 50;
    // More consumers per queue than the default 4 — these tests run
    // several dependent jobs back to back and every second of drain
    // latency counts against `ASYNC_BUDGET` on a loaded CI host.
    config.jobs.concurrency = 8;
    // A failed delivery retries after `backoff_base ^ attempt`
    // seconds — keep the base tiny so a transient hiccup re-runs the
    // job well inside the assertions' wait windows instead of
    // landing past them.
    config.jobs.backoff_base_seconds = 1;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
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
    let registry = Arc::new(yonder::cli::build_registry(state.ap.as_ref()));
    let state = Arc::new(state);
    Some(Env {
        app: build_router(state.clone()),
        state,
        registry,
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
    content_type: &str,
    body: impl Into<String>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", content_type);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body.into())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

async fn post_status(app: &Router, token: &str, text: &str) -> String {
    let (status, _, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        "application/json",
        json!({"status": text, "visibility": "public"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["id"].as_str().unwrap().to_string()
}

/// Spawn a worker draining all queues; caller cancels via the token.
fn start_worker(
    env: &Env,
) -> (
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<yonder::Result<()>>,
) {
    let job_ctx = JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config(),
        media: env.state.media.clone(),
    };
    let worker = yonder::jobs::worker::Worker::new(
        job_ctx,
        env.registry.clone(),
        Arc::new(env.state.config().jobs.clone()),
        "test-wm",
    );
    let cancel = worker.cancel_token();
    let handle = tokio::spawn(async move { worker.run().await });
    (cancel, handle)
}

/// Poll `check` until it returns true or `timeout` elapses.
async fn wait_for<F, Fut>(timeout: Duration, check: F) -> bool
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn urlenc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// The captured `source`/`target` pairs a mock receiver got.
type Captured = Arc<Mutex<Vec<(String, String)>>>;

/// A mock remote site on an ephemeral loopback port.
///
/// - `GET /article` serves `article(base)` — the `h-entry` source page.
/// - `GET /target` serves a page advertising `<link rel="webmention">`.
/// - `POST /wm` is the Webmention endpoint, capturing deliveries.
///
/// Returns `(base_url, captured)`.
async fn mock_site(article: impl FnOnce(&str) -> String) -> (String, Captured) {
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let wm_url = format!("{base}/wm");
    let target_page = format!(
        "<html><head><link rel=\"webmention\" href=\"{wm_url}\" /></head>\
         <body><p>remote page</p></body></html>"
    );
    let article = article(&base);
    let app = Router::new()
        .route(
            "/article",
            get({
                let article = article.clone();
                move || {
                    let article = article.clone();
                    async move { Html(article) }
                }
            }),
        )
        .route(
            "/target",
            get(move || {
                let target_page = target_page.clone();
                async move { Html(target_page) }
            }),
        )
        .route(
            "/wm",
            post({
                let captured = captured.clone();
                move |Form(form): Form<HashMap<String, String>>| {
                    let captured = captured.clone();
                    async move {
                        captured
                            .lock()
                            .unwrap()
                            .push((form["source"].clone(), form["target"].clone()));
                        StatusCode::OK
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, captured)
}

fn h_entry(article_url: &str, author_url: &str, target_url: &str, wm_url: &str) -> String {
    format!(
        "<html><head><link rel=\"webmention\" href=\"{wm_url}\" /></head>\
         <body><article class=\"h-entry\">\
         <span class=\"p-author h-card\">\
           <a class=\"u-url\" href=\"{author_url}\"><span class=\"p-name\">Site Author</span></a>\
         </span>\
         <div class=\"e-content\"><p>Great post — \
           <a href=\"{target_url}\">read the original</a></p></div>\
         <a class=\"u-url\" href=\"{article_url}\">permalink</a>\
         <a class=\"u-in-reply-to\" href=\"{target_url}\">in reply to</a>\
         </article></body></html>"
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// An incoming Webmention is verified and materializes as a reply by
/// a pseudo-actor; reposts are idempotent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incoming_webmention_materializes_reply() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmrecv", "wmrecv@example.com").await;
    let status_id = post_status(&env.app, &token, "a local post worth mentioning").await;
    let target = format!("{BASE}/@wmrecv/{status_id}");
    let tgt = target.clone();
    let (site, _) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &format!("{base}/author"),
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let source = format!("{site}/article");

    // Receive the mention — the endpoint only queues.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!("source={}&target={}", urlenc(&source), urlenc(&target)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );

    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = source.clone();
    let tgt2 = target.clone();
    let materialized = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        let tgt = tgt2.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions \
                 WHERE source = $1 AND target = $2 AND direction = 'incoming'",
            )
            .bind(&src)
            .bind(&tgt)
            .fetch_optional(&db)
            .await
            .unwrap()
            .flatten()
            .is_some()
        }
    })
    .await;
    if !materialized {
        let rows: Vec<(String, String, String, Option<i64>)> =
            sqlx::query_as("SELECT source, target, status, status_id FROM webmentions")
                .fetch_all(&env.state.db)
                .await
                .unwrap();
        panic!("webmention reply was not materialized; ledger rows: {rows:?}");
    }

    // The `mention` notification goes through the NotificationFanout
    // job — it lands while the worker is still running. Generous
    // window for the shared CI host, where enqueue→drain→insert can
    // lag well past a few seconds under load.
    let db = env.state.db.clone();
    let notified = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM notifications n \
                 JOIN statuses s ON s.id = n.status_id \
                 WHERE n.type = 'mention' AND s.uri LIKE 'urn:yonder:webmention:%')",
            )
            .fetch_one(&db)
            .await
            .unwrap()
        }
    })
    .await;
    if !notified {
        let rows: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT type, status_id FROM notifications ORDER BY id")
                .fetch_all(&env.state.db)
                .await
                .unwrap_or_default();
        panic!("mention notification not emitted; notifications: {rows:?}");
    }
    cancel.cancel();
    worker.await.unwrap().unwrap();

    // The reply row.
    let (local, in_reply_to, uri, url, visibility): (
        bool,
        Option<i64>,
        String,
        Option<String>,
        String,
    ) = sqlx::query_as(
        "SELECT local, in_reply_to_id, uri, url, visibility FROM statuses \
             WHERE uri LIKE 'urn:yonder:webmention:status:%'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!local);
    assert_eq!(in_reply_to, Some(status_id.parse::<i64>().unwrap()));
    assert!(uri.starts_with("urn:yonder:webmention:status:"), "{uri}");
    assert_eq!(url.as_deref(), Some(source.as_str()));
    assert_eq!(visibility, "public");

    // The pseudo-actor.
    let (domain, actor_id, acct_name, discoverable): (String, String, String, bool) =
        sqlx::query_as(
            "SELECT a.domain, a.actor_id, a.username, a.discoverable \
             FROM accounts a JOIN statuses s ON s.account_id = a.id \
             WHERE s.uri = $1",
        )
        .bind(&uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let site_host = site.trim_start_matches("http://");
    assert_eq!(domain, site_host);
    assert!(actor_id.starts_with("urn:yonder:webmention:"), "{actor_id}");
    assert_eq!(acct_name, "author");
    assert!(!discoverable);

    // Parent counter and the reply in the local thread.
    let replies: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(status_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(replies, 1);
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}/context"),
        Some(&token),
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    let descendants = body["descendants"].as_array().unwrap();
    assert_eq!(descendants.len(), 1, "{body}");
    assert!(descendants[0]["account"]["acct"]
        .as_str()
        .unwrap()
        .ends_with(&format!("@{site_host}")));

    // Idempotent: re-sending the same mention updates the ledger row
    // (updated_at advances) but never duplicates the reply.
    let first_updated: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM webmentions WHERE source = $1 AND direction = 'incoming'",
    )
    .bind(&source)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!("source={}&target={}", urlenc(&source), urlenc(&target)),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = source.clone();
    let reprocessed = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        async move {
            sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
                "SELECT updated_at FROM webmentions WHERE source = $1 AND direction = 'incoming'",
            )
            .bind(&src)
            .fetch_one(&db)
            .await
            .map(|ts| ts > first_updated)
            .unwrap_or(false)
        }
    })
    .await;
    cancel.cancel();
    worker.await.unwrap().unwrap();
    assert!(reprocessed, "re-sent webmention was not re-verified");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses WHERE uri LIKE 'urn:yonder:webmention:status:%' \
         AND NOT tombstone",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let replies: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(status_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(replies, 1);
}

/// A local public post's links are delivered to discovered
/// Webmention endpoints.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outgoing_webmention_delivers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmsend", "wmsend@example.com").await;
    sqlx::query("UPDATE accounts SET avatar_path = $1 WHERE username = $2")
        .bind("avatars/wmsend/avatar.png")
        .bind("wmsend")
        .execute(&env.state.db)
        .await
        .unwrap();

    let (site, captured) = mock_site(|_| String::new()).await;
    let target_page = format!("{site}/target");
    let status_id = post_status(&env.app, &token, &format!("check this out {target_page}")).await;

    let (cancel, worker) = start_worker(&env);
    let delivered = wait_for(ASYNC_BUDGET, {
        let captured = captured.clone();
        move || {
            let captured = captured.clone();
            async move { !captured.lock().unwrap().is_empty() }
        }
    })
    .await;
    assert!(delivered, "webmention was not delivered");

    // The mock receiver records the delivery when the POST arrives,
    // but the SDK only writes the `confirmed` ledger row after the
    // response completes — poll it instead of racing the write, and
    // keep the worker alive so a failed store can retry.
    let expected_source = format!("{BASE}/webmentions/source/{status_id}");
    let stored = wait_for(ASYNC_BUDGET, {
        let db = env.state.db.clone();
        let expected_source = expected_source.clone();
        let target_page = target_page.clone();
        move || {
            let db = db.clone();
            let expected_source = expected_source.clone();
            let target_page = target_page.clone();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM webmentions WHERE source = $1 \
                     AND target = $2 AND direction = 'outgoing' AND status = 'confirmed')",
                )
                .bind(&expected_source)
                .bind(&target_page)
                .fetch_one(&db)
                .await
                .unwrap_or(false)
            }
        }
    })
    .await;
    cancel.cancel();
    worker.await.unwrap().unwrap();

    let sent = captured.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1, target_page);
    assert_eq!(sent[0].0, expected_source);
    assert!(stored, "outgoing webmention not recorded as confirmed");

    // The h-entry source page serves the mention markup.
    let (status, headers, body) = request(
        &env.app,
        "GET",
        &format!("/webmentions/source/{status_id}"),
        None,
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("class=\"h-entry\""), "{html}");
    assert!(html.contains(&target_page), "{html}");
    assert!(
        html.contains(
            "img class=\"u-photo\" src=\"http://127.0.0.1:4000/media/avatars/wmsend/avatar.png\""
        ),
        "{html}"
    );
    let status_url = format!("{BASE}/@wmsend/{status_id}");
    assert!(
        html.contains(&format!("window.location.replace(\"{status_url}\")")),
        "{html}"
    );
    let link = headers
        .get(axum::http::header::LINK)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(link.contains("rel=\"webmention\""), "{link}");
}

/// Edge validation on `POST /webmentions` and the endpoint
/// advertisement on HTML responses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webmention_guards() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };

    // Missing fields → 400.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        "source=https://example.com/a",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Foreign target → 400.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        "source=https://example.com/a&target=https://other.example/b",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Suspended source domain → 403.
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('spam.example', 'suspend')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source=https://spam.example/a&target={}/@nobody/1",
            urlenc(BASE)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Allowlist mode is stricter: every non-listed source domain is
    // blocked even without a domain_blocks row.
    sqlx::query("DELETE FROM domain_blocks WHERE domain = 'spam.example'")
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source=https://stranger.example/a&target={}/@nobody/1",
            urlenc(BASE)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Every text/html response advertises the endpoint — how remote
    // senders discover the receiver from our pages.
    let (_, headers, _) = request(&env.app, "GET", "/", None, "text/html", "").await;
    let link = headers
        .get(axum::http::header::LINK)
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    assert!(
        link.contains(&format!("<{BASE}/webmentions>; rel=\"webmention\"")),
        "Link: {link}"
    );
}

/// The worker-side moderation re-check drops queued mentions whose
/// source became non-federated after the edge accepted them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incoming_webmention_worker_drops_non_allowlisted_source() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let job_ctx = JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config(),
        media: env.state.media.clone(),
    };

    yonder::webmentions::incoming::IncomingJob::new(None)
        .run(
            &job_ctx,
            &json!({
                "source": "https://stranger.example/article",
                "target": format!("{BASE}/@nobody/1"),
            }),
        )
        .await
        .unwrap();

    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM webmentions")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

/// Interactions on a webmention-materialized reply backfeed to the
/// source site: a reply delivers `in-reply-to`, a favourite delivers
/// `like-of`, and an unfavourite retracts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interaction_backfeed() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmback", "wmback@example.com").await;
    let (status, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&token),
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let me: Value = serde_json::from_slice(&body).unwrap();
    let my_account_id: i64 = me["id"].as_str().unwrap().parse().unwrap();

    let status_id = post_status(&env.app, &token, "a local post").await;
    let target = format!("{BASE}/@wmback/{status_id}");
    let tgt = target.clone();
    let (site, captured) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &format!("{base}/author"),
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let source = format!("{site}/article");

    // Materialize the incoming mention → the wm-reply exists.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!("source={}&target={}", urlenc(&source), urlenc(&target)),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = source.clone();
    let wm_reply_id = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions WHERE source = $1 AND direction = 'incoming'",
            )
            .bind(&src)
            .fetch_optional(&db)
            .await
            .unwrap()
            .flatten()
            .is_some()
        }
    })
    .await;
    assert!(wm_reply_id);
    let wm_reply_id: i64 = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT status_id FROM webmentions WHERE source = $1 AND direction = 'incoming'",
    )
    .bind(&source)
    .fetch_one(&env.state.db)
    .await
    .unwrap()
    .unwrap();

    // Replying to the wm-reply backfeeds an `in-reply-to` mention to
    // the source post — even with no URL in the reply text.
    let reply_id = post_status_ext(
        &env.app,
        &token,
        &json!({"status": "replying back", "in_reply_to_id": wm_reply_id.to_string()}),
    )
    .await;
    let db = env.state.db.clone();
    let delivered = wait_for(ASYNC_BUDGET, {
        let captured = captured.clone();
        let source = source.clone();
        move || {
            let captured = captured.clone();
            let source = source.clone();
            let _ = &db;
            async move { captured.lock().unwrap().iter().any(|(_, t)| *t == source) }
        }
    })
    .await;
    if !delivered {
        let ledger: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT source, target, status FROM webmentions WHERE direction = 'outgoing'",
        )
        .fetch_all(&env.state.db)
        .await
        .unwrap_or_default();
        panic!(
            "reply webmention not delivered; captured: {:?}; ledger: {ledger:?}",
            captured.lock().unwrap()
        );
    }
    let sent = captured.lock().unwrap().clone();
    let reply_mention = sent
        .iter()
        .find(|(s, t)| s.ends_with(&format!("/{reply_id}")) && *t == source)
        .expect("reply mention missing");
    assert!(reply_mention.0.contains("/webmentions/source/"));

    // The reply's h-entry marks the parent link as u-in-reply-to.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/webmentions/source/{reply_id}"),
        None,
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("u-in-reply-to"), "{html}");

    // Liking the wm-reply backfeeds a `like-of` mention.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{wm_reply_id}/favourite"),
        Some(&token),
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let like_source = format!("{BASE}/webmentions/like/{wm_reply_id}/{my_account_id}");
    let delivered = wait_for(ASYNC_BUDGET, {
        let captured = captured.clone();
        let like_source = like_source.clone();
        move || {
            let captured = captured.clone();
            let like_source = like_source.clone();
            async move {
                captured
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(s, _)| *s == like_source)
            }
        }
    })
    .await;
    assert!(delivered, "like webmention not delivered");
    let sent = captured.lock().unwrap().clone();
    let like_mention = sent
        .iter()
        .find(|(s, t)| *s == like_source && *t == source)
        .expect("like mention missing");
    assert_eq!(like_mention.1, source);

    // The like source page renders the u-like-of link.
    let (status, _, body) = request(
        &env.app,
        "GET",
        &format!("/webmentions/like/{wm_reply_id}/{my_account_id}"),
        None,
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("u-like-of"), "{html}");
    assert!(html.contains(&source), "{html}");

    // The capture fires mid-delivery — the SDK writes the `confirmed`
    // ledger row (`mark_sent`) only after the POST completes.
    // Unfavouriting before that write races the retraction job against
    // it: the retraction diffs the empty document against a ledger
    // that has no row yet, retracts nothing, and no later job ever
    // runs for this source — the retraction is lost permanently.
    // Wait for the delivery job's final write so the retraction is
    // enqueued strictly after the row exists.
    let db = env.state.db.clone();
    let like_source0 = like_source.clone();
    let ledger_confirmed = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let like_source = like_source0.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM webmentions WHERE source = $1 \
                 AND direction = 'outgoing' AND status = 'confirmed')",
            )
            .bind(&like_source)
            .fetch_one(&db)
            .await
            .unwrap_or(false)
        }
    })
    .await;
    assert!(
        ledger_confirmed,
        "like webmention not recorded as confirmed"
    );

    // Unfavouriting retracts — the receiver is re-notified and the
    // ledger row is marked deleted.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{wm_reply_id}/unfavourite"),
        Some(&token),
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let db = env.state.db.clone();
    let like_source2 = like_source.clone();
    let retracted = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let like_source = like_source2.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM webmentions WHERE source = $1 \
                 AND direction = 'outgoing' AND status = 'deleted')",
            )
            .bind(&like_source)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    })
    .await;
    if !retracted {
        let rows: Vec<(String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "SELECT source, target, status, updated_at FROM webmentions ORDER BY id",
        )
        .fetch_all(&env.state.db)
        .await
        .unwrap_or_default();
        let fav: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM favourites WHERE account_id = $1 AND status_id = $2)",
        )
        .bind(my_account_id)
        .bind(wm_reply_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap_or(true);
        panic!(
            "like webmention not retracted; ledger: {rows:?}; favourite still present: {fav}; captured: {:?}",
            captured.lock().unwrap()
        );
    }
    cancel.cancel();
    worker.await.unwrap().unwrap();
}

/// `POST /api/v1/statuses` with a full payload.
async fn post_status_ext(app: &Router, token: &str, payload: &Value) -> String {
    let (status, _, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        "application/json",
        payload.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["id"].as_str().unwrap().to_string()
}

/// A mention whose target is the standalone embed page resolves to the
/// same status — the embed URL form (`/statuses/{id}/embed`, the
/// `<iframe>`/`<script>` target) folds under the post it renders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incoming_webmention_to_embed_url_materializes_reply() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmembed", "wmembed@example.com").await;
    let status_id = post_status(&env.app, &token, "an embedded post").await;
    let target = format!("{BASE}/statuses/{status_id}/embed");
    let tgt = target.clone();
    let (site, _) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &format!("{base}/author"),
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let source = format!("{site}/article");

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!("source={}&target={}", urlenc(&source), urlenc(&target)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );

    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = source.clone();
    let tgt2 = target.clone();
    let materialized = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        let tgt = tgt2.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions \
                 WHERE source = $1 AND target = $2 AND direction = 'incoming'",
            )
            .bind(&src)
            .bind(&tgt)
            .fetch_optional(&db)
            .await
            .unwrap()
            .flatten()
            .is_some()
        }
    })
    .await;
    if !materialized {
        let rows: Vec<(String, String, String, Option<i64>)> =
            sqlx::query_as("SELECT source, target, status, status_id FROM webmentions")
                .fetch_all(&env.state.db)
                .await
                .unwrap();
        panic!("embed-target webmention not materialized; ledger: {rows:?}");
    }

    // The reply hangs off the same status as a permalink-target mention.
    let reply_parent: i64 = sqlx::query_scalar(
        "SELECT in_reply_to_id FROM statuses WHERE uri LIKE 'urn:yonder:webmention:%'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(reply_parent.to_string(), status_id);

    cancel.cancel();
    worker.await.unwrap().unwrap();
}

/// A new webmention reply goes through the same reply gate as the
/// federation path: a `nobody` target drops it (the ledger entry
/// stays, no reply status, no pseudo-actor), an `anyone` target
/// materializes it, and an already-accepted reply keeps updating after
/// the policy tightens — policies are never retroactive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webmention_reply_respects_the_target_policy() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmpolicy", "wmpolicy@example.com").await;

    // nobody — the mention is verified and recorded, but nothing is
    // materialized.
    let gated_id = post_status_ext(
        &env.app,
        &token,
        &json!({"status": "a gated post", "visibility": "public", "reply_policy": "nobody"}),
    )
    .await;
    let gated_target = format!("{BASE}/@wmpolicy/{gated_id}");
    let tgt = gated_target.clone();
    let (gated_site, _) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &format!("{base}/author"),
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let gated_source = format!("{gated_site}/article");
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source={}&target={}",
            urlenc(&gated_source),
            urlenc(&gated_target)
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = gated_source.clone();
    let tgt2 = gated_target.clone();
    let recorded = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        let tgt = tgt2.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions \
                 WHERE source = $1 AND target = $2 AND direction = 'incoming'",
            )
            .bind(&src)
            .bind(&tgt)
            .fetch_optional(&db)
            .await
            .unwrap()
            .is_some()
        }
    })
    .await;
    assert!(recorded, "the denied mention must still reach the ledger");
    // The gate runs synchronously right after verification — a short
    // window suffices to observe that no reply ever materializes.
    let materialized = wait_for(Duration::from_secs(5), || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM statuses \
             WHERE in_reply_to_id = $1 AND uri LIKE 'urn:yonder:webmention:status:%'",
        )
        .bind(gated_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap()
            > 0
    })
    .await;
    assert!(!materialized, "a `nobody` target must drop the reply");
    let replies: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(gated_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(replies, 0);
    // No pseudo-actor is created for a denied sender — the gate runs
    // before `ensure_webmention_actor`.
    let gated_host = gated_site.trim_start_matches("http://");
    let actor: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE domain = $1)")
        .bind(gated_host)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(!actor, "a denied sender must leave no pseudo-actor behind");

    // anyone — the same flow materializes the reply.
    let open_id = post_status_ext(
        &env.app,
        &token,
        &json!({"status": "an open post", "visibility": "public", "reply_policy": "anyone"}),
    )
    .await;
    let open_target = format!("{BASE}/@wmpolicy/{open_id}");
    let tgt = open_target.clone();
    let (open_site, _) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &format!("{base}/author"),
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let open_source = format!("{open_site}/article");
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source={}&target={}",
            urlenc(&open_source),
            urlenc(&open_target)
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let db = env.state.db.clone();
    let src = open_source.clone();
    let tgt2 = open_target.clone();
    let materialized = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        let tgt = tgt2.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions \
                 WHERE source = $1 AND target = $2 AND direction = 'incoming'",
            )
            .bind(&src)
            .bind(&tgt)
            .fetch_optional(&db)
            .await
            .unwrap()
            .flatten()
            .is_some()
        }
    })
    .await;
    assert!(
        materialized,
        "an `anyone` target must materialize the reply"
    );
    let replies: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(open_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(replies, 1);

    // Non-retroactive: tighten the open post and re-send the mention —
    // the accepted reply keeps updating.
    let (status, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{open_id}"),
        Some(&token),
        "application/json",
        json!({"reply_policy": "nobody"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (ledger_updated_before, status_updated_before): (
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    ) = sqlx::query_as(
        "SELECT w.updated_at, s.updated_at FROM webmentions w \
         JOIN statuses s ON s.id = w.status_id \
         WHERE w.source = $1 AND w.direction = 'incoming'",
    )
    .bind(&open_source)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source={}&target={}",
            urlenc(&open_source),
            urlenc(&open_target)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let db = env.state.db.clone();
    let src = open_source.clone();
    let refreshed = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        async move {
            sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
                "SELECT updated_at FROM webmentions WHERE source = $1 AND direction = 'incoming'",
            )
            .bind(&src)
            .fetch_one(&db)
            .await
            .map(|ts| ts > ledger_updated_before)
            .unwrap_or(false)
        }
    })
    .await;
    assert!(refreshed, "the re-sent mention was not re-verified");
    let (count, status_updated_after): (i64, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT count(*), max(s.updated_at) FROM statuses s \
         JOIN webmentions w ON w.status_id = s.id \
         WHERE w.source = $1 AND w.direction = 'incoming' AND NOT s.tombstone",
    )
    .bind(&open_source)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(count, 1, "the accepted reply must survive the tightening");
    assert!(
        status_updated_after > status_updated_before,
        "the accepted reply must keep updating"
    );

    cancel.cancel();
    worker.await.unwrap().unwrap();
}

/// The reply gate evaluates the deterministic pseudo-actor, never the
/// account a claimed `author_url` happens to match: that URL is
/// sender-supplied and unverified. A `followers` target therefore
/// drops the mention even when the sender claims the profile URL of an
/// account that follows the author.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn webmention_reply_cannot_borrow_a_local_identity() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env().await else {
        return;
    };
    let token = register(&env.app, "wmborrow", "wmborrow@example.com").await;
    let follower_token = register(&env.app, "wmborrower", "wmborrower@example.com").await;

    // The claimed identity follows the author.
    let author_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'wmborrow'")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{author_id}/follow"),
        Some(&follower_token),
        "application/json",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let follower_url: String =
        sqlx::query_scalar("SELECT url FROM accounts WHERE username = 'wmborrower'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();

    let gated_id = post_status_ext(
        &env.app,
        &token,
        &json!({"status": "followers-only replies", "visibility": "public", "reply_policy": "followers"}),
    )
    .await;
    let gated_target = format!("{BASE}/@wmborrow/{gated_id}");
    let tgt = gated_target.clone();
    let claimed = follower_url.clone();
    let (site, _) = mock_site(move |base| {
        h_entry(
            &format!("{base}/article"),
            &claimed,
            &tgt,
            &format!("{base}/wm"),
        )
    })
    .await;
    let source = format!("{site}/article");
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/webmentions",
        None,
        "application/x-www-form-urlencoded",
        format!(
            "source={}&target={}",
            urlenc(&source),
            urlenc(&gated_target)
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (cancel, worker) = start_worker(&env);
    let db = env.state.db.clone();
    let src = source.clone();
    let tgt2 = gated_target.clone();
    let recorded = wait_for(ASYNC_BUDGET, move || {
        let db = db.clone();
        let src = src.clone();
        let tgt = tgt2.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT status_id FROM webmentions \
                 WHERE source = $1 AND target = $2 AND direction = 'incoming'",
            )
            .bind(&src)
            .bind(&tgt)
            .fetch_optional(&db)
            .await
            .unwrap()
            .is_some()
        }
    })
    .await;
    assert!(recorded, "the denied mention must still reach the ledger");
    let materialized = wait_for(Duration::from_secs(5), || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM statuses \
             WHERE in_reply_to_id = $1 AND uri LIKE 'urn:yonder:webmention:status:%'",
        )
        .bind(gated_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap()
            > 0
    })
    .await;
    assert!(
        !materialized,
        "a claimed follower identity must not pass the gate"
    );
    let replies: i32 = sqlx::query_scalar("SELECT replies_count FROM statuses WHERE id = $1")
        .bind(gated_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(replies, 0);
    // No pseudo-actor for the sender's site either.
    let site_host = site.trim_start_matches("http://");
    let actor: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE domain = $1)")
        .bind(site_host)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(!actor, "a denied sender must leave no pseudo-actor behind");

    cancel.cancel();
    worker.await.unwrap().unwrap();
}
