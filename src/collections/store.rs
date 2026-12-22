//! Persistence for local collections, their items, federation ledger,
//! subscriptions and cached remote collection documents.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::{
    collections::access,
    http::paginate::Page,
    posts::{self, StatusRow},
    Error, Result,
};

use super::model::{
    CollectionFollowRow, CollectionItemRow, CollectionRef, CollectionRow, RemoteCollectionItemRow,
    RemoteCollectionRow,
};

const COLLECTION_COLS: &str = "id, account_id, title, description, visibility, curation, \
     sensitive, published_at, created_at, updated_at";
const ITEM_COLS: &str = "collection_id, status_id, added_by_account_id, added_at, state";
const FOLLOW_COLS: &str = "id, account_id, collection_id, remote_collection_id, transport, \
     accepted_at, created_at";
const REMOTE_COLS: &str = "id, uri, owner_account_id, doc_type, title, summary, sensitive, \
     visibility_hint, total_items, fetched_at, etag, remote_updated, remote_hash";
const REMOTE_ITEM_COLS: &str =
    "remote_collection_id, status_id, remote_status_uri, position, boost_pending";

fn collection_row(r: &sqlx::postgres::PgRow) -> CollectionRow {
    CollectionRow {
        id: r.get("id"),
        account_id: r.get("account_id"),
        title: r.get("title"),
        description: r.get("description"),
        visibility: r.get("visibility"),
        curation: r.get("curation"),
        sensitive: r.get("sensitive"),
        published_at: r.get("published_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn item_row(r: &sqlx::postgres::PgRow) -> CollectionItemRow {
    CollectionItemRow {
        collection_id: r.get("collection_id"),
        status_id: r.get("status_id"),
        added_by_account_id: r.get("added_by_account_id"),
        added_at: r.get("added_at"),
        state: r.get("state"),
    }
}

fn follow_row(r: &sqlx::postgres::PgRow) -> CollectionFollowRow {
    CollectionFollowRow {
        id: r.get("id"),
        account_id: r.get("account_id"),
        collection_id: r.get("collection_id"),
        remote_collection_id: r.get("remote_collection_id"),
        transport: r.get("transport"),
        accepted_at: r.get("accepted_at"),
        created_at: r.get("created_at"),
    }
}

fn remote_row(r: &sqlx::postgres::PgRow) -> RemoteCollectionRow {
    RemoteCollectionRow {
        id: r.get("id"),
        uri: r.get("uri"),
        owner_account_id: r.get("owner_account_id"),
        doc_type: r.get("doc_type"),
        title: r.get("title"),
        summary: r.get("summary"),
        sensitive: r.get("sensitive"),
        visibility_hint: r.get("visibility_hint"),
        total_items: r.get("total_items"),
        fetched_at: r.get("fetched_at"),
        etag: r.get("etag"),
        remote_updated: r.get("remote_updated"),
        remote_hash: r.get("remote_hash"),
    }
}

fn remote_item_row(r: &sqlx::postgres::PgRow) -> RemoteCollectionItemRow {
    RemoteCollectionItemRow {
        remote_collection_id: r.get("remote_collection_id"),
        status_id: r.get("status_id"),
        remote_status_uri: r.get("remote_status_uri"),
        position: r.get("position"),
        boost_pending: r.get("boost_pending"),
    }
}

fn valid_visibility(visibility: &str) -> bool {
    matches!(
        visibility,
        "private" | "local" | "followers_only" | "public"
    )
}

fn validate_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 500 {
        return Err(Error::Validation(
            "collection title must be between 1 and 500 characters".into(),
        ));
    }
    Ok(title)
}

fn validate_visibility(visibility: &str) -> Result<()> {
    if !valid_visibility(visibility) {
        return Err(Error::Validation("invalid collection visibility".into()));
    }
    Ok(())
}

fn validate_curation(curation: &str) -> Result<()> {
    if curation != "closed" {
        return Err(Error::Validation(
            "only closed collections are supported".into(),
        ));
    }
    Ok(())
}

/// Create a local collection. v1 supports only `closed` curation; the
/// wider values stay schema-only phase-2 surface.
#[allow(clippy::too_many_arguments)]
pub async fn create(
    db: &PgPool,
    account_id: i64,
    title: &str,
    description: Option<&str>,
    visibility: &str,
    curation: &str,
    sensitive: bool,
) -> Result<CollectionRow> {
    let title = validate_title(title)?;
    validate_visibility(visibility)?;
    validate_curation(curation)?;
    let row = sqlx::query(&format!(
        "INSERT INTO collections \
             (account_id, title, description, visibility, curation, sensitive) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING {COLLECTION_COLS}"
    ))
    .bind(account_id)
    .bind(title)
    .bind(description)
    .bind(visibility)
    .bind(curation)
    .bind(sensitive)
    .fetch_one(db)
    .await?;
    Ok(collection_row(&row))
}

/// Updatable collection fields. `description = Some(None)` clears the
/// description; `None` leaves it unchanged.
#[derive(Debug, Clone, Default)]
pub struct CollectionUpdate {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub visibility: Option<String>,
    pub curation: Option<String>,
    pub sensitive: Option<bool>,
}

impl CollectionUpdate {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.description.is_none()
            && self.visibility.is_none()
            && self.curation.is_none()
            && self.sensitive.is_none()
    }
}

/// Fetch a collection by id without an ownership filter.
pub async fn get(db: &PgPool, id: i64) -> Result<Option<CollectionRow>> {
    let row = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(collection_row))
}

/// Fetch a collection owned by `account_id`, or 404.
pub async fn get_owned(db: &PgPool, account_id: i64, id: i64) -> Result<CollectionRow> {
    let row = get(db, id).await?;
    match row {
        Some(collection) if collection.account_id == account_id => Ok(collection),
        _ => Err(Error::NotFound("collection".into())),
    }
}

