//! `/api/v1/accounts` — registration (Mastodon `POST /api/v1/accounts`),
//! `verify_credentials`, the profile-page reads (`GET /{id}`,
//! `GET /{id}/statuses` — epic 18), and the `verify_email` token
//! endpoint.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Uri},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    activitypub::REMOTE_ACTOR_STALE_SECONDS,
    auth::{registration, scopes::require_scope, tokens},
    http::{
        middleware::auth::{bearer_token, AuthContext, MaybeAuth},
        paginate, AppState,
    },
    timelines::{Filters, TimelineScope},
    users::{account as account_mapper, profile, settings},
    Error, Result,
};

/// `POST /api/v1/accounts` — register. An optional bearer **app token**
/// (client_credentials) binds the returned user token to that app;
/// anonymous registration is allowed.
#[utoipa::path(
    post,
    path = "/api/v1/accounts",
    tag = "accounts",
    request_body = registration::RegisterParams,
    responses(
        (status = 200, description = "Account created; returns an access token"),
        (status = 401, description = "Invalid app token", body = crate::error::ErrorBody),
        (status = 403, description = "Registrations closed", body = crate::error::ErrorBody),
        (status = 422, description = "Validation failure", body = crate::error::ErrorBody),
    )
)]
pub async fn register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Json(params): Json<registration::RegisterParams>,
) -> Result<Json<Value>> {
    // App token (client_credentials, user_id NULL) — a dedicated lookup,
    // not the user-only AuthContext. A presented-but-invalid token 401s;
    // infrastructure errors propagate as 5xx (a DB outage isn't a bad
    // token).
    let app = match bearer_token(&headers, &uri) {
        Some(raw) => Some(
            tokens::resolve_app_token(&state, &raw)
                .await?
                .ok_or(Error::Unauthorized)?,
        ),
        None => None,
    };

    // Account + actor + first token pair commit in one transaction.
    let (registered, issued) = registration::register(&state, &params, app.as_ref()).await?;
    // `verification_pending` rides on the token entity so the SPA can
    // show "check your email" — with `require_email_verification` on,
    // writes stay gated until `verify_email` consumes the token, and
    // without this flag the client has no way to explain the 403s.
    let mut body = tokens::token_entity(&issued);
    body["verification_pending"] = json!(registered.verification_pending);
    Ok(Json(body))
}

/// `GET /api/v1/accounts/verify_credentials` — the caller's Account entity.
#[utoipa::path(
    get,
    path = "/api/v1/accounts/verify_credentials",
    tag = "accounts",
    responses(
        (status = 200, description = "The authenticated account"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn verify_credentials(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    credential_account(
        &state,
        &auth,
        settings::accept_language(&headers).as_deref(),
    )
    .await
}

/// The CredentialAccount entity: `to_account` plus the own-account
/// `source` block and the `yonder.settings` extension — shared by
/// `verify_credentials` and `update_credentials`.
///
/// `source.language`/`source.privacy`/`source.sensitive` are the
/// Mastodon *posting* defaults: `language` resolves stored posting
/// language → stored interface language → `Accept-Language` →
/// `i18n.fallback_locale` (see [`settings::effective_language`]).
async fn credential_account(
    state: &Arc<AppState>,
    auth: &AuthContext,
    accept_language: Option<&str>,
) -> Result<Json<Value>> {
    let account = account_mapper::load(&state.db, auth.account_id)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))?;
    let user_settings = settings::load(&state.db, auth.user_id).await?;
    let base_url = crate::activitypub::federation_base_url(&state.config());
    let mut entity =
        account_mapper::account_entity(&state.db, &state.config(), &base_url, &account).await?;
    entity["source"] = json!({
        "privacy": settings::public_visibility(&user_settings.default_visibility),
        "sensitive": user_settings.default_sensitive,
        "language": settings::effective_language(
            user_settings.default_language.as_deref(),
            user_settings.locale.as_deref(),
            accept_language,
            &state.config(),
        ),
        "content_type": user_settings.effective_content_type(&state.config()),
        "note": account.bio.clone().unwrap_or_default(),
        "fields": account_mapper::source_fields(&account.profile_fields),
    });
    // Mastodon positions these on the CredentialAccount top level,
    // not inside `source`.
    entity["hide_collections"] = json!(user_settings.hide_network);
    entity["indexable"] = json!(user_settings.indexable);
    entity["yonder"]["settings"] = user_settings.yonder_json(&state.config(), accept_language);
    // `yonder.role` feeds the SPA's staff-only UI; the top-level
    // `role` keeps Mastodon compatibility (permission bits are not
    // modeled — the object is a name carrier). Mastodon serializes
    // the bitmask as a decimal string, so "0" rather than "".
    entity["yonder"]["role"] = json!(auth.role);
    // Lets the SPA surface "confirm your email" before the first
    // gated write 403s — `false` when verification isn't enforced.
    entity["yonder"]["verification_pending"] = json!(
        crate::auth::scopes::requires_email_verification(&state.config()) && !auth.email_verified
    );
    entity["role"] = json!({
        "id": auth.role,
        "name": auth.role,
        "permissions": "0",
        "color": "",
    });
    Ok(Json(entity))
}

