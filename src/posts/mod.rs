//! Statuses/posts: compose, render, edit, delete (epic 12).
//!
//! [`PostContext`] bundles the [`AppState`] collaborators the posting
//! services need (`db`, `redis`, `dispatcher`, `config`, optional `ap`)
//! so every service takes one argument; handlers stay thin.
//!
//! Visibility canonicalization: statuses *store* `public | unlisted |
//! followers_only | direct | local` — the redundant `private` spelling
//! (admitted by the schema CHECK and writable through user settings)
//! is normalized to `followers_only` at the write boundary, while the
//! Mastodon wire value is always `private` ([`wire_visibility`]).
//! `local` is the instance-only audience (Songhive's `LOCAL`): any
//! authenticated local account sees it, anonymous and remote viewers
//! never do, and it never federates — `addressing` gives it a
//! mentions-only audience and the AP publish paths skip it entirely.
//!
//! Cross-cutting invariants (see `docs/posting.md`):
//!
//! - **Ownership**: local mutations are owner-gated by
//!   `auth.account_id`; inbound remote mutations require
//!   `activity.actor` == the object's `attributedTo` ([`remote`]).
//! - **Audience authorization**: serving a status object applies
//!   [`can_see`] on the *resolved signer* — a valid HTTP signature is
//!   authentication, never authorization.
//! - **Idempotency**: status/scheduled-status creation is guarded by
//!   the atomic `status_idempotency_keys` record ([`create`]).
//! - **Scheduled-media reservation**: media attached to a scheduled
//!   post is referenced via `scheduled_status_media` so orphan cleanup
//!   never reclaims it ([`scheduled`]).
//! - **Job due-time checks**: the scheduled-publish handler re-checks
//!   `scheduled_at` under a row lock and refuses to publish early.

pub mod auto_delete;
pub mod cleanup;
pub mod context;
pub mod conversations;
pub mod create;
pub mod entity;
pub mod jobs;
pub mod math;
pub mod mentions;
pub mod polls;
pub mod preview;
pub mod remote;
pub mod render;
pub mod scheduled;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::{
    activitypub::{federation_base_url, ApContext},
    cache::Redis,
    config::Config,
    http::AppState,
    jobs::Dispatcher,
    Error, Result,
};

/// The dependencies the posting services share, built per-request
/// from [`AppState`] (or once where handlers aren't involved).
#[derive(Clone)]
pub struct PostContext {
    /// PostgreSQL pool.
    pub db: PgPool,
    /// Redis handle (job payloads, preview cache).
    pub redis: Redis,
    /// Background-job enqueue access.
    pub dispatcher: Dispatcher,
    /// Effective configuration.
    pub config: Arc<Config>,
    /// Media storage backend (`AppState`'s on request paths).
    pub media: crate::media::storage::MediaStore,
    /// ActivityPub context — `None` when federation is disabled, in
    /// which case posting works without AP fan-out.
    pub ap: Option<ApContext>,
    /// OAuth app name of the calling client, when the request was
    /// authenticated — event-aware clients (pl-fe, soapbox, nicolex)
    /// get entity rendering without the read-time event preamble.
    pub client_app: Option<String>,
    /// Streaming event bus — `AppState`'s bus on request paths, a
    /// detached bus under `from_job` (publishes are no-ops there;
    /// epic-15 fan-out publishes its `user:{id}` events at the
    /// enqueue site instead).
    pub bus: crate::http::ws::EventBus,
}

impl PostContext {
    /// Build the context from the request's shared state.
    pub fn new(state: &AppState) -> Self {
        PostContext {
            db: state.db.clone(),
            redis: state.redis.clone(),
            dispatcher: state.dispatcher.clone(),
            config: state.config().clone(),
            media: state.media.clone(),
            ap: state.ap.clone(),
            client_app: None,
            bus: state.bus.clone(),
        }
    }

    /// Build the context inside a job handler.
    pub fn from_job(ctx: &crate::jobs::JobContext, ap: Option<ApContext>) -> Self {
        PostContext {
            db: ctx.db.clone(),
            redis: ctx.redis.clone(),
            dispatcher: crate::jobs::Dispatcher::new(&ctx.redis, &ctx.config.jobs),
            config: ctx.config.clone(),
            media: ctx.media.clone(),
            ap,
            client_app: None,
            bus: Default::default(),
        }
    }

    /// Record the calling OAuth app name — entity rendering uses it
    /// for event-aware client detection (`events::entity`).
    pub fn set_client_app(&mut self, app_name: Option<&str>) {
        self.client_app = app_name.map(str::to_string);
    }

    /// Builder form of [`Self::set_client_app`] for handler-local
    /// contexts: `PostContext::new(&state).with_client_app(auth.app_name.as_deref())`.
    pub fn with_client_app(mut self, app_name: Option<&str>) -> Self {
        self.set_client_app(app_name);
        self
    }

