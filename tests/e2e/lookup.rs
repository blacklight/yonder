//! Epic-25 `GET /api/v1/accounts/lookup` tests: handle resolution for
//! `/@acct` profile URLs — anonymous local/known-remote reads, the
//! own-domain normalization, the 401-vs-404 remote-miss contract, and
//! parity with `GET /api/v1/accounts/{id}`.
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
use serde_json::{json, Value};
use tower::ServiceExt;
use yonder::{
    activitypub,
    config::{Config, RateLimit},
    http::{build_router, AppState},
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
    config.rate_limit.search = config.rate_limit.authentication.clone();
    config.rate_limit.timeline = config.rate_limit.authentication.clone();
    config.rate_limit.relation = config.rate_limit.authentication.clone();
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    config.auth.require_email_verification = false;
    config.media.local_path = std::env::temp_dir()
        .join(format!("yonder-lookup-{}", uuid::Uuid::new_v4()))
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
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

/// Raw GET against the app — the `request` helper minus JSON posting.
async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().method("GET").uri(path);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

async fn lookup(app: &Router, acct: Option<&str>, token: Option<&str>) -> (StatusCode, Value) {
    let path = match acct {
        Some(a) => format!("/api/v1/accounts/lookup?acct={a}"),
        None => "/api/v1/accounts/lookup".to_string(),
    };
    get(app, &path, token).await
}

async fn account_id(db: &sqlx::PgPool, username: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM accounts WHERE username = $1 AND domain IS NULL")
        .bind(username)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_handles_resolve_anonymously() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    register(&env.app, "alice", "alice@x.com").await;
    let id = account_id(&env.state.db, "alice").await;
    let (_, by_id) = get(&env.app, &format!("/api/v1/accounts/{id}"), None).await;

    for acct in ["alice", "@alice", "ALICE"] {
        let (status, body) = lookup(&env.app, Some(acct), None).await;
        assert_eq!(status, StatusCode::OK, "{acct}: {body}");
        // The lookup serves exactly the `GET /accounts/{id}` payload.
        assert_eq!(body, by_id, "{acct}: lookup must match GET by id");
    }

    // `user@<own-domain>` normalizes to the local handle — the account
    // is found even though local rows carry `domain IS NULL`.
    let own = env.state.config().instance.domain.clone();
    for acct in [
        format!("alice@{own}"),
        format!("alice@{}", own.to_uppercase()),
    ] {
        let (status, body) = lookup(&env.app, Some(&acct), None).await;
        assert_eq!(status, StatusCode::OK, "{acct}: {body}");
        assert_eq!(body["acct"], "alice");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_and_missing_acct_422() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    for acct in [
        None,
        Some(""),
        Some("a@b"),
        Some("a@b.c"),
        Some("bad!name@example.com"),
        Some("!alice@example.com"),
        Some(&"a".repeat(300)),
    ] {
        let (status, body) = lookup(&env.app, acct, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{acct:?}: {body}");
    }
    // Unknown local handle is a clean 404.
    let (status, _) = lookup(&env.app, Some("ghost"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_remote_anonymous_401_unless_fetch_disabled() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // remote_fetch on + federation up: sign-in is the missing gate.
    let (status, body) = lookup(&env.app, Some("ghost@remote.example"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Same handle with remote_fetch off → 404 (sign-in can't help).
    let mut config = Config::default();
    config.search.remote_fetch = false;
    let Some(env) = test_env(config).await else {
        return;
    };
    let (status, body) = lookup(&env.app, Some("ghost@remote.example"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_remote_authed_paths() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "alice@x.com").await;

    // Suspended domain → 404 without any outbound fetch (the
    // `domain_suspended` check inside `lookup_fqn` runs first).
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('bad.example', 'suspend')")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = lookup(&env.app, Some("user@bad.example"), Some(&alice)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // A recorded negative-lookup miss short-circuits without a fetch.
    env.state
        .cache
        .set(
            "search:neglookup:acct:ghost@missed.example",
            &json!({"not_found": true}),
            std::time::Duration::from_secs(600),
        )
        .await
        .unwrap();
    let (status, body) = lookup(&env.app, Some("ghost@missed.example"), Some(&alice)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // remote_fetch off → 404 even authenticated.
    let mut config = Config::default();
    config.search.remote_fetch = false;
    let Some(env) = test_env(config).await else {
        return;
    };
    let alice = register(&env.app, "alice2", "alice2@x.com").await;
    let (status, body) = lookup(&env.app, Some("ghost@remote.example"), Some(&alice)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_domain_known_account_matches_get_by_id() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // A DB-known remote account on a domain later suspended: parity
    // with `GET /accounts/{id}` (pre-existing semantics — neither
    // consults `domain_blocks`).
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('gone.example', 'mia', 'https://gone.example/users/mia', \
                 'https://gone.example/users/mia', '')",
    )
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('gone.example', 'suspend')")
        .execute(&env.state.db)
        .await
        .unwrap();

    let (status, by_lookup) = lookup(&env.app, Some("mia@gone.example"), None).await;
    let mia_id: i64 = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE actor_id = 'https://gone.example/users/mia'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (_, by_id) = get(&env.app, &format!("/api/v1/accounts/{mia_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{by_lookup}");
    assert_eq!(by_lookup, by_id, "suspended-domain parity pin");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_suspended_and_muted_accounts() {
    let _permit = harness::acquire().await;
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let alice = register(&env.app, "alice", "alice@x.com").await;
    register(&env.app, "bob", "bob@x.com").await;
    register(&env.app, "carol", "carol@x.com").await;
    register(&env.app, "dave", "dave@x.com").await;

    // Deleted account → 404.
    sqlx::query("UPDATE accounts SET deleted_at = now() WHERE username = 'carol'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, _) = lookup(&env.app, Some("carol"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Suspended accounts still resolve — the entity carries the
    // `suspended` tombstone flag so profiles can show the badge and
    // the grayed avatar instead of a bare 404.
    sqlx::query("UPDATE accounts SET suspended_at = now() WHERE username = 'dave'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = lookup(&env.app, Some("dave"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["suspended"], true);
    assert_eq!(body["limited"], false);
    assert_eq!(body["yonder"]["role"], Value::Null);

    // A silenced account carries Mastodon's `limited` flag; a staff
    // role surfaces under `yonder.role` for local accounts only.
    sqlx::query("UPDATE accounts SET limited_at = now() WHERE username = 'bob'")
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET role = 'moderator' WHERE username = 'alice'")
        .execute(&env.state.db)
        .await
        .unwrap();
    let (status, body) = lookup(&env.app, Some("bob"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["limited"], true);
    assert_eq!(body["suspended"], false);
    let (status, body) = lookup(&env.app, Some("alice"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["yonder"]["role"], "moderator");

    // A muted account still resolves — the viewer needs the profile
    // to unmute it (no search-visibility filtering).
    let bob_id = account_id(&env.state.db, "bob").await;
    let resp = env
        .app
        .clone()
        .oneshot(
            Request::post(format!("/api/v1/accounts/{bob_id}/mute"))
                .header("authorization", format!("Bearer {alice}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let (status, body) = lookup(&env.app, Some("bob"), Some(&alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acct"], "bob");
}

// ---- duplicate-actor dedupe ------------------------------------------------
//
// The same remote actor is reachable under several URI forms (canonical
// AP id `/users/X`, profile URL `/@X`). A row minted through the alias
// form duplicates the canonical row under a disambiguated name
// (`X.2`/`X.alias`) — the phantoms that show up as duplicate directory
// and search results.

/// Insert a remote actor row with explicit actor_id/url shapes.
async fn insert_actor_row(
    db: &sqlx::PgPool,
    username: &str,
    actor_id: &str,
    url: &str,
    followers: i32,
) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "INSERT INTO accounts ( \
             domain, username, actor_id, url, inbox, actor_data, \
             actor_type, followers_count, discoverable \
         ) VALUES ( \
             'remote.example', $1, $2, $3, $4, '{}', 'Person', $5, true \
         ) RETURNING id",
    )
    .bind(username)
    .bind(actor_id)
    .bind(url)
    .bind(format!("{actor_id}/inbox"))
    .bind(followers)
    .fetch_one(db)
    .await
    .unwrap()
}

/// A remote status plus a mention of `mentioned` on it.
async fn insert_status_mention(db: &sqlx::PgPool, author: i64, mentioned: i64) -> i64 {
    let status = sqlx::query_scalar::<_, i64>(
        "INSERT INTO statuses (account_id, uri, local) \
         VALUES ($1, $2, false) RETURNING id",
    )
    .bind(author)
    .bind(format!(
        "https://remote.example/statuses/{}",
        uuid::Uuid::new_v4()
    ))
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2)")
        .bind(status)
        .bind(mentioned)
        .execute(db)
        .await
        .unwrap();
    status
}

async fn row_count(db: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stub_insert_reuses_a_row_already_known_by_url() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let canonical = insert_actor_row(
        &env.state.db,
        "al",
        "https://remote.example/users/al",
        "https://remote.example/@al",
        100,
    )
    .await;

    // The alias URL is the canonical row's own url: the stub insert
    // must reuse the row instead of minting an `al.2` phantom.
    let id = activitypub::lookup::upsert_remote_stub_row(
        &env.state.db,
        &env.state.config(),
        "https://remote.example/@al",
        &env.state.dispatcher,
    )
    .await
    .unwrap();
    assert_eq!(id, canonical);

    assert_eq!(
        row_count(
            &env.state.db,
            "SELECT count(*) FROM accounts WHERE domain = 'remote.example'"
        )
        .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn document_upsert_merges_an_alias_keyed_duplicate() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    let canonical = insert_actor_row(
        &env.state.db,
        "al",
        "https://remote.example/users/al",
        "https://remote.example/@al",
        100,
    )
    .await;
    let phantom = insert_actor_row(
        &env.state.db,
        "al.2",
        "https://remote.example/@al",
        "https://remote.example/@al",
        99,
    )
    .await;
    let status = insert_status_mention(&env.state.db, phantom, canonical).await;
    let requester = insert_actor_row(
        &env.state.db,
        "bob",
        "https://remote.example/users/bob",
        "https://remote.example/@bob",
        1,
    )
    .await;
    sqlx::query("INSERT INTO follow_requests (account_id, target_account_id) VALUES ($1, $2)")
        .bind(requester)
        .bind(phantom)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO private_history_messages (owner_id, sender_uri, sender_account_id, source_uri) \
         VALUES ($1, 'https://remote.example/@al', $2, 'src-1')",
    )
    .bind(requester)
    .bind(phantom)
    .execute(&env.state.db)
    .await
    .unwrap();

    // The document fetched through the alias claims the canonical id.
    let doc = json!({
        "id": "https://remote.example/users/al",
        "type": "Person",
        "preferredUsername": "al",
        "inbox": "https://remote.example/users/al/inbox",
    });
    let id = activitypub::storage::upsert_remote_actor_row(
        &env.state.db,
        &env.state.config(),
        "https://remote.example/@al",
        &doc,
        &env.state.dispatcher,
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(id, canonical);
    let (usernames, status_owner, mention_target): (i64, i64, i64) = sqlx::query_as(
        "SELECT \
             (SELECT count(*) FROM accounts WHERE domain = 'remote.example'), \
             (SELECT account_id FROM statuses WHERE id = $1), \
             (SELECT account_id FROM status_mentions WHERE status_id = $1)",
    )
    .bind(status)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        usernames, 2,
        "al and bob remain; the phantom row must be gone"
    );
    let request_target: i64 =
        sqlx::query_scalar("SELECT target_account_id FROM follow_requests WHERE account_id = $1")
            .bind(requester)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(request_target, canonical, "pending follow request kept");
    let history_sender: i64 = sqlx::query_scalar(
        "SELECT sender_account_id FROM private_history_messages WHERE source_uri = 'src-1'",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(history_sender, canonical, "history sender repointed");
    assert_eq!(status_owner, canonical, "status repointed to canonical");
    assert_eq!(mention_target, canonical, "mention repointed to canonical");
    let username: String = sqlx::query_scalar("SELECT username FROM accounts WHERE id = $1")
        .bind(canonical)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(username, "al", "canonical row reclaims the plain name");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedupe_migration_merges_seeded_duplicate_pairs() {
    let Some(env) = test_env(Config::default()).await else {
        return;
    };
    // Shape (b): the phantom was minted first and holds the plain
    // username; the canonical row carries the disambiguated one.
    let canonical = insert_actor_row(
        &env.state.db,
        "al.2",
        "https://remote.example/users/al",
        "https://remote.example/@al",
        100,
    )
    .await;
    let phantom = insert_actor_row(
        &env.state.db,
        "al",
        "https://remote.example/@al",
        "https://remote.example/@al",
        99,
    )
    .await;
    let status = insert_status_mention(&env.state.db, phantom, canonical).await;
    sqlx::query("UPDATE accounts SET actor_data = $2 WHERE id = $1")
        .bind(canonical)
        .bind(json!({"preferredUsername": "al"}))
        .execute(&env.state.db)
        .await
        .unwrap();

    // The migration already ran at provision time (a fresh database has
    // no duplicates); re-execute it against the seeded pair.
    sqlx::raw_sql(include_str!(
        "../../migrations/0073_dedupe_alias_actors.up.sql"
    ))
    .execute(&env.state.db)
    .await
    .unwrap();

    let (rows, status_owner, mention_target): (i64, i64, i64) = sqlx::query_as(
        "SELECT \
             (SELECT count(*) FROM accounts WHERE domain = 'remote.example'), \
             (SELECT account_id FROM statuses WHERE id = $1), \
             (SELECT account_id FROM status_mentions WHERE status_id = $1)",
    )
    .bind(status)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(rows, 1, "phantom row must be gone");
    assert_eq!(status_owner, canonical);
    assert_eq!(mention_target, canonical);
    let username: String = sqlx::query_scalar("SELECT username FROM accounts WHERE id = $1")
        .bind(canonical)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(username, "al", "canonical row reclaims the plain name");
}
