//! `/api/v1/yonder/collections*` — user-curated collections of posts
//! (FEP-400e). Every route is 404 while `collections.enabled` is off.
//! Handlers stay thin: visibility/consent rules live in
//! [`crate::collections::access`], persistence in
//! [`crate::collections::store`], federation side effects in
//! [`crate::collections::federation`].

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::{
    auth::scopes::require_scope,
    collections::{
        access,
        federation::{publish_add, publish_collection, publish_remove},
        follows, ingest, jobs,
        model::{CollectionRef, CollectionRow, Lifecycle, RemoteCollectionRow},
        serve, store,
    },
    http::{
        middleware::auth::{AuthContext, MaybeAuth},
        paginate, AppState,
    },
    interactions::load_visible,
    posts::{entity, PostContext, StatusRow},
    users::account as account_mapper,
    Error, Result,
};

use super::relationships::{body_params, bool_param, param};

/// The fixed refusal body for a `canCollect` rejection — identical for
/// every refusal so the response cannot leak which policy or author
/// blocked the add.
const CONSENT_REFUSAL: &str = "the author of this post does not allow it to be collected";

/// The feature gate: every collections route is absent while
/// `collections.enabled` is off.
fn gate(state: &AppState) -> Result<()> {
    if state.config().collections.enabled {
        Ok(())
    } else {
        Err(Error::NotFound("collection".into()))
    }
}

/// Whether a collection visibility federates (`public`/
/// `followers_only`) — mirrors `federation::federates`.
fn federates(visibility: &str) -> bool {
    matches!(visibility, "public" | "followers_only")
}

/// Audience rank, matching `access`'s ordering: widening means a
/// strictly larger audience.
fn visibility_rank(visibility: &str) -> u8 {
    match visibility {
        "private" => 0,
        "followers_only" => 1,
        "local" => 2,
        _ => 3,
    }
}

/// Enqueue a `CollectionReconcile` payload; the state transition it
/// represents already committed, so a transient enqueue failure is
/// audit noise, not a client error.
async fn enqueue_reconcile(state: &AppState, kind: &str, collection_id: i64) {
    if let Err(e) = state
        .dispatcher
        .enqueue(
            crate::jobs::JobKind::CollectionReconcile,
            json!({"kind": kind, "collection_id": collection_id}),
        )
        .await
    {
        tracing::warn!(error = %e, kind, collection_id, "collection reconcile enqueue failed");
    }
}

/// One account entity for a collection owner.
async fn owner_entity(state: &AppState, account_id: i64) -> Result<Value> {
    let base = crate::activitypub::federation_base_url(&state.config());
    let accounts = account_mapper::load_many(&state.db, &[account_id]).await?;
    account_mapper::account_entities(&state.db, &state.config(), &base, &accounts)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| Error::NotFound("account".into()))
}

/// The viewer's subscription transport for a collection target.
async fn subscription(
    db: &PgPool,
    viewer: Option<i64>,
    target: &CollectionRef,
) -> Result<Option<String>> {
    let Some(viewer) = viewer else {
        return Ok(None);
    };
    Ok(store::follow_for(db, viewer, target)
        .await?
        .map(|row| row.transport))
}

/// Render the API entity of a local collection.
async fn local_entity(
    state: &AppState,
    collection: &CollectionRow,
    viewer: Option<i64>,
) -> Result<Value> {
    let items_count = store::visible_items_count(&state.db, collection.id, viewer).await?;
    let account = owner_entity(state, collection.account_id).await?;
    let uri = if state.ap.is_some() {
        let username: Option<String> =
            sqlx::query_scalar("SELECT username FROM accounts WHERE id = $1")
                .bind(collection.account_id)
                .fetch_optional(&state.db)
                .await?;
        username.map(|username| {
            serve::document_id(
                &crate::activitypub::federation_base_url(&state.config()),
                &username,
                collection.id,
            )
        })
    } else {
        None
    };
    let subscribed = subscription(&state.db, viewer, &CollectionRef::Local(collection.id)).await?;
    Ok(collection.entity(
        items_count,
        crate::collections::model::CollectionViewerState {
            account,
            uri,
            subscribed,
        },
    ))
}