    /// The public base URL status URIs and media URLs render against.
    pub fn base_url(&self) -> String {
        self.ap
            .as_ref()
            .map(|ap| ap.core.base_url.clone())
            .unwrap_or_else(|| federation_base_url(&self.config))
    }

    /// `uri`/`url` pair for a local status once its id is known.
    pub fn status_urls(&self, username: &str, status_id: i64) -> (String, String) {
        let base = self.base_url();
        (
            format!("{base}/ap/users/{username}/statuses/{status_id}"),
            format!("{base}/@{username}/{status_id}"),
        )
    }
}

// ---------------------------------------------------------------------------
// Visibility
// ---------------------------------------------------------------------------

/// Stored visibility values (the `statuses.visibility` CHECK set, minus
/// the redundant `private` spelling this boundary normalizes away).
pub const VISIBILITIES: &[&str] = &["public", "unlisted", "followers_only", "direct", "local"];

/// Normalize an API-supplied visibility to its stored value: Mastodon's
/// `private` and the `followers_only` alias both store
/// `followers_only`; `unlisted`/`public`/`direct`/`local` pass through.
pub fn normalize_visibility(input: &str) -> Result<String> {
    match input {
        "public" | "unlisted" | "direct" | "local" => Ok(input.to_string()),
        "private" | "followers_only" => Ok("followers_only".to_string()),
        other => Err(Error::Validation(format!(
            "visibility must be one of: public, unlisted, private, direct, local (got {other:?})"
        ))),
    }
}

/// Stored visibility → the Mastodon wire value (`followers_only` and
/// legacy `private` rows both render `private`; `local` has no
/// Mastodon spelling and reports verbatim).
pub fn wire_visibility(stored: &str) -> &'static str {
    match stored {
        "followers_only" | "private" => "private",
        "public" => "public",
        "unlisted" => "unlisted",
        "local" => "local",
        _ => "direct",
    }
}

/// A stored default-posting visibility (`accounts.default_visibility`)
/// to use when a request omits `visibility`. A legacy `direct` default
/// degrades to `followers_only` — `direct` requires explicit mentions a
/// fresh post may lack.
pub fn default_visibility(stored: &str) -> &'static str {
    match stored {
        "public" => "public",
        "unlisted" => "unlisted",
        "local" => "local",
        _ => "followers_only",
    }
}

/// The AP `to`/`cc` pair for a stored visibility. `followers` is the
/// author's followers-collection URL; `mentions` are resolved mention
/// actor URLs.
pub fn addressing(
    visibility: &str,
    followers: &str,
    mentions: &[String],
    audience: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let public = pubby_sdk::AS_PUBLIC.to_string();
    let push_audience = |items: &mut Vec<String>| {
        if let Some(audience) = audience {
            if !audience.is_empty() && !items.iter().any(|item| item == audience) {
                items.push(audience.to_string());
            }
        }
    };
    match visibility {
        "public" => {
            let mut cc = vec![followers.to_string()];
            push_audience(&mut cc);
            cc.extend(mentions.iter().cloned());
            (vec![public], cc)
        }
        "unlisted" => {
            let mut to = vec![followers.to_string()];
            to.extend(mentions.iter().cloned());
            let mut cc = vec![public];
            push_audience(&mut cc);
            (to, cc)
        }
        "direct" | "local" => {
            let mut to = mentions.to_vec();
            push_audience(&mut to);
            (to, Vec::new())
        }
        // followers_only / private
        _ => {
            let mut to = vec![followers.to_string()];
            push_audience(&mut to);
            to.extend(mentions.iter().cloned());
            (to, Vec::new())
        }
    }
}

// ---------------------------------------------------------------------------
// Status rows
// ---------------------------------------------------------------------------

