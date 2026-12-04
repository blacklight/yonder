//! Favourites — `favourites` rows, `favourites_count`, outbound
//! `Like`/`Undo(Like)` for remote targets.

use sqlx::Row;

use crate::{
    http::middleware::auth::AuthContext,
    posts::{self, PostContext, StatusRow},
    social::visibility::{BLOCKS_EXCLUSION, DOMAIN_BLOCKS_EXCLUSION, VISIBLE},
    Error, Result,
};

use super::{emit_notification_event, load_visible, vote};

/// `POST /api/v1/statuses/{id}/favourite`. Idempotent — a repeat
/// favourite returns the current entity.
pub async fn favourite(ctx: &PostContext, auth: &AuthContext, status_id: i64) -> Result<StatusRow> {
    let status = load_visible(ctx, status_id, Some(auth.account_id)).await?;
    let group = vote::vote_group(&ctx.db, &status).await?;
    let threadiverse = group.is_some();
    let federates = vote::federates_vote(status.local, group.as_ref());
    let mut tx = ctx.db.begin().await?;
    vote::lock_pair(&mut tx, auth.account_id, status.id).await?;
    let inserted = sqlx::query(
        "INSERT INTO favourites (account_id, status_id) VALUES ($1,$2) \
         ON CONFLICT (account_id, status_id) DO NOTHING",
    )
    .bind(auth.account_id)
    .bind(status.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let mut switched_downvote_uri = None;
    let mut outgoing_vote_uri = None;
    if inserted > 0 {
        sqlx::query("UPDATE statuses SET favourites_count = favourites_count + 1 WHERE id = $1")
            .bind(status.id)
            .execute(&mut *tx)
            .await?;
        vote::adjust_display_counts(&mut tx, status.id, 1, 0).await?;
        if threadiverse {
            let removed_downvote = sqlx::query(
                "DELETE FROM downvotes WHERE account_id=$1 AND status_id=$2 RETURNING activity_uri",
            )
            .bind(auth.account_id)
            .bind(status.id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = removed_downvote {
                switched_downvote_uri = row.get::<Option<String>, _>("activity_uri");
                sqlx::query(
                    "UPDATE statuses SET downvotes_count = GREATEST(downvotes_count - 1, 0) WHERE id=$1",
                )
                .bind(status.id)
                .execute(&mut *tx)
                .await?;
                vote::adjust_display_counts(&mut tx, status.id, 0, -1).await?;
            }
        }
        if federates {
            let activity_uri = vote::mint_activity_uri(ctx, auth.account_id).await?;
            sqlx::query(
                "UPDATE favourites SET activity_uri=$3 WHERE account_id=$1 AND status_id=$2",
            )
            .bind(auth.account_id)
            .bind(status.id)
            .bind(&activity_uri)
            .execute(&mut *tx)
            .await?;
            outgoing_vote_uri = Some(activity_uri);
        }
    }
    tx.commit().await?;

    // Publish only on a new row — replayed favourites don't mint a
    // second Like activity (matches the boost service's replay). The
    // replacement-vote implementations receive only the new Like; the
    // switch's Undo goes only to recipients that do not replace votes.
    if let (Some(ap), Some(activity_uri)) = (&ctx.ap, outgoing_vote_uri.as_deref()) {
        if let Err(e) = vote::publish_vote(
            ctx,
            ap,
            auth.account_id,
            &status,
            vote::VoteKind::Up,
            activity_uri,
        )
        .await
        {
            tracing::error!(status_id = status.id, error = %e, "AP Like publish failed")
        }
        if let Some(activity_uri) = switched_downvote_uri {
            if let Err(e) = vote::publish_undo_vote(
                ctx,
                ap,
                auth.account_id,
                &status,
                vote::VoteKind::Down,
                &activity_uri,
                true,
            )
            .await
            {
                tracing::error!(status_id = status.id, error = %e, "selective AP Undo(Dislike) publish failed");
            }
        }
    }
    if inserted > 0 {
        emit_notification_event(
            &ctx.db,
            &ctx.dispatcher,
            "favourite",
            auth.account_id,
            Some(status.id),
            status.account_id,
        )
        .await;
        // Liking a webmention-materialized reply backfeeds a
        // `like-of` mention to the source site.
        crate::webmentions::outgoing::enqueue_like(ctx, &status, auth.account_id).await;
    }
    posts::load(&ctx.db, status.id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after favourite".into()))
}

/// `POST /api/v1/statuses/{id}/unfavourite`. Idempotent — returns the
/// entity even when nothing was favourited.
pub async fn unfavourite(
    ctx: &PostContext,
    auth: &AuthContext,
    status_id: i64,
) -> Result<StatusRow> {
    let status = load_visible(ctx, status_id, Some(auth.account_id)).await?;
    let group = vote::vote_group(&ctx.db, &status).await?;
    let federates = vote::federates_vote(status.local, group.as_ref());
    let mut tx = ctx.db.begin().await?;
    let removed = sqlx::query(
        "DELETE FROM favourites WHERE account_id = $1 AND status_id = $2 \
         RETURNING activity_uri",
    )
    .bind(auth.account_id)
    .bind(status.id)
    .fetch_optional(&mut *tx)
    .await?;
    if removed.is_some() {
        sqlx::query(
            "UPDATE statuses SET favourites_count = GREATEST(favourites_count - 1, 0) WHERE id = $1",
        )
        .bind(status.id)
        .execute(&mut *tx)
        .await?;
        vote::adjust_display_counts(&mut tx, status.id, -1, 0).await?;
    }
    tx.commit().await?;

    let activity_uri: Option<String> = removed
        .as_ref()
        .map(|r| r.get::<Option<String>, _>("activity_uri"))
        .unwrap_or(None);
    // Remote targets always publish their `Like`; a local target in a
    // remote community does too. Other local rows only carry synthetic
    // C2S ids which never went out on the wire and must not sprout an
    // `Undo`.
    if let (Some(ap), true, Some(activity_uri)) = (&ctx.ap, federates, activity_uri) {
        if let Err(e) = vote::publish_undo_vote(
            ctx,
            ap,
            auth.account_id,
            &status,
            vote::VoteKind::Up,
            &activity_uri,
            false,
        )
        .await
        {
            tracing::error!(status_id = status.id, error = %e, "AP Undo(Like) publish failed");
        }
    }
    if removed.is_some() {
        // The `like-of` backfeed retracts — the source page now
        // renders empty and the SDK notifies stored targets.
        crate::webmentions::outgoing::enqueue_like(ctx, &status, auth.account_id).await;
    }
    posts::load(&ctx.db, status.id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after unfavourite".into()))
}

/// The account's liked statuses, newest first (cursor =
/// `favourites.id`). Tombstoned targets are excluded *in* the page
/// query so cursors stay exact.
pub async fn list(
    ctx: &PostContext,
    account_id: i64,
    page: &crate::http::paginate::Page,
) -> Result<Vec<(StatusRow, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT f.status_id, f.id FROM favourites f \
         JOIN statuses s ON s.id = f.status_id AND NOT s.tombstone \
         WHERE f.account_id = $1 \
           AND ($2::bigint IS NULL OR f.id < $2) \
           AND ($3::bigint IS NULL OR f.id > $3) \
         ORDER BY f.id DESC LIMIT $4",
    )
    .bind(account_id)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(&ctx.db)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (status_id, cursor) in rows {
        if let Some(status) = posts::load(&ctx.db, status_id).await? {
            out.push((status, cursor));
        }
    }
    Ok(out)
}

/// Account ids of the likers visible to `viewer` (blocks and
/// domain blocks hidden), newest first.
pub async fn favourited_by(
    ctx: &PostContext,
    status: &StatusRow,
    page: &crate::http::paginate::Page,
    viewer: Option<i64>,
) -> Result<Vec<(i64, i64)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(&format!(
        "SELECT f.account_id, f.id FROM favourites f \
         JOIN accounts a ON a.id = f.account_id \
         WHERE f.status_id = $2 AND {VISIBLE} \
           AND {BLOCKS_EXCLUSION} AND {DOMAIN_BLOCKS_EXCLUSION} \
           AND ($3::bigint IS NULL OR f.id < $3) \
           AND ($4::bigint IS NULL OR f.id > $4) \
         ORDER BY f.id DESC LIMIT $5"
    ))
    .bind(viewer)
    .bind(status.id)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(&ctx.db)
    .await?;
    Ok(rows)
}
