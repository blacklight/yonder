//! Shared relationship primitive (epic 11): follow, unfollow, account
//! resolution and the local writers for blocks, mutes and domain
//! blocks. Move, archive import and auto-follow all run through here;
//! epic 14 builds the REST surface, notifications and `Block`
//! federation on top of it instead of re-implementing the handshake.
//!
//! Counters are **not** maintained here: the `follows` triggers from
//! migration `0016` own `followers_count`/`following_count` for local
//! accounts, so every writer (this module, pubby's storage adapter,
//! cascaded deletes) stays honest automatically.
//!
//! Outbound follows are *real* ActivityPub: a remote target gets a
//! `follow_requests` row recording the `Follow` we sent (pubby's inbox
//! settles it on `Accept`/`Reject` via `on_follow_response`) plus a
//! `Follow` activity published through [`delivery::publish`], which
//! durably delivers to the target's inbox through the ledger. While the
//! row remains unanswered, a bounded self-chaining job retransmits fresh
//! `Follow` copies — newly discovered instances can otherwise drop the
//! first `Accept` they queued for us (notably Lemmy's first-contact
//! federation cursor). Unfollowing cancels still-queued `Follow` ledger
//! copies before the `Undo` is published.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use crate::{
    activitypub::{self, actors::sync_call, delivery, ApContext},
    config::Config,
    jobs::{Dispatcher, JobKind},
    Error, Result,
};

/// Everything the relationship writers need — a pool, the effective
/// config and, when federation is enabled, the AP context used to
/// publish `Follow`/`Undo` and fetch remote actors.
///
/// `config` stays a borrow: `Copy` callers rely on it. With epic 22's
/// hot-swappable `AppState` config there is no `&'a Config` inside
/// state — callers bind a snapshot (`let cfg = state.config();`) and
/// lend it here via [`Ctx::for_parts`].
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    /// PostgreSQL pool.
    pub db: &'a PgPool,
    /// Effective configuration.
    pub config: &'a Config,
    /// Federation context — `None` when `federation.enabled` is off
    /// (remote follows then fail fast instead of fabricating local
    /// rows a remote server never hears about).
    pub ap: Option<&'a ApContext>,
}

impl<'a> Ctx<'a> {
    /// Build a context from its parts. HTTP callers snapshot the config
    /// first (`let config = state.config();`) — `AppState` no longer
    /// exposes a `&Config` borrow.
    pub fn for_parts(db: &'a PgPool, config: &'a Config, ap: Option<&'a ApContext>) -> Self {
        Ctx { db, config, ap }
    }

    /// Build a context from a job context and the handler's AP context.
    pub fn from_job(ctx: &'a crate::jobs::JobContext, ap: Option<&'a ApContext>) -> Self {
        Ctx {
            db: &ctx.db,
            config: &ctx.config,
            ap,
        }
    }

    fn require_ap(&self) -> Result<&'a ApContext> {
        self.ap
            .ok_or_else(|| Error::Internal("federation is disabled".to_string()))
    }
}

/// Outcome of [`follow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowOutcome {
    /// A `follows` row exists now (new or already present).
    Following,
    /// A pending `follow_requests` row was (re)written — a locked local
    /// account, or a remote account that hasn't answered yet.
    Requested,
}

/// Optional flags on a follow (Mastodon's `show_reblogs`/`notify`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FollowOpts {
    /// Receive the target's boosts in the home timeline.
    pub show_reblogs: Option<bool>,
    /// Notify on every new post.
    pub notify: Option<bool>,
    /// The edge exists only to receive collection federation: it is a
    /// real AP follow, but the owner's ordinary posts stay out of the
    /// follower's home timeline and notifications.
    pub collection_only: bool,
}

/// Total number of wire `Follow` sends for one outbound remote follow:
/// the initial activity plus bounded retransmissions. Five sends at the
/// retry interval below cover the first-contact window of remote
/// implementations that drop activities queued before they learn this
/// instance, without retrying manual-approval servers forever.
pub const OUTBOUND_FOLLOW_MAX_SENDS: i64 = 5;

