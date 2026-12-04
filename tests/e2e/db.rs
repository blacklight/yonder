//! Database integration tests: migrations, schema invariants and the
//! `config_overlays` contract, run against a real Postgres in a
//! testcontainer.
//!
//! Skipped (with a message, never silently green) when no Docker-compatible
//! container runtime is reachable.

#![allow(clippy::result_large_err)]

use sqlx::{PgPool, Row};
use yonder::config::Config;
use yonder::db;

use crate::harness;

/// Fresh per-test database on the shared Postgres — see `harness`.
async fn test_pool() -> Option<PgPool> {
    let infra = harness::infra().await?;
    Some(harness::provision_db(infra, &harness::test_slug()).await)
}

/// Versions declared by `migrations/*.up.sql` — the expectation tracks
/// the files on disk so a new migration never needs a test edit.
fn expected_versions() -> Vec<i64> {
    let mut versions: Vec<i64> =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                name.strip_suffix(".up.sql")
                    .and_then(|stem| stem.split('_').next()?.parse().ok())
            })
            .collect();
    versions.sort_unstable();
    versions
}

#[tokio::test]
async fn migrations_apply_idempotently() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };

    db::migrate::run(&pool).await.unwrap();
    let after_first = db::migrate::applied_versions(&pool).await.unwrap();
    assert_eq!(after_first, expected_versions());

    db::migrate::run(&pool).await.unwrap();
    let after_second = db::migrate::applied_versions(&pool).await.unwrap();
    assert_eq!(after_first, after_second);
}

#[tokio::test]
async fn down_migrations_revert_cleanly() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };

    db::migrate::run(&pool).await.unwrap();

    // Single-step revert: N applied -> N-1 applied.
    let all = expected_versions();
    db::migrate::revert(&pool, None).await.unwrap();
    let versions = db::migrate::applied_versions(&pool).await.unwrap();
    assert_eq!(versions, &all[..all.len() - 1]);

    // Full revert: only the migrations bookkeeping table remains.
    db::migrate::revert(&pool, Some(0)).await.unwrap();
    let tables: Vec<String> = sqlx::query(
        "SELECT tablename FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .iter()
    .map(|row| row.get::<String, _>("tablename"))
    .collect();
    assert_eq!(tables, vec!["_sqlx_migrations".to_string()]);

    // And the schema can be rebuilt from scratch.
    db::migrate::run(&pool).await.unwrap();
    assert_eq!(
        db::migrate::applied_versions(&pool).await.unwrap(),
        expected_versions()
    );
}

/// The PROMPT's acceptance smoke test: a fresh schema accepts a user, a
/// status, a follow, a like and a notification with referential integrity.
#[tokio::test]
async fn smoke_test_referential_integrity() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    db::migrate::run(&pool).await.unwrap();

    let alice: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (username, actor_id, url)
         VALUES ('alice', 'https://example.com/users/alice', 'https://example.com/@alice')
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let bob: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (username, actor_id, url)
         VALUES ('bob', 'https://example.com/users/bob', 'https://example.com/@bob')
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let alice_user: i64 = sqlx::query_scalar(
        "INSERT INTO users (account_id, email, password_hash)
         VALUES ($1, 'alice@example.com', 'argon2id$fake')
         RETURNING id",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(alice_user > 0);

    let status: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, uri)
         VALUES ($1, 'hello world', 'https://example.com/users/alice/statuses/1')
         RETURNING id",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2)")
        .bind(bob)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("INSERT INTO favourites (account_id, status_id) VALUES ($1, $2)")
        .bind(bob)
        .bind(status)
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO notifications (account_id, from_account_id, type, status_id)
         VALUES ($1, $2, 'favourite', $3)",
    )
    .bind(alice)
    .bind(bob)
    .bind(status)
    .execute(&pool)
    .await
    .unwrap();

    // Referential integrity: a notification for a nonexistent status fails.
    let missing: sqlx::Error = sqlx::query(
        "INSERT INTO notifications (account_id, from_account_id, type, status_id)
         VALUES ($1, $2, 'favourite', $3)",
    )
    .bind(alice)
    .bind(bob)
    .bind(999_999_i64)
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(matches!(missing, sqlx::Error::Database(_)));
}

/// W-8 regression: reverting 0065 while local group accounts exist is
/// refused and drops nothing, because local groups carry no `actor_data`
/// and a round trip would reclassify them as Person accounts.
#[tokio::test]
async fn migration_0065_down_refuses_while_local_groups_exist() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, actor_type) \
         VALUES (NULL, 'grp', 'https://yonder.example/ap/users/grp', 'Group')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // A refused revert leaves sqlx's migrator advisory lock held on the
    // pooled connection, so no further revert runs on this pool. The
    // successful revert path is covered by the backfill test below.
    let err = db::migrate::revert(&pool, Some(64)).await.unwrap_err();
    assert!(
        err.to_string().contains("local group accounts exist"),
        "{err}"
    );
    let groups_table: bool = sqlx::query_scalar("SELECT to_regclass('groups') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        groups_table,
        "a refused revert must leave the schema intact"
    );
}

