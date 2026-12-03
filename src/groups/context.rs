//! Group-context detection for inbound objects.
//!
//! Detection is deliberately evidence-ordered (`audience` first, then
//! the Announce actor, then ordinary addressing, then `attributedTo`)
//! because `audience` is the Threadiverse-native claim while a mention
//! in `to` may be nothing more than a mention. Unknown candidates are
//! resolved with a bounded signed fetch: a collection URL or ordinary
//! mention never becomes a group merely because its last path segment
//! looks like one, and a self-domain URL never fabricates a remote row.

use serde_json::Value;
use sqlx::{PgConnection, Row};

use crate::{
    activitypub::{lookup, ApCore},
    Result,
};

/// A group associated with an object by verified-enough addressing
/// evidence. `via_announce` records whether the outer activity actor is
/// the group itself; only that shape may upgrade `status_groups` to
/// `source='announce'`.
#[derive(Debug, Clone)]
pub struct GroupContext {
    pub group_account_id: i64,
    pub group_actor_id: String,
    pub via_announce: bool,
    /// Stored followers-collection URL. Remote rows never get a
    /// synthesized fallback: Friendica and Lemmy do not agree on one
    /// canonical shape. Local groups derive the URL their actor
    /// document serves.
    pub followers_url: Option<String>,
    pub local: bool,
}

/// Flatten an AS2 reference or reference array to URL strings.
pub(crate) fn ref_urls(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Object(m)) => m
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default(),
        Some(Value::Array(items)) => items.iter().flat_map(|i| ref_urls(Some(i))).collect(),
        _ => Vec::new(),
    }
}

fn object_refs(object: &Value, key: &str) -> Vec<String> {
    ref_urls(object.get(key))
}

/// Whether the object's audience/addressing names `actor`.
pub(crate) fn object_addresses_actor(object: &Value, actor: &str) -> bool {
    object_refs(object, "audience")
        .iter()
        .chain(object_refs(object, "to").iter())
        .chain(object_refs(object, "cc").iter())
        .any(|u| u.as_str() == actor)
}

/// The followers URL a local group actor document serves. Remote group
/// followers URLs must come from their stored actor document instead.
pub(crate) fn local_group_followers_url(actor_id: &str) -> String {
    format!("{}/followers", actor_id.trim_end_matches('/'))
}

fn actor_row(row: &sqlx::postgres::PgRow) -> (i64, String, Option<String>, Value) {
    (
        row.get("id"),
        row.get("actor_id"),
        row.get("domain"),
        row.get("actor_data"),
    )
}

fn followers_url(actor_id: &str, domain: Option<&str>, actor_data: &Value) -> Option<String> {
    lookup::actor_collection_uri(actor_data, "followers").or_else(|| {
        domain
            .is_none()
            .then(|| local_group_followers_url(actor_id))
    })
}

fn group_context_from_row(
    row: &sqlx::postgres::PgRow,
    outer_actor: &str,
    via_announce: bool,
) -> GroupContext {
    let (id, actor_id, domain, actor_data) = actor_row(row);
    GroupContext {
        group_account_id: id,
        group_actor_id: actor_id.clone(),
        via_announce: via_announce && actor_id == outer_actor,
        followers_url: followers_url(&actor_id, domain.as_deref(), &actor_data),
        local: domain.is_none(),
    }
}

async fn known_group_row(core: &ApCore, actor_url: &str) -> Result<Option<sqlx::postgres::PgRow>> {
    sqlx::query(
        "SELECT id, actor_id, domain, actor_data FROM accounts \
         WHERE actor_id=$1 AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
    )
    .bind(actor_url)
    .fetch_optional(&core.db)
    .await
    .map_err(Into::into)
}

