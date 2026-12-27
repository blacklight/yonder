//! Outbound pipeline — durable ledger + queue fan-out.
//!
//! Pubby's `OutboxProcessor` collects the recipient inboxes (followers
//! ∪ addressed inboxes, minus blocked domains) and calls our
//! [`DeliverFn`] once per inbox — that seam writes a `deliveries`
//! ledger row and enqueues `FederationDelivery` instead of performing
//! the HTTP POST inline. `async_delivery=false` keeps `publish`
//! enqueue-only, so outbound delivery survives restarts like every
//! other job.
//!
//! Relay fan-out rides the same seam: the first call for a public
//! activity also inserts one ledger row per `relays.inbox_url` (the
//! `UNIQUE (activity_id, inbox_url)` constraint makes both the ledger
//! and the enqueues idempotent).

use std::sync::Arc;

use pubby_sdk::handlers::DeliverFn;
use pubby_sdk::http::HttpClient;
use pubby_sdk::{audience, ActivityPubError};
use serde_json::{json, Value};
use sqlx::Row;

use crate::jobs::{JobContext, JobHandler, JobKind};
use crate::Result;

use super::actors::sync_block;
use super::{actors, ApContext};

/// Grace horizon (minutes) stamped on `deliveries.next_attempt_at`:
/// "the queue should have run this row by now". A `pending` row past
/// it means its `FederationDelivery` job was lost (enqueue failure or
/// a crash between the ledger insert and the enqueue) — the
/// [`FederationDeliverySweepJob`] re-enqueues it. The queue's own
/// backoff still schedules every real retry; this column is purely
/// the lost-job deadline the sweeper selects on.
const STALE_GRACE_MINUTES: i64 = 15;

/// Rows a single sweep run re-enqueues.
const SWEEP_BATCH: i64 = 200;

/// Activity types a Mastodon-style relay relays (FEP-ae0c) — the only
/// deliveries to a relay inbox that carry an LD-Signature.
const RELAYABLE_TYPES: [&str; 4] = ["Create", "Update", "Delete", "Move"];

/// Whether `activity` is one a relay would relay, and carries no
/// signature yet — the pure half of the LD-Signature gate (the other
/// half is the inbox's `accepted` relay state, checked in SQL).
fn relay_sign_eligible(activity: &Value) -> bool {
    let relayable = match activity.get("type").and_then(|v| v.as_str()) {
        Some(activity_type) => RELAYABLE_TYPES
            .iter()
            .any(|k| activity_type.eq_ignore_ascii_case(k)),
        None => false,
    };
    relayable && activity.get("signature").is_none()
}

/// The `DeliverFn` bound on every per-user handler: per collected
/// inbox → `deliveries(pending)` row + `FederationDelivery` job.
/// Duplicate ledger pairs are impossible (unique constraint), so a
/// re-published activity never double-delivers.
pub fn deliver_fn(ctx: &Arc<super::ApCore>) -> DeliverFn {
    let ctx = ctx.clone();
    Arc::new(move |inbox_url: &str, activity: &Value| {
        let ctx = ctx.clone();
        let inbox_url = inbox_url.to_string();
        let activity = activity.clone();
        if let Err(e) = sync_block(enqueue_delivery(&ctx, &inbox_url, &activity)) {
            tracing::error!(error = %e, inbox = %inbox_url, "delivery enqueue failed");
            // The ledger row is missing permanently — the sweep can
            // only revive rows that exist. Watched callers (the import
            // publication drain) see it and retry the publish.
            if let Some(id) = activity.get("id").and_then(|v| v.as_str()) {
                ctx.delivery_watch.fail(id);
            }
        }
    })
}

/// Insert the ledger row for (`activity`, `inbox`) and enqueue the job.
/// `INSERT … ON CONFLICT DO NOTHING RETURNING` gives the dedupe: only a
/// newly-created row enqueues. `pub(crate)` so the account-deletion
/// purge can address inboxes pubby's fan-out doesn't collect (remote
/// accounts the user followed).
pub(crate) async fn enqueue_delivery(
    ctx: &super::ApCore,
    inbox_url: &str,
    activity: &Value,
) -> Result<()> {
    enqueue_delivery_with_signer(ctx, inbox_url, activity, None).await
}

