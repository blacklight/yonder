//! Admission control for remote Creates addressed to local groups.
//!
//! The generic remote-status ingester materializes the post first (it
//! is useful as a cached object either way). This hook decides whether
//! it becomes *group content*: passing mention-like references neither
//! federate nor notify, policy violations receive a `Reject`, and an
//! accepted post gets the verified `status_groups(source='local')` row
//! plus the group's Announce.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{activitypub::ApCore, posts, Result};

use super::{announce, context, federation};

/// The local group a remote Create names, plus whether the group was
/// *authoritatively* addressed: in `audience`, in `to` (the
/// Lemmy/Friendica submission form), or through the Mastodon Group
/// distribution shape — the group actor and its followers collection
/// together in `cc`. A `cc` reference to the actor alone is a passing
/// mention: it may still locate the group for reply-thread admission,
/// but it never makes a top-level post a submission.
async fn local_group_for(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    object: &Value,
) -> Result<Option<(context::GroupContext, bool)>> {
    let mut candidates = context::ref_urls(object.get("audience"));
    let mut authoritative = candidates.clone();
    candidates.extend(context::ref_urls(object.get("to")));
    authoritative.extend(context::ref_urls(object.get("to")));
    let object_cc_refs = context::ref_urls(object.get("cc"));
    let mut cc_refs = object_cc_refs.clone();
    cc_refs.extend(activity.cc.iter().cloned());
    candidates.extend(cc_refs.iter().cloned());
    candidates.extend(activity.to.iter().cloned());
    authoritative.extend(activity.to.iter().cloned());
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| !candidate.is_empty() && seen.insert(candidate.clone()));
    let row = sqlx::query(
        "WITH candidates AS ( \
             SELECT candidate, ordinality \
             FROM unnest($1::text[]) WITH ORDINALITY AS input(candidate, ordinality) \
         ) \
         SELECT a.id, a.actor_id \
         FROM candidates c \
         JOIN accounts a ON a.actor_id = c.candidate \
         WHERE a.actor_type='Group' AND a.domain IS NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
         ORDER BY c.ordinality LIMIT 1",
    )
    .bind(&candidates)
    .fetch_optional(&core.db)
    .await?;
    Ok(row.map(|row| {
        use sqlx::Row;
        let actor_id: String = row.get("actor_id");
        let followers_url = context::local_group_followers_url(&actor_id);
        // Mastodon has no Threadiverse `audience` or group-targeting UI,
        // but its basic Group support copies both the mentioned Group
        // actor and that actor's followers collection into `cc`. That
        // pair is the de facto group-distribution shape; the actor alone
        // remains only a mention.
        let mastodon_distribution = object_cc_refs.iter().any(|u| u == &actor_id)
            && object_cc_refs.iter().any(|u| u == &followers_url);
        let addressed = authoritative.iter().any(|u| u == &actor_id) || mastodon_distribution;
        (
            context::GroupContext {
                group_account_id: row.get("id"),
                followers_url: Some(followers_url),
                group_actor_id: actor_id,
                via_announce: false,
                local: true,
            },
            addressed,
        )
    }))
}

/// Whether `parent` belongs to a thread already admitted into `group`.
/// Every ancestor is checked, not only the immediate parent: admission
/// rows are normally written on the root, while deep Lemmy/Friendica
/// replies may carry no audience of their own.
async fn reply_inside_group_thread(
    core: &ApCore,
    parent_status_id: i64,
    group_id: i64,
) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "WITH RECURSIVE chain(id, parent, depth) AS ( \
             SELECT id, in_reply_to_id, 0 FROM statuses WHERE id=$1 \
             UNION ALL \
             SELECT s.id, s.in_reply_to_id, chain.depth + 1 \
             FROM statuses s JOIN chain ON s.id = chain.parent \
             WHERE chain.depth < 20 \
         ) \
         SELECT EXISTS( \
             SELECT 1 FROM chain c JOIN status_groups sg ON sg.status_id=c.id \
             WHERE sg.group_id=$2 AND sg.source IN ('local','announce') \
         )",
    )
    .bind(parent_status_id)
    .bind(group_id)
    .fetch_one(&core.db)
    .await
    .map_err(Into::into)
}

async fn author_account(core: &ApCore, actor: &str) -> Result<Option<i64>> {
    sqlx::query_scalar("SELECT id FROM accounts WHERE actor_id=$1")
        .bind(actor)
        .fetch_optional(&core.db)
        .await
        .map_err(Into::into)
}

