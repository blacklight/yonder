//! `/api/v1/instance` — basic instance information built from config
//! and live counts. Also serves the configured branding assets
//! (`instance.logo_path`/`banner_path`) the `/about` page and the
//! `thumbnail`/`icon` entity fields reference.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::{json, Value};
use sha2::Digest;
use sqlx::PgPool;

use crate::{config::RegistrationMode, http::AppState, Error, Result};

/// TTL for the cached `peers` domain list — the union scan is expensive,
/// and the listing doesn't need to reflect accounts that arrived seconds
/// ago. The cache key carries a moderation-state fingerprint, so allowlist
/// and blocklist changes open a fresh entry instead of waiting out this TTL.
const PEERS_TTL: Duration = Duration::from_secs(300);

/// Serve `key` from Redis via single-flight `get_or_load`, running
/// `query` on a miss. When the cache is unavailable the query runs
/// directly so these public endpoints never depend on Redis being up.
async fn cached_query<T, F, Fut>(
    state: &Arc<AppState>,
    key: &str,
    ttl: Duration,
    query: F,
) -> Result<T>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
    F: Fn(PgPool) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let db = state.db.clone();
    match state
        .cache
        .get_or_load(key, ttl, || query(db.clone()))
        .await
    {
        Ok(value) => Ok(value),
        Err(e) => {
            tracing::warn!(error = %e, key, "instance cache unavailable — querying directly");
            query(state.db.clone()).await
        }
    }
}

/// Run the peers union query directly (cache miss or Redis down).
/// `allowed` is the federation allowlist when it is active — the
/// listing shrinks to those domains so non-federated names don't
/// leak through the public surface.
async fn load_peers(db: &PgPool, allowed: Option<&[String]>) -> Result<Vec<String>> {
    // Only established remote actors contribute domains — unfetched
    // stubs for phantom hosts stay out of the public peer list.
    let established = crate::activitypub::storage::established_remote_clause("accounts");
    let mut domains = sqlx::query_scalar::<_, String>(&format!(
        "SELECT DISTINCT d FROM ( \
             SELECT domain AS d FROM accounts \
             WHERE domain IS NOT NULL AND {established} \
             UNION \
             SELECT lower(substring(inbox_url from '://([^/:]+)')) FROM relays \
             UNION \
             SELECT lower(substring(inbox_url from '://([^/:]+)')) FROM deliveries \
         ) sub \
         WHERE d IS NOT NULL \
           AND d ~ '^[a-z0-9][a-z0-9.-]*$' \
           AND NOT EXISTS ( \
               SELECT 1 FROM domain_blocks b \
               WHERE b.domain = sub.d AND b.severity IN ('silence', 'suspend') \
           ) \
         ORDER BY d",
    ))
    .fetch_all(db)
    .await?;
    if let Some(allowed) = allowed {
        domains.retain(|d| allowed.iter().any(|a| a.eq_ignore_ascii_case(d)));
    }
    Ok(domains)
}

/// Cache key inputs for the peers listing: the effective allowlist (also
/// needed by the loader) plus every block row's domain/severity. Hashing
/// the pair keeps `instance:peers` coherent without explicit invalidation,
/// including across processes and direct SQL writes.
async fn peers_cache_key(
    db: &PgPool,
    config: &crate::config::Config,
) -> Result<(String, Option<Vec<String>>)> {
    let allowed = crate::moderation::allowlist::effective(db, config).await?;
    let block_state: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(domain || ':' || severity, ',' ORDER BY domain), '') \
         FROM domain_blocks",
    )
    .fetch_one(db)
    .await?;
    let fingerprint = format!("allow={}\nblocks={block_state}", allowed.join(","));
    let digest = hex::encode(sha2::Sha256::digest(fingerprint.as_bytes()));
    let allowed = (!allowed.is_empty()).then_some(allowed);
    Ok((format!("instance:peers:{digest}"), allowed))
}

/// `(user_count, status_count, domain_count)` for `instance.stats`.
async fn instance_stats(state: &Arc<AppState>) -> Result<(i64, i64, i64)> {
    cached_query(
        state,
        crate::instance_stats::STATS_CACHE_KEY,
        crate::instance_stats::STATS_TTL,
        |db| async move { crate::instance_stats::load_stats(&db).await },
    )
    .await
}

/// Mastodon Rule entities for `instance.rules` — clients render the
/// numbered list on the registration and /about surfaces.
pub(crate) fn rules_json(rules: &[String]) -> Value {
    json!(rules
        .iter()
        .enumerate()
        .map(|(i, text)| json!({"id": (i + 1).to_string(), "text": text}))
        .collect::<Vec<_>>())
}