/// [`enqueue_delivery`] with an optional local signer override. Forwarded
/// remote activities keep their original author in the payload, but the
/// HTTP signature comes from the local actor forwarding them.
pub(crate) async fn enqueue_delivery_with_signer(
    ctx: &super::ApCore,
    inbox_url: &str,
    activity: &Value,
    signer_actor_id: Option<&str>,
) -> Result<()> {
    // Own inboxes never get an HTTP delivery — pubby's recipient
    // collection resolves every `to`/`cc` actor URL, local ones
    // included (mentioning a local user, or a self-mention). The
    // local account's rows are written by the posting path itself,
    // and an inbound self-POST would only hit the inbox dedupe.
    let local_prefix = format!("{}/", ctx.base_url.trim_end_matches('/'));
    if inbox_url.starts_with(&local_prefix) {
        return Ok(());
    }
    let activity_uri = activity
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if activity_uri.is_empty() {
        return Err(crate::Error::Internal(
            "deliver called for an activity without an id".to_string(),
        ));
    }
    let delivery_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at, signer_actor_id) \
         SELECT id, $2, now() + $3::int * interval '1 minute', $4 \
         FROM activities WHERE activity_id = $1 \
         ON CONFLICT ON CONSTRAINT uq_deliveries_activity_inbox DO NOTHING \
         RETURNING id",
    )
    .bind(activity_uri)
    .bind(inbox_url)
    .bind(STALE_GRACE_MINUTES)
    .bind(signer_actor_id)
    .fetch_optional(&ctx.db)
    .await?;

    // Pubby's `deliver_addressed` — the transport quote-revocation
    // `Delete`s use — deliberately does not store protocol messages in
    // the outbox. The ledger references `activities`, so backfill that
    // row once and retry the insert. A `None` caused by the ordinary
    // dedupe constraint leaves the existing row untouched.
    let mut delivery_id = delivery_id;
    if delivery_id.is_none() {
        let activity_stored: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM activities WHERE activity_id = $1)")
                .bind(activity_uri)
                .fetch_one(&ctx.db)
                .await?;
        if !activity_stored {
            super::storage::store_activity_sql(&ctx.db, activity_uri, activity).await?;
            delivery_id = sqlx::query_scalar(
                "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at, signer_actor_id) \
                 SELECT id, $2, now() + $3::int * interval '1 minute', $4 \
                 FROM activities WHERE activity_id = $1 \
                 ON CONFLICT ON CONSTRAINT uq_deliveries_activity_inbox DO NOTHING \
                 RETURNING id",
            )
            .bind(activity_uri)
            .bind(inbox_url)
            .bind(STALE_GRACE_MINUTES)
            .bind(signer_actor_id)
            .fetch_optional(&ctx.db)
            .await?;
        }
    }

    // Relay fan-out rides the first per-inbox call: public activities
    // also get one ledger row per accepted relay. Idempotent via the
    // same unique constraint.
    if ctx.config.federation.allow_relays && audience::is_public(activity) {
        let relay_rows = sqlx::query(
            "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at, signer_actor_id) \
             SELECT a.id, r.inbox_url, now() + $3::int * interval '1 minute', $4 \
             FROM activities a, relays r \
             WHERE a.activity_id = $1 AND r.state = 'accepted' AND r.inbox_url <> $2 \
             ON CONFLICT ON CONSTRAINT uq_deliveries_activity_inbox DO NOTHING \
             RETURNING id, inbox_url",
        )
        .bind(activity_uri)
        .bind(inbox_url)
        .bind(STALE_GRACE_MINUTES)
        .bind(signer_actor_id)
        .fetch_all(&ctx.db)
        .await?;
        for row in relay_rows {
            enqueue_one(
                ctx,
                row.get("id"),
                activity_uri,
                &row.get::<String, _>("inbox_url"),
            )
            .await?;
        }
    }

    if let Some(delivery_id) = delivery_id {
        enqueue_one(ctx, delivery_id, activity_uri, inbox_url).await?;
    }
    Ok(())
}

async fn enqueue_one(
    ctx: &super::ApCore,
    delivery_id: i64,
    activity_uri: &str,
    inbox_url: &str,
) -> Result<()> {
    ctx.dispatcher
        .enqueue(
            JobKind::FederationDelivery,
            json!({
                "delivery_id": delivery_id,
                "activity_id": activity_uri,
                "inbox_url": inbox_url,
            }),
        )
        .await?;
    Ok(())
}

