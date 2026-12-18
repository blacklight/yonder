//! Remote lookup for FQN (`@user@domain`) and URL search queries.
//!
//! DB-side checks always run — a URL or FQN matching a cached row
//! resolves without network I/O. Remote fetches are gated by the
//! caller: `resolve=true` + authenticated + `search.remote_fetch` +
//! federation up (the orchestrator computes `fetch_remote`).
//!
//! Completed failed lookups are negatively cached in Redis for
//! [`NEG_TTL`] to stop repeat WebFinger/GET hammering. A URL lookup cut
//! short by its shared wall-clock deadline is not cached as a negative:
//! the incomplete chain may still resolve on a retry.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sqlx::PgPool;

use crate::activitypub::{federation_base_url, lookup, moderation};
use crate::http::AppState;
use crate::posts;
use crate::posts::remote::NOTE_TYPES;
use crate::Result;

/// Negative-lookup cache TTL (10 minutes).
const NEG_TTL: Duration = Duration::from_secs(600);

/// Wall-clock budget for the remote I/O an interactive lookup does
/// inline. WebFinger is a single request under this cap; a URL lookup
/// shares one deadline across the rewritten/original AP fetches, the
/// HTML fallback and the alternate-object fetch, so the fallback chain
/// cannot multiply the time an unresolvable URL holds the page. Far
/// below `federation.request_timeout_seconds`: a healthy remote answers
/// in well under a second, and anything slower is better served by the
/// `RemoteActorResolve` background job + a client retry than by holding
/// the page.
const INTERACTIVE_LOOKUP_BUDGET: Duration = Duration::from_secs(4);

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// AP actor types an object fetch can materialize.
pub(crate) const ACTOR_TYPES: &[&str] =
    &["Person", "Service", "Application", "Group", "Organization"];

/// What a URL/FQN lookup resolved to.
#[derive(Debug)]
pub enum ResolvedHit {
    Account(i64),
    Status(i64),
}

/// Whether `domain` is blocked at the federation transport level:
/// instance-suspended, or non-listed while an allowlist is active.
/// Search must not discover or materialize content the instance does
/// not federate with.
pub(crate) async fn domain_transport_blocked(
    state: &crate::http::AppState,
    domain: &str,
) -> Result<bool> {
    moderation::is_blocked(&state.db, &state.config(), domain).await
}

/// Whether `domain` is instance-suspended (`domain_blocks`,
/// `action='suspend'` — checked live, not from the `ApCore`
/// snapshot). `pub(crate)` — the `RemoteStatusFetch` job applies the
/// same gate before fetching a quote target.
pub(crate) async fn domain_suspended(db: &PgPool, domain: &str) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM domain_blocks \
         WHERE domain = $1 AND severity = 'suspend')",
    )
    .bind(domain.to_lowercase())
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Whether `key` holds a failed lookup still inside [`NEG_TTL`].
async fn known_miss(state: &AppState, key: &str) -> Result<bool> {
    Ok(state.cache.get(key).await?.is_some())
}

/// Record a failed lookup so repeats within [`NEG_TTL`] skip the network.
async fn remember_miss(state: &AppState, key: &str) -> Result<()> {
    state
        .cache
        .set(key, &json!({"not_found": true}), NEG_TTL)
        .await
}

