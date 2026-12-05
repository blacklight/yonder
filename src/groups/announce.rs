//! Trusted ingestion of group `Announce` activities.
//!
//! A group Announce is not an ordinary boost of whatever JSON happens
//! to be embedded in it. Content objects are trusted inline only when
//! the announcing group is same-origin with the announced object;
//! otherwise the object is refetched from its origin. Non-content
//! activities are even more strictly separated: they may update cached
//! interaction state or an existing object's lifecycle, but they never
//! produce boost rows and are never reattributed to the inner actor
//! without ownership checks. Cross-origin deletes require both a
//! verified association with the announcing group and explicit origin
//! proof (`410 Gone` or a canonical Tombstone); `404` and transport
//! failure are not evidence of deletion.

use serde_json::{json, Value};
use sqlx::Row;

use crate::{
    activitypub::{lookup, ApCore},
    posts::{self, remote::IngestOrigin},
    Result,
};

use super::context::{self, GroupContext};

/// The meaningful payload carried by an Announce.
#[derive(Debug)]
pub enum Announced {
    /// A content object (`Note`/`Page`/…), either embedded or behind a
    /// URI. `create` preserves the inner Create envelope when one was
    /// supplied.
    Content {
        object: Value,
        create: Option<Box<pubby_sdk::Activity>>,
    },
    /// A bare object URI — always resolved from the origin.
    Uri(String),
    /// A non-content activity. It is classified for specialized
    /// handling only; it is never passed wholesale through the content
    /// ingester.
    Interaction { kind: String, inner: Value },
    /// Nothing actionable.
    Ignored,
}

/// Suffix distinguishing the Mastodon/Pleroma compatibility twin
/// (`Announce{Page}`) from the primary Create-wrapping Announce.
pub(crate) const BARE_ID_SUFFIX: &str = "-bare";

/// The two variants of a local group's Announce are one logical
/// activity: boost identity, replay protection and Undo matching key on
/// the primary id, so either variant tombstones or revives the same
/// boost row.
pub(crate) fn canonical_announce_id(uri: &str) -> &str {
    uri.strip_suffix(BARE_ID_SUFFIX).unwrap_or(uri)
}

fn object_id(object: &Value) -> Option<String> {
    object
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn object_uri(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => m
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// Classify the announced object without trusting any of it yet.
pub fn classify(activity: &pubby_sdk::Activity) -> Announced {
    match &activity.object {
        Value::String(uri) if !uri.is_empty() => Announced::Uri(uri.clone()),
        Value::Object(_) => {
            let outer = &activity.object;
            let outer_type = outer.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if outer_type == "Create" {
                let create = pubby_sdk::Activity::from_json(outer);
                return match outer.get("object") {
                    Some(Value::String(uri)) if !uri.is_empty() => Announced::Uri(uri.clone()),
                    Some(object @ Value::Object(_)) => {
                        let object_type = object.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if posts::remote::NOTE_TYPES.contains(&object_type) {
                            Announced::Content {
                                object: object.clone(),
                                create: Some(Box::new(create)),
                            }
                        } else {
                            Announced::Ignored
                        }
                    }
                    _ => Announced::Ignored,
                };
            }
            if posts::remote::NOTE_TYPES.contains(&outer_type) {
                return Announced::Content {
                    object: outer.clone(),
                    create: None,
                };
            }
            match outer_type {
                "" => Announced::Ignored,
                kind => Announced::Interaction {
                    kind: kind.to_string(),
                    inner: outer.clone(),
                },
            }
        }
        _ => Announced::Ignored,
    }
}

fn create_for_object(object: &Value) -> Option<pubby_sdk::Activity> {
    let author = crate::search::resolve::attributed_to(object)?;
    Some(pubby_sdk::Activity {
        id: String::new(),
        activity_type: "Create".to_string(),
        actor: author,
        object: object.clone(),
        to: context::ref_urls(object.get("to")),
        cc: context::ref_urls(object.get("cc")),
        published: object.get("published").and_then(pubby_sdk::model::parse_dt),
        signature: None,
        audience: context::ref_urls(object.get("audience")),
    })
}

fn raw_create(object: &Value) -> Value {
    json!({
        "type": "Create",
        "object": object,
    })
}

fn ingestable_object(doc: &Value) -> bool {
    doc.get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| posts::remote::NOTE_TYPES.contains(&t))
}

async fn fetch_content_object(core: &ApCore, uri: &str) -> Result<Option<Value>> {
    let Some(domain) = crate::activitypub::moderation::actor_domain(uri) else {
        return Ok(None);
    };
    if crate::search::resolve::domain_suspended(&core.db, &domain).await? {
        return Ok(None);
    }
    match lookup::fetch_remote_object_detailed_core(core, uri, std::time::Duration::from_secs(4))
        .await?
    {
        lookup::RemoteFetch::Doc(fetched)
            if crate::search::resolve::same_origin(
                fetched
                    .doc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(uri),
                &fetched.url,
            ) && ingestable_object(&fetched.doc) =>
        {
            Ok(Some(fetched.doc))
        }
        _ => Ok(None),
    }
}

pub(crate) async fn reconcile_stored_announces(
    core: &ApCore,
    object_uri: &str,
    group: &GroupContext,
) -> Result<usize> {
    let raws: Vec<Value> = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE type='Announce' AND actor_id=$1 AND NOT local AND processed_at IS NOT NULL \
           AND (object->>'object'=$2 \
                OR object->'object'->>'id'=$2 \
                OR object->'object'->'object'->>'id'=$2) \
         ORDER BY id ASC LIMIT 32",
    )
    .bind(&group.group_actor_id)
    .bind(object_uri)
    .fetch_all(&core.db)
    .await?;

    let mut reconciled = 0;
    for raw in raws {
        let activity = pubby_sdk::Activity::from_json(&raw);
        if activity.actor != group.group_actor_id {
            continue;
        }
        let (target_uri, embedded_author) = match classify(&activity) {
            Announced::Uri(uri) => (uri, None),
            Announced::Content { object, .. } => {
                let author = crate::search::resolve::attributed_to(&object);
                match object_id(&object) {
                    Some(uri) => (uri, author),
                    None => continue,
                }
            }
            _ => continue,
        };
        if target_uri != object_uri {
            continue;
        }
        let Some(target) = posts::load_by_uri(&core.db, object_uri).await? else {
            continue;
        };
        if target.tombstone {
            continue;
        }
        let associated: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM status_groups WHERE status_id=$1 AND group_id=$2)",
        )
        .bind(target.id)
        .bind(group.group_account_id)
        .fetch_one(&core.db)
        .await?;
        if !associated {
            continue;
        }
        if let Some(embedded_author) = embedded_author {
            if owner_of(core, &target).await?.as_deref() != Some(embedded_author.as_str()) {
                continue;
            }
        }

        let mut tx = core.db.begin().await?;
        let written = if target.local {
            context::upgrade_status_group(&mut tx, target.id, group, "announce", false, None, true)
                .await?
        } else {
            context::write_status_group(&mut tx, target.id, group, "announce", false, None, true)
                .await?
        };
        tx.commit().await?;
        if !target.local && written == 0 {
            continue;
        }
        let followers_addressed: bool = sqlx::query_scalar(
            "SELECT followers_addressed FROM status_groups WHERE status_id=$1 AND group_id=$2",
        )
        .bind(target.id)
        .bind(group.group_account_id)
        .fetch_one(&core.db)
        .await?;
        let boost_visibility = infer_announce_visibility(&activity, group, &target.visibility);
        insert_boost(
            core,
            group,
            &target,
            &activity.id,
            followers_addressed,
            &boost_visibility,
            activity.published,
        )
        .await?;
        reconciled += 1;
    }
    Ok(reconciled)
}

