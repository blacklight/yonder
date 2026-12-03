//! Social-graph jobs: `FollowEvent` settles inbound-follow notifications,
//! `OutboundFollowRetry` retransmits unanswered remote follows, and
//! `RemoteNetworkSync` refreshes cached remote social edges.
//!
//! The `on_activity` hook can't tell whether pubby will land a
//! `follows` row (unlocked target → auto-accept) or a `follow_requests`
//! row (locked target), so it defers this job a couple of seconds and
//! lets the stored row decide which notification event to emit.
//! Idempotent by construction: re-runs re-derive the outcome from the
//! same tables.

use serde_json::Value;
use sqlx::Row;

use crate::{
    activitypub::{delivery, ApContext},
    interactions::emit_notification_event,
    jobs::{Dispatcher, JobContext, JobHandler},
    users::relationships,
    Result,
};

/// Settle one inbound `Follow` — payload `{actor_id, target_actor_id}`
/// (AP actor URIs).
pub struct FollowEventJob;

#[async_trait::async_trait]
impl JobHandler for FollowEventJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let Some(actor_id) = payload.get("actor_id").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        let Some(target_actor_id) = payload.get("target_actor_id").and_then(|v| v.as_str()) else {
            return Ok(());
        };
        // Resolve to local account ids — the target must be a live
        // local account; the requester row was upserted by pubby's
        // dispatch (or is absent for an already-deleted actor).
        let pair: Option<(i64, i64)> = sqlx::query_as(
            "SELECT a.id, t.id FROM accounts a, accounts t \
             WHERE a.actor_id = $1 AND t.actor_id = $2 AND t.domain IS NULL \
               AND t.suspended_at IS NULL AND t.deleted_at IS NULL",
        )
        .bind(actor_id)
        .bind(target_actor_id)
        .fetch_optional(&ctx.db)
        .await?;
        let Some((from_id, to_id)) = pair else {
            return Ok(());
        };

        // Which row did pubby land? `follows` → accepted; `follow_requests`
        // → pending approval. Neither → withdrawn already, no event.
        let kind: Option<String> = sqlx::query_scalar(
            "SELECT CASE \
                WHEN EXISTS(SELECT 1 FROM follows \
                            WHERE account_id = $1 AND target_account_id = $2) THEN 'follow' \
                WHEN EXISTS(SELECT 1 FROM follow_requests \
                            WHERE account_id = $1 AND target_account_id = $2) THEN 'follow_request' \
             END",
        )
        .bind(from_id)
        .bind(to_id)
        .fetch_one(&ctx.db)
        .await?;
        let Some(kind) = kind else {
            return Ok(());
        };

        let dispatcher = Dispatcher::new(&ctx.redis, &ctx.config.jobs);
        emit_notification_event(&ctx.db, &dispatcher, &kind, from_id, None, to_id).await;
        Ok(())
    }
}

/// `OutboundFollowRetry` — retransmit one still-pending local→remote
/// `Follow` with a fresh activity id.
///
/// Some remote implementations initialize their federation cursor at the
/// moment they first discover this instance, which can drop the very
/// `Accept{Follow}` already queued for us. Re-sending a fresh `Follow`
/// is idempotent under ActivityPub (it is not a toggle) and repairs that
/// first-contact loss. The job is self-chaining and bounded by
/// [`relationships::OUTBOUND_FOLLOW_MAX_SENDS`]; it naturally stops when
/// the pending row disappears through `Accept`, `Reject`, unfollow or
/// account deletion.
pub struct OutboundFollowRetryJob {
    ap: ApContext,
}

impl OutboundFollowRetryJob {
    /// Create the handler.
    pub fn new(ap: ApContext) -> Self {
        OutboundFollowRetryJob { ap }
    }
}

