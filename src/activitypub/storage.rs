//! Postgres-backed [`ActivityPubStorage`] — the adapter Pubby calls on
//! every inbox, outbox and dereference code path.
//!
//! The trait is synchronous (the async variant is still an upstream
//! follow-up), so every method bridges to sqlx through
//! `block_in_place` + `Handle::block_on`. **This requires the
//! multi-thread tokio runtime** — `block_in_place` panics on
//! `current_thread`. The HTTP server, the job worker and the federation
//! integration tests all run `rt-multi-thread`.
//!
//! Table mapping (the schema was designed Pubby-shaped in epics 02/04):
//!
//! - followers / follow requests → `follows` / `follow_requests`
//!   (joined on `accounts.actor_id`; remote actors are upserted into
//!   `accounts` first so the FK columns always resolve)
//! - interactions → `interactions` + `interaction_mentions`
//! - activities → `activities` (`local` distinguishes outbound records
//!   from inbound dedupe rows)
//! - remote actor cache → `actor_cache`
//! - quote authorizations → `quote_authorizations` (migration 0009)

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use pubby_sdk::{
    ActivityPubError, ActivityPubStorage, FollowRequest, Follower, Interaction, InteractionStatus,
    InteractionType,
};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};

/// The crate-private result type for storage methods.
type Result<T> = std::result::Result<T, ActivityPubError>;

fn db_err(e: impl std::fmt::Display) -> ActivityPubError {
    ActivityPubError::General(format!("storage error: {e}"))
}

/// Drive an async future to completion from a sync trait method.
///
/// `block_in_place` frees the tokio worker slot while
/// `Handle::block_on` runs the sqlx future on the current thread.
fn sync_block<F: Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

/// Postgres `ActivityPubStorage` — the pool plus the config the
/// self-domain actor guard needs.
pub struct PgActivityPubStorage {
    pool: PgPool,
    config: Arc<crate::config::Config>,
    /// Job enqueue for post-upsert side-effects (search indexing).
    dispatcher: crate::jobs::Dispatcher,
}

impl PgActivityPubStorage {
    /// Create the adapter over `pool`.
    pub fn new(
        pool: PgPool,
        config: Arc<crate::config::Config>,
        dispatcher: crate::jobs::Dispatcher,
    ) -> Self {
        PgActivityPubStorage {
            pool,
            config,
            dispatcher,
        }
    }

    /// The underlying pool — the rest of the module queries through it.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

/// The `accounts.id` of the *local* account (`domain IS NULL`) with
/// `actor_id`, if any.
async fn local_account_id_for(pool: &PgPool, actor_id: &str) -> Result<Option<i64>> {
    sqlx::query_scalar::<_, i64>("SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NULL")
        .bind(actor_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)
}

/// Extract the authoritative actor type from an actor document.
///
/// `type` may be a string or an array (`["Person","Group"]`). Array
/// claims use the same priority as migration 0065's SQL backfill —
/// Group > Organization > Service > Application > Person — so ingest
/// and migration can never disagree. Unknown/missing claims return
/// `None`, letting an update preserve the row's existing value.
pub(crate) fn actor_type_from_document(actor_data: &Value) -> Option<&'static str> {
    const PRIORITY: [&str; 5] = ["Group", "Organization", "Service", "Application", "Person"];
    match actor_data.get("type") {
        Some(Value::String(t)) => PRIORITY.into_iter().find(|known| t == known),
        Some(Value::Array(types)) => PRIORITY
            .into_iter()
            .find(|known| types.iter().any(|t| t.as_str() == Some(known))),
        _ => None,
    }
}

/// Extract a flat string field out of a remote actor document.
pub(crate) fn doc_str(doc: &Value, key: &str) -> Option<String> {
    match doc.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => m.get("id").and_then(|v| v.as_str()).map(String::from),
        _ => None,
    }
}

/// The host part of an actor URL (best-effort).
fn url_domain(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
}

/// Bounds on the remote `attachment` → `profile_fields` extraction:
/// the local-edit limits (`content.max_profile_fields` etc.) don't
/// apply to inbound documents, but a hostile or broken actor doc
/// must not bloat the JSONB column.
const REMOTE_PROFILE_FIELDS_CAP: usize = 32;
const REMOTE_FIELD_NAME_CHARS: usize = 255;
const REMOTE_FIELD_VALUE_CHARS: usize = 4096;

/// The link a stored/incoming field entry ultimately points at — a
/// bare `http(s)` value or the first anchor `href` inside rendered
/// `value` HTML. This is the stable identity for stamp carry-over:
/// remote `attachment` values arrive pre-rendered and the remote
/// software re-renders them freely (attribute order, invisible
/// spans, added `rel` tokens — Mastodon rewrites its field markup
/// between versions), so comparing the literal `value` string drops
/// `verified_at` on every cosmetic re-render. The verification only
/// cares where the link points, so the target URL is what must stay
/// stable.
fn field_link_identity(entry: &Value) -> Option<String> {
    let raw = entry
        .get("value_raw")
        .or_else(|| entry.get("value"))
        .and_then(Value::as_str)?;
    let http = |s: &str| {
        url::Url::parse(s)
            .map(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or(false)
    };
    if http(raw) {
        return Some(raw.to_string());
    }
    entry
        .get("value")
        .and_then(Value::as_str)
        .and_then(crate::users::profile::first_anchor_href)
        .filter(|href| http(href))
}

/// Remote actor `attachment[]` `PropertyValue` entries → the
/// `profile_fields` JSONB shape. `None` when the document carries no
/// `attachment` array — the caller treats absent as "leave stored
/// fields alone" (a partial doc must not clobber), while a
/// present-but-empty array clears them (the remote removed its
/// fields). `value` arrives pre-rendered HTML — the same wire shape
/// local entries store; `verified_at` is carried over from
/// `previous` for unchanged fields — a refresh that didn't touch
/// where a field links must not wipe our own verification stamp,
/// even when the markup around that link was re-rendered (a
/// remote-claimed stamp is never trusted: the doc shape carries
/// none).
fn remote_profile_fields(actor_data: &Value, previous: &[Value]) -> Option<Value> {
    let attachments = actor_data.get("attachment")?.as_array()?;
    let previous_stamp = |name: &str, value: &str| {
        let identity = field_link_identity(&json!({ "value": value }));
        previous
            .iter()
            .find(|p| {
                if p.get("name").and_then(Value::as_str) != Some(name) {
                    return false;
                }
                match (&identity, field_link_identity(p)) {
                    (Some(a), Some(b)) => crate::users::profile::url_eq(a, &b),
                    (None, None) => p.get("value").and_then(Value::as_str) == Some(value),
                    _ => false,
                }
            })
            .and_then(|p| p.get("verified_at").cloned())
            .unwrap_or(Value::Null)
    };
    Some(Value::Array(
        attachments
            .iter()
            .filter(|a| match a.get("type").and_then(|t| t.as_str()) {
                // `type` is often omitted; when present accept any
                // `PropertyValue` spelling (plain, `schema:`-prefixed
                // or the `http://schema.org#PropertyValue` IRI older
                // Mastodon/Friendica emit).
                None => true,
                Some(t) => t
                    .rsplit(['#', '/', ':'])
                    .next()
                    .map(|s| s.eq_ignore_ascii_case("propertyvalue"))
                    .unwrap_or(false),
            })
            .filter_map(|a| {
                let name = a.get("name")?.as_str()?.trim();
                let value = a.get("value")?.as_str()?;
                if name.is_empty() || value.is_empty() {
                    return None;
                }
                let name = name
                    .chars()
                    .take(REMOTE_FIELD_NAME_CHARS)
                    .collect::<String>();
                let value = value
                    .chars()
                    .take(REMOTE_FIELD_VALUE_CHARS)
                    .collect::<String>();
                let mut entry = json!({
                    "name": name,
                    "value": value,
                    "verified_at": previous_stamp(&name, &value),
                });
                // Anchor-valued entries store the link target as
                // `value_raw` — the stable (name, raw) identity the
                // verifier pairs on. Without it `entry_raw` falls
                // back to the rendered `value`, so a markup-only
                // re-render would register as a changed pair.
                if let Some(href) = crate::users::profile::first_anchor_href(&value) {
                    entry["value_raw"] = json!(href);
                }
                Some(entry)
            })
            .take(REMOTE_PROFILE_FIELDS_CAP)
            .collect(),
    ))
}

/// URI values of a FEP-400e approval list — strings, arrays or
/// objects with `id`.
fn approval_uris(v: Option<&Value>) -> Vec<String> {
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

/// Map a remote actor document's `interactionPolicy.canCollect` onto
/// the stored policy: Public in `automaticApproval` → `everyone`, the
/// actor's followers collection there → `followers`, anything else
/// (including `manualApproval`-only) → `nobody`. `None` when the key
/// is absent — the column then keeps its stored value. Pure; unit
/// tests live in `collections::ingest`.
pub(crate) fn can_collect_policy(actor_data: &Value, actor_id: &str) -> Option<&'static str> {
    let policy = actor_data.get("interactionPolicy")?.get("canCollect")?;
    let automatic = approval_uris(policy.get("automaticApproval"));
    if automatic.iter().any(|u| u == pubby_sdk::AS_PUBLIC) {
        return Some("everyone");
    }
    let followers = actor_data
        .get("followers")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}/followers", actor_id.trim_end_matches('/')));
    let followers = followers.trim_end_matches('/');
    if automatic
        .iter()
        .any(|u| u.trim_end_matches('/') == followers)
    {
        return Some("followers");
    }
    Some("nobody")
}

