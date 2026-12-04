//! `/api/v1/yonder/groups*` — local group management.
//!
//! The handlers stay thin: policy and federation side effects live in
//! [`crate::groups::api`]. Listing and reading groups are public;
//! mutations use the ordinary account-write scopes and role checks.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{FromRequest, Multipart, Path, Query, Request, State},
    http::header,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use crate::{
    auth::scopes::require_scope,
    groups::api as groups,
    http::{
        middleware::auth::{AuthContext, MaybeAuth},
        paginate, AppState,
    },
    media::{self, MediaKind},
    users::account::{self, AccountRow},
    Error, Result,
};

fn base_url(state: &AppState) -> String {
    crate::activitypub::federation_base_url(&state.config())
}

async fn entity(state: &AppState, account: &AccountRow) -> Result<Value> {
    account::account_entity(&state.db, &state.config(), &base_url(state), account).await
}

/// `GET /api/v1/yonder/groups` — list groups.
///
/// The public directory scopes (`all`, `local`) only list groups that
/// set `discoverable`; `subscribed` and `mine` intentionally show
/// non-discoverable groups the viewer already has a relationship with.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/groups",
    tag = "groups",
    params(
        ("scope" = Option<String>, Query, description = "subscribed | all | local | mine"),
        ("include_requested" = Option<bool>, Query, description = "For scope=subscribed, also include groups with a pending outbound follow request"),
        ("q" = Option<String>, Query, description = "Case-insensitive filter: username/display-name (all scopes) plus domain for all/subscribed"),
        ("max_id" = Option<i64>, Query), ("min_id" = Option<i64>, Query), ("limit" = Option<i64>, Query),
    ),
    responses(
        (status = 200, description = "Group account entities"),
        (status = 401, description = "Token required for subscribed/mine", body = crate::error::ErrorBody),
    )
)]
pub async fn list_groups(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Query(params): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> Result<Response> {
    let scope = params.get("scope").map(String::as_str).unwrap_or("all");
    if !matches!(scope, "all" | "local" | "subscribed" | "mine") {
        return Err(Error::Validation("unknown group scope".into()));
    }
    let viewer = auth.0.as_ref().map(|a| a.account_id);
    let q = params
        .get("q")
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    let include_requested = params
        .get("include_requested")
        .is_some_and(|v| matches!(v.as_str(), "true" | "1"));
    if matches!(scope, "subscribed" | "mine") && viewer.is_none() {
        return Err(Error::Unauthorized);
    }
    let page = paginate::parse(&params);
    // `strpos` rather than `LIKE` keeps `%`/`_` in the query literal.
    let rows =
        match scope {
            "local" => {
                sqlx::query(
                    "SELECT id FROM accounts WHERE actor_type='Group' AND domain IS NULL \
               AND suspended_at IS NULL AND deleted_at IS NULL AND discoverable \
               AND ($1::bigint IS NULL OR id < $1) AND ($2::bigint IS NULL OR id > $2) \
               AND ($4::text IS NULL OR strpos(lower(username), $4) > 0 \
                    OR strpos(lower(COALESCE(display_name, '')), $4) > 0) \
             ORDER BY id DESC LIMIT $3",
                )
                .bind(page.max_id)
                .bind(page.since_id)
                .bind(page.limit)
                .bind(q.as_deref())
                .fetch_all(&state.db)
                .await?
            }
            "subscribed" => {
                sqlx::query(
                    "SELECT a.id FROM accounts a \
             WHERE a.actor_type='Group' \
               AND (EXISTS(SELECT 1 FROM follows f \
                            WHERE f.target_account_id=a.id AND f.account_id=$4) \
                    OR ($6::boolean AND EXISTS(SELECT 1 FROM follow_requests fr \
                               WHERE fr.target_account_id=a.id AND fr.account_id=$4))) \
               AND a.suspended_at IS NULL AND a.deleted_at IS NULL \
               AND ($1::bigint IS NULL OR a.id < $1) AND ($2::bigint IS NULL OR a.id > $2) \
               AND ($5::text IS NULL OR strpos(lower(a.username), $5) > 0 \
                    OR strpos(lower(COALESCE(a.display_name, '')), $5) > 0 \
                    OR strpos(lower(COALESCE(a.domain, '')), $5) > 0) \
             ORDER BY a.id DESC LIMIT $3",
                )
                .bind(page.max_id)
                .bind(page.since_id)
                .bind(page.limit)
                .bind(viewer.unwrap())
                .bind(q.as_deref())
                .bind(include_requested)
                .fetch_all(&state.db)
                .await?
            }
            "mine" => sqlx::query(
                "SELECT a.id FROM accounts a JOIN group_moderators gm ON gm.group_account_id=a.id \
             WHERE a.actor_type='Group' AND gm.account_id=$4 \
               AND a.suspended_at IS NULL AND a.deleted_at IS NULL \
               AND ($1::bigint IS NULL OR a.id < $1) AND ($2::bigint IS NULL OR a.id > $2) \
               AND ($5::text IS NULL OR strpos(lower(a.username), $5) > 0 \
                    OR strpos(lower(COALESCE(a.display_name, '')), $5) > 0) \
             ORDER BY a.id DESC LIMIT $3",
            )
            .bind(page.max_id)
            .bind(page.since_id)
            .bind(page.limit)
            .bind(viewer.unwrap())
            .bind(q.as_deref())
            .fetch_all(&state.db)
            .await?,
            _ => {
                sqlx::query(
                    "SELECT id FROM accounts WHERE actor_type='Group' \
               AND suspended_at IS NULL AND deleted_at IS NULL AND discoverable \
               AND ($1::bigint IS NULL OR id < $1) AND ($2::bigint IS NULL OR id > $2) \
               AND ($4::text IS NULL OR strpos(lower(username), $4) > 0 \
                    OR strpos(lower(COALESCE(display_name, '')), $4) > 0 \
                    OR strpos(lower(COALESCE(domain, '')), $4) > 0) \
             ORDER BY id DESC LIMIT $3",
                )
                .bind(page.max_id)
                .bind(page.since_id)
                .bind(page.limit)
                .bind(q.as_deref())
                .fetch_all(&state.db)
                .await?
            }
        };
    let ids: Vec<i64> = rows.iter().map(|r| r.get("id")).collect();
    let accounts = account::load_many(&state.db, &ids).await?;
    let entities =
        account::account_entities(&state.db, &state.config(), &base_url(&state), &accounts).await?;
    let mut response = Json(json!(entities)).into_response();
    response.headers_mut().extend(paginate::headers(
        &state.config(),
        &uri,
        &params,
        &ids,
        page.limit,
    ));
    Ok(response)
}

/// `POST /api/v1/yonder/groups` — create a local group.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups",
    tag = "groups",
    request_body = groups::CreateGroup,
    responses(
        (status = 200, description = "The created group Account entity"),
        (status = 401, description = "Missing token", body = crate::error::ErrorBody),
        (status = 403, description = "Creation disabled or admin-only", body = crate::error::ErrorBody),
        (status = 409, description = "Username taken", body = crate::error::ErrorBody),
        (status = 422, description = "Validation failure", body = crate::error::ErrorBody),
    )
)]
pub async fn create_group(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Json(body): Json<groups::CreateGroup>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    let id = groups::create_with_role(&state, auth.account_id, &auth.role, body).await?;
    let account = account::load(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("group".into()))?;
    Ok(Json(entity(&state, &account).await?))
}

