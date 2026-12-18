//! Remote-object lookup shared by mention resolution (epic 12) and
//! search (epic 17): WebFinger resolve → bare `accounts` stub →
//! `RemoteActorFetch` enrichment, plus a signed GET for arbitrary
//! remote documents (the search URL-lookup path).

use std::collections::HashMap;

use pubby_sdk::ActivityPubError;
use serde_json::Value;
use sqlx::PgPool;

use crate::jobs::{Dispatcher, JobKind};
use crate::{Error, Result};

use super::{actors::sync_call, ApContext};

const ACTIVITYPUB_FETCH_ACCEPT: &str = "application/activity+json";

/// WebFinger-resolve `@username@domain` to an actor URL. Blocking
/// pubby call → `sync_call`; `None` when federation is unavailable
/// or the lookup fails.
///
/// `resolve_actor_url_with_client` fabricates `https://{d}/@{u}` on
/// failure — that guess is not evidence the actor exists, and
/// materializing it would create a stub for a phantom account (the
/// `RemoteActorFetch` enrichment would never succeed). It's filtered
/// here so search and mention resolution both treat it as a miss; a
/// real profile at exactly that path on a WebFinger-less host is the
/// accepted edge case.
pub(crate) async fn resolve_actor_url(
    ap: Option<&ApContext>,
    username: &str,
    domain: &str,
    timeout: std::time::Duration,
) -> Result<Option<String>> {
    let Some(ap) = ap else {
        return Ok(None);
    };
    let http = super::delivery::http_client_with_timeout(ap, timeout);
    let username = username.to_string();
    let domain = domain.to_string();
    let fallback = format!("https://{domain}/@{username}");
    let url = sync_call(move || {
        pubby_sdk::webfinger::resolve_actor_url_with_client(&username, &domain, &http)
    })
    .await;
    Ok((url != fallback).then_some(url))
}

/// Fetch the WebFinger JRD `links` array for `resource` on `domain` —
/// blocking, SSRF-guarded, `None` on any failure. pubby's one-shot
/// helper collapses the links into a single href, so the group-aware
/// resolution below needs the raw array to discriminate between
/// multiple `rel=self` links.
fn webfinger_links(
    client: &pubby_sdk::http::HttpClient,
    domain: &str,
    resource: &str,
) -> Option<Vec<Value>> {
    let encoded: String = url::form_urlencoded::byte_serialize(resource.as_bytes()).collect();
    let url = format!("https://{domain}/.well-known/webfinger?resource={encoded}");
    if !pubby_sdk::http::is_safe_outbound_url(&url) {
        return None;
    }
    let headers: HashMap<String, String> =
        [("Accept".to_string(), "application/jrd+json".to_string())]
            .into_iter()
            .collect();
    let resp = client.get(&url, &headers).ok()?;
    if !resp.is_success() {
        return None;
    }
    let data = resp.json().ok()?;
    data.get("links")?.as_array().cloned()
}

/// Whether a WebFinger link's `properties` mark it as a Group actor —
/// the only machine-readable signal available when one acct serves
/// both a user and a community (the Lemmy user/community collision).
fn link_marks_group(link: &Value) -> bool {
    const AS_TYPE: &str = "https://www.w3.org/ns/activitystreams#type";
    link.get("properties")
        .and_then(|p| p.as_object())
        .is_some_and(|props| {
            props
                .iter()
                .any(|(k, v)| v.as_str() == Some("Group") && (k == "type" || k == AS_TYPE))
        })
}

/// The `rel=self` ActivityPub links of a WebFinger `links` array as
/// `(href, group-marked)` pairs in document order.
fn self_links(links: &[Value]) -> Vec<(String, bool)> {
    links
        .iter()
        .filter_map(|link| {
            let is_self = link.get("rel").and_then(|v| v.as_str()) == Some("self");
            let is_ap = link
                .get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.starts_with("application/"));
            let href = link
                .get("href")
                .and_then(|v| v.as_str())
                .filter(|h| !h.is_empty())?;
            (is_self && is_ap).then(|| (href.to_string(), link_marks_group(link)))
        })
        .collect()
}

