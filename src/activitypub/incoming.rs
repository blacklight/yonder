//! Inbound pipeline — the `FederationIncoming` worker, the
//! `on_activity` side-effect hook, `on_interaction_received` fan-out
//! and the `RemoteActorFetch` job.
//!
//! The route side ([`super::inbox`]) validated, deduped and verified
//! the signature at receipt; the worker resolves the addressed handler
//! (`for_username`/`for_addressees` + the instance-actor fallback) and
//! runs pubby's `process_inbox_activity` — `on_activity`, then the
//! built-in dispatch (Follow/Accept/Reject settling, Undo, Create,
//! Like, Announce, Delete, Update, QuoteRequest) — inside
//! `block_in_place` since every step is sync. Signature verification is
//! repeated here only for jobs the route couldn't verify (`verified`
//! absent or false — legacy rows, or a transient key-fetch failure at
//! receipt); jobs verified at the edge skip it, so queue lag can no
//! longer expire the 300-second signed-Date window.
//!
//! `on_activity` is the seam for the activity types pubby doesn't
//! cover — `Move`, `Flag`, `Add`, `Remove`, `Block` land here and
//! answer `Handled`; everything pubby covers answers `PassThrough`
//! (hook errors also pass through rather than losing the activity).

use std::collections::HashMap;
use std::sync::Arc;

use pubby_sdk::handlers::inbox::{OnActivityReceived, OnInteractionReceived};
use pubby_sdk::{Activity, ActivityDisposition, ActivityPubStorage, Interaction, InteractionType};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::jobs::{Dispatcher, JobContext, JobHandler, JobKind};
use crate::Result;

use super::actors::{sync_block, sync_call};
use super::{ApContext, ApCore};

/// `JobKind::FederationIncoming` — verify and process one queued
/// inbound activity.
pub struct FederationIncomingJob {
    ctx: ApContext,
}

impl FederationIncomingJob {
    /// Create the handler bound to `ctx`.
    pub fn new(ctx: ApContext) -> Self {
        FederationIncomingJob { ctx }
    }
}

#[async_trait::async_trait]
impl JobHandler for FederationIncomingJob {
    async fn run(&self, _ctx: &JobContext, payload: &Value) -> Result<()> {
        let activity = payload
            .get("activity")
            .cloned()
            .ok_or_else(|| crate::Error::Validation("incoming job lacks activity".to_string()))?;
        let path = payload
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("/ap/inbox")
            .to_string();
        let headers: HashMap<String, String> = payload
            .get("headers")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let body = payload
            .get("body_hex")
            .and_then(|v| v.as_str())
            .and_then(|h| hex::decode(h).ok())
            .unwrap_or_default();

        let username = payload.get("username").and_then(|v| v.as_str());
        let handler = match username {
            Some(u) => match self.ctx.multi.for_username(u) {
                Ok(Some(h)) => h,
                // Unknown or suspended local actor — drop the activity.
                Ok(None) => return Ok(()),
                Err(e) => return Err(crate::Error::Internal(format!("resolver failed: {e}"))),
            },
            None => match self.ctx.multi.for_addressees(&activity) {
                Ok(h) => h,
                Err(e) => return Err(crate::Error::Internal(format!("resolver failed: {e}"))),
            },
        };

        // `verified` is set by the inbox route when the signature
        // checked out at receipt; jobs without it (legacy rows,
        // transient key-fetch failures) are verified here instead.
        let skip_verification = payload
            .get("verified")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let result = sync_call(move || {
            handler.process_inbox_activity(
                &activity,
                "POST",
                &path,
                Some(&headers),
                Some(&body),
                skip_verification,
            )
        })
        .await;
        match result {
            Err(e) if permanent_inbound_error(&e) => {
                // Signature and other permanent verification failures
                // never heal on retry — audit and drop. The dedupe row
                // is also released: it was written before verification,
                // so keeping it would permanently shadow a
                // correctly-signed redelivery of the same id (e.g.
                // after the remote rotates keys).
                tracing::warn!(error = %e, "inbound activity failed verification");
                let activity_id = activity_id_of(payload);
                if !activity_id.is_empty() {
                    sqlx::query(
                        "DELETE FROM activities \
                         WHERE activity_id = $1 AND NOT local AND processed_at IS NULL",
                    )
                    .bind(activity_id)
                    .execute(&self.ctx.core.db)
                    .await?;
                }
                Ok(())
            }
            Err(e) => Err(crate::Error::Federation(e)),
            Ok(_) => {
                let activity_id = activity_id_of(payload);
                if !activity_id.is_empty() {
                    sqlx::query(
                        "UPDATE activities SET processed_at = now() \
                         WHERE activity_id = $1 AND NOT local AND processed_at IS NULL",
                    )
                    .bind(activity_id)
                    .execute(&self.ctx.core.db)
                    .await?;
                }
                Ok(())
            }
        }
    }
}

/// Inbound failures a retry can never fix: bad signatures, untrusted
/// attribution, malformed payloads and unparseable actor keys. These
/// drop (with the dedupe row released) instead of burning the
/// envelope's retry budget — a redelivery fails the same way.
fn permanent_inbound_error(e: &pubby_sdk::ActivityPubError) -> bool {
    use pubby_sdk::ActivityPubError::*;
    match e {
        SignatureVerification(_)
        | AttributionMismatch(_)
        | InvalidValue(_)
        | Json(_)
        | Unsupported(_) => true,
        // Pubby surfaces unparseable `publicKeyPem` material as a
        // `General` wrap of the pkcs#8 error — permanent until the
        // remote fixes its key document.
        General(m) => m.contains("invalid public key"),
        _ => false,
    }
}