/// Strictness rank of a stored `can_collect` policy — a tighten moves
/// upward.
fn can_collect_rank(policy: &str) -> u8 {
    match policy {
        "everyone" => 0,
        "followers" => 1,
        _ => 2,
    }
}

/// Write the parsed remote `canCollect` policy. When the value
/// tightened, the membership reconcile runs: items of this author may
/// no longer belong in shared collections. Best-effort like the other
/// post-upsert side-effects — the caller logs failures.
async fn apply_can_collect_policy(
    pool: &PgPool,
    dispatcher: &crate::jobs::Dispatcher,
    enabled: bool,
    account_id: i64,
    policy: &str,
) -> crate::Result<()> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT can_collect FROM accounts WHERE id = $1")
            .bind(account_id)
            .fetch_optional(pool)
            .await?;
    let Some(current) = current else {
        return Ok(());
    };
    if current == policy {
        return Ok(());
    }
    sqlx::query("UPDATE accounts SET can_collect = $2 WHERE id = $1")
        .bind(account_id)
        .bind(policy)
        .execute(pool)
        .await?;
    if enabled && can_collect_rank(policy) > can_collect_rank(&current) {
        dispatcher
            .enqueue(
                crate::jobs::JobKind::CollectionReconcile,
                json!({"kind": "can_collect", "author_id": account_id}),
            )
            .await?;
    }
    Ok(())
}

