//! The Redis home-feed index and its writers.
//!
//! Each home feed is a sorted set
//! `{prefix}:timeline:home:v2:{account_id}` whose members are status
//! ids and whose scores are `created_at` epoch microseconds — matching
//! [`query`]'s `(created_at, id)` chronological order, so a remote
//! status materialized long after its `published` time lands at its
//! real position instead of atop the feed. (The `v2` key leaves
//! id-scored `v1` indexes orphaned rather than mixing score domains.)
//! Writers only ever `ZADD`/`ZREM` ids; every read re-validates
//! through [`query`] + [`filter`], so the index can hold stale entries
//! (unfollows, blocks, tombstones) without them leaking into a page —
//! and a Redis outage degrades to plain SQL.

use chrono::{DateTime, Utc};
use redis::{pipe, AsyncCommands};
use serde_json::json;
use sqlx::PgPool;

use crate::{
    cache::Redis,
    config::TimelinesConfig,
    http::paginate::Page,
    jobs::{Dispatcher, JobKind},
    posts::StatusRow,
    Result,
};

use super::{
    filter::{Bind, Filters},
    query,
    scope::TimelineScope,
};

/// `{prefix}:timeline:home:v2:{account_id}`.
pub fn home_key(redis: &Redis, account_id: i64) -> String {
    redis.key(&format!("timeline:home:v2:{account_id}"))
}

/// The ZSET score for a status: `created_at` in epoch microseconds —
/// exact in an `f64` until ~2255. Equal scores order by member, an
/// approximation of the SQL `(created_at, id)` tiebreak.
fn score(created_at: DateTime<Utc>) -> f64 {
    created_at.timestamp_micros() as f64
}

/// Enqueue a `TimelineFanOut` for one status — best-effort by
/// contract: the status row is already durable, so an enqueue failure
/// is a warn, never a request error.
pub async fn enqueue(dispatcher: &Dispatcher, status_id: i64) {
    enqueue_with_thread_notify(dispatcher, status_id, true).await;
}

/// [`enqueue`] with explicit thread-notification provenance. Fetched
/// or backfilled objects pass `false`: their replies may still enter
/// subscribed home indexes, but they must not notify for old content.
pub async fn enqueue_with_thread_notify(
    dispatcher: &Dispatcher,
    status_id: i64,
    thread_notify: bool,
) {
    if let Err(e) = dispatcher
        .enqueue(
            JobKind::TimelineFanOut,
            json!({ "status_id": status_id, "thread_notify": thread_notify }),
        )
        .await
    {
        tracing::warn!(status_id, error = %e, "timeline fan-out enqueue failed");
    }
}

/// Enqueue a follow backfill — `follower`'s home index gets
/// `followee`'s recent statuses. Used on follow create and on an
/// inbound `Accept` settling a remote follow.
pub async fn enqueue_backfill(dispatcher: &Dispatcher, follower: i64, followee: i64) {
    enqueue_backfill_inner(dispatcher, follower, followee, None).await;
}

/// Delayed variant of [`enqueue_backfill`] — the `Accept` hook must
/// let pubby's own dispatch land the `follows` row first.
pub async fn enqueue_backfill_delayed(
    dispatcher: &Dispatcher,
    follower: i64,
    followee: i64,
    delay: std::time::Duration,
) {
    enqueue_backfill_inner(dispatcher, follower, followee, Some(delay)).await;
}

async fn enqueue_backfill_inner(
    dispatcher: &Dispatcher,
    follower: i64,
    followee: i64,
    delay: Option<std::time::Duration>,
) {
    let payload = json!({ "backfill_for": follower, "of": followee });
    let outcome = match delay {
        Some(delay) => {
            dispatcher
                .enqueue_delayed(JobKind::TimelineFanOut, payload, delay)
                .await
        }
        None => dispatcher.enqueue(JobKind::TimelineFanOut, payload).await,
    };
    if let Err(e) = outcome {
        tracing::warn!(follower, followee, error = %e, "timeline backfill enqueue failed");
    }
}

/// The author's local followers, batched. A *local* author leads the
/// list — their own home feed includes their own posts. Remote authors
/// head no home index (nobody reads `timeline:home` for a remote
/// account), so they only contribute their local followers' indexes.
async fn local_follower_ids(db: &PgPool, author_id: i64, batch_size: i64) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = $1 AND domain IS NULL)",
    )
    .bind(author_id)
    .fetch_one(db)
    .await?
    {
        ids.push(author_id);
    }
    let mut after = 0i64;
    loop {
        let batch: Vec<i64> = sqlx::query_scalar(
            "SELECT f.account_id FROM follows f \
             JOIN accounts a ON a.id = f.account_id \
             WHERE f.target_account_id = $1 AND a.domain IS NULL \
               AND NOT f.collection_only \
               AND f.account_id > $2 \
             ORDER BY f.account_id LIMIT $3",
        )
        .bind(author_id)
        .bind(after)
        .bind(batch_size)
        .fetch_all(db)
        .await?;
        match batch.last() {
            Some(last) => {
                after = *last;
                ids.extend(batch);
            }
            None => break,
        }
    }
    Ok(ids)
}