/// Visibility of the group's boost row from the Announce addressing,
/// narrowed by the target's own visibility. `direct` is the narrowest
/// result; a public wrapper can never widen a followers-only object.
fn infer_announce_visibility(
    activity: &pubby_sdk::Activity,
    group: &GroupContext,
    target_visibility: &str,
) -> String {
    let public = pubby_sdk::AS_PUBLIC;
    let mut inferred = if activity.to.iter().any(|u| u == public) {
        "public"
    } else if activity.cc.iter().any(|u| u == public) {
        "unlisted"
    } else if group.followers_url.as_ref().is_some_and(|followers| {
        activity
            .to
            .iter()
            .chain(activity.cc.iter())
            .any(|u| u == followers)
    }) {
        "followers_only"
    } else {
        "direct"
    };
    let rank = |v: &str| match v {
        "public" => 0,
        "unlisted" => 1,
        "followers_only" | "private" => 2,
        _ => 3,
    };
    if rank(target_visibility) > rank(inferred) {
        inferred = target_visibility;
    }
    if inferred == "private" {
        "followers_only".to_string()
    } else {
        inferred.to_string()
    }
}

/// Insert the group's boost row for a materialized target. Idempotent
/// at both uniqueness levels: a live duplicate is a replay; a row with
/// the same canonical Announce id (either variant) that is already
/// tombstoned is a replayed pre-Undo activity and must not recreate
/// the boost. The row stores the canonical (primary) id so both
/// variants map to one boost identity.
pub(crate) async fn insert_boost(
    core: &ApCore,
    group: &GroupContext,
    target: &posts::StatusRow,
    announce_uri: &str,
    followers_addressed: bool,
    boost_visibility: &str,
    published: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<i64>> {
    let announce_uri = canonical_announce_id(announce_uri);
    if announce_uri.is_empty() {
        return Ok(None);
    }
    if let Some((existing, tombstoned)) =
        sqlx::query_as::<_, (i64, bool)>("SELECT id, tombstone FROM statuses WHERE uri=$1")
            .bind(announce_uri)
            .fetch_optional(&core.db)
            .await?
    {
        if tombstoned {
            return Ok(None);
        }
        return Ok(Some(existing));
    }
    let local_group: bool = sqlx::query_scalar("SELECT domain IS NULL FROM accounts WHERE id=$1")
        .bind(group.group_account_id)
        .fetch_optional(&core.db)
        .await?
        .unwrap_or(false);
    let mut tx = core.db.begin().await?;
    let boost_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, visibility, \
             local, reblog_of_id, uri, url, created_at) \
         VALUES (timestamp_id('statuses', LEAST(COALESCE($6, now()), now())), \
                 $1,'','','text/plain',$2,$3,$4,$5,'', \
                 LEAST(COALESCE($6, now()), now())) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(group.group_account_id)
    .bind(boost_visibility)
    .bind(local_group)
    .bind(target.id)
    .bind(announce_uri)
    .bind(published)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(boost_id) = boost_id {
        sqlx::query("UPDATE statuses SET reblogs_count = reblogs_count + 1 WHERE id=$1")
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
        let audience_scope: Option<String> = sqlx::query_scalar(
            "SELECT audience_scope FROM status_groups WHERE status_id=$1 AND group_id=$2",
        )
        .bind(target.id)
        .bind(group.group_account_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        context::write_status_group(
            &mut tx,
            boost_id,
            group,
            if local_group { "local" } else { "announce" },
            followers_addressed,
            audience_scope.as_deref(),
            false,
        )
        .await?;
    }
    tx.commit().await?;
    if let Some(boost_id) = boost_id {
        crate::search::index::enqueue_index(&core.dispatcher, &core.config, "status", boost_id)
            .await;
        crate::timelines::fanout::enqueue(&core.dispatcher, boost_id).await;
        if let Ok(Some(boost)) = posts::load(&core.db, boost_id).await {
            let ctx = crate::timelines::stream::post_ctx_for_core(core);
            crate::timelines::stream::publish_update(&ctx, &boost).await;
        }
        if target.local {
            let _ = crate::interactions::emit_notification_event_ext(
                &core.db,
                &core.dispatcher,
                "reblog",
                group.group_account_id,
                Some(target.id),
                None,
                target.account_id,
            )
            .await;
        }
    }
    Ok(boost_id)
}

async fn mark_counts_stale(core: &ApCore, uri: &str) -> Result<()> {
    sqlx::query(
        "UPDATE statuses SET remote_counts_stale=true, remote_counts_stale_at=now() \
         WHERE uri=$1 AND NOT local AND NOT tombstone",
    )
    .bind(uri)
    .execute(&core.db)
    .await?;
    Ok(())
}

fn interaction_target(inner: &Value) -> Option<String> {
    object_uri(inner.get("object"))
}

/// Cache-only extraction for an announced Undo. Unlike
/// [`undo_vote_parts`], this does not validate the embedded actor; it is
/// used only to stale remote count snapshots, never to mutate a local
/// vote edge.
fn undo_target(inner: &Value) -> Option<String> {
    let object = inner.get("object")?;
    match object {
        Value::String(s) => Some(s.clone()),
        Value::Object(m)
            if matches!(
                m.get("type").and_then(|v| v.as_str()),
                Some("Like" | "Dislike")
            ) =>
        {
            object_uri(m.get("object"))
        }
        _ => None,
    }
}

fn actor_of(inner: &Value) -> Option<String> {
    match inner.get("actor") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(m)) => m.get("id").and_then(|v| v.as_str()).map(str::to_string),
        _ => None,
    }
}

/// The embedded vote carried by a strict `Undo`. A bare activity URI is
/// not actionable here: without the embedded actor and target there is
/// nothing the announcing community can prove about the retraction.
fn undo_vote_parts(inner: &Value) -> Option<(String, String, String, Value)> {
    let undo_actor = actor_of(inner)?;
    let vote = match inner.get("object") {
        Some(vote @ Value::Object(_)) => vote.clone(),
        _ => return None,
    };
    let kind = vote.get("type").and_then(|v| v.as_str())?;
    if !matches!(kind, "Like" | "Dislike") {
        return None;
    }
    let voter = actor_of(&vote)?;
    if voter != undo_actor {
        return None;
    }
    let target = object_uri(vote.get("object"))?;
    Some((kind.to_string(), target, voter, vote))
}

