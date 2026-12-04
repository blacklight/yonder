//! Threadiverse vote support shared by favourites (upvotes) and downvotes.
//!
//! The database rows remain independent (`favourites` and `downvotes`) so
//! ordinary Mastodon semantics are untouched, while the service layer keeps
//! the Threadiverse one-vote invariant for statuses attached to a group.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};

use crate::{
    activitypub::{delivery, nodeinfo, ApContext, ApCore},
    posts::{PostContext, StatusRow},
    Error, Result,
};

use super::{account_parts, new_activity_id, stored_activity};

/// The software families whose vote implementations replace an existing
/// vote rather than requiring an `Undo` of the opposite vote first.
const REPLACING_VOTE_SOFTWARE: [&str; 3] = ["lemmy", "piefed", "mbin"];

/// Total network budget for classifying selective-`Undo` recipient hosts.
const SWITCH_UNDO_SOFTWARE_BUDGET: Duration = Duration::from_secs(2);

/// Group/policy facts needed by vote writes and entity rendering.
#[derive(Debug, Clone)]
pub struct VoteGroup {
    pub account_id: i64,
    pub actor_id: String,
    pub local: bool,
    pub policy: String,
}

/// Normalize Lemmy/PieFed/Yonder policy spellings to Yonder's lowercase
/// migration values.
pub fn normalize_policy(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "all" => Some("all"),
        "local" => Some("local"),
        "subscribed" => Some("subscribed"),
        "disable" | "disabled" => Some("disabled"),
        _ => None,
    }
}

fn policy_field(actor_data: &Value, snake: &str, camel: &str) -> Option<&'static str> {
    actor_data
        .get(camel)
        .or_else(|| actor_data.get(snake))
        .and_then(Value::as_str)
        .and_then(normalize_policy)
}

/// The downvote policy advertised by a remote group actor document.
/// Top-level posts use `postDownvotes`; replies/comments use
/// `commentDownvotes`. Unknown or missing values mean Lemmy's default
/// (`all`) at the caller.
pub fn actor_downvote_policy(actor_data: &Value, comment: bool) -> Option<&'static str> {
    if comment {
        policy_field(actor_data, "comment_downvotes", "commentDownvotes")
    } else {
        policy_field(actor_data, "post_downvotes", "postDownvotes")
    }
}

/// Resolve a remote group's effective policy for one content dimension.
/// Actor-document dimensions are precise and fresh; the single-column
/// cache is only a fallback for documents that expose neither key. A
/// missing documented dimension is Lemmy's default (`all`) and must not
/// inherit the other dimension or the conservative cache rollup.
pub fn remote_downvote_policy(
    actor_data: &Value,
    comment: bool,
    cached_policy: Option<&str>,
) -> String {
    let post = actor_downvote_policy(actor_data, false);
    let comment_policy = actor_downvote_policy(actor_data, true);
    if post.is_some() || comment_policy.is_some() {
        (if comment { comment_policy } else { post })
            .unwrap_or("all")
            .to_string()
    } else {
        cached_policy
            .and_then(normalize_policy)
            .unwrap_or("all")
            .to_string()
    }
}

/// Whether a viewer who follows the group (`subscribed`) may cast a
/// downvote under `policy`. `Local` is satisfiable only for a local
/// group: on a remote community every Yonder vote is remote by definition.
pub fn downvote_allowed(policy: &str, group_local: bool, subscribed: bool) -> bool {
    match policy {
        "all" => true,
        "local" => group_local,
        "subscribed" => subscribed,
        _ => false,
    }
}

/// Whether a remote inbound voter may downvote in one of *our* local
/// groups. `local` means local to the community instance, which a remote
/// ActivityPub voter can never satisfy; `disabled` likewise rejects.
pub fn inbound_remote_downvote_allowed(policy: &str, subscribed: bool) -> bool {
    match policy {
        "all" => true,
        "subscribed" => subscribed,
        _ => false,
    }
}