/// Select the actor href from the bang-form and plain WebFinger link
/// sets. Only group-marked `rel=self` links are ever bound, on either
/// resource: an unmarked link is indistinguishable from the same-named
/// user, and binding it would recreate the collision this resolution
/// path exists to avoid — a `!group@domain` query must never resolve
/// to a person. The cost of failing closed is that group actors on
/// servers which emit no `type` property marker (pre-2023 Lemmy and
/// group software that never adopted the convention) are unreachable
/// through `!` resolution; their canonical URLs still resolve through
/// the ordinary URL lookup path.
fn choose_group_actor_url(
    bang_links: Option<&[Value]>,
    plain_links: Option<&[Value]>,
) -> Option<String> {
    [bang_links, plain_links]
        .into_iter()
        .flatten()
        .flat_map(self_links)
        .find(|(_, group)| *group)
        .map(|(href, _)| href)
}

/// Apply the two-resource group resolution policy to WebFinger link
/// sets returned by `links_for`. Keeping the sequencing in a pure
/// helper lets tests exercise the same bang-then-plain fallback the
/// network path uses, including the refusal to bind an unmarked user
/// returned for a bang resource.
fn select_group_actor_url(
    username: &str,
    domain: &str,
    mut links_for: impl FnMut(&str) -> Option<Vec<Value>>,
) -> Option<String> {
    let bang = format!("acct:!{username}@{domain}");
    let bang_links = links_for(&bang);
    if let Some(href) = choose_group_actor_url(bang_links.as_deref(), None) {
        return Some(href);
    }
    let plain = format!("acct:{username}@{domain}");
    let plain_links = links_for(&plain);
    choose_group_actor_url(None, plain_links.as_deref())
}

/// Group-aware variant of [`resolve_actor_url`] — use when the caller
/// knows the acct is meant to name a community (a `!`-prefixed search
/// or mention, or a group-only search). Resolution first tries the
/// Threadiverse community resource form `acct:!name@domain`, which is
/// how Lemmy/PieFed disambiguate a community from a same-named user;
/// the plain `acct:name@domain` fallback then applies the same rule.
/// Both resources bind only `rel=self` links whose properties mark
/// them as a Group actor — an unmarked link is never bound, since it
/// is indistinguishable from the same-named user. Like the plain
/// path, `None` is a genuine miss — no fabricated profile URL is ever
/// returned.
pub(crate) async fn resolve_group_actor_url(
    ap: Option<&ApContext>,
    username: &str,
    domain: &str,
    timeout: std::time::Duration,
) -> Result<Option<String>> {
    let Some(ap) = ap else {
        return Ok(None);
    };
    let http = super::delivery::http_client_with_timeout(ap, timeout);
    let username = username.to_string();
    let domain = domain.to_string();
    Ok(sync_call(move || {
        select_group_actor_url(&username, &domain, |resource| {
            webfinger_links(&http, &domain, resource)
        })
    })
    .await)
}