/// Render the API entity of a cached remote collection. The cached row
/// carries no curation; its visibility is the hint recorded at ingest,
/// and v1 curation is always `closed`. `created_at` falls
/// back to the first fetch time — the cache is the only local record
/// of the document.
async fn remote_entity(
    state: &AppState,
    remote: &RemoteCollectionRow,
    viewer: Option<i64>,
) -> Result<Value> {
    let items_count = match remote.total_items {
        Some(total) => i64::from(total),
        None => store::remote_items(&state.db, remote.id).await?.len() as i64,
    };
    let account = owner_entity(state, remote.owner_account_id).await?;
    let subscribed = subscription(
        &state.db,
        viewer,
        &CollectionRef::Remote(remote.uri.clone()),
    )
    .await?;
    let host = url::Url::parse(&remote.uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let fetched = remote.fetched_at.map(|t| t.to_rfc3339());
    let mut entity = json!({
        "id": format!("remote:{}", remote.id),
        "title": remote.title.clone().unwrap_or_default(),
        "description": remote.summary,
        "visibility": remote.visibility_hint,
        "curation": "closed",
        "sensitive": remote.sensitive,
        "items_count": items_count,
        "created_at": fetched,
        "updated_at": remote
            .remote_updated
            .map(|t| t.to_rfc3339())
            .or_else(|| fetched.clone()),
        "account": account,
        "source": host,
        "uri": remote.uri,
        "subscribed": subscribed,
    });
    if let Some(fetched) = remote.fetched_at {
        entity["last_fetched_at"] = json!(fetched.to_rfc3339());
    }
    Ok(entity)
}

/// Load a collection the viewer may see, or 404 — the shared read gate
/// for `GET /collections/{id}` and its statuses listing.
async fn load_viewable(state: &AppState, id: i64, viewer: Option<i64>) -> Result<CollectionRow> {
    let collection = store::get(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("collection".into()))?;
    let facts = store::viewer_facts(&state.db, &collection, viewer).await?;
    if !access::can_view(&collection.visibility, facts) {
        return Err(Error::NotFound("collection".into()));
    }
    Ok(collection)
}

/// Load the facts [`access::can_view`] needs for a cached remote
/// collection. Remote visibility is only a hint, but for audience
/// filtering it must fail closed exactly like a local collection.
async fn remote_viewer_facts(
    db: &PgPool,
    remote: &RemoteCollectionRow,
    viewer: Option<i64>,
) -> Result<access::Viewer> {
    let revoked = access::Viewer {
        access_revoked: true,
        ..access::Viewer::default()
    };
    if !crate::social::visibility::visible(db, remote.owner_account_id).await? {
        return Ok(revoked);
    }
    let Some(viewer) = viewer else {
        return Ok(access::Viewer::default());
    };
    if !crate::social::visibility::visible(db, viewer).await?
        || (viewer != remote.owner_account_id
            && crate::social::visibility::pair_blocked(db, viewer, remote.owner_account_id).await?)
    {
        return Ok(revoked);
    }
    let is_local: bool = sqlx::query_scalar("SELECT domain IS NULL FROM accounts WHERE id = $1")
        .bind(viewer)
        .fetch_optional(db)
        .await?
        .unwrap_or(false);
    let follows_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(viewer)
    .bind(remote.owner_account_id)
    .fetch_one(db)
    .await?;
    let is_tier_a_subscriber: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND remote_collection_id = $2 AND transport = 'yonder' \
           AND accepted_at IS NOT NULL)",
    )
    .bind(viewer)
    .bind(remote.id)
    .fetch_one(db)
    .await?;
    Ok(access::Viewer {
        is_owner: viewer == remote.owner_account_id,
        is_local,
        follows_owner,
        is_tier_a_subscriber,
        access_revoked: false,
    })
}

async fn load_remote_viewable(
    state: &AppState,
    id: i64,
    viewer: Option<i64>,
) -> Result<RemoteCollectionRow> {
    let remote = store::get_remote(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("remote collection".into()))?;
    let facts = remote_viewer_facts(&state.db, &remote, viewer).await?;
    if !access::can_view(&remote.visibility_hint, facts) {
        return Err(Error::NotFound("remote collection".into()));
    }
    Ok(remote)
}

/// Normalize a boost row to the original status — collections only
/// ever reference originals.
async fn normalize_boost(db: &PgPool, status: StatusRow) -> Result<StatusRow> {
    match status.reblog_of_id {
        Some(original) => crate::posts::load(db, original)
            .await?
            .ok_or_else(|| Error::NotFound("status".into())),
        None => Ok(status),
    }
}

// ---------------------------------------------------------------------------
// Collection CRUD
// ---------------------------------------------------------------------------