async fn permitted(
    core: &ApCore,
    group: &context::GroupContext,
    author_account: i64,
) -> Result<bool> {
    let row: Option<(bool, String)> = sqlx::query_as(
        "SELECT a.locked, g.posting_policy FROM accounts a JOIN groups g ON g.account_id=a.id \
         WHERE a.id=$1",
    )
    .bind(group.group_account_id)
    .fetch_optional(&core.db)
    .await?;
    let Some((locked, policy)) = row else {
        return Ok(false);
    };
    let moderator: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group.group_account_id)
    .bind(author_account)
    .fetch_one(&core.db)
    .await?;
    if moderator {
        return Ok(true);
    }
    let follower: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE target_account_id=$1 AND account_id=$2)",
    )
    .bind(group.group_account_id)
    .bind(author_account)
    .fetch_one(&core.db)
    .await?;
    if locked && !follower {
        return Ok(false);
    }
    Ok(match policy.as_str() {
        "anyone" => true,
        "members" => follower,
        "moderators" => false,
        _ => false,
    })
}

fn reject_activity(group_actor: &str, incoming: &pubby_sdk::Activity, raw: &Value) -> Value {
    let digest = Sha256::digest(
        (if incoming.id.is_empty() {
            incoming.object.to_string()
        } else {
            incoming.id.clone()
        })
        .as_bytes(),
    );
    let suffix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{}/activities/reject/{suffix}", group_actor.trim_end_matches('/')),
        "type": "Reject",
        "actor": group_actor,
        "object": raw,
        "to": [incoming.actor],
        "cc": [],
        "published": pubby_sdk::model::dt_to_iso(&chrono::Utc::now()),
    })
}

async fn publish_reject(
    core: &ApCore,
    group: &context::GroupContext,
    incoming: &pubby_sdk::Activity,
    raw: &Value,
) -> Result<()> {
    let Some(author) = author_account(core, &incoming.actor).await? else {
        return Ok(());
    };
    let Some(inbox) = federation::actor_inbox(core, author).await? else {
        return Ok(());
    };
    let activity = reject_activity(&group.group_actor_id, incoming, raw);
    federation::store_and_deliver(core, &activity, &[inbox]).await
}

/// Handle a remote `Create` after generic materialization. Returns
/// `true` when it named a local group (whether accepted, rejected or
/// merely a passing mention); `false` when no local group is involved.
pub async fn on_create(core: &ApCore, activity: &pubby_sdk::Activity, raw: &Value) -> Result<bool> {
    if activity.activity_type != "Create" {
        return Ok(false);
    }
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    let object_type = object.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if !posts::remote::NOTE_TYPES.contains(&object_type) {
        return Ok(false);
    }
    let Some((group, addressed)) = local_group_for(core, activity, &object).await? else {
        return Ok(false);
    };
    let Some(author_id) = author_account(core, &activity.actor).await? else {
        return Ok(true);
    };
    let author_local: bool = sqlx::query_scalar("SELECT domain IS NULL FROM accounts WHERE id=$1")
        .bind(author_id)
        .fetch_one(&core.db)
        .await?;
    if author_local {
        // Local authors take the outbound path; re-announcing here
        // would duplicate the boost.
        return Ok(true);
    }

    // A reply is group content only when it continues a thread already
    // admitted to the group. Passing mention-shaped traffic gets no
    // association, no fan-out and no Reject — it is not a submission.
    let reply_refs = context::ref_urls(object.get("inReplyTo"));
    let mut submission = reply_refs.is_empty();
    if submission && !addressed {
        // A top-level post must address the group authoritatively —
        // `audience`, the Lemmy/Friendica `to` form, or Mastodon's
        // group-and-followers `cc` distribution shape. A `cc` reference
        // to the group actor alone is only a mention, not a submission.
        return Ok(true);
    }
    if !submission {
        if let Some(parent) = posts::load_by_uri(&core.db, &reply_refs[0]).await? {
            submission = reply_inside_group_thread(core, parent.id, group.group_account_id).await?;
        }
    }
    if !submission {
        return Ok(true);
    }

    let Some(uri) = object.get("id").and_then(|v| v.as_str()) else {
        return Ok(true);
    };
    // A direct submission is author-signed rather than group-signed, so
    // it only earns amplification when the canonical object lives at the
    // signing author's origin. Otherwise embedding the received Create in
    // our own Announce would launder an unverifiable cross-origin id.
    if !crate::search::resolve::same_origin(uri, &activity.actor) {
        return Ok(true);
    }
    let Some(status) = posts::load_by_uri(&core.db, uri).await? else {
        return Ok(true);
    };
    // Direct traffic and tombstones are not submissions at all: skip
    // them before policy enforcement so they neither federate nor draw
    // a `Reject` for what was only a mention-shaped message. The stored
    // object must also belong to the Create's actor — otherwise a remote
    // author could submit somebody else's already-cached object and have
    // the group amplify it under a forged inner Create.
    if status.tombstone || status.visibility == "direct" || status.account_id != author_id {
        return Ok(true);
    }

    if !permitted(core, &group, author_id).await? {
        publish_reject(core, &group, activity, raw).await?;
        return Ok(true);
    }
    let followers_addressed = context::followers_addressed(&group, &object);
    let audience_scope = matches!(status.visibility.as_str(), "followers_only" | "private")
        .then(|| context::infer_audience_scope(&group, &object, &activity.actor));
    let locked_group: bool = sqlx::query_scalar("SELECT locked FROM accounts WHERE id=$1")
        .bind(group.group_account_id)
        .fetch_optional(&core.db)
        .await?
        .unwrap_or(false);
    if locked_group
        && matches!(status.visibility.as_str(), "followers_only" | "private")
        && audience_scope != Some("community")
    {
        publish_reject(core, &group, activity, raw).await?;
        return Ok(true);
    }
    let mut tx = core.db.begin().await?;
    let written = context::write_status_group(
        &mut tx,
        status.id,
        &group,
        "local",
        followers_addressed,
        audience_scope,
        false,
    )
    .await?;
    tx.commit().await?;
    if written == 0 {
        // The object already carries a different community. Amplifying it
        // here would make the boost disagree with the authoritative
        // association used by visibility and later author Updates.
        return Ok(true);
    }
    if let Err(e) =
        announce::publish_group_announce_core(core, group.group_account_id, &status, raw.clone())
            .await
    {
        tracing::warn!(status_id = status.id, error = %e, "local group announce publish failed");
    }
    Ok(true)
}