/// Delay between outbound remote-follow retransmissions.
pub(crate) const OUTBOUND_FOLLOW_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(120);

/// Build the wire `Follow` for an outbound remote follow. Retries use a
/// fresh activity id: the delivery ledger dedupes by `(activity, inbox)`,
/// so republishing the original id could never produce a second POST.
pub(crate) fn remote_follow_activity(
    follower_actor_id: &str,
    target_actor_id: &str,
    activity_id: &str,
) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": activity_id,
        "type": "Follow",
        "actor": follower_actor_id,
        "object": target_actor_id,
        "to": [target_actor_id],
    })
}

fn new_follow_activity_id(follower_actor_id: &str) -> String {
    format!("{}#follows/{}", follower_actor_id, uuid::Uuid::new_v4())
}

/// Deterministic retry id for one chain link. Besides making worker
/// retries convergent, this makes duplicate chain enqueues harmless:
/// even if two jobs race to publish the link, the delivery ledger's
/// `(activity, inbox)` uniqueness admits only one wire POST per inbox.
fn retry_follow_activity_id(
    follower_actor_id: &str,
    expected_activity_id: &str,
    send_number: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(follower_actor_id.as_bytes());
    hasher.update([0]);
    hasher.update(expected_activity_id.as_bytes());
    hasher.update([0]);
    hasher.update(send_number.to_be_bytes());
    format!(
        "{}#follows/retry-{}-{}",
        follower_actor_id,
        send_number,
        &hex::encode(hasher.finalize())[..32]
    )
}

/// The wire-send ordinal represented by a stored follow activity id.
/// Original follows are send 1; retry ids carry their ordinal in the
/// fragment (`retry-{send}-{digest}`). Unknown/legacy shapes are treated
/// as send 1 so recovery prefers one extra bounded chain over silence.
fn outbound_follow_send_number(activity_id: &str) -> i64 {
    let Some((_, retry)) = activity_id.rsplit_once("#follows/retry-") else {
        return 1;
    };
    retry
        .split('-')
        .next()
        .and_then(|n| n.parse::<i64>().ok())
        .unwrap_or(1)
}