/// A vote audience may be absent; when present it must name the
/// announcing community. Additional entries do not weaken the proof —
/// the community could simply omit them — but they do not count as a
/// mismatch either.
fn vote_audience_matches(inner: &Value, group: &GroupContext) -> bool {
    let audience = context::ref_urls(inner.get("audience"));
    audience.is_empty() || audience.iter().any(|url| url == &group.group_actor_id)
}

fn resolved_non_group_actor_data(actor_data: &Value) -> bool {
    crate::activitypub::storage::actor_type_from_document(actor_data)
        .is_some_and(|kind| kind != "Group")
}

async fn non_group_account(core: &ApCore, account_id: i64) -> Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM accounts WHERE id=$1 AND actor_type <> 'Group' \
         AND suspended_at IS NULL AND deleted_at IS NULL",
    )
    .bind(account_id)
    .fetch_optional(&core.db)
    .await
    .map_err(Into::into)
}

/// Resolve an announced voter with stronger evidence than the ordinary
/// direct-interaction path. A known document-backed non-group row is
/// enough; a bare remote stub is not, because its default `Person` type
/// may only be the schema placeholder. Unknown or unresolved actors get
/// one bounded synchronous probe, and only a fetched non-group actor
/// document is accepted. A failed probe drops this copy of the vote
/// rather than trusting the asserted actor type. Self-origin voters are
/// rejected outright: a genuine local vote is already authoritative
/// locally, so accepting its unsigned echo would only let a community
/// forge a local user's action.
async fn announced_voter_account(core: &ApCore, actor_url: &str) -> Result<Option<i64>> {
    if crate::search::resolve::same_origin(actor_url, &core.base_url) {
        return Ok(None);
    }

    let Some(domain) = crate::activitypub::moderation::actor_domain(actor_url) else {
        return Ok(None);
    };
    if crate::search::resolve::domain_suspended(&core.db, &domain).await? {
        return Ok(None);
    }

    if let Some(row) = sqlx::query(
        "SELECT id, actor_type, actor_data, suspended_at, deleted_at FROM accounts WHERE actor_id=$1",
    )
    .bind(actor_url)
    .fetch_optional(&core.db)
    .await?
    {
        if row
            .get::<Option<chrono::DateTime<chrono::Utc>>, _>("suspended_at")
            .is_some()
            || row
                .get::<Option<chrono::DateTime<chrono::Utc>>, _>("deleted_at")
                .is_some()
            || row.get::<String, _>("actor_type") == "Group"
        {
            return Ok(None);
        }
        let actor_data: Value = row.get("actor_data");
        if resolved_non_group_actor_data(&actor_data) {
            return Ok(Some(row.get("id")));
        }
    }

    if let lookup::RemoteFetch::Doc(fetched) = lookup::fetch_remote_object_detailed_core(
        core,
        actor_url,
        std::time::Duration::from_secs(4),
    )
    .await?
    {
        let claimed_id = fetched
            .doc
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or(actor_url);
        let same_origin = crate::search::resolve::same_origin(claimed_id, &fetched.url)
            || crate::search::resolve::same_origin(claimed_id, actor_url);
        let actor_type = crate::activitypub::storage::actor_type_from_document(&fetched.doc);
        if same_origin && actor_type.is_some_and(|kind| kind != "Group") {
            if let Some(id) = crate::activitypub::storage::upsert_remote_actor_row(
                &core.db,
                &core.config,
                claimed_id,
                &fetched.doc,
                &core.dispatcher,
            )
            .await?
            {
                return non_group_account(core, id).await;
            }
        } else if actor_type == Some("Group") {
            return Ok(None);
        }
    }

    // Preserve the ordinary asynchronous enrichment path for a future
    // direct activity, but do not count this unproven vote.
    let _ = lookup::upsert_remote_stub(&core.db, &core.dispatcher, &core.config, actor_url).await;
    Ok(None)
}

/// Validate the strict trust gate for a group-redistributed vote on a
/// local object. The announcing community must be the verified vote
/// owner already associated with the target; the voter must resolve to
/// usable non-group evidence; and ordinary author blocks still apply.
async fn announced_vote_context(
    core: &ApCore,
    group: &GroupContext,
    target_uri: &str,
    voter_url: &str,
) -> Result<Option<(posts::StatusRow, i64, crate::interactions::vote::VoteGroup)>> {
    let Some(target) = posts::load_by_uri(&core.db, target_uri).await? else {
        return Ok(None);
    };
    if !target.local || target.tombstone {
        return Ok(None);
    }
    let Some(owner) = crate::interactions::vote::vote_group(&core.db, &target).await? else {
        return Ok(None);
    };
    if owner.account_id != group.group_account_id || voter_url == group.group_actor_id {
        return Ok(None);
    }
    let Some(voter) = announced_voter_account(core, voter_url).await? else {
        return Ok(None);
    };
    if crate::interactions::is_blocked(&core.db, target.account_id, voter).await? {
        return Ok(None);
    }
    Ok(Some((target, voter, owner)))
}

async fn owner_of(core: &ApCore, status: &posts::StatusRow) -> Result<Option<String>> {
    sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
        .bind(status.account_id)
        .fetch_optional(&core.db)
        .await
        .map_err(Into::into)
}

fn valid_tombstone(document: &Value, uri: &str, fetched_url: &str) -> bool {
    crate::search::resolve::same_origin(fetched_url, uri)
        && document
            .get("type")
            .and_then(|v| v.as_str())
            .is_some_and(|kind| kind == "Tombstone")
        && object_id(document).as_deref() == Some(uri)
}

fn synthetic_activity(kind: &str, actor: &str, object: Value) -> (pubby_sdk::Activity, Value) {
    let activity = pubby_sdk::Activity {
        id: String::new(),
        activity_type: kind.to_string(),
        actor: actor.to_string(),
        object: object.clone(),
        to: Vec::new(),
        cc: Vec::new(),
        published: None,
        signature: None,
        audience: Vec::new(),
    };
    (
        activity,
        json!({"type": kind, "actor": actor, "object": object}),
    )
}