/// Resolve `actor_url` to a stored Group account, synchronously
/// fetching an unknown or unenriched remote actor with a tight 4s
/// budget. A local self URL binds only a real local account and never
/// fabricates a remote row; a non-group actor is a negative answer, not
/// an error.
pub async fn ensure_group_account(core: &ApCore, actor_url: &str) -> Result<Option<GroupContext>> {
    if let Some(row) = sqlx::query(
        "SELECT id, actor_id, domain, actor_data, actor_type, suspended_at FROM accounts WHERE actor_id=$1 AND deleted_at IS NULL",
    )
    .bind(actor_url)
    .fetch_optional(&core.db)
    .await?
    {
        if row
            .get::<Option<chrono::DateTime<chrono::Utc>>, _>("suspended_at")
            .is_some()
        {
            return Ok(None);
        }
        if row.get::<String, _>("actor_type") == "Group" {
            return Ok(Some(group_context_from_row(&row, "", true)));
        }
        // Bare stubs default to `Person` before enrichment (the column is
        // NOT NULL), so the type alone cannot distinguish "known not a
        // group" from "type not fetched yet". Only a document-shaped
        // actor_data payload is negative evidence; an empty stub falls
        // through to the synchronous probe below. Local non-groups never
        // probe: they are already authoritative.
        let domain: Option<String> = row.get("domain");
        let actor_data: Value = row.get("actor_data");
        let enriched = actor_data.get("type").is_some()
            || actor_data.get("inbox").is_some()
            || actor_data.get("publicKey").is_some();
        if domain.is_none() || enriched {
            return Ok(None);
        }
    }

    // Self URLs resolve through the strict actor lookup. A missing or
    // non-group local actor is simply not a group context; fabricating
    // a `domain=<self>` row would poison attribution.
    if crate::search::resolve::same_origin(actor_url, &core.base_url) {
        if let Ok(Some(id)) = lookup::self_actor_account(&core.db, &core.config, actor_url).await {
            if let Some(row) = sqlx::query(
                "SELECT id, actor_id, domain, actor_data FROM accounts \
                 WHERE id=$1 AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
            )
            .bind(id)
            .fetch_optional(&core.db)
            .await?
            {
                return Ok(Some(group_context_from_row(&row, "", true)));
            }
        }
        return Ok(None);
    }

    let Some(domain) = crate::activitypub::moderation::actor_domain(actor_url) else {
        return Ok(None);
    };
    if crate::search::resolve::domain_suspended(&core.db, &domain).await? {
        return Ok(None);
    }

    let fetched = lookup::fetch_remote_object_detailed_core(
        core,
        actor_url,
        std::time::Duration::from_secs(4),
    )
    .await?;
    if let lookup::RemoteFetch::Doc(fetched) = fetched {
        let claimed_id = fetched
            .doc
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(actor_url);
        let same_origin = crate::search::resolve::same_origin(claimed_id, &fetched.url)
            || crate::search::resolve::same_origin(claimed_id, actor_url);
        let actor_type = crate::activitypub::storage::actor_type_from_document(&fetched.doc);
        if same_origin && actor_type.is_some() {
            // The probe already paid for an authoritative actor document.
            // Store it even when it proves the candidate is a Person:
            // otherwise every ordinary post by that author repeats the
            // same group-probe fetch until the asynchronous enrichment
            // job happens to run.
            if let Some(id) = crate::activitypub::storage::upsert_remote_actor_row(
                &core.db,
                &core.config,
                claimed_id,
                &fetched.doc,
                &core.dispatcher,
            )
            .await?
            {
                if actor_type == Some("Group") {
                    if let Some(row) = sqlx::query(
                        "SELECT id, actor_id, domain, actor_data FROM accounts WHERE id=$1",
                    )
                    .bind(id)
                    .fetch_optional(&core.db)
                    .await?
                    {
                        return Ok(Some(group_context_from_row(&row, "", true)));
                    }
                }
            }
        }
    }

    // Preserve the normal enrichment path when the synchronous probe
    // fails or the document is not a recognized actor document. A bare
    // stub is explicitly *not* returned as a group — actor type is
    // unknown until enrichment lands.
    let _ = lookup::upsert_remote_stub(&core.db, &core.dispatcher, &core.config, actor_url).await;
    Ok(None)
}

/// Cap synchronous candidate probes. Every probe is individually
/// bounded, but an attacker-controlled `audience` array must not be able
/// to multiply that cost inside one inbox job.
const MAX_SYNC_GROUP_PROBES: usize = 4;