/// Update an owned collection. Each present field is validated before
/// any write; the write itself is transactional.
pub async fn update(
    db: &PgPool,
    account_id: i64,
    id: i64,
    changes: &CollectionUpdate,
) -> Result<Option<CollectionRow>> {
    if changes.is_empty() {
        return get_owned(db, account_id, id).await.map(Some);
    }
    if let Some(title) = &changes.title {
        validate_title(title)?;
    }
    if let Some(visibility) = &changes.visibility {
        validate_visibility(visibility)?;
    }
    if let Some(curation) = &changes.curation {
        validate_curation(curation)?;
    }

    let mut tx: Transaction<'_, Postgres> = db.begin().await?;
    if let Some(title) = &changes.title {
        sqlx::query(
            "UPDATE collections SET title = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(title.trim())
        .execute(&mut *tx)
        .await?;
    }
    if let Some(description) = &changes.description {
        sqlx::query(
            "UPDATE collections SET description = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(description.as_deref())
        .execute(&mut *tx)
        .await?;
    }
    if let Some(visibility) = &changes.visibility {
        sqlx::query(
            "UPDATE collections SET visibility = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(visibility)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(curation) = &changes.curation {
        sqlx::query(
            "UPDATE collections SET curation = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(curation)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(sensitive) = changes.sensitive {
        sqlx::query(
            "UPDATE collections SET sensitive = $3, updated_at = now() \
             WHERE id = $1 AND account_id = $2",
        )
        .bind(id)
        .bind(account_id)
        .bind(sensitive)
        .execute(&mut *tx)
        .await?;
    }
    let row = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections WHERE id = $1 AND account_id = $2"
    ))
    .bind(id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.as_ref().map(collection_row))
}

/// Delete an owned collection. Child rows cascade.
pub async fn delete(db: &PgPool, account_id: i64, id: i64) -> Result<bool> {
    let row = sqlx::query("DELETE FROM collections WHERE id = $1 AND account_id = $2 RETURNING id")
        .bind(id)
        .bind(account_id)
        .fetch_optional(db)
        .await?;
    Ok(row.is_some())
}

/// Every collection owned by `owner_id`, newest first.
pub async fn list_by_owner(db: &PgPool, owner_id: i64, page: &Page) -> Result<Vec<CollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections \
         WHERE account_id = $1 \
           AND ($2::bigint IS NULL OR id < $2) \
           AND ($3::bigint IS NULL OR id > $3) \
         ORDER BY id DESC LIMIT $4"
    ))
    .bind(owner_id)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(collection_row).collect())
}

/// Collections owned by `owner_id` visible to `viewer` (`None` is
/// anonymous). This is the read-side counterpart of `access::can_view`.
pub async fn list_visible_to(
    db: &PgPool,
    viewer: Option<i64>,
    owner_id: i64,
    page: &Page,
) -> Result<Vec<CollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections \
         WHERE account_id = $1 \
           AND ($3::bigint IS NULL OR id < $3) \
           AND ($4::bigint IS NULL OR id > $4) \
           AND EXISTS (SELECT 1 FROM accounts a WHERE a.id = $1 AND {}) \
           AND ( \
               visibility = 'public' \
               OR ($2::bigint IS NOT NULL AND account_id = $2) \
               OR (visibility = 'local' AND EXISTS ( \
                   SELECT 1 FROM accounts v WHERE v.id = $2 AND v.domain IS NULL)) \
               OR (visibility = 'followers_only' AND ( \
                   EXISTS (SELECT 1 FROM follows f \
                           WHERE f.account_id = $2 AND f.target_account_id = $1) \
                   OR EXISTS (SELECT 1 FROM collection_follows cf \
                              WHERE cf.collection_id = collections.id \
                                AND cf.account_id = $2 \
                                AND cf.transport = 'yonder' \
                                AND cf.accepted_at IS NOT NULL))) \
           ) \
           AND NOT EXISTS (SELECT 1 FROM blocks b \
               WHERE (b.account_id = $2 AND b.target_account_id = collections.account_id) \
                  OR (b.account_id = collections.account_id AND b.target_account_id = $2)) \
         ORDER BY id DESC LIMIT $5",
        crate::social::visibility::VISIBLE
    ))
    .bind(owner_id)
    .bind(viewer)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(collection_row).collect())
}

/// Approved items in `collection_id` the viewer may see, newest status
/// first. The returned cursor is the status id. Visibility uses
/// `posts::can_see` rather than duplicating its block/mention rules;
/// batches are over-read until the requested visible page is full.
pub async fn items_page(
    db: &PgPool,
    collection_id: i64,
    viewer: Option<i64>,
    page: &Page,
) -> Result<Vec<(StatusRow, i64)>> {
    let wanted = usize::try_from(page.limit).unwrap_or(20);
    let batch_size = page.limit.saturating_mul(4).clamp(20, 100);
    let mut max_id = page.max_id;
    let mut out = Vec::with_capacity(wanted);

    loop {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT ci.status_id FROM collection_items ci \
             JOIN statuses s ON s.id = ci.status_id AND NOT s.tombstone \
             WHERE ci.collection_id = $1 AND ci.state = 'approved' \
               AND ($2::bigint IS NULL OR ci.status_id < $2) \
               AND ($3::bigint IS NULL OR ci.status_id > $3) \
             ORDER BY ci.status_id DESC LIMIT $4",
        )
        .bind(collection_id)
        .bind(max_id)
        .bind(page.since_id)
        .bind(batch_size)
        .fetch_all(db)
        .await?;
        if ids.is_empty() {
            break;
        }
        let exhausted = ids.len() < usize::try_from(batch_size).unwrap_or(100);
        let last_scanned = *ids.last().expect("non-empty batch");
        let statuses = posts::load_many(db, &ids).await?;
        for id in ids {
            let Some(status) = statuses.get(&id) else {
                continue;
            };
            if posts::can_see(db, status, viewer).await? {
                out.push((status.clone(), id));
                if out.len() == wanted {
                    return Ok(out);
                }
            }
        }
        if exhausted {
            break;
        }
        max_id = Some(last_scanned);
    }
    Ok(out)
}

