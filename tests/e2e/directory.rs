//! Profile-directory integration tests: ordering, scope gates, account
//! opt-in, remote discoverability, exclusions and offset pagination.
//! Runs against Postgres + Redis in testcontainers; skipped when no
//! container runtime is reachable.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::{
    config::{Config, RateLimit},
    http::{build_router, AppState},
};

use crate::harness;

struct Env {
    app: Router,
    state: Arc<AppState>,
}

async fn test_env(mut config: Config) -> Option<Env> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let redis_handle = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    let rl = RateLimit {
        limit: 10_000,
        period_seconds: 60,
        authenticated_limit: None,
    };
    config.rate_limit.authentication = rl.clone();
    config.rate_limit.account_creation = rl;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-directory-{}", uuid::Uuid::new_v4()))
        .display()
        .to_string();

    let state = Arc::new(AppState::new(config, pool, redis_handle));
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

async fn get(app: &Router, path: &str) -> (StatusCode, Value, HeaderMap) {
    let resp = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(json!({})),
        headers,
    )
}

async fn set_followers(db: &PgPool, username: &str, domain: Option<&str>, count: i32) {
    sqlx::query(
        "UPDATE accounts SET followers_count = $3 \
         WHERE username = $1 AND domain IS NOT DISTINCT FROM $2",
    )
    .bind(username)
    .bind(domain)
    .bind(count)
    .execute(db)
    .await
    .unwrap();
}

/// Insert a remote actor carrying a real actor document — exactly the
/// established shape the directory is allowed to surface.
async fn insert_remote(db: &PgPool, username: &str, followers: i32, discoverable: bool) -> i64 {
    insert_remote_on(db, "remote.example", username, followers, discoverable).await
}

/// Same as [`insert_remote`] but on a caller-chosen domain.
async fn insert_remote_on(
    db: &PgPool,
    domain: &str,
    username: &str,
    followers: i32,
    discoverable: bool,
) -> i64 {
    let actor_id = format!("https://{domain}/users/{username}");
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO accounts ( \
             domain, username, actor_id, url, inbox, actor_data, \
             actor_type, followers_count, discoverable \
         ) VALUES ( \
             $7, $1, $2, $2, $3, $4, 'Person', $5, $6 \
         ) RETURNING id",
    )
    .bind(username)
    .bind(&actor_id)
    .bind(format!("{actor_id}/inbox"))
    .bind(json!({"preferredUsername": username}))
    .bind(followers)
    .bind(discoverable)
    .bind(domain)
    .fetch_one(db)
    .await
    .unwrap()
}