/// Local followers of the verified group associated with a status,
/// batched like author followers. One group row is supported per
/// status; an absent/unverified/audience-only row yields nobody. This
/// helper is strictly the community-audience branch — author-scoped
/// rows never expand through it.
async fn local_group_follower_ids(
    db: &PgPool,
    status_id: i64,
    batch_size: i64,
) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    let mut after = 0i64;
    loop {
        let batch: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT fl.account_id FROM status_groups sg
             JOIN statuses s ON s.id = sg.status_id
             JOIN follows fl ON fl.target_account_id = sg.group_id
             JOIN accounts a ON a.id = fl.account_id
             JOIN accounts ga ON ga.id = sg.group_id
               AND ga.deleted_at IS NULL AND ga.suspended_at IS NULL
             WHERE sg.status_id = $1 AND a.domain IS NULL
               AND NOT fl.collection_only
               AND sg.source IN ('local','announce')
               AND (s.visibility IN ('public','unlisted')
                    OR (s.visibility IN ('followers_only','private')
                        AND sg.followers_addressed
                        AND sg.audience_scope IN ('community','combined'))
                    OR (s.visibility = 'local' AND sg.audience_scope = 'community'))
               AND fl.account_id > $2
             ORDER BY fl.account_id LIMIT $3",
        )
        .bind(status_id)
        .bind(after)
        .bind(batch_size)
        .fetch_all(db)
        .await?;
        match batch.last() {
            Some(last) => {
                after = *last;
                ids.extend(batch);
            }
            None => break,
        }
    }
    Ok(ids)
}

/// The fan-out writer: `ZADD` the status into every local follower's
/// home index plus the index of each tag follower (epic 20 — followed
/// hashtags land in home), trimming each to `home_max_entries`.
/// Idempotent — re-adding a member is a no-op. Tag-follower ZADDs are
/// bounded by `fanout_batch_size`; readers beyond the batch see the
/// post through the SQL top-up instead.
pub async fn add(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    status_id: i64,
    author_id: i64,
) -> Result<()> {
    let mut followers = local_follower_ids(db, author_id, config.fanout_batch_size as i64).await?;
    let audience: Option<(String, Option<String>)> = sqlx::query(
        "SELECT s.visibility, sg.audience_scope FROM statuses s
         LEFT JOIN status_groups sg ON sg.status_id = s.id
         WHERE s.id = $1",
    )
    .bind(status_id)
    .fetch_optional(db)
    .await?
    .map(|row| {
        use sqlx::Row;
        (row.get("visibility"), row.get("audience_scope"))
    });
    if let Some((visibility, scope)) = &audience {
        let community_only = scope.as_deref() == Some("community");
        if matches!(visibility.as_str(), "followers_only" | "private" | "local") && community_only {
            // Community-scoped posts do not fan out to the author's
            // followers as such. Overlapping author+community followers
            // return through the group expansion below.
            followers.clear();
        }
    }
    // Epic-20 tag followers: local accounts following any tag on this
    // status. Bounded — a viral tag never blows the job up.
    let tag_followers: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT tf.account_id FROM status_tags st \
         JOIN statuses s ON s.id = st.status_id \
         JOIN tag_follows tf ON tf.tag_id = st.tag_id \
         JOIN accounts a ON a.id = tf.account_id \
         WHERE st.status_id = $1 AND a.domain IS NULL \
           AND s.visibility = 'public' LIMIT $2",
    )
    .bind(status_id)
    .bind(config.fanout_batch_size as i64)
    .fetch_all(db)
    .await?;
    followers.extend(tag_followers);
    // Verified group posts reach the group's local followers even when
    // they do not follow the author. Bare `audience` claims never fan
    // out; private-community posts qualify only when their stored
    // addressing really named the group followers collection.
    let group_followers =
        local_group_follower_ids(db, status_id, config.fanout_batch_size as i64).await?;
    followers.extend(group_followers);
    add_to_accounts(db, redis, config, status_id, &followers).await
}