/// `PATCH /api/v1/accounts/update_credentials` — edit the caller's
/// profile (display name, bio, avatar/header, ordered fields, and the
/// `locked`/`bot`/`discoverable` flags). Accepts
/// `multipart/form-data` (file uploads), `application/x-www-form-urlencoded`
/// and `application/json` (no files). Returns the CredentialAccount.
#[utoipa::path(
    patch,
    path = "/api/v1/accounts/update_credentials",
    tag = "accounts",
    request_body(content_type = "application/json", content = crate::users::profile::UpdateCredentialsSchema),
    responses(
        (status = 200, description = "Updated CredentialAccount"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "Scope or account-state gate", body = crate::error::ErrorBody),
        (status = 413, description = "Body exceeds the upload limit", body = crate::error::ErrorBody),
        (status = 422, description = "Validation failure", body = crate::error::ErrorBody),
    )
)]
pub async fn update_credentials(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    let accept_language = settings::accept_language(request.headers());
    let params = profile::parse_request(&state, request).await?;
    profile::update_profile(&state, &auth, params).await?;
    credential_account(&state, &auth, accept_language.as_deref()).await
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct VerifyEmailParams {
    pub token: String,
}

/// `POST /api/v1/accounts/verify_email` — consume an emailed token.
#[utoipa::path(
    post,
    path = "/api/v1/accounts/verify_email",
    tag = "accounts",
    request_body = VerifyEmailParams,
    responses(
        (status = 200, description = "Email verified"),
        (status = 422, description = "Invalid or expired token", body = crate::error::ErrorBody),
    )
)]
pub async fn verify_email(
    State(state): State<Arc<AppState>>,
    Json(params): Json<VerifyEmailParams>,
) -> Result<Json<Value>> {
    if !registration::verify_email(&state, &params.token).await? {
        return Err(Error::Validation("invalid or expired token".into()));
    }
    Ok(Json(json!({ "verified": true })))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ResetPasswordParams {
    /// One-time token from the `/auth/password-reset/{token}` link.
    pub token: String,
    /// Replacement password (minimum 8 characters).
    pub new_password: String,
}

/// `POST /api/v1/accounts/password_reset` — consume an emailed reset
/// token. Anonymous by design: this is the account-recovery flow, so
/// no bearer credential is required or trusted. A successful reset
/// revokes every existing token and session for the account.
#[utoipa::path(
    post,
    path = "/api/v1/accounts/password_reset",
    tag = "accounts",
    request_body = ResetPasswordParams,
    responses(
        (status = 200, description = "Password reset; all existing sessions revoked"),
        (status = 422, description = "Invalid/expired token or invalid password", body = crate::error::ErrorBody),
    )
)]
pub async fn redeem_password_reset(
    State(state): State<Arc<AppState>>,
    Json(params): Json<ResetPasswordParams>,
) -> Result<Json<Value>> {
    if !crate::auth::password::reset_password_with_token(
        &state,
        &params.token,
        &params.new_password,
    )
    .await?
    {
        return Err(Error::Validation("invalid or expired token".into()));
    }
    Ok(Json(json!({ "reset": true })))
}

// ---------------------------------------------------------------------------
// Profile pages (epic 18)
// ---------------------------------------------------------------------------

/// Actor rows older than this get a background `RemoteActorFetch`
/// enqueue — the stored row is served meanwhile (best-effort
/// freshness, matching the rest of the codebase's eventual
/// consistency for remote data). The scheduled stale-actor sweep
/// (`federation.remote_actor_refresh_schedule`) shares the window.
const REMOTE_REFRESH_AFTER_SECONDS: i64 = REMOTE_ACTOR_STALE_SECONDS;

/// One `RemoteActorFetch` enqueue per stale actor per this window —
/// the flag covers the pending fetch so a burst of reads on a hot
/// stale profile can't flood the queue (the job is idempotent; the
/// dedup is queue pressure, not correctness).
const REFRESH_ENQUEUE_THROTTLE_SECONDS: usize = 300;

