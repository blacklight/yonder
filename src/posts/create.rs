//! Status create / edit / delete — the write pipeline (epic 12).
//!
//! `create_status` runs: parse+validate → idempotency reserve →
//! mention resolution → render → persist (status + uri backfill +
//! media + poll + mentions + tags + idempotent-target in one
//! transaction) → fan-out (`FetchLinkPreview`, AP `Create`).
//! A future `scheduled_at` diverts into [`scheduled`] instead.
//!
//! `Idempotency-Key` is honored by the atomic
//! `status_idempotency_keys` record: a fresh `INSERT … ON CONFLICT DO
//! NOTHING` wins the reservation (`target_id` NULL = in flight), a
//! same-fingerprint completed row replays its typed result, a
//! different fingerprint is a 422, an in-flight duplicate is a
//! 409/retry.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::{http::middleware::auth::AuthContext, users::settings, Error, Result};

use super::{entity, mentions, polls, render, scheduled, PostContext, StatusRow};

/// A status create/update request as normalized params (JSON and form
/// bodies land in the same shape).
#[derive(Debug, Clone, Default)]
pub struct StatusParams {
    /// Raw source text.
    pub status: String,
    /// Whether the request carried the `status` key at all. JSON/form
    /// parsing synthesizes `""` for an absent key, so the edit path uses
    /// this marker to distinguish "keep the stored text" from an
    /// explicit empty body.
    pub status_present: bool,
    /// `text/plain` / `text/markdown`; `None` = the account's default
    /// (`accounts.default_content_type`, else the instance default).
    pub content_type: Option<String>,
    /// `public|unlisted|private|followers_only|direct|local`; `None` =
    /// account default.
    pub visibility: Option<String>,
    /// BCP-47 language; `None` = resolved user default.
    pub language: Option<String>,
    /// Mark media/content sensitive; `None` = account default.
    pub sensitive: Option<bool>,
    /// Content warning text (≤ 2000 chars).
    pub spoiler_text: Option<String>,
    /// Parent status id for replies.
    pub in_reply_to_id: Option<i64>,
    /// `media_attachments` ids to attach; `None` = the field was not
    /// supplied (on edit: keep the existing attachments).
    pub media_ids: Option<Vec<i64>>,
    /// Poll definition — exclusive with `media_ids`.
    pub poll: Option<polls::PollParams>,
    /// Quoted status id (epic 13) — exclusive with `in_reply_to_id`.
    pub quote_id: Option<i64>,
    /// FEP-044f quote-consent policy (`anyone`/`followers`/`local`/
    /// `mentioned`/`nobody`); `None` uses the account default on create
    /// and keeps the stored value on edit.
    pub quote_policy: Option<String>,
    /// Reply-consent policy (same vocabulary); `None` uses the account
    /// default on create and keeps the stored value on edit.
    pub reply_policy: Option<String>,
    /// Group/community target. Explicit API parameter; mention and
    /// reply carry-over are resolved during validation.
    pub group_id: Option<i64>,
    /// Restricted-audience anchor for a group post:
    /// `author|community|combined`. Meaningful only with
    /// `followers_only`/`private` or `local` visibility.
    pub group_audience: Option<String>,
    /// Future time → schedule instead of publishing.
    pub scheduled_at: Option<DateTime<Utc>>,
    /// `note`/`article` (case-insensitive; `Note`/`Article` also
    /// accepted) — the AP object type (FEP-b2b8). `None` = the
    /// account's `default_post_type`, else `note`.
    pub post_type: Option<String>,
    /// Article headline (AS2 `name`, ≤500 chars) — required for
    /// `article`, rejected for `note`.
    pub title: Option<String>,
    /// Article teaser (AS2 `summary`, ≤2000 chars, plain text).
    pub summary: Option<String>,
    /// `media_attachments` id of the representative image (AS2
    /// `image`); must be one of the status's image attachments.
    pub cover_media_id: Option<i64>,
    /// FEP-8a8e event payload — required when `post_type=event`.
    pub event: Option<crate::events::validate::EventParams>,
    /// Catodon-style event invite marker — when `Some`, the status is
    /// a DM inviting its mentions to the event at this AP URI; the
    /// serializer emits `yonder:inviteTo`/`catodon:inviteTo`. Internal
    /// use only (event DM-invite endpoint); `direct` visibility only.
    pub event_invite_uri: Option<String>,
}

/// The validated, resolved create payload (stored verbatim in
/// `scheduled_statuses.params` for scheduled posts).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ValidatedStatus {
    /// Raw source text (may be empty when media/poll present).
    pub status: String,
    /// `text/plain|text/markdown`.
    pub content_type: String,
    /// Stored visibility (`public|unlisted|followers_only|direct|local`).
    pub visibility: String,
    /// BCP-47 language (resolved through the user default chain).
    pub language: Option<String>,
    /// Sensitive flag.
    pub sensitive: bool,
    /// CW text, if any.
    pub spoiler_text: Option<String>,
    /// Parent status (validated to exist, be visible).
    pub in_reply_to_id: Option<i64>,
    /// Media ids to attach (already ownership-checked); `None` keeps
    /// the status's current attachments — meaningful only on edit.
    pub media_ids: Option<Vec<i64>>,
    /// Validated poll.
    pub poll: Option<polls::PollParams>,
    /// Resolved quote target (validated to exist, be visible; boost
    /// rows normalized to the original).
    #[serde(default)]
    pub quote_of_id: Option<i64>,
    /// Concrete FEP-044f quote-consent policy stamped on the post.
    /// Scheduled rows predating the field deserialize as `anyone`, the
    /// pre-feature behaviour.
    #[serde(default = "default_quote_policy")]
    pub quote_policy: String,
    /// Concrete reply-consent policy stamped on the post. Scheduled
    /// rows predating the field deserialize as `anyone`.
    #[serde(default = "default_reply_policy")]
    pub reply_policy: String,
    /// Resolved group/community target (`accounts.id`).
    #[serde(default)]
    pub group_id: Option<i64>,
    /// Resolved restricted-audience anchor for the group post. `None`
    /// for non-group and public/unlisted posts.
    #[serde(default)]
    pub group_audience: Option<String>,
    /// Wire object type selected for a top-level group post (`Page` or
    /// `Note`). Resolved during validation because the NodeInfo lookup
    /// must not run inside the insert transaction.
    #[serde(default)]
    pub group_object_type: Option<String>,
    /// `note`|`article` — resolved through the account default.
    #[serde(default = "default_post_type")]
    pub post_type: String,
    /// Article headline — `Some` only for `article` posts.
    #[serde(default)]
    pub title: Option<String>,
    /// Article teaser — `Some` only for `article` posts.
    #[serde(default)]
    pub summary: Option<String>,
    /// Representative-image attachment — `Some` only for `article`.
    #[serde(default)]
    pub cover_media_id: Option<i64>,
    /// Validated event payload — `Some` only for `post_type=event`
    /// creates; `None` on event edits that keep the stored payload.
    #[serde(default)]
    pub event: Option<crate::events::validate::ValidatedEvent>,
    /// Event-invite marker for DM invites — `Some` only when the
    /// create carried `StatusParams::event_invite_uri` on a `direct`
    /// status; persisted to `status_event_invites` (migration 0063).
    #[serde(default)]
    pub event_invite_uri: Option<String>,
}

fn default_post_type() -> String {
    "note".to_string()
}

fn default_quote_policy() -> String {
    "anyone".to_string()
}

fn default_reply_policy() -> String {
    "anyone".to_string()
}

/// What a create produced.
pub enum CreateOutcome {
    /// An immediate post — the Status entity JSON.
    Published(Value),
    /// A scheduled post — the ScheduledStatus entity JSON.
    Scheduled(Value),
}

const SPOILER_MAX: usize = 2000;
/// FEP-b2b8 `name` bound — a headline fits a line or two.
const TITLE_MAX: usize = 500;
/// FEP-b2b8 `summary` bound — a few sentences / short paragraph.
const SUMMARY_MAX: usize = 2000;

/// Group target metadata validation and serialization need.
#[derive(Debug, Clone)]
struct GroupTarget {
    id: i64,
    domain: Option<String>,
    locked: bool,
    followers_url: Option<String>,
}