/// `GET /api/v1/yonder/collections` — the caller's own collections, or
/// (`?following=true`) the local and remote collections the caller
/// subscribes to.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/collections",
    tag = "collections",
    responses(
        (status = 200, description = "Collections (Link-header paginated)"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "Feature disabled", body = crate::error::ErrorBody),
    )
)]
pub async fn list(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
) -> Result<(HeaderMap, Json<Value>)> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "read:collections")?;
    let page = paginate::parse(&params);
    let following = params.get("following").is_some_and(|v| v == "true");
    if following {
        // Access is evaluated at read time, not frozen at subscribe time:
        // an owner can narrow a collection, and a remote Tier-B edge can
        // still be pending. Over-read the subscription cursor so filtered
        // rows do not truncate the page or strand later subscriptions.
        let wanted = usize::try_from(page.limit).unwrap_or(20);
        let batch_size = page.limit.saturating_mul(4).clamp(20, 100);
        let mut max_id = page.max_id;
        let mut rows = Vec::with_capacity(wanted);
        let mut entities = Vec::with_capacity(wanted);
        loop {
            let batch_page = paginate::Page {
                max_id,
                since_id: page.since_id,
                limit: batch_size,
            };
            let batch = store::follows_by_account(&state.db, auth.account_id, &batch_page).await?;
            if batch.is_empty() {
                break;
            }
            let exhausted = batch.len() < usize::try_from(batch_size).unwrap_or(100);
            let last_scanned = batch.last().expect("non-empty batch").id;
            for row in batch {
                let visible = if let Some(collection_id) = row.collection_id {
                    match store::get(&state.db, collection_id).await? {
                        Some(collection) => {
                            let facts =
                                store::viewer_facts(&state.db, &collection, Some(auth.account_id))
                                    .await?;
                            access::can_view(&collection.visibility, facts)
                        }
                        None => false,
                    }
                } else if let Some(remote_id) = row.remote_collection_id {
                    match store::get_remote(&state.db, remote_id).await? {
                        Some(remote) => {
                            let facts =
                                remote_viewer_facts(&state.db, &remote, Some(auth.account_id))
                                    .await?;
                            access::can_view(&remote.visibility_hint, facts)
                        }
                        None => false,
                    }
                } else {
                    false
                };
                if !visible {
                    continue;
                }
                if let Some(collection_id) = row.collection_id {
                    if let Some(collection) = store::get(&state.db, collection_id).await? {
                        entities
                            .push(local_entity(&state, &collection, Some(auth.account_id)).await?);
                    }
                } else if let Some(remote_id) = row.remote_collection_id {
                    if let Some(remote) = store::get_remote(&state.db, remote_id).await? {
                        entities.push(remote_entity(&state, &remote, Some(auth.account_id)).await?);
                    }
                }
                rows.push(row);
                if rows.len() == wanted {
                    break;
                }
            }
            if rows.len() == wanted || exhausted {
                break;
            }
            max_id = Some(last_scanned);
        }
        let cursors: Vec<i64> = rows.iter().map(|row| row.id).collect();
        let headers = paginate::headers(&state.config(), &uri, &params, &cursors, page.limit);
        return Ok((headers, Json(json!(entities))));
    }
    let rows = store::list_by_owner(&state.db, auth.account_id, &page).await?;
    let cursors: Vec<i64> = rows.iter().map(|c| c.id).collect();
    let mut entities = Vec::with_capacity(rows.len());
    for row in rows {
        entities.push(local_entity(&state, &row, Some(auth.account_id)).await?);
    }
    let headers = paginate::headers(&state.config(), &uri, &params, &cursors, page.limit);
    Ok((headers, Json(json!(entities))))
}

/// `POST /api/v1/yonder/collections` — `{title, description?,
/// visibility, sensitive?, curation?}`.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/collections",
    tag = "collections",
    responses(
        (status = 200, description = "The created collection"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid title, visibility or curation", body = crate::error::ErrorBody),
    )
)]
pub async fn create(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let params = body_params(request).await?;
    let title =
        param(&params, "title").ok_or_else(|| Error::Validation("title is required".into()))?;
    let visibility = param(&params, "visibility")
        .ok_or_else(|| Error::Validation("visibility is required".into()))?;
    let description = param(&params, "description").filter(|s| !s.is_empty());
    let curation = param(&params, "curation").unwrap_or("closed");
    let sensitive = bool_param(&params, "sensitive").unwrap_or(false);
    let collection = store::create(
        &state.db,
        auth.account_id,
        title,
        description,
        visibility,
        curation,
        sensitive,
    )
    .await?;
    if federates(&collection.visibility) {
        enqueue_reconcile(&state, "collection_widened", collection.id).await;
    }
    Ok(Json(
        local_entity(&state, &collection, Some(auth.account_id)).await?,
    ))
}

/// `GET /api/v1/yonder/collections/{id}` — anonymous reads are allowed
/// for `public` collections; anything narrower needs a token that may
/// view it.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/collections/{id}",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "The collection"),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn show(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    gate(&state)?;
    if let Some(auth) = &auth.0 {
        require_scope(&state.config(), auth, "read:collections")?;
    }
    let viewer = auth.0.as_ref().map(|a| a.account_id);
    let collection = load_viewable(&state, id, viewer).await?;
    Ok(Json(local_entity(&state, &collection, viewer).await?))
}

