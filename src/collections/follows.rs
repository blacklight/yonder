//! Collection subscription service.
//!
//! `collection_follows` records the user's subscription intent. Tier A
//! (`yonder`) is a collection-object `Follow` handshake; Tier B (`actor`)
//! is an ordinary owner-actor follow whose `collection_only` flag keeps
//! non-collection posts out of the subscriber's home surface; `pull` is
//! local refresh state for remote documents.

use serde_json::{json, Value};
use sqlx::PgPool;

use crate::{
    activitypub::{federation_base_url, ApCore},
    config::Config,
    groups::federation::store_and_deliver,
    http::AppState,
    interactions::boost,
    posts::{self, PostContext},
    social,
    users::relationships,
    Error, Result,
};

use super::{
    access,
    model::{CollectionFollowRow, CollectionRef, CollectionRow},
    store,
};

#[derive(Debug, Clone)]
struct AccountEndpoint {
    id: i64,
    username: String,
    actor_id: String,
    domain: Option<String>,
    inbox: Option<String>,
    actor_data: Value,
}

impl AccountEndpoint {
    fn remote_inbox(&self) -> Option<String> {
        let shared = self
            .actor_data
            .get("endpoints")
            .and_then(|v| v.get("sharedInbox"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let actor_inbox = self
            .actor_data
            .get("inbox")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        shared
            .or(self.inbox.as_deref().filter(|s| !s.is_empty()))
            .or(actor_inbox)
            .map(str::to_string)
    }
}

async fn account_endpoint(db: &PgPool, account_id: i64) -> Result<Option<AccountEndpoint>> {
    let row = sqlx::query_as::<_, (String, String, Option<String>, Option<String>, Value)>(
        "SELECT username, actor_id, domain, inbox, actor_data FROM accounts WHERE id = $1",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(username, actor_id, domain, inbox, actor_data)| AccountEndpoint {
            id: account_id,
            username,
            actor_id,
            domain,
            inbox,
            actor_data,
        },
    ))
}

struct TargetInfo {
    uri: String,
    owner: AccountEndpoint,
    local: Option<CollectionRow>,
}

impl TargetInfo {
    fn is_local(&self) -> bool {
        self.local.is_some()
    }
}

fn local_collection_uri(config: &Config, owner_username: &str, collection_id: i64) -> String {
    format!(
        "{}/ap/users/{owner_username}/collections/{collection_id}",
        federation_base_url(config).trim_end_matches('/'),
    )
}

async fn target_info(db: &PgPool, config: &Config, target: &CollectionRef) -> Result<TargetInfo> {
    match target {
        CollectionRef::Local(id) => {
            let collection = store::get(db, *id)
                .await?
                .ok_or_else(|| Error::NotFound("collection".into()))?;
            let owner = account_endpoint(db, collection.account_id)
                .await?
                .ok_or_else(|| Error::NotFound("collection owner".into()))?;
            if owner.domain.is_some() {
                return Err(Error::Internal(
                    "local collection owned by a remote account".into(),
                ));
            }
            let uri = local_collection_uri(config, &owner.username, collection.id);
            Ok(TargetInfo {
                uri,
                owner,
                local: Some(collection),
            })
        }
        CollectionRef::Remote(uri) => {
            let remote = store::get_by_uri(db, uri)
                .await?
                .ok_or_else(|| Error::NotFound("collection".into()))?;
            let owner = account_endpoint(db, remote.owner_account_id)
                .await?
                .ok_or_else(|| Error::NotFound("collection owner".into()))?;
            Ok(TargetInfo {
                uri: remote.uri.clone(),
                owner,
                local: None,
            })
        }
    }
}

fn enabled(state: &AppState) -> Result<()> {
    if state.config().collections.enabled {
        Ok(())
    } else {
        Err(Error::NotFound("collection".into()))
    }
}

async fn require_local_account(db: &PgPool, account_id: i64) -> Result<AccountEndpoint> {
    let account = account_endpoint(db, account_id)
        .await?
        .ok_or_else(|| Error::NotFound("account".into()))?;
    if account.domain.is_some() {
        return Err(Error::Validation(
            "collection subscriber must be a local account".into(),
        ));
    }
    if !social::visibility::visible(db, account_id).await? {
        return Err(Error::NotFound("account".into()));
    }
    Ok(account)
}

async fn ensure_local_access(
    db: &PgPool,
    account_id: i64,
    collection: &CollectionRow,
    prospective_tier_a: bool,
    prospective_follows_owner: bool,
) -> Result<()> {
    if account_id != collection.account_id
        && social::visibility::pair_blocked(db, account_id, collection.account_id).await?
    {
        return Err(Error::NotFound("collection".into()));
    }
    let follows_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(account_id)
    .bind(collection.account_id)
    .fetch_one(db)
    .await?;
    let existing_tier_a: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM collection_follows \
         WHERE account_id = $1 AND collection_id = $2 AND transport = 'yonder' \
           AND accepted_at IS NOT NULL)",
    )
    .bind(account_id)
    .bind(collection.id)
    .fetch_one(db)
    .await?;
    let viewer = access::Viewer {
        is_owner: collection.account_id == account_id,
        // This service is local-only; `require_local_account` runs first.
        is_local: true,
        follows_owner: follows_owner || prospective_follows_owner,
        is_tier_a_subscriber: existing_tier_a || prospective_tier_a,
        access_revoked: false,
    };
    if access::can_view(&collection.visibility, viewer) {
        Ok(())
    } else {
        Err(Error::NotFound("collection".into()))
    }
}