/// The `accounts.id` of the *local* account `actor_url` identifies when
/// its origin is this instance — `/ap/users/{name}` and `/@{name}` bind
/// that user, `/ap/actor` the instance actor. `Ok(None)` for non-local
/// URLs. `Err` when the URL names an actor this instance does not
/// back — a phantom or non-actor self URL must never materialize a
/// `domain=<self>` "remote" row.
pub(crate) async fn self_actor_account(
    db: &PgPool,
    config: &crate::config::Config,
    actor_url: &str,
) -> Result<Option<i64>> {
    let Ok(parsed) = url::Url::parse(actor_url) else {
        return Ok(None);
    };
    // Self = our exact AP origin (scheme+host+port — a remote merely
    // sharing a hostname, e.g. a co-hosted sibling instance on another
    // port or `localhost` for `instance.domain`, is still remote).
    // `instance.domain` is the acct identity, not an HTTP origin, so
    // it is deliberately not matched here.
    if !crate::search::resolve::same_origin(actor_url, &super::federation_base_url(config)) {
        return Ok(None);
    }
    let path = parsed.path().trim_end_matches('/');
    // `(username, group_only)` — a `/c/` URL only binds group accounts,
    // so the lookup below adds an `actor_type` restriction for it.
    let extracted = match path {
        "/ap/actor" => Some((super::actors::INSTANCE_USERNAME, false)),
        _ => path
            .strip_prefix("/ap/users/")
            .filter(|u| !u.is_empty() && !u.contains('/'))
            .map(|u| (u, false))
            .or_else(|| {
                path.strip_prefix("/@")
                    .and_then(|u| u.split('@').next())
                    .filter(|u| !u.is_empty() && !u.contains('/'))
                    .map(|u| (u, false))
            })
            .or_else(|| {
                path.strip_prefix("/c/")
                    .filter(|u| !u.is_empty() && !u.contains('/'))
                    .map(|u| (u, true))
            }),
    };
    let Some((username, group_only)) = extracted else {
        return Err(Error::Validation(format!(
            "self-domain URL is not an actor: {actor_url}"
        )));
    };
    let sql = if group_only {
        "SELECT id FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL \
           AND actor_type = 'Group'"
    } else {
        "SELECT id FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL"
    };
    match sqlx::query_scalar::<_, i64>(sql)
        .bind(username)
        .fetch_optional(db)
        .await?
    {
        Some(id) => Ok(Some(id)),
        None => Err(Error::NotFound(format!("local actor {actor_url}"))),
    }
}

/// Bare `accounts` upsert for a freshly-resolved remote actor — the
/// `handle_flag` shape (no network I/O, no enrichment job). Returns
/// the account id. Callers wanting the row enriched either enqueue
/// `RemoteActorFetch` themselves ([`upsert_remote_stub`]) or rely on
/// the lazy refresh on the next profile read.
pub async fn upsert_remote_stub_row(
    db: &PgPool,
    config: &crate::config::Config,
    actor_url: &str,
    dispatcher: &Dispatcher,
) -> Result<i64> {
    let id = upsert_remote_stub_row_inner(db, config, actor_url).await?;
    // The stub's username/domain already feed account search — index
    // it now; the enrichment upsert re-indexes with the full doc.
    crate::search::index::enqueue_index(dispatcher, config, "account", id).await;
    Ok(id)
}

async fn upsert_remote_stub_row_inner(
    db: &PgPool,
    config: &crate::config::Config,
    actor_url: &str,
) -> Result<i64> {
    if let Some(id) = self_actor_account(db, config, actor_url).await? {
        return Ok(id);
    }
    // The URL may be an alias of an already-known actor: Mastodon-family
    // servers serve the actor document from both the canonical AP id
    // (`/users/X`) and the profile URL (`/@X`), and mention hrefs carry
    // the profile form. Reusing the known row prevents minting a
    // duplicate keyed by the alias — the duplicate would lose the
    // `(username, domain)` race and live on as an `X.2` phantom. An
    // actor_id match wins over a url match (the canonical row is
    // preferred when an alias-keyed duplicate already exists).
    // The `OR` defeats `ix_accounts_url` (partial on `domain IS NOT
    // NULL`, which `url = $1` can't be proven to satisfy), forcing a
    // seq scan over the whole table — probe each side separately so
    // both branches hit their indexes.
    if let Some(id) = sqlx::query_scalar(
        "SELECT id FROM (\
           SELECT id, url FROM accounts WHERE actor_id = $1 \
           UNION ALL \
           SELECT id, url FROM accounts WHERE url = $1 AND domain IS NOT NULL) s \
         ORDER BY (url = $1), id LIMIT 1",
    )
    .bind(actor_url)
    .fetch_optional(db)
    .await
    .map_err(|e| ActivityPubError::General(format!("storage error: {e}")))?
    {
        return Ok(id);
    }
    let domain = crate::activitypub::moderation::actor_domain(actor_url)
        .unwrap_or_else(|| "unknown".to_string());
    let username = actor_url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(actor_url)
        .trim_start_matches('@')
        .to_string();
    // `ON CONFLICT DO NOTHING` without a target covers every unique
    // index — a plain `ON CONFLICT (actor_id)` still aborts when the
    // (domain, username) pair is owned by a *different* actor row
    // (a stale alias holding the name this actor claims), which kills
    // the caller's whole ingest transaction.
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'') ON CONFLICT DO NOTHING",
    )
    .bind(&domain)
    .bind(&username)
    .bind(actor_url)
    .execute(db)
    .await?;
    if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(actor_url)
        .fetch_optional(db)
        .await?
    {
        return Ok(id);
    }
    // The actor_id is free — the username was the blocker. Retry under
    // a disambiguated name; enrichment's guarded rename lands the
    // claimed name if it frees up.
    let username = free_username(db, &domain, &username, actor_url).await?;
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ($1,$2,$3,$3,'') ON CONFLICT DO NOTHING",
    )
    .bind(&domain)
    .bind(&username)
    .bind(actor_url)
    .execute(db)
    .await?;
    sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
        .bind(actor_url)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| Error::Internal("account upsert failed".to_string()))
}