/// Load the profile's account row and apply the public-read rules:
/// missing and deleted accounts read as 404; suspended accounts
/// still load — the entity carries `suspended: true` and the SPA
/// shows a tombstone-style badge (like Mastodon's `{suspended}`
/// tombstone, but keeping the profile fields readable).
async fn load_public_account(state: &AppState, id: i64) -> Result<account_mapper::AccountRow> {
    account_mapper::load(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))
}

/// For remote accounts, enqueue a `RemoteActorFetch` when the
/// `actor_cache` row is stale or absent. Never fails the read — a
/// federation hiccup shouldn't 5xx a profile page.
async fn maybe_refresh_remote(state: &AppState, account: &account_mapper::AccountRow) {
    // `urn:` actor ids are pseudo-actors (Webmention sources) — they
    // have no AP document to refresh.
    if account.domain.is_none() || account.actor_id.starts_with("urn:") || state.ap.is_none() {
        return;
    }
    let fresh: Option<chrono::DateTime<chrono::Utc>> =
        match sqlx::query_scalar("SELECT fetched_at FROM actor_cache WHERE actor_id = $1")
            .bind(&account.actor_id)
            .fetch_optional(&state.db)
            .await
        {
            Ok(fresh) => fresh,
            // A failed lookup maps to "stale" — the benign direction
            // (worst case an extra refresh job) — but the error must
            // not be swallowed silently.
            Err(e) => {
                tracing::warn!(
                    actor_id = %account.actor_id,
                    error = %e,
                    "actor_cache lookup failed — treating as stale"
                );
                None
            }
        };
    let stale = fresh
        .map(|t| (chrono::Utc::now() - t).num_seconds() > REMOTE_REFRESH_AFTER_SECONDS)
        .unwrap_or(true);
    if !stale && !counters_refresh_due(&state.db, account.id).await {
        return;
    }
    // The fetch job stamps `remote_network_syncs` on failure ('actor')
    // and on 404/410 ('actor_gone'); a recent marker suppresses the
    // re-enqueue so a dead actor doesn't spawn a new retry cycle on
    // every profile read — the in-flight job's own retries cover
    // transient failures.
    if crate::activitypub::storage::fetch_markers_fresh(&state.db, account.id).await {
        return;
    }
    let domain = crate::activitypub::moderation::actor_domain(&account.actor_id)
        .or_else(|| account.domain.clone());
    let config = state.config();
    if !crate::jobs::remote_gate::enqueue_allowed(
        &state.redis,
        &config.jobs,
        domain.as_deref(),
        crate::jobs::remote_gate::GateClass::Bulk,
        "actor_fetch",
    )
    .await
    {
        return;
    }
    if !claim_refresh_slot(state, &account.actor_id).await {
        return;
    }
    if let Err(e) = state
        .dispatcher
        .enqueue(
            crate::jobs::JobKind::RemoteActorFetch,
            json!({ "actor_url": account.actor_id }),
        )
        .await
    {
        tracing::warn!(actor_id = %account.actor_id, error = %e, "remote actor refresh enqueue failed");
        // The enqueue never landed — release the flag so the next
        // read retries instead of waiting out the throttle TTL.
        clear_refresh_slot(state, &account.actor_id).await;
    }
}

/// Whether the remote counters refresh is due: the `counters` marker
/// (stamped by `RemoteActorFetch`) is absent or older than the network
/// TTL. Counters live on their own cadence — a fresh `actor_cache` row
/// does not imply `totalItems` were ever read, so first-seen accounts
/// would otherwise show zeroed followers/following/posts counters for
/// the whole actor-refresh window. `true` on error — the benign
/// direction is an extra enqueue.
async fn counters_refresh_due(db: &sqlx::PgPool, account_id: i64) -> bool {
    let t: Option<chrono::DateTime<chrono::Utc>> = match sqlx::query_scalar(
        "SELECT synced_at FROM remote_network_syncs \
         WHERE account_id = $1 AND direction = 'counters'",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(account_id, error = %e, "counters marker lookup failed");
            None
        }
    };
    t.map(|t| {
        (chrono::Utc::now() - t).num_seconds() > crate::social::follows::REMOTE_NETWORK_TTL_SECONDS
    })
    .unwrap_or(true)
}

/// One `VerifyProfileLinks` attempt per account per window — a
/// permanently unreachable field URL must not re-fetch on every
/// profile read. Edits and actor refreshes re-verify independently
/// of this flag (their fields may have changed).
const VERIFY_FIELDS_READ_THROTTLE_SECONDS: usize = 900;