/// `@user@domain` → `accounts.id` via WebFinger + stub upsert +
/// `RemoteActorFetch` enrichment (shared with mention resolution).
/// Call only when the fetch gates hold — the caller already checked
/// the DB for a cached row. `prefer_group` marks a community-aware
/// query (`!group@domain`, or `type=groups`): the WebFinger link
/// choice then prefers the Group actor on hosts where a user and a
/// community share the acct.
pub(crate) async fn lookup_fqn(
    state: &AppState,
    username: &str,
    domain: &str,
    prefer_group: bool,
) -> Result<Option<i64>> {
    // `user@<this-instance>` is a local account — resolve it without
    // WebFinger (and never stub ourselves as remote).
    if crate::activitypub::own_domain(&state.config(), domain) {
        return sqlx::query_scalar(
            "SELECT id FROM accounts \
             WHERE lower(username) = lower($1) AND domain IS NULL \
               AND suspended_at IS NULL AND deleted_at IS NULL",
        )
        .bind(username)
        .fetch_optional(&state.db)
        .await
        .map_err(Into::into);
    }
    if domain_transport_blocked(state, domain).await? {
        return Ok(None);
    }
    let key = format!(
        "search:neglookup:acct:{}@{}",
        username.to_lowercase(),
        domain
    );
    if known_miss(state, &key).await? {
        return Ok(None);
    }
    let Some(ap) = &state.ap else {
        return Ok(None);
    };
    // `resolve_actor_url` already filters pubby's fabricated
    // `https://{d}/@{u}` fallback, so `None` here is a genuine miss.
    // The group-aware variant additionally prefers the community link
    // when the query is known to name one (`!` sigil or group-only
    // search) — the Lemmy user/community collision case.
    let resolved = if prefer_group {
        lookup::resolve_group_actor_url(Some(ap), username, domain, INTERACTIVE_LOOKUP_BUDGET)
            .await?
    } else {
        lookup::resolve_actor_url(Some(ap), username, domain, INTERACTIVE_LOOKUP_BUDGET).await?
    };
    match resolved {
        Some(actor_url) => {
            // An open remote circuit means the domain can't be fetched
            // — don't mint a stub row for it.
            if let Some(d) = crate::activitypub::moderation::actor_domain(&actor_url) {
                if crate::jobs::remote_gate::circuit_open(
                    state.dispatcher.redis(),
                    &d,
                    crate::jobs::remote_gate::GateClass::Bulk,
                )
                .await
                {
                    return Ok(None);
                }
            }
            Ok(Some(
                lookup::upsert_remote_stub(
                    &state.db,
                    &state.dispatcher,
                    &state.config(),
                    &actor_url,
                )
                .await?,
            ))
        }
        None => {
            remember_miss(state, &key).await?;
            enqueue_actor_resolve(state, username, domain).await;
            Ok(None)
        }
    }
}

/// Best-effort background resolve for a lookup miss — re-runs
/// WebFinger + stubbing off the request path so a slow or recovering
/// remote still lands without holding the page. Gated like every
/// other remote enqueue (per-domain budget + circuit breaker).
async fn enqueue_actor_resolve(state: &AppState, username: &str, domain: &str) {
    let domain = domain.to_lowercase();
    if !crate::jobs::remote_gate::enqueue_allowed(
        state.dispatcher.redis(),
        &state.config().jobs,
        Some(&domain),
        crate::jobs::remote_gate::GateClass::Bulk,
        "actor_resolve",
    )
    .await
    {
        return;
    }
    if let Err(e) = state
        .dispatcher
        .enqueue(
            crate::jobs::JobKind::RemoteActorResolve,
            json!({ "username": username, "domain": domain }),
        )
        .await
    {
        tracing::debug!(error = %e, "remote actor resolve enqueue failed");
    }
}

