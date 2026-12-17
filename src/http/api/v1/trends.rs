//! `/api/v1/trends/tags` — trending hashtags with Yonder `period`,
//! `anchor`, `local` and `from`/`to` window extensions on the
//! Mastodon-shaped route (epic 20).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Uri},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::{
    activitypub::federation_base_url,
    filters::FilterContext,
    http::{middleware::auth::MaybeAuth, AppState},
    tags::{self, entity::tag_json, trends::Period},
    timelines::TimelineScope,
    Error, Result,
};

/// `from`/`to` bound — RFC 3339 datetime or bare `YYYY-MM-DD` date.
/// The window end is inclusive, so a date-valued `to` resolves to
/// the day's final instant, matching what `<input type="date">`
/// sends.
fn parse_bound(raw: &str, inclusive_day: bool) -> Result<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }
    let date = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| Error::Validation(format!("invalid date '{raw}'")))?;
    let time = if inclusive_day {
        date.and_hms_micro_opt(23, 59, 59, 999_999)
    } else {
        date.and_hms_opt(0, 0, 0)
    };
    Ok(time.unwrap_or_default().and_utc())
}

/// `GET /api/v1/trends/tags` — ranked by uses over the window;
/// `history` is always the trailing 7 days. Each entity also carries
/// the window's `uses`/`accounts` totals (stringified, Yonder
/// extension) and the viewer's `following` flag.
#[utoipa::path(
    get,
    path = "/api/v1/trends/tags",
    tag = "trends",
    params(
        ("period" = Option<String>, Query, description = "day|week|month (default week) — yonder extension"),
        ("anchor" = Option<String>, Query, description = "now|latest (default now) — `latest` ends the window at the most recent hashtag occurrence — yonder extension"),
        ("local" = Option<bool>, Query, description = "Restrict to local authors — yonder extension"),
        ("from" = Option<String>, Query, description = "Window start: RFC 3339 or YYYY-MM-DD (overrides period/anchor) — yonder extension"),
        ("to" = Option<String>, Query, description = "Window end, inclusive: RFC 3339 or YYYY-MM-DD covering the whole day — yonder extension"),
        ("limit" = Option<i64>, Query, description = "Max results (default 10)"),
        ("offset" = Option<i64>, Query, description = "Skip the first n results (ranking capped at 1000)")
    ),
    responses(
        (status = 200, description = "Array of trending Tag entities"),
        (status = 422, description = "Invalid period, anchor or window", body = crate::error::ErrorBody),
        (status = 429, description = "Rate limited", body = crate::error::ErrorBody),
    )
)]
pub async fn tags_trending(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let period = match params.get("period") {
        Some(p) => Period::parse(p)?.unwrap_or(Period::Week),
        None => Period::Week,
    };
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, state.config().timelines.trends_max_limit as i64);
    let offset = params
        .get("offset")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let local_only = super::timelines::truthy(&params, "local");
    let include_remote = state.config().timelines.trends_include_remote && !local_only;

    // Window: an explicit `from`/`to` range wins; otherwise `period`
    // days ending at `anchor` (now, or the most recent visible tag
    // occurrence so quiet instances still rank something).
    let (start, end) = if params.contains_key("from") || params.contains_key("to") {
        let start = match params.get("from") {
            Some(raw) => parse_bound(raw, false)?,
            None => chrono::DateTime::UNIX_EPOCH,
        };
        let end = match params.get("to") {
            Some(raw) => parse_bound(raw, true)?,
            None => chrono::Utc::now(),
        };
        if start >= end {
            return Err(Error::Validation("`from` must precede `to`".into()));
        }
        (start, end)
    } else {
        let anchor = params.get("anchor").map(String::as_str).unwrap_or("now");
        let end = match anchor {
            "now" => chrono::Utc::now(),
            "latest" => tags::trends::latest_occurrence(&state.db, include_remote)
                .await?
                .unwrap_or_else(chrono::Utc::now),
            other => {
                return Err(Error::Validation(format!(
                    "unknown trends anchor '{other}'"
                )))
            }
        };
        (end - chrono::Duration::days(period.days() as i64), end)
    };

    let rows = tags::trends::trending(
        &state.db,
        &state.cache,
        &state.config().timelines,
        start,
        end,
        local_only,
    )
    .await?;
    let page: Vec<&tags::trends::TrendRow> = rows
        .iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    let ids: Vec<i64> = page.iter().map(|r| r.tag_id).collect();
    let histories = tags::trends::history_for_many(&state.db, &ids, 7, include_remote).await?;
    let following: HashSet<i64> = match auth.0.as_ref() {
        Some(a) if !ids.is_empty() => sqlx::query_scalar(
            "SELECT tag_id FROM tag_follows WHERE account_id = $1 AND tag_id = ANY($2)",
        )
        .bind(a.account_id)
        .bind(&ids)
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .collect(),
        _ => HashSet::new(),
    };

    let ctx = crate::posts::PostContext::new(&state);
    let base = ctx.base_url();
    let out: Vec<Value> = page
        .iter()
        .zip(histories)
        .map(|(row, history)| {
            let mut tag = tag_json(
                &base,
                &tags::TagInfo {
                    id: row.tag_id,
                    name: row.name.clone(),
                    following: following.contains(&row.tag_id),
                    history,
                },
            );
            // Window totals for the card counter — the trailing
            // `history` can't express an arbitrary range.
            tag["uses"] = json!(row.uses.to_string());
            tag["accounts"] = json!(row.accounts.to_string());
            tag
        })
        .collect();
    Ok(Json(json!(out)))
}