/// The `statuses` row shape the services and entity mapper share.
#[derive(Debug, Clone)]
pub struct StatusRow {
    pub id: i64,
    pub account_id: i64,
    pub content: String,
    pub content_html: Option<String>,
    pub content_type: String,
    pub language: Option<String>,
    pub visibility: String,
    pub spoiler_text: Option<String>,
    pub sensitive: bool,
    pub local: bool,
    pub uri: Option<String>,
    pub url: Option<String>,
    pub in_reply_to_id: Option<i64>,
    pub in_reply_to_account_id: Option<i64>,
    /// Remote parent's AP URI — always written on ingest, and the
    /// link that relink-on-arrival and the ancestor walk use when
    /// `in_reply_to_id` is still NULL.
    pub in_reply_to_uri: Option<String>,
    pub reblog_of_id: Option<i64>,
    pub quote_of_id: Option<i64>,
    /// Remote quote target not (yet) materialized — `quote_of_id`
    /// back-fills when the quoted Create arrives (epic 13).
    pub quote_uri: Option<String>,
    /// FEP-044f approval stamp — the quoted author's `QuoteAuthorization`
    /// URI, emitted as `quoteAuthorization` once their `Accept` lands.
    pub quote_authorization_uri: Option<String>,
    /// FEP-044f consent policy chosen for this post. NULL means the
    /// author's current account default (remote rows and rows predating
    /// the column); newly authored local posts store the concrete value.
    pub quote_policy: Option<String>,
    /// Reply consent policy chosen for this post (same vocabulary as
    /// `quote_policy`). NULL means the author's current account default
    /// (remote rows and rows predating the column); newly authored local
    /// posts store the concrete value.
    pub reply_policy: Option<String>,
    /// Imported-copy provenance: the source platform's object URI —
    /// dedupe key and the `yonder.imported` marker (epic 31).
    pub original_id: Option<String>,
    /// The source's original publication instant on imported copies.
    pub original_created_at: Option<DateTime<Utc>>,
    /// The AP object `type` — `Note`/`Article`/`Question` for local
    /// posts (FEP-b2b8 long-form text is `Article`), the remote
    /// object's own `type` (`Note`, `Video`, `Audio`, `Page`, …) for
    /// remote statuses; NULL for rows ingested before the column
    /// existed. The read-time media self-heal uses it to bound
    /// re-fetches to A/V objects.
    pub object_type: Option<String>,
    /// AS2 `name` — the article headline (plain text, ≤500 chars).
    /// NULL on notes and rows predating the column.
    pub title: Option<String>,
    /// AS2 `summary` teaser for long-form posts (plain text, ≤2000
    /// chars); the AP layer renders it as HTML. Distinct from
    /// `spoiler_text` (the content warning).
    pub summary: Option<String>,
    /// The article's representative image (`media_attachments.id`) —
    /// emitted as the object's `image`; NULL falls back to the first
    /// image attachment.
    pub cover_media_id: Option<i64>,
    pub poll_id: Option<i64>,
    pub replies_count: i32,
    pub reblogs_count: i32,
    pub favourites_count: i32,
    pub quotes_count: i32,
    /// Local downvote total, maintained like `favourites_count`.
    pub downvotes_count: i32,
    pub edited_at: Option<DateTime<Utc>>,
    /// Origin-collected like/boost/quote totals — rendered as
    /// `GREATEST(local, remote)`, never merged into the local
    /// counters. NULL = never fetched.
    pub remote_likes_count: Option<i32>,
    pub remote_shares_count: Option<i32>,
    pub remote_quotes_count: Option<i32>,
    /// Origin-collected downvote total — lazily fetched, display-only.
    pub remote_downvotes_count: Option<i32>,
    pub remote_counts_fetched_at: Option<DateTime<Utc>>,
    /// Whether the cached origin totals may omit votes announced after
    /// the snapshot; the lazy refresh treats the row as due.
    pub remote_counts_stale: bool,
    /// Last `/context` read — the pruning recency predicate (written
    /// at most hourly per status).
    pub last_selected_at: Option<DateTime<Utc>>,
    /// Insertion time — remote `created_at` is the origin's
    /// `published`, so pruning ages context rows from when they were
    /// *stored*.
    pub fetched_at: DateTime<Utc>,
    pub tombstone: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub(crate) const STATUS_COLS: &str =
    "id, account_id, content, content_html, content_type, language, \
     visibility, spoiler_text, sensitive, local, uri, url, in_reply_to_id, \
     in_reply_to_account_id, in_reply_to_uri, reblog_of_id, quote_of_id, quote_uri, \
     quote_authorization_uri, quote_policy, reply_policy, original_id, original_created_at, object_type, title, summary, \
     cover_media_id, poll_id, replies_count, \
     reblogs_count, favourites_count, quotes_count, downvotes_count, edited_at, \
     remote_likes_count, remote_shares_count, remote_quotes_count, \
     remote_downvotes_count, remote_counts_fetched_at, remote_counts_stale, \
     last_selected_at, fetched_at, tombstone, \
     created_at, updated_at";

pub(crate) fn row_to_status(r: &sqlx::postgres::PgRow) -> StatusRow {
    use sqlx::Row;
    StatusRow {
        id: r.get("id"),
        account_id: r.get("account_id"),
        content: r.get("content"),
        content_html: r.get("content_html"),
        content_type: r.get("content_type"),
        language: r.get("language"),
        visibility: r.get("visibility"),
        spoiler_text: r.get("spoiler_text"),
        sensitive: r.get("sensitive"),
        local: r.get("local"),
        uri: r.get("uri"),
        url: r.get("url"),
        in_reply_to_id: r.get("in_reply_to_id"),
        in_reply_to_account_id: r.get("in_reply_to_account_id"),
        in_reply_to_uri: r.get("in_reply_to_uri"),
        reblog_of_id: r.get("reblog_of_id"),
        quote_of_id: r.get("quote_of_id"),
        quote_uri: r.get("quote_uri"),
        quote_authorization_uri: r.get("quote_authorization_uri"),
        quote_policy: r.get("quote_policy"),
        reply_policy: r.get("reply_policy"),
        original_id: r.get("original_id"),
        original_created_at: r.get("original_created_at"),
        object_type: r.get("object_type"),
        title: r.get("title"),
        summary: r.get("summary"),
        cover_media_id: r.get("cover_media_id"),
        poll_id: r.get("poll_id"),
        replies_count: r.get("replies_count"),
        reblogs_count: r.get("reblogs_count"),
        favourites_count: r.get("favourites_count"),
        quotes_count: r.get("quotes_count"),
        downvotes_count: r.get("downvotes_count"),
        edited_at: r.get("edited_at"),
        remote_likes_count: r.get("remote_likes_count"),
        remote_shares_count: r.get("remote_shares_count"),
        remote_quotes_count: r.get("remote_quotes_count"),
        remote_downvotes_count: r.get("remote_downvotes_count"),
        remote_counts_fetched_at: r.get("remote_counts_fetched_at"),
        remote_counts_stale: r.get("remote_counts_stale"),
        last_selected_at: r.get("last_selected_at"),
        fetched_at: r.get("fetched_at"),
        tombstone: r.get("tombstone"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// The effective FEP-044f quote policy for a post: the concrete
/// per-post value wins, falling back to the author's account default.
/// Unknown/legacy values resolve to `anyone`, the pre-feature
/// behaviour.
pub fn effective_quote_policy<'a>(
    row_override: Option<&'a str>,
    account_default: &'a str,
) -> &'a str {
    for value in [row_override, Some(account_default)].into_iter().flatten() {
        if crate::users::settings::QUOTE_POLICIES.contains(&value) {
            return value;
        }
    }
    "anyone"
}

/// The effective reply policy for a post: the concrete per-post value
/// wins, falling back to the author's account default. Unknown/legacy
/// values resolve to `anyone`, the pre-feature behaviour.
pub fn effective_reply_policy<'a>(
    row_override: Option<&'a str>,
    account_default: &'a str,
) -> &'a str {
    for value in [row_override, Some(account_default)].into_iter().flatten() {
        if crate::users::settings::REPLY_POLICIES.contains(&value) {
            return value;
        }
    }
    "anyone"
}