/// `PUT /api/v1/yonder/collections/{id}` — owner-only partial update.
/// Widening the visibility validates every item against `post_fits`
/// and the author's `canCollect` consent; failures are a 409 carrying
/// the offending status ids.
#[utoipa::path(
    put,
    path = "/api/v1/yonder/collections/{id}",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "The updated collection"),
        (status = 404, description = "Collection not found", body = crate::error::ErrorBody),
        (status = 409, description = "Items block the widening", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid input", body = crate::error::ErrorBody),
    )
)]
pub async fn update(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Response> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let params = body_params(request).await?;
    let collection = store::get_owned(&state.db, auth.account_id, id).await?;

    // Validate the visibility input before the widening comparison —
    // an unknown value must be a 422, never a spurious 409.
    if let Some(visibility) = param(&params, "visibility") {
        if !matches!(
            visibility,
            "private" | "local" | "followers_only" | "public"
        ) {
            return Err(Error::Validation("invalid collection visibility".into()));
        }
    }
    let new_visibility = param(&params, "visibility").unwrap_or(&collection.visibility);
    let widening = visibility_rank(new_visibility) > visibility_rank(&collection.visibility);
    if widening {
        let failing = widening_conflicts(&state, &collection, new_visibility).await?;
        if !failing.is_empty() {
            return Ok((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "some items cannot be visible in a collection this wide",
                    "status_ids": failing.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
                })),
            )
                .into_response());
        }
    }

    let description = param(&params, "description").map(|s| {
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    });
    let changes = store::CollectionUpdate {
        title: param(&params, "title").map(str::to_string),
        description,
        visibility: param(&params, "visibility").map(str::to_string),
        curation: param(&params, "curation").map(str::to_string),
        sensitive: bool_param(&params, "sensitive"),
    };
    let content_changed =
        changes.title.is_some() || changes.description.is_some() || changes.sensitive.is_some();
    let updated = store::update(&state.db, auth.account_id, id, &changes)
        .await?
        .ok_or_else(|| Error::NotFound("collection".into()))?;

    let visibility_changed = updated.visibility != collection.visibility;
    if visibility_changed {
        // Federation state does not follow the same linear order as the
        // post-fit matrix: `local` never federates while `followers_only`
        // does. Moving between those two visibilities must therefore be
        // classified by whether federation starts or stops, not by rank.
        let kind = match (
            federates(&collection.visibility),
            federates(&updated.visibility),
            visibility_rank(&updated.visibility).cmp(&visibility_rank(&collection.visibility)),
        ) {
            (false, true, _) => Some("collection_widened"),
            (true, false, _) => Some("collection_narrowed"),
            (true, true, std::cmp::Ordering::Greater) => Some("collection_widened"),
            (true, true, std::cmp::Ordering::Less) => Some("collection_narrowed"),
            _ => None,
        };
        if let Some(kind) = kind {
            enqueue_reconcile(&state, kind, id).await;
        }
    } else if content_changed && federates(&updated.visibility) {
        // No visibility transition to carry the edit — push the document
        // update directly. Best-effort: the row already committed.
        if let Some(ap) = state.ap.as_ref() {
            if let Err(e) = publish_collection(ap, &updated, Lifecycle::Update).await {
                tracing::warn!(error = %e, collection_id = id, "collection Update publish failed");
            }
        }
    }
    Ok(Json(local_entity(&state, &updated, Some(auth.account_id)).await?).into_response())
}

/// Status ids whose visibility or author consent blocks widening the
/// collection to `new_visibility`.
async fn widening_conflicts(
    state: &AppState,
    collection: &CollectionRow,
    new_visibility: &str,
) -> Result<Vec<i64>> {
    let item_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT status_id FROM collection_items \
         WHERE collection_id = $1 AND state = 'approved' ORDER BY status_id",
    )
    .bind(collection.id)
    .fetch_all(&state.db)
    .await?;
    let mut failing = Vec::new();
    for status_id in item_ids {
        let Some(status) = crate::posts::load(&state.db, status_id).await? else {
            continue;
        };
        if !access::post_fits(&status.visibility, new_visibility) {
            failing.push(status_id);
            continue;
        }
        let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
            .bind(status.account_id)
            .fetch_optional(&state.db)
            .await?
            .unwrap_or_else(|| "everyone".to_string());
        let owner_follows_author: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM follows \
             WHERE account_id = $1 AND target_account_id = $2)",
        )
        .bind(collection.account_id)
        .bind(status.account_id)
        .fetch_one(&state.db)
        .await?;
        if !access::consent(
            &policy,
            status.account_id == collection.account_id,
            owner_follows_author,
            new_visibility,
        ) {
            failing.push(status_id);
        }
    }
    Ok(failing)
}