/// `GET /api/v1/trends` — the deprecated pre-3.0 alias of
/// `trends/tags` (Moshidon and older apps still call it).
#[utoipa::path(
    get,
    path = "/api/v1/trends",
    tag = "trends",
    params(("limit" = Option<i64>, Query, description = "Max results (default 10)")),
    responses((status = 200, description = "Array of trending Tag entities"))
)]
pub async fn trends_legacy(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    tags_trending(State(state), auth, Query(params)).await
}

/// `GET /api/v1/trends/statuses` — public statuses ranked by
/// distinct `(account, kind)` interactions over the configured
/// `timelines.trending_posts_window_hours` window (default six hours).
/// `period=day|week|month` remains as a Mastodon-compatible Yonder
/// extension and overrides the configured window for that request.
/// Public reads only; viewer moderation and content filters are
/// re-applied before entities render.
#[utoipa::path(
    get,
    path = "/api/v1/trends/statuses",
    tag = "trends",
    params(
        ("period" = Option<String>, Query, description = "day|week|month — overrides the configured trending-posts window — yonder extension"),
        ("limit" = Option<i64>, Query, description = "Max results (default 10)"),
        ("offset" = Option<i64>, Query, description = "Skip the first n results")
    ),
    responses(
        (status = 200, description = "Array of trending Status entities"),
        (status = 422, description = "Invalid period", body = crate::error::ErrorBody),
    )
)]
pub async fn statuses_trending(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    uri: Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Result<(HeaderMap, Json<Value>)> {
    let config = state.config();
    let window_hours = match params.get("period") {
        Some(p) => Period::parse(p)?.unwrap_or(Period::Week).days() * 24,
        None => config.timelines.trending_posts_window_hours,
    };
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, config.timelines.trends_max_limit as i64);
    let offset = params
        .get("offset")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let offset_usize = usize::try_from(offset).unwrap_or(usize::MAX);

    let ranked = crate::timelines::trending::trending(
        &state.db,
        &state.cache,
        &config.timelines,
        window_hours,
    )
    .await?;
    let ids: Vec<i64> = ranked
        .iter()
        .skip(offset_usize)
        .take(limit as usize)
        .map(|row| row.status_id)
        .collect();
    let candidate_count = ids.len();

    // Trending is a public surface with a ranked rather than
    // chronological order. Reuse the federated timeline predicate so
    // blocks, mutes, domain/account moderation, language preferences
    // and hide filters can't be bypassed through the cached ranking.
    let (filters, rules) =
        super::timelines::filters(&state, auth.0.as_ref(), &params, FilterContext::Public).await?;
    let rows = crate::timelines::query::fetch_by_ids(
        &state.db,
        &TimelineScope::Federated { remote_only: false },
        &filters,
        &ids,
    )
    .await?;

    let out = super::timelines::render_entities(&state, &rows, auth.0.as_ref(), &rules).await?;
    let has_next = offset_usize.saturating_add(candidate_count) < ranked.len();
    let headers = offset_headers(&config, &uri, &params, has_next, limit, offset);
    Ok((headers, Json(json!(out))))
}

fn offset_link(
    config: &crate::config::Config,
    uri: &Uri,
    params: &HashMap<String, String>,
    offset: i64,
) -> String {
    let mut q: Vec<(String, String)> = params
        .iter()
        .filter(|(k, _)| k.as_str() != "offset")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    q.push(("offset".to_string(), offset.to_string()));
    q.sort();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(q.iter())
        .finish();
    format!("{}{}?{}", federation_base_url(config), uri.path(), query)
}

/// Offset pagination for ranked trend pages. Viewer filtering can
/// make a rendered page shorter than the raw ranking page; `prev`
/// walks back by one page.
fn offset_headers(
    config: &crate::config::Config,
    uri: &Uri,
    params: &HashMap<String, String>,
    has_next: bool,
    limit: i64,
    offset: i64,
) -> HeaderMap {
    let mut parts = Vec::new();
    if has_next {
        parts.push(format!(
            "<{}>; rel=\"next\"",
            offset_link(config, uri, params, offset.saturating_add(limit))
        ));
    }
    if offset > 0 {
        parts.push(format!(
            "<{}>; rel=\"prev\"",
            offset_link(config, uri, params, offset.saturating_sub(limit))
        ));
    }
    let mut map = HeaderMap::new();
    if !parts.is_empty() {
        if let Ok(value) = HeaderValue::from_str(&parts.join(", ")) {
            map.insert(header::LINK, value);
        }
    }
    map
}