/// The visibility-aware form: reply policies are disabled for direct
/// posts. A DM's audience is its mentions, so applying an account
/// default there could lock the recipients out of the conversation
/// entirely (`nobody`) or exclude part of it (`followers`, `local`) —
/// direct posts always resolve to `mentioned`, whatever is stored or
/// defaulted. The evaluation points use this so existing rows are
/// covered too.
pub fn effective_reply_policy_for<'a>(
    visibility: &str,
    row_override: Option<&'a str>,
    account_default: &'a str,
) -> &'a str {
    if visibility == "direct" {
        return "mentioned";
    }
    effective_reply_policy(row_override, account_default)
}

/// Load a status by primary key (`None` for tombstones unless
/// `allow_tombstone`).
pub async fn load(db: &PgPool, status_id: i64) -> Result<Option<StatusRow>> {
    let row = sqlx::query(&format!(
        "SELECT {STATUS_COLS} FROM statuses WHERE id = $1 AND NOT tombstone"
    ))
    .bind(status_id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_status))
}

/// [`load`] for a set of ids in one round-trip — same `NOT tombstone`
/// filter. Returns a map keyed by status id.
pub async fn load_many(
    db: &PgPool,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, StatusRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {STATUS_COLS} FROM statuses WHERE id = ANY($1) AND NOT tombstone"
    ))
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let s = row_to_status(r);
            (s.id, s)
        })
        .collect())
}

/// Load a status including tombstoned rows (delete/object-serve paths).
pub async fn load_any(db: &PgPool, status_id: i64) -> Result<Option<StatusRow>> {
    let row = sqlx::query(&format!("SELECT {STATUS_COLS} FROM statuses WHERE id = $1"))
        .bind(status_id)
        .fetch_optional(db)
        .await?;
    Ok(row.as_ref().map(row_to_status))
}

/// Load a status by its AP `uri` (remote materialization, flag objects).
pub async fn load_by_uri(db: &PgPool, uri: &str) -> Result<Option<StatusRow>> {
    let row = sqlx::query(&format!(
        "SELECT {STATUS_COLS} FROM statuses WHERE uri = $1"
    ))
    .bind(uri)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_status))
}