/// The dedupe `activity_id` the inbox route stamped — payload or the
/// embedded `id`.
fn activity_id_of(payload: &Value) -> &str {
    payload
        .get("activity_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("activity")
                .and_then(|a| a.get("id"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
}

/// The `on_activity` hook bound on every handler: `Move`/`Flag`/
/// `Add`/`Remove`/`Block` are consumed here (`Handled`); everything
/// pubby dispatches natively passes through. Errors log and pass
/// through — a broken side-effect must not drop the activity.
pub fn on_activity_fn(core: &Arc<ApCore>) -> OnActivityReceived {
    let core = core.clone();
    Arc::new(move |activity: &Activity, raw: &Value| {
        // Create/Update/Delete of status objects materialize into
        // `statuses` rows (epic 12) — PassThrough keeps pubby's
        // interaction bookkeeping intact.
        if matches!(
            activity.activity_type.as_str(),
            "Create" | "Update" | "Delete"
        ) {
            // A poll ballot is consumed here: pubby's `handle_create`
            // would otherwise store it as a reply interaction and fan
            // out a mention notification to the poll author.
            if activity.activity_type == "Create"
                && sync_block(crate::posts::polls::ingest_remote_vote(
                    &core,
                    &activity.actor,
                    raw.get("object").unwrap_or(&Value::Null),
                ))
            {
                return Ok(ActivityDisposition::Handled);
            }
            // `handle` logs its own failures and never errors the
            // hook — PassThrough keeps pubby's dispatch intact.
            sync_block(crate::posts::remote::handle(&core, activity, raw));
            if activity.activity_type == "Create" {
                if let Err(e) = sync_block(crate::groups::inbound::on_create(&core, activity, raw))
                {
                    tracing::warn!(error = %e, "group Create admission failed");
                }
            }
            if activity.activity_type == "Delete" {
                if let Err(e) = sync_block(crate::groups::inbound::on_delete(&core, activity, raw))
                {
                    tracing::warn!(error = %e, "group Delete handling failed");
                }
                if let Err(e) = sync_block(super::quote_policy::forward_revocation(
                    &core, activity, raw,
                )) {
                    tracing::warn!(error = %e, "quote revocation forwarding failed");
                }
            }
            // Catodon-style `inviteTo` DMs — self-guards on the
            // extension property; logs and swallows its own errors.
            if activity.activity_type == "Create" {
                sync_block(crate::events::dm_invites::on_note(&core, activity, raw));
            }
            if activity.activity_type == "Update" {
                if let Err(e) = sync_block(handle_actor_update(&core, activity, raw)) {
                    tracing::warn!(error = %e, "actor Update side-effect failed");
                }
            }
            // Collection lifecycle objects are consumed here and
            // processed asynchronously — the hook only verifies and
            // enqueues. A failure passes through like every other
            // side-effect error: pubby's dispatch ignores the
            // non-Note object either way.
            match sync_block(handle_collection_lifecycle(&core, activity, raw)) {
                Ok(true) => return Ok(ActivityDisposition::Handled),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "collection lifecycle routing failed");
                }
            }
            return Ok(ActivityDisposition::PassThrough);
        }
        // Event RSVPs (FEP-8a8e): Join/Leave/TentativeAccept/Ignore
        // plus the Accept/Reject branches that answer our Invites or
        // outbound Joins. Non-event objects return `false` and fall
        // through to pubby's dispatch.
        if matches!(
            activity.activity_type.as_str(),
            "Join" | "Leave" | "TentativeAccept" | "Ignore"
        ) {
            match sync_block(crate::events::inbound::handle_activity(
                &core, activity, raw,
            )) {
                Ok(true) => return Ok(ActivityDisposition::Handled),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "event rsvp handling failed");
                    return Ok(ActivityDisposition::Handled);
                }
            }
        }
        // Interactions (epic 13/§14): Like/Dislike/Announce/EmojiReact normalize
        // into favourites/boost/reaction rows + counters; EmojiReact
        // answers Handled (pubby's dispatch ignores unknown types).
        // Accept/Reject pass through after follow-response settlement
        // — event RSVP branches run first and claim their objects.
        if matches!(
            activity.activity_type.as_str(),
            "Like" | "Dislike" | "Announce" | "EmojiReact" | "Undo" | "Accept" | "Reject"
        ) {
            if matches!(
                activity.activity_type.as_str(),
                "Undo" | "Accept" | "Reject"
            ) {
                match sync_block(handle_collection_follow_response_or_undo(
                    &core, activity, raw,
                )) {
                    Ok(true) => return Ok(ActivityDisposition::Handled),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "collection follow response handling failed");
                        return Ok(ActivityDisposition::Handled);
                    }
                }
            }
            if matches!(activity.activity_type.as_str(), "Accept" | "Reject") {
                let kind = if activity.activity_type == "Accept" {
                    crate::events::rsvp::RemoteResponseKind::Accept
                } else {
                    crate::events::rsvp::RemoteResponseKind::Reject
                };
                match sync_block(crate::events::inbound::handle_response(
                    &core, activity, raw, kind,
                )) {
                    Ok(true) => return Ok(ActivityDisposition::Handled),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "event response handling failed");
                        return Ok(ActivityDisposition::Handled);
                    }
                }
            }
            // `interactions::inbound` owns shared-inbox settlement in
            // one transaction: the pending row is deleted with its
            // `collection_only` flag and the landed follow is inserted
            // with that same flag, so a redelivered Accept has no repair
            // window to close here.
            return crate::interactions::inbound::handle(&core, activity, raw);
        }
        // Friendica/Hubzilla event invitations — materialize the
        // event and record `invited` participation rows. Returns
        // `Handled` only for event invites; other `Invite` objects
        // (groups, actors) fall through to the default dispatch.
        if activity.activity_type == "Invite" {
            match sync_block(crate::events::remote::handle_invite(&core, activity, raw)) {
                Ok(true) => return Ok(ActivityDisposition::Handled),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "Invite ingest failed");
                    return Ok(ActivityDisposition::Handled);
                }
            }
        }
        // Social graph (epic 14): `Follow` stays PassThrough (pubby
        // stores the follower/request — the hook just schedules the
        // notification settle); `Block` severs the local follow.
        if activity.activity_type == "Follow" {
            match sync_block(handle_collection_follow(&core, activity, raw)) {
                Ok(true) => return Ok(ActivityDisposition::Handled),
                Ok(false) => {}
                Err(e) => {
                    // Unlike a negative authorization answer, a storage
                    // or delivery failure here is transient work the
                    // inbox job may retry. Dropping it as Handled would
                    // strand an otherwise acceptable Tier-A subscription.
                    tracing::warn!(error = %e, "collection Follow handling failed");
                    return Err(pubby_sdk::ActivityPubError::General(e.to_string()));
                }
            }
            return crate::social::inbound::handle_follow(&core, activity, raw)
                .map_err(|e| pubby_sdk::ActivityPubError::General(e.to_string()));
        }
        if activity.activity_type == "Block" {
            return crate::social::inbound::handle_block(&core, activity, raw)
                .map_err(|e| pubby_sdk::ActivityPubError::General(e.to_string()));
        }
        let outcome = match activity.activity_type.as_str() {
            "Move" => sync_block(handle_move(&core, activity, raw)),
            "Flag" => sync_block(handle_flag(&core, activity, raw)),
            "Add" | "Remove" => sync_block(handle_add_remove(&core, activity, raw)),
            _ => return Ok(ActivityDisposition::PassThrough),
        };
        match outcome {
            Ok(()) => Ok(ActivityDisposition::Handled),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    activity_type = %activity.activity_type,
                    "on_activity side-effect failed; passing through"
                );
                Ok(ActivityDisposition::PassThrough)
            }
        }
    })
}

/// `Move` — an actor claims it migrated. Only the cheap checks run
/// inline (this callback is synchronous and network I/O isn't allowed
/// here): an actor may only move *itself* (`actor == object`), the
/// `target` must differ, and the origin must not be a local account
/// (local moves go through `/api/v1/yonder/move`). Everything else is
/// deferred to `MigrateFollowers`, which verifies the target's fresh
/// `alsoKnownAs` before migrating any local follower. **No** database
/// writes happen here — in particular no `account_aliases` rows: an
/// unverified `Move` must not alias a foreign actor onto a local
/// account.
pub async fn handle_move(core: &Arc<ApCore>, activity: &Activity, raw: &Value) -> Result<()> {
    let extract_url = |field: &str| {
        raw.get(field)
            .and_then(|v| v.as_str().or_else(|| v.get("id").and_then(|i| i.as_str())))
            .map(str::to_string)
    };
    // An actor may only move itself: `object` (the account moved) must
    // exist and equal the signer `actor`, and `target` must differ.
    // Signature verification already proved `activity.actor` is the
    // sender.
    let (Some(object_url), Some(target_url)) = (extract_url("object"), extract_url("target"))
    else {
        return Ok(());
    };
    if activity.actor.is_empty() || object_url != activity.actor || target_url == activity.actor {
        return Ok(());
    }
    let origin_is_local: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE actor_id = $1 AND domain IS NULL)",
    )
    .bind(&activity.actor)
    .fetch_one(&core.db)
    .await?;
    if origin_is_local {
        return Ok(());
    }
    core.dispatcher
        .enqueue(
            JobKind::MigrateFollowers,
            json!({
                "direction": "remote",
                "origin_actor": activity.actor,
                "target_actor": target_url,
                "activity_id": activity.id,
            }),
        )
        .await?;
    Ok(())
}

