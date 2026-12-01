//! Thread subscriptions — "follow thread" state, root resolution and
//! reply fan-out.
//!
//! A subscription keys to the deepest *materialized* ancestor known at
//! subscribe time. That key can be an orphan reply rather than the true
//! root when the parent chain has not arrived yet; fan-out therefore
//! matches every id in a reply's ancestor chain, and the late-parent
//! relink path calls [`rekey_subscriptions_for_tree`] to move the row to
//! the resolved root.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::{
    cache::Redis,
    config::TimelinesConfig,
    jobs::Dispatcher,
    posts::{self, StatusRow},
    social::visibility,
    Result,
};

/// A `thread_subscriptions` row.
#[derive(Debug, Clone)]
pub struct ThreadSubscription {
    pub account_id: i64,
    pub root_status_id: i64,
    pub in_timeline: bool,
    pub notify: bool,
    pub last_seen_status_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

const SUBSCRIPTION_COLS: &str = "account_id, root_status_id, in_timeline, notify, \
     last_seen_status_id, created_at";

/// Map a `thread_subscriptions` row. `pub(crate)` — the API listing
/// reuses it instead of rebuilding the struct by hand.
pub(crate) fn row_to_subscription(row: &sqlx::postgres::PgRow) -> ThreadSubscription {
    use sqlx::Row;
    ThreadSubscription {
        account_id: row.get("account_id"),
        root_status_id: row.get("root_status_id"),
        in_timeline: row.get("in_timeline"),
        notify: row.get("notify"),
        last_seen_status_id: row.get("last_seen_status_id"),
        created_at: row.get("created_at"),
    }
}

/// The materialized ancestor chain for `status_id`, nearest first
/// (`status_id` itself is element zero). The recursive walk is bounded
/// by `cap` (`remote_context.path_max` at call sites) and deliberately
/// has no terminal `parent IS NULL` predicate: an orphan reply resolves
/// to itself, and a chain deeper than the cap resolves to the cap-th
/// materialized ancestor. The depth bound is also the cycle guard.
pub async fn chain_of(db: &PgPool, status_id: i64, cap: u32) -> Result<Vec<i64>> {
    sqlx::query_scalar(
        "WITH RECURSIVE chain(id, parent, depth) AS ( \
             SELECT id, in_reply_to_id, 0 FROM statuses WHERE id = $1 \
             UNION ALL \
             SELECT s.id, s.in_reply_to_id, chain.depth + 1 \
             FROM statuses s JOIN chain ON s.id = chain.parent \
             WHERE chain.depth < $2 \
         ) \
         SELECT id FROM chain ORDER BY depth ASC",
    )
    .bind(status_id)
    .bind(cap as i64)
    .fetch_all(db)
    .await
    .map_err(Into::into)
}

/// The deepest materialized ancestor of `status_id` (`None` when the
/// status row itself does not exist). See [`chain_of`] for the orphan
/// and cap semantics.
pub async fn root_of(db: &PgPool, status_id: i64, cap: u32) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "WITH RECURSIVE chain(id, parent, depth) AS ( \
             SELECT id, in_reply_to_id, 0 FROM statuses WHERE id = $1 \
             UNION ALL \
             SELECT s.id, s.in_reply_to_id, chain.depth + 1 \
             FROM statuses s JOIN chain ON s.id = chain.parent \
             WHERE chain.depth < $2 \
         ) \
         SELECT id FROM chain ORDER BY depth DESC LIMIT 1",
    )
    .bind(status_id)
    .bind(cap as i64)
    .fetch_optional(db)
    .await
    .map_err(Into::into)
}

/// The thread state rendered in a status entity. `following` means a
/// subscription exists, matching the thread-subscription endpoint;
/// `notifying` is its notification flag. Both are false for an
/// anonymous or unsubscribed viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityThreadState {
    pub root_status_id: i64,
    pub following: bool,
    pub notifying: bool,
}