/// Apply the non-content part of a group Announce. Votes on remote
/// objects still only stale the cached origin counters, while votes on a
/// local object are applied only under the strict announced-vote trust
/// gate. Update/Delete are accepted solely when the inner actor already
/// owns the stored object, and cross-origin claims must be proven by an
/// origin fetch.
async fn ingest_interaction(
    core: &ApCore,
    announcer: &str,
    group: &GroupContext,
    kind: &str,
    inner: &Value,
) -> Result<()> {
    match kind {
        "Like" | "Dislike" => {
            if let Some(target_uri) = interaction_target(inner) {
                let voter = actor_of(inner);
                let applied = if vote_audience_matches(inner, group) {
                    match voter.as_deref() {
                        Some(voter) => {
                            match announced_vote_context(core, group, &target_uri, voter).await? {
                                Some((target, voter, owner)) => {
                                    if kind == "Like" {
                                        let inserted =
                                            crate::interactions::vote::apply_inbound_like(
                                                &core.db, voter, &target,
                                            )
                                            .await?;
                                        if inserted {
                                            crate::interactions::emit_notification_event(
                                                &core.db,
                                                &core.dispatcher,
                                                "favourite",
                                                voter,
                                                Some(target.id),
                                                target.account_id,
                                            )
                                            .await;
                                        }
                                    } else {
                                        let mut allowed = true;
                                        if owner.local {
                                            let subscribed =
                                                crate::interactions::vote::account_follows_group(
                                                    &core.db,
                                                    voter,
                                                    owner.account_id,
                                                )
                                                .await?;
                                            allowed = crate::interactions::vote::inbound_remote_downvote_allowed(
                                                &owner.policy,
                                                subscribed,
                                            );
                                        }
                                        if allowed {
                                            crate::interactions::vote::apply_inbound_dislike(
                                                &core.db, voter, &target,
                                            )
                                            .await?;
                                        }
                                    }
                                    true
                                }
                                None => false,
                            }
                        }
                        None => false,
                    }
                } else {
                    false
                };
                if !applied {
                    mark_counts_stale(core, &target_uri).await?;
                }
            }
        }
        "Undo" => {
            if let Some((vote_kind, target_uri, voter, vote)) = undo_vote_parts(inner) {
                let applied =
                    if vote_audience_matches(inner, group) && vote_audience_matches(&vote, group) {
                        match announced_vote_context(core, group, &target_uri, &voter).await? {
                            Some((target, voter, _)) => {
                                if vote_kind == "Like" {
                                    crate::interactions::vote::apply_inbound_undo_like(
                                        &core.db, voter, &target,
                                    )
                                    .await?;
                                } else {
                                    crate::interactions::vote::apply_inbound_undo_dislike(
                                        &core.db, voter, &target,
                                    )
                                    .await?;
                                }
                                true
                            }
                            None => false,
                        }
                    } else {
                        false
                    };
                if !applied {
                    mark_counts_stale(core, &target_uri).await?;
                }
            } else if let Some(target) = undo_target(inner) {
                mark_counts_stale(core, &target).await?;
            }
        }
        "Update" => {
            let Some(actor) = actor_of(inner) else {
                return Ok(());
            };
            let object = inner.get("object").cloned().unwrap_or(Value::Null);
            let Some(uri) = object_uri(Some(&object)) else {
                return Ok(());
            };
            let Some(existing) = posts::load_by_uri(&core.db, &uri).await? else {
                return Ok(());
            };
            if existing.tombstone {
                // Deletion is sticky: a group Announce naming a
                // tombstoned object must exit before any fetch or
                // upsert, ownership claim or not.
                return Ok(());
            }
            let Some(owner) = owner_of(core, &existing).await? else {
                return Ok(());
            };
            if actor != owner {
                return Ok(());
            }
            let trusted = crate::search::resolve::same_origin(&uri, announcer);
            let document = if trusted {
                object
            } else {
                match fetch_content_object(core, &uri).await? {
                    Some(doc) => doc,
                    None => return Ok(()),
                }
            };
            if crate::search::resolve::attributed_to(&document).as_deref() == Some(owner.as_str()) {
                let (activity, raw) = synthetic_activity("Update", &owner, document);
                posts::remote::handle_as(core, &activity, &raw, IngestOrigin::Announce).await;
            }
        }
        "Delete" => {
            let Some(actor) = actor_of(inner) else {
                return Ok(());
            };
            let Some(uri) = object_uri(inner.get("object")) else {
                return Ok(());
            };
            let Some(existing) = posts::load_by_uri(&core.db, &uri).await? else {
                return Ok(());
            };
            let Some(owner) = owner_of(core, &existing).await? else {
                return Ok(());
            };
            if actor != owner {
                return Ok(());
            }
            let same_origin = crate::search::resolve::same_origin(&uri, announcer);
            if !same_origin {
                // Deletion is destructive, so redistribution alone is not
                // enough: the announcing group must already be verified
                // against this object. Without that link any Group actor
                // could tombstone arbitrary cached posts.
                let associated: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM status_groups \
                     WHERE status_id=$1 AND group_id=$2 AND source IN ('local','announce'))",
                )
                .bind(existing.id)
                .bind(group.group_account_id)
                .fetch_one(&core.db)
                .await?;
                if !associated {
                    return Ok(());
                }
                // Only an explicit 410 or a canonical Tombstone document
                // proves deletion. A 404 may mean the object is simply
                // not visible to this instance, and transport failures
                // prove nothing at all.
                match lookup::fetch_remote_object_detailed_core(
                    core,
                    &uri,
                    std::time::Duration::from_secs(4),
                )
                .await?
                {
                    lookup::RemoteFetch::Deleted { ref final_url }
                        if crate::search::resolve::same_origin(final_url, &uri) => {}
                    lookup::RemoteFetch::Doc(fetched)
                        if valid_tombstone(&fetched.doc, &uri, &fetched.url) => {}
                    _ => return Ok(()),
                }
            }
            let (activity, raw) = synthetic_activity("Delete", &owner, json!(uri));
            posts::remote::handle_as(core, &activity, &raw, IngestOrigin::Announce).await;
        }
        _ => {}
    }
    Ok(())
}

