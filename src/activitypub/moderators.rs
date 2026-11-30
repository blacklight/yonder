//! `/ap/users/{username}/collections/moderators` — the FEP-1b12 group
//! moderators collection. Pubby serves no document on this path, so the
//! route is registered before the `/ap/{*rest}` catch-all like the
//! featured/upcoming-events collections. It is public and intentionally
//! uncached: membership is tiny and `Add`/`Remove` fan-out must not
//! race a stale edge cache entry.

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use sqlx::Row;
use std::sync::Arc;

use crate::http::AppState;

/// `GET /ap/users/{username}/collections/moderators`.
pub async fn serve_moderators(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Response {
    let anonymous = super::edge::anonymous(&headers);
    match build(&state, &username).await {
        Ok(doc) => super::edge::apply(
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/activity+json")],
                Json(doc),
            )
                .into_response(),
            false,
            anonymous,
        ),
        Err(e) => {
            // Only genuine misses may be 404s — a transient database
            // failure must not masquerade as a missing group. The
            // collection is deliberately uncacheable in both cases:
            // membership changes must be visible immediately.
            let not_found = matches!(e, crate::Error::NotFound(_));
            if !not_found {
                tracing::warn!(username, error = %e, "moderators collection failed");
            }
            super::edge::apply(
                (if not_found {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                })
                .into_response(),
                false,
                anonymous,
            )
        }
    }
}

async fn build(state: &Arc<AppState>, username: &str) -> crate::Result<serde_json::Value> {
    let row = sqlx::query(
        "SELECT id, actor_id FROM accounts \
         WHERE lower(username)=lower($1) AND domain IS NULL AND actor_type='Group' \
           AND deleted_at IS NULL",
    )
    .bind(username)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| crate::Error::NotFound("moderators".into()))?;
    let group_id: i64 = row.get("id");
    let actor_id: String = row.get("actor_id");
    let items: Vec<String> = sqlx::query_scalar(
        "SELECT a.actor_id FROM group_moderators gm JOIN accounts a ON a.id=gm.account_id \
         WHERE gm.group_account_id=$1 AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
         ORDER BY gm.role <> 'owner', gm.created_at, gm.account_id",
    )
    .bind(group_id)
    .fetch_all(&state.db)
    .await?;
    let id = format!("{actor_id}/collections/moderators");
    Ok(json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": id,
        "type": "OrderedCollection",
        "totalItems": items.len(),
        "orderedItems": items,
    }))
}