/// Add an item idempotently. Returns whether a new row was inserted;
/// visibility/consent checks belong to the API/service layer, which
/// uses the pure functions in `access`.
pub async fn add_item(
    db: &PgPool,
    collection_id: i64,
    status_id: i64,
    added_by_account_id: i64,
) -> Result<bool> {
    let row = sqlx::query(&format!(
        "INSERT INTO collection_items (collection_id, status_id, added_by_account_id) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (collection_id, status_id) DO NOTHING \
         RETURNING {ITEM_COLS}"
    ))
    .bind(collection_id)
    .bind(status_id)
    .bind(added_by_account_id)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// Fetch one item row.
pub async fn get_item(
    db: &PgPool,
    collection_id: i64,
    status_id: i64,
) -> Result<Option<CollectionItemRow>> {
    let row = sqlx::query(&format!(
        "SELECT {ITEM_COLS} FROM collection_items \
         WHERE collection_id = $1 AND status_id = $2"
    ))
    .bind(collection_id)
    .bind(status_id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(item_row))
}

/// Remove an item idempotently. Returns whether a row existed.
pub async fn remove_item(db: &PgPool, collection_id: i64, status_id: i64) -> Result<bool> {
    let row = sqlx::query(
        "DELETE FROM collection_items WHERE collection_id = $1 AND status_id = $2 \
         RETURNING collection_id",
    )
    .bind(collection_id)
    .bind(status_id)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// Approved-item count for the collection entity.
pub async fn approved_items_count(db: &PgPool, collection_id: i64) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM collection_items ci \
         JOIN statuses s ON s.id = ci.status_id AND NOT s.tombstone \
         WHERE ci.collection_id = $1 AND ci.state = 'approved'",
    )
    .bind(collection_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Approved items the viewer can actually see. The collection entity
/// reports this count so hidden items leak neither their content nor
/// their number: a viewer who cannot see some items must not learn
/// they exist from a "N posts" label that never matches the list.
pub async fn visible_items_count(
    db: &PgPool,
    collection_id: i64,
    viewer: Option<i64>,
) -> Result<i64> {
    // Anonymous viewers can only ever see public/unlisted items, so the
    // count is a plain SQL aggregate — the common profile-card case.
    let Some(viewer) = viewer else {
        return sqlx::query_scalar(
            "SELECT count(*) FROM collection_items ci \
             JOIN statuses s ON s.id = ci.status_id AND NOT s.tombstone \
             WHERE ci.collection_id = $1 AND ci.state = 'approved' \
               AND s.visibility IN ('public', 'unlisted')",
        )
        .bind(collection_id)
        .fetch_one(db)
        .await
        .map_err(Into::into);
    };
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT ci.status_id FROM collection_items ci \
         JOIN statuses s ON s.id = ci.status_id AND NOT s.tombstone \
         WHERE ci.collection_id = $1 AND ci.state = 'approved'",
    )
    .bind(collection_id)
    .fetch_all(db)
    .await?;
    // `visible_ids` is the batched form of `can_see`: a constant number
    // of queries per chunk rather than several per item.
    let mut count = 0i64;
    for batch in ids.chunks(COUNT_BATCH) {
        let statuses: Vec<_> = crate::posts::load_many(db, batch)
            .await?
            .into_values()
            .collect();
        count += crate::posts::visible_ids(db, &statuses, Some(viewer))
            .await?
            .len() as i64;
    }
    Ok(count)
}

/// Statuses per `visible_ids` call in [`visible_items_count`].
const COUNT_BATCH: usize = 500;

/// The owner's cached index fetch: when it ran and whether it succeeded.
pub async fn index_fetch(
    db: &PgPool,
    owner_account_id: i64,
) -> Result<Option<(DateTime<Utc>, bool)>> {
    sqlx::query_as(
        "SELECT fetched_at, ok FROM collection_index_fetches WHERE owner_account_id = $1",
    )
    .bind(owner_account_id)
    .fetch_optional(db)
    .await
    .map_err(Into::into)
}

/// Record the outcome of an index fetch for `owner_account_id`.
pub async fn record_index_fetch(db: &PgPool, owner_account_id: i64, ok: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO collection_index_fetches (owner_account_id, fetched_at, ok) \
         VALUES ($1, now(), $2) \
         ON CONFLICT (owner_account_id) DO UPDATE \
         SET fetched_at = now(), ok = EXCLUDED.ok",
    )
    .bind(owner_account_id)
    .bind(ok)
    .execute(db)
    .await?;
    Ok(())
}

