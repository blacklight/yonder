//! Retroactive auto-delete: the daily sweep and the deletion-time
//! keep-rule re-check.
//!
//! `users.scheduled_deletion_days` stamps *new* posts at creation time
//! (epic 12); this module extends the same setting to posts that
//! already exist. The sweep stamps every eligible old post of an
//! opted-in local user into `statuses.scheduled_deletion_at`, and the
//! existing hourly `StatusDeletion` pipeline drains the stamps —
//! mass deletion stays batched, paced and federated through
//! [`super::create::tombstone`] instead of running in the request path.
//!
//! The stamp doubles as the auto-delete origin marker (only the
//! posting pipeline and this sweep write it), so the per-status
//! handler can re-check the keep rules against the *current* settings
//! right before the irreversible tombstone ([`should_skip`]): a post
//! that became exempt between stamp and delete — new interactions, a
//! pin, a raised age, a disabled setting — is skipped and its stamp
//! cleared instead. The sweep's `WHERE` and the re-check may briefly
//! disagree; the re-check wins.

use chrono::Utc;
use serde_json::Value;
use sqlx::PgPool;

use crate::jobs::{JobContext, JobHandler};
use crate::Result;

use super::StatusRow;

/// Stamps per sweep run — a cap so one giant backlog cannot hog the
/// cleanup queue; the hourly pipeline drains at its own pace anyway.
const SWEEP_CAP: i64 = 10_000;

/// Candidates examined per stamping statement — id-cursored batches
/// keep each UPDATE's lock footprint and plan small.
const BATCH: i64 = 500;

/// `JobKind::AutoDeletePostsSweep` — `{}` stamps every eligible old
/// post of local users with `scheduled_deletion_days > 0` into the
/// scheduled-deletion pipeline (`content.auto_delete_sweep_schedule`).
pub struct AutoDeletePostsSweepJob;

/// The opted-in local accounts: not deleted, not suspended, age
/// setting above zero. Thresholds ride along so each batch evaluates
/// the keep rules against the settings snapshot it was stamped with —
/// the per-status re-check covers anything that changed since.
async fn opted_in_users(db: &PgPool) -> Result<Vec<(i64, i32, Option<i32>, Option<i32>)>> {
    let rows = sqlx::query_as(
        "SELECT u.account_id, u.scheduled_deletion_days, \
                u.auto_delete_min_favourites, u.auto_delete_min_reblogs \
         FROM users u JOIN accounts a ON a.id = u.account_id \
         WHERE a.domain IS NULL AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
           AND u.scheduled_deletion_days > 0",
    )
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// One id-cursored stamping batch: marks every eligible old post as
/// due at `created_at + days` — already in the past for eligible rows,
/// so the hourly sweep drains a fresh backlog oldest-first. The
/// keep-anchor subqueries mirror `cleanup.rs`'s eligibility shape
/// (per-column `EXISTS` so each maps to its own index). A stamp is
/// refreshed when it is still in the future (the age setting was
/// lowered); a *due* stamp is left alone — that row is already queued
/// for deletion and re-stamping it would only delay it.
async fn stamp_batch(
    db: &PgPool,
    account_id: i64,
    days: i32,
    min_favourites: Option<i32>,
    min_reblogs: Option<i32>,
    after: i64,
    limit: i64,
) -> Result<Vec<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "WITH candidates AS ( \
             SELECT s.id FROM statuses s \
             WHERE s.account_id = $1 AND s.id > $6 AND s.local AND NOT s.tombstone \
               AND s.reblog_of_id IS NULL AND s.visibility <> 'direct' \
               AND s.created_at < now() - ($2::int * interval '1 day') \
               AND (s.scheduled_deletion_at IS NULL OR s.scheduled_deletion_at > now()) \
               AND s.object_type IS DISTINCT FROM 'Article' \
               AND NOT EXISTS (SELECT 1 FROM status_pins p WHERE p.status_id = s.id) \
               AND NOT EXISTS (SELECT 1 FROM bookmarks b \
                               JOIN accounts la ON la.id = b.account_id AND la.domain IS NULL \
                               WHERE b.status_id = s.id) \
               AND NOT EXISTS (SELECT 1 FROM collection_items ci \
                               JOIN collections c ON c.id = ci.collection_id \
                               JOIN accounts la ON la.id = c.account_id AND la.domain IS NULL \
                               WHERE ci.status_id = s.id) \
               AND NOT EXISTS (SELECT 1 FROM remote_collection_items rci \
                               JOIN collection_follows cf ON cf.remote_collection_id = rci.remote_collection_id \
                               JOIN accounts la ON la.id = cf.account_id AND la.domain IS NULL \
                               WHERE rci.status_id = s.id) \
               AND ($3::int IS NULL OR s.favourites_count < $3) \
               AND ($4::int IS NULL OR s.reblogs_count < $4) \
             ORDER BY s.id LIMIT $5 \
         ) \
         UPDATE statuses s \
         SET scheduled_deletion_at = s.created_at + ($2::int * interval '1 day') \
         FROM candidates c WHERE s.id = c.id \
         RETURNING s.id",
    )
    .bind(account_id)
    .bind(days)
    .bind(min_favourites)
    .bind(min_reblogs)
    .bind(limit)
    .bind(after)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