/// `ZADD` one status into the home indexes of `account_ids`, sharing
/// [`add`]'s score, batching and trim semantics. Thread subscriptions
/// use this after their own per-viewer visibility check; callers pass
/// local account ids only. Ids are deduplicated here so overlapping
/// subscription/group/author paths never do duplicate Redis work.
pub(crate) async fn add_to_accounts(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    status_id: i64,
    account_ids: &[i64],
) -> Result<()> {
    if account_ids.is_empty() {
        return Ok(());
    }
    let Some(created_at) =
        sqlx::query_scalar::<_, DateTime<Utc>>("SELECT created_at FROM statuses WHERE id = $1")
            .bind(status_id)
            .fetch_optional(db)
            .await?
    else {
        return Ok(());
    };
    let mut account_ids = account_ids.to_vec();
    account_ids.sort_unstable();
    account_ids.dedup();
    let score = score(created_at);
    let mut conn = redis.conn().await?;
    let trim_stop = -(config.home_max_entries.max(1) as isize) - 1;
    for chunk in account_ids.chunks(config.fanout_batch_size.max(1) as usize) {
        let mut pipe = pipe();
        for account_id in chunk {
            let key = home_key(redis, *account_id);
            pipe.zadd(key.clone(), status_id, score)
                .zremrangebyrank(key, 0, trim_stop)
                .ignore();
        }
        pipe.query_async::<()>(&mut *conn).await?;
    }
    Ok(())
}

/// `ZREM` one status out of every feed the author's followers own —
/// deletes and unboosts. Best-effort hygiene: the read path's
/// tombstone predicate is the real guarantee.
pub async fn remove(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    status_id: i64,
    author_id: i64,
) -> Result<()> {
    let followers = local_follower_ids(db, author_id, config.fanout_batch_size as i64).await?;
    let mut conn = redis.conn().await?;
    for chunk in followers.chunks(config.fanout_batch_size.max(1) as usize) {
        let mut pipe = pipe();
        for follower in chunk {
            pipe.zrem(home_key(redis, *follower), status_id).ignore();
        }
        pipe.query_async::<()>(&mut *conn).await?;
    }
    Ok(())
}

/// Best-effort wrapper for the delete call sites — a failed `ZREM`
/// must not abort a delete already committed.
pub async fn remove_quiet(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    status_id: i64,
    author_id: i64,
) {
    if let Err(e) = remove(db, redis, config, status_id, author_id).await {
        tracing::warn!(status_id, error = %e, "timeline index removal failed");
    }
}

/// Backfill `follower`'s home index with `followee`'s recent
/// statuses — bounded by `home_max_entries`, honoring the current
/// `show_reblogs` flag. `direct` statuses never backfill.
pub async fn backfill(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    follower_id: i64,
    followee_id: i64,
) -> Result<()> {
    // Only local accounts own a home index — guard here too so a
    // call site that forgets the locality check can't create indexes
    // for remote accounts.
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = $1 AND domain IS NULL)",
    )
    .bind(follower_id)
    .fetch_one(db)
    .await?
    {
        return Ok(());
    }
    let collection_only: bool = sqlx::query_scalar(
        "SELECT COALESCE((SELECT collection_only FROM follows \
         WHERE account_id = $1 AND target_account_id = $2), false)",
    )
    .bind(follower_id)
    .bind(followee_id)
    .fetch_one(db)
    .await?;
    if collection_only {
        return Ok(());
    }
    let show_reblogs: bool = sqlx::query_scalar(
        "SELECT COALESCE((SELECT show_reblogs FROM follows \
         WHERE account_id = $1 AND target_account_id = $2), true)",
    )
    .bind(follower_id)
    .bind(followee_id)
    .fetch_one(db)
    .await?;
    let rows: Vec<(i64, DateTime<Utc>)> = sqlx::query_as(&format!(
        "SELECT s.id, s.created_at FROM statuses s \
         WHERE s.account_id = $1 AND NOT s.tombstone \
           AND s.visibility <> 'direct' {} \
         ORDER BY s.created_at DESC, s.id DESC LIMIT $2",
        if show_reblogs {
            ""
        } else {
            "AND s.reblog_of_id IS NULL"
        }
    ))
    .bind(followee_id)
    .bind(config.home_max_entries as i64)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let key = home_key(redis, follower_id);
    let mut conn = redis.conn().await?;
    let mut pipe = pipe();
    for (id, created_at) in &rows {
        pipe.zadd(key.clone(), *id, score(*created_at)).ignore();
    }
    pipe.zremrangebyrank(key, 0, -(config.home_max_entries.max(1) as isize) - 1)
        .ignore();
    pipe.query_async::<()>(&mut *conn).await?;
    Ok(())
}