/// Load a status by either its canonical AP `uri` or its human/web
/// `url`. Collection documents and some Pixelfed activities use the
/// latter form; the canonical URI wins when both forms coexist.
pub async fn load_by_uri_or_url(db: &PgPool, reference: &str) -> Result<Option<StatusRow>> {
    let row = sqlx::query(&format!(
        "SELECT {STATUS_COLS} FROM statuses \
         WHERE uri = $1 OR url = $1 \
         ORDER BY (uri = $1) DESC LIMIT 1"
    ))
    .bind(reference)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_status))
}

/// The AP URI this status quotes — `quote_of_id` resolves through the
/// target row; `quote_uri` covers remote targets not materialized yet.
pub async fn quote_target_uri(db: &PgPool, status: &StatusRow) -> Result<Option<String>> {
    match status.quote_of_id {
        Some(qid) => {
            sqlx::query_scalar::<_, Option<String>>("SELECT uri FROM statuses WHERE id = $1")
                .bind(qid)
                .fetch_optional(db)
                .await
                .map(|row| row.flatten())
                .map_err(Into::into)
        }
        None => Ok(status.quote_uri.clone()),
    }
}

/// `local` visibility's audience check: the viewer must be an account
/// *local to this instance* (`accounts.domain IS NULL`) — "logged on
/// the current instance". Remote accounts (e.g. AP signers resolved
/// through `signer_account_id`) fail this even though they have an
/// `accounts` row.
async fn local_viewer(db: &PgPool, account_id: i64) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = $1 AND domain IS NULL)",
    )
    .bind(account_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// The minimal read-side visibility primitive epic 15's timelines
/// extend: the author always sees their own; `public`/`unlisted` are
/// world-readable; `local` needs any authenticated *local* viewer;
/// `followers_only` needs an accepted `follows` row
/// from viewer to author *or* a `status_mentions` row (a mention
/// grants audience — Mastodon's `permitted?` — otherwise the
/// mentioned user could never reply to a thread addressed to them);
/// `direct` needs a `status_mentions` row. Anonymous viewers (`None`)
/// only see public/unlisted.
pub async fn can_see(
    db: &PgPool,
    status: &StatusRow,
    viewer_account_id: Option<i64>,
) -> Result<bool> {
    if Some(status.account_id) == viewer_account_id {
        return Ok(true);
    }
    // A viewer's blocks (either direction) and per-user domain blocks
    // hide the author's statuses entirely — direct fetches 404 like
    // audience-gated ones do.
    if let Some(v) = viewer_account_id {
        if crate::social::visibility::author_hidden(db, v, status.account_id).await? {
            return Ok(false);
        }
    }
    match status.visibility.as_str() {
        "public" | "unlisted" => Ok(true),
        "local" => match viewer_account_id {
            Some(viewer) => Ok(sqlx::query_scalar::<_, bool>(&format!(
                "SELECT EXISTS(SELECT 1 FROM statuses s \
                     WHERE s.id = $2 AND {}) \
                 OR (EXISTS(SELECT 1 FROM accounts va \
                     WHERE va.id = $1 AND va.domain IS NULL) \
                     AND EXISTS(SELECT 1 FROM status_mentions \
                     WHERE status_id = $2 AND account_id = $1))",
                local_gate("s", "$1")
            ))
            .bind(viewer)
            .bind(status.id)
            .fetch_one(db)
            .await?),
            None => Ok(false),
        },
        "direct" => match viewer_account_id {
            Some(viewer) => Ok(sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM status_mentions \
                 WHERE status_id = $1 AND account_id = $2)",
            )
            .bind(status.id)
            .bind(viewer)
            .fetch_one(db)
            .await?),
            None => Ok(false),
        },
        // followers_only / private
        _ => match viewer_account_id {
            Some(viewer) => Ok(sqlx::query_scalar::<_, bool>(&format!(
                "SELECT EXISTS(SELECT 1 FROM statuses s \
                     WHERE s.id = $2 AND {}) \
                 OR EXISTS(SELECT 1 FROM status_mentions \
                     WHERE status_id = $2 AND account_id = $1)",
                followers_only_gate("s", "$1")
            ))
            .bind(viewer)
            .bind(status.id)
            .fetch_one(db)
            .await?),
            None => Ok(false),
        },
    }
}