/// The viewer-dependent facts `access::can_view` decides on: ownership,
/// localness, the owner-follow edge, the Tier-A subscription edge, and
/// revocation through suspension or blocks. Shared by the collections
/// API and search so both apply one visibility rule.
pub async fn viewer_facts(
    db: &PgPool,
    collection: &CollectionRow,
    viewer: Option<i64>,
) -> Result<access::Viewer> {
    // A suspended or deleted owner closes the collection for everyone,
    // the owner included: suspension is an instance moderation action.
    let revoked = access::Viewer {
        access_revoked: true,
        ..access::Viewer::default()
    };
    if !crate::social::visibility::visible(db, collection.account_id).await? {
        return Ok(revoked);
    }
    let Some(viewer) = viewer else {
        return Ok(access::Viewer::default());
    };
    if !crate::social::visibility::visible(db, viewer).await?
        || (viewer != collection.account_id
            && crate::social::visibility::pair_blocked(db, viewer, collection.account_id).await?)
    {
        return Ok(revoked);
    }
    let is_local: bool = sqlx::query_scalar("SELECT domain IS NULL FROM accounts WHERE id = $1")
        .bind(viewer)
        .fetch_optional(db)
        .await?
        .unwrap_or(false);
    let follows_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(viewer)
    .bind(collection.account_id)
    .fetch_one(db)
    .await?;
    let is_tier_a_subscriber: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND collection_id = $2 AND transport = 'yonder' \
           AND accepted_at IS NOT NULL)",
    )
    .bind(viewer)
    .bind(collection.id)
    .fetch_one(db)
    .await?;
    Ok(access::Viewer {
        is_owner: viewer == collection.account_id,
        is_local,
        follows_owner,
        is_tier_a_subscriber,
        access_revoked: false,
    })
}

/// Cached remote collections owned by `owner_account_id`, oldest cache
/// id first. Visibility is the caller's filter.
pub async fn list_remote_by_owner(
    db: &PgPool,
    owner_account_id: i64,
) -> Result<Vec<RemoteCollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {REMOTE_COLS} FROM remote_collections \
         WHERE owner_account_id = $1 ORDER BY id"
    ))
    .bind(owner_account_id)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(remote_row).collect())
}

/// The viewer-dependent facts [`access::can_view`] needs for a cached
/// remote collection. Remote visibility is only a hint, but for
/// audience filtering it must fail closed exactly like a local
/// collection. Shared by the collections API and search so both apply
/// one visibility rule.
pub async fn remote_viewer_facts(
    db: &PgPool,
    remote: &RemoteCollectionRow,
    viewer: Option<i64>,
) -> Result<access::Viewer> {
    let revoked = access::Viewer {
        access_revoked: true,
        ..access::Viewer::default()
    };
    if !crate::social::visibility::visible(db, remote.owner_account_id).await? {
        return Ok(revoked);
    }
    let Some(viewer) = viewer else {
        return Ok(access::Viewer::default());
    };
    if !crate::social::visibility::visible(db, viewer).await?
        || (viewer != remote.owner_account_id
            && crate::social::visibility::pair_blocked(db, viewer, remote.owner_account_id).await?)
    {
        return Ok(revoked);
    }
    let is_local: bool = sqlx::query_scalar("SELECT domain IS NULL FROM accounts WHERE id = $1")
        .bind(viewer)
        .fetch_optional(db)
        .await?
        .unwrap_or(false);
    let follows_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(viewer)
    .bind(remote.owner_account_id)
    .fetch_one(db)
    .await?;
    let is_tier_a_subscriber: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND remote_collection_id = $2 AND transport = 'yonder' \
           AND accepted_at IS NOT NULL)",
    )
    .bind(viewer)
    .bind(remote.id)
    .fetch_one(db)
    .await?;
    Ok(access::Viewer {
        is_owner: viewer == remote.owner_account_id,
        is_local,
        follows_owner,
        is_tier_a_subscriber,
        access_revoked: false,
    })
}

/// Search candidates: local collections of a live owner whose title or
/// description matches the ILIKE pattern, newest first, strictly older
/// than `before_id` when given. Viewer visibility is the caller's
/// filter, so the caller pages through candidates until it has enough
/// visible rows.
pub async fn search_local_collections(
    db: &PgPool,
    pattern: &str,
    before_id: Option<i64>,
    limit: i64,
) -> Result<Vec<CollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections \
         WHERE (title ILIKE $1 OR description ILIKE $1) \
           AND ($2::bigint IS NULL OR id < $2) \
           AND EXISTS (SELECT 1 FROM accounts a WHERE a.id = collections.account_id AND {}) \
         ORDER BY id DESC LIMIT $3",
        crate::social::visibility::VISIBLE
    ))
    .bind(pattern)
    .bind(before_id)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(collection_row).collect())
}

/// Search candidates: cached remote collections of a live owner whose
/// title or summary matches the ILIKE pattern, newest first, strictly
/// older than `before_id` when given. Owner-level moderation gates
/// (suspension, suspended domain, allowlist) and the viewer's block
/// exclusions are applied here; the visibility hint is the caller's
/// filter, so the caller pages through candidates until it has enough
/// visible rows.
pub async fn search_remote_collections(
    db: &PgPool,
    pattern: &str,
    allowed: Option<&[String]>,
    viewer: Option<i64>,
    before_id: Option<i64>,
    limit: i64,
) -> Result<Vec<RemoteCollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {REMOTE_COLS} FROM remote_collections rc \
         WHERE (rc.title ILIKE $1 OR rc.summary ILIKE $1) \
           AND ($2::bigint IS NULL OR rc.id < $2) \
           AND EXISTS (SELECT 1 FROM accounts a WHERE a.id = rc.owner_account_id AND {} \
               AND NOT EXISTS (SELECT 1 FROM domain_blocks idb \
                   WHERE idb.domain = a.domain AND idb.severity = 'suspend')) \
           AND ($4::bigint IS NULL OR NOT EXISTS (SELECT 1 FROM blocks b \
               WHERE (b.account_id = $4 AND b.target_account_id = rc.owner_account_id) \
                  OR (b.account_id = rc.owner_account_id AND b.target_account_id = $4))) \
           AND ($4::bigint IS NULL OR NOT EXISTS (SELECT 1 FROM account_domain_blocks d \
               JOIN accounts a2 ON a2.id = rc.owner_account_id \
               WHERE d.account_id = $4 AND a2.domain IS NOT NULL AND d.domain = a2.domain)) \
           AND ($5::text[] IS NULL OR EXISTS (SELECT 1 FROM accounts a3 \
               WHERE a3.id = rc.owner_account_id \
                 AND (a3.domain IS NULL OR a3.domain = ANY($5)))) \
         ORDER BY rc.id DESC LIMIT $3",
        crate::social::visibility::VISIBLE
    ))
    .bind(pattern)
    .bind(before_id)
    .bind(limit)
    .bind(viewer)
    .bind(allowed.map(|list| list.to_vec()))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(remote_row).collect())
}

