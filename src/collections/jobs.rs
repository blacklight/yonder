//! Collection transition and reconciliation jobs.
//!
//! Every handler here is idempotent: the delivery ledger and the item
//! rows are the source of truth, so a redelivered job simply finds
//! nothing left to do. Federation side effects go through
//! `collections::federation`, which is itself ledger-exact.

use serde_json::{json, Value};
use sqlx::PgPool;

use crate::{
    activitypub::ApContext,
    collections::{access, federation, store},
    groups::federation as group_federation,
    http::AppState,
    jobs::{Dispatcher, JobContext, JobHandler, JobKind},
    posts::{self, StatusRow},
    Error, Result,
};

use super::model::{CollectionRef, CollectionRow, Lifecycle};

/// Enqueue a `status_hidden` reconciliation for `status_id` — the
/// post-commit hook for tombstones and visibility-changing edits.
/// Best-effort by design at call sites that cannot roll back anymore;
/// the job itself re-derives every fact, so a lost enqueue only ever
/// delays the sweep-equivalent cleanup.
pub(crate) async fn enqueue_status_hidden(
    dispatcher: &Dispatcher,
    config: &crate::config::Config,
    status_id: i64,
) {
    if !config.collections.enabled {
        return;
    }
    if let Err(e) = dispatcher
        .enqueue(
            JobKind::CollectionReconcile,
            json!({"kind": "status_hidden", "status_id": status_id}),
        )
        .await
    {
        tracing::warn!(status_id, error = %e, "collection status_hidden enqueue failed");
    }
}

fn federates(collection: &CollectionRow) -> bool {
    matches!(collection.visibility.as_str(), "public" | "followers_only")
}

async fn load_status(db: &PgPool, status_id: i64) -> Result<Option<StatusRow>> {
    posts::load_any(db, status_id).await
}

/// Ledger status ids for one collection, oldest first.
async fn ledger_status_ids(db: &PgPool, collection_id: i64) -> Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT DISTINCT status_id FROM collection_federation \
         WHERE collection_id = $1 ORDER BY status_id",
    )
    .bind(collection_id)
    .fetch_all(db)
    .await
    .map_err(Into::into)
}

/// Remove one item from a collection: ledger-exact `Remove` plus the
/// item row delete. Both halves are no-ops on re-run. The `Remove` is
/// skipped when the item has no ledger rows — nothing remote ever
/// learned about it, and an undelivered activity row would be noise.
async fn remove_item_reconciled(
    ap: Option<&ApContext>,
    db: &PgPool,
    collection: &CollectionRow,
    status: &StatusRow,
) -> Result<()> {
    if let Some(ap) = ap {
        if !store::ledger_inboxes(db, collection.id, Some(status.id))
            .await?
            .is_empty()
        {
            federation::publish_remove(ap, collection, status).await?;
        }
    }
    store::remove_item(db, collection.id, status.id).await?;
    Ok(())
}

/// `collection_narrowed`: the ledger inboxes must forget items they
/// can no longer see.
async fn reconcile_narrowed(
    ap: Option<&ApContext>,
    db: &PgPool,
    collection: &CollectionRow,
) -> Result<()> {
    if matches!(collection.visibility.as_str(), "private" | "local") {
        // No longer federated at all: every ledger item gets its
        // `Remove`, then the ledger is empty by construction.
        for status_id in ledger_status_ids(db, collection.id).await? {
            let Some(status) = load_status(db, status_id).await? else {
                continue;
            };
            if status.uri.is_none() {
                continue;
            }
            if let Some(ap) = ap {
                federation::publish_remove(ap, collection, &status).await?;
            }
        }
        store::ledger_clear(db, collection.id, None).await?;
        return Ok(());
    }
    if collection.visibility != "followers_only" {
        return Ok(());
    }
    // `public` → `followers_only`: inboxes that are neither follower
    // nor Tier-A subscriber inboxes lose every item they knew.
    let Some(ap) = ap else { return Ok(()) };
    let valid: std::collections::HashSet<String> = federation::recipient_inboxes(ap, collection)
        .await?
        .into_iter()
        .collect();
    for status_id in ledger_status_ids(db, collection.id).await? {
        let inboxes = store::ledger_inboxes(db, collection.id, Some(status_id)).await?;
        let drop: Vec<String> = inboxes
            .into_iter()
            .filter(|inbox| !valid.contains(inbox))
            .collect();
        if drop.is_empty() {
            continue;
        }
        let Some(status) = load_status(db, status_id).await? else {
            continue;
        };
        let Some(uri) = status.uri.as_deref() else {
            continue;
        };
        federation::publish_remove_to_inboxes(ap, collection, uri, &drop).await?;
        sqlx::query(
            "DELETE FROM collection_federation \
             WHERE collection_id = $1 AND status_id = $2 AND recipient_inbox = ANY($3)",
        )
        .bind(collection.id)
        .bind(status_id)
        .bind(&drop)
        .execute(db)
        .await?;
    }
    // The surviving audience otherwise keeps the pre-narrowing document
    // (including its visibility and item pages) until an unrelated edit.
    federation::publish_collection(ap, collection, Lifecycle::Update).await
}