/// `GET /api/v1/yonder/groups/{id}` — public group read.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/groups/{id}",
    tag = "groups",
    params(("id" = i64, Path)),
    responses(
        (status = 200, description = "Group Account entity"),
        (status = 404, description = "No such group", body = crate::error::ErrorBody),
    )
)]
pub async fn show_group(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    let account = account::load(&state.db, id)
        .await?
        .filter(|a| a.actor_type == "Group")
        .ok_or_else(|| Error::NotFound("group".into()))?;
    Ok(Json(entity(&state, &account).await?))
}

async fn read_part(field: &mut axum::extract::multipart::Field<'_>, cap: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|e| Error::Validation(format!("failed to read multipart field: {e}")))?
    {
        if out.len() as u64 + chunk.len() as u64 > cap {
            return Err(Error::Validation("multipart field is too large".into()));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

type ImageOp = Option<Option<media::StoredImage>>;

/// Parse JSON or multipart PATCH input. Multipart `avatar`/`header`
/// parts are processed through the profile-image pipeline before the
/// group row transaction starts.
async fn parse_patch(
    state: &Arc<AppState>,
    group_id: i64,
    request: Request,
) -> Result<(groups::PatchGroup, ImageOp, ImageOp)> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !content_type.starts_with("multipart/form-data") {
        let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
            .await
            .map_err(|e| Error::Validation(format!("failed to read body: {e}")))?;
        let patch: groups::PatchGroup = serde_json::from_slice(&body)
            .map_err(|e| Error::Validation(format!("malformed JSON body: {e}")))?;
        let parse_json_image = |value: Option<&String>| -> Result<ImageOp> {
            match value {
                None => Ok(None),
                Some(s) if s.is_empty() => Ok(Some(None)),
                Some(_) => Err(Error::Validation(
                    "avatar/header must be multipart file uploads or empty strings".into(),
                )),
            }
        };
        let avatar = parse_json_image(patch.avatar.as_ref())?;
        let header = parse_json_image(patch.header.as_ref())?;
        return Ok((patch, avatar, header));
    }

    let mut multipart = Multipart::from_request(request, state.as_ref())
        .await
        .map_err(|e| Error::Validation(format!("malformed multipart body: {e}")))?;
    let mut patch = groups::PatchGroup::default();
    // Image parts are only read here and stored after the loop: storing
    // mid-parse would orphan the object when a later part (or a boolean
    // value) fails validation.
    let mut avatar_part = None;
    let mut header_part = None;
    let max = state.config().media.max_avatar_size;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| Error::Validation(format!("malformed multipart body: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if matches!(name.as_str(), "avatar" | "header") {
            let has_filename = field.file_name().is_some_and(|f| !f.is_empty());
            let bytes = read_part(&mut field, max).await?;
            if name == "avatar" {
                avatar_part = Some((has_filename, bytes));
            } else {
                header_part = Some((has_filename, bytes));
            }
        } else {
            let bytes = read_part(&mut field, 64 * 1024).await?;
            let value = String::from_utf8_lossy(&bytes).into_owned();
            match name.as_str() {
                "display_name" => patch.display_name = Some(value),
                "note" => patch.note = Some(value),
                "rules" => patch.rules = Some(value),
                "posting_policy" => patch.posting_policy = Some(value),
                "downvote_policy" => patch.downvote_policy = Some(value),
                "locked" => patch.locked = Some(parse_multipart_bool(&value, "locked")?),
                "discoverable" => {
                    patch.discoverable = Some(parse_multipart_bool(&value, "discoverable")?)
                }
                _ => {}
            }
        }
    }
    let avatar = store_image_part(state, group_id, MediaKind::Avatar, avatar_part).await?;
    let header = match store_image_part(state, group_id, MediaKind::Header, header_part).await {
        Ok(header) => header,
        Err(err) => {
            discard_images(state, image_keys([&avatar, &None])).await;
            return Err(err);
        }
    };
    Ok((patch, avatar, header))
}

/// Storage keys of images stored for a request, so they can be removed
/// if the request is rejected afterwards.
fn image_keys(ops: [&ImageOp; 2]) -> Vec<String> {
    ops.into_iter()
        .flatten()
        .flatten()
        .map(|image| image.key.clone())
        .collect()
}

/// Best-effort removal of images stored for a rejected request. The
/// keys are fresh and unreferenced, so deleting them cannot break a row.
async fn discard_images(state: &AppState, keys: Vec<String>) {
    for key in keys {
        if let Err(e) = state.media.delete(&key).await {
            tracing::warn!(key = %key, error = %e, "rejected group image cleanup failed");
        }
    }
}

/// Store a multipart image part read by [`parse_patch`]: no part means
/// untouched, an empty filename-less part is an explicit clear, anything
/// else goes through the profile-image pipeline.
async fn store_image_part(
    state: &Arc<AppState>,
    group_id: i64,
    kind: MediaKind,
    part: Option<(bool, Vec<u8>)>,
) -> Result<ImageOp> {
    match part {
        None => Ok(None),
        Some((false, bytes)) if bytes.is_empty() => Ok(Some(None)),
        Some((_, bytes)) => Ok(Some(Some(
            media::store_profile_image(&state.config(), &state.media, kind, group_id, bytes)
                .await?,
        ))),
    }
}

/// Strict multipart boolean: unlike the JSON branch, where booleans
/// arrive typed, a form field is text — and silently coercing a typo to
/// `false` could quietly unlock a group. Accept only the two spellings
/// HTML forms and Mastodon clients actually send.
fn parse_multipart_bool(value: &str, label: &str) -> Result<bool> {
    match value {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(Error::Validation(format!(
            "{label} must be `true` or `false`"
        ))),
    }
}

async fn read_image_upload(
    state: &Arc<AppState>,
    group_id: i64,
    kind: MediaKind,
    request: Request,
) -> Result<media::StoredImage> {
    let field_name = match kind {
        MediaKind::Avatar => "avatar",
        MediaKind::Header => "header",
        _ => return Err(Error::Validation("unsupported profile image kind".into())),
    };
    let mut multipart = Multipart::from_request(request, state.as_ref())
        .await
        .map_err(|e| Error::Validation(format!("malformed multipart body: {e}")))?;
    let max = state.config().media.max_avatar_size;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| Error::Validation(format!("malformed multipart body: {e}")))?
    {
        if field.name() == Some(field_name) && field.file_name().is_some_and(|f| !f.is_empty()) {
            let bytes = read_part(&mut field, max).await?;
            return media::store_profile_image(
                &state.config(),
                &state.media,
                kind,
                group_id,
                bytes,
            )
            .await;
        }
    }
    Err(Error::Validation(format!(
        "multipart file field `{field_name}` is required"
    )))
}

async fn upload_group_image(
    state: &Arc<AppState>,
    auth: &AuthContext,
    id: i64,
    kind: MediaKind,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), auth, "write:accounts")?;
    // Ownership is cheap to establish before consuming the upload; doing
    // it first keeps a forbidden request from writing orphan media.
    groups::load_local_group(&state.db, id).await?;
    groups::require_owner(&state.db, id, auth.account_id).await?;
    let image = read_image_upload(state, id, kind, request).await?;
    let (avatar, header) = match kind {
        MediaKind::Avatar => (Some(Some(image)), None),
        MediaKind::Header => (None, Some(Some(image))),
        _ => unreachable!(),
    };
    let uploaded = image_keys([&avatar, &header]);
    if let Err(err) = groups::update(
        state,
        id,
        auth.account_id,
        groups::PatchGroup::default(),
        avatar,
        header,
    )
    .await
    {
        discard_images(state, uploaded).await;
        return Err(err);
    }
    let account = account::load(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("group".into()))?;
    Ok(Json(entity(state, &account).await?))
}