/// Collections owned by `owner_id` containing `status_id`.
pub async fn collections_containing(
    db: &PgPool,
    owner_id: i64,
    status_id: i64,
) -> Result<Vec<CollectionRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {COLLECTION_COLS} FROM collections \
         WHERE account_id = $1 AND EXISTS ( \
             SELECT 1 FROM collection_items ci \
             WHERE ci.collection_id = collections.id AND ci.status_id = $2) \
         ORDER BY id"
    ))
    .bind(owner_id)
    .bind(status_id)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(collection_row).collect())
}

/// Record the inboxes that know about one collection item. Re-recording
/// refreshes `sent_at`; rows are the remove-time delivery ledger even
/// when the corresponding `Add` was folded into a debounced `Update`.
pub async fn ledger_record(
    db: &PgPool,
    collection_id: i64,
    status_id: i64,
    inboxes: &[String],
) -> Result<()> {
    for inbox in inboxes {
        sqlx::query(
            "INSERT INTO collection_federation \
                 (collection_id, status_id, recipient_inbox) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (collection_id, status_id, recipient_inbox) \
             DO UPDATE SET sent_at = now()",
        )
        .bind(collection_id)
        .bind(status_id)
        .bind(inbox)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Ledger inboxes for one item (`Some`) or the whole collection
/// (`None`), deduplicated.
pub async fn ledger_inboxes(
    db: &PgPool,
    collection_id: i64,
    status_id: Option<i64>,
) -> Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT DISTINCT recipient_inbox FROM collection_federation \
         WHERE collection_id = $1 \
           AND ($2::bigint IS NULL OR status_id = $2) \
         ORDER BY recipient_inbox",
    )
    .bind(collection_id)
    .bind(status_id)
    .fetch_all(db)
    .await
    .map_err(Into::into)
}