/// `Update{Person}` — the activity carries the full actor document,
/// so a remote profile edit (fields, bio, avatar) refreshes the
/// `accounts` row immediately instead of waiting out the actor-cache
/// TTL. Ownership gate: `object.id` must equal the signer — anything
/// else is a spoof attempt and is dropped.
async fn handle_actor_update(core: &Arc<ApCore>, activity: &Activity, raw: &Value) -> Result<()> {
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    let is_actor = object
        .get("type")
        .and_then(|v| v.as_str())
        .map(|t| crate::search::resolve::ACTOR_TYPES.contains(&t))
        .unwrap_or(false);
    if !is_actor {
        return Ok(());
    }
    if object.get("id").and_then(|v| v.as_str()) != Some(activity.actor.as_str()) {
        tracing::warn!(actor = %activity.actor, "spoofed actor Update dropped");
        return Ok(());
    }
    let account_id = super::storage::upsert_remote_actor_row(
        &core.db,
        &core.config,
        &activity.actor,
        &object,
        &core.dispatcher,
    )
    .await?;
    // An actor Update can change `attachment[]` — queue the `rel="me"`
    // pass so changed link fields get verified without waiting for a
    // profile read (unchanged fields keep their stamps via the upsert
    // carry-over).
    if let (Some(id), true) = (
        account_id,
        object
            .get("attachment")
            .and_then(|a| a.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false),
    ) {
        if let Err(e) =
            crate::users::profile::enqueue_verification_forced(&core.redis, &core.config.jobs, id)
                .await
        {
            tracing::warn!(actor = %activity.actor, error = %e, "profile-link verify enqueue failed");
        }
    }
    Ok(())
}

