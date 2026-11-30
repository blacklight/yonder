//! Small core-only publishing helpers for group federation.
//!
//! Inbound processing runs inside pubby's synchronous `on_activity`
//! hook with only [`ApCore`] available, so it cannot resolve a
//! `MultiActorHandler` and call `delivery::publish`. These helpers use
//! the same durable primitives pubby ultimately uses: an `activities`
//! row plus per-recipient rows in the delivery ledger. Outbound code
//! that does have an [`crate::activitypub::ApContext`] should prefer
//! the normal `delivery::publish` path.

use serde_json::Value;

use crate::{activitypub::ApCore, Result};

/// Store `activity` as a local activity and enqueue delivery to every
/// remote inbox in `recipient_inboxes`. Activity ids are immutable once
/// stored — a replay with altered bytes does not rewrite a document this
/// instance may already have delivered — while ledger uniqueness still
/// makes retries and redelivered ingests idempotent.
pub async fn store_and_deliver(
    core: &ApCore,
    activity: &Value,
    recipient_inboxes: &[String],
) -> Result<()> {
    let activity_id = activity
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crate::Error::Validation("activity lacks an id".to_string()))?;
    let kind = activity
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let actor = activity
        .get("actor")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let object = activity.get("object").cloned().unwrap_or(Value::Null);
    let (object_id, object_type) = match &object {
        Value::String(s) => (s.clone(), String::new()),
        Value::Object(m) => (
            m.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            m.get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        _ => (String::new(), String::new()),
    };
    let to = super::context::ref_urls(activity.get("to"));
    let cc = super::context::ref_urls(activity.get("cc"));
    let audience: Vec<String> = to
        .iter()
        .chain(cc.iter())
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let published = activity
        .get("published")
        .and_then(pubby_sdk::model::parse_dt);
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object_id, object_type, object, \
             to_recipients, cc_recipients, audience, local, published_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,true,$10) \
         ON CONFLICT (activity_id) DO NOTHING",
    )
    .bind(activity_id)
    .bind(kind)
    .bind(actor)
    .bind(&object_id)
    .bind(&object_type)
    .bind(activity)
    .bind(&to)
    .bind(&cc)
    .bind(&audience)
    .bind(published)
    .execute(&core.db)
    .await?;

    for inbox in recipient_inboxes {
        if inbox.is_empty() {
            continue;
        }
        crate::activitypub::delivery::enqueue_delivery(core, inbox, activity).await?;
    }
    Ok(())
}

/// Remote follower inbox URLs for a local group. Shared inbox URLs win
/// over actor inboxes; duplicates collapse before delivery.
pub async fn remote_follower_inboxes(core: &ApCore, group_account_id: i64) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT COALESCE( \
             NULLIF(a.actor_data->'endpoints'->>'sharedInbox', ''), \
             NULLIF(a.inbox, ''), \
             NULLIF(a.actor_data->>'inbox', ''), \
             '' \
         ) FROM follows f JOIN accounts a ON a.id = f.account_id \
         WHERE f.target_account_id=$1 AND a.domain IS NOT NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(group_account_id)
    .fetch_all(&core.db)
    .await?;
    Ok(rows.into_iter().filter(|u| !u.is_empty()).collect())
}

/// The best inbox we know for one remote actor.
pub async fn actor_inbox(core: &ApCore, account_id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT COALESCE( \
             NULLIF(a.actor_data->'endpoints'->>'sharedInbox', ''), \
             NULLIF(a.inbox, ''), \
             NULLIF(a.actor_data->>'inbox', '') \
         ) FROM accounts a WHERE a.id=$1",
    )
    .bind(account_id)
    .fetch_optional(&core.db)
    .await?
    .flatten())
}