/// `https://…` → the matching entity. Local URLs and cached remote
/// rows resolve from the DB alone; unknown remote URLs take a signed
/// fetch (actor document or status object) behind `fetch_remote`.
pub(crate) async fn lookup_url(
    state: &AppState,
    url: &str,
    fetch_remote: bool,
) -> Result<Option<ResolvedHit>> {
    let parsed = match url::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return Ok(None),
    };
    if let Some(hit) = lookup_local(state, &parsed).await? {
        return Ok(Some(hit));
    }

    // A non-federated domain is invisible to lookup even if a row was
    // cached before the allowlist became active.
    let domain = moderation::actor_domain(url).unwrap_or_default();
    if !domain.is_empty() && domain_transport_blocked(state, &domain).await? {
        return Ok(None);
    }

    // Cached remote rows: status by uri/url, account by actor id/url.
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM statuses WHERE (uri = $1 OR url = $1) AND NOT tombstone",
    )
    .bind(url)
    .fetch_optional(&state.db)
    .await?;
    if let Some(id) = id {
        return Ok(Some(ResolvedHit::Status(id)));
    }
    // Split the `OR` into two indexed probes — `ix_accounts_url` is
    // partial (`domain IS NOT NULL`) and unusable through the `OR`.
    let id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM (\
           SELECT id, url FROM accounts \
            WHERE actor_id = $1 AND suspended_at IS NULL AND deleted_at IS NULL \
           UNION ALL \
           SELECT id, url FROM accounts \
            WHERE url = $1 AND domain IS NOT NULL \
              AND suspended_at IS NULL AND deleted_at IS NULL) s \
         ORDER BY (url = $1) LIMIT 1",
    )
    .bind(url)
    .fetch_optional(&state.db)
    .await?;
    if let Some(id) = id {
        return Ok(Some(ResolvedHit::Account(id)));
    }

    // Remote fetch path — all gates must hold. Our own host never
    // takes it: a miss there is a miss, not a self-request.
    if !fetch_remote || is_local_host(state, &parsed) {
        return Ok(None);
    }
    let Some(ap) = &state.ap else {
        return Ok(None);
    };
    if domain.is_empty() || domain_transport_blocked(state, &domain).await? {
        return Ok(None);
    }
    let key = format!("search:neglookup:url:{url}");
    if known_miss(state, &key).await? {
        return Ok(None);
    }
    // An open remote circuit means the domain can't be fetched. Apply
    // the same bulk-resolution gate as the acct path before any signed
    // or unsigned candidate request; otherwise every interactive search
    // can add another probe to an already failing host.
    if crate::jobs::remote_gate::circuit_open(
        state.dispatcher.redis(),
        &domain,
        crate::jobs::remote_gate::GateClass::Bulk,
    )
    .await
    {
        return Ok(None);
    }

    // Fetch candidates in contract order: the rewritten AP URL first
    // (Lemmy/PieFed comment permalinks serve no AP document), then
    // the original. The first materializable document wins. The whole
    // candidate chain shares one wall-clock deadline — four independent
    // per-request timeouts would let a dead host hold an interactive
    // search for several times the intended budget.
    let deadline = Instant::now() + INTERACTIVE_LOOKUP_BUDGET;
    let rewritten = crate::search::permalink::rewrite_activity_url(url);
    let mut hit = None;
    let mut chain_incomplete = false;
    for candidate in rewritten.as_deref().into_iter().chain(std::iter::once(url)) {
        let remaining = remaining_until(deadline);
        if remaining.is_zero() {
            chain_incomplete = true;
            break;
        }
        if let Some(h) = fetch_and_materialize(state, ap, candidate, remaining).await? {
            hit = Some(h);
            break;
        }
    }
    // HTML fallback, last: the page itself declares its AP object in
    // `<link rel="alternate" type="application/activity+json">` (one
    // gated GET). Covers permalink shapes no rewrite rule knows.
    if hit.is_none() {
        let remaining = remaining_until(deadline);
        if remaining.is_zero() {
            chain_incomplete = true;
        } else {
            let alternate = fetch_html_alternate(state, ap, url, remaining).await?;
            if remaining_until(deadline).is_zero() {
                // The HTML fetch is terminal when it yields no alternate.
                // Ending exactly at the deadline means it may have been
                // cut off rather than answered, so this is not a complete
                // negative result.
                chain_incomplete = true;
            } else if let Some(alternate) = alternate {
                let remaining = remaining_until(deadline);
                if remaining.is_zero() {
                    chain_incomplete = true;
                } else {
                    hit = fetch_and_materialize(state, ap, &alternate, remaining).await?;
                    if hit.is_none() && remaining_until(deadline).is_zero() {
                        chain_incomplete = true;
                    }
                }
            }
        }
    }
    // Fetch failures and fetched-but-unusable documents are both
    // misses; cache them so the same URL isn't re-fetched in the window.
    // A miss is not definitive when the deadline cut the chain short:
    // either later candidates were never tried, or a terminal fetch may
    // itself have been truncated. Caching that outcome would suppress a
    // retry that can succeed for the whole negative TTL.
    if hit.is_none() && !chain_incomplete {
        remember_miss(state, &key).await?;
    }
    Ok(hit)
}

/// Signed-fetch `candidate` and materialize what comes back.
/// Trust the URL the document was *served from* — domain-split
/// servers redirect web permalinks to their AP domain, and the
/// object's `id` matches the post-redirect origin. A redirect back to
/// this instance resolves locally — a remote URL must never
/// materialize our own objects as "remote" rows.
async fn fetch_and_materialize(
    state: &AppState,
    ap: &crate::activitypub::ApContext,
    candidate: &str,
    timeout: Duration,
) -> Result<Option<ResolvedHit>> {
    let fetched = match lookup::fetch_remote_object_detailed_bounded(ap, candidate, timeout).await?
    {
        lookup::RemoteFetch::Doc(fetched) => fetched,
        _ => return Ok(None),
    };
    let Ok(final_url) = url::Url::parse(&fetched.url) else {
        return Ok(None);
    };
    if is_local_host(state, &final_url) {
        lookup_local(state, &final_url).await
    } else {
        materialize_remote(&state.db, ap, &fetched.url, &fetched.doc).await
    }
}