/// Clear ledger rows for one item (`Some`) or the whole collection
/// (`None`). Returns the number of rows removed.
pub async fn ledger_clear(db: &PgPool, collection_id: i64, status_id: Option<i64>) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM collection_federation \
         WHERE collection_id = $1 \
           AND ($2::bigint IS NULL OR status_id = $2)",
    )
    .bind(collection_id)
    .bind(status_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

async fn remote_id_for_uri(db: &PgPool, uri: &str) -> Result<Option<i64>> {
    sqlx::query_scalar("SELECT id FROM remote_collections WHERE uri = $1")
        .bind(uri)
        .fetch_optional(db)
        .await
        .map_err(Into::into)
}

struct TargetIds {
    collection_id: Option<i64>,
    remote_collection_id: Option<i64>,
}

async fn target_ids(db: &PgPool, target: &CollectionRef) -> Result<Option<TargetIds>> {
    match target {
        CollectionRef::Local(id) => {
            if get(db, *id).await?.is_some() {
                Ok(Some(TargetIds {
                    collection_id: Some(*id),
                    remote_collection_id: None,
                }))
            } else {
                Ok(None)
            }
        }
        CollectionRef::Remote(uri) => Ok(remote_id_for_uri(db, uri).await?.map(|id| TargetIds {
            collection_id: None,
            remote_collection_id: Some(id),
        })),
    }
}

/// Insert or update a subscription row. `accepted` controls whether
/// `accepted_at` is stamped immediately (local targets, `actor` and
/// `pull` transports) or left for an inbound `Accept` (outbound Tier A).
pub async fn upsert_follow(
    db: &PgPool,
    account_id: i64,
    target: &CollectionRef,
    transport: &str,
    accepted: bool,
) -> Result<CollectionFollowRow> {
    if !matches!(transport, "yonder" | "actor" | "pull") {
        return Err(Error::Validation("invalid collection transport".into()));
    }
    let Some(ids) = target_ids(db, target).await? else {
        return Err(Error::NotFound("collection".into()));
    };
    let collection_id = ids.collection_id;
    let remote_collection_id = ids.remote_collection_id;
    let (sql, conflict) = if collection_id.is_some() {
        (
            "INSERT INTO collection_follows \
                 (account_id, collection_id, transport, accepted_at) \
             VALUES ($1, $2, $3, CASE WHEN $4 THEN now() ELSE NULL END)",
            "ON CONFLICT (account_id, collection_id) DO UPDATE SET \
                 transport = EXCLUDED.transport, \
                 accepted_at = CASE \
                     WHEN collection_follows.transport = EXCLUDED.transport \
                     THEN COALESCE(collection_follows.accepted_at, EXCLUDED.accepted_at) \
                     ELSE EXCLUDED.accepted_at END",
        )
    } else {
        (
            "INSERT INTO collection_follows \
                 (account_id, remote_collection_id, transport, accepted_at) \
             VALUES ($1, $2, $3, CASE WHEN $4 THEN now() ELSE NULL END)",
            "ON CONFLICT (account_id, remote_collection_id) DO UPDATE SET \
                 transport = EXCLUDED.transport, \
                 accepted_at = CASE \
                     WHEN collection_follows.transport = EXCLUDED.transport \
                     THEN COALESCE(collection_follows.accepted_at, EXCLUDED.accepted_at) \
                     ELSE EXCLUDED.accepted_at END",
        )
    };
    let row = sqlx::query(&format!("{sql} {conflict} RETURNING {FOLLOW_COLS}"))
        .bind(account_id)
        .bind(
            collection_id
                .or(remote_collection_id)
                .expect("exactly one target id"),
        )
        .bind(transport)
        .bind(accepted)
        .fetch_one(db)
        .await?;
    Ok(follow_row(&row))
}

/// Fetch `account_id`'s subscription to `target`, if any.
pub async fn follow_for(
    db: &PgPool,
    account_id: i64,
    target: &CollectionRef,
) -> Result<Option<CollectionFollowRow>> {
    let Some(ids) = target_ids(db, target).await? else {
        return Ok(None);
    };
    let collection_id = ids.collection_id;
    let remote_collection_id = ids.remote_collection_id;
    let row = if let Some(id) = collection_id {
        sqlx::query(&format!(
            "SELECT {FOLLOW_COLS} FROM collection_follows \
             WHERE account_id = $1 AND collection_id = $2"
        ))
        .bind(account_id)
        .bind(id)
        .fetch_optional(db)
        .await?
    } else {
        sqlx::query(&format!(
            "SELECT {FOLLOW_COLS} FROM collection_follows \
             WHERE account_id = $1 AND remote_collection_id = $2"
        ))
        .bind(account_id)
        .bind(remote_collection_id.expect("remote target id"))
        .fetch_optional(db)
        .await?
    };
    Ok(row.as_ref().map(follow_row))
}

/// Delete `account_id`'s subscription to `target`; returns whether one
/// existed.
pub async fn remove_follow(db: &PgPool, account_id: i64, target: &CollectionRef) -> Result<bool> {
    let Some(ids) = target_ids(db, target).await? else {
        return Ok(false);
    };
    let collection_id = ids.collection_id;
    let remote_collection_id = ids.remote_collection_id;
    let done = if let Some(id) = collection_id {
        sqlx::query("DELETE FROM collection_follows WHERE account_id = $1 AND collection_id = $2")
            .bind(account_id)
            .bind(id)
            .execute(db)
            .await?
    } else {
        sqlx::query(
            "DELETE FROM collection_follows \
             WHERE account_id = $1 AND remote_collection_id = $2",
        )
        .bind(account_id)
        .bind(remote_collection_id.expect("remote target id"))
        .execute(db)
        .await?
    };
    Ok(done.rows_affected() > 0)
}

/// Mark a subscription accepted (the inbound Tier-A `Accept` path).
pub async fn accept_follow(db: &PgPool, account_id: i64, target: &CollectionRef) -> Result<bool> {
    let Some(ids) = target_ids(db, target).await? else {
        return Ok(false);
    };
    let collection_id = ids.collection_id;
    let remote_collection_id = ids.remote_collection_id;
    let done = if let Some(id) = collection_id {
        sqlx::query(
            "UPDATE collection_follows SET accepted_at = COALESCE(accepted_at, now()) \
             WHERE account_id = $1 AND collection_id = $2",
        )
        .bind(account_id)
        .bind(id)
        .execute(db)
        .await?
    } else {
        sqlx::query(
            "UPDATE collection_follows SET accepted_at = COALESCE(accepted_at, now()) \
             WHERE account_id = $1 AND remote_collection_id = $2",
        )
        .bind(account_id)
        .bind(remote_collection_id.expect("remote target id"))
        .execute(db)
        .await?
    };
    Ok(done.rows_affected() > 0)
}

/// Subscriptions of `account_id`, newest first.
pub async fn follows_by_account(
    db: &PgPool,
    account_id: i64,
    page: &Page,
) -> Result<Vec<CollectionFollowRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {FOLLOW_COLS} FROM collection_follows \
         WHERE account_id = $1 \
           AND ($2::bigint IS NULL OR id < $2) \
           AND ($3::bigint IS NULL OR id > $3) \
         ORDER BY id DESC LIMIT $4"
    ))
    .bind(account_id)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(follow_row).collect())
}

/// Local account ids with an accepted `yonder`/`actor` subscription to
/// a local collection.
pub async fn accepted_subscribers(db: &PgPool, collection_id: i64) -> Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT cf.account_id FROM collection_follows cf \
         JOIN accounts a ON a.id = cf.account_id AND a.domain IS NULL \
         JOIN collections c ON c.id = cf.collection_id \
         WHERE cf.collection_id = $1 \
           AND cf.transport IN ('yonder','actor') \
           AND cf.accepted_at IS NOT NULL \
           AND c.visibility <> 'private' \
           AND a.suspended_at IS NULL AND a.deleted_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM blocks b \
               WHERE (b.account_id = cf.account_id AND b.target_account_id = c.account_id) \
                  OR (b.account_id = c.account_id AND b.target_account_id = cf.account_id)) \
           AND (cf.transport = 'yonder' OR EXISTS(SELECT 1 FROM follows f \
               WHERE f.account_id = cf.account_id AND f.target_account_id = c.account_id)) \
         ORDER BY cf.account_id",
    )
    .bind(collection_id)
    .fetch_all(db)
    .await
    .map_err(Into::into)
}

/// Local account ids with an accepted `yonder`/`actor` subscription to
/// a remote collection.
pub async fn accepted_remote_subscribers(
    db: &PgPool,
    remote_collection_id: i64,
) -> Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT cf.account_id FROM collection_follows cf \
         JOIN accounts a ON a.id = cf.account_id AND a.domain IS NULL \
         JOIN remote_collections rc ON rc.id = cf.remote_collection_id \
         WHERE cf.remote_collection_id = $1 \
           AND cf.transport IN ('yonder','actor') \
           AND cf.accepted_at IS NOT NULL \
           AND rc.visibility_hint <> 'private' \
           AND a.suspended_at IS NULL AND a.deleted_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM blocks b \
               WHERE (b.account_id = cf.account_id AND b.target_account_id = rc.owner_account_id) \
                  OR (b.account_id = rc.owner_account_id AND b.target_account_id = cf.account_id)) \
           AND (cf.transport = 'yonder' OR EXISTS(SELECT 1 FROM follows f \
               WHERE f.account_id = cf.account_id AND f.target_account_id = rc.owner_account_id)) \
         ORDER BY cf.account_id",
    )
    .bind(remote_collection_id)
    .fetch_all(db)
    .await
    .map_err(Into::into)
}