/// Schedule retry chains for pending remote follows that predate this
/// mechanism (or whose delayed chain was lost with Redis). Runs once at
/// worker startup; payload dedupe makes rows with a live chain no-op,
/// and rows already at the final send are skipped.
pub async fn schedule_pending_outbound_follow_retries(
    pool: &PgPool,
    dispatcher: &Dispatcher,
) -> Result<usize> {
    let rows: Vec<(i64, i64, String, String)> = sqlx::query_as(
        "SELECT fr.account_id, fr.target_account_id, fr.activity->>'id', f.actor_id \
         FROM follow_requests fr \
         JOIN accounts f ON f.id = fr.account_id \
         JOIN accounts t ON t.id = fr.target_account_id \
         WHERE f.domain IS NULL AND f.suspended_at IS NULL AND f.deleted_at IS NULL \
           AND t.domain IS NOT NULL AND t.suspended_at IS NULL AND t.deleted_at IS NULL \
           AND fr.activity->>'id' IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut scheduled = 0;
    for (follower_id, target_id, activity_id, follower_actor_id) in rows {
        let send_number = outbound_follow_send_number(&activity_id);
        if send_number >= OUTBOUND_FOLLOW_MAX_SENDS {
            continue;
        }
        enqueue_outbound_follow_retry(
            dispatcher,
            follower_id,
            target_id,
            &follower_actor_id,
            &activity_id,
            send_number + 1,
        )
        .await?;
        scheduled += 1;
    }
    Ok(scheduled)
}

/// Schedule one retransmission. `send_number` is the wire-send ordinal
/// of the fresh `Follow` this job will publish — the original follow is
/// send 1, so the first delayed retry is send 2.
///
/// The payload carries both the currently stored activity id and the
/// deterministic retry id. Keeping the retry id stable across worker
/// retries and duplicate chain enqueues makes partial publication
/// convergent: the delivery ledger suppresses already-created rows while
/// filling any missing ones.
pub(crate) async fn enqueue_outbound_follow_retry(
    dispatcher: &Dispatcher,
    follower_id: i64,
    target_id: i64,
    follower_actor_id: &str,
    expected_activity_id: &str,
    send_number: i64,
) -> Result<String> {
    let retry_activity_id =
        retry_follow_activity_id(follower_actor_id, expected_activity_id, send_number);
    dispatcher
        .enqueue_delayed(
            JobKind::OutboundFollowRetry,
            json!({
                "account_id": follower_id,
                "target_account_id": target_id,
                "expected_activity_id": expected_activity_id,
                "retry_activity_id": retry_activity_id,
                "send_number": send_number,
            }),
            OUTBOUND_FOLLOW_RETRY_DELAY,
        )
        .await
}

/// Follow `target_id` on behalf of the local account `follower_id`.
/// Idempotent: existing follows and pending requests are no-ops that
/// still reconcile their flags.
pub async fn follow(
    ctx: Ctx<'_>,
    follower_id: i64,
    target_id: i64,
    opts: FollowOpts,
) -> Result<FollowOutcome> {
    if follower_id == target_id {
        return Err(Error::Validation("cannot follow yourself".to_string()));
    }
    let follower = account_row(ctx.db, follower_id)
        .await?
        .ok_or_else(|| Error::NotFound("follower account".into()))?;
    if follower.domain.is_some() {
        return Err(Error::Validation("follower must be a local account".into()));
    }
    let target = account_row(ctx.db, target_id)
        .await?
        .ok_or_else(|| Error::NotFound("follow target".into()))?;
    if target.suspended_at.is_some() || target.deleted_at.is_some() {
        return Err(Error::Validation(
            "the target account is suspended or deleted".to_string(),
        ));
    }
    // New follows to a redirected account are refused — the follower
    // should be pointed at the move target instead.
    if target.moved {
        return Err(Error::Validation(
            "the target account has moved".to_string(),
        ));
    }
    // A block in either direction forbids the follow (Mastodon
    // semantics); the move-migration query also filters blockers in
    // SQL, but import/auto-follow go through here.
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM blocks \
         WHERE (account_id = $1 AND target_account_id = $2) \
            OR (account_id = $2 AND target_account_id = $1))",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_one(ctx.db)
    .await?;
    if blocked {
        return Err(Error::Validation(
            "a block exists between these accounts".to_string(),
        ));
    }

    let already: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_one(ctx.db)
    .await?;
    if already {
        // Flags still update — Mastodon's follow call doubles as the
        // "update relationship flags" path.
        sqlx::query(
            "UPDATE follows SET \
                 show_reblogs = COALESCE($3, show_reblogs), \
                 notify = COALESCE($4, notify), \
                 collection_only = CASE WHEN $5 THEN collection_only ELSE false END, \
                 updated_at = now() \
             WHERE account_id = $1 AND target_account_id = $2",
        )
        .bind(follower_id)
        .bind(target_id)
        .bind(opts.show_reblogs)
        .bind(opts.notify)
        .bind(opts.collection_only)
        .execute(ctx.db)
        .await?;
        return Ok(FollowOutcome::Following);
    }

    let local_target = target.domain.is_none();
    // A limited (silenced) follower's follow lands as a request even
    // when the local target is unlocked — Mastodon's silence rule.
    let limited: bool =
        sqlx::query_scalar("SELECT limited_at IS NOT NULL FROM accounts WHERE id = $1")
            .bind(follower_id)
            .fetch_one(ctx.db)
            .await?;
    if local_target && !target.locked && !limited {
        sqlx::query(
            "INSERT INTO follows \
                 (account_id, target_account_id, show_reblogs, notify, collection_only) \
             VALUES ($1, $2, COALESCE($3, true), COALESCE($4, false), $5) \
             ON CONFLICT (account_id, target_account_id) DO NOTHING",
        )
        .bind(follower_id)
        .bind(target_id)
        .bind(opts.show_reblogs)
        .bind(opts.notify)
        .bind(opts.collection_only)
        .execute(ctx.db)
        .await?;
        return Ok(FollowOutcome::Following);
    }

    // Pending path: locked local target, or a remote target awaiting
    // the Accept handshake.
    let mut activity = Value::Null;
    if !local_target {
        ctx.require_ap()?;
        activity = remote_follow_activity(
            &follower.actor_id,
            &target.actor_id,
            &new_follow_activity_id(&follower.actor_id),
        );
    }
    // Insert first: the row is what `Accept`/`Reject` settles against.
    // A row without a wire Follow is retryable (the caller can unfollow
    // or re-follow); a published Follow with no row is a phantom the
    // remote may accept into nothing.
    sqlx::query(
        "INSERT INTO follow_requests \
             (account_id, target_account_id, activity, collection_only) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (account_id, target_account_id) DO UPDATE SET \
             activity = EXCLUDED.activity, \
             collection_only = EXCLUDED.collection_only",
    )
    .bind(follower_id)
    .bind(target_id)
    .bind(&activity)
    .bind(opts.collection_only)
    .execute(ctx.db)
    .await?;
    if !local_target {
        let ap = ctx.require_ap()?;
        // Schedule the first retransmission before publishing. If the
        // process dies between the row insert and the publish, the job
        // can still complete the handshake; if the publish fails and the
        // row is rolled back below, the delayed job is a harmless no-op.
        if let Some(original_id) = activity.get("id").and_then(|v| v.as_str()) {
            if let Err(e) = enqueue_outbound_follow_retry(
                &ap.core.dispatcher,
                follower_id,
                target_id,
                &follower.actor_id,
                original_id,
                2,
            )
            .await
            {
                tracing::warn!(error = %e, "outbound follow retry scheduling failed");
            }
        }
        if let Err(e) = delivery::publish(ap, &follower.username, &activity).await {
            // Roll the pending request back so the failed follow is
            // cleanly absent rather than pending forever.
            let _ = sqlx::query(
                "DELETE FROM follow_requests WHERE account_id = $1 AND target_account_id = $2",
            )
            .bind(follower_id)
            .bind(target_id)
            .execute(ctx.db)
            .await;
            return Err(e);
        }
    }
    Ok(FollowOutcome::Requested)
}

