//! `/api/v1/preferences` (Mastodon-compatible read) and
//! `/api/v1/yonder/settings` (extension GET/PATCH) — the epic-10
//! user-settings API. Domain logic lives in [`crate::users::settings`];
//! handlers stay thin.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::Value;

use crate::{
    auth::scopes::require_scope,
    http::{middleware::auth::AuthContext, AppState},
    users::settings,
    Result,
};

/// `GET /api/v1/preferences` — the Mastodon Preferences entity. Native
/// keys at top level; nonstandard settings under `yonder` (same object
/// as `GET /api/v1/yonder/settings`).
#[utoipa::path(
    get,
    path = "/api/v1/preferences",
    tag = "settings",
    responses(
        (status = 200, description = "The authenticated user's preferences"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "Scope gate", body = crate::error::ErrorBody),
    )
)]
pub async fn preferences(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    headers: HeaderMap,
) -> Result<Response> {
    require_scope(&state.config(), &auth, "read:accounts")?;
    let user_settings = settings::load(&state.db, auth.user_id).await?;
    Ok(with_frontend_cookie(
        &state.config(),
        user_settings.frontend.as_deref(),
        Json(user_settings.preferences_json(
            &state.config(),
            settings::accept_language(&headers).as_deref(),
        )),
    ))
}

/// Attach the `yonder_frontend` cookie mirroring the user's frontend
/// choice — page loads carry no bearer token, so this cookie is how
/// the SPA fallback learns which frontend to serve. Emitted on every
/// settings read/write so it self-heals (fresh login, stale value).
fn with_frontend_cookie(
    config: &crate::config::Config,
    frontend: Option<&str>,
    body: Json<Value>,
) -> Response {
    let cookie = crate::http::frontend::frontend_set_cookie(config, frontend);
    ([(header::SET_COOKIE, cookie)], body).into_response()
}

/// `GET /api/v1/yonder/settings` — every non-Mastodon-native setting,
/// in the same shape as `CredentialAccount.yonder.settings`.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/settings",
    tag = "settings",
    responses(
        (status = 200, description = "The authenticated user's yonder settings"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "Scope gate", body = crate::error::ErrorBody),
    )
)]
pub async fn get_settings(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    headers: HeaderMap,
) -> Result<Response> {
    require_scope(&state.config(), &auth, "read:accounts")?;
    let user_settings = settings::load(&state.db, auth.user_id).await?;
    Ok(with_frontend_cookie(
        &state.config(),
        user_settings.frontend.as_deref(),
        Json(user_settings.yonder_json(
            &state.config(),
            settings::accept_language(&headers).as_deref(),
        )),
    ))
}

/// OpenAPI shape of `PATCH /api/v1/yonder/settings` (all fields
/// optional; `null` resets to the BOOTSTRAP default).
#[derive(Debug, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct SettingsPatchSchema {
    /// UI language (`en`/`es`/`it`/`de`/`ar`; `null` = follow system).
    pub interface_language: Option<String>,
    /// Default posting language (same set; `null` = app language).
    pub default_posting_language: Option<String>,
    /// Default post visibility.
    pub default_visibility: Option<String>,
    /// Mark new statuses sensitive by default.
    pub default_sensitive: Option<bool>,
    /// Default post content type (`text/plain`/`text/markdown`;
    /// `null` = instance default).
    pub default_content_type: Option<String>,
    /// `light`/`dark`/`system` (`null` = system).
    pub theme: Option<String>,
    /// `#rrggbb` accent color (`null` = instance default).
    pub accent: Option<String>,
    /// Alternative frontend name (`null` = instance default).
    pub frontend: Option<String>,
    /// Drop notifications from strangers.
    pub block_stranger_notifications: Option<bool>,
    /// Auto-delete posts after N days (`0`/`null` = never).
    pub scheduled_deletion_days: Option<i32>,
    /// Keep posts with at least N favourites when auto-deleting old
    /// posts (`null` = no threshold).
    pub auto_delete_min_favourites: Option<i32>,
    /// Keep posts with at least N boosts when auto-deleting old posts
    /// (`null` = no threshold).
    pub auto_delete_min_reblogs: Option<i32>,
    /// Show which app authored a post.
    pub show_app_display: Option<bool>,
    /// Include public posts in search results.
    pub include_public_posts_in_search: Option<bool>,
    /// Opt into the instance profile directory.
    pub directory_opt_in: Option<bool>,
    /// FEP-400e collection consent (`everyone`/`followers`/`nobody`).
    pub can_collect: Option<String>,
    /// FEP-044f quote consent (`anyone`/`followers`/`local`/`mentioned`/`nobody`).
    pub quote_policy: Option<String>,
    /// Reply consent (`anyone`/`followers`/`local`/`mentioned`/`nobody`).
    pub reply_policy: Option<String>,
    /// Always expand CW'd content (`false` = show warning).
    pub cw_always_expand: Option<bool>,
    /// Hide posts in these languages from timelines.
    pub filter_languages: Option<Vec<String>>,
    /// Per-event email notification toggles (partial objects merge).
    pub email_notifications: Option<EmailNotificationsSchema>,
}

