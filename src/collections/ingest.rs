//! Remote collection pull ingest and inbound collection activity
//! processing.
//!
//! Pull ingest is Pixelfed-compatible: a signed GET of the document,
//! `first`/`next` page walking under hard caps, and hash-based change
//! detection. `fetch_remote_object_detailed` can neither pass request
//! headers nor expose the response `ETag`, so revalidation relies on
//! the item-list hash alone — the `etag` column stays NULL until the
//! fetch seam grows header support.
//!
//! Inbound processing runs in `CollectionInbound` jobs: the
//! synchronous `on_activity` hook only verifies and enqueues.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    activitypub::{lookup, ApContext},
    collections::{federation::publish_remove, follows, store},
    jobs::{Dispatcher, JobContext, JobHandler, JobKind},
    posts::{self, PostContext},
    Error, Result,
};

use super::model::{
    CollectionRef, RemoteCollectionItemRow, RemoteCollectionRow, REPLICATION_ITEM_CAP,
};
use super::store::RemoteCollectionUpsert;

/// Page-walk cap: at most this many `first`/`next` hops per pull.
const MAX_PAGES: usize = 10;
/// Item cap: at most this many items materialize per collection.
const MAX_ITEMS: usize = REPLICATION_ITEM_CAP;
/// Per-author cap: at most this many items sharing one item host and
/// `attributedTo` key (string items key on the host alone).
const MAX_PER_ACTOR: usize = 100;
/// `pull` subscriptions refresh once the cached document is this old.
const STALE_HOURS: i64 = 24;
/// Per-collection refresh attempts before the sweep gives up until the
/// next stale window.
const MAX_ATTEMPTS: i64 = 3;
/// Delay between refresh retries.
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Sweep fan-out batch size.
const SWEEP_BATCH: i64 = 100;

fn value_uri(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| {
        v.as_str()
            .or_else(|| v.get("id").and_then(|id| id.as_str()))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// String values of a possibly multi-valued addressing field
/// (strings, arrays, objects with `id`).
fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("id").and_then(|id| id.as_str()))
                    .map(str::to_string)
            })
            .collect(),
        Some(obj @ Value::Object(_)) => obj
            .get("id")
            .and_then(|id| id.as_str())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The collection document type when `type` (a string or an array)
/// contains one of the supported collection types.
fn collection_doc_type(doc: &Value) -> Option<&'static str> {
    const TYPES: [&str; 2] = ["PostCollection", "OrderedCollection"];
    let matches_type = |t: &str| -> Option<&'static str> {
        TYPES
            .iter()
            .copied()
            .find(|known| t.eq_ignore_ascii_case(known))
    };
    match doc.get("type") {
        Some(Value::String(t)) => matches_type(t),
        Some(Value::Array(types)) => types.iter().find_map(|t| t.as_str().and_then(matches_type)),
        _ => None,
    }
}

/// Visibility hint carried by a collection document or inferred from
/// the lifecycle activity's audience. Anything not explicitly public
/// fails closed to `followers_only`; pull ingest passes `public` as the
/// default because it already refuses non-public addressing.
fn visibility_hint(doc: &Value, activity: Option<&Value>, default: &'static str) -> String {
    if let Some(explicit) = doc
        .get("collectionVisibility")
        .or_else(|| doc.get("visibility"))
        .and_then(|v| v.as_str())
    {
        return if explicit == "public" {
            "public".into()
        } else {
            "followers_only".into()
        };
    }
    let mut addressing = str_list(doc.get("to"));
    addressing.extend(str_list(doc.get("cc")));
    if let Some(activity) = activity {
        addressing.extend(str_list(activity.get("to")));
        addressing.extend(str_list(activity.get("cc")));
    }
    if addressing.is_empty() {
        default.into()
    } else if addressing.iter().any(|a| a == pubby_sdk::AS_PUBLIC) {
        "public".into()
    } else {
        "followers_only".into()
    }
}