/// `POST /api/v1/yonder/groups/{id}/avatar` — owner avatar upload.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/avatar",
    tag = "groups",
    params(("id" = i64, Path)),
    responses(
        (status = 200, description = "Updated group Account entity"),
        (status = 403, description = "Owner required", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid or missing image", body = crate::error::ErrorBody),
    )
)]
pub async fn upload_avatar(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Json<Value>> {
    upload_group_image(&state, &auth, id, MediaKind::Avatar, request).await
}

/// `POST /api/v1/yonder/groups/{id}/header` — owner header upload.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/header",
    tag = "groups",
    params(("id" = i64, Path)),
    responses(
        (status = 200, description = "Updated group Account entity"),
        (status = 403, description = "Owner required", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid or missing image", body = crate::error::ErrorBody),
    )
)]
pub async fn upload_header(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Json<Value>> {
    upload_group_image(&state, &auth, id, MediaKind::Header, request).await
}

/// `PATCH /api/v1/yonder/groups/{id}` — owner/moderator edit.
#[utoipa::path(
    patch,
    path = "/api/v1/yonder/groups/{id}",
    tag = "groups",
    params(("id" = i64, Path)),
    request_body = groups::PatchGroup,
    responses(
        (status = 200, description = "Updated group Account entity"),
        (status = 401, description = "Missing token", body = crate::error::ErrorBody),
        (status = 403, description = "Group moderator role required", body = crate::error::ErrorBody),
        (status = 404, description = "No such group", body = crate::error::ErrorBody),
    )
)]
pub async fn update_group(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    // Multipart parsing stores uploaded imagery before the service's
    // owner/moderator split, so establish basic membership first — a
    // stranger's forbidden PATCH must not write orphan media.
    groups::load_local_group(&state.db, id).await?;
    groups::require_moderator(&state.db, id, auth.account_id).await?;
    let (patch, avatar, header) = parse_patch(&state, id, request).await?;
    // Multipart parsing stores imagery before the service can apply the
    // owner-only image rule. If validation or authorization rejects the
    // PATCH, remove those fresh objects immediately; their keys are
    // unique and cannot have become referenced by the aborted update.
    let uploaded = image_keys([&avatar, &header]);
    if let Err(err) = groups::update(&state, id, auth.account_id, patch, avatar, header).await {
        discard_images(&state, uploaded).await;
        return Err(err);
    }
    let account = account::load(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("group".into()))?;
    Ok(Json(entity(&state, &account).await?))
}