/// `status_hidden`: a tombstoned or over-wide status leaves every
/// local collection that can no longer hold it.
async fn reconcile_status_hidden(
    ap: Option<&ApContext>,
    db: &PgPool,
    status_id: i64,
) -> Result<()> {
    let Some(status) = load_status(db, status_id).await? else {
        return Ok(());
    };
    let rows = sqlx::query_scalar::<_, i64>(
        "SELECT collection_id FROM collection_items WHERE status_id = $1 ORDER BY collection_id",
    )
    .bind(status_id)
    .fetch_all(db)
    .await?;
    for collection_id in rows {
        let Some(collection) = store::get(db, collection_id).await? else {
            continue;
        };
        if !status.tombstone && access::post_fits(&status.visibility, &collection.visibility) {
            continue;
        }
        remove_item_reconciled(ap, db, &collection, &status).await?;
    }
    Ok(())
}

struct SharedItem {
    collection: CollectionRow,
    status_id: i64,
}

/// Items by `author` in shared local collections, with the owning
/// collection rows attached.
async fn shared_items_by_author(db: &PgPool, author_id: i64) -> Result<Vec<SharedItem>> {
    let ids = sqlx::query_scalar::<_, i64>(
        "SELECT c.id FROM collections c \
         JOIN collection_items ci ON ci.collection_id = c.id \
         JOIN statuses s ON s.id = ci.status_id \
         WHERE s.account_id = $1 AND c.visibility <> 'private' \
         ORDER BY c.id",
    )
    .bind(author_id)
    .fetch_all(db)
    .await?;
    let mut out = Vec::new();
    for collection_id in ids.into_iter().collect::<std::collections::BTreeSet<_>>() {
        let Some(collection) = store::get(db, collection_id).await? else {
            continue;
        };
        let status_ids = sqlx::query_scalar::<_, i64>(
            "SELECT ci.status_id FROM collection_items ci \
             JOIN statuses s ON s.id = ci.status_id \
             WHERE ci.collection_id = $1 AND s.account_id = $2 ORDER BY ci.status_id",
        )
        .bind(collection_id)
        .bind(author_id)
        .fetch_all(db)
        .await?;
        for status_id in status_ids {
            out.push(SharedItem {
                collection: collection.clone(),
                status_id,
            });
        }
    }
    Ok(out)
}