/// The `(max, min)` score bounds for `ZREVRANGEBYSCORE` /
/// `ZRANGEBYSCORE` — `(` makes the cursor exclusive. Cursor ids map to
/// their `created_at` score; a vanished cursor row produces an empty
/// window — the same end-of-pages answer [`query::fetch`] gives.
async fn score_window(db: &PgPool, page: &Page) -> Result<(String, String)> {
    async fn cursor_score(db: &PgPool, id: i64) -> Result<Option<f64>> {
        let created_at =
            sqlx::query_scalar::<_, DateTime<Utc>>("SELECT created_at FROM statuses WHERE id = $1")
                .bind(id)
                .fetch_optional(db)
                .await?;
        Ok(created_at.map(score))
    }
    let max = match page.max_id {
        Some(id) => match cursor_score(db, id).await? {
            Some(s) => format!("({s}"),
            None => "-inf".to_string(),
        },
        None => "+inf".to_string(),
    };
    let min = match page.since_id {
        Some(id) => match cursor_score(db, id).await? {
            Some(s) => format!("({s}"),
            None => "+inf".to_string(),
        },
        None => "-inf".to_string(),
    };
    Ok((max, min))
}

/// Read a home page: ZSET window → SQL re-validation → SQL top-up.
///
/// The index answers the common case (recent first page); a
/// shortfall, missing key or Redis error falls back to
/// [`query::fetch`], which evaluates the identical predicate over
/// Postgres. A short page can mean evicted or never-fanned entries —
/// topping up from SQL keeps the page contract intact. The index is
/// opportunistic, not a completeness proof: entries whose fan-out
/// never ran (failed enqueue, follows that predate the index) are
/// absent until the next rebuild, which only triggers on a *missing*
/// key — an existing key with an empty window is left alone.
pub async fn read_home(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    filters: &Filters,
    page: &Page,
) -> Result<Vec<StatusRow>> {
    let Some(viewer) = filters.viewer else {
        return Ok(Vec::new());
    };
    let scope = TimelineScope::Home;

    let (ids, key_exists): (Vec<i64>, bool) = {
        let windowed = async {
            let (max, min) = score_window(db, page).await?;
            let mut conn = redis.conn().await?;
            let key = home_key(redis, viewer);
            // Over-read the window: members that fail SQL re-validation
            // (unfollows, blocks, tombstones) would otherwise force the
            // expensive fallback on every sparse page. 3x the page is a
            // bounded slack — excess candidates are dropped below.
            let read_n = page.limit.saturating_mul(3) as isize;
            let ids: Vec<i64> = if page.since_id.is_some() {
                // Newest-N-above-cursor, like the SQL ASC path.
                // `ZRANGEBYSCORE` takes (min, max) — the window
                // tuple returns (max, min), so the order flips.
                let mut asc: Vec<i64> = conn
                    .zrangebyscore_limit(&key, &min[..], &max[..], 0, read_n)
                    .await?;
                asc.reverse();
                asc
            } else {
                conn.zrevrangebyscore_limit(&key, &max[..], &min[..], 0, read_n)
                    .await?
            };
            // Only bother with EXISTS on a miss — a hit implies it.
            let exists = ids.is_empty() && conn.exists(&key).await?;
            Ok::<_, crate::Error>((ids, exists))
        }
        .await;
        match windowed {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "home index read failed; SQL fallback");
                return query::fetch(db, &scope, filters, page).await;
            }
        }
    };
    if ids.is_empty() {
        let rows = query::fetch(db, &scope, filters, page).await?;
        if !key_exists {
            // A missing key is a cold index — rebuild so the next
            // read hits. An existing-but-empty window is just a
            // sparse or exhausted page; SQL already answered it.
            // The index must be filter-free — read-time filters
            // like `hidden_languages` don't belong in it.
            if let Err(e) = repopulate(db, redis, config, viewer, filters.thread_path_max).await {
                tracing::debug!(error = %e, "home index repopulate failed");
            }
        }
        return Ok(rows);
    }
    let mut rows = query::fetch_by_ids(db, &scope, filters, &ids).await?;
    if rows.len() as i64 >= page.limit {
        let keep = page.limit as usize;
        // The over-read's slack sits past the page: descending reads
        // keep the head (nearest below `max_id`); `since_id` reads
        // pulled the window bottom-up and reversed, so the members
        // nearest the cursor are the tail — the head is read-ahead.
        let rows = if page.since_id.is_some() {
            rows.split_off(rows.len() - keep)
        } else {
            rows.into_iter().take(keep).collect()
        };
        return Ok(rows);
    }
    query::fetch(db, &scope, filters, page).await
}