/// `Flag` — one `reports` row per resolvable object URL, reporter =
/// the remote actor. An object resolves to an existing
/// `accounts.actor_id` (→ `target_account_id`) or an existing
/// `statuses.uri` (→ the status's author + `status_id`); anything else
/// is skipped — objects are usually status URIs and fabricating
/// `accounts` rows for them would pollute the table. The reporter's
/// domain policy applies: `reject_reports` (or a full `suspend`)
/// drops the Flag silently. Admins/mods are notified per row.
pub async fn handle_flag(core: &Arc<ApCore>, activity: &Activity, raw: &Value) -> Result<()> {
    let db = &core.db;
    if let Some(domain) = super::moderation::actor_domain(&activity.actor) {
        if crate::moderation::blocks::rejects_reports(db, &domain)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, domain, "reject_reports check failed; accepting");
                false
            })
        {
            tracing::info!(domain, "dropping inbound Flag: reject_reports");
            return Ok(());
        }
    }
    let comment: String = raw
        .get("content")
        .or_else(|| raw.get("summary"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(std::cmp::min(
            core.config.content.max_report_comment as usize,
            crate::moderation::reports::COMMENT_MAX_CHARS,
        ))
        .collect();
    // The shared stub helper absorbs a (domain, username) collision
    // with a stale alias row — a bare `ON CONFLICT (actor_id)` would
    // abort the whole Flag handler.
    super::lookup::upsert_remote_stub_row(db, &core.config, &activity.actor, &core.dispatcher)
        .await?;

    for object_url in str_list(raw.get("object")) {
        let account_id: Option<i64> =
            sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
                .bind(&object_url)
                .fetch_optional(db)
                .await?;
        let (target_account_id, status_id) = match account_id {
            Some(id) => (id, None),
            None => match sqlx::query_as::<_, (i64, i64)>(
                "SELECT id, account_id FROM statuses WHERE uri = $1",
            )
            .bind(&object_url)
            .fetch_optional(db)
            .await?
            {
                Some((status_id, author_id)) => (author_id, Some(status_id)),
                None => {
                    tracing::debug!(
                        object = %object_url,
                        "flag object not resolvable; skipped"
                    );
                    continue;
                }
            },
        };
        let report_id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO reports (account_id, target_account_id, status_id, category, comment) \
             SELECT ra.id, $2, $3, 'other', $4 \
             FROM accounts ra WHERE ra.actor_id = $1 \
             RETURNING id",
        )
        .bind(&activity.actor)
        .bind(target_account_id)
        .bind(status_id)
        .bind(&comment)
        .fetch_optional(db)
        .await?;
        if let Some(report_id) = report_id {
            // Best-effort — a notification failure must not drop the
            // stored report.
            if let Err(e) =
                crate::notifications::notify_report(db, &core.dispatcher, report_id).await
            {
                tracing::warn!(error = %e, report_id, "admin.report fan-out failed");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tier-A collection subscriptions
// ---------------------------------------------------------------------------

fn value_uri(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| {
        v.as_str()
            .or_else(|| v.get("id").and_then(|id| id.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// `(username, collection id)` when `uri` is this instance's canonical
/// collection-document shape. Query strings and fragments are ignored;
/// unknown ids still count as local collection URLs so the inbound arm
/// can answer with a `Reject` rather than falling into actor-follow
/// dispatch.
fn local_collection_ref(core: &ApCore, uri: &str) -> Option<(String, i64)> {
    let base = core.base_url.trim_end_matches('/');
    let rest = uri.strip_prefix(base)?;
    if !rest.starts_with('/') {
        return None;
    }
    let rest = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches('/');
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        ["ap", "users", username, "collections", id] => {
            id.parse::<i64>().ok().map(|id| (username.to_string(), id))
        }
        _ => None,
    }
}

#[derive(Debug)]
struct LocalCollectionTarget {
    id: i64,
    account_id: i64,
    owner_actor_id: String,
    visibility: String,
}

async fn local_collection_target(
    core: &ApCore,
    username: &str,
    collection_id: i64,
) -> Result<Option<LocalCollectionTarget>> {
    let row = sqlx::query_as::<_, (i64, i64, String, String)>(
        "SELECT c.id, c.account_id, a.actor_id, c.visibility \
         FROM collections c JOIN accounts a ON a.id = c.account_id \
         WHERE c.id = $1 AND lower(a.username) = lower($2) AND a.domain IS NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(collection_id)
    .bind(username)
    .fetch_optional(&core.db)
    .await?;
    Ok(row.map(
        |(id, account_id, owner_actor_id, visibility)| LocalCollectionTarget {
            id,
            account_id,
            owner_actor_id,
            visibility,
        },
    ))
}

fn collection_response_activity(
    kind: &str,
    owner_actor_id: &str,
    incoming: &Activity,
    raw: &Value,
) -> Value {
    let basis = if incoming.id.is_empty() {
        raw.to_string()
    } else {
        incoming.id.clone()
    };
    let digest = Sha256::digest(format!("{kind}:{basis}").as_bytes());
    let suffix = hex::encode(digest);
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{}#collection-{}s/{}", owner_actor_id.trim_end_matches('/'), kind.to_ascii_lowercase(), &suffix[..32]),
        "type": kind,
        "actor": owner_actor_id,
        "object": raw,
        "to": [incoming.actor],
        "published": pubby_sdk::model::dt_to_iso(&chrono::Utc::now()),
    })
}

async fn deliver_collection_response(
    core: &ApCore,
    kind: &str,
    owner_actor_id: &str,
    signer_account_id: i64,
    incoming: &Activity,
    raw: &Value,
) -> Result<()> {
    let Some(inbox) = crate::groups::federation::actor_inbox(core, signer_account_id).await? else {
        return Ok(());
    };
    let activity = collection_response_activity(kind, owner_actor_id, incoming, raw);
    crate::groups::federation::store_and_deliver(core, &activity, &[inbox]).await
}

/// Inbound `Follow` whose object is a local collection document. The
/// signer is materialized as a stub (no network), visibility decides
/// accept/reject, and the response is delivered to the signer's known
/// inbox. Returns `false` for ordinary actor Follows.
async fn handle_collection_follow(
    core: &Arc<ApCore>,
    activity: &Activity,
    raw: &Value,
) -> Result<bool> {
    if !core.config.collections.enabled {
        return Ok(false);
    }
    let Some(collection_uri) = value_uri(raw.get("object")) else {
        return Ok(false);
    };
    let Some((username, collection_id)) = local_collection_ref(core, &collection_uri) else {
        return Ok(false);
    };

    let actor = value_uri(raw.get("actor")).unwrap_or_else(|| activity.actor.clone());
    let signer = crate::posts::remote::ensure_account(core, &actor).await?;
    let collection = local_collection_target(core, &username, collection_id).await?;
    let Some(collection) = collection else {
        // A missing collection still gets a negative answer when the
        // owner account itself exists; without a local owner there is
        // no authoritative actor to sign as, so the activity is simply
        // consumed.
        let owner_actor_id = sqlx::query_scalar::<_, String>(
            "SELECT actor_id FROM accounts \
             WHERE lower(username) = lower($1) AND domain IS NULL",
        )
        .bind(&username)
        .fetch_optional(&core.db)
        .await?;
        if let Some(owner_actor_id) = owner_actor_id {
            deliver_collection_response(core, "Reject", &owner_actor_id, signer, activity, raw)
                .await?;
        }
        return Ok(true);
    };
    // Tier A is an independent collection audience: a follower-only
    // collection may be followed without following the owner actor.
    // A block in either direction still closes that audience.
    let blocked =
        crate::social::visibility::pair_blocked(&core.db, signer, collection.account_id).await?;
    let signer_live = crate::social::visibility::visible(&core.db, signer).await?;
    let allowed = matches!(collection.visibility.as_str(), "public" | "followers_only")
        && !blocked
        && signer_live;
    if allowed {
        crate::collections::store::upsert_follow(
            &core.db,
            signer,
            &crate::collections::model::CollectionRef::Local(collection.id),
            "yonder",
            true,
        )
        .await?;
        deliver_collection_response(
            core,
            "Accept",
            &collection.owner_actor_id,
            signer,
            activity,
            raw,
        )
        .await?;
    } else {
        deliver_collection_response(
            core,
            "Reject",
            &collection.owner_actor_id,
            signer,
            activity,
            raw,
        )
        .await?;
    }
    Ok(true)
}

/// The embedded or locally referenced `Follow` object of an
/// `Accept`/`Reject`. Remote objects are never fetched here.
async fn referenced_follow_object(core: &ApCore, raw: &Value) -> Result<Option<Value>> {
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    let is_follow = object
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("Follow"));
    if is_follow {
        return Ok(Some(object));
    }
    let Some(uri) = value_uri(Some(&object)) else {
        return Ok(None);
    };
    let doc: Option<Value> = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE activity_id = $1 AND type = 'Follow'",
    )
    .bind(&uri)
    .fetch_optional(&core.db)
    .await?;
    Ok(doc.filter(|doc| {
        doc.get("type")
            .and_then(|v| v.as_str())
            .is_some_and(|t| t.eq_ignore_ascii_case("Follow"))
    }))
}

/// Collection-shaped `Undo(Follow)`, `Accept(Follow)` and
/// `Reject(Follow)` traffic. `Undo` of a local collection removes the
/// signer's inbound Tier-A row; `Accept`/`Reject` of a remote
/// collection settles our outbound pending row. Returns `false` when
/// the activity is ordinary actor-follow traffic.
async fn handle_collection_follow_response_or_undo(
    core: &Arc<ApCore>,
    activity: &Activity,
    raw: &Value,
) -> Result<bool> {
    if !core.config.collections.enabled {
        return Ok(false);
    }
    // Like lifecycle traffic, Follow-response actors may use the valid
    // object-with-id form. Compare and materialize the normalized raw
    // value rather than pubby's string-only projection.
    let actor = value_uri(raw.get("actor")).unwrap_or_else(|| activity.actor.clone());
    match activity.activity_type.as_str() {
        "Undo" => {
            let Some(inner) = referenced_follow_object(core, raw).await? else {
                return Ok(false);
            };
            if value_uri(inner.get("actor")).as_deref() != Some(actor.as_str()) {
                tracing::warn!(actor = %actor, "spoofed collection Undo(Follow) dropped");
                return Ok(true);
            }
            let Some(collection_uri) = value_uri(inner.get("object")) else {
                return Ok(false);
            };
            let Some((_username, collection_id)) = local_collection_ref(core, &collection_uri)
            else {
                return Ok(false);
            };
            let signer = crate::posts::remote::ensure_account(core, &actor).await?;
            sqlx::query(
                "DELETE FROM collection_follows \
                 WHERE account_id = $1 AND collection_id = $2 AND transport = 'yonder'",
            )
            .bind(signer)
            .bind(collection_id)
            .execute(&core.db)
            .await?;
            Ok(true)
        }
        "Accept" | "Reject" => {
            let Some(follow) = referenced_follow_object(core, raw).await? else {
                return Ok(false);
            };
            let Some(collection_uri) = value_uri(follow.get("object")) else {
                return Ok(false);
            };
            // Local collection URIs are inbound subscriptions and are
            // settled by the branch above / ordinary owner logic. This
            // arm only settles cached remote collections.
            if local_collection_ref(core, &collection_uri).is_some() {
                return Ok(false);
            }
            let owner: Option<(i64, String)> = sqlx::query_as(
                "SELECT rc.owner_account_id, a.actor_id \
                 FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
                 WHERE rc.uri = $1",
            )
            .bind(&collection_uri)
            .fetch_optional(&core.db)
            .await?;
            let Some((_owner_id, owner_actor_id)) = owner else {
                return Ok(false);
            };
            if owner_actor_id != actor {
                tracing::warn!(actor = %actor, collection = %collection_uri, "spoofed collection Follow response dropped");
                return Ok(true);
            }
            let Some(subscriber_actor) = value_uri(follow.get("actor")) else {
                return Ok(true);
            };
            let Some(subscriber_id) = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NULL",
            )
            .bind(&subscriber_actor)
            .fetch_optional(&core.db)
            .await?
            else {
                return Ok(true);
            };
            let target = crate::collections::model::CollectionRef::Remote(collection_uri);
            let existing =
                crate::collections::store::follow_for(&core.db, subscriber_id, &target).await?;
            if existing.is_some_and(|row| row.transport == "yonder") {
                if activity.activity_type == "Accept" {
                    crate::collections::store::accept_follow(&core.db, subscriber_id, &target)
                        .await?;
                } else {
                    crate::collections::store::remove_follow(&core.db, subscriber_id, &target)
                        .await?;
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The collection document type when the object's `type` (a string or
/// an array) contains one this feature consumes.
fn object_collection_type(object: &Value) -> Option<&'static str> {
    let as_type = |t: &str| {
        if t.eq_ignore_ascii_case("OrderedCollection") {
            Some("OrderedCollection")
        } else if t.eq_ignore_ascii_case("PostCollection") {
            Some("PostCollection")
        } else {
            None
        }
    };
    match object.get("type") {
        Some(Value::String(t)) => as_type(t),
        Some(Value::Array(types)) => types.iter().filter_map(Value::as_str).find_map(as_type),
        _ => None,
    }
}

/// Whether an inbound `Add`/`Remove` belongs to the collection
/// pipeline: the target is a known remote collection owned by the
/// signer (unless it is a `PostCollection` while `pixelfed_push` is
/// off — push ingest is phase 2), or a local collection URL on a
/// `Remove` (the author-withdrawal path). Everything else stays with
/// `store_unhandled`. Database checks only — the fetch-heavy work runs
/// in the `CollectionInbound` job.
async fn collection_add_remove_applies(
    core: &ApCore,
    activity: &Activity,
    raw: &Value,
) -> Result<bool> {
    let Some(target) = value_uri(raw.get("target")) else {
        return Ok(false);
    };
    let actor = value_uri(raw.get("actor")).unwrap_or_else(|| activity.actor.clone());
    let remote: Option<(String, String)> = sqlx::query_as(
        "SELECT rc.doc_type, a.actor_id \
         FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
         WHERE rc.uri = $1",
    )
    .bind(&target)
    .fetch_optional(&core.db)
    .await?;
    if let Some((doc_type, owner_actor)) = remote {
        if owner_actor != actor {
            return Ok(false);
        }
        if doc_type == "PostCollection" && !core.config.collections.pixelfed_push {
            return Ok(false);
        }
        return Ok(true);
    }
    Ok(activity.activity_type == "Remove" && local_collection_ref(core, &target).is_some())
}

/// `Add`/`Remove` routing: collection-targeted activities enqueue
/// `CollectionInbound` and are consumed; everything else keeps the
/// generic unhandled-interaction recording.
async fn handle_add_remove(core: &Arc<ApCore>, activity: &Activity, raw: &Value) -> Result<()> {
    if core.config.collections.enabled && collection_add_remove_applies(core, activity, raw).await?
    {
        core.dispatcher
            .enqueue(JobKind::CollectionInbound, json!({ "activity": raw }))
            .await?;
        return Ok(());
    }
    store_unhandled(&core.storage, activity, raw).await
}

/// `Create`/`Update`/`Delete` of collection objects. The object must
/// carry a collection type and be attributed to the signer; a `Create`
/// is only worth caching when a local account follows the signer,
/// while `Update`/`Delete` apply only to collections already cached.
/// Database checks only — processing runs in the job.
async fn handle_collection_lifecycle(
    core: &Arc<ApCore>,
    activity: &Activity,
    raw: &Value,
) -> Result<bool> {
    if !core.config.collections.enabled {
        return Ok(false);
    }
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    // `pubby_sdk::Activity` normalizes only the string form of the
    // actor; the equally valid `{ "id": ... }` form is read from the
    // raw activity here and inside the asynchronous job handler.
    let actor = value_uri(raw.get("actor")).unwrap_or_else(|| activity.actor.clone());
    let uri = value_uri(Some(&object));
    let cached: Option<(String, String)> = match &uri {
        Some(uri) => {
            sqlx::query_as(
                "SELECT rc.doc_type, a.actor_id \
                 FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
                 WHERE rc.uri = $1",
            )
            .bind(uri)
            .fetch_optional(&core.db)
            .await?
        }
        None => None,
    };
    let object_type = object_collection_type(&object);
    let doc_type = object_type.or(cached.as_ref().map(|(doc_type, _)| doc_type.as_str()));
    let Some(doc_type) = doc_type else {
        return Ok(false);
    };
    if doc_type == "PostCollection" && !core.config.collections.pixelfed_push {
        return Ok(false);
    }

    let applies = match activity.activity_type.as_str() {
        "Create" | "Update" => {
            // Mutating documents must be full collection objects
            // attributed to their signer. Create is worth caching when
            // a local account follows the signer; Update applies only
            // to an already cached collection.
            if object_type.is_none()
                || value_uri(object.get("attributedTo")).as_deref() != Some(actor.as_str())
            {
                return Ok(false);
            }
            if activity.activity_type == "Create" {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM follows f \
                     JOIN accounts la ON la.id = f.account_id AND la.domain IS NULL \
                     JOIN accounts author ON author.id = f.target_account_id \
                     WHERE author.actor_id = $1)",
                )
                .bind(&actor)
                .fetch_one(&core.db)
                .await?
            } else {
                cached.is_some()
            }
        }
        "Delete" => {
            // Tombstone Deletes commonly carry only the object URI and
            // no type/attributedTo. The cached owner is therefore the
            // authority here; unknown or foreign-owned objects pass through.
            cached
                .as_ref()
                .is_some_and(|(_, owner_actor)| owner_actor == &actor)
        }
        _ => false,
    };
    if !applies {
        return Ok(false);
    }
    core.dispatcher
        .enqueue(JobKind::CollectionInbound, json!({ "activity": raw }))
        .await?;
    Ok(true)
}

/// `Add`/`Remove`/`Block` — recorded as a generic interaction with the
/// real activity type in metadata; epics 13/21 own the semantics.
pub async fn store_unhandled(
    storage: &super::storage::PgActivityPubStorage,
    activity: &Activity,
    raw: &Value,
) -> Result<()> {
    let object_id = raw
        .get("object")
        .and_then(|v| v.as_str().or_else(|| v.get("id").and_then(|i| i.as_str())))
        .unwrap_or("")
        .to_string();
    let mut interaction = Interaction::new(
        &activity.actor,
        if object_id.is_empty() {
            &activity.actor
        } else {
            &object_id
        },
        InteractionType::Mention,
    );
    interaction.activity_id = activity.id.clone();
    interaction.object_id = object_id;
    interaction.metadata = serde_json::Map::from_iter([(
        "ap_type".to_string(),
        Value::String(activity.activity_type.clone()),
    )]);
    storage
        .store_interaction(&interaction)
        .map_err(crate::Error::Federation)
}

/// `on_interaction_received` — every stored interaction fans a
/// `NotificationFanout` job (epic 16 consumes). Best-effort: an
/// enqueue failure only logs — the interaction row is already durable.
pub fn on_interaction_fn(core: &Arc<ApCore>) -> OnInteractionReceived {
    let core = core.clone();
    Arc::new(move |interaction: &Interaction| {
        let core = core.clone();
        let payload = json!({
            "source_actor_id": interaction.source_actor_id,
            "target_resource": interaction.target_resource,
            "interaction_type": interaction.interaction_type.as_str(),
            "object_id": interaction.object_id,
            "activity_id": interaction.activity_id,
        });
        let outcome = sync_block(async {
            core.dispatcher
                .enqueue(JobKind::NotificationFanout, payload)
                .await
        });
        if let Err(e) = outcome {
            tracing::warn!(error = %e, "notification fanout enqueue failed");
        }
    })
}

/// `JobKind::RemoteActorFetch` — refresh a remote actor document into
/// `actor_cache` and upsert the `accounts` row. Uses the instance
/// actor's `fetch_actor` (signed fetch, SSRF-guarded).
///
/// Two payload shapes:
///
/// - `{"actor_url": "…"}` (or `actor_id`) — refresh one actor.
/// - `{}` — the `federation.remote_actor_refresh_schedule` sweep:
///   enqueue one fetch per remote account whose `actor_cache` row is
///   absent or older than [`REMOTE_ACTOR_STALE_SECONDS`]. Catches
///   profile edits whose `Update` activity never arrived.
pub struct RemoteActorFetchJob {
    ctx: ApContext,
}

/// Per-run cap on the stale-actor sweep — one fan-out must not flood
/// the queue unboundedly; the next firing picks up the remainder.
const ACTOR_SWEEP_BATCH_CAP: i64 = 1000;

impl RemoteActorFetchJob {
    /// Create the handler bound to `ctx`.
    pub fn new(ctx: ApContext) -> Self {
        RemoteActorFetchJob { ctx }
    }

    /// Sweep mode: fan out one `RemoteActorFetch` per stale remote
    /// account. Per-actor jobs (rather than inline fetches) keep
    /// retry/dead-letter accounting and parallelism; the `remote`
    /// queue keeps the sweep off the interactive one. Actors with a
    /// fresh failure/gone marker are skipped — the fetch job stamps
    /// them so the sweep can't respawn a retry cycle on every firing.
    async fn sweep(&self, ctx: &JobContext) -> Result<()> {
        let actor_ids: Vec<String> = sqlx::query_scalar(
            "SELECT a.actor_id FROM accounts a \
             LEFT JOIN actor_cache c ON c.actor_id = a.actor_id \
             WHERE a.domain IS NOT NULL AND a.deleted_at IS NULL \
               AND a.suspended_at IS NULL \
               AND (c.fetched_at IS NULL \
                    OR c.fetched_at < now() - ($1::float8 * interval '1 second')) \
               AND NOT EXISTS ( \
                    SELECT 1 FROM remote_network_syncs s \
                    WHERE s.account_id = a.id AND ( \
                        (s.direction = 'actor' \
                         AND s.synced_at > now() - ($1::float8 * interval '1 second')) \
                        OR (s.direction = 'actor_gone' \
                         AND s.synced_at > now() - ($2::float8 * interval '1 second')) \
                    )) \
             ORDER BY a.id LIMIT $3",
        )
        .bind(super::REMOTE_ACTOR_STALE_SECONDS as f64)
        .bind(super::GONE_RECHECK_SECONDS as f64)
        .bind(ACTOR_SWEEP_BATCH_CAP)
        .fetch_all(&ctx.db)
        .await?;
        let dispatcher = Dispatcher::new(&ctx.redis, &ctx.config.jobs);
        for actor_id in actor_ids {
            let domain = super::moderation::actor_domain(&actor_id);
            if !crate::jobs::remote_gate::enqueue_allowed(
                dispatcher.redis(),
                &ctx.config.jobs,
                domain.as_deref(),
                crate::jobs::remote_gate::GateClass::Bulk,
                "actor_fetch",
            )
            .await
            {
                continue;
            }
            dispatcher
                .enqueue(JobKind::RemoteActorFetch, json!({ "actor_url": actor_id }))
                .await?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl JobHandler for RemoteActorFetchJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let Some(actor_url) = payload
            .get("actor_url")
            .or_else(|| payload.get("actor_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            return self.sweep(ctx).await;
        };
        let domain = super::moderation::actor_domain(&actor_url);
        // Fail (not ack) while the domain's circuit is open: the
        // queue's own backoff retries the job until the cooldown ends,
        // and the dedupe claim is held across those retries so no
        // duplicate is enqueued. Acking here would drop the refresh
        // until some later read happened to re-enqueue it.
        if let Some(domain) = domain.as_deref() {
            if crate::jobs::remote_gate::circuit_open(
                &ctx.redis,
                domain,
                crate::jobs::remote_gate::GateClass::Bulk,
            )
            .await
            {
                tracing::debug!(actor = %actor_url, domain, "remote circuit open — deferring actor fetch");
                return Err(crate::Error::Internal(format!(
                    "remote actor fetch deferred: circuit open for {domain}"
                )));
            }
        }
        let result = self.fetch_actor(ctx, &actor_url).await;
        if let Some(domain) = domain.as_deref() {
            match &result {
                Ok(FetchOutcome::Remote) => {
                    crate::jobs::remote_gate::record_success(
                        &ctx.redis,
                        domain,
                        crate::jobs::remote_gate::GateClass::Bulk,
                    )
                    .await
                }
                Ok(FetchOutcome::FetchFailed(_)) => {
                    crate::jobs::remote_gate::record_failure(
                        &ctx.redis,
                        &ctx.config.jobs,
                        domain,
                        crate::jobs::remote_gate::GateClass::Bulk,
                    )
                    .await;
                }
                // Errors never reach the breaker (see `FetchOutcome`).
                Err(_) => {}
            }
        }
        match result {
            Ok(FetchOutcome::FetchFailed(e)) => Err(e),
            other => other.map(|_| ()),
        }
    }
}

/// How a [`RemoteActorFetchJob`] fetch ended, for the per-domain
/// circuit breaker. Errors (`Err`) never reach the breaker — a local
/// DB/storage failure says nothing about the remote.
enum FetchOutcome {
    /// The remote answered (doc upserted, or a definitive Gone).
    Remote,
    /// The remote fetch itself failed; carries the retry error.
    FetchFailed(crate::Error),
}

impl RemoteActorFetchJob {
    async fn fetch_actor(&self, ctx: &JobContext, actor_url: &str) -> Result<FetchOutcome> {
        match super::lookup::fetch_remote_object_detailed(&self.ctx, actor_url).await? {
            super::lookup::RemoteFetch::Doc(fetched) => {
                let doc = fetched.doc;
                // Resolve a `movedTo` target we don't know yet before
                // the upsert — its move sync needs the target row (and
                // the fresh `alsoKnownAs`) to mark the move.
                ensure_move_target(&self.ctx, actor_url, &doc).await;
                self.ctx
                    .core
                    .storage
                    .cache_remote_actor(actor_url, &doc, None)
                    .map_err(crate::Error::Federation)?;
                let account_id = super::storage::upsert_remote_actor_row(
                    &self.ctx.core.db,
                    &self.ctx.core.config,
                    actor_url,
                    &doc,
                    &self.ctx.core.dispatcher,
                )
                .await?;
                // Fields carried by the doc get a `rel="me"`
                // verification pass — fresh stamps land on profile
                // reads; unchanged fields keep theirs via the upsert
                // carry-over.
                if let (Some(id), true) = (
                    account_id,
                    doc.get("attachment")
                        .and_then(|a| a.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false),
                ) {
                    if let Err(e) = crate::users::profile::enqueue_verification_forced(
                        &ctx.redis,
                        &ctx.config.jobs,
                        id,
                    )
                    .await
                    {
                        tracing::warn!(actor = %actor_url, error = %e, "profile-link verify enqueue failed");
                    }
                }
                refresh_remote_counters(&self.ctx, actor_url, &doc).await;
                if let Some(id) = account_id {
                    refresh_remote_featured(&self.ctx, id, &doc).await;
                }
                clear_fetch_markers(&self.ctx.core.db, actor_url, account_id).await;
                Ok(FetchOutcome::Remote)
            }
            super::lookup::RemoteFetch::Gone | super::lookup::RemoteFetch::Deleted { .. } => {
                // The remote says the actor doesn't exist (or the URL
                // is unfetchable) — a retry can't help. Stamp the
                // markers so reads and the sweep stop re-enqueueing,
                // and ack the job instead of dead-lettering it.
                tracing::info!(actor = %actor_url, "remote actor gone; marking");
                stamp_fetch_markers(&self.ctx.core.db, actor_url, None, &["actor", "actor_gone"])
                    .await;
                Ok(FetchOutcome::Remote)
            }
            super::lookup::RemoteFetch::RateLimited | super::lookup::RemoteFetch::Failed => {
                // Stamp the attempt so reads can't pile fresh jobs on
                // top of this one's retry cycle.
                stamp_fetch_markers(&self.ctx.core.db, actor_url, None, &["actor"]).await;
                Ok(FetchOutcome::FetchFailed(crate::Error::Internal(format!(
                    "remote actor fetch failed: {actor_url}"
                ))))
            }
        }
    }
}

/// `JobKind::RemoteActorResolve` — WebFinger-resolve `@user@domain`
/// and stub the actor, the background half of an interactive lookup
/// whose inline WebFinger attempt missed or timed out
/// (`{"username": …, "domain": …}`). Resolution itself still goes
/// through [`lookup::resolve_actor_url`]; the stub +
/// `RemoteActorFetch` enrichment enqueue is
/// [`lookup::upsert_remote_stub`], exactly like the synchronous path.
/// A miss acks — the lookup's negative cache throttles repeats and
/// the next lookup after it expires enqueues again.
pub struct RemoteActorResolveJob {
    ctx: ApContext,
}

impl RemoteActorResolveJob {
    /// Create the handler bound to `ctx`.
    pub fn new(ctx: ApContext) -> Self {
        RemoteActorResolveJob { ctx }
    }
}

#[async_trait::async_trait]
impl JobHandler for RemoteActorResolveJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let username = payload
            .get("username")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or_else(|| {
                crate::Error::Validation("remote_actor_resolve lacks username".to_string())
            })?;
        let domain = payload
            .get("domain")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 253)
            .ok_or_else(|| {
                crate::Error::Validation("remote_actor_resolve lacks domain".to_string())
            })?
            .to_lowercase();
        // Same gate as the interactive path — a suspended domain
        // resolves to nothing either way.
        if crate::search::resolve::domain_suspended(&ctx.db, &domain).await? {
            return Ok(());
        }
        // Fail (not ack) while the domain's circuit is open so the
        // queue's own backoff retries once the cooldown ends.
        if crate::jobs::remote_gate::circuit_open(
            &ctx.redis,
            &domain,
            crate::jobs::remote_gate::GateClass::Bulk,
        )
        .await
        {
            return Err(crate::Error::Internal(format!(
                "remote actor resolve deferred: circuit open for {domain}"
            )));
        }
        let Some(actor_url) = super::lookup::resolve_actor_url(
            Some(&self.ctx),
            username,
            &domain,
            std::time::Duration::from_secs(ctx.config.federation.request_timeout_seconds),
        )
        .await?
        else {
            return Ok(());
        };
        let dispatcher = Dispatcher::new(&ctx.redis, &ctx.config.jobs);
        super::lookup::upsert_remote_stub(&ctx.db, &dispatcher, &ctx.config, &actor_url).await?;
        Ok(())
    }
}

/// Stamp `remote_network_syncs` markers for `actor_id` — the
/// `(account_id, direction)` timestamp doubles as the "last attempt"
/// record profile reads and the stale-actor sweep consult before
/// re-enqueueing this job. Best-effort: a failed stamp just means the
/// next read may enqueue again.
/// `account_id` is the resolved row when known — the upsert may have
/// rekeyed it onto the document's canonical `id`, leaving `actor_id`
/// (the fetched URL) pointing at no row.
async fn stamp_fetch_markers(
    db: &sqlx::PgPool,
    actor_id: &str,
    account_id: Option<i64>,
    directions: &[&str],
) {
    for direction in directions {
        if let Err(e) = sqlx::query(
            "INSERT INTO remote_network_syncs (account_id, direction, synced_at) \
             SELECT id, $3, now() FROM accounts WHERE actor_id = $1 OR id = $2 \
             ON CONFLICT (account_id, direction) DO UPDATE SET synced_at = now()",
        )
        .bind(actor_id)
        .bind(account_id)
        .bind(direction)
        .execute(db)
        .await
        {
            tracing::warn!(actor = %actor_id, direction = %direction, error = %e, "fetch marker stamp failed");
        }
    }
}

/// Drop the failure/gone markers after a successful fetch — a
/// resurrected actor resumes the normal refresh cadence. `account_id`
/// covers the row rekeyed onto the document's canonical `id` (the
/// fetched `actor_id` no longer resolves then).
async fn clear_fetch_markers(db: &sqlx::PgPool, actor_id: &str, account_id: Option<i64>) {
    if let Err(e) = sqlx::query(
        "DELETE FROM remote_network_syncs \
         WHERE direction IN ('actor', 'actor_gone') \
         AND account_id IN (SELECT id FROM accounts WHERE actor_id = $1 OR id = $2)",
    )
    .bind(actor_id)
    .bind(account_id)
    .execute(db)
    .await
    {
        tracing::warn!(actor = %actor_id, error = %e, "fetch marker clear failed");
    }
}

/// Fetch a `movedTo` target that isn't a local `accounts` row yet, so
/// the upsert's move sync can verify its `alsoKnownAs` and mark the
/// move — the target row is needed anyway to render the `moved`
/// banner. Best-effort: an unfetchable target leaves the move
/// unmarked until a later refresh resolves it.
async fn ensure_move_target(ctx: &ApContext, actor_id: &str, doc: &Value) {
    let Some(target) = super::storage::doc_str(doc, "movedTo") else {
        return;
    };
    if target == actor_id {
        return;
    }
    let known: bool =
        match sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE actor_id = $1)")
            .bind(&target)
            .fetch_one(&ctx.core.db)
            .await
        {
            Ok(known) => known,
            Err(e) => {
                tracing::warn!(actor = %actor_id, error = %e, "movedTo target lookup failed");
                return;
            }
        };
    if known {
        return;
    }
    let handler = ctx.multi.instance.clone();
    let url = target.clone();
    let Some(target_doc) = sync_call(move || handler.outbox.fetch_actor(&url)).await else {
        tracing::info!(actor = %actor_id, target = %target, "movedTo target fetch failed");
        return;
    };
    if let Err(e) = super::storage::upsert_remote_actor_row(
        &ctx.core.db,
        &ctx.core.config,
        &target,
        &target_doc,
        &ctx.core.dispatcher,
    )
    .await
    {
        tracing::warn!(actor = %actor_id, target = %target, error = %e, "movedTo target upsert failed");
    }
}

/// Best-effort counter refresh for a remote actor: Mastodon-style
/// actor documents carry no `followersCount`/`statusesCount`, so the
/// `followers`/`following`/`outbox` collections' `totalItems` are the
/// public source. Each collection is one signed GET; failures only
/// log, never fail the job.
async fn refresh_remote_counters(ctx: &ApContext, actor_id: &str, doc: &Value) {
    for (key, col) in [
        ("followers", "followers_count"),
        ("following", "following_count"),
        ("outbox", "statuses_count"),
    ] {
        let Some(uri) = super::lookup::actor_collection_uri(doc, key) else {
            continue;
        };
        let Ok(Some(coll)) = super::lookup::fetch_remote_object(ctx, &uri)
            .await
            .map(|o| o.map(|f| f.doc))
        else {
            continue;
        };
        let Some(total) = super::lookup::total_items(&coll) else {
            // Pleroma-style outboxes expose no `totalItems` — the
            // honest `statuses_count` is what we've indexed locally.
            // (A failed fetch still skips, so a transient outage
            // doesn't clobber a good remote value.)
            if key == "outbox" {
                if let Err(e) = sqlx::query(
                    "UPDATE accounts SET statuses_count = ( \
                         SELECT count(*)::int FROM statuses s \
                         WHERE s.account_id = accounts.id AND NOT s.tombstone) \
                     WHERE actor_id = $1",
                )
                .bind(actor_id)
                .execute(&ctx.core.db)
                .await
                {
                    tracing::warn!(actor = %actor_id, error = %e, "local posts count fallback failed");
                }
            }
            continue;
        };
        if let Err(e) = sqlx::query(&format!(
            "UPDATE accounts SET {col} = $2 WHERE actor_id = $1"
        ))
        .bind(actor_id)
        .bind(total as i32)
        .execute(&ctx.core.db)
        .await
        {
            tracing::warn!(actor = %actor_id, key, error = %e, "remote counter refresh failed");
        }
    }
    // Stamp the marker so profile reads stop re-enqueueing this job
    // for the TTL — the attempt itself counts (a dead remote must not
    // re-trigger a refresh on every page view).
    if let Err(e) = sqlx::query(
        "INSERT INTO remote_network_syncs (account_id, direction, synced_at) \
         SELECT id, 'counters', now() FROM accounts WHERE actor_id = $1 \
         ON CONFLICT (account_id, direction) DO UPDATE SET synced_at = now()",
    )
    .bind(actor_id)
    .execute(&ctx.core.db)
    .await
    {
        tracing::warn!(actor = %actor_id, error = %e, "counters sync stamp failed");
    }
}

/// Cap on featured items synced per actor — generous vs Mastodon's
/// five, so a hostile or nonstandard collection can't write unbounded
/// pin rows.
const FEATURED_SYNC_CAP: usize = 50;

/// Best-effort featured-collection sync — the remote's pinned posts.
/// Items already materialized replace the account's `status_pins`
/// wholesale, so a remote unpin propagates; unresolved URIs park in
/// `remote_pin_refs` and get a `RemoteStatusFetch` each —
/// `backfill_pending_pins` links them when the object lands.
/// Failures only log and never wipe state: an unfetchable collection
/// must not clobber a previously good pin set.
async fn refresh_remote_featured(ctx: &ApContext, account_id: i64, doc: &Value) {
    let Some(uri) = super::lookup::actor_collection_uri(doc, "featured") else {
        return;
    };
    let coll = match super::lookup::fetch_remote_object(ctx, &uri).await {
        Ok(Some(f)) => f.doc,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(account_id, error = %e, "featured collection fetch failed");
            return;
        }
    };
    // Items usually sit inline in `orderedItems`; a paged collection
    // carries them on `first`. Entries are bare URIs or `{id}`
    // references — embedded objects just donate their `id`.
    let items_node = coll
        .get("orderedItems")
        .or_else(|| coll.get("items"))
        .or_else(|| {
            coll.get("first")
                .and_then(|f| f.get("orderedItems").or_else(|| f.get("items")))
        });
    let Some(items) = items_node.and_then(Value::as_array) else {
        return;
    };
    let uris: Vec<String> = items
        .iter()
        .filter_map(|i| {
            i.as_str()
                .map(String::from)
                .or_else(|| i.get("id").and_then(|v| v.as_str()).map(String::from))
        })
        .take(FEATURED_SYNC_CAP)
        .collect();
    let mut status_ids: Vec<i64> = Vec::new();
    let mut resolved_idx: Vec<i32> = Vec::new();
    let mut pending: Vec<(i32, String)> = Vec::new();
    for (idx, uri) in uris.iter().enumerate() {
        match crate::posts::load_by_uri(&ctx.core.db, uri).await {
            Ok(Some(row)) if !row.tombstone => {
                status_ids.push(row.id);
                resolved_idx.push(idx as i32);
            }
            _ => pending.push((idx as i32, uri.clone())),
        }
    }
    // Replace the pin set and the parked refs atomically — the
    // collection is authoritative, so remote unpins propagate and a
    // ref for a since-materialized item re-resolves next refresh.
    // `account_id` always belongs to the remote actor just upserted —
    // `status_pins` on remote accounts is only ever written here.
    let replaced = async {
        let mut tx = ctx.core.db.begin().await?;
        sqlx::query("DELETE FROM status_pins WHERE account_id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO status_pins (account_id, status_id, idx) \
             SELECT $1, status_id, idx \
             FROM unnest($2::bigint[], $3::int[]) AS t(status_id, idx) \
             ON CONFLICT (account_id, status_id) DO NOTHING",
        )
        .bind(account_id)
        .bind(&status_ids)
        .bind(&resolved_idx)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM remote_pin_refs WHERE account_id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
        for (idx, uri) in &pending {
            sqlx::query(
                "INSERT INTO remote_pin_refs (account_id, object_uri, idx) \
                 VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
            )
            .bind(account_id)
            .bind(uri)
            .bind(idx)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    };
    if let Err(e) = replaced.await {
        tracing::warn!(account_id, error = %e, "featured pin replace failed");
        return;
    }
    for (_, uri) in pending {
        if let Err(e) = crate::posts::remote::enqueue_pin_resolve(&ctx.core, &uri).await {
            tracing::warn!(account_id, uri, error = %e, "pin resolve enqueue failed");
        }
    }
}

/// JSON string-list field → `Vec<String>` (single strings wrap).
fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|i| i.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}