fn uri_host(uri: &str) -> String {
    url::Url::parse(uri)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

/// Metadata validated and extracted from a remote collection document.
#[derive(Debug, Clone, PartialEq)]
struct ParsedDoc {
    doc_type: &'static str,
    attributed_to: String,
    title: Option<String>,
    summary: Option<String>,
    sensitive: bool,
    total_items: Option<i32>,
    updated: Option<DateTime<Utc>>,
}

/// Validate a fetched collection document against the pull rules:
/// supported type, same-origin `attributedTo`, and public addressing
/// whenever addressing is present.
fn validate_collection_document(doc: &Value, uri: &str) -> Result<ParsedDoc> {
    let doc_type = collection_doc_type(doc)
        .ok_or_else(|| Error::Validation("unsupported collection type".into()))?;
    let attributed_to = value_uri(doc.get("attributedTo"))
        .ok_or_else(|| Error::Validation("collection lacks attributedTo".into()))?;
    if !crate::search::resolve::same_origin(uri, &attributed_to) {
        return Err(Error::Validation(
            "collection attributedTo is off-origin".into(),
        ));
    }
    let mut addressing = str_list(doc.get("to"));
    addressing.extend(str_list(doc.get("cc")));
    if !addressing.is_empty() && !addressing.iter().any(|a| a == pubby_sdk::AS_PUBLIC) {
        return Err(Error::Validation(
            "collection is not publicly addressed".into(),
        ));
    }
    Ok(ParsedDoc {
        doc_type,
        attributed_to,
        title: doc.get("name").and_then(|v| v.as_str()).map(str::to_string),
        summary: doc
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        sensitive: doc
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        total_items: doc
            .get("totalItems")
            .and_then(Value::as_i64)
            .map(|n| n.clamp(0, i64::from(i32::MAX)) as i32),
        updated: doc.get("updated").and_then(pubby_sdk::model::parse_dt),
    })
}

/// One item entry: its status URI plus the per-author cap key (the
/// item's host and, for object-form entries, its `attributedTo`).
#[derive(Debug, Clone, PartialEq)]
struct ItemEntry {
    uri: String,
    actor_key: String,
}

fn item_entry(value: &Value) -> Option<ItemEntry> {
    if let Some(uri) = value.as_str() {
        if uri.is_empty() {
            return None;
        }
        return Some(ItemEntry {
            actor_key: format!("{}|", uri_host(uri)),
            uri: uri.to_string(),
        });
    }
    // Object form: only the `id` is consumed — inline content is
    // deliberately ignored, items materialize from verified statuses.
    let uri = value.get("id").and_then(|v| v.as_str())?;
    if uri.is_empty() {
        return None;
    }
    let actor = value_uri(value.get("attributedTo")).unwrap_or_default();
    Some(ItemEntry {
        actor_key: format!("{}|{actor}", uri_host(uri)),
        uri: uri.to_string(),
    })
}

/// Item entries of a collection or page object, from `orderedItems`
/// or `items`.
fn item_entries(container: &Value) -> Vec<ItemEntry> {
    for key in ["orderedItems", "items"] {
        if let Some(Value::Array(items)) = container.get(key) {
            return items.iter().filter_map(item_entry).collect();
        }
    }
    Vec::new()
}

/// The capped inline membership of a pushed lifecycle document, when
/// the document actually carries a list. Absent `orderedItems` means a
/// metadata-only document and must not erase the cached membership.
fn inline_item_uris(container: &Value) -> Option<Vec<String>> {
    let has_list = ["orderedItems", "items"]
        .iter()
        .any(|key| matches!(container.get(key), Some(Value::Array(_))));
    has_list.then(|| apply_item_caps(item_entries(container)))
}

/// The hard pull caps, applied in document order: dedupe, at most
/// [`MAX_PER_ACTOR`] entries per author key, at most [`MAX_ITEMS`]
/// overall.
fn apply_item_caps(entries: Vec<ItemEntry>) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        if out.len() >= MAX_ITEMS {
            break;
        }
        if !seen.insert(entry.uri.clone()) {
            continue;
        }
        let count = counts.entry(entry.actor_key).or_insert(0);
        if *count >= MAX_PER_ACTOR {
            continue;
        }
        *count += 1;
        out.push(entry.uri);
    }
    out
}

/// A content hash over the ordered item list — the change-detection
/// revalidation token while the fetch seam can't pass `If-None-Match`
/// or read back an `ETag`.
fn items_hash(uris: &[String]) -> String {
    let digest = Sha256::digest(uris.join("\n").as_bytes());
    hex::encode(digest)
}

/// Parse `(username, collection id)` when `uri` is this instance's
/// canonical collection-document shape.
pub(crate) fn local_collection_ref(base_url: &str, uri: &str) -> Option<(String, i64)> {
    let base = base_url.trim_end_matches('/');
    let rest = uri.strip_prefix(base)?;
    if !rest.starts_with('/') {
        return None;
    }
    let rest = rest
        .split(['?', '#'])
        .next()
        .unwrap_or(rest)
        .trim_end_matches('/');
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        ["ap", "users", username, "collections", id] => {
            id.parse::<i64>().ok().map(|id| (username.to_string(), id))
        }
        _ => None,
    }
}

fn ensure_fetch_stayed_on_origin(requested: &str, final_url: &str) -> Result<()> {
    if crate::search::resolve::same_origin(requested, final_url) {
        return Ok(());
    }
    Err(Error::Validation(
        "remote collection fetch redirected off-origin".into(),
    ))
}

async fn fetch_doc(ap: &ApContext, url: &str) -> Result<Value> {
    match lookup::fetch_remote_object_detailed(ap, url).await? {
        lookup::RemoteFetch::Doc(fetched) => {
            // Redirects are part of the page chain's trust boundary:
            // otherwise a same-origin open redirect could hand the
            // signed fetch and the item-list document to a foreign host.
            ensure_fetch_stayed_on_origin(url, &fetched.url)?;
            Ok(fetched.doc)
        }
        lookup::RemoteFetch::Deleted { .. } | lookup::RemoteFetch::Gone => {
            Err(Error::NotFound("remote collection".into()))
        }
        _ => Err(Error::Internal(format!(
            "remote collection fetch failed: {url}"
        ))),
    }
}

/// Best-effort status fetch: a failed enqueue leaves the item unresolved,
/// and the next delivery or pending retry enqueues it again.
async fn enqueue_status_fetch(ap: &ApContext, item_uri: &str) {
    if let Err(e) = ap
        .core
        .dispatcher
        .enqueue(JobKind::RemoteStatusFetch, json!({"uri": item_uri}))
        .await
    {
        tracing::debug!(uri = %item_uri, error = %e, "collection status fetch enqueue failed");
    }
}

/// Link the ordered item URIs that are already materialized locally.
/// Unknown URIs are fetched only when `fetch_missing` is set: pull ingest
/// always fetches, pushed membership only for subscribed collections.
async fn link_item_parts(
    ap: &ApContext,
    uris: Vec<String>,
    fetch_missing: bool,
) -> Result<Vec<(Option<i64>, String, usize)>> {
    let mut parts = Vec::with_capacity(uris.len());
    for (position, item_uri) in uris.into_iter().enumerate() {
        let status = posts::load_by_uri_or_url(&ap.core.db, &item_uri).await?;
        if status.is_none() && fetch_missing {
            enqueue_status_fetch(ap, &item_uri).await;
        }
        parts.push((status.map(|status| status.id), item_uri, position));
    }
    Ok(parts)
}

