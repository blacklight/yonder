//! Inbound interaction activities — `Like`, `Announce`, `EmojiReact`
//! and their `Undo`s, wired into `activitypub::incoming::on_activity_fn`
//! (the hook runs after signature verification, before pubby's
//! dispatch).
//!
//! `Like`s, bare-object `Announce`s and their `Undo`s answer
//! [`PassThrough`] so pubby's generic `interactions`-table bookkeeping
//! (and the `on_interaction_received` → `NotificationFanout` fan-out it
//! already drives) keeps running. Group Announces wrapping nested
//! activities are consumed by the Threadiverse trust pipeline instead.
//! `EmojiReact` — unknown to pubby's
//! `ActivityType` — is consumed here (`Handled`), including
//! `Undo(EmojiReact)` which pubby's Undo arm would silently drop.
//! `Accept` answers carrying a `QuoteAuthorization` (the reply to our
//! outbound FEP-044f `QuoteRequest`) are recorded and `Handled`.
//! `Accept`/`Reject` wrapping a `Follow` settle outbound follow requests
//! here so unaddressed shared-inbox responses still resolve.
//!
//! Guards: every arm only touches *local* statuses (remote-to-remote
//! interactions are not our business) and actors blocked by the
//! target's author are dropped silently.

use std::sync::Arc;

use pubby_sdk::{Activity, ActivityDisposition, ActivityPubStorage};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::activitypub::{actors::sync_block, ApCore};
use crate::jobs::JobKind;
use crate::Result;

use super::{is_blocked, object_uri};

/// Entry point from `on_activity_fn`. Errors log and pass through —
/// a broken side-effect must not drop the activity.
pub fn handle(
    core: &Arc<ApCore>,
    activity: &Activity,
    raw: &Value,
) -> pubby_sdk::Result<ActivityDisposition> {
    let outcome = sync_block(inner(core, activity, raw));
    match outcome {
        Ok(d) => Ok(d),
        Err(e) => {
            tracing::warn!(
                error = %e,
                activity_type = %activity.activity_type,
                "inbound interaction handling failed; passing through"
            );
            Ok(ActivityDisposition::PassThrough)
        }
    }
}

async fn inner(
    core: &Arc<ApCore>,
    activity: &Activity,
    raw: &Value,
) -> Result<ActivityDisposition> {
    match activity.activity_type.as_str() {
        "Like" => {
            like_inbound(core, activity, raw).await?;
            Ok(ActivityDisposition::PassThrough)
        }
        "Dislike" => {
            dislike_inbound(core, activity, raw).await?;
            Ok(ActivityDisposition::PassThrough)
        }
        "Announce" => {
            // Nested activity payloads (`Create`, `Update`, votes and
            // moderation verbs) are consumed by the group trust pipeline:
            // pubby must not bookkeep the wrapper as a boost of the inner
            // activity id. Bare object/URI Announces still pass through so
            // ordinary interaction bookkeeping and notification fan-out run.
            let nested_group_payload = matches!(
                crate::groups::announce::classify(activity),
                crate::groups::announce::Announced::Content {
                    create: Some(_),
                    ..
                } | crate::groups::announce::Announced::Interaction { .. }
            );
            if announce_inbound(core, activity, raw).await? && nested_group_payload {
                Ok(ActivityDisposition::Handled)
            } else {
                Ok(ActivityDisposition::PassThrough)
            }
        }
        "EmojiReact" => {
            react_inbound(core, activity, raw).await?;
            Ok(ActivityDisposition::Handled)
        }
        "Undo" => undo_inbound(core, activity, raw).await,
        "Accept" => accept_inbound(core, raw).await,
        "Reject" => reject_inbound(core, raw).await,
        _ => Ok(ActivityDisposition::PassThrough),
    }
}

/// The local status `uri` resolves to — `None` for remote targets,
/// tombstones and unknown objects (all no-ops).
async fn local_target(core: &ApCore, uri: &str) -> Result<Option<crate::posts::StatusRow>> {
    let status = crate::posts::load_by_uri(&core.db, uri).await?;
    Ok(status.filter(|s| s.local && !s.tombstone))
}

/// The remote actor's `accounts` row id via the epic-12 upsert;
/// `None` when the row can't be resolved.
async fn ensure_actor_account(core: &ApCore, actor_url: &str) -> Result<Option<i64>> {
    match crate::posts::remote::ensure_account(core, actor_url).await {
        Ok(id) => Ok(Some(id)),
        Err(e) => {
            tracing::warn!(error = %e, actor = %actor_url, "actor account upsert failed");
            Ok(None)
        }
    }
}