async fn load_group_target(ctx: &PostContext, group_id: i64) -> Result<Option<GroupTarget>> {
    let row = sqlx::query(
        "SELECT id, actor_id, domain, locked, actor_data FROM accounts \
         WHERE id=$1 AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
    )
    .bind(group_id)
    .fetch_optional(&ctx.db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let domain: Option<String> = row.get("domain");
    let actor_id: String = row.get("actor_id");
    let actor_data: Value = row.get("actor_data");
    // Remote rows do not consistently mirror manuallyApprovesFollowers
    // into `accounts.locked`; the actor document is authoritative.
    let manually_approves = actor_data
        .get("manuallyApprovesFollowers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let followers_url = crate::activitypub::lookup::actor_collection_uri(&actor_data, "followers")
        .or_else(|| {
            domain
                .is_none()
                .then(|| crate::groups::context::local_group_followers_url(&actor_id))
        });
    Ok(Some(GroupTarget {
        id: row.get("id"),
        domain,
        locked: row.get::<bool, _>("locked") || manually_approves,
        followers_url,
    }))
}

/// The restricted audience of a verified community thread root. Replies
/// inherit it so a community-only thread cannot be widened accidentally
/// by the author's account default.
#[derive(Debug, Clone)]
struct ThreadGroup {
    id: i64,
    visibility: String,
    audience_scope: Option<String>,
}

/// The verified (`local`/`announce`-sourced) group of the thread
/// `parent_id` belongs to, resolved at the thread root. `None` when
/// the chain is incomplete — the deepest materialized ancestor still
/// references a missing parent, or the walk hit the cap — because an
/// orphan midpoint proves nothing about the true head's membership.
/// (`root_of` returns the deepest reached node even when the depth cap
/// truncates the walk, so the cap case is caught by the completeness
/// check below: a truncated node still has a parent.)
/// Unverified `audience` claims never satisfy this check: replying
/// into a community requires evidence the community itself vouched
/// for the thread.
async fn thread_verified_group(ctx: &PostContext, parent_id: i64) -> Result<Option<ThreadGroup>> {
    let cap = ctx.config.remote_context.path_max;
    let Some(root) = crate::groups::threads::root_of(&ctx.db, parent_id, cap).await? else {
        return Ok(None);
    };
    let complete_head: bool = sqlx::query_scalar(
        "SELECT in_reply_to_id IS NULL AND (in_reply_to_uri IS NULL OR in_reply_to_uri = '') \
         FROM statuses WHERE id = $1",
    )
    .bind(root)
    .fetch_optional(&ctx.db)
    .await?
    .unwrap_or(false);
    if !complete_head {
        return Ok(None);
    }
    let mut row = sqlx::query(
        "SELECT sg.group_id, s.visibility, sg.audience_scope \
         FROM status_groups sg JOIN statuses s ON s.id = sg.status_id \
         WHERE sg.status_id=$1 AND sg.source IN ('local','announce')",
    )
    .bind(root)
    .fetch_optional(&ctx.db)
    .await?;
    if row.is_none() {
        let evidence: Option<(Option<String>, i64)> = sqlx::query_as(
            "SELECT s.uri, sg.group_id FROM statuses s \
             JOIN status_groups sg ON sg.status_id=s.id \
             WHERE s.id=$1 AND sg.source='audience'",
        )
        .bind(root)
        .fetch_optional(&ctx.db)
        .await?;
        if let (Some(ap), Some((Some(uri), group_id))) = (&ctx.ap, evidence) {
            let mut conn = ctx.db.acquire().await?;
            let group = crate::groups::context::group_context_for_id(&mut conn, group_id).await?;
            drop(conn);
            if let Some(group) = group {
                match crate::groups::announce::reconcile_stored_announces(&ap.core, &uri, &group)
                    .await
                {
                    Ok(reconciled) if reconciled > 0 => {
                        row = sqlx::query(
                            "SELECT sg.group_id, s.visibility, sg.audience_scope \
                             FROM status_groups sg JOIN statuses s ON s.id = sg.status_id \
                             WHERE sg.status_id=$1 AND sg.source IN ('local','announce')",
                        )
                        .bind(root)
                        .fetch_optional(&ctx.db)
                        .await?;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(status_id = root, uri = %uri, error = %e, "group announce reconciliation failed");
                    }
                }
            }
        }
    }
    Ok(row.map(|row| ThreadGroup {
        id: row.get("group_id"),
        visibility: row.get("visibility"),
        audience_scope: row.get("audience_scope"),
    }))
}

async fn explicit_or_parent_group(
    ctx: &PostContext,
    params: &StatusParams,
    status_text: &str,
    parent_id: Option<i64>,
) -> Result<(Option<i64>, Option<ThreadGroup>)> {
    if let Some(group_id) = params.group_id {
        if load_group_target(ctx, group_id).await?.is_none() {
            return Err(Error::Validation("group_id is not a visible group".into()));
        }
        // A reply maps into a group only when its parent thread
        // actually belongs to that group (plan §5.4.5) — otherwise the
        // wire shape would claim a community the thread head never
        // joined, and group followers would receive foreign threads.
        // An explicit target contradicting the thread's verified
        // community is the author's error (422); so is one the thread
        // can't verify at all, because silently dropping an explicit
        // community choice could mis-scope a locked-community reply.
        if let Some(parent_id) = parent_id {
            let thread = thread_verified_group(ctx, parent_id).await?;
            return match thread {
                Some(ref root_group) if root_group.id == group_id => Ok((Some(group_id), thread)),
                Some(_) => Err(Error::Validation(
                    "post belongs to another community's thread".to_string(),
                )),
                None => Err(Error::Validation(
                    "the parent thread does not belong to this community".to_string(),
                )),
            };
        }
        return Ok((Some(group_id), None));
    }
    // On a reply a Group mention never derives a target: when it
    // matches the thread's community the parent inheritance below
    // already covers it, and when it conflicts the mention stays a
    // plain mention rather than rehoming the reply into another
    // community's audience. Targeting input on replies is the
    // explicit `group_id` above or nothing.
    if parent_id.is_none() {
        // First mention that already resolves to a Group account. Unknown
        // remote mentions are deliberately not resolved here — validation
        // stays free of WebFinger side effects; the explicit picker is the
        // reliable path for a never-seen remote group.
        for token in mentions::extract(status_text) {
            // `group@<this-instance>` names a local community — its row
            // carries `domain IS NULL`, so the FQN folds into the bare
            // `group` form exactly like mention resolution does.
            let remote_domain = token
                .domain
                .as_deref()
                .filter(|d| !crate::activitypub::own_domain(&ctx.config, d));
            let row: Option<i64> = match remote_domain {
                None => {
                    sqlx::query_scalar(
                        "SELECT id FROM accounts WHERE lower(username)=lower($1) AND domain IS NULL \
                         AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
                    )
                    .bind(&token.username)
                    .fetch_optional(&ctx.db)
                    .await?
                }
                Some(domain) => {
                    sqlx::query_scalar(
                        "SELECT id FROM accounts WHERE lower(username)=lower($1) AND lower(domain)=lower($2) \
                         AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
                    )
                    .bind(&token.username)
                    .bind(domain)
                    .fetch_optional(&ctx.db)
                    .await?
                }
            };
            if row.is_some() {
                return Ok((row, None));
            }
        }
    }
    if let Some(parent_id) = parent_id {
        // Replies inherit only the thread's verified community. An
        // author-claimed `audience` row is evidence of targeting intent
        // on the parent itself, but not evidence that the community
        // accepted the thread — and an incomplete ancestor chain proves
        // nothing about the true head. Until the group's own Announce
        // verifies the association, the reply stays ordinary here just
        // as explicit targeting fails closed above.
        let thread = thread_verified_group(ctx, parent_id).await?;
        return Ok((thread.as_ref().map(|thread| thread.id), thread));
    }
    Ok((None, None))
}

async fn enforce_local_group_posting(
    ctx: &PostContext,
    account_id: i64,
    group: &GroupTarget,
) -> Result<()> {
    if group.domain.is_some() {
        return Ok(());
    }
    let policy: Option<String> =
        sqlx::query_scalar("SELECT posting_policy FROM groups WHERE account_id=$1")
            .bind(group.id)
            .fetch_optional(&ctx.db)
            .await?;
    let moderator: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group.id)
    .bind(account_id)
    .fetch_one(&ctx.db)
    .await?;
    if moderator {
        return Ok(());
    }
    let follower: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE target_account_id=$1 AND account_id=$2)",
    )
    .bind(group.id)
    .bind(account_id)
    .fetch_one(&ctx.db)
    .await?;
    if group.locked && !follower {
        return Err(Error::Forbidden("the group requires an approved follow"));
    }
    let allowed = match policy.as_deref().unwrap_or("anyone") {
        "anyone" => true,
        "members" => follower,
        "moderators" => false,
        _ => false,
    };
    if !allowed {
        return Err(Error::Forbidden(
            "the group posting policy does not allow this post",
        ));
    }
    Ok(())
}

/// First line of the *rendered plain text*, not the markup source —
/// otherwise a leading Markdown link or emphasis would leak its syntax
/// into the `Page` title.
fn html_text_preserving_lines(html: &str) -> String {
    use scraper::node::Node;

    fn newline(out: &mut String) {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    }
    fn walk(el: &scraper::ElementRef<'_>, out: &mut String) {
        for child in el.children() {
            match child.value() {
                Node::Text(text) => out.push_str(text),
                Node::Element(elem) => {
                    let Some(eref) = scraper::ElementRef::wrap(child) else {
                        continue;
                    };
                    let name = elem.name();
                    if name == "br" {
                        newline(out);
                        continue;
                    }
                    if name == "a" {
                        let text: String = eref.text().collect();
                        let compact: String =
                            text.trim().chars().filter(|c| !c.is_whitespace()).collect();
                        if compact.starts_with("http://") || compact.starts_with("https://") {
                            if let Some(href) = elem
                                .attr("href")
                                .filter(|h| h.starts_with("http://") || h.starts_with("https://"))
                            {
                                out.push_str(href);
                                continue;
                            }
                        }
                    }
                    let block = matches!(
                        name,
                        "p" | "div"
                            | "blockquote"
                            | "pre"
                            | "ul"
                            | "ol"
                            | "li"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "tr"
                    );
                    if block {
                        newline(out);
                    }
                    walk(&eref, out);
                    if block {
                        newline(out);
                    }
                }
                _ => {}
            }
        }
    }

    let fragment = scraper::Html::parse_fragment(html);
    let mut out = String::new();
    walk(&fragment.root_element(), &mut out);
    out
}

fn rendered_first_line_title(ctx: &PostContext, text: &str, content_type: &str) -> Option<String> {
    let rendered = render::render(text, content_type, &[], &ctx.base_url(), &ctx.config);
    html_text_preserving_lines(&rendered.html)
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(200).collect::<String>())
}

/// Lemmy-like targets prefer `Page`; Friendica and other known
/// software prefer a titled `Note`. A failed/unknown NodeInfo lookup
/// falls back to `Page`, the more conservative Threadiverse shape.
///
/// Mastodon trade-off (plan §13 Q8, unconfirmed — the per-target
/// policy stays until the owner decides): Mastodon renders a `Page`
/// as a title plus a link rather than a conventional status body, so
/// group threads targeting Lemmy/PieFed/Mbin or Yonder-hosted
/// communities do not read as ordinary statuses there. The proposed
/// Q8 revision (`Note` + `name` on every target) would fix Mastodon
/// rendering at the cost of Lemmy's native `Page` type.
async fn group_object_type(ctx: &PostContext, group: &GroupTarget) -> String {
    if group.domain.is_none() {
        return "Page".to_string();
    }
    let Some(domain) = &group.domain else {
        return "Page".to_string();
    };
    let Some(ap) = &ctx.ap else {
        return "Page".to_string();
    };
    match crate::activitypub::nodeinfo::software_of(&ap.core, domain)
        .await
        .as_deref()
    {
        Some("lemmy" | "piefed" | "mbin") => "Page".to_string(),
        Some(_) => "Note".to_string(),
        None => "Page".to_string(),
    }
}