/// Whether `follower_id` still has Tier-B (`actor`) collection
/// subscriptions whose owning account is `target_id`, across local and
/// cached remote collections.
pub(crate) async fn has_actor_collection_subscriptions(
    db: &PgPool,
    follower_id: i64,
    target_id: i64,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 FROM collection_follows cf \
             LEFT JOIN collections c ON c.id = cf.collection_id \
             LEFT JOIN remote_collections rc ON rc.id = cf.remote_collection_id \
             WHERE cf.account_id = $1 AND cf.transport = 'actor' \
               AND COALESCE(c.account_id, rc.owner_account_id) = $2 \
         )",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Delete every Tier-B subscription `follower_id` holds to collections
/// owned by `target_id`. Normal unfollows sever the collection-derived
/// subscription intent with the AP edge; the reverse transition (the
/// collection service removing the last subscription) has already
/// deleted those rows, making this a no-op there.
async fn delete_actor_collection_subscriptions(
    db: &PgPool,
    follower_id: i64,
    target_id: i64,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM collection_follows cf \
         WHERE cf.account_id = $1 AND cf.transport = 'actor' \
           AND ( \
               EXISTS (SELECT 1 FROM collections c \
                       WHERE c.id = cf.collection_id AND c.account_id = $2) \
               OR EXISTS (SELECT 1 FROM remote_collections rc \
                          WHERE rc.id = cf.remote_collection_id \
                            AND rc.owner_account_id = $2) \
           )",
    )
    .bind(follower_id)
    .bind(target_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Unfollow `target_id`: drops both `follows` and `follow_requests`
/// rows and, for a remote target that had either, publishes an
/// `Undo(Follow)`. Returns whether anything was removed.
///
/// Tier-B collection subscriptions derive the edge instead of owning
/// it: an ordinary unfollow while such subscriptions remain only flips
/// the row back to `collection_only` (with no wire `Undo`). An edge
/// that really is removed also deletes the follower's remaining
/// Tier-B subscriptions to that owner.
pub async fn unfollow(ctx: Ctx<'_>, follower_id: i64, target_id: i64) -> Result<bool> {
    let follow_collection_only: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_optional(ctx.db)
    .await?;
    let request_collection_only: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_optional(ctx.db)
    .await?;

    if (follow_collection_only == Some(false) || request_collection_only == Some(false))
        && has_actor_collection_subscriptions(ctx.db, follower_id, target_id).await?
    {
        if follow_collection_only.is_some() {
            sqlx::query(
                "UPDATE follows SET collection_only = true, updated_at = now() \
                 WHERE account_id = $1 AND target_account_id = $2",
            )
            .bind(follower_id)
            .bind(target_id)
            .execute(ctx.db)
            .await?;
        }
        if request_collection_only.is_some() {
            sqlx::query(
                "UPDATE follow_requests SET collection_only = true \
                 WHERE account_id = $1 AND target_account_id = $2",
            )
            .bind(follower_id)
            .bind(target_id)
            .execute(ctx.db)
            .await?;
        }
        return Ok(true);
    }

    let removed_follow =
        sqlx::query("DELETE FROM follows WHERE account_id = $1 AND target_account_id = $2")
            .bind(follower_id)
            .bind(target_id)
            .execute(ctx.db)
            .await?
            .rows_affected()
            > 0;
    // Capture the pending Follow's id before deleting the row — the
    // Undo must reference it so the remote can match the undo to the
    // exact follow (bird.makeup ignores id-less inner Follows).
    let pending_follow_id: Option<String> = sqlx::query_scalar(
        "SELECT activity->>'id' FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(follower_id)
    .bind(target_id)
    .fetch_optional(ctx.db)
    .await?
    .flatten();
    let removed_request =
        sqlx::query("DELETE FROM follow_requests WHERE account_id = $1 AND target_account_id = $2")
            .bind(follower_id)
            .bind(target_id)
            .execute(ctx.db)
            .await?
            .rows_affected()
            > 0;
    if !removed_follow && !removed_request {
        return Ok(false);
    }
    delete_actor_collection_subscriptions(ctx.db, follower_id, target_id).await?;

    let remote =
        sqlx::query_scalar::<_, bool>("SELECT domain IS NOT NULL FROM accounts WHERE id = $1")
            .bind(target_id)
            .fetch_one(ctx.db)
            .await?;
    if remote {
        if let Some(ap) = ctx.ap {
            let follower = account_row(ctx.db, follower_id).await?;
            let target = account_row(ctx.db, target_id).await?;
            if let (Some(follower), Some(target)) = (follower, target) {
                if let Err(e) = delivery::cancel_pending_follow_deliveries(
                    ctx.db,
                    &follower.actor_id,
                    &target.actor_id,
                )
                .await
                {
                    tracing::warn!(error = %e, "pending Follow delivery cancellation failed");
                }
                // The inner Follow should carry the id of the Follow
                // being undone. A still-pending request knows it
                // exactly; an already-accepted follow falls back to the
                // latest Follow activity we published for the pair.
                let follow_id = match pending_follow_id {
                    Some(id) => Some(id),
                    None => {
                        sqlx::query_scalar::<_, String>(
                            "SELECT activity_id FROM activities \
                         WHERE local AND type = 'Follow' \
                           AND object->>'actor' = $1 AND object->>'object' = $2 \
                         ORDER BY created_at DESC LIMIT 1",
                        )
                        .bind(&follower.actor_id)
                        .bind(&target.actor_id)
                        .fetch_optional(ctx.db)
                        .await?
                    }
                };
                let mut inner = json!({
                    "type": "Follow",
                    "actor": follower.actor_id,
                    "object": target.actor_id,
                    "to": [target.actor_id],
                });
                if let Some(id) = follow_id {
                    inner["id"] = json!(id);
                }
                let activity = json!({
                    "@context": "https://www.w3.org/ns/activitystreams",
                    "id": format!("{}#unfollows/{}", follower.actor_id, uuid::Uuid::new_v4()),
                    "type": "Undo",
                    "actor": follower.actor_id,
                    "object": inner,
                    "to": [target.actor_id],
                });
                if let Err(e) = delivery::publish(ap, &follower.username, &activity).await {
                    // The local state is already correct; a failed Undo
                    // is audit noise, not a reason to roll the unfollow
                    // back.
                    tracing::warn!(error = %e, "unfollow Undo publish failed");
                }
            }
        }
    }
    Ok(true)
}

/// The minimal `accounts` fields the relationship writers need.
struct AccountRow {
    username: String,
    actor_id: String,
    domain: Option<String>,
    locked: bool,
    suspended_at: Option<chrono::DateTime<chrono::Utc>>,
    deleted_at: Option<chrono::DateTime<chrono::Utc>>,
    moved: bool,
}

async fn account_row(pool: &PgPool, id: i64) -> Result<Option<AccountRow>> {
    let row = sqlx::query(
        "SELECT username, actor_id, domain, locked, suspended_at, deleted_at, \
         moved_to_account_id \
         FROM accounts WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| AccountRow {
        username: r.get("username"),
        actor_id: r.get("actor_id"),
        domain: r.get("domain"),
        locked: r.get("locked"),
        suspended_at: r.get("suspended_at"),
        deleted_at: r.get("deleted_at"),
        moved: r.get::<Option<i64>, _>("moved_to_account_id").is_some(),
    }))
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

/// Resolve `input` — a `user@domain` handle (`@`-prefixed or not), a
/// bare local username, or an actor URL/URI — to an `accounts.id`,
/// fetching the remote document when needed. Per-row resolution
/// failures surface as errors the caller can count and continue past.
pub async fn resolve_account(ctx: Ctx<'_>, input: &str) -> Result<i64> {
    let input = input.trim().trim_start_matches('@');
    if input.is_empty() {
        return Err(Error::Validation("empty account address".to_string()));
    }

    // Actor URL / URI — local rows are matched on `actor_id` (the AP id)
    // or `url` (the profile URL remote software sometimes addresses).
    if input.contains("://") || input.starts_with("acct:") {
        let uri = input.strip_prefix("acct:").unwrap_or(input);
        // Split the `OR` into two indexed probes — `ix_accounts_url`
        // is partial (`domain IS NOT NULL`) and unusable through the `OR`.
        let existing: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM (\
               SELECT id, url FROM accounts WHERE actor_id = $1 AND deleted_at IS NULL \
               UNION ALL \
               SELECT id, url FROM accounts \
                WHERE url = $1 AND domain IS NOT NULL AND deleted_at IS NULL) s \
             ORDER BY (url = $1) LIMIT 1",
        )
        .bind(uri)
        .fetch_optional(ctx.db)
        .await?;
        if let Some(id) = existing {
            return Ok(id);
        }
        return fetch_remote_actor(ctx, uri).await;
    }

    let local_domain = ctx.config.instance.domain.to_lowercase();
    match input.split_once('@') {
        Some((user, domain)) => {
            if domain.eq_ignore_ascii_case(&local_domain) {
                local_account_id(ctx.db, user).await
            } else {
                // A cached row resolves without a WebFinger round-trip.
                let cached: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM accounts \
                     WHERE lower(username) = lower($1) AND lower(domain) = lower($2) \
                     AND deleted_at IS NULL",
                )
                .bind(user)
                .bind(domain)
                .fetch_optional(ctx.db)
                .await?;
                if let Some(id) = cached {
                    return Ok(id);
                }
                let ap = ctx.require_ap()?;
                let client = delivery::http_client(ap);
                let user = user.to_string();
                let domain = domain.to_string();
                let actor_url = sync_call(move || {
                    pubby_sdk::webfinger::resolve_actor_url_with_client(&user, &domain, &client)
                })
                .await;
                fetch_remote_actor(ctx, &actor_url).await
            }
        }
        None => local_account_id(ctx.db, input).await,
    }
}

