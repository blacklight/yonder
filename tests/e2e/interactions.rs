//! Epic-13 interactions integration tests — favourite, boost,
//! bookmark, quote, emoji reactions, pins and the inbound AP arms,
//! against testcontainers Postgres+Redis.
//!
//! Skipped when no container runtime is reachable (same heuristic as
//! `tests/db.rs`).

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use pubby_sdk::ActivityPubStorage;
use redis::AsyncCommands;
use serde_json::{json, Value};
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
    interactions,
    jobs::{queue, JobContext, JobEnvelope, JobHandler, JobKind, Queue},
    posts::remote,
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
    config.rate_limit.authentication = RateLimit {
        limit: 10_000,
        period_seconds: 60,
        authenticated_limit: None,
    };
    config.rate_limit.account_creation = config.rate_limit.authentication.clone();
    config.rate_limit.status = config.rate_limit.authentication.clone();
    config.rate_limit.media = config.rate_limit.authentication.clone();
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
    let json = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, json)
}

/// Create a status and return (id, uri).
async fn post(app: &Router, token: &str, status: &str, visibility: &str) -> (String, String) {
    let (code, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({"status": status, "visibility": visibility})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    (
        body["id"].as_str().unwrap().to_string(),
        body["uri"].as_str().unwrap().to_string(),
    )
}

async fn create_group(app: &Router, token: &str, username: &str) -> Value {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/yonder/groups",
        Some(token),
        Some(json!({
            "username": username,
            "display_name": "Test Group",
            "locked": false,
            "posting_policy": "anyone",
            "downvote_policy": "all",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn insert_remote_actor(
    db: &sqlx::PgPool,
    domain: &str,
    username: &str,
    actor_id: &str,
    actor_type: &str,
    extra_actor_data: Value,
) -> i64 {
    let inbox = format!("{}/inbox", actor_id.trim_end_matches('/'));
    let mut actor_data = json!({
        "id": actor_id,
        "type": actor_type,
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": format!("https://{domain}/inbox")},
    });
    if let (Some(target), Some(extra)) = (actor_data.as_object_mut(), extra_actor_data.as_object())
    {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type, actor_data)          VALUES ($1,$2,$3,$3,$4,$5,$6) RETURNING id",
    )
    .bind(domain)
    .bind(username)
    .bind(actor_id)
    .bind(&inbox)
    .bind(actor_type)
    .bind(actor_data)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn announced_downvote_state(db: &sqlx::PgPool, status_id: i64) -> (i32, i32, i64) {
    sqlx::query_as::<_, (i32, i32, i64)>(
        "SELECT favourites_count, downvotes_count, \
                (SELECT count(*) FROM downvotes WHERE status_id=$1) \
         FROM statuses WHERE id=$1",
    )
    .bind(status_id)
    .fetch_one(db)
    .await
    .unwrap()
}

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
        "object": object,
    });
    (a, raw)
}

/// Create a status with an explicit quote policy and return (id, uri).
async fn post_with_policy(
    app: &Router,
    token: &str,
    status: &str,
    quote_policy: &str,
) -> (String, String) {
    let (code, body) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({
            "status": status,
            "visibility": "public",
            "quote_policy": quote_policy,
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    (
        body["id"].as_str().unwrap().to_string(),
        body["uri"].as_str().unwrap().to_string(),
    )
}

/// Cache the minimum remote actor document Pubby needs to answer or
/// address the actor. The inbox is a closed loopback port: quote Accepts
/// and Rejects are synchronous Pubby responses whose transport result is
/// intentionally ignored, while revocation Deletes use Yonder's queue.
async fn cache_quote_actor(env: &Env, actor_id: &str) {
    let username = actor_id.rsplit('/').next().unwrap_or("remote");
    env.state
        .ap
        .as_ref()
        .unwrap()
        .core
        .storage
        .cache_remote_actor(
            actor_id,
            &json!({
                "id": actor_id,
                "type": "Person",
                "preferredUsername": username,
                "inbox": "http://127.0.0.1:9/inbox",
            }),
            None,
        )
        .unwrap();
}

fn quote_request_activity(actor: &str, quoted_uri: &str, quoting_uri: &str) -> Value {
    json!({
        "@context": [
            "https://www.w3.org/ns/activitystreams",
            {
                "QuoteRequest": "https://w3id.org/fep/044f#QuoteRequest",
                "gts": "https://gotosocial.org/ns#",
                "interactingObject": {"@id": "gts:interactingObject", "@type": "@id"},
                "interactionTarget": {"@id": "gts:interactionTarget", "@type": "@id"},
            }
        ],
        "id": format!("{actor}/activities/{}", uuid::Uuid::new_v4()),
        "type": "QuoteRequest",
        "actor": actor,
        "object": quoted_uri,
        "instrument": {
            "id": quoting_uri,
            "type": "Note",
            "attributedTo": actor,
            "content": "<p>quoting</p>",
            "quoteUri": quoted_uri,
            "to": [PUBLIC],
        },
        "to": [PUBLIC],
    })
}

/// Run one inbound activity through the local actor's real Pubby inbox
/// pipeline with signature verification already satisfied (the same
/// fast-path the worker uses for edge-verified jobs).
fn process_inbox(env: &Env, username: &str, raw: &Value) -> Option<Value> {
    let handler = activitypub::handler_for_username(env.state.ap.as_ref().unwrap(), username)
        .unwrap()
        .expect("local handler");
    let headers = std::collections::HashMap::new();
    let body = serde_json::to_vec(raw).unwrap();
    handler
        .process_inbox_activity(raw, "POST", "/ap/inbox", Some(&headers), Some(&body), true)
        .unwrap()
}

async fn quote_response(
    env: &Env,
    username: &str,
    requester: &str,
    quoted_uri: &str,
    quoting_uri: &str,
) -> Value {
    cache_quote_actor(env, requester).await;
    let raw = quote_request_activity(requester, quoted_uri, quoting_uri);
    process_inbox(env, username, &raw).expect("quote request should be answered")
}

async fn stored_quote_authorizations(db: &sqlx::PgPool, quoting_uri: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM quote_authorizations WHERE data->>'interactingObject' = $1",
    )
    .bind(quoting_uri)
    .fetch_one(db)
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favourite_roundtrip_and_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "likeable", "public").await;

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["favourited"], true);
    assert_eq!(body["favourites_count"], 1);

    // Idempotent double-like.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["favourites_count"], 1);

    // favourited_by + /favourites listing.
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/favourited_by"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["username"], "bob");
    // Anonymous reads are allowed on public statuses.
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/favourited_by"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["username"], "bob");
    let (code, body) = request(&env.app, "GET", "/api/v1/favourites", Some(&bob), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["id"], id);

    // Unfavourite — decrements, idempotent.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unfavourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["favourited"], false);
    assert_eq!(body["favourites_count"], 0);
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unfavourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boost_roundtrip_visibility_and_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "boost me", "public").await;

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/reblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // The boost entity embeds the original under `reblog`.
    assert_eq!(body["reblog"]["id"], id);
    assert_eq!(body["reblog"]["reblogs_count"], 1);
    assert_eq!(body["reblogged"], false);

    // Replay returns the same boost.
    let (code, body2) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/reblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body2["id"], body["id"]);

    // Followers-only and direct are not boostable.
    let (private_id, _) = post(&env.app, &alice, "private post", "private").await;
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{private_id}/reblog"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}/reblogged_by"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["username"], "bob");

    // Unreblog — boost row tombstoned, counter decremented, flag off.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unreblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["reblogs_count"], 0);
    assert_eq!(body["reblogged"], false);
    // Repeat unreblog is a clean no-op.
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unreblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    // Re-boost after unboost — the tombstoned row must not deadlock
    // the insert (uix_statuses_reblog ignores tombstones). The new
    // boost is a fresh row: new id, new Announce uri, counter back
    // to 1.
    let (code, body3) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/reblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body3}");
    assert_ne!(body3["id"], body2["id"]);
    assert_eq!(body3["reblog"]["reblogs_count"], 1);
    assert_eq!(body3["reblogged"], false);
}

/// A stale `unreblog_row` — a duplicate call or racing `Undo` landing
/// on an already-tombstoned boost — must not decrement the counter a
/// second time (a concurrent boost's count would be stolen).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreblog_stale_row_keeps_counter() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (id, _) = post(&env.app, &alice, "count me", "public").await;

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/reblog"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let boost_id = body["id"].as_str().unwrap().parse::<i64>().unwrap();
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/reblog"),
        Some(&carol),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    // First call tombstones + decrements (2 → 1); the replay on the
    // now-tombstoned row must be a no-op.
    let ctx = yonder::posts::PostContext::new(&env.state);
    let boost = yonder::posts::load(&ctx.db, boost_id)
        .await
        .unwrap()
        .unwrap();
    interactions::boost::unreblog_row(&ctx, &boost)
        .await
        .unwrap();
    interactions::boost::unreblog_row(&ctx, &boost)
        .await
        .unwrap();

    let count: i32 = sqlx::query_scalar("SELECT reblogs_count FROM statuses WHERE id = $1")
        .bind(id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

/// `visibility` on reblog is accepted from the JSON body, a form body
/// and the query string (Mastodon clients use all three).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reblog_visibility_from_body_and_query() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (id1, _) = post(&env.app, &alice, "via body", "public").await;
    let (id2, _) = post(&env.app, &alice, "via query", "public").await;

    // JSON body — how Mastodon clients send it.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id1}/reblog"),
        Some(&bob),
        Some(json!({"visibility": "unlisted"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["visibility"], "unlisted");

    // Query string.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id2}/reblog?visibility=unlisted"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["visibility"], "unlisted");

    // Form body.
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/statuses/{id1}/reblog"))
                .header("content-type", "application/x-www-form-urlencoded")
                .header("authorization", format!("Bearer {carol}"))
                .body(Body::from("visibility=unlisted"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["visibility"], "unlisted");

    // Invalid value is rejected wherever it arrives.
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id2}/reblog"),
        Some(&carol),
        Some(json!({"visibility": "private"})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bookmark_roundtrip_silent() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "save me", "public").await;

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/bookmark"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["bookmarked"], true);

    let (code, body) = request(&env.app, "GET", "/api/v1/bookmarks", Some(&bob), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body[0]["id"], id);

    // No notification event — bookmarks are silent.
    let notifications: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notifications WHERE type = 'favourite' OR status_id = $1",
    )
    .bind(id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(notifications, 0);

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/unbookmark"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["bookmarked"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_roundtrip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "quote me", "public").await;

    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "thoughts", "quote_id": id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let html = body["content"].as_str().unwrap();
    assert!(html.contains("RE:"), "{html}");
    assert_eq!(body["quote_id"], id);
    assert_eq!(body["quote"]["state"], "accepted");
    assert_eq!(body["quote"]["quoted_status"]["id"], id);
    let quote_status_id = body["id"].as_str().unwrap().parse::<i64>().unwrap();

    // quotes_count on the target.
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{id}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["quotes_count"], 1);

    // The emitted object carries every FEP-0449 spelling.
    let ctx = yonder::posts::PostContext::new(&env.state);
    let status = yonder::posts::load(&ctx.db, quote_status_id)
        .await
        .unwrap()
        .unwrap();
    let obj = activitypub::posts::build_object(&ctx, &status)
        .await
        .unwrap();
    assert!(
        obj.get("quote").is_some() || obj.get("quoteUri").is_some(),
        "{obj}"
    );
    assert!(obj.get("interactionPolicy").is_some());

    // reply + quote is rejected.
    let (code, _) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "x", "in_reply_to_id": id, "quote_id": id})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A boost of a quote-post must still render the inner status's
/// `quoted_status` — the reblog's own nesting doesn't consume the
/// quote budget, or the card falls back to "quoted post unavailable".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boost_of_quote_renders_quoted_status() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (target_id, _) = post(&env.app, &alice, "quote me", "public").await;

    let (code, quote_post) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "thoughts", "quote_id": target_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{quote_post}");
    let quote_id = quote_post["id"].as_str().unwrap();

    // Carol boosts bob's quote-post.
    let (code, boost) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{quote_id}/reblog"),
        Some(&carol),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{boost}");

    // The boost wrapper embeds the inner status — and *its* quote
    // still renders one level deep, target included.
    let inner = &boost["reblog"];
    assert_eq!(inner["id"].as_str().unwrap(), quote_id);
    assert_eq!(inner["quote"]["state"], "accepted", "{boost}");
    assert_eq!(
        inner["quote"]["quoted_status"]["id"].as_str().unwrap(),
        target_id,
        "{boost}"
    );

    // …but the quote inside the quote stays suppressed (one level).
    assert!(
        inner["quote"]["quoted_status"]["quote"].is_null()
            || inner["quote"]["quoted_status"]["quote"]["quoted_status"].is_null()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emoji_reactions_roundtrip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "react to me", "public").await;

    // Unicode react.
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/pleroma/statuses/{id}/reactions/%F0%9F%91%8D"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let reactions = body["pleroma"]["emoji_reactions"].as_array().unwrap();
    assert_eq!(reactions[0]["count"], 1);
    assert_eq!(reactions[0]["me"], true);

    // A second distinct emoji coexists.
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/pleroma/statuses/{id}/reactions/%F0%9F%8E%89"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        body["pleroma"]["emoji_reactions"].as_array().unwrap().len(),
        2
    );
    // Reactions are not favourites.
    assert_eq!(body["favourites_count"], 0);

    // Unknown shortcode → 422.
    let (code, _) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/pleroma/statuses/{id}/reactions/nonexistent_emoji"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

    // Listing.
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/pleroma/statuses/{id}/reactions"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 2);

    // Unreact.
    let (code, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/pleroma/statuses/{id}/reactions/%F0%9F%91%8D"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        body["pleroma"]["emoji_reactions"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pin_roundtrip_and_cap() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;

    // Cap is 5 — pin 5 posts, the 6th fails.
    let mut ids = Vec::new();
    for i in 0..6 {
        let (id, _) = post(&env.app, &alice, &format!("pin {i}"), "public").await;
        ids.push(id);
    }
    for id in &ids[..5] {
        let (code, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/statuses/{id}/pin"),
            Some(&alice),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body["pinned"], true);
    }
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{}/pin", ids[5]),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

    // Only the author can pin.
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{}/pin", ids[5]),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Featured collection renders pinned object docs.
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::get("/ap/users/alice/collections/featured")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let doc: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(doc["type"], "OrderedCollection");
    assert_eq!(doc["totalItems"], 5);
    assert_eq!(doc["orderedItems"].as_array().unwrap().len(), 5);

    // Unpin frees a slot.
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{}/unpin", ids[0]),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{}/pin", ids[5]),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