/// Upsert a remote actor into `accounts`, returning its id.
///
/// `actor_data` may be partial (e.g. the shape carried by a follower
/// record); whatever fields are present are merged, and existing
/// richer data wins over an empty refresh.
async fn upsert_remote_account(
    pool: &PgPool,
    config: &crate::config::Config,
    actor_id: &str,
    actor_data: &Value,
    dispatcher: &crate::jobs::Dispatcher,
) -> Result<Option<i64>> {
    // A self-domain actor URL binds the local row — never upsert one
    // as remote. A remote collection listing our actor (or a stub
    // seeded before the lookup guard) would otherwise fabricate a
    // `domain=<self>` row or re-key the local one on the claimed `id`.
    match super::lookup::self_actor_account(pool, config, actor_id).await {
        Ok(found) => {
            if found.is_some() {
                return Ok(found);
            }
        }
        Err(e) => {
            tracing::debug!(actor = %actor_id, error = %e, "self-domain actor upsert skipped");
            return Ok(None);
        }
    }
    // The document's own `id` is the canonical actor identity — a
    // stale permalink or fabricated URI (pubby's `https://{d}/@{u}`
    // guess, a renamed profile's old handle) can still serve the doc
    // through a redirect, but the row must key on the claimed id or a
    // later fetch of the *canonical* URI collides with a phantom
    // alias row. Same-origin only: the origin's document is
    // authoritative for itself (the `trusted_note` boundary).
    let canonical_id = actor_data
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| *id != actor_id && crate::search::resolve::same_origin(actor_id, id))
        .unwrap_or(actor_id);
    if canonical_id != actor_id {
        // Rekey a row already stored under the fetched URI — it IS
        // this actor (its URL served the document), so every
        // follows/statuses/mentions edge bound to its account id
        // stays attached. Skipped when the canonical id already has
        // its own row: then the alias row is proven redundant and
        // only releases the claimed username, letting the guarded
        // rename below land it on the canonical row.
        let rekeyed = sqlx::query(
            "UPDATE accounts SET actor_id = $2, updated_at = now() \
             WHERE actor_id = $1 \
               AND NOT EXISTS (SELECT 1 FROM accounts WHERE actor_id = $2)",
        )
        .bind(actor_id)
        .bind(canonical_id)
        .execute(pool)
        .await
        .map_err(db_err)?
        .rows_affected()
            > 0;
        if !rekeyed {
            // The canonical row already owns the actor: the row keyed
            // by the fetched URI is a duplicate minted when the actor
            // was first met through this alias (its `(username,
            // domain)` collision was disambiguated to `X.2`-style
            // names). Merge it into the canonical row instead of
            // leaving a second live copy of the same person — the
            // merge also frees the claimed username, so the guarded
            // rename below lands the real name on the canonical row.
            let alias_row: Option<i64> =
                sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
                    .bind(actor_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(db_err)?;
            let canonical_row: Option<i64> =
                sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id = $1")
                    .bind(canonical_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(db_err)?;
            if let (Some(alias_id), Some(canonical_id)) = (alias_row, canonical_row) {
                merge_alias_actor_row(pool, alias_id, canonical_id).await?;
            }
        }
    }
    let actor_id = canonical_id;
    let domain = url_domain(actor_id);
    let mut username = doc_str(actor_data, "preferredUsername")
        .or_else(|| {
            actor_id
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .map(String::from)
        })
        .unwrap_or_else(|| actor_id.to_string());
    // A fresh INSERT still can't collide on `uix_accounts_username_domain`
    // — `ON CONFLICT (actor_id)` doesn't cover it and a different
    // actor row may hold the claimed name (a stale alias the canonical
    // doc hasn't displaced yet, or a genuinely shared
    // `preferredUsername`). Disambiguate up front; the guarded rename
    // lands the real name if it frees up.
    if let Some(domain) = &domain {
        if super::lookup::username_taken(pool, domain, &username, actor_id)
            .await
            .map_err(db_err)?
        {
            // Remote acct collision fail-safe (plan §4.4 caveat 3): one
            // acct per `(username, domain)` — typically a Lemmy-style
            // user/community pair sharing a name. The holder keeps the
            // acct; this actor is still stored keyed by its `actor_id`
            // under a disambiguated username, so it stays reachable by
            // canonical URL and group-aware WebFinger resolution but
            // never answers the bare acct. Cached handle lookups match
            // the stored username, so the disambiguated handle is what
            // clients see until the unresolved Q7 remote-collision
            // policy is decided. The collision is logged because it is
            // the visible symptom of that policy gap.
            let holder: Option<(i64, String)> = sqlx::query_as(
                "SELECT id, actor_type FROM accounts \
                 WHERE lower(username) = lower($1) \
                   AND lower(COALESCE(domain, '')) = lower($2) \
                   AND actor_id <> $3 \
                 ORDER BY id LIMIT 1",
            )
            .bind(&username)
            .bind(domain)
            .bind(actor_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?;
            if let Some((holder_id, holder_type)) = holder {
                tracing::debug!(
                    holder_account_id = holder_id,
                    holder_actor_type = %holder_type,
                    claimed_username = %username,
                    domain = %domain,
                    actor = %actor_id,
                    colliding_actor_type = actor_data.get("type").and_then(|v| v.as_str()).unwrap_or("unknown"),
                    "remote acct collision: actor stored under a disambiguated username"
                );
            }
            username = super::lookup::free_username(pool, domain, &username, actor_id)
                .await
                .map_err(db_err)?;
        }
    }
    // Actor `url`/avatar/banner are remote-controlled — store only
    // http(s) values so non-API consumers (feeds, AP outbox) never see
    // a `javascript:` URL either.
    let url = doc_str(actor_data, "url")
        .and_then(|u| crate::urls::safe_remote_url(&u))
        .unwrap_or_else(|| actor_id.to_string());
    let inbox = doc_str(actor_data, "inbox").unwrap_or_default();
    let shared_inbox = actor_data
        .get("endpoints")
        .and_then(|e| e.get("sharedInbox"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let outbox = doc_str(actor_data, "outbox").unwrap_or_default();
    let public_key = actor_data
        .get("publicKey")
        .and_then(|k| k.get("publicKeyPem"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let display_name = doc_str(actor_data, "name");
    let summary = doc_str(actor_data, "summary");
    let actor_type = actor_type_from_document(actor_data).map(str::to_string);
    let bot = actor_type
        .as_deref()
        .map(|t| matches!(t, "Service" | "Application"))
        .unwrap_or(false);
    // The origin actor's directory/discovery consent. Partial documents
    // that omit the flag leave the stored value untouched below.
    let discoverable = actor_data.get("discoverable").and_then(Value::as_bool);
    let avatar = actor_data
        .get("icon")
        .and_then(|i| i.get("url"))
        .and_then(|v| v.as_str())
        .and_then(crate::urls::safe_remote_url);
    let banner = actor_data
        .get("image")
        .and_then(|i| i.get("url"))
        .and_then(|v| v.as_str())
        .and_then(crate::urls::safe_remote_url);
    // Best-effort remote counters (epic 14): Mastodon-shaped actor docs
    // publish `followersCount`/`followingCount`/`statusesCount`; absent
    // fields leave the columns untouched.
    let count = |key: &str| {
        actor_data
            .get(key)
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .map(|n| n.clamp(0, i32::MAX as i64) as i32)
    };
    let followers_count = count("followersCount");
    let following_count = count("followingCount");
    let statuses_count = count("statusesCount");
    // The origin server's account-creation claim — Mastodon exposes
    // the same value as the entity's `created_at`. Absent/unparseable
    // `published` leaves the row's stamp (first-seen time) untouched.
    let published = actor_data
        .get("published")
        .and_then(pubby_sdk::model::parse_dt);
    // The stamp carry-over needs the stored list — only fetched when
    // the doc actually projects fields.
    let previous_fields: Vec<Value> = if actor_data.get("attachment").is_some() {
        sqlx::query_scalar::<_, Value>("SELECT profile_fields FROM accounts WHERE actor_id = $1")
            .bind(actor_id)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let profile_fields = remote_profile_fields(actor_data, &previous_fields);

    // The upsert keeps the row's existing username: a bare stub's
    // last-URL-segment guess (e.g. the numeric id in `/ap/users/<id>`
    // actor URIs) would otherwise survive forever, while renaming
    // unconditionally inside the INSERT could collide with a second
    // `accounts` row already owning the claimed `(domain, username)`
    // (a duplicate alias for the same person via a different actor
    // URI scheme). The follow-up guarded rename applies only what the
    // document actually claims (`preferredUsername`), only when free.
    let preferred_username =
        doc_str(actor_data, "preferredUsername").map(|u| u.chars().take(200).collect::<String>());
    let group_vote_policy = if actor_type.as_deref() == Some("Group") {
        let post = crate::interactions::vote::actor_downvote_policy(actor_data, false);
        let comment = crate::interactions::vote::actor_downvote_policy(actor_data, true);
        // `remote_group_settings` has one policy column while Lemmy
        // distinguishes posts and comments. For remote voters `local`
        // and `disabled` are both hard denials; otherwise the more
        // restrictive dimension is the safe effective policy. Missing
        // keys are Lemmy's default (`all`).
        Some(match (post.unwrap_or("all"), comment.unwrap_or("all")) {
            ("disabled", _) | (_, "disabled") => "disabled",
            ("local", _) | (_, "local") => "local",
            ("subscribed", _) | (_, "subscribed") => "subscribed",
            _ => "all",
        })
    } else {
        None
    };

    let result = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO accounts (
            domain, username, actor_id, url, inbox, shared_inbox,
            outbox_url, public_key, actor_data, display_name, bio, bot,
            avatar_remote_url, banner_remote_url,
            followers_count, following_count, statuses_count,
            profile_fields, created_at, actor_type, discoverable
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,
                  COALESCE($15, 0), COALESCE($16, 0), COALESCE($17, 0),
                  COALESCE($18, '[]'::jsonb), COALESCE($19, now()),
                  COALESCE($20, 'Person'), COALESCE($21, true))
        ON CONFLICT (actor_id) DO UPDATE SET
            url = EXCLUDED.url,
            inbox = EXCLUDED.inbox,
            shared_inbox = EXCLUDED.shared_inbox,
            outbox_url = EXCLUDED.outbox_url,
            public_key = COALESCE(EXCLUDED.public_key, accounts.public_key),
            followers_count = COALESCE($15, accounts.followers_count),
            following_count = COALESCE($16, accounts.following_count),
            statuses_count = COALESCE($17, accounts.statuses_count),
            actor_data = CASE WHEN EXCLUDED.actor_data = '{}'::jsonb
                THEN accounts.actor_data ELSE EXCLUDED.actor_data END,
            display_name = COALESCE(EXCLUDED.display_name, accounts.display_name),
            bio = COALESCE(EXCLUDED.bio, accounts.bio),
            avatar_remote_url = COALESCE(EXCLUDED.avatar_remote_url, accounts.avatar_remote_url),
            banner_remote_url = COALESCE(EXCLUDED.banner_remote_url, accounts.banner_remote_url),
            profile_fields = COALESCE($18, accounts.profile_fields),
            created_at = COALESCE($19, accounts.created_at),
            actor_type = COALESCE($20, accounts.actor_type),
            discoverable = COALESCE($21, accounts.discoverable),
            updated_at = now()
        RETURNING id
        "#,
    )
    .bind(&domain)
    .bind(username)
    .bind(actor_id)
    .bind(url)
    .bind(inbox)
    .bind(shared_inbox)
    .bind(outbox)
    .bind(public_key)
    .bind(actor_data)
    .bind(display_name)
    .bind(summary)
    .bind(bot)
    .bind(avatar)
    .bind(banner)
    .bind(followers_count)
    .bind(following_count)
    .bind(statuses_count)
    .bind(&profile_fields)
    .bind(published)
    .bind(actor_type)
    .bind(discoverable)
    .fetch_one(pool)
    .await
    .map(Some)
    .map_err(db_err);
    // Enrichment claim applied: sync `username` to the document's
    // `preferredUsername` (skipping stub guesses from partial docs —
    // `preferred_username` is None then). The NOT EXISTS guard keeps a
    // claimed name already owned by another `accounts` row (a
    // duplicate alias via a different actor URI) rather than failing
    // the whole upsert on the unique index.
    if let (Ok(Some(account_id)), Some(preferred)) = (&result, &preferred_username) {
        if let Err(e) = sqlx::query(
            "UPDATE accounts SET username = $2 \
             WHERE id = $1 AND username IS DISTINCT FROM $2 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM accounts o \
                   WHERE o.id <> $1 \
                     AND lower(o.username) = lower($2) \
                     AND lower(COALESCE(o.domain, '')) = lower(COALESCE($3, '')) \
               )",
        )
        .bind(account_id)
        .bind(preferred)
        .bind(&domain)
        .execute(pool)
        .await
        {
            tracing::warn!(actor = %actor_id, error = %e, "remote username sync failed");
        }
    }
    if let (Ok(Some(account_id)), Some(policy)) = (&result, group_vote_policy) {
        if let Err(e) = sqlx::query(
            "INSERT INTO remote_group_settings (account_id, downvote_policy, fetched_at) \
             VALUES ($1,$2,now()) \
             ON CONFLICT (account_id) DO UPDATE SET \
               downvote_policy=EXCLUDED.downvote_policy, fetched_at=now()",
        )
        .bind(account_id)
        .bind(policy)
        .execute(pool)
        .await
        {
            tracing::warn!(actor = %actor_id, error = %e, "remote group policy cache write failed");
        }
    }

    // FEP-400e `canCollect` consent, parsed from the document when
    // present; a tightened policy enqueues the membership reconcile.
    if let Ok(Some(account_id)) = &result {
        if let Some(policy) = can_collect_policy(actor_data, actor_id) {
            if let Err(e) = apply_can_collect_policy(
                pool,
                dispatcher,
                config.collections.enabled,
                *account_id,
                policy,
            )
            .await
            {
                tracing::warn!(actor = %actor_id, error = %e, "remote canCollect policy write failed");
            }
        }
    }

    // Epic 20 — actor-level `Emoji` tags (bio/display-name emoji)
    // recorded best-effort, same as status-level tags in
    // `posts::remote`. Never fails the upsert.
    if result.as_ref().map(|o| o.is_some()).unwrap_or(false) {
        if let Some(domain) = domain {
            for tag in actor_data
                .get("tag")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                if tag.get("type").and_then(|t| t.as_str()) != Some("Emoji") {
                    continue;
                }
                let name = tag.get("name").and_then(|v| v.as_str());
                let url = tag
                    .get("icon")
                    .and_then(|i| i.get("url"))
                    .and_then(|v| v.as_str())
                    .or_else(|| tag.get("icon").and_then(|v| v.as_str()));
                if let (Some(name), Some(url)) = (name, url) {
                    let code = name.trim_matches(':');
                    if let Err(e) =
                        crate::emoji::model::upsert_remote(pool, code, &domain, url).await
                    {
                        tracing::warn!(code, domain, error = %e, "actor emoji upsert failed");
                    }
                }
            }
        }
    }
    // A `movedTo` claim travels with the actor document, so a plain
    // refresh is how a move performed on the source instance reaches
    // us when no `Move` activity was seen. Best-effort — logs its own
    // failures.
    if result.is_ok() {
        sync_remote_move(pool, actor_id, actor_data).await;
    }
    // Search index: username/display_name/domain feed account
    // matching — enqueue on every successful upsert (idempotent; a
    // no-op unless `search.elasticsearch_url` is set).
    if let Ok(Some(id)) = &result {
        crate::search::index::enqueue_index(dispatcher, config, "account", *id).await;
    }
    result
}

/// Sync `accounts.moved_to_account_id` from a remote actor document's
/// `movedTo`. The move is honored only when the target's `alsoKnownAs`
/// names the origin — the same contract inbound `Move` activities are
/// verified against (`users::moves::migrate_remote`; for a *local*
/// target the aliases live in `account_aliases`). A document without
/// `movedTo` clears the marker — but only when the document looks
/// complete (`inbox` present), so a partial record can't clobber a
/// verified move. Never fails the caller's upsert.
pub(crate) async fn sync_remote_move(pool: &PgPool, actor_id: &str, actor_data: &Value) {
    if let Err(e) = sync_remote_move_inner(pool, actor_id, actor_data).await {
        tracing::warn!(actor = %actor_id, error = %e, "remote move sync failed");
    }
}

async fn sync_remote_move_inner(
    pool: &PgPool,
    actor_id: &str,
    actor_data: &Value,
) -> crate::Result<()> {
    let target = match doc_str(actor_data, "movedTo") {
        Some(t) if t.is_empty() || t == actor_id => return Ok(()),
        Some(t) => t,
        None => {
            if actor_data.get("inbox").is_some() {
                // Doc-sync clears only markers it established: a
                // verified inbound `Move` (a live migration_events
                // row) is stronger evidence — software that never
                // emits `movedTo` (e.g. Akkoma) would otherwise undo
                // the activity on every refresh. Cancellation goes
                // through the Move handlers, not doc absence.
                sqlx::query(
                    "UPDATE accounts SET moved_to_account_id = NULL, updated_at = now() \
                     WHERE actor_id = $1 AND domain IS NOT NULL \
                     AND moved_to_account_id IS NOT NULL \
                     AND NOT EXISTS (SELECT 1 FROM migration_events e \
                         WHERE e.source_account_id = accounts.id \
                         AND e.state <> 'cancelled')",
                )
                .bind(actor_id)
                .execute(pool)
                .await?;
            }
            return Ok(());
        }
    };
    let row: Option<(i64, bool, Value)> =
        sqlx::query_as("SELECT id, domain IS NULL, actor_data FROM accounts WHERE actor_id = $1")
            .bind(&target)
            .fetch_optional(pool)
            .await?;
    let Some((target_id, target_local, target_data)) = row else {
        // Unknown target — `RemoteActorFetch`'s `ensure_move_target`
        // resolves it before the upsert; other callers leave the move
        // unmarked until a refresh brings the target row in.
        tracing::debug!(actor = %actor_id, %target, "movedTo target not resolved locally");
        return Ok(());
    };
    let verified = if target_local {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM account_aliases WHERE account_id = $1 AND uri = $2)",
        )
        .bind(target_id)
        .bind(actor_id)
        .fetch_one(pool)
        .await?
    } else {
        str_list(target_data.get("alsoKnownAs"))
            .iter()
            .any(|u| u == actor_id)
    };
    if verified {
        sqlx::query(
            "UPDATE accounts SET moved_to_account_id = $2, moved_at = now(), updated_at = now() \
             WHERE actor_id = $1 AND domain IS NOT NULL \
             AND moved_to_account_id IS DISTINCT FROM $2",
        )
        .bind(actor_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Resolve the target account for a follower/request record: the local
/// `accounts.id` matching `target_actor_id` (actor URL or object id).
/// `None` (unassigned/legacy targets) resolves to nothing.
async fn resolve_target(pool: &PgPool, target_actor_id: &str) -> Result<Option<i64>> {
    if target_actor_id.is_empty() {
        return Ok(None);
    }
    local_account_id_for(pool, target_actor_id).await
}

/// Serialize a `Map<String, Value>` back to a `Value`.
fn map_value(m: &Map<String, Value>) -> Value {
    Value::Object(m.clone())
}

/// JSON string-list field → `Vec<String>` (single strings wrap).
fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|i| i.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

/// Project one outbound activity into the `activities` table.
///
/// Shared by the storage trait and the delivery seam: Pubby's
/// `deliver_addressed` (used for quote-revocation `Delete`s) deliberately
/// does not store protocol messages in the outbox, while Yonder's durable
/// delivery ledger references `activities` by foreign key.
pub(crate) async fn store_activity_sql(
    pool: &PgPool,
    activity_id: &str,
    activity_data: &Value,
) -> Result<()> {
    let actor = doc_str(activity_data, "actor").unwrap_or_default();
    let (object_id, object_type) = match activity_data.get("object") {
        Some(Value::String(s)) => (s.clone(), String::new()),
        Some(Value::Object(m)) => (
            m.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            m.get("type")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        ),
        _ => (String::new(), String::new()),
    };
    let to_recipients = str_list(activity_data.get("to"));
    let cc_recipients = str_list(activity_data.get("cc"));
    let audience: HashSet<String> = to_recipients
        .iter()
        .chain(&cc_recipients)
        .chain(str_list(activity_data.get("audience")).iter())
        .cloned()
        .collect();
    let audience: Vec<String> = audience.into_iter().collect();
    let published = activity_data
        .get("published")
        .and_then(pubby_sdk::model::parse_dt);

    sqlx::query(
        r#"
        INSERT INTO activities (
            activity_id, type, actor_id, object_id, object_type,
            object, to_recipients, cc_recipients, audience, local,
            published_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,true,$10)
        -- NB: `local` is deliberately NOT in the UPDATE list —
        -- an inbound row deduped by the inbox route (`local=false`)
        -- keeps its flag when pubby re-stores the same activity.
        ON CONFLICT (activity_id) DO UPDATE SET
            type = EXCLUDED.type,
            actor_id = EXCLUDED.actor_id,
            object_id = EXCLUDED.object_id,
            object_type = EXCLUDED.object_type,
            object = EXCLUDED.object,
            to_recipients = EXCLUDED.to_recipients,
            cc_recipients = EXCLUDED.cc_recipients,
            audience = EXCLUDED.audience,
            published_at = EXCLUDED.published_at
        "#,
    )
    .bind(activity_id)
    .bind(
        activity_data
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    )
    .bind(actor)
    .bind(object_id)
    .bind(object_type)
    .bind(activity_data)
    .bind(&to_recipients)
    .bind(&cc_recipients)
    .bind(&audience)
    .bind(published)
    .execute(pool)
    .await
    .map_err(db_err)?;
    Ok(())
}

impl ActivityPubStorage for PgActivityPubStorage {
    // ---------- Followers ----------

    fn store_follower(&self, follower: &Follower) -> Result<()> {
        sync_block(async {
            let actor_data = map_value(&follower.actor_data);
            let Some(remote_id) = upsert_remote_account(
                &self.pool,
                &self.config,
                &follower.actor_id,
                &actor_data,
                &self.dispatcher,
            )
            .await?
            else {
                return Ok(());
            };
            let Some(target_id) = resolve_target(&self.pool, &follower.target_actor_id).await?
            else {
                tracing::warn!(
                    actor = %follower.actor_id,
                    target = %follower.target_actor_id,
                    "dropping follower for unknown local target"
                );
                return Ok(());
            };
            sqlx::query(
                r#"
                INSERT INTO follows (
                    account_id, target_account_id, inbox, shared_inbox,
                    actor_data, created_at, updated_at
                ) VALUES ($1,$2,$3,$4,$5,COALESCE($6, now()),now())
                ON CONFLICT (account_id, target_account_id) DO UPDATE SET
                    inbox = EXCLUDED.inbox,
                    shared_inbox = EXCLUDED.shared_inbox,
                    actor_data = EXCLUDED.actor_data,
                    updated_at = now()
                "#,
            )
            .bind(remote_id)
            .bind(target_id)
            .bind(&follower.inbox)
            .bind(&follower.shared_inbox)
            .bind(&actor_data)
            .bind(follower.followed_at)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(())
        })
    }

    fn remove_follower(&self, actor_id: &str, target_actor_id: &str) -> Result<()> {
        sync_block(async {
            if target_actor_id.is_empty() {
                sqlx::query(
                    "DELETE FROM follows WHERE account_id = \
                     (SELECT id FROM accounts WHERE actor_id = $1)",
                )
                .bind(actor_id)
                .execute(&self.pool)
                .await
            } else {
                sqlx::query(
                    "DELETE FROM follows WHERE \
                     account_id = (SELECT id FROM accounts WHERE actor_id = $1) AND \
                     target_account_id = (SELECT id FROM accounts WHERE actor_id = $2)",
                )
                .bind(actor_id)
                .bind(target_actor_id)
                .execute(&self.pool)
                .await
            }
            .map_err(db_err)?;
            Ok(())
        })
    }

    fn get_followers(&self, actor_id: Option<&str>) -> Result<Vec<Follower>> {
        sync_block(async {
            let rows = sqlx::query(
                r#"
                SELECT a.actor_id, f.inbox, f.shared_inbox, f.actor_data,
                       f.created_at AS followed_at, t.actor_id AS target_actor_id
                FROM follows f
                JOIN accounts a ON a.id = f.account_id
                JOIN accounts t ON t.id = f.target_account_id
                WHERE ($1::text IS NULL OR t.actor_id = $1)
                ORDER BY f.created_at DESC
                "#,
            )
            .bind(actor_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(rows
                .into_iter()
                .map(|r| Follower {
                    actor_id: r.get("actor_id"),
                    inbox: r.get("inbox"),
                    shared_inbox: r.get("shared_inbox"),
                    followed_at: r.get("followed_at"),
                    actor_data: r
                        .get::<Value, _>("actor_data")
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    target_actor_id: r.get("target_actor_id"),
                })
                .collect())
        })
    }

    fn get_followers_of_targets(&self, target_ids: &[String]) -> Result<Vec<Follower>> {
        sync_block(async {
            let rows = sqlx::query(
                r#"
                SELECT a.actor_id, f.inbox, f.shared_inbox, f.actor_data,
                       f.created_at AS followed_at, t.actor_id AS target_actor_id
                FROM follows f
                JOIN accounts a ON a.id = f.account_id
                JOIN accounts t ON t.id = f.target_account_id
                WHERE t.actor_id = ANY($1)
                ORDER BY f.created_at DESC
                "#,
            )
            .bind(target_ids)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(rows
                .into_iter()
                .map(|r| Follower {
                    actor_id: r.get("actor_id"),
                    inbox: r.get("inbox"),
                    shared_inbox: r.get("shared_inbox"),
                    followed_at: r.get("followed_at"),
                    actor_data: r
                        .get::<Value, _>("actor_data")
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    target_actor_id: r.get("target_actor_id"),
                })
                .collect())
        })
    }

    fn get_following(&self, actor_id: &str, limit: usize, offset: usize) -> Result<Vec<String>> {
        sync_block(async {
            sqlx::query_scalar::<_, String>(
                r#"
                SELECT t.actor_id
                FROM follows f
                JOIN accounts a ON a.id = f.account_id
                JOIN accounts t ON t.id = f.target_account_id
                WHERE a.actor_id = $1
                ORDER BY f.created_at DESC
                LIMIT $2 OFFSET $3
                "#,
            )
            .bind(actor_id)
            .bind(limit.max(1) as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    // ---------- Follow requests ----------

    fn store_follow_request(&self, request: &FollowRequest) -> Result<()> {
        sync_block(async {
            let actor_data = map_value(&request.actor_data);
            let activity = map_value(&request.activity);
            let Some(remote_id) = upsert_remote_account(
                &self.pool,
                &self.config,
                &request.actor_id,
                &actor_data,
                &self.dispatcher,
            )
            .await?
            else {
                return Ok(());
            };
            let Some(target_id) = resolve_target(&self.pool, &request.target_actor_id).await?
            else {
                tracing::warn!(
                    actor = %request.actor_id,
                    target = %request.target_actor_id,
                    "dropping follow request for unknown local target"
                );
                return Ok(());
            };
            sqlx::query(
                r#"
                INSERT INTO follow_requests (
                    account_id, target_account_id, inbox, shared_inbox,
                    actor_data, activity, created_at
                ) VALUES ($1,$2,$3,$4,$5,$6,COALESCE($7, now()))
                ON CONFLICT (account_id, target_account_id) DO UPDATE SET
                    inbox = EXCLUDED.inbox,
                    shared_inbox = EXCLUDED.shared_inbox,
                    actor_data = EXCLUDED.actor_data,
                    activity = EXCLUDED.activity
                "#,
            )
            .bind(remote_id)
            .bind(target_id)
            .bind(&request.inbox)
            .bind(&request.shared_inbox)
            .bind(&actor_data)
            .bind(&activity)
            .bind(request.requested_at)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(())
        })
    }

    fn get_follow_requests(&self, target_actor_id: Option<&str>) -> Result<Vec<FollowRequest>> {
        sync_block(async {
            let rows = sqlx::query(
                r#"
                SELECT a.actor_id, t.actor_id AS target_actor_id, r.inbox,
                       r.shared_inbox, r.actor_data, r.activity,
                       r.created_at AS requested_at
                FROM follow_requests r
                JOIN accounts a ON a.id = r.account_id
                JOIN accounts t ON t.id = r.target_account_id
                WHERE ($1::text IS NULL OR t.actor_id = $1)
                ORDER BY r.created_at DESC
                "#,
            )
            .bind(target_actor_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(rows.into_iter().map(request_row).collect())
        })
    }

    fn get_follow_request(
        &self,
        actor_id: &str,
        target_actor_id: &str,
    ) -> Result<Option<FollowRequest>> {
        sync_block(async {
            let row = sqlx::query(
                r#"
                SELECT a.actor_id, t.actor_id AS target_actor_id, r.inbox,
                       r.shared_inbox, r.actor_data, r.activity,
                       r.created_at AS requested_at
                FROM follow_requests r
                JOIN accounts a ON a.id = r.account_id
                JOIN accounts t ON t.id = r.target_account_id
                WHERE a.actor_id = $1 AND t.actor_id = $2
                "#,
            )
            .bind(actor_id)
            .bind(target_actor_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(row.map(request_row))
        })
    }

    fn remove_follow_request(&self, actor_id: &str, target_actor_id: &str) -> Result<bool> {
        sync_block(async {
            let done = sqlx::query(
                "DELETE FROM follow_requests WHERE \
                 account_id = (SELECT id FROM accounts WHERE actor_id = $1) AND \
                 target_account_id = (SELECT id FROM accounts WHERE actor_id = $2)",
            )
            .bind(actor_id)
            .bind(target_actor_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(done.rows_affected() > 0)
        })
    }

    // ---------- Interactions ----------

    fn store_interaction(&self, interaction: &Interaction) -> Result<()> {
        sync_block(async {
            let id = sqlx::query_scalar::<_, i64>(
                r#"
                INSERT INTO interactions (
                    source_actor_id, target_resource, interaction_type,
                    activity_id, object_id, content, author_name, author_url,
                    author_photo, published, status, metadata,
                    created_at, updated_at
                ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,
                    COALESCE($13, now()), COALESCE($14, now()))
                ON CONFLICT (source_actor_id, target_resource, interaction_type, object_id)
                DO UPDATE SET
                    content = EXCLUDED.content,
                    author_name = EXCLUDED.author_name,
                    author_url = EXCLUDED.author_url,
                    author_photo = EXCLUDED.author_photo,
                    status = EXCLUDED.status,
                    metadata = EXCLUDED.metadata,
                    updated_at = now()
                RETURNING id
                "#,
            )
            .bind(&interaction.source_actor_id)
            .bind(&interaction.target_resource)
            .bind(interaction.interaction_type.as_str())
            .bind(&interaction.activity_id)
            .bind(&interaction.object_id)
            .bind(&interaction.content)
            .bind(&interaction.author_name)
            .bind(&interaction.author_url)
            .bind(&interaction.author_photo)
            .bind(interaction.published)
            .bind(interaction.status.as_str())
            .bind(map_value(&interaction.metadata))
            .bind(interaction.created_at)
            .bind(interaction.updated_at)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;

            sqlx::query("DELETE FROM interaction_mentions WHERE interaction_id = $1")
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            for url in &interaction.mentioned_actors {
                sqlx::query(
                    "INSERT INTO interaction_mentions (interaction_id, mentioned_actor_url) \
                     VALUES ($1,$2) ON CONFLICT DO NOTHING",
                )
                .bind(id)
                .bind(url)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            }
            Ok(())
        })
    }

    fn delete_interaction(
        &self,
        source_actor_id: &str,
        target_resource: &str,
        interaction_type: InteractionType,
    ) -> Result<()> {
        sync_block(async {
            sqlx::query(
                "UPDATE interactions SET status = 'deleted', updated_at = now() \
                 WHERE source_actor_id = $1 AND target_resource = $2 \
                 AND interaction_type = $3",
            )
            .bind(source_actor_id)
            .bind(target_resource)
            .bind(interaction_type.as_str())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(())
        })
    }

    fn delete_interaction_by_object_id(
        &self,
        source_actor_id: &str,
        object_id: &str,
    ) -> Result<bool> {
        sync_block(async {
            let done = sqlx::query(
                "UPDATE interactions SET status = 'deleted', updated_at = now() \
                 WHERE object_id = $1 AND source_actor_id = $2",
            )
            .bind(object_id)
            .bind(source_actor_id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(done.rows_affected() > 0)
        })
    }

    fn get_interaction_by_object_id(
        &self,
        object_id: &str,
        status: InteractionStatus,
    ) -> Result<Option<Interaction>> {
        sync_block(async {
            let rows = sqlx::query(
                "SELECT * FROM interactions WHERE object_id = $1 AND status = $2 \
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(object_id)
            .bind(status.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            self.hydrate_interactions(rows).await.map(|mut v| v.pop())
        })
    }

    fn get_interactions(
        &self,
        target_resource: &str,
        interaction_type: Option<InteractionType>,
        status: InteractionStatus,
    ) -> Result<Vec<Interaction>> {
        sync_block(async {
            let rows = sqlx::query(
                "SELECT * FROM interactions WHERE target_resource = $1 AND status = $2 \
                 AND ($3::text IS NULL OR interaction_type = $3) \
                 ORDER BY id DESC",
            )
            .bind(target_resource)
            .bind(status.as_str())
            .bind(interaction_type.map(|t| t.as_str().to_string()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            self.hydrate_interactions(rows).await
        })
    }

    fn get_interactions_mentioning(
        &self,
        actor_url: &str,
        interaction_type: Option<InteractionType>,
        status: InteractionStatus,
    ) -> Result<Vec<Interaction>> {
        sync_block(async {
            let rows = sqlx::query(
                "SELECT i.* FROM interactions i \
                 JOIN interaction_mentions m ON m.interaction_id = i.id \
                 WHERE m.mentioned_actor_url = $1 AND i.status = $2 \
                 AND ($3::text IS NULL OR i.interaction_type = $3) \
                 ORDER BY i.id DESC",
            )
            .bind(actor_url)
            .bind(status.as_str())
            .bind(interaction_type.map(|t| t.as_str().to_string()))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            self.hydrate_interactions(rows).await
        })
    }

    // ---------- Activities ----------

    fn store_activity(&self, activity_id: &str, activity_data: &Value) -> Result<()> {
        sync_block(store_activity_sql(&self.pool, activity_id, activity_data))
    }

    fn get_activities(&self, limit: usize, offset: usize) -> Result<Vec<Value>> {
        sync_block(async {
            sqlx::query_scalar::<_, Value>(
                "SELECT object FROM activities WHERE local \
                 ORDER BY published_at DESC NULLS LAST, id DESC LIMIT $1 OFFSET $2",
            )
            .bind(limit.max(1) as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    fn get_activities_for_actor(
        &self,
        actor_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Value>> {
        sync_block(async {
            sqlx::query_scalar::<_, Value>(
                "SELECT object FROM activities WHERE local AND actor_id = $1 \
                 ORDER BY published_at DESC NULLS LAST, id DESC LIMIT $2 OFFSET $3",
            )
            .bind(actor_id)
            .bind(limit.max(1) as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    // ---------- Actor cache ----------

    fn cache_remote_actor(
        &self,
        actor_id: &str,
        actor_data: &Value,
        fetched_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        sync_block(async {
            sqlx::query(
                "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) \
                 VALUES ($1,$2,COALESCE($3, now())) \
                 ON CONFLICT (actor_id) DO UPDATE SET \
                 actor_data = EXCLUDED.actor_data, fetched_at = EXCLUDED.fetched_at",
            )
            .bind(actor_id)
            .bind(actor_data)
            .bind(fetched_at)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            // Pubby also uses this cache for signature and delivery
            // actor lookups; project the document into `accounts` so a
            // cache hit can't leave the profile as a bare stub until
            // the queued `RemoteActorFetch` runs.
            let upserted = upsert_remote_account(
                &self.pool,
                &self.config,
                actor_id,
                actor_data,
                &self.dispatcher,
            )
            .await;
            if let Err(e) = &upserted {
                tracing::warn!(actor = %actor_id, error = %e, "cached actor account upsert failed");
            }
            Ok(())
        })
    }

    fn get_cached_actor(&self, actor_id: &str, max_age_seconds: f64) -> Result<Option<Value>> {
        sync_block(async {
            sqlx::query_scalar::<_, Value>(
                "SELECT actor_data FROM actor_cache WHERE actor_id = $1 \
                 AND fetched_at > now() - ($2::float8 * interval '1 second')",
            )
            .bind(actor_id)
            .bind(max_age_seconds)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    // ---------- Quote authorizations ----------

    fn store_quote_authorization(
        &self,
        authorization_id: &str,
        authorization_data: &Value,
    ) -> Result<()> {
        sync_block(async {
            // Store and revoke serialize on the authorization id. Without
            // the advisory lock a redelivered request could pass the
            // tombstone check just before `mark_quote_revoked` commits and
            // resurrect the stamp afterwards.
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(authorization_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sqlx::query(
                "INSERT INTO quote_authorizations (authorization_id, data) \
                 SELECT $1,$2 \
                 WHERE NOT EXISTS (SELECT 1 FROM quote_revocations WHERE authorization_id = $1) \
                 ON CONFLICT (authorization_id) DO UPDATE SET data = EXCLUDED.data",
            )
            .bind(authorization_id)
            .bind(authorization_data)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
    }

    fn get_quote_authorization(&self, authorization_id: &str) -> Result<Option<Value>> {
        sync_block(async {
            sqlx::query_scalar::<_, Value>(
                "SELECT data FROM quote_authorizations WHERE authorization_id = $1",
            )
            .bind(authorization_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    fn delete_quote_authorization(&self, authorization_id: &str) -> Result<bool> {
        sync_block(async {
            let rows = sqlx::query("DELETE FROM quote_authorizations WHERE authorization_id = $1")
                .bind(authorization_id)
                .execute(&self.pool)
                .await
                .map_err(db_err)?
                .rows_affected();
            Ok(rows > 0)
        })
    }

    fn mark_quote_revoked(&self, authorization_id: &str) -> Result<bool> {
        sync_block(async {
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(authorization_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            let stored = sqlx::query_scalar::<_, Value>(
                "SELECT data FROM quote_authorizations WHERE authorization_id = $1 FOR UPDATE",
            )
            .bind(authorization_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            let already_revoked = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM quote_revocations WHERE authorization_id = $1)",
            )
            .bind(authorization_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            if stored.is_none() && !already_revoked {
                return Ok(false);
            }
            let marker = pubby_sdk::quotes::quote_revocation_marker(authorization_id);
            sqlx::query(
                "INSERT INTO quote_revocations (authorization_id, authorization_data) \
                 VALUES ($1,$2) \
                 ON CONFLICT (authorization_id) DO UPDATE \
                 SET authorization_data = EXCLUDED.authorization_data",
            )
            .bind(authorization_id)
            .bind(&marker)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sqlx::query("DELETE FROM quote_authorizations WHERE authorization_id = $1")
                .bind(authorization_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            // One transaction: the stamp is never deleted without the
            // tombstone that prevents a redelivered QuoteRequest from
            // silently approving the same quote again.
            tx.commit().await.map_err(db_err)?;
            Ok(true)
        })
    }

    fn is_quote_revoked(&self, authorization_id: &str) -> Result<bool> {
        sync_block(async {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM quote_revocations WHERE authorization_id = $1)",
            )
            .bind(authorization_id)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)
        })
    }

    fn clear_quote_revoked(&self, authorization_id: &str) -> Result<bool> {
        sync_block(async {
            let rows = sqlx::query("DELETE FROM quote_revocations WHERE authorization_id = $1")
                .bind(authorization_id)
                .execute(&self.pool)
                .await
                .map_err(db_err)?
                .rows_affected();
            Ok(rows > 0)
        })
    }
}

/// Upsert a remote actor row for callers outside the trait (the
/// `RemoteActorFetch` job, `on_activity` side-effects). `pub` so the
/// e2e suite can exercise the acct-collision fail-safe directly, but
/// hidden because it is not part of the supported library surface.
#[doc(hidden)]
pub async fn upsert_remote_actor_row(
    pool: &PgPool,
    config: &crate::config::Config,
    actor_id: &str,
    actor_data: &Value,
    dispatcher: &crate::jobs::Dispatcher,
) -> Result<Option<i64>> {
    upsert_remote_account(pool, config, actor_id, actor_data, dispatcher).await
}

/// Merge a duplicate alias-keyed account row into the canonical row
/// of the same actor.
///
/// The same remote actor is reachable under several URI forms — the
/// canonical AP id (`/users/X`) and the profile URL (`/@X`), which
/// Mastodon-family servers both serve the actor document from. A row
/// minted through the alias form (a mention href, a stub insert)
/// duplicates the canonical row and, having lost the `(username,
/// domain)` race, lives under a disambiguated name (`X.2`, `X.alias`).
/// This repoints the edges such a row can carry and deletes it; the
/// canonical row keeps its own data. Keep the table list in sync with
/// `migrations/0073_dedupe_alias_actors.up.sql`.
pub(crate) async fn merge_alias_actor_row(
    pool: &PgPool,
    alias_id: i64,
    canonical_id: i64,
) -> Result<()> {
    let mut tx = pool.begin().await.map_err(db_err)?;
    // Lock the alias row first: a concurrent insert referencing it takes
    // a KEY SHARE lock that now waits for this merge, then fails its
    // foreign key instead of being cascaded away by the final DELETE.
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(alias_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
    // Unique-keyed tables: drop rows that would collide with the
    // canonical twin's row, then repoint the rest.
    sqlx::query(
        "DELETE FROM status_mentions m USING status_mentions c \
         WHERE m.account_id = $1 AND c.status_id = m.status_id AND c.account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE status_mentions SET account_id = $2 WHERE account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query(
        "DELETE FROM favourites m USING favourites c \
         WHERE m.account_id = $1 AND c.status_id = m.status_id AND c.account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE favourites SET account_id = $2 WHERE account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query(
        "DELETE FROM status_pins m USING status_pins c \
         WHERE m.account_id = $1 AND c.status_id = m.status_id AND c.account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE status_pins SET account_id = $2 WHERE account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query(
        "DELETE FROM remote_network_syncs m USING remote_network_syncs c \
         WHERE m.account_id = $1 AND c.direction = m.direction AND c.account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE remote_network_syncs SET account_id = $2 WHERE account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query(
        "DELETE FROM remote_network_edges m USING remote_network_edges c \
         WHERE m.member_account_id = $1 AND c.account_id = m.account_id \
           AND c.direction = m.direction AND c.member_account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "UPDATE remote_network_edges SET member_account_id = $2 WHERE member_account_id = $1",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "DELETE FROM remote_network_edges m USING remote_network_edges c \
         WHERE m.account_id = $1 AND c.member_account_id = m.member_account_id \
           AND c.direction = m.direction AND c.account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE remote_network_edges SET account_id = $2 WHERE account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    // Pending follow requests aimed at the alias are re-aimed at the
    // canonical account; a request already pending there wins.
    sqlx::query(
        "DELETE FROM follow_requests m USING follow_requests c \
         WHERE m.target_account_id = $1 AND c.account_id = m.account_id \
           AND c.target_account_id = $2",
    )
    .bind(alias_id)
    .bind(canonical_id)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sqlx::query("UPDATE follow_requests SET target_account_id = $2 WHERE target_account_id = $1")
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    // Constraint-free references update in place.
    for (table, column) in [
        ("statuses", "account_id"),
        ("statuses", "in_reply_to_account_id"),
        ("media_attachments", "account_id"),
        ("notifications", "from_account_id"),
        ("private_history_messages", "sender_account_id"),
    ] {
        sqlx::query(&format!(
            "UPDATE {table} SET {column} = $2 WHERE {column} = $1"
        ))
        .bind(alias_id)
        .bind(canonical_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    }
    // Anything not repointed above cascades away with the row.
    sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(alias_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    Ok(())
}

/// SQL predicate over an `accounts` row alias for remote actors safe
/// to surface in public listings (`instance.peers`,
/// `instance.stats.domain_count`, account search). A bare stub minted
/// by `upsert_remote_stub` counts only while it's fresh *and* has no
/// failed/gone actor-fetch marker — phantom `*.<domain>` actors
/// (unfetchable hosts claimed by remote collections) stop amplifying
/// the moment their first `RemoteActorFetch` records 'actor' or
/// 'actor_gone' in `remote_network_syncs`. Rows carrying a real actor
/// document (the `inbox` column, mirrored from `actor_data`, or a
/// claimed `preferredUsername` — the same test `upsert_remote_stub`
/// uses) or an `actor_cache` entry always count; local accounts
/// (`domain IS NULL`) always count.
pub(crate) fn established_remote_clause(alias: &str) -> String {
    let stale_secs = super::REMOTE_ACTOR_STALE_SECONDS;
    format!(
        "({alias}.domain IS NULL \
         OR COALESCE({alias}.inbox, '') <> '' \
         OR COALESCE({alias}.actor_data->>'preferredUsername', '') <> '' \
         OR EXISTS (SELECT 1 FROM actor_cache ac WHERE ac.actor_id = {alias}.actor_id) \
         OR ({alias}.created_at > now() - make_interval(secs => {stale_secs}) \
             AND NOT EXISTS ( \
                 SELECT 1 FROM remote_network_syncs s \
                 WHERE s.account_id = {alias}.id \
                   AND s.direction IN ('actor', 'actor_gone'))))"
    )
}

/// Whether a `RemoteActorFetch` for `account_id` recently failed (the
/// 'actor' marker — suppresses re-enqueue for the stale-refresh
/// window) or the remote reported the actor gone ('actor_gone' —
/// suppresses for the gone-recheck window). `false` on lookup error:
/// the benign direction is an extra enqueue.
pub(crate) async fn fetch_markers_fresh(pool: &PgPool, account_id: i64) -> bool {
    let rows: Vec<(String, DateTime<Utc>)> = match sqlx::query_as(
        "SELECT direction, synced_at FROM remote_network_syncs \
         WHERE account_id = $1 AND direction IN ('actor', 'actor_gone')",
    )
    .bind(account_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(account_id, error = %e, "fetch marker lookup failed");
            return false;
        }
    };
    let now = Utc::now();
    rows.iter().any(|(direction, t)| {
        let window = if direction == "actor_gone" {
            super::GONE_RECHECK_SECONDS
        } else {
            super::REMOTE_ACTOR_STALE_SECONDS
        };
        (now - *t).num_seconds() < window
    })
}

/// Convert a `follow_requests` joined row into a [`FollowRequest`].
fn request_row(r: sqlx::postgres::PgRow) -> FollowRequest {
    FollowRequest {
        actor_id: r.get("actor_id"),
        target_actor_id: r.get("target_actor_id"),
        inbox: r.get("inbox"),
        shared_inbox: r.get("shared_inbox"),
        actor_data: r
            .get::<Value, _>("actor_data")
            .as_object()
            .cloned()
            .unwrap_or_default(),
        activity: r
            .get::<Value, _>("activity")
            .as_object()
            .cloned()
            .unwrap_or_default(),
        requested_at: r.get("requested_at"),
    }
}

impl PgActivityPubStorage {
    /// Load `interaction_mentions` for a batch of interaction rows.
    async fn hydrate_interactions(
        &self,
        rows: Vec<sqlx::postgres::PgRow>,
    ) -> Result<Vec<Interaction>> {
        let ids: Vec<i64> = rows.iter().map(|r| r.get("id")).collect();
        let mention_rows = sqlx::query(
            "SELECT interaction_id, mentioned_actor_url FROM interaction_mentions \
             WHERE interaction_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut mentions: std::collections::HashMap<i64, Vec<String>> =
            std::collections::HashMap::new();
        for m in mention_rows {
            mentions
                .entry(m.get("interaction_id"))
                .or_default()
                .push(m.get("mentioned_actor_url"));
        }
        Ok(rows
            .into_iter()
            .map(|r| {
                let id: i64 = r.get("id");
                Interaction {
                    source_actor_id: r.get("source_actor_id"),
                    target_resource: r.get("target_resource"),
                    interaction_type: InteractionType::from_raw(
                        r.get::<String, _>("interaction_type").as_str(),
                    )
                    .unwrap_or_default(),
                    activity_id: r.get("activity_id"),
                    object_id: r.get("object_id"),
                    content: r.get("content"),
                    author_name: r.get("author_name"),
                    author_url: r.get("author_url"),
                    author_photo: r.get("author_photo"),
                    published: r.get("published"),
                    status: InteractionStatus::from_raw(r.get::<String, _>("status").as_str())
                        .unwrap_or_default(),
                    metadata: r
                        .get::<Value, _>("metadata")
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    created_at: r.get("created_at"),
                    updated_at: r.get("updated_at"),
                    mentioned_actors: mentions.remove(&id).unwrap_or_default(),
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn established_clause_uses_the_inbox_column_not_json_traversal() {
        let clause = established_remote_clause("a");
        assert!(clause.contains("COALESCE(a.inbox, '') <> ''"));
        assert!(!clause.contains("a.actor_data->>'inbox'"));
    }

    #[test]
    fn actor_type_extraction_matches_the_migration_priority() {
        assert_eq!(
            actor_type_from_document(&json!({"type": "Group"})),
            Some("Group")
        );
        assert_eq!(
            actor_type_from_document(&json!({"type": ["Person", "Group"]})),
            Some("Group")
        );
        assert_eq!(
            actor_type_from_document(&json!({"type": ["Person", "Application", "Service"]})),
            Some("Service")
        );
        assert_eq!(
            actor_type_from_document(&json!({"type": ["Organization", "Group"]})),
            Some("Group")
        );
        assert_eq!(
            actor_type_from_document(&json!({"type": "Organization"})),
            Some("Organization")
        );
    }

    #[test]
    fn actor_type_extraction_ignores_missing_or_unknown_claims() {
        assert_eq!(actor_type_from_document(&json!({})), None);
        assert_eq!(
            actor_type_from_document(&json!({"type": "Tombstone"})),
            None
        );
        assert_eq!(
            actor_type_from_document(&json!({"type": ["Tombstone"]})),
            None
        );
    }
}