/// Terminally cancel every still-pending delivery of one activity.
/// Used when a newer activity makes the queued copy meaningless (for
/// example `Undo{Follow}` superseding a not-yet-sent `Follow`). This is
/// not an attempt failure, so `attempts` is left unchanged; `failed` is
/// simply the ledger's only terminal non-success state.
pub(crate) async fn cancel_pending_activity_deliveries(
    db: &sqlx::PgPool,
    activity_uri: &str,
    reason: &str,
) -> Result<u64> {
    let updated = sqlx::query(
        "UPDATE deliveries d SET state = 'failed', last_error = $2, updated_at = now() \
         FROM activities a \
         WHERE d.activity_id = a.id AND a.activity_id = $1 AND d.state = 'pending'",
    )
    .bind(activity_uri)
    .bind(reason)
    .execute(db)
    .await?
    .rows_affected();
    Ok(updated)
}

/// Cancel queued wire copies of every local `Follow` from one actor to
/// one object (an actor, or a collection document for Tier-A collection
/// follows). `Undo{Follow}` must not race ahead of a still-queued Follow
/// only for the Follow retry budget to resurrect the relationship after
/// the withdrawal. Copies already being POSTed cannot be recalled, but
/// rows not yet claimed are terminally suppressed before the Undo is
/// published.
pub(crate) async fn cancel_pending_follow_deliveries(
    db: &sqlx::PgPool,
    follower_actor_id: &str,
    target_object_id: &str,
) -> Result<u64> {
    let updated = sqlx::query(
        "UPDATE deliveries d SET state = 'failed', \
             last_error = 'superseded by Undo(Follow)', updated_at = now() \
         FROM activities a \
         WHERE d.activity_id = a.id AND d.state = 'pending' \
           AND a.local AND a.type = 'Follow' \
           AND a.actor_id = $1 AND a.object_id = $2",
    )
    .bind(follower_actor_id)
    .bind(target_object_id)
    .execute(db)
    .await?
    .rows_affected();
    Ok(updated)
}

/// Publish an activity through a local account's handler: stores the
/// activity record and fans out through [`deliver_fn`]. `username` is
/// the local sender (the resolved handler signs as them).
pub async fn publish(ctx: &ApContext, username: &str, activity: &Value) -> Result<Value> {
    let handler = ctx
        .multi
        .for_username(username)
        .map_err(|e| crate::Error::Internal(format!("resolver failed: {e}")))?
        .ok_or_else(|| crate::Error::NotFound(format!("actor {username}")))?;
    let activity = activity.clone();
    actors::sync_call(move || handler.publish_activity(&activity))
        .await
        .map_err(crate::Error::Federation)
}

/// Publish an actor `Update` after a profile change (epic 09): drop
/// the stale handler-LRU entry first (it caches `ActorConfig`),
/// re-resolve so `get_actor_document` rebuilds with the current
/// fields (banner `image` included), then let pubby store the
/// `activities` row, invalidate its doc-cache prefixes and fan out to
/// follower inboxes through [`deliver_fn`].
pub async fn publish_actor_update(ctx: &ApContext, username: &str) -> Result<Value> {
    actors::invalidate_handlers(&ctx.handlers, Some(username));
    let handler = ctx
        .multi
        .for_username(username)
        .map_err(|e| crate::Error::Internal(format!("resolver failed: {e}")))?
        .ok_or_else(|| crate::Error::NotFound(format!("actor {username}")))?;
    let doc = handler.get_actor_document();
    actors::sync_call(move || handler.publish_actor_update(Some(&doc)))
        .await
        .map_err(crate::Error::Federation)
}

/// The document POSTed to `inbox_url`: the canonical stored activity,
/// or its `Note` variant when the inbox host advertises a
/// Mastodon-family NodeInfo software and the object is eligible
/// (features/mastodon-note-variants). Lookup failures and unknown
/// software fall back to the canonical document.
async fn document_for_inbox(ctx: &ApContext, inbox_url: &str, activity: Value) -> Value {
    let Some(domain) = super::moderation::actor_domain(inbox_url) else {
        return activity;
    };
    let software = super::nodeinfo::software_of(&ctx.core, &domain).await;
    if super::variants::is_mastodon_like_software(software.as_deref(), &ctx.core.config.federation)
    {
        if let Some(variant) = super::variants::note_variant(&activity) {
            return variant;
        }
    }
    activity
}

