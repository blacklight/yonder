//! `/api/v1/yonder/thread*` — thread subscriptions.
//!
//! The subscription state is deliberately small and explicit:
//! `in_timeline` controls home-index fan-out, `notify` controls the
//! `status` notification, and `root_id` reports the materialized root
//! the row is currently keyed to. The threads listing is a read with a
//! specified marker side effect: it returns the oldest unread visible
//! replies since `last_seen_status_id` in bounded pages, then advances
//! the marker without moving past visible replies that were not
//! returned.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{
    extract::{Path, Query, Request, State},
    response::{IntoResponse, Json, Response},
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use utoipa::ToSchema;

use crate::{
    auth::scopes::require_scope,
    groups::threads,
    http::{middleware::auth::AuthContext, paginate, AppState},
    jobs::JobKind,
    posts::{self, PostContext, StatusRow},
    users::account,
    Error, Result,
};

/// Subscription mutation payload. Missing booleans keep the current
/// value on an existing subscription and default to `true` for a new
/// one — the same defaults as the `thread_subscriptions` table.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ThreadSubscriptionBody {
    /// Add future thread replies to the follower's home timeline.
    pub in_timeline: Option<bool>,
    /// Notify about future thread replies.
    pub notify: Option<bool>,
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// JSON or form body, with an empty body accepted as "use the
/// defaults" — clients treat subscription endpoints as actions and
/// often POST no entity body at all.
async fn parse_subscription_body(request: Request) -> Result<ThreadSubscriptionBody> {
    let content_type = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|e| Error::Validation(format!("failed to read body: {e}")))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(ThreadSubscriptionBody::default());
    }
    if content_type.starts_with("application/x-www-form-urlencoded") {
        let mut out = ThreadSubscriptionBody::default();
        for (key, value) in url::form_urlencoded::parse(&bytes) {
            let parsed = parse_bool(&value);
            match key.as_ref() {
                "in_timeline" => {
                    out.in_timeline = Some(parsed.ok_or_else(|| {
                        Error::Validation("in_timeline must be true or false".into())
                    })?)
                }
                "notify" => {
                    out.notify =
                        Some(parsed.ok_or_else(|| {
                            Error::Validation("notify must be true or false".into())
                        })?)
                }
                _ => {}
            }
        }
        return Ok(out);
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Validation(format!("malformed JSON body: {e}")))
}

async fn load_visible_status(state: &AppState, id: i64, viewer: i64) -> Result<StatusRow> {
    let status = posts::load(&state.db, id)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))?;
    if !posts::can_see(&state.db, &status, Some(viewer)).await? {
        return Err(Error::NotFound("status".into()));
    }
    Ok(status)
}

fn subscription_state_json(
    root_id: i64,
    subscription: Option<&threads::ThreadSubscription>,
) -> Value {
    json!({
        "root_id": root_id.to_string(),
        "following": subscription.is_some(),
        "in_timeline": subscription.is_some_and(|s| s.in_timeline),
        "notify": subscription.is_some_and(|s| s.notify),
        "last_seen_status_id": subscription.and_then(|s| s.last_seen_status_id).map(|id| id.to_string()),
    })
}

async fn root_for_status(state: &AppState, status_id: i64) -> Result<i64> {
    threads::root_of(&state.db, status_id, state.config().remote_context.path_max)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))
}

/// Enqueue a background expansion when the materialized chain top is
/// itself an orphan remote reply. This is deliberately best-effort:
/// subscription state is already durable, and the ordinary selection
/// expansion remains a fallback.
async fn enqueue_context_if_incomplete(state: &AppState, status_id: i64) {
    let cap = state.config().remote_context.path_max;
    let chain = match threads::chain_of(&state.db, status_id, cap).await {
        Ok(chain) => chain,
        Err(e) => {
            tracing::warn!(status_id, error = %e, "thread chain lookup failed");
            return;
        }
    };
    let Some(&top_id) = chain.last() else {
        return;
    };
    let top = match posts::load(&state.db, top_id).await {
        Ok(Some(top)) => top,
        _ => return,
    };
    if top.local || top.in_reply_to_id.is_some() || top.in_reply_to_uri.is_none() {
        return;
    }
    // Repeated subscribe calls must not turn into queue amplification.
    // The expansion grace window is the natural dedupe horizon: another
    // expansion inside it would be redundant even if the first one has
    // already finished. Failure of this best-effort guard falls back to
    // the ordinary enqueue rather than failing the subscription.
    let dedupe_key = state
        .redis
        .key(&format!("thread-subscription-expand:{}", top.id));
    if let Ok(mut conn) = state.redis.conn().await {
        let ttl = state.config().remote_context.expansion_grace_seconds.max(1);
        match redis::cmd("SET")
            .arg(&dedupe_key)
            .arg("1")
            .arg("NX")
            .arg("EX")
            .arg(ttl)
            .query_async::<Option<String>>(&mut *conn)
            .await
        {
            Ok(None) => return,
            Ok(Some(_)) => {}
            Err(e) => {
                tracing::warn!(status_id = top.id, error = %e, "thread expansion dedupe failed")
            }
        }
    }
    if let Err(e) = state
        .dispatcher
        .enqueue(
            JobKind::ThreadExpand,
            json!({"status_id": top.id, "round": 0}),
        )
        .await
    {
        if let Ok(mut conn) = state.redis.conn().await {
            let _ = redis::cmd("DEL")
                .arg(&dedupe_key)
                .query_async::<()>(&mut *conn)
                .await;
        }
        tracing::warn!(
            status_id = top.id,
            error = %e,
            "thread subscription expansion enqueue failed"
        );
    }
}