/// Enqueue `VerifyProfileLinks` when a link-valued field carries no
/// `verified_at` stamp. Remote rows that never passed through a
/// verification enqueue are covered (actor upserts predate the job,
/// `attachment`-less partial docs, and the 0028 backfill); local rows
/// benefit the same way — a field added before its target page gained
/// the `rel="me"` backlink would otherwise wait for the daily sweep.
/// Fresh ingest/refresh and field-edit paths enqueue it themselves;
/// this catches the rest. Never fails the read.
async fn maybe_verify_fields(state: &AppState, account: &account_mapper::AccountRow) {
    let Some(fields) = account.profile_fields.as_array() else {
        return;
    };
    let unverified = fields.iter().any(|e| {
        e.get("verified_at").map(|v| v.is_null()).unwrap_or(true)
            && crate::users::profile::field_verify_url(&state.config(), e).is_some()
    });
    if !unverified {
        return;
    }
    let flag = state.redis.key(&format!("verify-fields:{}", account.id));
    let claimed = match state.redis.conn().await {
        Ok(mut conn) => redis::cmd("SET")
            .arg(&flag)
            .arg("1")
            .arg("NX")
            .arg("EX")
            .arg(VERIFY_FIELDS_READ_THROTTLE_SECONDS)
            .query_async::<Option<String>>(&mut *conn)
            .await
            .map(|c| c.is_some())
            .unwrap_or_else(|e| {
                tracing::warn!(account_id = account.id, error = %e, "field-verify throttle check failed");
                false
            }),
        Err(e) => {
            tracing::warn!(account_id = account.id, error = %e, "redis unavailable — skipping field verify");
            false
        }
    };
    if !claimed {
        return;
    }
    // Forced: the 1h flag above is already the throttle — letting the
    // 60 s coalescing flag swallow this enqueue would leave the fields
    // unverified until the flag lapses.
    if let Err(e) = crate::users::profile::enqueue_verification_forced(
        &state.redis,
        &state.config().jobs,
        account.id,
    )
    .await
    {
        tracing::warn!(account_id = account.id, error = %e, "field verify enqueue failed");
        let Ok(mut conn) = state.redis.conn().await else {
            return;
        };
        let _: redis::RedisResult<()> = redis::cmd("DEL").arg(&flag).query_async(&mut *conn).await;
    }
}

/// Claim the throttle flag for `actor_id`: `true` when this caller
/// owns the slot and should enqueue; `false` when another recent read
/// holds it or Redis is unavailable — the dispatcher lives on the
/// same Redis, so a down pool means the enqueue would fail anyway.
async fn claim_refresh_slot(state: &AppState, actor_id: &str) -> bool {
    let flag = state.redis.key(&format!("actor-refresh:{actor_id}"));
    let mut conn = match state.redis.conn().await {
        Ok(conn) => conn,
        Err(e) => {
            tracing::warn!(
                actor_id,
                error = %e,
                "redis unavailable — skipping remote actor refresh"
            );
            return false;
        }
    };
    match redis::cmd("SET")
        .arg(&flag)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(REFRESH_ENQUEUE_THROTTLE_SECONDS)
        .query_async::<Option<String>>(&mut *conn)
        .await
    {
        Ok(claimed) => claimed.is_some(),
        Err(e) => {
            tracing::warn!(actor_id, error = %e, "remote actor refresh throttle check failed");
            false
        }
    }
}

/// Release the throttle flag — used after a failed enqueue so the next
/// read retries instead of waiting out the TTL. Best-effort.
async fn clear_refresh_slot(state: &AppState, actor_id: &str) {
    let flag = state.redis.key(&format!("actor-refresh:{actor_id}"));
    let Ok(mut conn) = state.redis.conn().await else {
        return;
    };
    let _: redis::RedisResult<()> = redis::cmd("DEL").arg(&flag).query_async(&mut *conn).await;
}

/// `GET /api/v1/accounts/{id}` — the public Account entity behind the
/// profile page header (avatar, banner, counters, verified fields,
/// joined date, `locked`/`bot`, `moved`).
#[utoipa::path(
    get,
    path = "/api/v1/accounts/{id}",
    tag = "accounts",
    params(("id" = String, Path, description = "Account id")),
    responses(
        (status = 200, description = "The account"),
        (status = 404, description = "Missing or deleted account", body = crate::error::ErrorBody),
    )
)]
pub async fn get_account(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    _auth: MaybeAuth,
) -> Result<Json<Value>> {
    Ok(Json(public_account_entity(&state, id).await?))
}