/// Whether `viewer` follows the group account. Used both by local API
/// policy checks and by inbound remote-vote policy checks.
pub async fn account_follows_group(db: &PgPool, viewer: i64, group_id: i64) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id=$1 AND target_account_id=$2)",
    )
    .bind(viewer)
    .bind(group_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Load the vote-relevant group association for a status. Multi-community
/// federation is outside this feature's scope, so the deterministic first
/// association is the policy owner.
pub async fn vote_group(db: &PgPool, status: &StatusRow) -> Result<Option<VoteGroup>> {
    let row = sqlx::query(
        "SELECT sg.group_id, a.actor_id, a.domain, a.actor_data, \
                g.downvote_policy AS local_policy, \
                rgs.downvote_policy AS cached_policy \
         FROM status_groups sg \
         JOIN accounts a ON a.id = sg.group_id \
         LEFT JOIN groups g ON g.account_id = a.id \
         LEFT JOIN remote_group_settings rgs ON rgs.account_id = a.id \
         WHERE sg.status_id = $1 AND sg.source IN ('local', 'announce') \
         ORDER BY sg.group_id LIMIT 1",
    )
    .bind(status.id)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let local = row.get::<Option<String>, _>("domain").is_none();
    let comment = status.in_reply_to_id.is_some();
    let cached = row
        .get::<Option<String>, _>("cached_policy")
        .and_then(|p| normalize_policy(&p).map(str::to_string));
    let policy = if local {
        row.get::<Option<String>, _>("local_policy")
            .and_then(|p| normalize_policy(&p).map(str::to_string))
            .unwrap_or_else(|| "all".to_string())
    } else {
        let actor_data = row.get::<Value, _>("actor_data");
        let post_policy = actor_downvote_policy(&actor_data, false);
        let comment_policy = actor_downvote_policy(&actor_data, true);
        if post_policy.is_some() || comment_policy.is_some() {
            remote_downvote_policy(&actor_data, comment, cached.as_deref())
        } else {
            cached.unwrap_or_else(|| "all".to_string())
        }
    };
    Ok(Some(VoteGroup {
        account_id: row.get("group_id"),
        actor_id: row.get("actor_id"),
        local,
        policy,
    }))
}

/// Resolve and enforce downvote eligibility for a local API actor.
pub async fn require_downvote_allowed(
    db: &PgPool,
    status: &StatusRow,
    viewer: i64,
) -> Result<VoteGroup> {
    let Some(group) = vote_group(db, status).await? else {
        return Err(Error::Validation(
            "status is not eligible for downvotes".to_string(),
        ));
    };
    let subscribed = account_follows_group(db, viewer, group.account_id).await?;
    if !downvote_allowed(&group.policy, group.local, subscribed) {
        return Err(Error::Validation(
            "community policy does not allow this downvote".to_string(),
        ));
    }
    Ok(group)
}

/// Whether a vote on this target must be published outbound. Remote
/// targets need the activity so the author/community host can apply it;
/// a local target normally does not. The exception is a local post in a
/// remote community: the community host is authoritative for the group
/// copy and must receive the vote even though Yonder authored the object.
pub fn federates_vote(status_local: bool, group: Option<&VoteGroup>) -> bool {
    !status_local || group.is_some_and(|g| !g.local)
}

/// Serialize same-user vote edges inside their transaction. Favourites
/// and downvotes are separate tables, so their UNIQUE constraints alone
/// cannot enforce the one-vote invariant under concurrent API/inbound
/// activities. The advisory key is per `(account, status)`; collisions
/// only add harmless serialization. The lock is transaction-scoped and
/// released automatically on commit/rollback.
pub async fn lock_pair(conn: &mut PgConnection, account_id: i64, status_id: i64) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1::integer, $2::integer)")
        .bind((account_id % 2_147_483_647) as i32)
        .bind((status_id % 2_147_483_647) as i32)
        .execute(conn)
        .await?;
    Ok(())
}