/// Resolve entity thread state for a batch of statuses in two queries:
/// one recursive ancestor walk over `ids`, then one subscription lookup
/// over every materialized ancestor key. The recursive walk is capped
/// like [`chain_of`]; subscriptions still keyed to an orphan ancestor
/// merge into the state with boolean OR until the asynchronous re-key
/// pass catches up.
pub async fn entity_states_for(
    db: &PgPool,
    viewer: Option<i64>,
    ids: &[i64],
    cap: u32,
) -> Result<HashMap<i64, EntityThreadState>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let chain_rows = sqlx::query_as::<_, (i64, Vec<i64>)>(
        "WITH RECURSIVE walk(orig, cur, parent, depth) AS ( \
             SELECT id, id, in_reply_to_id, 0 FROM statuses WHERE id = ANY($1) \
             UNION ALL \
             SELECT w.orig, s.id, s.in_reply_to_id, w.depth + 1 \
             FROM walk w JOIN statuses s ON s.id = w.parent \
             WHERE w.depth < $2 \
         ) \
         SELECT orig, array_agg(cur ORDER BY depth ASC) AS chain \
         FROM walk GROUP BY orig",
    )
    .bind(ids)
    .bind(cap.max(1) as i64)
    .fetch_all(db)
    .await?;
    let chains: HashMap<i64, Vec<i64>> = chain_rows.into_iter().collect();
    let mut subscription_keys: Vec<i64> = chains.values().flatten().copied().collect();
    subscription_keys.sort_unstable();
    subscription_keys.dedup();
    let subscription_rows: Vec<(i64, bool)> = match (viewer, subscription_keys.is_empty()) {
        (Some(viewer), false) => {
            sqlx::query_as(
                "SELECT root_status_id, notify FROM thread_subscriptions \
             WHERE account_id = $1 AND root_status_id = ANY($2)",
            )
            .bind(viewer)
            .bind(&subscription_keys)
            .fetch_all(db)
            .await?
        }
        _ => Vec::new(),
    };
    let subscriptions: HashMap<i64, bool> = subscription_rows.into_iter().collect();
    let mut out = HashMap::with_capacity(chains.len());
    for (status_id, chain) in chains {
        let Some(&root_status_id) = chain.last() else {
            continue;
        };
        let mut following = false;
        let mut notifying = false;
        for key in &chain {
            if let Some(notify) = subscriptions.get(key) {
                following = true;
                notifying |= *notify;
            }
        }
        out.insert(
            status_id,
            EntityThreadState {
                root_status_id,
                following,
                notifying,
            },
        );
    }
    Ok(out)
}

/// The subscription state keyed exactly to `root_status_id`.
pub async fn state(
    db: &PgPool,
    account_id: i64,
    root_status_id: i64,
) -> Result<Option<ThreadSubscription>> {
    let row = sqlx::query(&format!(
        "SELECT {SUBSCRIPTION_COLS} FROM thread_subscriptions \
         WHERE account_id = $1 AND root_status_id = $2"
    ))
    .bind(account_id)
    .bind(root_status_id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_subscription))
}

/// Every subscription keyed to any id in `chain`. Rows are ordered with
/// the canonical chain root first when present, so callers merging
/// duplicates prefer the re-keyed state without special casing.
async fn subscriptions_for_chain(
    db: &PgPool,
    account_id: i64,
    chain: &[i64],
) -> Result<Vec<ThreadSubscription>> {
    if chain.is_empty() {
        return Ok(Vec::new());
    }
    let canonical = chain.last().copied().unwrap_or(0);
    let rows = sqlx::query(&format!(
        "SELECT {SUBSCRIPTION_COLS} FROM thread_subscriptions \
         WHERE account_id = $1 AND root_status_id = ANY($2) \
         ORDER BY CASE WHEN root_status_id = $3 THEN 0 ELSE 1 END, root_status_id DESC"
    ))
    .bind(account_id)
    .bind(chain)
    .bind(canonical)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_subscription).collect())
}