/// The public Account entity for `id` — the exact payload of
/// `GET /api/v1/accounts/{id}` (public-read rules, bounded remote
/// refresh, `last_status_at`). Shared with [`lookup`] so a handle
/// resolves to precisely what the numeric-id route serves.
async fn public_account_entity(state: &AppState, id: i64) -> Result<Value> {
    let account = load_public_account(state, id).await?;
    maybe_refresh_remote(state, &account).await;
    maybe_verify_fields(state, &account).await;
    let base_url = crate::activitypub::federation_base_url(&state.config());
    let mut entity =
        account_mapper::account_entity(&state.db, &state.config(), &base_url, &account).await?;
    let last_status: Option<chrono::NaiveDate> = sqlx::query_scalar(
        "SELECT max(created_at)::date FROM statuses \
         WHERE account_id = $1 AND NOT tombstone",
    )
    .bind(account.id)
    .fetch_one(&state.db)
    .await?;
    entity["last_status_at"] = last_status
        .map(|d| json!(d.to_string()))
        .unwrap_or(Value::Null);
    Ok(entity)
}

/// `GET /api/v1/accounts/lookup?acct=` — resolve a handle to the same
/// Account entity `GET /accounts/{id}` serves (epic 25). Anonymous-
/// capable like the profile reads (not gated by
/// `search.unauthenticated_enabled`); counted against the `search`
/// bucket at the router.
///
/// Accepted `acct` shapes: `user`, `@user`, `user@domain`,
/// `@user@domain` (the search-only `!group@domain` sigil is rejected);
/// a domain equal to `instance.domain` normalizes to
/// the bare local handle (local rows carry `domain IS NULL`).
///
/// Error contract the SPA relies on: malformed or missing `acct` →
/// 422; a local or DB-known miss → 404; an unknown remote handle →
/// **401 only when sign-in is the missing gate** (anonymous +
/// `search.remote_fetch` on + federation up — the SPA renders a
/// sign-in hint) and 404 when remote resolution is disabled or
/// federation is down (signing in cannot help). Anonymous requests
/// never reach WebFinger/`lookup_fqn`.
#[utoipa::path(
    get,
    path = "/api/v1/accounts/lookup",
    tag = "accounts",
    params(("acct" = String, Query, description = "Handle: user, @user, user@domain or @user@domain")),
    responses(
        (status = 200, description = "The account"),
        (status = 401, description = "Sign-in would allow a remote lookup", body = crate::error::ErrorBody),
        (status = 404, description = "Missing or deleted account", body = crate::error::ErrorBody),
        (status = 422, description = "Missing or malformed acct", body = crate::error::ErrorBody),
        (status = 429, description = "Rate limited", body = crate::error::ErrorBody),
    )
)]
pub async fn lookup(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    let acct = params
        .get("acct")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Validation("acct is required".into()))?;
    // The Threadiverse `!group@domain` sigil is a search extension;
    // Mastodon's account lookup grammar does not accept it.
    if acct.starts_with('!') {
        return Err(Error::Validation("invalid acct".into()));
    }
    // `user@<our-domain>` is the local account — normalize to the
    // bare handle *before* full parsing: local rows carry
    // `domain IS NULL`, and the instance domain may fail the
    // `plausible_domain` grammar anyway (`localhost` on dev boxes).
    // Normalizing first also guarantees we never WebFinger our own
    // host.
    let body = acct.strip_prefix('@').unwrap_or(acct);
    let normalized = match body.rsplit_once('@') {
        Some((user, d)) if d.eq_ignore_ascii_case(&state.config().instance.domain) => {
            user.to_string()
        }
        _ => acct.to_string(),
    };
    let (username, domain) = crate::search::params::parse_acct(&normalized)?;

    let id: Option<i64> = match &domain {
        None => {
            sqlx::query_scalar(
                "SELECT id FROM accounts \
                 WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL",
            )
            .bind(&username)
            .fetch_optional(&state.db)
            .await?
        }
        Some(d) => {
            sqlx::query_scalar(
                "SELECT id FROM accounts \
                 WHERE lower(username) = lower($1) AND lower(domain) = lower($2) \
                   AND deleted_at IS NULL",
            )
            .bind(&username)
            .bind(d)
            .fetch_optional(&state.db)
            .await?
        }
    };
    if let Some(id) = id {
        // Same render path as `get_account` — no search-visibility
        // filtering (a muted/blocked account must stay reachable so
        // the viewer can unmute it).
        return Ok(Json(public_account_entity(&state, id).await?));
    }

    let Some(domain) = domain else {
        return Err(Error::NotFound("account".into()));
    };
    // Unknown remote handle: a remote fetch needs the same gates as
    // search resolution — authenticated + `remote_fetch` + federation.
    let fetch_enabled = state.config().search.remote_fetch && state.ap.is_some();
    if !fetch_enabled {
        return Err(Error::NotFound("account".into()));
    }
    let Some(_authed) = &auth.0 else {
        // Authentication is the only missing gate — the SPA prompts
        // sign-in rather than rendering "not found".
        return Err(Error::Unauthorized);
    };
    match crate::search::resolve::lookup_fqn(&state, &username, &domain, false).await? {
        Some(id) => Ok(Json(public_account_entity(&state, id).await?)),
        None => Err(Error::NotFound("account".into())),
    }
}