#[async_trait::async_trait]
impl JobHandler for AutoDeletePostsSweepJob {
    async fn run(&self, ctx: &JobContext, _payload: &Value) -> Result<()> {
        let mut total = 0i64;
        for (account_id, days, min_favourites, min_reblogs) in opted_in_users(&ctx.db).await? {
            if total >= SWEEP_CAP {
                break;
            }
            let mut after = 0i64;
            loop {
                // The cap can land mid-user — a zero limit would fetch
                // an empty batch forever, so break before querying.
                let limit = BATCH.min(SWEEP_CAP - total);
                if limit <= 0 {
                    break;
                }
                let ids = stamp_batch(
                    &ctx.db,
                    account_id,
                    days,
                    min_favourites,
                    min_reblogs,
                    after,
                    limit,
                )
                .await?;
                let batch = ids.len() as i64;
                if let Some(&max) = ids.last() {
                    after = max;
                }
                total += batch;
                if batch < limit {
                    break;
                }
            }
        }
        if total > 0 {
            tracing::info!(stamped = total, "auto-delete sweep stamped old posts");
        }
        Ok(())
    }
}

/// The deletion-time re-check for one stamped status: `true` when the
/// post must be kept under the author's *current* settings — setting
/// disabled, not yet old enough, missing author row, or any keep rule
/// (pin, local bookmark, local collection, followed remote collection,
/// Article, either interaction threshold). The caller clears the
/// stamp and skips the tombstone.
pub async fn should_skip(db: &PgPool, status: &StatusRow) -> Result<bool> {
    // A missing author row (account deleted mid-flight) is skip+clear,
    // not a job error — the AccountDeletion purge owns those rows.
    let Some((days, min_favourites, min_reblogs)) =
        sqlx::query_as::<_, (Option<i32>, Option<i32>, Option<i32>)>(
            "SELECT u.scheduled_deletion_days, u.auto_delete_min_favourites, \
                u.auto_delete_min_reblogs \
         FROM users u WHERE u.account_id = $1",
        )
        .bind(status.account_id)
        .fetch_optional(db)
        .await?
    else {
        return Ok(true);
    };
    let Some(days) = days.filter(|d| *d > 0) else {
        return Ok(true);
    };
    if status.created_at >= Utc::now() - chrono::Duration::days(days as i64) {
        return Ok(true);
    }
    // Same keep anchors as the sweep, evaluated per status. Pins are
    // author-scoped by construction (`status_pins` rows are created by
    // the pin endpoint for the owning account); saves and collections
    // protect the post when *any* local account holds it.
    let (pinned, bookmarked, collected, followed_collection) = sqlx::query_as::<
        _,
        (bool, bool, bool, bool),
    >(
        "SELECT \
             EXISTS (SELECT 1 FROM status_pins p WHERE p.status_id = $1), \
             EXISTS (SELECT 1 FROM bookmarks b \
                     JOIN accounts la ON la.id = b.account_id AND la.domain IS NULL \
                     WHERE b.status_id = $1), \
             EXISTS (SELECT 1 FROM collection_items ci \
                     JOIN collections c ON c.id = ci.collection_id \
                     JOIN accounts la ON la.id = c.account_id AND la.domain IS NULL \
                     WHERE ci.status_id = $1), \
             EXISTS (SELECT 1 FROM remote_collection_items rci \
                     JOIN collection_follows cf ON cf.remote_collection_id = rci.remote_collection_id \
                     JOIN accounts la ON la.id = cf.account_id AND la.domain IS NULL \
                     WHERE rci.status_id = $1)",
    )
    .bind(status.id)
    .fetch_one(db)
    .await?;
    if pinned || bookmarked || collected || followed_collection {
        return Ok(true);
    }
    // NULL object types are non-Articles (pre-0055 rows), same as the
    // sweep's `IS DISTINCT FROM`.
    if status.object_type.as_deref() == Some("Article") {
        return Ok(true);
    }
    // Threshold met keeps the post (`>=`); NULL = no threshold.
    if min_favourites.is_some_and(|t| status.favourites_count >= t) {
        return Ok(true);
    }
    if min_reblogs.is_some_and(|t| status.reblogs_count >= t) {
        return Ok(true);
    }
    Ok(false)
}

/// Drop a status's auto-delete stamp — the skip path of the
/// deletion-time re-check, so the hourly sweep stops re-picking the
/// row.
pub async fn clear_stamp(db: &PgPool, status_id: i64) -> Result<()> {
    sqlx::query("UPDATE statuses SET scheduled_deletion_at = NULL WHERE id = $1")
        .bind(status_id)
        .execute(db)
        .await?;
    Ok(())
}