#[async_trait::async_trait]
impl JobHandler for OutboundFollowRetryJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let Some(follower_id) = payload.get("account_id").and_then(Value::as_i64) else {
            return Ok(());
        };
        let Some(target_id) = payload.get("target_account_id").and_then(Value::as_i64) else {
            return Ok(());
        };
        let Some(expected_activity_id) =
            payload.get("expected_activity_id").and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(retry_activity_id) = payload.get("retry_activity_id").and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(send_number) = payload.get("send_number").and_then(Value::as_i64) else {
            return Ok(());
        };
        // Send 1 is the original follow. Sends 2..=MAX are retries.
        if !(2..=relationships::OUTBOUND_FOLLOW_MAX_SENDS).contains(&send_number) {
            return Ok(());
        }

        // Read the current pending row first, then publish outside a
        // database transaction: recipient resolution may perform a
        // bounded remote actor fetch on a cold cache and must never hold
        // a row lock across that I/O. The conditional update below is
        // the race gate — `Accept`/`Reject`, unfollow and re-follow all
        // delete or replace this row.
        let row = sqlx::query(
            "SELECT fr.activity, f.username, f.actor_id AS follower_actor, \
                    t.actor_id AS target_actor \
             FROM follow_requests fr \
             JOIN accounts f ON f.id = fr.account_id \
             JOIN accounts t ON t.id = fr.target_account_id \
             WHERE fr.account_id = $1 AND fr.target_account_id = $2 \
               AND f.domain IS NULL AND f.suspended_at IS NULL AND f.deleted_at IS NULL \
               AND t.domain IS NOT NULL AND t.suspended_at IS NULL AND t.deleted_at IS NULL",
        )
        .bind(follower_id)
        .bind(target_id)
        .fetch_optional(&ctx.db)
        .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let activity: Value = row.get("activity");
        let current_activity_id = activity.get("id").and_then(Value::as_str);
        let already_applied = current_activity_id == Some(retry_activity_id);
        if !already_applied && current_activity_id != Some(expected_activity_id) {
            // A user re-follow or a different retry job replaced the
            // pending activity; that newer chain owns further retries.
            return Ok(());
        }

        let username: String = row.get("username");
        let follower_actor: String = row.get("follower_actor");
        let target_actor: String = row.get("target_actor");
        if !already_applied {
            let retry = relationships::remote_follow_activity(
                &follower_actor,
                &target_actor,
                retry_activity_id,
            );
            delivery::publish(&self.ap, &username, &retry).await?;

            // Install the retry only if the pending row still names the
            // activity this job validated. The payload's stable retry id
            // makes worker retries convergent through the delivery
            // ledger: already-created rows aren't re-posted, while rows
            // missing from a partial publication are filled in.
            let updated = sqlx::query(
                "UPDATE follow_requests SET activity = $3 \
                 WHERE account_id = $1 AND target_account_id = $2 \
                   AND activity->>'id' = $4",
            )
            .bind(follower_id)
            .bind(target_id)
            .bind(&retry)
            .bind(expected_activity_id)
            .execute(&ctx.db)
            .await?
            .rows_affected();
            if updated == 0 {
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT activity->>'id' FROM follow_requests \
                     WHERE account_id = $1 AND target_account_id = $2",
                )
                .bind(follower_id)
                .bind(target_id)
                .fetch_optional(&ctx.db)
                .await?
                .flatten();
                if current.as_deref() != Some(retry_activity_id) {
                    // Settled, withdrawn or superseded while the publish
                    // was in flight. Cancel the copy before its worker can
                    // post it after an Undo/Reject; if it was already
                    // claimed, the extra Follow is still idempotent on the
                    // remote. Either way, this chain must not continue.
                    if let Err(e) = delivery::cancel_pending_activity_deliveries(
                        &ctx.db,
                        retry_activity_id,
                        "superseded before delivery",
                    )
                    .await
                    {
                        tracing::warn!(error = %e, "superseded Follow retry cancellation failed");
                    }
                    return Ok(());
                }
            }
        }

        if send_number < relationships::OUTBOUND_FOLLOW_MAX_SENDS {
            // Propagate scheduling failures: a worker retry is safe
            // because the applied row above makes this handler skip the
            // wire retransmission and only repeat the chain enqueue.
            relationships::enqueue_outbound_follow_retry(
                &self.ap.core.dispatcher,
                follower_id,
                target_id,
                &follower_actor,
                retry_activity_id,
                send_number + 1,
            )
            .await?;
        }
        Ok(())
    }
}

/// `RemoteNetworkSync` — refresh one remote account's cached
/// followers/following edges. Enqueued by `accounts/{id}/followers` /
/// `following` reads (which serve the stored edges immediately) so the
/// remote collection fetch never sits on the request path.
pub struct RemoteNetworkSyncJob {
    ap: ApContext,
}

impl RemoteNetworkSyncJob {
    /// Create the handler.
    pub fn new(ap: ApContext) -> Self {
        RemoteNetworkSyncJob { ap }
    }
}

#[async_trait::async_trait]
impl JobHandler for RemoteNetworkSyncJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let Some(account_id) = payload.get("account_id").and_then(Value::as_i64) else {
            return Ok(());
        };
        let Some(direction) = payload.get("direction").and_then(Value::as_str) else {
            return Ok(());
        };
        super::follows::run_remote_network_sync(
            &ctx.db,
            &ctx.config,
            &self.ap.core.dispatcher,
            &self.ap,
            account_id,
            direction,
        )
        .await
    }
}