/// `GET /api/v1/accounts/{id}/statuses` — the profile's content tabs:
/// posts (with `exclude_replies`/`exclude_reblogs` flags), media
/// (`only_media=true`) and the pinned list (`pinned=true`).
#[utoipa::path(
    get,
    path = "/api/v1/accounts/{id}/statuses",
    tag = "accounts",
    params(
        ("id" = String, Path, description = "Account id"),
        ("only_media" = Option<bool>, Query, description = "Only statuses with media"),
        ("exclude_replies" = Option<bool>, Query, description = "Hide replies (self-replies stay)"),
        ("exclude_reblogs" = Option<bool>, Query, description = "Hide boosts"),
        ("pinned" = Option<bool>, Query, description = "Only pinned statuses"),
        ("max_id" = Option<String>, Query, description = "Return statuses older than this id"),
        ("min_id" = Option<String>, Query, description = "Return statuses immediately newer than this id"),
        ("since_id" = Option<String>, Query, description = "Alias of min_id"),
        ("limit" = Option<i64>, Query, description = "Page size (1-40, default 20)")
    ),
    responses(
        (status = 200, description = "Page of statuses, newest first (Link header carries cursors)"),
        (status = 404, description = "Missing or deleted account", body = crate::error::ErrorBody),
    )
)]
pub async fn account_statuses(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    auth: MaybeAuth,
    uri: Uri,
    Query(params): Query<HashMap<String, String>>,
) -> Result<(HeaderMap, Json<Value>)> {
    if let Some(a) = &auth.0 {
        require_scope(&state.config(), a, "read:statuses")?;
    }
    let account = load_public_account(&state, id).await?;
    let scope = TimelineScope::Account {
        account_id: account.id,
    };
    let viewer = auth.0.as_ref().map(|a| a.account_id);
    let app_name = auth.0.as_ref().and_then(|a| a.app_name.as_deref());
    let rules = match viewer {
        Some(v) => {
            crate::filters::rules::load_active(&state.db, v, crate::filters::FilterContext::Account)
                .await?
        }
        None => Vec::new(),
    };
    let filters = Filters {
        viewer,
        only_media: super::timelines::truthy(&params, "only_media"),
        exclude_replies: super::timelines::truthy(&params, "exclude_replies"),
        exclude_reblogs: super::timelines::truthy(&params, "exclude_reblogs"),
        hide: crate::filters::apply::hide_clause(&rules),
        ..Default::default()
    };
    let page = paginate::parse(&params);
    let pinned = super::timelines::truthy(&params, "pinned");
    let rows = if pinned {
        // Pin order is `status_pins.idx`, not status id — resolve the
        // ids first, then re-validate visibility through the shared
        // WHERE so a pinned followers-only post still hides from
        // strangers. The pin set is capped (`max_pinned_posts`), so
        // Mastodon returns it as one list: no LIMIT, no Link cursors.
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT status_id FROM status_pins WHERE account_id = $1 ORDER BY idx, status_id",
        )
        .bind(account.id)
        .fetch_all(&state.db)
        .await?;
        crate::timelines::query::fetch_by_ids(&state.db, &scope, &filters, &ids).await?
    } else {
        crate::timelines::query::fetch(&state.db, &scope, &filters, &page).await?
    };
    let mut ctx = crate::posts::PostContext::new(&state);
    ctx.set_client_app(app_name);
    let mut out = crate::posts::entity::status_entities(&ctx, &rows, viewer).await?;
    crate::filters::apply::attach_filtered(&state.db, &rules, &rows, &mut out).await?;
    let headers = if pinned {
        HeaderMap::new()
    } else {
        let cursors = crate::timelines::query::cursors(&rows);
        paginate::headers(&state.config(), &uri, &params, &cursors, page.limit)
    };
    Ok((headers, Json(json!(out))))
}

/// `GET /api/v1/accounts/search?q=` — account-only search (the
/// mobile apps' "add to list" picker). Thin wrapper over the shared
/// search service pinned to `type=accounts`.
#[utoipa::path(
    get,
    path = "/api/v1/accounts/search",
    tag = "accounts",
    params(
        ("q" = String, Query, description = "Search query"),
        ("limit" = Option<i64>, Query, description = "Max results (default 40)"),
        ("offset" = Option<i64>, Query, description = "Skip the first n results"),
        ("resolve" = Option<bool>, Query, description = "Attempt remote lookup"),
        ("following" = Option<bool>, Query, description = "Only accounts the caller follows")
    ),
    responses(
        (status = 200, description = "Array of Account entities"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 422, description = "Missing query", body = crate::error::ErrorBody),
    )
)]
pub async fn search_accounts(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read:search")?;
    let mut params = params;
    params.insert("type".into(), "accounts".into());
    let parsed = crate::search::params::parse(&params)?;
    let results = crate::search::search(&state, Some(&auth), &parsed).await?;
    let rendered = crate::search::render(&state, &results, Some(&auth), true).await?;
    Ok(Json(rendered.get("accounts").cloned().unwrap_or(json!([]))))
}