/// `DELETE /api/v1/yonder/collections/{id}` — owner-only delete. A
/// federated collection publishes `Delete` first (which also reaches
/// the item ledger's inboxes).
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/collections/{id}",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "Collection deleted"),
        (status = 404, description = "Collection not found", body = crate::error::ErrorBody),
    )
)]
pub async fn delete_collection(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let collection = store::get_owned(&state.db, auth.account_id, id).await?;
    // `publish_collection` internally no-ops when there is no federated
    // audience left — narrowed collections still need the Delete for
    // their ledger inboxes, so the call is unconditional.
    if let Some(ap) = state.ap.as_ref() {
        if let Err(e) = publish_collection(ap, &collection, Lifecycle::Delete).await {
            // The durable delivery queue retries individual inboxes, but
            // a construction/resolution failure here must not strand the
            // owner's local delete. Peers converge on the tombstone when
            // the document itself stops resolving.
            tracing::warn!(error = %e, collection_id = id, "collection Delete publish failed");
        }
    }
    store::delete(&state.db, auth.account_id, id).await?;
    Ok(Json(json!({})))
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

/// `GET /api/v1/yonder/collections/{id}/statuses` — approved items the
/// caller may see, newest first, cursor-paginated.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/collections/{id}/statuses",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "Statuses (Link-header paginated)"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn statuses(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Path(id): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
) -> Result<(HeaderMap, Json<Value>)> {
    gate(&state)?;
    if let Some(auth) = &auth.0 {
        require_scope(&state.config(), auth, "read:collections")?;
    }
    let viewer = auth.0.as_ref().map(|auth| auth.account_id);
    load_viewable(&state, id, viewer).await?;
    let ctx = PostContext::new(&state);
    let page = paginate::parse(&params);
    let rows = store::items_page(&state.db, id, viewer, &page).await?;
    let cursors: Vec<i64> = rows.iter().map(|(_, c)| *c).collect();
    let statuses: Vec<StatusRow> = rows.into_iter().map(|(s, _)| s).collect();
    let items = entity::status_entities(&ctx, &statuses, viewer).await?;
    let headers = paginate::headers(&state.config(), &uri, &params, &cursors, page.limit);
    Ok((headers, Json(json!(items))))
}

/// `POST /api/v1/yonder/collections/{id}/statuses/{status_id}` — add a
/// visible status to an owned collection. Idempotent: a repeat add is
/// a 200 replay without re-federation.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/collections/{id}/statuses/{status_id}",
    tag = "collections",
    params(
        ("id" = String, Path, description = "Collection id"),
        ("status_id" = String, Path, description = "Status id"),
    ),
    responses(
        (status = 200, description = "The collection"),
        (status = 403, description = "The author refuses collection", body = crate::error::ErrorBody),
        (status = 404, description = "Collection or status not found", body = crate::error::ErrorBody),
        (status = 422, description = "The post does not fit this visibility", body = crate::error::ErrorBody),
    )
)]
pub async fn add_status(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path((id, status_id)): Path<(i64, i64)>,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let collection = store::get_owned(&state.db, auth.account_id, id).await?;
    let ctx = PostContext::new(&state);
    let status = load_visible(&ctx, status_id, Some(auth.account_id)).await?;
    let status = normalize_boost(&state.db, status).await?;

    if !access::post_fits(&status.visibility, &collection.visibility) {
        return Err(Error::Validation(
            "this post's visibility is too narrow for this collection".into(),
        ));
    }
    let policy: String = sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
        .bind(status.account_id)
        .fetch_optional(&state.db)
        .await?
        .unwrap_or_else(|| "everyone".to_string());
    let owner_follows_author: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(collection.account_id)
    .bind(status.account_id)
    .fetch_one(&state.db)
    .await?;
    if !access::consent(
        &policy,
        status.account_id == collection.account_id,
        owner_follows_author,
        &collection.visibility,
    ) {
        return Err(Error::Forbidden(CONSENT_REFUSAL));
    }

    let inserted = store::add_item(&state.db, id, status.id, auth.account_id).await?;
    if inserted {
        // Local subscribers learn about a local owner's add through
        // their own boost, independent of federation transport.
        let post_ctx = PostContext::new(&state);
        follows::boost_matching_subscribers(&post_ctx, &CollectionRef::Local(id), status.id)
            .await?;
    }
    if inserted && federates(&collection.visibility) {
        if let Some(ap) = state.ap.as_ref() {
            if let Err(e) = publish_add(ap, &collection, &status).await {
                tracing::warn!(error = %e, collection_id = id, status_id = status.id,
                    "collection Add publish failed");
            }
        }
    }
    Ok(Json(
        local_entity(&state, &collection, Some(auth.account_id)).await?,
    ))
}