/// Whether the target's author blocks the actor — blocked inbound
/// interactions drop silently.
async fn blocked_on_target(db: &PgPool, target_author: i64, actor: i64) -> Result<bool> {
    is_blocked(db, target_author, actor).await
}

async fn like_inbound(core: &ApCore, activity: &Activity, raw: &Value) -> Result<()> {
    let Some(uri) = object_uri(raw.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    if blocked_on_target(&core.db, target.account_id, actor).await? {
        return Ok(());
    }
    let mut tx = core.db.begin().await?;
    super::vote::lock_pair(&mut tx, actor, target.id).await?;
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
    Ok(())
}

async fn dislike_inbound(core: &ApCore, activity: &Activity, raw: &Value) -> Result<()> {
    let Some(uri) = object_uri(raw.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    if blocked_on_target(&core.db, target.account_id, actor).await? {
        return Ok(());
    }
    // A verified local community's downvote policy applies to federated
    // voters too. Remote actors can satisfy `all` and (when they follow
    // the community) `subscribed`; they can never satisfy `local` on a
    // Yonder-hosted group. Unverified audience claims do not install a
    // policy owner, so non-group local statuses keep the ordinary
    // inbound vote behavior.
    if let Some(group) = super::vote::vote_group(&core.db, &target).await? {
        if group.local {
            let subscribed =
                super::vote::account_follows_group(&core.db, actor, group.account_id).await?;
            if !super::vote::inbound_remote_downvote_allowed(&group.policy, subscribed) {
                return Ok(());
            }
        }
    }
    let mut tx = core.db.begin().await?;
    super::vote::lock_pair(&mut tx, actor, target.id).await?;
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
    Ok(())
}

async fn announce_inbound(core: &ApCore, activity: &Activity, raw: &Value) -> Result<bool> {
    // Threadiverse group Announces have their own trust pipeline. A
    // recognized one never falls through to the ordinary boost path —
    // embedded content, non-content interactions and boost-row writes
    // each follow the group rules instead.
    if crate::groups::announce::ingest_announce(core, activity).await? {
        return Ok(true);
    }
    let Some(uri) = object_uri(raw.get("object")) else {
        return Ok(false);
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(false);
    };
    // Reblog-of-reblog normalizes to the original.
    let target = match target.reblog_of_id {
        Some(orig) => crate::posts::load(&core.db, orig)
            .await?
            .filter(|s| s.local && !s.tombstone)
            .unwrap_or(target),
        None => target,
    };
    // Mastodon boost semantics: only world-readable targets can be
    // re-shared. Without this gate a remote Announce of a followers-only
    // or instance-local post would write a boost row and fan it out to
    // the announcer's followers — a privacy leak through any booster.
    if !matches!(target.visibility.as_str(), "public" | "unlisted") {
        return Ok(false);
    }
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(false);
    };
    if blocked_on_target(&core.db, target.account_id, actor).await? {
        return Ok(false);
    }
    let mut tx = core.db.begin().await?;
    let boost_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO statuses (id, account_id, content, content_html, content_type, visibility, \
             local, reblog_of_id, uri, url, created_at) \
         VALUES (timestamp_id('statuses', LEAST(COALESCE($5, now()), now())), \
                 $1,'','','text/plain',$6,false,$2,$3,$4, \
                 LEAST(COALESCE($5, now()), now())) \
         ON CONFLICT (account_id, reblog_of_id) WHERE reblog_of_id IS NOT NULL AND NOT tombstone \
         DO NOTHING RETURNING id",
    )
    .bind(actor)
    .bind(target.id)
    .bind(if activity.id.is_empty() {
        None
    } else {
        Some(activity.id.clone())
    })
    .bind(&uri)
    .bind(activity.published)
    .bind(&target.visibility)
    .fetch_optional(&mut *tx)
    .await?;
    if boost_id.is_some() {
        sqlx::query("UPDATE statuses SET reblogs_count = reblogs_count + 1 WHERE id = $1")
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if let Some(boost_id) = boost_id {
        crate::search::index::enqueue_index(&core.dispatcher, &core.config, "status", boost_id)
            .await;
        // A remote Announce is a status row like any other boost —
        // it fans out to the remote actor's local followers.
        crate::timelines::fanout::enqueue(&core.dispatcher, boost_id).await;
        if let Ok(Some(boost)) = crate::posts::load(&core.db, boost_id).await {
            let ctx = crate::timelines::stream::post_ctx_for_core(core);
            crate::timelines::stream::publish_update(&ctx, &boost).await;
        }
    }
    Ok(false)
}

async fn undo_inbound(
    core: &ApCore,
    activity: &Activity,
    raw: &Value,
) -> Result<ActivityDisposition> {
    let inner = raw.get("object").cloned().unwrap_or(Value::Null);
    let inner_type = inner
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    match inner_type {
        "Like" => {
            undo_like_inbound(core, activity, &inner).await?;
            Ok(ActivityDisposition::PassThrough)
        }
        "Dislike" => {
            undo_dislike_inbound(core, activity, &inner).await?;
            Ok(ActivityDisposition::PassThrough)
        }
        "Announce" => {
            undo_announce_inbound(core, activity, &inner).await?;
            Ok(ActivityDisposition::PassThrough)
        }
        "EmojiReact" => {
            undo_react_inbound(core, activity, &inner).await?;
            Ok(ActivityDisposition::Handled)
        }
        "Join" => {
            // `Undo{Join}` on an event is the joiner's Leave
            // (FEP-8a8e §7.1); non-event joins pass through. The
            // verified signer (`activity.actor`) is authoritative —
            // the embedded Join's self-asserted actor is not.
            if sync_block(crate::events::inbound::handle_undo_join(
                core, activity, &inner,
            ))? {
                return Ok(ActivityDisposition::Handled);
            }
            Ok(ActivityDisposition::PassThrough)
        }
        _ => Ok(ActivityDisposition::PassThrough),
    }
}

async fn undo_like_inbound(core: &ApCore, activity: &Activity, inner: &Value) -> Result<()> {
    let Some(uri) = object_uri(inner.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    let mut tx = core.db.begin().await?;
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
    Ok(())
}

async fn undo_dislike_inbound(core: &ApCore, activity: &Activity, inner: &Value) -> Result<()> {
    let Some(uri) = object_uri(inner.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    let mut tx = core.db.begin().await?;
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
    Ok(())
}

async fn undo_announce_inbound(core: &ApCore, activity: &Activity, inner: &Value) -> Result<()> {
    // The boost row stores the canonical Announce id, so an Undo naming
    // either variant of a group Announce resolves to the same row.
    let raw_id = inner.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    let inner_id = crate::groups::announce::canonical_announce_id(raw_id);
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    // Prefer the boost row's uri (the stored Announce id); fall back
    // to the (actor, target) pair.
    let boost_id: Option<i64> = if !inner_id.is_empty() {
        sqlx::query_scalar(
            "SELECT id FROM statuses WHERE account_id = $1 AND uri = $2 AND NOT tombstone",
        )
        .bind(actor)
        .bind(inner_id)
        .fetch_optional(&core.db)
        .await?
    } else {
        None
    };
    let boost_id = match boost_id {
        Some(id) => Some(id),
        None => match object_uri(inner.get("object")) {
            Some(uri) => match local_target(core, &uri).await? {
                Some(target) => {
                    sqlx::query_scalar(
                        "SELECT id FROM statuses \
                         WHERE account_id = $1 AND reblog_of_id = $2 AND NOT tombstone",
                    )
                    .bind(actor)
                    .bind(target.id)
                    .fetch_optional(&core.db)
                    .await?
                }
                None => None,
            },
            None => None,
        },
    };
    let Some(boost_id) = boost_id else {
        return Ok(());
    };
    let boost = crate::posts::load_any(&core.db, boost_id)
        .await?
        .ok_or_else(|| crate::Error::NotFound("boost".into()))?;
    let mut tx = core.db.begin().await?;
    // Decrement only when the tombstone transition wins — a duplicate
    // or racing `Undo` must not double-count.
    let tombstoned = sqlx::query(
        "UPDATE statuses SET tombstone = true, updated_at = now() \
         WHERE id = $1 AND NOT tombstone",
    )
    .bind(boost.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if tombstoned > 0 {
        if let Some(target_id) = boost.reblog_of_id {
            sqlx::query(
                "UPDATE statuses SET reblogs_count = GREATEST(reblogs_count - 1, 0) WHERE id = $1",
            )
            .bind(target_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("DELETE FROM status_groups WHERE status_id = $1")
            .bind(boost.id)
            .execute(&mut *tx)
            .await?;
        crate::notifications::delete_for_status(&mut *tx, boost.id).await?;
    }
    tx.commit().await?;
    if tombstoned > 0 {
        crate::search::index::enqueue_remove(&core.dispatcher, &core.config, "status", boost.id)
            .await;
        crate::timelines::fanout::remove_quiet(
            &core.db,
            &core.redis,
            &core.config.timelines,
            boost.id,
            boost.account_id,
        )
        .await;
        crate::timelines::stream::publish_delete(&core.db, &core.bus, &boost).await;
    }
    Ok(())
}

async fn react_inbound(core: &ApCore, activity: &Activity, raw: &Value) -> Result<()> {
    let Some(uri) = object_uri(raw.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let emoji_raw = raw
        .get("content")
        .or_else(|| raw.get("_misskey_reaction"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let Some(emoji) = super::reactions::parse_emoji_inbound(&core.db, emoji_raw).await else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    if blocked_on_target(&core.db, target.account_id, actor).await? {
        return Ok(());
    }
    let inserted = sqlx::query(
        "INSERT INTO emoji_reactions (account_id, status_id, emoji, custom_emoji_id) \
         VALUES ($1,$2,$3,$4) \
         ON CONFLICT (account_id, status_id, emoji) DO NOTHING",
    )
    .bind(actor)
    .bind(target.id)
    .bind(&emoji.name)
    .bind(emoji.custom_emoji_id)
    .execute(&core.db)
    .await?
    .rows_affected();
    // Pubby never sees EmojiReact, so the notification event is
    // ours to emit — but only once: a replayed EmojiReact is a no-op.
    if inserted > 0 {
        super::emit_notification_event(
            &core.db,
            &core.dispatcher,
            "emoji_reaction",
            actor,
            Some(target.id),
            target.account_id,
        )
        .await;
    }
    Ok(())
}

async fn undo_react_inbound(core: &ApCore, activity: &Activity, inner: &Value) -> Result<()> {
    let Some(uri) = object_uri(inner.get("object")) else {
        return Ok(());
    };
    let Some(target) = local_target(core, &uri).await? else {
        return Ok(());
    };
    let emoji_raw = inner
        .get("content")
        .or_else(|| inner.get("_misskey_reaction"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let Some(emoji) = super::reactions::parse_emoji_inbound(&core.db, emoji_raw).await else {
        return Ok(());
    };
    let Some(actor) = ensure_actor_account(core, &activity.actor).await? else {
        return Ok(());
    };
    sqlx::query(
        "DELETE FROM emoji_reactions \
         WHERE account_id = $1 AND status_id = $2 AND emoji = $3",
    )
    .bind(actor)
    .bind(target.id)
    .bind(&emoji.name)
    .execute(&core.db)
    .await?;
    Ok(())
}

/// `Accept` carrying a `QuoteAuthorization` `result` — the reply to
/// our outbound `QuoteRequest`. Recorded in `quote_authorizations`
/// (future consent-gating reads it); no quote is withheld today.
async fn accept_inbound(core: &ApCore, raw: &Value) -> Result<ActivityDisposition> {
    if let Some(object) = follow_response_object(core, raw).await? {
        if let Some(remote_actor) = follow_response_remote_actor(raw, &object) {
            settle_outbound_follow(core, &object, &remote_actor, true).await?;
            if let Err(e) = follow_accept_backfill(core, &object).await {
                tracing::warn!(error = %e, "follow-accept backfill enqueue failed");
            }
        }
        return Ok(ActivityDisposition::Handled);
    }
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    let is_quote_accept = object
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("QuoteRequest"));
    if !is_quote_accept {
        return Ok(ActivityDisposition::PassThrough);
    }
    let Some(result_id) = raw
        .get("result")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return Ok(ActivityDisposition::Handled);
    };
    let instrument_uri = object_uri(object.get("instrument"));
    let quoted_uri = object_uri(object.get("object"));
    let mut doc = json!({
        "id": result_id,
        "type": "QuoteAuthorization",
        "seen_in_accept": raw.get("id").and_then(|v| v.as_str()),
    });
    if let Some(uri) = &instrument_uri {
        doc["interactingObject"] = json!(uri);
    }
    if let Some(uri) = &quoted_uri {
        doc["interactionTarget"] = json!(uri);
    }
    core.storage
        .store_quote_authorization(&result_id, &doc)
        .map_err(crate::Error::Federation)?;

    // The reply to our outbound QuoteRequest: match the instrument back
    // to the local quoting status and queue the approval stamp + Update.
    if let (Some(instrument), Some(quoted)) = (instrument_uri, quoted_uri) {
        if let Some(status) = local_target(core, &instrument).await? {
            let target = crate::posts::quote_target_uri(&core.db, &status).await?;
            if target.as_deref() == Some(quoted.as_str()) {
                if let Err(e) = core
                    .dispatcher
                    .enqueue(
                        JobKind::QuoteAuthorization,
                        json!({
                            "status_id": status.id,
                            "authorization_uri": result_id,
                            "quoted_uri": quoted,
                        }),
                    )
                    .await
                {
                    tracing::warn!(status_id = status.id, error = %e, "quote authorization enqueue failed");
                }
            }
        }
    }
    Ok(ActivityDisposition::Handled)
}

async fn reject_inbound(core: &ApCore, raw: &Value) -> Result<ActivityDisposition> {
    if let Some(object) = follow_response_object(core, raw).await? {
        if let Some(remote_actor) = follow_response_remote_actor(raw, &object) {
            settle_outbound_follow(core, &object, &remote_actor, false).await?;
        }
        return Ok(ActivityDisposition::Handled);
    }
    Ok(ActivityDisposition::PassThrough)
}

/// The `Follow` an `Accept`/`Reject` answers — either embedded in
/// `object` or referenced by id. Referenced Follows are resolved
/// against our own published activities only; a remote object is
/// never fetched for this.
async fn follow_response_object(core: &ApCore, raw: &Value) -> Result<Option<Value>> {
    let object = raw.get("object").cloned().unwrap_or(Value::Null);
    if is_follow_object(&object) {
        return Ok(Some(object));
    }
    let Some(uri) = object_uri(Some(&object)) else {
        return Ok(None);
    };
    let doc: Option<Value> = sqlx::query_scalar(
        "SELECT object FROM activities \
         WHERE activity_id = $1 AND local AND type = 'Follow'",
    )
    .bind(&uri)
    .fetch_optional(&core.db)
    .await?;
    Ok(doc.filter(is_follow_object))
}

fn is_follow_object(object: &Value) -> bool {
    object
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("Follow"))
}

/// The remote followee an `Accept`/`Reject` answers for — only when the
/// response actor is the same actor the embedded `Follow` targeted.
fn follow_response_remote_actor(raw: &Value, object: &Value) -> Option<String> {
    let actor = object_uri(raw.get("actor"))?;
    let target = object_uri(object.get("object"))?;
    (actor == target).then_some(target)
}

/// Settle a local→remote `Follow` from an `Accept`/`Reject`. Shared
/// inboxes can deliver these without a local addressee, so the resolved
/// handler may be the instance actor and pubby's own settlement never
/// runs; the pending row's direction (`account_id` local, target remote)
/// keeps inbound `follow_requests` untouched.
async fn settle_outbound_follow(
    core: &ApCore,
    object: &Value,
    remote_actor: &str,
    accepted: bool,
) -> Result<()> {
    let Some(local_actor) = object_uri(object.get("actor")) else {
        return Ok(());
    };
    let Some(local_id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NULL",
    )
    .bind(&local_actor)
    .fetch_optional(&core.db)
    .await?
    else {
        return Ok(());
    };
    let mut tx = core.db.begin().await?;
    let target_id: Option<i64> = sqlx::query_scalar(
        "DELETE FROM follow_requests \
         WHERE account_id = $1 \
           AND target_account_id = ( \
               SELECT id FROM accounts WHERE actor_id = $2 AND domain IS NOT NULL \
           ) \
         RETURNING target_account_id",
    )
    .bind(local_id)
    .bind(remote_actor)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(target_id) = target_id else {
        return Ok(());
    };
    if accepted {
        sqlx::query(
            "INSERT INTO follows (account_id, target_account_id) VALUES ($1, $2) \
             ON CONFLICT (account_id, target_account_id) DO NOTHING",
        )
        .bind(local_id)
        .bind(target_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Resolve a `Follow` `Accept`'s actor pair — the inner `Follow`'s
/// `actor` is our local follower, its `object` the remote followee —
/// and enqueue the follower's home-feed backfill delayed (the `follows`
/// row lands around this hook, same deferral as `FollowEvent`).
async fn follow_accept_backfill(core: &ApCore, object: &Value) -> Result<()> {
    const BACKFILL_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    let Some(local_actor) = object_uri(object.get("actor")) else {
        return Ok(());
    };
    let Some(remote_actor) = object_uri(object.get("object")) else {
        return Ok(());
    };
    let pair: Option<(i64, i64)> = sqlx::query_as(
        "SELECT f.id, t.id FROM accounts f, accounts t \
         WHERE f.actor_id = $1 AND f.domain IS NULL AND t.actor_id = $2",
    )
    .bind(local_actor)
    .bind(&remote_actor)
    .fetch_optional(&core.db)
    .await?;
    let Some((follower, followee)) = pair else {
        return Ok(());
    };
    crate::timelines::fanout::enqueue_backfill_delayed(
        &core.dispatcher,
        follower,
        followee,
        BACKFILL_DELAY,
    )
    .await;
    Ok(())
}