/// The `FederationDelivery` job handler: one signed POST per
/// (activity, inbox) pair, no pubby-level retries — the job backoff
/// owns retries and the ledger records the outcome.
pub struct FederationDeliveryJob {
    ctx: ApContext,
    /// JSON-LD context loader for relay LD-Signatures (FEP-ae0c) —
    /// built once so the fetched-context cache survives deliveries.
    /// Shared, because signing runs on the blocking pool and needs to
    /// move the loader into the closure.
    ld_loader: std::sync::Arc<pubby_sdk::jsonld::ContextLoader>,
}

impl FederationDeliveryJob {
    /// Create the handler bound to `ctx`.
    pub fn new(ctx: ApContext) -> Self {
        let ld_loader =
            std::sync::Arc::new(pubby_sdk::jsonld::ContextLoader::new(http_client(&ctx)));
        FederationDeliveryJob { ctx, ld_loader }
    }

    /// FEP-ae0c (Mastodon relay protocol): a relayed `Create`/`Update`/
    /// `Delete`/`Move` MUST carry an LD-Signature (`RsaSignature2017`)
    /// so the relay can attribute the content to the original author
    /// without refetching. Deliveries to an accepted relay's inbox get
    /// one signed by the delivering local actor, over the exact
    /// document POSTed (after the Note-variant swap). A signing failure
    /// degrades to an unsigned delivery — the relay's answer decides.
    async fn maybe_ld_sign_relay(
        &self,
        db: &sqlx::PgPool,
        inbox_url: &str,
        activity: Value,
        private_key: &rsa::RsaPrivateKey,
        key_id: &str,
    ) -> Result<Value> {
        let relayed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM relays WHERE inbox_url = $1 AND state = 'accepted')",
        )
        .bind(inbox_url)
        .fetch_one(db)
        .await?;
        if !relayed || !relay_sign_eligible(&activity) {
            return Ok(activity);
        }
        // Signing is synchronous and its JSON-LD canonicalization may
        // fetch remote contexts over the blocking HTTP client — keep it
        // off the async worker, like every other pubby sync call.
        let loader = self.ld_loader.clone();
        let key = private_key.clone();
        let key_id = key_id.to_string();
        let unsigned = activity.clone();
        let signed = crate::activitypub::actors::sync_call(move || {
            pubby_sdk::crypto::proofs::sign_ld_signature(&unsigned, &key, &key_id, &loader)
        })
        .await;
        match signed {
            Ok(signed) => Ok(signed),
            Err(e) => {
                tracing::warn!(error = %e, inbox = %inbox_url, "relay LD-Signature failed; delivering unsigned");
                Ok(activity)
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::jobs::JobHandler for FederationDeliveryJob {
    async fn run(&self, ctx: &crate::jobs::JobContext, payload: &Value) -> Result<()> {
        let delivery_id = payload
            .get("delivery_id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| {
                crate::Error::Validation("delivery job lacks delivery_id".to_string())
            })?;
        let row = sqlx::query(
            "SELECT d.id, d.inbox_url, d.attempts, d.signer_actor_id, a.object, a.actor_id \
             FROM deliveries d JOIN activities a ON a.id = d.activity_id \
             WHERE d.id = $1 AND d.state = 'pending'",
        )
        .bind(delivery_id)
        .fetch_optional(&ctx.db)
        .await?;
        let Some(row) = row else {
            // Already settled (sent/failed) or the activity was deleted.
            return Ok(());
        };
        // Lease: push the lost-job deadline out while this attempt runs
        // so the sweep doesn't requeue a row a worker already owns.
        sqlx::query(
            "UPDATE deliveries SET next_attempt_at = now() + $2::int * interval '1 minute' \
             WHERE id = $1 AND state = 'pending'",
        )
        .bind(delivery_id)
        .bind(STALE_GRACE_MINUTES)
        .execute(&ctx.db)
        .await?;
        let inbox_url: String = row.get("inbox_url");
        let attempts: i32 = row.get("attempts");
        let activity: Value = row.get("object");
        let actor_id: String = row.get("actor_id");
        let signer_actor_id: String = row
            .get::<Option<String>, _>("signer_actor_id")
            .unwrap_or_else(|| actor_id.clone());
        // Delivery-time moderation check: a domain suspended (or, under
        // an allowlist, not allowed) after the ledger row landed must
        // not receive traffic. `failed`, not retried — a suspension
        // lifted later only affects new rows.
        if let Some(domain) = super::moderation::actor_domain(&inbox_url) {
            if super::moderation::is_blocked(&ctx.db, &ctx.config, &domain).await? {
                Self::mark_failed(&ctx.db, delivery_id, "domain is blocked").await?;
                tracing::info!(domain, inbox = %inbox_url, "delivery skipped: domain blocked");
                return Ok(());
            }
        }

        // Mastodon-family hosts discard the body of `Page`/`Article`/
        // `Event` objects — deliveries to them carry the `Note` variant
        // with the title folded into the content. The canonical
        // document is unchanged everywhere else, including the object
        // GET (features/mastodon-note-variants). The lookup is cached
        // in Redis, so retries don't refetch.
        let activity = document_for_inbox(&self.ctx, &inbox_url, activity).await;

        // The instance actor's canonical handler URI (`{base}/ap/actor`)
        // matches no `accounts.actor_id` — resolve its key by username and
        // sign with the handler's keyId (the URI WebFinger advertises).
        // Per-user activities keep the `{actor_id}#main-key` shape. A
        // forwarded remote activity instead uses the local forwarding
        // actor recorded on the ledger row; the payload's `actor` remains
        // the original remote author.
        let (pem, ed25519_pem, key_id) = if signer_actor_id == self.ctx.multi.instance.actor_id {
            let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT private_key_pem, ed25519_private_key_pem FROM accounts \
                 WHERE username = $1 AND domain IS NULL",
            )
            .bind(actors::INSTANCE_USERNAME)
            .fetch_optional(&ctx.db)
            .await?;
            let (pem, ed25519_pem) = row.unwrap_or_default();
            (pem, ed25519_pem, self.ctx.multi.instance.key_id.clone())
        } else {
            let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT private_key_pem, ed25519_private_key_pem FROM accounts \
                 WHERE actor_id = $1 AND domain IS NULL",
            )
            .bind(&signer_actor_id)
            .fetch_optional(&ctx.db)
            .await?;
            let (pem, ed25519_pem) = row.unwrap_or_default();
            (pem, ed25519_pem, format!("{signer_actor_id}#main-key"))
        };
        let Some(pem) = pem else {
            // The instance actor signs its own deliveries; a missing key
            // is unrecoverable — mark failed rather than retry forever.
            Self::mark_failed(
                &ctx.db,
                delivery_id,
                "signer account or private key missing",
            )
            .await?;
            return Ok(());
        };
        let private_key = pubby_sdk::crypto::keys::load_private_key(&pem)
            .map_err(|e| crate::Error::Internal(format!("bad actor key: {e}")))?;
        let http = http_client(&self.ctx);
        let user_agent = self.ctx.core.config.federation.user_agent.clone();
        let scheme = self.ctx.core.config.federation.signature_scheme.into();
        // FEP-ae0c: relay inboxes of accepted relays get an embedded
        // LD-Signature on the relayable types, signed by this delivery's
        // signer over the exact document about to be POSTed. Only
        // locally-authored activities: a forwarded remote activity's
        // LD-Signature creator (the local forwarder) would not belong to
        // the payload's remote author, so the relay would reject it.
        let activity = if actor_id == signer_actor_id {
            self.maybe_ld_sign_relay(&ctx.db, &inbox_url, activity, &private_key, &key_id)
                .await?
        } else {
            activity
        };
        // The Ed25519 key is advertised as `<actor_id>#ed25519-key`, next to
        // the `<actor_id>#main-key` RSA key the signer's keyId is built from.
        let ed25519 = ed25519_pem
            .map(|pem| {
                pubby_sdk::crypto::load_ed25519_private_key(&pem)
                    .map(|key| pubby_sdk::crypto::Ed25519Identity {
                        key_id: format!("{}#ed25519-key", key_id.trim_end_matches("#main-key")),
                        key,
                    })
                    .map_err(|e| crate::Error::Internal(format!("bad ed25519 key: {e}")))
            })
            .transpose()?;

        let attempt = actors::sync_call(move || {
            pubby_sdk::deliver_activity(
                &activity,
                &inbox_url,
                &key_id,
                &private_key,
                Some(&user_agent),
                &http,
                scheme,
                ed25519.as_ref(),
            )
        })
        .await;

        match attempt {
            Ok(status) if (200..300).contains(&status) => {
                sqlx::query(
                    "UPDATE deliveries SET state = 'sent', attempts = attempts + 1, \
                     delivered_at = now(), updated_at = now() WHERE id = $1",
                )
                .bind(delivery_id)
                .execute(&ctx.db)
                .await?;
                Ok(())
            }
            // Permanent rejections (gone, unauthorized, malformed
            // routes) never heal on retry — mark the ledger row
            // `failed` on the first attempt instead of burning the
            // whole retry budget against a dead inbox.
            Ok(status) if permanent_delivery_status(status) => {
                Self::mark_failed(&ctx.db, delivery_id, &format!("HTTP {status}")).await
            }
            Ok(status) => {
                self.mark_retry(&ctx.db, delivery_id, attempts, &format!("HTTP {status}"))
                    .await
            }
            Err(e) if permanent_delivery_error(&e) => {
                Self::mark_failed(&ctx.db, delivery_id, &e.to_string()).await
            }
            Err(e) => {
                self.mark_retry(&ctx.db, delivery_id, attempts, &e.to_string())
                    .await
            }
        }
    }
}

