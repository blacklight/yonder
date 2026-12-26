//! Remote status materialization — inbound `Create`/`Update`/`Delete`
//! for `Note`/`Question` objects (epic 12).
//!
//! Called from `activitypub::incoming::on_activity_fn` via
//! `sync_block` (it does sqlx I/O the sync hook can't); it answers
//! `PassThrough` so pubby's own interaction bookkeeping still runs.
//!
//! **Ownership gate** (before any write): `activity.actor` must equal
//! the object's `attributedTo` for Create/Update/Delete, and
//! Update/Delete must additionally match the `account_id` already
//! stored for the target `statuses.uri`. Bare-URI Deletes resolve
//! ownership from the existing row. Mismatches are logged and skipped.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::activitypub::{lookup, moderation, ApContext, ApCore};
use crate::cache::RedisCache;
use crate::jobs::{JobContext, JobHandler, JobKind};
use crate::Result;

/// The object types we materialize — Notes, Questions and the
/// Mastodon-compatible Article/Page plus media/event shapes (Audio,
/// Video, Event — Songhive/Funkwhale tracks, PeerTube videos,
/// Mobilizon events) all degrade to notes. `pub(crate)` —
/// `search::resolve` accepts the same set for fetched documents.
pub(crate) const NOTE_TYPES: &[&str] = &[
    "Note", "Question", "Article", "Page", "Audio", "Video", "Event",
];

/// Where a remote object came from — author inbox delivery, verified
/// group redistribution, or a fetch (context expansion, search resolve,
/// outbox sync). Provenance controls inbox-only side effects:
/// notification fan-out and the `ThreadPath` ancestor-fetch trigger.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngestOrigin {
    Inbox,
    /// Verified redistribution by a group Announce. It is not author
    /// inbox delivery, so mention fan-out and `ThreadPath` stay closed —
    /// a group's redistribution must not cause remote ancestor fetches
    /// the author did not initiate. It is also not a backfill: explicit
    /// thread subscribers may notify because the redistribution itself
    /// is the delivery signal.
    Announce,
    /// Context expansion, search resolve, outbox sync or another
    /// backfill. Fetched objects skip mention and thread notifications,
    /// and skip `ThreadPath` because the walk that fetched them already
    /// materializes their path.
    Fetch,
}

/// Entry point from `on_activity_fn`: decide whether `activity` is a
/// status-bearing Create/Update/Delete and materialize it. Returns
/// `false` when the activity isn't ours to handle (caller passes
/// through without side effects either way). Inbox delivery — the
/// normal path.
pub async fn handle(core: &ApCore, activity: &pubby_sdk::Activity, raw: &Value) -> bool {
    handle_as(core, activity, raw, IngestOrigin::Inbox).await
}

/// Same as [`handle`] for a *fetched* object — context expansion,
/// search resolve and outbox sync all take this path.
pub(crate) async fn handle_as(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    raw: &Value,
    origin: IngestOrigin,
) -> bool {
    handle_as_with_group_hint(core, activity, raw, origin, None).await
}

/// [`handle_as`] with the announcing group that was already verified by
/// the group ingestion pipeline. The hint only chooses which author
/// audience claim is materialized first; provenance remains `audience`
/// until the Announce ingester upgrades it.
pub(crate) async fn handle_as_with_group_hint(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    raw: &Value,
    origin: IngestOrigin,
    group_hint: Option<&crate::groups::context::GroupContext>,
) -> bool {
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    match activity.activity_type.as_str() {
        "Create" | "Update" => {
            let object_type = object.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !NOTE_TYPES.contains(&object_type) {
                return false;
            }
            if activity.activity_type == "Create"
                && super::polls::ingest_remote_vote(core, &activity.actor, &object).await
            {
                return true;
            }
            match upsert(core, activity, &object, group_hint).await {
                Err(e) => tracing::warn!(error = %e, "remote status upsert failed"),
                Ok(outcome) => {
                    if let Some(uri) = object.get("id").and_then(|v| v.as_str()) {
                        match super::load_by_uri(&core.db, uri).await {
                            Ok(Some(status)) if !status.tombstone => {
                                let ctx = crate::timelines::stream::post_ctx_for_core(core);
                                match outcome {
                                    // Materialized remote posts fan out to
                                    // local followers exactly like local
                                    // ones — but only when the object is
                                    // new. A redelivered Create (or a stale
                                    // Update) must not re-notify.
                                    Upsert::New => {
                                        // A reply whose parent isn't
                                        // local gets an ancestor-path
                                        // job — gated on audience (a
                                        // followed author or a local
                                        // mention) so stranger replies
                                        // stay lazy, and per-author
                                        // throttled. When the job is
                                        // claimed it owns the reveal:
                                        // fan-out AND the stream
                                        // `update` defer to it, so
                                        // the reply only appears once
                                        // its parent link is
                                        // materialized. The delayed
                                        // `TimelineFanOut` is the
                                        // slow-walk fallback
                                        // (idempotent ZADD). Fetched
                                        // objects skip the gate —
                                        // the walk that fetched them
                                        // already materializes their
                                        // path. Group Announce
                                        // redistribution skips it
                                        // too: the ancestor walk is
                                        // an author-delivery
                                        // concept, and redistribution
                                        // is not author delivery.
                                        let fetched = origin == IngestOrigin::Fetch;
                                        let author_delivered = origin == IngestOrigin::Inbox;
                                        let path_job_claimed = author_delivered
                                            && reply_needs_path(&status)
                                            && path_audience(core, &status).await.unwrap_or(false)
                                            && !thread_path_throttled(core, status.account_id)
                                                .await
                                            && match core
                                                .dispatcher
                                                .enqueue(
                                                    JobKind::ThreadPath,
                                                    json!({ "status_id": status.id }),
                                                )
                                                .await
                                            {
                                                Ok(_) => {
                                                    let _ = core
                                                        .dispatcher
                                                        .enqueue_delayed(
                                                            JobKind::TimelineFanOut,
                                                            json!({ "status_id": status.id, "thread_notify": true }),
                                                            Duration::from_secs(10),
                                                        )
                                                        .await;
                                                    true
                                                }
                                                Err(e) => {
                                                    tracing::warn!(
                                                        status_id = status.id,
                                                        error = %e,
                                                        "thread-path enqueue failed"
                                                    );
                                                    false
                                                }
                                            };
                                        if !path_job_claimed {
                                            crate::timelines::fanout::enqueue_with_thread_notify(
                                                &core.dispatcher,
                                                status.id,
                                                !fetched,
                                            )
                                            .await;
                                            crate::timelines::stream::publish_update(&ctx, &status)
                                                .await;
                                        }
                                        // Mention notifications are
                                        // author-inbox-only. A verified
                                        // group Announce may notify
                                        // explicit thread subscribers,
                                        // but redistribution still is
                                        // not proof the author meant
                                        // to deliver mentions here.
                                        if author_delivered {
                                            let res = crate::notifications::emit::emit_for_status(
                                                &core.db,
                                                &core.dispatcher,
                                                &status,
                                            )
                                            .await;
                                            if let Err(e) = res {
                                                tracing::warn!(
                                                    status_id = status.id,
                                                    error = %e,
                                                    "notification emit failed"
                                                );
                                            }
                                        }
                                    }
                                    // An accepted remote edit pushes
                                    // `status.update`: live timelines
                                    // replace the row in place, same as
                                    // Mastodon.
                                    Upsert::Updated => {
                                        crate::timelines::stream::publish_status_update(
                                            &ctx, &status,
                                        )
                                        .await;
                                    }
                                    Upsert::Ignored => {}
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(uri, error = %e, "post-ingest status reload failed")
                            }
                        }
                    }
                }
            }
            true
        }
        "Delete" => {
            // Bare-URI Deletes resolve through the stored row.
            let id = object.as_str().map(str::to_string).or_else(|| {
                object
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            });
            let Some(id) = id else { return false };
            match tombstone(core, activity, &id).await {
                Ok(done) => done,
                Err(e) => {
                    tracing::warn!(error = %e, "remote status delete failed");
                    true
                }
            }
        }
        _ => false,
    }
}

/// Event ownership-gate relaxation: `activity.actor` may be the
/// object's `attributedTo`, its object-level `actor`, or a disclosed
/// organizer — but only when the actor's host equals the object id's
/// host (a same-origin organizer, e.g. a Mobilizon group event signed
/// by the person while `attributedTo` is the group), `attributedTo`
/// itself lives on that same host, and `attributedTo` is a collective
/// actor, not another person on the instance (see
/// [`attributed_is_collective`]). The `attributedTo` host check keeps
/// a signer from attributing events to actors on other servers, which
/// the same-host signer rule alone would not catch.
async fn event_actor_allowed(
    core: &ApCore,
    actor: &str,
    object: &Value,
    attributed: &str,
    object_id: &str,
) -> bool {
    let (Some(actor_domain), Some(object_domain)) = (
        moderation::actor_domain(actor),
        moderation::actor_domain(object_id),
    ) else {
        return false;
    };
    if actor_domain != object_domain {
        return false;
    }
    if actor == attributed {
        return true;
    }
    // Alternate signer: the attributed author must belong to the
    // object's origin too — otherwise a signer could claim events
    // authored by an actor on another server.
    if moderation::actor_domain(attributed).as_deref() != Some(object_domain.as_str()) {
        return false;
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Some(a) = object.get("actor") {
        if let Some(uri) = a
            .as_str()
            .map(str::to_string)
            .or_else(|| a.get("id").and_then(|i| i.as_str()).map(str::to_string))
        {
            candidates.push(uri);
        }
    }
    for key in ["organizers", "organizer"] {
        match object.get(key) {
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(uri) = item.as_str().map(str::to_string).or_else(|| {
                        item.get("id")
                            .or_else(|| item.get("href"))
                            .and_then(|i| i.as_str())
                            .map(str::to_string)
                    }) {
                        candidates.push(uri);
                    }
                }
            }
            Some(v @ (Value::String(_) | Value::Object(_))) => {
                if let Some(uri) = v.as_str().map(str::to_string).or_else(|| {
                    v.get("id")
                        .or_else(|| v.get("href"))
                        .and_then(|i| i.as_str())
                        .map(str::to_string)
                }) {
                    candidates.push(uri);
                }
            }
            _ => {}
        }
    }
    candidates.iter().any(|c| c == actor)
        && attributed_is_collective(core, object, attributed).await
}

/// Whether `actor` may sign an Update for the event status `status_id`.
/// Unlike the Create gate, the incoming object's self-asserted
/// `actor`/`organizers` list is not trusted — the signer must be
/// recorded in `event_organizers` (by resolved account or bare URI).
/// The stored author always has an organizer row, so it passes too.
async fn event_update_organizer_allowed(
    db: &sqlx::PgPool,
    status_id: i64,
    actor: &str,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS( \
             SELECT 1 FROM event_organizers o \
             LEFT JOIN accounts a ON a.id = o.account_id \
             WHERE o.status_id = $1 AND COALESCE(a.actor_id, o.uri) = $2)",
    )
    .bind(status_id)
    .bind(actor)
    .fetch_one(db)
    .await?)
}