/// The effective state for the thread containing `status_id`. Orphan
/// rows left behind by a partial chain are merged with boolean OR:
/// before re-keying they can represent independent subscriptions made
/// against different incomplete views of the same thread. The canonical
/// root wins as the reported key when it exists.
pub async fn state_for_status(
    db: &PgPool,
    account_id: i64,
    status_id: i64,
    cap: u32,
) -> Result<Option<ThreadSubscription>> {
    let chain = chain_of(db, status_id, cap).await?;
    let rows = subscriptions_for_chain(db, account_id, &chain).await?;
    let mut rows = rows.into_iter();
    let Some(first) = rows.next() else {
        return Ok(None);
    };
    let mut merged = first.clone();
    for row in rows {
        merge_into(&mut merged, &row);
    }
    Ok(Some(merged))
}

/// Resolve `status_id`'s current root and upsert the subscription.
/// Repeating a subscribe updates both flags — the endpoint is also the
/// settings mutation.
pub async fn subscribe(
    db: &PgPool,
    account_id: i64,
    status_id: i64,
    in_timeline: bool,
    notify: bool,
    cap: u32,
) -> Result<Option<ThreadSubscription>> {
    let chain = chain_of(db, status_id, cap).await?;
    let Some(&root) = chain.last() else {
        return Ok(None);
    };
    // Subscribing from inside the thread is also the merge point for
    // stale orphan duplicates: the newest read marker survives on the
    // canonical row, then the duplicate keys disappear. The merge and
    // delete are one transaction so concurrent readers never observe
    // the canonical row and the orphan duplicate as independent state.
    // Fan-out's chain matching already makes this transition invisible.
    let mut tx = db.begin().await?;
    let duplicate_markers: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT last_seen_status_id FROM thread_subscriptions \
         WHERE account_id = $1 AND root_status_id = ANY($2)",
    )
    .bind(account_id)
    .bind(&chain)
    .fetch_all(&mut *tx)
    .await?;
    let last_seen = duplicate_markers.into_iter().flatten().max();
    let row = sqlx::query(&format!(
        "INSERT INTO thread_subscriptions \
             (account_id, root_status_id, in_timeline, notify, last_seen_status_id) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (account_id, root_status_id) DO UPDATE SET \
             in_timeline = EXCLUDED.in_timeline, \
             notify = EXCLUDED.notify, \
             last_seen_status_id = CASE \
                 WHEN thread_subscriptions.last_seen_status_id IS NULL \
                     THEN EXCLUDED.last_seen_status_id \
                 WHEN EXCLUDED.last_seen_status_id IS NULL \
                     THEN thread_subscriptions.last_seen_status_id \
                 ELSE GREATEST( \
                     thread_subscriptions.last_seen_status_id, \
                     EXCLUDED.last_seen_status_id \
                 ) \
             END \
         RETURNING {SUBSCRIPTION_COLS}"
    ))
    .bind(account_id)
    .bind(root)
    .bind(in_timeline)
    .bind(notify)
    .bind(last_seen)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM thread_subscriptions \
         WHERE account_id = $1 AND root_status_id = ANY($2) AND root_status_id <> $3",
    )
    .bind(account_id)
    .bind(&chain)
    .bind(root)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(row_to_subscription(&row)))
}

/// Chain-aware unsubscribe used by the API: a subscription made while
/// the chain was incomplete still disappears when the user unfollows
/// from any status in the same thread, whether or not the re-key pass
/// has run yet.
pub async fn unsubscribe_for_status(
    db: &PgPool,
    account_id: i64,
    status_id: i64,
    cap: u32,
) -> Result<u64> {
    let chain = chain_of(db, status_id, cap).await?;
    if chain.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        "DELETE FROM thread_subscriptions \
         WHERE account_id = $1 AND root_status_id = ANY($2)",
    )
    .bind(account_id)
    .bind(&chain)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// OR-merge `other`'s flags into `sub` — the duplicate-merge contract
/// shared by chain-state reads, per-account dedup and re-key conflicts.
fn merge_into(sub: &mut ThreadSubscription, other: &ThreadSubscription) {
    sub.in_timeline |= other.in_timeline;
    sub.notify |= other.notify;
    sub.last_seen_status_id = sub.last_seen_status_id.max(other.last_seen_status_id);
}