/// `RemoteActorFetch` also syncs the actor's `featured` collection:
/// items already materialized become `status_pins` rows in collection
/// order, unresolved ones park in `remote_pin_refs` and link when the
/// `RemoteStatusFetch` they spawn lands — and a remote unpin
/// propagates on the next sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_featured_syncs_pins() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let viewer = register(&env.app, "viewer", "v@x.com").await;

    // Loopback origin: actor doc + mutable featured collection + the
    // not-yet-known Note doc.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let actor_url = format!("{base}/users/eve");
    let known_uri = format!("{base}/objects/known");
    let unknown_uri = format!("{base}/objects/unknown");
    let featured_items = std::sync::Arc::new(tokio::sync::RwLock::new(vec![
        unknown_uri.clone(),
        known_uri.clone(),
    ]));
    let actor_doc = json!({
        "id": actor_url,
        "type": "Person",
        "preferredUsername": "eve",
        "url": format!("{base}/@eve"),
        "inbox": format!("{base}/inbox"),
        "featured": format!("{base}/collections/featured"),
    })
    .to_string();
    let unknown_doc = json!({
        "id": unknown_uri,
        "type": "Note",
        "attributedTo": actor_url,
        "content": "<p>featured late</p>",
        "to": [PUBLIC],
        "published": "2025-01-02T00:00:00Z",
    });
    let items_state = featured_items.clone();
    let app = Router::new()
        .route(
            "/users/eve",
            axum::routing::get(move || {
                let doc = actor_doc.clone();
                async move { ([("content-type", "application/activity+json")], doc) }
            }),
        )
        .route(
            "/collections/featured",
            axum::routing::get(move || {
                let items = items_state.clone();
                let base = base.clone();
                async move {
                    let ordered = items.read().await.clone();
                    axum::Json(json!({
                        "id": format!("{base}/collections/featured"),
                        "type": "OrderedCollection",
                        "totalItems": ordered.len(),
                        "orderedItems": ordered,
                    }))
                }
            }),
        )
        .route(
            "/objects/unknown",
            axum::routing::get(move || {
                let doc = unknown_doc.clone();
                async move { axum::Json(doc) }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // The known item materializes first via a normal inbound Create.
    let (act, raw) = activity(
        "Create",
        &actor_url,
        json!({
            "id": known_uri,
            "type": "Note",
            "attributedTo": actor_url,
            "content": "<p>featured early</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    let account_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(&actor_url)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    // Actor refresh → featured sync: resolved pin + parked ref + a
    // fetch job for the unresolved item.
    activitypub::incoming::RemoteActorFetchJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&env.state), &json!({"actor_url": actor_url}))
        .await
        .unwrap();
    let pins: Vec<(i64, i32)> =
        sqlx::query_as("SELECT status_id, idx FROM status_pins WHERE account_id = $1 ORDER BY idx")
            .bind(account_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(pins.len(), 1, "only the resolved item pins: {pins:?}");
    assert_eq!(
        pins[0].1, 1,
        "collection order preserved, not materialization order"
    );
    let refs: Vec<(String, i32)> =
        sqlx::query_as("SELECT object_uri, idx FROM remote_pin_refs WHERE account_id = $1")
            .bind(account_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(refs, vec![(unknown_uri.clone(), 0)]);
    let fetches: Vec<JobEnvelope> = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .collect();
    assert!(
        fetches
            .iter()
            .any(|j| j.payload["uri"] == json!(unknown_uri)),
        "a fetch job covers the unresolved item: {fetches:?}"
    );

    // The fetch materializes the Note and back-fills the pin.
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({"uri": unknown_uri}))
        .await
        .unwrap();
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/accounts/{account_id}/statuses?pinned=true"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let contents: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["content"].as_str().unwrap())
        .collect();
    // Collection order (unknown first), not materialization order.
    assert_eq!(contents, ["<p>featured late</p>", "<p>featured early</p>"]);
    assert_eq!(body[0]["pinned"], true);
    assert_eq!(body[1]["pinned"], true);
    let ref_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM remote_pin_refs WHERE account_id = $1")
            .bind(account_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(ref_count, 0, "resolved refs are consumed");

    // A remote unpin propagates on the next featured sync.
    featured_items.write().await.retain(|u| u != &known_uri);
    activitypub::incoming::RemoteActorFetchJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&env.state), &json!({"actor_url": actor_url}))
        .await
        .unwrap();
    let pins: Vec<i64> =
        sqlx::query_scalar("SELECT status_id FROM status_pins WHERE account_id = $1")
            .bind(account_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(pins.len(), 1, "dropped collection item unpins: {pins:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_like_announce_emojireact() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (id, uri) = post(&env.app, &alice, "federate me", "public").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    // Inbound Like → favourites row + counter.
    let (act, raw) = activity("Like", remote_actor, json!(uri));
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::PassThrough));
    let count: i32 = sqlx::query_scalar("SELECT favourites_count FROM statuses WHERE id = $1")
        .bind(id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // Double Like is a no-op.
    let (act, raw) = activity("Like", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let count: i32 = sqlx::query_scalar("SELECT favourites_count FROM statuses WHERE id = $1")
        .bind(id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // Undo(Like) → row + counter removed.
    let like = pubby_sdk::build_like_activity(remote_actor, &uri, None, None, None, None, None);
    let (act, raw) = activity("Undo", remote_actor, like);
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let count: i32 = sqlx::query_scalar("SELECT favourites_count FROM statuses WHERE id = $1")
        .bind(id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 0);

    // Inbound Announce → boost row (local=false) + counter.
    let announce = pubby_sdk::build_announce_activity(
        remote_actor,
        &uri,
        None,
        None,
        Some(&format!("{remote_actor}/activities/ann1")),
        None,
        None,
    );
    let (act, raw) = activity("Announce", remote_actor, json!(uri));
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::PassThrough));
    let boosts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses WHERE reblog_of_id = $1 AND NOT tombstone",
    )
    .bind(id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosts, 1);
    // Undo(Announce) tombstones it.
    let (act, raw) = activity("Undo", remote_actor, announce);
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let boosts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM statuses WHERE reblog_of_id = $1 AND NOT tombstone",
    )
    .bind(id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boosts, 0);

    // Inbound EmojiReact (handled, not pubby's).
    let (act, mut raw) = activity("EmojiReact", remote_actor, json!(uri));
    raw["content"] = json!("🎉");
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::Handled));
    let reactions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM emoji_reactions WHERE status_id = $1")
            .bind(id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(reactions, 1);
    // Undo(EmojiReact).
    let inner = json!({"type": "EmojiReact", "object": uri, "content": "🎉"});
    let (act, raw) = activity("Undo", remote_actor, inner);
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::Handled));
    let reactions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM emoji_reactions WHERE status_id = $1")
            .bind(id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(reactions, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_quote_materializes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (id, uri) = post(&env.app, &alice, "quoted locally", "public").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    // A remote Create quoting our status → quote_of_id + counter.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/q1",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>quoting</p>",
            "quoteUri": uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let (quote_of, count): (Option<i64>, i32) = sqlx::query_as(
        "SELECT quote_of_id, (SELECT quotes_count FROM statuses WHERE uri = $2) \
         FROM statuses WHERE uri = $1",
    )
    .bind("https://remote.test/objects/q1")
    .bind(&uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(quote_of.is_some());
    assert_eq!(count, 1);

    // A remote Create quoting an unknown object → quote_uri pending,
    // back-filled when the quoted post materializes.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/q2",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>pending quote</p>",
            "quoteUri": "https://remote.test/objects/target",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let pending: Option<String> = sqlx::query_scalar(
        "SELECT quote_uri FROM statuses WHERE uri = 'https://remote.test/objects/q2'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        pending.as_deref(),
        Some("https://remote.test/objects/target")
    );

    // The quoted post arrives — the pending quote resolves.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/target",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>the target</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let resolved: Option<i64> = sqlx::query_scalar(
        "SELECT quote_of_id FROM statuses WHERE uri = 'https://remote.test/objects/q2'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(resolved.is_some());

    // The backfill bumps only the quoted target's counter — every
    // other row is untouched.
    let target_count: i32 = sqlx::query_scalar(
        "SELECT quotes_count FROM statuses WHERE uri = 'https://remote.test/objects/target'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(target_count, 1);
    let alice_count: i32 = sqlx::query_scalar("SELECT quotes_count FROM statuses WHERE id = $1")
        .bind(id.parse::<i64>().unwrap())
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(alice_count, 1); // still q1's — not re-bumped
    let q1_count: i32 = sqlx::query_scalar(
        "SELECT quotes_count FROM statuses WHERE uri = 'https://remote.test/objects/q1'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(q1_count, 0);
}

/// The policy decision matrix runs through Pubby's real inbox dispatch:
/// approvals return an `Accept` and store the deterministic authorization;
/// refusals return a `Reject` and store nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_policy_decision_matrix() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;

    // anyone — a remote stranger is approved and stamped.
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "anyone post", "anyone").await;
    let requester = "https://remote.test/users/anyone-requester";
    let quoting_uri = "https://remote.test/objects/anyone-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, quoting_uri).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    assert!(answer["result"]
        .as_str()
        .unwrap()
        .contains("/quote_authorizations/"));
    assert_eq!(
        stored_quote_authorizations(&env.state.db, quoting_uri).await,
        1
    );

    // followers — a stranger is rejected, then approved once the
    // requester's actor row follows the author.
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "followers post", "followers").await;
    let requester = "https://remote.test/users/follower-requester";
    let stranger_quote = "https://remote.test/objects/follower-stranger-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, stranger_quote).await;
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, stranger_quote).await,
        0
    );

    let (author_id, requester_id): (i64, i64) = sqlx::query_as(
        "SELECT \
             (SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL), \
             (SELECT id FROM accounts WHERE actor_id = $1)",
    )
    .bind(requester)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(requester_id)
        .bind(author_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let follower_quote = "https://remote.test/objects/follower-accepted-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, follower_quote).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, follower_quote).await,
        1
    );

    // local — only an actor whose URL host is this server's host passes.
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "local post", "local").await;
    let remote = "https://remote.test/users/local-policy-remote";
    let remote_quote = "https://remote.test/objects/local-policy-remote-quote";
    let answer = quote_response(&env, "alice", remote, &quoted_uri, remote_quote).await;
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, remote_quote).await,
        0
    );

    let local_actor = "http://127.0.0.1:4000/users/local-policy-local";
    let local_quote = "http://127.0.0.1:4000/objects/local-policy-local-quote";
    let answer = quote_response(&env, "alice", local_actor, &quoted_uri, local_quote).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, local_quote).await,
        1
    );

    // Same host but another port is another instance, not a local actor.
    let other_port = "http://127.0.0.1:9999/users/local-policy-other-port";
    let other_port_quote = "http://127.0.0.1:9999/objects/local-policy-other-port-quote";
    let answer = quote_response(&env, "alice", other_port, &quoted_uri, other_port_quote).await;
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, other_port_quote).await,
        0
    );

    // mentioned — the requester must be in the quoted post's mention set.
    let (status_id, quoted_uri) =
        post_with_policy(&env.app, &alice, "mentioned post", "mentioned").await;
    let mentioned = "https://remote.test/users/mentioned-requester";
    cache_quote_actor(&env, mentioned).await;
    let mentioned_account: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(mentioned)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2)")
        .bind(status_id.parse::<i64>().unwrap())
        .bind(mentioned_account)
        .execute(&env.state.db)
        .await
        .unwrap();
    let mentioned_quote = "https://remote.test/objects/mentioned-accepted-quote";
    let answer = quote_response(&env, "alice", mentioned, &quoted_uri, mentioned_quote).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, mentioned_quote).await,
        1
    );

    let stranger = "https://remote.test/users/mentioned-stranger";
    let stranger_quote = "https://remote.test/objects/mentioned-stranger-quote";
    let answer = quote_response(&env, "alice", stranger, &quoted_uri, stranger_quote).await;
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, stranger_quote).await,
        0
    );

    // nobody — every request is rejected.
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "nobody post", "nobody").await;
    let requester = "https://remote.test/users/nobody-requester";
    let quoting_uri = "https://remote.test/objects/nobody-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, quoting_uri).await;
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert_eq!(
        stored_quote_authorizations(&env.state.db, quoting_uri).await,
        0
    );
}