/// The longest prefix of `s` no longer than `max_bytes`, ending on a
/// UTF-8 character boundary. `str::get(..max)` would return `None` —
/// and therefore accidentally parse the whole string — when the byte
/// cap splits a multi-byte character.
fn truncate_char_boundary(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Fetch `url` as HTML and extract its declared
/// `<link rel="alternate" type="application/activity+json">` target.
/// The alternate is only accepted when it shares the fetched page's
/// origin (an HTML page must not redirect resolution across hosts),
/// does not point back at this instance, and its domain is not
/// instance-suspended; the unsigned GET goes through the SSRF-guarded
/// client, and pubby's body cap bounds the parse. Returns `None` on
/// validation or transport failure — this is a best-effort fallback
/// behind two AP fetches, never a hard error. Database failures while
/// checking the domain block still propagate.
async fn fetch_html_alternate(
    state: &AppState,
    ap: &crate::activitypub::ApContext,
    url: &str,
    timeout: Duration,
) -> Result<Option<String>> {
    let http = crate::activitypub::delivery::http_client_core_with_timeout(&ap.core, timeout);
    let mut headers = std::collections::HashMap::new();
    headers.insert("Accept".to_string(), "text/html".to_string());
    headers.insert(
        "User-Agent".to_string(),
        ap.core.config.federation.user_agent.clone(),
    );
    let page_url = url.to_string();
    // A transport failure is a miss, never a hard error — the fallback
    // runs behind two AP fetches that already absorbed the same cost.
    let response =
        match crate::activitypub::actors::sync_call(move || http.get(&page_url, &headers)).await {
            Ok(response) => response,
            Err(e) => {
                tracing::debug!(error = %e, url = %url, "HTML alternate fetch failed");
                return Ok(None);
            }
        };
    if !response.is_success() {
        return Ok(None);
    }
    let body = response.text();
    // pubby's body cap already bounds the download; parsing stops at
    // the first megabyte, far beyond any `<head>`. The parse is CPU
    // work, so it runs off the async runtime.
    const MAX_HTML_PARSE: usize = 1024 * 1024;
    let Some(alternate) = crate::activitypub::actors::sync_call(move || {
        let doc = truncate_char_boundary(&body, MAX_HTML_PARSE);
        crate::search::permalink::html_activity_alternate(doc)
    })
    .await
    else {
        return Ok(None);
    };
    // HTML hrefs may be relative; resolve them against the final page
    // URL before applying the origin boundary.
    let Ok(page_url) = url::Url::parse(&response.final_url) else {
        return Ok(None);
    };
    let Ok(alt_url) = page_url.join(&alternate) else {
        return Ok(None);
    };
    if !matches!(alt_url.scheme(), "http" | "https")
        || !same_origin(alt_url.as_str(), &response.final_url)
        || is_local_host(state, &alt_url)
    {
        return Ok(None);
    }
    let alternate = alt_url.to_string();
    let domain = moderation::actor_domain(&alternate).unwrap_or_default();
    if domain.is_empty() || domain_transport_blocked(state, &domain).await? {
        return Ok(None);
    }
    Ok(Some(alternate))
}

/// Materialize a document fetched from `url`, but only when it is
/// trustworthy for that URL (see [`trusted_note`]). `url` is the URL
/// the document was *served from* — the fetch's last redirect hop —
/// so a web-domain permalink redirected to its canonical AP domain
/// still matches the object's `id` origin.
/// `pub(crate)` — the `RemoteStatusFetch` job (pending quote targets)
/// materializes through the same path.
pub(crate) async fn materialize_remote(
    db: &PgPool,
    ap: &crate::activitypub::ApContext,
    url: &str,
    doc: &Value,
) -> Result<Option<ResolvedHit>> {
    let doc_type = doc.get("type").and_then(|v| v.as_str()).unwrap_or("");
    // An actor doc whose `id` is on the fetch origin — `id == url` or
    // a redirected alias (`/@old` serving the renamed actor's
    // document, WriteFreely-style). The upsert keys the row on the
    // claimed `id` under the same same-origin trust rule.
    if ACTOR_TYPES.contains(&doc_type)
        && doc
            .get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| same_origin(url, id))
    {
        let id = crate::activitypub::storage::upsert_remote_actor_row(
            db,
            &ap.core.config,
            url,
            doc,
            &ap.core.dispatcher,
        )
        .await?;
        return Ok(id.map(ResolvedHit::Account));
    }
    if let Some(hit) = materialize_object(db, ap, url, doc).await? {
        return Ok(Some(hit));
    }
    // Some servers serve an *activity* at its URL (a `Create`, or a
    // Funkwhale `Listen`/`Upload` wrapping an `Audio`): descend one
    // level into an inline `object` under the same trust rules —
    // `trusted_note` still requires the inner `id` and author on the
    // fetch origin.
    if let Some(inner) = doc.get("object").filter(|o| o.is_object()) {
        return materialize_object(db, ap, url, inner).await;
    }
    Ok(None)
}

