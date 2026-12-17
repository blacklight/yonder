//! `GET /api/v1/directory` — the discoverable-profile directory.
//!
//! Yonder orders the directory by follower count. The standard
//! `local` and offset/limit parameters are supported; `order` may be
//! omitted or set to the Yonder extension value `followers`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Uri},
    response::{IntoResponse, Response},
    Json,
};
use sqlx::Row;

use crate::{
    activitypub::federation_base_url,
    http::{middleware::auth::MaybeAuth, AppState},
    social::visibility,
    timelines::{filter::Bind, query::bind_all},
    users::account,
    Error, Result,
};

fn int(params: &HashMap<String, String>, key: &str) -> Option<i64> {
    params.get(key).and_then(|s| s.parse::<i64>().ok())
}

fn page_url(
    config: &crate::config::Config,
    uri: &Uri,
    params: &HashMap<String, String>,
    offset: i64,
    limit: i64,
) -> String {
    let mut q: Vec<(String, String)> = params
        .iter()
        .filter(|(k, _)| k.as_str() != "offset" && k.as_str() != "limit")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    q.push(("limit".to_string(), limit.to_string()));
    q.push(("offset".to_string(), offset.to_string()));
    q.sort();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(q.iter())
        .finish();
    format!("{}{}?{}", federation_base_url(config), uri.path(), query)
}

