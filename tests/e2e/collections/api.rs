//! HTTP API tests for `/api/v1/yonder/collections*`: CRUD, item
//! visibility/consent rules, subscriptions, scope enforcement, the
//! feature gate, the instance flag and the `can_collect` settings
//! round trip.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use redis::AsyncCommands;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    activitypub,
    collections::store::{self, RemoteCollectionUpsert},
    config::{Config, RateLimit},
    http::{build_router, AppState},
    jobs::queue,
};

use super::{collection_doc, collection_page, seed_pull_owner, serve_docs};
use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(collections_enabled: bool) -> Option<Env> {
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
        &mut config.rate_limit.media,
        &mut config.rate_limit.timeline,
    ] {
        *bucket = RateLimit {
            limit: 10_000,
            period_seconds: 60,
            authenticated_limit: None,
        };
    }
    config.collections.enabled = collections_enabled;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-collection-api-{}", uuid::Uuid::new_v4()))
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
                        "username": username,
                        "email": email,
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
) -> (StatusCode, HeaderMap, Value) {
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
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (status, headers, json)
}

async fn post(app: &Router, token: &str, status: &str, visibility: &str) -> String {
    let (code, _, entity) = request(
        app,
        "POST",
        "/api/v1/statuses",
        Some(token),
        Some(json!({"status": status, "visibility": visibility})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "post failed: {entity}");
    entity["id"].as_str().unwrap().to_string()
}

async fn account_id(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn insert_cached_remote_collection(
    db: &PgPool,
    slug: &str,
    visibility_hint: &str,
) -> (i64, i64, String) {
    let actor_id = format!("https://remote.example/users/{slug}");
    let inbox = format!("{actor_id}/inbox");
    let owner_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO accounts              (domain, username, actor_id, url, inbox, shared_inbox, actor_data)          VALUES ('remote.example', $1, $2, $2, $3, 'https://remote.example/inbox', $4)          RETURNING id",
    )
    .bind(slug)
    .bind(&actor_id)
    .bind(&inbox)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": slug,
        "inbox": inbox,
    }))
    .fetch_one(db)
    .await
    .unwrap();
    let status_uri = format!("https://remote.example/objects/{slug}");
    let status_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO statuses (account_id, content, visibility, local, uri, url)          VALUES ($1, 'remote cached item', 'public', false, $2, $2) RETURNING id",
    )
    .bind(owner_id)
    .bind(&status_uri)
    .fetch_one(db)
    .await
    .unwrap();
    let remote = store::remote_collection_upsert(
        db,
        &RemoteCollectionUpsert {
            uri: format!("https://remote.example/collections/{slug}"),
            owner_account_id: owner_id,
            doc_type: "OrderedCollection".into(),
            title: Some(slug.into()),
            summary: None,
            sensitive: false,
            visibility_hint: visibility_hint.into(),
            total_items: Some(1),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO remote_collection_items              (remote_collection_id, status_id, remote_status_uri, position)          VALUES ($1,$2,$3,1)",
    )
    .bind(remote.id)
    .bind(status_id)
    .bind(&status_uri)
    .execute(db)
    .await
    .unwrap();
    (remote.id, owner_id, status_id.to_string())
}

async fn create_collection(
    app: &Router,
    token: &str,
    title: &str,
    visibility: &str,
) -> (StatusCode, Value) {
    let (code, _, body) = request(
        app,
        "POST",
        "/api/v1/yonder/collections",
        Some(token),
        Some(json!({"title": title, "visibility": visibility})),
    )
    .await;
    (code, body)
}

async fn add_item(
    app: &Router,
    token: &str,
    collection: &str,
    status: &str,
) -> (StatusCode, Value) {
    let (code, _, body) = request(
        app,
        "POST",
        &format!("/api/v1/yonder/collections/{collection}/statuses/{status}"),
        Some(token),
        None,
    )
    .await;
    (code, body)
}

async fn set_token_scopes(db: &PgPool, username: &str, scopes: &str) {
    sqlx::query(
        "UPDATE oauth_access_tokens SET scopes = $2 \
         WHERE user_id = (SELECT u.id FROM users u \
                          JOIN accounts a ON a.id = u.account_id \
                          WHERE a.username = $1)",
    )
    .bind(username)
    .bind(scopes)
    .execute(db)
    .await
    .unwrap();
}

async fn set_can_collect(db: &PgPool, username: &str, policy: &str) {
    sqlx::query("UPDATE accounts SET can_collect = $2 WHERE username = $1")
        .bind(username)
        .bind(policy)
        .execute(db)
        .await
        .unwrap();
}

async fn drain_queue(env: &Env, name: &str) -> Vec<Value> {
    let key = env.state.redis.key(&format!("queue:{name}"));
    let mut conn = env.state.redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn.xrange(&key, "-", "+").await.unwrap();
    let mut out = Vec::new();
    for entry in reply.ids {
        if let Some(value) = entry.map.get("job") {
            let body: String = redis::from_redis_value(value).unwrap();
            let envelope = queue::decode(&body).unwrap();
            out.push(envelope.payload);
        }
        let _: i64 = conn.xdel(&key, &[entry.id]).await.unwrap();
    }
    out
}