/// Ingest a verified-signature group Announce. Returns `true` when the
/// activity was recognized as a group Announce — including payloads
/// that were untrusted, unavailable or dropped: once the announcer is
/// established as a Group the activity is ours to handle, and it must
/// never fall through to the generic boost path (a public boost of a
/// post the group never verified). `false` means no group context
/// could be established and the generic Announce handler may consider
/// it.
pub async fn ingest_announce(core: &ApCore, activity: &pubby_sdk::Activity) -> Result<bool> {
    let announced = classify(activity);

    // A verified group association can only come from the announcing
    // Group itself. Check that cheap fact before dereferencing the
    // announced object: ordinary Person boosts of unknown objects must
    // not trigger a signed fetch inside the inbox hook. Unknown or
    // unenriched actors still get the bounded actor probe here, which
    // the ordinary boost path would need for bookkeeping anyway.
    let Some(announcer_group) = context::ensure_group_account(core, &activity.actor).await? else {
        return Ok(false);
    };

    // Resolve the payload before trusting the group link. Embedded
    // content is authoritative only when object and announcer share an
    // origin; otherwise the embedded bytes are discarded and the id is
    // refetched. A failed refetch materializes nothing and writes no
    // boost.
    let mut already_materialized = false;
    let (object, create) = match announced {
        Announced::Uri(uri) => {
            if let Some(existing) = posts::load_by_uri(&core.db, &uri).await? {
                if existing.tombstone {
                    // Deletion is sticky: a group Announce must neither
                    // refetch nor re-materialize a tombstoned object.
                    return Ok(true);
                }
                // A bare URI carries no embedded bytes to distrust. When
                // the object is already materialized, its stored owner
                // is the verified attribution and the Announce only adds
                // group bookkeeping/boosting — no refetch is needed.
                let owner = owner_of(core, &existing).await?;
                if let Some(owner) = owner {
                    // The stored association is evidence carried forward
                    // from the object's original addressing. A bare-URI
                    // redelivery has no embedded copy to inspect, so use
                    // it rather than trusting whatever the boost claims.
                    // Do not copy the wrapper's `to`/`cc` into the object:
                    // the redistribution envelope is not evidence that the
                    // author addressed the group's followers collection.
                    let audiences: Vec<String> = sqlx::query_scalar(
                        "SELECT a.actor_id FROM status_groups sg \
                         JOIN accounts a ON a.id=sg.group_id WHERE sg.status_id=$1",
                    )
                    .bind(existing.id)
                    .fetch_all(&core.db)
                    .await?;
                    already_materialized = true;
                    (
                        json!({
                            "id": uri,
                            "type": existing.object_type.as_deref().unwrap_or("Note"),
                            "attributedTo": owner,
                            "audience": audiences,
                        }),
                        None,
                    )
                } else {
                    return Ok(true);
                }
            } else {
                match fetch_content_object(core, &uri).await? {
                    Some(doc) => (doc, None),
                    // The group Announce was handled even though the
                    // object could not be verified: nothing materializes
                    // and the generic boost path must not run for it.
                    None => return Ok(true),
                }
            }
        }
        Announced::Interaction {
            ref kind,
            ref inner,
        } => {
            ingest_interaction(core, &activity.actor, &announcer_group, kind, inner).await?;
            return Ok(true);
        }
        Announced::Ignored => {
            // An unrecognized payload is dropped for a Group — the
            // generic path must not treat the wrapper as an ordinary
            // boost. Non-group announcers already returned above.
            return Ok(true);
        }
        Announced::Content { object, create } => {
            let Some(uri) = object_id(&object) else {
                return Ok(true);
            };
            if posts::load_by_uri(&core.db, &uri)
                .await?
                .is_some_and(|existing| existing.tombstone)
            {
                // Deletion is sticky here too: neither the embedded
                // same-origin copy nor a refetched one may rewrite a
                // tombstoned row.
                return Ok(true);
            }
            let same_origin = crate::search::resolve::same_origin(&uri, &activity.actor);
            if same_origin {
                (object, create)
            } else {
                let existing_matches = match posts::load_by_uri(&core.db, &uri).await? {
                    Some(existing) if !existing.tombstone => {
                        owner_of(core, &existing).await?.as_deref()
                            == crate::search::resolve::attributed_to(&object).as_deref()
                    }
                    _ => false,
                };
                if existing_matches {
                    // The object is already materialized and its ownership is
                    // verified, so the Announce adds only group bookkeeping and
                    // a boost. Re-ingesting the embedded cross-origin copy would
                    // let the group rewrite fields it is not authoritative for.
                    already_materialized = true;
                    (object, create)
                } else {
                    match fetch_content_object(core, &uri).await? {
                        // The embedded Create envelope is part of the
                        // untrusted payload too: once the object itself
                        // is refetched, reconstruct addressing from that
                        // document instead of preserving the announcer's
                        // copy of the envelope.
                        Some(doc) => (doc, None),
                        // Handled-but-unverified, as above: no boost
                        // fallthrough for a group Announce.
                        None => return Ok(true),
                    }
                }
            }
        }
    };

    let Some(detected_group) = context::detect(core, activity, &object).await? else {
        // The announcer is a verified Group, so this was a group
        // Announce whose payload names no community we can record —
        // handled (dropped), not an ordinary boost.
        return Ok(true);
    };
    // Detection deliberately prizes the first `audience` group for an
    // ordinary author Create. For a group Announce, though, the verified
    // outer signer is the one whose approval this activity proves. If the
    // object names several communities and another one happens to appear
    // first, select the announcer whenever it is present in the object's
    // own audience/addressing; otherwise this is not a group Announce we
    // may record as `source='announce'`.
    let group = if !detected_group.via_announce
        && context::object_addresses_actor(&object, &activity.actor)
    {
        let mut announcer_group = announcer_group;
        announcer_group.via_announce = true;
        announcer_group
    } else {
        detected_group
    };
    if !group.via_announce {
        // The object names another community without addressing the
        // announcer: no `source='announce'` record, and no generic
        // boost either — the announcer is still a Group.
        return Ok(true);
    }
    let Some(author) = crate::search::resolve::attributed_to(&object) else {
        return Ok(true);
    };
    // A remote group must never cause a local author identity to be
    // materialized or rewritten. An already-materialized local object
    // is different: its stored ownership has already been verified, so
    // the Announce may add group bookkeeping and the group's boost
    // without re-ingesting the embedded copy. This is the ordinary
    // round trip for a local post federated into a remote community.
    if !group.local
        && crate::search::resolve::same_origin(&author, &core.base_url)
        && !already_materialized
    {
        tracing::warn!(actor=%activity.actor, author=%author, "group Announce local-author impersonation dropped");
        return Ok(true);
    }
    // Even after the embedded/refetched trust decision, the canonical
    // object and its author must share an origin. Without this a group
    // could point at an object id on one host while attributing it to a
    // same-named actor on another.
    let Some(object_uri) = object_id(&object) else {
        return Ok(true);
    };
    if !crate::search::resolve::same_origin(&object_uri, &author) {
        tracing::warn!(actor=%activity.actor, object=%object_uri, author=%author, "group Announce cross-origin attribution dropped");
        return Ok(true);
    }
    // Moderation applies to the inner author as well as the signer:
    // an unblocked group must not launder content from a suspended
    // domain or a locally suspended account.
    if let Some(domain) = crate::activitypub::moderation::actor_domain(&author) {
        if crate::search::resolve::domain_suspended(&core.db, &domain).await? {
            return Ok(true);
        }
    }
    let author_suspended: bool = sqlx::query_scalar(
        "SELECT COALESCE((SELECT suspended_at IS NOT NULL FROM accounts WHERE actor_id=$1), false)",
    )
    .bind(&author)
    .fetch_one(&core.db)
    .await?;
    if author_suspended {
        return Ok(true);
    }

    // The upsert intentionally allows a real author to claim an empty
    // import stub, but it must never move a canonical URI away from an
    // already-verified different owner. That check has to happen here,
    // before the `ON CONFLICT (uri)` write; a same-origin Announce is
    // trusted as the origin's copy, not as permission to reassign the
    // object to another account.
    if let Some(existing) = posts::load_by_uri(&core.db, &object_uri).await? {
        let import_stub = existing.content.is_empty() && existing.object_type.is_none();
        if !import_stub {
            let Some(owner) = owner_of(core, &existing).await? else {
                return Ok(true);
            };
            if owner != author {
                tracing::warn!(
                    actor = %activity.actor,
                    uri = %object_uri,
                    owner = %owner,
                    claimed = %author,
                    "spoofed group announce ownership overwrite dropped"
                );
                return Ok(true);
            }
        }
    }

    // §9.3: on an already-materialized object the embedded copy is the
    // announcing group's, not the author's, so its `to`/`cc` are not
    // evidence that the author addressed the group's followers
    // collection. An existing association keeps its bit under
    // `preserve_followers_addressed`; a brand-new association starts
    // closed and only a fresh author-signed ingest reopens it.
    let followers_addressed = if already_materialized {
        false
    } else {
        context::followers_addressed(&group, &object)
    };
    let (mut activity_for_ingest, raw) = match create {
        Some(inner_create) => {
            let mut inner_create = *inner_create;
            inner_create.object = object.clone();
            (
                inner_create,
                json!({"type":"Create", "object": object.clone()}),
            )
        }
        None => match create_for_object(&object) {
            Some(activity) => (activity, raw_create(&object)),
            None => return Ok(true),
        },
    };
    // The ingester's ownership gate requires actor == attributedTo.
    // Preserve the inner Create's addressing, but never its actor claim.
    activity_for_ingest.actor = author.clone();
    activity_for_ingest.object = object.clone();
    if !already_materialized {
        // The bytes were vetted/refetched by the group trust pipeline,
        // but they were not delivered by the author. Redistribution is
        // not proof of author-directed mentions, so mention fan-out
        // stays closed; the Announce origin still counts as delivery
        // for explicit thread subscriptions.
        posts::remote::handle_as_with_group_hint(
            core,
            &activity_for_ingest,
            &raw,
            IngestOrigin::Announce,
            Some(&group),
        )
        .await;
    }

    let Some(uri) = object_id(&object) else {
        return Ok(true);
    };
    let Some(target) = posts::load_by_uri(&core.db, &uri).await? else {
        return Ok(true);
    };
    if target.tombstone {
        return Ok(true);
    }
    let audience_scope = matches!(target.visibility.as_str(), "followers_only" | "private")
        .then(|| context::infer_audience_scope(&group, &object, &author));
    let mut tx = core.db.begin().await?;
    let written = if target.local {
        // A remote community may upgrade the author's pre-existing
        // audience claim, but boosting alone must not attach a local
        // post to a community the author never targeted.
        context::upgrade_status_group(
            &mut tx,
            target.id,
            &group,
            "announce",
            followers_addressed,
            audience_scope,
            true,
        )
        .await?
    } else {
        context::write_status_group(
            &mut tx,
            target.id,
            &group,
            "announce",
            followers_addressed,
            audience_scope,
            true,
        )
        .await?
    };
    tx.commit().await?;
    if !target.local && written == 0 {
        // Matches local-group admission: a post already associated with
        // a different community must not be amplified under contradictory
        // group evidence. Local targets are different by design — the
        // boost itself is still a valid re-share even when it cannot
        // retarget the author's post.
        return Ok(true);
    }
    let boost_visibility = infer_announce_visibility(activity, &group, &target.visibility);
    let _ = insert_boost(
        core,
        &group,
        &target,
        &activity.id,
        followers_addressed,
        &boost_visibility,
        activity.published,
    )
    .await?;
    Ok(true)
}