/// `{base}/api/v1/instance/{name}` when the matching `instance.*_path`
/// is configured, else `None` — the assets route 404s for unset
/// paths, so the entity only advertises URLs that resolve.
pub(crate) fn asset_url(base_url: &str, path: &Option<String>, name: &str) -> Option<String> {
    path.as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|_| format!("{}/api/v1/instance/{name}", base_url.trim_end_matches('/')))
}

/// The `pleroma` block shared by the v1 and v2 instance entities —
/// Akkoma-style capability metadata (`fields_limits`, the VAPID
/// discovery key) a client can read regardless of which entity shape
/// it fetches.
pub(crate) fn pleroma_metadata(config: &crate::config::Config) -> Value {
    let mut features = vec!["pleroma_emoji_reactions", "yonder"];
    if config.events.enabled {
        features.push("events");
    }
    if config.groups.enabled {
        features.push("groups");
    }
    json!({
        "metadata": {
            "features": features,
            "post_formats": ["text/plain", "text/markdown"],
            // Akkoma-style WebPush discovery: clients need the VAPID
            // public key *before* they can create a subscription
            // (`GET /api/v1/push/subscription` only reports it once
            // one exists).
            "vapid_public_key": config.http.vapid_public_key,
            "fields_limits": {
                "max_fields": config.content.max_profile_fields,
                "max_remote_fields": config.content.max_profile_fields,
                "name_length": config.content.max_profile_field_name_length,
                "value_length": config.content.max_profile_field_value_length,
            },
        },
    })
}

/// `urls.streaming_api` — the WebSocket endpoint clients dial. Derived
/// from `federation.base_url` (the origin actually serving the app, so
/// domain-split deployments advertise the host that answers) with the
/// scheme remapped `https`→`wss`/`http`→`ws`; falls back to
/// `wss://{instance.domain}` when the base URL doesn't parse.
pub(crate) fn streaming_api_url(config: &crate::config::Config) -> String {
    let base = crate::activitypub::federation_base_url(config);
    let parsed = url::Url::parse(&base).ok().and_then(|mut u| {
        let scheme = match u.scheme() {
            "https" => "wss".to_string(),
            "http" => "ws".to_string(),
            other => other.to_string(),
        };
        u.set_scheme(&scheme).ok()?;
        Some(u)
    });
    match parsed {
        Some(u) => format!("{}/api/v1/streaming", u.as_str().trim_end_matches('/')),
        None => format!("wss://{}/api/v1/streaming", config.instance.domain),
    }
}

/// Yonder-specific instance extensions, emitted identically on the v1
/// and v2 entities. `single_user` is the personal-instance redirect
/// target (`instance.single_user`) — `null` when unset.
pub(crate) fn yonder_metadata(config: &crate::config::Config) -> Value {
    // Overlay writes skip `Config::validate`, so re-check the username
    // here — an invalid value simply disables the redirect.
    let single_user = config
        .instance
        .single_user()
        .filter(|user| crate::auth::registration::validate_username(config, user).is_ok());
    json!({
        "single_user": single_user,
        // `events.enabled` — the SPA hides the composer event type,
        // the Events nav entry and `/events` when false.
        "events_enabled": config.events.enabled,
        // `groups_enabled` — the SPA exposes group creation/discovery
        // surfaces only while local groups are enabled.
        "groups_enabled": config.groups.enabled,
        // `collections_enabled` — the SPA exposes the save sheet, the
        // Collections page and the profile tab only while the feature
        // gate is on (absent means off for older servers).
        "collections_enabled": config.collections.enabled,
        // Profile-directory gates — global covers the whole known
        // Fediverse, local additionally admits this instance's users.
        "directory_enabled": config.instance.directory_enabled,
        "directory_local_enabled": config.instance.directory_local_enabled,
        // `events_geocoding` — the configured provider name
        // (`nominatim`/`google`) or null; the composer shows address
        // autocomplete only when set (and can attribute Nominatim).
        "events_geocoding": (!matches!(
            config.events.geocoding.provider,
            crate::config::GeocodingProvider::None
        ))
        .then(|| config.events.geocoding.provider.as_str()),
        // `events_map_provider` — `osm`|`google` link target for
        // physical event locations.
        "events_map_provider": config.events.map_provider.as_str(),
    })
}