/// Whether `username` is claimed on `domain` by a row other than
/// `exclude_actor` — the `uix_accounts_username_domain` predicate.
pub(crate) async fn username_taken(
    db: &PgPool,
    domain: &str,
    username: &str,
    exclude_actor: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts \
         WHERE lower(username) = lower($1) \
           AND lower(COALESCE(domain, '')) = lower(COALESCE($2, '')) \
           AND actor_id <> $3)",
    )
    .bind(username)
    .bind(domain)
    .bind(exclude_actor)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// A `(domain, username)` pair no other actor row claims — `base`
/// when free, then `base.2` … `base.9`, finally `base.{hash}`. Used
/// when a stub or enrichment INSERT would hit
/// `uix_accounts_username_domain` through a *different* `actor_id` —
/// e.g. a stale alias row (a renamed remote profile, pubby's
/// fabricated `https://{d}/@{u}` URI) holding the name this actor's
/// document claims.
pub(crate) async fn free_username(
    db: &PgPool,
    domain: &str,
    base: &str,
    exclude_actor: &str,
) -> Result<String> {
    if !username_taken(db, domain, base, exclude_actor).await? {
        return Ok(base.to_string());
    }
    for n in 2..=9u32 {
        let candidate = format!("{base}.{n}");
        if !username_taken(db, domain, &candidate, exclude_actor).await? {
            return Ok(candidate);
        }
    }
    use sha2::{Digest, Sha256};
    let suffix: String = Sha256::digest(exclude_actor.as_bytes())[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(format!("{base}.{suffix}"))
}

/// `upsert_remote_stub_row` + a `RemoteActorFetch` job to enrich it —
/// skipped while the actor's failure/gone markers are fresh, so a dead
/// actor reappearing in remote collections doesn't keep spawning
/// fetch jobs, and skipped once the row already carries a usable actor
/// document so routine remote activity can't flood the queue.
pub(crate) async fn upsert_remote_stub(
    db: &PgPool,
    dispatcher: &Dispatcher,
    config: &crate::config::Config,
    actor_url: &str,
) -> Result<i64> {
    // A self-domain URL binds the local row — never stub it and never
    // enqueue a fetch (it would ingest our own document).
    if let Some(id) = self_actor_account(db, config, actor_url).await? {
        return Ok(id);
    }
    let id = upsert_remote_stub_row(db, config, actor_url, dispatcher).await?;
    if super::storage::fetch_markers_fresh(db, id).await {
        return Ok(id);
    }
    // Partial docs (e.g. follower-record stubs carrying only
    // `id`/`type`) don't count — only a document with actor endpoints
    // or a claimed username marks the row as enriched.
    let has_actor_document = sqlx::query_scalar::<_, bool>(
        "SELECT COALESCE(actor_data->>'inbox', '') <> '' \
         OR COALESCE(actor_data->>'preferredUsername', '') <> '' \
         FROM accounts WHERE id = $1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if has_actor_document {
        return Ok(id);
    }
    let domain = super::moderation::actor_domain(actor_url);
    if !crate::jobs::remote_gate::enqueue_allowed(
        dispatcher.redis(),
        &config.jobs,
        domain.as_deref(),
        crate::jobs::remote_gate::GateClass::Bulk,
        "actor_fetch",
    )
    .await
    {
        return Ok(id);
    }
    dispatcher
        .enqueue(
            JobKind::RemoteActorFetch,
            serde_json::json!({"actor_url": actor_url}),
        )
        .await?;
    Ok(id)
}

/// An actor document's collection URL (`followers`, `following`,
/// `outbox`, …) — plain string or `{id: …}` reference.
pub(crate) fn actor_collection_uri(actor_data: &Value, key: &str) -> Option<String> {
    match actor_data.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => m
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from),
        _ => None,
    }
}

