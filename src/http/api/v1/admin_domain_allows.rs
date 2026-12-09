//! `/api/v1/admin/domain_allows*` — the federation allowlist CRUD
//! plus CSV import/export, mirroring the `domain_blocks` surface
//! (epic 21's admin shape). Admin-only (`require_scope` — domain
//! moderation is not a moderator power in Mastodon either).
//!
//! An allow entry has no severity machinery — a domain either
//! federates or it does not — so the entity is Mastodon's
//! `Admin::DomainAllow`: `id`, `domain`, `created_at`. POST is an
//! upsert on `domain` (normalized with the pubby canonicalizer).
//! Writes are rejected while `domain_blocks` rows exist — the two
//! lists are mutually exclusive (see `moderation::allowlist`).

use std::sync::Arc;

use axum::{
    extract::{Multipart, Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::scopes::require_scope,
    http::{middleware::auth::AuthContext, AppState},
    moderation::allowlist::{self, AllowRow},
    Error, Result,
};

/// `POST /api/v1/admin/domain_allows` — allow `domain` (upsert).
#[utoipa::path(
    post,
    path = "/api/v1/admin/domain_allows",
    tag = "admin",
    request_body(content_type = "application/json"),
    responses(
        (status = 200, description = "The Admin::DomainAllow"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid domain or blocks exist", body = crate::error::ErrorBody),
    )
)]
pub async fn create(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Json(body): Json<AllowBody>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "admin:write:domain_allows")?;
    let domain = crate::moderation::domain::normalize_domain(&body.domain);
    if domain.is_empty() {
        return Err(Error::Validation(format!(
            "invalid domain {:?}",
            body.domain
        )));
    }
    if domain == crate::moderation::domain::normalize_domain(&state.config().instance.domain) {
        return Err(Error::Validation(
            "your own instance is always allowed".into(),
        ));
    }
    let mut tx = state.db.begin().await?;
    allowlist::ensure_no_allow_conflict_tx(&mut tx).await?;
    let row = allowlist::upsert(&mut *tx, &domain, auth.account_id).await?;
    crate::moderation::audit::record(
        &mut *tx,
        Some(auth.account_id),
        "domain_allow.create",
        "domain",
        Some(row.id),
        json!({ "domain": row.domain }),
    )
    .await?;
    tx.commit().await?;
    crate::moderation::blocks::refresh_blocked(&state).await?;
    Ok(Json(entity(&row)))
}

#[derive(Deserialize)]
pub struct AllowBody {
    pub domain: String,
}

/// `GET /api/v1/admin/domain_allows` — all entries, newest first.
#[utoipa::path(
    get,
    path = "/api/v1/admin/domain_allows",
    tag = "admin",
    responses(
        (status = 200, description = "Array of Admin::DomainAllow"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
    )
)]
pub async fn list(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Query(q): Query<ListParams>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "admin:read:domain_allows")?;
    let rows = allowlist::list(
        &state.db,
        q.max_id,
        q.since_id,
        q.limit.unwrap_or(100).clamp(1, 200),
    )
    .await?;
    Ok(Json(json!(rows.iter().map(entity).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
pub struct ListParams {
    #[serde(default)]
    pub max_id: Option<i64>,
    #[serde(default)]
    pub since_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// `GET /api/v1/admin/domain_allows/{id}`.
#[utoipa::path(
    get,
    path = "/api/v1/admin/domain_allows/{id}",
    tag = "admin",
    responses(
        (status = 200, description = "The Admin::DomainAllow"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
        (status = 404, description = "No such allow entry", body = crate::error::ErrorBody),
    )
)]
pub async fn show(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "admin:read:domain_allows")?;
    Ok(Json(entity(&allowlist::get(&state.db, id).await?)))
}

/// `DELETE /api/v1/admin/domain_allows/{id}` — revoke the allow
/// entry. Under an active allowlist the domain becomes blocked
/// immediately.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/domain_allows/{id}",
    tag = "admin",
    responses(
        (status = 200, description = "Allow entry removed"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
        (status = 404, description = "No such allow entry", body = crate::error::ErrorBody),
    )
)]
pub async fn delete_allow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "admin:write:domain_allows")?;
    let mut tx = state.db.begin().await?;
    if !allowlist::delete(&mut *tx, id).await? {
        return Err(Error::NotFound("domain allow".into()));
    }
    crate::moderation::audit::record(
        &mut *tx,
        Some(auth.account_id),
        "domain_allow.delete",
        "domain",
        Some(id),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    crate::moderation::blocks::refresh_blocked(&state).await?;
    Ok(Json(json!({})))
}

/// `GET /api/v1/admin/domain_allows/export` — every entry as a
/// Mastodon-compatible CSV download (`#domain` header).
#[utoipa::path(
    get,
    path = "/api/v1/admin/domain_allows/export",
    tag = "admin",
    responses(
        (status = 200, description = "Mastodon-compatible domain allow CSV", content_type = "text/csv"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
    )
)]
pub async fn export_csv(State(state): State<Arc<AppState>>, auth: AuthContext) -> Result<Response> {
    require_scope(&state.config(), &auth, "admin:read:domain_allows")?;
    let rows = allowlist::list_export(&state.db).await?;
    let bytes = allowlist::export_csv(&rows)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"domain_allows.csv\""),
    );
    Ok((headers, bytes).into_response())
}

fn malformed_multipart(e: impl std::fmt::Display) -> Error {
    Error::Validation(format!("malformed multipart: {e}"))
}

/// `POST /api/v1/admin/domain_allows/import` — bulk-import an
/// allowlist CSV (`file` or `data` multipart field). Mastodon's
/// `#domain`-headed exports, unprefixed `domain` headers and
/// headerless one-domain-per-line lists are accepted. Existing
/// entries are skipped (there is nothing to overwrite — an allow
/// entry has no fields beyond the domain).
#[utoipa::path(
    post,
    path = "/api/v1/admin/domain_allows/import",
    tag = "admin",
    request_body(
        content = String,
        description = "Multipart CSV upload: file (or data)",
        content_type = "multipart/form-data"
    ),
    responses(
        (status = 200, description = "Import counters plus row-level validation errors"),
        (status = 403, description = "Admin role required", body = crate::error::ErrorBody),
        (status = 422, description = "Malformed CSV or multipart body, or blocks exist", body = crate::error::ErrorBody),
    )
)]
pub async fn import_csv(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    mut multipart: Multipart,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "admin:write:domain_allows")?;

    let mut filename: Option<String> = None;
    let mut upload: Option<Vec<u8>> = None;
    while let Some(field) = multipart.next_field().await.map_err(malformed_multipart)? {
        match field.name().unwrap_or("") {
            "file" | "data" => {
                filename = field.file_name().map(str::to_owned);
                upload = Some(field.bytes().await.map_err(malformed_multipart)?.to_vec());
            }
            _ => {}
        }
    }
    let bytes = upload.ok_or_else(|| Error::Validation("a CSV file field is required".into()))?;
    if bytes.is_empty() {
        return Err(Error::Validation("the CSV file is empty".into()));
    }
    let parsed = allowlist::parse_import(&bytes)?;
    let report = allowlist::apply_import(
        &state.db,
        &state.config().instance.domain,
        parsed,
        filename.as_deref(),
        auth.account_id,
    )
    .await?;
    if report.created > 0 {
        crate::moderation::blocks::refresh_blocked(&state).await?;
    }

    Ok(Json(report.json()))
}

/// Mastodon `Admin::DomainAllow` entity.
fn entity(row: &AllowRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "domain": row.domain,
        "created_at": row.created_at.to_rfc3339(),
    })
}