/// Actor types that legitimately own events signed by somebody else —
/// Mobilizon groups, organizations, services.
const COLLECTIVE_ACTOR_TYPES: &[&str] = &["Group", "Organization", "Service", "Application"];

/// Whether an actor `type` value names a collective. `actor_data`
/// stores the raw JSON, so an array type arrives quoted — match the
/// quoted token as well as the bare name.
fn is_collective_type(ty: &str) -> bool {
    COLLECTIVE_ACTOR_TYPES
        .iter()
        .any(|t| ty == *t || ty.contains(&format!("\"{t}\"")))
}

/// The relaxation above exists for collective authors (a Mobilizon
/// `Group` event signed by a member `Person`). Without the type
/// check, any account on the origin could sign an `Event` whose
/// `attributedTo` names *another person* on the same instance —
/// the status would land on the victim's profile. `attributedTo` is
/// a bare URI in most payloads, so the type comes from, in order:
/// an embedded `type`, `accounts.actor_data`, `actor_cache`. An
/// unknown type is allowed (first-contact group events must
/// federate) while a `RemoteActorFetch` fills the cache so later
/// events get a definitive answer; a known non-collective type is
/// denied.
async fn attributed_is_collective(core: &ApCore, object: &Value, attributed: &str) -> bool {
    // The embedded hint only counts when it describes *this* actor —
    // on Updates the stored owner can differ from the object's
    // current `attributedTo`.
    if attributed_to(object).as_deref() == Some(attributed) {
        if let Some(t) = attributed_type_hint(object) {
            return is_collective_type(&t);
        }
    }
    let ty: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE( \
             (SELECT a.actor_data->>'type' FROM accounts a WHERE a.actor_id = $1), \
             (SELECT c.actor_data->>'type' FROM actor_cache c WHERE c.actor_id = $1))",
    )
    .bind(attributed)
    .fetch_optional(&core.db)
    .await
    .ok()
    .flatten()
    .flatten();
    match ty.as_deref() {
        Some(t) => is_collective_type(t),
        None => {
            // Unknown — allow, and make sure the actor document gets
            // fetched so subsequent events resolve the type.
            if let Err(e) = crate::activitypub::lookup::upsert_remote_stub(
                &core.db,
                &core.dispatcher,
                &core.config,
                attributed,
            )
            .await
            {
                tracing::debug!(actor = %attributed, error = %e, "attributedTo stub upsert failed");
            }
            true
        }
    }
}

/// `attributedTo`'s embedded `type` when the object form carries one
/// (array form → first item's type).
fn attributed_type_hint(object: &Value) -> Option<String> {
    let v = object.get("attributedTo")?;
    let v = match v {
        Value::Array(a) => a.first()?,
        other => other,
    };
    match v.get("type")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => a.iter().find_map(|i| i.as_str().map(str::to_string)),
        _ => None,
    }
}

/// `attributedTo` → actor URL (string, `{id}`, or first array item).
fn attributed_to(object: &Value) -> Option<String> {
    match object.get("attributedTo") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("id").and_then(|v| v.as_str()).map(str::to_string),
        Some(Value::Array(a)) => a.first().and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
        }),
        _ => None,
    }
}

/// `object.url` → the web permalink. AP allows `url` as a string, a
/// `Link`-shaped object, or an array of them (Songhive/Funkwhale
/// `Audio` objects carry one Link per representation — the media file
/// plus the `text/html` track page). Prefer the HTML link when
/// several are present; fall back to the object `id`.
fn object_url(object: &Value, object_id: &str) -> String {
    fn href(v: &Value) -> Option<&str> {
        match v {
            Value::String(s) => Some(s.as_str()),
            Value::Object(_) => v.get("href").and_then(|h| h.as_str()),
            _ => None,
        }
    }
    let picked = match object.get("url") {
        Some(Value::Array(links)) => links
            .iter()
            .find(|l| l.get("mediaType").and_then(|m| m.as_str()) == Some("text/html"))
            .and_then(href)
            .or_else(|| links.iter().find_map(href)),
        Some(v) => href(v),
        None => None,
    };
    // The picked `url` is remote-controlled — only http(s) values are
    // stored (the entity render re-checks regardless).
    picked
        .and_then(crate::urls::safe_remote_url)
        .unwrap_or_else(|| object_id.to_string())
}

/// The best playable `url` Link for a `Video`/`Audio` object with no
/// `attachment` (PeerTube): `video/*` progressive first, then HLS
/// (`application/x-mpegURL`), then `audio/*`. Tracker/`text/html`
/// links are skipped.
struct PlayableLink {
    href: String,
    media_type: String,
    kind: &'static str,
}

fn playable_link(object: &Value) -> Option<PlayableLink> {
    let links = object.get("url").and_then(|v| v.as_array())?;
    let mut hls: Option<PlayableLink> = None;
    let mut audio: Option<PlayableLink> = None;
    for l in links {
        let Some(href) = l.get("href").and_then(|v| v.as_str()) else {
            continue;
        };
        // Same http(s) rule as `attachment[].url` — the href becomes a
        // stored `remote_url`.
        if crate::urls::safe_remote_url(href).is_none() {
            continue;
        }
        let mt = l.get("mediaType").and_then(|v| v.as_str()).unwrap_or("");
        if mt.starts_with("video/") {
            return Some(PlayableLink {
                href: href.to_string(),
                media_type: mt.to_string(),
                kind: "video",
            });
        }
        if matches!(
            mt,
            "application/x-mpegURL" | "application/vnd.apple.mpegurl"
        ) && hls.is_none()
        {
            hls = Some(PlayableLink {
                href: href.to_string(),
                media_type: mt.to_string(),
                kind: "video",
            });
        } else if mt.starts_with("audio/") && audio.is_none() {
            audio = Some(PlayableLink {
                href: href.to_string(),
                media_type: mt.to_string(),
                kind: "audio",
            });
        }
    }
    hls.or(audio)
}

/// Poster art for a remote attachment — surfaced as `preview_url`
/// (Mastodon renders it as cover art in its audio player / as the
/// `<video>` poster). Precedence: the attachment's own `preview`/
/// `image`/`icon`, then the object's, then — for Songhive/Funkwhale
/// `Audio` — the nested `track`/`track.album` documents. Each field
/// may be a string, a `Link`/`Image` object (`url` or `href`), or an
/// array of those (the largest rendition wins — PeerTube `icon`
/// lists thumbnails small→large).
fn preview_art_url(att: &Value, object: &Value) -> Option<String> {
    fn pick(v: Option<&Value>) -> Option<String> {
        match v {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Object(_)) => v
                .and_then(|o| o.get("url").or_else(|| o.get("href")))
                .and_then(|u| pick(Some(u))),
            Some(Value::Array(a)) => a.iter().find_map(|i| pick(Some(i))),
            _ => None,
        }
    }
    // For `Image`-object arrays (e.g. PeerTube `icon`) prefer the
    // largest rendition by area; unscored items keep array order.
    fn best(v: Option<&Value>) -> Option<String> {
        match v {
            Some(Value::Array(a)) if a.len() > 1 => {
                let area = |i: &Value| {
                    let w = i.get("width").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    let h = i.get("height").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    (w * h) as i64
                };
                a.iter()
                    .max_by_key(|i| area(i))
                    .and_then(|i| pick(Some(i)))
                    .or_else(|| a.iter().find_map(|i| pick(Some(i))))
            }
            other => pick(other),
        }
    }
    fn art(doc: &Value) -> Option<String> {
        ["preview", "image", "icon"]
            .iter()
            .find_map(|k| best(doc.get(*k)))
    }
    art(att)
        .or_else(|| art(object))
        .or_else(|| object.get("track").and_then(art))
        .or_else(|| {
            object
                .get("track")
                .and_then(|t| t.get("album"))
                .and_then(art)
        })
}

/// `attachment[].url` shows up as a plain string, a `Link` object
/// (`href`), or an array of either across implementations.
fn att_url_str(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(_) => ["href", "url"]
            .iter()
            .find_map(|k| v.get(*k).and_then(|u| u.as_str())),
        Value::Array(items) => items.iter().find_map(|u| match u {
            Value::String(s) => Some(s.as_str()),
            Value::Object(_) => ["href", "url"]
                .iter()
                .find_map(|k| u.get(*k).and_then(|h| h.as_str())),
            _ => None,
        }),
        _ => None,
    }
}

/// Media kind for an `attachment` entry. `mediaType` is authoritative
/// when present; SocialHome/PyFed emit ActivityStreams `type` values
/// (`Image`, `Video`, `Audio`) without a MIME type.
pub(crate) fn attachment_kind(att: &Value) -> Option<&'static str> {
    let media_type = att
        .get("mediaType")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if media_type.is_empty() {
        return match att.get("type").and_then(|v| v.as_str()) {
            Some("Image") => Some("image"),
            Some("Video") => Some("video"),
            Some("Audio") => Some("audio"),
            _ => None,
        };
    }
    if media_type.starts_with("image/") {
        return Some("image");
    }
    if media_type.starts_with("video/") {
        return Some("video");
    }
    if media_type.starts_with("audio/") {
        return Some("audio");
    }
    None
}

/// Bare `accounts` upsert for a remote actor + `RemoteActorFetch`
/// enrichment — the `handle_flag` pattern (no network I/O).
/// `pub(crate)` — the interaction handlers reuse it (epic 13).
pub(crate) async fn ensure_account(core: &ApCore, actor_url: &str) -> Result<i64> {
    crate::activitypub::lookup::upsert_remote_stub(
        &core.db,
        &core.dispatcher,
        &core.config,
        actor_url,
    )
    .await
}

/// The followers-collection URL `addressing` produces — used to
/// recognize followers-only inbound posts.
fn followers_url(actor_id: &str) -> String {
    format!("{}/followers", actor_id.trim_end_matches('/'))
}

/// Infer stored visibility from the activity+object `to`/`cc` fields:
/// Public in `to` → `public`; Public only in `cc` → `unlisted`; a
/// followers collection with no Public → `followers_only`; otherwise
/// actor/mention-limited → `direct`.
fn infer_visibility(
    activity: &pubby_sdk::Activity,
    object: &Value,
    actor_id: &str,
    group: Option<&crate::groups::context::GroupContext>,
) -> &'static str {
    // Activity addressing is parsed on the `Activity`; object
    // addressing supplements it (some servers address only the inner
    // object).
    let mut to = activity.to.clone();
    let mut cc = activity.cc.clone();
    to.extend(str_list(object.get("to")));
    cc.extend(str_list(object.get("cc")));
    let public = "https://www.w3.org/ns/activitystreams#Public";
    if to.iter().any(|u| u == public) {
        return "public";
    }
    if cc.iter().any(|u| u == public) {
        return "unlisted";
    }
    let followers = followers_url(actor_id);
    if to.iter().chain(cc.iter()).any(|u| *u == followers) {
        return "followers_only";
    }
    // Threadiverse private communities address the *group's* followers
    // collection rather than the author's (which group posts may not
    // even have). The URL comes from the stored actor document for
    // remote groups — never a synthesized guess.
    if let Some(group) = group {
        if let Some(group_followers) = &group.followers_url {
            if to.iter().chain(cc.iter()).any(|u| u == group_followers) {
                return "followers_only";
            }
        }
    }
    "direct"
}