/// [`can_see`] for one status and many viewers in a constant number of
/// queries. Thread-subscription fan-out uses this inversion: a popular
/// thread must not cost one visibility round trip per subscriber for
/// every reply. The semantics mirror `can_see` exactly — the author is
/// always included, blocks/domain blocks hide every visibility level,
/// `local` requires a local viewer, mentions grant access to gated
/// audiences, and follower-only rows use the shared follower/group
/// gate.
pub async fn viewers_who_can_see(
    db: &PgPool,
    status: &StatusRow,
    viewers: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    let mut visible = std::collections::HashSet::new();
    if viewers.is_empty() {
        return Ok(visible);
    }
    let hidden =
        crate::social::visibility::hidden_author_viewers(db, viewers, status.account_id).await?;
    let unhidden: Vec<i64> = viewers
        .iter()
        .copied()
        .filter(|viewer| *viewer == status.account_id || !hidden.contains(viewer))
        .collect();
    visible.extend(
        unhidden
            .iter()
            .copied()
            .filter(|viewer| *viewer == status.account_id),
    );
    match status.visibility.as_str() {
        "public" | "unlisted" => visible.extend(unhidden),
        "local" => {
            let candidates: Vec<i64> = unhidden
                .into_iter()
                .filter(|viewer| !visible.contains(viewer))
                .collect();
            if !candidates.is_empty() {
                let local: std::collections::HashSet<i64> = sqlx::query_scalar(&format!(
                    "SELECT v.viewer_id FROM unnest($1::bigint[]) AS v(viewer_id) \
                     WHERE EXISTS(SELECT 1 FROM statuses s \
                         WHERE s.id = $2 AND {}) \
                        OR (EXISTS(SELECT 1 FROM accounts va \
                            WHERE va.id = v.viewer_id AND va.domain IS NULL) \
                            AND EXISTS(SELECT 1 FROM status_mentions sm \
                            WHERE sm.status_id = $2 AND sm.account_id = v.viewer_id))",
                    local_gate("s", "v.viewer_id")
                ))
                .bind(&candidates)
                .bind(status.id)
                .fetch_all(db)
                .await?
                .into_iter()
                .collect();
                visible.extend(local);
            }
        }
        // followers_only / private / direct
        _ => {
            let candidates: Vec<i64> = unhidden
                .into_iter()
                .filter(|viewer| !visible.contains(viewer))
                .collect();
            if !candidates.is_empty() {
                let gated: std::collections::HashSet<i64> = sqlx::query_scalar(&format!(
                    "SELECT v.viewer_id FROM unnest($1::bigint[]) AS v(viewer_id) \
                     WHERE EXISTS(SELECT 1 FROM status_mentions sm \
                         WHERE sm.status_id = $2 AND sm.account_id = v.viewer_id) \
                        OR EXISTS(SELECT 1 FROM statuses s \
                         WHERE s.id = $2 AND s.visibility <> 'direct' AND {})",
                    followers_only_gate("s", "v.viewer_id")
                ))
                .bind(&candidates)
                .bind(status.id)
                .fetch_all(db)
                .await?
                .into_iter()
                .collect();
                visible.extend(gated);
            }
        }
    }
    Ok(visible)
}

/// SQL gate for follower-only audiences. `viewer` is a SQL expression
/// that yields the viewer's account id (usually the `$1` bind; the
/// fan-out passes a column), and the status row sits under `alias`.
/// Besides the author-follow rule, a verified group post
/// (`local`/`announce`, never a bare `audience` claim) is visible to
/// accounts following that live group when the object was actually
/// addressed to the group's followers collection.
///
/// This is the single copy of the private-community audience rule —
/// timelines, context, notifications, search, direct reads and the
/// group fan-out all compose it so the privacy semantics cannot drift.
/// Author-follow branch of the restricted group audience. A
/// community-only row deliberately does not widen to the author's
/// followers; author and combined scopes do. Ungrouped rows (NULL)
/// keep ordinary Mastodon followers-only semantics. Even an unverified
/// author-claimed community row narrows this branch fail-closed; only
/// verified rows widen through the community branch below.
pub(crate) fn author_follow_gate(alias: &str, viewer: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM follows f \
                 WHERE f.account_id = {viewer} AND f.target_account_id = {alias}.account_id) \
         AND NOT EXISTS (SELECT 1 FROM status_groups sg \
                         WHERE sg.status_id = {alias}.id \
                           AND sg.audience_scope = 'community'))"
    )
}

/// Verified-community branch of the restricted group audience. An
/// author claim never widens visibility: the association must be
/// verified by the local group or its Announce, and the author-signed
/// object must really have addressed the community collection.
pub(crate) fn group_follow_gate(alias: &str, viewer: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM status_groups sg \
                JOIN follows gf ON gf.target_account_id = sg.group_id \
                  AND gf.account_id = {viewer} \
                JOIN accounts ga ON ga.id = sg.group_id \
                  AND ga.deleted_at IS NULL AND ga.suspended_at IS NULL \
                WHERE sg.status_id = {alias}.id \
                  AND sg.source IN ('local','announce') \
                  AND sg.followers_addressed \
                  AND sg.audience_scope IN ('community','combined'))"
    )
}

