//! Mastodon entity JSON — Status, ScheduledStatus, Poll and
//! MediaAttachment — plus the `yonder` extension block (raw `source`,
//! `content_type`, quote data) the PROMPT asks for.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use sqlx::Row;

use crate::{interactions, media, users::account as account_mapper, Result};

use super::{wire_visibility, PostContext, StatusRow, STATUS_COLS};

/// A `media_attachments` row.
#[derive(Debug)]
pub struct MediaRow {
    pub id: i64,
    pub account_id: i64,
    pub status_id: Option<i64>,
    pub kind: String,
    pub file_path: Option<String>,
    pub remote_url: Option<String>,
    pub preview_remote_url: Option<String>,
    pub content_type: Option<String>,
    pub file_size: Option<i64>,
    pub description: Option<String>,
    pub blurhash: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub focus_x: Option<f32>,
    pub focus_y: Option<f32>,
    pub processed: bool,
    /// `{mode}:{latex}` for renderer-generated formula images — lets
    /// the frontend style them and edits/Updates reuse the row.
    pub math_source: Option<String>,
}

fn media_from_row(r: &sqlx::postgres::PgRow) -> MediaRow {
    MediaRow {
        id: r.get("id"),
        account_id: r.get("account_id"),
        status_id: r.get("status_id"),
        kind: r.get("type"),
        file_path: r.get("file_path"),
        remote_url: r.get("remote_url"),
        preview_remote_url: r.get("preview_remote_url"),
        content_type: r.get("content_type"),
        file_size: r.get("file_size"),
        description: r.get("description"),
        blurhash: r.get("blurhash"),
        width: r.get("width"),
        height: r.get("height"),
        focus_x: r.get("focus_x"),
        focus_y: r.get("focus_y"),
        processed: r.get("processed"),
        math_source: r.get("math_source"),
    }
}

const MEDIA_COLS: &str = "id, account_id, status_id, type, file_path, remote_url, \
     preview_remote_url, content_type, \
     file_size, description, blurhash, width, height, focus_x, focus_y, processed, \
     math_source";

/// Load one media row by id.
pub async fn load_media(ctx: &PostContext, media_id: i64) -> Result<Option<MediaRow>> {
    let row = sqlx::query(&format!(
        "SELECT {MEDIA_COLS} FROM media_attachments WHERE id = $1"
    ))
    .bind(media_id)
    .fetch_optional(&ctx.db)
    .await?;
    Ok(row.as_ref().map(media_from_row))
}

/// Load every media row attached to a status.
pub async fn media_for_status(ctx: &PostContext, status_id: i64) -> Result<Vec<MediaRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {MEDIA_COLS} FROM media_attachments WHERE status_id = $1 ORDER BY id"
    ))
    .bind(status_id)
    .fetch_all(&ctx.db)
    .await?;
    Ok(rows.iter().map(media_from_row).collect())
}

/// Media rows reserved by a scheduled status.
pub async fn media_for_scheduled(ctx: &PostContext, scheduled_id: i64) -> Result<Vec<MediaRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {MEDIA_COLS} FROM media_attachments m \
         JOIN scheduled_status_media sm ON sm.media_attachment_id = m.id \
         WHERE sm.scheduled_status_id = $1 ORDER BY m.id"
    ))
    .bind(scheduled_id)
    .fetch_all(&ctx.db)
    .await?;
    Ok(rows.iter().map(media_from_row).collect())
}

/// The public URL for a stored attachment (local key or remote URL).
pub fn media_url(config: &crate::config::Config, base_url: &str, row: &MediaRow) -> Option<String> {
    let local = row
        .file_path
        .as_ref()
        .map(|k| media::public_url(config, base_url, k));
    // Remote attachment URLs are remote-controlled — only http(s)
    // values may be emitted (a `javascript:` media URL is a stored-XSS
    // sink for clients that link it).
    let remote = row
        .remote_url
        .as_deref()
        .and_then(crate::urls::safe_remote_url);
    // Remote-media caching on → the local copy wins; off → the remote
    // URL is served directly.
    if config.media.fetch_remote_media {
        local.or(remote)
    } else {
        remote.or(local)
    }
}

/// The Mastodon MediaAttachment entity: `url`/`preview_url` resolve
/// the stored key to a public URL; `meta` carries dimensions and the
/// `focus` point when set.
pub fn media_entity(config: &crate::config::Config, base_url: &str, row: &MediaRow) -> Value {
    let url = media_url(config, base_url, row);
    let mut meta = json!({});
    if let (Some(w), Some(h)) = (row.width, row.height) {
        meta["original"] = json!({
            "width": w,
            "height": h,
            "size": format!("{w}x{h}"),
            "aspect": w as f64 / h.max(1) as f64,
        });
    }
    if let (Some(x), Some(y)) = (row.focus_x, row.focus_y) {
        meta["focus"] = json!({ "x": x, "y": y });
    }
    // Poster art (remote `image`/`icon`/`preview`) is the real
    // `preview_url` when present — it's what powers cover art in
    // audio/video players; otherwise the attachment URL itself stands
    // in (images thumbnail themselves).
    json!({
        "id": row.id.to_string(),
        "type": row.kind,
        "url": url,
        // `preview_remote_url` is remote-controlled like `remote_url` —
        // unsafe values fall back to the attachment URL.
        "preview_url": row
            .preview_remote_url
            .as_deref()
            .and_then(crate::urls::safe_remote_url)
            .or_else(|| url.clone()),
        "remote_url": crate::urls::safe_opt_url_json(row.remote_url.as_deref()),
        "description": row.description,
        "blurhash": row.blurhash,
        "meta": meta,
        "yonder": {
            "content_type": row.content_type,
            "file_size": row.file_size,
            "processed": row.processed,
            "math_source": row.math_source,
        },
    })
}

/// The small group reference embedded in a status entity. This is a
/// navigation aid, not the full Account entity returned by the groups
/// API.
#[derive(Debug, Clone)]
struct GroupRef {
    id: i64,
    acct: String,
    display_name: String,
    url: String,
    is_local: bool,
    audience_scope: Option<String>,
}

impl GroupRef {
    fn entity(&self) -> Value {
        json!({
            "id": self.id.to_string(),
            "acct": self.acct,
            "display_name": self.display_name,
            // Remote rows carry remote-controlled profile URLs; apply
            // the same stored-XSS guard as the full Account entity.
            "url": crate::urls::safe_url_json(&self.url),
            "is_local": self.is_local,
            "audience_scope": self.audience_scope,
        })
    }
}

/// Everything [`StatusBatch::render`] needs, fetched once per page in
/// a few `try_join!` waves instead of ~8 sequential queries per row —
/// on a high-RTT database link the per-row lookups dominate request
/// latency (a 20-status page issued ~150 round-trips).
///
/// Maps are keyed by status id unless noted. One level of reblog/quote
/// originals is included (`originals`/`visible`), matching the depth
/// bound the old recursive render applied.
struct StatusBatch {
    /// Status authors (incl. originals' authors) by `accounts.id` —
    /// the `account::load` projection per id.
    accounts: HashMap<i64, account_mapper::AccountRow>,
    /// `moved` entity per author id.
    moved: HashMap<i64, Value>,
    /// Emoji map per author domain — present only for domains some
    /// rendered text could reference (the `EmojiMap::for_author_texts`
    /// short-circuit, applied once per domain).
    emoji_maps: HashMap<Option<String>, crate::emoji::render::EmojiMap>,
    empty_map: crate::emoji::render::EmojiMap,
    /// Non-tombstoned reblog/quote originals by status id.
    originals: HashMap<i64, StatusRow>,
    /// Ids of `originals` the viewer may see — `posts::can_see` batched.
    visible: HashSet<i64>,
    media: HashMap<i64, Vec<MediaRow>>,
    /// `mentions[]` entity values per status.
    mentions: HashMap<i64, Vec<Value>>,
    /// Tag names per status (entity shape needs `base_url` at render).
    tags: HashMap<i64, Vec<String>>,
    /// First `preview_cards` row per status, as the `card` entity.
    cards: HashMap<i64, Value>,
    /// Poll entity values by `polls.id`.
    polls: HashMap<i64, Value>,
    /// Pleroma reaction summary per status.
    reactions: HashMap<i64, Vec<Value>>,
    /// `(account_id, status_id)` pairs present in `status_pins`.
    pinned: HashSet<(i64, i64)>,
    /// status id → `(favourited, bookmarked, reblogged)` for the viewer.
    flags: HashMap<i64, (bool, bool, bool)>,
    /// Group reference per status (`yonder.group`). This includes
    /// author-claimed `audience` rows; vote eligibility below is
    /// restricted separately to verified rows.
    groups: HashMap<i64, GroupRef>,
    /// Thread root/subscription state per status (`yonder.thread`).
    threads: HashMap<i64, crate::groups::threads::EntityThreadState>,
    /// Threadiverse vote block per eligible status (`yonder.votes`).
    votes: HashMap<i64, Value>,
    /// status ids inside a conversation the viewer muted.
    muted: HashSet<i64>,
    /// Event side-table bundles by status id (`object_type = 'Event'`).
    events: HashMap<i64, crate::events::entity::EventBundle>,
    /// Source-collection annotations of subscription boosts, keyed by
    /// the boost status id and already filtered to what the viewer may
    /// see (`yonder.collections`).
    collections: HashMap<i64, Vec<Value>>,
    /// Local status ids the viewer may quote under the FEP-044f policy
    /// (drives `quote_approval.current_user`). Remote statuses are
    /// absent — their consent flow is the outbound `QuoteRequest`, so
    /// eligibility is unknown rather than guessed.
    quote_allowed: HashSet<i64>,
    /// Local status ids the viewer may reply to under the reply policy
    /// (drives `interaction_policy.can_reply`). Remote statuses are
    /// absent — their advertised policy is not parsed.
    reply_allowed: HashSet<i64>,
}