/// `DELETE /api/v1/yonder/groups/{id}` — owner/admin delete.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/groups/{id}",
    tag = "groups",
    params(("id" = i64, Path)),
    responses(
        (status = 200, description = "Group deleted"),
        (status = 401, description = "Missing token", body = crate::error::ErrorBody),
        (status = 403, description = "Group owner or instance admin required", body = crate::error::ErrorBody),
        (status = 404, description = "No such group", body = crate::error::ErrorBody),
    )
)]
pub async fn delete_group(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    groups::delete_group(&state, id, auth.account_id, &auth.role).await?;
    Ok(Json(json!({"ok": true})))
}

/// `GET /api/v1/yonder/groups/{id}/moderators`.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/groups/{id}/moderators",
    tag = "groups",
    params(("id" = i64, Path)),
    responses((status = 200, description = "Moderator Account entities, owner first"))
)]
pub async fn list_moderators(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    groups::load_local_group(&state.db, id).await?;
    let ids = groups::moderator_ids(&state.db, id).await?;
    let accounts = account::load_many(&state.db, &ids).await?;
    let entities =
        account::account_entities(&state.db, &state.config(), &base_url(&state), &accounts).await?;
    Ok(Json(json!(entities)))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ModeratorBody {
    /// Account id of a known (already materialized) account.
    pub account_id: Option<crate::http::api::v1::EntityId>,
    /// Free-text handle or actor URL — `user`, `@user@domain` or
    /// `https://…` — resolved server-side, fetching the remote actor
    /// when the search resolution gates hold. Ignored when
    /// `account_id` is present.
    pub query: Option<String>,
}

/// `POST /api/v1/yonder/groups/{id}/moderators` — owner adds a moderator.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/moderators",
    tag = "groups",
    params(("id" = i64, Path)),
    request_body = ModeratorBody,
    responses(
        (status = 200, description = "Moderator added or already present"),
        (status = 403, description = "Owner required", body = crate::error::ErrorBody),
        (status = 404, description = "Group or account not found", body = crate::error::ErrorBody),
    )
)]
pub async fn add_moderator(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    Json(body): Json<ModeratorBody>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    let target = match &body.account_id {
        Some(entity) => entity.to_i64()?,
        None => {
            let query = body
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .ok_or_else(|| {
                    crate::Error::Validation("account_id or query is required".into())
                })?;
            groups::resolve_moderator_candidate(&state, query).await?
        }
    };
    let added = groups::add_moderator(&state, id, auth.account_id, target).await?;
    Ok(Json(json!({"ok": true, "added": added})))
}