async fn owner_follows_author(db: &PgPool, owner_id: i64, author_id: i64) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(owner_id)
    .bind(author_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Notify the collection owner that one item left their collection
/// through an author-side consent change. The notification type set
/// is fixed by schema migration and has no collection type, so this
/// rides the generic `update` kind on the affected status.
async fn notify_owner(
    db: &PgPool,
    redis: &crate::cache::Redis,
    jobs: &crate::config::JobsConfig,
    author_id: i64,
    status_id: i64,
    owner_id: i64,
) -> Result<()> {
    let dispatcher = Dispatcher::new(redis, jobs);
    crate::interactions::emit_notification_event_ext(
        db,
        &dispatcher,
        "update",
        author_id,
        Some(status_id),
        None,
        owner_id,
    )
    .await
}

/// One consent-driven removal sweep over `items`. Returns how many
/// items were removed.
async fn consent_sweep(
    ap: Option<&ApContext>,
    ctx: &JobContext,
    items: &[SharedItem],
    author_id: i64,
    policy: &str,
) -> Result<u64> {
    let mut removed = 0;
    for item in items {
        let collection = &item.collection;
        let is_own_post = collection.account_id == author_id;
        let follows = owner_follows_author(&ctx.db, collection.account_id, author_id).await?;
        if access::consent(policy, is_own_post, follows, &collection.visibility) {
            continue;
        }
        let Some(status) = load_status(&ctx.db, item.status_id).await? else {
            store::remove_item(&ctx.db, collection.id, item.status_id).await?;
            continue;
        };
        remove_item_reconciled(ap, &ctx.db, collection, &status).await?;
        notify_owner(
            &ctx.db,
            &ctx.redis,
            &ctx.config.jobs,
            author_id,
            item.status_id,
            collection.account_id,
        )
        .await?;
        removed += 1;
    }
    Ok(removed)
}

/// Reconcile membership and federation after collection/status/consent
/// transitions.
pub struct ReconcileJob {
    ap: Option<ApContext>,
}

impl ReconcileJob {
    /// Create the handler; AP absence disables federation side effects.
    pub fn new(ap: Option<ApContext>) -> Self {
        Self { ap }
    }
}

#[async_trait::async_trait]
impl JobHandler for ReconcileJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        if !ctx.config.collections.enabled {
            return Ok(());
        }
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Validation("collection reconcile lacks kind".into()))?;
        let ap = self.ap.as_ref();
        match kind {
            "collection_narrowed" => {
                let collection_id = payload
                    .get("collection_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        Error::Validation("collection reconcile lacks collection_id".into())
                    })?;
                let Some(collection) = store::get(&ctx.db, collection_id).await? else {
                    return Ok(());
                };
                reconcile_narrowed(ap, &ctx.db, &collection).await
            }
            "collection_widened" => {
                let collection_id = payload
                    .get("collection_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        Error::Validation("collection reconcile lacks collection_id".into())
                    })?;
                let Some(collection) = store::get(&ctx.db, collection_id).await? else {
                    return Ok(());
                };
                if !federates(&collection) {
                    return Ok(());
                }
                let Some(ap) = ap else { return Ok(()) };
                // Decision 7: widening never re-Adds existing items;
                // peers learn them from the document. The first
                // federated visibility is a Create, any re-widening
                // after a narrowing is an Update of a document the
                // audience already knows.
                let kind = if collection.published_at.is_none() {
                    Lifecycle::Create
                } else {
                    Lifecycle::Update
                };
                federation::publish_collection(ap, &collection, kind).await?;
                federation::ledger_record_widened_items(ap, &collection).await
            }
            "status_hidden" => {
                let status_id = payload
                    .get("status_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        Error::Validation("collection reconcile lacks status_id".into())
                    })?;
                reconcile_status_hidden(ap, &ctx.db, status_id).await
            }
            "can_collect" => {
                let author_id = payload
                    .get("author_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        Error::Validation("collection reconcile lacks author_id".into())
                    })?;
                let policy: Option<String> =
                    sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
                        .bind(author_id)
                        .fetch_optional(&ctx.db)
                        .await?;
                let Some(policy) = policy else { return Ok(()) };
                let items = shared_items_by_author(&ctx.db, author_id).await?;
                consent_sweep(ap, ctx, &items, author_id, &policy).await?;
                Ok(())
            }
            other => Err(Error::Validation(format!(
                "unknown collection reconcile kind {other:?}"
            ))),
        }
    }
}

/// Items per sweep batch — a run never holds more than this many
/// removal deliberations at once.
const SWEEP_BATCH: i64 = 200;
/// Hard cap on batches per run; the next scheduled run continues.
const SWEEP_BATCHES: u32 = 10;

/// Periodic `canCollect=followers` reconciliation sweep.
pub struct FollowersSweepJob {
    ap: Option<ApContext>,
}

impl FollowersSweepJob {
    /// Create the handler; AP absence disables federation side effects.
    pub fn new(ap: Option<ApContext>) -> Self {
        Self { ap }
    }
}