/// An AP `totalItems`-style count — integer or numeric string.
pub(crate) fn total_items(doc: &Value) -> Option<i64> {
    doc.get("totalItems")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .map(|n| n.clamp(0, i32::MAX as i64))
}

/// A fetched remote document plus the URL that actually served it —
/// the last redirect hop (pubby's `HttpResponse::final_url`). Origin
/// trust checks must compare the document's `id` against `url`, not
/// the requested URL: domain-split servers legitimately redirect web
/// permalinks to their canonical ActivityPub domain.
#[derive(Debug)]
pub(crate) struct FetchedDoc {
    pub doc: Value,
    pub url: String,
}

/// Outcome of a signed remote-document GET — split so callers can tell
/// a *permanently* unfetchable object (deleted actor, dead instance
/// route, SSRF-refused URL) from a transient failure worth retrying.
pub(crate) enum RemoteFetch {
    /// 2xx with a parseable JSON body.
    Doc(FetchedDoc),
    /// 410 — the origin explicitly deleted the object. Kept distinct
    /// from 404 because 404 can also mean "not visible to this
    /// fetcher" for audience-restricted objects. The final URL lets
    /// callers verify redirects did not leave the object origin.
    Deleted { final_url: String },
    /// 404, or the URL can never be fetched (SSRF guard, dead host) —
    /// retrying won't help, but this is not proof of deletion.
    Gone,
    /// 429 — the remote is throttling us. Callers that retry inline
    /// (outbox sync) back off first; everything else can treat it like
    /// [`RemoteFetch::Failed`].
    RateLimited,
    /// Transport error, a non-2xx other than 404/410, or an
    /// unparseable body — worth a retry.
    Failed,
}

/// [`fetch_remote_object_detailed`] collapsed to `Option`: `Some` only
/// on `RemoteFetch::Doc` — for callers that treat every failure alike.
pub(crate) async fn fetch_remote_object(ap: &ApContext, url: &str) -> Result<Option<FetchedDoc>> {
    Ok(match fetch_remote_object_detailed(ap, url).await? {
        RemoteFetch::Doc(doc) => Some(doc),
        _ => None,
    })
}

/// Transport failures that mean the host itself is gone or can't
/// present a valid identity: the name no longer resolves, or its TLS
/// certificate is expired, mismatched or from an unknown issuer.
/// pubby flattens `ureq` errors into strings, so this matches the
/// rendered message; retries can't fix these, a later read will
/// re-enqueue once the stale-actor window passes.
pub(crate) fn unreachable_host_error(e: &ActivityPubError) -> bool {
    let ActivityPubError::General(m) = e else {
        return false;
    };
    m.starts_with("HTTP error: io: failed to lookup address information")
        || (m.starts_with("HTTP error: io: invalid peer certificate")
            && ["expired", "not valid for name", "UnknownIssuer"]
                .iter()
                .any(|reason| m.contains(reason)))
}

