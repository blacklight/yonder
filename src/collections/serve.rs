//! ActivityPub document serving for local collections.
//!
//! The AP route has no browser session: `local` and `private`
//! collections are therefore not dereferenceable here at all. Shared
//! collections are filtered at serve time — both by the collection
//! access rule and by the requester's visibility of every status.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};

use crate::{
    activitypub::{self, context, edge, posts as ap_posts},
    collections::{
        model::{CollectionRow, REPLICATION_ITEM_CAP},
        store,
    },
    http::AppState,
    posts, Error, Result,
};

/// The outbound collection type. Keeping it here makes the future
/// `PostCollection` migration a single serializer switch.
pub const COLLECTION_TYPE: &str = "OrderedCollection";

/// Pixelfed-compatible collection page size.
pub(crate) const PAGE_SIZE: usize = 20;

#[derive(Debug)]
struct OwnerAccount {
    id: i64,
    username: String,
    actor_id: String,
}

/// Canonical local collection document id.
pub(crate) fn document_id(base_url: &str, username: &str, collection_id: i64) -> String {
    format!(
        "{}/ap/users/{username}/collections/{collection_id}",
        base_url.trim_end_matches('/')
    )
}

fn owner_collections_id(actor_id: &str) -> String {
    format!("{}/collections", actor_id.trim_end_matches('/'))
}

async fn owner_by_username(db: &PgPool, username: &str) -> Result<Option<OwnerAccount>> {
    let row = sqlx::query(
        "SELECT id, username, actor_id FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL",
    )
    .bind(username)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| OwnerAccount {
        id: row.get("id"),
        username: row.get("username"),
        actor_id: row.get("actor_id"),
    }))
}

async fn owner_by_id(db: &PgPool, account_id: i64) -> Result<Option<OwnerAccount>> {
    let row = sqlx::query(
        "SELECT id, username, actor_id FROM accounts \
         WHERE id = $1 AND domain IS NULL AND deleted_at IS NULL",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|row| OwnerAccount {
        id: row.get("id"),
        username: row.get("username"),
        actor_id: row.get("actor_id"),
    }))
}

/// Approved item URIs visible to `viewer`, newest status first.
/// `remote_restricted` implements the push/pull leak rule: a remote
/// signer is never shown followers-only, private or direct statuses,
/// even when a local visibility rule would otherwise admit them.
async fn visible_status_uris(
    db: &PgPool,
    collection_id: i64,
    viewer: Option<i64>,
    remote_restricted: bool,
) -> Result<Vec<String>> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT ci.status_id FROM collection_items ci \
         JOIN statuses s ON s.id = ci.status_id AND NOT s.tombstone \
         WHERE ci.collection_id = $1 AND ci.state = 'approved' \
         ORDER BY ci.status_id DESC",
    )
    .bind(collection_id)
    .fetch_all(db)
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let statuses = posts::load_many(db, &ids).await?;
    let mut out = Vec::new();
    for id in ids {
        let Some(status) = statuses.get(&id) else {
            continue;
        };
        if remote_restricted && !matches!(status.visibility.as_str(), "public" | "unlisted") {
            continue;
        }
        if !posts::can_see(db, status, viewer).await? {
            continue;
        }
        if let Some(uri) = &status.uri {
            out.push(uri.clone());
        }
    }
    Ok(out)
}

fn last_page(total_items: usize) -> usize {
    total_items.max(1).div_ceil(PAGE_SIZE)
}

fn collection_document(
    base_url: &str,
    owner: &OwnerAccount,
    collection: &CollectionRow,
    items: &[String],
) -> Value {
    let id = document_id(base_url, &owner.username, collection.id);
    let pages = last_page(items.len());
    json!({
        "@context": context::collection_context(),
        "id": id,
        "type": COLLECTION_TYPE,
        "attributedTo": &owner.actor_id,
        "name": &collection.title,
        "summary": collection.description.as_deref(),
        "sensitive": collection.sensitive,
        "collectionVisibility": collection.visibility,
        "published": collection
            .published_at
            .as_ref()
            .unwrap_or(&collection.created_at)
            .to_rfc3339(),
        "updated": collection.updated_at.to_rfc3339(),
        "totalItems": items.len(),
        "curation": &collection.curation,
        "first": format!("{id}?page=1"),
        "last": format!("{id}?page={pages}"),
    })
}