/// Resolve `instance.contact_url` to a local Account entity for
/// `contact.account` (v2) / `contact_account` (v1). Only `/@user` and
/// `/users/{user}` URLs on this instance's own host resolve — remote
/// or unparseable values stay `null`, the shape Mastodon uses for
/// "no contact account".
pub(crate) async fn contact_account(
    db: &sqlx::PgPool,
    config: &crate::config::Config,
    base_url: &str,
) -> Value {
    let Some(contact) = config.instance.contact_url.as_deref() else {
        return Value::Null;
    };
    let (Ok(contact), Ok(base)) = (
        url::Url::parse(contact),
        url::Url::parse(base_url.trim_end_matches('/')),
    ) else {
        return Value::Null;
    };
    if contact.host_str() != base.host_str() {
        return Value::Null;
    }
    let segments: Vec<&str> = contact
        .path_segments()
        .map(|s| s.collect())
        .unwrap_or_default();
    let username = match segments.as_slice() {
        [acct] if acct.starts_with('@') => &acct[1..],
        ["users", user] => *user,
        _ => return Value::Null,
    };
    match crate::users::account::load_local_by_username(db, username).await {
        Ok(Some(account)) => crate::users::account::to_account(&account, base_url, config),
        _ => Value::Null,
    }
}

/// `GET /api/v1/instance` — public, `MaybeAuth`-eligible.
#[utoipa::path(
    get,
    path = "/api/v1/instance",
    tag = "instance",
    responses((status = 200, description = "Instance information"))
)]
pub async fn instance(State(state): State<Arc<AppState>>) -> Result<Json<Value>> {
    let config = &state.config();
    let base_url = crate::activitypub::federation_base_url(config);
    let (user_count, status_count, domain_count) = instance_stats(&state).await?;

    let mode = config.auth.registration_mode;
    Ok(Json(json!({
        "uri": config.instance.domain,
        "title": config.instance.name,
        "description": config.instance.description,
        "short_description": config.instance.short_description,
        "email": config.instance.contact_email,
        "version": format!("Yonder/{}", env!("CARGO_PKG_VERSION")),
        "urls": {"streaming_api": streaming_api_url(config)},
        "thumbnail": asset_url(&base_url, &config.instance.banner_path, "banner"),
        "stats": {
            "user_count": user_count,
            "status_count": status_count,
            "domain_count": domain_count,
        },
        "languages": config.instance.languages,
        // Mastodon's v1 Instance entity uses scalar booleans; the
        // object-shaped `registrations` block lives on /api/v2/instance.
        "registrations": !matches!(mode, RegistrationMode::Closed),
        "approval_required": matches!(mode, RegistrationMode::ApprovalRequired),
        "invites_enabled": config.auth.invite_links_enabled(),
        "configuration": {
            "statuses": {
                "max_characters": config.content.max_post_length,
                "max_media_attachments": config.media.max_attachments_per_post,
            },
            "media_attachments": {
                "image_size_limit": config.media.max_upload_size,
            },
            "polls": {
                "max_options": config.polls.max_options,
                "max_characters_per_option": config.polls.max_option_chars,
                "min_expiration": 300,
                "max_expiration": config.polls.max_duration_seconds,
            },
            "translation": {"enabled": crate::translation::enabled(&config.content)},
        },
        "contact_account": contact_account(&state.db, config, &base_url).await,
        "rules": rules_json(&config.instance.rules),
        // Akkoma-style capability block: its presence makes clients
        // (Moshidon et al.) treat us as an Akkoma-compatible server —
        // `post_formats` advertises the content_type values
        // `POST /statuses` accepts (markdown is rendered server-side),
        // `pleroma_emoji_reactions` points them at the
        // `/api/v1/pleroma/statuses/{id}/reactions` endpoints.
        "pleroma": pleroma_metadata(config),
        "yonder": yonder_metadata(config),
    })))
}

/// `GET /api/v1/instance/extended_description` — the long-form "about
/// this server" text. 404 when unset, like Mastodon.
#[utoipa::path(
    get,
    path = "/api/v1/instance/extended_description",
    tag = "instance",
    responses(
        (status = 200, description = "ExtendedDescription entity"),
        (status = 404, description = "No extended description", body = crate::error::ErrorBody),
    )
)]
pub async fn extended_description(State(state): State<Arc<AppState>>) -> Result<Json<Value>> {
    let config = state.config();
    let content = config
        .instance
        .extended_description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| Error::NotFound("extended_description".into()))?;
    Ok(Json(json!({
        "updated_at": chrono::Utc::now().to_rfc3339(),
        "content": content,
    })))
}

