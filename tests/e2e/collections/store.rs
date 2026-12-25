//! Database tests for the collection store and migration 0074.

#![allow(clippy::result_large_err)]

use sqlx::PgPool;
use yonder::{
    collections::{
        model::{CollectionRef, RemoteCollectionItemRow},
        store::{self, CollectionUpdate, RemoteCollectionUpsert},
    },
    db,
    http::paginate::Page,
    Error,
};

use crate::harness;

async fn test_pool() -> Option<PgPool> {
    let infra = harness::infra().await?;
    Some(harness::provision_db(infra, &harness::test_slug()).await)
}

async fn insert_account(db: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO accounts (username, actor_id, url) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(username)
    .bind(format!("https://example.com/users/{username}"))
    .bind(format!("https://example.com/@{username}"))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_status(db: &PgPool, account_id: i64, visibility: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, visibility) \
         VALUES ($1, 'hello', $2) RETURNING id",
    )
    .bind(account_id)
    .bind(visibility)
    .fetch_one(db)
    .await
    .unwrap()
}

fn page() -> Page {
    Page {
        limit: 20,
        ..Page::default()
    }
}

#[tokio::test]
async fn crud_round_trip() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "colowner").await;
    let viewer = insert_account(&pool, "colviewer").await;

    let created = store::create(
        &pool,
        owner,
        "  Favourites  ",
        Some("things I like"),
        "public",
        "closed",
        false,
    )
    .await
    .unwrap();
    assert_eq!(created.title, "Favourites");
    assert_eq!(created.visibility, "public");
    assert_eq!(created.curation, "closed");
    assert!(!created.sensitive);

    let fetched = store::get(&pool, created.id).await.unwrap().unwrap();
    assert_eq!(fetched.account_id, owner);
    assert_eq!(
        store::list_by_owner(&pool, owner, &page())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store::list_visible_to(&pool, None, owner, &page())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store::list_visible_to(&pool, Some(viewer), owner, &page())
            .await
            .unwrap()
            .len(),
        1
    );

    // A block in either direction closes even public collection
    // listings, matching the direct read gate.
    sqlx::query("INSERT INTO blocks (account_id, target_account_id) VALUES ($1,$2)")
        .bind(owner)
        .bind(viewer)
        .execute(&pool)
        .await
        .unwrap();
    assert!(store::list_visible_to(&pool, Some(viewer), owner, &page())
        .await
        .unwrap()
        .is_empty());
    sqlx::query("DELETE FROM blocks WHERE account_id = $1 AND target_account_id = $2")
        .bind(owner)
        .bind(viewer)
        .execute(&pool)
        .await
        .unwrap();

    let updated = store::update(
        &pool,
        owner,
        created.id,
        &CollectionUpdate {
            title: Some("Renamed".into()),
            description: Some(None),
            visibility: Some("followers_only".into()),
            curation: Some("closed".into()),
            sensitive: Some(true),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updated.title, "Renamed");
    assert_eq!(updated.description, None);
    assert_eq!(updated.visibility, "followers_only");
    assert!(updated.sensitive);
    assert!(updated.updated_at >= created.updated_at);
    assert!(store::list_visible_to(&pool, None, owner, &page())
        .await
        .unwrap()
        .is_empty());
    assert!(store::list_visible_to(&pool, Some(viewer), owner, &page())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store::list_visible_to(&pool, Some(owner), owner, &page())
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(store::delete(&pool, owner, created.id).await.unwrap());
    assert!(store::get(&pool, created.id).await.unwrap().is_none());
    assert!(!store::delete(&pool, owner, created.id).await.unwrap());
}

#[tokio::test]
async fn validation_errors_are_rejected_before_writes() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "colvalid").await;

    let long_title = "x".repeat(501);
    for title in ["", "   ", long_title.as_str()] {
        let err = store::create(&pool, owner, title, None, "public", "closed", false)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err:?}");
    }
    for curation in ["open", "curated"] {
        let err = store::create(&pool, owner, "valid", None, "public", curation, false)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "{err:?}");
    }
    let err = store::create(&pool, owner, "valid", None, "unlisted", "closed", false)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");

    let collection = store::create(&pool, owner, "valid", None, "public", "closed", false)
        .await
        .unwrap();
    let err = store::update(
        &pool,
        owner,
        collection.id,
        &CollectionUpdate {
            curation: Some("open".into()),
            ..CollectionUpdate::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn item_uniqueness_and_visible_page() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "itemowner").await;
    let viewer = insert_account(&pool, "itemviewer").await;
    let status = insert_status(&pool, owner, "public").await;
    let hidden = insert_status(&pool, owner, "direct").await;
    let collection = store::create(&pool, owner, "items", None, "public", "closed", false)
        .await
        .unwrap();

    assert!(store::add_item(&pool, collection.id, status, owner)
        .await
        .unwrap());
    assert!(!store::add_item(&pool, collection.id, status, owner)
        .await
        .unwrap());
    assert!(store::get_item(&pool, collection.id, status)
        .await
        .unwrap()
        .is_some());
    assert!(store::add_item(&pool, collection.id, hidden, owner)
        .await
        .unwrap());

    let visible = store::items_page(&pool, collection.id, Some(viewer), &page())
        .await
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].0.id, status);
    assert_eq!(visible[0].1, status);
    assert_eq!(
        store::approved_items_count(&pool, collection.id)
            .await
            .unwrap(),
        2
    );

    // Tombstoning is asynchronous with the reconcile sweep: the count
    // exposed to clients must nevertheless exclude the zombie item at once.
    let tombstoned = insert_status(&pool, owner, "public").await;
    assert!(store::add_item(&pool, collection.id, tombstoned, owner)
        .await
        .unwrap());
    sqlx::query("UPDATE statuses SET tombstone = true WHERE id = $1")
        .bind(tombstoned)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store::approved_items_count(&pool, collection.id)
            .await
            .unwrap(),
        2
    );

    assert!(store::remove_item(&pool, collection.id, status)
        .await
        .unwrap());
    assert!(!store::remove_item(&pool, collection.id, status)
        .await
        .unwrap());
}