impl FederationDeliveryJob {
    /// Mark the ledger row `failed` — terminal outcomes (suspension,
    /// permanent HTTP rejections, missing keys) skip the retry budget.
    async fn mark_failed(db: &sqlx::PgPool, delivery_id: i64, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE deliveries SET state = 'failed', attempts = attempts + 1, \
             last_error = $2, updated_at = now() WHERE id = $1",
        )
        .bind(delivery_id)
        .bind(error)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Record the failed attempt; the last budgeted attempt flips the
    /// row to `failed` instead of returning `Err` (which would
    /// dead-letter an already-marked delivery).
    ///
    /// Ledger `attempts`/`next_attempt_at` track the envelope's own
    /// counter only loosely — the Redis backoff schedules the real
    /// retry; the columns' job is bookkeeping plus marking the
    /// lost-job deadline the sweep selects on.
    async fn mark_retry(
        &self,
        db: &sqlx::PgPool,
        delivery_id: i64,
        attempts: i32,
        error: &str,
    ) -> Result<()> {
        let max = self.ctx.core.config.jobs.max_attempts as i32;
        if attempts + 1 >= max {
            sqlx::query(
                "UPDATE deliveries SET state = 'failed', attempts = attempts + 1, \
                 last_error = $2, updated_at = now() WHERE id = $1",
            )
            .bind(delivery_id)
            .bind(error)
            .execute(db)
            .await?;
            Ok(())
        } else {
            sqlx::query(
                "UPDATE deliveries SET attempts = attempts + 1, last_error = $2, \
                 next_attempt_at = now() + $3::int * interval '1 minute', \
                 updated_at = now() WHERE id = $1",
            )
            .bind(delivery_id)
            .bind(error)
            .bind(STALE_GRACE_MINUTES)
            .execute(db)
            .await?;
            Err(crate::Error::Internal(format!("delivery failed: {error}")))
        }
    }
}