struct BuiltGroupAnnounce {
    username: String,
    activity: Value,
    /// Mastodon/Pleroma compatibility twin: the same Announce with the
    /// bare content object instead of the wrapped Create, under a
    /// distinct activity id.
    compat_activity: Option<Value>,
    announce_id: String,
    group: GroupContext,
    followers_addressed: bool,
}

/// Lemmy-shaped `to`/`cc` for a group Announce at the target visibility.
fn group_announce_addressing(
    visibility: &str,
    actor_id: &str,
    followers: &str,
) -> (Vec<String>, Vec<String>) {
    let public = pubby_sdk::AS_PUBLIC.to_string();
    match visibility {
        "public" => (
            vec![actor_id.to_string(), public],
            vec![followers.to_string()],
        ),
        "unlisted" => (vec![followers.to_string()], vec![public]),
        "direct" => (vec![actor_id.to_string()], Vec::new()),
        _ => (
            vec![actor_id.to_string(), followers.to_string()],
            Vec::new(),
        ),
    }
}

/// Build the local group's Announce for an accepted post. The activity
/// construction is shared by the normal outbound publisher and the
/// core-only inbound hook so both paths emit byte-identical addressing.
/// Like Lemmy, two variants are produced: the primary Announce wraps the
/// author's Create, and a compatibility twin carries the bare content
/// object so Mastodon-family servers that resolve `Announce.object` by
/// id can dereference the post directly.
async fn build_group_announce(
    core: &ApCore,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_create: Value,
) -> Result<Option<BuiltGroupAnnounce>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT username, actor_id FROM accounts \
         WHERE id=$1 AND actor_type='Group' AND domain IS NULL AND deleted_at IS NULL",
    )
    .bind(group_account_id)
    .fetch_optional(&core.db)
    .await?;
    let Some((username, actor_id)) = row else {
        return Ok(None);
    };
    if target.uri.is_none() {
        return Ok(None);
    }
    // An author-scoped restricted post deliberately does not fan out
    // through the community. It is still admitted/targeted, but the
    // group neither publishes an Announce nor materializes a boost row
    // that group followers could receive. Legacy NULL scopes retain the
    // pre-existing community redistribution behavior.
    let author_scoped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups \
         WHERE status_id=$1 AND group_id=$2 AND audience_scope='author')",
    )
    .bind(target.id)
    .bind(group_account_id)
    .fetch_one(&core.db)
    .await?;
    if author_scoped
        && matches!(
            target.visibility.as_str(),
            "followers_only" | "private" | "local"
        )
    {
        return Ok(None);
    }
    let followers = context::local_group_followers_url(&actor_id);
    let (to, cc) = group_announce_addressing(&target.visibility, &actor_id, &followers);
    let announce_id = format!(
        "{}/activities/announce/{}",
        actor_id.trim_end_matches('/'),
        target.id
    );
    let published = pubby_sdk::model::dt_to_iso(&chrono::Utc::now());
    let activity = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": announce_id,
        "type": "Announce",
        "actor": actor_id,
        "to": to,
        "cc": cc,
        "object": inner_create,
        "published": published,
    });
    // The twin needs a dereferenceable content object; a bare-URI inner
    // object would make it the Friendica form, which local builds never
    // produce, so it is skipped instead of guessed at.
    let compat_activity = inner_create
        .get("object")
        .and_then(|o| o.as_object())
        .map(|object| {
            json!({
                "@context": "https://www.w3.org/ns/activitystreams",
                "id": format!("{announce_id}{BARE_ID_SUFFIX}"),
                "type": "Announce",
                "actor": actor_id,
                "to": to,
                "cc": cc,
                "object": object,
                "published": published,
            })
        });
    let group = GroupContext {
        group_account_id,
        group_actor_id: actor_id.clone(),
        via_announce: true,
        followers_url: Some(followers),
        local: true,
    };
    // Visibility alone is not evidence that the author's object named
    // the community followers collection. Derive the bit from the
    // verified inner object so the boost row carries the same access
    // evidence as the target.
    let followers_addressed = activity
        .get("object")
        .and_then(|create| create.get("object"))
        .map(|object| context::followers_addressed(&group, object))
        .unwrap_or(false);
    Ok(Some(BuiltGroupAnnounce {
        username,
        activity,
        compat_activity,
        announce_id,
        group,
        followers_addressed,
    }))
}