async fn first_confirmed(
    core: &ApCore,
    candidates: &[String],
    outer_actor: &str,
) -> Result<Option<GroupContext>> {
    let mut seen = std::collections::HashSet::new();
    let mut probes = 0usize;
    for candidate in candidates {
        if candidate.is_empty() || !seen.insert(candidate.clone()) {
            continue;
        }
        if probes == MAX_SYNC_GROUP_PROBES {
            break;
        }
        probes += 1;
        if let Some(mut group) = ensure_group_account(core, candidate).await? {
            group.via_announce = group.group_actor_id == outer_actor;
            return Ok(Some(group));
        }
    }
    Ok(None)
}

async fn first_known(
    core: &ApCore,
    candidates: &[String],
    outer_actor: &str,
) -> Result<Option<GroupContext>> {
    let mut seen = std::collections::HashSet::new();
    for candidate in candidates {
        if candidate.is_empty() || !seen.insert(candidate.clone()) {
            continue;
        }
        if let Some(row) = known_group_row(core, candidate).await? {
            let mut group = group_context_from_row(&row, outer_actor, true);
            group.via_announce = group.group_actor_id == outer_actor;
            return Ok(Some(group));
        }
    }
    Ok(None)
}

/// Detect the group an inbound object belongs to. Rule order is the
/// contract order: `audience` → outer Announce actor → ordinary
/// `to`/`cc` → `attributedTo` → none. Ordinary `to`/`cc` only uses
/// already-known group actors (mentioning a collection or an unknown
/// actor must not trigger actor fetches for every inbound post).
pub async fn detect(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    object: &Value,
) -> Result<Option<GroupContext>> {
    let audience = object_refs(object, "audience");
    if let Some(group) = first_confirmed(core, &audience, &activity.actor).await? {
        return Ok(Some(group));
    }

    if activity.activity_type == "Announce" && object_addresses_actor(object, &activity.actor) {
        if let Some(mut group) = ensure_group_account(core, &activity.actor).await? {
            group.via_announce = true;
            return Ok(Some(group));
        }
    }

    let mut addressed = object_refs(object, "to");
    addressed.extend(object_refs(object, "cc"));
    if let Some(group) = first_known(core, &addressed, &activity.actor).await? {
        return Ok(Some(group));
    }

    let attributed = object_refs(object, "attributedTo");
    first_confirmed(core, &attributed, &activity.actor).await
}

/// Whether the content object's `to`/`cc` addresses the group's stored
/// followers collection. This is recorded at write time because statuses
/// do not retain raw addressing afterwards. Only object addressing
/// counts: an Announce wrapper is the group's redistribution envelope,
/// not proof that the author addressed the private community, and must
/// not reopen visibility after an author Update removes the collection.
/// The followers URL is never synthesized as `{actor}/followers`; remote
/// implementations use different paths.
pub fn followers_addressed(group: &GroupContext, object: &Value) -> bool {
    let Some(followers) = &group.followers_url else {
        return false;
    };
    object_refs(object, "to").iter().any(|u| u == followers)
        || object_refs(object, "cc").iter().any(|u| u == followers)
}

/// Infer the restricted-audience anchor from author-signed object
/// addressing. The community collection alone means `community`, the
/// author's collection alone means `author`, and both mean the explicit
/// federated union (`combined`). Objects naming neither collection are
/// author-scoped: that is the conservative Mastodon-compatible reading
/// and never widens the community branch by accident.
pub fn infer_audience_scope(
    group: &GroupContext,
    object: &Value,
    author_actor_id: &str,
) -> &'static str {
    let author_followers = format!("{}/followers", author_actor_id.trim_end_matches('/'));
    let author_addressed = object_refs(object, "to")
        .iter()
        .chain(object_refs(object, "cc").iter())
        .any(|u| *u == author_followers);
    match (author_addressed, followers_addressed(group, object)) {
        (true, true) => "combined",
        (false, true) => "community",
        _ => "author",
    }
}

/// Load a stored group account as a [`GroupContext`] inside the
/// caller's transaction. Used by local post insertion/editing; inbound
/// detection uses the richer `ensure_group_account` path because it may
/// need a bounded remote fetch.
pub async fn group_context_for_id(
    conn: &mut PgConnection,
    group_account_id: i64,
) -> Result<Option<GroupContext>> {
    let row = sqlx::query(
        "SELECT id, actor_id, domain, actor_data FROM accounts \
         WHERE id=$1 AND actor_type='Group' AND deleted_at IS NULL AND suspended_at IS NULL",
    )
    .bind(group_account_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row
        .as_ref()
        .map(|row| group_context_from_row(row, "", false)))
}

