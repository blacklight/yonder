//! Downvotes — `downvotes` rows, `downvotes_count`, outbound
//! `Dislike`/`Undo(Dislike)` for remote Threadiverse targets.

use sqlx::Row;

use crate::{
    http::middleware::auth::AuthContext,
    posts::{self, PostContext, StatusRow},
    Error, Result,
};

use super::{load_visible, vote};

/// `POST /api/v1/yonder/statuses/{id}/downvote`. Idempotent at the row level;
/// a repeat downvote returns the current entity without minting another
/// activity. The write enforces the community's cached/declared downvote
/// policy and the one-vote invariant in a single transaction.
pub async fn downvote(ctx: &PostContext, auth: &AuthContext, status_id: i64) -> Result<StatusRow> {
    let status = load_visible(ctx, status_id, Some(auth.account_id)).await?;
    let group = vote::require_downvote_allowed(&ctx.db, &status, auth.account_id).await?;
    let federates = vote::federates_vote(status.local, Some(&group));

    let mut tx = ctx.db.begin().await?;
    vote::lock_pair(&mut tx, auth.account_id, status.id).await?;
    let inserted = sqlx::query(
        "INSERT INTO downvotes (account_id, status_id) VALUES ($1,$2) \
         ON CONFLICT (account_id, status_id) DO NOTHING",
    )
    .bind(auth.account_id)
    .bind(status.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let mut switched_like_uri = None;
    let mut switched_like = false;
    let mut outgoing_vote_uri = None;
    if inserted > 0 {
        sqlx::query("UPDATE statuses SET downvotes_count = downvotes_count + 1 WHERE id=$1")
            .bind(status.id)
            .execute(&mut *tx)
            .await?;
        vote::adjust_display_counts(&mut tx, status.id, 0, 1).await?;
        let removed_like = sqlx::query(
            "DELETE FROM favourites WHERE account_id=$1 AND status_id=$2 RETURNING activity_uri",
        )
        .bind(auth.account_id)
        .bind(status.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = removed_like {
            switched_like = true;
            switched_like_uri = row.get::<Option<String>, _>("activity_uri");
            sqlx::query(
                "UPDATE statuses SET favourites_count = GREATEST(favourites_count - 1, 0) WHERE id=$1",
            )
            .bind(status.id)
            .execute(&mut *tx)
            .await?;
            vote::adjust_display_counts(&mut tx, status.id, -1, 0).await?;
        }
        if federates {
            let activity_uri = vote::mint_activity_uri(ctx, auth.account_id).await?;
            sqlx::query(
                "UPDATE downvotes SET activity_uri=$3 WHERE account_id=$1 AND status_id=$2",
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

    if let (Some(ap), Some(activity_uri)) = (&ctx.ap, outgoing_vote_uri.as_deref()) {
        if let Err(e) = vote::publish_vote(
            ctx,
            ap,
            auth.account_id,
            &status,
            vote::VoteKind::Down,
            activity_uri,
        )
        .await
        {
            tracing::error!(status_id = status.id, error = %e, "AP Dislike publish failed")
        }
        if let Some(activity_uri) = switched_like_uri {
            if let Err(e) = vote::publish_undo_vote(
                ctx,
                ap,
                auth.account_id,
                &status,
                vote::VoteKind::Up,
                &activity_uri,
                true,
            )
            .await
            {
                tracing::error!(status_id = status.id, error = %e, "selective AP Undo(Like) publish failed");
            }
        }
    }
    if switched_like {
        // A retracted upvote also retracts the IndieWeb `like-of` backfeed.
        crate::webmentions::outgoing::enqueue_like(ctx, &status, auth.account_id).await;
    }
    posts::load(&ctx.db, status.id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after downvote".into()))
}

/// `DELETE /api/v1/yonder/statuses/{id}/downvote`. Idempotent; explicit un-votes
/// federate `Undo` to the full original audience because there is no new
/// replacement vote at risk of being erased by reordering.
pub async fn undownvote(
    ctx: &PostContext,
    auth: &AuthContext,
    status_id: i64,
) -> Result<StatusRow> {
    let status = load_visible(ctx, status_id, Some(auth.account_id)).await?;
    let group = vote::vote_group(&ctx.db, &status).await?;
    let federates = vote::federates_vote(status.local, group.as_ref());
    let mut tx = ctx.db.begin().await?;
    let removed = sqlx::query(
        "DELETE FROM downvotes WHERE account_id=$1 AND status_id=$2 RETURNING activity_uri",
    )
    .bind(auth.account_id)
    .bind(status.id)
    .fetch_optional(&mut *tx)
    .await?;
    if removed.is_some() {
        sqlx::query(
            "UPDATE statuses SET downvotes_count = GREATEST(downvotes_count - 1, 0) WHERE id=$1",
        )
        .bind(status.id)
        .execute(&mut *tx)
        .await?;
        vote::adjust_display_counts(&mut tx, status.id, 0, -1).await?;
    }
    tx.commit().await?;

    let activity_uri: Option<String> = removed
        .as_ref()
        .map(|r| r.get::<Option<String>, _>("activity_uri"))
        .unwrap_or(None);
    if let (Some(ap), true, Some(activity_uri)) = (&ctx.ap, federates, activity_uri) {
        if let Err(e) = vote::publish_undo_vote(
            ctx,
            ap,
            auth.account_id,
            &status,
            vote::VoteKind::Down,
            &activity_uri,
            false,
        )
        .await
        {
            tracing::error!(status_id = status.id, error = %e, "AP Undo(Dislike) publish failed");
        }
    }
    posts::load(&ctx.db, status.id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after undownvote".into()))
}
