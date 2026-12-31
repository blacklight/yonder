//! `yonder run-job` — enqueue a background job for the worker
//! (default), or execute its production handler in-process with
//! `--inline`. Inline runs share the worker's [`build_registry`]
//! wiring but bypass retry and dead-letter accounting.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use clap::{Args, Subcommand};
use serde_json::{json, Value};

use crate::{jobs::JobKind, Error, Result};

use super::{build_registry, context, output::Output};

/// Options every `run-job <job>` subcommand shares. The job-specific
/// doc comment above each [`JobCommand`] variant documents the payload
/// shape that `--payload` accepts.
#[derive(Debug, Args)]
pub struct JobArgs {
    /// Job payload as a JSON object (default: {}).
    #[arg(long, value_name = "JSON")]
    pub payload: Option<String>,
    /// Execute the handler in this process instead of enqueuing.
    /// Bypasses worker retry and dead-letter accounting.
    #[arg(long)]
    pub inline: bool,
    /// Enqueue the job to fire no earlier than this many seconds
    /// from now (enqueue mode only).
    #[arg(long, value_name = "SECS")]
    pub delay: Option<u64>,
}

/// One `run-job` subcommand per [`JobKind`] — the subcommand name IS
/// the wire name, so `yonder run-job --help` lists every job and
/// `yonder run-job <job> --help` documents its payload. Unknown names
/// land in `Other` so a typo still maps to the stable not-found exit
/// code instead of a clap usage error.
#[derive(Debug, Subcommand)]
pub enum JobCommand {
    /// Deliver one queued outbound activity to its remote inbox.
    ///
    /// Payload: `{"delivery_id": <deliveries row id>}` — enqueued by
    /// the delivery pipeline, rarely useful by hand.
    #[command(name = "federation_delivery")]
    FederationDelivery(JobArgs),
    /// Verify and process one queued inbound ActivityPub activity.
    ///
    /// Internal kind — the inbox route enqueues
    /// `{"activity", "path", "headers", "body_hex", "username"?}`.
    #[command(name = "federation_incoming")]
    FederationIncoming(JobArgs),
    /// Re-enqueue `deliveries` rows whose queue entry was lost.
    ///
    /// Payload: `{}` — enqueued by the scheduler and recovery paths.
    #[command(name = "federation_delivery_sweep")]
    FederationDeliverySweep(JobArgs),
    /// Retransmit one unanswered outbound remote `Follow` with a fresh
    /// activity id.
    ///
    /// Internal kind — `{"account_id", "target_account_id",
    /// "expected_activity_id", "retry_activity_id", "send_number"}`;
    /// normally self-scheduled by the follow path and startup recovery.
    #[command(name = "outbound_follow_retry")]
    OutboundFollowRetry(JobArgs),
    /// Fetch a remote media attachment into the local cache.
    ///
    /// Payload: `{"media_id": <media row id>}`.
    #[command(name = "remote_media_fetch")]
    RemoteMediaFetch(JobArgs),
    /// Refresh one remote actor's cached document, or sweep every
    /// stale remote actor (the `remote_actor_refresh_schedule` cron).
    ///
    /// Payload: `{"actor_url": "https://remote/users/alice"}`
    /// (`"actor_id"` accepted as an alias); `{}` runs the sweep.
    #[command(name = "remote_actor_fetch")]
    RemoteActorFetch(JobArgs),
    /// WebFinger-resolve `@user@domain` and stub the actor — the
    /// background half of an interactive lookup miss.
    ///
    /// Payload: `{"username": "alice", "domain": "remote.social"}`.
    #[command(name = "remote_actor_resolve")]
    RemoteActorResolve(JobArgs),
    /// Signed-fetch and materialize a remote status object.
    ///
    /// Payload: `{"uri": "https://remote/statuses/1"}`; add
    /// `"refresh": true` to re-fetch an already-materialized row.
    #[command(name = "remote_status_fetch")]
    RemoteStatusFetch(JobArgs),
    /// Refresh one remote account's cached followers/following edges.
    ///
    /// Payload: `{"account_id": <id>, "direction": "followers"|
    /// "following"}` — enqueued by `accounts/{id}/followers|following`
    /// reads.
    #[command(name = "remote_network_sync")]
    RemoteNetworkSync(JobArgs),
    /// Fan one notification out to its recipients.
    ///
    /// Internal kind — `{"type", "from_account_id", "account_id",
    /// "status_id"?, "report_id"?}` or a remote-interaction payload
    /// (`{"source_actor_id", "target_resource", "interaction_type"}`).
    #[command(name = "notification_fanout")]
    NotificationFanout(JobArgs),
    /// Deliver one notification to the recipient's Web Push
    /// subscriptions.
    ///
    /// Internal kind — `{"notification_id", "account_id"}` enqueued
    /// by the fanout pass.
    #[command(name = "web_push_send")]
    WebPushSend(JobArgs),
    /// Send one email via SMTP.
    ///
    /// Internal kind (payloads may carry secrets) — template sends
    /// `{"kind", "account_id", …}`; direct sends `{"to", "subject",
    /// "text_body"/"html_body"}`; `"force": true` bypasses the class
    /// enable flag.
    #[command(name = "email_send")]
    EmailSend(JobArgs),
    /// Process one queued `archive_imports` row.
    ///
    /// Payload: `{"import_id": <row id>}` — enqueued by the import API.
    #[command(name = "import")]
    Import(JobArgs),
    /// Build the archive zip for one `archive_exports` row.
    ///
    /// Payload: `{"export_id": <row id>}` — enqueued by the export API.
    #[command(name = "export")]
    Export(JobArgs),
    /// Prune context-only remote activities past the retention window.
    ///
    /// Payload: `{}`.
    #[command(name = "cleanup_remote_activities")]
    CleanupRemoteActivities(JobArgs),
    /// Expand one remote status's thread — ancestors, `replies`
    /// subtree and engagement counters.
    ///
    /// Payload: `{"status_id": <id>}`.
    #[command(name = "thread_expand")]
    ThreadExpand(JobArgs),
    /// Materialize the ancestor path of a remote reply whose parent
    /// wasn't local at ingest, then relink and fan it out.
    ///
    /// Payload: `{"status_id": <id>}`.
    #[command(name = "thread_path")]
    ThreadPath(JobArgs),
    /// Sweep subscribed remote thread roots and enqueue their refresh.
    ///
    /// Payload: `{}` — normally enqueued by the optional
    /// `remote_context.thread_refresh_schedule` cron.
    #[command(name = "thread_refresh")]
    ThreadRefresh(JobArgs),
    /// Evict cached remote media past the retention window.
    ///
    /// Payload: `{}`.
    #[command(name = "cleanup_remote_media")]
    CleanupRemoteMedia(JobArgs),
    /// Re-verify `rel="me"` link-valued profile fields.
    ///
    /// Payload: `{"account_id": <id>}` for one account (local or
    /// remote); `{}` sweeps every local account.
    #[command(name = "verify_profile_links")]
    VerifyProfileLinks(JobArgs),
    /// Purge deleted account data.
    ///
    /// Payload: `{"account_id": <id>}` purges one account; `{}` sweeps
    /// every due `account_deletions` row.
    #[command(name = "account_deletion")]
    AccountDeletion(JobArgs),
    /// Migrate local followers between two accounts after a verified
    /// account move.
    ///
    /// Payload: `{"direction": "local", "origin_id", "target_id"}` or
    /// `{"direction": "remote", "origin_actor", "target_actor"}` (actor
    /// URIs); `"cursor"` resumes a batch — enqueued by the moves API.
    #[command(name = "migrate_followers")]
    MigrateFollowers(JobArgs),
    /// Delete expired archive-export files.
    ///
    /// Payload: `{}`.
    #[command(name = "export_cleanup")]
    ExportCleanup(JobArgs),
    /// Publish scheduled statuses.
    ///
    /// Payload: `{"scheduled_status_id": <id>}` publishes one row;
    /// `{}` sweeps every due row (the cron shape).
    #[command(name = "scheduled_status_publish")]
    ScheduledStatusPublish(JobArgs),
    /// Fetch Open Graph link-preview metadata.
    ///
    /// Payload: `{"status_id": <id>}` refreshes one status; `{}` fans
    /// out a rescan of statuses with stale preview-card metadata.
    #[command(name = "fetch_link_preview")]
    FetchLinkPreview(JobArgs),
    /// Tombstone statuses due for scheduled deletion.
    ///
    /// Payload: `{"status_id": <id>}` deletes one status; `{}` sweeps
    /// every due row. A per-status run re-checks the auto-delete keep
    /// rules first — a stamped post the rules now keep is skipped and
    /// its stamp cleared instead of tombstoned; add `"force": true`
    /// (`--payload '{"status_id": <id>, "force": true}'`) to bypass
    /// that re-check.
    #[command(name = "status_deletion")]
    StatusDeletion(JobArgs),
    /// Stamp already-old posts of users with a `scheduled_deletion_days`
    /// setting into the scheduled-deletion pipeline (retroactive
    /// auto-delete).
    ///
    /// Payload: `{}` — normally cron-driven through
    /// `content.auto_delete_sweep_schedule`.
    #[command(name = "auto_delete_posts_sweep")]
    AutoDeletePostsSweep(JobArgs),
    /// Delete unattached media uploads past the retention window.
    ///
    /// Payload: `{}`.
    #[command(name = "cleanup_orphan_media")]
    CleanupOrphanMedia(JobArgs),
    /// Settle one inbound `Follow`'s notification once the row has
    /// been stored.
    ///
    /// Internal kind — `{"actor_id", "target_actor_id"}` enqueued by
    /// the AP ingest.
    #[command(name = "follow_event")]
    FollowEvent(JobArgs),
    /// Fan a status out to follower home feeds, or backfill one
    /// follower's feed after a new follow.
    ///
    /// Payload: `{"status_id": <id>}` for fan-out;
    /// `{"backfill_for": <follower id>, "of": <author id>}` for
    /// backfill.
    #[command(name = "timeline_fan_out")]
    TimelineFanOut(JobArgs),
    /// Delete one stored object once nothing references it.
    ///
    /// Internal kind — `{"key": "<storage key>"}` enqueued delayed for
    /// replaced/cleared profile images.
    #[command(name = "delete_media_object")]
    DeleteMediaObject(JobArgs),
    /// Prune `audit_log` entries past
    /// `admin.audit_log_retention_days`.
    ///
    /// Payload: `{}`.
    #[command(name = "audit_log_cleanup")]
    AuditLogCleanup(JobArgs),
    /// Verify an inbound Webmention and materialize it as a reply.
    ///
    /// Internal kind — the receiver route enqueues `{"source",
    /// "target"}`.
    #[command(name = "webmention_incoming")]
    WebmentionIncoming(JobArgs),
    /// Deliver (or retract) a local status's outbound Webmentions.
    ///
    /// Internal kind — `{"status_id"}` enqueued on create/edit/delete.
    #[command(name = "webmention_outgoing")]
    WebmentionOutgoing(JobArgs),
    /// Republish a migration event's actor Update and signed Move.
    ///
    /// Payload: `{"event_id": <migration_events row id>}` — the durable
    /// backstop for moves whose inline publication did not complete.
    #[command(name = "publish_move")]
    PublishMove(JobArgs),
    /// Drain an import's pending `publication_work` rows.
    ///
    /// Payload: `{"import_id": <archive_imports row id>}` — enqueued by
    /// the import job when the session opted into `federate`.
    #[command(name = "import_publish")]
    ImportPublish(JobArgs),
    /// Re-enqueue import sessions whose job envelope was lost.
    ///
    /// Payload: `{}` — scheduled by `admin.import_sweep_schedule`.
    #[command(name = "import_sweep")]
    ImportSweep(JobArgs),
    /// Stamp a local quote status with its `QuoteAuthorization` and
    /// publish the `Update` carrying `quoteAuthorization`.
    ///
    /// Payload: `{"status_id": <id>, "authorization_uri": "<uri>",
    /// "quoted_uri": "<uri>"}` — enqueued by inbound `Accept`s.
    #[command(name = "quote_authorization")]
    QuoteAuthorization(JobArgs),
    /// Upsert or delete one search-index document (internal kind —
    /// enqueued by the write paths when `search.elasticsearch_url` is
    /// set).
    ///
    /// Payload: `{"entity": "status"|"account", "id": <id>,
    /// "op": "index"|"remove"}`.
    #[command(name = "search_index_sync")]
    SearchIndexSync(JobArgs),
    /// Bulk (re)index statuses/accounts into the Elasticsearch
    /// backend — cursor-paginates and re-enqueues itself per batch.
    ///
    /// Payload: `{"entity": "statuses"|"accounts"|"all",
    /// "after_id": <id>, "batch_size": <n>}` — `entity` defaults to
    /// `"all"`.
    #[command(name = "search_index_backfill")]
    SearchIndexBackfill(JobArgs),
    /// Re-materialize remote Event statuses that predate the `events`
    /// side table — re-fetches each through the remote-status fetch
    /// path; paged and self-continuing.
    ///
    /// Payload: `{"after_id": <status id>, "batch_size": <n>}` —
    /// defaults cover the whole table.
    #[command(name = "events_backfill")]
    EventsBackfill(JobArgs),
    /// Re-fetch a remote event not refreshed within
    /// `events.remote_refresh_after_minutes`.
    ///
    /// Payload: `{"status_id": <id>}`.
    #[command(name = "event_remote_refresh")]
    EventRemoteRefresh(JobArgs),
    /// Emit `pleroma:event_reminder` notifications for events starting
    /// inside `events.reminder_lead_minutes`. Normally cron-driven;
    /// this subcommand forces a sweep now.
    #[command(name = "event_reminder_sweep")]
    EventReminderSweep(JobArgs),
    /// Recompute and cache the public instance counters.
    ///
    /// Payload: `{}` — normally cron-driven through
    /// `instance.stats_refresh_schedule`; this subcommand forces a
    /// refresh now.
    #[command(name = "instance_stats_refresh")]
    InstanceStatsRefresh(JobArgs),
    /// Send the debounced `Update` for a collection whose item adds
    /// crossed the push rate limit.
    ///
    /// Payload: `{"collection_id": <id>}`.
    #[command(name = "collection_update_debounce")]
    CollectionUpdateDebounce(JobArgs),
    /// Reconcile collection membership/federation after visibility,
    /// status or author-consent transitions.
    ///
    /// Payload: `{"kind": "collection_narrowed"|"collection_widened"|
    /// "status_hidden"|"can_collect", …}`.
    #[command(name = "collection_reconcile")]
    CollectionReconcile(JobArgs),
    /// Sweep `canCollect=followers` collection membership.
    ///
    /// Payload: `{}` — normally cron-driven.
    #[command(name = "collection_followers_sweep")]
    CollectionFollowersSweep(JobArgs),
    /// Refresh stale `pull` remote collection subscriptions.
    ///
    /// Payload: `{}` — normally cron-driven.
    #[command(name = "collection_pull_refresh")]
    CollectionPullRefresh(JobArgs),
    /// Verify and process one inbound collection activity.
    ///
    /// Internal kind — the inbox enqueues the verified activity value.
    #[command(name = "collection_inbound")]
    CollectionInbound(JobArgs),
    /// Any argv clap didn't match to a job subcommand — resolves to
    /// the same not-found/validation errors a bare `kind` string used
    /// to produce.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

impl JobCommand {
    /// The [`JobKind`] this subcommand runs plus its shared options.
    fn parts(self) -> Result<(JobKind, JobArgs)> {
        let (kind, args) = match self {
            Self::FederationDelivery(a) => (JobKind::FederationDelivery, a),
            Self::FederationIncoming(a) => (JobKind::FederationIncoming, a),
            Self::FederationDeliverySweep(a) => (JobKind::FederationDeliverySweep, a),
            Self::OutboundFollowRetry(a) => (JobKind::OutboundFollowRetry, a),
            Self::RemoteMediaFetch(a) => (JobKind::RemoteMediaFetch, a),
            Self::RemoteActorFetch(a) => (JobKind::RemoteActorFetch, a),
            Self::RemoteActorResolve(a) => (JobKind::RemoteActorResolve, a),
            Self::RemoteStatusFetch(a) => (JobKind::RemoteStatusFetch, a),
            Self::RemoteNetworkSync(a) => (JobKind::RemoteNetworkSync, a),
            Self::NotificationFanout(a) => (JobKind::NotificationFanout, a),
            Self::WebPushSend(a) => (JobKind::WebPushSend, a),
            Self::EmailSend(a) => (JobKind::EmailSend, a),
            Self::Import(a) => (JobKind::Import, a),
            Self::Export(a) => (JobKind::Export, a),
            Self::CleanupRemoteActivities(a) => (JobKind::CleanupRemoteActivities, a),
            Self::ThreadExpand(a) => (JobKind::ThreadExpand, a),
            Self::ThreadPath(a) => (JobKind::ThreadPath, a),
            Self::ThreadRefresh(a) => (JobKind::ThreadRefresh, a),
            Self::CleanupRemoteMedia(a) => (JobKind::CleanupRemoteMedia, a),
            Self::VerifyProfileLinks(a) => (JobKind::VerifyProfileLinks, a),
            Self::AccountDeletion(a) => (JobKind::AccountDeletion, a),
            Self::MigrateFollowers(a) => (JobKind::MigrateFollowers, a),
            Self::ExportCleanup(a) => (JobKind::ExportCleanup, a),
            Self::ScheduledStatusPublish(a) => (JobKind::ScheduledStatusPublish, a),
            Self::FetchLinkPreview(a) => (JobKind::FetchLinkPreview, a),
            Self::StatusDeletion(a) => (JobKind::StatusDeletion, a),
            Self::AutoDeletePostsSweep(a) => (JobKind::AutoDeletePostsSweep, a),
            Self::CleanupOrphanMedia(a) => (JobKind::CleanupOrphanMedia, a),
            Self::FollowEvent(a) => (JobKind::FollowEvent, a),
            Self::TimelineFanOut(a) => (JobKind::TimelineFanOut, a),
            Self::DeleteMediaObject(a) => (JobKind::DeleteMediaObject, a),
            Self::AuditLogCleanup(a) => (JobKind::AuditLogCleanup, a),
            Self::WebmentionIncoming(a) => (JobKind::WebmentionIncoming, a),
            Self::WebmentionOutgoing(a) => (JobKind::WebmentionOutgoing, a),
            Self::PublishMove(a) => (JobKind::PublishMove, a),
            Self::ImportPublish(a) => (JobKind::ImportPublish, a),
            Self::ImportSweep(a) => (JobKind::ImportSweep, a),
            Self::QuoteAuthorization(a) => (JobKind::QuoteAuthorization, a),
            Self::SearchIndexSync(a) => (JobKind::SearchIndexSync, a),
            Self::SearchIndexBackfill(a) => (JobKind::SearchIndexBackfill, a),
            Self::EventsBackfill(a) => (JobKind::EventsBackfill, a),
            Self::EventRemoteRefresh(a) => (JobKind::EventRemoteRefresh, a),
            Self::EventReminderSweep(a) => (JobKind::EventReminderSweep, a),
            Self::InstanceStatsRefresh(a) => (JobKind::InstanceStatsRefresh, a),
            Self::CollectionUpdateDebounce(a) => (JobKind::CollectionUpdateDebounce, a),
            Self::CollectionReconcile(a) => (JobKind::CollectionReconcile, a),
            Self::CollectionFollowersSweep(a) => (JobKind::CollectionFollowersSweep, a),
            Self::CollectionPullRefresh(a) => (JobKind::CollectionPullRefresh, a),
            Self::CollectionInbound(a) => (JobKind::CollectionInbound, a),
            Self::Other(argv) => return Err(unknown_kind(&argv)),
        };
        Ok((kind, args))
    }
}

/// Resolve `name` to a [`JobKind`] by its wire name,
/// case-insensitively. Unknown kinds list the valid names.
pub fn resolve_kind(name: &str) -> Result<JobKind> {
    JobKind::ALL
        .iter()
        .copied()
        .find(|k| k.as_str().eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            let kinds = JobKind::ALL
                .iter()
                .map(JobKind::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            Error::NotFound(format!("job kind {name:?} (valid kinds: {kinds})"))
        })
}

/// Error for argv that matched no job subcommand: a typo is the
/// not-found (exit 3) valid-kinds list; a case-mismatched real name
/// points at the canonical spelling since subcommands are
/// case-sensitive.
fn unknown_kind(argv: &[String]) -> Error {
    let name = argv.first().map(String::as_str).unwrap_or_default();
    match resolve_kind(name) {
        Ok(kind) => Error::Validation(format!(
            "unknown job {name:?} — did you mean {:?}?",
            kind.as_str()
        )),
        Err(e) => e,
    }
}

/// Dispatch a parsed `run-job` invocation.
pub async fn dispatch(path: Option<&Path>, job: JobCommand, out: &Output) -> Result<u8> {
    let (kind, args) = job.parts()?;
    run_job(
        path,
        kind,
        args.payload.as_deref(),
        args.inline,
        args.delay,
        out,
    )
    .await
}

pub async fn run_job(
    path: Option<&Path>,
    kind: JobKind,
    payload: Option<&str>,
    inline: bool,
    delay: Option<u64>,
    out: &Output,
) -> Result<u8> {
    let payload: Value = match payload {
        None => json!({}),
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| Error::Validation(format!("--payload is not valid JSON: {e}")))?,
    };
    if inline && delay.is_some() {
        return Err(Error::Validation(
            "--delay applies to enqueued jobs only".to_string(),
        ));
    }