/// Settle boost-pending items after a membership write: link statuses
/// that materialized, boost pending ones for accepted subscribers and
/// clear their flags. Returns whether any pending item is still
/// unresolved. `None` skips settlement — callers without a
/// `PostContext` (test seams) neither boost nor fetch for pending items.
async fn settle_pending_boosts(
    boosts: Option<&PostContext>,
    ap: &ApContext,
    uri: &str,
    remote_id: i64,
) -> Result<bool> {
    let Some(post_ctx) = boosts else {
        return Ok(false);
    };
    store::heal_item_links(&post_ctx.db, remote_id).await?;
    let mut unresolved = false;
    for item in store::boost_pending_items(&post_ctx.db, remote_id).await? {
        let Some(status_id) = item.status_id else {
            enqueue_status_fetch(ap, &item.remote_status_uri).await;
            unresolved = true;
            continue;
        };
        follows::boost_matching_subscribers(
            post_ctx,
            &CollectionRef::Remote(uri.to_string()),
            status_id,
        )
        .await?;
        store::clear_boost_pending(&post_ctx.db, remote_id, Some(status_id)).await?;
    }
    Ok(unresolved)
}

/// Fetch, validate and cache a remote collection document by URI.
///
/// Pages are followed for at most [`MAX_PAGES`] hops; the item list is
/// capped by [`apply_item_caps`]. Unknown item URIs get a
/// `RemoteStatusFetch`; known ones link their `status_id` immediately.
/// When the item hash is unchanged the item replacement and fetch
/// fan-out are skipped — a cheap relink still heals rows whose status
/// arrived since the last pull. `boosts` settles boost-pending items
/// on both paths, so a pending boost is not lost when pushes stop.
pub async fn fetch_remote_collection(
    ap: &ApContext,
    boosts: Option<&PostContext>,
    uri: &str,
) -> Result<RemoteCollectionRow> {
    let doc = fetch_doc(ap, uri).await?;
    let parsed = validate_collection_document(&doc, uri)?;

    let mut entries = item_entries(&doc);
    if entries.is_empty() {
        // Page walk: `first` may embed the first page or reference it
        // by URL; `next` chains from there.
        let mut pages = 0;
        let mut next_url = match doc.get("first") {
            Some(Value::String(url)) => Some(url.clone()),
            Some(first @ Value::Object(_)) => {
                let is_embedded_page = first.get("orderedItems").is_some()
                    || first.get("items").is_some()
                    || first
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|ty| ty.eq_ignore_ascii_case("OrderedCollectionPage"));
                if is_embedded_page {
                    entries.extend(item_entries(first));
                    pages += 1;
                    value_uri(first.get("next"))
                } else {
                    value_uri(Some(first))
                }
            }
            _ => None,
        };
        while let Some(url) = next_url.take() {
            if pages >= MAX_PAGES {
                break;
            }
            if !crate::search::resolve::same_origin(uri, &url) {
                return Err(Error::Validation("collection page is off-origin".into()));
            }
            pages += 1;
            let page = fetch_doc(ap, &url).await?;
            entries.extend(item_entries(&page));
            next_url = value_uri(page.get("next"));
        }
    }

    let uris = apply_item_caps(entries);
    let hash = items_hash(&uris);
    let db = &ap.core.db;
    let existing = store::get_by_uri(db, uri).await?;
    let unchanged =
        existing.as_ref().and_then(|row| row.remote_hash.as_deref()) == Some(hash.as_str());

    let owner_id = crate::posts::remote::ensure_account(&ap.core, &parsed.attributed_to).await?;
    let upsert = RemoteCollectionUpsert {
        uri: uri.to_string(),
        owner_account_id: owner_id,
        doc_type: parsed.doc_type.to_string(),
        title: parsed.title,
        summary: parsed.summary,
        sensitive: parsed.sensitive,
        visibility_hint: visibility_hint(&doc, None, "public"),
        total_items: parsed.total_items,
        // The fetch seam exposes no ETag — see the module docs.
        etag: existing.as_ref().and_then(|row| row.etag.clone()),
        remote_updated: parsed.updated,
        remote_hash: Some(hash),
    };

    if unchanged {
        let row = store::remote_collection_upsert(db, &upsert).await?;
        // Heal rows whose status materialized since the last pull;
        // replacement and the fetch fan-out are redundant when the
        // document didn't change.
        store::heal_item_links(db, row.id).await?;
        settle_pending_boosts(boosts, ap, uri, row.id).await?;
        return Ok(row);
    }

    // The row id is only known after the upsert, while the rows below
    // must commit with the hash in one transaction. `position` is the
    // document order and does not depend on the parent id, so fill the
    // parent id after the upsert inside the store transaction.
    let item_parts = link_item_parts(ap, uris, true).await?;
    let existing_id = existing.as_ref().map(|row| row.id);
    let mut items = Vec::with_capacity(item_parts.len());
    for (status_id, item_uri, position) in item_parts {
        items.push(RemoteCollectionItemRow {
            remote_collection_id: existing_id.unwrap_or(0),
            status_id,
            remote_status_uri: item_uri,
            position: i32::try_from(position).unwrap_or(i32::MAX),
            boost_pending: false,
        });
    }
    let row = store::replace_remote_document(db, &upsert, &items).await?;
    settle_pending_boosts(boosts, ap, uri, row.id).await?;
    Ok(row)
}

/// Profile-discovery caps: at most this many collections are read from
/// one actor index, and a cached document younger than the TTL is not
/// refetched on a profile view.
const MAX_DISCOVERED: usize = 50;
/// Document fetches one profile view may spend on a stale index; the
/// rest continue on later views, so the request latency stays bounded.
const MAX_REFRESHES_PER_REQUEST: usize = 5;
const DISCOVERY_TTL_HOURS: i64 = 1;
/// How long an incomplete index refresh is remembered before the next
/// attempt. A complete refresh is reused for the full discovery TTL.
const INDEX_RETRY_MINUTES: i64 = 5;