/// `DELETE /api/v1/yonder/collections/{id}/statuses/{status_id}` — the
/// owner removes an item; the post's author withdraws their post.
/// Anyone else gets 404.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/collections/{id}/statuses/{status_id}",
    tag = "collections",
    params(
        ("id" = String, Path, description = "Collection id"),
        ("status_id" = String, Path, description = "Status id"),
    ),
    responses(
        (status = 200, description = "Item removed"),
        (status = 404, description = "Not found, or neither owner nor author", body = crate::error::ErrorBody),
    )
)]
pub async fn remove_status(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path((id, status_id)): Path<(i64, i64)>,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let collection = store::get(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("collection".into()))?;
    // Like adds, removals name the original when the client passes a
    // boost row — save sheets are opened from boost wrappers as often
    // as from the original status.
    // `load_any` keeps tombstoned rows removable: their URI is still
    // the object remote recipients know, so the ledger-exact Remove
    // must not be skipped merely because the post was hard-deleted
    // locally first.
    let status = match crate::posts::load_any(&state.db, status_id).await? {
        Some(status) => Some(normalize_boost(&state.db, status).await?),
        None => None,
    };
    let status_id = status.as_ref().map(|status| status.id).unwrap_or(status_id);

    if collection.account_id == auth.account_id {
        if store::remove_item(&state.db, id, status_id).await? && federates(&collection.visibility)
        {
            if let (Some(ap), Some(status)) = (state.ap.as_ref(), status) {
                if let Err(e) = publish_remove(ap, &collection, &status).await {
                    tracing::warn!(error = %e, collection_id = id, status_id,
                        "collection Remove publish failed");
                }
            }
        }
        return Ok(Json(json!({})));
    }

    let status = status.ok_or_else(|| Error::NotFound("status".into()))?;
    if status.account_id != auth.account_id
        || store::get_item(&state.db, id, status_id).await?.is_none()
    {
        // One indistinguishable 404 both for non-authors and for
        // authors whose post was never collected: otherwise the
        // endpoint is a membership oracle.
        return Err(Error::NotFound("collection item".into()));
    }
    jobs::withdraw(&state, auth.account_id, CollectionRef::Local(id), status_id).await?;
    Ok(Json(json!({})))
}

/// `GET /api/v1/yonder/statuses/{id}/collections` — the caller's own
/// collections containing the status.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/statuses/{id}/collections",
    tag = "collections",
    params(("id" = String, Path, description = "Status id")),
    responses(
        (status = 200, description = "Collections containing the status"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn status_collections(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "read:collections")?;
    // Membership is stored against the original status, while the
    // save sheet often opens on a boost wrapper. Normalize the lookup
    // the same way add/remove do.
    let id = match crate::posts::load(&state.db, id).await? {
        Some(status) => normalize_boost(&state.db, status).await?.id,
        None => id,
    };
    let rows = store::collections_containing(&state.db, auth.account_id, id).await?;
    let mut entities = Vec::with_capacity(rows.len());
    for row in rows {
        entities.push(local_entity(&state, &row, Some(auth.account_id)).await?);
    }
    Ok(Json(json!(entities)))
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

/// Shared follow/unfollow body for the local-collection subscription
/// endpoints.
async fn subscribe_local(
    state: &Arc<AppState>,
    auth: &AuthContext,
    id: i64,
    transport: &str,
) -> Result<Json<Value>> {
    gate(state)?;
    require_scope(&state.config(), auth, "write:collections")?;
    let row =
        follows::subscribe(state, auth.account_id, CollectionRef::Local(id), transport).await?;
    let _ = row;
    let collection = store::get(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("collection".into()))?;
    Ok(Json(
        local_entity(state, &collection, Some(auth.account_id)).await?,
    ))
}

async fn unsubscribe_local(
    state: &Arc<AppState>,
    auth: &AuthContext,
    id: i64,
) -> Result<Json<Value>> {
    gate(state)?;
    require_scope(&state.config(), auth, "write:collections")?;
    follows::unsubscribe(state, auth.account_id, CollectionRef::Local(id)).await?;
    Ok(Json(json!({})))
}

/// `POST /api/v1/yonder/collections/{id}/follow` — Tier A (Yonder
/// collection follow).
#[utoipa::path(
    post,
    path = "/api/v1/yonder/collections/{id}/follow",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "The collection, flagged subscribed"),
        (status = 404, description = "Collection not found", body = crate::error::ErrorBody),
    )
)]
pub async fn follow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    subscribe_local(&state, &auth, id, "yonder").await
}

/// `DELETE /api/v1/yonder/collections/{id}/follow`.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/collections/{id}/follow",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "Subscription removed"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn unfollow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    unsubscribe_local(&state, &auth, id).await
}

/// `POST /api/v1/yonder/collections/{id}/owner-follow` — Tier B
/// (follow the owner actor, collection posts only).
#[utoipa::path(
    post,
    path = "/api/v1/yonder/collections/{id}/owner-follow",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "The collection, flagged subscribed"),
        (status = 404, description = "Collection not found", body = crate::error::ErrorBody),
    )
)]
pub async fn owner_follow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    subscribe_local(&state, &auth, id, "actor").await
}