/// Fields written when a remote collection document is (re)fetched.
#[derive(Debug, Clone)]
pub struct RemoteCollectionUpsert {
    pub uri: String,
    pub owner_account_id: i64,
    pub doc_type: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub sensitive: bool,
    pub visibility_hint: String,
    pub total_items: Option<i32>,
    pub etag: Option<String>,
    pub remote_updated: Option<DateTime<Utc>>,
    pub remote_hash: Option<String>,
}

async fn remote_collection_upsert_on<'e, E>(
    executor: E,
    value: &RemoteCollectionUpsert,
) -> Result<RemoteCollectionRow>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let row = sqlx::query(&format!(
        "INSERT INTO remote_collections \
             (uri, owner_account_id, doc_type, title, summary, sensitive, visibility_hint, \
              total_items, fetched_at, etag, remote_updated, remote_hash) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,now(),$9,$10,$11) \
         ON CONFLICT (uri) DO UPDATE SET \
             owner_account_id = EXCLUDED.owner_account_id, \
             doc_type = EXCLUDED.doc_type, \
             title = EXCLUDED.title, \
             summary = EXCLUDED.summary, \
             sensitive = EXCLUDED.sensitive, \
             visibility_hint = EXCLUDED.visibility_hint, \
             total_items = EXCLUDED.total_items, \
             fetched_at = now(), \
             etag = EXCLUDED.etag, \
             remote_updated = EXCLUDED.remote_updated, \
             remote_hash = EXCLUDED.remote_hash \
         RETURNING {REMOTE_COLS}"
    ))
    .bind(&value.uri)
    .bind(value.owner_account_id)
    .bind(&value.doc_type)
    .bind(&value.title)
    .bind(&value.summary)
    .bind(value.sensitive)
    .bind(&value.visibility_hint)
    .bind(value.total_items)
    .bind(&value.etag)
    .bind(value.remote_updated)
    .bind(&value.remote_hash)
    .fetch_one(executor)
    .await?;
    Ok(remote_row(&row))
}

/// Upsert a cached remote collection and stamp its fetch time.
pub async fn remote_collection_upsert(
    db: &PgPool,
    value: &RemoteCollectionUpsert,
) -> Result<RemoteCollectionRow> {
    remote_collection_upsert_on(db, value).await
}

/// Fetch a cached remote collection by primary key.
pub async fn get_remote(db: &PgPool, id: i64) -> Result<Option<RemoteCollectionRow>> {
    let row = sqlx::query(&format!(
        "SELECT {REMOTE_COLS} FROM remote_collections WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(remote_row))
}

/// Fetch a cached remote collection by canonical URI.
pub async fn get_by_uri(db: &PgPool, uri: &str) -> Result<Option<RemoteCollectionRow>> {
    let row = sqlx::query(&format!(
        "SELECT {REMOTE_COLS} FROM remote_collections WHERE uri = $1"
    ))
    .bind(uri)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(remote_row))
}

/// Replace all cached items of a remote collection atomically.
pub async fn replace_items(
    db: &PgPool,
    remote_collection_id: i64,
    items: &[RemoteCollectionItemRow],
) -> Result<()> {
    let mut tx: Transaction<'_, Postgres> = db.begin().await?;
    sqlx::query("DELETE FROM remote_collection_items WHERE remote_collection_id = $1")
        .bind(remote_collection_id)
        .execute(&mut *tx)
        .await?;
    for item in items {
        sqlx::query(
            "INSERT INTO remote_collection_items \
                 (remote_collection_id, status_id, remote_status_uri, position) \
             VALUES ($1,$2,$3,$4)",
        )
        .bind(remote_collection_id)
        .bind(item.status_id)
        .bind(&item.remote_status_uri)
        .bind(item.position)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Upsert remote-collection metadata and replace its item cache in one
/// transaction. Pull ingest must never persist a fresh change hash ahead
/// of the item rows that hash describes: a later failure would otherwise
/// make the unchanged-hash fast path skip the repair forever.
pub async fn replace_remote_document(
    db: &PgPool,
    value: &RemoteCollectionUpsert,
    items: &[RemoteCollectionItemRow],
) -> Result<RemoteCollectionRow> {
    let mut tx: Transaction<'_, Postgres> = db.begin().await?;
    let row = remote_collection_upsert_on(&mut *tx, value).await?;
    // A pending boost outlives the snapshot that created it until the
    // boost lands or the item leaves the collection.
    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT remote_status_uri FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND boost_pending",
    )
    .bind(row.id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM remote_collection_items WHERE remote_collection_id = $1")
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
    for item in items {
        sqlx::query(
            "INSERT INTO remote_collection_items \
                 (remote_collection_id, status_id, remote_status_uri, position, boost_pending) \
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(row.id)
        .bind(item.status_id)
        .bind(&item.remote_status_uri)
        .bind(item.position)
        .bind(item.boost_pending || pending.contains(&item.remote_status_uri))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(row)
}

/// Link cached items whose status has materialized since they were
/// stored. Unresolved rows keep `status_id` NULL until a fetch lands.
pub async fn heal_item_links(db: &PgPool, remote_collection_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE remote_collection_items rci SET status_id = s.id \
         FROM statuses s \
         WHERE rci.remote_collection_id = $1 AND rci.status_id IS NULL \
           AND (s.uri = rci.remote_status_uri OR s.url = rci.remote_status_uri)",
    )
    .bind(remote_collection_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether any local account follows the remote collection in any
/// transport (`yonder`, `actor` or `pull`, accepted or still pending):
/// local interest is what justifies fetching a pushed item.
pub async fn remote_collection_followed(db: &PgPool, remote_collection_id: i64) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM collection_follows WHERE remote_collection_id = $1)",
    )
    .bind(remote_collection_id)
    .fetch_one(db)
    .await?)
}

/// Items still owed a boost, in document order.
pub async fn boost_pending_items(
    db: &PgPool,
    remote_collection_id: i64,
) -> Result<Vec<RemoteCollectionItemRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {REMOTE_ITEM_COLS} FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND boost_pending ORDER BY position"
    ))
    .bind(remote_collection_id)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(remote_item_row).collect())
}