// ---------------------------------------------------------------------------
// Feature gate
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_off_returns_404() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(false).await else {
        return;
    };
    let token = register(&env.app, "gateuser", "gate@example.com").await;
    for (method, path) in [
        ("GET", "/api/v1/yonder/collections"),
        ("POST", "/api/v1/yonder/collections"),
        ("GET", "/api/v1/yonder/collections/1"),
        ("PUT", "/api/v1/yonder/collections/1"),
        ("DELETE", "/api/v1/yonder/collections/1"),
        ("GET", "/api/v1/yonder/collections/1/statuses"),
        ("POST", "/api/v1/yonder/collections/1/statuses/1"),
        ("DELETE", "/api/v1/yonder/collections/1/statuses/1"),
        ("GET", "/api/v1/yonder/statuses/1/collections"),
        ("POST", "/api/v1/yonder/collections/1/follow"),
        ("DELETE", "/api/v1/yonder/collections/1/follow"),
        ("POST", "/api/v1/yonder/collections/1/owner-follow"),
        ("POST", "/api/v1/yonder/remote-collections/follow"),
        ("DELETE", "/api/v1/yonder/remote-collections/follow"),
        ("POST", "/api/v1/yonder/remote-collections/refresh"),
        ("GET", "/api/v1/yonder/accounts/1/collections"),
    ] {
        let (code, _, body) = request(
            &env.app,
            method,
            path,
            Some(&token),
            Some(json!({"title": "x", "visibility": "public", "uri": "https://x.example/c/1", "transport": "pull"})),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{method} {path}: {body}");
    }
    // The instance entity reports the gate as off.
    let (code, _, body) = request(&env.app, "GET", "/api/v1/instance", None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["collections_enabled"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instance_reports_collections_enabled() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (code, _, body) = request(&env.app, "GET", "/api/v1/instance", None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["collections_enabled"], json!(true));
}

// ---------------------------------------------------------------------------
// CRUD
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crud_round_trip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "cruduser", "crud@example.com").await;

    let (code, body) = create_collection(&env.app, &token, "Favourites", "public").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    assert_eq!(body["title"], json!("Favourites"));
    assert_eq!(body["visibility"], json!("public"));
    assert_eq!(body["curation"], json!("closed"));
    assert_eq!(body["sensitive"], json!(false));
    assert_eq!(body["items_count"], json!(0));
    assert_eq!(body["source"], json!("local"));
    assert!(body["account"]["id"].is_string(), "{body}");
    assert!(body["created_at"].is_string());
    assert!(body["updated_at"].is_string());
    // Federation is on: the canonical AP uri is part of the entity.
    assert!(
        body["uri"]
            .as_str()
            .is_some_and(|u| u.contains("/ap/users/cruduser/collections/")),
        "{body}"
    );

    // Listed among the caller's own collections.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id));

    // Show.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["title"], json!("Favourites"));

    // Rename + sensitive through PUT.
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"title": "Renamed", "description": "things", "sensitive": true})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["title"], json!("Renamed"));
    assert_eq!(body["description"], json!("things"));
    assert_eq!(body["sensitive"], json!(true));

    // Delete.
    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _, _) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_validation() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "validuser", "valid@example.com").await;

    // Missing title.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/collections",
        Some(&token),
        Some(json!({"visibility": "public"})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Empty / over-long title.
    for title in ["", &"x".repeat(501)] {
        let (code, body) = create_collection(&env.app, &token, title, "public").await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{title:?}: {body}");
    }
    // Bad visibility.
    let (code, body) = create_collection(&env.app, &token, "ok", "unlisted").await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Non-closed curation is rejected in v1.
    for curation in ["open", "curated"] {
        let (code, _, body) = request(
            &env.app,
            "POST",
            "/api/v1/yonder/collections",
            Some(&token),
            Some(json!({"title": "ok", "visibility": "public", "curation": curation})),
        )
        .await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{curation}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_enforcement() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "scopeuser", "scope@example.com").await;
    let (_, body) = create_collection(&env.app, &token, "Mine", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    // A token without any collection scope is refused reads...
    set_token_scopes(&env.state.db, "scopeuser", "read:statuses").await;
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    // ...and writes.
    set_token_scopes(&env.state.db, "scopeuser", "write:statuses").await;
    let (code, body) = create_collection(&env.app, &token, "Nope", "public").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{id}/follow"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");

    // The granular scopes themselves are accepted by the scope parser.
    set_token_scopes(
        &env.state.db,
        "scopeuser",
        "read:collections write:collections",
    )
    .await;
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, body) = create_collection(&env.app, &token, "Yes", "private").await;
    assert_eq!(code, StatusCode::OK, "{body}");
}

