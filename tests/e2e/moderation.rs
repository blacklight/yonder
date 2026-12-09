//! Epic-21 moderation integration tests — report filing + the admin
//! queue, user actions, domain blocks and the audit log — against
//! testcontainers Postgres+Redis.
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
use pubby_sdk::Activity;
use redis::AsyncCommands;
use serde_json::{json, Value};
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobEnvelope, JobHandler, JobKind},
    moderation::audit::AuditLogCleanupJob,
    notifications::fanout::NotificationFanoutJob,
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
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-mod-{}", uuid::Uuid::new_v4()))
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

/// Promote `username` to a role and grant the token the `admin` scope
/// so coverage checks pass.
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

/// Minimal multipart body: a `file` part plus optional text fields.
fn multipart(file_name: &str, file: &[u8], fields: &[(&str, &str)]) -> (String, Vec<u8>) {
    let boundary = "yondertestboundary";
    let mut out = Vec::new();
    for (name, value) in fields {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"{file_name}\"\r\nContent-Type: text/csv\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(file);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

/// Raw response variant of [`request`] for multipart uploads and CSV downloads.
async fn raw_request(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

fn job_ctx(env: &Env) -> JobContext {
    JobContext {
        db: env.state.db.clone(),
        redis: env.state.redis.clone(),
        config: env.state.config().clone(),
        media: env.state.media.clone(),
    }
}

/// Drain one job stream (the test stands in for the worker).
async fn drain_queue(env: &Env, name: &str) -> Vec<JobEnvelope> {
    let key = env.state.redis.key(&format!("queue:{name}"));
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    let mut out = Vec::new();
    for entry in reply.ids {
        if let Some(v) = entry.map.get("job") {
            let body: String = redis::from_redis_value(v).unwrap();
            out.push(queue::decode(&body).unwrap());
        }
        let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
    }
    out
}

/// Drain the `default` and `notifications` job streams.
async fn drain_default_queue(env: &Env) -> Vec<JobEnvelope> {
    let mut out = drain_queue(env, "default").await;
    out.extend(drain_queue(env, "notifications").await);
    out
}

/// Run every pending `NotificationFanout` job so `admin.report`
/// notifications materialize.
async fn run_pending_fanouts(env: &Env) {
    for envelope in drain_default_queue(env).await {
        if envelope.kind == JobKind::NotificationFanout {
            NotificationFanoutJob
                .run(&job_ctx(env), &envelope.payload)
                .await
                .unwrap();
        }
    }
    let _ = drain_default_queue(env).await;
}

async fn audit_count(env: &Env, action: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = $1")
        .bind(action)
        .fetch_one(&env.state.db)
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_filing_notifies_and_lists() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _admin = register(&env.app, "admin", "admin@x.test").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "admin", "admin").await;
    make_role(&env, "mod", "moderator").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;
    let _bob = register(&env.app, "bob", "bob@x.test").await;
    let bob_id = account_id(&env, "bob").await;

    // File a report.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&alice),
        Some(json!({
            "account_id": bob_id,
            "comment": "spammy behaviour",
            "category": "spam",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["category"], "spam");
    assert_eq!(body["action_taken"], false);
    run_pending_fanouts(&env).await;

    // The admin sees it open; the report notification went to admins
    // *and* the moderator but not the reporter.
    let (status, _, list) =
        request(&env.app, "GET", "/api/v1/admin/reports", Some(&mod_), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);

    let (status, _, notifs) =
        request(&env.app, "GET", "/api/v1/notifications", Some(&mod_), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(notifs
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["type"] == "admin.report"));

    // String ids are accepted — entity ids serialize as strings and
    // JS clients can't widen snowflakes to `Number` safely.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&alice),
        Some(json!({
            "account_id": bob_id.to_string(),
            "comment": "string id filing",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["target_account"]["id"], bob_id.to_string());

    // Comment-length rejection against the config cap (2000).
    let too_long = "x".repeat(2100);
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&alice),
        Some(json!({ "account_id": bob_id, "comment": too_long })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Plain users can't touch the admin surface.
    let (status, _, _) =
        request(&env.app, "GET", "/api/v1/admin/reports", Some(&alice), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_resolve_reopen_assign_and_audit() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _admin = register(&env.app, "admin", "admin@x.test").await;
    make_role(&env, "admin", "admin").await;
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;
    let _ = register(&env.app, "bob", "bob@x.test").await;
    let bob_id = account_id(&env, "bob").await;

    let (_, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&alice),
        Some(json!({ "account_id": bob_id, "comment": "bad" })),
    )
    .await;
    let report_id = body["id"].as_str().unwrap().to_string();

    // assign_to_self then resolve.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/reports/{report_id}/assign_to_self"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/reports/{report_id}/resolve"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["action_taken"], true);

    // Double resolve conflicts.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/reports/{report_id}/resolve"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Resolved reports leave the open queue, reopen puts them back.
    let (_, _, list) = request(&env.app, "GET", "/api/v1/admin/reports", Some(&admin), None).await;
    assert!(list.as_array().unwrap().is_empty());
    let (_, _, list) = request(
        &env.app,
        "GET",
        "/api/v1/admin/reports?resolved=true",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/reports/{report_id}/reopen"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Audit: assign + resolve + reopen = one row each.
    assert_eq!(audit_count(&env, "report.resolve").await, 1);
    assert_eq!(audit_count(&env, "report.reopen").await, 1);
    assert_eq!(audit_count(&env, "report.assign_to_self").await, 1);
}

// ---------------------------------------------------------------------------
// User actions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_and_suspend_effects() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;
    let _alice = register(&env.app, "alice", "alice@x.test").await;
    let alice_id = account_id(&env, "alice").await;

    // Silence.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/action"),
        Some(&admin),
        Some(json!({ "type": "silence", "text": "borderline" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["limited"], true);
    assert_eq!(body["suspended"], false);

    // Suspend — the token dies with the suspension.
    let carol_token = register(&env.app, "carol", "carol@x.test").await;
    let carol_id = account_id(&env, "carol").await;
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{carol_id}/action"),
        Some(&admin),
        Some(json!({ "type": "suspend" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["suspended"], true);
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&carol_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Actions + audit rows were written.
    let actions: i64 = sqlx::query_scalar("SELECT count(*) FROM moderation_actions")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(actions, 2);
    assert_eq!(audit_count(&env, "account.silence").await, 1);
    assert_eq!(audit_count(&env, "account.suspend").await, 1);

    // Unsuspend reverses the flag (access is not restored).
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{carol_id}/unsuspend"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["suspended"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_is_admin_only_and_role_guard() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    make_role(&env, "root", "admin").await;
    make_role(&env, "mod", "moderator").await;
    let _alice = register(&env.app, "alice", "alice@x.test").await;
    let alice_id = account_id(&env, "alice").await;

    // Moderators can't delete.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/action"),
        Some(&mod_),
        Some(json!({ "type": "delete" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Moderators can't change roles either (admin scope).
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/role"),
        Some(&mod_),
        Some(json!({ "role": "moderator" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin promotes alice, then last-admin demotion is refused.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/role"),
        Some(&admin),
        Some(json!({ "role": "moderator" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let root_id = account_id(&env, "root").await;
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{root_id}/role"),
        Some(&admin),
        Some(json!({ "role": "user" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(audit_count(&env, "account.role_change").await, 1);
}

// ---------------------------------------------------------------------------
// Domain blocks
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_block_crud_and_public_listing() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;

    // Normalization: URL-form domains collapse to the host.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({
            "domain": "https://Spam.example:443/",
            "severity": "suspend",
            "private_comment": "spam farm",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["domain"], "spam.example");
    assert_eq!(body["severity"], "suspend");

    // Upsert on the same normalized domain updates, not duplicates.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({
            "domain": "spam.example",
            "severity": "silence",
            "reject_media": true,
            "public_comment": "spammy",
            "obfuscate": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["severity"], "silence");
    assert_eq!(body["reject_media"], true);

    let (_, _, list) = request(
        &env.app,
        "GET",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    // Public listing: obfuscated domain + public comment.
    let (status, _, public) = request(
        &env.app,
        "GET",
        "/api/v1/instance/domain_blocks",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{public}");
    let b = &public.as_array().unwrap()[0];
    assert!(b["domain"].as_str().unwrap().contains('*'));
    assert_eq!(b["comment"], "spammy");

    // Non-admin writes are refused.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&alice),
        Some(json!({ "domain": "x.test" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // IDN input stores the punycode form — the same serialization
    // `accounts.domain` holds for remote actors.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({ "domain": "βόλοσ.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["domain"], "xn--nxasmq6b.example");

    // Blocking your own instance is refused (instance.domain defaults
    // to "localhost" in this env).
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({ "domain": "https://Localhost:4000/x" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Delete lifts the block.
    let id = list[0]["id"].as_str().unwrap().to_string();
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/domain_blocks/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(audit_count(&env, "domain_block.create").await, 2);
    assert_eq!(audit_count(&env, "domain_block.delete").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_block_csv_import_export() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;

    // An existing row is skipped by default, exactly like Mastodon's importer.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({
            "domain": "existing.example",
            "severity": "silence",
            "public_comment": "original",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let csv = "#domain,#severity,#reject_media,#reject_reports,#public_comment,#obfuscate\n\
               new.example,suspend,true,false,\"spam, farm\",true\n\
               existing.example,suspend,true,true,updated,true\n\
               broken.example,wat,false,false,,false\n\
               localhost,suspend,false,false,,false\n";
    let (ct, upload) = multipart("blocks.csv", csv.as_bytes(), &[]);
    let (status, _, body) = raw_request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks/import",
        Some(&admin),
        Some(&ct),
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["created"], 1);
    assert_eq!(result["updated"], 0);
    assert_eq!(result["skipped_existing"], 1);
    // One unknown severity plus the attempt to block the instance itself.
    assert_eq!(result["skipped_invalid"], 2);
    assert_eq!(result["total_rows"], 4);
    assert_eq!(result["errors"].as_array().unwrap().len(), 2);

    let (_, _, blocks) = request(
        &env.app,
        "GET",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        None,
    )
    .await;
    let rows = blocks.as_array().unwrap();
    let existing = rows
        .iter()
        .find(|row| row["domain"] == "existing.example")
        .unwrap();
    assert_eq!(existing["severity"], "silence");
    assert_eq!(existing["public_comment"], "original");
    let imported = rows
        .iter()
        .find(|row| row["domain"] == "new.example")
        .unwrap();
    assert_eq!(imported["severity"], "suspend");
    assert_eq!(imported["reject_media"], true);
    assert_eq!(imported["public_comment"], "spam, farm");
    assert_eq!(imported["obfuscate"], true);
    assert!(!rows.iter().any(|row| row["domain"] == "localhost"));

    // `overwrite=true` opts into upserting existing rows.
    let overwrite_csv = "#domain,#severity,#public_comment\nexisting.example,suspend,updated\n";
    let (ct, upload) = multipart(
        "blocks.csv",
        overwrite_csv.as_bytes(),
        &[("overwrite", "true")],
    );
    let (status, _, body) = raw_request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks/import",
        Some(&admin),
        Some(&ct),
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["updated"], 1);

    // Pleroma/Akkoma-style headerless domain lists default to suspend.
    let (ct, upload) = multipart(
        "list.txt",
        b"plain.example\nhttps://Url.example/some/path\n",
        &[],
    );
    let (status, _, body) = raw_request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks/import",
        Some(&admin),
        Some(&ct),
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["created"], 2);
    for domain in ["plain.example", "url.example"] {
        let row: Option<Value> =
            sqlx::query_scalar("SELECT severity FROM domain_blocks WHERE domain = $1")
                .bind(domain)
                .fetch_optional(&env.state.db)
                .await
                .unwrap()
                .map(|severity: String| json!(severity));
        assert_eq!(row, Some(json!("suspend")));
    }

    let (status, headers, body) = raw_request(
        &env.app,
        "GET",
        "/api/v1/admin/domain_blocks/export",
        Some(&admin),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers.get("content-disposition").unwrap(),
        "attachment; filename=\"domain_blocks.csv\""
    );
    let exported = String::from_utf8(body).unwrap();
    assert!(exported.starts_with(
        "#domain,#severity,#reject_media,#reject_reports,#public_comment,#obfuscate\n"
    ));
    assert!(exported.contains("existing.example,suspend,false,false,updated,false"));
    assert!(exported.contains("new.example,suspend,true,false,\"spam, farm\",true"));
    assert!(exported.contains("plain.example,suspend,false,false,,false"));
    assert!(!exported.contains("broken.example"));
    assert!(!exported.contains("localhost"));

    assert_eq!(audit_count(&env, "domain_block.import").await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_listing_gated_by_config() {
    let mut config = Config::default();
    config.instance.expose_moderated_instances = false;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(config).await else {
        return;
    };
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/instance/domain_blocks",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// `GET /api/v1/instance/peers` — the sorted union of remote account
/// domains, delivery-target hosts and relay hosts, minus
/// silence/suspend-blocked domains (Mastodon's `Instance.searchable`
/// semantics). The local domain never appears.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_lists_known_domains_minus_blocked() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // A local account exercises the `domain IS NULL` exclusion.
    register(&env.app, "root", "root@x.test").await;

    sqlx::query(
        "INSERT INTO accounts (username, domain, actor_id, url) VALUES \
         ('ra', 'zeta.example', 'https://zeta.example/users/ra', 'https://zeta.example/@ra'), \
         ('rb', 'beta.example', 'https://beta.example/users/rb', 'https://beta.example/@rb'), \
         ('rc', 'blocked.example', 'https://blocked.example/users/rc', 'https://blocked.example/@rc'), \
         ('rd', 'quiet.example', 'https://quiet.example/users/rd', 'https://quiet.example/@rd')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    // A delivery inbox host not covered by any known account domain.
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id) \
         VALUES ('https://zeta.example/activities/1', 'Create', \
                 'https://zeta.example/users/ra')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deliveries (activity_id, inbox_url) \
         SELECT id, 'https://delivered.example/inbox' FROM activities \
         WHERE activity_id = 'https://zeta.example/activities/1'",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    // Relay hosts join too; case/port normalize to the bare host.
    sqlx::query("INSERT INTO relays (inbox_url) VALUES ('https://Relay.Example:8443/inbox')")
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO domain_blocks (domain, severity) VALUES \
         ('blocked.example', 'suspend'), ('quiet.example', 'silence')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    let (status, _, peers) = request(&env.app, "GET", "/api/v1/instance/peers", None, None).await;
    assert_eq!(status, StatusCode::OK, "{peers}");
    let list: Vec<String> = peers
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect();
    for expected in [
        "zeta.example",
        "beta.example",
        "delivered.example",
        "relay.example",
    ] {
        assert!(
            list.contains(&expected.to_string()),
            "{expected} in {list:?}"
        );
    }
    for hidden in ["blocked.example", "quiet.example", "localhost"] {
        assert!(!list.contains(&hidden.to_string()), "{hidden} in {list:?}");
    }
    let mut sorted = list.clone();
    sorted.sort();
    assert_eq!(list, sorted, "peers sorted alphabetically");
}

/// Allowlist mode shrinks peers to the listed domains, and changing the
/// allowlist opens a fresh cache entry rather than serving the old list
/// for the peers TTL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_allowlist_filters_and_cache_key_refreshes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    sqlx::query(
        "INSERT INTO accounts (username, domain, actor_id, url) VALUES          ('ra', 'zeta.example', 'https://zeta.example/users/ra', 'https://zeta.example/@ra'),          ('rb', 'beta.example', 'https://beta.example/users/rb', 'https://beta.example/@rb')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('zeta.example')")
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, _, peers) = request(&env.app, "GET", "/api/v1/instance/peers", None, None).await;
    assert_eq!(status, StatusCode::OK, "{peers}");
    assert_eq!(peers, json!(["zeta.example"]));

    // Direct SQL stands in for a write on another process: even without
    // explicit cache invalidation, the moderation-state fingerprint in
    // the key must make the next read recompute.
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('beta.example')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _, peers) = request(&env.app, "GET", "/api/v1/instance/peers", None, None).await;
    assert_eq!(status, StatusCode::OK, "{peers}");
    assert_eq!(peers, json!(["beta.example", "zeta.example"]));
}

/// Concurrent allow/block writes are serialized by the transaction-level
/// advisory lock: exactly one side may win, never both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_policy_conflict_writes_are_serialized() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    let allow_db = env.state.db.clone();
    let allow_task = tokio::spawn(async move {
        let mut tx = allow_db.begin().await?;
        yonder::moderation::allowlist::ensure_no_allow_conflict_tx(&mut tx).await?;
        sqlx::query("INSERT INTO domain_allows (domain) VALUES ('winner.example')")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        yonder::Result::Ok(())
    });
    let block_db = env.state.db.clone();
    let block_config = env.state.config().as_ref().clone();
    let block_task = tokio::spawn(async move {
        let mut tx = block_db.begin().await?;
        yonder::moderation::allowlist::ensure_no_block_conflict_tx(&mut tx, &block_config).await?;
        sqlx::query(
            "INSERT INTO domain_blocks (domain, severity) VALUES ('winner.example', 'suspend')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        yonder::Result::Ok(())
    });

    let allow_result = allow_task.await.unwrap();
    let block_result = block_task.await.unwrap();
    assert_ne!(
        allow_result.is_ok(),
        block_result.is_ok(),
        "exactly one conflicting write should succeed: allow={allow_result:?}, block={block_result:?}"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM domain_allows) + (SELECT count(*) FROM domain_blocks)",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(rows, 1);
}

/// `instance.peers_api_enabled = false` → the endpoint 404s, like
/// Mastodon's namesake setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peers_gated_by_config() {
    let mut config = Config::default();
    config.instance.peers_api_enabled = false;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(config).await else {
        return;
    };
    let (status, _, _) = request(&env.app, "GET", "/api/v1/instance/peers", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_guards_staff_and_self() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    let _mod2 = register(&env.app, "mod2", "mod2@x.test").await;
    make_role(&env, "root", "admin").await;
    make_role(&env, "mod", "moderator").await;
    make_role(&env, "mod2", "moderator").await;
    let root_id = account_id(&env, "root").await;
    let mod2_id = account_id(&env, "mod2").await;

    // Moderators can't act on staff (admins or fellow moderators).
    for target in [root_id, mod2_id] {
        let (status, _, _) = request(
            &env.app,
            "POST",
            &format!("/api/v1/admin/accounts/{target}/action"),
            Some(&mod_),
            Some(json!({ "type": "suspend" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "moderator → staff target");
    }

    // Nobody can take an action on their own account.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{root_id}/action"),
        Some(&admin),
        Some(json!({ "type": "suspend" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "self action");

    // An admin can still act on another admin when one remains.
    let admin2 = register(&env.app, "root2", "root2@x.test").await;
    make_role(&env, "root2", "admin").await;
    let root2_id = account_id(&env, "root2").await;
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{root2_id}/action"),
        Some(&admin),
        Some(json!({ "type": "silence" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["limited"], true);
    let _ = admin2;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_freezes_and_enable_restores() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;
    let alice_id = account_id(&env, "alice").await;

    // Disable — frozen: token revoked and rejected.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/action"),
        Some(&admin),
        Some(json!({ "type": "disable" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabled"], true);
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Enable lifts the flag; the revoked token stays dead.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{alice_id}/enable"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabled"], false);
    let (status, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/accounts/verify_credentials",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked token stays dead");
}

// ---------------------------------------------------------------------------
// Inbound reports / audit job
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_flag_respects_reject_reports() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // A remote target the Flag objects resolve to.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('target.example', 'victim', 'https://target.example/users/victim', '', \
                 'https://target.example/inbox')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    // The reporter's domain rejects reports (noop severity).
    sqlx::query(
        "INSERT INTO domain_blocks (domain, severity, reject_reports) \
         VALUES ('bad.example', 'noop', true)",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    let core = env.state.ap.as_ref().unwrap().core.clone();
    let flag = |actor: &str| {
        let raw = json!({
            "type": "Flag",
            "id": format!("{actor}/activities/f1"),
            "actor": actor,
            "content": "abuse",
            "object": ["https://target.example/users/victim"],
        });
        (Activity::from_json(&raw), raw)
    };

    // Dropped silently — no report row.
    let (activity, raw) = flag("https://bad.example/users/r");
    activitypub::incoming::handle_flag(&core, &activity, &raw)
        .await
        .unwrap();
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM reports")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(reports, 0, "reject_reports domain must be dropped");

    // A normal domain files as usual.
    let (activity, raw) = flag("https://ok.example/users/r");
    activitypub::incoming::handle_flag(&core, &activity, &raw)
        .await
        .unwrap();
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM reports")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(reports, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_cleanup_prunes_old_rows() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    sqlx::query(
        "INSERT INTO audit_log (action, target_type, created_at) \
         VALUES ('stale', 'account', now() - interval '400 days'), \
                ('fresh', 'account', now())",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    AuditLogCleanupJob
        .run(&job_ctx(&env), &json!({}))
        .await
        .unwrap();

    let remaining: Vec<String> = sqlx::query_scalar("SELECT action FROM audit_log ORDER BY action")
        .fetch_all(&env.state.db)
        .await
        .unwrap();
    assert_eq!(remaining, vec!["fresh".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversals_follow_the_staff_guard() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    let mod_ = register(&env.app, "mod", "mod@x.test").await;
    let _mod2 = register(&env.app, "mod2", "mod2@x.test").await;
    make_role(&env, "root", "admin").await;
    make_role(&env, "mod", "moderator").await;
    make_role(&env, "mod2", "moderator").await;
    let mod2_id = account_id(&env, "mod2").await;

    // An admin suspends a fellow-staff account…
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{mod2_id}/action"),
        Some(&admin),
        Some(json!({ "type": "suspend" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // …and a moderator cannot undo it.
    let (status, _, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{mod2_id}/unsuspend"),
        Some(&mod_),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "moderator reversing staff action"
    );

    // An admin can.
    let (status, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/admin/accounts/{mod2_id}/unsuspend"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["suspended"], false);

    // Reversing a nonexistent account is a 404, not an audit row.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/accounts/999999/unsuspend",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(audit_count(&env, "account.unsuspend").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_flag_is_signed_by_instance_actor() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "alice@x.test").await;

    // A remote target account + one of its statuses to report.
    let target_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('remote.example', 'bad', 'https://remote.example/users/bad', \
                 'https://remote.example/users/bad', 'https://remote.example/inbox') \
         RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, uri, content) \
         VALUES ($1, 'https://remote.example/statuses/1', 'spam post') RETURNING id",
    )
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // The fan-out resolves the addressee's inbox through the actor
    // cache — seed it so no HTTP fetch is needed.
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data) VALUES (\
         'https://remote.example/users/bad', \
         '{\"id\":\"https://remote.example/users/bad\",\"type\":\"Person\",\
           \"inbox\":\"https://remote.example/inbox\"}')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&alice),
        Some(json!({
            "account_id": target_id,
            "status_ids": [status_id],
            "comment": "spam",
            "forward": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The published Flag is attributed to the instance actor — the
    // reporter's identity stays local — and lists every reported
    // object.
    let flag: Value =
        sqlx::query_scalar("SELECT object FROM activities WHERE type = 'Flag' AND local")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let instance_actor = format!("{BASE}/ap/users/yonder.instance");
    assert_eq!(flag["actor"].as_str().unwrap(), instance_actor);
    let objects: Vec<&str> = flag["object"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        objects.contains(&"https://remote.example/users/bad"),
        "{flag}"
    );
    assert!(
        objects.contains(&"https://remote.example/statuses/1"),
        "{flag}"
    );

    // A delivery row for the remote inbox was enqueued.
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries WHERE inbox_url = 'https://remote.example/inbox'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(pending, 1);
}

// ---------------------------------------------------------------------------
// Federation allowlist
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_allow_crud_and_mutual_exclusion() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;
    let alice = register(&env.app, "alice", "alice@x.test").await;

    // Non-admin writes are refused.
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&alice),
        Some(json!({ "domain": "friend.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Normalization: URL-form domains collapse to the host.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        Some(json!({ "domain": "https://Friend.example:443/" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["domain"], "friend.example");

    // Upsert on the same normalized domain does not duplicate.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        Some(json!({ "domain": "friend.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Allowing your own instance is refused (it is always allowed).
    let (status, _, _) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        Some(json!({ "domain": "https://Localhost:4000/x" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, _, list) = request(
        &env.app,
        "GET",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    // While the allowlist is active, block writes are refused — the
    // two lists are mutually exclusive.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({ "domain": "spam.example", "severity": "suspend" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"].as_str().unwrap().contains("allowlist"));

    // Revoke the allow entry; blocks work again.
    let id = list[0]["id"].as_str().unwrap().to_string();
    let (status, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/admin/domain_allows/{id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks",
        Some(&admin),
        Some(json!({ "domain": "spam.example", "severity": "suspend" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // ...and now allow writes are refused while a block row exists.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        Some(json!({ "domain": "friend.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"].as_str().unwrap().contains("blocks"));

    // Both POSTs upserted and each wrote its audit row, matching the
    // domain-block surface's behavior.
    assert_eq!(audit_count(&env, "domain_allow.create").await, 2);
    assert_eq!(audit_count(&env, "domain_allow.delete").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn domain_allow_csv_import_export() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let admin = register(&env.app, "root", "root@x.test").await;
    make_role(&env, "root", "admin").await;

    // An existing entry is skipped, invalid rows are reported without
    // aborting valid ones, and the instance's own domain is rejected.
    let (status, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows",
        Some(&admin),
        Some(json!({ "domain": "existing.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let csv = "#domain\n\
               new.example\n\
               https://Other.example/path\n\
               existing.example\n\
               not a domain\n\
               localhost\n";
    let (ct, upload) = multipart("allows.csv", csv.as_bytes(), &[]);
    let (status, _, body) = raw_request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_allows/import",
        Some(&admin),
        Some(&ct),
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["created"], 2, "{body}");
    assert_eq!(body["skipped_existing"], 1);
    assert_eq!(body["skipped_invalid"], 2);

    // Export round-trips the stored domains with Mastodon's header.
    let (status, headers, bytes) = raw_request(
        &env.app,
        "GET",
        "/api/v1/admin/domain_allows/export",
        Some(&admin),
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );
    let csv = String::from_utf8(bytes).unwrap();
    assert_eq!(
        csv,
        "#domain\nexisting.example\nnew.example\nother.example\n"
    );

    // A block write is still refused while the allowlist is active.
    let (ct, upload) = multipart(
        "blocks.csv",
        b"#domain,#severity\nspam.example,suspend\n",
        &[],
    );
    let (status, _, body) = raw_request(
        &env.app,
        "POST",
        "/api/v1/admin/domain_blocks/import",
        Some(&admin),
        Some(&ct),
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body:?}");
}