/// Write or upgrade a status/group association inside the caller's
/// transaction. `audience` is the weakest claim; `announce` and
/// `local` are verified states and must never be downgraded by a later
/// audience redelivery. A conflicting different group keeps the first
/// association — statuses support one group row by design.
///
/// `preserve_followers_addressed` selects how the addressing bit
/// converges. Authoritative object writes (`Create`/`Update`, local
/// inserts) pass `false` so removing the group followers collection on
/// edit closes the private-community visibility gate again. Announce
/// bookkeeping passes `true`: an already-materialized object's embedded
/// copy is authoritative neither for taking the bit away nor for
/// restoring it, so the caller passes `followers_addressed = false`
/// there and a brand-new association starts closed; a fresh
/// author-signed ingest is what (re)opens it.
pub async fn write_status_group(
    conn: &mut PgConnection,
    status_id: i64,
    group: &GroupContext,
    source: &str,
    followers_addressed: bool,
    audience_scope: Option<&str>,
    preserve_followers_addressed: bool,
) -> Result<u64> {
    write_status_group_inner(
        conn,
        status_id,
        group,
        source,
        followers_addressed,
        audience_scope,
        preserve_followers_addressed,
        true,
    )
    .await
}

/// Upgrade an existing association without inserting one. Remote
/// Announces use this form for local-owned objects: a boost may upgrade
/// the author's own `audience` claim, but must not retarget a local
/// post that never claimed the community.
pub async fn upgrade_status_group(
    conn: &mut PgConnection,
    status_id: i64,
    group: &GroupContext,
    source: &str,
    followers_addressed: bool,
    audience_scope: Option<&str>,
    preserve_followers_addressed: bool,
) -> Result<u64> {
    write_status_group_inner(
        conn,
        status_id,
        group,
        source,
        followers_addressed,
        audience_scope,
        preserve_followers_addressed,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_status_group_inner(
    conn: &mut PgConnection,
    status_id: i64,
    group: &GroupContext,
    source: &str,
    followers_addressed: bool,
    audience_scope: Option<&str>,
    preserve_followers_addressed: bool,
    insert_missing: bool,
) -> Result<u64> {
    let result = if insert_missing {
        sqlx::query(
            "INSERT INTO status_groups (status_id, group_id, source, followers_addressed, audience_scope) \
             VALUES ($1,$2,$3,$4,$6) \
             ON CONFLICT (status_id) DO UPDATE SET \
                 source = CASE \
                     WHEN status_groups.group_id = EXCLUDED.group_id \
                          AND status_groups.source = 'audience' \
                          AND EXCLUDED.source IN ('announce','local') \
                     THEN EXCLUDED.source ELSE status_groups.source END, \
                 followers_addressed = CASE WHEN $5::bool \
                     THEN status_groups.followers_addressed \
                     ELSE EXCLUDED.followers_addressed END, \
                 audience_scope = CASE WHEN $5::bool \
                     THEN status_groups.audience_scope \
                     ELSE EXCLUDED.audience_scope END \
             WHERE status_groups.group_id = EXCLUDED.group_id",
        )
        .bind(status_id)
        .bind(group.group_account_id)
        .bind(source)
        .bind(followers_addressed)
        .bind(preserve_followers_addressed)
        .bind(audience_scope)
        .execute(&mut *conn)
        .await?
    } else {
        sqlx::query(
            "UPDATE status_groups SET \
                 source = CASE \
                     WHEN status_groups.source = 'audience' AND $3 IN ('announce','local') \
                     THEN $3 ELSE status_groups.source END, \
                 followers_addressed = CASE WHEN $5::bool \
                     THEN status_groups.followers_addressed \
                     ELSE $4 END, \
                 audience_scope = CASE WHEN $5::bool \
                     THEN status_groups.audience_scope \
                     ELSE $6 END \
             WHERE status_id=$1 AND group_id=$2",
        )
        .bind(status_id)
        .bind(group.group_account_id)
        .bind(source)
        .bind(followers_addressed)
        .bind(preserve_followers_addressed)
        .bind(audience_scope)
        .execute(&mut *conn)
        .await?
    };
    Ok(result.rows_affected())
}