// ---------------------------------------------------------------------------
// Read visibility
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn show_visibility_matrix() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "visowner", "visowner@example.com").await;
    let other = register(&env.app, "visother", "visother@example.com").await;
    let follower = register(&env.app, "visfan", "visfan@example.com").await;
    let owner_id = account_id(&env.state.db, "visowner").await;
    let follower_id = account_id(&env.state.db, "visfan").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(follower_id)
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();

    for (visibility, anonymous, other_view, follower_view) in [
        ("public", true, true, true),
        ("local", false, true, true),
        ("followers_only", false, false, true),
        ("private", false, false, false),
    ] {
        let (_, body) = create_collection(&env.app, &owner, "matrix", visibility).await;
        let id = body["id"].as_str().unwrap().to_string();
        let path = format!("/api/v1/yonder/collections/{id}");

        let (code, _, _) = request(&env.app, "GET", &path, None, None).await;
        assert_eq!(
            code,
            if anonymous {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            "{visibility} anonymous"
        );
        let (code, _, _) = request(&env.app, "GET", &path, Some(&other), None).await;
        assert_eq!(
            code,
            if other_view {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            "{visibility} other"
        );
        let (code, _, _) = request(&env.app, "GET", &path, Some(&follower), None).await;
        assert_eq!(
            code,
            if follower_view {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            "{visibility} follower"
        );
        // The owner always reads their own collection.
        let (code, _, _) = request(&env.app, "GET", &path, Some(&owner), None).await;
        assert_eq!(code, StatusCode::OK, "{visibility} owner");
    }
}

// ---------------------------------------------------------------------------
// Items: add, fit, consent, idempotence, removal
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_and_list_items() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "adder", "adder@example.com").await;
    let status_id = post(&env.app, &token, "collectable", "public").await;
    let (_, body) = create_collection(&env.app, &token, "Mine", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    let (code, body) = add_item(&env.app, &token, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["items_count"], json!(1));

    // The statuses listing carries the item with cursor pagination.
    let (code, headers, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}/statuses"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let items = body.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!(status_id));
    assert!(headers.get("link").is_some(), "missing Link header");

    // `/statuses/{id}/collections` reports the membership.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/statuses/{status_id}/collections"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_items_paginate_distinctly_across_contributors() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "pageowner", "po@example.com").await;
    let contributor = register(&env.app, "pagecontributor", "pc@example.com").await;
    let owner_id = account_id(&env.state.db, "pageowner").await;
    let contributor_id = account_id(&env.state.db, "pagecontributor").await;
    let first = post(&env.app, &owner, "first page item", "public").await;
    let second = post(&env.app, &contributor, "second page item", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "paged", "public").await;
    let collection = body["id"].as_str().unwrap().to_string();
    let collection_id = collection.parse::<i64>().unwrap();
    for (status, added_by) in [(&first, owner_id), (&second, contributor_id)] {
        sqlx::query(
            "INSERT INTO collection_items (collection_id, status_id, added_by_account_id)              VALUES ($1,$2,$3)",
        )
        .bind(collection_id)
        .bind(status.parse::<i64>().unwrap())
        .bind(added_by)
        .execute(&env.state.db)
        .await
        .unwrap();
    }

    let (code, headers, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{collection}/statuses?limit=1"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let first_page: Vec<String> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(first_page.len(), 1);
    let link = headers
        .get("link")
        .and_then(|value| value.to_str().ok())
        .expect("first page Link header");
    let max_id = link
        .split("max_id=")
        .nth(1)
        .and_then(|rest| rest.split(['&', '>']).next())
        .expect("next cursor");

    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{collection}/statuses?limit=1&max_id={max_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let second_page: Vec<String> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(second_page.len(), 1);
    assert_ne!(first_page, second_page);
    assert!(
        [first, second]
            .into_iter()
            .all(|id| first_page.contains(&id) || second_page.contains(&id)),
        "pages did not cover both contributors: {first_page:?} {second_page:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_is_idempotent() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "idemp", "idemp@example.com").await;
    let status_id = post(&env.app, &token, "collectable", "public").await;
    let (_, body) = create_collection(&env.app, &token, "Mine", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    for round in 0..2 {
        let (code, body) = add_item(&env.app, &token, &id, &status_id).await;
        assert_eq!(code, StatusCode::OK, "round {round}: {body}");
        assert_eq!(body["items_count"], json!(1), "round {round}");
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_items WHERE collection_id = $1")
            .bind(id.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_rejects_too_narrow_post() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "fitter", "fitter@example.com").await;
    let followers_post = post(&env.app, &token, "narrow", "private").await;
    let (_, body) = create_collection(&env.app, &token, "Wide", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    // A followers-only post cannot go into a public collection.
    let (code, body) = add_item(&env.app, &token, &id, &followers_post).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // …but fits once the collection is private.
    let (_, body) = create_collection(&env.app, &token, "Narrow", "private").await;
    let private_id = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &token, &private_id, &followers_post).await;
    assert_eq!(code, StatusCode::OK, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_foreign_post_and_boost_normalization() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author = register(&env.app, "foreignauthor", "fa@example.com").await;
    let owner = register(&env.app, "foreignowner", "fo@example.com").await;
    let status_id = post(&env.app, &author, "someone else's post", "public").await;

    let (_, body) = create_collection(&env.app, &owner, "Theirs", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["items_count"], json!(1));

    // A boost row passed to the add endpoint normalizes to the original.
    let (code, _, boost) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/reblog"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{boost}");
    let boost_id = boost["id"].as_str().unwrap().to_string();
    assert_ne!(boost_id, status_id);
    let (_, body) = create_collection(&env.app, &owner, "Boosts", "public").await;
    let boost_collection = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &owner, &boost_collection, &boost_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    // The stored item references the original, not the boost.
    let stored: i64 =
        sqlx::query_scalar("SELECT status_id FROM collection_items WHERE collection_id = $1")
            .bind(boost_collection.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(stored, status_id.parse::<i64>().unwrap());

    // The save-sheet membership lookup and owner removal accept the
    // boost wrapper too; both normalize to the stored original.
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/statuses/{boost_id}/collections"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(ids.contains(&boost_collection.as_str()), "{ids:?}");
    let (code, _, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{boost_collection}/statuses/{boost_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM collection_items WHERE collection_id = $1")
            .bind(boost_collection.parse::<i64>().unwrap())
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_refusals_are_identical() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let nobody_author = register(&env.app, "nobodyauthor", "na@example.com").await;
    let followers_author = register(&env.app, "follauthor", "fla@example.com").await;
    let owner = register(&env.app, "consentowner", "co@example.com").await;
    set_can_collect(&env.state.db, "nobodyauthor", "nobody").await;
    set_can_collect(&env.state.db, "follauthor", "followers").await;

    let nobody_post = post(&env.app, &nobody_author, "hands off", "public").await;
    let followers_post = post(
        &env.app,
        &followers_author,
        "followers only consent",
        "public",
    )
    .await;
    let (_, body) = create_collection(&env.app, &owner, "Shared", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    // `nobody` refuses outright; `followers` refuses while the owner
    // does not follow the author. Both bodies are byte-identical.
    let (code_a, body_a) = add_item(&env.app, &owner, &id, &nobody_post).await;
    assert_eq!(code_a, StatusCode::FORBIDDEN, "{body_a}");
    let (code_b, body_b) = add_item(&env.app, &owner, &id, &followers_post).await;
    assert_eq!(code_b, StatusCode::FORBIDDEN, "{body_b}");
    assert_eq!(body_a, body_b);
    assert!(body_a["error"].as_str().unwrap().len() > 10);

    // Once the owner follows the `followers` author, consent passes.
    let owner_id = account_id(&env.state.db, "consentowner").await;
    let author_id = account_id(&env.state.db, "follauthor").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(owner_id)
        .bind(author_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (code, body) = add_item(&env.app, &owner, &id, &followers_post).await;
    assert_eq!(code, StatusCode::OK, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_bypass_own_post_and_private_collection() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author = register(&env.app, "strictauthor", "sa@example.com").await;
    let owner = register(&env.app, "bypassowner", "bo@example.com").await;
    set_can_collect(&env.state.db, "strictauthor", "nobody").await;
    let status_id = post(&env.app, &author, "mine alone", "public").await;

    // The author can always collect their own post.
    let (_, body) = create_collection(&env.app, &author, "Own", "public").await;
    let own_collection = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &author, &own_collection, &status_id).await;
    assert_eq!(code, StatusCode::OK, "own post: {body}");

    // …and anyone can file it into a *private* collection (nobody
    // else's audience ever sees it there).
    let (_, body) = create_collection(&env.app, &owner, "Private stash", "private").await;
    let private_collection = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &owner, &private_collection, &status_id).await;
    assert_eq!(code, StatusCode::OK, "private collection: {body}");

    // …but the same post in a shared collection is refused.
    let (_, body) = create_collection(&env.app, &owner, "Shared", "public").await;
    let shared = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &owner, &shared, &status_id).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_item_owner_and_stranger() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "remowner", "ro@example.com").await;
    let stranger = register(&env.app, "remstranger", "rs@example.com").await;
    let status_id = post(&env.app, &owner, "removable", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Mine", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK);

    let path = format!("/api/v1/yonder/collections/{id}/statuses/{status_id}");
    // A stranger (neither owner nor author) gets 404.
    let (code, _, body) = request(&env.app, "DELETE", &path, Some(&stranger), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");

    // The owner removes the item.
    let (code, _, body) = request(&env.app, "DELETE", &path, Some(&owner), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_items WHERE collection_id = $1 AND status_id = $2)",
    )
    .bind(id.parse::<i64>().unwrap())
    .bind(status_id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn author_withdrawal() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author = register(&env.app, "wdauthor", "wa@example.com").await;
    let owner = register(&env.app, "wdowner", "wo@example.com").await;
    let status_id = post(&env.app, &author, "take it back", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Yours", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK);

    // An author whose post was never collected gets the same 404 as a
    // stranger — the endpoint must not become a membership oracle.
    let uncollected = post(&env.app, &author, "not in there", "public").await;
    let path = format!("/api/v1/yonder/collections/{id}/statuses/{uncollected}");
    let (code, _, body) = request(&env.app, "DELETE", &path, Some(&author), None).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");

    // The author withdraws their post through the same DELETE endpoint.
    let path = format!("/api/v1/yonder/collections/{id}/statuses/{status_id}");
    let (code, _, body) = request(&env.app, "DELETE", &path, Some(&author), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_items WHERE collection_id = $1 AND status_id = $2)",
    )
    .bind(id.parse::<i64>().unwrap())
    .bind(status_id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(!exists, "withdrawn item still present");
}

// ---------------------------------------------------------------------------
// Widening conflicts and reconcile enqueues
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widen_conflict_returns_409_with_status_ids() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "widenuser", "wu@example.com").await;
    let public_post = post(&env.app, &token, "wide", "public").await;
    let narrow_post = post(&env.app, &token, "narrow", "followers_only").await;
    let (_, body) = create_collection(&env.app, &token, "Staged", "private").await;
    let id = body["id"].as_str().unwrap().to_string();
    for status in [&public_post, &narrow_post] {
        let (code, body) = add_item(&env.app, &token, &id, status).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }

    // Widening to public: the followers-only item blocks it, and the
    // 409 body names exactly that status.
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"visibility": "public"})),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].is_string(), "{body}");
    let ids: Vec<&str> = body["status_ids"]
        .as_array()
        .expect("status_ids array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![narrow_post.as_str()], "{body}");

    // The visibility was not applied.
    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(body["visibility"], json!("private"));

    // Removing the offending item unblocks the widening.
    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{id}/statuses/{narrow_post}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"visibility": "public"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["visibility"], json!("public"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widen_conflict_includes_consent_failures() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author = register(&env.app, "wcauthor", "wc@example.com").await;
    let owner = register(&env.app, "wcowner", "wco@example.com").await;
    set_can_collect(&env.state.db, "wcauthor", "nobody").await;
    let status_id = post(&env.app, &author, "not for sharing", "public").await;

    // A private collection accepts the post (consent exempt); widening
    // it to public must surface the same post in the 409 `status_ids`.
    let (_, body) = create_collection(&env.app, &owner, "Staged", "private").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&owner),
        Some(json!({"visibility": "public"})),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{body}");
    let ids: Vec<&str> = body["status_ids"]
        .as_array()
        .expect("status_ids array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![status_id.as_str()], "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widen_and_narrow_enqueue_reconcile() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "reconuser", "ru@example.com").await;
    drain_queue(&env, "federation").await;

    // Creating with a federated visibility enqueues `collection_widened`.
    let (_, body) = create_collection(&env.app, &token, "Fed", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        payloads.iter().any(|p| {
            p["kind"] == json!("collection_widened")
                && p["collection_id"].as_i64() == id.parse::<i64>().ok()
        }),
        "no collection_widened in {payloads:?}"
    );

    // Narrowing enqueues `collection_narrowed`.
    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"visibility": "followers_only"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        payloads.iter().any(|p| {
            p["kind"] == json!("collection_narrowed")
                && p["collection_id"].as_i64() == id.parse::<i64>().ok()
        }),
        "no collection_narrowed in {payloads:?}"
    );

    // `local` and `followers_only` are ordered for the post-fit matrix,
    // but federation state changes in the opposite direction across that
    // boundary: local stops federation while followers-only starts it.
    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"visibility": "local"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        payloads.iter().any(|p| {
            p["kind"] == json!("collection_narrowed")
                && p["collection_id"].as_i64() == id.parse::<i64>().ok()
        }),
        "followers_only -> local did not enqueue collection_narrowed: {payloads:?}"
    );

    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&token),
        Some(json!({"visibility": "followers_only"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        payloads.iter().any(|p| {
            p["kind"] == json!("collection_widened")
                && p["collection_id"].as_i64() == id.parse::<i64>().ok()
        }),
        "local -> followers_only did not enqueue collection_widened: {payloads:?}"
    );

    // Creating a private collection enqueues nothing.
    drain_queue(&env, "federation").await;
    let (_, body) = create_collection(&env.app, &token, "Quiet", "private").await;
    assert!(body["id"].is_string());
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        !payloads.iter().any(|p| p["kind"]
            .as_str()
            .is_some_and(|k| k.starts_with("collection_"))),
        "unexpected reconcile in {payloads:?}"
    );
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_and_unfollow_local_collection() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "subowner", "so@example.com").await;
    let fan = register(&env.app, "subfan", "sf@example.com").await;
    let (_, body) = create_collection(&env.app, &owner, "Watched", "public").await;
    let id = body["id"].as_str().unwrap().to_string();

    // Tier A follow.
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{id}/follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["subscribed"], json!("yonder"));

    // The following list includes it.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections?following=true",
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id));
    assert_eq!(rows[0]["subscribed"], json!("yonder"));

    // Unfollow.
    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{id}/follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/collections?following=true",
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 0);

    // Tier B (owner-follow) subscribes with the `actor` transport.
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{id}/owner-follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["subscribed"], json!("actor"));
    let (code, _, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{id}/owner-follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);

    // Tier B is itself an owner-follow subscription, so it can enter a
    // followers-only collection without a pre-existing owner follow.
    let (_, body) = create_collection(&env.app, &owner, "Watched limited", "followers_only").await;
    let limited = body["id"].as_str().unwrap().to_string();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{limited}/owner-follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["subscribed"], json!("actor"));
    let fan_id = account_id(&env.state.db, "subfan").await;
    let owner_id = account_id(&env.state.db, "subowner").await;
    let collection_only: bool = sqlx::query_scalar(
        "SELECT collection_only FROM follows WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(fan_id)
    .bind(owner_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(collection_only);

    // A private collection refuses a stranger's Tier A follow.
    let (_, body) = create_collection(&env.app, &owner, "Hidden", "private").await;
    let hidden = body["id"].as_str().unwrap().to_string();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{hidden}/follow"),
        Some(&fan),
        None,
    )
    .await;
    assert!(
        code == StatusCode::FORBIDDEN || code == StatusCode::NOT_FOUND,
        "private follow: {code} {body}"
    );
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{hidden}/owner-follow"),
        Some(&fan),
        None,
    )
    .await;
    assert!(
        code == StatusCode::FORBIDDEN || code == StatusCode::NOT_FOUND,
        "private owner-follow: {code} {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn following_list_hides_subscriptions_that_lost_access() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "narrowowner", "no@example.com").await;
    let subscriber = register(&env.app, "narrowsub", "ns@example.com").await;
    let (_, body) = create_collection(&env.app, &owner, "narrowing", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{id}/follow"),
        Some(&subscriber),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let following_path = "/api/v1/yonder/collections?following=true";
    let (code, _, body) = request(&env.app, "GET", following_path, Some(&subscriber), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(body
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == json!(id)));

    let (code, _, body) = request(
        &env.app,
        "PUT",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&owner),
        Some(json!({"visibility": "private"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, _, body) = request(&env.app, "GET", following_path, Some(&subscriber), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(
        !body
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == json!(id)),
        "private narrowed collection leaked in following list: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_follow_validates_input() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "remfan", "rf@example.com").await;

    // Missing uri.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/remote-collections/follow",
        Some(&token),
        Some(json!({"transport": "pull"})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Bad transport.
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/remote-collections/follow",
        Some(&token),
        Some(json!({"uri": "https://remote.example/collections/1", "transport": "pigeon"})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Unfollow of an unknown remote collection is a no-op 200.
    let (code, _, body) = request(
        &env.app,
        "DELETE",
        "/api/v1/yonder/remote-collections/follow",
        Some(&token),
        Some(json!({"uri": "https://remote.example/collections/never-seen"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_refresh_validates_and_refreshes_without_subscribing() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "refreshuser", "refresh@example.com").await;
    let account = account_id(&env.state.db, "refreshuser").await;
    let path = "/api/v1/yonder/remote-collections/refresh";

    let (code, _, body) = request(&env.app, "POST", path, Some(&token), Some(json!({}))).await;
    assert_eq!(
        code,
        StatusCode::UNPROCESSABLE_ENTITY,
        "missing uri: {body}"
    );
    let (code, _, body) = request(
        &env.app,
        "POST",
        path,
        Some(&token),
        Some(json!({"uri": "not-a-url"})),
    )
    .await;
    assert_eq!(
        code,
        StatusCode::UNPROCESSABLE_ENTITY,
        "malformed uri: {body}"
    );
    let local_uri = format!("{BASE}/ap/users/refreshuser/collections/1");
    let (code, _, body) = request(
        &env.app,
        "POST",
        path,
        Some(&token),
        Some(json!({"uri": local_uri})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "local uri: {body}");

    let empty_origin = serve_docs(|_| vec![]).await;
    let (code, _, body) = request(
        &env.app,
        "POST",
        path,
        Some(&token),
        Some(json!({"uri": format!("{empty_origin}/collections/missing")})),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND, "unknown uri: {body}");

    let base = serve_docs(|base| {
        vec![
            ("/collections/picks", collection_doc(base, 0)),
            (
                "/collections/picks/pages/1",
                collection_page(base, 1, vec![], false),
            ),
        ]
    })
    .await;
    seed_pull_owner(&env.state.db, &base).await;
    let uri = format!("{base}/collections/picks");
    let (code, _, body) = request(
        &env.app,
        "POST",
        path,
        Some(&token),
        Some(json!({"uri": uri})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "refresh: {body}");
    assert_eq!(body["title"], json!("Picks"));
    assert_eq!(body["uri"], json!(uri));
    assert!(body["last_fetched_at"].as_str().is_some(), "{body}");

    let row = store::get_by_uri(&env.state.db, body["uri"].as_str().unwrap())
        .await
        .unwrap()
        .expect("refreshed collection cached");
    assert!(row.fetched_at.is_some());
    let subscriptions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_follows          WHERE account_id = $1 AND remote_collection_id = $2",
    )
    .bind(account)
    .bind(row.id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(subscriptions, 0, "refresh must not create a subscription");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_followers_only_remote_collection_can_be_subscribed_without_refetch() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let actor_user = register(&env.app, "cachedactor", "ca@example.com").await;
    let yonder_user = register(&env.app, "cachedyonder", "cy@example.com").await;

    // `remote.example` intentionally has no test server: success proves the
    // subscription used the pushed cache rather than trying a signed refetch.
    let (_, _, _) =
        insert_cached_remote_collection(&env.state.db, "cached-actor-target", "followers_only")
            .await;
    let actor_uri = "https://remote.example/collections/cached-actor-target";
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/remote-collections/follow",
        Some(&actor_user),
        Some(json!({"uri": actor_uri, "transport": "actor"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "actor subscribe: {body}");
    assert_eq!(body["visibility"], json!("followers_only"));

    let (_, _, _) =
        insert_cached_remote_collection(&env.state.db, "cached-yonder-target", "followers_only")
            .await;
    let yonder_uri = "https://remote.example/collections/cached-yonder-target";
    let (code, _, body) = request(
        &env.app,
        "POST",
        "/api/v1/yonder/remote-collections/follow",
        Some(&yonder_user),
        Some(json!({"uri": yonder_uri, "transport": "yonder"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "yonder subscribe: {body}");
    assert_eq!(body["visibility"], json!("followers_only"));
}

// ---------------------------------------------------------------------------
// Account collections
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_collections_respect_viewer() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "acctowner", "ao@example.com").await;
    let other = register(&env.app, "acctother", "at@example.com").await;
    let owner_id = account_id(&env.state.db, "acctowner").await;

    for visibility in ["public", "local", "private"] {
        let (code, body) = create_collection(&env.app, &owner, visibility, visibility).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }
    let path = format!("/api/v1/yonder/accounts/{owner_id}/collections");

    // Anonymous sees exactly the public one.
    let (code, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["visibility"], json!("public"));

    // A local viewer sees public + local.
    let (code, _, body) = request(&env.app, "GET", &path, Some(&other), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 2);

    // The owner sees all three.
    let (code, _, body) = request(&env.app, "GET", &path, Some(&owner), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 3);

    // Unknown accounts are 404.
    let (code, _, _) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/accounts/999999999/collections",
        Some(&other),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_remote_detail_and_statuses_follow_visibility_hints() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let viewer = register(&env.app, "remoteviewer", "rv@example.com").await;
    let viewer_id = account_id(&env.state.db, "remoteviewer").await;

    let (public_id, _public_owner, public_status) =
        insert_cached_remote_collection(&env.state.db, "publicremote", "public").await;
    for path in [
        format!("/api/v1/yonder/remote-collections/{public_id}"),
        format!("/api/v1/yonder/remote-collections/{public_id}/statuses"),
    ] {
        let (code, _, body) = request(&env.app, "GET", &path, None, None).await;
        assert_eq!(code, StatusCode::OK, "{path}: {body}");
    }
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/remote-collections/{public_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(format!("remote:{public_id}")));
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/remote-collections/{public_id}/statuses"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap()[0]["id"], json!(public_status));

    // Narrower hints fail closed for anonymous and unrelated users in
    // exactly the same way as a local collection.
    let (followers_id, followers_owner, _) =
        insert_cached_remote_collection(&env.state.db, "followersremote", "followers_only").await;
    for token in [None, Some(viewer.as_str())] {
        for path in [
            format!("/api/v1/yonder/remote-collections/{followers_id}"),
            format!("/api/v1/yonder/remote-collections/{followers_id}/statuses"),
        ] {
            let (code, _, body) = request(&env.app, "GET", &path, token, None).await;
            assert_eq!(code, StatusCode::NOT_FOUND, "{path}: {body}");
        }
    }

    // The owner-follower fact opens a followers-only remote collection.
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(viewer_id)
        .bind(followers_owner)
        .execute(&env.state.db)
        .await
        .unwrap();
    for path in [
        format!("/api/v1/yonder/remote-collections/{followers_id}"),
        format!("/api/v1/yonder/remote-collections/{followers_id}/statuses"),
    ] {
        let (code, _, body) = request(&env.app, "GET", &path, Some(&viewer), None).await;
        assert_eq!(code, StatusCode::OK, "{path}: {body}");
    }
}

// ---------------------------------------------------------------------------
// Bookmarks are untouched
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bookmarks_unaffected_by_collections() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "bmuser", "bm@example.com").await;
    let status_id = post(&env.app, &token, "both", "public").await;

    // Bookmark the post through the existing endpoints.
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/bookmark"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["bookmarked"], json!(true));

    // …and collect it.
    let (_, body) = create_collection(&env.app, &token, "Both", "private").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &token, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK);

    // The bookmark list is unchanged in shape and content.
    let (code, _, body) = request(&env.app, "GET", "/api/v1/bookmarks", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(status_id));
    assert_eq!(rows[0]["bookmarked"], json!(true));

    // Unbookmarking leaves the collection item intact.
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/statuses/{status_id}/unbookmark"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["bookmarked"], json!(false));
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}/statuses"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Settings: can_collect round trip
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn can_collect_settings_round_trip() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let token = register(&env.app, "setuser", "set@example.com").await;

    // Default is `everyone`.
    let (code, _, body) = request(
        &env.app,
        "GET",
        "/api/v1/yonder/settings",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["can_collect"], json!("everyone"));

    // Invalid values are 422.
    let (code, _, body) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&token),
        Some(json!({"can_collect": "sometimes"})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Tightening the policy round-trips and enqueues the reconcile job.
    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&token),
        Some(json!({"can_collect": "nobody"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["can_collect"], json!("nobody"));
    let stored: String = sqlx::query_scalar(
        "SELECT a.can_collect FROM accounts a \
         JOIN users u ON u.account_id = a.id WHERE a.username = 'setuser'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(stored, "nobody");
    let account = account_id(&env.state.db, "setuser").await;
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        payloads.iter().any(|p| {
            p["kind"] == json!("can_collect") && p["author_id"].as_i64() == Some(account)
        }),
        "no can_collect reconcile in {payloads:?}"
    );

    // Loosening again does not enqueue another reconcile.
    drain_queue(&env, "federation").await;
    let (code, _, body) = request(
        &env.app,
        "PATCH",
        "/api/v1/yonder/settings",
        Some(&token),
        Some(json!({"can_collect": "everyone"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["can_collect"], json!("everyone"));
    let payloads = drain_queue(&env, "federation").await;
    assert!(
        !payloads.iter().any(|p| p["kind"] == json!("can_collect")),
        "unexpected reconcile in {payloads:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_remove_of_tombstoned_item_still_publishes_remove() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "tombowner", "to@example.com").await;
    let owner_id = account_id(&env.state.db, "tombowner").await;
    let remote_follower = sqlx::query_scalar::<_, i64>(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, shared_inbox) \
         VALUES ('remote.example', 'tombfan', 'https://remote.example/users/tombfan', \
                 'https://remote.example/users/tombfan', \
                 'https://remote.example/users/tombfan/inbox', 'https://remote.example/inbox') \
         RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1,$2)")
        .bind(remote_follower)
        .bind(owner_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let status_id = post(&env.app, &owner, "deleted but removable", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Tombstoned", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK);
    let status_db_id = status_id.parse::<i64>().unwrap();
    let ledger_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_federation WHERE collection_id = $1 AND status_id = $2",
    )
    .bind(id.parse::<i64>().unwrap())
    .bind(status_db_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(ledger_before > 0, "test setup did not ledger the Add");

    sqlx::query("UPDATE statuses SET tombstone = true WHERE id = $1")
        .bind(status_db_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (code, _, body) = request(
        &env.app,
        "DELETE",
        &format!("/api/v1/yonder/collections/{id}/statuses/{status_id}"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let removes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM activities WHERE local AND type = 'Remove'")
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(removes > 0, "tombstoned item removal published no Remove");
    let ledger_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM collection_federation WHERE collection_id = $1 AND status_id = $2",
    )
    .bind(id.parse::<i64>().unwrap())
    .bind(status_db_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(ledger_after, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_collection_statuses_allow_the_same_anonymous_read_as_show() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "anonitems", "ai@example.com").await;
    let status_id = post(&env.app, &owner, "visible anonymously", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Open", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK);

    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}/statuses"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(status_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_add_boosts_local_collection_subscriber() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "boostowner", "bo@example.com").await;
    let fan = register(&env.app, "boostfan", "bf@example.com").await;
    let fan_id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE username = 'boostfan' AND domain IS NULL",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let status_id = post(&env.app, &owner, "collector's item", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Boosted picks", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, _, body) = request(
        &env.app,
        "POST",
        &format!("/api/v1/yonder/collections/{id}/follow"),
        Some(&fan),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let (code, body) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let boost: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses \
         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
    )
    .bind(fan_id)
    .bind(status_id.parse::<i64>().unwrap())
    .fetch_optional(&env.state.db)
    .await
    .unwrap();
    let boost = boost.expect("local subscriber must auto-boost a local add");
    let refs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM status_collection_refs \
         WHERE status_id = $1 AND collection_id = $2",
    )
    .bind(boost)
    .bind(id.parse::<i64>().unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(refs, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_count_hides_items_the_viewer_cannot_see() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let author = register(&env.app, "countauthor", "countauthor@example.com").await;
    let owner = register(&env.app, "countowner", "countowner@example.com").await;
    let viewer = register(&env.app, "countviewer", "countviewer@example.com").await;
    let status_id = post(&env.app, &author, "counted", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Counted", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    let (code, body) = add_item(&env.app, &owner, &id, &status_id).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["items_count"], json!(1));

    // The viewer blocks the author: the item is hidden from them, and
    // the count must not reveal that it exists.
    let viewer_id = account_id(&env.state.db, "countviewer").await;
    let author_id = account_id(&env.state.db, "countauthor").await;
    sqlx::query(
        "INSERT INTO blocks (account_id, target_account_id) \
         VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(viewer_id)
    .bind(author_id)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(body["items_count"], json!(0), "{body}");

    // Anonymous viewers still see the public item.
    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(body["items_count"], json!(1), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_profile_collections_are_discovered_through_the_actor_index() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            (
                "/users/owner/collections",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/users/owner/collections"),
                    "type": "OrderedCollection",
                    "totalItems": 1,
                    "orderedItems": [format!("{base}/collections/picks")],
                }),
            ),
            (
                "/collections/picks",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/collections/picks"),
                    "type": "OrderedCollection",
                    "attributedTo": format!("{base}/users/owner"),
                    "name": "Picks",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "totalItems": 0,
                    "orderedItems": [],
                }),
            ),
        ]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;

    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/accounts/{owner_id}/collections"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let cards = body.as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["title"], json!("Picks"));
    assert!(cards[0]["id"].as_str().unwrap().starts_with("remote:"));
    assert_eq!(
        cards[0]["uri"],
        json!(format!("{base}/collections/picks")),
        "{}",
        serde_json::to_string(&cards[0]).unwrap_or_default()
    );
    let cached = store::get_by_uri(&env.state.db, &format!("{base}/collections/picks"))
        .await
        .unwrap();
    assert!(cached.is_some(), "the discovered document is cached");

    // A non-Yonder origin (no collections index) yields an empty tab,
    // not an error.
    let other_owner: i64 = sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, actor_data) \
         VALUES ('unreachable.example', 'nonyonder', \
                 'https://unreachable.example/users/nonyonder', \
                 'https://unreachable.example/users/nonyonder', \
                 'https://unreachable.example/users/nonyonder/inbox', '{}') \
         RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/accounts/{other_owner}/collections"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 0);
}

/// The last recorded index fetch for `owner`: its timestamp as text
/// (so a refetch is visible as a changed value) and its outcome.
async fn index_fetch_row(db: &PgPool, owner: i64) -> Option<(String, bool)> {
    sqlx::query_as(
        "SELECT fetched_at::text, ok FROM collection_index_fetches WHERE owner_account_id = $1",
    )
    .bind(owner)
    .fetch_optional(db)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_index_fetches_are_cached_with_a_negative_ttl() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            (
                "/users/owner/collections",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/users/owner/collections"),
                    "type": "OrderedCollection",
                    "totalItems": 1,
                    "orderedItems": [format!("{base}/collections/picks")],
                }),
            ),
            (
                "/collections/picks",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/collections/picks"),
                    "type": "OrderedCollection",
                    "attributedTo": format!("{base}/users/owner"),
                    "name": "Picks",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "totalItems": 0,
                    "orderedItems": [],
                }),
            ),
        ]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let path = format!("/api/v1/yonder/accounts/{owner_id}/collections");

    // A successful index is reused for the discovery TTL: a second
    // profile view does not refetch it.
    let (code, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
    let first = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert!(first.1, "the index fetch succeeded");
    let (_, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(
        index_fetch_row(&env.state.db, owner_id).await,
        Some(first.clone())
    );

    // Past the TTL the index is refetched.
    sqlx::query(
        "UPDATE collection_index_fetches SET fetched_at = now() - interval '2 hours' \
         WHERE owner_account_id = $1",
    )
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    let refreshed = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert_ne!(refreshed.0, first.0, "the stale index was refetched");

    // A failing origin is remembered: repeated views within the
    // negative TTL do not contact it again.
    let other_owner: i64 = sqlx::query_scalar(
        "INSERT INTO accounts \
             (domain, username, actor_id, url, inbox, actor_data) \
         VALUES ('unreachable.example', 'negcache', \
                 'https://unreachable.example/users/negcache', \
                 'https://unreachable.example/users/negcache', \
                 'https://unreachable.example/users/negcache/inbox', '{}') \
         RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let other_path = format!("/api/v1/yonder/accounts/{other_owner}/collections");
    let (code, _, body) = request(&env.app, "GET", &other_path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let failed = index_fetch_row(&env.state.db, other_owner).await.unwrap();
    assert!(!failed.1, "the index fetch failed");
    let (_, _, body) = request(&env.app, "GET", &other_path, None, None).await;
    assert_eq!(body.as_array().unwrap().len(), 0);
    assert_eq!(
        index_fetch_row(&env.state.db, other_owner).await,
        Some(failed.clone())
    );

    // The negative TTL is short: a failure is retried once it expires.
    sqlx::query(
        "UPDATE collection_index_fetches SET fetched_at = now() - interval '10 minutes' \
         WHERE owner_account_id = $1",
    )
    .bind(other_owner)
    .execute(&env.state.db)
    .await
    .unwrap();
    request(&env.app, "GET", &other_path, None, None).await;
    let retried = index_fetch_row(&env.state.db, other_owner).await.unwrap();
    assert_ne!(retried.0, failed.0, "the failed index was retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_profile_discovery_skips_blocked_origins() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![(
            "/users/owner/collections",
            json!({
                "@context": "https://www.w3.org/ns/activitystreams",
                "id": format!("{base}/users/owner/collections"),
                "type": "OrderedCollection",
                "totalItems": 1,
                "orderedItems": [format!("{base}/collections/picks")],
            }),
        )]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let host = url::Url::parse(&base)
        .unwrap()
        .host_str()
        .unwrap()
        .to_string();
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ($1, 'suspend')")
        .bind(&host)
        .execute(&env.state.db)
        .await
        .unwrap();

    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/accounts/{owner_id}/collections"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 0);
    assert!(
        index_fetch_row(&env.state.db, owner_id).await.is_none(),
        "a suspended origin is never contacted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_count_matches_the_listing_for_mixed_viewers() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "mixowner", "mixowner@example.com").await;
    let author_a = register(&env.app, "mixauthora", "mixauthora@example.com").await;
    let author_b = register(&env.app, "mixauthorb", "mixauthorb@example.com").await;
    let viewer = register(&env.app, "mixviewer", "mixviewer@example.com").await;
    let a1 = post(&env.app, &author_a, "a one", "public").await;
    let a2 = post(&env.app, &author_a, "a two", "public").await;
    let b1 = post(&env.app, &author_b, "b one", "public").await;
    let (_, body) = create_collection(&env.app, &owner, "Mixed", "public").await;
    let id = body["id"].as_str().unwrap().to_string();
    for status in [&a1, &a2, &b1] {
        let (code, body) = add_item(&env.app, &owner, &id, status).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    }

    // The viewer blocks author A: two of the three items are hidden, and
    // both the count and the listing must agree on the single visible one.
    let viewer_id = account_id(&env.state.db, "mixviewer").await;
    let author_a_id = account_id(&env.state.db, "mixauthora").await;
    sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2)")
        .bind(viewer_id)
        .bind(author_a_id)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(body["items_count"], json!(1), "{body}");
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}/statuses"),
        Some(&viewer),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1, "{body}");

    // Anonymous viewers see all three, and the count says so.
    let (_, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/collections/{id}"),
        None,
        None,
    )
    .await;
    assert_eq!(body["items_count"], json!(3), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_ids_are_snowflakes() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let owner = register(&env.app, "snowowner", "snowowner@example.com").await;
    let (_, body) = create_collection(&env.app, &owner, "Snow", "public").await;
    let id: i64 = body["id"].as_str().unwrap().parse().unwrap();
    // Sequential identity values would be tiny; snowflakes carry the
    // epoch-millisecond timestamp in their high bits.
    assert!(id > 1 << 40, "collection id {id} is not a snowflake");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_profile_pages_skip_hidden_cached_collections() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let base = serve_docs(|base| {
        vec![
            (
                "/users/owner/collections",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/users/owner/collections"),
                    "type": "OrderedCollection",
                    "totalItems": 1,
                    "orderedItems": [format!("{base}/collections/picks")],
                }),
            ),
            (
                "/collections/picks",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/collections/picks"),
                    "type": "OrderedCollection",
                    "attributedTo": format!("{base}/users/owner"),
                    "name": "Picks",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "totalItems": 0,
                    "orderedItems": [],
                }),
            ),
        ]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let path = format!("/api/v1/yonder/accounts/{owner_id}/collections");
    let (code, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);

    // Two newer cached followers_only collections the anonymous viewer
    // cannot see. They sort ahead of the public one, so a page of one
    // used to be spent on them and came back empty.
    for slug in ["hidden-1", "hidden-2"] {
        store::remote_collection_upsert(
            &env.state.db,
            &RemoteCollectionUpsert {
                uri: format!("{base}/collections/{slug}"),
                owner_account_id: owner_id,
                doc_type: "OrderedCollection".into(),
                title: Some(slug.into()),
                summary: None,
                sensitive: false,
                visibility_hint: "followers_only".into(),
                total_items: Some(0),
                etag: None,
                remote_updated: None,
                remote_hash: None,
            },
        )
        .await
        .unwrap();
    }

    let (code, _, body) = request(&env.app, "GET", &format!("{path}?limit=1"), None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let cards = body.as_array().unwrap();
    assert_eq!(
        cards.len(),
        1,
        "the visible collection must not be paged away: {body}"
    );
    assert_eq!(cards[0]["title"], json!("Picks"));
}

/// Document routes for `count` collections listed by one index.
fn many_collection_docs(base: &str, count: usize) -> Vec<(&'static str, Value)> {
    let mut docs = vec![(
        "/users/owner/collections",
        json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{base}/users/owner/collections"),
            "type": "OrderedCollection",
            "totalItems": count,
            "orderedItems": (0..count)
                .map(|i| format!("{base}/collections/many{i}"))
                .collect::<Vec<_>>(),
        }),
    )];
    for i in 0..count {
        let doc = json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "id": format!("{base}/collections/many{i}"),
            "type": "OrderedCollection",
            "attributedTo": format!("{base}/users/owner"),
            "name": format!("Many {i}"),
            "to": ["https://www.w3.org/ns/activitystreams#Public"],
            "totalItems": 0,
            "orderedItems": [],
        });
        // `serve_docs` takes static paths; leak the small route names.
        docs.push((
            Box::leak(format!("/collections/many{i}").into_boxed_str()),
            doc,
        ));
    }
    docs
}

async fn cached_remote_count(db: &PgPool, owner: i64) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM remote_collections WHERE owner_account_id = $1")
        .bind(owner)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_profile_refreshes_are_bounded_per_request() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let base = serve_docs(|base| many_collection_docs(base, 7)).await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let path = format!("/api/v1/yonder/accounts/{owner_id}/collections");

    // One anonymous view does not fetch the whole index synchronously.
    let (code, _, body) = request(&env.app, "GET", &path, None, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let first = cached_remote_count(&env.state.db, owner_id).await;
    assert!(first <= 5, "one request refreshed {first} documents");
    let (_, ok): (String, bool) = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert!(
        !ok,
        "an incomplete refresh is retried sooner than the index TTL"
    );

    // The next view past the retry window continues where it stopped.
    sqlx::query(
        "UPDATE collection_index_fetches SET fetched_at = now() - interval '10 minutes' \
         WHERE owner_account_id = $1",
    )
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    request(&env.app, "GET", &path, None, None).await;
    assert_eq!(cached_remote_count(&env.state.db, owner_id).await, 7);
    let (_, ok) = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert!(ok, "a complete refresh is reused for the index TTL");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_remote_documents_are_retried_before_the_index_ttl() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    // The index lists `gone`, which the origin does not serve.
    let base = serve_docs(|base| {
        vec![
            (
                "/users/owner/collections",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/users/owner/collections"),
                    "type": "OrderedCollection",
                    "totalItems": 2,
                    "orderedItems": [
                        format!("{base}/collections/picks"),
                        format!("{base}/collections/gone"),
                    ],
                }),
            ),
            (
                "/collections/picks",
                json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{base}/collections/picks"),
                    "type": "OrderedCollection",
                    "attributedTo": format!("{base}/users/owner"),
                    "name": "Picks",
                    "to": ["https://www.w3.org/ns/activitystreams#Public"],
                    "totalItems": 0,
                    "orderedItems": [],
                }),
            ),
        ]
    })
    .await;
    let owner_id = seed_pull_owner(&env.state.db, &base).await;
    let path = format!("/api/v1/yonder/accounts/{owner_id}/collections");
    request(&env.app, "GET", &path, None, None).await;
    let (first_fetch, ok) = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert!(
        !ok,
        "a listed document failed, so the index is not complete"
    );

    // Only the negative TTL has passed, not the hour-long index TTL: the
    // index and its documents are retried.
    sqlx::query(
        "UPDATE collection_index_fetches SET fetched_at = now() - interval '10 minutes' \
         WHERE owner_account_id = $1",
    )
    .bind(owner_id)
    .execute(&env.state.db)
    .await
    .unwrap();
    request(&env.app, "GET", &path, None, None).await;
    let (retried, _) = index_fetch_row(&env.state.db, owner_id).await.unwrap();
    assert_ne!(retried, first_fetch, "the failed document was retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_collection_search_respects_visibility() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (public_id, _, _) =
        insert_cached_remote_collection(&env.state.db, "searchpub", "public").await;
    let (followers_id, followers_owner, _) =
        insert_cached_remote_collection(&env.state.db, "searchfol", "followers_only").await;

    // Anonymous callers find the cached public collection; the
    // followers_only hint keeps its collection out of the results.
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=searchpub&type=collections",
        None,
        None,
    )
    .await;
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["id"], json!(format!("remote:{public_id}")));
    assert_eq!(hits[0]["title"], json!("searchpub"));
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=searchfol&type=collections",
        None,
        None,
    )
    .await;
    assert!(body["collections"].as_array().unwrap().is_empty(), "{body}");

    // A local follower of the remote owner passes the hint gate.
    let viewer = register(&env.app, "searchviewer", "searchviewer@example.com").await;
    let viewer_id = account_id(&env.state.db, "searchviewer").await;
    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(viewer_id)
        .bind(followers_owner)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=searchfol&type=collections",
        Some(&viewer),
        None,
    )
    .await;
    let hits = body["collections"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{body}");
    assert_eq!(hits[0]["id"], json!(format!("remote:{followers_id}")));

    // Untyped text search populates the collections bucket too.
    let (_, _, body) = request(&env.app, "GET", "/api/v2/search?q=searchpub", None, None).await;
    assert_eq!(body["collections"].as_array().unwrap().len(), 1, "{body}");

    // A suspended owner vanishes from search.
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(followers_owner)
        .execute(&env.state.db)
        .await
        .unwrap();
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=searchfol&type=collections",
        Some(&viewer),
        None,
    )
    .await;
    assert!(body["collections"].as_array().unwrap().is_empty(), "{body}");

    // A suspended origin domain vanishes from search.
    sqlx::query(
        "INSERT INTO domain_blocks (domain, severity) VALUES ('remote.example', 'suspend')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    let (_, _, body) = request(
        &env.app,
        "GET",
        "/api/v2/search?q=searchpub&type=collections",
        None,
        None,
    )
    .await;
    assert!(body["collections"].as_array().unwrap().is_empty(), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_items_count_prefers_materialized_rows() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(true).await else {
        return;
    };
    let (remote_id, owner_id, _) =
        insert_cached_remote_collection(&env.state.db, "countpush", "public").await;

    // A pushed Add arrived after the document fetch: the materialized
    // rows now exceed the stale document total, and the count must not
    // go backwards.
    let status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility, local, uri, url) \
         VALUES ($1, 'second', 'public', false, $2, $2) RETURNING id",
    )
    .bind(owner_id)
    .bind("https://remote.example/objects/countpush-second")
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(store::append_remote_item(
        &env.state.db,
        remote_id,
        status_id,
        owner_id,
        "https://remote.example/statuses/countpush-second",
        2,
        10,
    )
    .await
    .unwrap());
    let (code, _, body) = request(
        &env.app,
        "GET",
        &format!("/api/v1/yonder/remote-collections/{remote_id}"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["items_count"], json!(2), "{body}");
}