/// Per-account merge of duplicate chain keys. Boolean flags OR together:
/// duplicates should collapse through re-keying, but until they do the
/// safest observable behavior is the union of the rows that matched.
fn merge_by_account(rows: Vec<ThreadSubscription>) -> Vec<ThreadSubscription> {
    let mut merged = HashMap::<i64, ThreadSubscription>::new();
    for row in rows {
        merged
            .entry(row.account_id)
            .and_modify(|existing| merge_into(existing, &row))
            .or_insert(row);
    }
    merged.into_values().collect()
}

/// Fan a reply out to thread subscribers. `status` must already be the
/// non-tombstone, non-direct row validated by `TimelineFanOutJob`.
///
/// Every subscriber is re-checked through the batched
/// [`posts::viewers_who_can_see`] form of `can_see` before either side
/// effect: subscribing to a thread never widens the audience of a
/// followers-only/private-community reply. Timeline
/// insertion and notification are independent flags; notification
/// suppression for blocks, domain blocks and self-interactions is
/// re-checked by the notification pipeline, while `hide_notifications`
/// mutes are checked here before enqueueing.
pub async fn fanout(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    dispatcher: &Dispatcher,
    status: &StatusRow,
    notify_allowed: bool,
    path_cap: u32,
) -> Result<()> {
    // A top-level status is not an update to its own thread. Orphan
    // replies (`in_reply_to_uri` set, no local parent yet) still pass:
    // their self-keyed chain is how early subscriptions survive late
    // parent arrival.
    if status.in_reply_to_id.is_none() && status.in_reply_to_uri.is_none() {
        return Ok(());
    }
    // The common case has no subscriptions at all. Correct chain
    // matching needs the bounded ancestor walk whenever the table is
    // non-empty — checking only the immediate parent would miss the
    // root subscription of a deeper reply.
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM thread_subscriptions)")
        .fetch_one(db)
        .await?
    {
        return Ok(());
    }
    let chain = chain_of(db, status.id, path_cap).await?;
    if chain.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query(
        "SELECT ts.account_id, ts.root_status_id, ts.in_timeline, ts.notify, \
             ts.last_seen_status_id, ts.created_at \
         FROM thread_subscriptions ts \
         JOIN accounts a ON a.id = ts.account_id \
         WHERE ts.root_status_id = ANY($1) AND a.domain IS NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(&chain)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let subscriptions = merge_by_account(rows.iter().map(row_to_subscription).collect());
    let viewers: Vec<i64> = subscriptions.iter().map(|row| row.account_id).collect();
    let visible_viewers = posts::viewers_who_can_see(db, status, &viewers).await?;
    let mut timeline_accounts = Vec::new();
    let mut notify_candidates = Vec::new();
    for subscription in subscriptions {
        let viewer = subscription.account_id;
        if !visible_viewers.contains(&viewer) {
            continue;
        }
        if subscription.in_timeline {
            timeline_accounts.push(viewer);
        }
        if notify_allowed && subscription.notify && viewer != status.account_id {
            notify_candidates.push(viewer);
        }
    }
    // Mutes whose owner chose not to hide notifications must not
    // suppress this alert either; the notification pipeline applies
    // the same shared rule when it materializes the event. Batch the
    // lookup — a popular thread otherwise costs one mute query per
    // subscriber for every reply.
    let muted =
        visibility::notification_muted_viewers(db, &notify_candidates, status.account_id).await?;
    let mut notify_accounts: Vec<i64> = notify_candidates
        .into_iter()
        .filter(|viewer| !muted.contains(viewer))
        .collect();
    timeline_accounts.sort_unstable();
    timeline_accounts.dedup();
    crate::timelines::fanout::add_to_accounts(db, redis, config, status.id, &timeline_accounts)
        .await?;
    notify_accounts.sort_unstable();
    notify_accounts.dedup();
    for account_id in notify_accounts {
        crate::interactions::emit_notification_event_ext(
            db,
            dispatcher,
            "status",
            status.account_id,
            Some(status.id),
            None,
            account_id,
        )
        .await?;
    }
    Ok(())
}