fn follow_activity(
    follower_actor_id: &str,
    owner_actor_id: &str,
    collection_uri: &str,
    activity_id: &str,
) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": activity_id,
        "type": "Follow",
        "actor": follower_actor_id,
        "object": collection_uri,
        "to": [owner_actor_id],
    })
}

async fn deliver_to_owner(core: &ApCore, activity: &Value, owner: &AccountEndpoint) -> Result<()> {
    let inbox = owner
        .remote_inbox()
        .ok_or_else(|| Error::Internal("remote collection owner has no known inbox".into()))?;
    store_and_deliver(core, activity, &[inbox]).await
}

async fn send_tier_a_follow(
    state: &AppState,
    follower: &AccountEndpoint,
    target: &TargetInfo,
) -> Result<()> {
    let ap = state
        .ap
        .as_ref()
        .ok_or_else(|| Error::Internal("federation is disabled".into()))?;
    let activity_id = format!(
        "{}#collection-follows/{}",
        follower.actor_id,
        uuid::Uuid::new_v4()
    );
    let activity = follow_activity(
        &follower.actor_id,
        &target.owner.actor_id,
        &target.uri,
        &activity_id,
    );
    deliver_to_owner(&ap.core, &activity, &target.owner).await
}

async fn tier_a_undo_activity(
    db: &PgPool,
    follower: &AccountEndpoint,
    target: &TargetInfo,
) -> Result<Value> {
    let original_id: Option<String> = sqlx::query_scalar(
        "SELECT activity_id FROM activities \
         WHERE local AND type = 'Follow' AND actor_id = $1 AND object_id = $2 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&follower.actor_id)
    .bind(&target.uri)
    .fetch_optional(db)
    .await?;
    let mut inner = json!({
        "type": "Follow",
        "actor": follower.actor_id,
        "object": target.uri,
        "to": [target.owner.actor_id],
    });
    if let Some(id) = original_id {
        inner["id"] = json!(id);
    }
    Ok(json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{}#collection-unfollows/{}", follower.actor_id, uuid::Uuid::new_v4()),
        "type": "Undo",
        "actor": follower.actor_id,
        "object": inner,
        "to": [target.owner.actor_id],
    }))
}

async fn send_tier_a_undo_core(
    core: &ApCore,
    db: &PgPool,
    follower: &AccountEndpoint,
    target: &TargetInfo,
) -> Result<()> {
    let activity = tier_a_undo_activity(db, follower, target).await?;
    deliver_to_owner(core, &activity, &target.owner).await
}

async fn send_tier_a_undo(
    state: &AppState,
    follower: &AccountEndpoint,
    target: &TargetInfo,
) -> Result<()> {
    let ap = state
        .ap
        .as_ref()
        .ok_or_else(|| Error::Internal("federation is disabled".into()))?;
    send_tier_a_undo_core(&ap.core, &state.db, follower, target).await
}