/// Discover an owner's collections through the actor's advertised
/// index (`{actor}/collections`, public collections only), caching
/// each document. A complete refresh is reused for the discovery TTL;
/// an incomplete one is retried sooner, and a view refreshes at most
/// [`MAX_REFRESHES_PER_REQUEST`] documents, so anonymous profile traffic
/// cannot drive unbounded outbound requests. Origins the instance blocks
/// or does not federate with are never contacted. Fetch failures are
/// best-effort: the owner's cache is returned, so the tab never breaks on
/// a non-Yonder or unreachable origin.
pub async fn discover_account_collections(
    ap: &ApContext,
    owner_account_id: i64,
    actor_id: &str,
) -> Result<Vec<RemoteCollectionRow>> {
    let db = &ap.core.db;
    if !crate::social::visibility::visible(db, owner_account_id).await?
        || crate::activitypub::moderation::is_blocked(db, &ap.core.config, &uri_host(actor_id))
            .await?
    {
        return Ok(Vec::new());
    }
    if index_due(db, owner_account_id).await? {
        let complete = match index_uris(ap, actor_id).await {
            Some(uris) => refresh_documents(ap, owner_account_id, &uris).await?,
            None => false,
        };
        store::record_index_fetch(db, owner_account_id, complete).await?;
    }
    // The cache includes subscribed followers_only collections the index
    // does not list; the caller filters visibility.
    store::list_remote_by_owner(db, owner_account_id).await
}

/// Whether the owner's index is due for a refetch: a complete refresh
/// once per discovery TTL, and an incomplete one (fetch failure or
/// documents left for later views) retried after the shorter negative TTL.
async fn index_due(db: &PgPool, owner_account_id: i64) -> Result<bool> {
    let Some((fetched, ok)) = store::index_fetch(db, owner_account_id).await? else {
        return Ok(true);
    };
    let ttl = if ok {
        chrono::Duration::hours(DISCOVERY_TTL_HOURS)
    } else {
        chrono::Duration::minutes(INDEX_RETRY_MINUTES)
    };
    Ok(Utc::now() - fetched >= ttl)
}

/// The same-origin document URIs an actor advertises in its
/// `{actor}/collections` index, capped at [`MAX_DISCOVERED`]. `None`
/// when the origin serves no Yonder index or cannot be reached.
async fn index_uris(ap: &ApContext, actor_id: &str) -> Option<Vec<String>> {
    let index_url = format!("{}/collections", actor_id.trim_end_matches('/'));
    let doc = fetch_doc(ap, &index_url).await.ok()?;
    let is_index = doc
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|ty| ty.eq_ignore_ascii_case("OrderedCollection"));
    if !is_index {
        return None;
    }
    let mut uris: Vec<String> = Vec::new();
    for entry in item_entries(&doc) {
        if uris.len() >= MAX_DISCOVERED {
            break;
        }
        // The index is the owner's advertisement: only same-origin
        // documents can belong to this actor's instance, and
        // `fetch_remote_collection` re-checks the document's attribution.
        if crate::search::resolve::same_origin(actor_id, &entry.uri) && !uris.contains(&entry.uri) {
            uris.push(entry.uri);
        }
    }
    Some(uris)
}

/// Cache the listed documents whose cached copy is missing or stale, at
/// most [`MAX_REFRESHES_PER_REQUEST`] fetches per call, so one anonymous
/// profile view stays bounded. Returns whether every listed document is
/// cached and fresh; `false` leaves the rest to a later view. A document
/// that fails to fetch is skipped and the cache keeps serving it.
async fn refresh_documents(ap: &ApContext, owner_account_id: i64, uris: &[String]) -> Result<bool> {
    let ttl = chrono::Duration::hours(DISCOVERY_TTL_HOURS);
    let mut complete = true;
    let mut fetches = 0;
    for uri in uris {
        let fresh = store::get_by_uri(&ap.core.db, uri)
            .await?
            .is_some_and(|row| {
                row.owner_account_id == owner_account_id
                    && row
                        .fetched_at
                        .is_some_and(|fetched| Utc::now() - fetched < ttl)
            });
        if fresh {
            continue;
        }
        if fetches == MAX_REFRESHES_PER_REQUEST {
            return Ok(false);
        }
        fetches += 1;
        if let Err(e) = fetch_remote_collection(ap, None, uri).await {
            tracing::debug!(uri, error = %e, "collection discovery fetch failed");
            complete = false;
        }
    }
    Ok(complete)
}

/// Verified inbound collection activity (`Add`/`Remove`/`Update`).
pub struct InboundJob {
    ap: Option<ApContext>,
}

impl InboundJob {
    /// Create the handler; AP absence disables federation side effects.
    pub fn new(ap: Option<ApContext>) -> Self {
        Self { ap }
    }