    if inline {
        run_inline(path, kind, &payload, out).await
    } else {
        enqueue(path, kind, payload, delay, out).await
    }
}

async fn enqueue(
    path: Option<&Path>,
    kind: JobKind,
    payload: Value,
    delay: Option<u64>,
    out: &Output,
) -> Result<u8> {
    let ctx = context::load_runtime(path, false).await?;
    let id = match delay {
        None => ctx.state.dispatcher.enqueue(kind, payload).await?,
        Some(secs) => {
            // `enqueue_delayed` adds the current epoch to the delay
            // itself — reject delays that would overflow the u64
            // millisecond timestamp rather than wrap.
            let delay = Duration::from_secs(secs);
            let delay_ms = u64::try_from(delay.as_millis())
                .map_err(|_| Error::Validation("--delay is too large".to_string()))?;
            let now_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            now_ms.checked_add(delay_ms).ok_or_else(|| {
                Error::Validation("--delay is too large (timestamp overflow)".to_string())
            })?;
            ctx.state
                .dispatcher
                .enqueue_delayed(kind, payload, delay)
                .await?
        }
    };
    let queue = kind.queue().as_str();
    if out.json_mode() {
        out.emit_json(&json!({"id": id, "queue": queue, "inline": false}))?;
    } else {
        out.emit_human(&format!("enqueued {id} on queue {queue}"))?;
    }
    Ok(0)
}

async fn run_inline(
    path: Option<&Path>,
    kind: JobKind,
    payload: &Value,
    out: &Output,
) -> Result<u8> {
    let ctx = context::load_runtime(path, true).await?;
    // Inline runs emit their handler's tracing to stderr — without a
    // subscriber a silent `job completed` hides every delivery error.
    if let Err(e) = crate::logging::init(&ctx.config.server) {
        out.warn(&format!("logging init skipped: {e}"));
    }
    let registry = build_registry(ctx.ap.as_ref());
    let handler = registry
        .handler(kind)
        .ok_or_else(|| Error::NotFound(format!("no handler registered for {}", kind.as_str())))?;
    let job_ctx = crate::jobs::JobContext {
        db: ctx.pool.clone(),
        redis: ctx.redis.clone(),
        config: Arc::new(ctx.config.clone()),
        media: crate::media::storage::MediaStore::from_config(&ctx.config),
    };
    out.warn("running job inline (bypasses worker retry/dead-letter accounting)");
    handler.run(&job_ctx, payload).await?;
    if out.json_mode() {
        out.emit_json(&json!({"inline": true, "ok": true}))?;
    } else {
        out.emit_human("job completed")?;
    }
    Ok(0)
}