/// Materialize a fetched *object* document as a status, but only when
/// its type is supported and it is trustworthy for `url` (see
/// [`trusted_note`]).
async fn materialize_object(
    db: &PgPool,
    ap: &crate::activitypub::ApContext,
    url: &str,
    doc: &Value,
) -> Result<Option<ResolvedHit>> {
    let doc_type = doc.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if NOTE_TYPES.contains(&doc_type) && trusted_note(doc, url) {
        return materialize_status(db, ap, doc).await;
    }
    Ok(None)
}

/// A fetched object is trusted only when it is served from the host
/// it was requested from and its author lives on that same origin.
/// Without this, a remote host could claim another server's `id` and
/// overwrite that status through the `uri` upsert.
pub(crate) fn trusted_note(doc: &Value, url: &str) -> bool {
    let Some(id) = doc.get("id").and_then(|v| v.as_str()) else {
        return false;
    };
    same_origin(url, id) && attributed_to(doc).is_some_and(|author| same_origin(id, &author))
}

/// `scheme://host:port` equality — the trust boundary for fetched
/// objects. Unparseable URLs are never the same origin. `pub(crate)` —
/// the actor upsert applies the same boundary to a document's `id`
/// claim before keying a row on it.
pub(crate) fn same_origin(a: &str, b: &str) -> bool {
    fn origin(u: &str) -> Option<(String, Option<String>, Option<u16>)> {
        let u = url::Url::parse(u).ok()?;
        Some((
            u.scheme().to_string(),
            u.host_str().map(str::to_lowercase),
            u.port_or_known_default(),
        ))
    }
    origin(a).is_some() && origin(a) == origin(b)
}

/// Wrap a fetched Note in a synthetic `Create` and run it through the
/// inbound materialization path — the instance "learning" a post this
/// way behaves exactly like receiving the Create in the inbox.
async fn materialize_status(
    db: &PgPool,
    ap: &crate::activitypub::ApContext,
    doc: &Value,
) -> Result<Option<ResolvedHit>> {
    let Some(author) = attributed_to(doc) else {
        return Ok(None);
    };
    // For `Event` objects the signer may differ from `attributedTo`
    // (a Mobilizon group event signed by a member). Sign with the
    // object's self-claimed `actor` when present so `upsert`'s
    // ownership gate — including the collective-attribution check —
    // applies exactly as it would for an inbox Create. Without it the
    // synthetic actor would equal `attributedTo` and skip the gate.
    let signer = if doc.get("type").and_then(|v| v.as_str()) == Some("Event") {
        doc.get("actor")
            .and_then(|a| {
                a.as_str()
                    .map(str::to_string)
                    .or_else(|| a.get("id").and_then(|i| i.as_str()).map(str::to_string))
            })
            .unwrap_or_else(|| author.clone())
    } else {
        author.clone()
    };
    let object_id = doc.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let raw = json!({
        "id": format!("{object_id}#activity"),
        "type": "Create",
        "actor": signer,
        "to": doc.get("to").cloned().unwrap_or(Value::Null),
        "cc": doc.get("cc").cloned().unwrap_or(Value::Null),
        "object": doc,
    });
    let activity = pubby_sdk::Activity::from_json(&raw);
    posts::remote::handle_as(
        &ap.core,
        &activity,
        &raw,
        posts::remote::IngestOrigin::Fetch,
    )
    .await;
    let Some(row) = posts::load_by_uri(db, object_id).await? else {
        return Ok(None);
    };
    Ok(Some(ResolvedHit::Status(row.id)))
}

/// `attributedTo` → actor URL (string, `{id}`, or first array item) —
/// mirrors `posts::remote`'s rule. `pub(crate)` — the outbox sync
/// applies the same ownership check to bare outbox objects.
pub(crate) fn attributed_to(object: &Value) -> Option<String> {
    match object.get("attributedTo") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("id").and_then(|v| v.as_str()).map(str::to_string),
        Some(Value::Array(a)) => a.first().and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
        }),
        _ => None,
    }
}