/// `JobKind::FederationDeliverySweep` — re-enqueue `deliveries` rows
/// still `pending` past `next_attempt_at`: their queue entry was lost
/// (enqueue failure, or a crash between the ledger insert and the
/// enqueue). The row's deadline is bumped *before* re-enqueueing so a
/// slow retry doesn't get swept twice; delivery remains idempotent
/// because the job settles on `state`. Runs on
/// `federation.delivery_sweep_schedule` (cron).
pub struct FederationDeliverySweepJob;

#[async_trait::async_trait]
impl JobHandler for FederationDeliverySweepJob {
    async fn run(&self, ctx: &JobContext, _payload: &Value) -> Result<()> {
        let rows = sqlx::query(
            "UPDATE deliveries SET \
                 next_attempt_at = now() + $1::int * interval '1 minute', updated_at = now() \
             WHERE id IN ( \
                 SELECT id FROM deliveries \
                 WHERE state = 'pending' AND next_attempt_at < now() \
                 ORDER BY id LIMIT $2 \
             ) AND state = 'pending' \
             RETURNING id, inbox_url, \
                 (SELECT activity_id FROM activities a \
                  WHERE a.id = deliveries.activity_id) AS activity_uri",
        )
        .bind(STALE_GRACE_MINUTES)
        .bind(SWEEP_BATCH)
        .fetch_all(&ctx.db)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        tracing::info!(requeued = rows.len(), "sweeping stale pending deliveries");
        let dispatcher = crate::jobs::Dispatcher::new(&ctx.redis, &ctx.config.jobs);
        for row in rows {
            let activity_uri: Option<String> = row.get("activity_uri");
            let Some(activity_uri) = activity_uri else {
                continue;
            };
            dispatcher
                .enqueue(
                    JobKind::FederationDelivery,
                    json!({
                        "delivery_id": row.get::<i64, _>("id"),
                        "activity_id": activity_uri,
                        "inbox_url": row.get::<String, _>("inbox_url"),
                    }),
                )
                .await?;
        }
        Ok(())
    }
}