/// Revoking an issued stamp hides it, queues the revoking `Delete`,
/// resends that `Delete` on retry, and makes a repeated `QuoteRequest`
/// for the same quote fail closed instead of resurrecting the stamp.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_authorization_revocation_lifecycle() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "revocable", "anyone").await;
    let requester = "https://remote.test/users/revocation-requester";
    let quoting_uri = "https://remote.test/objects/revocation-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, quoting_uri).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    let authorization_id = answer["result"].as_str().unwrap().to_string();

    let handler = activitypub::handler_for_username(env.state.ap.as_ref().unwrap(), "alice")
        .unwrap()
        .unwrap();
    assert!(handler
        .revoke_quote_authorization(&authorization_id, requester, None)
        .unwrap());
    let core = &env.state.ap.as_ref().unwrap().core;
    assert!(core
        .storage
        .get_quote_authorization(&authorization_id)
        .unwrap()
        .is_none());
    assert!(core.storage.is_quote_revoked(&authorization_id).unwrap());

    // A repeat is a success and queues another copy of the Delete — the
    // retry path for a lost or failed delivery.
    assert!(handler
        .revoke_quote_authorization(&authorization_id, requester, None)
        .unwrap());
    let delivery_jobs: Vec<JobEnvelope> = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::FederationDelivery)
        .collect();
    assert!(
        delivery_jobs.len() >= 2,
        "two revocation Deletes should be queued, got {delivery_jobs:?}"
    );

    let raw = quote_request_activity(requester, &quoted_uri, quoting_uri);
    let answer = process_inbox(&env, "alice", &raw).expect("revoked request answered");
    assert_eq!(answer["type"], "Reject", "{answer}");
    assert!(core
        .storage
        .get_quote_authorization(&authorization_id)
        .unwrap()
        .is_none());
}

/// The revocation API lists only stamps issued by the caller and revokes
/// every stamp for the same quote pair — including pre-deterministic or
/// redelivered duplicates — through the durable delivery queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_authorization_endpoint_revokes_every_stamp_for_the_quote() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "quoted", "anyone").await;
    let requester = "https://remote.test/users/revoke-api-requester";
    let quoting_uri = "https://remote.test/objects/revoke-api-quote";
    let answer = quote_response(&env, "alice", requester, &quoted_uri, quoting_uri).await;
    assert_eq!(answer["type"], "Accept", "{answer}");
    let deterministic_id = answer["result"].as_str().unwrap().to_string();

    // The endpoint can resolve the quoting author locally when the
    // quoting object has materialized.
    let (act, raw) = activity(
        "Create",
        requester,
        json!({
            "id": quoting_uri,
            "type": "Note",
            "attributedTo": requester,
            "content": "<p>quoting</p>",
            "quoteUri": quoted_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&env.state.ap.as_ref().unwrap().core, &act, &raw).await;

    // The quote post's plausible audience receives the revocation too:
    // one remote follower of its author and one remote mentioned actor,
    // each behind a distinct inbox.
    let follower_actor = "https://followers.test/users/revoke-api-follower";
    let follower_inbox = "https://followers.test/revoke-api-inbox";
    let mentioned_actor = "https://mentions.test/users/revoke-api-mention";
    let mentioned_inbox = "https://mentions.test/revoke-api-inbox";
    for (actor, inbox, username) in [
        (follower_actor, follower_inbox, "revoke-api-follower"),
        (mentioned_actor, mentioned_inbox, "revoke-api-mention"),
    ] {
        env.state
            .ap
            .as_ref()
            .unwrap()
            .core
            .storage
            .cache_remote_actor(
                actor,
                &json!({
                    "id": actor,
                    "type": "Person",
                    "preferredUsername": username,
                    "inbox": inbox,
                }),
                None,
            )
            .unwrap();
    }
    let (quote_status_id, requester_id, follower_id, mentioned_id): (i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT \
                 (SELECT id FROM statuses WHERE uri = $1), \
                 (SELECT id FROM accounts WHERE actor_id = $2), \
                 (SELECT id FROM accounts WHERE actor_id = $3), \
                 (SELECT id FROM accounts WHERE actor_id = $4)",
        )
        .bind(quoting_uri)
        .bind(requester)
        .bind(follower_actor)
        .bind(mentioned_actor)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(follower_id)
        .bind(requester_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2)")
        .bind(quote_status_id)
        .bind(mentioned_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // A second stamp for the same pair models pre-deterministic IDs and
    // implementations that minted another authorization on redelivery.
    let core = &env.state.ap.as_ref().unwrap().core;
    let mut duplicate = core
        .storage
        .get_quote_authorization(&deterministic_id)
        .unwrap()
        .unwrap();
    let duplicate_id = format!(
        "{}/quote_authorizations/manual-duplicate",
        duplicate["attributedTo"].as_str().unwrap()
    );
    duplicate["id"] = json!(duplicate_id);
    core.storage
        .store_quote_authorization(&duplicate_id, &duplicate)
        .unwrap();

    let (code, listed) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/quote_authorizations",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{listed}");
    let listed_ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(listed_ids.contains(&deterministic_id.as_str()));
    assert!(listed_ids.contains(&duplicate_id.as_str()));

    let baseline_delivery_jobs = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::FederationDelivery)
        .count();
    let (code, revoked) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/quote_authorizations/revoke",
        Some(&alice),
        Some(json!({"authorization_id": duplicate_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["revoked"], 2);
    let mut ids: Vec<&str> = revoked["authorization_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    ids.sort_unstable();
    let mut expected = vec![deterministic_id.as_str(), duplicate_id.as_str()];
    expected.sort_unstable();
    assert_eq!(ids, expected);

    for id in [&deterministic_id, &duplicate_id] {
        assert!(core.storage.get_quote_authorization(id).unwrap().is_none());
        assert!(core.storage.is_quote_revoked(id).unwrap());
    }
    let delete_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE a.type = 'Delete' AND a.object_id = ANY($1)",
    )
    .bind(vec![deterministic_id.clone(), duplicate_id.clone()])
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // Two stamps × (quoting author + follower + mention) deliveries.
    assert_eq!(delete_deliveries, 6);
    let delivery_jobs = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::FederationDelivery)
        .count();
    assert_eq!(
        delivery_jobs,
        baseline_delivery_jobs + 6,
        "both revocation Deletes should be queued for the quote audience"
    );

    // Another user's stamp on the same table is neither listed nor
    // revocable through alice's token.
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (code, foreign_listed) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/quote_authorizations",
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{foreign_listed}");
    assert_eq!(foreign_listed.as_array().unwrap().len(), 0);
    let (code, foreign_revoke) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/quote_authorizations/revoke",
        Some(&bob),
        Some(json!({"authorization_id": duplicate_id})),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{foreign_revoke}");
}

/// The revocation endpoint can still address the quote author when the
/// quote object never materialized locally and cannot be dereferenced:
/// the original inbound QuoteRequest is retained in the activity ledger
/// and carries both the requester and the instrument preview.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_revocation_falls_back_to_the_original_quote_request() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (_, quoted_uri) = post_with_policy(&env.app, &alice, "quoted", "anyone").await;
    let requester = "https://remote.test/users/unfetchable-quote-author";
    let quoting_uri = "https://remote.test/objects/unfetchable-quote";
    cache_quote_actor(&env, requester).await;
    let raw = quote_request_activity(requester, &quoted_uri, quoting_uri);
    let answer = process_inbox(&env, "alice", &raw).expect("quote request should be answered");
    assert_eq!(answer["type"], "Accept", "{answer}");
    let authorization_id = answer["result"].as_str().unwrap().to_string();

    // The direct Pubby processor used by these tests bypasses the HTTP
    // edge's dedupe insert. Production stores the verified inbound
    // activity there; seed that ledger row explicitly.
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local)          VALUES ($1, 'QuoteRequest', $2, $3, false)",
    )
    .bind(raw["id"].as_str().unwrap())
    .bind(requester)
    .bind(&raw)
    .execute(&env.state.db)
    .await
    .unwrap();
    let materialized: i64 = sqlx::query_scalar("SELECT count(*) FROM statuses WHERE uri = $1")
        .bind(quoting_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(materialized, 0);

    let (code, revoked) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/quote_authorizations/revoke",
        Some(&alice),
        Some(json!({"authorization_id": authorization_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["revoked"], 1);
    let delete_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id          WHERE a.type = 'Delete' AND a.object_id = $1",
    )
    .bind(&authorization_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(delete_deliveries, 1);
}

/// Inbound `Reject(QuoteRequest)` and `Delete(QuoteAuthorization)` both
/// drop the stored stamp and queue the local quote's stamp removal —
/// but only when the responder is the quoted author.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_quote_reject_and_revoke_update_local_records() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let remote_actor = "https://remote.test/users/eve";
    let quoted_uri = "https://remote.test/objects/rejected-quoted";

    // Materialize the remote target, quote it locally and seed the stamp
    // the remote author would have issued.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": quoted_uri,
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>quoted</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&env.state.ap.as_ref().unwrap().core, &act, &raw).await;
    let quoted_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri = $1")
        .bind(quoted_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&alice),
        Some(json!({"status": "quoting", "visibility": "public", "quote_id": quoted_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let quote_uri = body["uri"].as_str().unwrap().to_string();
    let quote_status_id = body["id"].as_str().unwrap().parse::<i64>().unwrap();
    let local_actor: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE username = 'alice' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let authorization_id = "https://remote.test/users/eve/quote_authorizations/reject-me";
    let auth_doc = json!({
        "id": authorization_id,
        "type": "QuoteAuthorization",
        "attributedTo": remote_actor,
        "interactingObject": quote_uri,
        "interactionTarget": quoted_uri,
    });
    let core = &env.state.ap.as_ref().unwrap().core;
    core.storage
        .store_quote_authorization(authorization_id, &auth_doc)
        .unwrap();
    sqlx::query("UPDATE statuses SET quote_authorization_uri = $1 WHERE id = $2")
        .bind(authorization_id)
        .bind(quote_status_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let impostor_reject = json!({
        "@context": PUBLIC,
        "id": "https://remote.test/users/mallory/activities/reject-quote",
        "type": "Reject",
        "actor": "https://remote.test/users/mallory",
        "object": {
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        },
    });
    assert!(process_inbox(&env, "alice", &impostor_reject).is_none());
    assert!(core
        .storage
        .get_quote_authorization(authorization_id)
        .unwrap()
        .is_some());

    let reject = json!({
        "@context": PUBLIC,
        "id": format!("{remote_actor}/activities/reject-quote"),
        "type": "Reject",
        "actor": remote_actor,
        "object": {
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        },
    });
    assert!(process_inbox(&env, "alice", &reject).is_none());
    assert!(core
        .storage
        .get_quote_authorization(authorization_id)
        .unwrap()
        .is_none());
    let removal_jobs: Vec<JobEnvelope> = queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::QuoteAuthorization && j.payload["remove"] == json!(true))
        .collect();
    assert_eq!(removal_jobs.len(), 1, "{removal_jobs:?}");
    interactions::quote::QuoteAuthorizationJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&env.state), &removal_jobs[0].payload)
        .await
        .unwrap();
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT quote_authorization_uri FROM statuses WHERE id = $1")
            .bind(quote_status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stamped, None);

    // The same lifecycle applies to a Delete naming a stored authorization.
    let delete_auth = "https://remote.test/users/eve/quote_authorizations/delete-me";
    let delete_doc = json!({
        "id": delete_auth,
        "type": "QuoteAuthorization",
        "attributedTo": remote_actor,
        // Embedded object references are legal JSON-LD; the revocation
        // path must resolve their ids exactly like the bare-URI shape.
        "interactingObject": {"id": quote_uri, "type": "Note"},
        "interactionTarget": quoted_uri,
    });
    core.storage
        .store_quote_authorization(delete_auth, &delete_doc)
        .unwrap();
    sqlx::query("UPDATE statuses SET quote_authorization_uri = $1 WHERE id = $2")
        .bind(delete_auth)
        .bind(quote_status_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // FEP-044f: because the quote post is local, Yonder forwards the
    // revocation to the audience that plausibly received the quote. Seed
    // one remote follower and one remote mention with distinct inboxes.
    let follower_actor = "https://followers.test/users/fred";
    let follower_inbox = "https://followers.test/inbox";
    core.storage
        .cache_remote_actor(
            follower_actor,
            &json!({
                "id": follower_actor,
                "type": "Person",
                "preferredUsername": "fred",
                "inbox": follower_inbox,
            }),
            None,
        )
        .unwrap();
    let mentioned_actor = "https://mentions.test/users/maria";
    let mentioned_inbox = "https://mentions.test/inbox";
    core.storage
        .cache_remote_actor(
            mentioned_actor,
            &json!({
                "id": mentioned_actor,
                "type": "Person",
                "preferredUsername": "maria",
                "inbox": mentioned_inbox,
            }),
            None,
        )
        .unwrap();
    let (alice_id, follower_id, mentioned_id): (i64, i64, i64) = sqlx::query_as(
        "SELECT              (SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL),              (SELECT id FROM accounts WHERE actor_id = $1),              (SELECT id FROM accounts WHERE actor_id = $2)",
    )
    .bind(follower_actor)
    .bind(mentioned_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(follower_id)
        .bind(alice_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2)")
        .bind(quote_status_id)
        .bind(mentioned_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let delete_id = format!("{remote_actor}/activities/delete-auth");
    let delete = json!({
        "@context": PUBLIC,
        "id": delete_id,
        "type": "Delete",
        "actor": remote_actor,
        "object": delete_auth,
    });
    // The HTTP inbox route records inbound activities before pubby's
    // processing; the direct helper bypasses that route, so seed the
    // dedupe row exactly as the route would.
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1, 'Delete', $2, $3, false) ON CONFLICT (activity_id) DO NOTHING",
    )
    .bind(&delete_id)
    .bind(remote_actor)
    .bind(&delete)
    .execute(&env.state.db)
    .await
    .unwrap();
    assert!(process_inbox(&env, "alice", &delete).is_none());
    assert!(core
        .storage
        .get_quote_authorization(delete_auth)
        .unwrap()
        .is_none());
    let removal_jobs: Vec<JobEnvelope> = queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::QuoteAuthorization && j.payload["remove"] == json!(true))
        .collect();
    assert_eq!(removal_jobs.len(), 2, "{removal_jobs:?}");

    // The verbatim remote Delete is queued for the quote's follower and
    // mention audiences, signed by the local quote author rather than by
    // the remote revocation actor (whose key Yonder does not own).
    let forwards: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT d.inbox_url, d.signer_actor_id          FROM deliveries d JOIN activities a ON a.id = d.activity_id          WHERE a.activity_id = $1 ORDER BY d.inbox_url",
    )
    .bind(&delete_id)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        forwards,
        vec![
            (follower_inbox.to_string(), Some(local_actor.clone())),
            (mentioned_inbox.to_string(), Some(local_actor.clone())),
        ]
    );
    let (stored_local, stored_actor): (bool, String) =
        sqlx::query_as("SELECT local, actor_id FROM activities WHERE activity_id = $1")
            .bind(&delete_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        !stored_local,
        "the forwarded payload remains an inbound activity"
    );
    assert_eq!(stored_actor, remote_actor);

    // Replaying the original Accept after the revocation must not
    // resurrect either the stored authorization or the status stamp.
    let approval_jobs_before = queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::QuoteAuthorization && j.payload["remove"] != json!(true))
        .count();
    let replayed_accept = json!({
        "@context": PUBLIC,
        "id": format!("{remote_actor}/activities/replayed-accept"),
        "type": "Accept",
        "actor": remote_actor,
        "object": {
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        },
        "result": delete_auth,
    });
    assert!(process_inbox(&env, "alice", &replayed_accept).is_none());
    assert!(core
        .storage
        .get_quote_authorization(delete_auth)
        .unwrap()
        .is_none());
    let approval_jobs_after = queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::QuoteAuthorization && j.payload["remove"] != json!(true))
        .count();
    assert_eq!(approval_jobs_after, approval_jobs_before);

    // The queued withdrawal removes the current stamp first. Queue order
    // normally does this on its own; running it explicitly puts the test
    // in the raced state the next paragraph exercises.
    let removal = removal_jobs
        .iter()
        .find(|j| j.payload["authorization_uri"] == json!(delete_auth))
        .expect("withdrawal job for the deleted authorization");
    interactions::quote::QuoteAuthorizationJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&env.state), &removal.payload)
        .await
        .unwrap();

    // Even if an approval job was already queued when the revocation
    // landed, running it late must not re-stamp the missing authorization.
    interactions::quote::QuoteAuthorizationJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(
            &job_ctx(&env.state),
            &json!({
                "status_id": quote_status_id,
                "authorization_uri": delete_auth,
                "quoted_uri": quoted_uri,
            }),
        )
        .await
        .unwrap();
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT quote_authorization_uri FROM statuses WHERE id = $1")
            .bind(quote_status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stamped, None);
}