/// `GET /api/v1/trends/links` — preview cards ranked by the number of
/// public statuses sharing them in the window. `history` is the
/// trailing 7 days of uses/accounts (Mastodon's `Trends::Link`
/// shape).
#[utoipa::path(
    get,
    path = "/api/v1/trends/links",
    tag = "trends",
    params(
        ("period" = Option<String>, Query, description = "day|week|month (default week) — yonder extension"),
        ("limit" = Option<i64>, Query, description = "Max results (default 10)"),
        ("offset" = Option<i64>, Query, description = "Skip the first n results")
    ),
    responses(
        (status = 200, description = "Array of trending PreviewCard entities"),
        (status = 422, description = "Invalid period", body = crate::error::ErrorBody),
    )
)]
pub async fn links_trending(
    State(state): State<Arc<AppState>>,
    _auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let period = match params.get("period") {
        Some(p) => Period::parse(p)?.unwrap_or(Period::Week),
        None => Period::Week,
    };
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, state.config().timelines.trends_max_limit as i64);
    let offset = params
        .get("offset")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);

    // Rank distinct shared URLs; per URL the newest card row supplies
    // the entity fields.
    let window = format!("{} days", period.days());
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT p.url, count(DISTINCT s.id) AS uses \
         FROM preview_cards p \
         JOIN statuses s ON s.id = p.status_id \
         WHERE s.visibility = 'public' AND NOT s.tombstone \
           AND s.created_at > now() - $2::interval \
         GROUP BY p.url ORDER BY uses DESC, p.url \
         LIMIT $1 OFFSET $3",
    )
    .bind(limit)
    .bind(&window)
    .bind(offset)
    .fetch_all(&state.db)
    .await?;
    if urls.is_empty() {
        return Ok(Json(json!([])));
    }
    let cards = sqlx::query(
        "SELECT DISTINCT ON (url) url, title, description, image_path, \
                author_name, author_url, provider_name, provider_url, \
                embed_url, embed_width, embed_height \
         FROM preview_cards WHERE url = ANY($1) \
         ORDER BY url, id DESC",
    )
    .bind(&urls)
    .fetch_all(&state.db)
    .await?;
    let history = sqlx::query_as::<_, (String, String, i64, i64)>(
        "SELECT p.url, to_char(date_trunc('day', s.created_at AT TIME ZONE 'UTC'), \
                'YYYY-MM-DD') AS day, \
                count(*)::bigint AS uses, count(DISTINCT s.account_id)::bigint AS accounts \
         FROM preview_cards p \
         JOIN statuses s ON s.id = p.status_id \
         WHERE p.url = ANY($1) AND s.visibility = 'public' AND NOT s.tombstone \
           AND s.created_at > now() - interval '7 days' \
         GROUP BY p.url, day ORDER BY p.url, day DESC",
    )
    .bind(&urls)
    .fetch_all(&state.db)
    .await?;

    let ctx = crate::posts::PostContext::new(&state);
    let base = ctx.base_url();
    let mut history_by_url: HashMap<String, Vec<Value>> = HashMap::new();
    for (url, day, uses, accounts) in history {
        history_by_url.entry(url).or_default().push(json!({
            "day": day,
            "uses": uses.to_string(),
            "accounts": accounts.to_string(),
        }));
    }
    let mut by_url: HashMap<String, Value> = HashMap::new();
    for r in &cards {
        let url: String = r.get("url");
        let image: Option<String> = r.get("image_path");
        let embed_url: String = r.get("embed_url");
        by_url.insert(
            url.clone(),
            json!({
                "url": url,
                "title": r.get::<String, _>("title"),
                "description": r.get::<String, _>("description"),
                "type": if embed_url.is_empty() { "link" } else { "video" },
                "author_name": r.get::<String, _>("author_name"),
                "author_url": r.get::<String, _>("author_url"),
                "provider_name": r.get::<String, _>("provider_name"),
                "provider_url": r.get::<String, _>("provider_url"),
                "html": "",
                "width": r.get::<i32, _>("embed_width"),
                "height": r.get::<i32, _>("embed_height"),
                "image": image.map(|k| crate::media::public_url(&state.config(), &base, &k)),
                "embed_url": embed_url,
                "blurhash": Value::Null,
                "history": history_by_url.remove(&url).unwrap_or_default(),
            }),
        );
    }
    let out: Vec<Value> = urls.iter().filter_map(|u| by_url.remove(u)).collect();
    Ok(Json(json!(out)))
}
