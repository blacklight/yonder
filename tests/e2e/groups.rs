//! Threadiverse groups integration tests (implementation contract
//! Section 8): provisioning, actor document shape, REST management,
//! follow requests, ownership handoff and config gates.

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
    activitypub,
    config::{Config, GroupCreationPolicy, RateLimit},
    http::{build_router, AppState},
    jobs::{queue, JobContext, JobHandler, JobKind},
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
        .join(format!("yonder-groups-test-{}", uuid::Uuid::new_v4()))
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
                        "email": format!("{username}@example.test"),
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
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

async fn raw_get(app: &Router, path: &str, accept: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("accept", accept)
                .body(Body::empty())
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

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

/// Inline job context — the worker isn't started in tests.
fn job_ctx(state: &AppState) -> JobContext {
    JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    }
}

/// `(type, recipient account, target account)` triples queued for notification fan-out.
async fn fanout_events(env: &Env) -> Vec<(String, i64, Option<i64>)> {
    let mut conn = env
        .state
        .redis
        .client()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut out = Vec::new();
    for name in ["notifications", "default"] {
        let key = env.state.redis.key(&format!("queue:{name}"));
        let raw: Vec<(String, Vec<String>)> = redis::cmd("XRANGE")
            .arg(&key)
            .arg("-")
            .arg("+")
            .query_async(&mut conn)
            .await
            .unwrap();
        out.extend(
            raw.iter()
                .flat_map(|(_, fields)| {
                    fields
                        .chunks(2)
                        .filter(|pair| pair[0] == "job")
                        .map(|pair| pair[1].clone())
                        .collect::<Vec<_>>()
                })
                .filter_map(|job| serde_json::from_str::<Value>(&job).ok())
                .filter(|env| env["kind"] == "notification_fanout")
                .filter_map(|env| {
                    Some((
                        env["payload"]["type"].as_str()?.to_string(),
                        env["payload"]["account_id"].as_i64()?,
                        env["payload"]["target_account_id"].as_i64(),
                    ))
                }),
        );
    }
    out
}