/// `POST /api/v1/yonder/statuses/{id}/thread_subscription` — follow a
/// thread or update the follow flags. Repeating the call is idempotent
/// for identical flags; omitted flags preserve the current setting.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/statuses/{id}/thread_subscription",
    tag = "threads",
    params(("id" = String, Path, description = "Status id anywhere in the thread")),
    request_body = ThreadSubscriptionBody,
    responses(
        (status = 200, description = "Thread subscription state"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 403, description = "Scope or account-state gate", body = crate::error::ErrorBody),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
        (status = 422, description = "Malformed body", body = crate::error::ErrorBody),
    )
)]
pub async fn subscribe(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:follows")?;
    let body = parse_subscription_body(request).await?;
    load_visible_status(&state, id, auth.account_id).await?;
    let cap = state.config().remote_context.path_max;
    let existing = threads::state_for_status(&state.db, auth.account_id, id, cap).await?;
    let in_timeline = body
        .in_timeline
        .or(existing.as_ref().map(|s| s.in_timeline))
        .unwrap_or(true);
    let notify = body
        .notify
        .or(existing.as_ref().map(|s| s.notify))
        .unwrap_or(true);
    let subscription = threads::subscribe(&state.db, auth.account_id, id, in_timeline, notify, cap)
        .await?
        .ok_or_else(|| Error::NotFound("status".into()))?;
    enqueue_context_if_incomplete(&state, id).await;
    Ok(Json(subscription_state_json(
        subscription.root_status_id,
        Some(&subscription),
    )))
}

/// `GET /api/v1/yonder/statuses/{id}/thread_subscription` — current
/// state for the thread containing the status.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/statuses/{id}/thread_subscription",
    tag = "threads",
    params(("id" = String, Path, description = "Status id anywhere in the thread")),
    responses(
        (status = 200, description = "Thread subscription state"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn state(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read:follows")?;
    load_visible_status(&state, id, auth.account_id).await?;
    let cap = state.config().remote_context.path_max;
    let root = root_for_status(&state, id).await?;
    let subscription = threads::state_for_status(&state.db, auth.account_id, id, cap).await?;
    Ok(Json(subscription_state_json(root, subscription.as_ref())))
}

/// `DELETE /api/v1/yonder/statuses/{id}/thread_subscription` —
/// unfollow. Chain-aware and idempotent: orphan-keyed duplicates go
/// away even when the asynchronous re-key pass has not run yet.
#[utoipa::path(
    delete,
    path = "/api/v1/yonder/statuses/{id}/thread_subscription",
    tag = "threads",
    params(("id" = String, Path, description = "Status id anywhere in the thread")),
    responses(
        (status = 200, description = "Thread subscription state after removal"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "Not found or not visible", body = crate::error::ErrorBody),
    )
)]
pub async fn unsubscribe(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Path(id): Path<i64>,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:follows")?;
    load_visible_status(&state, id, auth.account_id).await?;
    let cap = state.config().remote_context.path_max;
    threads::unsubscribe_for_status(&state.db, auth.account_id, id, cap).await?;
    let root = root_for_status(&state, id).await?;
    Ok(Json(subscription_state_json(root, None)))
}

const SCAN_LIMIT: i64 = 100;
const RENDER_LIMIT: usize = 20;

/// One listing row before entity rendering.
struct PreparedThread {
    subscription: threads::ThreadSubscription,
    root: StatusRow,
    group_id: Option<i64>,
    replies: Vec<StatusRow>,
    marker_update: Option<i64>,
}