/// FEP-044f approval round-trip: an `Accept(QuoteRequest)` carrying a
/// `QuoteAuthorization` result stamps the local quoting status and the
/// queued job publishes an `Update` with `quoteAuthorization` — the
/// field Mastodon needs to leave the quote pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_authorization_accept_stamps_and_publishes_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";
    let quoted_uri = "https://remote.test/objects/quoted";

    // Materialize the remote quoted post, then quote it locally.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": quoted_uri,
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>quoted</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    let quoted_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri = $1")
        .bind(quoted_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&alice),
        Some(json!({
            "status": "quoting",
            "visibility": "public",
            "quote_id": quoted_id,
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let quote_uri = body["uri"].as_str().unwrap().to_string();

    // The quoted author's Accept answers our QuoteRequest.
    let local_actor: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE username = 'alice' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // Another actor on the quoted object's host cannot approve the
    // author's post — the accepter must be the quoted author itself.
    let (evil_act, mut evil_raw) = activity(
        "Accept",
        "https://remote.test/users/mallory",
        json!({
            "id": format!("{remote_actor}#accepts/quote_requests/evil"),
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        }),
    );
    evil_raw["result"] = json!("https://remote.test/users/mallory/quote_authorizations/evil");
    let disp = interactions::inbound::handle(&core, &evil_act, &evil_raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::Handled));
    assert!(core
        .storage
        .get_quote_authorization("https://remote.test/users/mallory/quote_authorizations/evil")
        .unwrap()
        .is_none());
    assert!(queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .all(|j| j.kind != JobKind::QuoteAuthorization));

    // Even the genuine quoted author cannot choose an authorization id
    // inside Yonder's own namespace: accepting it would let a remote
    // server poison or tombstone this server's deterministic ids.
    let poisoned_id = format!("{local_actor}/quote_authorizations/poisoned");
    let (poison_act, mut poison_raw) = activity(
        "Accept",
        remote_actor,
        json!({
            "id": format!("{remote_actor}#accepts/quote_requests/poisoned"),
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        }),
    );
    poison_raw["result"] = json!(poisoned_id);
    let disp = interactions::inbound::handle(&core, &poison_act, &poison_raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::Handled));
    assert!(core
        .storage
        .get_quote_authorization(&poisoned_id)
        .unwrap()
        .is_none());
    assert!(queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .all(|j| j.kind != JobKind::QuoteAuthorization));

    let authorization_uri = "https://remote.test/users/eve/quote_authorizations/1";
    let (act, mut raw) = activity(
        "Accept",
        remote_actor,
        json!({
            "id": format!("{remote_actor}#accepts/quote_requests/1"),
            "type": "QuoteRequest",
            "actor": local_actor,
            "object": quoted_uri,
            "instrument": quote_uri,
        }),
    );
    raw["result"] = json!({
        "id": authorization_uri,
        "type": "QuoteAuthorization",
        "attributedTo": remote_actor,
    });
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::Handled));
    let stored_authorization = core
        .storage
        .get_quote_authorization(authorization_uri)
        .unwrap()
        .expect("valid authorization stored");
    assert_eq!(stored_authorization["attributedTo"], json!(remote_actor));

    // The Accept only queues the stamp+Update job — nothing is stamped
    // until the federation worker runs it.
    let jobs: Vec<JobEnvelope> = queued_jobs_on(&env, "publish")
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::QuoteAuthorization)
        .collect();
    assert_eq!(jobs.len(), 1, "one approval job, got {jobs:?}");
    assert_eq!(
        jobs[0].payload["status_id"],
        json!(body["id"].as_str().unwrap().parse::<i64>().unwrap())
    );
    assert_eq!(
        jobs[0].payload["authorization_uri"],
        json!(authorization_uri)
    );
    assert_eq!(jobs[0].payload["quoted_uri"], json!(quoted_uri));

    interactions::quote::QuoteAuthorizationJob::new(env.state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&env.state), &jobs[0].payload)
        .await
        .unwrap();

    let stamped: Option<String> =
        sqlx::query_scalar("SELECT quote_authorization_uri FROM statuses WHERE uri = $1")
            .bind(&quote_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stamped.as_deref(), Some(authorization_uri));

    let update: Value = sqlx::query_scalar(
        "SELECT object FROM activities WHERE local AND object->>'type' = 'Update' \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(update["object"]["id"], json!(quote_uri));
    assert_eq!(update["object"]["quoteUri"], json!(quoted_uri));
    assert_eq!(
        update["object"]["quoteAuthorization"],
        json!(authorization_uri)
    );
}

/// A ⇄ B quote cycle (remote posts quoting each other — the second
/// back-fills the first's pending `quote_uri`) must render with one
/// nesting level, not recurse without bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_cycle_renders_bounded() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    // A quotes B before B exists → pending quote_uri.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/a",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>a</p>",
            "quoteUri": "https://remote.test/objects/b",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    // B quotes A → resolves immediately; the backfill then links A → B.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/b",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>b</p>",
            "quoteUri": "https://remote.test/objects/a",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;

    let ctx = yonder::posts::PostContext::new(&env.state);
    let a = yonder::posts::load_by_uri(&ctx.db, "https://remote.test/objects/a")
        .await
        .unwrap()
        .unwrap();
    let entity = yonder::posts::entity::status_entity(&ctx, &a, None)
        .await
        .unwrap();
    assert_eq!(entity["quote"]["state"], "accepted");
    let inner = &entity["quote"]["quoted_status"];
    assert_eq!(inner["uri"], "https://remote.test/objects/b");
    // B's own quote metadata is present but its quoted_status is not
    // embedded — the cycle stops at one level.
    assert_eq!(inner["quote"]["state"], "accepted");
    assert!(inner["quote"]["quoted_status"].is_null());
}

