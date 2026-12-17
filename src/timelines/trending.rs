//! Trending statuses — windowed engagement ranking, Redis-cached.
//!
//! The ranking is viewer-independent: viewer visibility, moderation
//! and content-filter predicates are re-applied when the page is read,
//! so a cached row never widens what a viewer may see. Engagement counts
//! at most one interaction of each kind per account and status — a
//! single author cannot dominate the chart by replying to the same
//! post repeatedly. Private conversation traffic likewise stays out
//! of the public chart.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

use crate::{cache::RedisCache, config::TimelinesConfig, Result};

/// One ranked status row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendingStatus {
    /// The ranked status.
    pub status_id: i64,
    /// Distinct `(account, interaction kind)` pairs in the window.
    pub score: i64,
}

/// Ceiling on the cached ranking — offset pages past it are empty
/// rather than making the cached value unbounded.
pub const TRENDING_RANKING_CEILING: i64 = 1000;

/// Rank public, non-boost, non-reply statuses by engagement rows
/// created since `start`. Sensitive/CW posts and authors who opted out
/// of discovery are not amplified into the public chart.
/// Boosts, quotes and replies are statuses pointing at their target;
/// likes, emoji reactions and poll votes carry their own ledger rows.
/// Downvotes and bookmarks deliberately do not participate: the first
/// is a negative signal, the second a private one.
async fn query(db: &PgPool, start: chrono::DateTime<chrono::Utc>) -> Result<Vec<TrendingStatus>> {
    let rows = sqlx::query(
        "WITH hits AS ( \
             SELECT status_id AS target, account_id AS actor, 'favourite'::text AS kind \
             FROM favourites WHERE created_at >= $1 \
             UNION ALL \
             SELECT status_id, account_id, 'emoji_reaction' \
             FROM emoji_reactions WHERE created_at >= $1 \
             UNION ALL \
             SELECT reblog_of_id, account_id, 'boost' FROM statuses \
             WHERE reblog_of_id IS NOT NULL AND NOT tombstone \
               AND visibility IN ('public', 'unlisted') AND created_at >= $1 \
             UNION ALL \
             SELECT quote_of_id, account_id, 'quote' FROM statuses \
             WHERE quote_of_id IS NOT NULL AND NOT tombstone \
               AND visibility IN ('public', 'unlisted') AND created_at >= $1 \
             UNION ALL \
             SELECT in_reply_to_id, account_id, 'reply' FROM statuses \
             WHERE in_reply_to_id IS NOT NULL AND NOT tombstone \
               AND visibility IN ('public', 'unlisted') AND created_at >= $1 \
             UNION ALL \
             SELECT p.status_id, v.account_id, 'poll_vote' FROM poll_votes v \
             JOIN polls p ON p.id = v.poll_id \
             WHERE v.created_at >= $1 \
         ), engagement AS ( \
             SELECT DISTINCT target, actor, kind FROM hits \
         ) \
         SELECT engagement.target AS status_id, count(*)::bigint AS score \
         FROM engagement \
         JOIN statuses s ON s.id = engagement.target \
         JOIN accounts a ON a.id = s.account_id \
         JOIN accounts actor ON actor.id = engagement.actor \
         WHERE s.visibility = 'public' AND NOT s.tombstone \
           AND s.reblog_of_id IS NULL AND s.in_reply_to_id IS NULL \
           AND NOT s.sensitive AND s.spoiler_text IS NULL \
           AND engagement.actor <> s.account_id \
           AND NOT EXISTS (SELECT 1 FROM domain_blocks idb \
                           WHERE idb.domain = a.domain \
                             AND idb.severity IN ('suspend', 'silence')) \
           AND a.suspended_at IS NULL AND a.deleted_at IS NULL \
           AND a.limited_at IS NULL AND a.discoverable \
           AND actor.suspended_at IS NULL AND actor.deleted_at IS NULL \
           AND actor.limited_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM domain_blocks idb \
                           WHERE idb.domain = actor.domain \
                             AND idb.severity IN ('suspend', 'silence')) \
         GROUP BY engagement.target \
         ORDER BY score DESC, status_id DESC \
         LIMIT $2",
    )
    .bind(start)
    .bind(TRENDING_RANKING_CEILING)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| TrendingStatus {
            status_id: r.get("status_id"),
            score: r.get("score"),
        })
        .collect())
}

/// Cached ranking for a whole-hour window ending now. The cache key
/// deliberately has no timestamp: entries expire after
/// `trends_cache_seconds`, making the ranking a periodically refreshed
/// snapshot rather than a per-request scan. `0` disables caching.
pub async fn trending(
    db: &PgPool,
    cache: &RedisCache,
    config: &TimelinesConfig,
    window_hours: u32,
) -> Result<Vec<TrendingStatus>> {
    let db2 = db.clone();
    let load = move || async move {
        let start = chrono::Utc::now() - chrono::Duration::hours(window_hours as i64);
        query(&db2, start).await
    };
    if config.trends_cache_seconds == 0 {
        return load().await;
    }
    let key = format!("trends:statuses:v1:{window_hours}");
    cache
        .get_or_load(&key, Duration::from_secs(config.trends_cache_seconds), load)
        .await
}