/// SQL gate for follower-only audiences. `viewer` is a SQL expression
/// that yields the viewer's account id (usually the `$1` bind; the
/// fan-out passes a column), and the status row sits under `alias`.
pub(crate) fn followers_only_gate(alias: &str, viewer: &str) -> String {
    format!(
        "({} OR {})",
        author_follow_gate(alias, viewer),
        group_follow_gate(alias, viewer)
    )
}

/// `local` visibility's audience gate. Ordinarily any account local to
/// this instance passes. A community-scoped local group post narrows
/// that to local followers of the verified community; mentions are
/// composed by callers as a separate explicit-mention exception.
pub(crate) fn local_gate(alias: &str, viewer: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM accounts va \
                 WHERE va.id = {viewer} AND va.domain IS NULL) \
         AND (NOT EXISTS (SELECT 1 FROM status_groups sg \
                          WHERE sg.status_id = {alias}.id \
                            AND sg.audience_scope = 'community') \
              OR EXISTS (SELECT 1 FROM status_groups sg \
                         JOIN follows gf ON gf.target_account_id = sg.group_id \
                           AND gf.account_id = {viewer} \
                         JOIN accounts ga ON ga.id = sg.group_id \
                           AND ga.deleted_at IS NULL AND ga.suspended_at IS NULL \
                         WHERE sg.status_id = {alias}.id \
                           AND sg.source IN ('local','announce') \
                           AND sg.audience_scope = 'community')))"
    )
}

/// Full stored-`local` predicate for status alias `alias`; viewer is `$1`.
pub(crate) fn local_predicate(alias: &str) -> String {
    format!(
        "({alias}.visibility = 'local' AND {})",
        local_gate(alias, "$1")
    )
}

/// The full visibility branch for stored `followers_only` and its wire
/// alias `private`. The viewer is the `$1` bind.
pub(crate) fn followers_only_predicate(alias: &str) -> String {
    format!(
        "({alias}.visibility IN ('followers_only', 'private') AND {})",
        followers_only_gate(alias, "$1")
    )
}

/// Long-form text (FEP-b2b8): `Article` (and the Mastodon-flavored
/// `Page`) statuses render with title/summary/cover metadata.
pub fn is_article(status: &StatusRow) -> bool {
    matches!(
        status.object_type.as_deref(),
        Some("Article") | Some("Page")
    )
}

/// Events (FEP-8a8e): `object_type == "Event"` statuses carry
/// structured event data in the `events` side table
/// (`events::model::EventRow`).
pub fn is_event(status: &StatusRow) -> bool {
    status.object_type.as_deref() == Some("Event")
}

/// [`can_see`] for a page of statuses in at most two queries — the
/// in-memory cases (own, world-readable, anonymous) resolve without
/// I/O; `direct` and follower-gated rows share one `status_mentions`
/// lookup, and follower-gated rows one `follows` lookup. Returns the
/// visible status ids.
pub async fn visible_ids(
    db: &PgPool,
    statuses: &[StatusRow],
    viewer: Option<i64>,
) -> Result<std::collections::HashSet<i64>> {
    let mut visible = std::collections::HashSet::new();
    let mut gated_ids = Vec::new();
    let mut gated: Vec<&StatusRow> = Vec::new();
    // `local` rows resolve in memory like public/unlisted — but only
    // for a viewer account local to this instance. The lookup runs
    // only when a `local` row is actually present.
    let viewer_local = match viewer {
        Some(v) if statuses.iter().any(|s| s.visibility == "local") => local_viewer(db, v).await?,
        _ => false,
    };
    for s in statuses {
        if Some(s.account_id) == viewer || matches!(s.visibility.as_str(), "public" | "unlisted") {
            visible.insert(s.id);
        } else if viewer.is_some() && (s.visibility != "local" || viewer_local) {
            // `local` rows a non-local viewer can't see never enter
            // the gated path — a mention or community relationship must
            // not leak them. Local rows still need SQL evaluation because
            // community-scoped local posts narrow the ordinary local gate.
            gated_ids.push(s.id);
            gated.push(s);
        }
    }
    let Some(v) = viewer else {
        return Ok(visible);
    };
    // Authors the viewer blocks (either direction) or domain-blocks
    // never surface — the batched [`can_see`] block check.
    let mut author_ids: Vec<i64> = statuses.iter().map(|s| s.account_id).collect();
    author_ids.sort_unstable();
    author_ids.dedup();
    let hidden_accounts = crate::social::visibility::hidden_authors(db, v, &author_ids).await?;
    let hidden_statuses: std::collections::HashSet<i64> = statuses
        .iter()
        .filter(|s| hidden_accounts.contains(&s.account_id))
        .map(|s| s.id)
        .collect();
    visible.retain(|id| !hidden_statuses.contains(id));
    if gated.is_empty() {
        return Ok(visible);
    }
    let mentioned: std::collections::HashSet<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT status_id FROM status_mentions \
         WHERE status_id = ANY($1) AND account_id = $2",
    )
    .bind(&gated_ids)
    .bind(v)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    // Batched form of the [`can_see`] follower gate: the shared
    // followers-only fragment covers both the author-follow and the
    // verified-group branch in one query. This path backs notification
    // rendering, so a private-community post visible through a group
    // follow must not drop out of the batch.
    let gated_visible: std::collections::HashSet<i64> = sqlx::query_scalar::<_, i64>(&format!(
        "SELECT s.id FROM statuses s \
         WHERE s.id = ANY($2) AND s.visibility <> 'direct' \
           AND ((s.visibility IN ('followers_only','private') AND {}) \
                OR (s.visibility = 'local' AND {}))",
        followers_only_gate("s", "$1"),
        local_gate("s", "$1")
    ))
    .bind(v)
    .bind(&gated_ids)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    for s in gated {
        if !hidden_statuses.contains(&s.id)
            && (mentioned.contains(&s.id) || gated_visible.contains(&s.id))
        {
            visible.insert(s.id);
        }
    }
    Ok(visible)
}