/// Parse+validate `params` against config, settings defaults and the
/// database (`in_reply_to` visibility, media ownership).
/// `editing_status_id` is the status being edited (if any) — media
/// already attached to it may be re-submitted.
pub async fn validate(
    ctx: &PostContext,
    auth: &AuthContext,
    params: &StatusParams,
    editing_status_id: Option<i64>,
) -> Result<ValidatedStatus> {
    let config = &ctx.config;
    // New statuses from a moved account are refused; edits to
    // pre-move posts stay allowed (the author still owns them).
    if editing_status_id.is_none() {
        let moved: bool = sqlx::query_scalar(
            "SELECT moved_to_account_id IS NOT NULL FROM accounts WHERE id = $1",
        )
        .bind(auth.account_id)
        .fetch_one(&ctx.db)
        .await?;
        if moved {
            return Err(Error::Forbidden(
                "the account has moved; posting is disabled",
            ));
        }
    }
    let user_settings = settings::load(&ctx.db, auth.user_id).await?;
    // The stored object type on edit — an `Event` status keeps its
    // post type (edits can't convert it to a note/article, which
    // would orphan the `events` side-table row).
    #[derive(Default, sqlx::FromRow)]
    struct StoredEdit {
        object_type: Option<String>,
        visibility: Option<String>,
        quote_policy: Option<String>,
        reply_policy: Option<String>,
        content: Option<String>,
    }
    let stored: StoredEdit = match editing_status_id {
        Some(id) => sqlx::query_as(
            "SELECT object_type, visibility, quote_policy, reply_policy, content \
             FROM statuses WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&ctx.db)
        .await?
        .unwrap_or_default(),
        None => StoredEdit::default(),
    };
    let existing_object_type = stored.object_type;
    let stored_visibility = stored.visibility;
    let stored_quote_policy = stored.quote_policy;
    let stored_reply_policy = stored.reply_policy;
    let stored_content = stored.content;
    // Mastodon accepts partial edits: an omitted `status` key keeps the
    // stored source. Parsing normalizes absence to `""`, so
    // `status_present` is the only reliable distinction from an explicit
    // empty body.
    let status_text = if editing_status_id.is_some() && !params.status_present {
        stored_content.clone().unwrap_or_default()
    } else {
        params.status.clone()
    };
    let editing_is_event = existing_object_type.as_deref() == Some("Event");
    // An event intent relaxes the empty-body rule — the event name
    // lives in `title`, the description may legitimately be empty.
    let event_intent = editing_is_event
        || params.event.is_some()
        || params
            .post_type
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("event"));

    let content_type = params
        .content_type
        .clone()
        .unwrap_or_else(|| user_settings.effective_content_type(config).to_string());
    if !matches!(content_type.as_str(), "text/plain" | "text/markdown") {
        return Err(Error::Validation(format!(
            "content_type must be text/plain or text/markdown (got {content_type:?})"
        )));
    }
    if status_text.chars().count() > config.content.max_post_length as usize {
        return Err(Error::Validation(format!(
            "status is too long (at most {} characters)",
            config.content.max_post_length
        )));
    }
    let has_media = params.media_ids.as_ref().is_some_and(|ids| !ids.is_empty());
    if params.poll.is_some() && has_media {
        return Err(Error::Validation(
            "a status is either poll or media, not both".to_string(),
        ));
    }
    // An edit that omits `visibility` keeps the stored one — resetting
    // to the account default would silently widen e.g. a `direct` post.
    let mut visibility = match &params.visibility {
        Some(v) => super::normalize_visibility(v)?,
        None => match editing_status_id {
            Some(_) => stored_visibility.clone().unwrap_or_else(|| {
                super::default_visibility(&user_settings.default_visibility).to_string()
            }),
            None => super::default_visibility(&user_settings.default_visibility).to_string(),
        },
    };
    // Unlike visibility, the policy chosen at creation is concrete:
    // later account-default changes do not silently rewrite the consent
    // already advertised for an existing post. On edit an omitted value
    // keeps the stored one.
    let quote_policy = match params.quote_policy.as_deref() {
        Some(raw) => {
            let value = raw.trim().to_ascii_lowercase();
            settings::validate_quote_policy(&value)?;
            value
        }
        None => match editing_status_id {
            Some(_) => stored_quote_policy.unwrap_or_else(|| user_settings.quote_policy.clone()),
            None => user_settings.quote_policy.clone(),
        },
    };
    let reply_policy = match params.reply_policy.as_deref() {
        Some(raw) => {
            let value = raw.trim().to_ascii_lowercase();
            settings::validate_reply_policy(&value)?;
            value
        }
        None => match editing_status_id {
            Some(_) => stored_reply_policy.unwrap_or_else(|| user_settings.reply_policy.clone()),
            None => user_settings.reply_policy.clone(),
        },
    };
    let language = match &params.language {
        Some(l) if !l.trim().is_empty() => Some(l.trim().to_string()),
        _ => Some(settings::effective_language(
            user_settings.default_language.as_deref(),
            user_settings.locale.as_deref(),
            None,
            config,
        )),
    };
    // `force_sensitive` (moderation `sensitive` action) overrides both
    // the caller's flag and the account default.
    let force_sensitive: bool =
        sqlx::query_scalar("SELECT force_sensitive FROM accounts WHERE id = $1")
            .bind(auth.account_id)
            .fetch_one(&ctx.db)
            .await?;
    let sensitive = force_sensitive || params.sensitive.unwrap_or(user_settings.default_sensitive);
    let mut spoiler_text = params.spoiler_text.clone().filter(|s| !s.trim().is_empty());
    if let Some(s) = &spoiler_text {
        if s.chars().count() > SPOILER_MAX {
            return Err(Error::Validation(format!(
                "spoiler_text must be at most {SPOILER_MAX} characters"
            )));
        }
    }
    if params.in_reply_to_id.is_some() && params.quote_id.is_some() {
        return Err(Error::Validation(
            "a status is either a reply or a quote, not both".to_string(),
        ));
    }
    // The effective reply parent: the supplied id, or — on edit,
    // which can't retarget — the status's stored parent (the UPDATE
    // still writes `visibility`, so "post direct → edit to public"
    // would otherwise bypass the guard). A direct parent pins the
    // reply to `direct`: an explicit wider audience is a leak (422),
    // an omitted one inherits the conversation's scope. A `local`
    // parent likewise pins the reply to the instance — `local` or
    // narrower (`direct`) only, since anything wider would federate
    // the reply text.
    let effective_parent = match params.in_reply_to_id {
        Some(id) => Some(id),
        None => match editing_status_id {
            Some(id) => sqlx::query_scalar::<_, Option<i64>>(
                "SELECT in_reply_to_id FROM statuses WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&ctx.db)
            .await?
            .flatten(),
            None => None,
        },
    };
    if let Some(parent_id) = effective_parent {
        match super::load(&ctx.db, parent_id).await? {
            Some(parent) if super::can_see(&ctx.db, &parent, Some(auth.account_id)).await? => {
                // A supplied parent is this server's own authority for
                // local posts — enforce the reply policy synchronously
                // at creation. Edits are never re-gated, even when a
                // client resupplies `in_reply_to_id` (the value is not
                // applied): the reply was accepted under this parent,
                // and its author may always edit their own content —
                // policies are never retroactive.
                if params.in_reply_to_id.is_some() && editing_status_id.is_none() {
                    crate::interactions::reply::ensure_c2s_policy(ctx, auth.account_id, &parent)
                        .await?;
                }
                let pin = match parent.visibility.as_str() {
                    "direct" if visibility != "direct" => Some(("direct", "direct")),
                    "local" if !matches!(visibility.as_str(), "local" | "direct") => {
                        Some(("local", "local or direct"))
                    }
                    _ => None,
                };
                if let Some((pin, allowed)) = pin {
                    if params.visibility.is_none() {
                        visibility = pin.to_string();
                    } else {
                        return Err(Error::Validation(format!(
                            "a reply to a {} status must be {allowed}",
                            parent.visibility
                        )));
                    }
                }
            }
            // A *supplied* parent that fails to resolve is the client's
            // 404; a stored one the author lost sight of is inherited
            // context, not theirs to re-validate.
            _ if params.in_reply_to_id.is_some() => {
                return Err(Error::NotFound("in_reply_to status".into()));
            }
            _ => {}
        }
    }
    // A quote_id on edit is validated but not applied — Mastodon
    // forbids retargeting a quote post-hoc.
    let quote_target = match params.quote_id {
        Some(qid) => {
            let target =
                crate::interactions::quote::validate_target(ctx, qid, auth.account_id).await?;
            // A local target's FEP-044f policy is this server's own
            // authority — enforce it synchronously (remote targets go
            // through the outbound QuoteRequest flow instead).
            crate::interactions::quote::ensure_c2s_policy(ctx, auth.account_id, &target).await?;
            Some(target)
        }
        None => match editing_status_id {
            Some(id) => match super::load(&ctx.db, id).await? {
                Some(s) => match s.quote_of_id {
                    Some(qid) => super::load(&ctx.db, qid).await?,
                    None => None,
                },
                None => None,
            },
            None => None,
        },
    };
    // Quoting a `local` target pins the quote to `local` too: the
    // `RE:` link and FEP-0449 quote URI ride the document that
    // `public`/`unlisted`/`followers_only`/`direct` posts federate,
    // which would leak the instance-only target's existence.
    if let Some(target) = &quote_target {
        if target.visibility == "local" && visibility != "local" {
            if params.visibility.is_none() {
                visibility = "local".to_string();
            } else {
                return Err(Error::Validation(
                    "a quote of a local status must itself be local".to_string(),
                ));
            }
        }
    }
    let quote_of_id = quote_target.map(|t| t.id);
    let (mut group_id, thread_group) =
        explicit_or_parent_group(ctx, params, &status_text, effective_parent).await?;
    // Edits preserve the stored association when the client does not
    // resubmit targeting information; otherwise every ordinary edit of
    // a top-level group post would silently revert it to a Note. The
    // audience anchor rides the same preservation rule.
    let mut stored_group_audience: Option<String> = None;
    if group_id.is_none() {
        if let Some(editing) = editing_status_id {
            let stored = sqlx::query(
                "SELECT group_id, audience_scope FROM status_groups WHERE status_id=$1",
            )
            .bind(editing)
            .fetch_optional(&ctx.db)
            .await?;
            if let Some(stored) = stored {
                group_id = stored.get("group_id");
                stored_group_audience = stored.get("audience_scope");
            }
        }
    }
    let group = match group_id {
        Some(id) => load_group_target(ctx, id).await?,
        None => None,
    };
    // A parent/stored association can point at a group tombstoned after
    // the parent was written. Normalize it away rather than serializing
    // a Page with no corresponding verified audience.
    let group_id = group.as_ref().map(|group| group.id);
    let mut group_audience: Option<String> = None;
    if let Some(group) = &group {
        if visibility == "direct" {
            return Err(Error::Validation(
                "a direct status cannot target a group".to_string(),
            ));
        }
        if params.poll.is_some() {
            return Err(Error::Validation(
                "a group post cannot have a poll".to_string(),
            ));
        }
        if matches!(params.post_type.as_deref(), Some("article" | "event")) {
            return Err(Error::Validation(
                "a group post cannot use post_type=article or post_type=event".to_string(),
            ));
        }
        enforce_local_group_posting(ctx, auth.account_id, group).await?;
        if group.locked && visibility == "local" {
            return Err(Error::Validation(
                "an instance-only status cannot target a locked group".to_string(),
            ));
        }

        let requested_scope = match params.group_audience.as_deref() {
            None => None,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "author" => Some("author".to_string()),
                "community" => Some("community".to_string()),
                "combined" => Some("combined".to_string()),
                other => {
                    return Err(Error::Validation(format!(
                        "group_audience must be one of: author, community, combined (got {other:?})"
                    )))
                }
            },
        };
        if matches!(visibility.as_str(), "public" | "unlisted") && requested_scope.is_some() {
            return Err(Error::Validation(
                "group_audience applies only to followers-only or local group posts".to_string(),
            ));
        }
        if visibility == "local" && requested_scope.as_deref() == Some("combined") {
            return Err(Error::Validation(
                "group_audience=combined is not meaningful for a local group post".to_string(),
            ));
        }

        let inherited_scope = thread_group
            .as_ref()
            .and_then(|thread| thread.audience_scope.clone());
        let mut scope = requested_scope
            .clone()
            .or(inherited_scope)
            .or_else(|| stored_group_audience.clone());
        if matches!(visibility.as_str(), "followers_only" | "private" | "local") && scope.is_none()
        {
            // New restricted group posts are community-anchored unless
            // the author explicitly chooses the author or combined
            // scope. Public/unlisted posts leave the dimension NULL.
            scope = Some("community".to_string());
        }

        // Restricted community threads keep one audience for the whole
        // thread. Omitting visibility/audience inherits the root; an
        // explicit mismatch is a validation error rather than a silent
        // widening of other participants' replies.
        if let Some(thread) = &thread_group {
            if matches!(thread.visibility.as_str(), "followers_only" | "private") {
                let thread_visibility = super::normalize_visibility(&thread.visibility)?;
                let thread_scope = thread
                    .audience_scope
                    .clone()
                    .unwrap_or_else(|| "community".to_string());
                if params.visibility.is_none() {
                    visibility = thread_visibility.clone();
                    scope = Some(thread_scope.clone());
                }
                if visibility != thread_visibility
                    || scope.as_deref() != Some(thread_scope.as_str())
                {
                    return Err(Error::Validation(
                        "a reply in a restricted community thread must keep the thread audience"
                            .to_string(),
                    ));
                }
            } else if thread.visibility == "local" {
                let thread_scope = thread
                    .audience_scope
                    .clone()
                    .unwrap_or_else(|| "author".to_string());
                if visibility == "local" && scope.as_deref() != Some(thread_scope.as_str()) {
                    return Err(Error::Validation(
                        "a reply in a local community thread must keep the thread audience"
                            .to_string(),
                    ));
                }
            }
        }

        if group.locked && matches!(visibility.as_str(), "public" | "unlisted") {
            // Preserve the established locked-group coercion, now with
            // the only audience compatible with a private community.
            visibility = "followers_only".to_string();
            scope = Some("community".to_string());
        }
        if group.locked
            && matches!(visibility.as_str(), "followers_only" | "private" | "local")
            && scope.as_deref() != Some("community")
        {
            return Err(Error::Validation(
                "a locked group requires group_audience=community".to_string(),
            ));
        }
        if matches!(visibility.as_str(), "followers_only" | "private")
            && matches!(scope.as_deref(), Some("community" | "combined"))
            && group.followers_url.is_none()
        {
            return Err(Error::Validation(
                "the target group does not expose a followers collection".to_string(),
            ));
        }
        group_audience = match visibility.as_str() {
            "followers_only" | "private" | "local" => scope,
            _ => None,
        };
    } else if params.group_audience.is_some() {
        return Err(Error::Validation(
            "group_audience requires a group target".to_string(),
        ));
    }
    if let Some(poll) = &params.poll {
        polls::validate(ctx, poll)?;
    }
    // Post type (FEP-b2b8 + FEP-8a8e): `note`, `article` or `event`,
    // resolved through the account's `default_post_type`. Editing an
    // event keeps `event` even when `post_type` is omitted; an
    // explicit non-event type on an event status is rejected below.
    let post_type = match params.post_type.as_deref() {
        Some(raw) if raw.trim().eq_ignore_ascii_case("event") => "event".to_string(),
        Some(raw) => crate::users::settings::normalize_post_type(raw)?,
        None if editing_is_event => "event".to_string(),
        // Group posts have their own wire shape (`Page` or titled
        // `Note`); a note/article account default is not a post-type
        // conflict the caller explicitly chose.
        None if group.is_some() => "note".to_string(),
        None => user_settings
            .default_post_type
            .as_deref()
            .and_then(|v| crate::users::settings::normalize_post_type(v).ok())
            .unwrap_or_else(|| "note".to_string()),
    };
    if editing_is_event && post_type != "event" {
        return Err(Error::Validation(
            "an event cannot change its post type".to_string(),
        ));
    }
    if group.is_some() && matches!(post_type.as_str(), "article" | "event") {
        return Err(Error::Validation(
            "a group post cannot use post_type=article or post_type=event".to_string(),
        ));
    }
    let article = post_type == "article";
    let is_event = post_type == "event";
    let mut event = None;
    let mut title = params.title.clone().map(|t| t.trim().to_string());
    // Event name fallback: `title` is the FEP-8a8e `name`. When the
    // client omits it, a create borrows the status text (the composer
    // sends a dedicated name field; API callers get ergonomic
    // single-field authoring) and an edit keeps the stored title so
    // description edits don't silently rename the event.
    if title.is_none() && is_event {
        title = match editing_status_id {
            Some(id) => {
                sqlx::query_scalar::<_, Option<String>>("SELECT title FROM statuses WHERE id = $1")
                    .bind(id)
                    .fetch_one(&ctx.db)
                    .await?
            }
            None => {
                let t = status_text.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
        };
    }
    let summary = params.summary.clone().map(|s| s.trim().to_string());
    if article {
        let Some(title) = &title else {
            return Err(Error::Validation("an article requires a title".to_string()));
        };
        if title.is_empty() {
            return Err(Error::Validation("an article requires a title".to_string()));
        }
        if title.chars().count() > TITLE_MAX {
            return Err(Error::Validation(format!(
                "title must be at most {TITLE_MAX} characters"
            )));
        }
        if let Some(s) = &summary {
            if s.chars().count() > SUMMARY_MAX {
                return Err(Error::Validation(format!(
                    "summary must be at most {SUMMARY_MAX} characters"
                )));
            }
        }
        if params.poll.is_some() {
            return Err(Error::Validation(
                "an article cannot have a poll".to_string(),
            ));
        }
        if let Some(cover_id) = params.cover_media_id {
            check_cover_claimable(
                ctx,
                auth.account_id,
                cover_id,
                editing_status_id,
                params.media_ids.as_deref(),
            )
            .await?;
        }
        // An edit keeps the existing poll when `poll` is omitted —
        // the resulting object would be a `Question`, not an
        // `Article`.
        if let Some(status_id) = editing_status_id {
            let has_poll: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM statuses WHERE id = $1 AND poll_id IS NOT NULL)",
            )
            .bind(status_id)
            .fetch_one(&ctx.db)
            .await?;
            if has_poll && params.poll.is_none() {
                return Err(Error::Validation(
                    "an article cannot have a poll".to_string(),
                ));
            }
        }
    } else if is_event {
        // FEP-8a8e: `title` is the event name; the description stays
        // in `status`. Events are thread roots — no replies, no
        // polls, no article cover (banner/flyer live in the event
        // payload). An event edit may omit `event` to keep the
        // stored payload. `events.enabled = false` blocks *new*
        // events only — edits to existing ones still work.
        if editing_status_id.is_none() && !config.events.enabled {
            return Err(Error::Forbidden("events are disabled on this instance"));
        }
        if params.in_reply_to_id.is_some() {
            return Err(Error::Validation("an event cannot be a reply".to_string()));
        }
        if params.poll.is_some() {
            return Err(Error::Validation("an event cannot have a poll".to_string()));
        }
        if summary.is_some() || params.cover_media_id.is_some() {
            return Err(Error::Validation(
                "summary and cover_media_id require post_type=article".to_string(),
            ));
        }
        let Some(title) = &title else {
            return Err(Error::Validation("an event requires a title".to_string()));
        };
        if title.is_empty() {
            return Err(Error::Validation("an event requires a title".to_string()));
        }
        if title.chars().count() > TITLE_MAX {
            return Err(Error::Validation(format!(
                "title must be at most {TITLE_MAX} characters"
            )));
        }
        match &params.event {
            Some(ep) => {
                event = Some(
                    crate::events::validate::validate(
                        ctx,
                        auth.account_id,
                        &config.events,
                        ep,
                        &visibility,
                        params.media_ids.as_deref(),
                        editing_status_id,
                        editing_status_id.is_none(),
                    )
                    .await?,
                );
            }
            None if editing_is_event => {}
            None => {
                return Err(Error::Validation(
                    "post_type=event requires an event payload".to_string(),
                ))
            }
        }
    } else if group.is_some() {
        if summary.is_some() || params.cover_media_id.is_some() {
            return Err(Error::Validation(
                "summary and cover_media_id require post_type=article".to_string(),
            ));
        }
        if title
            .as_ref()
            .is_some_and(|t| t.chars().count() > TITLE_MAX)
        {
            return Err(Error::Validation(format!(
                "title must be at most {TITLE_MAX} characters"
            )));
        }
    } else if title.is_some() || summary.is_some() || params.cover_media_id.is_some() {
        return Err(Error::Validation(
            "title, summary and cover_media_id require post_type=article".to_string(),
        ));
    }
    if !is_event && params.event.is_some() {
        return Err(Error::Validation(
            "an event payload requires post_type=event".to_string(),
        ));
    }
    // Group top-level posts are titled objects on the wire. The title
    // chain is explicit title → spoiler text (the CW is consumed, not
    // duplicated) → first non-empty source line. Replies inherit the
    // group but stay ordinary untitled Notes.
    let group_top_level = group.is_some() && effective_parent.is_none();
    let group_object_type = if group_top_level {
        group.as_ref().map(|g| {
            let ctx = ctx.clone();
            let g = g.clone();
            // The lookup is async; run it in the validation future.
            async move { group_object_type(&ctx, &g).await }
        })
    } else {
        None
    };
    let group_object_type = match group_object_type {
        Some(fut) => Some(fut.await),
        None => None,
    };
    if group_top_level && title.is_none() {
        if let Some(cw) = spoiler_text.take() {
            title = Some(cw);
        } else {
            title = rendered_first_line_title(ctx, &status_text, &content_type);
        }
    }
    // The empty-body rule is evaluated only after implicit/explicit
    // group resolution: a titled group post may legitimately have an
    // empty body, while an ordinary titled-looking post may not use
    // that exception unless it really targets a group.
    let titled_group_post = group_top_level && title.as_ref().is_some_and(|t| !t.is_empty());
    if status_text.trim().is_empty()
        && !has_media
        && params.poll.is_none()
        && !event_intent
        && !titled_group_post
    {
        return Err(Error::Validation("status cannot be empty".to_string()));
    }
    let cap = config.media.max_attachments_per_post as usize;
    // Dedupe, preserving order — a repeated id would otherwise double
    // the attachment and violate `scheduled_status_media`'s PK.
    let media_ids: Option<Vec<i64>> = params.media_ids.as_ref().map(|ids| {
        let mut dedup: Vec<i64> = Vec::with_capacity(ids.len());
        for id in ids {
            if !dedup.contains(id) {
                dedup.push(*id);
            }
        }
        dedup
    });
    if let Some(ids) = &media_ids {
        if ids.len() > cap {
            return Err(Error::Validation(format!(
                "a status attaches at most {cap} media"
            )));
        }
        for media_id in ids {
            check_media_claimable(ctx, auth.account_id, *media_id, editing_status_id).await?;
        }
    }

    // DM event invites only make sense on `direct` statuses — the
    // mention audience *is* the invitee list.
    let event_invite_uri = if visibility == "direct" {
        params.event_invite_uri.clone()
    } else {
        None
    };
    Ok(ValidatedStatus {
        status: status_text,
        content_type,
        visibility,
        language,
        sensitive,
        spoiler_text,
        // The effective parent, including the stored parent on edits:
        // group carry-over and mention expansion must see the same
        // reply context validation used. Creation is unchanged because
        // there `effective_parent` *is* the supplied parent.
        in_reply_to_id: effective_parent,
        media_ids,
        poll: params.poll.clone(),
        quote_of_id,
        quote_policy,
        reply_policy,
        group_id,
        group_audience,
        group_object_type,
        post_type,
        title: if article || is_event || group_top_level {
            title.filter(|t| !t.is_empty())
        } else {
            None
        },
        summary: if article {
            summary.filter(|s| !s.is_empty())
        } else {
            None
        },
        cover_media_id: if article { params.cover_media_id } else { None },
        event,
        event_invite_uri,
    })
}