/// `DELETE /api/v1/yonder/groups/{id}/moderators/{account_id}`.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/groups/{id}/moderators/{account_id}",
    tag = "groups",
    params(("id" = i64, Path), ("account_id" = i64, Path)),
    responses(
        (status = 200, description = "Moderator removed"),
        (status = 403, description = "Owner required", body = crate::error::ErrorBody),
        (status = 404, description = "Not found", body = crate::error::ErrorBody),
    )
)]
pub async fn remove_moderator(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path((id, account_id)): Path<(i64, i64)>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    groups::remove_moderator(&state, id, auth.account_id, account_id).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TransferBody {
    pub account_id: crate::http::api::v1::EntityId,
}

/// `POST /api/v1/yonder/groups/{id}/transfer` — ownership transfer to
/// a live local person. Two callers: an admin (the escape hatch for a
/// group whose owner is remote or otherwise not locally actionable)
/// or the current owner themselves (a voluntary hand-off — they are
/// demoted to plain moderator either way). The target must be local
/// even for a voluntary hand-off: a deliberate transfer to a remote
/// account would freeze the group irreversibly — nobody local could
/// edit, moderate membership or even delete it — while an inherited
/// remote ownership is an accident an admin can still repair. (The
/// remote-moderator succession fallback exists to avoid tombstoning a
/// live community, not as an ownership model worth choosing.)
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/transfer",
    tag = "groups",
    params(("id" = i64, Path)),
    request_body = TransferBody,
    responses(
        (status = 200, description = "Ownership transferred (or already held)"),
        (status = 403, description = "Admin role or current owner required", body = crate::error::ErrorBody),
        (status = 404, description = "Group not found", body = crate::error::ErrorBody),
        (status = 422, description = "Target is not a live local person", body = crate::error::ErrorBody),
    )
)]
pub async fn transfer_ownership(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    Json(body): Json<TransferBody>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:accounts")?;
    if auth.role != "admin"
        && groups::role_of(&state.db, id, auth.account_id)
            .await?
            .as_deref()
            != Some("owner")
    {
        return Err(Error::Forbidden(
            "ownership transfer requires the admin role or the current owner",
        ));
    }
    let transferred =
        groups::transfer_ownership(&state, id, auth.account_id, body.account_id.to_i64()?).await?;
    Ok(Json(json!({"ok": true, "transferred": transferred})))
}