/// `DELETE /api/v1/yonder/collections/{id}/owner-follow`.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/collections/{id}/owner-follow",
    tag = "collections",
    params(("id" = String, Path, description = "Collection id")),
    responses(
        (status = 200, description = "Subscription removed"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn owner_unfollow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    unsubscribe_local(&state, &auth, id).await
}

/// `POST /api/v1/yonder/remote-collections/follow` — `{uri,
/// transport}` where transport is `pull`, `actor` or `yonder`. The
/// document is fetched (and cached) before the subscription is
/// recorded. `DELETE` with the same body unsubscribes.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/remote-collections/follow",
    tag = "collections",
    responses(
        (status = 200, description = "The remote collection, flagged subscribed"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid uri or transport", body = crate::error::ErrorBody),
    )
)]
pub async fn remote_follow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let params = body_params(request).await?;
    let uri = param(&params, "uri")
        .ok_or_else(|| Error::Validation("uri is required".into()))?
        .to_string();
    let transport = param(&params, "transport")
        .ok_or_else(|| Error::Validation("transport is required".into()))?;
    if !matches!(transport, "pull" | "actor" | "yonder") {
        return Err(Error::Validation("invalid collection transport".into()));
    }
    let ap = state
        .ap
        .as_ref()
        .ok_or_else(|| Error::Validation("federation is disabled".into()))?;
    if ingest::local_collection_ref(&ap.core.base_url, &uri).is_some() {
        return Err(Error::Validation(
            "local collections use their own subscription endpoints".into(),
        ));
    }
    // Tier A/B can subscribe to a pushed followers-only collection that
    // is already cached. Pull fetch is instance-signed and intentionally
    // cannot dereference those documents, so only `pull` (or a first-time
    // public document) requires the network fetch.
    let cached = store::get_by_uri(&state.db, &uri).await?;
    // A fetch settles boost-pending items, so a subscribe-time pull
    // does not leave a pending boost waiting for the next refresh.
    let post_ctx = PostContext::new(&state);
    let remote = match (transport, cached) {
        ("pull", _) => ingest::fetch_remote_collection(ap, Some(&post_ctx), &uri).await?,
        (_, Some(cached)) => cached,
        (_, None) => ingest::fetch_remote_collection(ap, Some(&post_ctx), &uri).await?,
    };
    follows::subscribe(
        &state,
        auth.account_id,
        CollectionRef::Remote(remote.uri.clone()),
        transport,
    )
    .await?;
    Ok(Json(
        remote_entity(&state, &remote, Some(auth.account_id)).await?,
    ))
}

/// `DELETE /api/v1/yonder/remote-collections/follow` — `{uri}`.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/remote-collections/follow",
    tag = "collections",
    responses(
        (status = 200, description = "Subscription removed"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn remote_unfollow(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let params = body_params(request).await?;
    let uri = param(&params, "uri")
        .ok_or_else(|| Error::Validation("uri is required".into()))?
        .to_string();
    follows::unsubscribe(&state, auth.account_id, CollectionRef::Remote(uri)).await?;
    Ok(Json(json!({})))
}

/// `POST /api/v1/yonder/remote-collections/refresh` — `{uri}`; re-runs
/// the pull fetch ("Check for updates").
#[utoipa::path(
    post,
    path = "/api/v1/yonder/remote-collections/refresh",
    tag = "collections",
    responses(
        (status = 200, description = "The refreshed remote collection"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 422, description = "Invalid uri", body = crate::error::ErrorBody),
    )
)]
pub async fn remote_refresh(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    gate(&state)?;
    require_scope(&state.config(), &auth, "write:collections")?;
    let params = body_params(request).await?;
    let uri = param(&params, "uri")
        .ok_or_else(|| Error::Validation("uri is required".into()))?
        .to_string();
    let valid_remote_url = url::Url::parse(&uri)
        .ok()
        .is_some_and(|url| matches!(url.scheme(), "http" | "https"));
    if !valid_remote_url {
        return Err(Error::Validation("invalid remote collection uri".into()));
    }
    let ap = state
        .ap
        .as_ref()
        .ok_or_else(|| Error::Validation("federation is disabled".into()))?;
    if ingest::local_collection_ref(&ap.core.base_url, &uri).is_some() {
        return Err(Error::Validation(
            "local collections cannot be cached as remote collections".into(),
        ));
    }
    let post_ctx = PostContext::new(&state);
    let remote = ingest::fetch_remote_collection(ap, Some(&post_ctx), &uri).await?;
    Ok(Json(
        remote_entity(&state, &remote, Some(auth.account_id)).await?,
    ))
}