fn link_header(
    config: &crate::config::Config,
    uri: &Uri,
    params: &HashMap<String, String>,
    offset: i64,
    limit: i64,
    has_more: bool,
) -> Option<HeaderValue> {
    let mut parts = Vec::new();
    if has_more {
        parts.push(format!(
            "<{}>; rel=\"next\"",
            page_url(config, uri, params, offset + limit, limit)
        ));
    }
    if offset > 0 {
        parts.push(format!(
            "<{}>; rel=\"prev\"",
            page_url(config, uri, params, offset.saturating_sub(limit), limit)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    HeaderValue::from_str(&parts.join(", ")).ok()
}

/// `GET /api/v1/directory` — discoverable accounts, most-followed first.
#[utoipa::path(
    get,
    path = "/api/v1/directory",
    tag = "accounts",
    params(
        ("local" = Option<bool>, Query, description = "Only list accounts local to this instance"),
        ("exclude_bots" = Option<bool>, Query, description = "Yonder extension: exclude bot accounts (default true; pass `false` to include them)"),
        ("order" = Option<String>, Query, description = "Yonder extension: only `followers` is supported (the default)"),
        ("offset" = Option<i64>, Query, description = "Skip this many results (default 0)"),
        ("limit" = Option<i64>, Query, description = "Page size (1-80, default 40)"),
    ),
    responses(
        (status = 200, description = "Account entities, sorted by descending follower count"),
        (status = 404, description = "The requested directory scope is disabled", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid ordering", body = crate::error::ErrorBody),
    )
)]
pub async fn list_directory(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
) -> Result<Response> {
    if let Some(order) = params.get("order") {
        if order != "followers" {
            return Err(Error::Validation(
                "the profile directory only supports order=followers".into(),
            ));
        }
    }
    let local = super::timelines::truthy(&params, "local");
    // Bots are noise on a discovery surface: they are excluded unless
    // the caller explicitly opts back in with `exclude_bots=false`.
    let exclude_bots = !matches!(
        params.get("exclude_bots").map(String::as_str),
        Some("false") | Some("0")
    );
    let config = state.config();
    let enabled = if local {
        config.instance.directory_local_enabled
    } else {
        config.instance.directory_enabled
    };
    if !enabled {
        return Err(Error::NotFound("directory".into()));
    }

    let offset = int(&params, "offset").unwrap_or(0).max(0);
    let limit = int(&params, "limit").unwrap_or(40).clamp(1, 80);
    let viewer = auth.0.as_ref().map(|a| a.account_id);
    let allowed = crate::moderation::allowlist::effective(&state.db, &config).await?;
    let allowed = (!allowed.is_empty()).then_some(allowed);

    let mut binds: Vec<Bind> = Vec::new();
    let mut clauses = vec![
        visibility::VISIBLE.to_string(),
        "a.limited_at IS NULL".to_string(),
        "a.disabled_at IS NULL".to_string(),
        "a.discoverable".to_string(),
        // Profile-like actors only: communities have their own directory,
        // while the instance actor and pseudo-actors stay out through the
        // local-users predicate below.
        "a.actor_type IN ('Person', 'Organization', 'Service')".to_string(),
        // Unlike search, a fresh bare stub is not a profile result: the
        // row needs evidence of a fetched actor document. (`inbox` and
        // `preferredUsername` are mirrored from that document;
        // `actor_cache` covers rows fetched before those projections.)
        "(a.domain IS NULL \
         OR COALESCE(a.inbox, '') <> '' \
         OR COALESCE(a.actor_data->>'preferredUsername', '') <> '' \
         OR EXISTS (SELECT 1 FROM actor_cache ac WHERE ac.actor_id = a.actor_id))"
            .to_string(),
        // Instance-silenced/suspended domains are not public discovery material.
        "NOT EXISTS (SELECT 1 FROM domain_blocks idb \
         WHERE idb.domain = a.domain AND idb.severity IN ('silence', 'suspend'))"
            .to_string(),
    ];
    if let Some(viewer) = viewer {
        binds.push(Bind::I64(viewer));
        clauses.push(visibility::BLOCKS_EXCLUSION.to_string());
        clauses.push(visibility::MUTES_EXCLUSION.to_string());
        clauses.push(visibility::DOMAIN_BLOCKS_EXCLUSION.to_string());
    }
    if exclude_bots {
        clauses.push("NOT a.bot".to_string());
    }
    if local {
        clauses.push("a.domain IS NULL".to_string());
    }
    if config.instance.directory_local_enabled {
        // Remote rows rely on their origin actor's `discoverable` flag.
        // Local rows additionally need the account-level directory opt-in
        // and a real `users` row (which excludes the instance actor).
        clauses.push(
            "(a.domain IS NOT NULL OR (a.directory_opt_in AND EXISTS (\
             SELECT 1 FROM users u WHERE u.account_id = a.id AND u.approved_at IS NOT NULL)))"
                .to_string(),
        );
    } else {
        // The local-directory instance switch is a hard privacy boundary:
        // local accounts are absent from the global directory too.
        clauses.push("a.domain IS NOT NULL".to_string());
    }
    if let Some(allowed) = allowed {
        binds.push(Bind::Texts(allowed));
        clauses.push(format!(
            "(a.domain IS NULL OR a.domain = ANY(${}))",
            binds.len()
        ));
    }
    let excluded: Vec<String> = config
        .instance
        .directory_excluded_domains
        .iter()
        .map(|d| d.to_lowercase())
        .collect();
    if !excluded.is_empty() {
        // Instance-level curation, independent of moderation: the
        // domain keeps federating, its accounts simply do not rank in
        // the directory. NULL-safe so local accounts never match.
        binds.push(Bind::Texts(excluded));
        clauses.push(format!(
            "NOT (COALESCE(a.domain, '') = ANY(${}))",
            binds.len()
        ));
    }

    let mut alloc = |bind: Bind| {
        binds.push(bind);
        format!("${}", binds.len())
    };
    let limit_sql = alloc(Bind::I64(limit + 1));
    let offset_sql = alloc(Bind::I64(offset));
    let sql = format!(
        "SELECT a.id FROM accounts a \
         WHERE {} \
         ORDER BY a.followers_count DESC, a.id DESC \
         LIMIT {limit_sql} OFFSET {offset_sql}",
        clauses.join(" AND ")
    );
    let rows = bind_all(sqlx::query(&sql), binds.iter())
        .fetch_all(&state.db)
        .await?;
    let mut ids: Vec<i64> = rows.iter().map(|r| r.get("id")).collect();
    let has_more = ids.len() as i64 > limit;
    ids.truncate(limit as usize);
    let accounts = account::load_many(&state.db, &ids).await?;
    let base_url = federation_base_url(&config);
    let entities = account::account_entities(&state.db, &config, &base_url, &accounts).await?;

    let mut response = Json(entities).into_response();
    let mut headers = HeaderMap::new();
    if let Some(link) = link_header(&config, &uri, &params, offset, limit, has_more) {
        headers.insert(header::LINK, link);
    }
    response.headers_mut().extend(headers);
    Ok(response)
}