/// `GET /api/v1/accounts/familiar_followers?id[]=` — for each
/// requested id, the accounts the viewer follows that also follow
/// it (Mastodon 4.3 profile metadata).
#[utoipa::path(
    get,
    path = "/api/v1/accounts/familiar_followers",
    tag = "accounts",
    params(("id[]" = Option<Vec<String>>, Query, description = "Account ids")),
    responses(
        (status = 200, description = "Array of FamiliarFollowers entities"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn familiar_followers(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read:follows")?;
    let query = request.uri().query().unwrap_or("");
    let mut ids: Vec<i64> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "id[]" || k == "id" {
            if let Ok(id) = v.parse::<i64>() {
                ids.push(id);
            }
        }
    }
    ids.truncate(100);
    let rows = sqlx::query_as::<_, (i64, i64)>(
        "SELECT f2.target_account_id AS target, f2.account_id AS follower \
         FROM follows f1 \
         JOIN follows f2 ON f2.account_id = f1.target_account_id \
         WHERE f1.account_id = $1 AND f2.target_account_id = ANY($2) \
         ORDER BY f2.target_account_id, f2.account_id",
    )
    .bind(auth.account_id)
    .bind(&ids)
    .fetch_all(&state.db)
    .await?;
    // Familiar followers the viewer blocks or domain-blocked stay
    // hidden — suggestions must not route around a block.
    let mut pairs: Vec<(i64, i64)> = rows.iter().map(|(_, follower)| (*follower, 0)).collect();
    crate::social::visibility::retain_visible(&state.db, Some(auth.account_id), &mut pairs).await?;
    let visible: std::collections::HashSet<i64> = pairs.into_iter().map(|(id, _)| id).collect();
    let mut by_target: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
    for (target, follower) in &rows {
        if visible.contains(follower) {
            by_target.entry(*target).or_default().push(*follower);
        }
    }
    let ctx = crate::posts::PostContext::new(&state);
    let base = ctx.base_url();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let follower_ids = by_target.get(&id).cloned().unwrap_or_default();
        let mut accounts = Vec::with_capacity(follower_ids.len());
        for a in crate::users::account::load_many(&state.db, &follower_ids).await? {
            accounts.push(
                crate::users::account::account_entity(&state.db, &state.config(), &base, &a)
                    .await?,
            );
        }
        out.push(json!({
            "id": id.to_string(),
            "accounts": accounts,
        }));
    }
    Ok(Json(json!(out)))
}

/// `GET /api/v1/accounts/{id}/featured_tags` — the account's featured
/// hashtags (Mastodon's per-profile featured list).
#[utoipa::path(
    get,
    path = "/api/v1/accounts/{id}/featured_tags",
    tag = "accounts",
    params(("id" = String, Path, description = "Account id")),
    responses(
        (status = 200, description = "Array of FeaturedTag entities"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "No such account", body = crate::error::ErrorBody),
    )
)]
pub async fn account_featured_tags(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read:accounts")?;
    load_public_account(&state, id).await?;
    super::featured_tags::list_for(&state, id).await
}