/// `GET /api/v1/yonder/remote-collections/{id}` — one cached remote
/// collection. Public hints are anonymous-readable; narrower hints use
/// the same audience rule as local collections.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/remote-collections/{id}",
    tag = "collections",
    params(("id" = String, Path, description = "Remote collection cache id")),
    responses(
        (status = 200, description = "The remote collection"),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn remote_show(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    gate(&state)?;
    if let Some(auth) = &auth.0 {
        require_scope(&state.config(), auth, "read:collections")?;
    }
    let viewer = auth.0.as_ref().map(|auth| auth.account_id);
    let remote = load_remote_viewable(&state, id, viewer).await?;
    Ok(Json(remote_entity(&state, &remote, viewer).await?))
}

/// `GET /api/v1/yonder/remote-collections/{id}/statuses` — materialized
/// items in remote document order, cursor-paginated by item position.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/remote-collections/{id}/statuses",
    tag = "collections",
    params(("id" = String, Path, description = "Remote collection cache id")),
    responses(
        (status = 200, description = "Statuses (Link-header paginated)"),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn remote_statuses(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Path(id): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
) -> Result<(HeaderMap, Json<Value>)> {
    gate(&state)?;
    if let Some(auth) = &auth.0 {
        require_scope(&state.config(), auth, "read:collections")?;
    }
    let viewer = auth.0.as_ref().map(|auth| auth.account_id);
    let remote = load_remote_viewable(&state, id, viewer).await?;
    let ctx = PostContext::new(&state);
    let page = paginate::parse(&params);
    let rows = store::remote_items_page(&state.db, remote.id, viewer, &page).await?;
    let cursors: Vec<i64> = rows.iter().map(|(_, cursor)| *cursor).collect();
    let statuses: Vec<StatusRow> = rows.into_iter().map(|(status, _)| status).collect();
    let items = entity::status_entities(&ctx, &statuses, viewer).await?;
    let headers = paginate::headers(&state.config(), &uri, &params, &cursors, page.limit);
    Ok((headers, Json(json!(items))))
}

// ---------------------------------------------------------------------------
// Account collections
// ---------------------------------------------------------------------------

/// `GET /api/v1/yonder/accounts/{id}/collections` — the account's
/// collections the viewer may view; anonymous callers see `public`
/// ones only.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/accounts/{id}/collections",
    tag = "collections",
    params(("id" = String, Path, description = "Account id")),
    responses(
        (status = 200, description = "Visible collections (Link-header paginated)"),
        (status = 404, description = "Account not found", body = crate::error::ErrorBody),
    )
)]
pub async fn account_collections(
    State(state): State<Arc<AppState>>,
    auth: MaybeAuth,
    Path(id): Path<i64>,
    Query(params): Query<HashMap<String, String>>,
    uri: Uri,
) -> Result<(HeaderMap, Json<Value>)> {
    gate(&state)?;
    if let Some(auth) = &auth.0 {
        require_scope(&state.config(), auth, "read:collections")?;
    }
    let viewer = auth.0.as_ref().map(|a| a.account_id);
    let (owner_domain, actor_id): (Option<String>, String) = sqlx::query_as(
        "SELECT domain, actor_id FROM accounts WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| Error::NotFound("account".into()))?;
    let page = paginate::parse(&params);
    let mut entities = Vec::new();
    let cursors: Vec<i64>;
    if owner_domain.is_none() {
        let rows = store::list_visible_to(&state.db, viewer, id, &page).await?;
        cursors = rows.iter().map(|c| c.id).collect();
        for row in rows {
            entities.push(local_entity(&state, &row, viewer).await?);
        }
    } else {
        // A remote owner's collections are discovered through the
        // actor's advertised index and served from the cache; the
        // discovery is best-effort, so an unreachable origin yields an
        // empty tab rather than an error.
        let ap = state
            .ap
            .as_ref()
            .ok_or_else(|| Error::Validation("federation is disabled".into()))?;
        // Visibility is applied before paging: hidden cached rows must
        // not spend the page limit or yield cursors of their own.
        let mut visible = Vec::new();
        for row in ingest::discover_account_collections(ap, id, &actor_id).await? {
            let facts = remote_viewer_facts(&state.db, &row, viewer).await?;
            if access::can_view(&row.visibility_hint, facts) {
                visible.push(row);
            }
        }
        let mut rows: Vec<RemoteCollectionRow> = visible
            .into_iter()
            .filter(|row| page.max_id.is_none_or(|max| row.id < max))
            .filter(|row| page.since_id.is_none_or(|since| row.id > since))
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.id));
        rows.truncate(usize::try_from(page.limit).unwrap_or(20));
        cursors = rows.iter().map(|row| row.id).collect();
        for row in &rows {
            entities.push(remote_entity(&state, row, viewer).await?);
        }
    }
    let headers = paginate::headers(&state.config(), &uri, &params, &cursors, page.limit);
    Ok((headers, Json(json!(entities))))
}