/// A `pubby` `HttpClient` honoring `federation.allow_private_targets`
/// and the configured timeout.
pub fn http_client(ctx: &ApContext) -> HttpClient {
    http_client_with_timeout(
        ctx,
        std::time::Duration::from_secs(ctx.core.config.federation.request_timeout_seconds),
    )
}

/// [`http_client`] with an explicit per-request timeout, clamped to
/// `federation.request_timeout_seconds` — callers with a tighter
/// budget (an inline `/context` walk's remaining deadline, an
/// interactive lookup) shrink the ureq global timeout instead of
/// letting one slow origin stall the request past it.
pub fn http_client_with_timeout(ctx: &ApContext, timeout: std::time::Duration) -> HttpClient {
    http_client_core_with_timeout(&ctx.core, timeout)
}

/// [`http_client_with_timeout`] for callers that only hold the shared
/// core — inbound group Announce trust fetches run inside pubby's
/// synchronous hook, where the outer [`ApContext`] is unavailable.
pub fn http_client_core_with_timeout(
    core: &super::ApCore,
    timeout: std::time::Duration,
) -> HttpClient {
    let timeout = timeout.min(std::time::Duration::from_secs(
        core.config.federation.request_timeout_seconds,
    ));
    if core.config.federation.allow_private_targets {
        HttpClient::new_relaxed(timeout)
    } else {
        HttpClient::new(timeout)
    }
}

/// Errors that retries cannot fix: signing/key failures and SSRF
/// rejections fail immediately instead of burning the retry budget.
pub(crate) fn permanent_delivery_error(e: &ActivityPubError) -> bool {
    match e {
        ActivityPubError::InvalidValue(_) | ActivityPubError::SignatureVerification(_) => true,
        ActivityPubError::General(m) => m.contains("unsafe") || m.contains("private"),
        _ => false,
    }
}

/// HTTP responses that mean "don't come back": every 4xx except
/// `408 Request Timeout` and `429 Too Many Requests` (both
/// transient-shaped). 5xx and network errors keep the retry path.
pub(crate) fn permanent_delivery_status(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 429
}

#[cfg(test)]
mod tests {
    use super::{permanent_delivery_status, relay_sign_eligible};
    use serde_json::json;

    #[test]
    fn permanent_delivery_status_classification() {
        for permanent in [400, 401, 403, 404, 405, 410, 422] {
            assert!(permanent_delivery_status(permanent), "{permanent}");
        }
        for transient in [200, 202, 301, 408, 429, 500, 502, 503] {
            assert!(!permanent_delivery_status(transient), "{transient}");
        }
    }

    #[test]
    fn relay_sign_eligible_gates_type_and_existing_signature() {
        for ty in ["Create", "Update", "Delete", "Move"] {
            assert!(relay_sign_eligible(&json!({"type": ty})), "{ty}");
        }
        // Case-insensitive, like the rest of the type matching.
        assert!(relay_sign_eligible(&json!({"type": "create"})));
        for ty in ["Follow", "Accept", "Announce", "Like", "Undo"] {
            assert!(!relay_sign_eligible(&json!({"type": ty})), "{ty}");
        }
        assert!(!relay_sign_eligible(&json!({})));
        // Never double-sign: an activity that already carries a
        // signature (e.g. a forwarded one) is left alone.
        assert!(!relay_sign_eligible(&json!({
            "type": "Create",
            "signature": {"type": "RsaSignature2017"},
        })));
    }
}