/// `POST /api/v1/emails/confirmations` — resend the verification
/// mail. Mastodon shape: `{email}` optional; with no email the
/// caller's own address is used when authenticated. Always 200 `{}` —
/// no account-existence leak.
#[utoipa::path(
    post,
    path = "/api/v1/emails/confirmations",
    tag = "accounts",
    responses((status = 200, description = "Confirmation email enqueued if applicable"))
)]
pub async fn resend_confirmation(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    request: Request,
) -> Result<Json<Value>> {
    let email = {
        let bytes = axum::body::to_bytes(request.into_body(), 64 * 1024)
            .await
            .map_err(|e| Error::Validation(format!("failed to read body: {e}")))?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        body.get("email")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let email = match (email, &auth.0) {
        (Some(e), _) => Some(e),
        (None, Some(a)) => {
            sqlx::query_scalar::<_, String>("SELECT email FROM users WHERE id = $1")
                .bind(a.user_id)
                .fetch_optional(&state.db)
                .await?
        }
        (None, None) => None,
    };
    if let Some(email) = email {
        crate::auth::registration::resend_confirmation_email(&state, &email).await?;
    }
    Ok(Json(json!({})))
}

// ---------------------------------------------------------------------------
// Remote outbox sync ("sync posts from remote")
// ---------------------------------------------------------------------------

/// One window edge for [`sync_remote`]: `id_key` names a local status
/// id belonging to this account (its `created_at` is the remote
/// `published` it was ingested with), `date_key` an explicit RFC-3339
/// stamp. Both may be present — they combine to the tighter edge
/// (`max` for the window floor, `min` for the ceiling).
async fn sync_bound(
    state: &AppState,
    account_id: i64,
    params: &HashMap<String, Vec<String>>,
    id_key: &str,
    date_key: &str,
    lower: bool,
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    let mut edge = None;
    if let Some(raw) = super::relationships::param(params, id_key) {
        let status_id = raw
            .parse::<i64>()
            .map_err(|_| Error::Validation(format!("invalid {id_key} value: {raw}")))?;
        let created_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT created_at FROM statuses WHERE id = $1 AND account_id = $2")
                .bind(status_id)
                .bind(account_id)
                .fetch_optional(&state.db)
                .await?;
        edge = Some(created_at.ok_or_else(|| Error::NotFound("status".into()))?);
    }
    if let Some(raw) = super::relationships::param(params, date_key) {
        let parsed = chrono::DateTime::parse_from_rfc3339(raw)
            .map_err(|_| Error::Validation(format!("invalid {date_key} value: {raw}")))?
            .with_timezone(&chrono::Utc);
        edge = Some(match edge {
            Some(e) if lower => e.max(parsed),
            Some(e) => e.min(parsed),
            None => parsed,
        });
    }
    Ok(edge)
}

/// `POST /api/v1/accounts/{id}/sync_remote` — Yonder extension: pull
/// the remote actor's outbox onto this instance, backfilling posts
/// without fetching statuses one by one.
///
/// Body (JSON or form): `limit` (default 25, max 100 — *newly
/// imported* activities), `min_id`/`max_id` (local status ids of this
/// account — resolve to publication-time window edges) and
/// `min_date`/`max_date` (explicit RFC-3339 edges). Unbounded syncs
/// resume from the previous scan's frontier; bounded ones repair the
/// exact window asked for. Returns
/// `{imported, scanned, pages, complete}` — `complete` when the
/// window's end was reached rather than a cap or the deadline.
#[utoipa::path(
    post,
    path = "/api/v1/accounts/{id}/sync_remote",
    tag = "accounts",
    params(("id" = String, Path, description = "Account id")),
    responses(
        (status = 200, description = "Sync report"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "The remote instance is suspended", body = crate::error::ErrorBody),
        (status = 404, description = "Account (or bound status) not found", body = crate::error::ErrorBody),
        (status = 422, description = "Local account or invalid parameters", body = crate::error::ErrorBody),
        (status = 429, description = "A sync is already running for this account", body = crate::error::ErrorBody),
    )
)]
pub async fn sync_remote(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read")?;
    let account = load_public_account(&state, id).await?;
    let Some(domain) = &account.domain else {
        return Err(Error::Validation(
            "only remote accounts can be synced".into(),
        ));
    };
    if crate::search::resolve::domain_suspended(&state.db, domain).await? {
        return Err(Error::Forbidden("the account's instance is suspended"));
    }
    let Some(ap) = &state.ap else {
        return Err(Error::Validation("federation is not enabled".into()));
    };
    let params = super::relationships::body_params(request).await?;
    let limit = super::relationships::param(&params, "limit")
        .map(|s| {
            s.parse::<u32>()
                .map_err(|_| Error::Validation(format!("invalid limit value: {s}")))
        })
        .transpose()?
        .unwrap_or(crate::activitypub::outbox::DEFAULT_LIMIT)
        .clamp(1, crate::activitypub::outbox::MAX_LIMIT);
    let since = sync_bound(&state, account.id, &params, "min_id", "min_date", true).await?;
    let until = sync_bound(&state, account.id, &params, "max_id", "max_date", false).await?;
    if let (Some(s), Some(u)) = (since, until) {
        if s >= u {
            return Err(Error::Validation(
                "the min bound must be before the max bound".into(),
            ));
        }
    }
    let report = crate::activitypub::outbox::sync_account_outbox(
        ap,
        account.id,
        &account.actor_id,
        limit,
        &crate::activitypub::outbox::SyncBounds { since, until },
    )
    .await?;
    Ok(Json(json!({
        "imported": report.imported,
        "scanned": report.scanned,
        "pages": report.pages,
        "complete": report.complete,
    })))
}