async fn local_account_id(pool: &PgPool, username: &str) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT id FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("account {username}")))
}

/// Fetch `actor_url` with the instance actor's signed client and
/// upsert the `accounts` row.
async fn fetch_remote_actor(ctx: Ctx<'_>, actor_url: &str) -> Result<i64> {
    let ap = ctx.require_ap()?;
    let handler = ap.multi.instance.clone();
    let url = actor_url.to_string();
    let doc = sync_call(move || handler.outbox.fetch_actor(&url))
        .await
        .ok_or_else(|| Error::NotFound(format!("remote actor {actor_url}")))?;
    activitypub::storage::upsert_remote_actor_row(
        ctx.db,
        ctx.config,
        actor_url,
        &doc,
        &ap.core.dispatcher,
    )
    .await?
    .ok_or_else(|| Error::Internal(format!("upsert failed for {actor_url}")))
}

// ---------------------------------------------------------------------------
// Blocks, mutes, domain blocks — local rows only in this epic.
// ---------------------------------------------------------------------------

/// Block `target_id` for `account_id` (idempotent — `false` when the
/// row already existed, so callers can skip repeat federation).
pub async fn block(pool: &PgPool, account_id: i64, target_id: i64) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO blocks (account_id, target_account_id) VALUES ($1, $2) \
         ON CONFLICT (account_id, target_account_id) DO NOTHING",
    )
    .bind(account_id)
    .bind(target_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Remove a block (`false` when there was nothing to remove).
pub async fn unblock(pool: &PgPool, account_id: i64, target_id: i64) -> Result<bool> {
    let done = sqlx::query("DELETE FROM blocks WHERE account_id = $1 AND target_account_id = $2")
        .bind(account_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Mute `target_id` for `account_id` (idempotent). `duration_secs` sets
/// `expires_at` (Mastodon's `duration` param); `None` is indefinite.
pub async fn mute(
    pool: &PgPool,
    account_id: i64,
    target_id: i64,
    hide_notifications: bool,
    duration_secs: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO mutes (account_id, target_account_id, hide_notifications, expires_at) \
         VALUES ($1, $2, $3, now() + make_interval(secs => $4)) \
         ON CONFLICT (account_id, target_account_id) \
         DO UPDATE SET hide_notifications = EXCLUDED.hide_notifications, \
                       expires_at = EXCLUDED.expires_at",
    )
    .bind(account_id)
    .bind(target_id)
    .bind(hide_notifications)
    .bind(duration_secs)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove a mute.
pub async fn unmute(pool: &PgPool, account_id: i64, target_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM mutes WHERE account_id = $1 AND target_account_id = $2")
        .bind(account_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Block a whole domain for `account_id` (idempotent). The value is
/// normalized like `domain_blocks` rows (`moderation::domain`) — a
/// bare host comparison key, never arbitrary text.
pub async fn block_domain(pool: &PgPool, account_id: i64, domain: &str) -> Result<()> {
    let domain = crate::moderation::domain::normalize_domain(domain);
    if domain.is_empty() {
        return Err(Error::Validation("empty domain".to_string()));
    }
    sqlx::query(
        "INSERT INTO account_domain_blocks (account_id, domain) VALUES ($1, $2) \
         ON CONFLICT (account_id, domain) DO NOTHING",
    )
    .bind(account_id)
    .bind(domain)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove a user-level domain block.
pub async fn unblock_domain(pool: &PgPool, account_id: i64, domain: &str) -> Result<()> {
    sqlx::query("DELETE FROM account_domain_blocks WHERE account_id = $1 AND domain = $2")
        .bind(account_id)
        .bind(crate::moderation::domain::normalize_domain(domain))
        .execute(pool)
        .await?;
    Ok(())
}