fn collection_page(
    base_url: &str,
    owner: &OwnerAccount,
    collection: &CollectionRow,
    items: &[String],
    page: usize,
) -> Result<Value> {
    if page == 0 {
        return Err(Error::NotFound("collection page".into()));
    }
    let id = document_id(base_url, &owner.username, collection.id);
    let start = (page - 1).saturating_mul(PAGE_SIZE);
    let end = start.saturating_add(PAGE_SIZE).min(items.len());
    let ordered = if start >= items.len() {
        &[][..]
    } else {
        &items[start..end]
    };
    let mut doc = json!({
        "@context": context::collection_context(),
        "id": format!("{id}?page={page}"),
        "type": "OrderedCollectionPage",
        "partOf": id,
        "totalItems": items.len(),
        "orderedItems": ordered,
    });
    if end < items.len() {
        doc["next"] = json!(format!("{id}?page={}", page + 1));
    }
    if page > 1 {
        doc["prev"] = json!(format!("{id}?page={}", page - 1));
    }
    Ok(doc)
}

/// The collection document as a remote consumer may see it. Lifecycle
/// activities embed this remote-audience rendering: anonymous visibility
/// plus the remote-signer item restriction.
pub(crate) async fn remote_document(
    db: &PgPool,
    base_url: &str,
    collection: &CollectionRow,
) -> Result<Value> {
    let owner = owner_by_id(db, collection.account_id)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))?;
    let items = visible_status_uris(db, collection.id, None, true).await?;
    let mut document = collection_document(base_url, &owner, collection, &items);
    // Lifecycle activities are the replication artifact for add bursts:
    // a receiver cannot necessarily re-fetch a followers-only document
    // with its instance actor, so the pushed document carries the same
    // bounded membership slice pull ingest would materialize. HTTP
    // serving still uses `first`/`last` pages without this inline copy.
    document["orderedItems"] = json!(items
        .iter()
        .take(REPLICATION_ITEM_CAP)
        .cloned()
        .collect::<Vec<_>>());
    Ok(document)
}

#[derive(Debug, Clone)]
struct SignerAccount {
    id: i64,
    domain: Option<String>,
    username: String,
    actor_type: String,
}

async fn signer_account(db: &PgPool, actor_id: &str) -> Result<Option<SignerAccount>> {
    let row =
        sqlx::query("SELECT id, domain, username, actor_type FROM accounts WHERE actor_id = $1")
            .bind(actor_id)
            .fetch_optional(db)
            .await?;
    Ok(row.map(|row| SignerAccount {
        id: row.get("id"),
        domain: row.get("domain"),
        username: row.get("username"),
        actor_type: row.get("actor_type"),
    }))
}

fn is_instance_actor(account: &SignerAccount) -> bool {
    account.username == activitypub::actors::INSTANCE_USERNAME
        || account.actor_type == "Application"
}