/// Oldest unread reply ids in `root_id`'s descendant tree, oldest
/// first. The read marker is the cursor: bounded oldest-first pages let
/// repeated reads drain a long unread backlog without skipping visible
/// replies. `since` filters the unread view but not the tree walk
/// itself; the depth cap is the same ancestor/thread cap used
/// everywhere else. `UNION` deduplicates repeated (id, depth) pairs —
/// a cycle still visits a node at several depths — and the depth cap
/// keeps the walk finite. The bound is on the scanned/output rows
/// (SCAN_LIMIT rows, RENDER_LIMIT replies), not on the subtree walk
/// itself.
async fn descendant_page(state: &AppState, root_id: i64, since: Option<i64>) -> Result<Vec<i64>> {
    sqlx::query_scalar(
        "WITH RECURSIVE descendants(id, depth) AS ( \
             SELECT s.id, 1 FROM statuses s \
             WHERE s.in_reply_to_id = $1 AND NOT s.tombstone \
             UNION \
             SELECT s.id, descendants.depth + 1 \
             FROM statuses s JOIN descendants ON s.in_reply_to_id = descendants.id \
             WHERE descendants.depth < $2 AND NOT s.tombstone \
         ) \
         SELECT id FROM descendants \
         WHERE ($3::bigint IS NULL OR id > $3) \
         ORDER BY id ASC LIMIT $4",
    )
    .bind(root_id)
    .bind(state.config().remote_context.path_max as i64)
    .bind(since)
    .bind(SCAN_LIMIT)
    .fetch_all(&state.db)
    .await
    .map_err(Into::into)
}