async fn insert_built_group_boost(
    core: &ApCore,
    built: &BuiltGroupAnnounce,
    target: &posts::StatusRow,
) -> Result<Option<i64>> {
    insert_boost(
        core,
        &built.group,
        target,
        &built.announce_id,
        built.followers_addressed,
        &target.visibility,
        Some(chrono::Utc::now()),
    )
    .await
}

/// Publish a local group's Announce for an accepted group post using
/// only [`ApCore`]. `inner_create` must already be trusted: the direct
/// author-signed Create for inbound posts, or the Create built by the
/// local author for outbound posts. The Announce shape follows Lemmy's
/// visibility addressing and is sent twice — once wrapping the Create
/// and once with the bare content object for Mastodon/Pleroma
/// compatibility; delivery is durable through the same ledger
/// `delivery::publish` uses.
pub async fn publish_group_announce_core(
    core: &ApCore,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_create: Value,
) -> Result<Option<i64>> {
    let Some(built) = build_group_announce(core, group_account_id, target, inner_create).await?
    else {
        return Ok(None);
    };
    let boost_id = insert_built_group_boost(core, &built, target).await?;
    // Store the boost row even when it already existed; delivery ledger
    // rows dedupe per inbox, while a first publish interrupted before
    // enqueueing still gets repaired by a redelivery/retry.
    if target.visibility != "local" {
        let recipients = super::federation::remote_follower_inboxes(core, group_account_id).await?;
        super::federation::store_and_deliver(core, &built.activity, &recipients).await?;
        if let Some(compat) = &built.compat_activity {
            super::federation::store_and_deliver(core, compat, &recipients).await?;
        }
    }
    Ok(boost_id)
}

/// Outbound variant using the normal pubby publisher. Besides storing
/// the activity and ledger rows, it invalidates the group outbox cache
/// and performs the standard follower/recipient collection. The boost
/// row is written first so a publish failure never loses the local
/// amplification evidence.
pub async fn publish_group_announce(
    ctx: &crate::activitypub::ApContext,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_create: Value,
) -> Result<Option<i64>> {
    let core = &ctx.core;
    let Some(built) = build_group_announce(core, group_account_id, target, inner_create).await?
    else {
        return Ok(None);
    };
    let boost_id = insert_built_group_boost(core, &built, target).await?;
    if target.visibility != "local" {
        crate::activitypub::delivery::publish(ctx, &built.username, &built.activity).await?;
        if let Some(compat) = &built.compat_activity {
            crate::activitypub::delivery::publish(ctx, &built.username, compat).await?;
        }
    }
    Ok(boost_id)
}

struct BuiltLifecycleAnnounce {
    username: String,
    activity: Value,
}

/// Build a non-Create group lifecycle Announce (`Update`/`Delete`).
/// Unlike the Create path this writes no new boost row; it exists so
/// group followers learn the lifecycle change from the community actor
/// they follow.
async fn build_group_lifecycle_announce(
    core: &ApCore,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_activity: Value,
    kind: &str,
) -> Result<Option<BuiltLifecycleAnnounce>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT username, actor_id FROM accounts \
         WHERE id=$1 AND actor_type='Group' AND domain IS NULL AND deleted_at IS NULL",
    )
    .bind(group_account_id)
    .fetch_optional(&core.db)
    .await?;
    let Some((username, actor_id)) = row else {
        return Ok(None);
    };
    let author_scoped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM status_groups \
         WHERE status_id=$1 AND group_id=$2 AND audience_scope='author')",
    )
    .bind(target.id)
    .bind(group_account_id)
    .fetch_one(&core.db)
    .await?;
    if author_scoped
        && matches!(
            target.visibility.as_str(),
            "followers_only" | "private" | "local"
        )
    {
        return Ok(None);
    }
    let followers = context::local_group_followers_url(&actor_id);
    let (to, cc) = group_announce_addressing(&target.visibility, &actor_id, &followers);
    let now = chrono::Utc::now();
    let activity = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!(
            "{}/activities/announce-{}/{}/{}",
            actor_id.trim_end_matches('/'),
            kind.to_ascii_lowercase(),
            target.id,
            now.timestamp_millis()
        ),
        "type": "Announce",
        "actor": actor_id,
        "to": to,
        "cc": cc,
        "object": inner_activity,
        "published": pubby_sdk::model::dt_to_iso(&now),
    });
    Ok(Some(BuiltLifecycleAnnounce { username, activity }))
}