/// An attachment id may be attached iff it's the author's own, not
/// attached to another status (media already on `editing_status_id`
/// may be re-submitted on edit), and not reserved by a scheduled
/// status.
pub async fn check_media_claimable(
    ctx: &PostContext,
    account_id: i64,
    media_id: i64,
    editing_status_id: Option<i64>,
) -> Result<()> {
    let row: Option<(i64, Option<i64>)> =
        sqlx::query_as("SELECT account_id, status_id FROM media_attachments WHERE id = $1")
            .bind(media_id)
            .fetch_optional(&ctx.db)
            .await?;
    match row {
        Some((owner, status_id))
            if owner == account_id && (status_id.is_none() || status_id == editing_status_id) =>
        {
            if status_id.is_some() {
                // Already attached to the status being edited — it
                // can't hold a scheduled reservation.
                return Ok(());
            }
            let reserved: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM scheduled_status_media \
                 WHERE media_attachment_id = $1)",
            )
            .bind(media_id)
            .fetch_one(&ctx.db)
            .await?;
            if reserved {
                Err(Error::Validation(format!(
                    "media {media_id} is attached to a scheduled status"
                )))
            } else {
                Ok(())
            }
        }
        Some((owner, _)) if owner != account_id => Err(Error::Forbidden(
            "media attachment belongs to a different account",
        )),
        _ => Err(Error::NotFound("media".into())),
    }
}

