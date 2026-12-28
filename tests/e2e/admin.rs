//! Epic-22 admin-panel integration tests — config overlays (describe,
//! set, reset, live reload, secret redaction, read-only sections),
//! the audit-log reader, relays, admin user actions, the real
//! `EmailSend` handler against a recording transport, and VAPID key
//! generation — against testcontainers Postgres+Redis.
//!
//! Skipped when no container runtime is reachable (same heuristic as
//! `tests/db.rs`).

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tower::ServiceExt;
use yonder::{
    activitypub,
    admin::email::{EmailSendJob, EmailTransport},
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobHandler, JobKind},
    moderation::audit,
};

use crate::harness;

use pubby_sdk::ActivityPubStorage;
use redis::AsyncCommands;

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
    for bucket in [
        &mut config.rate_limit.authentication,
        &mut config.rate_limit.account_creation,
        &mut config.rate_limit.relation,
        &mut config.rate_limit.status,
        &mut config.rate_limit.media,
        &mut config.rate_limit.timeline,
        &mut config.rate_limit.search,
        &mut config.rate_limit.feed,
        &mut config.rate_limit.federation_inbox,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.federation.base_url = Some(BASE.to_string());
    config.auth.require_email_verification = false;
    // Pretend mail is configured so the job doesn't early-skip — the
    // recording transport stands in for SMTP.
    config.email.smtp_host = Some("smtp.test".into());

    let mut state = AppState::new(config, pool, redis_handle);
    // The relay handshake (FEP-ae0c) needs the federation context —
    // the instance actor signs the Follow and receives the relay's
    // Accept on the shared inbox.
    let ap = activitypub::build(
        state.config().as_ref(),
        &state.db,
        &state.redis,
        &state.dispatcher,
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

/// Promote `username` to a role and grant the token the `admin` scope.
async fn make_role(env: &Env, username: &str, role: &str) {
    sqlx::query("UPDATE accounts SET role = $2 WHERE username = $1")
        .bind(username)
        .bind(role)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE oauth_access_tokens SET scopes = scopes || ' admin' \
         WHERE user_id = (SELECT u.id FROM users u \
                          JOIN accounts a ON a.id = u.account_id \
                          WHERE a.username = $1)",
    )
    .bind(username)
    .execute(&env.state.db)
    .await
    .unwrap();
}

async fn account_id(env: &Env, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1")
        .bind(username)
        .fetch_one(&env.state.db)
        .await
        .unwrap()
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
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!(null));
    (status, headers, body)
}

fn job_ctx(env: &Env) -> JobContext {
    JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    }
}

/// One captured message: `(from, to, subject, text, html)`.
type SentMail = (String, String, String, String, Option<String>);

/// Recording transport — captures every `send`.
struct RecordingTransport {
    sent: Mutex<Vec<SentMail>>,
}