impl StatusBatch {
    async fn load(ctx: &PostContext, rows: &[StatusRow], viewer: Option<i64>) -> Result<Self> {
        use sqlx::postgres::PgRow;
        let db = &ctx.db;
        let base_url = ctx.base_url();
        let to_err = |e: sqlx::Error| crate::Error::from(e);

        // Reblog/quote originals render one level deep — load them up
        // front. Children are fetched over rows ∪ referenced ids;
        // missing or tombstoned originals simply produce no rows.
        let mut nested_ids = Vec::new();
        for s in rows {
            if let Some(id) = s.reblog_of_id {
                nested_ids.push(id);
            }
            if let Some(id) = s.quote_of_id {
                nested_ids.push(id);
            }
        }
        nested_ids.sort_unstable();
        nested_ids.dedup();
        let mut all_ids: Vec<i64> = rows.iter().map(|s| s.id).collect();
        all_ids.extend_from_slice(&nested_ids);
        all_ids.sort_unstable();
        all_ids.dedup();

        // ── Wave 1: everything keyed only by status ids / viewer ──
        let originals_f = async {
            if nested_ids.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query(&format!(
                "SELECT {STATUS_COLS} FROM statuses WHERE id = ANY($1) AND NOT tombstone"
            ))
            .bind(&nested_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let media_f = async {
            sqlx::query(&format!(
                "SELECT {MEDIA_COLS} FROM media_attachments \
                 WHERE status_id = ANY($1) ORDER BY status_id, id"
            ))
            .bind(&all_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let mentions_f = async {
            sqlx::query(
                "SELECT sm.status_id, a.id, a.username, a.domain, a.url, a.actor_id \
                 FROM status_mentions sm JOIN accounts a ON a.id = sm.account_id \
                 WHERE sm.status_id = ANY($1) ORDER BY sm.status_id, a.id",
            )
            .bind(&all_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let tags_f = async {
            sqlx::query_as::<_, (i64, String)>(
                "SELECT st.status_id, t.name FROM status_tags st JOIN tags t ON t.id = st.tag_id \
                 WHERE st.status_id = ANY($1) ORDER BY st.status_id, t.name",
            )
            .bind(&all_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let cards_f = async {
            sqlx::query(
                "SELECT status_id, url, title, description, image_path, author_name, author_url, \
                        provider_name, provider_url, embed_url, embed_width, embed_height \
                 FROM preview_cards \
                 WHERE status_id = ANY($1) ORDER BY status_id, id",
            )
            .bind(&all_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let reactions_f = async {
            sqlx::query_as::<_, (i64, String, Option<i64>, i64, Option<bool>)>(
                "SELECT status_id, emoji, custom_emoji_id, count(*)::bigint, \
                        CASE WHEN $2::bigint IS NULL THEN NULL \
                             ELSE bool_or(account_id = $2) END AS me \
                 FROM emoji_reactions WHERE status_id = ANY($1) \
                 GROUP BY status_id, emoji, custom_emoji_id \
                 ORDER BY status_id, min(created_at)",
            )
            .bind(&all_ids)
            .bind(viewer)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let faved_f = async {
            match viewer {
                Some(v) => sqlx::query_scalar::<_, i64>(
                    "SELECT status_id FROM favourites \
                     WHERE account_id = $1 AND status_id = ANY($2)",
                )
                .bind(v)
                .bind(&all_ids)
                .fetch_all(db)
                .await
                .map_err(to_err),
                None => Ok(Vec::new()),
            }
        };
        let marked_f = async {
            match viewer {
                Some(v) => sqlx::query_scalar::<_, i64>(
                    "SELECT status_id FROM bookmarks \
                     WHERE account_id = $1 AND status_id = ANY($2)",
                )
                .bind(v)
                .bind(&all_ids)
                .fetch_all(db)
                .await
                .map_err(to_err),
                None => Ok(Vec::new()),
            }
        };
        let boosted_f = async {
            match viewer {
                Some(v) => sqlx::query_scalar::<_, i64>(
                    "SELECT reblog_of_id FROM statuses WHERE account_id = $1 \
                     AND reblog_of_id = ANY($2) AND NOT tombstone",
                )
                .bind(v)
                .bind(&all_ids)
                .fetch_all(db)
                .await
                .map_err(to_err),
                None => Ok(Vec::new()),
            }
        };
        let (
            orig_rows,
            media_rows,
            mention_rows,
            tag_rows,
            card_rows,
            reaction_rows,
            faved,
            marked,
            boosted,
        ) = tokio::try_join!(
            originals_f,
            media_f,
            mentions_f,
            tags_f,
            cards_f,
            reactions_f,
            faved_f,
            marked_f,
            boosted_f
        )?;

        let originals: HashMap<i64, StatusRow> = orig_rows
            .iter()
            .map(|r: &PgRow| {
                let s = super::row_to_status(r);
                (s.id, s)
            })
            .collect();
        // A boost's inner status may itself carry a quote — its target
        // renders inside the reblog card (the one place a second-hop
        // original is reachable), so those rows and their per-status
        // projection join the batch too. Bounded at this one extra hop:
        // a quote inside a quote never renders.
        let grand_ids: Vec<i64> = originals
            .values()
            .filter_map(|o| o.quote_of_id)
            .filter(|id| !originals.contains_key(id) && !all_ids.contains(id))
            .collect();
        let mut originals = originals;
        let (
            mut media_rows,
            mut mention_rows,
            mut tag_rows,
            mut card_rows,
            mut reaction_rows,
            mut faved,
            mut marked,
            mut boosted,
        ) = (
            media_rows,
            mention_rows,
            tag_rows,
            card_rows,
            reaction_rows,
            faved,
            marked,
            boosted,
        );
        if !grand_ids.is_empty() {
            let grand_statuses_f = async {
                sqlx::query(&format!(
                    "SELECT {STATUS_COLS} FROM statuses WHERE id = ANY($1) AND NOT tombstone"
                ))
                .bind(&grand_ids)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_media_f = async {
                sqlx::query(&format!(
                    "SELECT {MEDIA_COLS} FROM media_attachments \
                     WHERE status_id = ANY($1) ORDER BY status_id, id"
                ))
                .bind(&grand_ids)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_mentions_f = async {
                sqlx::query(
                    "SELECT sm.status_id, a.id, a.username, a.domain, a.url, a.actor_id \
                     FROM status_mentions sm JOIN accounts a ON a.id = sm.account_id \
                     WHERE sm.status_id = ANY($1) ORDER BY sm.status_id, a.id",
                )
                .bind(&grand_ids)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_tags_f = async {
                sqlx::query_as::<_, (i64, String)>(
                    "SELECT st.status_id, t.name FROM status_tags st JOIN tags t ON t.id = st.tag_id \
                     WHERE st.status_id = ANY($1) ORDER BY st.status_id, t.name",
                )
                .bind(&grand_ids)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_cards_f = async {
                sqlx::query(
                    "SELECT status_id, url, title, description, image_path, author_name, author_url, \
                            provider_name, provider_url, embed_url, embed_width, embed_height \
                     FROM preview_cards \
                     WHERE status_id = ANY($1) ORDER BY status_id, id",
                )
                .bind(&grand_ids)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_reactions_f = async {
                sqlx::query_as::<_, (i64, String, Option<i64>, i64, Option<bool>)>(
                    "SELECT status_id, emoji, custom_emoji_id, count(*)::bigint, \
                            CASE WHEN $2::bigint IS NULL THEN NULL \
                                 ELSE bool_or(account_id = $2) END AS me \
                     FROM emoji_reactions WHERE status_id = ANY($1) \
                     GROUP BY status_id, emoji, custom_emoji_id \
                     ORDER BY status_id, min(created_at)",
                )
                .bind(&grand_ids)
                .bind(viewer)
                .fetch_all(db)
                .await
                .map_err(to_err)
            };
            let grand_faved_f = async {
                match viewer {
                    Some(v) => sqlx::query_scalar::<_, i64>(
                        "SELECT status_id FROM favourites \
                         WHERE account_id = $1 AND status_id = ANY($2)",
                    )
                    .bind(v)
                    .bind(&grand_ids)
                    .fetch_all(db)
                    .await
                    .map_err(to_err),
                    None => Ok(Vec::new()),
                }
            };
            let grand_marked_f = async {
                match viewer {
                    Some(v) => sqlx::query_scalar::<_, i64>(
                        "SELECT status_id FROM bookmarks \
                         WHERE account_id = $1 AND status_id = ANY($2)",
                    )
                    .bind(v)
                    .bind(&grand_ids)
                    .fetch_all(db)
                    .await
                    .map_err(to_err),
                    None => Ok(Vec::new()),
                }
            };
            let grand_boosted_f = async {
                match viewer {
                    Some(v) => sqlx::query_scalar::<_, i64>(
                        "SELECT reblog_of_id FROM statuses WHERE account_id = $1 \
                         AND reblog_of_id = ANY($2) AND NOT tombstone",
                    )
                    .bind(v)
                    .bind(&grand_ids)
                    .fetch_all(db)
                    .await
                    .map_err(to_err),
                    None => Ok(Vec::new()),
                }
            };
            let (
                grand_statuses,
                g_media,
                g_mentions,
                g_tags,
                g_cards,
                g_reactions,
                g_faved,
                g_marked,
                g_boosted,
            ) = tokio::try_join!(
                grand_statuses_f,
                grand_media_f,
                grand_mentions_f,
                grand_tags_f,
                grand_cards_f,
                grand_reactions_f,
                grand_faved_f,
                grand_marked_f,
                grand_boosted_f
            )?;
            for r in &grand_statuses {
                let s = super::row_to_status(r);
                originals.insert(s.id, s);
            }
            media_rows.extend(g_media);
            mention_rows.extend(g_mentions);
            tag_rows.extend(g_tags);
            card_rows.extend(g_cards);
            reaction_rows.extend(g_reactions);
            faved.extend(g_faved);
            marked.extend(g_marked);
            boosted.extend(g_boosted);
            all_ids.extend(grand_ids);
        }
        all_ids.sort_unstable();
        all_ids.dedup();

        let downvoted: HashSet<i64> = match viewer {
            Some(v) => sqlx::query_scalar::<_, i64>(
                "SELECT status_id FROM downvotes WHERE account_id=$1 AND status_id=ANY($2)",
            )
            .bind(v)
            .bind(&all_ids)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect(),
            None => HashSet::new(),
        };
        // One deterministic group association per status. The raw actor
        // document supplies Lemmy's policy extension when the cache has
        // not been populated yet; rendering never writes that cache.
        let group_rows = sqlx::query(
            "SELECT sg.status_id, sg.group_id, sg.source, sg.audience_scope, a.username, a.domain, a.actor_id, a.url, \
                     a.display_name, a.actor_data, \
                     g.downvote_policy AS local_policy, \
                     rgs.downvote_policy AS cached_policy \
              FROM status_groups sg \
              JOIN accounts a ON a.id=sg.group_id \
              LEFT JOIN groups g ON g.account_id=a.id \
              LEFT JOIN remote_group_settings rgs ON rgs.account_id=a.id \
              WHERE sg.status_id=ANY($1) \
                AND a.actor_type='Group' AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
              ORDER BY sg.status_id, sg.group_id",
        )
        .bind(&all_ids)
        .fetch_all(db)
        .await?;
        let mut group_ids: Vec<i64> = group_rows
            .iter()
            .map(|r| r.get::<i64, _>("group_id"))
            .collect();
        group_ids.sort_unstable();
        group_ids.dedup();
        let subscribed_groups: HashSet<i64> = match (viewer, group_ids.is_empty()) {
            (Some(v), false) => sqlx::query_scalar::<_, i64>(
                "SELECT target_account_id FROM follows \
                 WHERE account_id=$1 AND target_account_id=ANY($2)",
            )
            .bind(v)
            .bind(&group_ids)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect(),
            _ => HashSet::new(),
        };
        let favourited: HashSet<i64> = faved.iter().copied().collect();
        let mut groups = HashMap::new();
        let mut votes = HashMap::new();
        let mut seen_vote_statuses = HashSet::new();
        let status_lookup = |id: i64| -> Option<&StatusRow> {
            rows.iter()
                .find(|s| s.id == id)
                .or_else(|| originals.get(&id))
        };
        for row in &group_rows {
            let status_id: i64 = row.get("status_id");
            let username: String = row.get("username");
            let domain: Option<String> = row.get("domain");
            let actor_id: String = row.get("actor_id");
            let is_local = domain.is_none();
            groups.insert(
                status_id,
                GroupRef {
                    id: row.get("group_id"),
                    acct: domain
                        .as_ref()
                        .map(|domain| format!("{username}@{domain}"))
                        .unwrap_or_else(|| username.clone()),
                    display_name: row
                        .get::<Option<String>, _>("display_name")
                        .unwrap_or_else(|| username.clone()),
                    url: row.get::<Option<String>, _>("url").unwrap_or(actor_id),
                    is_local,
                    audience_scope: row.get("audience_scope"),
                },
            );
            if !matches!(
                row.get::<String, _>("source").as_str(),
                "local" | "announce"
            ) {
                continue;
            }
            if !seen_vote_statuses.insert(status_id) {
                continue;
            }
            let Some(status) = status_lookup(status_id) else {
                continue;
            };
            let group_id: i64 = row.get("group_id");
            let local = is_local;
            let comment = status.in_reply_to_id.is_some();
            let policy = if local {
                row.get::<Option<String>, _>("local_policy")
                    .as_deref()
                    .and_then(crate::interactions::vote::normalize_policy)
                    .unwrap_or("all")
                    .to_string()
            } else {
                crate::interactions::vote::remote_downvote_policy(
                    &row.get::<Value, _>("actor_data"),
                    comment,
                    row.get::<Option<String>, _>("cached_policy").as_deref(),
                )
            };
            if !crate::interactions::vote::downvote_allowed(
                &policy,
                local,
                subscribed_groups.contains(&group_id),
            ) {
                continue;
            }
            let remote_up = status
                .remote_counts_fetched_at
                .and(status.remote_likes_count)
                .unwrap_or(0);
            let remote_down = status
                .remote_counts_fetched_at
                .and(status.remote_downvotes_count)
                .unwrap_or(0);
            let up = i64::from(status.favourites_count.max(remote_up));
            let down = i64::from(status.downvotes_count.max(remote_down));
            let my_vote = if downvoted.contains(&status_id) {
                -1
            } else if favourited.contains(&status_id) {
                1
            } else {
                0
            };
            votes.insert(
                status_id,
                json!({
                    "up": up,
                    "down": down,
                    "score": up - down,
                    "my_vote": my_vote,
                }),
            );
        }

        // Thread roots are resolved once for the whole render set. The
        // helper then uses the same walk's ancestor keys for the single
        // subscription lookup, so orphan subscription keys keep working
        // without a per-status chain query.
        let threads = crate::groups::threads::entity_states_for(
            db,
            viewer,
            &all_ids,
            ctx.config.remote_context.path_max,
        )
        .await?;

        // ── Wave 2: inputs that depend on the originals ──
        let mut author_ids: Vec<i64> = rows
            .iter()
            .map(|s| s.account_id)
            .chain(originals.values().map(|s| s.account_id))
            .collect();
        author_ids.sort_unstable();
        author_ids.dedup();

        // The pin check is the exact (author, status) pair — a loose
        // `account_id = ANY` could cross-attribute a pin between two
        // rendered authors, so pairs are filtered client-side.
        let pair_set: HashSet<(i64, i64)> = rows
            .iter()
            .chain(originals.values())
            .map(|s| (s.account_id, s.id))
            .collect();
        let accounts_f = account_mapper::load_many_incl_suspended(db, &author_ids);
        let pins_f = async {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT account_id, status_id FROM status_pins WHERE status_id = ANY($1)",
            )
            .bind(&all_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let mut poll_ids: Vec<i64> = rows
            .iter()
            .chain(originals.values())
            .filter_map(|s| s.poll_id)
            .collect();
        poll_ids.sort_unstable();
        poll_ids.dedup();
        let polls_f = async {
            if poll_ids.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query(
                "SELECT id, expires_at, multiple, hide_totals, created_at \
                 FROM polls WHERE id = ANY($1)",
            )
            .bind(&poll_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let options_f = async {
            if poll_ids.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query_as::<_, (i64, i32, String, i32)>(
                "SELECT poll_id, idx, title, votes_count FROM poll_options \
                 WHERE poll_id = ANY($1) ORDER BY poll_id, idx",
            )
            .bind(&poll_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let voters_f = async {
            if poll_ids.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT poll_id, count(DISTINCT account_id)::bigint FROM poll_votes \
                 WHERE poll_id = ANY($1) GROUP BY poll_id",
            )
            .bind(&poll_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let mut event_ids: Vec<i64> = rows
            .iter()
            .chain(originals.values())
            .filter(|s| super::is_event(s))
            .map(|s| s.id)
            .collect();
        event_ids.sort_unstable();
        event_ids.dedup();
        let events_f = crate::events::entity::load_many(db, &event_ids, viewer);
        let own_f = async {
            match (viewer, poll_ids.is_empty()) {
                (Some(v), false) => sqlx::query_as::<_, (i64, i32)>(
                    "SELECT poll_id, option_idx FROM poll_votes \
                     WHERE poll_id = ANY($1) AND account_id = $2 \
                     ORDER BY poll_id, option_idx",
                )
                .bind(&poll_ids)
                .bind(v)
                .fetch_all(db)
                .await
                .map_err(to_err),
                _ => Ok(Vec::new()),
            }
        };
        // Embedded originals use the shared batched access predicate —
        // hand-rolled author-follow checks here would reintroduce the
        // group-audience widening the shared gate exists to prevent.
        let original_rows: Vec<StatusRow> = originals.values().cloned().collect();
        let original_visibility_f = super::visible_ids(db, &original_rows, viewer);
        // Conversation mutes: one recursive root-resolution over every
        // rendered id, intersected with the viewer's muted roots.
        let mutes_f = interactions::mutes::muted_status_ids(db, viewer, &all_ids);
        let (
            author_rows,
            pin_rows,
            poll_rows,
            option_rows,
            voter_rows,
            own_rows,
            events,
            visible,
            muted,
        ) = tokio::try_join!(
            accounts_f,
            pins_f,
            polls_f,
            options_f,
            voters_f,
            own_f,
            events_f,
            original_visibility_f,
            mutes_f
        )?;

        let accounts: HashMap<i64, account_mapper::AccountRow> =
            author_rows.into_iter().map(|a| (a.id, a)).collect();

        // Section 12 participant-view refresh: a viewer with a
        // participation row on a remote event whose `events` row is
        // older than `remote_refresh_after_minutes` kicks a background
        // re-fetch. `EventRemoteRefresh` re-checks staleness at run
        // time and the remote queue dedupes in-flight fetches, so a
        // burst of views collapses to one fetch.
        {
            let stale_after = chrono::Duration::minutes(i64::from(
                ctx.config.events.remote_refresh_after_minutes,
            ));
            let cutoff = chrono::Utc::now() - stale_after;
            let remote_ids: HashSet<i64> = rows
                .iter()
                .chain(originals.values())
                .filter(|s| !s.local)
                .map(|s| s.id)
                .collect();
            let mut refresh_ids = Vec::new();
            for (status_id, bundle) in &events {
                if bundle.participation.is_none() || bundle.row.updated_at > cutoff {
                    continue;
                }
                if !remote_ids.contains(status_id) {
                    continue;
                }
                refresh_ids.push(*status_id);
            }
            for status_id in refresh_ids {
                if let Err(e) = ctx
                    .dispatcher
                    .enqueue(
                        crate::jobs::JobKind::EventRemoteRefresh,
                        serde_json::json!({"status_id": status_id}),
                    )
                    .await
                {
                    tracing::debug!(status_id, error = %e, "event refresh enqueue failed");
                }
            }
        }

        let pinned: HashSet<(i64, i64)> = pin_rows
            .into_iter()
            .filter(|p| pair_set.contains(p))
            .collect();

        // `polls::entity` semantics in batch: a referenced poll row
        // that vanished is a hard error, same as the single-status path.
        if poll_rows.len() != poll_ids.len() {
            return Err(crate::Error::NotFound("poll".into()));
        }
        let mut options_by_poll: HashMap<i64, Vec<(i32, String, i32)>> = HashMap::new();
        for (pid, idx, title, votes_count) in option_rows {
            options_by_poll
                .entry(pid)
                .or_default()
                .push((idx, title, votes_count));
        }
        let voters_by_poll: HashMap<i64, i64> = voter_rows.into_iter().collect();
        let mut own_by_poll: HashMap<i64, Vec<i32>> = HashMap::new();
        for (pid, idx) in own_rows {
            own_by_poll.entry(pid).or_default().push(idx);
        }
        let mut polls = HashMap::with_capacity(poll_rows.len());
        for pr in &poll_rows {
            let pid: i64 = pr.get("id");
            let expires_at: Option<chrono::DateTime<chrono::Utc>> = pr.get("expires_at");
            let expired = expires_at.is_some_and(|e| e <= chrono::Utc::now());
            let hide_totals: bool = pr.get("hide_totals");
            let show_totals = !hide_totals || expired;
            let own_votes = own_by_poll.remove(&pid).unwrap_or_default();
            let options = options_by_poll.remove(&pid).unwrap_or_default();
            // `votes_count` is the sum of the option tallies — for
            // remote polls they carry the origin's `replies.totalItems`
            // (plus local votes); `poll_votes` rows exist only for
            // local ballots, so counting them would report 0. The
            // locally-known voter count only surfaces on `multiple`
            // polls (`voters_count` is null otherwise, like Mastodon).
            let multiple: bool = pr.get("multiple");
            let votes_count: i64 = options.iter().map(|(_, _, v)| *v as i64).sum();
            polls.insert(
                pid,
                json!({
                    "id": pid.to_string(),
                    "expires_at": expires_at.map(|e| e.to_rfc3339()),
                    "expired": expired,
                    "multiple": multiple,
                    "votes_count": votes_count,
                    "voters_count": if multiple {
                        Value::from(voters_by_poll.get(&pid).copied().unwrap_or(0))
                    } else {
                        Value::Null
                    },
                    "voted": !own_votes.is_empty(),
                    "own_votes": own_votes,
                    "options": options.iter().map(|(_, title, votes_count)| json!({
                        "title": title,
                        "votes_count": if show_totals { Value::from(*votes_count) } else { Value::Null },
                    })).collect::<Vec<_>>(),
                }),
            );
        }

        let mut flags: HashMap<i64, (bool, bool, bool)> = HashMap::new();
        for id in faved {
            flags.entry(id).or_default().0 = true;
        }
        for id in marked {
            flags.entry(id).or_default().1 = true;
        }
        for id in boosted {
            flags.entry(id).or_default().2 = true;
        }

        // ── Wave 3: moved targets + reaction emoji URLs ──
        let mut moved_ids: Vec<i64> = accounts
            .values()
            .filter_map(|a| a.moved_to_account_id)
            .collect();
        moved_ids.sort_unstable();
        moved_ids.dedup();
        let mut custom_emoji_ids: Vec<i64> = reaction_rows
            .iter()
            .filter_map(|(_, _, ce, _, _)| *ce)
            .collect();
        custom_emoji_ids.sort_unstable();
        custom_emoji_ids.dedup();
        let moved_f = async {
            if moved_ids.is_empty() {
                return Ok(Vec::new());
            }
            match account_mapper::load_many_incl_suspended(db, &moved_ids).await {
                Ok(v) => Ok(v),
                // `moved_account_json` degrades to `moved: null` on any
                // failure — keep that contract for the whole page.
                Err(e) => {
                    tracing::warn!(error = %e, "moved-account batch load failed");
                    Ok(Vec::new())
                }
            }
        };
        let ce_f = async {
            if custom_emoji_ids.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query_as::<_, (i64, Option<String>, Option<String>)>(
                "SELECT id, remote_url, image_path FROM custom_emojis WHERE id = ANY($1)",
            )
            .bind(&custom_emoji_ids)
            .fetch_all(db)
            .await
            .map_err(to_err)
        };
        let (moved_rows, ce_rows) = tokio::try_join!(moved_f, ce_f)?;
        let moved_targets: HashMap<i64, account_mapper::AccountRow> =
            moved_rows.into_iter().map(|a| (a.id, a)).collect();
        let ce_urls: HashMap<i64, (Option<String>, Option<String>)> = ce_rows
            .into_iter()
            .map(|(id, remote_url, image_path)| (id, (remote_url, image_path)))
            .collect();

        // ── Wave 4: emoji maps per needed author domain ──
        let mut needed: HashSet<Option<String>> = HashSet::new();
        for s in rows.iter().chain(originals.values()) {
            let Some(author) = accounts.get(&s.account_id) else {
                continue;
            };
            let mut texts: Vec<&str> = vec![
                s.content.as_str(),
                s.spoiler_text.as_deref().unwrap_or_default(),
            ];
            texts.extend(account_mapper::emoji_texts(author));
            if texts
                .iter()
                .any(|t| crate::emoji::render::has_shortcode_candidate(t))
            {
                needed.insert(author.domain.clone());
            }
        }
        for target in moved_targets.values() {
            if account_mapper::emoji_texts(target)
                .iter()
                .any(|t| crate::emoji::render::has_shortcode_candidate(t))
            {
                needed.insert(target.domain.clone());
            }
        }
        let mut emoji_maps = HashMap::with_capacity(needed.len());
        for domain in needed {
            emoji_maps.insert(
                domain.clone(),
                crate::emoji::render::EmojiMap::for_author(
                    db,
                    &ctx.config,
                    &base_url,
                    domain.as_deref(),
                )
                .await?,
            );
        }

        // `moved` entities render after the maps — the target's account
        // gets the same one-level emoji pass `moved_account_json` runs.
        let empty_map = crate::emoji::render::EmojiMap::empty();
        let mut moved = HashMap::new();
        for (aid, account) in &accounts {
            let Some(target) = account
                .moved_to_account_id
                .and_then(|id| moved_targets.get(&id))
            else {
                continue;
            };
            let mut entity = account_mapper::to_account(target, &base_url, &ctx.config);
            let texts = account_mapper::emoji_texts(target);
            let map = if texts
                .iter()
                .any(|t| crate::emoji::render::has_shortcode_candidate(t))
            {
                emoji_maps.get(&target.domain).unwrap_or(&empty_map)
            } else {
                &empty_map
            };
            crate::emoji::render::apply_account_with_map(&mut entity, map);
            moved.insert(*aid, entity);
        }

        // Remaining maps — pure grouping work, no more I/O.
        let mut media: HashMap<i64, Vec<MediaRow>> = HashMap::new();
        for r in &media_rows {
            if let Some(sid) = r.get::<Option<i64>, _>("status_id") {
                media.entry(sid).or_default().push(media_from_row(r));
            }
        }
        let mut mentions: HashMap<i64, Vec<Value>> = HashMap::new();
        for r in &mention_rows {
            let username: String = r.get("username");
            let domain: Option<String> = r.get("domain");
            let url: Option<String> = r.get("url");
            let actor_id: String = r.get("actor_id");
            mentions
                .entry(r.get::<i64, _>("status_id"))
                .or_default()
                .push(json!({
                    "id": r.get::<i64, _>("id").to_string(),
                    "username": username,
                    "acct": match &domain {
                        Some(d) => format!("{username}@{d}"),
                        None => username.clone(),
                    },
                    "url": crate::urls::safe_url_json(
                        &url.filter(|u| !u.is_empty()).unwrap_or(actor_id),
                    ),
                }));
        }
        let mut tags: HashMap<i64, Vec<String>> = HashMap::new();
        for (sid, name) in tag_rows {
            tags.entry(sid).or_default().push(name);
        }
        // Rows arrive ordered — first `preview_cards` row per status wins.
        let mut cards: HashMap<i64, Value> = HashMap::new();
        for r in &card_rows {
            let image: Option<String> = r.get("image_path");
            cards
                .entry(r.get::<i64, _>("status_id"))
                .or_insert_with(|| {
                    // Card URLs are remote-controlled — only http(s)
                    // values are emitted (unsafe → empty, which every
                    // client already treats as "no link"). `embed_url`
                    // additionally feeds the synthesized iframe `html`,
                    // so it must be safe before interpolation.
                    let card_url = crate::urls::safe_remote_url(&r.get::<String, _>("url"))
                        .unwrap_or_default();
                    let author_url =
                        crate::urls::safe_remote_url(&r.get::<String, _>("author_url"))
                            .unwrap_or_default();
                    let provider_url =
                        crate::urls::safe_remote_url(&r.get::<String, _>("provider_url"))
                            .unwrap_or_default();
                    let embed_url = crate::urls::safe_remote_url(&r.get::<String, _>("embed_url"))
                        .unwrap_or_default();
                    let embed_width: i32 = r.get("embed_width");
                    let embed_height: i32 = r.get("embed_height");
                    let video = !embed_url.is_empty();
                    // `html` mirrors Mastodon's card entity — clients
                    // that embed cards render it verbatim. We
                    // synthesize the iframe from the stored URL (an
                    // `http(s)` `twitter:player`/`og:video` target);
                    // quotes/angle brackets can't appear in a parsed
                    // Url, so attribute interpolation is safe.
                    let html = if video {
                        format!(
                            "<iframe src=\"{embed_url}\" width=\"{embed_width}\" \
                             height=\"{embed_height}\" allowfullscreen \
                             sandbox=\"allow-scripts allow-same-origin allow-presentation \
                             allow-popups allow-popups-to-escape-sandbox\"></iframe>"
                        )
                    } else {
                        String::new()
                    };
                    json!({
                        "url": card_url,
                        "title": r.get::<String, _>("title"),
                        "description": r.get::<String, _>("description"),
                        "type": if video { "video" } else { "link" },
                        "html": html,
                        "embed_url": embed_url,
                        "width": embed_width,
                        "height": embed_height,
                        "author_name": r.get::<String, _>("author_name"),
                        "author_url": author_url,
                        "provider_name": r.get::<String, _>("provider_name"),
                        "provider_url": provider_url,
                        "image": image.map(|k| media::public_url(&ctx.config, &base_url, &k)),
                        "blurhash": Value::Null,
                    })
                });
        }
        let mut reactions: HashMap<i64, Vec<Value>> = HashMap::new();
        for (sid, emoji, custom_emoji_id, count, me) in reaction_rows {
            let mut entry = json!({
                "name": emoji,
                "count": count,
                "me": me.unwrap_or(false),
            });
            if let Some(ce) = custom_emoji_id {
                if let Some((remote_url, image_path)) = ce_urls.get(&ce) {
                    entry["url"] = remote_url
                        .clone()
                        .filter(|u| !u.is_empty())
                        .or_else(|| {
                            image_path
                                .clone()
                                .map(|k| crate::media::public_url(&ctx.config, &base_url, &k))
                        })
                        .map(Value::String)
                        .unwrap_or(Value::Null);
                }
            }
            reactions.entry(sid).or_default().push(entry);
        }

        // Source collections of subscription boosts. Refs only exist
        // on boost rows; the viewer filter mirrors the collection
        // access rule. Local and remote collections both go through
        // `access::can_view` with batched owner/subscriber facts.
        let mut collections: HashMap<i64, Vec<Value>> = HashMap::new();
        {
            let ref_rows = sqlx::query(
                r#"SELECT scr.status_id, scr.collection_id, scr.remote_collection_id,
                        c.title AS local_title, c.visibility, c.account_id,
                        rc.title AS remote_title, rc.uri, rc.visibility_hint,
                        rc.owner_account_id AS remote_owner_account_id
                 FROM status_collection_refs scr
                 LEFT JOIN collections c ON c.id = scr.collection_id
                 LEFT JOIN remote_collections rc ON rc.id = scr.remote_collection_id
                 WHERE scr.status_id = ANY($1)
                 ORDER BY scr.status_id, scr.created_at"#,
            )
            .bind(&all_ids)
            .fetch_all(db)
            .await?;
            if !ref_rows.is_empty() {
                let mut owner_ids: Vec<i64> = ref_rows
                    .iter()
                    .filter_map(|r| {
                        r.get::<Option<i64>, _>("account_id")
                            .or_else(|| r.get::<Option<i64>, _>("remote_owner_account_id"))
                    })
                    .collect();
                owner_ids.sort_unstable();
                owner_ids.dedup();
                let mut collection_ids: Vec<i64> = ref_rows
                    .iter()
                    .filter_map(|r| r.get::<Option<i64>, _>("collection_id"))
                    .collect();
                collection_ids.sort_unstable();
                collection_ids.dedup();
                let viewer_is_local = match viewer {
                    Some(v) => {
                        sqlx::query_scalar::<_, bool>(
                            "SELECT domain IS NULL FROM accounts WHERE id = $1",
                        )
                        .bind(v)
                        .fetch_one(db)
                        .await?
                    }
                    None => false,
                };
                let followed_owners: HashSet<i64> = match (viewer, owner_ids.is_empty()) {
                    (Some(v), false) => sqlx::query_scalar::<_, i64>(
                        r#"SELECT target_account_id FROM follows
                         WHERE account_id = $1 AND target_account_id = ANY($2)"#,
                    )
                    .bind(v)
                    .bind(&owner_ids)
                    .fetch_all(db)
                    .await?
                    .into_iter()
                    .collect(),
                    _ => HashSet::new(),
                };
                let mut blocked_owners: HashSet<i64> = if owner_ids.is_empty() {
                    HashSet::new()
                } else {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT id FROM accounts \
                         WHERE id = ANY($1) \
                           AND (suspended_at IS NOT NULL OR deleted_at IS NOT NULL)",
                    )
                    .bind(&owner_ids)
                    .fetch_all(db)
                    .await?
                    .into_iter()
                    .collect()
                };
                if let (Some(v), false) = (viewer, owner_ids.is_empty()) {
                    blocked_owners.extend(
                        sqlx::query_scalar::<_, i64>(
                            r#"SELECT owner_id FROM (
                             SELECT target_account_id AS owner_id FROM blocks
                             WHERE account_id = $1 AND target_account_id = ANY($2)
                             UNION
                             SELECT account_id AS owner_id FROM blocks
                             WHERE target_account_id = $1 AND account_id = ANY($2)
                             ) blocked"#,
                        )
                        .bind(v)
                        .bind(&owner_ids)
                        .fetch_all(db)
                        .await?,
                    );
                }
                let tier_a: HashSet<i64> = match (viewer, collection_ids.is_empty()) {
                    (Some(v), false) => sqlx::query_scalar::<_, i64>(
                        r#"SELECT collection_id FROM collection_follows
                         WHERE account_id = $1 AND transport = 'yonder'
                           AND accepted_at IS NOT NULL AND collection_id = ANY($2)"#,
                    )
                    .bind(v)
                    .bind(&collection_ids)
                    .fetch_all(db)
                    .await?
                    .into_iter()
                    .collect(),
                    _ => HashSet::new(),
                };
                let mut remote_collection_ids: Vec<i64> = ref_rows
                    .iter()
                    .filter_map(|r| r.get::<Option<i64>, _>("remote_collection_id"))
                    .collect();
                remote_collection_ids.sort_unstable();
                remote_collection_ids.dedup();
                let remote_tier_a: HashSet<i64> = match (viewer, remote_collection_ids.is_empty()) {
                    (Some(v), false) => sqlx::query_scalar::<_, i64>(
                        r#"SELECT remote_collection_id FROM collection_follows
                         WHERE account_id = $1 AND transport = 'yonder'
                           AND accepted_at IS NOT NULL AND remote_collection_id = ANY($2)"#,
                    )
                    .bind(v)
                    .bind(&remote_collection_ids)
                    .fetch_all(db)
                    .await?
                    .into_iter()
                    .collect(),
                    _ => HashSet::new(),
                };
                for row in &ref_rows {
                    let status_id: i64 = row.get("status_id");
                    let entry =
                        if let Some(collection_id) = row.get::<Option<i64>, _>("collection_id") {
                            let owner: i64 = row.get("account_id");
                            let visibility: String = row.get("visibility");
                            let facts = crate::collections::access::Viewer {
                                is_owner: viewer == Some(owner),
                                is_local: viewer_is_local,
                                follows_owner: followed_owners.contains(&owner),
                                is_tier_a_subscriber: tier_a.contains(&collection_id),
                                access_revoked: blocked_owners.contains(&owner),
                            };
                            if !crate::collections::access::can_view(&visibility, facts) {
                                continue;
                            }
                            json!({
                                "id": collection_id.to_string(),
                                "title": row.get::<Option<String>, _>("local_title"),
                            })
                        } else {
                            let owner: i64 = row.get("remote_owner_account_id");
                            let visibility: String = row.get("visibility_hint");
                            let remote_id: i64 = row
                                .get::<Option<i64>, _>("remote_collection_id")
                                .expect("remote ref row");
                            let facts = crate::collections::access::Viewer {
                                is_owner: viewer == Some(owner),
                                is_local: viewer_is_local,
                                follows_owner: followed_owners.contains(&owner),
                                is_tier_a_subscriber: remote_tier_a.contains(&remote_id),
                                access_revoked: blocked_owners.contains(&owner),
                            };
                            if !crate::collections::access::can_view(&visibility, facts) {
                                continue;
                            }
                            json!({
                                "id": format!("remote:{remote_id}"),
                                "uri": row.get::<Option<String>, _>("uri"),
                                "title": row.get::<Option<String>, _>("remote_title"),
                            })
                        };
                    collections.entry(status_id).or_default().push(entry);
                }
            }
        }

        // FEP-044f quote eligibility, viewer-relative, for the local
        // statuses in the batch — the same matrix
        // `interactions::quote::ensure_c2s_policy` enforces at
        // submission, so the UI can gray the quote button out instead
        // of letting the user hit the 422. The author's own post always
        // passes; a C2S viewer is on this instance, so `local` admits
        // them; unknown policy values fall through and exclude.
        let quote_allowed: HashSet<i64> = sqlx::query(
            "SELECT s.id FROM statuses s JOIN accounts a ON a.id = s.account_id \
             WHERE s.id = ANY($1) AND s.local AND NOT s.tombstone \
               AND (a.id = $2 \
                    OR COALESCE(s.quote_policy, a.quote_policy) IN ('anyone', 'local') \
                    OR (COALESCE(s.quote_policy, a.quote_policy) = 'followers' \
                        AND EXISTS (SELECT 1 FROM follows f \
                                    WHERE f.account_id = $2 \
                                      AND f.target_account_id = a.id)) \
                    OR (COALESCE(s.quote_policy, a.quote_policy) = 'mentioned' \
                        AND EXISTS (SELECT 1 FROM status_mentions sm \
                                    WHERE sm.status_id = s.id \
                                      AND sm.account_id = $2)))",
        )
        .bind(&all_ids)
        .bind(viewer)
        .fetch_all(db)
        .await?
        .iter()
        .map(|r| r.get::<i64, _>("id"))
        .collect();

        // Reply eligibility, viewer-relative, for the local statuses in
        // the batch — the same matrix
        // `interactions::reply::ensure_c2s_policy` enforces at
        // submission, so the UI can gray the Reply button out. Direct
        // posts disable reply policies: their audience (the mentions)
        // decides, so a viewer who can see a DM in the batch may reply
        // to it.
        let reply_allowed: HashSet<i64> = sqlx::query(
            "SELECT s.id FROM statuses s JOIN accounts a ON a.id = s.account_id \
             WHERE s.id = ANY($1) AND s.local AND NOT s.tombstone \
               AND (a.id = $2 \
                    OR (s.visibility = 'direct' \
                        AND EXISTS (SELECT 1 FROM status_mentions dsm \
                                    WHERE dsm.status_id = s.id \
                                      AND dsm.account_id = $2)) \
                    OR COALESCE(s.reply_policy, a.reply_policy) IN ('anyone', 'local') \
                    OR (COALESCE(s.reply_policy, a.reply_policy) = 'followers' \
                        AND EXISTS (SELECT 1 FROM follows f \
                                    WHERE f.account_id = $2 \
                                      AND f.target_account_id = a.id)) \
                    OR (COALESCE(s.reply_policy, a.reply_policy) = 'mentioned' \
                        AND EXISTS (SELECT 1 FROM status_mentions sm \
                                    WHERE sm.status_id = s.id \
                                      AND sm.account_id = $2)))",
        )
        .bind(&all_ids)
        .bind(viewer)
        .fetch_all(db)
        .await?
        .iter()
        .map(|r| r.get::<i64, _>("id"))
        .collect();

        Ok(Self {
            accounts,
            moved,
            emoji_maps,
            empty_map,
            originals,
            visible,
            media,
            mentions,
            tags,
            cards,
            polls,
            reactions,
            pinned,
            flags,
            groups,
            threads,
            votes,
            muted,
            events,
            collections,
            quote_allowed,
            reply_allowed,
        })
    }

    /// The author's domain-scoped emoji map for one status, or the
    /// shared empty map — the same short-circuit
    /// `EmojiMap::for_author_texts` applies per status.
    fn emoji_map<'a>(
        &'a self,
        status: &StatusRow,
        account: &'a account_mapper::AccountRow,
    ) -> &'a crate::emoji::render::EmojiMap {
        let mut texts: Vec<&str> = vec![
            status.content.as_str(),
            status.spoiler_text.as_deref().unwrap_or_default(),
        ];
        texts.extend(account_mapper::emoji_texts(account));
        if texts
            .iter()
            .all(|t| !crate::emoji::render::has_shortcode_candidate(t))
        {
            return &self.empty_map;
        }
        self.emoji_maps
            .get(&account.domain)
            .unwrap_or(&self.empty_map)
    }

    /// The Mastodon-4.4 quote block from batch state — `quoted_status`
    /// renders through [`Self::render`] for entry-level statuses only
    /// (`depth == 0`): the quote inside a reblog's inner status still
    /// renders, but a quote inside a quote does not, as
    /// `interactions::entity::quote_json` produces.
    fn quote_block(
        &self,
        ctx: &PostContext,
        status: &StatusRow,
        viewer: Option<i64>,
        depth: u8,
    ) -> Result<Value> {
        let (id, uri, quoted_status, state) = match (status.quote_of_id, &status.quote_uri) {
            (Some(qid), _) => {
                let quoted_status = match self.originals.get(&qid) {
                    Some(q) if depth == 0 && self.visible.contains(&qid) => {
                        Some(self.render(ctx, q, viewer, depth + 1, false)?)
                    }
                    _ => None,
                };
                (json!(qid.to_string()), None, quoted_status, "accepted")
            }
            (None, Some(uri)) => (Value::Null, Some(uri.clone()), None, "pending"),
            (None, None) => return Ok(Value::Null),
        };
        Ok(json!({
            "quote_id": id,
            "quote": {
                "state": state,
                "quoted_status": quoted_status,
            },
            "yonder_quote_uri": crate::urls::safe_opt_url_json(uri.as_deref()),
        }))
    }

    /// Assemble one Status entity purely from batch state. `depth`
    /// counts *quote* nesting — a reblog's inner status renders at the
    /// same depth (a boost doesn't consume quote budget, so its own
    /// quote still renders), while `in_reblog` marks the inner status
    /// so a reblog-of-reblog chain can't recurse.
    fn render(
        &self,
        ctx: &PostContext,
        status: &StatusRow,
        viewer: Option<i64>,
        depth: u8,
        in_reblog: bool,
    ) -> Result<Value> {
        let base_url = ctx.base_url();
        let account = self
            .accounts
            .get(&status.account_id)
            .ok_or_else(|| crate::Error::NotFound("account".into()))?;
        let mut account_json = account_mapper::to_account(account, &base_url, &ctx.config);
        account_json["moved"] = self
            .moved
            .get(&status.account_id)
            .cloned()
            .unwrap_or(Value::Null);
        let emoji_map = self.emoji_map(status, account);
        crate::emoji::render::apply_account_with_map(&mut account_json, emoji_map);
        let media_json: Vec<Value> = self
            .media
            .get(&status.id)
            .into_iter()
            .flatten()
            .map(|m| media_entity(&ctx.config, &base_url, m))
            .collect();
        let poll_json = status
            .poll_id
            .and_then(|id| self.polls.get(&id).cloned())
            .unwrap_or(Value::Null);
        // Event statuses get a read-time preamble ("When / Where /
        // Online") prepended to the description — Mastodon-API clients
        // that don't know `yonder.event` still read a sensible event.
        // Event-aware apps (pl-fe, soapbox, nicolex) render the
        // structured block themselves, so the preamble is suppressed
        // for them (owner decision 1b).
        // Stored `content_html` predating the tracker strip still shows
        // `utm_*` in URL-shaped anchor text — clean it at serve time
        // (idempotent; a no-op for already-clean rows).
        let desc_html = status
            .content_html
            .as_deref()
            .map(|h| super::render::strip_anchor_text_trackers(h).into_owned())
            .unwrap_or_else(|| pubby_sdk::content::html_escape(&status.content));
        let event_bundle = self.events.get(&status.id);
        let event_aware = crate::events::entity::is_event_aware_client(ctx.client_app.as_deref());
        let content = match event_bundle {
            Some(bundle) if !event_aware => {
                let preamble = crate::events::summary::preamble_html(
                    &bundle.row,
                    &bundle.locations,
                    status.language.as_deref(),
                    ctx.config.events.map_provider,
                );
                format!("{preamble}{desc_html}")
            }
            _ => desc_html.clone(),
        };
        let (faved, marked, boosted) = self.flags.get(&status.id).copied().unwrap_or_default();
        let flags = json!({
            "reblogged": boosted,
            "favourited": faved,
            "bookmarked": marked,
            "pinned": self.pinned.contains(&(status.account_id, status.id)),
        });
        let quote_block = self.quote_block(ctx, status, viewer, depth)?;
        let emoji_reactions = self.reactions.get(&status.id).cloned().unwrap_or_default();
        let reblog_inner = !in_reblog && depth == 0;
        let mut reblog_target_missing = false;
        let (reblog, content, spoiler, media_json, poll_json) =
            match (status.reblog_of_id, reblog_inner) {
                (Some(orig), true) => {
                    let nested = match self.originals.get(&orig) {
                        Some(s) if self.visible.contains(&orig) => {
                            self.render(ctx, s, viewer, depth, true)?
                        }
                        _ => Value::Null,
                    };
                    reblog_target_missing = nested.is_null();
                    // Mastodon renders "" for the boost wrapper's own text.
                    (
                        nested,
                        Value::String(String::new()),
                        Value::String(String::new()),
                        Vec::new(),
                        Value::Null,
                    )
                }
                _ => (
                    Value::Null,
                    Value::String(crate::emoji::render::substitute(&content, emoji_map)),
                    // `spoiler_text` stays plain text like `display_name`
                    // — Mastodon serves it raw and clients substitute
                    // `:code:` themselves from `emojis`, whose haystack
                    // already covers the spoiler below.
                    Value::String(status.spoiler_text.clone().unwrap_or_default()),
                    media_json,
                    poll_json,
                ),
            };
        // Standard counters mean live interactions only when the
        // totals were fetched (remote statuses); on imported copies
        // the same columns are labelled source provenance instead.
        let remote_counts: Option<(i32, i32, i32)> = status.remote_counts_fetched_at.map(|_| {
            (
                status.remote_shares_count.unwrap_or(0),
                status.remote_likes_count.unwrap_or(0),
                status.remote_quotes_count.unwrap_or(0),
            )
        });
        // FEP-b2b8 long-form metadata — `title`/`summary` are plain
        // text, `cover` a full MediaAttachment entity (the
        // `cover_media_id` pick, else the first image attachment).
        let article_block = if super::is_article(status) {
            let rows: Vec<&MediaRow> = self.media.get(&status.id).into_iter().flatten().collect();
            let cover = status
                .cover_media_id
                .and_then(|id| rows.iter().copied().find(|m| m.id == id))
                .or_else(|| rows.iter().copied().find(|m| m.kind == "image"));
            json!({
                "title": status.title,
                "summary": status.summary,
                "cover": cover
                    .map(|m| media_entity(&ctx.config, &base_url, m))
                    .unwrap_or(Value::Null),
            })
        } else {
            Value::Null
        };
        // `yonder.event`/`pleroma.event` — only on `object_type =
        // 'Event'` statuses with a materialized `events` row.
        let (event_block, pleroma_event_block) = match event_bundle {
            Some(bundle) => {
                let rows: Vec<&MediaRow> =
                    self.media.get(&status.id).into_iter().flatten().collect();
                let media_for = |id: i64| -> Value {
                    rows.iter()
                        .find(|m| m.id == id)
                        .map(|m| media_entity(&ctx.config, &base_url, m))
                        .unwrap_or(Value::Null)
                };
                (
                    crate::events::entity::yonder_event_json(
                        bundle,
                        status.id,
                        status.title.as_deref(),
                        Some(desc_html.as_str()),
                        status.local,
                        viewer,
                        status.account_id,
                        &base_url,
                        &ctx.config,
                        &media_for,
                    ),
                    crate::events::entity::pleroma_event_json(
                        bundle,
                        status.title.as_deref(),
                        viewer,
                        status.account_id,
                    ),
                )
            }
            None => (Value::Null, Value::Null),
        };
        let imported_block = status.original_id.as_ref().map(|uri| {
            json!({
                "source_uri": uri,
                "original_created_at": status
                    .original_created_at
                    .map(|t| t.to_rfc3339()),
                "source_likes_count": status.remote_likes_count.unwrap_or(0),
                "source_shares_count": status.remote_shares_count.unwrap_or(0),
                "source_quotes_count": status.remote_quotes_count.unwrap_or(0),
            })
        });
        let group_block = self
            .groups
            .get(&status.id)
            .map(GroupRef::entity)
            .unwrap_or(Value::Null);
        let threadlike = status.in_reply_to_id.is_some()
            || status.replies_count > 0
            || self.groups.contains_key(&status.id);
        let thread_block = if threadlike {
            self.threads
                .get(&status.id)
                .map(|state| {
                    json!({
                        "root_id": state.root_status_id.to_string(),
                        "following": state.following,
                        "notifying": state.notifying,
                    })
                })
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let effective_quote_policy =
            super::effective_quote_policy(status.quote_policy.as_deref(), &account.quote_policy);
        let effective_reply_policy = super::effective_reply_policy_for(
            &status.visibility,
            status.reply_policy.as_deref(),
            &account.reply_policy,
        );
        let mut entity = json!({
            "id": status.id.to_string(),
            "uri": crate::urls::safe_opt_url_json(status.uri.as_deref()),
            "url": crate::urls::safe_opt_url_json(status.url.as_deref()),
            "account": account_json,
            "content": content,
            "content_type": status.content_type,
            "created_at": status.created_at.to_rfc3339(),
            "edited_at": status.edited_at.map(|e| e.to_rfc3339()),
            "visibility": wire_visibility(&status.visibility),
            "sensitive": status.sensitive,
            "spoiler_text": spoiler,
            "media_attachments": media_json,
            "mentions": self.mentions.get(&status.id).cloned().unwrap_or_default(),
            "tags": self
                .tags
                .get(&status.id)
                .into_iter()
                .flatten()
                .map(|name| json!({
                    "name": name,
                    "url": format!("{}/tags/{name}", base_url.trim_end_matches('/')),
                }))
                .collect::<Vec<_>>(),
            "emojis": emoji_map.entities_in(&format!(
                "{} {}",
                status.content,
                status.spoiler_text.clone().unwrap_or_default()
            )),
            "card": self.cards.get(&status.id).cloned().unwrap_or(Value::Null),
            "poll": poll_json,
            "application": Value::Null,
            "language": status.language,
            "in_reply_to_id": status.in_reply_to_id.map(|i| i.to_string()),
            "in_reply_to_account_id": status.in_reply_to_account_id.map(|i| i.to_string()),
            "reblog": reblog,
            "replies_count": status.replies_count,
            // Remote totals fetched at expansion are *separate*
            // columns — the local counters keep their transactional
            // invariant and only ever undercount (they see received
            // activities), so the render takes the maximum. Only rows
            // whose totals were actually fetched (`remote_counts_fetched_at`
            // set by thread expansion) participate; provenance totals
            // written at import keep standard counters local-only.
            "reblogs_count": status
                .reblogs_count
                .max(remote_counts.map(|(r, _, _)| r).unwrap_or(0)),
            "favourites_count": status
                .favourites_count
                .max(remote_counts.map(|(_, r, _)| r).unwrap_or(0)),
            "quotes_count": status
                .quotes_count
                .max(remote_counts.map(|(_, _, r)| r).unwrap_or(0)),
            "quote_id": quote_block.get("quote_id").cloned().unwrap_or(Value::Null),
            "quote": quote_block.get("quote").cloned().unwrap_or(Value::Null),
            "reblogged": flags["reblogged"],
            "favourited": flags["favourited"],
            "bookmarked": flags["bookmarked"],
            "pinned": flags["pinned"],
            "muted": self.muted.contains(&status.id),
            "pleroma": {
                "emoji_reactions": emoji_reactions,
                "event": pleroma_event_block,
            },
            "yonder": {
                "source": status.content,
                "content_type": status.content_type,
                "quote": match (status.quote_of_id, &status.quote_uri) {
                    (Some(id), _) => json!({"id": id.to_string(), "uri": quote_block.get("yonder_quote_uri").cloned().unwrap_or(Value::Null)}),
                    (None, Some(uri)) => json!({"id": Value::Null, "uri": crate::urls::safe_url_json(uri)}),
                    _ => Value::Null,
                },
                "article": article_block,
                "event": event_block,
                // §10: import provenance — the source URI and the
                // post's original publication instant, present only
                // on imported copies. Observation details stay on the
                // owner-scoped history endpoint.
                "imported": imported_block,
            },
        });
        // These two keys stay outside the large literal: adding them
        // inline pushes serde_json's macro recursion over the default
        // expansion limit. They are always present, `null` when the
        // status is not group/thread content.
        entity["yonder"]["group"] = group_block;
        entity["yonder"]["thread"] = thread_block;
        entity["yonder"]["quote_policy"] = json!(status.quote_policy);
        entity["yonder"]["effective_quote_policy"] = json!(effective_quote_policy);
        // Reply-policy fields stay local-only: a remote post's real
        // policy is not parsed, so reporting one would read as consent.
        // Clients treat their absence as `anyone` — the pre-feature
        // behaviour.
        if status.local {
            entity["yonder"]["reply_policy"] = json!(status.reply_policy);
            entity["yonder"]["effective_reply_policy"] = json!(effective_reply_policy);
        }
        // Mastodon-compatible quote-approval summary (4.5, API v7):
        // `current_user` is the viewer-relative decision — the same
        // matrix `interactions::quote::ensure_c2s_policy` enforces at
        // submission — so Mastodon-family clients can disable the quote
        // button without a Yonder-specific field. The `automatic` list
        // mirrors the effective policy in Mastodon's vocabulary;
        // Yonder's `local`/`mentioned` extensions have no equivalent
        // there and map to `unsupported_policy`. Remote statuses report
        // `unknown` with empty lists: their advertised policy is not
        // parsed yet, and the outbound `QuoteRequest` flow decides.
        let (quote_automatic, quote_current_user) = if status.local {
            (
                match effective_quote_policy {
                    "anyone" => vec!["public"],
                    "followers" => vec!["followers"],
                    "local" | "mentioned" => vec!["unsupported_policy"],
                    _ => vec![],
                },
                if self.quote_allowed.contains(&status.id) {
                    "automatic"
                } else {
                    "denied"
                },
            )
        } else {
            (Vec::new(), "unknown")
        };
        entity["quote_approval"] = json!({
            "automatic": quote_automatic,
            "manual": [],
            "current_user": quote_current_user,
        });
        // GoToSocial's client-API shape for reply consent:
        // `automatic_approval` is the viewer-relative decision —
        // `["public"]` when the viewer may reply (the author's own post
        // arrives as `public` too), `["author"]` when denied. Remote
        // statuses omit the block: their advertised policy is not
        // parsed, and the inbound gate decides at materialization.
        if status.local {
            entity["interaction_policy"] = json!({
                "can_reply": {
                    "automatic_approval": if self.reply_allowed.contains(&status.id) {
                        vec!["public"]
                    } else {
                        vec!["author"]
                    },
                    "manual_approval": [],
                }
            });
        }
        if let Some(votes) = self.votes.get(&status.id) {
            entity["yonder"]["votes"] = votes.clone();
        }
        // Distinguish a boost whose original is missing/invisible from an
        // ordinary empty-looking status; clients need an explicit marker
        // because Mastodon's wrapper shape erases `reblog_of_id`.
        if reblog_target_missing {
            entity["yonder"]["reblog_target_missing"] = json!(true);
        }
        // Subscription boosts carry their source collections while the
        // viewer may access them; the key is omitted when empty.
        if let Some(collections) = self.collections.get(&status.id) {
            if !collections.is_empty() {
                entity["yonder"]["collections"] = json!(collections);
            }
        }
        Ok(entity)
    }
}

/// The Mastodon Status entity. `content` serves the sanitized
/// `content_html` (falling back to escaped `content` for rows that
/// predate the column); the `yonder` block carries the raw `source`,
/// `content_type` and quote data.
pub async fn status_entity(
    ctx: &PostContext,
    status: &StatusRow,
    viewer: Option<i64>,
) -> Result<Value> {
    Ok(status_entities(ctx, std::slice::from_ref(status), viewer)
        .await?
        .into_iter()
        .next()
        .expect("one entity per status"))
}

/// A page of Status entities sharing one [`StatusBatch`] — order
/// matches `rows`. This is the entry point every list surface
/// (timelines, account statuses, search, context, conversations)
/// should use: a page costs a fixed ~dozen queries in four `try_join!`
/// waves instead of ~8 sequential round-trips per status.
pub async fn status_entities(
    ctx: &PostContext,
    rows: &[StatusRow],
    viewer: Option<i64>,
) -> Result<Vec<Value>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let batch = StatusBatch::load(ctx, rows, viewer).await?;
    rows.iter()
        .map(|s| batch.render(ctx, s, viewer, 0, false))
        .collect()
}

/// `depth` counts quote nesting; reblog traversal doesn't consume it.
/// `pub(crate)` — `interactions::entity::quote_json` recurses through
/// it with `depth + 1`.
pub(crate) async fn status_entity_inner(
    ctx: &PostContext,
    status: &StatusRow,
    viewer: Option<i64>,
    depth: u8,
) -> Result<Value> {
    StatusBatch::load(ctx, std::slice::from_ref(status), viewer)
        .await?
        .render(ctx, status, viewer, depth, false)
}

/// A `scheduled_statuses` row.
#[derive(Debug)]
pub struct ScheduledRow {
    pub id: i64,
    pub account_id: i64,
    pub scheduled_at: chrono::DateTime<chrono::Utc>,
    pub params: Value,
}

/// The Mastodon ScheduledStatus entity — media renders as full
/// MediaAttachment entities from the `scheduled_status_media` join.
pub async fn scheduled_status_entity(ctx: &PostContext, row: &ScheduledRow) -> Result<Value> {
    let base_url = ctx.base_url();
    let media_json: Vec<Value> = media_for_scheduled(ctx, row.id)
        .await?
        .iter()
        .map(|m| media_entity(&ctx.config, &base_url, m))
        .collect();
    Ok(json!({
        "id": row.id.to_string(),
        "scheduled_at": row.scheduled_at.to_rfc3339(),
        "params": row.params,
        "media_attachments": media_json,
    }))
}