async fn accepted_collection_viewer(
    db: &PgPool,
    collection: &CollectionRow,
    signer: &SignerAccount,
) -> Result<bool> {
    if signer.id == collection.account_id || is_instance_actor(signer) {
        return Ok(signer.id == collection.account_id);
    }
    if !crate::social::visibility::visible(db, signer.id).await? {
        return Ok(false);
    }
    if crate::social::visibility::pair_blocked(db, signer.id, collection.account_id).await? {
        return Ok(false);
    }
    let follows_owner = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(signer.id)
    .bind(collection.account_id)
    .fetch_one(db)
    .await?;
    if follows_owner {
        return Ok(true);
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND collection_id = $2 AND transport = 'yonder' \
           AND accepted_at IS NOT NULL)",
    )
    .bind(signer.id)
    .bind(collection.id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

async fn serve_collection_inner(
    state: &Arc<AppState>,
    username: &str,
    collection_id: i64,
    page: Option<usize>,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<(Value, bool)> {
    if !state.config().collections.enabled {
        return Err(Error::NotFound("collection".into()));
    }
    let Some(ap) = &state.ap else {
        return Err(Error::NotFound("ap".into()));
    };
    let owner = owner_by_username(&state.db, username)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))?;
    let collection = store::get(&state.db, collection_id)
        .await?
        .filter(|collection| collection.account_id == owner.id)
        .ok_or_else(|| Error::NotFound("collection".into()))?;
    if matches!(collection.visibility.as_str(), "local" | "private") {
        return Err(Error::NotFound("collection".into()));
    }

    let signer = ap_posts::verify_signature(state, ap, &owner.username, headers, uri).await;
    if collection.visibility == "public"
        && state.config().federation.authorized_fetch
        && signer.is_none()
    {
        return Err(Error::Unauthorized);
    }

    let signer_account = match &signer {
        Some(actor) => signer_account(&state.db, actor).await?,
        None => None,
    };
    if collection.visibility == "followers_only" {
        let Some(signer_account) = &signer_account else {
            return Err(Error::NotFound("collection".into()));
        };
        if !accepted_collection_viewer(&state.db, &collection, signer_account).await? {
            return Err(Error::NotFound("collection".into()));
        }
    }

    let viewer = signer_account.as_ref().map(|account| account.id);
    let remote_restricted = signer_account
        .as_ref()
        .map(|account| account.domain.is_some())
        .unwrap_or(true);
    let items = visible_status_uris(&state.db, collection.id, viewer, remote_restricted).await?;
    let doc = match page {
        Some(page) => collection_page(&ap.core.base_url, &owner, &collection, &items, page)?,
        None => collection_document(&ap.core.base_url, &owner, &collection, &items),
    };
    // Signed renderings can differ through block/mention visibility;
    // only the anonymous rendering of a public collection is edge-cacheable.
    let cacheable = collection.visibility == "public" && signer.is_none();
    Ok((doc, cacheable))
}

/// `GET /ap/users/{username}/collections/{id}` — one collection
/// document, or one `OrderedCollectionPage` with `?page=N`.
pub async fn serve_collection(
    State(state): State<Arc<AppState>>,
    Path((username, collection_id)): Path<(String, i64)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let anonymous = edge::anonymous(&headers);
    let page = query
        .get("page")
        .and_then(|page| page.parse::<usize>().ok());
    match serve_collection_inner(&state, &username, collection_id, page, &headers, &uri).await {
        Ok((doc, public)) => edge::apply(
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/activity+json")],
                Json(doc),
            )
                .into_response(),
            public,
            anonymous,
        ),
        Err(Error::Unauthorized) => StatusCode::UNAUTHORIZED.into_response(),
        Err(_) => edge::apply(StatusCode::NOT_FOUND.into_response(), true, anonymous),
    }
}

async fn serve_collections_index_inner(
    state: &Arc<AppState>,
    username: &str,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Result<Value> {
    if !state.config().collections.enabled {
        return Err(Error::NotFound("collections".into()));
    }
    let Some(ap) = &state.ap else {
        return Err(Error::NotFound("ap".into()));
    };
    let owner = owner_by_username(&state.db, username)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))?;
    let signer = ap_posts::verify_signature(state, ap, &owner.username, headers, uri).await;
    if state.config().federation.authorized_fetch && signer.is_none() {
        return Err(Error::Unauthorized);
    }
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM collections \
         WHERE account_id = $1 AND visibility = 'public' ORDER BY id",
    )
    .bind(owner.id)
    .fetch_all(&state.db)
    .await?;
    let items: Vec<String> = ids
        .into_iter()
        .map(|id| document_id(&ap.core.base_url, &owner.username, id))
        .collect();
    let id = owner_collections_id(&owner.actor_id);
    Ok(json!({
        "@context": context::collection_context(),
        "id": id,
        "type": "OrderedCollection",
        "totalItems": items.len(),
        "orderedItems": items,
    }))
}

/// `GET /ap/users/{username}/collections` — the actor-advertised index
/// of the owner's public collection documents.
pub async fn serve_collections_index(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let anonymous = edge::anonymous(&headers);
    match serve_collections_index_inner(&state, &username, &headers, &uri).await {
        Ok(doc) => edge::apply(
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/activity+json")],
                Json(doc),
            )
                .into_response(),
            true,
            anonymous,
        ),
        Err(Error::Unauthorized) => StatusCode::UNAUTHORIZED.into_response(),
        Err(_) => edge::apply(StatusCode::NOT_FOUND.into_response(), true, anonymous),
    }
}