impl RecordingTransport {
    async fn sent(&self) -> Vec<SentMail> {
        self.sent.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl EmailTransport for RecordingTransport {
    async fn send(
        &self,
        from: &str,
        to: &str,
        subject: &str,
        text: &str,
        html: Option<&str>,
    ) -> yonder::Result<()> {
        self.sent.lock().await.push((
            from.to_string(),
            to.to_string(),
            subject.to_string(),
            text.to_string(),
            html.map(|h| h.to_string()),
        ));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Overlay settings
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_describe_set_reset() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;

    // Every registry key is described with introspection metadata.
    let (status, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body.as_array().unwrap();
    assert!(entries.len() > 50);
    let name = entries
        .iter()
        .find(|e| e["toml_path"] == "instance.name")
        .unwrap();
    assert_eq!(name["env"], "YONDER_INSTANCE__NAME");
    assert_eq!(name["source"], "default");
    assert_eq!(name["writable"], true);
    assert_eq!(name["requires_restart"], false);

    // Section filter.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings?section=rate_limit",
        Some(&admin),
        None,
    )
    .await;
    assert!(body
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["toml_path"].as_str().unwrap().starts_with("rate_limit.")));

    // Set an overlay → effective value + source change live.
    let (status, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/instance.name",
        Some(&admin),
        Some(json!({"value": "Testville"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], "Testville");
    assert_eq!(body["source"], "overlay");
    // Live reload: a handler read sees the new value immediately.
    assert_eq!(env.state.config().instance.name, "Testville");

    // Reset → falls back to the default.
    let (status, _, body) = request(
        &env.app,
        "DELETE",
        "/api/v1/yonder/admin/settings/instance.name",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "default");
    assert_eq!(
        env.state.config().instance.name,
        Config::default().instance.name
    );
    // Reset is idempotent.
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        "/api/v1/yonder/admin/settings/instance.name",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Read-only section → 403; unknown key → 404; bad type → 422.
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/database.url",
        Some(&admin),
        Some(json!({"value": "postgres://x"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/instance.nope",
        Some(&admin),
        Some(json!({"value": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/server.port",
        Some(&admin),
        Some(json!({"value": "not-a-port"})),
    )
    .await;
    // Read-only wins over type validation.
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/polls.max_options",
        Some(&admin),
        Some(json!({"value": "not-a-number"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Every infrastructure section rejects writes.
    for key in [
        "server.port",
        "database.max_connections",
        "redis.pool_size",
        "jobs.concurrency",
    ] {
        let (status, _, body) = request(
            &env.app,
            "PUT",
            &format!("/api/v1/yonder/admin/settings/{key}"),
            Some(&admin),
            Some(json!({"value": 1})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{key}: {body}");
    }

    // `requires_restart` marks startup-derived keys: infra sections,
    // rate-limit buckets, media backend, cron schedules.
    for (key, expected) in [
        ("database.max_connections", true),
        ("rate_limit.search.limit", true),
        ("media.backend", true),
        ("media.orphan_cleanup_schedule", true),
        ("instance.name", false),
    ] {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/yonder/admin/settings/{key}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{key}: {body}");
        assert_eq!(body["requires_restart"], expected, "{key}: {body}");
    }

    // Two overlay writes → two audit rows.
    let overlay_audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'config.%'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(overlay_audits, 3, "set + reset + reset again");

    // `email.smtp_tls` is a string enum — overlays select the mode and
    // unknown modes are rejected.
    let (status, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/email.smtp_tls",
        Some(&admin),
        Some(json!({"value": "implicit"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], "implicit");
    let (status, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/email.smtp_tls",
        Some(&admin),
        Some(json!({"value": "bogus"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Moderators can't touch the settings surface.
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings",
        Some(&mod_),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_redact_secrets() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;

    let (status, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/settings/email.smtp_password",
        Some(&admin),
        Some(json!({"value": "s3cret"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], Value::Null);
    assert_eq!(body["set"], true);
    assert_eq!(body["sensitive"], true);

    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings/email.smtp_password",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["value"], Value::Null);
    assert_eq!(body["set"], true);

    // Connection strings carry passwords: neither the live value nor the
    // default leaks, even though the sections are read-only.
    for key in ["database.url", "redis.url"] {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/yonder/admin/settings/{key}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sensitive"], true);
        assert_eq!(body["value"], Value::Null);
        assert_eq!(body["default"], Value::Null);
        assert!(!body.to_string().contains("postgres://"), "{body}");
        assert!(!body.to_string().contains("redis://"), "{body}");
    }
    let (_, _, all) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings?section=database",
        Some(&admin),
        None,
    )
    .await;
    assert!(!all.to_string().contains("yonder:yonder"), "{all}");

    // The audit row redacts the secret value.
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM audit_log WHERE action = 'config.set' AND details->>'key' = 'email.smtp_password'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(details["value"], "<redacted>");
}

// ---------------------------------------------------------------------------
// Audit log reader
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_log_filters_and_pagination() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let admin_id = account_id(&env, "admin").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;

    for i in 0..5 {
        audit::record(
            &env.state.db,
            Some(admin_id),
            "report.resolve",
            "report",
            Some(i),
            json!({"i": i}),
        )
        .await
        .unwrap();
    }
    audit::record(
        &env.state.db,
        Some(admin_id),
        "config.set",
        "config",
        None,
        json!({}),
    )
    .await
    .unwrap();

    // All entries, newest first.
    let (status, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 6);
    assert_eq!(body[0]["action"], "config.set");
    assert_eq!(body[0]["actor_account"]["username"], "admin");

    // Prefix filter.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?action=report.",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 5);

    // Target filter.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?target_type=config",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 1);

    // Keyset pagination: take the first page of two, then follow
    // max_id.
    let (_, headers, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?limit=2",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 2);
    assert!(headers.contains_key("link"));
    let max_id = body[1]["id"].as_str().unwrap();
    let (_, _, page2) = request(
        &env.app,
        "GET",
        &format!("/api/v1/admin/audit_log?limit=2&max_id={max_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page2.as_array().unwrap().len(), 2);
    assert_ne!(page2[0]["id"], body[0]["id"]);

    // Admin-only — a moderator is denied.
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log",
        Some(&mod_),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_log_rejects_bad_filters_and_escapes_prefix() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let admin_id = account_id(&env, "admin").await;
    audit::record(
        &env.state.db,
        Some(admin_id),
        "report.resolve",
        "report",
        Some(1),
        json!({}),
    )
    .await
    .unwrap();

    // Malformed ids are 422, not silently dropped (which would widen the set).
    for query in ["actor_account_id=abc", "target_id=x1", "since=yesterday"] {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/admin/audit_log?{query}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {body}");
    }

    // LIKE metacharacters match literally: `_` is not a wildcard.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?action=_",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 0, "{body}");
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?action=report_",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 0, "{body}");
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/audit_log?action=report.",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
}

// ---------------------------------------------------------------------------
// Relays
// ---------------------------------------------------------------------------

/// A seeded remote actor with an RSA key in `actor_cache`, so its
/// signed inbound activities verify at the inbox edge.
struct RelaySigner {
    actor_id: String,
    key_id: String,
    private_key: rsa::RsaPrivateKey,
}

async fn seed_relay_actor(db: &sqlx::PgPool) -> RelaySigner {
    seed_signed_actor(db, "https://relay.example/actor").await
}

async fn seed_signed_actor(db: &sqlx::PgPool, actor_id: &str) -> RelaySigner {
    let key_id = format!("{actor_id}#main-key");
    let (private_key, public_key) = pubby_sdk::crypto::generate_rsa_keypair(2048).unwrap();
    let pem = pubby_sdk::crypto::export_public_key_pem(&public_key).unwrap();
    let inbox = format!("{}/inbox", actor_id.trim_end_matches("/actor"));
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) VALUES ($1, $2, now()) \
         ON CONFLICT (actor_id) DO UPDATE SET actor_data = EXCLUDED.actor_data, \
         fetched_at = EXCLUDED.fetched_at",
    )
    .bind(actor_id)
    .bind(json!({
        "id": actor_id,
        "type": "Application",
        "preferredUsername": "relay",
        "inbox": inbox,
        "publicKey": {"id": key_id, "owner": actor_id, "publicKeyPem": pem},
    }))
    .execute(db)
    .await
    .unwrap();
    RelaySigner {
        actor_id: actor_id.to_string(),
        key_id,
        private_key,
    }
}

/// POST `body` to the AP router signed like a real relay delivery.
async fn post_signed_ap(
    app: &Router,
    signer: &RelaySigner,
    path: &str,
    body: Vec<u8>,
) -> axum::response::Response {
    let headers = pubby_sdk::crypto::sign_request(
        &signer.private_key,
        &signer.key_id,
        "POST",
        &format!("{BASE}{path}"),
        Some(&body),
        &pubby_sdk::crypto::signatures::SignOptions {
            headers: std::collections::HashMap::new(),
            signed_headers: None,
        },
    )
    .unwrap();
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/activity+json");
    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    app.clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

/// Drain the `federation` queue and run every `FederationIncoming` job
/// inline — the worker isn't started in tests. With
/// `include_deliveries`, `FederationDelivery` jobs run too — only for
/// inboxes that actually resolve (a loopback capture server); the
/// default relay host in these tests is intentionally non-existent.
async fn run_pending_federation_jobs(env: &Env, include_deliveries: bool) {
    let key = env.state.redis.key("queue:federation");
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    for entry in reply.ids {
        if let Some(v) = entry.map.get("job") {
            let body: String = redis::from_redis_value(v).unwrap();
            let envelope = queue::decode(&body).unwrap();
            if envelope.kind == JobKind::FederationIncoming {
                activitypub::incoming::FederationIncomingJob::new(env.state.ap.clone().unwrap())
                    .run(&job_ctx(env), &envelope.payload)
                    .await
                    .unwrap();
            } else if include_deliveries && envelope.kind == JobKind::FederationDelivery {
                activitypub::delivery::FederationDeliveryJob::new(env.state.ap.clone().unwrap())
                    .run(&job_ctx(env), &envelope.payload)
                    .await
                    .unwrap();
            }
        }
        let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_lifecycle() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/relays",
        Some(&admin),
        Some(json!({"inbox_url": "https://relay.example/inbox"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "pending");
    assert_eq!(
        body["follow_delivery"],
        Value::Null,
        "a fresh relay has no Follow in flight"
    );
    let relay_id = body["id"].as_str().unwrap().to_string();

    // Duplicate → 409.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/relays",
        Some(&admin),
        Some(json!({"inbox_url": "https://relay.example/inbox"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Bad URL → 422.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/relays",
        Some(&admin),
        Some(json!({"inbox_url": "not-a-url"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Authorize sends the FEP-ae0c Follow handshake → requested.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "requested");
    // The response carries the just-enqueued transport status, so the
    // admin UI can show it immediately (the delivery job has not run
    // in this env — the Follow is still queued).
    assert_eq!(body["follow_delivery"]["state"], "pending");
    assert_eq!(body["follow_delivery"]["attempts"], 0);
    let (follow_uri,): (String,) =
        sqlx::query_as("SELECT follow_activity_id FROM relays WHERE id = $1")
            .bind(relay_id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();

    // Re-authorize re-sends the handshake with a fresh Follow URI —
    // the relay may have missed the first one.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "requested");
    let (retried_uri,): (String,) =
        sqlx::query_as("SELECT follow_activity_id FROM relays WHERE id = $1")
            .bind(relay_id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_ne!(retried_uri, follow_uri, "each attempt gets a fresh URI");

    // The list surfaces the Follow's transport status, orthogonal to
    // the protocol state: queued (the delivery job has not run in this
    // env), no attempts yet.
    let (_, _, list) = request(&env.app, "GET", "/api/v1/admin/relays", Some(&admin), None).await;
    assert_eq!(list[0]["state"], "requested");
    assert_eq!(list[0]["follow_delivery"]["state"], "pending");
    assert_eq!(list[0]["follow_delivery"]["attempts"], 0);
    assert_eq!(list[0]["follow_delivery"]["last_error"], Value::Null);

    // The handshake stored the Follow and queued its delivery to the
    // relay inbox.
    let follow: Value = sqlx::query_scalar("SELECT object FROM activities WHERE activity_id = $1")
        .bind(&retried_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let follow_uri = retried_uri;
    assert_eq!(follow["type"], "Follow");
    assert_eq!(
        follow["object"],
        "https://www.w3.org/ns/activitystreams#Public"
    );
    let follow_actor = follow["actor"].as_str().unwrap().to_string();
    // Both handshake attempts queued their delivery to the relay
    // inbox; the retried Follow is queued exactly once.
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE d.inbox_url = 'https://relay.example/inbox' AND a.activity_id = $1",
    )
    .bind(&follow_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(queued, 1);

    // The relay's Accept (by Follow URI, signed by the relay actor)
    // settles the subscription → accepted.
    let relay = seed_relay_actor(&env.state.db).await;
    let accept = json!({
        "type": "Accept",
        "id": "https://relay.example/activities/accept-1",
        "actor": relay.actor_id,
        "object": follow_uri,
        "to": [follow_actor],
    });
    let resp = post_signed_ap(
        &env.app,
        &relay,
        "/ap/inbox",
        serde_json::to_vec(&accept).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    // The inbox enqueues the processing job — run it inline.
    run_pending_federation_jobs(&env, false).await;
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "accepted");

    // List shows the relay.
    let (_, _, body) = request(&env.app, "GET", "/api/v1/admin/relays", Some(&admin), None).await;
    assert_eq!(body.as_array().unwrap().len(), 1);

    // Moderators can't manage relays.
    let (status, _, _) = request(&env.app, "GET", "/api/v1/admin/relays", Some(&mod_), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Delete — an Undo(Follow) is enqueued best-effort for the
    // accepted subscription.
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/relays/{relay_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM relays")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    let undo: Option<Value> = sqlx::query_scalar(
        "SELECT a.object FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE d.inbox_url = 'https://relay.example/inbox' AND a.type = 'Undo'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let undo = undo.expect("Undo(Follow) enqueued");
    assert_eq!(undo["type"], "Undo");
    assert_eq!(undo["object"]["id"], follow_uri);

    // Lifecycle wrote four audit rows: create + two authorize attempts
    // + remove.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'relay.%'")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(n, 4);
}

/// The relay's Accept must also settle when delivered to the instance
/// actor's *personal* inbox (`/ap/actor/inbox` — what the actor
/// document advertises). yukimochi Activity-Relay auto-accepts there,
/// and before the dedicated route existed the POST 405'd, leaving the
/// relay subscribed and forwarding while our side stayed `requested`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_accept_on_instance_actor_inbox() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/relays",
        Some(&admin),
        Some(json!({"inbox_url": "https://relay.example/inbox"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let relay_id = body["id"].as_str().unwrap().to_string();
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (follow_uri, follow): (String, Value) = sqlx::query_as(
        "SELECT follow_activity_id, object FROM relays r \
         JOIN activities a ON a.activity_id = r.follow_activity_id WHERE r.id = $1",
    )
    .bind(relay_id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let follow_actor = follow["actor"].as_str().unwrap().to_string();

    let relay = seed_relay_actor(&env.state.db).await;
    let accept = json!({
        "type": "Accept",
        "id": "https://relay.example/activities/accept-inbox-1",
        "actor": relay.actor_id,
        "object": follow_uri,
        "to": [follow_actor],
    });
    let resp = post_signed_ap(
        &env.app,
        &relay,
        "/ap/actor/inbox",
        serde_json::to_vec(&accept).unwrap(),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "the instance actor's personal inbox must accept POSTs"
    );
    run_pending_federation_jobs(&env, false).await;
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "accepted");
}

/// A signed `Reject` from the relay settles the subscription to
/// `rejected`; an `Accept`/`Reject` from a different authority is
/// ignored; a rejected relay can be re-authorized (fresh Follow URI)
/// and removed without an Undo.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_reject_and_forged_response() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/relays",
        Some(&admin),
        Some(json!({"inbox_url": "https://relay.example/inbox"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let relay_id = body["id"].as_str().unwrap().to_string();
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (follow_uri,): (String,) =
        sqlx::query_as("SELECT follow_activity_id FROM relays WHERE id = $1")
            .bind(relay_id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();

    let relay = seed_relay_actor(&env.state.db).await;
    // A different host answers the Follow by URI: the HTTP signature
    // verifies, but the responder does not share the relay inbox's
    // authority — the settlement must be ignored.
    let forger = seed_signed_actor(&env.state.db, "https://forger.example/actor").await;
    let forged = json!({
        "type": "Accept",
        "id": "https://forger.example/activities/accept-1",
        "actor": forger.actor_id,
        "object": follow_uri,
    });
    let resp = post_signed_ap(
        &env.app,
        &forger,
        "/ap/inbox",
        serde_json::to_vec(&forged).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    run_pending_federation_jobs(&env, false).await;
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "requested", "a forged Accept must not settle");

    // The real relay's Reject settles → rejected.
    let reject = json!({
        "type": "Reject",
        "id": "https://relay.example/activities/reject-1",
        "actor": relay.actor_id,
        "object": follow_uri,
    });
    let resp = post_signed_ap(
        &env.app,
        &relay,
        "/ap/inbox",
        serde_json::to_vec(&reject).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    run_pending_federation_jobs(&env, false).await;
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "rejected");

    // Re-authorize from `rejected` retries the handshake with a fresh
    // Follow URI.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (retried_uri,): (String,) =
        sqlx::query_as("SELECT follow_activity_id FROM relays WHERE id = $1")
            .bind(relay_id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_ne!(retried_uri, follow_uri);
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "requested");

    // Removing a re-authorized (requested) relay sends the Undo for
    // the Follow now in flight — the retried one, not the refused one.
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/relays/{relay_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let undo: Option<Value> = sqlx::query_scalar(
        "SELECT a.object FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE d.inbox_url = 'https://relay.example/inbox' AND a.type = 'Undo'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let undo = undo.expect("Undo(Follow) enqueued for the re-authorized relay");
    assert_eq!(undo["object"]["id"], retried_uri);

    // create + authorize + authorize + remove.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'relay.%'")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(n, 4);
}

/// A loopback inbox that records every POSTed (path, activity document)
/// — stands in for the relay, so delivery jobs can run inline.
async fn serve_relay_inbox() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let store = captured.clone();
    let app = Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let store = store.clone();
        async move {
            if let Ok(doc) = serde_json::from_slice::<Value>(&body) {
                store.lock().await.push((uri.path().to_string(), doc));
            }
            StatusCode::ACCEPTED
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, captured)
}

/// The full delivery path against a real (loopback) relay inbox: the
/// Follow POST is unsigned (not a relayable type, relay not accepted
/// yet), a relayed public `Create` carries a verifying LD-Signature,
/// an `Announce` stays unsigned, and a forwarded remote activity is
/// not signed with the local key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_ld_signature_delivery() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    // The loopback relay inbox is a private target.
    config.federation.allow_private_targets = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;

    let (relay_base, captured) = serve_relay_inbox().await;
    let inbox_url = format!("{relay_base}/inbox");
    let relay_id: i64 =
        sqlx::query_scalar("INSERT INTO relays (inbox_url) VALUES ($1) RETURNING id")
            .bind(&inbox_url)
            .fetch_one(&env.state.db)
            .await
            .unwrap();

    // Authorize sends the Follow; its delivery POSTs unsigned — the
    // relay is not `accepted` yet, and `Follow` is not relayable.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/relays/{relay_id}/authorize"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (follow_uri,): (String,) =
        sqlx::query_as("SELECT follow_activity_id FROM relays WHERE id = $1")
            .bind(relay_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    run_pending_federation_jobs(&env, true).await;
    let follow_post = captured
        .lock()
        .await
        .iter()
        .find(|(path, d)| path == "/inbox" && d["type"] == "Follow")
        .map(|(_, d)| d.clone());
    let follow_post = follow_post.expect("Follow delivered to the relay inbox");
    assert_eq!(follow_post["id"], follow_uri);
    assert!(
        follow_post.get("signature").is_none(),
        "the handshake Follow is not LD-signed: {follow_post}"
    );
    // The list now reports the delivered Follow: transport state
    // `sent`, one attempt, no error.
    let (_, _, list) = request(&env.app, "GET", "/api/v1/admin/relays", Some(&admin), None).await;
    let entry = list
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"].as_str() == Some(relay_id.to_string().as_str()))
        .expect("relay in list");
    assert_eq!(entry["state"], "requested");
    assert_eq!(entry["follow_delivery"]["state"], "sent");
    assert_eq!(entry["follow_delivery"]["attempts"], 1);
    assert_eq!(entry["follow_delivery"]["last_error"], Value::Null);

    // The relay's Accept settles → accepted. The relay actor lives on
    // the inbox's own (loopback) origin — the authority check requires
    // the responder to share the relay inbox's host.
    let relay = seed_signed_actor(&env.state.db, &format!("{relay_base}/actor")).await;
    let accept = json!({
        "type": "Accept",
        "id": format!("{relay_base}/activities/accept-1"),
        "actor": relay.actor_id,
        "object": follow_uri,
    });
    let resp = post_signed_ap(
        &env.app,
        &relay,
        "/ap/inbox",
        serde_json::to_vec(&accept).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    run_pending_federation_jobs(&env, false).await;
    let state: String = sqlx::query_scalar("SELECT state FROM relays WHERE id = $1")
        .bind(relay_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(state, "accepted");

    // A public post fans out to the relay with an LD-Signature by the
    // instance actor, verifiable against its advertised key. Relay
    // fan-out rides the first per-inbox delivery call, so alice needs
    // a remote follower behind the same capture server.
    let follower_actor = format!("{relay_base}/users/follower");
    env.state
        .ap
        .as_ref()
        .unwrap()
        .core
        .storage
        .cache_remote_actor(
            &follower_actor,
            &json!({
                "id": follower_actor,
                "type": "Person",
                "preferredUsername": "follower",
                "inbox": format!("{relay_base}/follower-inbox"),
            }),
            None,
        )
        .unwrap();
    let (follower_id, alice_id): (i64, i64) = sqlx::query_as(
        "SELECT \
             (SELECT id FROM accounts WHERE actor_id = $1), \
             (SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL)",
    )
    .bind(&follower_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, inbox, actor_data) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(follower_id)
    .bind(alice_id)
    .bind(format!("{relay_base}/follower-inbox"))
    .bind(json!({
        "id": follower_actor,
        "inbox": format!("{relay_base}/follower-inbox"),
    }))
    .execute(&env.state.db)
    .await
    .unwrap();
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&alice),
        Some(json!({"status": "hello relay", "visibility": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    run_pending_federation_jobs(&env, true).await;
    // The relayed Create is signed by its author (the delivering local
    // actor), so the relay can attribute the content — the instance
    // actor only signs its own handshake activities.
    let alice_actor_id: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE username = 'alice' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let alice_key_id = format!("{alice_actor_id}#main-key");
    let create = captured
        .lock()
        .await
        .iter()
        .find(|(path, d)| path == "/inbox" && d["type"] == "Create")
        .map(|(_, d)| d.clone())
        .expect("relayed Create delivered");
    assert_eq!(create["signature"]["type"], "RsaSignature2017");
    assert_eq!(create["signature"]["creator"], alice_key_id);
    let pem: String = sqlx::query_scalar(
        "SELECT public_key FROM accounts WHERE username = 'alice' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let alice_doc = json!({
        "id": alice_actor_id,
        "publicKey": {
            "id": alice_key_id,
            "owner": alice_actor_id,
            "publicKeyPem": pem,
        },
    });
    let loader = pubby_sdk::jsonld::ContextLoader::new(pubby_sdk::http::HttpClient::new(
        std::time::Duration::from_secs(15),
    ));
    pubby_sdk::crypto::proofs::verify_ld_signature(
        &create,
        &alice_actor_id,
        &|_| Some(alice_doc.clone()),
        &loader,
    )
    .unwrap_or_else(|e| panic!("relayed Create LD-Signature does not verify: {e}"));

    // A boost fans out an `Announce` — not a relayable type, so it
    // stays unsigned even though the relay is accepted.
    let status_id = body["id"].as_str().unwrap().to_string();
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/reblog"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    run_pending_federation_jobs(&env, true).await;
    let announce = captured
        .lock()
        .await
        .iter()
        .find(|(path, d)| path == "/inbox" && d["type"] == "Announce")
        .map(|(_, d)| d.clone())
        .expect("relayed Announce delivered");
    assert!(
        announce.get("signature").is_none(),
        "non-relayable types are not LD-signed: {announce}"
    );

    // A forwarded remote activity (ledger signer ≠ payload author)
    // must not carry the local forwarder's LD-Signature: the relay
    // would reject it for a creator/author mismatch.
    let remote_create = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": "https://remote.example/activities/create-1",
        "type": "Create",
        "actor": "https://remote.example/actor",
        "object": {
            "id": "https://remote.example/objects/1",
            "type": "Note",
            "attributedTo": "https://remote.example/actor",
            "content": "remote note",
        },
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
    });
    let remote_activity_id: i64 = sqlx::query_scalar(
        "INSERT INTO activities (activity_id, actor_id, local, object, type) \
         VALUES ($1, $2, FALSE, $3, 'Create') RETURNING id",
    )
    .bind("https://remote.example/activities/create-1")
    .bind("https://remote.example/actor")
    .bind(&remote_create)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let alice_actor_id: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE username = 'alice' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // A direct SQL insert bypasses the enqueue — queue the delivery job
    // the way `enqueue_one` does, so the inline drain picks it up.
    let (delivery_id,): (i64,) = sqlx::query_as(
        "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at, signer_actor_id) \
         VALUES ($1, $2, now(), $3) RETURNING id",
    )
    .bind(remote_activity_id)
    .bind(&inbox_url)
    .bind(&alice_actor_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    env.state
        .ap
        .as_ref()
        .unwrap()
        .core
        .dispatcher
        .enqueue(
            yonder::jobs::JobKind::FederationDelivery,
            json!({
                "delivery_id": delivery_id,
                "activity_id": "https://remote.example/activities/create-1",
                "inbox_url": inbox_url,
            }),
        )
        .await
        .unwrap();
    let before = captured.lock().await.len();
    run_pending_federation_jobs(&env, true).await;
    let forwarded = captured
        .lock()
        .await
        .iter()
        .find(|(path, d)| {
            path == "/inbox" && d["id"] == "https://remote.example/activities/create-1"
        })
        .map(|(_, d)| d.clone())
        .expect("forwarded Create delivered");
    assert_eq!(captured.lock().await.len(), before + 1);
    assert!(
        forwarded.get("signature").is_none(),
        "forwarded remote activities are not LD-signed by the local key: {forwarded}"
    );
}

// ---------------------------------------------------------------------------
// Admin user actions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_hygiene_actions() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let user_token = register(&env.app, "user", "user@x.test").await;
    let user_id = account_id(&env, "user").await;

    for (ty, check) in [
        (
            "verify_email",
            "SELECT email_verified_at IS NOT NULL FROM users WHERE account_id = $1",
        ),
        (
            "require_password_reset",
            "SELECT require_password_reset FROM users WHERE account_id = $1",
        ),
    ] {
        let (status, _, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/admin/accounts/{user_id}/action"),
            Some(&admin),
            Some(json!({"type": ty})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ty}: {body}");
        let flag: bool = sqlx::query_scalar(check)
            .bind(user_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert!(flag, "{ty} did not take effect");
    }

    // disable_2fa on an account without 2FA is a no-op but succeeds.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{user_id}/action"),
        Some(&admin),
        Some(json!({"type": "disable_2fa"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Each action wrote one moderation_actions + audit row.
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM moderation_actions WHERE account_id = $1")
            .bind(user_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(n, 3);

    // reset_password returns the link.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{user_id}/reset_password"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let url = body["reset_url"].as_str().unwrap();
    assert!(url.starts_with(&format!("{BASE}/auth/password-reset/")));
    let token = url.rsplit('/').next().unwrap();

    // A too-short password is rejected before the one-time token is consumed.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/accounts/password_reset",
        None,
        Some(json!({"token": token, "new_password": "short"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Redeeming the link rotates the password, clears the enforcement flag,
    // and revokes every pre-existing session/token.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/accounts/password_reset",
        None,
        Some(json!({"token": token, "new_password": "correct horse battery staple"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reset"], true);

    let (hash, required): (Option<String>, bool) = sqlx::query_as(
        "SELECT password_hash, require_password_reset FROM users WHERE account_id = $1",
    )
    .bind(user_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!required);
    assert!(yonder::auth::password::verify_password(
        "correct horse battery staple",
        &hash.unwrap()
    ));
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&user_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The token is single-use.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/accounts/password_reset",
        None,
        Some(json!({"token": token, "new_password": "another good password"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // email_reset confirms the send.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{user_id}/email_reset"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sent"], true);

    // Self-action rejected.
    let admin_id = account_id(&env, "admin").await;
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{admin_id}/reset_password"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_links_respect_staff_guard() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let admin_id = account_id(&env, "admin").await;
    let moderator = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;
    let _other_mod = register(&env.app, "mod2", "mod2@x.test").await;
    make_role(&env, "mod2", "moderator").await;
    let mod2_id = account_id(&env, "mod2").await;
    let _user = register(&env.app, "user", "user@x.test").await;
    let user_id = account_id(&env, "user").await;

    // A moderator cannot mint reset links for staff.
    for verb in ["reset_password", "email_reset"] {
        for staff in [admin_id, mod2_id] {
            let (status, _, body) = request(
                &env.app,
                "POST",
                &format!("/api/v1/admin/accounts/{staff}/{verb}"),
                Some(&moderator),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{verb} on {staff}: {body}");
        }
        let (status, _, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/admin/accounts/{user_id}/{verb}"),
            Some(&moderator),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{verb} on user: {body}");
    }

    // An admin may target staff.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{mod2_id}/reset_password"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Suspended accounts are rejected.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{user_id}/action"),
        Some(&admin),
        Some(json!({"type": "suspend"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{user_id}/reset_password"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_accounts_index_filters_and_paginates() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let _mod = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;
    let plain = register(&env.app, "alice", "alice@x.test").await;
    let _ = register(&env.app, "bob", "bob@x.test").await;
    let alice_id = account_id(&env, "alice").await;

    // The index returns local users, newest first, with the
    // users-joined fields populated.
    let (status, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?origin=local",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 4, "{body}");
    let usernames: Vec<&str> = rows
        .iter()
        .map(|r| r["username"].as_str().unwrap())
        .collect();
    assert_eq!(usernames, ["bob", "alice", "mod", "admin"], "{usernames:?}");
    let alice = &rows[1];
    assert_eq!(alice["email"], "alice@x.test");
    assert_eq!(alice["role"], "user");
    assert_eq!(alice["email_verified"], true);
    assert_eq!(alice["approved"], true);
    assert_eq!(alice["suspended"], false);

    // Substring filters: `search` ORs username/display_name/email;
    // `username` matches only the handle.
    for q in ["search=lice@x", "username=alic", "email=lice@x"] {
        let (_, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/admin/accounts?{q}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(body.as_array().unwrap().len(), 1, "{q}: {body}");
        assert_eq!(body[0]["username"], "alice");
    }
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?email=bob@x",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");

    // `staff` / `role` filters.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?staff=true",
        Some(&admin),
        None,
    )
    .await;
    let staff: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["username"].as_str().unwrap())
        .collect();
    assert_eq!(staff, ["mod", "admin"], "{staff:?}");
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?role=admin",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body[0]["username"], "admin");

    // The instance actor is a local account without a `users` row —
    // it's excluded from the index and rejected as a target. (With the
    // federation context attached, `activitypub::build` already
    // provisioned it; the insert is a no-op then.)
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id) \
         VALUES (NULL, 'yonder.instance', 'http://127.0.0.1:4000/ap/users/yonder.instance') \
         ON CONFLICT (actor_id) DO NOTHING",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?origin=local",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 4, "{body}");
    let (status, _, body) = request(
        &env.app,
        "DELETE",
        &format!(
            "/api/v1/admin/accounts/{}",
            account_id(&env, "yonder.instance").await
        ),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Plain users can't read the index. (Done before the suspend
    // below — suspension revokes alice's tokens.)
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts",
        Some(&plain),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // `status=suspended` surfaces only suspended accounts.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/action"),
        Some(&admin),
        Some(json!({"type": "suspend"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?status=suspended",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body[0]["username"], "alice");
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?status=active",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 3, "{body}");

    // LIKE metacharacters match literally — `_` is not a wildcard.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?username=_",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 0, "{body}");

    // Keyset pagination carries the filters in `Link`.
    let (_, headers, body) = request(
        &env.app,
        "GET",
        "/api/v1/admin/accounts?origin=local&limit=2",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body.as_array().unwrap().len(), 2);
    let link = headers["link"].to_str().unwrap();
    assert!(link.contains("rel=\"next\""), "{link}");
    assert!(link.contains("origin=local"), "{link}");
    let max_id = body[1]["id"].as_str().unwrap();
    let (_, _, page2) = request(
        &env.app,
        "GET",
        &format!("/api/v1/admin/accounts?origin=local&limit=2&max_id={max_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(page2.as_array().unwrap().len(), 2, "{page2}");
    assert_ne!(page2[0]["id"], body[0]["id"]);

    // Unknown filter values are 422, not silently dropped.
    for q in ["origin=elsewhere", "status=weird", "role=owner"] {
        let (status, _, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/admin/accounts?{q}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{q}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_accounts_create_and_delete() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;
    let admin_id = account_id(&env, "admin").await;

    // Create a regular user — approved, verified (the test env does
    // not require email verification), no OAuth tokens.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/accounts",
        Some(&admin),
        Some(json!({
            "username": "newbie",
            "email": "newbie@x.test",
            "password": "hunter2-password",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["username"], "newbie");
    assert_eq!(body["role"], "user");
    assert_eq!(body["email"], "newbie@x.test");
    assert_eq!(body["email_verified"], true);
    assert_eq!(body["approved"], true);
    let newbie_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    // The account can authenticate.
    let password_ok: bool =
        sqlx::query_scalar("SELECT password_hash IS NOT NULL FROM users WHERE account_id = $1")
            .bind(newbie_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(password_ok);

    // Create with a role + explicit skip flag.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/accounts",
        Some(&admin),
        Some(json!({
            "username": "helper",
            "email": "helper@x.test",
            "password": "hunter2-password",
            "role": "moderator",
            "skip_verification": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "moderator");

    // Validation: duplicate username, bad email, short password,
    // unknown role — all 422.
    for body in [
        json!({"username": "newbie", "email": "other@x.test", "password": "hunter2-password"}),
        json!({"username": "ok1", "email": "not-an-email", "password": "hunter2-password"}),
        json!({"username": "ok2", "email": "ok2@x.test", "password": "short"}),
        json!({"username": "ok3", "email": "ok3@x.test", "password": "hunter2-password", "role": "owner"}),
    ] {
        let (status, _, resp) = request(
            &env.app,
            "POST",
            "/api/v1/admin/accounts",
            Some(&admin),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {resp}");
    }

    // Moderators can't create or delete accounts.
    for (method, path) in [
        ("POST", "/api/v1/admin/accounts".to_string()),
        ("DELETE", format!("/api/v1/admin/accounts/{newbie_id}")),
    ] {
        let (status, _, body) = request(
            &env.app,
            method,
            &path,
            Some(&mod_),
            Some(json!({"username": "x", "email": "x@x.test", "password": "hunter2-password"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
    }

    // Self-delete rejected.
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/accounts/{admin_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // DELETE suspends + schedules the purge, and audits it.
    let (status, _, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/accounts/{newbie_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    let (suspended, scheduled): (bool, bool) = sqlx::query_as(
        "SELECT a.suspended_at IS NOT NULL, \
                EXISTS(SELECT 1 FROM account_deletions WHERE account_id = $1) \
         FROM accounts a WHERE a.id = $1",
    )
    .bind(newbie_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(suspended);
    assert!(scheduled);
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'account.delete' AND target_id = $1",
    )
    .bind(newbie_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // Nonexistent id → 404.
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        "/api/v1/admin/accounts/99999999",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Email templates + transport
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn email_templates_and_send() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let transport = Arc::new(RecordingTransport {
        sent: Mutex::new(Vec::new()),
    });
    yonder::admin::email::set_test_transport(transport.clone());

    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let _user = register(&env.app, "user", "user@x.test").await;
    let user_id = account_id(&env, "user").await;

    // Seeded defaults exist and are readable.
    let (status, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/email_templates/welcome",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["subject"]
        .as_str()
        .unwrap()
        .contains("{{instance_name}}"));

    // Unknown kind → 404.
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/email_templates/nope",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Edit the welcome template.
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/email_templates/welcome",
        Some(&admin),
        Some(json!({
            "subject": "Hi {{user_display_name}} at {{instance_name}}",
            "text_body": "Welcome aboard, {{user_display_name}} ({{user_handle}})!",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // `user_display_name` resolves to the display name when set…
    sqlx::query("UPDATE accounts SET display_name = 'Regular User' WHERE id = $1")
        .bind(user_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Template-shaped payload renders + sends through the transport.
    let ctx = job_ctx(&env);
    EmailSendJob
        .run(&ctx, &json!({"kind": "welcome", "account_id": user_id}))
        .await
        .unwrap();
    let sent = transport.sent().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, "user@x.test");
    assert_eq!(sent[0].2, "Hi Regular User at Yonder");
    assert_eq!(sent[0].3, "Welcome aboard, Regular User (user)!");

    // Pre-rendered payloads go through as-is (never templated).
    EmailSendJob
        .run(
            &ctx,
            &json!({
                "kind": "verify_email",
                "to": "user@x.test",
                "subject": "Verify",
                "text_body": "token: abc",
            }),
        )
        .await
        .unwrap();
    let sent = transport.sent().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].3, "token: abc");

    // Missing template → skipped, no error.
    EmailSendJob
        .run(&ctx, &json!({"kind": "mention", "account_id": user_id}))
        .await
        .unwrap();
    assert_eq!(transport.sent().await.len(), 2);

    // Skip paths ack silently: missing recipient key, unknown account,
    // class flag off, no smtp_host configured.
    EmailSendJob
        .run(&ctx, &json!({"kind": "welcome"}))
        .await
        .unwrap();
    EmailSendJob
        .run(&ctx, &json!({"kind": "welcome", "account_id": 999_999}))
        .await
        .unwrap();
    let mut off = job_ctx(&env);
    Arc::make_mut(&mut off.config).email.send_welcome = false;
    EmailSendJob
        .run(&off, &json!({"kind": "welcome", "account_id": user_id}))
        .await
        .unwrap();
    let mut no_smtp = job_ctx(&env);
    Arc::make_mut(&mut no_smtp.config).email.smtp_host = None;
    EmailSendJob
        .run(&no_smtp, &json!({"kind": "welcome", "account_id": user_id}))
        .await
        .unwrap();
    assert_eq!(transport.sent().await.len(), 2);

    // `force` overrides a disabled class flag.
    EmailSendJob
        .run(
            &off,
            &json!({"kind": "welcome", "account_id": user_id, "force": true}),
        )
        .await
        .unwrap();
    assert_eq!(transport.sent().await.len(), 3);

    // HTML bodies escape substituted values; text subjects don't.
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/email_templates/welcome",
        Some(&admin),
        Some(json!({
            "subject": "Hi {{user_handle}}",
            "text_body": "Welcome, {{user_display_name}}!",
            "html_body": "<p>{{note}}</p>",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    EmailSendJob
        .run(
            &ctx,
            &json!({
                "kind": "welcome",
                "account_id": user_id,
                "note": "<i>&\"x\"</i>",
            }),
        )
        .await
        .unwrap();
    let sent = transport.sent().await;
    assert_eq!(sent.len(), 4);
    assert_eq!(
        sent[3].4.as_deref(),
        Some("<p>&lt;i&gt;&amp;&quot;x&quot;&lt;/i&gt;</p>")
    );

    // Test-send endpoint hits the same transport and addresses the
    // caller by their real account name (username fallback — the admin
    // has no display name).
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/admin/email/test",
        Some(&admin),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sent"], true);
    let sent = transport.sent().await;
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[4].2, "Hi admin");
    assert_eq!(sent[4].3, "Welcome, admin!");
}

// ---------------------------------------------------------------------------
// VAPID keys
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webpush_generate_keys() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/admin/webpush/generate_keys",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let public = body["public_key"].as_str().unwrap();
    // Uncompressed P-256 point: 65 bytes, base64url-unpadded.
    let raw = URL_SAFE_NO_PAD.decode(public).unwrap();
    assert_eq!(raw.len(), 65);
    assert_eq!(raw[0], 0x04);
    // Never the private key.
    assert!(body.get("private_key").is_none());

    // Stored as overlays; settings API reports set-but-redacted.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/settings/http.vapid_private_key",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["set"], true);
    assert_eq!(body["value"], Value::Null);
    assert_eq!(
        env.state.config().http.vapid_public_key.as_deref(),
        Some(public)
    );

    // Audited with a redacted private key.
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'webpush.generate_keys'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(n, 1);

    // Moderator → 403.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/admin/webpush/generate_keys",
        Some(&mod_),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------
// Frontend selection
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontend_selection() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;

    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/admin/frontend",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(body["value"], "yonder");

    // Epic 23: the value must name an installed frontend — the
    // builtin always resolves, arbitrary names are 422.
    let (status, _, body) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/frontend",
        Some(&admin),
        Some(json!({"value": "yonder"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(env.state.config().admin.default_frontend, "yonder");

    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/frontend",
        Some(&admin),
        Some(json!({"value": "not-installed"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Empty → 422.
    let (status, _, _) = request(
        &env.app,
        "PUT",
        "/api/v1/yonder/admin/frontend",
        Some(&admin),
        Some(json!({"value": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---------------------------------------------------------------------------
// Role on CredentialAccount + status-level admin actions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_credentials_exposes_role() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    for role in ["user", "moderator", "admin"] {
        let username = format!("role_{role}");
        let token = register(&env.app, &username, &format!("{username}@x.test")).await;
        if role != "user" {
            make_role(&env, &username, role).await;
        }
        let (status, _, body) = request(
            &env.app,
            "GET",
            "/api/v1/accounts/verify_credentials",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["yonder"]["role"], role, "{role}: yonder.role");
        assert_eq!(body["role"]["name"], role, "{role}: role.name");
        assert_eq!(body["role"]["id"], role, "{role}: role.id");
        // Mastodon serializes the permissions bitmask as a decimal string.
        assert_eq!(body["role"]["permissions"], "0", "{role}: role.permissions");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_status_actions_mark_sensitive_and_delete() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "author", "author@x.test").await;
    let mod_token = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "mod", "moderator").await;
    let plain = register(&env.app, "plain", "plain@x.test").await;

    let (status, _, posted) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&author),
        Some(json!({"status": "moderate me"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    let status_id = posted["id"].as_str().unwrap().to_string();
    let action_path = format!("/api/v1/admin/statuses/{status_id}/action");

    // A plain user cannot act.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &action_path,
        Some(&plain),
        Some(json!({"type": "sensitive"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Unknown action types are 422.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &action_path,
        Some(&mod_token),
        Some(json!({"type": "explode"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Missing status → 404.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/statuses/999999999/action",
        Some(&mod_token),
        Some(json!({"type": "sensitive"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // `sensitive` flags the row.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &action_path,
        Some(&mod_token),
        Some(json!({"type": "sensitive"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["applied"], true);
    let (status, _, shown) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&author),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["sensitive"], true);

    // `delete` tombstones; reads 404.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &action_path,
        Some(&mod_token),
        Some(json!({"type": "delete"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&author),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Both actions audited.
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log \
         WHERE target_type = 'status' AND target_id = $1 \
           AND action IN ('status.mark_sensitive', 'status.delete')",
    )
    .bind(status_id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(audits, 2);
}