/// Remove `viewer`'s home-index members matching `pred` — a
/// `statuses s` WHERE fragment bound at `$2` (e.g.
/// `"s.account_id = $2"`, `"s.account_id = ANY($2)"`). Only index
/// members are probed (bounded by `home_max_entries`), so the
/// intersect is cheap. Best-effort hygiene like [`remove`]: the
/// read-time predicate stays the guarantee — unmerge just keeps the
/// window full enough to skip the SQL fallback.
/// `pred` is trusted input (never user text).
async fn unmerge(
    db: &PgPool,
    redis: &Redis,
    viewer: i64,
    pred_sql: &str,
    binds: &[Bind],
) -> Result<()> {
    let key = home_key(redis, viewer);
    let mut conn = redis.conn().await?;
    let members: Vec<i64> = conn.zrange(&key, 0, -1).await?;
    if members.is_empty() {
        return Ok(());
    }
    let sql = format!("SELECT s.id FROM statuses s WHERE s.id = ANY($1) AND {pred_sql}");
    let mut q = sqlx::query_scalar::<_, i64>(&sql).bind(&members);
    for b in binds {
        q = match b {
            Bind::I64(v) => q.bind(*v),
            Bind::I64s(v) => q.bind(v.clone()),
            Bind::Text(v) => q.bind(v.clone()),
            Bind::Texts(v) => q.bind(v.clone()),
        };
    }
    let ids: Vec<i64> = q.fetch_all(db).await?;
    if ids.is_empty() {
        return Ok(());
    }
    pipe().zrem(key, ids).query_async::<()>(&mut *conn).await?;
    Ok(())
}

/// `viewer` no longer sees `author`'s statuses — unfollow, block or
/// mute. Best-effort; failures log and move on.
pub async fn unmerge_author(db: &PgPool, redis: &Redis, viewer: i64, author: i64) {
    if let Err(e) = unmerge(db, redis, viewer, "s.account_id = $2", &[Bind::I64(author)]).await {
        tracing::warn!(viewer, author, error = %e, "home index unmerge failed");
    }
}

/// `author`'s boosts only — `follows.show_reblogs` turned off.
pub async fn unmerge_author_boosts(db: &PgPool, redis: &Redis, viewer: i64, author: i64) {
    if let Err(e) = unmerge(
        db,
        redis,
        viewer,
        "s.account_id = $2 AND s.reblog_of_id IS NOT NULL",
        &[Bind::I64(author)],
    )
    .await
    {
        tracing::warn!(viewer, author, error = %e, "home index boost unmerge failed");
    }
}

/// Every author on `domain` — viewer-level `account_domain_blocks`.
pub async fn unmerge_domain(db: &PgPool, redis: &Redis, viewer: i64, domain: &str) {
    if let Err(e) = unmerge(
        db,
        redis,
        viewer,
        "s.account_id = ANY(SELECT id FROM accounts WHERE domain = $2)",
        &[Bind::Text(domain.to_string())],
    )
    .await
    {
        tracing::warn!(viewer, domain, error = %e, "home index domain unmerge failed");
    }
}

/// Rebuild `viewer`'s index from the newest `rebuild_page_size`
/// home-feed ids — language/visibility filters excluded on purpose
/// (see [`read_home`]).
async fn repopulate(
    db: &PgPool,
    redis: &Redis,
    config: &TimelinesConfig,
    viewer: i64,
    thread_path_max: u32,
) -> Result<()> {
    let filters = Filters {
        viewer: Some(viewer),
        thread_path_max,
        ..Default::default()
    };
    let page = Page {
        max_id: None,
        since_id: None,
        limit: config.rebuild_page_size as i64,
    };
    let rows = query::fetch(db, &TimelineScope::Home, &filters, &page).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let key = home_key(redis, viewer);
    let mut conn = redis.conn().await?;
    let mut pipe = pipe();
    for row in &rows {
        pipe.zadd(key.clone(), row.id, score(row.created_at))
            .ignore();
    }
    pipe.zremrangebyrank(key, 0, -(config.home_max_entries.max(1) as isize) - 1)
        .ignore();
    pipe.query_async::<()>(&mut *conn).await?;
    Ok(())
}

/// The index's members newest-first — used by tests and diagnostics.
#[allow(dead_code)]
pub async fn index_ids(redis: &Redis, account_id: i64) -> Result<Vec<i64>> {
    let mut conn = redis.conn().await?;
    Ok(conn
        .zrevrange::<_, Vec<i64>>(home_key(redis, account_id), 0, -1)
        .await?)
}