/// Settle one boost-pending item once its boosts have been delivered.
/// `None` clears every pending item, used when the collection has no
/// accepted subscribers left to boost for.
pub async fn clear_boost_pending(
    db: &PgPool,
    remote_collection_id: i64,
    status_id: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "UPDATE remote_collection_items SET boost_pending = FALSE \
         WHERE remote_collection_id = $1 AND boost_pending \
           AND ($2::BIGINT IS NULL OR status_id = $2)",
    )
    .bind(remote_collection_id)
    .bind(status_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Append one pushed remote item at the next position. The parent row
/// lock serializes concurrent `Add` jobs for the collection, so the
/// caps and the position cursor are evaluated atomically.
pub async fn append_remote_item(
    db: &PgPool,
    remote_collection_id: i64,
    status_id: i64,
    author_account_id: i64,
    remote_status_uri: &str,
    max_items: i64,
    max_per_author: i64,
) -> Result<bool> {
    let mut tx: Transaction<'_, Postgres> = db.begin().await?;
    sqlx::query("SELECT id FROM remote_collections WHERE id = $1 FOR UPDATE")
        .bind(remote_collection_id)
        .fetch_one(&mut *tx)
        .await?;
    let item_count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM remote_collection_items WHERE remote_collection_id = $1",
    )
    .bind(remote_collection_id)
    .fetch_one(&mut *tx)
    .await?;
    let author_count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM remote_collection_items rci \
         JOIN statuses s ON s.id = rci.status_id \
         WHERE rci.remote_collection_id = $1 AND s.account_id = $2",
    )
    .bind(remote_collection_id)
    .bind(author_account_id)
    .fetch_one(&mut *tx)
    .await?;
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM remote_collection_items \
         WHERE remote_collection_id = $1 AND remote_status_uri = $2)",
    )
    .bind(remote_collection_id)
    .bind(remote_status_uri)
    .fetch_one(&mut *tx)
    .await?;
    if !exists && (item_count >= max_items || author_count >= max_per_author) {
        tx.commit().await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO remote_collection_items \
             (remote_collection_id, status_id, remote_status_uri, position) \
         SELECT $1, $2, $3, COALESCE(MAX(position), 0) + 1 \
         FROM remote_collection_items WHERE remote_collection_id = $1 \
         ON CONFLICT (remote_collection_id, remote_status_uri) \
         DO UPDATE SET status_id = EXCLUDED.status_id",
    )
    .bind(remote_collection_id)
    .bind(status_id)
    .bind(remote_status_uri)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Cached remote items in document order.
pub async fn remote_items(
    db: &PgPool,
    remote_collection_id: i64,
) -> Result<Vec<RemoteCollectionItemRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {REMOTE_ITEM_COLS} FROM remote_collection_items \
         WHERE remote_collection_id = $1 ORDER BY position"
    ))
    .bind(remote_collection_id)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(remote_item_row).collect())
}

/// Materialized remote items visible to `viewer`, in document order.
/// The cursor is the item position: `max_id` means "after this
/// position" for forward document pagination. Like local items, the
/// query over-reads so visibility filtering does not truncate pages.
pub async fn remote_items_page(
    db: &PgPool,
    remote_collection_id: i64,
    viewer: Option<i64>,
    page: &Page,
) -> Result<Vec<(StatusRow, i64)>> {
    let wanted = usize::try_from(page.limit).unwrap_or(20);
    let batch_size = page.limit.saturating_mul(4).clamp(20, 100);
    let mut after = page.max_id;
    let mut out = Vec::with_capacity(wanted);
    loop {
        let rows: Vec<(i64, i32)> = sqlx::query_as(
            "SELECT rci.status_id, rci.position FROM remote_collection_items rci \
             JOIN statuses s ON s.id = rci.status_id AND NOT s.tombstone \
             WHERE rci.remote_collection_id = $1 AND rci.status_id IS NOT NULL \
               AND ($2::bigint IS NULL OR rci.position > $2) \
             ORDER BY rci.position LIMIT $3",
        )
        .bind(remote_collection_id)
        .bind(after)
        .bind(batch_size)
        .fetch_all(db)
        .await?;
        if rows.is_empty() {
            break;
        }
        let exhausted = rows.len() < usize::try_from(batch_size).unwrap_or(100);
        let last_scanned = i64::from(rows.last().expect("non-empty batch").1);
        let ids: Vec<i64> = rows.iter().map(|(status_id, _)| *status_id).collect();
        let positions: std::collections::HashMap<i64, i64> = rows
            .into_iter()
            .map(|(status_id, position)| (status_id, i64::from(position)))
            .collect();
        let statuses = posts::load_many(db, &ids).await?;
        for id in ids {
            let Some(status) = statuses.get(&id) else {
                continue;
            };
            if posts::can_see(db, status, viewer).await? {
                out.push((status.clone(), positions[&id]));
                if out.len() == wanted {
                    return Ok(out);
                }
            }
        }
        if exhausted {
            break;
        }
        after = Some(last_scanned);
    }
    Ok(out)
}