/// `GET /api/v1/yonder/threads?scope=subscribed` — followed threads.
/// Every item carries the root status, the associated group when one
/// is known, and up to twenty of the oldest visible replies newer than
/// the previous read marker. Reading advances that marker as a cursor:
/// repeated reads drain longer backlogs in batches instead of skipping
/// the overflow.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/threads",
    tag = "threads",
    params(
        ("scope" = Option<String>, Query, description = "Only subscribed is supported"),
        ("max_id" = Option<i64>, Query), ("min_id" = Option<i64>, Query), ("limit" = Option<i64>, Query),
    ),
    responses(
        (status = 200, description = "Followed threads (Link header carries cursors)"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 422, description = "Unknown scope", body = crate::error::ErrorBody),
    )
)]
pub async fn list_subscribed(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    Query(params): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> Result<Response> {
    require_scope(&state.config(), &auth, "read:follows")?;
    let scope = params
        .get("scope")
        .map(String::as_str)
        .unwrap_or("subscribed");
    if scope != "subscribed" {
        return Err(Error::Validation(
            "only scope=subscribed is supported for threads".into(),
        ));
    }
    let page = paginate::parse(&params);
    let rows = sqlx::query(
        "SELECT account_id, root_status_id, in_timeline, notify, last_seen_status_id, created_at \
         FROM thread_subscriptions \
         WHERE account_id = $1 \
           AND ($2::bigint IS NULL OR root_status_id < $2) \
           AND ($3::bigint IS NULL OR root_status_id > $3) \
         ORDER BY root_status_id DESC LIMIT $4",
    )
    .bind(auth.account_id)
    .bind(page.max_id)
    .bind(page.since_id)
    .bind(page.limit)
    .fetch_all(&state.db)
    .await?;
    let subscriptions: Vec<threads::ThreadSubscription> =
        rows.iter().map(threads::row_to_subscription).collect();
    let root_ids: Vec<i64> = subscriptions.iter().map(|s| s.root_status_id).collect();
    let root_rows = posts::load_many(&state.db, &root_ids).await?;
    let root_vec: Vec<StatusRow> = root_rows.values().cloned().collect();
    let visible_roots = posts::visible_ids(&state.db, &root_vec, Some(auth.account_id)).await?;

    // One grouped lookup for every visible root instead of one query
    // per subscription row.
    let visible_root_ids: Vec<i64> = root_vec
        .iter()
        .filter(|row| visible_roots.contains(&row.id))
        .map(|row| row.id)
        .collect();
    let mut group_map: HashMap<i64, i64> = HashMap::new();
    if !visible_root_ids.is_empty() {
        let group_rows = sqlx::query(
            "SELECT DISTINCT ON (sg.status_id) sg.status_id, sg.group_id \
             FROM status_groups sg \
             JOIN accounts a ON a.id = sg.group_id \
             WHERE sg.status_id = ANY($1) AND a.actor_type = 'Group' \
               AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
             ORDER BY sg.status_id, \
               CASE sg.source WHEN 'announce' THEN 0 WHEN 'local' THEN 1 ELSE 2 END",
        )
        .bind(&visible_root_ids)
        .fetch_all(&state.db)
        .await?;
        for row in &group_rows {
            group_map.insert(row.get("status_id"), row.get("group_id"));
        }
    }

    let mut prepared = Vec::new();
    for subscription in subscriptions {
        let Some(root) = root_rows.get(&subscription.root_status_id).cloned() else {
            continue;
        };
        if !visible_roots.contains(&root.id) {
            continue;
        }
        let group_id = group_map.get(&root.id).copied();
        let reply_ids = descendant_page(&state, root.id, subscription.last_seen_status_id).await?;
        let scanned_end = reply_ids.last().copied();
        let reply_map = posts::load_many(&state.db, &reply_ids).await?;
        let mut reply_rows: Vec<StatusRow> = reply_ids
            .iter()
            .filter_map(|id| reply_map.get(id).cloned())
            .collect();
        let visible_replies =
            posts::visible_ids(&state.db, &reply_rows, Some(auth.account_id)).await?;
        reply_rows.retain(|row| visible_replies.contains(&row.id));
        reply_rows.truncate(RENDER_LIMIT);
        // Ids arrive oldest-first. When the visible page is full there
        // may be further visible unread replies inside the scan window,
        // so the marker must stop at the newest returned reply. When it
        // is not full, every visible reply in the window was returned
        // and the marker can skip the window's trailing invisible rows.
        let marker_update = if reply_rows.len() >= RENDER_LIMIT {
            reply_rows.last().map(|row| row.id)
        } else {
            scanned_end
        };
        prepared.push(PreparedThread {
            subscription,
            root,
            group_id,
            replies: reply_rows,
            marker_update,
        });
    }

    // Render every status in one batch. `status_entities` preserves
    // input order, so zipping rows and values rebuilds the id map.
    let mut render_rows = Vec::new();
    let mut render_seen = HashSet::new();
    for item in &prepared {
        if render_seen.insert(item.root.id) {
            render_rows.push(item.root.clone());
        }
        for reply in &item.replies {
            if render_seen.insert(reply.id) {
                render_rows.push(reply.clone());
            }
        }
    }
    let mut ctx = PostContext::new(&state);
    ctx.set_client_app(auth.app_name.as_deref());
    let rendered =
        posts::entity::status_entities(&ctx, &render_rows, Some(auth.account_id)).await?;
    let status_entities: HashMap<i64, Value> =
        render_rows.iter().map(|row| row.id).zip(rendered).collect();

    let mut group_ids: Vec<i64> = prepared.iter().filter_map(|item| item.group_id).collect();
    group_ids.sort_unstable();
    group_ids.dedup();
    let group_rows = account::load_many(&state.db, &group_ids).await?;
    let base_url = ctx.base_url();
    let rendered_groups =
        account::account_entities(&state.db, &state.config(), &base_url, &group_rows).await?;
    let group_entities: HashMap<i64, Value> = group_rows
        .iter()
        .map(|row| row.id)
        .zip(rendered_groups)
        .collect();

    let mut out = Vec::with_capacity(prepared.len());
    let mut marker_updates = Vec::new();
    for item in prepared {
        if let Some(marker) = item.marker_update {
            marker_updates.push((item.subscription.root_status_id, marker));
        }
        let root_entity = status_entities
            .get(&item.root.id)
            .cloned()
            .unwrap_or(Value::Null);
        let group_entity = item
            .group_id
            .and_then(|id| group_entities.get(&id).cloned())
            .unwrap_or(Value::Null);
        let replies: Vec<Value> = item
            .replies
            .iter()
            .filter_map(|row| status_entities.get(&row.id).cloned())
            .collect();
        out.push(json!({
            "root_id": item.subscription.root_status_id.to_string(),
            "in_timeline": item.subscription.in_timeline,
            "notify": item.subscription.notify,
            "root": root_entity,
            "group": group_entity,
            "replies": replies,
        }));
    }

    // The read marker is the backlog cursor. It normally advances to
    // the newest returned reply; when every visible reply in the scan
    // window fit in the page it advances to the window end instead, so
    // trailing invisible replies cannot pin the marker forever. It
    // never advances past a visible reply omitted by the twenty-row
    // render bound — that overflow is returned by the next read.
    for (root_id, marker) in marker_updates {
        sqlx::query(
            "UPDATE thread_subscriptions SET last_seen_status_id = $3 \
             WHERE account_id = $1 AND root_status_id = $2 \
               AND (last_seen_status_id IS NULL OR last_seen_status_id < $3)",
        )
        .bind(auth.account_id)
        .bind(root_id)
        .bind(marker)
        .execute(&state.db)
        .await?;
    }

    let mut response = Json(json!(out)).into_response();
    response.headers_mut().extend(paginate::headers(
        &state.config(),
        &uri,
        &params,
        &root_ids,
        page.limit,
    ));
    Ok(response)
}