/// Whether `parsed` points at this instance's federation host.
fn is_local_host(state: &AppState, parsed: &url::Url) -> bool {
    let local_host = url::Url::parse(&federation_base_url(&state.config()))
        .ok()
        .and_then(|u| u.host_str().map(str::to_string));
    parsed.host_str() == local_host.as_deref()
}

/// URL paths Yonder itself serves — actor/profile and status paths,
/// plus the AP route shapes (`activitypub::router`).
async fn lookup_local(state: &AppState, parsed: &url::Url) -> Result<Option<ResolvedHit>> {
    if !is_local_host(state, parsed) {
        return Ok(None);
    }
    let segments: Vec<&str> = parsed
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    // `(username, status_id, group_only)` — a `/c/` URL only binds
    // group accounts, so the lookup below adds an `actor_type`
    // restriction for it.
    let (username, status_id, group_only) = match segments.as_slice() {
        // `/@user`, `/@user/{id}` — the public URL shapes
        // (`PostContext::status_urls`, `actor url`).
        [user] if user.starts_with('@') => (Some(&user[1..]), None, false),
        // `/c/{group}` — the group profile permalink shape.
        ["c", user] => (Some(*user), None, true),
        [user, id] if user.starts_with('@') => match id.parse::<i64>() {
            Ok(n) => (Some(&user[1..]), Some(n), false),
            // `/@user/{non-numeric}` is a status-shaped path that can't
            // exist — a definite miss, not an actor lookup.
            Err(_) => (None, None, false),
        },
        // `/ap/users/{user}`, `/ap/users/{user}/statuses/{id}` — the
        // AP actor/status document paths.
        ["ap", "users", user] => (Some(*user), None, false),
        ["ap", "users", user, "statuses", id] => (Some(*user), id.parse::<i64>().ok(), false),
        _ => (None, None, false),
    };
    if let Some(id) = status_id {
        // The numeric id is authoritative — the username part of a
        // status URL is decorative, like Mastodon's.
        let found: Option<i64> =
            sqlx::query_scalar("SELECT id FROM statuses WHERE id = $1 AND local")
                .bind(id)
                .fetch_optional(&state.db)
                .await?;
        return Ok(found.map(ResolvedHit::Status));
    }
    if let Some(user) = username {
        let sql = if group_only {
            "SELECT id FROM accounts \
             WHERE lower(username) = lower($1) AND domain IS NULL \
               AND suspended_at IS NULL AND deleted_at IS NULL AND actor_type = 'Group'"
        } else {
            "SELECT id FROM accounts \
             WHERE lower(username) = lower($1) AND domain IS NULL \
               AND suspended_at IS NULL AND deleted_at IS NULL"
        };
        let found: Option<i64> = sqlx::query_scalar(sql)
            .bind(user)
            .fetch_optional(&state.db)
            .await?;
        return Ok(found.map(ResolvedHit::Account));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn html_cap_ends_on_a_char_boundary() {
        assert_eq!(truncate_char_boundary("abcdéf", 5), "abcd");
        assert_eq!(truncate_char_boundary("abcdéf", 6), "abcdé");
        assert_eq!(truncate_char_boundary("abc", 10), "abc");
    }

    #[test]
    fn same_origin_compares_scheme_host_port() {
        assert!(same_origin("https://a.example/x", "https://a.example/y"));
        assert!(same_origin(
            "https://a.example:443/x",
            "https://a.example/y"
        ));
        assert!(!same_origin("https://a.example/x", "https://b.example/x"));
        assert!(!same_origin("https://a.example/x", "http://a.example/x"));
        assert!(!same_origin("not a url", "https://a.example/x"));
        assert!(!same_origin("https://a.example/x", "not a url"));
    }

    #[test]
    fn trusted_note_requires_object_and_author_on_fetch_origin() {
        let url = "https://a.example/notes/1";
        let ok = json!({"id": url, "attributedTo": "https://a.example/users/eve"});
        assert!(trusted_note(&ok, url));
        // A host claiming another server's id — the classic spoof.
        let spoofed = json!({
            "id": "https://victim.example/notes/9",
            "attributedTo": "https://victim.example/users/eve",
        });
        assert!(!trusted_note(&spoofed, url));
        // Object on the right origin but authored elsewhere.
        let foreign_author = json!({"id": url, "attributedTo": "https://b.example/users/eve"});
        assert!(!trusted_note(&foreign_author, url));
        // No id at all.
        assert!(!trusted_note(
            &json!({"attributedTo": "https://a.example/users/eve"}),
            url
        ));
    }
}