/// An article cover (`media_attachments.id`) must pass the attachment
/// rules, be an image, and belong to the status's *effective*
/// attachment set: when `media_ids` is supplied the cover must be in
/// it (an edit replaces the whole set); otherwise the media must
/// already be attached to the status being edited.
async fn check_cover_claimable(
    ctx: &PostContext,
    account_id: i64,
    cover_id: i64,
    editing_status_id: Option<i64>,
    media_ids: Option<&[i64]>,
) -> Result<()> {
    check_media_claimable(ctx, account_id, cover_id, editing_status_id).await?;
    let ty: String = sqlx::query_scalar("SELECT type FROM media_attachments WHERE id = $1")
        .bind(cover_id)
        .fetch_one(&ctx.db)
        .await?;
    if ty != "image" {
        return Err(Error::Validation(
            "cover_media_id must reference an image attachment".to_string(),
        ));
    }
    match media_ids {
        Some(ids) if ids.contains(&cover_id) => Ok(()),
        Some(_) => Err(Error::Validation(
            "cover_media_id must be one of the status's attachments".to_string(),
        )),
        None => match editing_status_id {
            Some(status_id) => {
                let attached: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM media_attachments \
                     WHERE id = $1 AND status_id = $2)",
                )
                .bind(cover_id)
                .bind(status_id)
                .fetch_one(&ctx.db)
                .await?;
                if attached {
                    Ok(())
                } else {
                    Err(Error::Validation(
                        "cover_media_id must be one of the status's attachments".to_string(),
                    ))
                }
            }
            None => Err(Error::Validation(
                "cover_media_id requires the image to be attached to the status".to_string(),
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// Idempotency
// ---------------------------------------------------------------------------

/// The outcome of an `Idempotency-Key` reservation.
enum IdemReservation {
    /// Fresh reservation — proceed; `release` on failure, `complete`
    /// in the create transaction.
    Reserved,
    /// A completed record with the same fingerprint — replay the
    /// typed target.
    Replay { target_type: String, target_id: i64 },
    /// Another request holds the reservation — retry later.
    InFlight,
    /// Same key, different payload.
    Mismatch,
}

/// Hash the *validated* payload — the replay contract compares the
/// effective request, not the raw body.
fn fingerprint(validated: &ValidatedStatus, scheduled: bool) -> String {
    let canonical = json!({
        "status": validated.status,
        "content_type": validated.content_type,
        "visibility": validated.visibility,
        "language": validated.language,
        "sensitive": validated.sensitive,
        "spoiler_text": validated.spoiler_text,
        "in_reply_to_id": validated.in_reply_to_id,
        "media_ids": validated.media_ids.as_deref().unwrap_or_default(),
        "poll": validated.poll,
        "quote_of_id": validated.quote_of_id,
        "quote_policy": validated.quote_policy,
        "reply_policy": validated.reply_policy,
        "group_id": validated.group_id,
        "group_audience": validated.group_audience,
        "post_type": validated.post_type,
        "title": validated.title,
        "summary": validated.summary,
        "cover_media_id": validated.cover_media_id,
        "event": validated.event,
        "scheduled": scheduled,
    });
    hex::encode(Sha256::digest(canonical.to_string().as_bytes()))
}

/// Atomically reserve `key` for `account_id`; also prunes records
/// older than 24 h (cheap range delete on a small table).
async fn idem_begin(
    ctx: &PostContext,
    account_id: i64,
    key: &str,
    fingerprint: &str,
) -> Result<IdemReservation> {
    // A reservation with no target means the original request never
    // finished — normally it completes or `idem_release` drops it, but
    // a panic/restart between reserve and commit leaves it behind.
    // Treat reservations older than this as abandoned so retries can
    // take over instead of being stuck on 409s until the 24 h prune.
    const STALE_IN_FLIGHT: chrono::Duration = chrono::Duration::minutes(15);

    sqlx::query(
        "DELETE FROM status_idempotency_keys \
         WHERE created_at < now() - interval '24 hours'",
    )
    .execute(&ctx.db)
    .await?;
    // Two rounds: the second covers losing the takeover race to a
    // concurrent retry.
    for _ in 0..2 {
        let won: Option<i64> = sqlx::query_scalar(
            "INSERT INTO status_idempotency_keys (account_id, idempotency_key, target_type, fingerprint) \
             VALUES ($1, $2, 'status', $3) ON CONFLICT (account_id, idempotency_key) DO NOTHING \
             RETURNING id",
        )
        .bind(account_id)
        .bind(key)
        .bind(fingerprint)
        .fetch_optional(&ctx.db)
        .await?;
        if won.is_some() {
            return Ok(IdemReservation::Reserved);
        }
        let row = sqlx::query(
            "SELECT id, target_type, target_id, fingerprint, created_at \
             FROM status_idempotency_keys \
             WHERE account_id = $1 AND idempotency_key = $2",
        )
        .bind(account_id)
        .bind(key)
        .fetch_one(&ctx.db)
        .await?;
        let existing_fp: String = row.get("fingerprint");
        if existing_fp != fingerprint {
            return Ok(IdemReservation::Mismatch);
        }
        match row.get::<Option<i64>, _>("target_id") {
            None => {
                let created_at: DateTime<Utc> = row.get("created_at");
                if Utc::now() - created_at > STALE_IN_FLIGHT {
                    // Abandoned mid-flight — drop it and retry the
                    // reservation once around the loop.
                    sqlx::query(
                        "DELETE FROM status_idempotency_keys \
                         WHERE id = $1 AND target_id IS NULL",
                    )
                    .bind(row.get::<i64, _>("id"))
                    .execute(&ctx.db)
                    .await?;
                    continue;
                }
                return Ok(IdemReservation::InFlight);
            }
            Some(target_id) => {
                return Ok(IdemReservation::Replay {
                    target_type: row.get("target_type"),
                    target_id,
                })
            }
        }
    }
    Ok(IdemReservation::InFlight)
}

/// Back-fill the completed target inside the create transaction.
async fn idem_complete(
    conn: &mut sqlx::PgConnection,
    account_id: i64,
    key: &str,
    target_type: &str,
    target_id: i64,
) -> Result<()> {
    sqlx::query(
        "UPDATE status_idempotency_keys SET target_type = $3, target_id = $4 \
         WHERE account_id = $1 AND idempotency_key = $2",
    )
    .bind(account_id)
    .bind(key)
    .bind(target_type)
    .bind(target_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Drop a reservation after a failed create so the next attempt can
/// retry cleanly.
async fn idem_release(ctx: &PostContext, account_id: i64, key: &str) {
    let _ = sqlx::query(
        "DELETE FROM status_idempotency_keys \
         WHERE account_id = $1 AND idempotency_key = $2 AND target_id IS NULL",
    )
    .bind(account_id)
    .bind(key)
    .execute(&ctx.db)
    .await;
}

// ---------------------------------------------------------------------------
// Persist
// ---------------------------------------------------------------------------

/// Insert the status and all its relations in one transaction; returns
/// the new `statuses.id`. `resolved`/`rendered` are computed outside;
/// `scheduled_deletion_days` comes from the user settings; `idem_key`
/// back-fills the `status_idempotency_keys` record atomically.
#[allow(clippy::too_many_arguments)]
async fn insert_status(
    ctx: &PostContext,
    username: &str,
    account_id: i64,
    v: &ValidatedStatus,
    resolved: &[mentions::ResolvedMention],
    rendered: &render::RenderedPost,
    scheduled_deletion_days: i32,
    idem_key: Option<&str>,
) -> Result<i64> {
    let mut tx = ctx.db.begin().await?;
    let id = insert_status_tx(
        ctx,
        &mut tx,
        username,
        account_id,
        v,
        resolved,
        rendered,
        scheduled_deletion_days,
        idem_key,
    )
    .await?;
    tx.commit().await?;
    crate::search::index::enqueue_index(&ctx.dispatcher, &ctx.config, "status", id).await;
    Ok(id)
}

/// The status insert, callable on an existing transaction (the
/// scheduled-publish path bundles media moves + scheduled-row cleanup).
/// `idem_key` back-fills the idempotency record inside the transaction.
#[allow(clippy::too_many_arguments)]
pub async fn insert_status_tx(
    ctx: &PostContext,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    username: &str,
    account_id: i64,
    v: &ValidatedStatus,
    resolved: &[mentions::ResolvedMention],
    rendered: &render::RenderedPost,
    scheduled_deletion_days: i32,
    idem_key: Option<&str>,
) -> Result<i64> {
    let parent_account: Option<i64> = match v.in_reply_to_id {
        Some(pid) => {
            sqlx::query_scalar("SELECT account_id FROM statuses WHERE id = $1")
                .bind(pid)
                .fetch_optional(&mut **tx)
                .await?
        }
        None => None,
    };
    // `object_type` is the AP object type we emit: polls are
    // `Question`s, `article` posts are FEP-b2b8 `Article`s, events are
    // FEP-8a8e `Event`s, everything else a `Note`.
    let group_top_level = v.group_id.is_some() && v.in_reply_to_id.is_none();
    let object_type = if v.poll.is_some() {
        "Question"
    } else if group_top_level {
        v.group_object_type.as_deref().unwrap_or("Page")
    } else if v.post_type == "article" {
        "Article"
    } else if v.post_type == "event" {
        "Event"
    } else {
        "Note"
    };
    let article = v.post_type == "article" && !group_top_level;
    // Articles, events and group top-level posts carry `statuses.title`;
    // only articles have summary/cover.
    let titled = article || v.post_type == "event" || group_top_level;
    let status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, content, content_html, content_type, language, \
             visibility, spoiler_text, sensitive, local, in_reply_to_id, \
             in_reply_to_account_id, scheduled_deletion_at, quote_of_id, \
             quote_policy, reply_policy, object_type, title, summary, cover_media_id) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,true,$9,$10, \
                 CASE WHEN $11::int > 0 THEN now() + $11::int * interval '1 day' ELSE NULL END, $12, \
                 $13,$14,$15,$16,$17,$18) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&v.status)
    .bind(&rendered.html)
    .bind(&v.content_type)
    .bind(&v.language)
    .bind(&v.visibility)
    .bind(&v.spoiler_text)
    .bind(v.sensitive)
    .bind(v.in_reply_to_id)
    .bind(parent_account)
    .bind(scheduled_deletion_days)
    .bind(v.quote_of_id)
    .bind(&v.quote_policy)
    .bind(&v.reply_policy)
    .bind(object_type)
    .bind(if titled { v.title.as_deref() } else { None })
    .bind(if article { v.summary.as_deref() } else { None })
    .bind(if article { v.cover_media_id } else { None })
    .fetch_one(&mut **tx)
    .await?;

    let (uri, url) = ctx.status_urls(username, status_id);
    sqlx::query("UPDATE statuses SET uri = $2, url = $3 WHERE id = $1")
        .bind(status_id)
        .bind(&uri)
        .bind(&url)
        .execute(&mut **tx)
        .await?;

    // Group association. A local group is the verified `local` case
    // (the policy check ran in validation); a remote target remains an
    // author claim until the remote group's own Announce upgrades it.
    if let Some(group_id) = v.group_id {
        if let Some(group) = crate::groups::context::group_context_for_id(tx, group_id).await? {
            let followers_addressed = matches!(v.visibility.as_str(), "followers_only" | "private")
                && matches!(v.group_audience.as_deref(), Some("community" | "combined"))
                && group.followers_url.is_some();
            crate::groups::context::write_status_group(
                tx,
                status_id,
                &group,
                if group.local { "local" } else { "audience" },
                followers_addressed,
                v.group_audience.as_deref(),
                false,
            )
            .await?;
        }
    }

    // Catodon-style event invite marker — the AP serializer reads
    // this row to emit `yonder:inviteTo`/`catodon:inviteTo`.
    if let Some(event_uri) = &v.event_invite_uri {
        sqlx::query(
            "INSERT INTO status_event_invites (status_id, event_uri) VALUES ($1, $2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(status_id)
        .bind(event_uri)
        .execute(&mut **tx)
        .await?;
    }

    sqlx::query("UPDATE accounts SET statuses_count = statuses_count + 1 WHERE id = $1")
        .bind(account_id)
        .execute(&mut **tx)
        .await?;
    if let Some(parent) = v.in_reply_to_id {
        sqlx::query("UPDATE statuses SET replies_count = replies_count + 1 WHERE id = $1")
            .bind(parent)
            .execute(&mut **tx)
            .await?;
    }
    if let Some(quoted) = v.quote_of_id {
        sqlx::query("UPDATE statuses SET quotes_count = quotes_count + 1 WHERE id = $1")
            .bind(quoted)
            .execute(&mut **tx)
            .await?;
    }
    for media_id in v.media_ids.as_deref().unwrap_or_default() {
        // The reservation was checked in `validate`, but a concurrent
        // post could have claimed it since — fail rather than silently
        // producing a status that claims media it doesn't own.
        let claimed = sqlx::query(
            "UPDATE media_attachments SET status_id = $1, updated_at = now() \
             WHERE id = $2 AND account_id = $3 AND status_id IS NULL",
        )
        .bind(status_id)
        .bind(media_id)
        .bind(account_id)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if claimed == 0 {
            return Err(Error::Validation(format!(
                "media {media_id} is no longer attachable"
            )));
        }
    }
    // FEP-8a8e: the `events` side tables sync through the same upsert
    // remote ingest uses; the author becomes the organizer
    // participation and `direct`-event invitees become mentions (the
    // visibility + notification mechanism `can_see` already knows).
    if let Some(ev) = &v.event {
        let parsed = ev.to_parsed(&uri);
        crate::events::remote::sync_event(
            tx,
            status_id,
            &parsed,
            account_id,
            ev.banner_media_id,
            ev.flyer_media_id,
            &ctx.config.events,
        )
        .await?;
        // `attendees_visibility` isn't part of the remote-sync column
        // set (remote objects don't carry it) — local authoring sets
        // it here; `invitees` is the authoring-side list (§16 Invite
        // fan-out reads it).
        sqlx::query(
            "UPDATE events SET invitees = $2, \
             attendees_visibility = COALESCE($3, attendees_visibility) \
             WHERE status_id = $1",
        )
        .bind(status_id)
        .bind(&ev.invitees)
        .bind(&ev.attendees_visibility)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO event_participations (status_id, account_id, role, state, protocol) \
             VALUES ($1, $2, 'organizer', 'accepted', 'local') \
             ON CONFLICT (status_id, account_id) DO NOTHING",
        )
        .bind(status_id)
        .bind(account_id)
        .execute(&mut **tx)
        .await?;
        for invitee in &ev.invitees {
            sqlx::query(
                "INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(status_id)
            .bind(invitee)
            .execute(&mut **tx)
            .await?;
        }
    }
    if let Some(poll) = &v.poll {
        let poll_id = polls::create(&mut *tx, status_id, poll).await?;
        sqlx::query("UPDATE statuses SET poll_id = $2 WHERE id = $1")
            .bind(status_id)
            .bind(poll_id)
            .execute(&mut **tx)
            .await?;
    }
    mentions::persist(&mut *tx, status_id, resolved).await?;
    for tag in &rendered.hashtags {
        let tag_id: i64 = sqlx::query_scalar(
            "INSERT INTO tags (name) VALUES ($1) ON CONFLICT (lower(name)) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
        )
        .bind(tag)
        .fetch_one(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO status_tags (status_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(status_id)
        .bind(tag_id)
        .execute(&mut **tx)
        .await?;
    }
    if let Some(key) = idem_key {
        idem_complete(&mut *tx, account_id, key, "status", status_id).await?;
    }
    Ok(status_id)
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// `POST /api/v1/statuses` — the full pipeline; returns the entity to
/// serve (Status or ScheduledStatus).
pub async fn create_status(
    ctx: &PostContext,
    auth: &AuthContext,
    params: &StatusParams,
    idempotency_key: Option<&str>,
) -> Result<CreateOutcome> {
    let validated = validate(ctx, auth, params, None).await?;
    let scheduled = params.scheduled_at.is_some_and(|t| t > Utc::now());
    let fp = fingerprint(&validated, scheduled);

    if let Some(key) = idempotency_key.filter(|k| !k.is_empty()) {
        match idem_begin(ctx, auth.account_id, key, &fp).await? {
            IdemReservation::Replay {
                target_type,
                target_id,
            } => {
                return replay(ctx, &target_type, target_id).await;
            }
            IdemReservation::InFlight => {
                return Err(Error::Conflict(
                    "a request with this Idempotency-Key is in flight".to_string(),
                ));
            }
            IdemReservation::Mismatch => {
                return Err(Error::Validation(
                    "Idempotency-Key was used with a different payload".to_string(),
                ));
            }
            IdemReservation::Reserved => {}
        }
        match create_inner(ctx, auth, &validated, params.scheduled_at, Some(key)).await {
            Ok(outcome) => Ok(outcome),
            Err(e) => {
                idem_release(ctx, auth.account_id, key).await;
                Err(e)
            }
        }
    } else {
        create_inner(ctx, auth, &validated, params.scheduled_at, None).await
    }
}

/// Replay a completed idempotent create by re-rendering the stored
/// target's entity.
async fn replay(ctx: &PostContext, target_type: &str, target_id: i64) -> Result<CreateOutcome> {
    match target_type {
        "scheduled_status" => {
            let row = scheduled::load(ctx, target_id).await?;
            match row {
                Some(r) => Ok(CreateOutcome::Scheduled(
                    entity::scheduled_status_entity(ctx, &r).await?,
                )),
                // The scheduled row was consumed by publishing since —
                // replay as a gone resource.
                None => Err(Error::NotFound("scheduled status".into())),
            }
        }
        _ => match super::load(&ctx.db, target_id).await? {
            Some(status) => Ok(CreateOutcome::Published(
                entity::status_entity(ctx, &status, None).await?,
            )),
            None => Err(Error::NotFound("status".into())),
        },
    }
}

/// The shared create path once validation passed: schedule or
/// publish. `idem_key` completes the idempotency record inside the
/// create transaction so commit and back-fill are atomic.
async fn create_inner(
    ctx: &PostContext,
    auth: &AuthContext,
    validated: &ValidatedStatus,
    scheduled_at: Option<DateTime<Utc>>,
    idem_key: Option<&str>,
) -> Result<CreateOutcome> {
    if let Some(at) = scheduled_at {
        if at > Utc::now() {
            let row =
                scheduled::create_scheduled(ctx, auth.account_id, validated, at, idem_key).await?;
            return Ok(CreateOutcome::Scheduled(
                entity::scheduled_status_entity(ctx, &row).await?,
            ));
        }
    }
    let status = publish(ctx, auth.account_id, validated, idem_key).await?;
    Ok(CreateOutcome::Published(
        entity::status_entity(ctx, &status, Some(auth.account_id)).await?,
    ))
}

/// Resolve mentions, render, persist and fan out — shared by the API
/// create and the scheduled-publish job.
pub async fn publish(
    ctx: &PostContext,
    account_id: i64,
    validated: &ValidatedStatus,
    idem_key: Option<&str>,
) -> Result<StatusRow> {
    let username: String = sqlx::query_scalar("SELECT username FROM accounts WHERE id = $1")
        .bind(account_id)
        .fetch_one(&ctx.db)
        .await?;
    let parent = match validated.in_reply_to_id {
        Some(id) => super::load(&ctx.db, id).await?,
        None => None,
    };
    let resolved = mentions::resolve(ctx, &validated.status, account_id, parent.as_ref()).await?;
    let links: Vec<render::MentionLink> = resolved.iter().filter_map(|m| m.link()).collect();
    let rendered = render::render(
        &validated.status,
        &validated.content_type,
        &links,
        &ctx.base_url(),
        &ctx.config,
    );
    // Quotes get the Pleroma `RE:` suffix appended to the rendered
    // HTML (source stays verbatim). A target that vanished since
    // validation drops the quote.
    let mut rendered = rendered;
    let mut effective = validated.clone();
    let quote_target = crate::interactions::quote::prepare_quote(
        ctx,
        &mut effective.quote_of_id,
        &mut rendered.html,
    )
    .await?;
    // LaTeX math → rendered formula images, stored as media
    // attachments claimed alongside the user's uploads. Bounded by
    // `math.max_formulas`, not the upload attachment cap — formulas
    // are inline content, not gallery media.
    let math = super::math::materialize(
        &ctx.db,
        &ctx.media,
        &ctx.config,
        &ctx.base_url(),
        account_id,
        None,
        &rendered.html,
    )
    .await?;
    rendered.html = math.html;
    if !math.new_ids.is_empty() {
        let mut ids = effective.media_ids.clone().unwrap_or_default();
        ids.extend(math.new_ids);
        effective.media_ids = Some(ids);
    }
    let deletion_days = scheduled_deletion_days(ctx, account_id).await;
    let status_id = insert_status(
        ctx,
        &username,
        account_id,
        &effective,
        &resolved,
        &rendered,
        deletion_days,
        idem_key,
    )
    .await?;
    let status = super::load(&ctx.db, status_id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after insert".to_string()))?;

    // Fan-out hooks (best-effort — the row is already durable).
    super::preview::enqueue(
        ctx,
        &status,
        validated.media_ids.as_deref().unwrap_or_default(),
    )
    .await;
    crate::timelines::fanout::enqueue(&ctx.dispatcher, status.id).await;
    crate::timelines::stream::publish_update(ctx, &status).await;
    if let Err(e) =
        crate::notifications::emit::emit_for_status(&ctx.db, &ctx.dispatcher, &status).await
    {
        tracing::warn!(status_id, error = %e, "notification emit failed");
    }
    crate::webmentions::outgoing::enqueue(ctx, &status).await;
    if let Some(ap) = &ctx.ap {
        let local_group_id = match effective.group_id {
            Some(group_id) => {
                let local: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND actor_type='Group' AND domain IS NULL)",
                )
                .bind(group_id)
                .fetch_one(&ctx.db)
                .await
                .unwrap_or(false);
                local.then_some(group_id)
            }
            None => None,
        };
        // Build the author Create once for group posts: the exact activity
        // delivered by the author is the verified payload embedded in the
        // group's Announce, so the activity id cannot diverge.
        let built_create =
            match crate::activitypub::posts::create_activity_document(ap, ctx, &status).await {
                Ok(activity) => Some(activity),
                Err(e) => {
                    tracing::error!(status_id, error = %e, "AP Create build failed");
                    None
                }
            };
        if let Some(activity) = &built_create {
            if let Err(e) =
                crate::activitypub::posts::publish_create_activity(ap, ctx, &status, activity).await
            {
                tracing::error!(status_id, error = %e, "AP Create publish failed");
            }
        }
        // A local group that accepted the post amplifies the author's
        // verified Create. Failure here must not roll back the durable
        // status — redelivery/retry remains possible from the stored
        // boost row and delivery ledger.
        if let (Some(group_id), Some(inner_create)) = (local_group_id, built_create) {
            if let Err(e) =
                crate::groups::announce::publish_group_announce(ap, group_id, &status, inner_create)
                    .await
            {
                tracing::warn!(status_id, group_id, error = %e, "local group announce publish failed");
            }
        }
    }
    // §16 invitees-only fan-out: `invited` participation rows plus one
    // `Invite` per invitee (the Create itself is already addressed to
    // them; the Invite is the explicit FEP-8a8e signal).
    if let Some(ev) = &validated.event {
        if let Err(e) = crate::events::api::create_invited_rows_and_invite(
            ctx,
            &status,
            account_id,
            &ev.invitees,
        )
        .await
        {
            tracing::warn!(status_id = status.id, error = %e, "event invite fan-out failed");
        }
        crate::activitypub::upcoming::invalidate(ctx, account_id).await;
    }
    if let Some(target) = &quote_target {
        crate::interactions::quote::finish_quote(ctx, ctx.ap.as_ref(), &status, target).await;
    }
    Ok(status)
}

/// The local group associated with a status, when that group can
/// federate lifecycle updates for it.
async fn local_verified_group(ctx: &PostContext, status_id: i64) -> Result<Option<i64>> {
    sqlx::query_scalar::<_, i64>(
        "SELECT sg.group_id FROM status_groups sg JOIN accounts a ON a.id=sg.group_id          WHERE sg.status_id=$1 AND sg.source IN ('local','announce')            AND a.domain IS NULL AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(status_id)
    .fetch_optional(&ctx.db)
    .await
    .map_err(Into::into)
}

/// `users.scheduled_deletion_days` for the posting account (0/NULL =
/// never).
async fn scheduled_deletion_days(ctx: &PostContext, account_id: i64) -> i32 {
    sqlx::query_scalar::<_, Option<i32>>(
        "SELECT scheduled_deletion_days FROM users WHERE account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(&ctx.db)
    .await
    .ok()
    .flatten()
    .flatten()
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Edit / delete
// ---------------------------------------------------------------------------

/// `PUT /api/v1/statuses/{id}` — owner-only edit: re-validate,
/// re-render, re-sync mentions/tags/media, stamp `edited_at`, publish
/// `Update`. Poll edits only while the poll has no votes.
pub async fn edit_status(
    ctx: &PostContext,
    auth: &AuthContext,
    status_id: i64,
    params: &StatusParams,
) -> Result<StatusRow> {
    let status = super::load(&ctx.db, status_id)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))?;
    if status.account_id != auth.account_id {
        return Err(Error::NotFound("status".into()));
    }
    if !status.local {
        return Err(Error::Forbidden("remote statuses cannot be edited"));
    }
    // Collection reconciliation keys off the visibility transition
    // post-commit; the pre-edit row is shadowed by the reload below.
    let pre_edit_visibility = status.visibility.clone();
    let is_event_status = status.object_type.as_deref() == Some("Event");
    let validated = validate(ctx, auth, params, Some(status_id)).await?;

    // A status carries a poll or media, never both: media supplied on
    // edit must not meet a kept poll (a `poll` supplied alongside
    // media is already rejected by `validate`).
    if status.poll_id.is_some()
        && validated
            .media_ids
            .as_ref()
            .is_some_and(|ids| !ids.is_empty())
    {
        return Err(Error::Validation(
            "a status is either poll or media, not both".to_string(),
        ));
    }

    // Poll edits only while voteless: a supplied `poll` replaces the
    // existing one; omitting it leaves the current poll untouched.
    if validated.poll.is_some() {
        if let Some(poll_id) = status.poll_id {
            let votes: i64 =
                sqlx::query_scalar("SELECT count(*) FROM poll_votes WHERE poll_id = $1")
                    .bind(poll_id)
                    .fetch_one(&ctx.db)
                    .await?;
            if votes > 0 {
                return Err(Error::Validation(
                    "a poll cannot be edited after votes were cast".to_string(),
                ));
            }
        }
    }

    let parent = match validated.in_reply_to_id {
        Some(id) => super::load(&ctx.db, id).await?,
        None => None,
    };
    let resolved =
        mentions::resolve(ctx, &validated.status, auth.account_id, parent.as_ref()).await?;
    let links: Vec<render::MentionLink> = resolved.iter().filter_map(|m| m.link()).collect();
    let mut rendered = render::render(
        &validated.status,
        &validated.content_type,
        &links,
        &ctx.base_url(),
        &ctx.config,
    );
    // LaTeX math → formula images. Reused `math_source` rows keep
    // their attachment (and URL) across edits; the transaction below
    // detaches math rows the new source no longer references.
    let math = super::math::materialize(
        &ctx.db,
        &ctx.media,
        &ctx.config,
        &ctx.base_url(),
        auth.account_id,
        Some(status_id),
        &rendered.html,
    )
    .await?;
    rendered.html = math.html;
    let math_kept = math.kept_ids;

    // Snapshot the superseded version into `status_edits` *before* the
    // update so `/statuses/{id}/history` can replay v0 → current.
    // `version_at` is when the superseded version was authored — the
    // post's `created_at` for the original, the previous `edited_at`
    // for later versions.
    let poll_snapshot: Option<serde_json::Value> = match status.poll_id {
        Some(poll_id) => {
            let options = sqlx::query_as::<_, (i32, String)>(
                "SELECT idx, title FROM poll_options WHERE poll_id = $1 ORDER BY idx",
            )
            .bind(poll_id)
            .fetch_all(&ctx.db)
            .await?;
            Some(serde_json::json!({
                "options": options.iter().map(|(_, title)| serde_json::json!({"title": title})).collect::<Vec<_>>(),
            }))
        }
        None => None,
    };
    let media_snapshot: Option<serde_json::Value> = {
        let media_rows = entity::media_for_status(ctx, status_id).await?;
        if media_rows.is_empty() {
            None
        } else {
            Some(serde_json::json!(media_rows
                .iter()
                .map(|m| entity::media_entity(&ctx.config, &ctx.base_url(), m))
                .collect::<Vec<_>>()))
        }
    };
    let mut tx = ctx.db.begin().await?;
    sqlx::query(
        "INSERT INTO status_edits (status_id, content, content_html, spoiler_text, \
             sensitive, poll, media, version_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(status_id)
    .bind(&status.content)
    .bind(&status.content_html)
    .bind(&status.spoiler_text)
    .bind(status.sensitive)
    .bind(&poll_snapshot)
    .bind(&media_snapshot)
    .bind(status.edited_at.unwrap_or(status.created_at))
    .execute(&mut *tx)
    .await?;
    // Same `object_type` resolution as `insert_status_tx`; an omitted
    // `poll` on edit keeps the existing one.
    let group_top_level = validated.group_id.is_some() && validated.in_reply_to_id.is_none();
    let object_type =
        if validated.poll.is_some() || (validated.poll.is_none() && status.poll_id.is_some()) {
            "Question"
        } else if group_top_level {
            validated.group_object_type.as_deref().unwrap_or("Page")
        } else if validated.post_type == "article" {
            "Article"
        } else if validated.post_type == "event" {
            "Event"
        } else {
            "Note"
        };
    let article = validated.post_type == "article" && !group_top_level;
    let titled = article || validated.post_type == "event" || group_top_level;
    sqlx::query(
        "UPDATE statuses SET content = $2, content_html = $3, content_type = $4, \
             language = $5, sensitive = $6, spoiler_text = $7, visibility = $8, \
             object_type = $9, title = $10, summary = $11, cover_media_id = $12, \
             quote_policy = $13, reply_policy = $14, edited_at = now(), updated_at = now() WHERE id = $1",
    )
    .bind(status_id)
    .bind(&validated.status)
    .bind(&rendered.html)
    .bind(&validated.content_type)
    .bind(&validated.language)
    .bind(validated.sensitive)
    .bind(&validated.spoiler_text)
    .bind(&validated.visibility)
    .bind(object_type)
    .bind(if titled {
        validated.title.as_deref()
    } else {
        None
    })
    .bind(if article {
        validated.summary.as_deref()
    } else {
        None
    })
    .bind(if article {
        validated.cover_media_id
    } else {
        None
    })
    .bind(&validated.quote_policy)
    .bind(&validated.reply_policy)
    .execute(&mut *tx)
    .await?;
    // Re-sync group targeting. Omitting targeting input preserves the
    // stored group in validation, so this is a no-op for ordinary
    // edits; an explicit/mention/parent-resolved change replaces the
    // row. `write_status_group` still refuses to downgrade a verified
    // remote Announce back to an author audience claim.
    let stored_group_id: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT group_id FROM status_groups WHERE status_id=$1",
    )
    .bind(status_id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if stored_group_id != validated.group_id {
        sqlx::query("DELETE FROM status_groups WHERE status_id=$1")
            .bind(status_id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(group_id) = validated.group_id {
        if let Some(group) = crate::groups::context::group_context_for_id(&mut tx, group_id).await?
        {
            let followers_addressed =
                matches!(validated.visibility.as_str(), "followers_only" | "private")
                    && matches!(
                        validated.group_audience.as_deref(),
                        Some("community" | "combined")
                    )
                    && group.followers_url.is_some();
            crate::groups::context::write_status_group(
                &mut tx,
                status_id,
                &group,
                if group.local { "local" } else { "audience" },
                followers_addressed,
                validated.group_audience.as_deref(),
                false,
            )
            .await?;
            if matches!(
                validated.visibility.as_str(),
                "followers_only" | "private" | "local"
            ) && validated.group_audience.as_deref() == Some("author")
            {
                // Narrowing an edit to the author audience retracts the
                // community amplification locally. The original object's
                // gate is authoritative, but leaving a live boost row
                // would still leak the thread's existence through group
                // home/forum fan-out.
                let retracted: Option<i64> = sqlx::query_scalar(
                    "UPDATE statuses SET tombstone=true, updated_at=now() \
                     WHERE account_id=$1 AND reblog_of_id=$2 AND NOT tombstone \
                     RETURNING reblog_of_id",
                )
                .bind(group_id)
                .bind(status_id)
                .fetch_optional(&mut *tx)
                .await?;
                if retracted.is_some() {
                    sqlx::query(
                        "UPDATE statuses SET reblogs_count = GREATEST(reblogs_count - 1, 0) \
                         WHERE id=$1",
                    )
                    .bind(status_id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }
    // `media_ids` supplied (even empty) replaces the attachment set;
    // omitted keeps it (Mastodon edit semantics).
    if let Some(media_ids) = &validated.media_ids {
        sqlx::query("UPDATE media_attachments SET status_id = NULL WHERE status_id = $1")
            .bind(status_id)
            .execute(&mut *tx)
            .await?;
        for media_id in media_ids {
            let claimed = sqlx::query(
                "UPDATE media_attachments SET status_id = $1, updated_at = now() \
                 WHERE id = $2 AND account_id = $3 AND status_id IS NULL",
            )
            .bind(status_id)
            .bind(media_id)
            .bind(auth.account_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if claimed == 0 {
                return Err(Error::Validation(format!(
                    "media {media_id} is no longer attachable"
                )));
            }
        }
    }
    // Math-rendered attachments: rows the new HTML still references
    // stay attached (re-claimed — the blanket detach above may have
    // cleared them), stale math rows detach for orphan cleanup.
    sqlx::query(
        "UPDATE media_attachments SET status_id = NULL, updated_at = now() \
         WHERE status_id = $1 AND math_source IS NOT NULL \
           AND NOT (id = ANY($2))",
    )
    .bind(status_id)
    .bind(&math_kept)
    .execute(&mut *tx)
    .await?;
    for media_id in &math_kept {
        sqlx::query(
            "UPDATE media_attachments SET status_id = $1, updated_at = now() \
             WHERE id = $2 AND account_id = $3 AND status_id IS NULL",
        )
        .bind(status_id)
        .bind(media_id)
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(poll) = &validated.poll {
        if let Some(old) = status.poll_id {
            // `poll_options`/`poll_votes` cascade; `statuses.poll_id`
            // SET NULL — re-pointed right after.
            sqlx::query("DELETE FROM polls WHERE id = $1")
                .bind(old)
                .execute(&mut *tx)
                .await?;
        }
        let poll_id = polls::create(&mut tx, status_id, poll).await?;
        sqlx::query("UPDATE statuses SET poll_id = $2 WHERE id = $1")
            .bind(status_id)
            .bind(poll_id)
            .execute(&mut *tx)
            .await?;
    }
    // FEP-8a8e: an event edit carrying a new `event` payload re-syncs
    // the side tables (cancel/postpone/reschedule all land here as
    // ordinary Updates — never a Delete). An edit without the payload
    // keeps the stored event row untouched.
    let mut invitee_ids: Vec<i64> = Vec::new();
    let mut new_invitees: Vec<i64> = Vec::new();
    let mut event_payload = false;
    let mut start_moved = false;
    if status.object_type.as_deref() == Some("Event") {
        if let Some(ev) = &validated.event {
            event_payload = true;
            let parsed = ev.to_parsed(status.uri.as_deref().unwrap_or_default());
            start_moved = sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                "SELECT start_time FROM events WHERE status_id = $1",
            )
            .bind(status_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten()
                != parsed.start_time;
            // The stored list is needed to diff newly added invitees
            // (§16: only additions get an `Invite`) before the UPDATE
            // below replaces it. `FOR UPDATE` serializes concurrent
            // edits so two racing edits cannot both see the same
            // invitee as new and double-send `Invite`s.
            let old_invitees: Vec<i64> = sqlx::query_scalar::<_, Vec<i64>>(
                "SELECT COALESCE(invitees, '{}') FROM events WHERE status_id = $1 FOR UPDATE",
            )
            .bind(status_id)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or_default();
            crate::events::remote::sync_event(
                &mut tx,
                status_id,
                &parsed,
                auth.account_id,
                ev.banner_media_id,
                ev.flyer_media_id,
                &ctx.config.events,
            )
            .await?;
            sqlx::query(
                "UPDATE events SET invitees = $2, \
                 attendees_visibility = COALESCE($3, attendees_visibility) \
                 WHERE status_id = $1",
            )
            .bind(status_id)
            .bind(&ev.invitees)
            .bind(&ev.attendees_visibility)
            .execute(&mut *tx)
            .await?;
            invitee_ids = ev.invitees.clone();
            new_invitees = ev
                .invitees
                .iter()
                .filter(|id| !old_invitees.contains(id))
                .copied()
                .collect();
            // Invitees dropped from the list lose their `invited` row
            // (visibility already hides the event from them); decided
            // states are kept — an accepted/declined participant is
            // history, not a pending invitation.
            let removed: Vec<i64> = old_invitees
                .iter()
                .filter(|id| !ev.invitees.contains(id))
                .copied()
                .collect();
            if !removed.is_empty() {
                sqlx::query(
                    "DELETE FROM event_participations \
                     WHERE status_id = $1 AND account_id = ANY($2) AND state = 'invited'",
                )
                .bind(status_id)
                .bind(&removed)
                .execute(&mut *tx)
                .await?;
            }
        } else {
            // No payload — preserve the stored invitee list so the
            // mention re-sync below doesn't drop it.
            invitee_ids = sqlx::query_scalar::<_, Vec<i64>>(
                "SELECT invitees FROM events WHERE status_id = $1",
            )
            .bind(status_id)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or_default();
        }
        sqlx::query(
            "INSERT INTO event_participations (status_id, account_id, role, state, protocol) \
             VALUES ($1, $2, 'organizer', 'accepted', 'local') \
             ON CONFLICT (status_id, account_id) DO NOTHING",
        )
        .bind(status_id)
        .bind(auth.account_id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM status_mentions WHERE status_id = $1")
        .bind(status_id)
        .execute(&mut *tx)
        .await?;
    // Invitee mention rows (direct events) — re-inserted on every
    // edit since the blanket DELETE above clears them; they ride the
    // same `status_mentions` visibility/notification path as textual
    // mentions. Inserted before `persist` so its conversation-key
    // refresh sees the full participant set.
    for invitee in &invitee_ids {
        sqlx::query(
            "INSERT INTO status_mentions (status_id, account_id) VALUES ($1, $2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(status_id)
        .bind(invitee)
        .execute(&mut *tx)
        .await?;
    }
    mentions::persist(&mut tx, status_id, &resolved).await?;
    sqlx::query("DELETE FROM status_tags WHERE status_id = $1")
        .bind(status_id)
        .execute(&mut *tx)
        .await?;
    for tag in &rendered.hashtags {
        let tag_id: i64 = sqlx::query_scalar(
            "INSERT INTO tags (name) VALUES ($1) ON CONFLICT (lower(name)) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
        )
        .bind(tag)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO status_tags (status_id, tag_id) VALUES ($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(status_id)
        .bind(tag_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    crate::search::index::enqueue_index(&ctx.dispatcher, &ctx.config, "status", status_id).await;
    // Post-commit collection reconciliation: an edit that narrows (or
    // otherwise changes) the visibility can make the status unfit for
    // collections it sits in. The job re-derives the facts, so a
    // redundant enqueue is a cheap no-op.
    if validated.visibility != pre_edit_visibility {
        crate::collections::jobs::enqueue_status_hidden(&ctx.dispatcher, &ctx.config, status_id)
            .await;
    }

    let status = super::load(&ctx.db, status_id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after edit".to_string()))?;
    if let Some(ap) = &ctx.ap {
        if let Err(e) = crate::activitypub::posts::publish_update(ap, ctx, &status, &resolved).await
        {
            tracing::error!(status_id, error = %e, "AP Update publish failed");
        }
        crate::activitypub::posts::invalidate_object(ap, status_id);
        if let Ok(Some(group_id)) = local_verified_group(ctx, status_id).await {
            match crate::activitypub::posts::update_activity_document(ap, ctx, &status).await {
                Ok(inner_update) => {
                    if let Err(e) = crate::groups::announce::publish_group_lifecycle_announce(
                        ap,
                        group_id,
                        &status,
                        inner_update,
                        "Update",
                    )
                    .await
                    {
                        tracing::warn!(status_id, group_id, error = %e, "group Update announce failed");
                    }
                }
                Err(e) => {
                    tracing::warn!(status_id, group_id, error = %e, "group inner Update build failed")
                }
            }
        }
    }
    if is_event_status {
        crate::activitypub::upcoming::invalidate(ctx, auth.account_id).await;
    }
    // Stream the `status.update` event — subscribed timelines replace
    // the row in place, so an edit reflects without a reload (and an
    // edit of an unseen row never lands as a pending "new" item).
    crate::timelines::stream::publish_status_update(ctx, &status).await;
    // Event edits notify local participants and re-arm reminders on
    // reschedule — post-commit so a rolled-back edit can't notify.
    if event_payload {
        if let Err(e) =
            crate::events::notify::emit_event_update_by_id(&ctx.db, &ctx.dispatcher, status.id)
                .await
        {
            tracing::warn!(status_id = status.id, error = %e, "event_update notify failed");
        }
        if start_moved {
            if let Err(e) = crate::events::notify::rearm_reminders(&ctx.db, status.id).await {
                tracing::warn!(status_id = status.id, error = %e, "reminder re-arm failed");
            }
        }
        // §16: invitees added by this edit get their `Invite` (and the
        // `invited` participation row) — existing invitees don't.
        if !new_invitees.is_empty() {
            if let Err(e) = crate::events::api::create_invited_rows_and_invite(
                ctx,
                &status,
                auth.account_id,
                &new_invitees,
            )
            .await
            {
                tracing::warn!(status_id = status.id, error = %e, "event invite fan-out failed");
            }
        }
    }
    // When the edit kept the attachments (`media_ids` omitted), read
    // them back so the preview check still sees the effective set.
    let effective_media: Vec<i64> = match &validated.media_ids {
        Some(ids) => ids.clone(),
        None => {
            sqlx::query_scalar("SELECT id FROM media_attachments WHERE status_id = $1")
                .bind(status_id)
                .fetch_all(&ctx.db)
                .await?
        }
    };
    super::preview::enqueue(ctx, &status, &effective_media).await;
    // Link additions/removals in an edit have to reach the targets'
    // Webmention endpoints too (deliver new, retract removed).
    crate::webmentions::outgoing::enqueue(ctx, &status).await;
    Ok(status)
}

/// `DELETE /api/v1/statuses/{id}` — owner-only tombstone: clear the
/// body, detach media objects, publish `Delete`, invalidate the
/// object cache. Idempotent (a tombstoned row is already gone).
pub async fn delete_status(
    ctx: &PostContext,
    account_id: i64,
    status_id: i64,
) -> Result<StatusRow> {
    let status = super::load_any(&ctx.db, status_id)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))?;
    if status.account_id != account_id {
        return Err(Error::NotFound("status".into()));
    }
    if status.tombstone {
        return Err(Error::NotFound("status".into()));
    }
    // Deleting a boost row is an unreblog — `Undo(Announce)`, not the
    // `Delete` envelope a normal status gets.
    if status.reblog_of_id.is_some() {
        return crate::interactions::boost::unreblog_row(ctx, &status).await;
    }
    tombstone(ctx, &status).await
}

/// The tombstone path shared by `DELETE` and the `StatusDeletion`
/// sweep: scrub content + media objects, publish `Delete`, invalidate.
/// Storage objects go first; a failed delete detaches the row
/// (`status_id = NULL`) so the orphan cleanup reclaims it later
/// instead of leaking an object no row points at.
pub async fn tombstone(ctx: &PostContext, status: &StatusRow) -> Result<StatusRow> {
    let media: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, file_path FROM media_attachments WHERE status_id = $1")
            .bind(status.id)
            .fetch_all(&ctx.db)
            .await?;
    for (media_id, key) in &media {
        if let Some(key) = key {
            if let Err(e) = ctx.media.delete(key).await {
                tracing::warn!(key, error = %e, "media object delete failed; detaching row");
                sqlx::query("UPDATE media_attachments SET status_id = NULL WHERE id = $1")
                    .bind(media_id)
                    .execute(&ctx.db)
                    .await?;
                continue;
            }
        }
        sqlx::query("DELETE FROM media_attachments WHERE id = $1")
            .bind(media_id)
            .execute(&ctx.db)
            .await?;
    }
    crate::search::index::enqueue_remove(&ctx.dispatcher, &ctx.config, "status", status.id).await;
    crate::notifications::delete_for_status(&ctx.db, status.id).await?;
    // Event deletion is an Update-shaped change for participants —
    // emit before the scrub so the async notification fan-out still
    // renders the title/URI from the row, and after `delete_for_status`
    // so the fresh notifications aren't swept with the old ones.
    if status.object_type.as_deref() == Some("Event") {
        if let Err(e) =
            crate::events::notify::emit_event_update(&ctx.db, &ctx.dispatcher, status).await
        {
            tracing::warn!(status_id = status.id, error = %e, "event_update notify failed");
        }
    }
    sqlx::query(
        "UPDATE statuses SET content = '', content_html = '', spoiler_text = NULL, \
             title = NULL, summary = NULL, sensitive = false, tombstone = true, \
             updated_at = now() WHERE id = $1",
    )
    .bind(status.id)
    .execute(&ctx.db)
    .await?;
    // The deletion releases the author's post counter; a deleted reply
    // releases its parent's counter; same for a deleted quote post's
    // target.
    sqlx::query(
        "UPDATE accounts SET statuses_count = GREATEST(statuses_count - 1, 0) WHERE id = $1",
    )
    .bind(status.account_id)
    .execute(&ctx.db)
    .await?;
    if let Some(parent) = status.in_reply_to_id {
        sqlx::query(
            "UPDATE statuses SET replies_count = GREATEST(replies_count - 1, 0) WHERE id = $1",
        )
        .bind(parent)
        .execute(&ctx.db)
        .await?;
    }
    if let Some(quoted) = status.quote_of_id {
        sqlx::query(
            "UPDATE statuses SET quotes_count = GREATEST(quotes_count - 1, 0) WHERE id = $1",
        )
        .bind(quoted)
        .execute(&ctx.db)
        .await?;
    }
    if let Some(ap) = &ctx.ap {
        if status.local {
            if let Err(e) = crate::activitypub::posts::publish_delete(ap, ctx, status).await {
                tracing::error!(status_id = status.id, error = %e, "AP Delete publish failed");
            }
            if let Ok(Some(group_id)) = local_verified_group(ctx, status.id).await {
                match crate::activitypub::posts::delete_activity_document(ap, ctx, status).await {
                    Ok(inner_delete) => {
                        if let Err(e) = crate::groups::announce::publish_group_lifecycle_announce(
                            ap,
                            group_id,
                            status,
                            inner_delete,
                            "Delete",
                        )
                        .await
                        {
                            tracing::warn!(status_id = status.id, group_id, error = %e, "group Delete announce failed");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(status_id = status.id, group_id, error = %e, "group inner Delete build failed")
                    }
                }
            }
        }
        crate::activitypub::posts::invalidate_object(ap, status.id);
    }
    if let Err(e) = crate::groups::announce::tombstone_group_boosts_for_target(ctx, status.id).await
    {
        tracing::warn!(status_id = status.id, error = %e, "group boost tombstone failed");
    }
    if status.object_type.as_deref() == Some("Event") {
        crate::activitypub::upcoming::invalidate(ctx, status.account_id).await;
    }
    crate::timelines::fanout::remove_quiet(
        &ctx.db,
        &ctx.redis,
        &ctx.config.timelines,
        status.id,
        status.account_id,
    )
    .await;
    crate::timelines::stream::publish_delete(&ctx.db, &ctx.bus, status).await;
    // Previously delivered Webmentions retract: the job renders an
    // empty source document for the tombstoned row and the SDK
    // notifies every stored target.
    crate::webmentions::outgoing::enqueue(ctx, status).await;
    // The tombstone scrub is already durable above: a collected status
    // leaves every collection it can no longer be served from.
    crate::collections::jobs::enqueue_status_hidden(&ctx.dispatcher, &ctx.config, status.id).await;
    super::load_any(&ctx.db, status.id)
        .await?
        .ok_or_else(|| Error::Internal("status missing after delete".to_string()))
}