async fn create_group(app: &Router, token: &str, username: &str, locked: bool) -> Value {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/yonder/groups",
        Some(token),
        Some(json!({
            "username": username,
            "display_name": "Test Group",
            "note": "A test group",
            "locked": locked,
            "discoverable": true,
            "posting_policy": "members",
            "downvote_policy": "all",
            "rules": "Be kind",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_group_provisions_group_actor_document_and_entity() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let token = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &token, "rustaceans", false).await;

    assert_eq!(entity["username"], "rustaceans");
    assert_eq!(entity["group"], true);
    assert_eq!(entity["url"], json!(format!("{BASE}/c/rustaceans")));
    assert_eq!(entity["yonder"]["group"]["is_local"], true);
    assert_eq!(entity["yonder"]["group"]["posting_policy"], "members");
    assert_eq!(entity["yonder"]["group"]["downvote_policy"], "all");
    assert_eq!(entity["yonder"]["group"]["rules"], "Be kind");
    assert_eq!(entity["yonder"]["group"]["note"], "A test group");
    assert!(entity["yonder"]["group"]["owner"].is_string());

    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let row: (String, bool, bool, Option<String>) =
        sqlx::query_as("SELECT actor_type, bot, locked, url FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(row.0, "Group");
    assert!(!row.1);
    assert!(!row.2);
    assert_eq!(row.3.as_deref(), Some(&format!("{BASE}/c/rustaceans")[..]));
    let user_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE account_id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(user_rows, 0);
    let key_material: bool = sqlx::query_scalar(
        "SELECT private_key_pem IS NOT NULL AND ed25519_private_key_pem IS NOT NULL \
         FROM accounts WHERE id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(key_material);
    let owner: Option<i64> = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(group_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(owner, Some(account_id(&env.state.db, "owner").await));

    let (status, doc) = raw_get(
        &env.app,
        "/ap/users/rustaceans",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["type"], "Group");
    assert_eq!(doc["url"], json!(format!("{BASE}/c/rustaceans")));
    assert_eq!(
        doc["attributedTo"],
        json!(format!("{BASE}/ap/users/rustaceans/collections/moderators"))
    );
    assert_eq!(doc["manuallyApprovesFollowers"], false);
    assert_eq!(doc["discoverable"], true);
    // Lemmy/PieFed VoteSettings — upvotes are always enabled here,
    // and the group's downvote policy uses the wire enum spellings.
    assert_eq!(doc["postUpvotes"], "all");
    assert_eq!(doc["commentUpvotes"], "all");
    assert_eq!(doc["postDownvotes"], "all");
    assert_eq!(doc["commentDownvotes"], "all");
    sqlx::query("UPDATE groups SET downvote_policy='disabled' WHERE account_id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, doc) = raw_get(
        &env.app,
        "/ap/users/rustaceans",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["postDownvotes"], "disable");
    assert_eq!(doc["commentDownvotes"], "disable");

    let (status, collection) = raw_get(
        &env.app,
        "/ap/users/rustaceans/collections/moderators",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    assert_eq!(collection["type"], "OrderedCollection");
    assert_eq!(collection["totalItems"], 1);
    assert_eq!(
        collection["orderedItems"][0],
        json!(format!("{BASE}/ap/users/owner"))
    );
    let (status, _) = raw_get(
        &env.app,
        "/ap/users/owner/collections/moderators",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, webfinger) = raw_get(
        &env.app,
        "/.well-known/webfinger?resource=acct:rustaceans@localhost",
        "application/jrd+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{webfinger}");
    assert!(webfinger["links"].as_array().unwrap().iter().any(|link| {
        link["rel"] == "self" && link["href"] == format!("{BASE}/ap/users/rustaceans")
    }));

    let (status, permalink) = raw_get(&env.app, "/c/rustaceans", "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{permalink}");
    assert_eq!(permalink["type"], "Group");

    let (status, instance) = request(&env.app, "GET", "/api/v1/instance", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(instance["pleroma"]["metadata"]["features"]
        .as_array()
        .unwrap()
        .contains(&json!("groups")));
    assert_eq!(instance["yonder"]["groups_enabled"], true);
}

/// Section 17 step 6: users and communities share one namespace, and
/// conflict errors in both directions name the holder's kind rather
/// than surfacing the bare unique-index violation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_conflicts_name_the_holder_kind() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    register(&env.app, "heldbyuser").await;

    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&owner),
        Some(json!({
            "username": "heldbyuser",
            "display_name": "Held Community",
            "posting_policy": "members",
            "downvote_policy": "all"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("in use by an account"),
        "{body}"
    );

    create_group(&env.app, &owner, "heldbycommunity", false).await;
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/accounts",
        None,
        Some(json!({
            "username": "heldbycommunity",
            "email": "heldbycommunity@example.test",
            "password": "hunter2-password",
            "agreement": true,
            "locale": "en"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("in use by a community"),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_moderators_and_delete_publish_group_activities() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let mod_token = register(&env.app, "moderator").await;
    let entity = create_group(&env.app, &owner, "fediverse", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let mod_id = account_id(&env.state.db, "moderator").await;

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": mod_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], true);

    let (status, body) = request(
        &env.app,
        "PATCH",
        &format!("/api/v1/yonder/groups/{group_id}"),
        Some(&mod_token),
        Some(json!({"display_name":"x".repeat(501)})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = request(
        &env.app,
        "PATCH",
        &format!("/api/v1/yonder/groups/{group_id}"),
        Some(&mod_token),
        Some(json!({"display_name":"Fediverse Hub","locked":true,"rules":""})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["display_name"], "Fediverse Hub");
    assert_eq!(body["locked"], true);
    let stored_rules: Option<String> =
        sqlx::query_scalar("SELECT rules FROM groups WHERE account_id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stored_rules, None);

    let (status, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/groups/{group_id}/moderators/{mod_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT type, activity_id FROM activities WHERE actor_id=$1 ORDER BY created_at, id",
    )
    .bind(format!("{BASE}/ap/users/fediverse"))
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(rows.iter().any(|(ty, _)| ty == "Add"), "{rows:?}");
    assert!(rows.iter().any(|(ty, _)| ty == "Update"), "{rows:?}");
    assert!(rows.iter().any(|(ty, _)| ty == "Remove"), "{rows:?}");

    // A boost owned by the group is tombstoned with the group rather
    // than staying visible as a post authored by a deleted actor.
    let (status, post) = request(
        &env.app,
        "POST",
        "/api/v1/statuses",
        Some(&owner),
        Some(json!({"status":"boost target","visibility":"public"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let target_id: i64 = post["id"].as_str().unwrap().parse().unwrap();
    let boost_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, visibility, \
             local, reblog_of_id, uri, url, created_at) \
         VALUES (timestamp_id('statuses', now()), $1, '', '', 'text/plain', 'public', true, $2, \
                 $3, '', now()) RETURNING id",
    )
    .bind(group_id)
    .bind(target_id)
    .bind(format!("{BASE}/ap/users/fediverse/activities/boost-test"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let (status, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/groups/{group_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(deleted);
    let boost_tombstoned: bool = sqlx::query_scalar("SELECT tombstone FROM statuses WHERE id=$1")
        .bind(boost_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(boost_tombstoned);
    let moderator_rows: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1)",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!moderator_rows);
    let delete_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM activities WHERE actor_id=$1 AND type='Delete'")
            .bind(format!("{BASE}/ap/users/fediverse"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(delete_rows, 1);
    // A tombstoned group keeps no live signing material.
    let keys_cleared: bool = sqlx::query_scalar(
        "SELECT private_key_pem IS NULL AND ed25519_private_key_pem IS NULL \
         FROM accounts WHERE id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(keys_cleared);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_group_queues_follow_requests_for_moderator_decisions() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _moderator_token = register(&env.app, "moderator").await;
    let applicant = register(&env.app, "applicant").await;
    let entity = create_group(&env.app, &owner, "closed", true).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    let applicant_id = account_id(&env.state.db, "applicant").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, moderator_id)
        .await
        .unwrap();

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{group_id}/follow"),
        Some(&applicant),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requested"], true);

    // The group itself cannot receive notifications; the follow-request
    // event is remapped to every owner/moderator.
    let events = fanout_events(&env).await;
    let recipients: std::collections::HashSet<i64> = events
        .iter()
        .filter(|(kind, _, target)| kind == "group_follow_request" && *target == Some(group_id))
        .map(|(_, account, _)| *account)
        .collect();
    assert!(recipients.contains(&owner_id), "{events:?}");
    assert!(recipients.contains(&moderator_id), "{events:?}");
    assert!(!recipients.contains(&group_id), "{events:?}");
    assert!(
        !events.iter().any(|(kind, _, _)| kind == "follow_request"),
        "group requests must not use the personal follow-request type: {events:?}"
    );

    let (status, list) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/groups/{group_id}/follow_requests"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], applicant_id.to_string());

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/follow_requests/{applicant_id}/authorize"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id=$1 AND target_account_id=$2)",
    )
    .bind(applicant_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(following);
}

/// Rejecting a follow request removes the pending row without creating
/// a follow — the symmetric path of the authorize test above.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_group_follow_request_reject_clears_the_request() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let applicant = register(&env.app, "applicant").await;
    let entity = create_group(&env.app, &owner, "closed", true).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let applicant_id = account_id(&env.state.db, "applicant").await;

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{group_id}/follow"),
        Some(&applicant),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requested"], true);

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/follow_requests/{applicant_id}/reject"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM follow_requests WHERE account_id=$1 AND target_account_id=$2",
    )
    .bind(applicant_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(pending, 0, "reject must clear the follow request");
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id=$1 AND target_account_id=$2)",
    )
    .bind(applicant_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!following, "reject must not create a follow");

    let (status, list) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/groups/{group_id}/follow_requests"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlocked_group_autoaccepts_and_owner_loss_reassigns_oldest_moderator() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _moderator = register(&env.app, "moderator").await;
    let _successor = register(&env.app, "successor").await;
    let follower = register(&env.app, "follower").await;
    let entity = create_group(&env.app, &owner, "open", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let mod_id = account_id(&env.state.db, "moderator").await;
    let successor_id = account_id(&env.state.db, "successor").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, mod_id)
        .await
        .unwrap();
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, successor_id)
        .await
        .unwrap();
    // A suspended moderator is not "remaining" for ownership purposes;
    // the handoff must skip them and select the next active moderator.
    sqlx::query("UPDATE accounts SET suspended_at=now() WHERE id=$1")
        .bind(mod_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{group_id}/follow"),
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], true);
    assert_eq!(body["requested"], false);
    let events = fanout_events(&env).await;
    assert!(
        events.iter().any(|(kind, account, target)| {
            kind == "group_follow" && *account == owner_id && *target == Some(group_id)
        }),
        "accepted group follows must notify moderators with the group as target: {events:?}"
    );
    assert!(
        !events.iter().any(|(kind, _, _)| kind == "follow"),
        "group follows must not use the personal follow type: {events:?}"
    );

    // A second owned group without any remaining moderator is deleted
    // instead of reassigned.
    let orphaned = create_group(&env.app, &owner, "orphaned", false).await;
    let orphaned_id: i64 = orphaned["id"].as_str().unwrap().parse().unwrap();

    yonder::users::deletion::schedule_account_deletion(
        &env.state,
        owner_id,
        Some(owner_id),
        std::time::Duration::ZERO,
    )
    .await
    .unwrap();
    let recreate_err = yonder::groups::api::create_with_role(
        &env.state,
        owner_id,
        "user",
        yonder::groups::api::CreateGroup {
            username: "posthumous".to_string(),
            display_name: None,
            note: None,
            locked: false,
            discoverable: true,
            posting_policy: None,
            downvote_policy: None,
            rules: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(recreate_err, yonder::Error::Forbidden(_)));

    // Ownership handoff runs in the purge job, not at schedule time —
    // run it inline (the worker isn't started in tests).
    yonder::users::deletion::purge_account(&job_ctx(&env.state), env.state.ap.as_ref(), owner_id)
        .await
        .unwrap();

    let suspended_role: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(mod_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(suspended_role, "moderator");
    let role: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(successor_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(role, "owner");
    let orphan_deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(orphaned_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(orphan_deleted);
    let orphan_settings: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM groups WHERE account_id=$1)")
            .bind(orphaned_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(!orphan_settings);
    let orphan_moderator_rows: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1)",
    )
    .bind(orphaned_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!orphan_moderator_rows);
    let orphan_delete_activities: i64 =
        sqlx::query_scalar("SELECT count(*) FROM activities WHERE actor_id=$1 AND type='Delete'")
            .bind(format!("{BASE}/ap/users/orphaned"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(orphan_delete_activities, 1);
}

/// Remote persons can moderate a local group: the role is accepted
/// both by account id and by free-text query, surfaces in the API
/// list and the FEP-1b12 collection, and rejects non-person actors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_accounts_can_moderate_local_groups() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "remotemods", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();

    let remote_mod = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "remotemod",
        "https://lemmy.example/u/remotemod",
        "Person",
        None,
    )
    .await;

    // By account id — a fully resolved remote Person is accepted.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": remote_mod.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], true);

    // By free-text query — a DB-known acct resolves without network.
    let remote_second = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "secondmod",
        "https://lemmy.example/u/secondmod",
        "Person",
        None,
    )
    .await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"query": "@secondmod@lemmy.example"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], true);
    let row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group_id)
    .bind(remote_second)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(row);

    // The API list and the FEP-1b12 collection both carry the remote
    // moderators, owner first.
    let (status, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let accts: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["acct"].as_str().unwrap())
        .collect();
    assert_eq!(accts.len(), 3, "{accts:?}");
    assert!(
        accts.contains(&"remotemod@lemmy.example") && accts.contains(&"secondmod@lemmy.example"),
        "{accts:?}"
    );

    let (status, collection) = raw_get(
        &env.app,
        "/ap/users/remotemods/collections/moderators",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    assert_eq!(collection["totalItems"], 3);
    let items: Vec<&str> = collection["orderedItems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        items.contains(&"https://lemmy.example/u/remotemod"),
        "{items:?}"
    );
    assert!(
        items.contains(&"https://lemmy.example/u/secondmod"),
        "{items:?}"
    );
    assert_eq!(items[0], format!("{BASE}/ap/users/owner"));

    // A Group actor can never moderate — the type evidence in its
    // actor document fails validation before the insert.
    let remote_group = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "othercommunity",
        "https://lemmy.example/c/othercommunity",
        "Group",
        None,
    )
    .await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": remote_group.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A bare stub without resolved type evidence is probed
    // synchronously; an unreachable host fails the addition rather
    // than trusting the schema-default `Person` column (a dead host
    // is `Gone` — the same 404 a genuinely missing account gets).
    let probe_miss: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('mod-probe.invalid','ghost','https://mod-probe.invalid/u/ghost',\
                 'https://mod-probe.invalid/u/ghost','') RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": probe_miss.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let ghost_row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group_id)
    .bind(probe_miss)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!ghost_row);

    // Neither an empty body nor a neither-field body is accepted.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// Ownership succession prefers local moderators over remote ones;
/// a remote moderator still inherits when no local successor exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_succession_prefers_local_over_remote_moderators() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _local_mod = register(&env.app, "localmod").await;
    let owner_id = account_id(&env.state.db, "owner").await;
    let local_mod_id = account_id(&env.state.db, "localmod").await;

    // First group: the remote moderator was added *before* the local
    // one — seniority alone would pick the remote, locality must win.
    let entity = create_group(&env.app, &owner, "mixedmods", false).await;
    let mixed_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let remote_mod = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "seniormod",
        "https://lemmy.example/u/seniormod",
        "Person",
        None,
    )
    .await;
    yonder::groups::api::add_moderator(&env.state, mixed_id, owner_id, remote_mod)
        .await
        .unwrap();
    yonder::groups::api::add_moderator(&env.state, mixed_id, owner_id, local_mod_id)
        .await
        .unwrap();

    // Second group: only a remote moderator — they inherit rather
    // than orphaning the group.
    let entity = create_group(&env.app, &owner, "remoteonly", false).await;
    let remote_only_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    yonder::groups::api::add_moderator(&env.state, remote_only_id, owner_id, remote_mod)
        .await
        .unwrap();

    yonder::users::deletion::schedule_account_deletion(
        &env.state,
        owner_id,
        Some(owner_id),
        std::time::Duration::ZERO,
    )
    .await
    .unwrap();
    yonder::users::deletion::purge_account(&job_ctx(&env.state), env.state.ap.as_ref(), owner_id)
        .await
        .unwrap();

    let mixed_owner: i64 = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(mixed_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(mixed_owner, local_mod_id);

    let remote_owner: i64 = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(remote_only_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(remote_owner, remote_mod);

    // Neither group was tombstoned — both had a successor.
    for id in [mixed_id, remote_only_id] {
        let live: bool = sqlx::query_scalar("SELECT deleted_at IS NULL FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert!(live);
    }
}

/// Admins can transfer ownership to a live local person — the escape
/// hatch for a group owned by a remote account. The previous owner is
/// demoted to moderator, the audit row commits atomically, and the
/// cap still applies to a target outside the membership.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_transfers_ownership_to_a_local_account() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let admin = register(&env.app, "admin").await;
    let _newowner = register(&env.app, "newowner").await;
    sqlx::query("UPDATE accounts SET role='admin' WHERE username='admin' AND domain IS NULL")
        .execute(&env.state.db)
        .await
        .unwrap();
    let entity = create_group(&env.app, &owner, "transferable", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let newowner_id = account_id(&env.state.db, "newowner").await;

    // A plain member can neither moderate nor transfer — the hand-off
    // is owner-or-admin only.
    let member = register(&env.app, "member").await;
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&member),
        Some(json!({"account_id": newowner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The owner can hand off voluntarily — the same self-demotion the
    // admin escape hatch applies. The hand-off target takes over, and
    // the original owner stays on as a moderator, so transfer the
    // group back before the remote-owner simulation below.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&owner),
        Some(json!({"account_id": newowner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["transferred"], true);
    let handoff_owner: i64 = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(handoff_owner, newowner_id);
    let owner_demoted: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(owner_demoted, "moderator");
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&admin),
        Some(json!({"account_id": owner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Simulate the frozen state: a remote account owns the group.
    let remote_mod = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "remoteowner",
        "https://lemmy.example/u/remoteowner",
        "Person",
        None,
    )
    .await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, remote_mod)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE group_moderators SET role='moderator' WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE group_moderators SET role='owner' WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(remote_mod)
    .execute(&env.state.db)
    .await
    .unwrap();

    // A remote target is rejected — ownership must be locally actionable.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&admin),
        Some(json!({"account_id": remote_mod.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // The admin escape hatch: transfer away from the frozen remote
    // owner — they are demoted to plain moderator, and the audit row
    // lands atomically.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&admin),
        Some(json!({"account_id": newowner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["transferred"], true);
    let roles: std::collections::HashMap<i64, String> = sqlx::query_as::<_, (i64, String)>(
        "SELECT account_id, role FROM group_moderators WHERE group_account_id=$1",
    )
    .bind(group_id)
    .fetch_all(&env.state.db)
    .await
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(roles.len(), 3, "{roles:?}");
    assert_eq!(roles.get(&owner_id).map(String::as_str), Some("moderator"));
    assert_eq!(roles.get(&newowner_id).map(String::as_str), Some("owner"));
    assert_eq!(
        roles.get(&remote_mod).map(String::as_str),
        Some("moderator")
    );
    let audited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
         WHERE action='group.transfer_ownership' AND target_id=$1 \
           AND details->>'target_account_id'=$2)",
    )
    .bind(group_id)
    .bind(newowner_id.to_string())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(audited);

    // A repeat transfer to the same target is a no-op.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&admin),
        Some(json!({"account_id": newowner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["transferred"], false);

    // Transfer to an existing moderator reuses their row — no new
    // membership is minted.
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/transfer"),
        Some(&admin),
        Some(json!({"account_id": owner_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["transferred"], true);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM group_moderators WHERE group_account_id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rows, 3);
    let final_owner: i64 = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(final_owner, owner_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_creation_policy_gates_non_admins() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.groups.creation = GroupCreationPolicy::Admin;
    let Some(env) = test_env(config).await else {
        return;
    };
    let user = register(&env.app, "user").await;
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&user),
        Some(json!({"username":"adminonly"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Token resolution reads the live account role, so the same token
    // becomes an admin credential after the role change.
    sqlx::query("UPDATE accounts SET role='admin' WHERE username='user' AND domain IS NULL")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&user),
        Some(json!({"username":"admincreated"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["username"], "admincreated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_creation_policy_rejects_everyone() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.groups.creation = GroupCreationPolicy::Disabled;
    let Some(env) = test_env(config).await else {
        return;
    };
    let user = register(&env.app, "user2").await;
    sqlx::query("UPDATE accounts SET role='admin' WHERE username='user2' AND domain IS NULL")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&user),
        Some(json!({"username":"disabledgate"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_account_entity_marks_group_and_not_local() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let remote_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, actor_type, actor_data) \
         VALUES ('lemmy.example', 'rust', 'https://lemmy.example/c/rust', 'Group', \
                 '{\"type\":[\"Person\",\"Group\"]}'::jsonb) RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (status, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/accounts/{remote_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entity}");
    assert_eq!(entity["group"], true);
    assert_eq!(entity["yonder"]["group"]["is_local"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_local_groups_is_enforced() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.groups.max_local_groups = 1;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let first = create_group(&env.app, &owner, "first", false).await;
    assert_eq!(first["username"], "first");
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&owner),
        Some(json!({"username":"second"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_moderators_includes_the_owner() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.groups.max_moderators = 2;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _first_mod = register(&env.app, "firstmod").await;
    let _second_mod = register(&env.app, "secondmod").await;
    let group = create_group(&env.app, &owner, "capped", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let first_id = account_id(&env.state.db, "firstmod").await;
    let second_id = account_id(&env.state.db, "secondmod").await;

    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": first_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["added"], true);
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": second_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_creation_uses_its_dedicated_rate_limit_bucket() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    // Keep the ownership cap from masking the rate limit: the default
    // bucket allows five creates per hour and the sixth must be a 429.
    config.groups.max_local_groups = 0;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    for n in 0..5 {
        create_group(&env.app, &owner, &format!("rated{n}"), false).await;
    }
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&owner),
        Some(json!({"username":"rated6"})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    // The bucket is specific to creation: directory reads do not
    // consume or inherit the tight write allowance.
    let (status, listing) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=local",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
}

fn png_bytes() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(4, 4, image::Rgb([255, 0, 0]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn multipart_post(
    path: &str,
    token: &str,
    field: &str,
    filename: &str,
    bytes: &[u8],
) -> Request<Body> {
    let boundary = "GROUPTESTBOUNDARY";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

async fn response_json(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_directory_filters_and_profile_image_endpoints() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let moderator_token = register(&env.app, "moderator").await;
    let rust = create_group(&env.app, &owner, "rustaceans", false).await;
    create_group(&env.app, &owner, "art", false).await;
    let group_id: i64 = rust["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, moderator_id)
        .await
        .unwrap();

    let (status, listing) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=all&q=rust",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let rows = listing.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listing}");
    assert_eq!(rows[0]["username"], "rustaceans");

    let png = png_bytes();
    let (status, body) = response_json(
        &env.app,
        multipart_post(
            &format!("/api/v1/yonder/groups/{group_id}/avatar"),
            &moderator_token,
            "avatar",
            "avatar.png",
            &png,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = response_json(
        &env.app,
        multipart_post(
            &format!("/api/v1/yonder/groups/{group_id}/avatar"),
            &owner,
            "avatar",
            "avatar.png",
            &png,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["avatar"].as_str().unwrap().contains("/media/avatars/"));
    assert!(body["yonder"]["avatar_blurhash"].is_string());

    let (status, body) = response_json(
        &env.app,
        multipart_post(
            &format!("/api/v1/yonder/groups/{group_id}/header"),
            &owner,
            "header",
            "header.png",
            &png,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["header"].as_str().unwrap().contains("/media/headers/"));
}

/// C1 regression: scheduling a *cancellable* deletion must not touch
/// the owner's groups — no handoff, no tombstone, no federated
/// `Delete{Group}` — because `cancel_account_deletion` cannot undo
/// any of those. The handoff/tombstone happens in the purge job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_deletion_can_be_cancelled_without_losing_groups() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _moderator = register(&env.app, "moderator").await;
    let sole = create_group(&env.app, &owner, "sole", false).await;
    let sole_id: i64 = sole["id"].as_str().unwrap().parse().unwrap();
    let shared = create_group(&env.app, &owner, "shared", false).await;
    let shared_id: i64 = shared["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    yonder::groups::api::add_moderator(&env.state, shared_id, owner_id, moderator_id)
        .await
        .unwrap();

    yonder::users::deletion::schedule_account_deletion(
        &env.state,
        owner_id,
        Some(owner_id),
        std::time::Duration::from_secs(3600),
    )
    .await
    .unwrap();

    // Nothing group-related may have happened yet.
    for group_id in [sole_id, shared_id] {
        let deleted: bool =
            sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
                .bind(group_id)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(
            !deleted,
            "group {group_id} tombstoned during pending deletion"
        );
        let owner_role: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM group_moderators \
             WHERE group_account_id=$1 AND account_id=$2 AND role='owner'",
        )
        .bind(group_id)
        .bind(owner_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(owner_role, 1, "ownership moved during pending deletion");
        let deletes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM activities WHERE actor_id=$1 AND type='Delete'",
        )
        .bind(
            sqlx::query_scalar::<_, String>("SELECT actor_id FROM accounts WHERE id=$1")
                .bind(group_id)
                .fetch_one(&env.state.db)
                .await
                .unwrap(),
        )
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(
            deletes, 0,
            "Delete{{Group}} published during pending deletion"
        );
    }

    yonder::users::deletion::cancel_account_deletion(&env.state.db, owner_id)
        .await
        .unwrap();
    let suspended: Option<i64> =
        sqlx::query_scalar("SELECT suspended_at FROM accounts WHERE id=$1")
            .bind(owner_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(suspended, None, "cancellation must lift the suspension");
    let still_live: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounts WHERE id=$1 AND deleted_at IS NULL")
            .bind(sole_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(still_live, 1);

    // The final purge still performs the handoff/tombstone.
    yonder::users::deletion::schedule_account_deletion(
        &env.state,
        owner_id,
        Some(owner_id),
        std::time::Duration::ZERO,
    )
    .await
    .unwrap();
    yonder::users::deletion::purge_account(&job_ctx(&env.state), env.state.ap.as_ref(), owner_id)
        .await
        .unwrap();
    let sole_deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(sole_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(sole_deleted);
    let sole_deletes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM activities WHERE actor_id=$1 AND type='Delete'")
            .bind(format!("{BASE}/ap/users/sole"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(sole_deletes, 1);
    let shared_role: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(shared_id)
    .bind(moderator_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(shared_role, "owner");
}

/// W6 regression: `/c/{username}` is the group namespace — a person's
/// username (or an unknown one) must not resolve there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_permalink_rejects_non_group_accounts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "alice").await;
    create_group(&env.app, &owner, "team", false).await;

    for path in ["/c/alice", "/c/nobody"] {
        let (status, body) = raw_get(&env.app, path, "application/activity+json").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    let (status, doc) = raw_get(&env.app, "/c/team", "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["type"], "Group");
}

/// W3/W2 regression: a group with `discoverable=false` stays out of
/// the public directory scopes but keeps its relationship scopes, and
/// its actor document reflects the opt-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undiscoverable_group_hidden_from_public_directory() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let follower = register(&env.app, "follower").await;
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&owner),
        Some(json!({
            "username": "quiet",
            "discoverable": false,
            "locked": false,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let group_id: i64 = body["id"].as_str().unwrap().parse().unwrap();

    for scope in ["all", "local"] {
        let (status, listing) = request(
            &env.app,
            "GET",
            &format!("/api/v1/yonder/groups?scope={scope}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert!(
            listing.as_array().unwrap().is_empty(),
            "{scope} listed a non-discoverable group: {listing}"
        );
    }
    let (status, mine) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=mine",
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(mine.as_array().unwrap().len(), 1);

    let (status, doc) = raw_get(&env.app, "/ap/users/quiet", "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["discoverable"], false);

    // A follower relationship also keeps the group visible.
    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{group_id}/follow"),
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, subscribed) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=subscribed",
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{subscribed}");
    assert_eq!(subscribed.as_array().unwrap().len(), 1);

    let (status, pending_body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/groups",
        Some(&owner),
        Some(json!({
            "username": "pendingquiet",
            "discoverable": false,
            "locked": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{pending_body}");
    let pending_group_id: i64 = pending_body["id"].as_str().unwrap().parse().unwrap();
    let (status, follow) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{pending_group_id}/follow"),
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{follow}");
    assert_eq!(follow["requested"], true);

    let (status, accepted_only) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=subscribed",
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted_only}");
    assert_eq!(accepted_only.as_array().unwrap().len(), 1);

    let (status, subscribed) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/groups?scope=subscribed&include_requested=true",
        Some(&follower),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{subscribed}");
    let ids: Vec<i64> = subscribed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{subscribed}");
    assert!(ids.contains(&group_id), "{subscribed}");
    assert!(ids.contains(&pending_group_id), "{subscribed}");
}

/// W4 regression: a suspended moderator disappears from every
/// moderator view and stops counting toward the cap, without their
/// row being deleted (an unsuspend restores them).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_moderator_excluded_from_views_and_cap() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.groups.max_moderators = 2;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _first = register(&env.app, "firstmod").await;
    let _second = register(&env.app, "secondmod").await;
    let group = create_group(&env.app, &owner, "views", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let first_id = account_id(&env.state.db, "firstmod").await;
    let second_id = account_id(&env.state.db, "secondmod").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, first_id)
        .await
        .unwrap();

    // Cap is full (owner + firstmod).
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": second_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Suspending firstmod frees their slot and hides them from the
    // views, but keeps their row for a possible unsuspend.
    sqlx::query("UPDATE accounts SET suspended_at=now() WHERE id=$1")
        .bind(first_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        Some(&owner),
        Some(json!({"account_id": second_id.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, collection) = raw_get(
        &env.app,
        "/ap/users/views/collections/moderators",
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{collection}");
    let items = collection["orderedItems"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{collection}");
    assert!(!items.contains(&json!(format!("{BASE}/ap/users/firstmod"))));

    let (status, listing) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/groups/{group_id}/moderators"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let ids: Vec<&str> = listing
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["username"].as_str().unwrap())
        .collect();
    assert!(!ids.contains(&"firstmod"), "{listing:?}");

    let (status, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/accounts/{group_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{entity}");
    let mods = entity["yonder"]["group"]["moderators"].as_array().unwrap();
    assert!(!mods.contains(&json!(first_id.to_string())), "{entity}");

    let row_kept: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators \
         WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group_id)
    .bind(first_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(row_kept, "suspension must not delete the moderator row");
}

/// W1 regression: an explicit empty string clears `display_name` and
/// `note`, while an omitted field keeps its stored value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_empty_strings_clear_text_fields() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "clearable", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();

    // Omitted fields keep their values.
    let (status, body) = request(
        &env.app,
        "PATCH",
        &format!("/api/v1/yonder/groups/{group_id}"),
        Some(&owner),
        Some(json!({"locked": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT display_name, bio FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(row.0.as_deref(), Some("Test Group"));
    assert_eq!(row.1.as_deref(), Some("A test group"));

    // Empty strings clear them (the API doc promises this).
    let (status, body) = request(
        &env.app,
        "PATCH",
        &format!("/api/v1/yonder/groups/{group_id}"),
        Some(&owner),
        Some(json!({"display_name": "", "note": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT display_name, bio FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(row.0, None, "empty display_name must clear the field");
    assert_eq!(row.1, None, "empty note must clear the field");
}

/// W2/W4 regression: moderation suspension hands owned groups to the
/// oldest active moderator and leaves owner-less groups live — no
/// tombstone, no federated `Delete{Group}` — because suspension is
/// reversible and those are not. Unsuspension makes the suspended
/// account's non-owner moderator rows live again but does not give
/// back the ownership the handoff moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspension_hands_off_ownership_and_leaves_ownerless_groups_live() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let _alice = register(&env.app, "alice").await;
    let _bob = register(&env.app, "bob").await;
    let _carol = register(&env.app, "carol").await;
    let alice_id = account_id(&env.state.db, "alice").await;
    let bob_id = account_id(&env.state.db, "bob").await;
    let carol_id = account_id(&env.state.db, "carol").await;
    // alice admin so the moderation action is authorized end to end.
    sqlx::query("UPDATE accounts SET role='admin' WHERE id=$1")
        .bind(alice_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // bob owns `handed` with carol as moderator — suspension must make
    // carol the owner.
    let handed = create_group(&env.app, &_bob, "handed", false).await;
    let handed_id: i64 = handed["id"].as_str().unwrap().parse().unwrap();
    yonder::groups::api::add_moderator(&env.state, handed_id, bob_id, carol_id)
        .await
        .unwrap();
    // bob is a plain moderator (not the owner) in alice's `third`.
    let third = create_group(&env.app, &_alice, "third", false).await;
    let third_id: i64 = third["id"].as_str().unwrap().parse().unwrap();
    yonder::groups::api::add_moderator(&env.state, third_id, alice_id, bob_id)
        .await
        .unwrap();
    // bob solely owns this one — no successor exists.
    let lonely = create_group(&env.app, &_bob, "lonely", false).await;
    let lonely_id: i64 = lonely["id"].as_str().unwrap().parse().unwrap();

    yonder::moderation::actions::apply(&env.state, alice_id, "admin", bob_id, "suspend", "", None)
        .await
        .unwrap();

    // handed: the handoff made carol (oldest active moderator) owner.
    let role: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(handed_id)
    .bind(carol_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(role, "owner");

    // lonely: live, settings kept, nothing federated. The owner row is
    // kept in place so an unsuspend can restore control, but every
    // view filters suspended accounts, so the group reads as
    // owner-less while the suspension lasts.
    let lonely_live: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounts WHERE id=$1 AND deleted_at IS NULL")
            .bind(lonely_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(lonely_live, 1, "suspension must not tombstone the group");
    let lonely_owner_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(lonely_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        lonely_owner_rows, 1,
        "a successor-less suspension must keep the owner row"
    );
    let lonely_visible = yonder::groups::api::moderator_ids(&env.state.db, lonely_id)
        .await
        .unwrap();
    assert!(
        lonely_visible.is_empty(),
        "suspended owner must not appear in moderator views: {lonely_visible:?}"
    );
    let lonely_settings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM groups WHERE account_id=$1")
            .bind(lonely_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(lonely_settings, 1);
    let lonely_deletes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM activities WHERE actor_id=$1 AND type='Delete'")
            .bind(format!("{BASE}/ap/users/lonely"))
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        lonely_deletes, 0,
        "suspension must not federate Delete{{Group}}"
    );

    // Unsuspend: bob's plain moderator row in `third` is live again…
    yonder::moderation::actions::reverse(&env.state, alice_id, "admin", bob_id, "unsuspend")
        .await
        .unwrap();
    let third_moderators = yonder::groups::api::moderator_ids(&env.state.db, third_id)
        .await
        .unwrap();
    assert!(
        third_moderators.contains(&bob_id),
        "unsuspend must restore the non-owner moderator row: {third_moderators:?}"
    );
    // …but the ownership the handoff moved is not given back: carol
    // keeps `handed`…
    let handed_role: String = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(handed_id)
    .bind(carol_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        handed_role, "owner",
        "unsuspend must not reverse a completed handoff"
    );
    // …while `lonely` never lost its owner row, so bob is the owner
    // again and owner-only operations work.
    let lonely_role: Option<String> = sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(lonely_id)
    .bind(bob_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        lonely_role.as_deref(),
        Some("owner"),
        "unsuspend must restore control of a successor-less group"
    );
    yonder::groups::api::add_moderator(&env.state, lonely_id, bob_id, carol_id)
        .await
        .unwrap();
}

/// W6 regression (search path): a `/c/{username}` URL resolves only
/// group accounts through the search URL lookup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_url_lookup_rejects_non_group_c_paths() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "alice").await;
    create_group(&env.app, &owner, "team", false).await;

    for path in ["/c/alice", "/c/nobody"] {
        let encoded = url::form_urlencoded::byte_serialize(format!("{BASE}{path}").as_bytes())
            .collect::<String>();
        let (_, body) = request(
            &env.app,
            "GET",
            &format!("/api/v2/search?q={encoded}"),
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(
            body["accounts"].as_array().unwrap().len(),
            0,
            "{path}: {body}"
        );
    }
    let encoded = url::form_urlencoded::byte_serialize(format!("{BASE}/c/team").as_bytes())
        .collect::<String>();
    let (_, body) = request(
        &env.app,
        "GET",
        &format!("/api/v2/search?q={encoded}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(body["accounts"][0]["username"], "team", "{body}");
}

/// W8 regression: a notification event for a recipient whose account
/// row is gone is a silent no-op, not an error, and queues nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_emit_for_missing_recipient_is_a_noop() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    yonder::interactions::emit_notification_event_ext(
        &env.state.db,
        &env.state.dispatcher,
        "follow",
        1,
        None,
        None,
        4_242_424,
    )
    .await
    .unwrap();
    assert!(fanout_events(&env).await.is_empty());
}

fn multipart_patch_fields(path: &str, token: &str, fields: &[(&str, &str)]) -> Request<Body> {
    let boundary = "GROUPTESTBOUNDARY";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Request::builder()
        .method("PATCH")
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

/// Wait until `count` sessions are blocked on a lock, so the racing
/// writes are known to be parked behind the in-flight transaction.
async fn wait_for_lock_waiters(db: &PgPool, count: i64) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(db)
        .await
        .unwrap();
        if waiting >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("racing writes never blocked on the group row lock");
}

/// W-7 regression: writes that were waiting on a concurrent tombstone
/// must be rejected once it commits, and must not touch the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_racing_a_tombstone_are_rejected() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    register(&env.app, "moderator").await;
    let entity = create_group(&env.app, &owner, "racers", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;

    // An in-flight tombstone: it holds the group row until it commits.
    let mut tombstone = env.state.db.begin().await.unwrap();
    sqlx::query("UPDATE accounts SET deleted_at = now() WHERE id = $1")
        .bind(group_id)
        .execute(&mut *tombstone)
        .await
        .unwrap();

    let state = env.state.clone();
    let patch = tokio::spawn(async move {
        let patch = yonder::groups::api::PatchGroup {
            display_name: Some("raced".into()),
            ..Default::default()
        };
        yonder::groups::api::update(&state, group_id, owner_id, patch, None, None).await
    });
    let state = env.state.clone();
    let add = tokio::spawn(async move {
        yonder::groups::api::add_moderator(&state, group_id, owner_id, moderator_id).await
    });
    let state = env.state.clone();
    let delete = tokio::spawn(async move {
        yonder::groups::api::delete_group(&state, group_id, owner_id, "user").await
    });

    wait_for_lock_waiters(&env.state.db, 3).await;
    tombstone.commit().await.unwrap();

    assert!(matches!(
        patch.await.unwrap(),
        Err(yonder::Error::NotFound(_))
    ));
    assert!(matches!(
        add.await.unwrap(),
        Err(yonder::Error::NotFound(_))
    ));
    assert!(matches!(
        delete.await.unwrap(),
        Err(yonder::Error::NotFound(_))
    ));

    let display_name: Option<String> =
        sqlx::query_scalar("SELECT display_name FROM accounts WHERE id = $1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        display_name.as_deref(),
        Some("Test Group"),
        "a PATCH that lost the race must not write"
    );
    let moderators: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM group_moderators WHERE group_account_id = $1 AND account_id = $2",
    )
    .bind(group_id)
    .bind(moderator_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        moderators, 0,
        "a moderator add that lost the race must not insert"
    );
}

/// W-9 regression: a PATCH must not write back fields that a writer
/// changed while the PATCH was waiting for the group lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_keeps_fields_changed_by_a_concurrent_writer() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "steady", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;

    // A concurrent writer holds the group row; the PATCH below waits on it.
    let mut writer = env.state.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(group_id)
        .execute(&mut *writer)
        .await
        .unwrap();
    let state = env.state.clone();
    let patch = tokio::spawn(async move {
        let patch = yonder::groups::api::PatchGroup {
            note: Some("text edit".into()),
            ..Default::default()
        };
        yonder::groups::api::update(&state, group_id, owner_id, patch, None, None).await
    });
    wait_for_lock_waiters(&env.state.db, 1).await;
    sqlx::query(
        "UPDATE accounts SET avatar_path = $2, avatar_blurhash = 'LKO', locked = true \
         WHERE id = $1",
    )
    .bind(group_id)
    .bind("avatars/test/concurrent.png")
    .execute(&mut *writer)
    .await
    .unwrap();
    writer.commit().await.unwrap();
    patch.await.unwrap().unwrap();

    let (avatar, locked, bio): (Option<String>, bool, Option<String>) =
        sqlx::query_as("SELECT avatar_path, locked, bio FROM accounts WHERE id = $1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(avatar.as_deref(), Some("avatars/test/concurrent.png"));
    assert!(locked, "the concurrent lock change must survive the PATCH");
    assert_eq!(bio.as_deref(), Some("text edit"));
}

/// Hold a moderator's membership row `FOR SHARE` in an open
/// transaction, the same shape an in-flight PATCH role check has.
async fn hold_membership_share(
    db: &PgPool,
    group_id: i64,
    account_id: i64,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = db.begin().await.unwrap();
    sqlx::query(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2 FOR SHARE",
    )
    .bind(group_id)
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx
}

/// W-10 regression: deleting a group must not deadlock against a
/// transaction that holds a moderator's membership row `FOR SHARE`.
/// Before the fix the delete took the group row and then waited on the
/// membership rows; the holder wanting the group row closed the cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_delete_waits_for_membership_holders_without_deadlocking() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    register(&env.app, "moderator").await;
    let entity = create_group(&env.app, &owner, "deadlockers", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, moderator_id)
        .await
        .unwrap();

    let mut holder = hold_membership_share(&env.state.db, group_id, moderator_id).await;
    let state = env.state.clone();
    let delete = tokio::spawn(async move {
        yonder::groups::api::delete_group(&state, group_id, owner_id, "user").await
    });
    wait_for_lock_waiters(&env.state.db, 1).await;

    // The holder can still take the group row: the delete is waiting on
    // the membership rows, not holding the group row. Pre-fix this
    // statement closed the deadlock cycle and one side aborted.
    sqlx::query("SELECT 1 FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(group_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    delete.await.unwrap().unwrap();
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(deleted, "the delete must complete once the holder commits");
}

/// W-10 regression, removal variant: removing a moderator must not
/// deadlock against that moderator's in-flight write either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderator_removal_waits_for_membership_holders_without_deadlocking() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    register(&env.app, "moderator").await;
    let entity = create_group(&env.app, &owner, "removals", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, moderator_id)
        .await
        .unwrap();

    let mut holder = hold_membership_share(&env.state.db, group_id, moderator_id).await;
    let state = env.state.clone();
    let remove = tokio::spawn(async move {
        yonder::groups::api::remove_moderator(&state, group_id, owner_id, moderator_id).await
    });
    wait_for_lock_waiters(&env.state.db, 1).await;

    sqlx::query("SELECT 1 FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(group_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder.commit().await.unwrap();

    remove.await.unwrap().unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM group_moderators WHERE group_account_id=$1 AND account_id=$2",
    )
    .bind(group_id)
    .bind(moderator_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        remaining, 0,
        "the removal must complete once the holder commits"
    );
}

/// W-11 regression: a second owner-role transaction that upgrades the
/// owner's own membership row must not deadlock with a group delete.
/// The delete used to take that row `FOR SHARE` for its role check and
/// then `FOR UPDATE` for the membership rows, so the two upgrades
/// closed a cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_delete_does_not_deadlock_on_its_own_membership_row() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "selfheld", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;

    let mut holder = hold_membership_share(&env.state.db, group_id, owner_id).await;
    let state = env.state.clone();
    let delete = tokio::spawn(async move {
        yonder::groups::api::delete_group(&state, group_id, owner_id, "user").await
    });
    wait_for_lock_waiters(&env.state.db, 1).await;

    // The holder's own owner-role upgrade. Pre-fix this statement closed
    // the cycle and one side was aborted with 40P01.
    sqlx::query(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2 FOR UPDATE",
    )
    .bind(group_id)
    .bind(owner_id)
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();

    delete.await.unwrap().unwrap();
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(deleted, "the owner's delete must complete");
}

/// W-12 regression: an owner-loss handoff and an admin delete of the
/// same group must not deadlock when the successor's account id is
/// lower than the owner's. The handoff used to delete the owner's row
/// before locking the successor's, the reverse of the delete path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_loss_handoff_does_not_deadlock_with_an_admin_delete() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // Registering the successor first gives it the lower account id.
    register(&env.app, "moderator").await;
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "handoff", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let moderator_id = account_id(&env.state.db, "moderator").await;
    assert!(
        moderator_id < owner_id,
        "the successor must have the lower id"
    );
    yonder::groups::api::add_moderator(&env.state, group_id, owner_id, moderator_id)
        .await
        .unwrap();

    // Both competing transactions queue behind this holder on the
    // successor's row; the admin delete queues first.
    let mut holder = env.state.db.begin().await.unwrap();
    sqlx::query(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2 FOR UPDATE",
    )
    .bind(group_id)
    .bind(moderator_id)
    .execute(&mut *holder)
    .await
    .unwrap();

    let state = env.state.clone();
    let delete = tokio::spawn(async move {
        yonder::groups::api::delete_group(&state, group_id, owner_id, "admin").await
    });
    wait_for_lock_waiters(&env.state.db, 1).await;

    let state = env.state.clone();
    let handoff = tokio::spawn(async move {
        let mut tx = state.db.begin().await?;
        yonder::groups::api::reassign_owned_groups_conn(&mut tx, owner_id, false).await?;
        tx.commit().await?;
        Ok::<(), yonder::Error>(())
    });
    wait_for_lock_waiters(&env.state.db, 2).await;
    holder.commit().await.unwrap();

    handoff.await.unwrap().unwrap();
    delete.await.unwrap().unwrap();
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(deleted, "the admin delete must complete");
}

/// Keys of the `DeleteMediaObject` jobs parked in the delayed queue.
async fn queued_media_deletes(env: &Env) -> Vec<String> {
    let mut conn = env.state.redis.conn().await.unwrap();
    let members: Vec<String> = conn
        .zrange(env.state.redis.key("jobs:delayed"), 0, -1)
        .await
        .unwrap();
    members
        .iter()
        .map(|body| queue::decode(body).unwrap())
        .filter(|envelope| envelope.kind == JobKind::DeleteMediaObject)
        .map(|envelope| envelope.payload["key"].as_str().unwrap().to_string())
        .collect()
}

async fn stored_image_key(db: &PgPool, group_id: i64, column: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(&format!("SELECT {column} FROM accounts WHERE id = $1"))
        .bind(group_id)
        .fetch_one(db)
        .await
        .unwrap()
        .expect("image stored")
}

/// N36 regression: replacing an image queues the old object for deletion,
/// and tombstoning the group queues its current avatar and header.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_and_tombstoned_images_are_queued_for_deletion() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "pictures", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let png = png_bytes();
    let avatar_path = format!("/api/v1/yonder/groups/{group_id}/avatar");

    let (status, body) = response_json(
        &env.app,
        multipart_post(&avatar_path, &owner, "avatar", "a.png", &png),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = stored_image_key(&env.state.db, group_id, "avatar_path").await;

    let (status, body) = response_json(
        &env.app,
        multipart_post(&avatar_path, &owner, "avatar", "b.png", &png),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = stored_image_key(&env.state.db, group_id, "avatar_path").await;
    let queued = queued_media_deletes(&env).await;
    assert!(
        queued.contains(&first),
        "replaced avatar not queued: {queued:?}"
    );
    assert!(!queued.contains(&second), "live avatar queued: {queued:?}");

    let (status, body) = response_json(
        &env.app,
        multipart_post(
            &format!("/api/v1/yonder/groups/{group_id}/header"),
            &owner,
            "header",
            "h.png",
            &png,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let header = stored_image_key(&env.state.db, group_id, "banner_path").await;

    yonder::groups::api::delete_group(&env.state, group_id, owner_id, "user")
        .await
        .unwrap();
    let queued = queued_media_deletes(&env).await;
    assert!(
        queued.contains(&second),
        "tombstoned avatar not queued: {queued:?}"
    );
    assert!(
        queued.contains(&header),
        "tombstoned header not queued: {queued:?}"
    );
}

/// Regular files stored under the test media root (0 before any upload).
fn stored_media_files(root: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stored_media_files(&path)
            } else {
                1
            }
        })
        .sum()
}

/// N23 regression: a multipart PATCH whose header part is rejected must
/// not leave the already-stored avatar behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multipart_patch_discards_avatar_when_header_is_invalid() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "crafty", false).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();

    let boundary = "GROUPTESTBOUNDARY";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"avatar\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&png_bytes());
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"header\"; filename=\"h.png\"\r\nContent-Type: image/png\r\n\r\nnot an image\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let req = Request::builder()
        .method("PATCH")
        .uri(format!("/api/v1/yonder/groups/{group_id}"))
        .header("authorization", format!("Bearer {owner}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();

    let media_root = std::path::PathBuf::from(&env.state.config().media.local_path);
    let before = stored_media_files(&media_root);
    let (status, body) = response_json(&env.app, req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        stored_media_files(&media_root),
        before,
        "a rejected PATCH must not leave the avatar behind"
    );
    let avatar: Option<String> =
        sqlx::query_scalar("SELECT avatar_path FROM accounts WHERE id = $1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(avatar, None);
}

/// N16 regression: multipart boolean fields are strict — an unrecognized
/// value is a 422 rather than a silent coercion to `false` (which for
/// `locked` would quietly unlock the group).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multipart_patch_rejects_invalid_booleans() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let entity = create_group(&env.app, &owner, "team", true).await;
    let group_id: i64 = entity["id"].as_str().unwrap().parse().unwrap();
    let path = format!("/api/v1/yonder/groups/{group_id}");

    for value in ["yes", "TRUE", "on", "2"] {
        let (status, body) = response_json(
            &env.app,
            multipart_patch_fields(&path, &owner, &[("locked", value)]),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}: {body}");
    }
    let locked: bool = sqlx::query_scalar("SELECT locked FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(locked, "a rejected PATCH must not change the stored value");

    let (status, body) = response_json(
        &env.app,
        multipart_patch_fields(&path, &owner, &[("locked", "false"), ("discoverable", "0")]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (locked, discoverable): (bool, bool) =
        sqlx::query_as("SELECT locked, discoverable FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(!locked);
    assert!(!discoverable);
}

async fn post_status(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", "/api/v1/statuses", Some(token), Some(body)).await
}

async fn post_status_with_idempotency(
    app: &Router,
    token: &str,
    key: &str,
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/api/v1/statuses")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .header("idempotency-key", key)
                .body(Body::from(body.to_string()))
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

/// Section 10/idempotency: group targeting is part of the effective
/// payload. Reusing a key with only `group_id` changed is a mismatch,
/// not a replay of the post in the wrong community.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_id_is_part_of_status_idempotency_fingerprint() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "idemowner").await;
    let first = create_group(&env.app, &owner, "idemone", false).await;
    let second = create_group(&env.app, &owner, "idemtwo", false).await;
    let first_id: i64 = first["id"].as_str().unwrap().parse().unwrap();
    let second_id: i64 = second["id"].as_str().unwrap().parse().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let (status, body) = post_status_with_idempotency(
        &env.app,
        &owner,
        &key,
        json!({"status": "same text", "group_id": first_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, replay) = post_status_with_idempotency(
        &env.app,
        &owner,
        &key,
        json!({"status": "same text", "group_id": first_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["id"], body["id"]);
    let (status, mismatch) = post_status_with_idempotency(
        &env.app,
        &owner,
        &key,
        json!({"status": "same text", "group_id": second_id}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{mismatch}");
}

/// Section 10: a local group post is a titled `Page` scoped to the
/// group, the local group boost/Announce is stored, and replies inherit
/// the association without mentioning the group again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_group_post_serializes_page_and_announces() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let group = create_group(&env.app, &owner, "rust", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let remote_follower = insert_remote_actor(
        &env.state.db,
        "remote-follower.example",
        "watcher",
        "https://remote-follower.example/users/watcher",
        "Person",
        None,
    )
    .await;
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, inbox, shared_inbox) \
         VALUES ($1,$2,'https://remote-follower.example/users/watcher/inbox',\
                 'https://remote-follower.example/inbox')",
    )
    .bind(remote_follower)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    // A long-form account default is not an explicit article/event
    // post-type conflict: group posts still use their own Page/Note
    // shape instead of failing validation.
    let (status, settings) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&owner),
        Some(json!({"default_post_type": "article"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settings}");

    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "First line\n\nBody of the post", "group_id": group_id, "language": "en"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(body["yonder"]["group"]["id"], group_id.to_string());
    assert_eq!(body["yonder"]["group"]["acct"], "rust");
    assert_eq!(body["yonder"]["group"]["display_name"], "Test Group");
    assert_eq!(body["yonder"]["group"]["url"], group["url"]);
    assert_eq!(body["yonder"]["group"]["is_local"], true);
    assert_eq!(body["yonder"]["thread"]["root_id"], status_id.to_string());
    assert_eq!(body["yonder"]["thread"]["following"], false);
    assert_eq!(body["yonder"]["thread"]["notifying"], false);
    assert_eq!(body["yonder"]["article"]["title"], "First line");
    assert!(body["yonder"]["article"]["summary"].is_null());
    let (object_type, title, uri): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT object_type, title, uri FROM statuses WHERE id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(object_type.as_deref(), Some("Page"));
    assert_eq!(title.as_deref(), Some("First line"));
    let (source, followers_addressed): (String, bool) = sqlx::query_as(
        "SELECT source, followers_addressed FROM status_groups WHERE status_id=$1 AND group_id=$2",
    )
    .bind(status_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(source, "local");
    assert!(!followers_addressed);

    let boost_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert!(boost_id.is_some(), "the local group boost row is missing");
    let boost_id = boost_id.unwrap();
    let (boost_status, boost_entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{boost_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(boost_status, StatusCode::OK, "{boost_entity}");
    assert_eq!(
        boost_entity["yonder"]["group"]["id"],
        group_id.to_string(),
        "the group-owned boost row lost its group reference"
    );
    assert_eq!(
        boost_entity["reblog"]["yonder"]["group"]["id"],
        group_id.to_string(),
        "the boosted group post lost its group reference"
    );
    let announce_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        announce_count, 2,
        "expected the Create-wrapping Announce and its bare-object twin"
    );
    let group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let delivered: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT a.activity_id) FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.type='Announce' AND a.actor_id=$1 \
           AND d.inbox_url IN ('https://remote-follower.example/inbox', \
                               'https://remote-follower.example/users/watcher/inbox')",
    )
    .bind(&group_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        delivered, 2,
        "both Announce variants were not queued for the remote follower"
    );

    // Lemmy compatibility: the twin Announce carries the bare,
    // dereferenceable content object under its own activity id, with
    // the same addressing as the Create-wrapping form.
    let wrapped: Value = sqlx::query_scalar(
        "SELECT a.object FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1 AND a.object->'object'->>'type' = 'Create'",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let bare: Value = sqlx::query_scalar(
        "SELECT a.object FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1 AND a.object->'object'->>'type' = 'Page'",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(bare["type"], "Announce");
    assert_eq!(bare["actor"], json!(group_actor));
    assert_eq!(bare["object"]["type"], "Page");
    assert_eq!(bare["object"]["id"], json!(uri.as_deref().unwrap()));
    assert_eq!(bare["to"], wrapped["to"], "the twin shares the addressing");
    assert_eq!(bare["cc"], wrapped["cc"], "the twin shares the addressing");
    assert_eq!(
        bare["id"].as_str().unwrap(),
        format!("{}-bare", wrapped["id"].as_str().unwrap()),
        "the twin needs its own activity id"
    );

    let object_path = uri.unwrap().replace(BASE, "");
    let (status, object) = raw_get(&env.app, &object_path, "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{object}");
    assert_eq!(object["type"], "Page");
    assert_eq!(object["name"], "First line");
    assert_eq!(object["nameMap"]["en"], "First line");
    assert_eq!(object["audience"], json!(group_actor));
    assert!(object["cc"]
        .as_array()
        .unwrap()
        .contains(&json!(group_actor)));

    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "reply without a mention", "in_reply_to_id": status_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let (reply_group, reply_type): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT sg.group_id, s.object_type FROM statuses s \
         LEFT JOIN status_groups sg ON sg.status_id=s.id WHERE s.id=$1",
    )
    .bind(reply_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(reply_group, Some(group_id));
    assert_eq!(reply_type.as_deref(), Some("Note"));
    let (status, reply_edit) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{reply_id}"),
        Some(&owner),
        Some(json!({"status": "edited reply"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply_edit}");
    let edited_reply_type: Option<String> =
        sqlx::query_scalar("SELECT object_type FROM statuses WHERE id=$1")
            .bind(reply_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(edited_reply_type.as_deref(), Some("Note"));

    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "secret", "visibility": "direct", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "vote",
            "group_id": group_id,
            "poll": {"options": ["yes", "no"], "expires_in": 3600}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // The content warning becomes the title of a titled group post and
    // is cleared as a CW; an explicitly titled empty body is valid.
    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "", "spoiler_text": "CW title", "sensitive": true, "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cw_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let (title, spoiler, sensitive): (Option<String>, Option<String>, bool) =
        sqlx::query_as("SELECT title, spoiler_text, sensitive FROM statuses WHERE id=$1")
            .bind(cw_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("CW title"));
    assert_eq!(spoiler, None);
    assert!(sensitive);

    // The CW post above is group content too, so Update/Delete counts
    // are relative rather than absolute.
    let announces_before_edit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    // Edits keep the stored group targeting even when the client does
    // not resubmit `group_id`, and local groups re-announce the Update.
    let (status, edit) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&owner),
        Some(json!({"status": "Edited body", "title": "Edited thread title"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edit}");
    assert_eq!(edit["yonder"]["article"]["title"], "Edited thread title");
    let (edited_type, edited_title): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT object_type, title FROM statuses WHERE id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(edited_type.as_deref(), Some("Page"));
    assert_eq!(edited_title.as_deref(), Some("Edited thread title"));
    let update_object: Value = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE type='Update' AND object_id=(SELECT uri FROM statuses WHERE id=$1) \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(update_object["object"]["name"], "Edited thread title");
    assert_eq!(
        update_object["object"]["nameMap"]["en"],
        "Edited thread title"
    );
    let announce_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        announce_count,
        announces_before_edit + 1,
        "the edit adds exactly one group Announce"
    );

    // The author Delete is re-announced and the group's amplification
    // of the deleted object is tombstoned.
    let (status, delete) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{delete}");
    let announce_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activities a JOIN accounts g ON g.actor_id=a.actor_id \
         WHERE a.type='Announce' AND g.id=$1",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        announce_count,
        announces_before_edit + 2,
        "the delete adds exactly one more group Announce"
    );
    let boost_tombstoned: bool = sqlx::query_scalar(
        "SELECT tombstone FROM statuses WHERE account_id=$1 AND reblog_of_id=$2",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(boost_tombstoned);
}

/// Sections 10–11: a locked group forces `followers_only` addressed to
/// the group followers collection; group followers can read and receive
/// the post even when they do not follow the author, while outsiders cannot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_group_post_is_visible_and_fanned_out_to_group_followers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let member_token = register(&env.app, "member").await;
    let outsider_token = register(&env.app, "outsider").await;
    let group = create_group(&env.app, &owner, "closedrust", true).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "owner").await;
    let member_id = account_id(&env.state.db, "member").await;
    let outsider_id = account_id(&env.state.db, "outsider").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    // `local` is not a safe escape hatch for a private community: it
    // would expose the post to every local outsider, while rewriting it
    // to `followers_only` would federate content the author marked as
    // instance-only. Reject the contradictory combination instead.
    let (status, local_body) = post_status(
        &env.app,
        &owner,
        json!({"status": "instance only", "visibility": "local", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{local_body}");

    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "private community post", "visibility": "public", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let (visibility, followers_addressed): (String, bool) = sqlx::query_as(
        "SELECT s.visibility, sg.followers_addressed FROM statuses s \
         JOIN status_groups sg ON sg.status_id=s.id WHERE s.id=$1",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(visibility, "followers_only");
    assert!(followers_addressed);

    let stored = yonder::posts::load(&env.state.db, status_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        yonder::posts::can_see(&env.state.db, &stored, Some(member_id))
            .await
            .unwrap()
    );
    assert!(
        !yonder::posts::can_see(&env.state.db, &stored, Some(outsider_id))
            .await
            .unwrap()
    );

    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        status_id,
        owner_id,
    )
    .await
    .unwrap();
    let mut conn = env.state.redis.conn().await.unwrap();
    let member_score: Option<f64> = conn
        .zscore(
            yonder::timelines::fanout::home_key(&env.state.redis, member_id),
            status_id,
        )
        .await
        .unwrap();
    let outsider_score: Option<f64> = conn
        .zscore(
            yonder::timelines::fanout::home_key(&env.state.redis, outsider_id),
            status_id,
        )
        .await
        .unwrap();
    assert!(
        member_score.is_some(),
        "group follower home index missed the post"
    );
    assert!(
        outsider_score.is_none(),
        "outsider home index received the private post"
    );

    // Home SQL revalidation agrees with the index write.
    let (status, home) = request(
        &env.app,
        "GET",
        "/api/v1/timelines/home",
        Some(&member_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{home}");
    assert!(home.as_array().unwrap().iter().any(|item| {
        item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
            || item["reblog"]["id"]
                .as_str()
                .and_then(|id| id.parse::<i64>().ok())
                == Some(status_id)
    }));
    let (_, outsider_home) = request(
        &env.app,
        "GET",
        "/api/v1/timelines/home",
        Some(&outsider_token),
        None,
    )
    .await;
    assert!(!outsider_home.as_array().unwrap().iter().any(|item| {
        item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
            || item["reblog"]["id"]
                .as_str()
                .and_then(|id| id.parse::<i64>().ok())
                == Some(status_id)
    }));

    // Context uses the same gate: a group follower sees the private
    // ancestor of a reply, an outsider does not.
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "private thread reply", "in_reply_to_id": status_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let (_, member_context) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{reply_id}/context"),
        Some(&member_token),
        None,
    )
    .await;
    assert!(member_context["ancestors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| {
            item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
        }));
    let (outsider_context_status, outsider_context) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{reply_id}/context"),
        Some(&outsider_token),
        None,
    )
    .await;
    assert!(
        outsider_context_status == StatusCode::NOT_FOUND
            || !outsider_context["ancestors"]
                .as_array()
                .is_some_and(|ancestors| ancestors.iter().any(|item| {
                    item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
                })),
        "outsider context exposed the private ancestor: {outsider_context}"
    );

    // Notification filtering reuses the predicate too. The row is
    // inserted directly so this tests visibility rather than mention
    // fan-out (a real mention would independently widen visibility).
    sqlx::query(
        "INSERT INTO notifications (account_id, from_account_id, type, status_id) \
         VALUES ($1,$2,'favourite',$3)",
    )
    .bind(member_id)
    .bind(owner_id)
    .bind(status_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let (status, notifications) = request(
        &env.app,
        "GET",
        "/api/v1/notifications",
        Some(&member_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{notifications}");
    assert!(
        notifications.as_array().unwrap().iter().any(|item| {
            item["status"]["id"]
                .as_str()
                .and_then(|id| id.parse::<i64>().ok())
                == Some(status_id)
        }),
        "{notifications}"
    );

    // Search exposes the private group post to the group follower and
    // hides it from the outsider.
    let (_, member_search) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=private%20community%20post&type=statuses",
        Some(&member_token),
        None,
    )
    .await;
    assert!(member_search["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| {
            item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
        }));
    let (_, outsider_search) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=private%20community%20post&type=statuses",
        Some(&outsider_token),
        None,
    )
    .await;
    assert!(!outsider_search["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| {
            item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(status_id)
        }));
}

// ---------------------------------------------------------------------------
// Sections 9–11: inbound group federation.

fn activity_with_addressing(
    ty: &str,
    actor: &str,
    object: Value,
    to: Vec<String>,
    cc: Vec<String>,
) -> (pubby_sdk::Activity, Value) {
    let activity = pubby_sdk::Activity {
        id: format!(
            "{}/activities/{}",
            actor.trim_end_matches('/'),
            uuid::Uuid::new_v4()
        ),
        activity_type: ty.to_string(),
        actor: actor.to_string(),
        object: object.clone(),
        to: to.clone(),
        cc: cc.clone(),
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    let raw = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": activity.id,
        "type": ty,
        "actor": actor,
        "object": object,
        "to": to,
        "cc": cc,
    });
    (activity, raw)
}

async fn insert_remote_actor(
    db: &PgPool,
    domain: &str,
    username: &str,
    actor_id: &str,
    actor_type: &str,
    followers: Option<&str>,
) -> i64 {
    let inbox = format!("{}/inbox", actor_id.trim_end_matches('/'));
    let mut actor_data = json!({
        "id": actor_id,
        "type": actor_type,
        "preferredUsername": username,
        "inbox": inbox,
        "endpoints": {"sharedInbox": format!("https://{domain}/inbox")},
    });
    if let Some(followers) = followers {
        actor_data["followers"] = json!(followers);
    }
    sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type, actor_data) \
         VALUES ($1,$2,$3,$3,$4,$5,$6) RETURNING id",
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

/// Minimal local account row for fan-out tests that do not need login
/// credentials or a users row.
async fn insert_local_account(db: &PgPool, username: &str) -> i64 {
    let actor_id = format!("{BASE}/ap/users/{username}");
    sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES (NULL,$1,$2,$2,'') RETURNING id",
    )
    .bind(username)
    .bind(&actor_id)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Section 9: a trusted same-origin group Announce materializes the
/// content, writes verified associations on both target and boost, and
/// survives Undo/replay with the tombstone replay guard intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_announce_materializes_content_and_reannounce_survives_replay() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://lemmy.example/c/rust";
    let followers = "https://lemmy.example/c/rust/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "rust",
        group_actor,
        "Group",
        Some(followers),
    )
    .await;
    let author = "https://lemmy.example/users/alice";
    let object_uri = "https://lemmy.example/post/1";
    let object = json!({
        "id": object_uri,
        "type": "Page",
        "name": "Real title",
        "summary": "<p>A teaser that belongs only to the article block</p>",
        "content": "<p>Real group post</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers],
        "published": "2024-01-01T00:00:00Z"
    });
    let create = json!({
        "id": format!("{author}/activities/create-1"),
        "type": "Create",
        "actor": author,
        "object": object,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        create,
        vec![
            group_actor.to_string(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        vec![followers.to_string()],
    );
    let announce_id = announce.id.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let target: Option<(i64, bool, String)> = sqlx::query_as(
        "SELECT id, local, content_html FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL",
    )
    .bind(object_uri)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let Some((target_id, local, html)) = target else {
        panic!("announced object did not materialize");
    };
    assert!(!local);
    assert!(html.contains("Real group post"), "{html}");
    assert!(
        !html.contains("<strong>Real title</strong>") && !html.contains("A teaser"),
        "a group Page still received the converted-article folded prefix: {html}"
    );
    let (spoiler, summary): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT spoiler_text, summary FROM statuses WHERE id=$1")
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(spoiler, None, "the article summary was duplicated as a CW");
    assert_eq!(
        summary.as_deref(),
        Some("A teaser that belongs only to the article block")
    );
    let viewer = register(&env.app, "groupentityviewer").await;
    let (entity_status, entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{target_id}"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(entity_status, StatusCode::OK, "{entity}");
    assert_eq!(entity["yonder"]["article"]["title"], "Real title");
    assert_eq!(
        entity["yonder"]["article"]["summary"],
        "A teaser that belongs only to the article block"
    );
    assert_eq!(entity["spoiler_text"], "");
    assert_eq!(entity["yonder"]["group"]["acct"], "rust@lemmy.example");
    assert_eq!(entity["yonder"]["group"]["is_local"], false);
    assert_eq!(entity["yonder"]["thread"]["root_id"], target_id.to_string());
    let (source, followers_addressed): (String, bool) = sqlx::query_as(
        "SELECT source, followers_addressed FROM status_groups WHERE status_id=$1 AND group_id=$2",
    )
    .bind(target_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(source, "announce");
    assert!(followers_addressed);

    let boost: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, uri, visibility FROM statuses \
         WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let Some((first_boost_id, boost_uri, boost_visibility)) = boost else {
        panic!("the group boost row is missing");
    };
    assert_eq!(boost_uri, announce_id);
    assert_eq!(boost_visibility, "public");
    let boost_source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(first_boost_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(boost_source, "announce");
    let (boost_status, boost_entity) = request(
        &env.app,
        "GET",
        &format!("/api/v1/statuses/{first_boost_id}"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(boost_status, StatusCode::OK, "{boost_entity}");
    assert_eq!(
        boost_entity["yonder"]["group"]["acct"], "rust@lemmy.example",
        "the remote group-owned boost row lost its group reference"
    );
    assert_eq!(
        boost_entity["reblog"]["yonder"]["group"]["acct"],
        "rust@lemmy.example"
    );

    // Undo tombstones the boost. Replaying that same Announce id must
    // not resurrect it; a genuinely new Announce id may.
    let undo_inner = json!({
        "id": announce_id,
        "type": "Announce",
        "actor": group_actor,
        "object": object_uri
    });
    let (undo, undo_raw) =
        activity_with_addressing("Undo", group_actor, undo_inner, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &undo, &undo_raw).unwrap();
    let tombstoned: bool = sqlx::query_scalar("SELECT tombstone FROM statuses WHERE id=$1")
        .bind(first_boost_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(tombstoned);

    let (replay, replay_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!({
            "id": format!("{author}/activities/create-1"),
            "type": "Create",
            "actor": author,
            "object": {
                "id": object_uri,
                "type": "Page",
                "content": "<p>Replayed</p>",
                "attributedTo": author,
                "audience": group_actor
            }
        }),
        Vec::new(),
        Vec::new(),
    );
    // Force the replay to reuse the tombstoned Announce id: this is the
    // pre-Undo redelivery shape the uniqueness guard exists for.
    let mut replay = replay;
    replay.id = boost_uri.clone();
    let mut replay_raw = replay_raw;
    replay_raw["id"] = json!(boost_uri);
    yonder::interactions::inbound::handle(&core, &replay, &replay_raw).unwrap();
    let live_after_replay: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        live_after_replay, 0,
        "a pre-Undo replay resurrected the boost"
    );

    let (fresh, fresh_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!(object_uri),
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    assert_ne!(fresh.id, boost_uri);
    yonder::interactions::inbound::handle(&core, &fresh, &fresh_raw).unwrap();
    let live_after_fresh: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        live_after_fresh, 1,
        "a new Announce id did not create a fresh boost"
    );
}

/// Section 9 / plan §2.2: Lemmy's Mastodon-compatibility variant
/// `Announce{Page}` — the bare content object without a wrapping
/// Create — materializes the post and the boost exactly like the
/// Create-wrapping form.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_object_group_announce_materializes_content_and_boost() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://lemmy.example/c/bare";
    let followers = "https://lemmy.example/c/bare/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "bare",
        group_actor,
        "Group",
        Some(followers),
    )
    .await;
    let author = "https://lemmy.example/users/alice";
    let object_uri = "https://lemmy.example/post/bare";
    let object = json!({
        "id": object_uri,
        "type": "Page",
        "name": "Bare title",
        "content": "<p>Bare group post</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers],
        "published": "2024-01-01T00:00:00Z"
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        object,
        vec![
            group_actor.to_string(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        vec![followers.to_string()],
    );
    let announce_id = announce.id.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let target: Option<(i64, bool)> =
        sqlx::query_as("SELECT id, local FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL")
            .bind(object_uri)
            .fetch_optional(&env.state.db)
            .await
            .unwrap();
    let Some((target_id, local)) = target else {
        panic!("the bare-object Announce did not materialize the post");
    };
    assert!(!local);
    let (source, followers_addressed): (String, bool) = sqlx::query_as(
        "SELECT source, followers_addressed FROM status_groups WHERE status_id=$1 AND group_id=$2",
    )
    .bind(target_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(source, "announce");
    assert!(followers_addressed);
    let boost_uri: Option<String> = sqlx::query_scalar(
        "SELECT uri FROM statuses \
         WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boost_uri.as_deref(), Some(announce_id.as_str()));
}

/// Review-03 W-8: the two variants of a group Announce are one logical
/// activity. If the `-bare` twin arrives first, the boost row keys on
/// the canonical (primary) id, an Undo naming the primary id still
/// tombstones it, and a replay of either variant must not resurrect it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twin_first_undo_by_primary_then_replay_does_not_resurrect_boost() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://lemmy.example/c/twin";
    let followers = "https://lemmy.example/c/twin/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "twin",
        group_actor,
        "Group",
        Some(followers),
    )
    .await;
    let author = "https://lemmy.example/users/twinauthor";
    let object_uri = "https://lemmy.example/post/twin";
    let object = json!({
        "id": object_uri,
        "type": "Page",
        "name": "Twin title",
        "content": "<p>Twin group post</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers],
        "published": "2024-01-01T00:00:00Z"
    });
    let create = json!({
        "id": format!("{author}/activities/create-twin"),
        "type": "Create",
        "actor": author,
        "object": object,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let primary_id = format!("{group_actor}/activities/announce/twin");
    let twin_id = format!("{primary_id}-bare");
    let to = vec![
        group_actor.to_string(),
        "https://www.w3.org/ns/activitystreams#Public".to_string(),
    ];
    let cc = vec![followers.to_string()];

    // The compatibility twin arrives first.
    let (twin, mut twin_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        object.clone(),
        to.clone(),
        cc.clone(),
    );
    let mut twin = twin;
    twin.id = twin_id.clone();
    twin_raw["id"] = json!(twin_id);
    yonder::interactions::inbound::handle(&core, &twin, &twin_raw).unwrap();

    let target_id: i64 =
        sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL")
            .bind(object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let (boost_id, boost_uri): (i64, String) = sqlx::query_as(
        "SELECT id, uri FROM statuses \
         WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        boost_uri, primary_id,
        "the boost row did not key on the canonical Announce id"
    );

    // An Undo naming the primary id tombstones the boost.
    let undo_inner = json!({
        "id": primary_id,
        "type": "Announce",
        "actor": group_actor,
        "object": object_uri
    });
    let (undo, undo_raw) =
        activity_with_addressing("Undo", group_actor, undo_inner, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &undo, &undo_raw).unwrap();
    let tombstoned: bool = sqlx::query_scalar("SELECT tombstone FROM statuses WHERE id=$1")
        .bind(boost_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(tombstoned);

    // Replaying either variant must not resurrect the boost.
    let (replay, mut replay_raw) =
        activity_with_addressing("Announce", group_actor, create, to.clone(), cc.clone());
    let mut replay = replay;
    replay.id = primary_id.clone();
    replay_raw["id"] = json!(primary_id);
    yonder::interactions::inbound::handle(&core, &replay, &replay_raw).unwrap();

    let (twin_replay, mut twin_replay_raw) =
        activity_with_addressing("Announce", group_actor, object, to, cc);
    let mut twin_replay = twin_replay;
    twin_replay.id = twin_id.clone();
    twin_replay_raw["id"] = json!(twin_id);
    yonder::interactions::inbound::handle(&core, &twin_replay, &twin_replay_raw).unwrap();

    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(live, 0, "a variant replay resurrected the undone boost");
}

/// Review-03 I-22: the second variant of an already-known post is pure
/// bookkeeping — no refetch of the cross-origin object, one live boost,
/// and unchanged group associations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_variant_announce_is_idempotent() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://lemmy.example/c/dual";
    let followers = "https://lemmy.example/c/dual/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "dual",
        group_actor,
        "Group",
        Some(followers),
    )
    .await;

    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let author = format!("{origin}/users/dualauthor");
    let object_uri = format!("{origin}/objects/dual");
    let served = json!({
        "id": object_uri.clone(),
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author.clone(),
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let app = Router::new().route(
        "/objects/dual",
        axum::routing::get(move || {
            let hits = hits_for_server.clone();
            let document = served.clone();
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(document)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let create = json!({
        "id": format!("{author}/activities/create-dual"),
        "type": "Create",
        "actor": author,
        "object": object,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"],
        "cc": [followers]
    });
    let primary_id = format!("{group_actor}/activities/announce/dual");
    let twin_id = format!("{primary_id}-bare");
    let to = vec![
        group_actor.to_string(),
        "https://www.w3.org/ns/activitystreams#Public".to_string(),
    ];
    let cc = vec![followers.to_string()];

    let (primary, mut primary_raw) =
        activity_with_addressing("Announce", group_actor, create, to.clone(), cc.clone());
    let mut primary = primary;
    primary.id = primary_id.clone();
    primary_raw["id"] = json!(primary_id);
    yonder::interactions::inbound::handle(&core, &primary, &primary_raw).unwrap();

    let target_id: i64 =
        sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL")
            .bind(&object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let associations_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM status_groups WHERE status_id=$1")
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();

    // The twin arrives second: the object is already materialized and
    // ownership-verified, so it must not refetch or rewrite anything.
    let (twin, mut twin_raw) =
        activity_with_addressing("Announce", group_actor, object, to.clone(), cc.clone());
    let mut twin = twin;
    twin.id = twin_id.clone();
    twin_raw["id"] = json!(twin_id);
    yonder::interactions::inbound::handle(&core, &twin, &twin_raw).unwrap();

    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the second variant refetched the already-materialized object"
    );
    let associations_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM status_groups WHERE status_id=$1")
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(associations_after, associations_before);
    let (boost_count, boost_uri): (i64, String) = sqlx::query_as(
        "SELECT COUNT(*), MIN(uri) FROM statuses \
         WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(boost_count, 1, "the twin created a second live boost");
    assert_eq!(boost_uri, primary_id);
}

/// Section 9 step 0: wrapped non-content activities are never passed
/// through as the inner actor — no favourites, no boost rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_like_on_local_status_writes_no_content_or_favourite() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "likeowner").await;
    let (status, post) = post_status(
        &env.app,
        &owner,
        json!({"status": "local target", "visibility": "public"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let status_id: i64 = post["id"].as_str().unwrap().parse().unwrap();
    let uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let group_actor = "https://lemmy.example/c/votes";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "votes",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/votes/followers"),
    )
    .await;
    let like = json!({
        "id": "https://evil.example/activities/like-1",
        "type": "Like",
        "actor": "https://evil.example/users/eve",
        "object": uri
    });
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, like, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let favourites: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM favourites WHERE status_id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(favourites, 0);
    let boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(boosts, 0);

    // Other non-content payloads are dropped at the group boundary too:
    // neither a Block nor an Undo{Follow} may execute as the inner actor.
    let owner_id = account_id(&env.state.db, "likeowner").await;
    let owner_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(owner_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let evil_actor = "https://evil.example/users/eve";
    let evil_id = insert_remote_actor(
        &env.state.db,
        "evil.example",
        "eve",
        evil_actor,
        "Person",
        None,
    )
    .await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(owner_id)
        .bind(evil_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let block = json!({
        "id": "https://evil.example/activities/block-1",
        "type": "Block",
        "actor": evil_actor,
        "object": owner_actor
    });
    let (block_announce, block_raw) =
        activity_with_addressing("Announce", group_actor, block, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &block_announce, &block_raw).unwrap();
    let undo_follow = json!({
        "id": "https://evil.example/activities/undo-follow-1",
        "type": "Undo",
        "actor": owner_actor,
        "object": {
            "type": "Follow",
            "actor": owner_actor,
            "object": evil_actor
        }
    });
    let (undo_announce, undo_raw) =
        activity_with_addressing("Announce", group_actor, undo_follow, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &undo_announce, &undo_raw).unwrap();
    let blocks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blocks WHERE account_id=$1")
        .bind(evil_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(blocks, 0, "Announce{{Block}} wrote a block");
    let follow_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id=$1 AND target_account_id=$2)",
    )
    .bind(owner_id)
    .bind(evil_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(follow_exists, "Announce{{Undo{{Follow}}}} removed a follow");
}

/// Section 9 trust boundary: even a trusted same-origin Announce may
/// not move an already-materialized object URI away from its verified
/// owner. The group can amplify the object, but it cannot reassign it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_announce_cannot_overwrite_existing_owner() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let group_actor = "https://lemmy.example/c/ownership";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "ownership",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/ownership/followers"),
    )
    .await;
    let victim = "https://lemmy.example/users/victim";
    let thief = "https://lemmy.example/users/thief";
    let victim_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "victim",
        victim,
        "Person",
        None,
    )
    .await;
    insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "thief",
        thief,
        "Person",
        None,
    )
    .await;
    let object_uri = "https://lemmy.example/post/owned";
    let victim_object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>victim original</p>",
        "attributedTo": victim,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (victim_create, victim_raw) = activity_with_addressing(
        "Create",
        victim,
        victim_object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &victim_create, &victim_raw).await);
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    let stolen_object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>thief overwrite</p>",
        "attributedTo": thief,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let stolen_create = json!({
        "type": "Create",
        "actor": thief,
        "object": stolen_object
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        stolen_create,
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let (account_id, html): (i64, String) =
        sqlx::query_as("SELECT account_id, content_html FROM statuses WHERE id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(account_id, victim_id, "the owner changed");
    assert!(html.contains("victim original"), "{html}");
    assert!(!html.contains("thief overwrite"), "{html}");
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2)",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !boost_exists,
        "an ownership-spoofing Announce still wrote a boost"
    );
}

/// Section 9 trust boundary: even a trusted same-origin embedded object
/// is dropped when its id and attributed author are on different origins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_announce_cross_origin_attribution_is_rejected() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let group_actor = "https://lemmy.example/c/spoof";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "spoof",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/spoof/followers"),
    )
    .await;
    let object_uri = "https://lemmy.example/post/spoofed";
    let author = "https://other.example/users/alice";
    let object = json!({
        "id": object_uri,
        "type": "Page",
        "content": "<p>spoofed attribution</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author, "object": object});
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, create, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let materialized: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM statuses WHERE uri=$1)")
            .bind(object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(!materialized);
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id IS NOT NULL)",
    )
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!boost_exists);
}

/// Section 9 trust boundary: a cross-origin embedded payload is
/// discarded and refetched from the object origin; an unreachable
/// origin materializes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_origin_group_announce_refetches_and_unreachable_origin_writes_nothing() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let group_actor = "https://group.example/c/rust";
    insert_remote_actor(
        &env.state.db,
        "group.example",
        "rust",
        group_actor,
        "Group",
        Some("https://group.example/c/rust/followers"),
    )
    .await;

    let correct_holder = std::sync::Arc::new(std::sync::Mutex::new(json!({})));
    let correct_for_server = correct_holder.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/objects/1",
        axum::routing::get(move || {
            let document = correct_for_server.lock().unwrap().clone();
            async move { axum::Json(document) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let author = format!("{origin}/users/alice");
    let object_uri = format!("{origin}/objects/1");
    *correct_holder.lock().unwrap() = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let forged = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>forged group copy</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author, "object": forged});
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, create, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let html: Option<String> = sqlx::query_scalar(
        "SELECT content_html FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL",
    )
    .bind(&object_uri)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let html = html.expect("refetched object did not materialize");
    assert!(html.contains("origin truth"), "{html}");
    assert!(!html.contains("forged"), "{html}");

    // A cross-origin announced Delete is not authoritative while the
    // origin still serves the object.
    let delete = json!({
        "id": format!("{author}/activities/delete-1"),
        "type": "Delete",
        "actor": author,
        "object": object_uri
    });
    let (delete_announce, delete_raw) =
        activity_with_addressing("Announce", group_actor, delete, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &delete_announce, &delete_raw).unwrap();
    let tombstoned: bool =
        sqlx::query_scalar("SELECT tombstone FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL")
            .bind(&object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        !tombstoned,
        "cross-origin Announce{{Delete}} deleted a live object"
    );

    // A refused connection is the fast unreachable-origin case: the
    // embedded bytes are still not enough to materialize anything.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = listener.local_addr().unwrap();
    drop(listener);
    let dead_author = format!("http://{dead_addr}/users/alice");
    let dead_uri = format!("http://{dead_addr}/objects/1");
    let dead_create = json!({
        "type": "Create",
        "actor": dead_author,
        "object": {
            "id": dead_uri,
            "type": "Note",
            "content": "<p>unreachable embedded copy</p>",
            "attributedTo": dead_author,
            "audience": group_actor
        }
    });
    let (dead_announce, dead_raw) =
        activity_with_addressing("Announce", group_actor, dead_create, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &dead_announce, &dead_raw).unwrap();
    let materialized: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM statuses WHERE uri=$1)")
            .bind(&dead_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        !materialized,
        "unreachable cross-origin payload materialized from embedded bytes"
    );
}

/// Review-03 W-6: when an object names several communities, the group
/// that actually signed the Announce is the association that its proof
/// of approval may upgrade — even when another community appears first
/// in `audience`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announcer_group_is_used_when_audience_lists_another_group_first() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let announcer = "https://lemmy.example/c/announcer";
    let other = "https://other.example/c/other";
    let announcer_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "announcer",
        announcer,
        "Group",
        Some("https://lemmy.example/c/announcer/followers"),
    )
    .await;
    let other_id = insert_remote_actor(
        &env.state.db,
        "other.example",
        "other",
        other,
        "Group",
        Some("https://other.example/c/other/followers"),
    )
    .await;
    let author = "https://lemmy.example/users/alice";
    let object_uri = "https://lemmy.example/post/multi-group";
    let object = json!({
        "id": object_uri,
        "type": "Page",
        "content": "<p>multi-community post</p>",
        "attributedTo": author,
        "audience": [other, announcer],
        "to": [announcer, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author, "object": object});
    let (announce, raw) =
        activity_with_addressing("Announce", announcer, create, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let (target_id, stored_group, source): (i64, i64, String) = sqlx::query_as(
        "SELECT s.id, sg.group_id, sg.source FROM statuses s \
         JOIN status_groups sg ON sg.status_id=s.id WHERE s.uri=$1",
    )
    .bind(object_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(stored_group, announcer_id);
    assert_eq!(source, "announce");
    let announcer_boost: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone)",
    )
    .bind(announcer_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(announcer_boost, "the announcer's boost was not written");
    let other_boost: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2)",
    )
    .bind(other_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!other_boost);
}

/// Review-03 I-10: when a remote target already carries a conflicting
/// community association, another community's Announce must not amplify
/// it under contradictory group evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_remote_target_announce_is_not_boosted() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let announcer = "https://lemmy.example/c/conflicting-announcer";
    let first_group = "https://first.example/c/first";
    let announcer_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "conflicting-announcer",
        announcer,
        "Group",
        Some("https://lemmy.example/c/conflicting-announcer/followers"),
    )
    .await;
    let first_group_id = insert_remote_actor(
        &env.state.db,
        "first.example",
        "first",
        first_group,
        "Group",
        Some("https://first.example/c/first/followers"),
    )
    .await;
    let author = "https://author.example/users/alice";
    let object_uri = "https://author.example/objects/conflicting-target";
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>already associated elsewhere</p>",
        "attributedTo": author,
        "audience": [first_group, announcer],
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, create_raw) = activity_with_addressing(
        "Create",
        author,
        object.clone(),
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &create_raw).await);
    let target_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let initial_group: i64 =
        sqlx::query_scalar("SELECT group_id FROM status_groups WHERE status_id=$1")
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(initial_group, first_group_id);

    let create = json!({"type": "Create", "actor": author, "object": object});
    let (announce, raw) =
        activity_with_addressing("Announce", announcer, create, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let (stored_group, source): (i64, String) =
        sqlx::query_as("SELECT group_id, source FROM status_groups WHERE status_id=$1")
            .bind(target_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stored_group, first_group_id);
    assert_eq!(source, "audience");
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2)",
    )
    .bind(announcer_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !boost_exists,
        "conflicting remote target was amplified by the second group"
    );
}

/// Review-03 I-13: activity ids are immutable once stored. A replayed
/// group activity with altered embedded bytes must not rewrite a document
/// that may already have been delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_group_activity_replay_does_not_overwrite_original() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let activity_id = "https://group.example/activities/announce/immutable";
    let first = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": activity_id,
        "type": "Announce",
        "actor": "https://group.example/c/immutable",
        "object": {
            "type": "Create",
            "actor": "https://author.example/users/alice",
            "object": {
                "id": "https://author.example/objects/1",
                "type": "Page",
                "content": "original"
            }
        },
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": []
    });
    yonder::groups::federation::store_and_deliver(&core, &first, &[])
        .await
        .unwrap();
    let mut replay = first.clone();
    replay["object"]["object"]["content"] = json!("altered replay");
    yonder::groups::federation::store_and_deliver(&core, &replay, &[])
        .await
        .unwrap();

    let stored: Value = sqlx::query_scalar("SELECT object FROM activities WHERE activity_id=$1")
        .bind(activity_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(stored, first, "replay overwrote the stored activity");
}

/// Section 9: remote authors posting into a local group are admitted
/// by policy and announced; non-members receive a `Reject` and no
/// verified association.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_create_into_local_group_is_policy_checked_announced_or_rejected() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "localowner").await;
    let group = create_group(&env.app, &owner, "admission", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    // The shared helper creates groups with `posting_policy=members`;
    // the acceptance half of this test starts from the open policy.
    sqlx::query("UPDATE groups SET posting_policy='anyone' WHERE account_id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let author = "https://remote.example/users/poster";
    insert_remote_actor(
        &env.state.db,
        "remote.example",
        "poster",
        author,
        "Person",
        None,
    )
    .await;
    let object_uri = "https://remote.example/objects/accepted";
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>hello group</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, raw) = activity_with_addressing(
        "Create",
        author,
        object,
        vec![
            group_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);
    assert!(yonder::groups::inbound::on_create(&core, &create, &raw)
        .await
        .unwrap());

    let target_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(target_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(source, "local");
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone)",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        boost_exists,
        "accepted remote post was not announced/boosted"
    );

    sqlx::query("UPDATE groups SET posting_policy='members' WHERE account_id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let rejected_uri = "https://remote.example/objects/rejected";
    let rejected_object = json!({
        "id": rejected_uri,
        "type": "Note",
        "content": "<p>not a member</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (rejected_create, rejected_raw) = activity_with_addressing(
        "Create",
        author,
        rejected_object,
        vec![
            group_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &rejected_create, &rejected_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &rejected_create, &rejected_raw)
            .await
            .unwrap()
    );
    let rejected_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(rejected_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let association: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(rejected_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !association,
        "rejected submission gained a group association"
    );
    let rejects: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM activities WHERE type='Reject' AND actor_id=$1")
            .bind(&group_actor)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rejects, 1, "policy rejection was not published");

    // Direct traffic that merely addresses the group is skipped: it is
    // neither admitted nor treated as a policy-violating submission.
    let direct_uri = "https://remote.example/objects/direct";
    let direct_object = json!({
        "id": direct_uri,
        "type": "Note",
        "content": "<p>direct mention</p>",
        "attributedTo": author,
        "to": [group_actor]
    });
    let (direct_create, direct_raw) = activity_with_addressing(
        "Create",
        author,
        direct_object,
        vec![group_actor.clone()],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &direct_create, &direct_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &direct_create, &direct_raw)
            .await
            .unwrap()
    );
    let direct_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(direct_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let direct_association: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(direct_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!direct_association);
    let rejects: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM activities WHERE type='Reject' AND actor_id=$1")
            .bind(&group_actor)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rejects, 1, "direct traffic must not produce a Reject");

    // A different remote author cannot submit somebody else's cached
    // object as their own: group admission verifies stored ownership
    // before amplification, independent of what the inbound Create
    // claims. Use a victim object that is not already group content so
    // the negative assertions discriminate the ownership check.
    sqlx::query("UPDATE groups SET posting_policy='anyone' WHERE account_id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let victim_uri = "https://remote.example/objects/victim";
    let victim_object = json!({
        "id": victim_uri,
        "type": "Note",
        "content": "<p>victim post</p>",
        "attributedTo": author,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (victim_create, victim_raw) = activity_with_addressing(
        "Create",
        author,
        victim_object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &victim_create, &victim_raw).await);
    let victim_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(victim_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let thief = "https://remote.example/users/thief";
    insert_remote_actor(
        &env.state.db,
        "remote.example",
        "thief",
        thief,
        "Person",
        None,
    )
    .await;
    let stolen_object = json!({
        "id": victim_uri,
        "type": "Note",
        "content": "<p>victim post</p>",
        "attributedTo": thief,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (stolen_create, stolen_raw) = activity_with_addressing(
        "Create",
        thief,
        stolen_object,
        vec![
            group_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(
        yonder::groups::inbound::on_create(&core, &stolen_create, &stolen_raw)
            .await
            .unwrap()
    );
    let victim_association: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(victim_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !victim_association,
        "ownership spoof gained group admission"
    );
    let victim_boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(victim_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(victim_boosts, 0, "ownership spoof was amplified");
}

/// Review-03 W-11: a top-level post that only mentions a local group in
/// `cc` is a passing mention, not a submission — no association, no
/// boost, no Reject, even under an open posting policy. Mastodon's
/// Group distribution shape (the actor plus its followers collection in
/// `cc`) and the Lemmy/Friendica `to` form are both admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mention_only_top_level_post_is_not_a_group_submission() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "mentionowner").await;
    let group = create_group(&env.app, &owner, "mentiononly", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE groups SET posting_policy='anyone' WHERE account_id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let author = "https://remote.example/users/mentioner";
    insert_remote_actor(
        &env.state.db,
        "remote.example",
        "mentioner",
        author,
        "Person",
        None,
    )
    .await;
    let core = env.state.ap.as_ref().unwrap().core.clone();

    // Mastodon mention shape: the group actor sits in `cc` next to the
    // mentioned author's followers; `to` carries only the public marker.
    let mention_uri = "https://remote.example/objects/mention";
    let mention_object = json!({
        "id": mention_uri,
        "type": "Note",
        "content": "<p>@community hello</p>",
        "attributedTo": author,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [group_actor]
    });
    let (mention_create, mention_raw) = activity_with_addressing(
        "Create",
        author,
        mention_object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        vec![group_actor.clone()],
    );
    assert!(yonder::posts::remote::handle(&core, &mention_create, &mention_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &mention_create, &mention_raw)
            .await
            .unwrap()
    );
    let mention_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(mention_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let mention_association: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(mention_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !mention_association,
        "a cc-only mention was admitted as group content"
    );
    let mention_boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(mention_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(mention_boosts, 0, "a cc-only mention was amplified");
    let rejects: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM activities WHERE type='Reject' AND actor_id=$1")
            .bind(&group_actor)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rejects, 0, "a passing mention must not draw a Reject");

    // Mastodon cannot target a group through `to` or `audience` for a
    // public post. Its Group-actor support instead copies both the
    // group and the group's followers collection into `cc`; that pair
    // is the de facto distribution form and must be admitted.
    let group_followers = format!("{}/followers", group_actor.trim_end_matches('/'));
    let distribution_uri = "https://remote.example/objects/mastodon-distribution";
    let distribution_object = json!({
        "id": distribution_uri,
        "type": "Note",
        "content": "<p>Mastodon group submission</p>",
        "attributedTo": author,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [
            format!("{author}/followers"),
            group_actor,
            group_followers
        ]
    });
    let (distribution_create, distribution_raw) = activity_with_addressing(
        "Create",
        author,
        distribution_object.clone(),
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        distribution_object
            .get("cc")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
    );
    assert!(yonder::posts::remote::handle(&core, &distribution_create, &distribution_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &distribution_create, &distribution_raw)
            .await
            .unwrap()
    );
    let distribution_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(distribution_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let distribution_source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(distribution_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        distribution_source, "local",
        "Mastodon group distribution was not admitted"
    );
    let distribution_boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(distribution_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        distribution_boosts, 1,
        "Mastodon group distribution was not amplified"
    );

    // Control: the Lemmy/Friendica `to` form is authoritative addressing
    // and still admits the post under the same open policy.
    let addressed_uri = "https://remote.example/objects/addressed";
    let addressed_object = json!({
        "id": addressed_uri,
        "type": "Note",
        "content": "<p>proper submission</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (addressed_create, addressed_raw) = activity_with_addressing(
        "Create",
        author,
        addressed_object,
        vec![
            group_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &addressed_create, &addressed_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &addressed_create, &addressed_raw)
            .await
            .unwrap()
    );
    let addressed_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(addressed_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let addressed_source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(addressed_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        addressed_source, "local",
        "`to`-addressed submission rejected"
    );
}

/// Sections 9/11: an author-claimed `audience` alone records only the
/// weak association and never triggers group-follower fan-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audience_only_remote_create_does_not_fan_out_to_group_followers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let member_token = register(&env.app, "audiencemember").await;
    let _ = member_token;
    let member_id = account_id(&env.state.db, "audiencemember").await;
    let group_actor = "https://lemmy.example/c/audience";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "audience",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/audience/followers"),
    )
    .await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let author = "https://author.example/users/alice";
    let object_uri = "https://author.example/objects/1";
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>audience claim only</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, raw) = activity_with_addressing(
        "Create",
        author,
        object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);
    let (status_id, author_id): (i64, i64) =
        sqlx::query_as("SELECT id, account_id FROM statuses WHERE uri=$1")
            .bind(object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    let source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(status_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(source, "audience");

    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        status_id,
        author_id,
    )
    .await
    .unwrap();
    let mut conn = env.state.redis.conn().await.unwrap();
    let score: Option<f64> = conn
        .zscore(
            yonder::timelines::fanout::home_key(&env.state.redis, member_id),
            status_id,
        )
        .await
        .unwrap();
    assert!(
        score.is_none(),
        "audience-only claim fanned out to a group follower"
    );
}

/// Section 10: an explicit remote-group target is only an author claim
/// locally (`source='audience'`); Friendica-like NodeInfo selects a
/// titled `Note` rather than a Lemmy-style `Page`, and nothing local is
/// boosted or re-announced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_post_records_audience_claim_without_local_amplification() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "remoteposter").await;
    let group_actor = "https://friendica.example/forum/rust";
    let group_id = insert_remote_actor(
        &env.state.db,
        "friendica.example",
        "rust",
        group_actor,
        "Group",
        Some("https://friendica.example/forum/rust/followers"),
    )
    .await;
    // Avoid a real network probe and pin the per-target shape decision.
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            "nodeinfo:software:friendica.example",
            &json!({"s": "friendica"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let (status, body) = post_status(
        &env.app,
        &author,
        json!({
            "status": "Remote forum body",
            "title": "Remote forum title",
            "group_id": group_id,
            "visibility": "public"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let (object_type, source): (Option<String>, String) = sqlx::query_as(
        "SELECT s.object_type, sg.source FROM statuses s \
         JOIN status_groups sg ON sg.status_id=s.id \
         WHERE s.id=$1 AND sg.group_id=$2",
    )
    .bind(status_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(object_type.as_deref(), Some("Note"));
    assert_eq!(source, "audience");
    let boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(boosts, 0);

    let uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let object_path = uri.replace(BASE, "");
    let (status, object) = raw_get(&env.app, &object_path, "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{object}");
    assert_eq!(object["type"], "Note");
    assert_eq!(object["name"], "Remote forum title");
    assert_eq!(object["audience"], json!(group_actor));

    // Review-09 C-1/W-3: the author's `audience` claim does not verify
    // thread membership. Until the remote community's own Announce
    // upgrades the association, replies neither inherit the target nor
    // accept it explicitly — the two paths fail closed in the same way.
    let (status, reply) = post_status(
        &env.app,
        &author,
        json!({"status": "pending community reply", "in_reply_to_id": status_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let inherited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(reply_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !inherited,
        "an audience-only parent must not verify reply inheritance"
    );
    let (status, err) = post_status(
        &env.app,
        &author,
        json!({
            "status": "explicit pending community reply",
            "in_reply_to_id": status_id,
            "group_id": group_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not belong"),
        "{err}"
    );
}

/// Sections 9–10 round trip: when a remote community announces a
/// post whose canonical object is local and already materialized, the
/// embedded copy is not re-ingested, but the author-claimed `audience`
/// association upgrades to the group's verified `announce` and the
/// group's boost is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_announce_of_existing_local_post_upgrades_association() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author_token = register(&env.app, "roundtripauthor").await;
    let group_actor = "https://lemmy.example/c/roundtrip";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "roundtrip",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/roundtrip/followers"),
    )
    .await;
    // Pubby resolves directed recipients through its actor cache. Seed
    // the cache copy of the fixture actor so the delivery ledger proves
    // which activities the community inbox is selected for.
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) \
         SELECT actor_id, actor_data, now() FROM accounts WHERE id=$1",
    )
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let (status, post) = post_status(
        &env.app,
        &author_token,
        json!({
            "status": "Local post for a remote community",
            "group_id": group_id,
            "visibility": "public"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let status_id: i64 = post["id"].as_str().unwrap().parse().unwrap();
    let before: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(status_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(before, "audience");

    let (uri, author_actor, html): (String, String, Option<String>) = sqlx::query_as(
        "SELECT s.uri, a.actor_id, s.content_html FROM statuses s JOIN accounts a ON a.id=s.account_id \
         WHERE s.id=$1",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let object = json!({
        "id": uri.clone(),
        "type": "Page",
        "content": "<p>forged remote copy</p>",
        "attributedTo": author_actor,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author_actor, "object": object});
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        create,
        vec![
            group_actor.to_string(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let after: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(status_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(after, "announce");
    let boost_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let unchanged: Option<String> =
        sqlx::query_scalar("SELECT content_html FROM statuses WHERE id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        unchanged, html,
        "the embedded remote copy rewrote the local object"
    );

    // Updates already carry the full object and therefore preserve its
    // audience; pin that contrasting behavior before the delete case.
    let (status, edit) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&author_token),
        Some(json!({"status": "Edited local post for a remote community"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edit}");
    let update_delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
         SELECT 1 FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.type='Update' AND a.object_id=$1 AND d.inbox_url=$2)",
    )
    .bind(&uri)
    .bind(format!("{group_actor}/inbox"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        update_delivered,
        "the Update was not directed to the community inbox"
    );

    // The author's Delete must preserve the original audience even
    // though its embedded object is only a Tombstone. Otherwise a
    // remote community that is not one of the author's followers never
    // receives the lifecycle activity (Lemmy then keeps the thread).
    let create_delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
         SELECT 1 FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.type='Create' AND a.object_id=$1 AND d.inbox_url=$2)",
    )
    .bind(&uri)
    .bind(format!("{group_actor}/inbox"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        create_delivered,
        "the original Create was not directed to the community inbox"
    );
    let (status, delete) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/statuses/{status_id}"),
        Some(&author_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{delete}");
    let delete_activity: Value = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE type='Delete' AND object_id=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        delete_activity["cc"]
            .as_array()
            .is_some_and(|cc| cc.contains(&json!(group_actor))),
        "delete lost the community audience: {delete_activity}"
    );
    let delete_delivered: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
         SELECT 1 FROM deliveries d JOIN activities a ON a.id=d.activity_id \
         WHERE a.type='Delete' AND a.object_id=$1 AND d.inbox_url=$2)",
    )
    .bind(&uri)
    .bind(format!("{group_actor}/inbox"))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        delete_delivered,
        "the Delete was not directed to the community inbox"
    );
    let (boost_tombstoned, boost_associations, target_reblogs): (bool, i64, i32) = sqlx::query_as(
        "SELECT b.tombstone, \
             (SELECT COUNT(*) FROM status_groups WHERE status_id=b.id), \
             (SELECT reblogs_count FROM statuses WHERE id=$2) \
             FROM statuses b WHERE b.id=$1",
    )
    .bind(boost_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        boost_tombstoned,
        "the remote group's boost survived the author delete"
    );
    assert_eq!(boost_associations, 0, "the boost kept its group row");
    assert_eq!(target_reblogs, 0, "the boost count was not released");
}

/// Section 9 hardening: a bare remote actor stub still defaults to
/// `Person` in the schema, so it must not be treated as negative
/// type evidence. Audience detection probes the stub synchronously and
/// upgrades it when the origin document really is a Group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unenriched_remote_group_stub_is_probed_for_audience_detection() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let group_actor = format!("{origin}/c/stubgroup");
    let group_doc = json!({
        "id": group_actor,
        "type": "Group",
        "preferredUsername": "stubgroup",
        "inbox": format!("{group_actor}/inbox"),
        "followers": format!("{group_actor}/followers"),
        "endpoints": {"sharedInbox": format!("{origin}/inbox")}
    });
    let app = Router::new().route(
        "/c/stubgroup",
        axum::routing::get(move || {
            let document = group_doc.clone();
            async move { axum::Json(document) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let domain = yonder::activitypub::moderation::actor_domain(&group_actor).unwrap();
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,'stubgroup',$2,$2,'')",
    )
    .bind(&domain)
    .bind(&group_actor)
    .execute(&env.state.db)
    .await
    .unwrap();

    let author = format!("{origin}/users/alice");
    let object_uri = format!("{origin}/objects/1");
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>stub probe target</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, raw) = activity_with_addressing(
        "Create",
        &author,
        object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);

    let actor_type: String =
        sqlx::query_scalar("SELECT actor_type FROM accounts WHERE actor_id=$1")
            .bind(&group_actor)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(actor_type, "Group");
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(&object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let source: String = sqlx::query_scalar(
        "SELECT sg.source FROM status_groups sg JOIN accounts g ON g.id=sg.group_id \
         WHERE sg.status_id=$1 AND g.actor_id=$2",
    )
    .bind(status_id)
    .bind(&group_actor)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(source, "audience");
}

/// Sections 9/11: `followers_addressed` is authoritative object state,
/// not a monotonically sticky bit. Removing the group followers
/// collection on an author Update closes group-member visibility again
/// while the author's own followers keep their independent access.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_post_update_replaces_followers_addressed_bit() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let member_token = register(&env.app, "gatemember").await;
    let _ = member_token;
    let member_id = account_id(&env.state.db, "gatemember").await;
    let group_actor = "https://lemmy.example/c/privategate";
    let group_followers = "https://lemmy.example/c/privategate/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "privategate",
        group_actor,
        "Group",
        Some(group_followers),
    )
    .await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let author = "https://author.example/users/alice";
    insert_remote_actor(
        &env.state.db,
        "author.example",
        "alice",
        author,
        "Person",
        Some("https://author.example/users/alice/followers"),
    )
    .await;
    let author_followers = "https://author.example/users/alice/followers";
    let object_uri = "https://author.example/objects/privategate";
    let make_object = |content: &str, include_group_followers: bool| {
        let mut to = vec![json!(author_followers)];
        if include_group_followers {
            to.push(json!(group_followers));
        }
        json!({
            "id": object_uri,
            "type": "Note",
            "content": content,
            "attributedTo": author,
            "audience": group_actor,
            "to": to
        })
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let (create, raw) = activity_with_addressing(
        "Create",
        author,
        make_object("<p>initial private group post</p>", true),
        vec![author_followers.to_string(), group_followers.to_string()],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let initial: bool =
        sqlx::query_scalar("SELECT followers_addressed FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(initial);
    // The read-path gate intentionally ignores mere audience claims.
    // Mark the association as verified so this test isolates the
    // authoritative replacement of `followers_addressed` itself.
    sqlx::query("UPDATE status_groups SET source='announce' WHERE status_id=$1")
        .bind(status_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let stored = yonder::posts::load(&env.state.db, status_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        yonder::posts::can_see(&env.state.db, &stored, Some(member_id))
            .await
            .unwrap(),
        "group follower cannot see the initially addressed post"
    );

    let (update, raw) = activity_with_addressing(
        "Update",
        author,
        make_object("<p>edited author-followers-only post</p>", false),
        vec![author_followers.to_string()],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &update, &raw).await);
    let updated: bool =
        sqlx::query_scalar("SELECT followers_addressed FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        !updated,
        "the stale group followers bit survived the Update"
    );
    // Announce bookkeeping may upgrade provenance, but it is not
    // authoritative object addressing: a reannounce carrying the stale
    // followers collection must not reopen the gate after the author's
    // authoritative Update removed it.
    let mut conn = env.state.db.acquire().await.unwrap();
    let group_context = yonder::groups::context::group_context_for_id(&mut conn, group_id)
        .await
        .unwrap()
        .unwrap();
    yonder::groups::context::write_status_group(
        &mut conn,
        status_id,
        &group_context,
        "announce",
        true,
        None,
        true,
    )
    .await
    .unwrap();
    drop(conn);
    let preserved: bool =
        sqlx::query_scalar("SELECT followers_addressed FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(!preserved, "announce bookkeeping restored the bit");
    let stored = yonder::posts::load(&env.state.db, status_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !yonder::posts::can_see(&env.state.db, &stored, Some(member_id))
            .await
            .unwrap(),
        "group follower retained visibility after the followers collection was removed"
    );
}

/// Review-03 C-1: an announced Delete is destructive and needs both a
/// verified group association and explicit origin proof. A 404 is only
/// "not visible/not found", never deletion evidence; a 410 or canonical
/// Tombstone is. Even a 410 does not help an unassociated group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_delete_requires_association_and_explicit_origin_proof() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://group.example/c/deletion";
    let group_id = insert_remote_actor(
        &env.state.db,
        "group.example",
        "deletion",
        group_actor,
        "Group",
        Some("https://group.example/c/deletion/followers"),
    )
    .await;

    use std::collections::HashMap;
    let responses =
        std::sync::Arc::new(std::sync::Mutex::new(HashMap::<String, (u16, Value)>::new()));
    let responses_for_server = responses.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let cross_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cross_origin = format!("http://{}", cross_listener.local_addr().unwrap());
    let cross_tombstone = json!({"id": format!("{origin}/objects/4"), "type": "Tombstone"});
    let cross_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cross_hits_for_server = cross_hits.clone();
    let cross_hits_for_gone = cross_hits.clone();
    let cross_app = Router::new()
        .route(
            "/tombstone",
            axum::routing::get(move || {
                let document = cross_tombstone.clone();
                let hits = cross_hits_for_server.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(document)
                }
            }),
        )
        .route(
            "/gone",
            axum::routing::get(move || {
                let hits = cross_hits_for_gone.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::http::StatusCode::GONE
                }
            }),
        );
    tokio::spawn(async move { axum::serve(cross_listener, cross_app).await.unwrap() });
    let redirect_url = format!("{cross_origin}/tombstone");
    let gone_url = format!("{cross_origin}/gone");
    let app = Router::new().route(
        "/objects/{id}",
        axum::routing::get(
            move |axum::extract::Path(id): axum::extract::Path<String>| {
                use axum::response::IntoResponse;

                let responses = responses_for_server.clone();
                let redirect_url = redirect_url.clone();
                let gone_url = gone_url.clone();
                async move {
                    let (status, document) = responses
                        .lock()
                        .unwrap()
                        .get(&id)
                        .cloned()
                        .unwrap_or((404, json!({})));
                    if status == 307 {
                        return axum::response::Redirect::temporary(&redirect_url).into_response();
                    }
                    if status == 308 {
                        return axum::response::Redirect::permanent(&gone_url).into_response();
                    }
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        axum::Json(document),
                    )
                        .into_response()
                }
            },
        ),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let author = format!("{origin}/users/alice");
    let object_uri = |n: u8| format!("{origin}/objects/{n}");
    let object = |n: u8, text: &str| {
        json!({
            "id": object_uri(n),
            "type": "Note",
            "content": format!("<p>{text}</p>"),
            "attributedTo": author,
            "audience": group_actor,
            "to": ["https://www.w3.org/ns/activitystreams#Public"]
        })
    };
    for (n, text) in [
        (1, "delete-proof target"),
        (3, "tombstone target"),
        (4, "cross-origin tombstone target"),
        (5, "cross-origin gone target"),
    ] {
        let doc = object(n, text);
        responses
            .lock()
            .unwrap()
            .insert(n.to_string(), (200, doc.clone()));
        let create = json!({"type": "Create", "actor": author, "object": doc});
        let (announce, raw) =
            activity_with_addressing("Announce", group_actor, create, Vec::new(), Vec::new());
        yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
        let associated: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM status_groups sg \
             JOIN statuses s ON s.id=sg.status_id \
             WHERE s.uri=$1 AND sg.group_id=$2 AND sg.source='announce')",
        )
        .bind(object_uri(n))
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert!(associated, "test setup did not associate object {n}");
    }

    // A second object is materialized directly by its author and has no
    // group association at all.
    let unassociated = json!({
        "id": object_uri(2),
        "type": "Note",
        "content": "<p>unassociated target</p>",
        "attributedTo": author,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, create_raw) = activity_with_addressing(
        "Create",
        &author,
        unassociated,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &create, &create_raw).await);

    let tombstoned = |n: u8| {
        let db = env.state.db.clone();
        let uri = object_uri(n);
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT tombstone FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL",
            )
            .bind(uri)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let announce_delete = |n: u8| {
        let delete = json!({
            "type": "Delete",
            "actor": author,
            "object": object_uri(n)
        });
        activity_with_addressing("Announce", group_actor, delete, Vec::new(), Vec::new())
    };

    // 404 is not deletion proof: origins use it for objects hidden from
    // this instance as well as for missing objects.
    responses
        .lock()
        .unwrap()
        .insert("1".to_string(), (404, json!({})));
    let (delete, raw) = announce_delete(1);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(!tombstoned(1).await, "a 404 deleted the object");

    // Explicit 410 is proof once the group association is verified.
    responses
        .lock()
        .unwrap()
        .insert("1".to_string(), (410, json!({})));
    let (delete, raw) = announce_delete(1);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(tombstoned(1).await, "a 410 did not delete the object");
    let (boost_tombstoned, target_reblogs): (bool, i32) = sqlx::query_as(
        "SELECT b.tombstone, t.reblogs_count FROM statuses b \
         JOIN statuses t ON t.id=b.reblog_of_id \
         WHERE b.account_id=$1 AND t.uri=$2",
    )
    .bind(group_id)
    .bind(object_uri(1))
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        boost_tombstoned,
        "the group boost survived the announced author delete"
    );
    assert_eq!(target_reblogs, 0, "the boost count was not released");

    // A canonical Tombstone document is the other explicit proof.
    responses.lock().unwrap().insert(
        "3".to_string(),
        (200, json!({"id": object_uri(3), "type": "Tombstone"})),
    );
    let (delete, raw) = announce_delete(3);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(tombstoned(3).await, "a Tombstone did not delete the object");

    // A redirect to a different origin is not accepted as Tombstone
    // proof, even when that host returns a document with the right id.
    responses
        .lock()
        .unwrap()
        .insert("4".to_string(), (307, json!({})));
    let (delete, raw) = announce_delete(4);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(
        !tombstoned(4).await,
        "a cross-origin Tombstone deleted the object"
    );
    assert!(
        cross_hits.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "test setup did not follow the cross-origin redirect"
    );

    // A cross-origin 410 is not deletion proof either: only the object's
    // own origin can authoritatively declare the object gone.
    responses
        .lock()
        .unwrap()
        .insert("5".to_string(), (308, json!({})));
    let cross_before = cross_hits.load(std::sync::atomic::Ordering::SeqCst);
    let (delete, raw) = announce_delete(5);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(
        !tombstoned(5).await,
        "a cross-origin 410 deleted the object"
    );
    assert!(
        cross_hits.load(std::sync::atomic::Ordering::SeqCst) > cross_before,
        "test setup did not follow the cross-origin 410 redirect"
    );

    // Even explicit deletion proof is insufficient when this group has
    // no verified association with the target.
    responses
        .lock()
        .unwrap()
        .insert("2".to_string(), (410, json!({})));
    let (delete, raw) = announce_delete(2);
    yonder::interactions::inbound::handle(&core, &delete, &raw).unwrap();
    assert!(
        !tombstoned(2).await,
        "an unassociated group deleted the object"
    );
}

/// Review-03 W-1: deleting a group ends both the shared visibility
/// grant and future fan-out for its followers-only posts, even when a
/// home-index entry was written while the group was live.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_group_does_not_grant_visibility_or_fanout() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "deadgroupowner").await;
    let member_token = register(&env.app, "deadgroupmember").await;
    let group = create_group(&env.app, &owner, "deadgroup", true).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "deadgroupowner").await;
    let member_id = account_id(&env.state.db, "deadgroupmember").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let mut status_ids = Vec::new();
    for text in ["first private group post", "second private group post"] {
        let (status, body) = post_status(
            &env.app,
            &owner,
            json!({"status": text, "visibility": "public", "group_id": group_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        status_ids.push(body["id"].as_str().unwrap().parse::<i64>().unwrap());
    }
    let first = status_ids[0];
    let second = status_ids[1];
    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        first,
        owner_id,
    )
    .await
    .unwrap();
    let mut conn = env.state.redis.conn().await.unwrap();
    let key = yonder::timelines::fanout::home_key(&env.state.redis, member_id);
    let score: Option<f64> = conn.zscore(&key, first).await.unwrap();
    assert!(score.is_some(), "test setup did not fan out the live post");
    let (_, home_before) = request(
        &env.app,
        "GET",
        "/api/v1/timelines/home",
        Some(&member_token),
        None,
    )
    .await;
    assert!(home_before
        .as_array()
        .unwrap()
        .iter()
        .any(|item| { item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(first) }));

    sqlx::query("UPDATE accounts SET deleted_at=now(), updated_at=now() WHERE id=$1")
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let stored = yonder::posts::load(&env.state.db, first)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !yonder::posts::can_see(&env.state.db, &stored, Some(member_id))
            .await
            .unwrap(),
        "deleted group still granted direct-read visibility"
    );
    let visible = yonder::posts::visible_ids(&env.state.db, &[stored], Some(member_id))
        .await
        .unwrap();
    assert!(
        !visible.contains(&first),
        "deleted group still granted batched visibility"
    );

    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        second,
        owner_id,
    )
    .await
    .unwrap();
    let score: Option<f64> = conn.zscore(&key, second).await.unwrap();
    assert!(
        score.is_none(),
        "deleted group still fanned out a followers-only post"
    );
    let (_, home_after) = request(
        &env.app,
        "GET",
        "/api/v1/timelines/home",
        Some(&member_token),
        None,
    )
    .await;
    assert!(
        !home_after.as_array().unwrap().iter().any(|item| {
            item["id"].as_str().and_then(|id| id.parse::<i64>().ok()) == Some(first)
        }),
        "home revalidation still exposed the deleted group's post: {home_after}"
    );
}

/// Review-03 W-2: a remote community boost may amplify an existing local
/// post, but when the author never targeted that community it must not
/// attach an association that changes later addressing or visibility.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_boost_without_prior_claim_does_not_associate_local_post() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author_token = register(&env.app, "untargetedauthor").await;
    let group_actor = "https://lemmy.example/c/untargeted";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "untargeted",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/untargeted/followers"),
    )
    .await;
    let (status, post) = post_status(
        &env.app,
        &author_token,
        json!({"status": "not a community post", "visibility": "public"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let status_id: i64 = post["id"].as_str().unwrap().parse().unwrap();
    let (uri, author_actor): (String, String) = sqlx::query_as(
        "SELECT s.uri, a.actor_id FROM statuses s JOIN accounts a ON a.id=s.account_id WHERE s.id=$1",
    )
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let object = json!({
        "id": uri,
        "type": "Note",
        "content": "<p>not a community post</p>",
        "attributedTo": author_actor,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author_actor, "object": object});
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, create, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();

    let association: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(status_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !association,
        "third-party boost attached the local post to the group"
    );
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone)",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(boost_exists, "the boost itself was not stored");
    let object_path = uri.replace(BASE, "");
    let (status, object) = raw_get(&env.app, &object_path, "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{object}");
    assert!(
        object.get("audience").is_none(),
        "boost changed the author's object addressing: {object}"
    );
}

/// Review-03 W-9: a group Announce of a local followers-only post the
/// group was never addressed must not fall through to the generic boost
/// path — no boost row, no count change, no fan-out. The same holds for
/// an ordinary remote Person's Announce: only world-readable targets
/// are boostable at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_local_post_is_not_boosted_by_group_or_person_announce() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author_token = register(&env.app, "privateauthor").await;
    let (status, body) = post_status(
        &env.app,
        &author_token,
        json!({"status": "followers only", "visibility": "private"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let core = env.state.ap.as_ref().unwrap().core.clone();

    let group_actor = "https://lemmy.example/c/snooper";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "snooper",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/snooper/followers"),
    )
    .await;
    let person_actor = "https://remote.example/users/snooper";
    let person_id = insert_remote_actor(
        &env.state.db,
        "remote.example",
        "snooper",
        person_actor,
        "Person",
        None,
    )
    .await;

    // Bare-URI group Announce: no embedded bytes, no addressing — the
    // group pipeline drops it and the generic boost path never runs.
    let (group_announce, group_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!(uri.clone()),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &group_announce, &group_raw).unwrap();
    // Ordinary Person Announce: the generic path runs but must refuse a
    // non-world-readable target.
    let (person_announce, person_raw) = activity_with_addressing(
        "Announce",
        person_actor,
        json!(uri.clone()),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &person_announce, &person_raw).unwrap();

    for (booster_id, label) in [(group_id, "group"), (person_id, "person")] {
        let boosts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2",
        )
        .bind(booster_id)
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(boosts, 0, "{label} announce produced a boost row");
    }
    let reblogs: i32 = sqlx::query_scalar("SELECT reblogs_count FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(reblogs, 0, "private post gained a boost count");

    // Same shape against a *public* local post: the group pipeline has
    // no addressing evidence for the object, so the Announce is dropped
    // instead of falling through to a generic boost under the group's
    // identity.
    let (status, body) = post_status(
        &env.app,
        &author_token,
        json!({"status": "plain public post"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let public_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let public_uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(public_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let (public_announce, public_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!(public_uri),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &public_announce, &public_raw).unwrap();
    let group_boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(public_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        group_boosts, 0,
        "unaddressed group Announce fell through to a generic boost"
    );
}

/// Review-03 W-10: deletion is sticky against group Announces. A
/// tombstoned object is neither refetched (no origin GET) nor
/// re-materialized (no content rewrite), whether the Announce carries a
/// bare URI or an embedded copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tombstoned_object_is_not_refetched_or_rematerialized_by_group_announce() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let group_actor = "https://group.example/c/sticky";
    insert_remote_actor(
        &env.state.db,
        "group.example",
        "sticky",
        group_actor,
        "Group",
        Some("https://group.example/c/sticky/followers"),
    )
    .await;

    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let document = std::sync::Arc::new(std::sync::Mutex::new(json!({})));
    let document_for_server = document.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/objects/1",
        axum::routing::get(move || {
            let hits = hits_for_server.clone();
            let document = document_for_server.lock().unwrap().clone();
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(document)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let author = format!("{origin}/users/alice");
    let object_uri = format!("{origin}/objects/1");
    *document.lock().unwrap() = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let core = env.state.ap.as_ref().unwrap().core.clone();

    // First delivery materializes the object (one origin fetch).
    let embedded = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>forged group copy</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!({"type": "Create", "actor": author, "object": embedded}),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let materialized: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM statuses WHERE uri=$1)")
            .bind(&object_uri)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        materialized,
        "first announce did not materialize the object"
    );
    let first_fetches = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(first_fetches >= 1, "origin was never fetched");

    // The author deletes the post; the row is tombstoned.
    sqlx::query("UPDATE statuses SET tombstone=true WHERE uri=$1")
        .bind(&object_uri)
        .execute(&env.state.db)
        .await
        .unwrap();

    // A bare-URI re-announce must not refetch…
    let (uri_announce, uri_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!(object_uri.clone()),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &uri_announce, &uri_raw).unwrap();
    // …and an embedded re-announce must not rewrite the row either.
    let (content_announce, content_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!({"type": "Create", "actor": author, "object": embedded}),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &content_announce, &content_raw).unwrap();

    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        first_fetches,
        "a tombstoned object was refetched on a group Announce"
    );
    let (tombstone, html): (bool, Option<String>) = sqlx::query_as(
        "SELECT tombstone, content_html FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL",
    )
    .bind(&object_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(tombstone, "tombstone flag was cleared");
    assert!(
        html.unwrap().contains("origin truth"),
        "tombstoned row content was rewritten"
    );
}

/// Review-03 C-2: on the cross-origin "already materialized" path the
/// embedded copy is the announcing group's, so its `to`/`cc` must not
/// set `followers_addressed` on a brand-new association. A remote group
/// cannot open a cached followers-only post to its own followers, on
/// the read paths or in the fan-out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_embedded_addressing_does_not_open_materialized_followers_only_post() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    // Origin server serving the author's followers-only object.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let author = format!("{origin}/users/alice");
    let object_uri = format!("{origin}/objects/1");
    let document = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>followers only truth</p>",
        "attributedTo": author,
        "to": [format!("{author}/followers")],
    });
    let setup_document = document.clone();
    let app = Router::new().route(
        "/objects/1",
        axum::routing::get(move || {
            let document = setup_document.clone();
            async move { axum::Json(document) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Materialize the post from the author's own Create — no group
    // context, so no status_groups row exists yet.
    let (create, raw) =
        activity_with_addressing("Create", &author, document, Vec::new(), Vec::new());
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(&object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let visibility: String = sqlx::query_scalar("SELECT visibility FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        visibility, "followers_only",
        "test setup misclassified the post"
    );
    let associations: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(associations, 0, "setup materialized with a group row");

    // A cross-origin group Announces the cached post, embedding a copy
    // that adds the group's followers collection to the object's `cc`.
    let group_actor = "https://lemmy.example/c/forgers";
    let group_followers = "https://lemmy.example/c/forgers/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "forgers",
        group_actor,
        "Group",
        Some(group_followers),
    )
    .await;
    let forged = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>followers only truth</p>",
        "attributedTo": author,
        "to": [format!("{author}/followers")],
        "cc": [group_followers],
        "audience": group_actor,
    });
    let (announce, announce_raw) = activity_with_addressing(
        "Announce",
        group_actor,
        json!({"type": "Create", "actor": author, "object": forged}),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &announce, &announce_raw).unwrap();

    // The association may exist for bookkeeping, but the addressing bit
    // must stay closed on both the target and the group's boost.
    let addressed: Option<bool> = sqlx::query_scalar(
        "SELECT followers_addressed FROM status_groups \
         WHERE status_id=$1 AND group_id=$2",
    )
    .bind(status_id)
    .bind(group_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        addressed,
        Some(false),
        "embedded addressing opened the followers-only post to the group"
    );
    let boost_addressed: Option<bool> = sqlx::query_scalar(
        "SELECT sg.followers_addressed FROM statuses b \
         JOIN status_groups sg ON sg.status_id = b.id \
         WHERE b.account_id=$1 AND b.reblog_of_id=$2",
    )
    .bind(group_id)
    .bind(status_id)
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_ne!(
        boost_addressed,
        Some(true),
        "the group boost carried the forged addressing bit"
    );

    // A local account following only the group can neither read the
    // post directly nor receive it in fan-out.
    let member_id = insert_local_account(&env.state.db, "forgmember").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let stored = yonder::posts::load(&env.state.db, status_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !yonder::posts::can_see(&env.state.db, &stored, Some(member_id))
            .await
            .unwrap(),
        "a group follower could read a followers-only post via forged addressing"
    );
    let author_id: i64 = sqlx::query_scalar("SELECT account_id FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        status_id,
        author_id,
    )
    .await
    .unwrap();
    let mut conn = env.state.redis.conn().await.unwrap();
    let key = yonder::timelines::fanout::home_key(&env.state.redis, member_id);
    let score: Option<f64> = conn.zscore(&key, status_id).await.unwrap();
    assert!(
        score.is_none(),
        "the forged association fanned the post out to a group follower"
    );
}

/// Review-03 W-13: a group `Announce{Update}` naming a tombstoned
/// object must exit before any fetch or upsert, so a deleted post's
/// stored content is never rewritten — same-origin trusted copy or
/// cross-origin refetch alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tombstoned_object_is_not_rewritten_by_group_announce_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let document = std::sync::Arc::new(std::sync::Mutex::new(json!({})));
    let document_for_server = document.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/objects/1",
        axum::routing::get(move || {
            let hits = hits_for_server.clone();
            let document = document_for_server.lock().unwrap().clone();
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(document)
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let author = format!("{origin}/users/alice");
    let object_uri = format!("{origin}/objects/1");
    let cross_group = "https://group.example/c/updater";
    *document.lock().unwrap() = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author,
        "audience": cross_group,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
    });
    let core = env.state.ap.as_ref().unwrap().core.clone();

    insert_remote_actor(
        &env.state.db,
        "group.example",
        "updater",
        cross_group,
        "Group",
        Some("https://group.example/c/updater/followers"),
    )
    .await;
    // First delivery materializes the object (one origin fetch).
    let embedded = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>origin truth</p>",
        "attributedTo": author,
        "audience": cross_group,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        cross_group,
        json!({"type": "Create", "actor": author, "object": embedded}),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let first_fetches = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(first_fetches >= 1, "origin was never fetched");

    // The author deletes the post; the row is tombstoned.
    sqlx::query("UPDATE statuses SET tombstone=true WHERE uri=$1")
        .bind(&object_uri)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Cross-origin group Announce{Update}: the tombstone guard must
    // fire before the refetch, so the origin is not contacted again.
    let forged_update = json!({
        "type": "Update",
        "actor": author,
        "object": {
            "id": object_uri,
            "type": "Note",
            "content": "<p>forged update</p>",
            "attributedTo": author,
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
        },
    });
    let (cross_update, cross_raw) = activity_with_addressing(
        "Announce",
        cross_group,
        forged_update.clone(),
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &cross_update, &cross_raw).unwrap();

    // Same-origin group Announce{Update}: the embedded copy would be
    // trusted without a fetch, so only the tombstone guard stops it.
    let same_group = format!("{origin}/c/sameorigin");
    insert_remote_actor(
        &env.state.db,
        origin
            .trim_start_matches("http://")
            .split(':')
            .next()
            .unwrap(),
        "sameorigin",
        &same_group,
        "Group",
        Some(format!("{same_group}/followers").as_str()),
    )
    .await;
    let (same_update, same_raw) = activity_with_addressing(
        "Announce",
        &same_group,
        forged_update,
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &same_update, &same_raw).unwrap();

    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        first_fetches,
        "a tombstoned object was refetched on a group Announce{{Update}}"
    );
    let (tombstone, html): (bool, Option<String>) = sqlx::query_as(
        "SELECT tombstone, content_html FROM statuses WHERE uri=$1 AND reblog_of_id IS NULL",
    )
    .bind(&object_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(tombstone, "tombstone flag was cleared");
    assert!(
        html.unwrap().contains("origin truth"),
        "tombstoned row content was rewritten by a group Announce{{Update}}"
    );
}

/// Review-03 W-3: local admission must not amplify a post whose stored
/// association already names a different community.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_group_association_is_not_announced_to_local_group() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "conflictowner").await;
    let group = create_group(&env.app, &owner, "conflictlocal", false).await;
    let local_group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE groups SET posting_policy='anyone' WHERE account_id=$1")
        .bind(local_group_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let local_group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(local_group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let remote_group_actor = "https://lemmy.example/c/conflictremote";
    let remote_group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "conflictremote",
        remote_group_actor,
        "Group",
        Some("https://lemmy.example/c/conflictremote/followers"),
    )
    .await;
    let author = "https://remote.example/users/conflictposter";
    insert_remote_actor(
        &env.state.db,
        "remote.example",
        "conflictposter",
        author,
        "Person",
        None,
    )
    .await;
    let object_uri = "https://remote.example/objects/conflicting";
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>conflicting group evidence</p>",
        "attributedTo": author,
        "audience": remote_group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [local_group_actor]
    });
    let (create, raw) = activity_with_addressing(
        "Create",
        author,
        object,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        vec![local_group_actor.clone()],
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &raw).await);
    assert!(yonder::groups::inbound::on_create(&core, &create, &raw)
        .await
        .unwrap());

    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let stored_group: i64 =
        sqlx::query_scalar("SELECT group_id FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stored_group, remote_group_id);
    let boost_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM statuses WHERE account_id=$1 AND reblog_of_id=$2)",
    )
    .bind(local_group_id)
    .bind(status_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !boost_exists,
        "conflicting submission was amplified by the local group"
    );
}

/// Review-03 W-4/non-group Announce path: a boost from an ordinary
/// Person is not group-shaped and must not dereference an unknown object
/// inside the inbox hook just to discover that no group is involved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_person_announce_does_not_fetch_unknown_object() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let person_actor = "https://boost.example/users/bob";
    insert_remote_actor(
        &env.state.db,
        "boost.example",
        "bob",
        person_actor,
        "Person",
        Some("https://boost.example/users/bob/followers"),
    )
    .await;
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(move || {
        let hits = hits_for_server.clone();
        async move {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            StatusCode::NOT_FOUND
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let object_uri = format!("{origin}/objects/unknown");
    let (announce, raw) = activity_with_addressing(
        "Announce",
        person_actor,
        json!(object_uri),
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let disposition = yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    assert!(matches!(
        disposition,
        pubby_sdk::ActivityDisposition::PassThrough
    ));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "non-group Announce fetched the unknown object"
    );
}

/// Review-03 W-5: Announce{Update} applies an owner-authorized update
/// without creating a boost, and a forged inner actor is ignored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announced_update_applies_only_owner_authorized_update() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let group_actor = "https://lemmy.example/c/updates";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "updates",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/updates/followers"),
    )
    .await;
    let author = "https://lemmy.example/users/editor";
    let object_uri = "https://lemmy.example/objects/update-me";
    let original = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>before update</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let (create, create_raw) = activity_with_addressing(
        "Create",
        author,
        original,
        vec!["https://www.w3.org/ns/activitystreams#Public".to_string()],
        Vec::new(),
    );
    let core = env.state.ap.as_ref().unwrap().core.clone();
    assert!(yonder::posts::remote::handle(&core, &create, &create_raw).await);
    let status_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    let updated = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>after update</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let update = json!({"type": "Update", "actor": author, "object": updated});
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, update, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let html: String = sqlx::query_scalar("SELECT content_html FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(html.contains("after update"), "{html}");
    let boosts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM statuses WHERE account_id=$1 AND reblog_of_id=$2")
            .bind(group_id)
            .bind(status_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(boosts, 0, "Announce{{Update}} created a boost");

    let forged = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>forged update</p>",
        "attributedTo": author,
        "to": ["https://www.w3.org/ns/activitystreams#Public"]
    });
    let forged_update = json!({
        "type": "Update",
        "actor": "https://lemmy.example/users/eve",
        "object": forged
    });
    let (announce, raw) = activity_with_addressing(
        "Announce",
        group_actor,
        forged_update,
        Vec::new(),
        Vec::new(),
    );
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let html: String = sqlx::query_scalar("SELECT content_html FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(!html.contains("forged update"), "{html}");
}

/// Review-03 W-5: a remote Group self-delete tombstones the group and
/// its boost rows while leaving the original posts in place; a delete of
/// another object is rejected by the self-delete gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_group_self_delete_tombstones_group_boosts_only() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let core = env.state.ap.as_ref().unwrap().core.clone();
    let group_actor = "https://lemmy.example/c/deletedgroup";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "deletedgroup",
        group_actor,
        "Group",
        Some("https://lemmy.example/c/deletedgroup/followers"),
    )
    .await;
    let author = "https://lemmy.example/users/alice";
    let object_uri = "https://lemmy.example/objects/group-delete-target";
    let object = json!({
        "id": object_uri,
        "type": "Note",
        "content": "<p>post surviving its group</p>",
        "attributedTo": author,
        "audience": group_actor,
        "to": [group_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let create = json!({"type": "Create", "actor": author, "object": object});
    let (announce, raw) =
        activity_with_addressing("Announce", group_actor, create, Vec::new(), Vec::new());
    yonder::interactions::inbound::handle(&core, &announce, &raw).unwrap();
    let target_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(object_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let boost_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(target_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let (wrong_delete, wrong_raw) = activity_with_addressing(
        "Delete",
        group_actor,
        json!("https://lemmy.example/c/othergroup"),
        Vec::new(),
        Vec::new(),
    );
    assert!(
        !yonder::groups::inbound::on_delete(&core, &wrong_delete, &wrong_raw)
            .await
            .unwrap(),
        "non-self delete was accepted"
    );
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(!deleted);

    let (delete, delete_raw) = activity_with_addressing(
        "Delete",
        group_actor,
        json!(group_actor),
        Vec::new(),
        Vec::new(),
    );
    assert!(
        yonder::groups::inbound::on_delete(&core, &delete, &delete_raw)
            .await
            .unwrap()
    );
    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM accounts WHERE id=$1")
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(deleted, "group account was not tombstoned");
    let (boost_tombstoned, target_tombstoned, reblogs): (bool, bool, i32) = sqlx::query_as(
        "SELECT b.tombstone, t.tombstone, t.reblogs_count \
         FROM statuses b JOIN statuses t ON t.id=b.reblog_of_id WHERE b.id=$1",
    )
    .bind(boost_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(boost_tombstoned, "group boost survived the group delete");
    assert!(
        !target_tombstoned,
        "group delete tombstoned the original post"
    );
    assert_eq!(reblogs, 0, "boost count was not decremented");
}

/// Review-03 W-5: group-follower fan-out really iterates beyond one
/// keyset batch instead of stopping at `fanout_batch_size` recipients.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_fanout_crosses_batch_boundaries() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.timelines.fanout_batch_size = 2;
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "batchowner").await;
    let group = create_group(&env.app, &owner, "batchgroup", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "batchowner").await;
    let mut followers = Vec::new();
    for n in 0..5 {
        let account = insert_local_account(&env.state.db, &format!("batchfollower{n}")).await;
        sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
            .bind(account)
            .bind(group_id)
            .execute(&env.state.db)
            .await
            .unwrap();
        followers.push(account);
    }
    let (status, post) = post_status(
        &env.app,
        &owner,
        json!({"status": "batched group fanout", "visibility": "public", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let status_id: i64 = post["id"].as_str().unwrap().parse().unwrap();
    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        status_id,
        owner_id,
    )
    .await
    .unwrap();
    let mut conn = env.state.redis.conn().await.unwrap();
    for follower in followers {
        let score: Option<f64> = conn
            .zscore(
                yonder::timelines::fanout::home_key(&env.state.redis, follower),
                status_id,
            )
            .await
            .unwrap();
        assert!(score.is_some(), "follower {follower} missed fan-out");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_group_drops_entity_group_and_thread_chip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "inactivechipowner").await;
    let group = create_group(&env.app, &owner, "inactivechip", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "chip on a group post", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id = body["id"].as_str().unwrap().to_string();
    let path = format!("/api/v1/statuses/{status_id}");

    let (code, entity) = request(&env.app, "GET", &path, Some(&owner), None).await;
    assert_eq!(code, StatusCode::OK, "{entity}");
    assert_eq!(entity["yonder"]["group"]["id"], group_id.to_string());

    for (column, label) in [("suspended_at", "suspended"), ("deleted_at", "deleted")] {
        sqlx::query(&format!("UPDATE accounts SET {column}=now() WHERE id=$1"))
            .bind(group_id)
            .execute(&env.state.db)
            .await
            .unwrap();
        let (code, entity) = request(&env.app, "GET", &path, Some(&owner), None).await;
        assert_eq!(code, StatusCode::OK, "{entity}");
        assert!(
            entity["yonder"]["group"].is_null(),
            "a {label} group still renders its chip: {entity}"
        );
        assert!(
            entity["yonder"]["thread"].is_null(),
            "a {label} group still renders thread state: {entity}"
        );
        sqlx::query(&format!("UPDATE accounts SET {column}=NULL WHERE id=$1"))
            .bind(group_id)
            .execute(&env.state.db)
            .await
            .unwrap();
    }
}

/// Section 16: posting `!group@domain` resolves the mention exactly
/// like the `@` form, renders the token as typed, and auto-targets the
/// group when `group_id` is absent — the channel sigil is the
/// Threadiverse spelling of the same mention.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_group_mention_targets_group_and_renders_as_typed() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "bangposter").await;
    let group_actor = "https://lemmy.ml/c/testgroup";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.ml",
        "testgroup",
        group_actor,
        "Group",
        Some("https://lemmy.ml/c/testgroup/followers"),
    )
    .await;
    // Pin the per-target shape decision — no real network probe.
    yonder::cache::RedisCache::new(env.state.redis.clone())
        .set(
            "nodeinfo:software:lemmy.ml",
            &json!({"s": "lemmy"}),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();

    let (status, body) = post_status(
        &env.app,
        &author,
        json!({
            "status": "hello !testgroup@lemmy.ml, first post",
            "visibility": "public"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();

    // The token linkifies as typed — the community sigil survives
    // rendering — pointing at the group's profile URL.
    let html: String = sqlx::query_scalar("SELECT content_html FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(
        html.contains(">!testgroup@lemmy.ml</a>"),
        "bang token not rendered as typed: {html}"
    );
    assert!(
        html.contains("href=\"https://lemmy.ml/c/testgroup\""),
        "bang anchor missing the group href: {html}"
    );

    // The mention resolves to the group account and lands in the
    // entity's mention list.
    let mentioned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_mentions WHERE status_id=$1 AND account_id=$2)",
    )
    .bind(status_id)
    .bind(group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(mentioned, "bang mention did not resolve to the group");
    assert!(
        body["mentions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["username"] == "testgroup"),
        "{body}"
    );

    // The mention auto-targets the group: author-claimed audience.
    let source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(status_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(source, "audience");

    // The AP object keeps the Mastodon `Mention.name` convention —
    // `@name@domain`, never the bang form (Lemmy matches on `href`).
    let uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(status_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let object_path = uri.replace(BASE, "");
    let (status, object) = raw_get(&env.app, &object_path, "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{object}");
    let tags = object["tag"].as_array().unwrap();
    assert!(
        tags.iter().any(|t| t["type"] == "Mention"
            && t["name"] == "@testgroup@lemmy.ml"
            && t["href"] == group_actor),
        "AP Mention tag must keep the @ form: {object}"
    );
}

/// Review-09 W-D: `!group@<this-instance>` names a local community.
/// The mention resolver already folds the instance's own domain into
/// the local namespace; group targeting must do the same instead of
/// looking for a remote row with `domain=<self>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_domain_bang_group_mention_targets_local_group() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.domain = "yonder.test".to_string();
    let Some(env) = test_env(config).await else {
        return;
    };
    let owner = register(&env.app, "localbangowner").await;
    let group = create_group(&env.app, &owner, "localbang", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();

    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "hello !localbang@yonder.test, first post",
            "visibility": "public"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();

    let source: String =
        sqlx::query_scalar("SELECT source FROM status_groups WHERE status_id=$1 AND group_id=$2")
            .bind(status_id)
            .bind(group_id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        source, "local",
        "own-domain bang mention did not target the local group"
    );
    assert!(
        body["mentions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["username"] == "localbang"),
        "the local group mention itself must still resolve: {body}"
    );
    let remote_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounts WHERE lower(domain) = 'yonder.test'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        remote_rows, 0,
        "own-domain targeting must not fabricate a remote row"
    );
}

/// Review-09 W-B: community intent must never bind a cached same-named
/// person. The `!` token misses the person row, fails closed when the
/// group cannot be resolved, and leaves the person untouched; the `@`
/// control still binds the same cached row. `.invalid` keeps the
/// unresolved WebFinger probe off the real network — the regression is
/// the cached-row selection, not the resolver's network success path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_mention_never_binds_a_cached_person() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.federation.request_timeout_seconds = 1;
    let Some(env) = test_env(config).await else {
        return;
    };
    let author = register(&env.app, "bangcacheposter").await;
    let person_actor = "https://mention-cache.invalid/u/shared";
    let person_id = insert_remote_actor(
        &env.state.db,
        "mention-cache.invalid",
        "shared",
        person_actor,
        "Person",
        None,
    )
    .await;

    let (status, body) = post_status(
        &env.app,
        &author,
        json!({"status": "hello !shared@mention-cache.invalid", "visibility": "public"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    let mentioned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_mentions WHERE status_id=$1 AND account_id=$2)",
    )
    .bind(status_id)
    .bind(person_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !mentioned,
        "community intent bound the cached person: {body}"
    );
    assert!(
        !body["mentions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["username"] == "shared"),
        "the cached person surfaced in the mention entity list: {body}"
    );

    let (status, control) = post_status(
        &env.app,
        &author,
        json!({"status": "hello @shared@mention-cache.invalid", "visibility": "public"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{control}");
    let control_id: i64 = control["id"].as_str().unwrap().parse().unwrap();
    let mentioned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_mentions WHERE status_id=$1 AND account_id=$2)",
    )
    .bind(control_id)
    .bind(person_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(mentioned, "@ control did not bind the cached person");
}

/// Section 17 (plan §5.4.5): a reply maps into a group only when its
/// parent thread actually belongs to that group. An explicit
/// `group_id` contradicting the thread's verified community is a 422;
/// so is one on a thread with no verified community at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_to_another_groups_thread_is_rejected() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let alpha = create_group(&env.app, &owner, "alpha", false).await;
    let alpha_id: i64 = alpha["id"].as_str().unwrap().parse().unwrap();
    let beta = create_group(&env.app, &owner, "beta", false).await;
    let beta_id: i64 = beta["id"].as_str().unwrap().parse().unwrap();

    let (status, thread) = post_status(
        &env.app,
        &owner,
        json!({"status": "alpha thread", "group_id": alpha_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    let thread_id: i64 = thread["id"].as_str().unwrap().parse().unwrap();

    // Explicit conflict: beta on alpha's thread → 422.
    let (status, err) = post_status(
        &env.app,
        &owner,
        json!({"status": "wrong community", "in_reply_to_id": thread_id, "group_id": beta_id}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("another community"),
        "{err}"
    );

    // Explicit match: alpha on alpha's thread passes validation.
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "right community", "in_reply_to_id": thread_id, "group_id": alpha_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");

    // A thread with no verified community can't gain one through a
    // reply: explicit targeting is a 422, never a silent rehoming.
    let (status, plain) = post_status(&env.app, &owner, json!({"status": "plain thread"})).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    let plain_id: i64 = plain["id"].as_str().unwrap().parse().unwrap();
    let (status, err) = post_status(
        &env.app,
        &owner,
        json!({"status": "grouped reply", "in_reply_to_id": plain_id, "group_id": alpha_id}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not belong"),
        "{err}"
    );

    // Review-09 W-3: verified rows on an incomplete remote chain are
    // not proof of root-thread membership. Such a parent neither
    // verifies an explicit target nor silently inherits one.
    let remote_actor = "https://lemmy.example/u/frag";
    let remote_author_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "frag",
        remote_actor,
        "Person",
        None,
    )
    .await;
    let remote_group_actor = "https://lemmy.example/c/fragile";
    let remote_group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "fragile",
        remote_group_actor,
        "Group",
        Some("https://lemmy.example/c/fragile/followers"),
    )
    .await;
    let parent_uri = "https://lemmy.example/comment/incomplete-parent";
    let incomplete_parent_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses \
         (account_id, uri, url, visibility, language, object_type, in_reply_to_uri) \
         VALUES ($1,$2,$2,'public','en','Note','https://lemmy.example/post/missing-root') \
         RETURNING id",
    )
    .bind(remote_author_id)
    .bind(parent_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'announce')",
    )
    .bind(incomplete_parent_id)
    .bind(remote_group_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (status, err) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "explicit incomplete-chain reply",
            "in_reply_to_id": incomplete_parent_id,
            "group_id": remote_group_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not belong"),
        "{err}"
    );
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "implicit incomplete-chain reply",
            "in_reply_to_id": incomplete_parent_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let inherited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(reply_id)
    .bind(remote_group_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !inherited,
        "an incomplete remote chain must not verify inheritance"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_group_announce_verifies_materialized_audience_root_for_replies() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "reconcileowner").await;

    let author_actor = "https://scribe.example/u/author";
    let author_id = insert_remote_actor(
        &env.state.db,
        "scribe.example",
        "author",
        author_actor,
        "Person",
        None,
    )
    .await;
    let group_actor = "https://lemmy.example/c/selfhosted";
    let group_followers = "https://lemmy.example/c/selfhosted/followers";
    let group_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "selfhosted",
        group_actor,
        "Group",
        Some(group_followers),
    )
    .await;

    let root_uri = "https://scribe.example/post/12833582";
    let root_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO statuses
         (account_id, uri, url, content, content_html, visibility, language, object_type)
         VALUES ($1,$2,$2,'root','<p>root</p>','public','en','Page') RETURNING id"#,
    )
    .bind(author_id)
    .bind(root_uri)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO status_groups (status_id, group_id, source) VALUES ($1,$2,'audience')",
    )
    .bind(root_id)
    .bind(group_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let announce_id = "https://lemmy.example/activities/announce/create/reconcile-root";
    let announce = json!({
        "id": announce_id,
        "type": "Announce",
        "actor": group_actor,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [group_followers],
        "object": {
            "id": "https://scribe.example/activities/create/root",
            "type": "Create",
            "actor": author_actor,
            "object": {
                "id": root_uri,
                "type": "Page",
                "attributedTo": author_actor,
                "audience": group_actor,
                "content": "<p>root</p>",
                "to": ["https://www.w3.org/ns/activitystreams#Public"],
            },
        },
    });
    let (status, err) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "reply without verified community evidence",
            "in_reply_to_id": root_id,
            "group_id": group_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not belong"),
        "{err}"
    );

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

    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({
            "status": "reply into the reconciled thread",
            "in_reply_to_id": root_id,
            "group_id": group_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");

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
}

/// Section 17 (plan §5.4.5): a bare Group mention on a reply never
/// derives a group target — not into another community's thread, and
/// not into a non-group thread. The mention itself is unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_mention_on_reply_stays_a_plain_mention() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let alpha = create_group(&env.app, &owner, "alpha", false).await;
    let alpha_id: i64 = alpha["id"].as_str().unwrap().parse().unwrap();
    let beta = create_group(&env.app, &owner, "beta", false).await;
    let beta_id: i64 = beta["id"].as_str().unwrap().parse().unwrap();

    // Reply in alpha's thread mentioning beta: inherits alpha, no beta row.
    let (status, thread) = post_status(
        &env.app,
        &owner,
        json!({"status": "alpha thread", "group_id": alpha_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    let thread_id: i64 = thread["id"].as_str().unwrap().parse().unwrap();
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "cc @beta", "in_reply_to_id": thread_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let rows: Vec<i64> =
        sqlx::query_scalar("SELECT group_id FROM status_groups WHERE status_id=$1")
            .bind(reply_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rows, vec![alpha_id], "reply must stay in alpha only");
    assert!(
        reply["mentions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["username"] == "beta"),
        "the beta mention itself must survive: {reply}"
    );

    // Reply in a non-group thread mentioning beta: no group row at all.
    let (status, plain) = post_status(&env.app, &owner, json!({"status": "plain thread"})).await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    let plain_id: i64 = plain["id"].as_str().unwrap().parse().unwrap();
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "cc @beta", "in_reply_to_id": plain_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();
    let rows: Vec<i64> =
        sqlx::query_scalar("SELECT group_id FROM status_groups WHERE status_id=$1")
            .bind(reply_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert!(
        rows.is_empty(),
        "a mention must not rehome a reply into beta"
    );

    // Control: the same mention on a top-level post still targets beta.
    let (status, top) = post_status(&env.app, &owner, json!({"status": "hello @beta"})).await;
    assert_eq!(status, StatusCode::OK, "{top}");
    let top_id: i64 = top["id"].as_str().unwrap().parse().unwrap();
    let rows: Vec<i64> =
        sqlx::query_scalar("SELECT group_id FROM status_groups WHERE status_id=$1")
            .bind(top_id)
            .fetch_all(&env.state.db)
            .await
            .unwrap();
    assert_eq!(rows, vec![beta_id], "top-level mention targeting regressed");
}

/// Section 17 (plan §5.9 item 7): the group's WebFinger response binds
/// the Group actor on the self link and points the profile-page link at
/// the `/c/{username}` human page, while `/c/{username}` with an
/// ActivityPub Accept serves the actor document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webfinger_group_profile_page_points_at_c_permalink() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let _group = create_group(&env.app, &owner, "webfingered", false).await;

    let (status, webfinger) = raw_get(
        &env.app,
        "/.well-known/webfinger?resource=acct:webfingered@localhost",
        "application/jrd+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{webfinger}");
    let links = webfinger["links"].as_array().unwrap();
    let self_link = links
        .iter()
        .find(|l| l["rel"] == "self")
        .expect("self link missing");
    assert_eq!(
        self_link["href"],
        json!(format!("{BASE}/ap/users/webfingered"))
    );
    let profile = links
        .iter()
        .find(|l| l["rel"] == "http://webfinger.net/rel/profile-page")
        .expect("profile-page link missing");
    assert_eq!(
        profile["href"],
        json!(format!("{BASE}/c/webfingered")),
        "the profile-page link must point at the group human page: {webfinger}"
    );

    // `/c/{username}` with an AP Accept serves the Group actor document.
    let (status, doc) = raw_get(&env.app, "/c/webfingered", "application/activity+json").await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["type"], "Group");
    assert_eq!(doc["preferredUsername"], "webfingered");

    // A browser Accept keeps the SPA shell rather than the machine-readable
    // actor document — content negotiation must not break the human page.
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::get("/c/webfingered")
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.starts_with("text/html"),
        "browser Accept did not receive the SPA shell: {content_type}"
    );

    // A user's profile-page points at `/@{username}` — the rewrite is
    // not group-specific.
    let (status, user_wf) = raw_get(
        &env.app,
        "/.well-known/webfinger?resource=acct:owner@localhost",
        "application/jrd+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{user_wf}");
    let profile = user_wf["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["rel"] == "http://webfinger.net/rel/profile-page")
        .expect("profile-page link missing");
    assert_eq!(profile["href"], json!(format!("{BASE}/@owner")));
}

/// Section 17 (plan §1.5): the thread head object has no `inReplyTo`,
/// and a reply object's `inReplyTo` is the parent status — never the
/// group actor, which appears only in the audience/addressing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_and_reply_objects_have_mastodon_compatible_shapes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let group = create_group(&env.app, &owner, "shapes", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();

    let (status, thread) = post_status(
        &env.app,
        &owner,
        json!({"status": "shape thread", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    let thread_id: i64 = thread["id"].as_str().unwrap().parse().unwrap();
    let (status, reply) = post_status(
        &env.app,
        &owner,
        json!({"status": "shape reply", "in_reply_to_id": thread_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let reply_id: i64 = reply["id"].as_str().unwrap().parse().unwrap();

    let object_for = async |id: i64| {
        let uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
            .bind(id)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        let path = uri.replace(BASE, "");
        raw_get(&env.app, &path, "application/activity+json").await
    };

    let (status, head) = object_for(thread_id).await;
    assert_eq!(status, StatusCode::OK, "{head}");
    assert!(
        head.get("inReplyTo").is_none() || head["inReplyTo"].is_null(),
        "a thread head must not carry inReplyTo: {head}"
    );
    assert_ne!(head["attributedTo"], json!(group_actor));
    assert_eq!(head["audience"], json!(group_actor));

    let (status, reply_doc) = object_for(reply_id).await;
    assert_eq!(status, StatusCode::OK, "{reply_doc}");
    let parent_uri: String = sqlx::query_scalar("SELECT uri FROM statuses WHERE id=$1")
        .bind(thread_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        reply_doc["inReplyTo"],
        json!(parent_uri),
        "the reply must reference its parent status, never the group: {reply_doc}"
    );
    assert_ne!(reply_doc["inReplyTo"], json!(group_actor));
}

/// Section 17 (plan §1.5): blocking the group account works like
/// blocking any account — a boost already present in the blocker's
/// home timeline disappears from it. The fan-out insertion is seeded
/// directly because the e2e harness does not run the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_a_group_hides_boosts_already_in_home_timelines() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let member_token = register(&env.app, "member").await;
    let group = create_group(&env.app, &owner, "blockme", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let member_id = account_id(&env.state.db, "member").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(member_id)
        .bind(group_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, thread) = post_status(
        &env.app,
        &owner,
        json!({"status": "boosted into the timeline", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    let thread_id: i64 = thread["id"].as_str().unwrap().parse().unwrap();
    let boost_id: i64 = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone",
    )
    .bind(group_id)
    .bind(thread_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let contains_boost = async |token: &str, id: i64| {
        let (status, home) =
            request(&env.app, "GET", "/api/v1/timelines/home", Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{home}");
        home.as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"].as_str().and_then(|s| s.parse::<i64>().ok()) == Some(id))
    };
    // The group boost is created by the same publish path; force the
    // fan-out pass the way the jobs would, then confirm visibility.
    yonder::timelines::fanout::add(
        &env.state.db,
        &env.state.redis,
        &env.state.config().timelines,
        boost_id,
        group_id,
    )
    .await
    .unwrap();
    assert!(
        contains_boost(&member_token, boost_id).await,
        "the group boost never reached the member's home timeline"
    );

    let (status, _) = request(
        &env.app,
        "POST",
        &format!("/api/v1/accounts/{group_id}/block"),
        Some(&member_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !contains_boost(&member_token, boost_id).await,
        "blocking the group must hide its boosts like any account block"
    );
}

/// Section 17 (plan §4.4 caveat 3): when a remote host serves both a
/// user and a community under one name, the first row keeps the acct
/// and the second actor is stored under a deterministic disambiguated
/// username — reachable by canonical URL and group-aware WebFinger
/// resolution, never answering the bare acct. The disambiguated handle
/// is the documented remote-collision default until Q7 is decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_acct_collision_disambiguates_the_latecomer() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let person_id = insert_remote_actor(
        &env.state.db,
        "lemmy.example",
        "shared",
        "https://lemmy.example/u/shared",
        "Person",
        None,
    )
    .await;

    let group_doc = json!({
        "id": "https://lemmy.example/c/shared",
        "type": "Group",
        "preferredUsername": "shared",
        "inbox": "https://lemmy.example/c/shared/inbox",
        "followers": "https://lemmy.example/c/shared/followers",
    });
    let group_row = yonder::activitypub::storage::upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        "https://lemmy.example/c/shared",
        &group_doc,
        &env.state.dispatcher,
    )
    .await
    .unwrap()
    .expect("the group actor must still be stored");
    assert_ne!(
        group_row, person_id,
        "the colliding actor must not fold into the holder's row"
    );

    let (person_name, group_name): (String, String) = sqlx::query_as(
        "SELECT p.username, g.username FROM accounts p, accounts g WHERE p.id=$1 AND g.id=$2",
    )
    .bind(person_id)
    .bind(group_row)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(person_name, "shared", "the holder keeps the acct");
    assert_eq!(
        group_name, "shared.2",
        "the latecomer is stored under the deterministic disambiguated handle"
    );
    let claimed_name: Option<String> =
        sqlx::query_scalar("SELECT actor_data->>'preferredUsername' FROM accounts WHERE id=$1")
            .bind(group_row)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        claimed_name.as_deref(),
        Some("shared"),
        "the actor document keeps the remote community's canonical preferredUsername"
    );

    // The bare acct still resolves to the holder alone.
    let holders: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE lower(username)='shared' AND lower(domain)='lemmy.example'",
    )
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(holders, vec![person_id]);

    // …while the group stays reachable by its canonical actor URL.
    let by_url: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE actor_id='https://lemmy.example/c/shared'",
    )
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    assert_eq!(by_url, Some(group_row));
}

/// Section 17 (plan §5.4.5): a remote reply addressed to group G2
/// inside a thread that belongs to G1 is not admitted into G2 — no
/// association row, no Announce — while a reply continuing the thread's
/// own community is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_reply_to_another_groups_thread_is_not_admitted() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "inboundowner").await;
    let alpha = create_group(&env.app, &owner, "inalpha", false).await;
    let alpha_id: i64 = alpha["id"].as_str().unwrap().parse().unwrap();
    let beta = create_group(&env.app, &owner, "inbeta", false).await;
    let beta_id: i64 = beta["id"].as_str().unwrap().parse().unwrap();
    for id in [alpha_id, beta_id] {
        sqlx::query("UPDATE groups SET posting_policy='anyone' WHERE account_id=$1")
            .bind(id)
            .execute(&env.state.db)
            .await
            .unwrap();
    }
    let alpha_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(alpha_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let beta_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(beta_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let author = "https://remote.example/users/crossposter";
    insert_remote_actor(
        &env.state.db,
        "remote.example",
        "crossposter",
        author,
        "Person",
        None,
    )
    .await;
    let core = env.state.ap.as_ref().unwrap().core.clone();

    // A top-level submission admitted into alpha — the thread head.
    let head_uri = "https://remote.example/objects/alpha-head";
    let head_object = json!({
        "id": head_uri,
        "type": "Note",
        "content": "<p>alpha thread</p>",
        "attributedTo": author,
        "audience": alpha_actor,
        "to": [alpha_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (head_create, head_raw) = activity_with_addressing(
        "Create",
        author,
        head_object,
        vec![
            alpha_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &head_create, &head_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &head_create, &head_raw)
            .await
            .unwrap()
    );
    let head_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(head_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let admitted: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(head_id)
    .bind(alpha_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(admitted, "test setup did not admit the head into alpha");

    // A reply to alpha's thread addressed to beta: not a beta submission.
    let cross_uri = "https://remote.example/objects/cross-reply";
    let cross_object = json!({
        "id": cross_uri,
        "type": "Note",
        "content": "<p>cross-posted reply</p>",
        "attributedTo": author,
        "inReplyTo": head_uri,
        "audience": beta_actor,
        "to": [beta_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (cross_create, cross_raw) = activity_with_addressing(
        "Create",
        author,
        cross_object,
        vec![
            beta_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &cross_create, &cross_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &cross_create, &cross_raw)
            .await
            .unwrap()
    );
    let cross_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(cross_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let beta_row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(cross_id)
    .bind(beta_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        !beta_row,
        "a reply inside alpha's thread must not be admitted into beta"
    );
    let beta_announces: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM activities WHERE type='Announce' AND actor_id=$1")
            .bind(&beta_actor)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(
        beta_announces, 0,
        "beta must not amplify the foreign thread"
    );

    // Control: a reply addressed to alpha inside alpha's own thread IS admitted.
    let in_uri = "https://remote.example/objects/in-reply";
    let in_object = json!({
        "id": in_uri,
        "type": "Note",
        "content": "<p>in-community reply</p>",
        "attributedTo": author,
        "inReplyTo": head_uri,
        "audience": alpha_actor,
        "to": [alpha_actor, "https://www.w3.org/ns/activitystreams#Public"]
    });
    let (in_create, in_raw) = activity_with_addressing(
        "Create",
        author,
        in_object,
        vec![
            alpha_actor.clone(),
            "https://www.w3.org/ns/activitystreams#Public".to_string(),
        ],
        Vec::new(),
    );
    assert!(yonder::posts::remote::handle(&core, &in_create, &in_raw).await);
    assert!(
        yonder::groups::inbound::on_create(&core, &in_create, &in_raw)
            .await
            .unwrap()
    );
    let in_id: i64 = sqlx::query_scalar("SELECT id FROM statuses WHERE uri=$1")
        .bind(in_uri)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let alpha_row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
    )
    .bind(in_id)
    .bind(alpha_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(alpha_row, "an in-community reply was not admitted");
}

/// Review-09 W-1: group owners/moderators do not receive staff report
/// notifications merely because the reported status belongs to their
/// community. The report surface and the moderation actions are still
/// instance-staff-only, and the notification embeds the reporter
/// identity plus the report comment; group-scoped report access can
/// revisit this when it exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_on_group_thread_notifies_staff_not_group_moderators() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "groupowner").await;
    let reporter = register(&env.app, "reporter").await;
    let admin = register(&env.app, "siteadmin").await;
    sqlx::query("UPDATE accounts SET role='admin' WHERE username='siteadmin' AND domain IS NULL")
        .execute(&env.state.db)
        .await
        .unwrap();
    let group = create_group(&env.app, &owner, "reported", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let owner_id = account_id(&env.state.db, "groupowner").await;
    let _reporter_id = account_id(&env.state.db, "reporter").await;

    let (status, thread) = post_status(
        &env.app,
        &owner,
        json!({"status": "reportable thread", "group_id": group_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    let thread_id: i64 = thread["id"].as_str().unwrap().parse().unwrap();

    // The reporter files against the thread's author with the thread
    // attached — one row, fanned out off the request path.
    let (status, report) = request(
        &env.app,
        "POST",
        "/api/v1/reports",
        Some(&reporter),
        Some(json!({
            "account_id": owner_id.to_string(),
            "status_ids": [thread_id.to_string()],
            "comment": "group content report",
            "category": "other",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");

    // Run the notification fan-out jobs the worker would run.
    for stream in ["default", "notifications"] {
        let key = env.state.redis.key(&format!("queue:{stream}"));
        let mut conn = env.state.redis.conn().await.unwrap();
        let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
        for entry in reply.ids {
            if let Some(v) = entry.map.get("job") {
                let body: String = redis::from_redis_value(v).unwrap();
                let envelope = queue::decode(&body).unwrap();
                if envelope.kind == JobKind::NotificationFanout {
                    use yonder::jobs::JobHandler;
                    yonder::notifications::fanout::NotificationFanoutJob
                        .run(
                            &JobContext {
                                db: env.state.db.clone(),
                                redis: env.state.redis.clone(),
                                config: env.state.config().clone(),
                                media: env.state.media.clone(),
                            },
                            &envelope.payload,
                        )
                        .await
                        .unwrap();
                }
            }
            let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
        }
    }

    // Instance staff receive the report; the group owner — who holds no
    // instance role and cannot open the staff report surface — does not.
    let (status, staff_notifs) =
        request(&env.app, "GET", "/api/v1/notifications", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK, "{staff_notifs}");
    assert!(
        staff_notifs
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["type"] == "admin.report"),
        "instance staff were not notified of the report: {staff_notifs}"
    );
    let (status, owner_notifs) =
        request(&env.app, "GET", "/api/v1/notifications", Some(&owner), None).await;
    assert_eq!(status, StatusCode::OK, "{owner_notifs}");
    assert!(
        !owner_notifs
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["type"] == "admin.report"),
        "the non-staff group owner received a staff report: {owner_notifs}"
    );
}

/// Explicit restricted-audience matrix for a non-locked community:
/// author, community and combined scopes select disjoint follower
/// anchors instead of reusing the legacy either/or followers-only leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_audience_scopes_select_author_community_or_combined_followers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let author = register(&env.app, "scopeauthor").await;
    register(&env.app, "authoronly").await;
    register(&env.app, "grouponly").await;
    register(&env.app, "bothscopes").await;
    register(&env.app, "scopeoutsider").await;
    let group = create_group(&env.app, &author, "scoperust", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();
    let author_id = account_id(&env.state.db, "scopeauthor").await;
    let author_only = account_id(&env.state.db, "authoronly").await;
    let group_only = account_id(&env.state.db, "grouponly").await;
    let both = account_id(&env.state.db, "bothscopes").await;
    let outsider = account_id(&env.state.db, "scopeoutsider").await;
    for (viewer, target) in [
        (author_only, author_id),
        (both, author_id),
        (group_only, group_id),
        (both, group_id),
    ] {
        sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
            .bind(viewer)
            .bind(target)
            .execute(&env.state.db)
            .await
            .unwrap();
    }

    let mut ids = std::collections::HashMap::new();
    for scope in ["author", "community", "combined"] {
        let (status, body) = post_status(
            &env.app,
            &author,
            json!({
                "status": format!("{scope} scoped"),
                "visibility": "private",
                "group_id": group_id,
                "group_audience": scope,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{scope}: {body}");
        ids.insert(scope, body["id"].as_str().unwrap().parse::<i64>().unwrap());
    }
    for (scope, expected) in [
        ("author", [true, false, true, false]),
        ("community", [false, true, true, false]),
        ("combined", [true, true, true, false]),
    ] {
        let stored = yonder::posts::load(&env.state.db, ids[scope])
            .await
            .unwrap()
            .unwrap();
        for (viewer, expected) in [author_only, group_only, both, outsider]
            .into_iter()
            .zip(expected)
        {
            assert_eq!(
                yonder::posts::can_see(&env.state.db, &stored, Some(viewer))
                    .await
                    .unwrap(),
                expected,
                "{scope} scope misclassified viewer {viewer}"
            );
        }
        yonder::timelines::fanout::add(
            &env.state.db,
            &env.state.redis,
            &env.state.config().timelines,
            ids[scope],
            author_id,
        )
        .await
        .unwrap();
        let mut conn = env.state.redis.conn().await.unwrap();
        for (viewer, expected) in [author_only, group_only, both, outsider]
            .into_iter()
            .zip(expected)
        {
            let score: Option<f64> = conn
                .zscore(
                    yonder::timelines::fanout::home_key(&env.state.redis, viewer),
                    ids[scope],
                )
                .await
                .unwrap();
            assert_eq!(
                score.is_some(),
                expected,
                "{scope} fan-out misclassified viewer {viewer}"
            );
        }
        let stored_scope: String =
            sqlx::query_scalar("SELECT audience_scope FROM status_groups WHERE status_id=$1")
                .bind(ids[scope])
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(stored_scope, scope);
    }

    // The same anchor is reflected in author-signed AP object
    // addressing and in whether the community amplifies the post.
    let author_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(author_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let group_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(group_id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let author_followers = format!("{author_actor}/followers");
    let group_followers = format!("{group_actor}/followers");
    for scope in ["author", "community", "combined"] {
        let create_object: Value = sqlx::query_scalar(
            "SELECT object FROM activities \
             WHERE type='Create' AND object_id=(SELECT uri FROM statuses WHERE id=$1) \
             ORDER BY id DESC LIMIT 1",
        )
        .bind(ids[scope])
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        let to = create_object["object"]["to"].as_array().unwrap();
        let author_addressed = to.contains(&json!(author_followers));
        let group_addressed = to.contains(&json!(group_followers));
        assert_eq!(
            (author_addressed, group_addressed),
            match scope {
                "author" => (true, false),
                "community" => (false, true),
                _ => (true, true),
            },
            "{scope} object addressing: {create_object}"
        );
        let boosted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM statuses \
             WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone)",
        )
        .bind(group_id)
        .bind(ids[scope])
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(
            boosted,
            scope != "author",
            "{scope} redistribution through the community boost"
        );
    }

    let edit_path = format!("/api/v1/statuses/{}", ids["author"]);
    for (scope, expected_boost) in [("combined", true), ("author", false)] {
        let (status, body) = request(
            &env.app,
            "PUT",
            &edit_path,
            Some(&author),
            Some(json!({
                "status": format!("edited into {scope}"),
                "visibility": "private",
                "group_audience": scope,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored_scope: String =
            sqlx::query_scalar("SELECT audience_scope FROM status_groups WHERE status_id=$1")
                .bind(ids["author"])
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(stored_scope, scope);
        let boosted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM statuses \
             WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone)",
        )
        .bind(group_id)
        .bind(ids["author"])
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(boosted, expected_boost, "{scope} edit redistribution");
        let stored = yonder::posts::load(&env.state.db, ids["author"])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            yonder::posts::can_see(&env.state.db, &stored, Some(author_only))
                .await
                .unwrap(),
            expected_boost || scope == "author"
        );
        assert_eq!(
            yonder::posts::can_see(&env.state.db, &stored, Some(group_only))
                .await
                .unwrap(),
            expected_boost
        );
    }

    // `local` reuses the same anchor: community means local community
    // followers, while author is the instance-wide local audience.
    for (scope, author_expected, group_expected, outsider_expected) in [
        ("author", true, true, true),
        ("community", false, true, false),
    ] {
        let (status, body) = post_status(
            &env.app,
            &author,
            json!({
                "status": format!("local {scope}"),
                "visibility": "local",
                "group_id": group_id,
                "group_audience": scope,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = body["id"].as_str().unwrap().parse::<i64>().unwrap();
        let stored = yonder::posts::load(&env.state.db, id)
            .await
            .unwrap()
            .unwrap();
        for (viewer, expected) in [
            (author_only, author_expected),
            (group_only, group_expected),
            (outsider, outsider_expected),
        ] {
            assert_eq!(
                yonder::posts::can_see(&env.state.db, &stored, Some(viewer))
                    .await
                    .unwrap(),
                expected,
                "local/{scope} misclassified viewer {viewer}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Delivery-time Note variants (features/mastodon-note-variants)
// ---------------------------------------------------------------------------

/// A loopback inbox that captures every POSTed activity document.
/// `bind` should use distinct loopback IPs (`127.0.0.1`, `127.0.0.2`,
/// …) when several mocks run in one test — the NodeInfo cache keys on
/// the host without the port, so same-IP mocks would collide.
async fn serve_inbox_capture(bind: &str) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = captured.clone();
    let app = Router::new().route(
        "/inbox",
        axum::routing::post(move |body: axum::body::Bytes| {
            let sink = sink.clone();
            async move {
                if let Ok(doc) = serde_json::from_slice::<Value>(&body) {
                    sink.lock().unwrap().push(doc);
                }
                StatusCode::OK
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, captured)
}

/// Drain the `federation` queue and run every `FederationDelivery` job
/// inline — the worker isn't started in tests.
async fn run_pending_deliveries(env: &Env) {
    let key = env.state.redis.key("queue:federation");
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    for entry in reply.ids {
        if let Some(v) = entry.map.get("job") {
            let body: String = redis::from_redis_value(v).unwrap();
            let envelope = queue::decode(&body).unwrap();
            if envelope.kind == JobKind::FederationDelivery {
                yonder::activitypub::delivery::FederationDeliveryJob::new(
                    env.state.ap.clone().unwrap(),
                )
                .run(&job_ctx(&env.state), &envelope.payload)
                .await
                .unwrap();
            }
        }
        let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
    }
}

/// Seed a remote `Person` following `group_id`, with every inbox
/// pointer aimed at the mock server under `base`.
async fn insert_mock_group_follower(db: &PgPool, group_id: i64, base: &str, acct: &str) -> i64 {
    let actor_id = format!("{base}/users/{acct}");
    let inbox_url = format!("{base}/inbox");
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox, actor_type, actor_data) \
         VALUES ($1,$2,$3,$3,$4,'Person',$5) RETURNING id",
    )
    .bind(base.trim_start_matches("http://"))
    .bind(acct)
    .bind(&actor_id)
    .bind(&inbox_url)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": acct,
        "inbox": inbox_url,
        "endpoints": {"sharedInbox": inbox_url},
    }))
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, inbox, shared_inbox) \
         VALUES ($1,$2,$3,$3)",
    )
    .bind(account_id)
    .bind(group_id)
    .bind(&inbox_url)
    .execute(db)
    .await
    .unwrap();
    account_id
}

/// `features/mastodon-note-variants` §6: the same group post reaches a
/// Mastodon-family inbox as `Announce{Create{Note}}` and a bare
/// `Announce{Note}` with the title folded into the content, while a
/// Lemmy inbox receives the canonical `Page` forms. The object URL
/// keeps serving `Page`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mastodon_inboxes_receive_note_variant_of_group_posts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let group = create_group(&env.app, &owner, "rust", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();

    let (mastodon_base, mastodon_inbox) = serve_inbox_capture("127.0.0.1:0").await;
    let (lemmy_base, lemmy_inbox) = serve_inbox_capture("127.0.0.2:0").await;
    insert_mock_group_follower(&env.state.db, group_id, &mastodon_base, "mwatcher").await;
    insert_mock_group_follower(&env.state.db, group_id, &lemmy_base, "lwatcher").await;
    for (base, software) in [(&mastodon_base, "mastodon"), (&lemmy_base, "lemmy")] {
        let host = base
            .trim_start_matches("http://")
            .split(':')
            .next()
            .unwrap();
        yonder::cache::RedisCache::new(env.state.redis.clone())
            .set(
                &format!("nodeinfo:software:{host}"),
                &json!({"s": software}),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
    }

    let (status, body) = post_status(
        &env.app,
        &owner,
        json!({"status": "First line\n\nBody of the post", "group_id": group_id, "language": "en"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_id = body["id"].as_str().unwrap().to_string();

    run_pending_deliveries(&env).await;

    let mastodon_docs: Vec<Value> = mastodon_inbox.lock().unwrap().clone();
    assert_eq!(
        mastodon_docs.len(),
        2,
        "the Mastodon inbox should receive both Announce forms: {mastodon_docs:?}"
    );
    for doc in &mastodon_docs {
        assert_eq!(doc["type"], "Announce");
        let object = if doc["object"]["type"] == "Create" {
            &doc["object"]["object"]
        } else {
            &doc["object"]
        };
        assert_eq!(object["type"], "Note", "variant object: {doc}");
        let content = object["content"].as_str().unwrap();
        assert!(
            content.starts_with("<p><strong>First line</strong></p>\n"),
            "the title fold leads the body: {content}"
        );
        assert!(
            content.contains("Body of the post"),
            "body intact: {content}"
        );
        assert!(object.get("contentMap").is_none(), "contentMap dropped");
        assert!(
            object.get("summary").is_none(),
            "no summary on a Note: {object}"
        );
        assert_eq!(object["name"], "First line", "name kept verbatim");
    }

    let lemmy_docs: Vec<Value> = lemmy_inbox.lock().unwrap().clone();
    assert_eq!(
        lemmy_docs.len(),
        2,
        "the Lemmy inbox should receive both Announce forms: {lemmy_docs:?}"
    );
    for doc in &lemmy_docs {
        assert_eq!(doc["type"], "Announce");
        let object = if doc["object"]["type"] == "Create" {
            &doc["object"]["object"]
        } else {
            &doc["object"]
        };
        assert_eq!(object["type"], "Page", "canonical object: {doc}");
    }

    // The object URL keeps serving the canonical document.
    let (status, object) = raw_get(
        &env.app,
        &format!("/ap/users/owner/statuses/{status_id}"),
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{object}");
    assert_eq!(object["type"], "Page");
}

/// Mastodon re-fetches a boosted object by URI and renders a converted
/// `Page` as `<h2>name</h2>` + `summary` + link, dropping `content`. The
/// canonical document therefore carries the body excerpt in `summary`,
/// so a URI fetch (what Mastodon does for every group `Announce`) shows
/// the post text, not just the title. The delivery-time Note variant
/// has no `summary`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_page_summary_carries_body_excerpt_for_mastodon() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let owner = register(&env.app, "owner").await;
    let group = create_group(&env.app, &owner, "rust", false).await;
    let group_id: i64 = group["id"].as_str().unwrap().parse().unwrap();

    let body = format!("First line\n\n{}", "Body of the post. ".repeat(40));
    let (status, created) = post_status(
        &env.app,
        &owner,
        json!({"status": body, "group_id": group_id, "language": "en"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let status_id = created["id"].as_str().unwrap().to_string();

    let (status, object) = raw_get(
        &env.app,
        &format!("/ap/users/owner/statuses/{status_id}"),
        "application/activity+json",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{object}");
    assert_eq!(object["type"], "Page");
    assert_eq!(object["name"], "First line");
    let summary = object["summary"].as_str().expect("group Page summary");
    assert!(
        summary.contains("Body of the post"),
        "body excerpt: {summary}"
    );
    assert!(
        summary.ends_with('…') || summary.ends_with("</p>"),
        "{summary}"
    );
    assert!(
        summary.chars().count() < object["content"].as_str().unwrap().chars().count(),
        "the excerpt is truncated, not a copy of the body"
    );
}