    /// `Add` from the owner of a known remote collection: cache the
    /// item, then boost it for every matching local subscriber and
    /// annotate the boost with its source collection.
    async fn handle_add(&self, ctx: &JobContext, ap: &ApContext, activity: &Value) -> Result<()> {
        let Some(target) = value_uri(activity.get("target")) else {
            tracing::debug!("collection Add without target dropped");
            return Ok(());
        };
        // The object is a URI string or an object with `id`; Pixelfed's
        // `url` alias is accepted for compatibility.
        let object_uri = value_uri(activity.get("object")).or_else(|| {
            activity
                .get("object")
                .and_then(|o| o.get("url"))
                .and_then(|u| u.as_str())
                .map(str::to_string)
        });
        let Some(object_uri) = object_uri else {
            tracing::debug!(target = %target, "collection Add without object dropped");
            return Ok(());
        };
        let owner: Option<(i64, String)> = sqlx::query_as(
            "SELECT rc.owner_account_id, a.actor_id \
             FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
             WHERE rc.uri = $1",
        )
        .bind(&target)
        .fetch_optional(&ctx.db)
        .await?;
        let Some((_owner_id, owner_actor)) = owner else {
            tracing::debug!(target = %target, "collection Add for unknown collection dropped");
            return Ok(());
        };
        let actor = value_uri(activity.get("actor")).unwrap_or_default();
        if owner_actor != actor {
            tracing::debug!(target = %target, actor = %actor, "collection Add from non-owner dropped");
            return Ok(());
        }
        let remote_id: i64 = sqlx::query_scalar("SELECT id FROM remote_collections WHERE uri = $1")
            .bind(&target)
            .fetch_one(&ctx.db)
            .await?;
        let Some(status) = posts::load_by_uri_or_url(&ctx.db, &object_uri).await? else {
            // The status may still be in flight — enqueue its fetch
            // and fail the job so the queue's retry policy revisits
            // the add once the object has materialized.
            crate::jobs::Dispatcher::new(&ctx.redis, &ctx.config.jobs)
                .enqueue(JobKind::RemoteStatusFetch, json!({"uri": object_uri}))
                .await?;
            return Err(Error::Internal(format!(
                "collection Add target not yet materialized: {object_uri}"
            )));
        };
        if !store::append_remote_item(
            &ctx.db,
            remote_id,
            status.id,
            status.account_id,
            &object_uri,
            MAX_ITEMS as i64,
            MAX_PER_ACTOR as i64,
        )
        .await?
        {
            tracing::debug!(target = %target, "collection Add skipped by push ingest cap");
            return Ok(());
        }

        let post_ctx = PostContext::from_job(ctx, Some(ap.clone()));
        follows::boost_matching_subscribers(&post_ctx, &CollectionRef::Remote(target), status.id)
            .await?;
        Ok(())
    }

    async fn handle_remove(
        &self,
        ctx: &JobContext,
        ap: &ApContext,
        activity: &Value,
    ) -> Result<()> {
        let Some(target) = value_uri(activity.get("target")) else {
            tracing::debug!("collection Remove without target dropped");
            return Ok(());
        };
        let object_uri = value_uri(activity.get("object"));
        let actor = value_uri(activity.get("actor")).unwrap_or_default();

        if let Some((_username, collection_id)) = local_collection_ref(&ap.core.base_url, &target) {
            // Author withdrawal from a local collection (§4.4): only
            // the status's own author may pull their post out.
            let Some(object_uri) = object_uri else {
                tracing::debug!(target = %target, "collection Remove without object dropped");
                return Ok(());
            };
            let collection = store::get(&ctx.db, collection_id).await?;
            let status = posts::load_by_uri_or_url(&ctx.db, &object_uri).await?;
            let signer = crate::posts::remote::ensure_account(&ap.core, &actor).await?;
            match (collection, status) {
                (Some(collection), Some(status)) if status.account_id == signer => {
                    publish_remove(ap, &collection, &status).await?;
                    store::remove_item(&ctx.db, collection.id, status.id).await?;
                }
                _ => {
                    tracing::debug!(
                        target = %target,
                        actor = %actor,
                        "collection Remove from non-author or for unknown objects dropped"
                    );
                }
            }
            return Ok(());
        }

        let owner: Option<(i64, String)> = sqlx::query_as(
            "SELECT rc.id, a.actor_id \
             FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
             WHERE rc.uri = $1",
        )
        .bind(&target)
        .fetch_optional(&ctx.db)
        .await?;
        let Some((remote_id, owner_actor)) = owner else {
            tracing::debug!(target = %target, "collection Remove for unknown collection dropped");
            return Ok(());
        };
        if owner_actor != actor {
            tracing::debug!(target = %target, actor = %actor, "collection Remove from non-owner dropped");
            return Ok(());
        }
        if let Some(object_uri) = object_uri {
            // Existing boosts stay: the boost lifecycle is the
            // subscriber's own (§4.3). Resolve alternate URI/URL forms
            // so a Remove using the web URL still matches an item that
            // was added under the canonical AP id (or vice versa); an
            // unresolved object still falls back to exact-reference
            // removal.
            let mut references = vec![object_uri.clone()];
            if let Some(status) = posts::load_by_uri_or_url(&ctx.db, &object_uri).await? {
                references.extend([status.uri, status.url].into_iter().flatten());
                references.sort();
                references.dedup();
            }
            sqlx::query(
                "DELETE FROM remote_collection_items \
                 WHERE remote_collection_id = $1 AND remote_status_uri = ANY($2)",
            )
            .bind(remote_id)
            .bind(&references)
            .execute(&ctx.db)
            .await?;
        }
        Ok(())
    }