/// Inbound `Delete{Group}`: only a self-delete is authoritative. The
/// original posts stay in place; the group's own boost rows tombstone
/// so forum/group amplification disappears with the group.
pub async fn on_delete(core: &ApCore, activity: &pubby_sdk::Activity, raw: &Value) -> Result<bool> {
    if activity.activity_type != "Delete" {
        return Ok(false);
    }
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    let object_id = match &object {
        Value::String(s) => s.clone(),
        Value::Object(m) => m
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    };
    if object_id.is_empty() || object_id != activity.actor {
        return Ok(false);
    }
    let group: Option<(i64, bool)> = sqlx::query_as(
        "SELECT id, domain IS NULL FROM accounts \
         WHERE actor_id=$1 AND actor_type='Group' AND deleted_at IS NULL",
    )
    .bind(&object_id)
    .fetch_optional(&core.db)
    .await?;
    let Some((group_id, local)) = group else {
        return Ok(false);
    };
    if local {
        return Ok(false);
    }

    let boosts: Vec<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT id, reblog_of_id FROM statuses \
         WHERE account_id=$1 AND reblog_of_id IS NOT NULL AND NOT tombstone",
    )
    .bind(group_id)
    .fetch_all(&core.db)
    .await?;
    let mut tx = core.db.begin().await?;
    sqlx::query("UPDATE accounts SET deleted_at=now(), updated_at=now() WHERE id=$1")
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    for (boost_id, target_id) in &boosts {
        sqlx::query("UPDATE statuses SET tombstone=true, updated_at=now() WHERE id=$1")
            .bind(boost_id)
            .execute(&mut *tx)
            .await?;
        if let Some(target_id) = target_id {
            sqlx::query(
                "UPDATE statuses SET reblogs_count=GREATEST(reblogs_count-1,0) WHERE id=$1",
            )
            .bind(target_id)
            .execute(&mut *tx)
            .await?;
        }
        crate::notifications::delete_for_status(&mut *tx, *boost_id).await?;
    }
    tx.commit().await?;
    for (boost_id, _) in boosts {
        crate::search::index::enqueue_remove(&core.dispatcher, &core.config, "status", boost_id)
            .await;
        crate::timelines::fanout::remove_quiet(
            &core.db,
            &core.redis,
            &core.config.timelines,
            boost_id,
            group_id,
        )
        .await;
    }
    Ok(true)
}