/// A scheduled quote publishes with the full quote wiring — the
/// Pleroma `RE:` link and the target's counter (the scheduled path
/// shares the immediate path's quote tail).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_quote_publishes_with_wiring() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (id, _) = post(&env.app, &alice, "scheduled target", "public").await;
    let when = chrono::Utc::now() + chrono::Duration::hours(1);

    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "later quote", "quote_id": id, "scheduled_at": when.to_rfc3339()})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let sid: i64 = body["id"].as_str().unwrap().parse().unwrap();

    // Due now → the publish job runs the shared quote tail.
    sqlx::query(
        "UPDATE scheduled_statuses SET scheduled_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(sid)
    .execute(&env.state.db)
    .await
    .unwrap();
    yonder::posts::scheduled::ScheduledStatusPublishJob::new(env.state.ap.clone())
        .run(
            &JobContext {
                db: env.state.db.clone(),
                redis: env.state.redis.clone(),
                config: env.state.config().clone(),
                media: env.state.media.clone(),
            },
            &json!({"scheduled_status_id": sid}),
        )
        .await
        .unwrap();

    let (html, quotes): (Option<String>, i32) = sqlx::query_as(
        "SELECT s.content_html, t.quotes_count FROM statuses s \
         JOIN statuses t ON t.id = s.quote_of_id \
         WHERE s.content = 'later quote'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let html = html.unwrap();
    assert!(html.contains("RE:"), "{html}");
    assert_eq!(quotes, 1);
}

/// A remote-target favourite publishes a `Like` (recorded in
/// `favourites.activity_uri` + the `activities` ledger) and the
/// unfavourite publishes an `Undo` wrapping exactly that Like id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_favourite_undo_like_payload() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let bob = register(&env.app, "bob", "b@x.com").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";
    let target_uri = "https://remote.test/objects/likeable";

    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": target_uri,
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>remote likeable</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri = $1")
        .bind(target_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let like_uri: String = sqlx::query_scalar(
        "SELECT activity_uri FROM favourites \
         WHERE status_id = $1 AND activity_uri IS NOT NULL",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let stored: Value =
        sqlx::query_scalar("SELECT object FROM activities WHERE activity_id = $1 AND local")
            .bind(&like_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stored["type"], "Like");
    assert_eq!(stored["object"], target_uri);

    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/unfavourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let undos: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM activities WHERE local \
         AND object->>'type' = 'Undo' AND object->'object'->>'id' = $1",
    )
    .bind(&like_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(undos, 1);
}

/// `/favourites` pages with `limit` + `Link rel="next"`; following
/// the next cursor returns the remainder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favourites_list_pagination() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    for i in 0..3 {
        let (id, _) = post(&env.app, &alice, &format!("fav {i}"), "public").await;
        let (code, _) = request(
            &env.app,
            "POST",
            &format!("/api/v1/statuses/{id}/favourite"),
            Some(&bob),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
    }

    let resp = env
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/favourites?limit=2")
                .header("authorization", format!("Bearer {bob}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let link = resp
        .headers()
        .get("link")
        .expect("Link header")
        .to_str()
        .unwrap()
        .to_string();
    assert!(link.contains("rel=\"next\""), "{link}");
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body.as_array().unwrap().len(), 2);

    let next = link.split('<').nth(1).unwrap().split('>').next().unwrap();
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::get(next)
                .header("authorization", format!("Bearer {bob}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body.as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Pending-quote resolution — RemoteStatusFetch
// ---------------------------------------------------------------------------

fn job_ctx(state: &AppState) -> JobContext {
    JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    }
}

/// Every pending envelope on a queue (non-draining).
async fn queued_jobs_on(env: &Env, queue: &str) -> Vec<JobEnvelope> {
    let key = env.state.redis.key(&format!("queue:{queue}"));
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    reply
        .ids
        .iter()
        .filter_map(|e| e.map.get("job"))
        .filter_map(|v| {
            let body: String = redis::from_redis_value(v).unwrap();
            queue::decode(&body).ok()
        })
        .collect()
}

/// Every pending envelope on every queue (non-draining) — remote work
/// is spread across dedicated lanes, so callers filter by kind.
async fn queued_jobs(env: &Env) -> Vec<JobEnvelope> {
    let mut out = Vec::new();
    for queue_name in Queue::ALL {
        out.extend(queued_jobs_on(env, queue_name.as_str()).await);
    }
    out
}

/// A loopback AP origin serving one Note at `/objects/n1` — `id` and
/// `attributedTo` are same-origin so the doc passes the resolver's
/// trust rule. Returns the object URI and a hit counter.
async fn note_origin(content: &str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let object_uri = format!("http://{addr}/objects/n1");
    let doc = json!({
        "id": object_uri,
        "type": "Note",
        "attributedTo": format!("http://{addr}/users/eve"),
        "content": format!("<p>{content}</p>"),
        "to": [PUBLIC],
        "published": "2025-01-01T00:00:00Z",
    });
    let counted = hits.clone();
    let app = Router::new().route(
        "/objects/n1",
        axum::routing::get(move || {
            let counted = counted.clone();
            let doc = doc.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                axum::Json(doc)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (object_uri, hits)
}

/// A quote whose target we don't know stays pending at ingest, but a
/// `RemoteStatusFetch` job is enqueued — running it fetches the doc,
/// materializes it and back-fills the quoter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_quote_pending_target_fetches_and_links() {
    use std::sync::atomic::Ordering;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";
    let (quoted_uri, hits) = note_origin("the quoted post").await;

    // Ingest: unknown quoteUri → pending quote_uri + resolve job.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/quoter",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>quoting</p>",
            "quoteUri": quoted_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    let (qid, quri): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT quote_of_id, quote_uri FROM statuses \
         WHERE uri = 'https://remote.test/objects/quoter'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(qid, None);
    assert_eq!(quri.as_deref(), Some(quoted_uri.as_str()));
    let fetches: Vec<JobEnvelope> = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .collect();
    assert_eq!(fetches.len(), 1, "one resolve job, got {fetches:?}");
    assert_eq!(fetches[0].payload["uri"], json!(quoted_uri));

    // Run the job — the loopback doc materializes through the same
    // path as an inbound Create and the quoter links.
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({"uri": quoted_uri}))
        .await
        .unwrap();
    let qid: Option<i64> = sqlx::query_scalar(
        "SELECT quote_of_id FROM statuses \
         WHERE uri = 'https://remote.test/objects/quoter'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let qid = qid.expect("quote resolved");
    let (count, uri_match): (i32, bool) =
        sqlx::query_as("SELECT quotes_count, uri = $2 FROM statuses WHERE id = $1")
            .bind(qid)
            .bind(&quoted_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(count, 1);
    assert!(uri_match);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Settled markers dedupe: a re-run sees the materialized target
    // and a re-enqueue is suppressed — no second fetch, no new job.
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({"uri": quoted_uri}))
        .await
        .unwrap();
    remote::enqueue_quote_resolve(&core, &quoted_uri)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let fetches = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .count();
    assert_eq!(fetches, 1);
}

/// The self-heal and failure paths: reading a still-pending status
/// re-enqueues the resolve (rows ingested before the job existed);
/// `Gone`/suspended targets set a `fail` marker instead of refetching,
/// and a transport error propagates so the queue retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_quote_self_heal_and_failure_markers() {
    use std::sync::atomic::Ordering;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    // ── Gone: a 404 origin settles with a fail marker, no refetch ──
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let gone_app = Router::new().route(
        "/objects/gone",
        axum::routing::get(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                StatusCode::NOT_FOUND
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone_addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, gone_app).await.unwrap() });
    let gone_uri = format!("http://{gone_addr}/objects/gone");

    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({"uri": gone_uri}))
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(&job_ctx(&env.state), &json!({"uri": gone_uri}))
        .await
        .unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "fail marker suppresses refetch"
    );

    // ── Suspended domain: no fetch attempted at all ──
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('gone.example', 'suspend')")
        .execute(&env.state.db)
        .await
        .unwrap();
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(
            &job_ctx(&env.state),
            &json!({"uri": "https://gone.example/objects/x"}),
        )
        .await
        .unwrap();

    // ── Transport failure propagates for the queue's backoff ──
    let refused = remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(
            &job_ctx(&env.state),
            &json!({"uri": "http://127.0.0.1:9/objects/x"}),
        )
        .await;
    assert!(refused.is_err(), "closed port must surface for retry");

    // ── Self-heal: GET of a still-pending quoter re-enqueues ──
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/heal-me",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>heal me</p>",
            "quoteUri": "https://gone.example/objects/y",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    let status_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/heal-me'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    // Simulate the pre-job row: drop the ingest-time enqueue (remote
    // fetches ride `remote_status` now), its dedupe claim and its
    // marker — a held claim would suppress the self-heal enqueue.
    let key = env.state.redis.key("queue:remote_status");
    let mut conn = env.state.redis.conn().await.unwrap();
    let _: i64 = conn.del(&key).await.unwrap();
    let mut cursor = conn
        .scan_match::<_, String>(env.state.redis.key("jobs:dedupe:*"))
        .await
        .unwrap();
    let mut doomed = Vec::new();
    while let Some(k) = cursor.next_item().await {
        doomed.push(k);
    }
    drop(cursor);
    if !doomed.is_empty() {
        let _: usize = conn.del(&doomed).await.unwrap();
    }
    let cache = yonder::cache::RedisCache::new(env.state.redis.clone());
    let _ = cache.delete_pattern("statusfetch:*").await;

    let (code, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let enqueued = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .count();
    assert_eq!(enqueued, 1, "the read self-heals the pending quote");
}

/// A loopback AP origin serving a PeerTube-shaped `Video` doc at
/// `/videos/watch/v1`: the playable source lives in `url` Links (HLS,
/// no `attachment`), the poster in `icon` renditions. Returns the
/// object URI, the actor URL, and a hit counter.
async fn video_origin() -> (
    String,
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::AtomicUsize;
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let object_uri = format!("http://{addr}/videos/watch/v1");
    let actor = format!("http://{addr}/users/eve");
    let doc = json!({
        "id": object_uri,
        "type": "Video",
        "name": "vid title",
        "attributedTo": actor,
        "content": "<p>a video</p>",
        "url": [
            {"type": "Link", "href": format!("http://{addr}/w/short"),
             "mediaType": "text/html"},
            {"type": "Link",
             "href": format!("http://{addr}/hls/master.m3u8"),
             "mediaType": "application/x-mpegURL"},
        ],
        "icon": [
            {"type": "Image", "mediaType": "image/jpeg",
             "url": format!("http://{addr}/thumb/s.jpg"),
             "width": 280, "height": 157},
            {"type": "Image", "mediaType": "image/jpeg",
             "url": format!("http://{addr}/thumb/l.jpg"),
             "width": 1280, "height": 720},
        ],
        "to": [PUBLIC],
        "published": "2025-01-01T00:00:00Z",
    });
    let counted = hits.clone();
    let app = Router::new().route(
        "/videos/watch/v1",
        axum::routing::get(move || {
            let counted = counted.clone();
            let doc = doc.clone();
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(doc)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (object_uri, actor, hits)
}

/// A remote `Video` row materialized before `url`-Link synthesis
/// (`object_type` NULL, zero media) self-heals on read: `GET`
/// enqueues a `refresh` `RemoteStatusFetch`, the job re-fetches and
/// lands the playable attachment + poster + `object_type`. A
/// `Note`-typed remote row never triggers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_video_media_self_heal() {
    use std::sync::atomic::Ordering;
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let (video_uri, actor, hits) = video_origin().await;

    // Ingest a Video whose doc carries no playable link — the
    // pre-synthesis outcome: a row with zero media.
    let (act, raw) = activity(
        "Create",
        &actor,
        json!({
            "id": video_uri,
            "type": "Video",
            "attributedTo": actor,
            "name": "vid title",
            "content": "<p>a video</p>",
            "url": format!("http://{video_uri}/w/short"),
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    // Simulate the pre-migration row: `object_type` was unknown then.
    sqlx::query("UPDATE statuses SET object_type = NULL WHERE uri = $1")
        .bind(&video_uri)
        .execute(&env.state.db)
        .await
        .unwrap();
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri = $1")
        .bind(&video_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let media: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_attachments WHERE status_id = $1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(media, 0);

    // The read self-heals: one refresh job for the status URI.
    let (code, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let fetches: Vec<JobEnvelope> = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .collect();
    assert_eq!(fetches.len(), 1, "one refresh job, got {fetches:?}");
    assert_eq!(fetches[0].payload["uri"], json!(video_uri));
    assert_eq!(fetches[0].payload["refresh"], json!(true));

    // The refresh re-fetches despite the row existing (the `refresh`
    // flag skips the already-materialized shortcut) and lands media.
    remote::RemoteStatusFetchJob::new(env.state.ap.clone())
        .run(
            &job_ctx(&env.state),
            &json!({"uri": video_uri, "refresh": true}),
        )
        .await
        .unwrap();
    let (kind, remote_url, preview, object_type): (String, String, String, String) =
        sqlx::query_as(
            "SELECT m.type, m.remote_url, m.preview_remote_url, s.object_type \
         FROM media_attachments m JOIN statuses s ON s.id = m.status_id \
         WHERE m.status_id = $1",
        )
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(kind, "video");
    assert!(remote_url.ends_with("/hls/master.m3u8"));
    assert!(preview.ends_with("/thumb/l.jpg"));
    assert_eq!(object_type, "Video");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The media marker suppresses repeat enqueues on re-read.
    let (code, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let fetches = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .count();
    assert_eq!(fetches, 1, "media marker dedupes repeat views");

    // A remote `Note` with no media — `object_type` populated at
    // ingest — never triggers the refresh gate.
    let (act, raw) = activity(
        "Create",
        &actor,
        json!({
            "id": format!("{actor}/objects/note-no-media"),
            "type": "Note",
            "attributedTo": actor,
            "content": "<p>just text</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    remote::handle(&core, &act, &raw).await;
    let note_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = format('%s/objects/note-no-media', $1)",
    )
    .bind(&actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (code, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{note_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let refreshes = queued_jobs(&env)
        .await
        .into_iter()
        .filter(|j| j.kind == JobKind::RemoteStatusFetch)
        .filter(|j| j.payload["refresh"] == json!(true))
        .count();
    assert_eq!(refreshes, 1, "a media-less Note never self-heals");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quotes_list_filters_by_viewer() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (id, _) = post(&env.app, &alice, "quote target", "public").await;
    let path = format!("/api/v1/statuses/{id}/quotes");

    // A public quote — visible to everyone, anonymous included.
    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "public quote", "quote_id": id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let public_quote = body["id"].as_str().unwrap().to_string();

    // A followers-only quote — only bob's followers see it, even on a
    // public target.
    let (code, body) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&bob),
        Some(json!({"status": "private quote", "quote_id": id, "visibility": "private"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let private_quote = body["id"].as_str().unwrap().to_string();

    // carol follows bob — she sees both quotes, newest first.
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'bob' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/follow"),
        Some(&carol),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    let listed = |body: &Value| -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect()
    };

    // Anonymous: the public quote only.
    let (code, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(listed(&body), [public_quote.as_str()]);

    // The target's author doesn't follow bob — same view as anonymous.
    let (code, body) = request(&env.app, "GET", &path, Some(&alice), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(listed(&body), [public_quote.as_str()]);

    // The follower sees both, newest first.
    let (code, body) = request(&env.app, "GET", &path, Some(&carol), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        listed(&body),
        [private_quote.as_str(), public_quote.as_str()]
    );

    // Quotes of a target the viewer can't see are 404, not an empty list.
    let (hidden, _) = post(&env.app, &alice, "secret", "private").await;
    let (code, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{hidden}/quotes"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// Regression: a viewer's direct block and per-user domain block hide
/// blocked accounts from `favourited_by` / `reblogged_by`, while shared
/// rows stay intact and anonymous viewers are unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interaction_lists_respect_viewer_blocks() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let bob = register(&env.app, "bob", "b@x.com").await;
    let (status_id, _) = post(&env.app, &alice, "hi", "public").await;
    let status_id: i64 = status_id.parse().unwrap();
    let db = &env.state.db;

    let (code, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'bob' AND domain IS NULL")
            .fetch_one(db)
            .await
            .unwrap();
    let ned_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (username, domain, actor_id) \
         VALUES ('ned', 'ned.example', 'https://ned.example/users/ned') RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1, $2)")
        .bind(ned_id)
        .bind(status_id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, visibility, \
             local, reblog_of_id, uri, url, created_at) \
         VALUES (timestamp_id('statuses', now()), $1, '', '', 'text/plain', 'public', false, $2, \
                 'https://ned.example/activities/boost-1', '', now())",
    )
    .bind(ned_id)
    .bind(status_id)
    .execute(db)
    .await
    .unwrap();

    let accts = |body: &Value| -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|a| a["acct"].as_str().unwrap().to_string())
            .collect()
    };
    let fav = format!("/api/v1/statuses/{status_id}/favourited_by");
    let boo = format!("/api/v1/statuses/{status_id}/reblogged_by");

    let (_, body) = request(&env.app, "GET", &fav, Some(&alice), None).await;
    assert_eq!(accts(&body).len(), 2, "{body}");
    let (_, body) = request(&env.app, "GET", &boo, Some(&alice), None).await;
    assert_eq!(accts(&body), vec!["ned@ned.example".to_string()]);

    request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{bob_id}/block"),
        Some(&alice),
        None,
    )
    .await;
    sqlx::query("INSERT INTO account_domain_blocks (account_id, domain) VALUES ((SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL), 'ned.example')")
        .execute(db)
        .await
        .unwrap();

    let (_, body) = request(&env.app, "GET", &fav, Some(&alice), None).await;
    assert!(
        accts(&body).is_empty(),
        "blocked likers must be hidden: {body}"
    );
    let (_, body) = request(&env.app, "GET", &boo, Some(&alice), None).await;
    assert!(
        accts(&body).is_empty(),
        "domain-blocked boosters must be hidden: {body}"
    );

    let (_, body) = request(&env.app, "GET", &fav, None, None).await;
    assert_eq!(
        accts(&body).len(),
        2,
        "anonymous view is unaffected: {body}"
    );

    let likes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM favourites WHERE status_id = $1")
        .bind(status_id)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(likes, 2, "shared rows must not be deleted");
}

/// Regression: inbound Like/Announce/EmojiReact from an actor the
/// target's author blocked — directly or through a per-user domain
/// block — drop before any row or counter moves. An unblocked actor
/// on another domain still lands, proving the gate is selective.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_interactions_respect_author_blocks() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (id, uri) = post(&env.app, &alice, "federate me", "public").await;
    let status_id: i64 = id.parse().unwrap();
    let db = &env.state.db;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let alice_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL")
            .fetch_one(db)
            .await
            .unwrap();

    // eve: domain-blocked instance. kim: direct-blocked account.
    // fay: unblocked control on a third domain.
    let actors = [
        ("https://remote.test/users/eve", "remote.test", "eve"),
        ("https://other.test/users/kim", "other.test", "kim"),
        ("https://fine.test/users/fay", "fine.test", "fay"),
    ];
    for (actor, domain, name) in actors {
        sqlx::query(
            "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
             VALUES ($1, $2, $3, $3, $4)",
        )
        .bind(domain)
        .bind(name)
        .bind(actor)
        .bind(format!("https://{domain}/inbox"))
        .execute(db)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO account_domain_blocks (account_id, domain) VALUES ($1, 'remote.test')",
    )
    .bind(alice_id)
    .execute(db)
    .await
    .unwrap();
    let kim_id: i64 = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE actor_id = 'https://other.test/users/kim'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{kim_id}/block"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    for actor in [actors[0].0, actors[1].0] {
        let (act, raw) = activity("Like", actor, json!(uri));
        interactions::inbound::handle(&core, &act, &raw).unwrap();
        let (act, raw) = activity("Dislike", actor, json!(uri));
        interactions::inbound::handle(&core, &act, &raw).unwrap();
        let (act, raw) = activity("Announce", actor, json!(uri));
        interactions::inbound::handle(&core, &act, &raw).unwrap();
        let (act, mut raw) = activity("EmojiReact", actor, json!(uri));
        raw["content"] = json!("🎉");
        interactions::inbound::handle(&core, &act, &raw).unwrap();
    }

    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id = $1) + \
                (SELECT count(*) FROM downvotes WHERE status_id = $1) + \
                (SELECT count(*) FROM emoji_reactions WHERE status_id = $1) + \
                (SELECT count(*) FROM statuses WHERE reblog_of_id = $1)",
    )
    .bind(status_id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(count, 0, "blocked inbound interactions must not land");
    let favourites: i32 = sqlx::query_scalar("SELECT favourites_count FROM statuses WHERE id = $1")
        .bind(status_id)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(favourites, 0);

    // Control: an actor on an unblocked domain still lands a Like.
    let (act, raw) = activity("Like", actors[2].0, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let favourites: i32 = sqlx::query_scalar("SELECT favourites_count FROM statuses WHERE id = $1")
        .bind(status_id)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(favourites, 1);
}

/// Regression: a viewer's blocks hide the author's statuses on direct
/// fetch and inside nested reblog originals, filter followers /
/// follow-request / reaction / notification listings — while shared
/// rows stay intact and unaffected viewers are unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_blocks_hide_authors_everywhere() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let _bob = register(&env.app, "bob", "b@x.com").await;
    let carol = register(&env.app, "carol", "c@x.com").await;
    let (alice_post, _) = post(&env.app, &alice, "my post", "public").await;
    let alice_post_id: i64 = alice_post.parse().unwrap();
    let db = &env.state.db;
    let alice_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL")
            .fetch_one(db)
            .await
            .unwrap();
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username = 'bob' AND domain IS NULL")
            .fetch_one(db)
            .await
            .unwrap();

    // Remote author ned@ned.example with a public status.
    let ned_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('ned.example', 'ned', 'https://ned.example/users/ned', \
                 'https://ned.example/users/ned', 'https://ned.example/inbox') RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let ned_status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, visibility, \
             local, reblog_of_id, uri, url, created_at) \
         VALUES (timestamp_id('statuses', now()), $1, 'ned post', '<p>ned post</p>', \
                 'text/plain', 'public', false, NULL, \
                 'https://ned.example/notes/1', '', now()) RETURNING id",
    )
    .bind(ned_id)
    .fetch_one(db)
    .await
    .unwrap();

    // alice boosts ned's status — the boost wraps the remote original.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{ned_status_id}/reblog"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let boost_id = body["id"].as_str().unwrap().to_string();

    // Followers/follow-requests/reactions/notifications fixtures.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2), ($3, $2)")
        .bind(bob_id)
        .bind(alice_id)
        .bind(ned_id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO follow_requests (account_id, target_account_id) VALUES ($1, $2)")
        .bind(ned_id)
        .bind(alice_id)
        .execute(db)
        .await
        .unwrap();
    for reactor in [bob_id, ned_id] {
        sqlx::query(
            "INSERT INTO emoji_reactions (account_id, status_id, emoji) VALUES ($1, $2, '👍')",
        )
        .bind(reactor)
        .bind(alice_post_id)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO notifications (account_id, from_account_id, type, status_id) \
             VALUES ($1, $2, 'favourite', $3)",
        )
        .bind(alice_id)
        .bind(reactor)
        .bind(alice_post_id)
        .execute(db)
        .await
        .unwrap();
    }

    let accts = |body: &Value| -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|a| a["acct"].as_str().unwrap().to_string())
            .collect()
    };
    let status_path = format!("/api/v1/statuses/{ned_status_id}");
    let boost_path = format!("/api/v1/statuses/{boost_id}");
    let followers_path = format!("/api/v1/accounts/{alice_id}/followers");
    let requests_path = "/api/v1/follow_requests".to_string();
    let reactions_path = format!("/api/v1/pleroma/statuses/{alice_post_id}/reactions");
    let notifications_path = "/api/v1/notifications".to_string();

    // ── Before any block: everything visible ──
    let (code, _) = request(&env.app, "GET", &status_path, Some(&alice), None).await;
    assert_eq!(code, StatusCode::OK);
    let (_, body) = request(&env.app, "GET", &boost_path, Some(&alice), None).await;
    assert!(body["reblog"].is_object(), "{body}");
    let (_, body) = request(&env.app, "GET", &followers_path, Some(&alice), None).await;
    assert_eq!(accts(&body).len(), 2, "{body}");
    let (_, body) = request(&env.app, "GET", &requests_path, Some(&alice), None).await;
    assert_eq!(accts(&body), vec!["ned@ned.example".to_string()]);
    let (_, body) = request(&env.app, "GET", &reactions_path, Some(&alice), None).await;
    assert_eq!(body[0]["accounts"].as_array().unwrap().len(), 2, "{body}");
    let (_, body) = request(&env.app, "GET", &notifications_path, Some(&alice), None).await;
    assert_eq!(body.as_array().unwrap().len(), 2, "{body}");

    // ── alice blocks bob and domain-blocks ned.example ──
    sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
        .bind(alice_id)
        .bind(bob_id)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO account_domain_blocks (account_id, domain) VALUES ($1, 'ned.example')",
    )
    .bind(alice_id)
    .execute(db)
    .await
    .unwrap();

    // Direct fetch of the blocked author's status 404s for alice but
    // stays public for everyone else.
    let (code, _) = request(&env.app, "GET", &status_path, Some(&alice), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = request(&env.app, "GET", &status_path, Some(&carol), None).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = request(&env.app, "GET", &status_path, None, None).await;
    assert_eq!(code, StatusCode::OK);

    // The boost wrapper (alice's own) still renders for alice, but the
    // blocked original inside it is suppressed; carol sees it whole.
    let (_, body) = request(&env.app, "GET", &boost_path, Some(&alice), None).await;
    assert!(body["reblog"].is_null(), "{body}");
    assert_eq!(body["yonder"]["reblog_target_missing"], true, "{body}");
    let (_, body) = request(&env.app, "GET", &boost_path, Some(&carol), None).await;
    assert!(body["reblog"].is_object(), "{body}");
    assert!(
        body["yonder"].get("reblog_target_missing").is_none(),
        "{body}"
    );

    // Listings filter per viewer; anonymous is unaffected.
    let (_, body) = request(&env.app, "GET", &followers_path, Some(&alice), None).await;
    assert!(accts(&body).is_empty(), "{body}");
    let (_, body) = request(&env.app, "GET", &followers_path, None, None).await;
    assert_eq!(accts(&body).len(), 2, "{body}");
    let (_, body) = request(&env.app, "GET", &requests_path, Some(&alice), None).await;
    assert!(accts(&body).is_empty(), "{body}");
    let (_, body) = request(&env.app, "GET", &reactions_path, Some(&alice), None).await;
    assert!(body[0]["accounts"].as_array().unwrap().is_empty(), "{body}");
    let (_, body) = request(&env.app, "GET", &reactions_path, Some(&carol), None).await;
    assert_eq!(body[0]["accounts"].as_array().unwrap().len(), 2, "{body}");
    let (_, body) = request(&env.app, "GET", &notifications_path, Some(&alice), None).await;
    assert!(body.as_array().unwrap().is_empty(), "{body}");
    let (_, body) = request(
        &env.app,
        "GET",
        "/api/v1/notifications/unread_count",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(body["count"], 0, "{body}");

    // Shared rows are untouched — the block only shapes the viewer.
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM follows WHERE target_account_id = $1) + \
                (SELECT count(*) FROM follow_requests WHERE target_account_id = $1) + \
                (SELECT count(*) FROM emoji_reactions WHERE status_id = $2) + \
                (SELECT count(*) FROM notifications WHERE account_id = $1)",
    )
    .bind(alice_id)
    .bind(alice_post_id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(rows, 7, "shared rows must not be deleted");
}

/// Section 14: group statuses accept one vote per user. Downvoting an
/// upvoted status swaps the rows in one transaction, the entity exposes
/// the derived score and `my_vote`, and explicit unvote is idempotent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_downvote_roundtrip_and_vote_switching() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner", "owner@x.com").await;
    let voter = register(&env.app, "voter", "voter@x.com").await;
    let group = create_group(&env.app, &owner, "votes").await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let (code, posted) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&owner),
        Some(json!({"status": "vote target", "group_id": group_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{posted}");
    let id = posted["id"].as_str().unwrap();
    let status_id: i64 = id.parse().unwrap();

    // A plain status has no downvote control or score extension.
    let (plain_id, _) = post(&env.app, &owner, "plain", "public").await;
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{plain_id}/downvote"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{plain_id}"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["yonder"].get("votes").is_none(), "{body}");

    // Upvote first; downvoting must replace it rather than double-count.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/favourite"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["votes"]["my_vote"], 1);
    assert_eq!(body["yonder"]["votes"]["score"], 1);

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{id}/downvote"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["favourites_count"], 0);
    assert_eq!(
        body["yonder"]["votes"],
        json!({"up":0,"down":1,"score":-1,"my_vote":-1})
    );
    let (likes, dislikes): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id=$1), \
                (SELECT count(*) FROM downvotes WHERE status_id=$1)",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!((likes, dislikes), (0, 1));

    // Repeat downvote is a replay, not a second row or activity edge.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{id}/downvote"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["votes"]["down"], 1);

    // The reverse switch likewise removes the downvote.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{id}/favourite"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        body["yonder"]["votes"],
        json!({"up":1,"down":0,"score":1,"my_vote":1})
    );
    let (likes, dislikes): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id=$1), \
                (SELECT count(*) FROM downvotes WHERE status_id=$1)",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!((likes, dislikes), (1, 0));

    // Downvote once more, then explicit un-vote twice.
    request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{id}/downvote"),
        Some(&voter),
        None,
    )
    .await;
    for _ in 0..2 {
        let (code, body) = request(
            &env.app,
            "DELETE",
            &format!("/api/v1/yonder/statuses/{id}/downvote"),
            Some(&voter),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(
            body["yonder"]["votes"],
            json!({"up":0,"down":0,"score":0,"my_vote":0})
        );
    }

    // Concurrent opposite votes are serialized per voter/status. The row
    // unique constraints live in separate tables, so without that lock a
    // racing pair could otherwise leave both a Like and a Dislike.
    let favourite_path = format!("/api/v1/statuses/{id}/favourite");
    let downvote_path = format!("/api/v1/yonder/statuses/{id}/downvote");
    let favourite = request(&env.app, "POST", &favourite_path, Some(&voter), None);
    let downvote = request(&env.app, "POST", &downvote_path, Some(&voter), None);
    let ((fav_code, fav_body), (down_code, down_body)) = tokio::join!(favourite, downvote);
    assert_eq!(fav_code, StatusCode::OK, "{fav_body}");
    assert_eq!(down_code, StatusCode::OK, "{down_body}");
    let (likes, dislikes): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id=$1), \
                (SELECT count(*) FROM downvotes WHERE status_id=$1)",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        likes + dislikes,
        1,
        "concurrent votes must leave exactly one row"
    );
}

/// Section 14 policy gates: `disabled` always rejects, remote-style
/// `local` is satisfiable for a local group, and `subscribed` requires
/// the viewer's follow row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_downvote_policy_gates() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner", "owner@x.com").await;
    let voter = register(&env.app, "voter", "voter@x.com").await;
    let group = create_group(&env.app, &owner, "policy").await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let (code, posted) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&owner),
        Some(json!({"status": "policy target", "group_id": group_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{posted}");
    let id = posted["id"].as_str().unwrap();

    for policy in ["disabled", "subscribed"] {
        sqlx::query("UPDATE groups SET downvote_policy=$2 WHERE account_id=$1")
            .bind(group_id)
            .bind(policy)
            .execute(&env.state.db)
            .await
            .unwrap();
        let (code, body) = request(
            &env.app,
            "POST",
            &format!("/api/v1/yonder/statuses/{id}/downvote"),
            Some(&voter),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{policy}: {body}");
        let (code, body) = request(
            &env.app,
            "GET",
            &format!("/api/v1/statuses/{id}"),
            Some(&voter),
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(body["yonder"].get("votes").is_none(), "{policy}: {body}");
    }

    let voter_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username='voter' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(voter_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{id}/downvote"),
        Some(&voter),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["votes"]["my_vote"], -1);
}

/// An `audience` group claim is only author-supplied evidence. Until the
/// group verifies it through `local`/`announce`, it must not enable
/// downvotes, render vote controls, or enrol the claimed group inbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_audience_group_claim_does_not_enable_votes_or_delivery() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username='bob' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let author = "https://mastodon.example/users/eve";
    let group_actor = "https://lemmy.example/c/claimed";
    let object = "https://mastodon.example/objects/audience-claim";
    insert_remote_actor(
        &env.state.db,
        "mastodon.example",
        "eve",
        author,
        "Person",
        json!({}),
    )
    .await;
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "claimed",
        group_actor,
        "Group",
        json!({"postDownvotes": "all", "commentDownvotes": "all"}),
    )
    .await;
    let (act, raw) = activity(
        "Create",
        author,
        json!({
            "id": object,
            "type": "Note",
            "attributedTo": author,
            "content": "<p>audience claim</p>",
            "to": [PUBLIC],
            "audience": group_actor,
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'audience') \
         ON CONFLICT (status_id) DO UPDATE SET group_id=EXCLUDED.group_id, source='audience'",
    )
    .bind(status_id)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{status_id}/downvote"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["yonder"].get("votes").is_none(), "{body}");
    assert_eq!(body["yonder"]["group"]["acct"], "claimed@lemmy.example");
    assert_eq!(body["yonder"]["group"]["is_local"], false);

    // Ordinary favourites still work on the remote object, but the
    // unverified claim neither addresses the activity to the group nor
    // explicitly enrols the group inbox.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let like_uri: String = sqlx::query_scalar(
        "SELECT activity_uri FROM favourites WHERE account_id=$1 AND status_id=$2",
    )
    .bind(bob_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let like: Value = sqlx::query_scalar("SELECT object FROM activities WHERE activity_id=$1")
        .bind(&like_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(like.get("audience").is_none(), "{like}");
    assert!(
        !like["cc"].as_array().unwrap().contains(&json!(group_actor)),
        "{like}"
    );
    let group_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.activity_id=$1 AND d.inbox_url LIKE '%lemmy.example%'",
    )
    .bind(&like_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(group_deliveries, 0);
}

/// Inbound remote voters are subject to a verified local community's
/// downvote policy: `disabled`/`local` reject them, while `subscribed`
/// requires their follow of the group account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_dislike_enforces_local_group_policy() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner", "owner@x.com").await;
    let group = create_group(&env.app, &owner, "inboundpolicy").await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let (code, posted) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&owner),
        Some(json!({"status": "inbound policy target", "group_id": group_id})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{posted}");
    let status_id: i64 = posted["id"].as_str().unwrap().parse().unwrap();
    let uri = posted["uri"].as_str().unwrap().to_string();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    for policy in ["disabled", "local", "subscribed"] {
        sqlx::query("UPDATE groups SET downvote_policy=$2 WHERE account_id=$1")
            .bind(group_id)
            .bind(policy)
            .execute(&env.state.db)
            .await
            .unwrap();
        let (act, raw) = activity("Dislike", remote_actor, json!(uri));
        interactions::inbound::handle(&core, &act, &raw).unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM downvotes WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert_eq!(count, 0, "{policy} must reject an unqualified remote vote");
    }

    let actor_id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id=$1")
        .bind(remote_actor)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(actor_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (act, raw) = activity("Dislike", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM downvotes WHERE status_id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 1, "subscribed remote voter must be accepted");
}

/// Section 14 inbound: a verified remote `Dislike` inserts exactly one
/// row, replaces a prior Like, `Undo{Dislike}` retracts it, and no
/// favourite-style notification side effect is produced here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_dislike_roundtrip_and_vote_replacement() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (id, uri) = post(&env.app, &alice, "dislike me", "public").await;
    let status_id: i64 = id.parse().unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/eve";

    let (act, raw) = activity("Like", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let (act, raw) = activity("Dislike", remote_actor, json!(uri));
    let disp = interactions::inbound::handle(&core, &act, &raw).unwrap();
    assert!(matches!(disp, pubby_sdk::ActivityDisposition::PassThrough));
    let (likes, dislikes, fav_count, down_count): (i64, i64, i32, i32) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id=$1), \
                (SELECT count(*) FROM downvotes WHERE status_id=$1), \
                (SELECT favourites_count FROM statuses WHERE id=$1), \
                (SELECT downvotes_count FROM statuses WHERE id=$1)",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!((likes, dislikes, fav_count, down_count), (0, 1, 0, 1));

    // Replay is idempotent; a Like afterwards replaces the Dislike even
    // without a prior Undo (Lemmy's replacement semantics).
    let (act, raw) = activity("Dislike", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let (act, raw) = activity("Like", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let (likes, dislikes): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM favourites WHERE status_id=$1), \
                (SELECT count(*) FROM downvotes WHERE status_id=$1)",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!((likes, dislikes), (1, 0));

    // Explicit Undo{Dislike} is a no-op after the replacement but must
    // not error; re-cast and undo for the row-removal path.
    let dislike =
        pubby_sdk::build_dislike_activity(remote_actor, &uri, None, None, None, None, None);
    let (act, raw) = activity("Undo", remote_actor, dislike.clone());
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let (act, raw) = activity("Dislike", remote_actor, json!(uri));
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let (act, raw) = activity("Undo", remote_actor, dislike);
    interactions::inbound::handle(&core, &act, &raw).unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM downvotes WHERE status_id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

/// Section 14 federation ordering: the new vote uses the normal full
/// fan-out, while a switch's `Undo` is selectively suppressed for the
/// group and for recipients whose NodeInfo software replaces votes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_vote_switch_selectively_federates_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username='bob' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let author = "https://mastodon.example/users/eve";
    let group_actor = "https://lemmy.example/c/rust";
    let object = "https://mastodon.example/objects/1";

    insert_remote_actor(
        &env.state.db,
        "mastodon.example",
        "eve",
        author,
        "Person",
        json!({}),
    )
    .await;
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "rust",
        group_actor,
        "Group",
        json!({"postDownvotes": "all", "commentDownvotes": "all"}),
    )
    .await;
    for (domain, name) in [
        ("mastodon.example", "fan"),
        ("piefed.example", "pie"),
        ("unknown.example", "unknown"),
    ] {
        let actor = format!("https://{domain}/users/{name}");
        let account_id =
            insert_remote_actor(&env.state.db, domain, name, &actor, "Person", json!({})).await;
        sqlx::query(
            "INSERT INTO follows (account_id, target_account_id, inbox, shared_inbox) \
             VALUES ($1,$2,$3,$4)",
        )
        .bind(account_id)
        .bind(bob_id)
        .bind(format!("{actor}/inbox"))
        .bind(format!("https://{domain}/inbox"))
        .execute(&env.state.db)
        .await
        .unwrap();
    }
    // Seed the recipient-software cache so the selective-undo classifier
    // is deterministic and no test depends on external HTTP.
    let cache = yonder::cache::RedisCache::new(env.state.redis.clone());
    for (host, software) in [
        ("mastodon.example", "mastodon"),
        ("piefed.example", "piefed"),
        ("lemmy.example", "lemmy"),
    ] {
        cache
            .set(
                &format!("nodeinfo:software:{host}"),
                &json!({"s": software}),
                std::time::Duration::from_secs(3600),
            )
            .await
            .unwrap();
    }
    // A completed but negative/unknown NodeInfo classification is not
    // proof that the host lacks Lemmy-style replacement semantics.
    cache
        .set(
            "nodeinfo:software:unknown.example",
            &json!({"s": null}),
            std::time::Duration::from_secs(3600),
        )
        .await
        .unwrap();

    let (act, raw) = activity(
        "Create",
        author,
        json!({
            "id": object,
            "type": "Note",
            "attributedTo": author,
            "content": "<p>remote vote target</p>",
            "to": [PUBLIC],
            "audience": group_actor,
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'announce') \
         ON CONFLICT (status_id) DO UPDATE SET group_id=EXCLUDED.group_id, source='announce'",
    )
    .bind(status_id)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    // Snapshot-backed display counts move with local vote edges: the
    // snapshot necessarily predates the vote, and the next authoritative
    // refresh replaces this estimate.
    sqlx::query(
        "UPDATE statuses SET remote_likes_count=5, remote_downvotes_count=2,              remote_counts_fetched_at=now() WHERE id=$1",
    )
    .bind(status_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    // Upvote first: full fan-out, group in `cc` and `audience`.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/favourite"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        body["yonder"]["votes"],
        json!({"up":6,"down":2,"score":4,"my_vote":1})
    );
    assert_eq!(body["yonder"]["votes"]["up"], body["favourites_count"]);
    let like_uri: String = sqlx::query_scalar(
        "SELECT activity_uri FROM favourites WHERE account_id=$1 AND status_id=$2",
    )
    .bind(bob_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let like: Value = sqlx::query_scalar("SELECT object FROM activities WHERE activity_id=$1")
        .bind(&like_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(like["type"], "Like");
    assert_eq!(like["audience"], json!(group_actor));
    assert!(like["cc"].as_array().unwrap().contains(&json!(group_actor)));

    // Switch to downvote. The Dislike is full fan-out; Undo{Like} is not.
    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{status_id}/downvote"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        body["yonder"]["votes"],
        json!({"up":5,"down":3,"score":2,"my_vote":-1})
    );
    let dislike_uri: String = sqlx::query_scalar(
        "SELECT activity_uri FROM downvotes WHERE account_id=$1 AND status_id=$2",
    )
    .bind(bob_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let dislike: Value = sqlx::query_scalar("SELECT object FROM activities WHERE activity_id=$1")
        .bind(&dislike_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(dislike["type"], "Dislike");
    assert_eq!(dislike["audience"], json!(group_actor));

    let undo_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.activity_id, d.inbox_url FROM deliveries d \
         JOIN activities a ON a.id=d.activity_id \
         WHERE a.object->>'type'='Undo' AND a.object->'object'->>'id'=$1",
    )
    .bind(&like_uri)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(
        !undo_rows.is_empty(),
        "selective Undo{{Like}} was not stored/delivered"
    );
    let undo_inboxes: Vec<&str> = undo_rows.iter().map(|(_, inbox)| inbox.as_str()).collect();
    assert!(
        undo_inboxes
            .iter()
            .any(|inbox| inbox.contains("mastodon.example")),
        "non-replacing recipients must receive Undo: {undo_inboxes:?}"
    );
    assert!(
        !undo_inboxes
            .iter()
            .any(|inbox| inbox.contains("lemmy.example")),
        "the group host must never receive a switch Undo: {undo_inboxes:?}"
    );
    assert!(
        !undo_inboxes
            .iter()
            .any(|inbox| inbox.contains("piefed.example")),
        "replacement-semantics software must not receive a switch Undo: {undo_inboxes:?}"
    );
    assert!(
        !undo_inboxes
            .iter()
            .any(|inbox| inbox.contains("unknown.example")),
        "unknown software fails closed and must not receive a switch Undo: {undo_inboxes:?}"
    );

    // The new Dislike itself still goes to the Threadiverse audience —
    // replacement software consumes it without the old vote's Undo.
    let dislike_inboxes: Vec<String> = sqlx::query_scalar(
        "SELECT d.inbox_url FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.activity_id=$1",
    )
    .bind(&dislike_uri)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(
        dislike_inboxes
            .iter()
            .any(|inbox| inbox.contains("lemmy.example")),
        "Dislike was not delivered to the group host: {dislike_inboxes:?}"
    );

    // Explicit un-vote is different from a switch: there is no replacement
    // vote at risk, so Undo{Dislike} must reach the group host as well as
    // ordinary replacement/non-replacement recipients.
    let (code, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/statuses/{status_id}/downvote"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let undo_dislike_inboxes: Vec<String> = sqlx::query_scalar(
        "SELECT d.inbox_url FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.object->>'type'='Undo' AND a.object->'object'->>'id'=$1",
    )
    .bind(&dislike_uri)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    for host in ["lemmy.example", "piefed.example", "mastodon.example"] {
        assert!(
            undo_dislike_inboxes
                .iter()
                .any(|inbox| inbox.contains(host)),
            "explicit Undo{{Dislike}} missing {host}: {undo_dislike_inboxes:?}"
        );
    }
}

/// A locally-authored post in a remote community is still a remote
/// Threadiverse vote target: the community host owns the group copy and
/// must receive both the vote and its explicit retraction even though the
/// object itself is local.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_status_in_remote_group_federates_downvote_and_undo() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let bob = register(&env.app, "bob", "b@x.com").await;
    let bob_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username='bob' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let group_actor = "https://lemmy.example/c/localcopy";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "localcopy",
        group_actor,
        "Group",
        json!({"postDownvotes": "all", "commentDownvotes": "all"}),
    )
    .await;
    let (id, _) = post(&env.app, &bob, "local post in remote group", "public").await;
    let status_id: i64 = id.parse().unwrap();
    sqlx::query("INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'local')")
        .bind(status_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (code, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/statuses/{status_id}/downvote"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let dislike_uri: String = sqlx::query_scalar(
        "SELECT activity_uri FROM downvotes WHERE account_id=$1 AND status_id=$2",
    )
    .bind(bob_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let dislike_inboxes: Vec<String> = sqlx::query_scalar(
        "SELECT d.inbox_url FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.activity_id=$1",
    )
    .bind(&dislike_uri)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(
        dislike_inboxes
            .iter()
            .any(|inbox| inbox.contains("lemmy.example")),
        "remote group host did not receive Dislike: {dislike_inboxes:?}"
    );

    let (code, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/statuses/{status_id}/downvote"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let undo_inboxes: Vec<String> = sqlx::query_scalar(
        "SELECT d.inbox_url FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.object->>'type'='Undo' AND a.object->'object'->>'id'=$1",
    )
    .bind(&dislike_uri)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(
        undo_inboxes
            .iter()
            .any(|inbox| inbox.contains("lemmy.example")),
        "remote group host did not receive explicit Undo: {undo_inboxes:?}"
    );
}

/// Acceptance regression: group redistribution is trusted only when the
/// announcing community is already the verified vote owner of the local
/// target. Missing associations, author-claimed `audience` associations,
/// mismatched inner audiences, group/suspended/self-origin voters must
/// not move local counters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_announced_dislike_does_not_move_local_counters() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let (id, uri) = post(&env.app, &alice, "local target", "public").await;
    let status_id: i64 = id.parse().unwrap();
    let group_actor = "https://lemmy.example/c/rust";
    let voter_actor = "https://lemmy.example/users/eve";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "rust",
        group_actor,
        "Group",
        json!({"postDownvotes": "all", "commentDownvotes": "all"}),
    )
    .await;
    insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "eve",
        voter_actor,
        "Person",
        json!({}),
    )
    .await;
    let suspended_actor = "https://lemmy.example/users/suspended";
    let suspended_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "suspended",
        suspended_actor,
        "Person",
        json!({}),
    )
    .await;
    sqlx::query("UPDATE accounts SET suspended_at=now() WHERE id=$1")
        .bind(suspended_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();
    // No verified association at all.
    let inner = json!({
        "id": "https://lemmy.example/activities/dislike/1",
        "type": "Dislike",
        "actor": voter_actor,
        "object": uri,
        "audience": group_actor,
    });
    let (announce, _) = activity("Announce", group_actor, inner);
    assert!(yonder::groups::announce::ingest_announce(&core, &announce)
        .await
        .unwrap());
    assert_eq!(
        announced_downvote_state(&env.state.db, status_id).await,
        (0, 0, 0)
    );

    // An author-claimed audience association is not group confirmation.
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'audience')",
    )
    .bind(status_id)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let inner = json!({
        "id": "https://lemmy.example/activities/dislike/2",
        "type": "Dislike",
        "actor": voter_actor,
        "object": uri,
        "audience": group_actor,
    });
    let (announce, _) = activity("Announce", group_actor, inner);
    assert!(yonder::groups::announce::ingest_announce(&core, &announce)
        .await
        .unwrap());
    assert_eq!(
        announced_downvote_state(&env.state.db, status_id).await,
        (0, 0, 0)
    );

    // Even a verified association does not let a mismatched audience or
    // the group itself pose as the voter.
    sqlx::query("UPDATE status_groups SET source='announce' WHERE status_id=$1")
        .bind(status_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    for inner in [
        json!({
            "id": "https://lemmy.example/activities/dislike/3",
            "type": "Dislike",
            "actor": voter_actor,
            "object": uri,
            "audience": "https://lemmy.example/c/other",
        }),
        json!({
            "id": "https://lemmy.example/activities/dislike/4",
            "type": "Dislike",
            "actor": group_actor,
            "object": uri,
            "audience": group_actor,
        }),
        json!({
            "id": "https://lemmy.example/activities/dislike/5",
            "type": "Dislike",
            "actor": suspended_actor,
            "object": uri,
            "audience": group_actor,
        }),
        json!({
            "id": "https://lemmy.example/activities/dislike/6",
            "type": "Dislike",
            "actor": format!("{BASE}/ap/users/alice"),
            "object": uri,
            "audience": group_actor,
        }),
    ] {
        let (announce, _) = activity("Announce", group_actor, inner);
        assert!(yonder::groups::announce::ingest_announce(&core, &announce)
            .await
            .unwrap());
    }
    assert_eq!(
        announced_downvote_state(&env.state.db, status_id).await,
        (0, 0, 0)
    );
}

/// Lemmy communities redistribute member votes as signed Announces. Once
/// the community is the target's verified owner, those votes use the same
/// local one-vote replacement and Undo semantics as direct inbound votes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusted_announced_votes_apply_to_local_targets() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let alice_id: i64 =
        sqlx::query_scalar("SELECT id FROM accounts WHERE username='alice' AND domain IS NULL")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let (id, uri) = post(&env.app, &alice, "local target", "public").await;
    let status_id: i64 = id.parse().unwrap();
    let group_actor = "https://lemmy.example/c/rust";
    let voter_actor = "https://lemmy.example/users/eve";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "rust",
        group_actor,
        "Group",
        json!({"postDownvotes": "all", "commentDownvotes": "all"}),
    )
    .await;
    let voter_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "eve",
        voter_actor,
        "Person",
        json!({}),
    )
    .await;
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'announce')",
    )
    .bind(status_id)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();

    // A trusted announced Like creates the favourite edge exactly once
    // and enqueues the ordinary favourite notification fan-out.
    for suffix in ["1", "1-repeat"] {
        let inner = json!({
            "id": format!("https://lemmy.example/activities/like/{suffix}"),
            "type": "Like",
            "actor": voter_actor,
            "object": uri,
            "audience": group_actor,
        });
        let (announce, _) = activity("Announce", group_actor, inner);
        assert!(yonder::groups::announce::ingest_announce(&core, &announce)
            .await
            .unwrap());
    }
    let (favourites, downvotes, favourite_rows, downvote_rows): (i32, i32, i64, i64) =
        sqlx::query_as(
            "SELECT favourites_count, downvotes_count, \
                    (SELECT count(*) FROM favourites WHERE status_id=$1), \
                    (SELECT count(*) FROM downvotes WHERE status_id=$1) \
             FROM statuses WHERE id=$1",
        )
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        (favourites, downvotes, favourite_rows, downvote_rows),
        (1, 0, 1, 0)
    );
    let jobs = queued_jobs(&env).await;
    let fanout = jobs
        .iter()
        .find(|job| {
            job.kind == JobKind::NotificationFanout
                && job.payload["type"] == "favourite"
                && job.payload["from_account_id"] == voter_id
                && job.payload["status_id"] == status_id
                && job.payload["account_id"] == alice_id
        })
        .unwrap_or_else(|| {
            panic!("announced Like did not enqueue the favourite notification: {jobs:?}")
        })
        .payload
        .clone();
    yonder::notifications::fanout::NotificationFanoutJob
        .run(&job_ctx(&env.state), &fanout)
        .await
        .unwrap();
    let notification_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notifications \
         WHERE type='favourite' AND account_id=$1 AND from_account_id=$2 AND status_id=$3",
    )
    .bind(alice_id)
    .bind(voter_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(notification_rows, 1);

    // Like → Dislike replaces the prior vote without requiring an Undo.
    let inner = json!({
        "id": "https://lemmy.example/activities/dislike/1",
        "type": "Dislike",
        "actor": voter_actor,
        "object": uri,
        "audience": group_actor,
    });
    let (announce, _) = activity("Announce", group_actor, inner);
    assert!(yonder::groups::announce::ingest_announce(&core, &announce)
        .await
        .unwrap());
    let (favourites, downvotes, favourite_rows, downvote_rows): (i32, i32, i64, i64) =
        sqlx::query_as(
            "SELECT favourites_count, downvotes_count, \
                    (SELECT count(*) FROM favourites WHERE status_id=$1), \
                    (SELECT count(*) FROM downvotes WHERE status_id=$1) \
             FROM statuses WHERE id=$1",
        )
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        (favourites, downvotes, favourite_rows, downvote_rows),
        (0, 1, 0, 1)
    );

    // A strict embedded Undo{Dislike} retracts it; a repeat is idempotent.
    for suffix in ["1", "1-repeat"] {
        let vote = json!({
            "id": "https://lemmy.example/activities/dislike/1",
            "type": "Dislike",
            "actor": voter_actor,
            "object": uri,
            "audience": group_actor,
        });
        let inner = json!({
            "id": format!("https://lemmy.example/activities/undo-dislike/{suffix}"),
            "type": "Undo",
            "actor": voter_actor,
            "object": vote,
            "audience": group_actor,
        });
        let (announce, _) = activity("Announce", group_actor, inner);
        assert!(yonder::groups::announce::ingest_announce(&core, &announce)
            .await
            .unwrap());
    }
    let (favourites, downvotes, favourite_rows, downvote_rows): (i32, i32, i64, i64) =
        sqlx::query_as(
            "SELECT favourites_count, downvotes_count, \
                    (SELECT count(*) FROM favourites WHERE status_id=$1), \
                    (SELECT count(*) FROM downvotes WHERE status_id=$1) \
             FROM statuses WHERE id=$1",
        )
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        (favourites, downvotes, favourite_rows, downvote_rows),
        (0, 0, 0, 0)
    );
}