/// Migration 0065's array-aware actor-type backfill: array-typed actors
/// classify by the documented priority, while scalar/missing types fall
/// back exactly as the migration contract states.
#[tokio::test]
async fn migration_0065_backfills_actor_types_with_priority() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };

    // Return to the pre-groups schema, seed pre-migration-shaped rows,
    // then replay 0065.
    db::migrate::revert(&pool, Some(64)).await.unwrap();
    for (username, actor_type) in [
        ("group_string", serde_json::json!("Group")),
        ("person_group", serde_json::json!(["Person", "Group"])),
        ("org_group", serde_json::json!(["Organization", "Group"])),
        ("person", serde_json::json!("Person")),
        ("missing", serde_json::Value::Null),
    ] {
        let actor_data = if actor_type.is_null() {
            serde_json::json!({"inbox": "https://remote.example/inbox"})
        } else {
            serde_json::json!({"type": actor_type})
        };
        sqlx::query(
            "INSERT INTO accounts (domain, username, actor_id, actor_data) \
             VALUES ('remote.example', $1, $2, $3)",
        )
        .bind(username)
        .bind(format!("https://remote.example/users/{username}"))
        .bind(actor_data)
        .execute(&pool)
        .await
        .unwrap();
    }

    db::migrate::run(&pool).await.unwrap();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT username, actor_type FROM accounts WHERE username LIKE '%group%' OR username = 'person' OR username = 'missing' ORDER BY username")
            .fetch_all(&pool)
            .await
            .unwrap();
    let actual: std::collections::HashMap<String, String> = rows.into_iter().collect();
    assert_eq!(
        actual.get("group_string").map(String::as_str),
        Some("Group")
    );
    assert_eq!(
        actual.get("person_group").map(String::as_str),
        Some("Group")
    );
    assert_eq!(actual.get("org_group").map(String::as_str), Some("Group"));
    assert_eq!(actual.get("person").map(String::as_str), Some("Person"));
    assert_eq!(actual.get("missing").map(String::as_str), Some("Person"));

    // The additive columns the row layer reads are present after reapply.
    let probe: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns \
              WHERE table_name = 'statuses' AND column_name = 'remote_counts_stale') \
         AND EXISTS(SELECT 1 FROM information_schema.columns \
              WHERE table_name = 'status_groups' AND column_name = 'followers_addressed')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(probe);
}

/// `config_overlays` rows flow through the epic-01 read path into the
/// effective configuration.
#[tokio::test]
async fn config_overlays_round_trip() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    db::migrate::run(&pool).await.unwrap();

    sqlx::query("INSERT INTO config_overlays (key, value) VALUES ($1, $2::jsonb)")
        .bind("instance.name")
        .bind(serde_json::json!("Overridden"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO config_overlays (key, value) VALUES ($1, $2::jsonb)")
        .bind("server.port")
        .bind(serde_json::json!(4567))
        .execute(&pool)
        .await
        .unwrap();

    let overlays = db::config_overlays::fetch(&pool).await.unwrap();
    assert_eq!(overlays.len(), 2);

    let config = Config::with_overlays(None, &overlays).unwrap();
    assert_eq!(config.instance.name, "Overridden");
    assert_eq!(config.server.port, 4567);
}

#[tokio::test]
async fn check_constraints_enforced() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    db::migrate::run(&pool).await.unwrap();

    let alice: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (username, actor_id) VALUES ('alice', 'https://example.com/users/alice')
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    for (sql, bind_status) in [
        (
            "INSERT INTO statuses (account_id, visibility) VALUES ($1, 'bogus')",
            false,
        ),
        (
            "INSERT INTO statuses (account_id, content_type) VALUES ($1, 'text/html')",
            false,
        ),
        (
            "INSERT INTO statuses (account_id, content) VALUES ($1, repeat('x', 20001))",
            false,
        ),
    ] {
        let mut query = sqlx::query(sql).bind(alice);
        if bind_status {
            query = query.bind(true);
        }
        let error = query.execute(&pool).await.unwrap_err();
        assert!(
            matches!(error, sqlx::Error::Database(_)),
            "expected CHECK violation for {sql}"
        );
    }

    // Self-follow is rejected.
    let error = sqlx::query("INSERT INTO follows (account_id, target_account_id) VALUES ($1, $1)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(matches!(error, sqlx::Error::Database(_)));
}