/// `GET /api/v1/yonder/groups/{id}/follow_requests` — moderator queue.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/groups/{id}/follow_requests",
    tag = "groups",
    params(("id" = i64, Path), ("max_id" = Option<i64>, Query), ("limit" = Option<i64>, Query)),
    responses((status = 200, description = "Requesting Account entities"))
)]
pub async fn follow_requests(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> Result<Response> {
    require_scope(&state.config(), &auth, "read:follows")?;
    groups::load_local_group(&state.db, id).await?;
    groups::require_moderator(&state.db, id, auth.account_id).await?;
    let page = paginate::parse(&params);
    let pairs = crate::social::requests::list(&state.db, id, &page, auth.account_id).await?;
    let ids: Vec<i64> = pairs.iter().map(|(id, _)| *id).collect();
    let cursors: Vec<i64> = pairs.iter().map(|(_, cursor)| *cursor).collect();
    let accounts = account::load_many(&state.db, &ids).await?;
    let entities =
        account::account_entities(&state.db, &state.config(), &base_url(&state), &accounts).await?;
    let mut response = Json(json!(entities)).into_response();
    response.headers_mut().extend(paginate::headers(
        &state.config(),
        &uri,
        &params,
        &cursors,
        page.limit,
    ));
    Ok(response)
}

async fn decide_follow_request(
    state: &Arc<AppState>,
    auth: &AuthContext,
    id: i64,
    account_id: i64,
    approve: bool,
) -> Result<()> {
    groups::load_local_group(&state.db, id).await?;
    groups::require_moderator(&state.db, id, auth.account_id).await?;
    if approve {
        crate::social::requests::authorize(state, id, account_id).await
    } else {
        crate::social::requests::reject(state, id, account_id).await
    }
}

/// `POST /api/v1/yonder/groups/{id}/follow_requests/{account_id}/authorize`.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/follow_requests/{account_id}/authorize",
    tag = "groups",
    params(("id" = i64, Path), ("account_id" = i64, Path)),
    responses((status = 200, description = "Request authorized"), (status = 404, description = "Not found", body = crate::error::ErrorBody))
)]
pub async fn authorize_follow_request(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path((id, account_id)): Path<(i64, i64)>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:follows")?;
    decide_follow_request(&state, &auth, id, account_id, true).await?;
    Ok(Json(json!({"ok": true})))
}

/// `POST /api/v1/yonder/groups/{id}/follow_requests/{account_id}/reject`.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/groups/{id}/follow_requests/{account_id}/reject",
    tag = "groups",
    params(("id" = i64, Path), ("account_id" = i64, Path)),
    responses((status = 200, description = "Request rejected"), (status = 404, description = "Not found", body = crate::error::ErrorBody))
)]
pub async fn reject_follow_request(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path((id, account_id)): Path<(i64, i64)>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:follows")?;
    decide_follow_request(&state, &auth, id, account_id, false).await?;
    Ok(Json(json!({"ok": true})))
}