/// The inbound reply gate drops federated replies that violate a local
/// parent's reply policy at materialization; accepted replies and
/// their Updates are untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_reply_policy_gate() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/replier";

    // nobody — a remote stranger's reply is not stored.
    let (nobody_id, nobody_uri) = post(&env.app, &alice, "nobody thread", "public").await;
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{nobody_id}"),
        Some(&alice),
        Some(json!({"reply_policy": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/nobody-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>sneaky reply</p>",
            "inReplyTo": nobody_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/nobody-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(stored.is_none(), "denied reply must not materialize");

    // anyone — the same actor's reply is stored.
    let (_, anyone_uri) = post(&env.app, &alice, "anyone thread", "public").await;
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/anyone-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>welcome reply</p>",
            "inReplyTo": anyone_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/anyone-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(stored.is_some(), "allowed reply must materialize");

    // followers — a stranger is dropped until their actor row follows
    // the author.
    let (followers_id, followers_uri) = post(&env.app, &alice, "followers thread", "public").await;
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{followers_id}"),
        Some(&alice),
        Some(json!({"reply_policy": "followers"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/follower-stranger-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>stranger reply</p>",
            "inReplyTo": followers_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/follower-stranger-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(stored.is_none(), "stranger reply must not materialize");

    cache_quote_actor(&env, remote_actor).await;
    let (author_id, requester_id): (i64, i64) = sqlx::query_as(
        "SELECT \
             (SELECT id FROM accounts WHERE username = 'alice' AND domain IS NULL), \
             (SELECT id FROM accounts WHERE actor_id = $1)",
    )
    .bind(remote_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(requester_id)
        .bind(author_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/follower-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>follower reply</p>",
            "inReplyTo": followers_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/follower-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(stored.is_some(), "follower reply must materialize");

    // An Update redelivery of an already-accepted reply after the
    // policy tightens to `nobody` is still stored — policies are
    // never retroactive.
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{followers_id}"),
        Some(&alice),
        Some(json!({"reply_policy": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (act, raw) = activity(
        "Update",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/follower-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>follower reply, edited</p>",
            "inReplyTo": followers_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
            "updated": "2030-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let content: String = sqlx::query_scalar(
        "SELECT content FROM statuses WHERE uri = 'https://remote.test/objects/follower-reply'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(content.contains("edited"), "{content}");

    // Reply policies are disabled for DMs: a mentioned remote
    // recipient's reply to a direct post materializes even under a
    // `nobody` account default, while an unmentioned stranger's is
    // dropped.
    let (code, body) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&alice),
        Some(json!({"reply_policy": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // The replier's account row already exists (the Create replies
    // above materialized it); the stranger's does not yet.
    let stranger = "https://remote.test/users/stranger";
    insert_remote_actor(
        &env.state.db,
        "remote.test",
        "stranger",
        stranger,
        "Person",
        json!({}),
    )
    .await;
    let (dm_id, dm_uri) = post(&env.app, &alice, "@replier@remote.test psst", "direct").await;
    let mentioned: Option<i64> = sqlx::query_scalar(
        "SELECT sm.account_id FROM status_mentions sm \
         JOIN accounts a ON a.id = sm.account_id \
         WHERE sm.status_id = $1 AND a.actor_id = $2",
    )
    .bind(dm_id.parse::<i64>().unwrap())
    .bind(remote_actor)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(mentioned.is_some(), "the DM must mention its recipient");

    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/dm-reply",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>dm answer</p>",
            "inReplyTo": dm_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/dm-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(stored.is_some(), "a DM recipient's reply must materialize");

    let (act, raw) = activity(
        "Create",
        stranger,
        json!({
            "id": "https://remote.test/objects/dm-stranger-reply",
            "type": "Note",
            "attributedTo": stranger,
            "content": "<p>stranger dm answer</p>",
            "inReplyTo": dm_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let stored: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/dm-stranger-reply'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(
        stored.is_none(),
        "a stranger's reply to a DM must be dropped"
    );
}

/// An `Update` that adds or retargets `inReplyTo` goes through the
/// same gate as a fresh Create — reparenting must not become a policy
/// bypass. The stored remote entity also omits the reply-policy
/// fields: its real policy is not parsed, and reporting one would read
/// as consent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_cannot_reparent_onto_a_gated_parent() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "a@x.com").await;
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let remote_actor = "https://remote.test/users/replier";

    let (nobody_id, nobody_uri) = post(&env.app, &alice, "nobody thread", "public").await;
    let (code, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{nobody_id}"),
        Some(&alice),
        Some(json!({"reply_policy": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // A standalone note is accepted — it is not a reply.
    let (act, raw) = activity(
        "Create",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/standalone",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>harmless note</p>",
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let standalone_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE uri = 'https://remote.test/objects/standalone'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let parent: Option<i64> =
        sqlx::query_scalar("SELECT in_reply_to_id FROM statuses WHERE id = $1")
            .bind(standalone_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(parent.is_none());

    // The Update reparenting it onto the gated parent is dropped.
    let (act, raw) = activity(
        "Update",
        remote_actor,
        json!({
            "id": "https://remote.test/objects/standalone",
            "type": "Note",
            "attributedTo": remote_actor,
            "content": "<p>harmless note</p>",
            "inReplyTo": nobody_uri,
            "to": [PUBLIC],
            "published": "2025-01-01T00:00:00Z",
            "updated": "2030-01-01T00:00:00Z",
        }),
    );
    yonder::posts::remote::handle(&core, &act, &raw).await;
    let (parent, replies): (Option<i64>, i32) =
        sqlx::query_as("SELECT in_reply_to_id, replies_count FROM statuses WHERE id = $1")
            .bind(standalone_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(parent.is_none(), "the reparenting must not be applied");
    assert_eq!(replies, 0, "the gated parent's counter must not move");

    // The stored remote entity omits the reply-policy fields.
    let (code, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{standalone_id}"),
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let yonder = body["yonder"].as_object().unwrap();
    assert!(!yonder.contains_key("reply_policy"), "{body}");
    assert!(!yonder.contains_key("effective_reply_policy"), "{body}");
}