#[async_trait::async_trait]
impl JobHandler for FollowersSweepJob {
    async fn run(&self, ctx: &JobContext, _payload: &Value) -> Result<()> {
        if !ctx.config.collections.enabled {
            return Ok(());
        }
        let ap = self.ap.as_ref();
        for _ in 0..SWEEP_BATCHES {
            // Items in shared local collections whose author requires
            // the owner to follow them, where the follow is gone.
            // Removals delete the item rows, so re-querying the same
            // batch shape is itself the cursor.
            let rows = sqlx::query_as::<_, (i64, i64, i64)>(
                "SELECT ci.collection_id, ci.status_id, s.account_id \
                 FROM collection_items ci \
                 JOIN collections c ON c.id = ci.collection_id AND c.visibility <> 'private' \
                 JOIN statuses s ON s.id = ci.status_id \
                 JOIN accounts a ON a.id = s.account_id AND a.can_collect = 'followers' \
                 WHERE c.account_id <> s.account_id \
                   AND NOT EXISTS (SELECT 1 FROM follows f \
                                   WHERE f.account_id = c.account_id \
                                     AND f.target_account_id = s.account_id) \
                 ORDER BY ci.collection_id, ci.status_id LIMIT $1",
            )
            .bind(SWEEP_BATCH)
            .fetch_all(&ctx.db)
            .await?;
            if rows.is_empty() {
                break;
            }
            let mut removed_any = false;
            for (collection_id, status_id, author_id) in rows {
                let Some(collection) = store::get(&ctx.db, collection_id).await? else {
                    continue;
                };
                let follows =
                    owner_follows_author(&ctx.db, collection.account_id, author_id).await?;
                if access::consent(
                    "followers",
                    collection.account_id == author_id,
                    follows,
                    &collection.visibility,
                ) {
                    continue;
                }
                let Some(status) = load_status(&ctx.db, status_id).await? else {
                    store::remove_item(&ctx.db, collection_id, status_id).await?;
                    removed_any = true;
                    continue;
                };
                remove_item_reconciled(ap, &ctx.db, &collection, &status).await?;
                notify_owner(
                    &ctx.db,
                    &ctx.redis,
                    &ctx.config.jobs,
                    author_id,
                    status_id,
                    collection.account_id,
                )
                .await?;
                removed_any = true;
            }
            if !removed_any {
                break;
            }
        }
        Ok(())
    }
}

/// Withdraw `status_id` from `collection` at the post author's request.
/// Idempotent: a missing item row means the withdrawal already landed.
pub async fn withdraw(
    state: &AppState,
    author_id: i64,
    collection: CollectionRef,
    status_id: i64,
) -> Result<()> {
    let status = posts::load_any(&state.db, status_id)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))?;
    if status.account_id != author_id {
        return Err(Error::NotFound("status".into()));
    }
    match collection {
        CollectionRef::Local(id) => {
            let collection = store::get(&state.db, id)
                .await?
                .ok_or_else(|| Error::NotFound("collection".into()))?;
            if let Some(ap) = &state.ap {
                federation::publish_remove(ap, &collection, &status).await?;
            }
            store::remove_item(&state.db, id, status_id).await?;
        }
        CollectionRef::Remote(uri) => {
            let remote = store::get_by_uri(&state.db, &uri)
                .await?
                .ok_or_else(|| Error::NotFound("collection".into()))?;
            if let Some(ap) = &state.ap {
                if let Some(status_uri) = status.uri.as_deref() {
                    let author: Option<(String, String)> = sqlx::query_as(
                        "SELECT username, actor_id FROM accounts \
                         WHERE id = $1 AND domain IS NULL",
                    )
                    .bind(author_id)
                    .fetch_optional(&state.db)
                    .await?;
                    if let Some((_username, actor_id)) = author {
                        let activity = json!({
                            "@context": crate::activitypub::context::collection_context(),
                            "id": format!(
                                "{}/activities/{}",
                                actor_id.trim_end_matches('/'),
                                uuid::Uuid::new_v4()
                            ),
                            "type": "Remove",
                            "actor": actor_id,
                            "object": status_uri,
                            "target": remote.uri,
                        });
                        if let Some(inbox) =
                            group_federation::actor_inbox(&ap.core, remote.owner_account_id).await?
                        {
                            group_federation::store_and_deliver(&ap.core, &activity, &[inbox])
                                .await?;
                        }
                    }
                }
            }
            // The cached copy drops the item regardless of delivery —
            // the next pull refresh is the backstop if the remote
            // never applies the withdrawal.
            sqlx::query(
                "DELETE FROM remote_collection_items \
                 WHERE remote_collection_id = $1 \
                   AND (status_id = $2 OR remote_status_uri = $3)",
            )
            .bind(remote.id)
            .bind(status_id)
            .bind(status.uri.as_deref().unwrap_or(""))
            .execute(&state.db)
            .await?;
        }
    }
    Ok(())
}