    /// Collection `Create`/`Update`: cache or refresh the document
    /// metadata. A pushed Yonder document carries a bounded inline
    /// membership list precisely so rate-limited add bursts replicate;
    /// absent item lists remain metadata-only, while a present list is
    /// authoritative and replaces the cached membership.
    async fn handle_upsert(
        &self,
        ctx: &JobContext,
        ap: &ApContext,
        activity: &Value,
    ) -> Result<()> {
        let object = activity.get("object").cloned().unwrap_or(Value::Null);
        let actor = value_uri(activity.get("actor")).unwrap_or_default();
        let Some(doc_type) = collection_doc_type(&object) else {
            tracing::debug!("collection upsert without collection type dropped");
            return Ok(());
        };
        let Some(uri) = value_uri(Some(&object)) else {
            tracing::debug!("collection upsert without id dropped");
            return Ok(());
        };
        let attributed_to = value_uri(object.get("attributedTo")).unwrap_or_default();
        if attributed_to != actor {
            tracing::debug!(uri = %uri, actor = %actor, "collection upsert attribution mismatch dropped");
            return Ok(());
        }
        if !crate::search::resolve::same_origin(&uri, &actor) {
            tracing::debug!(uri = %uri, actor = %actor, "collection upsert origin mismatch dropped");
            return Ok(());
        }
        let existing = store::get_by_uri(&ctx.db, &uri).await?;
        if let Some(existing) = &existing {
            let stored_owner = sqlx::query_scalar::<_, String>(
                "SELECT a.actor_id FROM remote_collections rc \
                 JOIN accounts a ON a.id = rc.owner_account_id \
                 WHERE rc.id = $1",
            )
            .bind(existing.id)
            .fetch_one(&ctx.db)
            .await?;
            if stored_owner != actor {
                tracing::warn!(uri = %uri, actor = %actor, "collection upsert owner mismatch dropped");
                return Ok(());
            }
        }

        // A snapshot older than the cached revision is a delayed or
        // reordered delivery and must not roll membership back.
        let doc_updated = object.get("updated").and_then(pubby_sdk::model::parse_dt);
        let known_updated = existing.as_ref().and_then(|row| row.remote_updated);
        if matches!((doc_updated, known_updated), (Some(doc), Some(known)) if doc < known) {
            tracing::debug!(uri = %uri, "collection upsert older than cached revision dropped");
            return Ok(());
        }
        let inline_uris = inline_item_uris(&object);
        let inline_hash = inline_uris.as_deref().map(items_hash);
        // A retry or redelivery of a revision already applied must not
        // rewrite membership: that would undo an owner `Remove` made since.
        let replayed =
            existing
                .as_ref()
                .is_some_and(|row| match (doc_updated, row.remote_updated) {
                    (Some(doc), Some(known)) => doc == known,
                    _ => inline_hash.is_some() && row.remote_hash == inline_hash,
                });
        let followed = match &existing {
            Some(row) => store::remote_collection_followed(&ctx.db, row.id).await?,
            None => false,
        };
        let subscribed = match &existing {
            Some(row) => !store::accepted_remote_subscribers(&ctx.db, row.id)
                .await?
                .is_empty(),
            None => false,
        };

        let owner_id = crate::posts::remote::ensure_account(&ap.core, &attributed_to).await?;
        let visibility_hint = visibility_hint(&object, Some(activity), "followers_only");
        let mut upsert = RemoteCollectionUpsert {
            uri: uri.clone(),
            owner_account_id: owner_id,
            doc_type: doc_type.to_string(),
            title: object
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            summary: object
                .get("summary")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            sensitive: object
                .get("sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            visibility_hint,
            total_items: object
                .get("totalItems")
                .and_then(Value::as_i64)
                .map(|n| n.clamp(0, i64::from(i32::MAX)) as i32),
            etag: existing.as_ref().and_then(|row| row.etag.clone()),
            remote_updated: object
                .get("updated")
                .and_then(pubby_sdk::model::parse_dt)
                .or_else(|| existing.as_ref().and_then(|row| row.remote_updated)),
            remote_hash: existing.as_ref().and_then(|row| row.remote_hash.clone()),
        };

        let row = match inline_uris {
            Some(uris) if !replayed => {
                upsert.remote_hash = inline_hash;
                // Only items that join the membership owe a boost: adds
                // already cached (pulled, or earlier pushes) do not.
                let previous: HashSet<String> = match &existing {
                    Some(row) => store::remote_items(&ctx.db, row.id)
                        .await?
                        .into_iter()
                        .map(|item| item.remote_status_uri)
                        .collect(),
                    None => HashSet::new(),
                };
                let existing_id = existing.as_ref().map(|row| row.id);
                let mut items = Vec::new();
                for (status_id, remote_status_uri, position) in
                    link_item_parts(ap, uris, followed).await?
                {
                    items.push(RemoteCollectionItemRow {
                        remote_collection_id: existing_id.unwrap_or(0),
                        status_id,
                        boost_pending: subscribed && !previous.contains(&remote_status_uri),
                        remote_status_uri,
                        position: i32::try_from(position).unwrap_or(i32::MAX),
                    });
                }
                store::replace_remote_document(&ctx.db, &upsert, &items).await?
            }
            _ => store::remote_collection_upsert(&ctx.db, &upsert).await?,
        };

        if !subscribed {
            store::clear_boost_pending(&ctx.db, row.id, None).await?;
            return Ok(());
        }
        // Inline membership is how folded `Add`s reach a Yonder subscriber.
        // A pending item boosts once its status is local, and only pending
        // items are retried, so backlog never boosts.
        let post_ctx = PostContext::from_job(ctx, Some(ap.clone()));
        let unresolved = settle_pending_boosts(Some(&post_ctx), ap, &uri, row.id).await?;
        if unresolved {
            // Match the `Add` path: the item rows are committed, but the
            // job retries until the pending statuses land.
            return Err(Error::Internal(format!(
                "collection inline items not yet materialized: {uri}"
            )));
        }
        Ok(())
    }

    async fn handle_delete(
        &self,
        ctx: &JobContext,
        ap: &ApContext,
        activity: &Value,
    ) -> Result<()> {
        let object = activity.get("object").cloned().unwrap_or(Value::Null);
        let actor = value_uri(activity.get("actor")).unwrap_or_default();
        let Some(uri) = value_uri(Some(&object)) else {
            tracing::debug!("collection Delete without object id dropped");
            return Ok(());
        };
        let owner: Option<(String,)> = sqlx::query_as(
            "SELECT a.actor_id \
             FROM remote_collections rc JOIN accounts a ON a.id = rc.owner_account_id \
             WHERE rc.uri = $1",
        )
        .bind(&uri)
        .fetch_optional(&ctx.db)
        .await?;
        let Some((owner_actor,)) = owner else {
            return Ok(());
        };
        if owner_actor != actor {
            tracing::debug!(uri = %uri, actor = %actor, "collection Delete from non-owner dropped");
            return Ok(());
        }
        let _ = ap;
        // Items and subscriptions cascade.
        sqlx::query("DELETE FROM remote_collections WHERE uri = $1")
            .bind(&uri)
            .execute(&ctx.db)
            .await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl JobHandler for InboundJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        if !ctx.config.collections.enabled {
            return Ok(());
        }
        let Some(ap) = &self.ap else {
            return Ok(());
        };
        let activity = payload
            .get("activity")
            .cloned()
            .ok_or_else(|| Error::Validation("collection inbound job lacks activity".into()))?;
        match activity.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "Add" => self.handle_add(ctx, ap, &activity).await,
            "Remove" => self.handle_remove(ctx, ap, &activity).await,
            "Create" | "Update" => self.handle_upsert(ctx, ap, &activity).await,
            "Delete" => self.handle_delete(ctx, ap, &activity).await,
            _ => Ok(()),
        }
    }
}