/// Sever every collection subscription between two accounts, in both
/// directions. Blocking is a safety primitive rather than a relationship
/// preference, so this covers `yonder`, `actor` and `pull` rows alike.
/// Local subscribers withdrawing from a remote Tier-A collection get a
/// best-effort `Undo(Follow)`; the row delete is never contingent on
/// that federation side effect.
pub async fn sever_pair_subscriptions(
    db: &PgPool,
    ap: Option<&ApCore>,
    first_id: i64,
    second_id: i64,
) -> Result<u64> {
    let undo_rows = sqlx::query_as::<
        _,
        (
            i64,
            String,
            String,
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            Value,
        ),
    >(
        "SELECT cf.account_id, rc.uri, sub.actor_id, \
                owner.id, owner.username, owner.actor_id, owner.domain, owner.inbox, owner.actor_data \
         FROM collection_follows cf \
         JOIN remote_collections rc ON rc.id = cf.remote_collection_id \
         JOIN accounts sub ON sub.id = cf.account_id AND sub.domain IS NULL \
         JOIN accounts owner ON owner.id = rc.owner_account_id AND owner.domain IS NOT NULL \
         WHERE cf.transport = 'yonder' \
           AND ((cf.account_id = $1 AND rc.owner_account_id = $2) \
             OR (cf.account_id = $2 AND rc.owner_account_id = $1))",
    )
    .bind(first_id)
    .bind(second_id)
    .fetch_all(db)
    .await?;

    // The safety invariant is local and synchronous. Undo publication is
    // deliberately after the delete: a delivery failure must never leave
    // the blocked party's access row behind.
    let done = sqlx::query(
        "DELETE FROM collection_follows cf \
         WHERE (cf.account_id = $1 AND ( \
                   EXISTS (SELECT 1 FROM collections c \
                           WHERE c.id = cf.collection_id AND c.account_id = $2) \
                   OR EXISTS (SELECT 1 FROM remote_collections rc \
                              WHERE rc.id = cf.remote_collection_id \
                                AND rc.owner_account_id = $2))) \
            OR (cf.account_id = $2 AND ( \
                   EXISTS (SELECT 1 FROM collections c \
                           WHERE c.id = cf.collection_id AND c.account_id = $1) \
                   OR EXISTS (SELECT 1 FROM remote_collections rc \
                              WHERE rc.id = cf.remote_collection_id \
                                AND rc.owner_account_id = $1)))",
    )
    .bind(first_id)
    .bind(second_id)
    .execute(db)
    .await?;

    if let Some(core) = ap {
        for (
            subscriber_id,
            uri,
            subscriber_actor,
            owner_id,
            owner_username,
            owner_actor,
            owner_domain,
            owner_inbox,
            owner_data,
        ) in undo_rows
        {
            let subscriber = AccountEndpoint {
                id: subscriber_id,
                username: String::new(),
                actor_id: subscriber_actor,
                domain: None,
                inbox: None,
                actor_data: Value::Null,
            };
            let owner = AccountEndpoint {
                id: owner_id,
                username: owner_username,
                actor_id: owner_actor,
                domain: owner_domain,
                inbox: owner_inbox,
                actor_data: owner_data,
            };
            if let Err(e) = crate::activitypub::delivery::cancel_pending_follow_deliveries(
                db,
                &subscriber.actor_id,
                &uri,
            )
            .await
            {
                tracing::warn!(error = %e, "pending collection Follow cancellation failed");
            }
            let target = TargetInfo {
                uri,
                owner,
                local: None,
            };
            if let Err(e) = send_tier_a_undo_core(core, db, &subscriber, &target).await {
                tracing::warn!(error = %e, "collection block-severance Undo publish failed");
            }
        }
    }
    Ok(done.rows_affected())
}