#[tokio::test]
async fn federation_ledger_helpers() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "ledgerowner").await;
    let first = insert_status(&pool, owner, "public").await;
    let second = insert_status(&pool, owner, "public").await;
    let collection = store::create(&pool, owner, "ledger", None, "public", "closed", false)
        .await
        .unwrap();
    store::add_item(&pool, collection.id, first, owner)
        .await
        .unwrap();
    store::add_item(&pool, collection.id, second, owner)
        .await
        .unwrap();

    let inbox_a = "https://a.example/inbox".to_string();
    let inbox_b = "https://b.example/inbox".to_string();
    store::ledger_record(
        &pool,
        collection.id,
        first,
        &[inbox_a.clone(), inbox_b.clone()],
    )
    .await
    .unwrap();
    // Re-recording the same edge refreshes it rather than duplicating it.
    store::ledger_record(&pool, collection.id, first, std::slice::from_ref(&inbox_a))
        .await
        .unwrap();
    store::ledger_record(&pool, collection.id, second, std::slice::from_ref(&inbox_b))
        .await
        .unwrap();

    assert_eq!(
        store::ledger_inboxes(&pool, collection.id, Some(first))
            .await
            .unwrap(),
        vec![inbox_a.clone(), inbox_b.clone()]
    );
    assert_eq!(
        store::ledger_inboxes(&pool, collection.id, None)
            .await
            .unwrap(),
        vec![inbox_a, inbox_b.clone()]
    );

    assert_eq!(
        store::ledger_clear(&pool, collection.id, Some(first))
            .await
            .unwrap(),
        2
    );
    assert!(store::ledger_inboxes(&pool, collection.id, Some(first))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        store::ledger_inboxes(&pool, collection.id, None)
            .await
            .unwrap(),
        vec![inbox_b]
    );
    assert_eq!(
        store::ledger_clear(&pool, collection.id, None)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn exactly_one_target_checks_and_subscription_helpers() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "targetowner").await;
    let subscriber = insert_account(&pool, "targetsubscriber").await;
    let status = insert_status(&pool, owner, "public").await;
    let collection = store::create(&pool, owner, "targets", None, "public", "closed", false)
        .await
        .unwrap();
    let remote = store::remote_collection_upsert(
        &pool,
        &RemoteCollectionUpsert {
            uri: "https://remote.example/collections/1".into(),
            owner_account_id: owner,
            doc_type: "OrderedCollection".into(),
            title: Some("remote".into()),
            summary: None,
            sensitive: false,
            visibility_hint: "public".into(),
            total_items: Some(0),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        store::get_by_uri(&pool, "https://remote.example/collections/1")
            .await
            .unwrap()
            .unwrap()
            .id,
        remote.id
    );
    store::replace_items(
        &pool,
        remote.id,
        &[RemoteCollectionItemRow {
            remote_collection_id: remote.id,
            status_id: Some(status),
            remote_status_uri: "https://remote.example/statuses/1".into(),
            position: 0,
            boost_pending: false,
        }],
    )
    .await
    .unwrap();
    assert_eq!(
        store::remote_items(&pool, remote.id).await.unwrap().len(),
        1
    );

    let neither_follow =
        sqlx::query("INSERT INTO collection_follows (account_id, transport) VALUES ($1, 'pull')")
            .bind(subscriber)
            .execute(&pool)
            .await;
    assert!(neither_follow.is_err());
    let both_follow = sqlx::query(
        "INSERT INTO collection_follows \
             (account_id, collection_id, remote_collection_id, transport) \
         VALUES ($1, $2, $3, 'pull')",
    )
    .bind(subscriber)
    .bind(collection.id)
    .bind(remote.id)
    .execute(&pool)
    .await;
    assert!(both_follow.is_err());

    let neither_ref = sqlx::query("INSERT INTO status_collection_refs (status_id) VALUES ($1)")
        .bind(status)
        .execute(&pool)
        .await;
    assert!(neither_ref.is_err());
    let both_ref = sqlx::query(
        "INSERT INTO status_collection_refs \
             (status_id, collection_id, remote_collection_id) VALUES ($1, $2, $3)",
    )
    .bind(status)
    .bind(collection.id)
    .bind(remote.id)
    .execute(&pool)
    .await;
    assert!(both_ref.is_err());

    let local_target = CollectionRef::Local(collection.id);
    let follow = store::upsert_follow(&pool, subscriber, &local_target, "yonder", false)
        .await
        .unwrap();
    assert_eq!(follow.collection_id, Some(collection.id));
    assert_eq!(follow.remote_collection_id, None);
    assert!(follow.accepted_at.is_none());
    assert!(store::accept_follow(&pool, subscriber, &local_target)
        .await
        .unwrap());
    let accepted = store::follow_for(&pool, subscriber, &local_target)
        .await
        .unwrap()
        .unwrap();
    assert!(accepted.accepted_at.is_some());
    assert_eq!(
        store::accepted_subscribers(&pool, collection.id)
            .await
            .unwrap(),
        vec![subscriber]
    );

    // Tier-B intent alone must not boost while the owner follow is
    // still only a request: the AP relationship is not active yet.
    let pending_actor = insert_account(&pool, "pendingactor").await;
    store::upsert_follow(&pool, pending_actor, &local_target, "actor", true)
        .await
        .unwrap();
    assert_eq!(
        store::accepted_subscribers(&pool, collection.id)
            .await
            .unwrap(),
        vec![subscriber]
    );
    let remote_target = CollectionRef::Remote(remote.uri.clone());
    store::upsert_follow(&pool, pending_actor, &remote_target, "actor", true)
        .await
        .unwrap();
    assert!(
        store::accepted_remote_subscribers(&pool, remote.id)
            .await
            .unwrap()
            .is_empty(),
        "a pending or missing owner follow must not activate Tier B"
    );

    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id, collection_only) \
                 VALUES ($1, $2, true)",
    )
    .bind(pending_actor)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        store::accepted_subscribers(&pool, collection.id)
            .await
            .unwrap(),
        vec![subscriber, pending_actor]
    );
    assert_eq!(
        store::accepted_remote_subscribers(&pool, remote.id)
            .await
            .unwrap(),
        vec![pending_actor]
    );

    assert!(store::remove_follow(&pool, subscriber, &local_target)
        .await
        .unwrap());
    assert!(!store::remove_follow(&pool, subscriber, &local_target)
        .await
        .unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pushed_remote_item_appends_are_serialized_and_capped() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let owner = insert_account(&pool, "capowner").await;
    let remote = store::remote_collection_upsert(
        &pool,
        &RemoteCollectionUpsert {
            uri: "https://remote.example/collections/capped".into(),
            owner_account_id: owner,
            doc_type: "OrderedCollection".into(),
            title: Some("capped".into()),
            summary: None,
            sensitive: false,
            visibility_hint: "public".into(),
            total_items: Some(0),
            etag: None,
            remote_updated: None,
            remote_hash: None,
        },
    )
    .await
    .unwrap();

    let mut status_ids = Vec::new();
    for _ in 0..20 {
        status_ids.push(insert_status(&pool, owner, "public").await);
    }
    let mut tasks = Vec::new();
    for (index, status_id) in status_ids.into_iter().enumerate() {
        let pool = pool.clone();
        tasks.push(tokio::spawn(async move {
            let accepted = store::append_remote_item(
                &pool,
                remote.id,
                status_id,
                owner,
                &format!("https://remote.example/statuses/{index}"),
                10,
                10,
            )
            .await
            .unwrap();
            (index, accepted)
        }));
    }
    let mut accepted = 0;
    let mut existing_uri = None;
    for task in tasks {
        let (index, was_accepted) = task.await.unwrap();
        accepted += usize::from(was_accepted);
        if was_accepted && existing_uri.is_none() {
            existing_uri = Some(format!("https://remote.example/statuses/{index}"));
        }
    }
    assert_eq!(accepted, 10);
    let existing_uri = existing_uri.expect("ten items were accepted");

    let counts: (i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT position), max(position)::bigint \
         FROM remote_collection_items WHERE remote_collection_id = $1",
    )
    .bind(remote.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts.0, 10);
    assert_eq!(counts.1, 10);
    assert_eq!(counts.2, Some(10));

    assert!(
        store::append_remote_item(
            &pool,
            remote.id,
            insert_status(&pool, owner, "public").await,
            owner,
            &existing_uri,
            10,
            10,
        )
        .await
        .unwrap(),
        "re-delivering an existing item must stay idempotent at the cap"
    );
}

#[tokio::test]
async fn migration_0074_down_then_up() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };

    let table_exists = |name: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name = $1)",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert!(table_exists("collections").await);
    assert!(table_exists("collection_follows").await);

    db::migrate::revert(&pool, Some(73)).await.unwrap();
    assert!(!table_exists("collections").await);
    assert!(!table_exists("collection_follows").await);
    let can_collect_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'accounts' AND column_name = 'can_collect')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!can_collect_exists);

    db::migrate::run(&pool).await.unwrap();
    assert!(table_exists("collections").await);
    assert!(table_exists("collection_follows").await);
    let can_collect_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'accounts' AND column_name = 'can_collect')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(can_collect_exists);
    let ledger_index_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes \
         WHERE schemaname = 'public' AND indexname = 'ix_collection_federation_item')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ledger_index_exists);
}