/// The `email_notifications` object shape.
#[derive(Debug, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct EmailNotificationsSchema {
    pub follow: Option<bool>,
    pub follow_request: Option<bool>,
    pub reblog: Option<bool>,
    pub favourite: Option<bool>,
    pub mention: Option<bool>,
    pub quote: Option<bool>,
}

/// `PATCH /api/v1/yonder/settings` — partial update; returns the same
/// object as the GET. Unknown keys and invalid values are 422.
#[utoipa::path(
    patch,
    path = "/api/v1/yonder/settings",
    tag = "settings",
    request_body = SettingsPatchSchema,
    responses(
        (status = 200, description = "Updated yonder settings"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "Scope or account-state gate", body = crate::error::ErrorBody),
        (status = 422, description = "Validation failure", body = crate::error::ErrorBody),
    )
)]
pub async fn patch_settings(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    let patch = settings::parse_patch(&state.config(), &body)?;
    let before = settings::load(&state.db, auth.user_id).await?;
    settings::save(&state.db, &auth, &patch).await?;
    let user_settings = settings::load(&state.db, auth.user_id).await?;
    // A stricter `can_collect` retracts consent for posts already
    // sitting in shared collections — the reconcile job diffes and
    // removes them, and the actor document cache must not keep
    // serving the old policy.
    if settings::can_collect_rank(&user_settings.can_collect)
        > settings::can_collect_rank(&before.can_collect)
    {
        // Enqueue even while the feature is currently disabled: the job
        // itself no-ops in that configuration, but if it is enabled before
        // the queue drains, consent narrowing is not silently skipped.
        if let Err(e) = state
            .dispatcher
            .enqueue(
                crate::jobs::JobKind::CollectionReconcile,
                serde_json::json!({"kind": "can_collect", "author_id": auth.account_id}),
            )
            .await
        {
            tracing::warn!(error = %e, "can_collect reconcile enqueue failed");
        }
        invalidate_actor_document(&state, auth.account_id).await;
    }
    Ok(with_frontend_cookie(
        &state.config(),
        user_settings.frontend.as_deref(),
        Json(user_settings.yonder_json(
            &state.config(),
            settings::accept_language(&headers).as_deref(),
        )),
    ))
}

/// Drop the cached actor document (and handler, which caches the
/// ActorConfig feeding it) so the next signed fetch re-renders with
/// the current `canCollect` policy — the same invalidation a remote
/// move performs, scoped to the actor document alone. Best-effort:
/// federation-less setups have no cache to clear.
async fn invalidate_actor_document(state: &Arc<AppState>, account_id: i64) {
    let Some(ap) = state.ap.as_ref() else {
        return;
    };
    let username: Option<String> =
        sqlx::query_scalar("SELECT username FROM accounts WHERE id = $1 AND domain IS NULL")
            .bind(account_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    let Some(username) = username else {
        return;
    };
    crate::activitypub::actors::invalidate_handlers(&ap.handlers, Some(&username));
    ap.core
        .doc_cache
        .invalidate_prefix(&[pubby_sdk::cache::actor_document_key_for(&username)]);
}