/// Signed GET of a remote ActivityPub document (actor, Note, …) —
/// the instance actor signs, so `authorized_fetch` servers answer
/// too. `RemoteFetch::Failed` when the instance actor lacks key
/// material or signing fails.
pub(crate) async fn fetch_remote_object_detailed(ap: &ApContext, url: &str) -> Result<RemoteFetch> {
    fetch_remote_object_detailed_core(
        &ap.core,
        url,
        std::time::Duration::from_secs(ap.core.config.federation.request_timeout_seconds),
    )
    .await
}

/// [`fetch_remote_object_detailed`] with an explicit per-request
/// timeout — walk deadlines pass their *remaining* budget so one slow
/// origin can't overrun the caller's wall clock (the configured
/// timeout still caps it from above).
pub(crate) async fn fetch_remote_object_detailed_bounded(
    ap: &ApContext,
    url: &str,
    timeout: std::time::Duration,
) -> Result<RemoteFetch> {
    fetch_remote_object_detailed_core(&ap.core, url, timeout).await
}

/// Signed GET for callers that only hold [`super::ApCore`]. The key ids
/// are derived from the canonical instance actor URI rather than the
/// multi-handler mirror, so the wire identity is identical.
pub(crate) async fn fetch_remote_object_detailed_core(
    core: &super::ApCore,
    url: &str,
    timeout: std::time::Duration,
) -> Result<RemoteFetch> {
    let actor = super::actors::load_local_actor(&core.db, super::actors::INSTANCE_USERNAME)
        .await?
        .ok_or_else(|| Error::Internal("instance actor missing".to_string()))?;
    let Some(pem) = &actor.private_key_pem else {
        tracing::warn!("instance actor lacks key material; unsigned remote fetch skipped");
        return Ok(RemoteFetch::Failed);
    };
    let private_key = pubby_sdk::crypto::keys::load_private_key(pem)
        .map_err(|e| Error::Validation(format!("invalid instance actor key: {e}")))?;
    // Sign as the instance handler's canonical actor (`{base}/ap/actor`),
    // not the account row's actor_id: WebFinger advertises the handler's
    // URI as the `self` link, and remote instances (Mastodon
    // authorized_fetch) reject a keyId that dereferences to a *different*
    // actor URI than the WebFinger loopback returns.
    let instance_actor_id = format!("{}/ap/actor", core.base_url.trim_end_matches('/'));
    let key_id = format!("{instance_actor_id}#main-key");
    let ed25519 = actor
        .ed25519_private_key_pem
        .as_deref()
        .map(pubby_sdk::crypto::load_ed25519_private_key)
        .transpose()
        .map_err(|e| Error::Validation(format!("invalid instance ed25519 key: {e}")))?
        .map(|key| pubby_sdk::crypto::Ed25519Identity {
            key_id: format!("{instance_actor_id}#ed25519-key"),
            key,
        });
    let user_agent = core.config.federation.user_agent.clone();
    let scheme = core.config.federation.signature_scheme.into();
    let http = super::delivery::http_client_core_with_timeout(core, timeout);
    let url = url.to_string();
    Ok(sync_call(move || {
        let base_headers: HashMap<String, String> = [
            ("Accept".to_string(), ACTIVITYPUB_FETCH_ACCEPT.to_string()),
            ("User-Agent".to_string(), user_agent),
        ]
        .into_iter()
        .collect();
        let opts = pubby_sdk::crypto::signatures::SignOptions {
            headers: base_headers.clone(),
            signed_headers: None,
        };
        let headers = match pubby_sdk::crypto::sign_outgoing(
            scheme,
            &private_key,
            &key_id,
            ed25519.as_ref(),
            "GET",
            &url,
            None,
            &opts,
        ) {
            Ok(mut h) => {
                h.extend(base_headers);
                h
            }
            Err(e) => {
                tracing::warn!(error = %e, url = %url, "remote object fetch signing failed");
                return RemoteFetch::Failed;
            }
        };
        match http.get(&url, &headers) {
            Ok(resp) if resp.is_success() => match resp.json() {
                Ok(doc) => RemoteFetch::Doc(FetchedDoc {
                    doc,
                    url: resp.final_url,
                }),
                Err(e) => {
                    tracing::warn!(error = %e, url = %url, "remote object fetch returned non-JSON");
                    RemoteFetch::Failed
                }
            },
            Ok(resp) if resp.status == 410 => {
                tracing::debug!(status = resp.status, url = %url, "remote object deleted");
                RemoteFetch::Deleted {
                    final_url: resp.final_url,
                }
            }
            Ok(resp) if resp.status == 404 => {
                tracing::debug!(status = resp.status, url = %url, "remote object not found");
                RemoteFetch::Gone
            }
            Ok(resp) if resp.status == 429 => {
                tracing::debug!(url = %url, "remote object fetch rate-limited");
                RemoteFetch::RateLimited
            }
            Ok(resp) => {
                tracing::debug!(status = resp.status, url = %url, "remote object fetch failed");
                RemoteFetch::Failed
            }
            Err(e) => {
                // The SSRF guard's refusal is permanent — retrying can
                // never fetch the URL, though this is not deletion proof.
                if super::delivery::permanent_delivery_error(&e) || unreachable_host_error(&e) {
                    tracing::warn!(error = %e, url = %url, "remote object unfetchable");
                    RemoteFetch::Gone
                } else {
                    tracing::warn!(error = %e, url = %url, "remote object fetch error");
                    RemoteFetch::Failed
                }
            }
        }
    })
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(m: &str) -> ActivityPubError {
        ActivityPubError::General(format!("HTTP error: {m}"))
    }

    #[test]
    fn unresolvable_hosts_are_unreachable() {
        assert!(unreachable_host_error(&transport(
            "io: failed to lookup address information: Name or service not known"
        )));
    }

    #[test]
    fn broken_tls_identities_are_unreachable() {
        for m in [
            "io: invalid peer certificate: certificate expired: verification time 1 (UNIX)",
            "io: invalid peer certificate: certificate not valid for name \"x\"; certificate is only valid for DnsName(\"y\")",
            "io: invalid peer certificate: UnknownIssuer",
        ] {
            assert!(unreachable_host_error(&transport(m)), "{m}");
        }
    }

    #[test]
    fn group_resolution_prefers_group_marked_properties() {
        let links = vec![
            serde_json::json!({
                "rel": "self",
                "type": "application/activity+json",
                "href": "https://lemmy.example/u/shared"
            }),
            serde_json::json!({
                "rel": "self",
                "type": "application/activity+json",
                "href": "https://lemmy.example/c/shared",
                "properties": {"https://www.w3.org/ns/activitystreams#type": "Group"}
            }),
        ];
        assert_eq!(
            choose_group_actor_url(None, Some(&links)).as_deref(),
            Some("https://lemmy.example/c/shared")
        );
    }

    #[test]
    fn group_resolution_rejects_an_unmarked_bang_user_link() {
        let person_only = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/u/shared"
        })];
        assert_eq!(
            choose_group_actor_url(Some(&person_only), None),
            None,
            "a server that ignores the bang sigil must not bind the user"
        );
        let group = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/c/shared",
            "properties": {"https://www.w3.org/ns/activitystreams#type": "Group"}
        })];
        assert_eq!(
            choose_group_actor_url(Some(&group), None).as_deref(),
            Some("https://lemmy.example/c/shared")
        );
    }

    #[test]
    fn group_resolution_falls_through_an_unmarked_bang_response() {
        let person = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/u/shared"
        })];
        let group = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/c/shared",
            "properties": {"https://www.w3.org/ns/activitystreams#type": "Group"}
        })];
        let mut queried = Vec::new();
        let resolved = select_group_actor_url("shared", "lemmy.example", |resource| {
            queried.push(resource.to_string());
            if resource.starts_with("acct:!") {
                Some(person.clone())
            } else {
                Some(group.clone())
            }
        });
        assert_eq!(resolved.as_deref(), Some("https://lemmy.example/c/shared"));
        assert_eq!(
            queried,
            vec!["acct:!shared@lemmy.example", "acct:shared@lemmy.example"]
        );
    }

    #[test]
    fn group_resolution_stops_at_a_group_marked_bang_response() {
        let group = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/c/shared",
            "properties": {"https://www.w3.org/ns/activitystreams#type": "Group"}
        })];
        let mut queried = Vec::new();
        let resolved = select_group_actor_url("shared", "lemmy.example", |resource| {
            queried.push(resource.to_string());
            Some(group.clone())
        });
        assert_eq!(resolved.as_deref(), Some("https://lemmy.example/c/shared"));
        assert_eq!(queried, vec!["acct:!shared@lemmy.example"]);
    }

    #[test]
    fn group_resolution_rejects_a_user_only_plain_response() {
        // Review-09 W-A: the bang resource misses (404) and the plain
        // resource serves only the same-named user. Binding that user
        // for a `!`-intent query would recreate the user/community
        // collision, so resolution must fail closed instead.
        let person = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://lemmy.example/u/shared",
            "properties": {"https://www.w3.org/ns/activitystreams#type": "Person"}
        })];
        let mut queried = Vec::new();
        let resolved = select_group_actor_url("shared", "lemmy.example", |resource| {
            queried.push(resource.to_string());
            if resource.starts_with("acct:!") {
                None
            } else {
                Some(person.clone())
            }
        });
        assert_eq!(resolved, None, "group intent must never bind a user");
        assert_eq!(
            queried,
            vec!["acct:!shared@lemmy.example", "acct:shared@lemmy.example"]
        );
    }

    #[test]
    fn group_resolution_rejects_an_unmarked_plain_link_even_when_alone() {
        // A single unmarked link is indistinguishable from a user — a
        // host that emits no type properties offers no evidence the
        // actor is a community, so group intent fails closed here too.
        let unmarked = vec![serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://old.example/c/shared"
        })];
        assert_eq!(choose_group_actor_url(None, Some(&unmarked)), None);
    }

    #[test]
    fn self_links_ignore_non_self_and_non_activitypub_links() {
        let links = vec![
            serde_json::json!({
                "rel": "http://webfinger.net/rel/profile-page",
                "type": "text/html",
                "href": "https://lemmy.example/c/shared"
            }),
            serde_json::json!({
                "rel": "self",
                "type": "text/html",
                "href": "https://lemmy.example/c/shared.html"
            }),
            serde_json::json!({"rel": "self", "type": "application/activity+json"}),
        ];
        assert!(self_links(&links).is_empty());
    }

    #[test]
    fn link_marks_group_needs_a_type_key() {
        let link = serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://x.example/c/a",
            "properties": {"https://schema.org/name": "Group"}
        });
        assert!(!link_marks_group(&link), "a non-type key must not mark");
        let link = serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://x.example/c/a",
            "properties": {"https://x.example/foo_type": "Group"}
        });
        assert!(!link_marks_group(&link), "a suffix-only key must not mark");
        let link = serde_json::json!({
            "rel": "self",
            "type": "application/activity+json",
            "href": "https://x.example/c/a",
            "properties": {"type": "Group"}
        });
        assert!(link_marks_group(&link));
    }

    #[test]
    fn transient_transport_failures_still_retry() {
        for m in [
            "timeout: connect",
            "timeout: global",
            "io: connection reset by peer",
            "io: invalid peer certificate: something else entirely",
        ] {
            assert!(!unreachable_host_error(&transport(m)), "{m}");
        }
        assert!(!unreachable_host_error(&ActivityPubError::InvalidValue(
            "failed to lookup address information".into()
        )));
    }
}