/// Periodic refresh of `pull` collection subscriptions.
///
/// `{}` is the sweep: fan out one per-collection job for every pulled
/// collection whose cache is older than [`STALE_HOURS`]. A
/// per-collection payload `{"remote_collection_id": …, "attempt": n}`
/// refreshes that document; failures re-enqueue up to
/// [`MAX_ATTEMPTS`] times, [`RETRY_DELAY`] apart. Pull refreshes never
/// create boosts.
pub struct PullRefreshJob {
    ap: Option<ApContext>,
}

impl PullRefreshJob {
    /// Create the handler; AP absence disables remote fetches.
    pub fn new(ap: Option<ApContext>) -> Self {
        Self { ap }
    }

    async fn sweep(&self, ctx: &JobContext) -> Result<()> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT rc.id FROM remote_collections rc \
             JOIN collection_follows cf \
               ON cf.remote_collection_id = rc.id AND cf.transport = 'pull' \
             WHERE rc.fetched_at IS NULL \
                OR rc.fetched_at < now() - make_interval(hours => $1) \
             ORDER BY rc.id LIMIT $2",
        )
        .bind(i32::try_from(STALE_HOURS).unwrap_or(24))
        .bind(SWEEP_BATCH)
        .fetch_all(&ctx.db)
        .await?;
        let dispatcher = Dispatcher::new(&ctx.redis, &ctx.config.jobs);
        for id in ids {
            dispatcher
                .enqueue(
                    JobKind::CollectionPullRefresh,
                    json!({"remote_collection_id": id, "attempt": 0}),
                )
                .await?;
        }
        Ok(())
    }

    async fn refresh_one(
        &self,
        ctx: &JobContext,
        ap: &ApContext,
        id: i64,
        attempt: i64,
    ) -> Result<()> {
        let row: Option<(String, bool, bool)> = sqlx::query_as(
            "SELECT rc.uri, \
                    EXISTS(SELECT 1 FROM collection_follows cf \
                           WHERE cf.remote_collection_id = rc.id AND cf.transport = 'pull'), \
                    (rc.fetched_at IS NOT NULL \
                     AND rc.fetched_at > now() - make_interval(hours => $2)) \
             FROM remote_collections rc WHERE rc.id = $1",
        )
        .bind(id)
        .bind(i32::try_from(STALE_HOURS).unwrap_or(24))
        .fetch_optional(&ctx.db)
        .await?;
        let Some((uri, has_pull, fresh)) = row else {
            return Ok(());
        };
        if !has_pull {
            return Ok(());
        }
        // Attempt-0 jobs fired by the sweep re-check staleness: a
        // manual or subscriber-triggered fetch may have refreshed the
        // document in the meantime. Retries proceed unconditionally.
        if attempt == 0 && fresh {
            return Ok(());
        }
        // A pull refresh settles boost-pending items too: otherwise a
        // pending boost waits for a pushed document that may never come.
        let post_ctx = PostContext::from_job(ctx, Some(ap.clone()));
        match fetch_remote_collection(ap, Some(&post_ctx), &uri).await {
            Ok(_) => Ok(()),
            Err(e) => {
                if attempt + 1 < MAX_ATTEMPTS {
                    Dispatcher::new(&ctx.redis, &ctx.config.jobs)
                        .enqueue_delayed(
                            JobKind::CollectionPullRefresh,
                            json!({"remote_collection_id": id, "attempt": attempt + 1}),
                            RETRY_DELAY,
                        )
                        .await?;
                } else {
                    tracing::warn!(uri = %uri, error = %e, "collection pull refresh failed permanently");
                }
                Ok(())
            }
        }
    }
}

