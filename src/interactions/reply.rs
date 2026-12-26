//! Reply consent enforcement — the same five-level policy vocabulary as
//! the quote policies, applied to replies.
//!
//! Replies are plain `Create` activities with no FEP-044f handshake, so
//! both enforcement points live here: the synchronous C2S check for
//! local submitters ([`ensure_c2s_policy`]) and the actor-id decision
//! the inbound gate consults before materializing a remote reply
//! ([`decide_for_actor`]). Policies are never retroactive — tightening
//! a post's policy affects future replies only.

use crate::activitypub::quote_policy;
use crate::posts::{self, PostContext, StatusRow};
use crate::{Error, Result};

/// C2S consent enforcement for replying to a **local** post. This
/// server is the parent author's authority, so the decision matrix is
/// applied synchronously at submission. Remote parents stay ungated:
/// their reply policy is not parsed (same limitation as remote quote
/// policies) and their server decides.
pub async fn ensure_c2s_policy(
    ctx: &PostContext,
    requester_account_id: i64,
    parent: &StatusRow,
) -> Result<()> {
    if !c2s_policy_allows(ctx, requester_account_id, parent).await? {
        return Err(Error::Validation(
            "the parent post's reply policy does not allow you to reply".to_string(),
        ));
    }
    Ok(())
}

/// The decision behind [`ensure_c2s_policy`], without the rejection
/// error: `Ok(false)` is a policy denial, `Err` a lookup failure. The
/// scheduled-publish path needs the distinction — a denial consumes
/// the scheduled row, a lookup error fails closed with a retry.
pub(crate) async fn c2s_policy_allows(
    ctx: &PostContext,
    requester_account_id: i64,
    parent: &StatusRow,
) -> Result<bool> {
    if !parent.local || parent.account_id == requester_account_id {
        return Ok(true);
    }
    let (post_override, account_default): (Option<String>, String) = sqlx::query_as(
        "SELECT s.reply_policy, a.reply_policy \
         FROM statuses s JOIN accounts a ON a.id = s.account_id WHERE s.id = $1",
    )
    .bind(parent.id)
    .fetch_one(&ctx.db)
    .await?;
    // Direct posts disable reply policies: the audience (the mentions)
    // decides, so the `mentioned` arm below is the whole matrix.
    let policy = posts::effective_reply_policy_for(
        &parent.visibility,
        post_override.as_deref(),
        &account_default,
    );
    // A C2S requester is authenticated on this instance, so the `local`
    // policy always admits them.
    let allowed = match policy {
        "anyone" | "local" => true,
        "followers" => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS( \
                     SELECT 1 FROM follows \
                     WHERE account_id = $1 AND target_account_id = $2 \
                 )",
            )
            .bind(requester_account_id)
            .bind(parent.account_id)
            .fetch_one(&ctx.db)
            .await?
        }
        "mentioned" => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS( \
                     SELECT 1 FROM status_mentions \
                     WHERE status_id = $1 AND account_id = $2 \
                 )",
            )
            .bind(parent.id)
            .bind(requester_account_id)
            .fetch_one(&ctx.db)
            .await?
        }
        _ => false,
    };
    Ok(allowed)
}

/// The same decision matrix by actor id, for the inbound federation
/// gate and the webmention gate: whether `requester_actor_id` may
/// reply to the local post `parent`. Unknown requesters (no account
/// row) are admitted only by `anyone` — and by `local` when their
/// actor id carries this instance's authority. Errors propagate — the
/// call sites fail closed.
///
/// Takes the pool and config directly rather than an [`ApCore`]: the
/// webmention job runs with federation optional, and every check here
/// is a local query plus a base-URL comparison.
pub(crate) async fn decide_for_actor(
    db: &sqlx::PgPool,
    config: &crate::config::Config,
    parent: &StatusRow,
    requester_actor_id: &str,
) -> Result<bool> {
    let (post_override, account_default, author_actor_id): (Option<String>, String, String) =
        sqlx::query_as(
            "SELECT s.reply_policy, a.reply_policy, a.actor_id \
             FROM statuses s JOIN accounts a ON a.id = s.account_id WHERE s.id = $1",
        )
        .bind(parent.id)
        .fetch_one(db)
        .await?;
    if requester_actor_id == author_actor_id {
        return Ok(true);
    }
    // Direct posts disable reply policies: the audience (the mentions)
    // decides, so the `mentioned` arm below is the whole matrix.
    let policy = posts::effective_reply_policy_for(
        &parent.visibility,
        post_override.as_deref(),
        &account_default,
    );
    let author_account_id = parent.account_id;
    let allowed = match policy {
        "anyone" => true,
        "followers" => {
            quote_policy::requester_follows_author(db, author_account_id, requester_actor_id)
                .await?
        }
        "local" => quote_policy::same_local_domain(config, requester_actor_id),
        "mentioned" => {
            quote_policy::requester_is_mentioned(db, parent.id, requester_actor_id).await?
        }
        _ => false,
    };
    Ok(allowed)
}