async fn insert_lifecycle_boost_if_needed(
    core: &ApCore,
    group_account_id: i64,
    target: &posts::StatusRow,
    built: &BuiltLifecycleAnnounce,
    kind: &str,
) -> Result<()> {
    if kind != "Update" {
        return Ok(());
    }
    let row = sqlx::query(
        "SELECT sg.followers_addressed, sg.audience_scope FROM status_groups sg
         WHERE sg.status_id=$1 AND sg.group_id=$2",
    )
    .bind(target.id)
    .bind(group_account_id)
    .fetch_optional(&core.db)
    .await?;
    let Some(row) = row else { return Ok(()) };
    use sqlx::Row;
    let scope: Option<String> = row.get("audience_scope");
    let followers_addressed: bool = row.get("followers_addressed");
    if matches!(target.visibility.as_str(), "followers_only" | "private")
        && (!followers_addressed || scope.as_deref() == Some("author"))
    {
        return Ok(());
    }
    if target.visibility == "local" && scope.as_deref() == Some("author") {
        return Ok(());
    }
    let Some(announce_id) = built.activity.get("id").and_then(|v| v.as_str()) else {
        return Ok(());
    };
    insert_boost(
        core,
        &GroupContext {
            group_account_id,
            group_actor_id: built.activity["actor"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            via_announce: true,
            followers_url: None,
            local: true,
        },
        target,
        announce_id,
        row.get("followers_addressed"),
        &target.visibility,
        Some(chrono::Utc::now()),
    )
    .await?;
    Ok(())
}

/// Core-only lifecycle publisher used when no multi-actor handler is
/// available. It uses the same durable activity/ledger primitives as
/// `delivery::publish`.
pub async fn publish_group_lifecycle_announce_core(
    core: &ApCore,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_activity: Value,
    kind: &str,
) -> Result<()> {
    let Some(built) =
        build_group_lifecycle_announce(core, group_account_id, target, inner_activity, kind)
            .await?
    else {
        return Ok(());
    };
    insert_lifecycle_boost_if_needed(core, group_account_id, target, &built, kind).await?;
    if target.visibility == "local" {
        return Ok(());
    }
    let recipients = super::federation::remote_follower_inboxes(core, group_account_id).await?;
    super::federation::store_and_deliver(core, &built.activity, &recipients).await
}

/// Outbound lifecycle publisher using the normal pubby path, including
/// follower/recipient collection and outbox-cache invalidation.
pub async fn publish_group_lifecycle_announce(
    ctx: &crate::activitypub::ApContext,
    group_account_id: i64,
    target: &posts::StatusRow,
    inner_activity: Value,
    kind: &str,
) -> Result<()> {
    let core = &ctx.core;
    let Some(built) =
        build_group_lifecycle_announce(core, group_account_id, target, inner_activity, kind)
            .await?
    else {
        return Ok(());
    };
    insert_lifecycle_boost_if_needed(core, group_account_id, target, &built, kind).await?;
    if target.visibility == "local" {
        return Ok(());
    }
    crate::activitypub::delivery::publish(ctx, &built.username, &built.activity).await?;
    Ok(())
}

/// Tombstone every group-owned boost of `target` after the target's
/// authoritative delete. The original post is already gone; removing the
/// amplification keeps forum/home rows from pointing at a tombstone
/// through a group. Ordinary user boosts are deliberately unaffected:
/// their missing-target state is explicit API/rendering state.
pub async fn tombstone_group_boosts_for_target(
    ctx: &posts::PostContext,
    target_status_id: i64,
) -> Result<usize> {
    let boost_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT b.id FROM statuses b JOIN accounts a ON a.id=b.account_id \
         WHERE b.reblog_of_id=$1 AND NOT b.tombstone AND a.actor_type='Group' \
         ORDER BY b.id",
    )
    .bind(target_status_id)
    .fetch_all(&ctx.db)
    .await?;
    if boost_ids.is_empty() {
        return Ok(0);
    }

    let mut boosts = Vec::new();
    for id in boost_ids {
        if let Some(boost) = posts::load_any(&ctx.db, id).await? {
            boosts.push(boost);
        }
    }
    let mut tx = ctx.db.begin().await?;
    let mut tombstoned = Vec::new();
    for boost in boosts {
        // The counter moves only when this tombstone transition wins —
        // a racing Undo/Delete must not decrement the target twice.
        let transitioned = sqlx::query(
            "UPDATE statuses SET tombstone=true, updated_at=now() \
             WHERE id=$1 AND NOT tombstone",
        )
        .bind(boost.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if transitioned == 0 {
            continue;
        }
        sqlx::query("UPDATE statuses SET reblogs_count=GREATEST(reblogs_count-1,0) WHERE id=$1")
            .bind(target_status_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM status_groups WHERE status_id=$1")
            .bind(boost.id)
            .execute(&mut *tx)
            .await?;
        crate::notifications::delete_for_status(&mut *tx, boost.id).await?;
        tombstoned.push(boost);
    }
    tx.commit().await?;

    for boost in &tombstoned {
        crate::search::index::enqueue_remove(&ctx.dispatcher, &ctx.config, "status", boost.id)
            .await;
        crate::timelines::fanout::remove_quiet(
            &ctx.db,
            &ctx.redis,
            &ctx.config.timelines,
            boost.id,
            boost.account_id,
        )
        .await;
        crate::timelines::stream::publish_delete(&ctx.db, &ctx.bus, boost).await;
    }
    Ok(tombstoned.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announce(object: Value) -> pubby_sdk::Activity {
        pubby_sdk::Activity {
            id: "https://group.example/activities/announce/1".to_string(),
            activity_type: "Announce".to_string(),
            actor: "https://group.example/c/test".to_string(),
            object,
            to: Vec::new(),
            cc: Vec::new(),
            published: None,
            signature: None,
            audience: Vec::new(),
        }
    }

    #[test]
    fn non_content_announced_activities_never_classify_as_content() {
        for kind in ["Like", "Dislike", "Undo", "Update", "Delete"] {
            let activity = announce(json!({
                "id": format!("https://evil.example/activities/{kind}/1"),
                "type": kind,
                "actor": "https://evil.example/users/alice",
                "object": "https://evil.example/objects/1"
            }));
            match classify(&activity) {
                Announced::Interaction { kind: got, .. } => assert_eq!(got, kind),
                other => panic!("{kind} classified as boostable content: {other:?}"),
            }
        }
    }

    #[test]
    fn content_objects_and_inner_creates_classify_as_content() {
        let object = json!({
            "id": "https://origin.example/objects/1",
            "type": "Page",
            "attributedTo": "https://origin.example/users/alice"
        });
        let activity = announce(object.clone());
        assert!(matches!(
            classify(&activity),
            Announced::Content { create: None, .. }
        ));

        let create = json!({
            "id": "https://origin.example/activities/create/1",
            "type": "Create",
            "actor": "https://origin.example/users/alice",
            "object": object
        });
        let activity = announce(create);
        assert!(matches!(
            classify(&activity),
            Announced::Content {
                create: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn tombstone_proof_requires_the_fetch_to_stay_on_the_object_origin() {
        let uri = "https://origin.example/objects/1";
        let tombstone = json!({"id": uri, "type": "Tombstone"});
        assert!(valid_tombstone(&tombstone, uri, uri));
        assert!(valid_tombstone(
            &tombstone,
            uri,
            "https://origin.example/ap/objects/1"
        ));
        assert!(!valid_tombstone(
            &tombstone,
            uri,
            "https://other.example/objects/1"
        ));
        assert!(!valid_tombstone(
            &json!({"id": uri, "type": "Note"}),
            uri,
            uri
        ));
    }

    #[test]
    fn group_announce_addressing_matches_the_visibility_matrix() {
        let actor = "https://group.example/c/test";
        let followers = "https://group.example/c/test/followers";
        let public = pubby_sdk::AS_PUBLIC.to_string();

        let (to, cc) = group_announce_addressing("public", actor, followers);
        assert_eq!(to, vec![actor.to_string(), public.clone()]);
        assert_eq!(cc, vec![followers.to_string()]);

        let (to, cc) = group_announce_addressing("unlisted", actor, followers);
        assert_eq!(to, vec![followers.to_string()]);
        assert_eq!(cc, vec![public]);

        let (to, cc) = group_announce_addressing("followers_only", actor, followers);
        assert_eq!(to, vec![actor.to_string(), followers.to_string()]);
        assert!(cc.is_empty());

        let (to, cc) = group_announce_addressing("direct", actor, followers);
        assert_eq!(to, vec![actor.to_string()]);
        assert!(cc.is_empty());
    }
}
