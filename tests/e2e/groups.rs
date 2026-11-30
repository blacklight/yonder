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
    jobs::{queue, JobContext, JobKind},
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

/// `(type, recipient account)` pairs queued for notification fan-out.
async fn fanout_events(env: &Env) -> Vec<(String, i64)> {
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
        .filter(|(kind, _)| kind == "follow_request")
        .map(|(_, account)| *account)
        .collect();
    assert!(recipients.contains(&owner_id), "{events:?}");
    assert!(recipients.contains(&moderator_id), "{events:?}");
    assert!(!recipients.contains(&group_id), "{events:?}");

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