/// Register this epic's job handlers, replacing the stubs. `ap` is
/// `Some` when federation is enabled; publish/delete degrade to local
/// work without it.
pub fn register_jobs(registry: &mut crate::jobs::Registry, ap: Option<&ApContext>) {
    jobs::register(registry, ap);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_normalization() {
        assert_eq!(normalize_visibility("private").unwrap(), "followers_only");
        assert_eq!(
            normalize_visibility("followers_only").unwrap(),
            "followers_only"
        );
        assert_eq!(normalize_visibility("direct").unwrap(), "direct");
        assert_eq!(normalize_visibility("local").unwrap(), "local");
        assert!(normalize_visibility("friends").is_err());
    }

    #[test]
    fn wire_mapping() {
        assert_eq!(wire_visibility("followers_only"), "private");
        assert_eq!(wire_visibility("private"), "private");
        assert_eq!(wire_visibility("public"), "public");
        assert_eq!(wire_visibility("unlisted"), "unlisted");
        assert_eq!(wire_visibility("local"), "local");
    }

    #[test]
    fn effective_policy_resolution() {
        // Override wins, account default is the fallback, unknown and
        // legacy values resolve to `anyone`.
        for effective in [effective_quote_policy, effective_reply_policy] {
            assert_eq!(effective(Some("nobody"), "followers"), "nobody");
            assert_eq!(effective(Some("bogus"), "followers"), "followers");
            assert_eq!(effective(None, "followers"), "followers");
            assert_eq!(effective(None, "bogus"), "anyone");
            assert_eq!(effective(Some("nobody"), "bogus"), "nobody");
        }
    }

    #[test]
    fn reply_policy_disabled_for_direct_posts() {
        // A DM's audience is its mentions: the stored override and the
        // account default are both ignored, whatever they say.
        for stored in [None, Some("nobody"), Some("followers"), Some("anyone")] {
            assert_eq!(
                effective_reply_policy_for("direct", stored, "nobody"),
                "mentioned"
            );
        }
        // Other visibilities resolve normally.
        assert_eq!(
            effective_reply_policy_for("public", Some("nobody"), "anyone"),
            "nobody"
        );
        assert_eq!(
            effective_reply_policy_for("unlisted", None, "followers"),
            "followers"
        );
    }

    #[test]
    fn addressing_matrix() {
        let f = "https://ex/ap/users/u/followers".to_string();
        let m = vec!["https://remote/users/x".to_string()];
        let (to, cc) = addressing("public", &f, &m, None);
        assert_eq!(to, vec![pubby_sdk::AS_PUBLIC.to_string()]);
        assert!(cc.contains(&f) && cc.contains(&m[0]));
        let (to, cc) = addressing("unlisted", &f, &m, None);
        assert!(to.contains(&f) && cc == vec![pubby_sdk::AS_PUBLIC.to_string()]);
        let (to, cc) = addressing("followers_only", &f, &m, None);
        assert!(to.contains(&f) && cc.is_empty());
        let (to, cc) = addressing("direct", &f, &m, None);
        assert_eq!(to, m);
        assert!(cc.is_empty());
        // `local` never federates — its audience is nominal mentions.
        let (to, cc) = addressing("local", &f, &m, None);
        assert_eq!(to, m);
        assert!(cc.is_empty());

        let group = "https://remote/c/test";
        let (to, cc) = addressing("public", &f, &m, Some(group));
        assert!(cc.contains(&group.to_string()) && !to.contains(&group.to_string()));
        let (to, _) = addressing("followers_only", &f, &m, Some(group));
        assert!(to.contains(&group.to_string()));
        let (to, cc) = addressing("unlisted", &f, &m, Some(group));
        assert!(cc.contains(&group.to_string()) && !to.contains(&group.to_string()));
    }
}