async fn owner_relationship_exists(db: &PgPool, account_id: i64, owner_id: i64) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2) \
         OR EXISTS(SELECT 1 FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(account_id)
    .bind(owner_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

async fn ensure_actor_follow(state: &AppState, account_id: i64, owner_id: i64) -> Result<()> {
    if account_id == owner_id || owner_relationship_exists(&state.db, account_id, owner_id).await? {
        return Ok(());
    }
    social::follows::follow(
        state,
        account_id,
        owner_id,
        social::FollowOpts {
            collection_only: true,
            ..social::FollowOpts::default()
        },
    )
    .await?;
    Ok(())
}

async fn collection_only_relationship(db: &PgPool, account_id: i64, owner_id: i64) -> Result<bool> {
    let follow: Option<bool> = sqlx::query_scalar(
        "SELECT collection_only FROM follows \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(account_id)
    .bind(owner_id)
    .fetch_optional(db)
    .await?;
    if let Some(flag) = follow {
        return Ok(flag);
    }
    Ok(sqlx::query_scalar::<_, Option<bool>>(
        "SELECT collection_only FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(account_id)
    .bind(owner_id)
    .fetch_optional(db)
    .await?
    .flatten()
    .unwrap_or(false))
}

async fn cleanup_actor_edge_if_unused(
    state: &AppState,
    account_id: i64,
    owner_id: i64,
) -> Result<()> {
    let remaining =
        relationships::has_actor_collection_subscriptions(&state.db, account_id, owner_id).await?;
    if !remaining && collection_only_relationship(&state.db, account_id, owner_id).await? {
        social::follows::unfollow(state, account_id, owner_id).await?;
    }
    Ok(())
}

/// Subscribe `account_id` to `target` over `transport`
/// (`yonder`, `actor` or `pull`).
pub async fn subscribe(
    state: &AppState,
    account_id: i64,
    target: CollectionRef,
    transport: &str,
) -> Result<CollectionFollowRow> {
    enabled(state)?;
    if !matches!(transport, "yonder" | "actor" | "pull") {
        return Err(Error::Validation("invalid collection transport".into()));
    }
    let config = state.config();
    let subscriber = require_local_account(&state.db, account_id).await?;
    let info = target_info(&state.db, &config, &target).await?;
    if account_id != info.owner.id
        && social::visibility::pair_blocked(&state.db, account_id, info.owner.id).await?
    {
        return Err(Error::NotFound("collection".into()));
    }
    let previous = store::follow_for(&state.db, account_id, &target).await?;

    // Validate the complete requested state before touching the wire.
    // In particular, a bogus replacement transport must never cause a
    // real Undo of the working Tier-A subscription.
    match transport {
        "yonder" => {
            if let Some(collection) = &info.local {
                // A local Tier-A row is active immediately, so evaluate
                // follower-only access as it will exist after the insert;
                // private collections still admit only their owner.
                ensure_local_access(&state.db, account_id, collection, true, false).await?;
            }
        }
        "actor" => {
            if let Some(collection) = &info.local {
                // Tier B derives an owner-actor follow, so evaluate a
                // follower-only collection with that prospective audience
                // membership. Private collections still admit only their
                // owner and stay indistinguishable to everyone else.
                ensure_local_access(&state.db, account_id, collection, false, true).await?;
            }
        }
        "pull" if info.is_local() => {
            return Err(Error::Validation(
                "pull subscriptions require a remote collection".into(),
            ));
        }
        _ => {}
    }

    let accepted = transport != "yonder" || info.is_local();
    let row = store::upsert_follow(&state.db, account_id, &target, transport, accepted).await?;

    // Only the replacement transport's own side effect is allowed to
    // reject the transition. On failure restore the exact prior intent
    // row (or remove the new one), so a failed network write never
    // silently discards a working subscription.
    let side_effect = match transport {
        "yonder" if !info.is_local() => send_tier_a_follow(state, &subscriber, &info).await,
        "actor" => ensure_actor_follow(state, account_id, info.owner.id).await,
        _ => Ok(()),
    };
    if let Err(e) = side_effect {
        if let Some(previous) = &previous {
            if let Err(restore) = store::upsert_follow(
                &state.db,
                account_id,
                &target,
                &previous.transport,
                previous.accepted_at.is_some(),
            )
            .await
            {
                tracing::warn!(error = %restore, "collection subscription restore failed");
            }
        } else if let Err(remove) = store::remove_follow(&state.db, account_id, &target).await {
            tracing::warn!(error = %remove, "collection subscription rollback failed");
        }
        if transport == "actor"
            && !previous
                .as_ref()
                .is_some_and(|row| row.transport == "actor")
        {
            if let Err(cleanup) =
                cleanup_actor_edge_if_unused(state, account_id, info.owner.id).await
            {
                tracing::warn!(error = %cleanup, "collection actor-edge cleanup failed");
            }
        }
        return Err(e);
    }

    // Once the replacement transport is fully live, unwind the transport
    // it replaced. Undo failure is audit noise: the local transition is
    // already correct and must not be rolled back after the new state
    // became authoritative.
    if previous
        .as_ref()
        .is_some_and(|row| row.transport == "actor" && transport != "actor")
    {
        cleanup_actor_edge_if_unused(state, account_id, info.owner.id).await?;
    }
    if previous
        .as_ref()
        .is_some_and(|row| row.transport == "yonder" && row.transport != transport)
        && !info.is_local()
    {
        if let Err(e) = send_tier_a_undo(state, &subscriber, &info).await {
            tracing::warn!(error = %e, "collection transport-change Undo publish failed");
        }
    }
    Ok(row)
}

/// Remove `account_id`'s subscription to `target`.
pub async fn unsubscribe(state: &AppState, account_id: i64, target: CollectionRef) -> Result<()> {
    enabled(state)?;
    let config = state.config();
    let subscriber = require_local_account(&state.db, account_id).await?;
    let Some(existing) = store::follow_for(&state.db, account_id, &target).await? else {
        return Ok(());
    };
    let info = target_info(&state.db, &config, &target).await?;
    if !store::remove_follow(&state.db, account_id, &target).await? {
        return Ok(());
    }

    match existing.transport.as_str() {
        "yonder" if !info.is_local() => {
            if let Err(e) = send_tier_a_undo(state, &subscriber, &info).await {
                // The local subscription is already correct; like ordinary
                // unfollow federation, a failed Undo is audit noise rather
                // than a reason to resurrect it.
                tracing::warn!(error = %e, "collection Undo(Follow) publish failed");
            }
        }
        "actor" => {
            cleanup_actor_edge_if_unused(state, account_id, info.owner.id).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Local account ids with an accepted `yonder` or `actor` subscription
/// matching `collection`.
pub async fn matching_subscribers(db: &PgPool, collection: &CollectionRef) -> Result<Vec<i64>> {
    match collection {
        CollectionRef::Local(id) => store::accepted_subscribers(db, *id).await,
        CollectionRef::Remote(uri) => {
            let Some(remote) = store::get_by_uri(db, uri).await? else {
                return Ok(Vec::new());
            };
            store::accepted_remote_subscribers(db, remote.id).await
        }
    }
}

/// Auto-boost `status_id` for every local subscriber of `collection`
/// and annotate each boost with the collection it came from.
///
/// The boost helper is itself idempotent and refuses statuses the
/// subscriber may not boost; those expected refusals are skips, while
/// unexpected errors are logged so one subscriber never blocks the rest.
pub async fn boost_matching_subscribers(
    ctx: &PostContext,
    collection: &CollectionRef,
    status_id: i64,
) -> Result<()> {
    let subscribers = matching_subscribers(&ctx.db, collection).await?;
    if subscribers.is_empty() {
        return Ok(());
    }
    let (collection_id, remote_collection_id) = match collection {
        CollectionRef::Local(id) => (Some(*id), None),
        CollectionRef::Remote(uri) => {
            let remote = store::get_by_uri(&ctx.db, uri)
                .await?
                .ok_or_else(|| Error::NotFound("remote collection".into()))?;
            (None, Some(remote.id))
        }
    };
    let Some(status) = posts::load_any(&ctx.db, status_id).await? else {
        return Ok(());
    };
    if status.tombstone {
        return Ok(());
    }
    if !matches!(status.visibility.as_str(), "public" | "unlisted") {
        // Boosts are public artifacts, so narrower collection items cannot
        // use one as their delivery vehicle. Put the original status into
        // only those subscribers' home indexes whose ordinary visibility
        // rules already permit it; the home read predicate re-checks both
        // the collection source and that visibility on every page.
        let visible = posts::viewers_who_can_see(&ctx.db, &status, &subscribers).await?;
        let mut visible: Vec<i64> = visible.into_iter().collect();
        visible.sort_unstable();
        if let Err(e) = crate::timelines::fanout::add_to_accounts(
            &ctx.db,
            &ctx.redis,
            &ctx.config.timelines,
            status_id,
            &visible,
        )
        .await
        {
            // Like ordinary fan-out, the Redis home index is only an
            // accelerator: reads revalidate through SQL and must never
            // make collection ingestion fail.
            tracing::warn!(status_id, error = %e, "collection home-index delivery failed");
        }
        return Ok(());
    }
    for account_id in subscribers {
        match boost::reblog_for_subscription(ctx, account_id, status_id).await {
            Ok(boost_row) => {
                let result = sqlx::query(
                    "INSERT INTO status_collection_refs \
                         (status_id, collection_id, remote_collection_id) \
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(boost_row.id)
                .bind(collection_id)
                .bind(remote_collection_id)
                .execute(&ctx.db)
                .await;
                if let Err(e) = result {
                    tracing::warn!(error = %e, "collection boost annotation failed");
                }
            }
            Err(Error::Validation(e)) => {
                tracing::debug!(account_id, reason = %e, "subscription boost skipped");
            }
            Err(e) => {
                tracing::warn!(account_id, error = %e, "subscription boost failed");
            }
        }
    }
    Ok(())
}