#[async_trait::async_trait]
impl JobHandler for PullRefreshJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        if !ctx.config.collections.enabled {
            return Ok(());
        }
        let Some(ap) = &self.ap else {
            return Ok(());
        };
        let Some(id) = payload.get("remote_collection_id").and_then(Value::as_i64) else {
            return self.sweep(ctx).await;
        };
        let attempt = payload.get("attempt").and_then(Value::as_i64).unwrap_or(0);
        self.refresh_one(ctx, ap, id, attempt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(items: Value) -> Value {
        json!({
            "id": "https://remote.example/collections/1",
            "type": "OrderedCollection",
            "attributedTo": "https://remote.example/users/alice",
            "name": "Favourites",
            "to": [pubby_sdk::AS_PUBLIC],
            "orderedItems": items,
        })
    }

    #[test]
    fn parses_ordered_collection_document() {
        let parsed =
            validate_collection_document(&doc(json!([])), "https://remote.example/collections/1")
                .unwrap();
        assert_eq!(parsed.doc_type, "OrderedCollection");
        assert_eq!(parsed.attributed_to, "https://remote.example/users/alice");
        assert_eq!(parsed.title.as_deref(), Some("Favourites"));
    }

    #[test]
    fn parses_post_collection_document() {
        let mut document = doc(json!([]));
        document["type"] = json!("PostCollection");
        let parsed =
            validate_collection_document(&document, "https://remote.example/collections/1")
                .unwrap();
        assert_eq!(parsed.doc_type, "PostCollection");
        // Array-shaped type values are accepted too.
        document["type"] = json!(["Collection", "PostCollection"]);
        let parsed =
            validate_collection_document(&document, "https://remote.example/collections/1")
                .unwrap();
        assert_eq!(parsed.doc_type, "PostCollection");
    }

    #[test]
    fn rejects_off_origin_fetch_redirects() {
        let collection = "https://remote.example/collections/1";
        assert!(ensure_fetch_stayed_on_origin(
            collection,
            "https://remote.example/collections/1?page=2"
        )
        .is_ok());
        assert!(
            ensure_fetch_stayed_on_origin(collection, "https://evil.example/collections/1")
                .is_err()
        );
        assert!(
            ensure_fetch_stayed_on_origin(collection, "http://remote.example/collections/1")
                .is_err()
        );
    }

    #[test]
    fn rejects_off_origin_attribution() {
        let mut document = doc(json!([]));
        document["attributedTo"] = json!("https://evil.example/users/alice");
        assert!(
            validate_collection_document(&document, "https://remote.example/collections/1")
                .is_err()
        );
    }

    #[test]
    fn rejects_non_public_addressing_when_present() {
        let mut document = doc(json!([]));
        document["to"] = json!(["https://remote.example/users/alice/followers"]);
        assert!(
            validate_collection_document(&document, "https://remote.example/collections/1")
                .is_err()
        );
        // Absent addressing is tolerated (Pixelfed omits it).
        document.as_object_mut().unwrap().remove("to");
        assert!(
            validate_collection_document(&document, "https://remote.example/collections/1").is_ok()
        );
    }

    #[test]
    fn rejects_unsupported_type() {
        let mut document = doc(json!([]));
        document["type"] = json!("Note");
        assert!(
            validate_collection_document(&document, "https://remote.example/collections/1")
                .is_err()
        );
    }

    #[test]
    fn malformed_items_are_skipped() {
        let entries = item_entries(&json!({
            "orderedItems": [
                "https://remote.example/objects/1",
                {"id": "https://remote.example/objects/2", "content": "inline ignored"},
                {"type": "Note", "content": "no id"},
                "",
                42,
                {"id": ""},
            ]
        }));
        assert_eq!(
            entries.iter().map(|e| e.uri.as_str()).collect::<Vec<_>>(),
            vec![
                "https://remote.example/objects/1",
                "https://remote.example/objects/2",
            ]
        );
    }

    #[test]
    fn caps_total_items() {
        let entries: Vec<ItemEntry> = (0..250)
            .map(|i| ItemEntry {
                uri: format!("https://host{i}.example/objects/{i}"),
                actor_key: format!("host{i}.example|"),
            })
            .collect();
        assert_eq!(apply_item_caps(entries).len(), MAX_ITEMS);
    }

    #[test]
    fn caps_per_actor_and_dedupes() {
        let mut entries: Vec<ItemEntry> = (0..150)
            .map(|i| ItemEntry {
                uri: format!("https://remote.example/objects/{i}"),
                actor_key: "remote.example|https://remote.example/users/alice".into(),
            })
            .collect();
        // Duplicates collapse before counting.
        entries.push(ItemEntry {
            uri: "https://remote.example/objects/0".into(),
            actor_key: "remote.example|https://remote.example/users/alice".into(),
        });
        let out = apply_item_caps(entries);
        assert_eq!(out.len(), MAX_PER_ACTOR);
        // A second author key on the same host is capped independently.
        let mut entries: Vec<ItemEntry> = (0..150)
            .map(|i| ItemEntry {
                uri: format!("https://remote.example/objects/a{i}"),
                actor_key: "remote.example|alice".into(),
            })
            .collect();
        entries.extend((0..150).map(|i| ItemEntry {
            uri: format!("https://remote.example/objects/b{i}"),
            actor_key: "remote.example|bob".into(),
        }));
        assert_eq!(apply_item_caps(entries).len(), 2 * MAX_PER_ACTOR);
    }

    #[test]
    fn hash_tracks_item_list() {
        let a = items_hash(&["https://x.example/1".into(), "https://x.example/2".into()]);
        let b = items_hash(&["https://x.example/2".into(), "https://x.example/1".into()]);
        assert_ne!(a, b);
        assert_eq!(
            a,
            items_hash(&["https://x.example/1".into(), "https://x.example/2".into()])
        );
    }

    #[test]
    fn can_collect_mapping() {
        use crate::activitypub::storage::can_collect_policy;
        let actor = "https://remote.example/users/alice";
        let followers = "https://remote.example/users/alice/followers";
        let doc_with = |policy: Value| {
            json!({
                "id": actor,
                "followers": followers,
                "interactionPolicy": {"canCollect": policy},
            })
        };
        // Public in automaticApproval → everyone.
        assert_eq!(
            can_collect_policy(
                &doc_with(json!({"automaticApproval": [pubby_sdk::AS_PUBLIC]})),
                actor,
            ),
            Some("everyone")
        );
        // The followers URL in automaticApproval → followers.
        assert_eq!(
            can_collect_policy(&doc_with(json!({"automaticApproval": [followers]})), actor,),
            Some("followers")
        );
        // Bare string values (not arrays) parse too.
        assert_eq!(
            can_collect_policy(
                &doc_with(json!({"automaticApproval": pubby_sdk::AS_PUBLIC})),
                actor,
            ),
            Some("everyone")
        );
        // manualApproval only → nobody.
        assert_eq!(
            can_collect_policy(
                &doc_with(json!({"manualApproval": [pubby_sdk::AS_PUBLIC]})),
                actor,
            ),
            Some("nobody")
        );
        // Unknown automatic approval audience → nobody.
        assert_eq!(
            can_collect_policy(
                &doc_with(json!({"automaticApproval": ["https://other.example/users/bob"]})),
                actor,
            ),
            Some("nobody")
        );
        // Absent key → unchanged (None).
        assert_eq!(can_collect_policy(&json!({"id": actor}), actor), None);
        assert_eq!(
            can_collect_policy(&json!({"id": actor, "interactionPolicy": {}}), actor),
            None
        );
    }
}