/// `to`/`cc` string-list extraction — shared with the events module
/// (`Invite{Event}` materialization).
pub(crate) fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// What an ingest did to the `statuses` row — the live-push and
/// notification side-effects key off it: `New` gets fan-out, an
/// `update` event and mention notifications; `Updated` only a
/// `status.update` event; `Ignored` (redelivery, spoof drop, stale
/// Update) produces no live traffic at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Upsert {
    New,
    Updated,
    Ignored,
}

/// Create/Update materialization. The ownership gate runs before any
/// write: `activity.actor` must equal `attributedTo`, and an Update
/// must match the stored owner. For `Event` objects the gate is
/// relaxed (§6): Mobilizon group events are signed by the organizer
/// `Person` while `attributedTo` is the `Group` — the actor may be the
/// attributedTo, the object-level `actor`, or a disclosed organizer,
/// provided its host matches the object id's host.
async fn upsert(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    object: &Value,
    group_hint: Option<&crate::groups::context::GroupContext>,
) -> Result<Upsert> {
    let Some(author) = attributed_to(object) else {
        return Ok(Upsert::Ignored);
    };
    let object_type = object.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let object_id = object
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if author != activity.actor {
        let allowed = object_type == "Event"
            && event_actor_allowed(core, &activity.actor, object, &author, &object_id).await;
        if !allowed {
            tracing::warn!(
                actor = %activity.actor, attributed = %author,
                "spoofed remote status mutation dropped"
            );
            return Ok(Upsert::Ignored);
        }
    }
    if object_id.is_empty() {
        return Ok(Upsert::Ignored);
    }
    let existing = super::load_by_uri(&core.db, &object_id).await?;
    let is_new = existing.is_none();
    if let Some(existing) = &existing {
        // An import stub is an empty shell anchored on a URI — its
        // `_unknown` owner is a placeholder, so the fetched doc's
        // same-origin author claims it instead of being dropped as a
        // spoofer. It also carries no real stored state, so the
        // staleness gate is meaningless against it.
        let stub = existing.content.is_empty() && existing.object_type.is_none();
        // Update only: stored owner must match, and the incoming
        // `updated` must be newer (idempotent redeliveries).
        let owner_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id = $1")
            .bind(existing.account_id)
            .fetch_one(&core.db)
            .await?;
        if !stub {
            if object_type == "Event" {
                // Unlike the Create gate, an Update trusts nothing the
                // incoming object self-asserts: its `actor`/`organizers`
                // list is attacker-controlled, so a same-host Person
                // could otherwise rewrite any Group's event by listing
                // itself. Ownership never moves after creation, and an
                // alternate signer must be a *stored* organizer.
                if author != owner_actor {
                    tracing::warn!(
                        actor = %activity.actor, attributed = %author, uri = %object_id,
                        "event Update with changed attributedTo dropped"
                    );
                    return Ok(Upsert::Ignored);
                }
                if owner_actor != activity.actor
                    && !event_update_organizer_allowed(&core.db, existing.id, &activity.actor)
                        .await?
                {
                    tracing::warn!(actor = %activity.actor, uri = %object_id, "spoofed Update dropped");
                    return Ok(Upsert::Ignored);
                }
            } else if owner_actor != activity.actor {
                tracing::warn!(actor = %activity.actor, uri = %object_id, "spoofed Update dropped");
                return Ok(Upsert::Ignored);
            }
        }
        if !stub && activity.activity_type == "Update" {
            let incoming = object.get("updated").and_then(pubby_sdk::model::parse_dt);
            let stored_newest = existing.edited_at.unwrap_or(existing.updated_at);
            if let Some(incoming) = incoming {
                if incoming <= stored_newest {
                    return Ok(Upsert::Ignored);
                }
            }
        }
    } else if activity.activity_type == "Update" {
        // An Update for an unknown object materializes like a Create
        // (some servers never send the Create).
    }

    // Group context is detected before the write transaction: resolving
    // an unknown remote group may perform a bounded signed fetch, which
    // must never happen while rows are locked. A verified group Announce
    // supplies the group here so a multi-community object cannot have its
    // initial audience claim stolen by whichever community sorts first.
    let group_context = if let Some(group) = group_hint {
        Some(group.clone())
    } else {
        match crate::groups::context::detect(core, activity, object).await {
            Ok(group) => group,
            Err(e) => {
                tracing::warn!(uri = %object_id, error = %e, "group context detection failed");
                None
            }
        }
    };
    let account_id = ensure_account(core, &author).await?;
    let visibility = infer_visibility(activity, object, &author, group_context.as_ref());
    let is_event_obj = object_type == "Event";
    let article_meta = matches!(object_type, "Article" | "Page");
    // Parsed once here — pure — and reused for media resolution and
    // the post-upsert `events` sync inside the transaction.
    let parsed_event =
        is_event_obj.then(|| crate::events::remote::parse_event(object, &core.config.events));
    let mut content_src = object
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    // An event with no `content` falls back to `summary` as its
    // description (the summary itself is never folded into the body —
    // Gancio repeats the whole description there).
    if is_event_obj && content_src.trim().is_empty() {
        if let Some(summary) = object.get("summary").and_then(|v| v.as_str()) {
            content_src = summary.to_string();
        }
    }
    let content_src = content_src.as_str();
    // Most servers send `content` as HTML; PeerTube (and some others)
    // declare `mediaType` and send Markdown or plain-text source —
    // run those through the same render pipeline locals use so links,
    // formatting and line breaks survive instead of rendering raw.
    let media_type = object
        .get("mediaType")
        .and_then(|v| v.as_str())
        .map(|m| {
            m.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let render_type = match media_type.as_str() {
        "text/markdown" | "text/x-markdown" => "text/markdown",
        "text/plain" => "text/plain",
        _ => "text/html",
    };
    // Events are NOT folded like Mastodon "converted" types: the name
    // lives in `statuses.title`, the structured fields in the `events`
    // table, and `summary` never becomes body text or a CW.
    let converted =
        matches!(object_type, "Article" | "Page" | "Audio" | "Video") && group_context.is_none();
    // Inline `<img>`s in remote HTML are only trusted when the same
    // object also delivers the image as an attachment (Yonder/Mastodon
    // style) — or, for the converted long-form types, unconditionally:
    // Friendica articles carry images only in `content`, never in
    // `attachment`. The kept `src`s later suppress the duplicate
    // `media_attachments` row.
    let inline_allowed: HashSet<String> = object
        .get("attachment")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|att| attachment_kind(att) == Some("image"))
        .filter_map(|att| att.get("url").and_then(att_url_str))
        // The sanitizer strips `utm_*` from inline `<img src>`s — the
        // allowed set must be stripped the same way or a tracked
        // attachment URL stops matching and the image is dropped.
        .map(|u| crate::urls::strip_trackers(u).into_owned())
        .filter_map(|u| super::render::normalize_url_for_match(&u))
        .collect();
    let inline_image_srcs: HashSet<String>;
    // AS2 `summary` is HTML (WriteFreely sends
    // `<p><img …> […]</p>`); `spoiler_text` and the converted teaser
    // are plain text — strip it or the markup renders verbatim.
    let summary_text = object
        .get("summary")
        .and_then(|v| v.as_str())
        .map(|s| super::render::html_to_text(&super::render::sanitize_html(s, &core.config)))
        .unwrap_or_default()
        .chars()
        .take(2000)
        .collect::<String>();
    let mut content_hashtags: Vec<String> = Vec::new();
    let mut content_html = if render_type == "text/html" {
        let (html, srcs) = super::render::render_remote_html(
            content_src,
            &crate::config::Config {
                content: core.config.content.clone(),
                ..Default::default()
            },
            &inline_allowed,
            converted,
        );
        inline_image_srcs = srcs;
        html
    } else {
        let rendered =
            super::render::render(content_src, render_type, &[], &core.base_url, &core.config);
        content_hashtags = rendered.hashtags;
        inline_image_srcs = super::render::inline_image_srcs(&rendered.html);
        rendered.html
    };
    let url = object_url(object, &object_id);
    if converted {
        // Mastodon converts these to headline + teaser + permalink;
        // keep the rendered body too — headline, teaser, body, then
        // the link footer (which the link-preview job turns into the
        // status card, picking up the article's header image).
        let mut wrapped = String::new();
        if let Some(name) = object
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|n| !n.is_empty())
        {
            wrapped.push_str("<p><strong>");
            wrapped.push_str(&pubby_sdk::content::html_escape(name));
            wrapped.push_str("</strong></p>");
        }
        if !summary_text.is_empty() {
            wrapped.push_str("<p>");
            wrapped.push_str(&pubby_sdk::content::html_escape(&summary_text));
            wrapped.push_str("</p>");
        }
        wrapped.push_str(&content_html);
        wrapped.push_str("<p>");
        // The permalink footer is a link in the received post — strip
        // its trackers like any other link (the stored `url` column
        // keeps the verbatim value for provenance).
        let footer = crate::urls::strip_trackers(&url).into_owned();
        wrapped.push_str(&pubby_sdk::render_link_anchor(
            &footer,
            None,
            Some(footer.as_str()),
        ));
        wrapped.push_str("</p>");
        content_html = wrapped;
    }
    // LaTeX math → placeholders (idempotent — markdown/plain sources
    // already carry them from `render()`). Materialized into media
    // attachments below, once the status row exists.
    content_html = super::math::inject_markers(&content_html, &core.config.math);
    let source_text = object
        .get("source")
        .and_then(|s| s.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .chars()
        .take(20000)
        .collect::<String>();
    // Most servers send no `source`; the sanitized HTML is then the only
    // text, and `content` must hold it or the status is unsearchable.
    let content = if source_text.is_empty() {
        super::render::html_to_text(&content_html)
    } else {
        source_text
    };
    // A `source`-supplied text skips `html_to_text`, so the converted
    // permalink footer never reached `content` — append it or the
    // link-preview extractor (which reads `content`) finds no URL.
    let content = if converted && !content.contains(&url) {
        format!("{content} {url}")
    } else {
        content
    };
    // Converted objects put the teaser in the text — no CW. Events
    // never CW either: their `summary` is the machine-generated
    // when/where/description preamble (Yonder emits it for
    // Mastodon-style clients, Gancio repeats the description there),
    // which the event card already renders structured.
    let spoiler = (!converted && !article_meta && !is_event_obj && !summary_text.is_empty())
        .then_some(summary_text.clone());
    let sensitive = object
        .get("sensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let language = object
        .get("language")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            // `contentMap` → first language key.
            object
                .get("contentMap")
                .and_then(|m| m.as_object())
                .and_then(|m| m.keys().next())
                .cloned()
        });
    // Quote target (epic 13): FEP-0449 fields first, then the
    // Pleroma `RE:` link convention as a fallback.
    let quote_target_uri = pubby_sdk::extract_quote_target(object)
        .or_else(|| crate::interactions::quote::extract_re_link(&content_html));
    let (quote_of_id, quote_uri_col): (Option<i64>, Option<String>) = match &quote_target_uri {
        Some(uri) => match super::load_by_uri(&core.db, uri).await? {
            Some(q) => (Some(q.id), None),
            None => (None, Some(uri.clone())),
        },
        None => (None, None),
    };
    let in_reply_to_uri = object
        .get("inReplyTo")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let (reply_id, reply_account, reply_parent) = match &in_reply_to_uri {
        Some(uri) => match super::load_by_uri(&core.db, uri).await? {
            Some(p) => (Some(p.id), Some(p.account_id), Some(p)),
            None => (None, None, None),
        },
        None => (None, None, None),
    };
    // Reply-consent gate: a remote reply whose link to a local parent
    // is *new* is dropped when the parent's policy denies the replying
    // actor. "New link" covers brand-new objects, import stubs gaining
    // their first real parent, and Updates that add or retarget
    // `inReplyTo` — reparenting must not become a policy bypass.
    // Updates that keep the same parent bypass the gate — policies are
    // never retroactive. Errors fail closed (warn + drop), mirroring
    // the quote-policy hook.
    let stored_reply_id = existing.as_ref().and_then(|e| e.in_reply_to_id);
    if stored_reply_id != reply_id {
        if let Some(parent) = &reply_parent {
            if parent.local {
                match crate::interactions::reply::decide_for_actor(
                    &core.db,
                    &core.config,
                    parent,
                    &activity.actor,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            parent = parent.id,
                            actor = %activity.actor,
                            "remote reply dropped: parent reply policy denies the actor"
                        );
                        return Ok(Upsert::Ignored);
                    }
                    Err(e) => {
                        tracing::warn!(
                            parent = parent.id,
                            actor = %activity.actor,
                            error = %e,
                            "reply policy decision failed closed"
                        );
                        return Ok(Upsert::Ignored);
                    }
                }
            }
        }
    }
    let published = object.get("published").and_then(pubby_sdk::model::parse_dt);
    let updated = object.get("updated").and_then(pubby_sdk::model::parse_dt);

    // Render any math placeholders into formula-image attachments —
    // reusing the status's existing `math_source` rows on Update.
    // Runs before the transaction; renderer failures degrade to
    // literal text inside `materialize`.
    let math = if content_html.contains("data-yonder-math") {
        let store = crate::media::storage::MediaStore::from_config(&core.config);
        super::math::materialize(
            &core.db,
            &store,
            &core.config,
            &core.base_url,
            account_id,
            existing.as_ref().map(|e| e.id),
            &content_html,
        )
        .await?
    } else {
        super::math::Materialized {
            html: content_html.clone(),
            ..Default::default()
        }
    };
    let content_html = math.html;

    // One transaction for the whole materialization — a mid-way
    // failure never leaves a half-written status.
    let mut tx = core.db.begin().await?;

    // Upsert the statuses row (ON CONFLICT uri → update). `edited_at`
    // keeps its stored value when the Update carries no `updated`.
    // `in_reply_to_uri` is always written — it powers relink-on-arrival
    // and the ancestor walk when `in_reply_to_id` is still NULL.
    // Article/Page metadata for the frontend article block — plain
    // text, already bounded by the column CHECKs. Events share the
    // `title` column (the event name); `summary` keeps the remote AS2
    // summary for search but is never rendered.
    let has_meta = article_meta || is_event_obj;
    let title_col = if is_event_obj {
        // The parser already resolved `name`/`nameMap` (event
        // language first) and HTML-stripped it.
        parsed_event.as_ref().and_then(|p| p.name.clone())
    } else if article_meta {
        object
            .get("name")
            .and_then(|v| v.as_str())
            .map(super::render::html_to_text)
            .map(|n| n.chars().take(500).collect::<String>())
            .filter(|n| !n.is_empty())
    } else {
        None
    };
    let summary_col = if has_meta && !summary_text.is_empty() {
        Some(summary_text.clone())
    } else {
        None
    };
    let status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, language, \
             visibility, spoiler_text, sensitive, local, uri, url, in_reply_to_id, \
             in_reply_to_account_id, in_reply_to_uri, quote_of_id, quote_uri, object_type, \
             title, summary, created_at, edited_at) \
         VALUES (timestamp_id('statuses', LEAST(COALESCE($12, now()), now())), \
                 $1,$2,$3,'text/plain',$4,$5,$6,$7,false,$8,$9,$10,$11,$17,$14,$15,$16, \
                 $18,$19, LEAST(COALESCE($12, now()), now()), $13) \
         ON CONFLICT (uri) DO UPDATE SET \
             content = EXCLUDED.content, content_html = EXCLUDED.content_html, \
             language = EXCLUDED.language, visibility = EXCLUDED.visibility, \
             account_id = EXCLUDED.account_id, \
             spoiler_text = EXCLUDED.spoiler_text, sensitive = EXCLUDED.sensitive, \
             in_reply_to_id = EXCLUDED.in_reply_to_id, \
             in_reply_to_account_id = EXCLUDED.in_reply_to_account_id, \
             in_reply_to_uri = EXCLUDED.in_reply_to_uri, \
             quote_of_id = EXCLUDED.quote_of_id, \
             quote_uri = EXCLUDED.quote_uri, \
             object_type = EXCLUDED.object_type, \
             title = EXCLUDED.title, summary = EXCLUDED.summary, \
             edited_at = COALESCE(EXCLUDED.edited_at, statuses.edited_at), \
             updated_at = now() \
         RETURNING id",
    )
    .bind(account_id)
    .bind(&content)
    .bind(&content_html)
    .bind(&language)
    .bind(visibility)
    .bind(&spoiler)
    .bind(sensitive)
    .bind(&object_id)
    .bind(&url)
    .bind(reply_id)
    .bind(reply_account)
    .bind(published)
    .bind(updated)
    .bind(quote_of_id)
    .bind(&quote_uri_col)
    .bind(object.get("type").and_then(|v| v.as_str()))
    .bind(&in_reply_to_uri)
    .bind(&title_col)
    .bind(&summary_col)
    .fetch_one(&mut *tx)
    .await?;

    // Sync mentions: `Mention` tags → known accounts.
    sqlx::query("DELETE FROM status_mentions WHERE status_id = $1")
        .bind(status_id)
        .execute(&mut *tx)
        .await?;
    for tag in object
        .get("tag")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if tag.get("type").and_then(|t| t.as_str()) == Some("Mention") {
            if let Some(href) = tag.get("href").and_then(|v| v.as_str()) {
                if let Some((aid, _, _, _)) = mentions_account(&mut tx, href).await? {
                    sqlx::query(
                        "INSERT INTO status_mentions (status_id, account_id) \
                         VALUES ($1,$2) ON CONFLICT DO NOTHING",
                    )
                    .bind(status_id)
                    .bind(aid)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }
    // Mentions are final — refresh the conversation key inside the
    // materialization transaction (epic 25; covers remote create and
    // update — the visibility upsert precedes this point).
    super::conversations::refresh_conversation_key(&mut tx, status_id).await?;
    // Hashtags → tags/status_tags; remote `Emoji` tags are
    // collected for post-commit recording — emoji must never fail
    // or poison the ingest transaction (epic 20).
    let mut remote_emoji: Vec<(String, String)> = Vec::new();
    sqlx::query("DELETE FROM status_tags WHERE status_id = $1")
        .bind(status_id)
        .execute(&mut *tx)
        .await?;
    for tag in object
        .get("tag")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if tag.get("type").and_then(|t| t.as_str()) == Some("Emoji") {
            let name = tag.get("name").and_then(|v| v.as_str());
            let icon = tag
                .get("icon")
                .and_then(|i| i.get("url"))
                .and_then(|v| v.as_str())
                .or_else(|| tag.get("icon").and_then(|v| v.as_str()));
            if let (Some(name), Some(url)) = (name, icon) {
                remote_emoji.push((name.trim_matches(':').to_string(), url.to_string()));
            }
        }
        if tag.get("type").and_then(|t| t.as_str()) == Some("Hashtag") {
            if let Some(name) = tag
                .get("name")
                .and_then(|v| v.as_str())
                .map(|n| n.trim_start_matches('#').to_lowercase())
                .filter(|n| !n.is_empty())
            {
                let tag_id: i64 = sqlx::query_scalar(
                    "INSERT INTO tags (name) VALUES ($1) ON CONFLICT (lower(name)) \
                     DO UPDATE SET name = EXCLUDED.name RETURNING id",
                )
                .bind(&name)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO status_tags (status_id, tag_id) VALUES ($1,$2) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(status_id)
                .bind(tag_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    // Hashtags the renderer found in markdown/plain `content` (e.g.
    // PeerTube `text/markdown` descriptions carry literal `#tags` the
    // `tag` array may not list).
    for name in content_hashtags {
        let tag_id: i64 = sqlx::query_scalar(
            "INSERT INTO tags (name) VALUES ($1) ON CONFLICT (lower(name)) \
             DO UPDATE SET name = EXCLUDED.name RETURNING id",
        )
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO status_tags (status_id, tag_id) VALUES ($1,$2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(status_id)
        .bind(tag_id)
        .execute(&mut *tx)
        .await?;
    }
    // Media attachments — remote_url rows only while
    // `media.fetch_remote_media` is off (the fetch runs after
    // `tx.commit()` when it is on). On
    // Update, rows the object no longer names are dropped so stale
    // attachments don't linger.
    struct RemoteAtt {
        kind: &'static str,
        url: String,
        media_type: String,
        description: Option<String>,
        preview_art: Option<String>,
    }
    let mut atts: Vec<RemoteAtt> = Vec::new();
    // The event banner renders in the event card, not inline — it
    // must keep its `media_attachments` row even when the same URL
    // also appears as an inline `<img>`.
    let banner_url = parsed_event
        .as_ref()
        .and_then(|p| p.banner.as_ref())
        .map(|b| crate::urls::strip_trackers(&b.url).into_owned());
    for att in object
        .get("attachment")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let url = att.get("url").and_then(att_url_str);
        let Some(url) = url else { continue };
        // Attachment URLs must be http(s) — anything else can't be
        // fetched and must never reach a client `href`/`src` sink.
        let Some(url) = crate::urls::safe_remote_url(url) else {
            continue;
        };
        // Media rows and the inline-image dedup compare against the
        // sanitizer-stripped `<img src>`s — strip here too or a
        // tracked attachment URL would render twice.
        let url = crate::urls::strip_trackers(&url).into_owned();
        let media_type = att.get("mediaType").and_then(|v| v.as_str()).unwrap_or("");
        // Events extend `attachment_kind`: a `Document`/`Image` named
        // `Banner` without a mediaType counts as an image.
        let kind = if is_event_obj {
            crate::events::remote::event_attachment_kind(att)
        } else {
            attachment_kind(att)
        };
        let Some(kind) = kind else {
            continue;
        };
        // The image already renders inline in the post body — a
        // `media_attachments` row would show it twice.
        if kind == "image"
            && banner_url.as_deref() != Some(url.as_str())
            && super::render::normalize_url_for_match(&url)
                .is_some_and(|u| inline_image_srcs.contains(&u))
        {
            continue;
        }
        let description = att
            .get("name")
            .or_else(|| att.get("summary"))
            .and_then(|v| v.as_str())
            .map(|s| s.chars().take(5000).collect::<String>());
        let preview_art =
            preview_art_url(att, object).and_then(|u| crate::urls::safe_remote_url(&u));
        atts.push(RemoteAtt {
            kind,
            url,
            media_type: media_type.to_string(),
            description,
            preview_art,
        });
    }
    // `Video`/`Audio` objects may carry no `attachment` at all —
    // PeerTube puts the playable source in `url` Links (`video/*`,
    // or HLS `application/x-mpegURL`) and the poster in `icon`.
    // Synthesize one attachment from the best playable link so the
    // status gets a real media element. A real `attachment` of the
    // same A/V kind wins when present.
    let is_av = matches!(
        object.get("type").and_then(|v| v.as_str()),
        Some("Video") | Some("Audio")
    );
    if is_av && !atts.iter().any(|a| a.kind != "image") {
        if let Some(link) = playable_link(object) {
            let description = object
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.chars().take(5000).collect::<String>());
            atts.push(RemoteAtt {
                kind: link.kind,
                url: link.href,
                media_type: link.media_type,
                description,
                preview_art: preview_art_url(&Value::Null, object)
                    .and_then(|u| crate::urls::safe_remote_url(&u)),
            });
        }
    }
    // The event `image` (flyer) becomes a media row when it isn't
    // already an attachment — WordPress Event Bridge sends the same
    // URL in both places, which the `remote_url` dedupe absorbs.
    if let Some(flyer) = parsed_event
        .as_ref()
        .and_then(|p| p.flyer.as_ref())
        .filter(|f| !atts.iter().any(|a| a.url == f.url))
    {
        atts.push(RemoteAtt {
            kind: "image",
            url: flyer.url.clone(),
            media_type: flyer.media_type.clone().unwrap_or_default(),
            description: flyer.name.clone(),
            preview_art: None,
        });
    }
    let mut remote_urls: Vec<String> = Vec::new();
    for a in &atts {
        remote_urls.push(a.url.clone());
        sqlx::query(
            "INSERT INTO media_attachments \
                 (account_id, status_id, type, remote_url, content_type, description, \
                  preview_remote_url) \
             SELECT $1,$2,$3,$4,$5,$6,$7 WHERE NOT EXISTS ( \
                 SELECT 1 FROM media_attachments \
                 WHERE status_id = $2 AND remote_url = $4 \
             )",
        )
        .bind(account_id)
        .bind(status_id)
        .bind(a.kind)
        .bind(&a.url)
        .bind(&a.media_type)
        .bind(&a.description)
        .bind(&a.preview_art)
        .execute(&mut *tx)
        .await?;
        // Re-ingested Updates keep the existing row (media must not be
        // re-fetched) but the poster may have changed — converge it.
        sqlx::query(
            "UPDATE media_attachments SET preview_remote_url = $3 \
             WHERE status_id = $1 AND remote_url = $2 \
               AND preview_remote_url IS DISTINCT FROM $3",
        )
        .bind(status_id)
        .bind(&a.url)
        .bind(&a.preview_art)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "DELETE FROM media_attachments \
         WHERE status_id = $1 AND remote_url IS NOT NULL \
           AND NOT (remote_url = ANY($2))",
    )
    .bind(status_id)
    .bind(&remote_urls)
    .execute(&mut *tx)
    .await?;
    // Math-rendered attachments are local files (`remote_url` NULL),
    // so the sweep above never touches them: attach the rows this
    // render produced (reused rows are already attached — the
    // `status_id IS NULL` guard makes that a no-op) and detach math
    // rows the new HTML no longer references.
    if !math.kept_ids.is_empty() {
        sqlx::query(
            "UPDATE media_attachments SET status_id = $1, updated_at = now() \
             WHERE id = ANY($2) AND account_id = $3 AND status_id IS NULL",
        )
        .bind(status_id)
        .bind(&math.kept_ids)
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE media_attachments SET status_id = NULL, updated_at = now() \
         WHERE status_id = $1 AND math_source IS NOT NULL \
           AND NOT (id = ANY($2))",
    )
    .bind(status_id)
    .bind(&math.kept_ids)
    .execute(&mut *tx)
    .await?;
    // Question → polls/poll_options (votes stay remote).
    if object.get("type").and_then(|v| v.as_str()) == Some("Question") {
        sync_poll(&mut tx, status_id, object).await?;
    }
    // Event → events/event_locations/event_organizers. Runs after the
    // media inserts so banner/flyer URLs resolve to row ids.
    let mut event_outcome = None;
    if let Some(parsed) = &parsed_event {
        let banner_id = media_id_for_url(
            &mut tx,
            status_id,
            parsed.banner.as_ref().map(|b| b.url.as_str()),
        )
        .await?;
        let flyer_id = media_id_for_url(
            &mut tx,
            status_id,
            parsed.flyer.as_ref().map(|f| f.url.as_str()),
        )
        .await?;
        event_outcome = Some(
            crate::events::remote::sync_event(
                &mut tx,
                status_id,
                parsed,
                account_id,
                banner_id,
                flyer_id,
                &core.config.events,
            )
            .await?,
        );
    }
    // Reply counter on the parent: only moves when the linkage changed —
    // a new reply bumps it, an Update reparenting shifts it, and a
    // redelivered Create (same parent) is a no-op.
    let old_reply: Option<i64> = existing.as_ref().and_then(|e| e.in_reply_to_id);
    if old_reply != reply_id {
        if let Some(old) = old_reply {
            sqlx::query(
                "UPDATE statuses SET replies_count = GREATEST(replies_count - 1, 0) WHERE id = $1",
            )
            .bind(old)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(new_p) = reply_id {
            sqlx::query("UPDATE statuses SET replies_count = replies_count + 1 WHERE id = $1")
                .bind(new_p)
                .execute(&mut *tx)
                .await?;
        }
    }
    // The author's post counter moves only when a brand-new row was
    // materialized — Update redeliveries are a no-op.
    if existing.is_none() {
        sqlx::query("UPDATE accounts SET statuses_count = statuses_count + 1 WHERE id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await?;
    }
    // Quote counters: only moves when the target changed. The prior
    // row's `quote_of_id` was read before the upsert.
    let old_quote: Option<i64> = existing.as_ref().and_then(|e| e.quote_of_id);
    if old_quote != quote_of_id {
        if let Some(old) = old_quote {
            sqlx::query(
                "UPDATE statuses SET quotes_count = GREATEST(quotes_count - 1, 0) WHERE id = $1",
            )
            .bind(old)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(new_q) = quote_of_id {
            sqlx::query("UPDATE statuses SET quotes_count = quotes_count + 1 WHERE id = $1")
                .bind(new_q)
                .execute(&mut *tx)
                .await?;
        }
    }
    // Author-claimed group audience. Only remote groups are written
    // here: local-group admission is policy-checked by `groups::inbound`
    // before the verified `local` row is written. `announce` rows are
    // written (or upgrade this row) by the Announce ingester.
    if let Some(group) = &group_context {
        if !group.local {
            let followers_addressed = crate::groups::context::followers_addressed(group, object);
            let audience_scope = matches!(visibility, "followers_only" | "private")
                .then(|| crate::groups::context::infer_audience_scope(group, object, &author));
            crate::groups::context::write_status_group(
                &mut tx,
                status_id,
                group,
                "audience",
                followers_addressed,
                audience_scope,
                false,
            )
            .await?;
        }
    }
    tx.commit().await?;
    if existing
        .as_ref()
        .is_some_and(|before| before.visibility != visibility)
    {
        // A remote visibility edit can make a collected item too wide
        // for its collection. The reconcile job re-derives every fact,
        // so enqueue it for either direction rather than trying to rank
        // the transition here.
        crate::collections::jobs::enqueue_status_hidden(&core.dispatcher, &core.config, status_id)
            .await;
    }
    if group_hint.is_none() {
        if let Some(group) = group_context.as_ref().filter(|group| !group.local) {
            if let Err(e) =
                crate::groups::announce::reconcile_stored_announces(core, &object_id, group).await
            {
                tracing::warn!(status_id, uri = %object_id, error = %e, "group announce reconciliation failed");
            }
        }
    }
    crate::search::index::enqueue_index(&core.dispatcher, &core.config, "status", status_id).await;

    // Epic 20 — record remote `Emoji` tags post-commit, on the pool:
    // a bad row here must never abort ingest (the status is durable).
    if !remote_emoji.is_empty() {
        let domain: Option<String> =
            sqlx::query_scalar("SELECT domain FROM accounts WHERE id = $1")
                .bind(account_id)
                .fetch_optional(&core.db)
                .await
                .ok()
                .flatten()
                .flatten();
        if let Some(domain) = domain {
            for (code, url) in &remote_emoji {
                if let Err(e) =
                    crate::emoji::model::upsert_remote(&core.db, code, &domain, url).await
                {
                    tracing::warn!(code, domain, error = %e, "remote emoji upsert failed");
                }
            }
        }
    }

    // Epic 18: remote-media caching — post-commit so the rows the
    // job will read are visible. A queue failure must not fail the
    // committed ingest: rows keep `remote_url`, and the next ingest
    // (or a re-run of the same activity) re-enqueues.
    if let Err(e) = enqueue_remote_media_fetches(core, status_id).await {
        tracing::warn!(status_id, error = %e, "remote media fetch enqueue failed");
    }

    // Link previews get the same `FetchLinkPreview` enqueue locals get
    // on create/edit — materialization is the remote equivalent. Only
    // fresh rows and accepted Updates enqueue: a redelivered Create
    // changed nothing (a stale Update returned before this point).
    // Events skip it: the event card's banner/metadata beat the page
    // card, and Gancio/Mobilizon pages are SPA shells.
    if (is_new || activity.activity_type == "Update") && !is_event_obj {
        if let Ok(Some(status)) = super::load(&core.db, status_id).await {
            let media_ids: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM media_attachments WHERE status_id = $1")
                    .bind(status_id)
                    .fetch_all(&core.db)
                    .await
                    .unwrap_or_default();
            let ctx = crate::timelines::stream::post_ctx_for_core(core);
            super::preview::enqueue(&ctx, &status, &media_ids).await;
        }
    }

    // Late-arriving quoted posts back-fill pending quotes — the
    // counter bump applies to *this* status only (it is the quoted
    // target); the pending quoters point at it via quote_uri. Same
    // for parked featured refs: a remote pin waiting on this object
    // becomes a `status_pins` row now. And the reply counterpart:
    // stored replies that parked on `in_reply_to_uri` link to this
    // status now that the parent row exists.
    backfill_pending_quotes(&core.db, status_id, &object_id).await?;
    backfill_pending_pins(&core.db, status_id, &object_id).await?;
    backfill_pending_replies(core, status_id, account_id, &object_id).await?;
    // Imported boosts parked on this URI materialize now — best-effort:
    // a drain failure must not fail the ingest itself.
    if let Err(e) = crate::users::transfer::restore::backfill_pending_boosts(
        &core.db,
        &core.dispatcher,
        status_id,
        &object_id,
    )
    .await
    {
        tracing::warn!(status_id, uri = %object_id, error = %e, "pending boost drain failed");
    }

    // A remote event Update that changed material fields (start,
    // end, status, locations) fans out `pleroma:event_update` to local
    // participants — the hook is a stub until the notifications
    // section wires it.
    if let Some(outcome) = event_outcome {
        if outcome.material_changed && activity.activity_type == "Update" {
            crate::events::remote::event_update_fanout(core, status_id).await;
        }
    }
    // Bare-URI `Invite{Event}` activities that arrived before this
    // object federated write their `invited` rows now — best-effort,
    // a drain failure must not fail the ingest itself.
    if is_event_obj {
        if let Err(e) =
            crate::events::remote::drain_pending_invites(core, status_id, &object_id).await
        {
            tracing::warn!(status_id, uri = %object_id, error = %e, "pending invite drain failed");
        }
        // Same for Catodon-style DM invites parked on this event.
        if let Err(e) = crate::events::dm_invites::drain_pending_dm_invites(core, status_id).await {
            tracing::warn!(status_id, uri = %object_id, error = %e, "pending DM invite drain failed");
        }
        // §7.3 — pick the RSVP protocol for remote events (joinMode
        // short-circuits; nodeinfo only runs when joinMode is absent).
        // Best-effort: a failure leaves the stored value.
        if let Err(e) = crate::events::inbound::select_remote_protocol(core, status_id).await {
            tracing::warn!(status_id, error = %e, "event protocol selection failed");
        }
    }

    // A still-pending quote target gets an active fetch — passive
    // backfill alone never resolves quotes whose target's server
    // doesn't federate with us. Fresh rows and accepted Updates only:
    // a redelivered Create changed nothing.
    if is_new || activity.activity_type == "Update" {
        if let Some(uri) = &quote_uri_col {
            if let Err(e) = enqueue_quote_resolve(core, uri).await {
                tracing::warn!(status_id, uri, error = %e, "quote resolve enqueue failed");
            }
        }
    }
    Ok(if is_new {
        Upsert::New
    } else if activity.activity_type == "Update" {
        Upsert::Updated
    } else {
        Upsert::Ignored
    })
}

/// Link every pending quoter (`quote_uri` = `uri`, `quote_of_id`
/// NULL) to the now-materialized `target_id`, bumping the target's
/// `quotes_count` by the number linked.
pub(crate) async fn backfill_pending_quotes(
    db: &sqlx::PgPool,
    target_id: i64,
    uri: &str,
) -> Result<()> {
    sqlx::query(
        "WITH upd AS ( \
             UPDATE statuses SET quote_of_id = $1, quote_uri = NULL \
             WHERE quote_uri = $2 AND quote_of_id IS NULL \
             RETURNING quote_of_id \
         ) \
         UPDATE statuses SET quotes_count = quotes_count + (SELECT count(*) FROM upd) \
         WHERE id = $1",
    )
    .bind(target_id)
    .bind(uri)
    .execute(db)
    .await?;
    Ok(())
}

/// Orphan replies relinked per round — a late-arriving root connects
/// its already-stored first-level replies in bounded batches rather
/// than one unbounded UPDATE; leftovers relink on later deliveries
/// and Updates.
const RELINK_BATCH: i64 = 200;
const RELINK_MAX_BATCHES: u32 = 5;

/// Link every stored reply that parked on `in_reply_to_uri = uri` to
/// the now-materialized `target` — the reply-chain counterpart of
/// [`backfill_pending_quotes`]. Each round links up to
/// [`RELINK_BATCH`] orphans and bumps the parent's `replies_count` by
/// the linked count; a `status.update` goes out per relinked row so
/// live timelines re-render the reply link. Mention notifications are
/// deliberately not re-emitted — they fired at each reply's own
/// arrival.
pub(crate) async fn backfill_pending_replies(
    core: &ApCore,
    target_id: i64,
    target_account_id: i64,
    uri: &str,
) -> Result<()> {
    let post_ctx = crate::timelines::stream::post_ctx_for_core(core);
    for _ in 0..RELINK_MAX_BATCHES {
        let mut tx = core.db.begin().await?;
        let linked: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM statuses \
             WHERE in_reply_to_uri = $1 AND in_reply_to_id IS NULL \
               AND NOT tombstone AND id != $2 \
             LIMIT $3 FOR UPDATE SKIP LOCKED",
        )
        .bind(uri)
        .bind(target_id)
        .bind(RELINK_BATCH)
        .fetch_all(&mut *tx)
        .await?;
        if linked.is_empty() {
            tx.rollback().await?;
            break;
        }
        sqlx::query(
            "UPDATE statuses SET in_reply_to_id = $1, in_reply_to_account_id = $2, \
                 updated_at = now() WHERE id = ANY($3)",
        )
        .bind(target_id)
        .bind(target_account_id)
        .bind(&linked)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE statuses SET replies_count = replies_count + $2 WHERE id = $1")
            .bind(target_id)
            .bind(linked.len() as i64)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        for id in &linked {
            if let Ok(Some(row)) = super::load(&core.db, *id).await {
                crate::timelines::stream::publish_status_update(&post_ctx, &row).await;
            }
        }
    }
    Ok(())
}

/// Link every parked featured ref (`remote_pin_refs.object_uri` =
/// `uri`) to the now-materialized `status_id` — the pin counterpart
/// of [`backfill_pending_quotes`]. Copying preserves the remote's
/// collection order via `idx`; the ref is consumed so a later
/// featured re-sync stays the sole authority on the pin set.
pub(crate) async fn backfill_pending_pins(
    db: &sqlx::PgPool,
    status_id: i64,
    uri: &str,
) -> Result<()> {
    sqlx::query(
        "WITH moved AS ( \
             DELETE FROM remote_pin_refs WHERE object_uri = $2 \
             RETURNING account_id, idx \
         ) \
         INSERT INTO status_pins (account_id, status_id, idx) \
         SELECT account_id, $1, idx FROM moved \
         ON CONFLICT (account_id, status_id) DO NOTHING",
    )
    .bind(status_id)
    .bind(uri)
    .execute(db)
    .await?;
    Ok(())
}

/// Epic 18: remote-media caching. With `media.fetch_remote_media`
/// on, every attachment row still pointing at the remote gets a
/// `RemoteMediaFetch` job — including on re-ingest, which
/// re-downloads whatever the cleanup sweep evicted. Rows already
/// carrying `file_path` are skipped by the predicate, so a re-ingest
/// of a cached status enqueues nothing. `pub` so the ingest-dedup
/// predicate is directly testable.
pub async fn enqueue_remote_media_fetches(core: &ApCore, status_id: i64) -> Result<()> {
    if !core.config.media.fetch_remote_media {
        return Ok(());
    }
    // Epic 21: `reject_media` (or suspended) domains keep no remote
    // bytes — skip the fetch jobs entirely.
    let author_domain: Option<String> = sqlx::query_scalar(
        "SELECT a.domain FROM statuses s JOIN accounts a ON a.id = s.account_id \
         WHERE s.id = $1",
    )
    .bind(status_id)
    .fetch_one(&core.db)
    .await?;
    if let Some(domain) = author_domain {
        if crate::moderation::blocks::rejects_media(&core.db, &domain)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
    }
    let pending: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_attachments \
         WHERE status_id = $1 AND remote_url IS NOT NULL AND file_path IS NULL",
    )
    .bind(status_id)
    .fetch_all(&core.db)
    .await?;
    for media_id in pending {
        core.dispatcher
            .enqueue(
                crate::jobs::JobKind::RemoteMediaFetch,
                serde_json::json!({ "media_id": media_id }),
            )
            .await?;
    }
    Ok(())
}

/// Materialize an embedded remote object through the same path as an
/// inbox `Create` — used by `Invite{Event}` handling, where the event
/// document arrives inside the Invite rather than as its own activity.
/// Returns the materialized status id when the object carried one —
/// note this can be an *older* copy: if the ownership gate rejected
/// the embedded object, `load_by_uri` still finds whatever was stored
/// before, which callers must not mistake for a fresh ingest.
pub(crate) async fn ingest_embedded(
    core: &ApCore,
    actor: &str,
    object: &Value,
    to: Vec<String>,
    cc: Vec<String>,
) -> Result<Option<i64>> {
    let activity = pubby_sdk::Activity {
        activity_type: "Create".to_string(),
        actor: actor.to_string(),
        object: object.clone(),
        to,
        cc,
        ..Default::default()
    };
    let raw = json!({ "object": object });
    handle_as(core, &activity, &raw, IngestOrigin::Inbox).await;
    let uri = object
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if uri.is_empty() {
        return Ok(None);
    }
    Ok(super::load_by_uri(&core.db, uri).await?.map(|s| s.id))
}

/// `status_mentions` account lookup for a Mention `href`.
async fn mentions_account(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor_url: &str,
) -> Result<Option<(i64, String, Option<String>, String)>> {
    let row =
        sqlx::query("SELECT id, username, domain, actor_id FROM accounts WHERE actor_id = $1")
            .bind(actor_url)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.map(|r| {
        (
            r.get("id"),
            r.get("username"),
            r.get("domain"),
            r.get("actor_id"),
        )
    }))
}

/// Resolve a remote media URL to its `media_attachments.id` inside the
/// ingest transaction (event banner/flyer linkage).
async fn media_id_for_url(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    status_id: i64,
    url: Option<&str>,
) -> Result<Option<i64>> {
    let Some(url) = url else { return Ok(None) };
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT id FROM media_attachments WHERE status_id = $1 AND remote_url = $2",
    )
    .bind(status_id)
    .bind(url)
    .fetch_optional(&mut **tx)
    .await
    .map(|row| row.flatten())
    .map_err(Into::into)
}

/// Materialize a remote `Question`: `oneOf`/`anyOf` options and
/// `endTime`; `replies.totalItems` seeds `votes_count`. On re-ingest
/// the option tally becomes the fresh remote total *plus* this
/// instance's own `poll_votes` rows — votes never federate, so they
/// are strictly local, and a refresh must not erase them.
async fn sync_poll(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    status_id: i64,
    object: &Value,
) -> Result<()> {
    let options_value = object
        .get("oneOf")
        .or_else(|| object.get("anyOf"))
        .and_then(|v| v.as_array());
    let Some(options) = options_value else {
        return Ok(());
    };
    if options.is_empty() {
        return Ok(());
    }
    let multiple = object.get("anyOf").is_some();
    let expires_at = object.get("endTime").and_then(pubby_sdk::model::parse_dt);
    let poll_id: i64 = sqlx::query_scalar(
        "INSERT INTO polls (status_id, expires_at, multiple) VALUES ($1,$2,$3) \
         ON CONFLICT (status_id) DO UPDATE SET expires_at = EXCLUDED.expires_at, \
             multiple = EXCLUDED.multiple, updated_at = now() RETURNING id",
    )
    .bind(status_id)
    .bind(expires_at)
    .bind(multiple)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query("UPDATE statuses SET poll_id = $2 WHERE id = $1")
        .bind(status_id)
        .bind(poll_id)
        .execute(&mut **tx)
        .await?;
    for (idx, option) in options.iter().enumerate() {
        let title = option
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .chars()
            .take(500)
            .collect::<String>();
        let votes = option
            .get("replies")
            .and_then(|r| r.get("totalItems"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        sqlx::query(
            "INSERT INTO poll_options (poll_id, idx, title, votes_count) VALUES ($1,$2,$3,$4) \
             ON CONFLICT (poll_id, idx) DO UPDATE SET title = EXCLUDED.title, \
                 votes_count = EXCLUDED.votes_count + (SELECT count(*)::int FROM poll_votes pv \
                     WHERE pv.poll_id = poll_options.poll_id AND pv.option_idx = poll_options.idx)",
        )
        .bind(poll_id)
        .bind(idx as i32)
        .bind(&title)
        .bind(votes)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// `Delete` — tombstone by `uri`; bare-URI objects resolve ownership
/// from the stored row.
async fn tombstone(core: &ApCore, activity: &pubby_sdk::Activity, object_id: &str) -> Result<bool> {
    let Some(existing) = super::load_by_uri(&core.db, object_id).await? else {
        return Ok(false);
    };
    let owner_actor: String = sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id = $1")
        .bind(existing.account_id)
        .fetch_one(&core.db)
        .await?;
    if owner_actor != activity.actor {
        tracing::warn!(actor = %activity.actor, uri = %object_id, "spoofed Delete dropped");
        return Ok(true);
    }
    if existing.tombstone {
        return Ok(true);
    }
    // Tombstone in place — a remote Delete doesn't need our Delete
    // re-published, and remote media has no local objects to detach.
    sqlx::query("DELETE FROM media_attachments WHERE status_id = $1")
        .bind(existing.id)
        .execute(&core.db)
        .await?;
    sqlx::query(
        "UPDATE statuses SET content = '', content_html = '', spoiler_text = NULL, \
             sensitive = false, tombstone = true, updated_at = now() WHERE id = $1",
    )
    .bind(existing.id)
    .execute(&core.db)
    .await?;
    crate::search::index::enqueue_remove(&core.dispatcher, &core.config, "status", existing.id)
        .await;
    crate::notifications::delete_for_status(&core.db, existing.id).await?;
    // The deletion releases the author's post counter; a deleted reply
    // releases its parent's counter; same for a deleted quote post's
    // target.
    sqlx::query(
        "UPDATE accounts SET statuses_count = GREATEST(statuses_count - 1, 0) WHERE id = $1",
    )
    .bind(existing.account_id)
    .execute(&core.db)
    .await?;
    if let Some(parent) = existing.in_reply_to_id {
        sqlx::query(
            "UPDATE statuses SET replies_count = GREATEST(replies_count - 1, 0) WHERE id = $1",
        )
        .bind(parent)
        .execute(&core.db)
        .await?;
    }
    if let Some(quoted) = existing.quote_of_id {
        sqlx::query(
            "UPDATE statuses SET quotes_count = GREATEST(quotes_count - 1, 0) WHERE id = $1",
        )
        .bind(quoted)
        .execute(&core.db)
        .await?;
    }
    let post_ctx = crate::timelines::stream::post_ctx_for_core(core);
    if let Err(e) =
        crate::groups::announce::tombstone_group_boosts_for_target(&post_ctx, existing.id).await
    {
        tracing::warn!(status_id = existing.id, error = %e, "group boost tombstone failed");
    }
    crate::timelines::fanout::remove_quiet(
        &core.db,
        &core.redis,
        &core.config.timelines,
        existing.id,
        existing.account_id,
    )
    .await;
    crate::timelines::stream::publish_delete(&core.db, &core.bus, &existing).await;
    // A collected remote status leaves every collection once its
    // tombstone lands — same post-write hook as the local delete path.
    crate::collections::jobs::enqueue_status_hidden(&core.dispatcher, &core.config, existing.id)
        .await;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Pending-quote resolution (epic 13 follow-up)
// ---------------------------------------------------------------------------

/// How long a "queued" marker suppresses repeat enqueues — covers job
/// latency plus the retry window; after expiry a fresh ingest or read
/// may enqueue again.
const QUEUE_MARKER_TTL: Duration = Duration::from_secs(10 * 60);
/// A resolved (or already-cached) target suppresses refetches for a
/// day — the `load_by_uri` hit makes it belt-and-braces anyway.
const OK_MARKER_TTL: Duration = Duration::from_secs(24 * 3600);
/// A definitively-unfetchable target (Gone, untrusted, suspended)
/// backs off for an hour before another ingest/read may retry.
const FAIL_MARKER_TTL: Duration = Duration::from_secs(3600);

/// Redis marker key deduping fetches per quote-target URI.
fn fetch_marker_key(uri: &str) -> String {
    format!(
        "statusfetch:{}",
        &hex::encode(Sha256::digest(uri.as_bytes()))[..32]
    )
}

/// Redis marker key for media self-heal refreshes — a separate
/// namespace so a settled quote marker never blocks a media re-fetch
/// (and vice versa).
fn media_refresh_marker_key(uri: &str) -> String {
    format!(
        "statusfetch-media:{}",
        &hex::encode(Sha256::digest(uri.as_bytes()))[..32]
    )
}

/// Redis marker key for poll-tally refreshes — same namespace split:
/// a settled quote/media marker must not suppress a tally refresh.
fn poll_refresh_marker_key(uri: &str) -> String {
    format!(
        "statusfetch-poll:{}",
        &hex::encode(Sha256::digest(uri.as_bytes()))[..32]
    )
}

/// A media-heal refresh backs off a week per row: a successful one
/// lands the attachment (or the object type) and stops the gate, a
/// failed one retries at most weekly per viewed status.
const MEDIA_REFRESH_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

/// Enqueue a `RemoteStatusFetch` with `refresh` for a remote A/V row
/// that materialized without media — rows ingested before `url`-Link
/// synthesis existed (or a remote that only later added the source)
/// get the playable attachment + poster on next read. Deduped by the
/// media marker for [`MEDIA_REFRESH_TTL`], so repeat views don't
/// pile up fetches.
pub async fn enqueue_media_refresh(core: &ApCore, uri: &str) -> Result<()> {
    let cache = RedisCache::new(core.redis.clone());
    let key = media_refresh_marker_key(uri);
    if cache.get(&key).await.ok().flatten().is_some() {
        return Ok(());
    }
    if !status_fetch_allowed(&core.redis, &core.config.jobs, uri).await {
        return Ok(());
    }
    core.dispatcher
        .enqueue(
            JobKind::RemoteStatusFetch,
            json!({"uri": uri, "refresh": true, "via": "media"}),
        )
        .await?;
    let _ = cache
        .set(&key, &json!({"s": "queued"}), MEDIA_REFRESH_TTL)
        .await;
    Ok(())
}

/// Enqueue a `RemoteStatusFetch` refresh for a remote poll a local
/// viewer just read — the re-ingest re-seeds `poll_options.votes_count`
/// from the Question's `replies.totalItems`, the lazy counterpart of
/// the likes/shares/quotes counter refresh. Deduped by the poll marker
/// for `remote_context.counts_grace_seconds`, so repeat reads don't
/// pile up fetches.
pub async fn enqueue_poll_refresh(core: &ApCore, uri: &str) -> Result<()> {
    let cache = RedisCache::new(core.redis.clone());
    let key = poll_refresh_marker_key(uri);
    if cache.get(&key).await.ok().flatten().is_some() {
        return Ok(());
    }
    if !status_fetch_allowed(&core.redis, &core.config.jobs, uri).await {
        return Ok(());
    }
    core.dispatcher
        .enqueue(
            JobKind::RemoteStatusFetch,
            json!({"uri": uri, "refresh": true, "via": "poll"}),
        )
        .await?;
    let ttl = Duration::from_secs(core.config.remote_context.counts_grace_seconds.max(60));
    let _ = cache.set(&key, &json!({"s": "queued"}), ttl).await;
    Ok(())
}

/// Enqueue a `RemoteStatusFetch` for a pending quote target — deduped
/// by the marker, so repeat ingests of quoters (and status reads of
/// rows left pending before the job existed) don't pile up jobs.
/// When the target is already materialized — lost the ingest race or
/// arrived since — quoters are linked inline instead.
pub async fn enqueue_quote_resolve(core: &ApCore, uri: &str) -> Result<()> {
    if let Some(target) = super::load_by_uri(&core.db, uri).await? {
        backfill_pending_quotes(&core.db, target.id, uri).await?;
        return Ok(());
    }
    enqueue_status_fetch(core, uri).await
}

/// Enqueue a `RemoteStatusFetch` for a parked featured item — the
/// pin counterpart of [`enqueue_quote_resolve`]. An already-known
/// URI links its `remote_pin_refs` rows inline instead.
pub async fn enqueue_pin_resolve(core: &ApCore, uri: &str) -> Result<()> {
    if let Some(target) = super::load_by_uri(&core.db, uri).await? {
        backfill_pending_pins(&core.db, target.id, uri).await?;
        return Ok(());
    }
    enqueue_status_fetch(core, uri).await
}

/// Per-domain gate for `RemoteStatusFetch` enqueues — the remote
/// queue's circuit breaker and enqueue budget apply to quote/pin
/// resolution too, but a denied enqueue must not fail the read.
async fn status_fetch_allowed(
    redis: &crate::cache::Redis,
    jobs: &crate::config::JobsConfig,
    uri: &str,
) -> bool {
    let domain = moderation::actor_domain(uri);
    crate::jobs::remote_gate::enqueue_allowed(
        redis,
        jobs,
        domain.as_deref(),
        crate::jobs::remote_gate::GateClass::Status,
        "status_fetch",
    )
    .await
}

/// Shared dedup + enqueue for `RemoteStatusFetch` — the marker keeps
/// repeat ingest/read triggers from piling up jobs for one URI.
async fn enqueue_status_fetch(core: &ApCore, uri: &str) -> Result<()> {
    enqueue_status_fetch_deduped(&core.redis, &core.dispatcher, &core.config.jobs, uri).await
}

/// [`enqueue_status_fetch`] without an [`ApCore`] — for paths that
/// only carry the job context (archive/API imports stubbing remote
/// objects).
pub(crate) async fn enqueue_status_fetch_deduped(
    redis: &crate::cache::Redis,
    dispatcher: &crate::jobs::Dispatcher,
    jobs: &crate::config::JobsConfig,
    uri: &str,
) -> Result<()> {
    let cache = RedisCache::new(redis.clone());
    let key = fetch_marker_key(uri);
    if cache.get(&key).await.ok().flatten().is_some() {
        return Ok(());
    }
    if !status_fetch_allowed(redis, jobs, uri).await {
        return Ok(());
    }
    dispatcher
        .enqueue(JobKind::RemoteStatusFetch, json!({"uri": uri}))
        .await?;
    let _ = cache
        .set(&key, &json!({"s": "queued"}), QUEUE_MARKER_TTL)
        .await;
    Ok(())
}

/// `JobKind::RemoteStatusFetch` — `{uri}`: signed-fetch a remote
/// status object, materialize it through the same path as an inbound
/// `Create`, and link every quoter that was parked on `quote_uri`.
///
/// Definitive misses (Gone, untrusted doc, suspended domain,
/// non-status object) ack and set a `fail` marker — never a retry
/// storm. Transient fetch failures return `Err` so the queue's
/// backoff applies.
pub struct RemoteStatusFetchJob {
    ap: Option<ApContext>,
}

impl RemoteStatusFetchJob {
    /// Create the handler; `ap` is `Some` when federation is enabled
    /// (remote ingest implies it, but a `None` handler acks cleanly).
    pub fn new(ap: Option<ApContext>) -> Self {
        RemoteStatusFetchJob { ap }
    }
}

/// How a [`RemoteStatusFetchJob`] run ended, for the per-domain
/// circuit breaker: only an actual remote fetch outcome (success or
/// fetch failure) may move it — local DB errors say nothing about
/// the remote.
enum FetchOutcome {
    /// Settled without a remote call (already materialized, marker
    /// hit, suspended domain, missing inputs) or a local error.
    Local,
    /// The remote answered (doc materialized, or a definitive Gone).
    Remote,
    /// The remote fetch itself failed (transport error / throttling);
    /// carries the error the job should retry with.
    FetchFailed(crate::Error),
}

#[async_trait::async_trait]
impl JobHandler for RemoteStatusFetchJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let domain = payload
            .get("uri")
            .and_then(Value::as_str)
            .and_then(moderation::actor_domain);
        // The cheap local checks run before the circuit gate so an
        // open circuit never blocks linking an already-materialized
        // target (the quote would otherwise stay pending until the
        // cooldown ends).
        let result = self.execute(ctx, payload).await;
        if let Some(domain) = domain.as_deref() {
            match result {
                Ok(FetchOutcome::Remote) => {
                    crate::jobs::remote_gate::record_success(
                        &ctx.redis,
                        domain,
                        crate::jobs::remote_gate::GateClass::Status,
                    )
                    .await
                }
                Ok(FetchOutcome::FetchFailed(_)) => {
                    crate::jobs::remote_gate::record_failure(
                        &ctx.redis,
                        &ctx.config.jobs,
                        domain,
                        crate::jobs::remote_gate::GateClass::Status,
                    )
                    .await;
                }
                Ok(FetchOutcome::Local) | Err(_) => {}
            }
        }
        match result {
            Ok(FetchOutcome::FetchFailed(e)) => Err(e),
            other => other.map(|_| ()),
        }
    }
}

impl RemoteStatusFetchJob {
    async fn execute(&self, ctx: &JobContext, payload: &Value) -> Result<FetchOutcome> {
        let Some(uri) = payload.get("uri").and_then(Value::as_str) else {
            return Ok(FetchOutcome::Local);
        };
        let Some(ap) = &self.ap else {
            return Ok(FetchOutcome::Local);
        };
        // `refresh` jobs deliberately re-fetch a materialized row (the
        // media self-heal) — skip the already-cached and
        // settled-marker shortcuts; the enqueue-side media marker
        // bounds them instead.
        let refresh = payload
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cache = RedisCache::new(ctx.redis.clone());
        let key = fetch_marker_key(uri);
        if !refresh {
            // Already materialized — link pending quoters without a
            // fetch (covers the ingest-race and a sibling job that got
            // here first). An empty import stub is *not* materialized —
            // it exists only to anchor references, so fall through and
            // fetch the real object.
            if let Some(target) = super::load_by_uri(&ctx.db, uri).await? {
                if !target.content.is_empty() || target.object_type.is_some() {
                    backfill_pending_quotes(&ctx.db, target.id, uri).await?;
                    backfill_pending_pins(&ctx.db, target.id, uri).await?;
                    let dispatcher = crate::jobs::Dispatcher::new(&ctx.redis, &ctx.config.jobs);
                    if let Err(e) = crate::users::transfer::restore::backfill_pending_boosts(
                        &ctx.db,
                        &dispatcher,
                        target.id,
                        uri,
                    )
                    .await
                    {
                        tracing::warn!(uri, error = %e, "pending boost drain failed");
                    }
                    let _ = cache.set(&key, &json!({"s": "ok"}), OK_MARKER_TTL).await;
                    return Ok(FetchOutcome::Local);
                }
            }
            if let Some(marker) = cache.get(&key).await.ok().flatten() {
                // A previous run already settled this URI.
                if let Some("ok" | "fail") = marker.get("s").and_then(Value::as_str) {
                    return Ok(FetchOutcome::Local);
                }
            }
        }
        let domain = moderation::actor_domain(uri).unwrap_or_default();
        if crate::search::resolve::domain_suspended(&ctx.db, &domain).await? {
            let _ = cache
                .set(&key, &json!({"s": "fail"}), FAIL_MARKER_TTL)
                .await;
            fail_pending_boost_import(&ctx.db, uri).await;
            return Ok(FetchOutcome::Local);
        }
        // Only now does the job need the network: skip the fetch
        // while the domain's circuit is open (the local checks
        // above already ran).
        if let Some(open_domain) = moderation::actor_domain(uri) {
            if crate::jobs::remote_gate::circuit_open(
                &ctx.redis,
                &open_domain,
                crate::jobs::remote_gate::GateClass::Status,
            )
            .await
            {
                tracing::debug!(uri, domain = %open_domain, "remote circuit open — skipping status fetch");
                return Ok(FetchOutcome::Local);
            }
        }
        let fetched = match lookup::fetch_remote_object_detailed(ap, uri).await? {
            lookup::RemoteFetch::Gone | lookup::RemoteFetch::Deleted { .. } => {
                let _ = cache
                    .set(&key, &json!({"s": "fail"}), FAIL_MARKER_TTL)
                    .await;
                fail_pending_boost_import(&ctx.db, uri).await;
                return Ok(FetchOutcome::Remote);
            }
            // Transport-level failure or remote throttling — retry
            // through the queue's backoff budget. The "dead" marker
            // suppresses read-path re-enqueues (any marker blocks
            // `enqueue_status_fetch_deduped`) without tripping this
            // handler's `ok|fail` early-return, so the job's own
            // retries still run; after dead-letter the marker keeps
            // reads from spawning a fresh cycle for
            // [`FAIL_MARKER_TTL`].
            lookup::RemoteFetch::RateLimited | lookup::RemoteFetch::Failed => {
                let _ = cache
                    .set(&key, &json!({"s": "dead"}), FAIL_MARKER_TTL)
                    .await;
                return Ok(FetchOutcome::FetchFailed(crate::Error::Internal(format!(
                    "remote status fetch failed: {uri}"
                ))));
            }
            lookup::RemoteFetch::Doc(fetched) => fetched,
        };
        match crate::search::resolve::materialize_remote(&ctx.db, ap, &fetched.url, &fetched.doc)
            .await?
        {
            // The fetched doc's `id` can differ from the URI the
            // quoter stored (e.g. `quoteUrl` vs `id`), so back-fill
            // by the requested URI explicitly — the ingest-side CTE
            // only matches `object_id`.
            Some(crate::search::resolve::ResolvedHit::Status(id)) => {
                backfill_pending_quotes(&ctx.db, id, uri).await?;
                backfill_pending_pins(&ctx.db, id, uri).await?;
                let dispatcher = crate::jobs::Dispatcher::new(&ctx.redis, &ctx.config.jobs);
                if let Err(e) = crate::users::transfer::restore::backfill_pending_boosts(
                    &ctx.db,
                    &dispatcher,
                    id,
                    uri,
                )
                .await
                {
                    tracing::warn!(uri, error = %e, "pending boost drain failed");
                }
                // Refresh re-materializes an existing row, so the
                // ingest-side `is_new`/Update gate skipped the
                // preview enqueue — run it here or self-healed
                // statuses never get their card.
                if refresh {
                    if let Ok(Some(status)) = super::load(&ctx.db, id).await {
                        let media_ids: Vec<i64> = sqlx::query_scalar(
                            "SELECT id FROM media_attachments WHERE status_id = $1",
                        )
                        .bind(id)
                        .fetch_all(&ctx.db)
                        .await
                        .unwrap_or_default();
                        let pctx = super::PostContext::from_job(ctx, self.ap.clone());
                        super::preview::enqueue(&pctx, &status, &media_ids).await;
                    }
                }
                let _ = cache.set(&key, &json!({"s": "ok"}), OK_MARKER_TTL).await;
                Ok(FetchOutcome::Remote)
            }
            // Settled but never a status — an actor document, an
            // untrusted or rejected Note. The remote answered, so
            // this is a successful fetch for the circuit breaker.
            _ => {
                let _ = cache
                    .set(&key, &json!({"s": "fail"}), FAIL_MARKER_TTL)
                    .await;
                fail_pending_boost_import(&ctx.db, uri).await;
                Ok(FetchOutcome::Remote)
            }
        }
    }
}

/// Best-effort bookkeeping for parked import boosts whose target
/// fetch settled permanently — never fails the job over it.
async fn fail_pending_boost_import(db: &sqlx::PgPool, uri: &str) {
    if let Err(e) = crate::users::transfer::restore::fail_pending_boosts(db, uri).await {
        tracing::warn!(uri, error = %e, "pending boost fail-mark failed");
    }
}

/// Whether a freshly materialized remote status is a reply whose
/// parent isn't stored locally — the `ThreadPath` trigger shape.
fn reply_needs_path(status: &crate::posts::StatusRow) -> bool {
    !status.local && status.in_reply_to_id.is_none() && status.in_reply_to_uri.is_some()
}

/// The `ThreadPath` audience gate: the path job fires only when the
/// reply's author is followed by a local account or the reply
/// mentions one — stranger replies on public/federated surfaces stay
/// fully lazy (decision 3 of the thread-expansion plan).
async fn path_audience(core: &ApCore, status: &crate::posts::StatusRow) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM follows f \
                        JOIN accounts la ON la.id = f.account_id \
                        WHERE f.target_account_id = $1 AND la.domain IS NULL) \
         OR EXISTS (SELECT 1 FROM status_mentions sm \
                    JOIN accounts la ON la.id = sm.account_id \
                    WHERE sm.status_id = $2 AND la.domain IS NULL)",
    )
    .bind(status.account_id)
    .bind(status.id)
    .fetch_one(&core.db)
    .await
    .map_err(Into::into)
}

/// Per-author throttle for `ThreadPath` jobs — bounds fetch
/// amplification from a spammy followed account. `true` when the
/// author is over `remote_context.path_jobs_per_author_hour`.
async fn thread_path_throttled(core: &ApCore, author_account_id: i64) -> bool {
    let limit = core.config.remote_context.path_jobs_per_author_hour;
    let key = core.redis.key(&format!("thread-path:{author_account_id}"));
    let Ok(mut conn) = core.redis.conn().await else {
        return false;
    };
    let count: Option<u32> = redis::Script::new(
        "local c = redis.call('INCR', KEYS[1]) \
         if c == 1 then redis.call('EXPIRE', KEYS[1], ARGV[1]) end \
         return c",
    )
    .key(&key)
    .arg(3600u64)
    .invoke_async(&mut *conn)
    .await
    .ok();
    count.is_some_and(|c| c > limit)
}

/// Register this module's job handler.
pub(crate) fn register(registry: &mut crate::jobs::Registry, ap: Option<&ApContext>) {
    registry.register(
        JobKind::RemoteStatusFetch,
        RemoteStatusFetchJob::new(ap.cloned()),
    );
}