/// Adjust display-only origin snapshots for a local vote edge. The remote
/// snapshot necessarily predates the local vote; a later authoritative
/// refresh replaces this estimate. NULL stays NULL — a missing half of a
/// remote snapshot is never invented.
pub async fn adjust_display_counts(
    conn: &mut PgConnection,
    status_id: i64,
    like_delta: i32,
    dislike_delta: i32,
) -> Result<()> {
    sqlx::query(
        "UPDATE statuses SET \
           remote_likes_count = CASE \
             WHEN remote_counts_fetched_at IS NOT NULL AND remote_likes_count IS NOT NULL \
             THEN GREATEST(remote_likes_count + $2, 0) ELSE remote_likes_count END, \
           remote_downvotes_count = CASE \
             WHEN remote_counts_fetched_at IS NOT NULL AND remote_downvotes_count IS NOT NULL \
             THEN GREATEST(remote_downvotes_count + $3, 0) ELSE remote_downvotes_count END \
         WHERE id = $1",
    )
    .bind(status_id)
    .bind(like_delta)
    .bind(dislike_delta)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn apply_inbound_like(
    db: &PgPool,
    actor: i64,
    target: &StatusRow,
) -> Result<bool> {
    let mut tx = db.begin().await?;
    lock_pair(&mut tx, actor, target.id).await?;
    let inserted = sqlx::query(
        "INSERT INTO favourites (account_id, status_id) VALUES ($1,$2) \
         ON CONFLICT (account_id, status_id) DO NOTHING",
    )
    .bind(actor)
    .bind(target.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted > 0 {
        sqlx::query("UPDATE statuses SET favourites_count = favourites_count + 1 WHERE id = $1")
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
        // Threadiverse software treats votes as one-per-user: a new Like
        // replaces any prior Dislike even when no Undo precedes it.
        let removed_downvote =
            sqlx::query("DELETE FROM downvotes WHERE account_id=$1 AND status_id=$2")
                .bind(actor)
                .bind(target.id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if removed_downvote > 0 {
            sqlx::query(
                "UPDATE statuses SET downvotes_count = GREATEST(downvotes_count - 1, 0) WHERE id=$1",
            )
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(inserted > 0)
}

pub(crate) async fn apply_inbound_dislike(
    db: &PgPool,
    actor: i64,
    target: &StatusRow,
) -> Result<bool> {
    let mut tx = db.begin().await?;
    lock_pair(&mut tx, actor, target.id).await?;
    let inserted = sqlx::query(
        "INSERT INTO downvotes (account_id, status_id) VALUES ($1,$2) \
         ON CONFLICT (account_id, status_id) DO NOTHING",
    )
    .bind(actor)
    .bind(target.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted > 0 {
        sqlx::query("UPDATE statuses SET downvotes_count = downvotes_count + 1 WHERE id=$1")
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
        // Replacement semantics are symmetric: a new Dislike supersedes
        // the actor's earlier Like even when the implementation omits
        // the matching Undo (Lemmy does exactly this on vote switches).
        let removed_like =
            sqlx::query("DELETE FROM favourites WHERE account_id=$1 AND status_id=$2")
                .bind(actor)
                .bind(target.id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if removed_like > 0 {
            sqlx::query(
                "UPDATE statuses SET favourites_count = GREATEST(favourites_count - 1, 0) WHERE id=$1",
            )
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(inserted > 0)
}

pub(crate) async fn apply_inbound_undo_like(
    db: &PgPool,
    actor: i64,
    target: &StatusRow,
) -> Result<bool> {
    let mut tx = db.begin().await?;
    let removed = sqlx::query("DELETE FROM favourites WHERE account_id = $1 AND status_id = $2")
        .bind(actor)
        .bind(target.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if removed > 0 {
        sqlx::query(
            "UPDATE statuses SET favourites_count = GREATEST(favourites_count - 1, 0) WHERE id = $1",
        )
        .bind(target.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(removed > 0)
}

pub(crate) async fn apply_inbound_undo_dislike(
    db: &PgPool,
    actor: i64,
    target: &StatusRow,
) -> Result<bool> {
    let mut tx = db.begin().await?;
    let removed = sqlx::query("DELETE FROM downvotes WHERE account_id=$1 AND status_id=$2")
        .bind(actor)
        .bind(target.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if removed > 0 {
        sqlx::query(
            "UPDATE statuses SET downvotes_count = GREATEST(downvotes_count - 1, 0) WHERE id=$1",
        )
        .bind(target.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(removed > 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteKind {
    Up,
    Down,
}

/// Mint the durable activity id for an outgoing vote. The id is written
/// with the vote row before publication so a later `Undo` can identify the
/// original activity even if delivery retries outlive this request.
pub async fn mint_activity_uri(ctx: &PostContext, account_id: i64) -> Result<String> {
    let (_, actor_id) = account_parts(ctx, account_id).await?;
    Ok(new_activity_id(&actor_id))
}

fn build_vote(
    kind: VoteKind,
    actor_id: &str,
    object_id: &str,
    to: Vec<String>,
    cc: Vec<String>,
    audience: Vec<String>,
    activity_id: Option<&str>,
) -> Value {
    let mut activity = match kind {
        VoteKind::Up => pubby_sdk::build_like_activity(
            actor_id,
            object_id,
            Some(to),
            Some(cc),
            activity_id,
            None,
            None,
        ),
        VoteKind::Down => pubby_sdk::build_dislike_activity(
            actor_id,
            object_id,
            Some(to),
            Some(cc),
            activity_id,
            None,
            None,
        ),
    };
    if audience.len() == 1 {
        activity["audience"] = Value::String(audience[0].clone());
    } else if !audience.is_empty() {
        activity["audience"] = json!(audience);
    }
    activity
}

fn canonicalize_singleton_audience(activity: &mut Value) {
    let single = activity
        .get("audience")
        .and_then(Value::as_array)
        .filter(|items| items.len() == 1)
        .and_then(|items| items[0].as_str().map(str::to_owned));
    if let Some(single) = single {
        activity["audience"] = Value::String(single);
    }
}

async fn vote_addressing(
    ctx: &PostContext,
    status: &StatusRow,
    actor_id: &str,
) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let (_, author_actor) = account_parts(ctx, status.account_id).await?;
    let group_actor: Option<String> = sqlx::query_scalar(
        "SELECT a.actor_id FROM status_groups sg JOIN accounts a ON a.id=sg.group_id \
         WHERE sg.status_id=$1 AND sg.source IN ('local', 'announce') \
         ORDER BY sg.group_id LIMIT 1",
    )
    .bind(status.id)
    .fetch_optional(&ctx.db)
    .await?;
    let to = vec![author_actor.clone()];
    let mut cc = vec![
        pubby_sdk::AS_PUBLIC.to_string(),
        format!("{actor_id}/followers"),
    ];
    let mut audience = Vec::new();
    if let Some(group) = group_actor {
        if group != author_actor && !cc.contains(&group) {
            cc.push(group.clone());
        }
        audience.push(group);
    }
    Ok((to, cc, audience))
}

/// Publish a new vote under its pre-minted durable id. The group is both in
/// `audience` and `cc`; pubby only uses `to`/`cc` for recipient expansion,
/// while Threadiverse implementations recognize `audience` as the community
/// scoping claim.
pub async fn publish_vote(
    ctx: &PostContext,
    ap: &ApContext,
    account_id: i64,
    status: &StatusRow,
    kind: VoteKind,
    activity_id: &str,
) -> Result<()> {
    let Some(uri) = status.uri.clone() else {
        return Ok(());
    };
    let (username, actor_id) = account_parts(ctx, account_id).await?;
    let (to, cc, audience) = vote_addressing(ctx, status, &actor_id).await?;
    let activity = build_vote(kind, &actor_id, &uri, to, cc, audience, Some(activity_id));
    delivery::publish(ap, &username, &activity).await?;
    // The group is semantically mandatory even when pubby cannot
    // re-resolve its actor document (the account row may have been
    // learned from an audience/Announce without populating pubby's
    // actor cache). The delivery ledger's activity+inbox uniqueness
    // collapses this with pubby's own resolution when both succeed.
    enqueue_group_inbox(&ap.core, status.id, &activity).await?;
    Ok(())
}

/// Directly enqueue an activity for the group host's inbox. Pubby's
/// ordinary recipient expansion cannot always re-resolve the group actor
/// (the account row may have been learned from an audience or Announce
/// without populating pubby's actor cache). Ledger uniqueness collapses
/// this with pubby's own resolution when both paths find the inbox.
async fn enqueue_group_inbox(core: &ApCore, status_id: i64, activity: &Value) -> Result<()> {
    let group_account: Option<i64> = sqlx::query_scalar(
        "SELECT group_id FROM status_groups \
         WHERE status_id=$1 AND source IN ('local', 'announce') \
         ORDER BY group_id LIMIT 1",
    )
    .bind(status_id)
    .fetch_optional(&core.db)
    .await?;
    if let Some(group_account) = group_account {
        if let Some(inbox) = crate::groups::federation::actor_inbox(core, group_account).await? {
            crate::activitypub::delivery::enqueue_delivery(core, &inbox, activity).await?;
        }
    }
    Ok(())
}

fn inbox_host(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
}

async fn direct_inbox(db: &PgPool, account_id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT COALESCE( \
             NULLIF(inbox, ''), \
             NULLIF(actor_data->>'inbox', ''), \
             NULLIF(shared_inbox, ''), \
             NULLIF(actor_data->'endpoints'->>'sharedInbox', '') \
         ) FROM accounts WHERE id=$1",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?
    .flatten())
}

async fn follower_inboxes(db: &PgPool, account_id: i64) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT COALESCE(NULLIF(f.shared_inbox, ''), NULLIF(f.inbox, ''), '') \
         FROM follows f JOIN accounts a ON a.id=f.account_id \
         WHERE f.target_account_id=$1 AND a.domain IS NOT NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(account_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().filter(|u| !u.is_empty()).collect())
}

/// Recipient inboxes allowed to receive a switch's `Undo`. Group inboxes
/// and hosts known to implement replacement semantics are deliberately
/// excluded: Lemmy's `UndoVote` removes whichever vote is current, so a
/// late `Undo{Like}` would erase the newly delivered `Dislike` (and vice
/// versa). Unknown software is treated as replacement-risk and does not
/// receive the switch `Undo`.
async fn undo_recipients(
    core: &crate::activitypub::ApCore,
    sender_account_id: i64,
    status: &StatusRow,
) -> Result<Vec<String>> {
    let mut candidates = follower_inboxes(&core.db, sender_account_id).await?;
    if let Some(inbox) = direct_inbox(&core.db, status.account_id).await? {
        candidates.push(inbox);
    }
    candidates.sort();
    candidates.dedup();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let group_host: Option<String> = sqlx::query_scalar::<_, String>(
        "SELECT a.actor_id FROM status_groups sg JOIN accounts a ON a.id=sg.group_id \
         WHERE sg.status_id=$1 AND sg.source IN ('local', 'announce') \
         ORDER BY sg.group_id LIMIT 1",
    )
    .bind(status.id)
    .fetch_optional(&core.db)
    .await?
    .and_then(|actor| inbox_host(&actor));

    let hosts: Vec<String> = candidates
        .iter()
        .filter_map(|inbox| inbox_host(inbox))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // Bound the total classification work so vote switching is not held
    // hostage by slow recipient hosts. Only a positive non-replacing
    // software identification receives a switch `Undo`: an unknown host
    // may be Lemmy/PieFed/Mbin with a temporarily broken NodeInfo, and
    // sending the `Undo` there can erase the replacement vote. The
    // trade-off is that an unknown non-Threadiverse host may keep the
    // superseded vote until an explicit un-vote or remote correction.
    let deadline = Instant::now() + SWITCH_UNDO_SOFTWARE_BUDGET;
    let software: HashMap<String, Option<String>> = stream::iter(hosts)
        .map(|host| async move {
            let lookup = nodeinfo::software_lookup_within(core, &host, deadline).await;
            (host, lookup.software)
        })
        .buffer_unordered(8)
        .collect()
        .await;

    Ok(candidates
        .into_iter()
        .filter(|inbox| {
            let Some(host) = inbox_host(inbox) else {
                return true;
            };
            if Some(&host) == group_host.as_ref() {
                return false;
            }
            software
                .get(&host)
                .and_then(|s| s.as_deref())
                .is_some_and(|s| !REPLACING_VOTE_SOFTWARE.contains(&s))
        })
        .collect())
}

/// Publish `Undo{Like|Dislike}`. Explicit un-votes go to everyone through
/// the ordinary pubby fan-out. A switch uses the selective recipient list
/// described by [`undo_recipients`]; the stored activity still carries the
/// semantically correct inherited audience.
pub async fn publish_undo_vote(
    ctx: &PostContext,
    ap: &ApContext,
    account_id: i64,
    status: &StatusRow,
    kind: VoteKind,
    activity_uri: &str,
    selective: bool,
) -> Result<()> {
    let Some(uri) = status.uri.clone() else {
        return Ok(());
    };
    let (username, actor_id) = account_parts(ctx, account_id).await?;
    let (to, cc, audience) = vote_addressing(ctx, status, &actor_id).await?;
    let mut inner = stored_activity(&ctx.db, activity_uri)
        .await?
        .unwrap_or_else(|| build_vote(kind, &actor_id, &uri, to, cc, audience, Some(activity_uri)));
    canonicalize_singleton_audience(&mut inner);
    // No explicit addressing: `build_undo_activity` inherits the inner
    // vote's audience, which is exactly the audience the original reached.
    let undo = pubby_sdk::build_undo_activity(
        &inner,
        &actor_id,
        Some(&new_activity_id(&actor_id)),
        None,
        None,
        None,
        None,
    );
    if selective {
        let recipients = undo_recipients(&ap.core, account_id, status).await?;
        crate::groups::federation::store_and_deliver(&ap.core, &undo, &recipients).await?;
    } else {
        delivery::publish(ap, &username, &undo).await?;
        // An explicit un-vote must retract the vote everywhere the vote
        // reached — including the group inbox guaranteed in publish_vote.
        enqueue_group_inbox(&ap.core, status.id, &undo).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn vote_serializes_a_single_audience_as_a_string() {
        let group = "https://lemmy.example/c/rust";
        let activity = build_vote(
            VoteKind::Up,
            "https://yonder.example/users/bob",
            "https://lemmy.example/comment/1",
            vec![],
            vec![],
            vec![group.to_string()],
            Some("https://yonder.example/users/bob/activities/1"),
        );
        assert_eq!(activity["audience"], json!(group));
    }

    #[test]
    fn undo_canonicalizes_a_legacy_singleton_audience_array() {
        let group = "https://lemmy.example/c/rust";
        let mut inner = json!({
            "type": "Like",
            "actor": "https://yonder.example/users/bob",
            "object": "https://lemmy.example/comment/1",
            "audience": [group],
        });
        canonicalize_singleton_audience(&mut inner);
        assert_eq!(inner["audience"], json!(group));
    }

    #[test]
    fn remote_policy_uses_the_matching_dimension() {
        let actor = json!({"postDownvotes": "disable", "commentDownvotes": "subscribed"});
        assert_eq!(remote_downvote_policy(&actor, false, None), "disabled");
        assert_eq!(remote_downvote_policy(&actor, true, None), "subscribed");
    }

    #[test]
    fn missing_remote_policy_dimension_defaults_to_all() {
        let actor = json!({"postDownvotes": "disable"});
        // A missing comment key is Lemmy's default; it inherits neither
        // the post setting nor the conservative single-column cache.
        assert_eq!(
            remote_downvote_policy(&actor, true, Some("disabled")),
            "all"
        );
    }

    #[test]
    fn remote_policy_cache_is_only_a_fallback() {
        let actor = json!({});
        assert_eq!(
            remote_downvote_policy(&actor, false, Some("local")),
            "local"
        );
        assert_eq!(remote_downvote_policy(&actor, false, None), "all");
    }

    #[test]
    fn downvote_policy_gate() {
        assert!(downvote_allowed("all", false, false));
        assert!(downvote_allowed("local", true, false));
        assert!(!downvote_allowed("local", false, false));
        assert!(downvote_allowed("subscribed", false, true));
        assert!(!downvote_allowed("subscribed", false, false));
        assert!(!downvote_allowed("disabled", true, true));
    }

    #[test]
    fn inbound_remote_downvote_policy_gate() {
        assert!(inbound_remote_downvote_allowed("all", false));
        assert!(inbound_remote_downvote_allowed("subscribed", true));
        assert!(!inbound_remote_downvote_allowed("subscribed", false));
        assert!(!inbound_remote_downvote_allowed("local", true));
        assert!(!inbound_remote_downvote_allowed("disabled", true));
    }
}