/// Re-key subscriptions in `pivot_id`'s descendant tree after a late
/// parent materialized and relinked part of the chain.
///
/// Each row moves in one transaction: insert the resolved-root copy —
/// merging with a pre-existing canonical subscription by OR, the same
/// duplicate-merge contract as [`state_for_status`] — then delete the
/// orphan-keyed row. A crash between relink and this pass is harmless
/// because fan-out matches every chain id; the next relink or manual
/// call can complete the move.
pub async fn rekey_subscriptions_for_tree(
    db: &PgPool,
    pivot_id: i64,
    path_cap: u32,
) -> Result<usize> {
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS( \
             SELECT 1 FROM thread_subscriptions ts \
             JOIN statuses st ON st.id = ts.root_status_id \
             WHERE st.in_reply_to_id IS NOT NULL \
         )",
    )
    .fetch_one(db)
    .await?
    {
        return Ok(0);
    }
    // Invert the search: start from the movable subscription keys
    // (normally a small table) and walk each parent chain upward until
    // the pivot or the generous descendant-relationship cap. This keeps
    // the cost proportional to subscription keys × 128 rather than the
    // pivot's whole subtree, which a busy expansion would otherwise
    // rescan on every pass. Only keys with a parent link can ever move:
    // `root_of(key)` is `key` itself for a chain top.
    let keys: Vec<i64> = sqlx::query_scalar(
        "WITH RECURSIVE movable_keys(id) AS ( \
             SELECT DISTINCT ts.root_status_id FROM thread_subscriptions ts \
             JOIN statuses st ON st.id = ts.root_status_id \
             WHERE st.in_reply_to_id IS NOT NULL \
         ), chain(key_id, id, parent, depth) AS ( \
             SELECT k.id, st.id, st.in_reply_to_id, 0 \
             FROM movable_keys k JOIN statuses st ON st.id = k.id \
             UNION ALL \
             SELECT chain.key_id, s.id, s.in_reply_to_id, chain.depth + 1 \
             FROM statuses s JOIN chain ON s.id = chain.parent \
             WHERE chain.depth < 128 \
         ) \
         SELECT DISTINCT key_id FROM chain WHERE id = $1",
    )
    .bind(pivot_id)
    .fetch_all(db)
    .await?;
    let mut moved = 0;
    for key in keys {
        let Some(root) = root_of(db, key, path_cap).await? else {
            continue;
        };
        if root == key {
            continue;
        }
        let rows = sqlx::query(&format!(
            "SELECT {SUBSCRIPTION_COLS} FROM thread_subscriptions WHERE root_status_id = $1"
        ))
        .bind(key)
        .fetch_all(db)
        .await?;
        for row in rows.iter().map(row_to_subscription) {
            let mut tx = db.begin().await?;
            sqlx::query(
                "INSERT INTO thread_subscriptions \
                     (account_id, root_status_id, in_timeline, notify, created_at, last_seen_status_id) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (account_id, root_status_id) DO UPDATE SET \
                     in_timeline = thread_subscriptions.in_timeline OR EXCLUDED.in_timeline, \
                     notify = thread_subscriptions.notify OR EXCLUDED.notify, \
                     last_seen_status_id = GREATEST( \
                         thread_subscriptions.last_seen_status_id, \
                         EXCLUDED.last_seen_status_id \
                     )",
            )
            .bind(row.account_id)
            .bind(root)
            .bind(row.in_timeline)
            .bind(row.notify)
            .bind(row.created_at)
            .bind(row.last_seen_status_id)
            .execute(&mut *tx)
            .await?;
            let deleted = sqlx::query(
                "DELETE FROM thread_subscriptions \
                 WHERE account_id = $1 AND root_status_id = $2",
            )
            .bind(row.account_id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            if deleted.rows_affected() > 0 {
                moved += 1;
            }
        }
    }
    Ok(moved)
}