/// `GET /api/v1/instance/peers` — the domains this server is aware
/// of (Mastodon-compatible): remote account domains ∪ delivery
/// targets ∪ configured relays, minus silence/suspend-blocked
/// domains — Mastodon's `Instance.searchable` semantics keep
/// moderated names from leaking through the listing. Under an active
/// federation allowlist the listing shrinks to the allowed domains
/// for the same reason. Gated by `instance.peers_api_enabled` — off
/// means 404.
#[utoipa::path(
    get,
    path = "/api/v1/instance/peers",
    tag = "instance",
    responses(
        (status = 200, description = "Array of known remote domains"),
        (status = 404, description = "Listing disabled", body = crate::error::ErrorBody),
    )
)]
pub async fn peers(State(state): State<Arc<AppState>>) -> Result<Json<Vec<String>>> {
    if !state.config().instance.peers_api_enabled {
        return Err(Error::NotFound("peers".into()));
    }
    let (cache_key, allowed) = peers_cache_key(&state.db, &state.config()).await?;
    let domains = cached_query(&state, &cache_key, PEERS_TTL, |db| {
        let allowed = allowed.clone();
        async move { load_peers(&db, allowed.as_deref()).await }
    })
    .await?;
    Ok(Json(domains))
}

/// `GET /api/v1/instance/domain_blocks` — the public
/// moderated-instances listing (Mastodon-compatible): domain,
/// severity, `public_comment`; `obfuscate` masks the domain. Gated
/// by `instance.expose_moderated_instances` — off means 404.
#[utoipa::path(
    get,
    path = "/api/v1/instance/domain_blocks",
    tag = "instance",
    responses(
        (status = 200, description = "Array of public DomainBlock"),
        (status = 404, description = "Listing disabled", body = crate::error::ErrorBody),
    )
)]
pub async fn domain_blocks(State(state): State<Arc<AppState>>) -> Result<Json<Value>> {
    if !state.config().instance.expose_moderated_instances {
        return Err(Error::NotFound("domain_blocks".into()));
    }
    let rows = crate::moderation::blocks::list_public(&state.db).await?;
    Ok(Json(json!(rows
        .iter()
        .map(|b| json!({
            "domain": b.domain,
            "severity": b.severity.as_str(),
            "comment": b.public_comment,
        }))
        .collect::<Vec<_>>())))
}

/// `GET /api/v1/instance/logo` — the `instance.logo_path` image,
/// advertised as `icon` in the v2 entity. 404 when unset.
#[utoipa::path(
    get,
    path = "/api/v1/instance/logo",
    tag = "instance",
    responses(
        (status = 200, description = "Instance logo image"),
        (status = 404, description = "No logo configured", body = crate::error::ErrorBody),
    )
)]
pub async fn logo(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse> {
    serve_asset(state.config().instance.logo_path.as_deref()).await
}

/// `GET /api/v1/instance/banner` — the `instance.banner_path` image,
/// advertised as `thumbnail` in both entities. 404 when unset.
#[utoipa::path(
    get,
    path = "/api/v1/instance/banner",
    tag = "instance",
    responses(
        (status = 200, description = "Instance banner image"),
        (status = 404, description = "No banner configured", body = crate::error::ErrorBody),
    )
)]
pub async fn banner(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse> {
    serve_asset(state.config().instance.banner_path.as_deref()).await
}

/// Read the admin-configured file off disk on every request — an
/// overlay path change or a replaced file takes effect without a
/// restart. The path itself is trusted (admin-only config), but only
/// known image extensions get an image MIME.
async fn serve_asset(path: Option<&str>) -> Result<impl IntoResponse> {
    let path = path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| Error::NotFound("instance_asset".into()))?;
    let bytes = tokio::fs::read(path).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::NotFound("instance_asset".into()),
        _ => Error::Io(e),
    })?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        asset_content_type(path)
            .and_then(|ct| HeaderValue::from_str(ct).ok())
            .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream")),
    );
    if asset_content_type(path) == Some("image/svg+xml") {
        // An SVG is a document — a direct navigation would run its
        // embedded script on the instance origin.
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'"),
        );
    }
    // The URL is stable while the file beneath it can change —
    // short public cache, never `immutable`.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok((StatusCode::OK, headers, bytes))
}

/// MIME by file extension — raster image types plus SVG/ICO.
fn asset_content_type(path: &str) -> Option<&'static str> {
    match path.rsplit('.').next()? {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        "avif" => Some("image/avif"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn streaming_api_defaults_to_instance_domain() {
        let mut config = Config::default();
        config.instance.domain = "example.com".into();
        assert_eq!(
            streaming_api_url(&config),
            "wss://example.com/api/v1/streaming"
        );
    }

    #[test]
    fn streaming_api_follows_base_url_scheme_and_port() {
        let mut config = Config::default();
        config.instance.domain = "example.com".into();
        config.federation.base_url = Some("https://social.example.com:8443/".into());
        assert_eq!(
            streaming_api_url(&config),
            "wss://social.example.com:8443/api/v1/streaming"
        );
        config.federation.base_url = Some("http://localhost:3000".into());
        assert_eq!(
            streaming_api_url(&config),
            "ws://localhost:3000/api/v1/streaming"
        );
    }
}