fn accts(body: &Value) -> Vec<String> {
    body.as_array()
        .unwrap()
        .iter()
        .map(|a| a["acct"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_directory_orders_and_filters_profiles() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };

    // With the local directory disabled by default, even a highly
    // followed local account does not leak into the global scope.
    register(&env.app, "alice").await;
    set_followers(&env.state.db, "alice", None, 999).await;

    insert_remote(&env.state.db, "ada", 20, true).await;
    // Same follower count as ada but inserted later: the id tie-break
    // makes the ordering deterministic and newest-first.
    insert_remote(&env.state.db, "zoe", 20, true).await;
    insert_remote(&env.state.db, "top", 50, true).await;
    insert_remote(&env.state.db, "hidden", 100, false).await;
    let app_actor = insert_remote(&env.state.db, "app", 100, true).await;
    sqlx::query("UPDATE accounts SET actor_type = 'Application' WHERE id = $1")
        .bind(app_actor)
        .execute(&env.state.db)
        .await
        .unwrap();
    let group = insert_remote(&env.state.db, "group", 100, true).await;
    sqlx::query("UPDATE accounts SET actor_type = 'Group' WHERE id = $1")
        .bind(group)
        .execute(&env.state.db)
        .await
        .unwrap();
    let suspended = insert_remote(&env.state.db, "suspended", 100, true).await;
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE id = $1")
        .bind(suspended)
        .execute(&env.state.db)
        .await
        .unwrap();
    // A stub with no actor document/inbox is not an established remote
    // profile and must not appear merely because its counter is high.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, followers_count) \
         VALUES ('remote.example', 'stub', 'https://remote.example/users/stub', 100)",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    let (status, body, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        accts(&body),
        vec![
            "top@remote.example".to_string(),
            "zoe@remote.example".to_string(),
            "ada@remote.example".to_string(),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_scope_applies_instance_and_account_gates() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.directory_local_enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    register(&env.app, "alice").await;
    register(&env.app, "bob").await;
    register(&env.app, "carol").await;
    set_followers(&env.state.db, "alice", None, 10).await;
    set_followers(&env.state.db, "bob", None, 20).await;
    set_followers(&env.state.db, "carol", None, 30).await;
    sqlx::query(
        "UPDATE accounts SET directory_opt_in = false WHERE username = 'bob' AND domain IS NULL",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    // The generic discoverability opt-out applies to the directory too;
    // `directory_opt_in` is the additional directory-specific consent.
    sqlx::query(
        "UPDATE accounts SET discoverable = false WHERE username = 'carol' AND domain IS NULL",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    // Even a higher-ranked remote account is outside the local scope.
    insert_remote(&env.state.db, "remote", 100, true).await;

    let (status, body, _) = get(&env.app, "/api/v1/directory?local=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["alice".to_string()]);

    // Once local participation is enabled, eligible local accounts are
    // part of the whole-Fediverse scope as well, ranked with remotes.
    let (status, body, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        accts(&body),
        vec!["remote@remote.example".to_string(), "alice".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_domains_are_excluded_from_every_scope() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.directory_excluded_domains = vec!["news.example".to_string()];
    let Some(env) = test_env(config).await else {
        return;
    };

    insert_remote(&env.state.db, "ada", 20, true).await;
    insert_remote_on(&env.state.db, "news.example", "flipboard", 9000, true).await;

    let (status, body, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["ada@remote.example".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bots_are_excluded_unless_explicitly_included() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.directory_local_enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    register(&env.app, "alice").await;
    register(&env.app, "robot").await;
    sqlx::query("UPDATE accounts SET bot = true WHERE username = 'robot' AND domain IS NULL")
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, body, _) = get(&env.app, "/api/v1/directory?local=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["alice".to_string()]);

    let (status, body, _) = get(&env.app, "/api/v1/directory?local=true&exclude_bots=false").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(accts(&body).contains(&"robot".to_string()), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderated_and_unapproved_accounts_are_hidden() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.directory_local_enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    register(&env.app, "alice").await;
    register(&env.app, "disabled").await;
    register(&env.app, "pending").await;
    sqlx::query(
        "UPDATE accounts SET disabled_at = now() WHERE username = 'disabled' AND domain IS NULL",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE users SET approved_at = NULL WHERE account_id = \
         (SELECT id FROM accounts WHERE username = 'pending' AND domain IS NULL)",
    )
    .execute(&env.state.db)
    .await
    .unwrap();

    let (status, body, _) = get(&env.app, "/api/v1/directory?local=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["alice".to_string()]);
    let (status, body, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["alice".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_global_gate_does_not_disable_local_scope() {
    let _permit = harness::acquire().await;
    let mut config = Config::default();
    config.instance.directory_enabled = false;
    config.instance.directory_local_enabled = true;
    let Some(env) = test_env(config).await else {
        return;
    };
    register(&env.app, "alice").await;

    let (status, instance, _) = get(&env.app, "/api/v2/instance").await;
    assert_eq!(status, StatusCode::OK, "{instance}");
    assert_eq!(instance["yonder"]["directory_enabled"], false);
    assert_eq!(instance["yonder"]["directory_local_enabled"], true);

    let (status, _, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body, _) = get(&env.app, "/api/v1/directory?local=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(accts(&body), vec!["alice".to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_local_gate_does_not_disable_global_scope() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    register(&env.app, "alice").await;

    let (status, instance, _) = get(&env.app, "/api/v2/instance").await;
    assert_eq!(status, StatusCode::OK, "{instance}");
    assert_eq!(instance["yonder"]["directory_enabled"], true);
    assert_eq!(instance["yonder"]["directory_local_enabled"], false);

    let (status, _, _) = get(&env.app, "/api/v1/directory?local=true").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&env.app, "/api/v1/directory").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_actor_discoverable_flag_is_ingested_and_preserved() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let actor_id = "https://remote.example/users/consent";
    let doc = json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": "consent",
        "inbox": format!("{actor_id}/inbox"),
        "discoverable": false,
    });
    let id = yonder::activitypub::storage::upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &doc,
        &env.state.dispatcher,
    )
    .await
    .unwrap()
    .unwrap();
    let stored: bool = sqlx::query_scalar("SELECT discoverable FROM accounts WHERE id = $1")
        .bind(id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(!stored);

    // Partial refreshes do not have consent information and therefore
    // must not reset an existing opt-out to the column default.
    yonder::activitypub::storage::upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        actor_id,
        &json!({}),
        &env.state.dispatcher,
    )
    .await
    .unwrap();
    let stored: bool = sqlx::query_scalar("SELECT discoverable FROM accounts WHERE id = $1")
        .bind(id)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(!stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_paginates_by_offset_without_gaps_or_duplicates() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    for i in 0..45 {
        insert_remote(&env.state.db, &format!("p{i:02}"), i, true).await;
    }

    let (status, first, first_headers) = get(&env.app, "/api/v1/directory?limit=10&offset=0").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, second, second_headers) =
        get(&env.app, "/api/v1/directory?limit=10&offset=10").await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, last, last_headers) = get(&env.app, "/api/v1/directory?limit=10&offset=40").await;
    assert_eq!(status, StatusCode::OK, "{last}");

    let first = accts(&first);
    let second = accts(&second);
    let last = accts(&last);
    assert_eq!(first.len(), 10);
    assert_eq!(second.len(), 10);
    assert_eq!(last.len(), 5);
    assert_eq!(first[0], "p44@remote.example");
    assert_eq!(second[0], "p34@remote.example");
    assert_eq!(
        last,
        vec![
            "p04@remote.example".to_string(),
            "p03@remote.example".to_string(),
            "p02@remote.example".to_string(),
            "p01@remote.example".to_string(),
            "p00@remote.example".to_string(),
        ]
    );
    let overlap = first
        .iter()
        .chain(second.iter())
        .any(|acct| last.contains(acct) || (first.contains(acct) && second.contains(acct)));
    assert!(!overlap, "pages must be disjoint");

    let link = first_headers["link"].to_str().unwrap();
    assert!(link.contains("rel=\"next\""), "{link}");
    assert!(!link.contains("rel=\"prev\""), "{link}");
    let link = second_headers["link"].to_str().unwrap();
    assert!(link.contains("rel=\"next\""), "{link}");
    assert!(link.contains("rel=\"prev\""), "{link}");
    let link = last_headers["link"].to_str().unwrap();
    assert!(!link.contains("rel=\"next\""), "{link}");
    assert!(link.contains("rel=\"prev\""), "{link}");

    let (status, _, _) = get(&env.app, "/api/v1/directory?order=followers").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = get(&env.app, "/api/v1/directory?order=active").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}
