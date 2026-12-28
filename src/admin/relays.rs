//! Relay administration (epic 22) over the `relays` table created in
//! migration `0005`. Fan-out itself already lives in
//! `activitypub::delivery::enqueue_delivery` — public activities get a
//! `deliveries` ledger row per relay in `state = 'accepted'`, gated on
//! `federation.allow_relays`.
//!
//! Subscription follows the Mastodon-style relay protocol (FEP-ae0c):
//! `authorize` sends a `Follow` (object = the Public pseudo-collection,
//! no addressing) from the instance actor to the relay inbox and moves
//! the relay to `requested`; the relay's `Accept` (settled by
//! `interactions::inbound`) moves it to `accepted`, its `Reject` to
//! `rejected`. `remove` sends `Undo(Follow)` best-effort. The Follow is
//! delivered through the same durable ledger as every other activity.

use chrono::{DateTime, Utc};
use pubby_sdk::AS_PUBLIC;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::{http::AppState, Error, Result};

/// One `relays` row: `id, inbox_url, state, created_at, updated_at`.
type Row = (i64, String, String, DateTime<Utc>, DateTime<Utc>);

const COLUMNS: &str = "id, inbox_url, state, created_at, updated_at";

/// Serialize one `relays` row. `follow_delivery` is filled in by
/// [`list`] and, for the row the call just enqueued, by [`authorize`];
/// `create` returns before a ledger row exists.
fn entity((id, inbox_url, state, created_at, updated_at): &Row) -> Value {
    json!({
        "id": id.to_string(),
        "inbox_url": inbox_url,
        "state": state,
        "created_at": created_at.to_rfc3339(),
        "updated_at": updated_at.to_rfc3339(),
        "follow_delivery": Value::Null,
    })
}

/// One ledger row's transport status, in the shape the admin API
/// exposes — shared by [`list`] and [`authorize`] so both describe
/// the same relay the same way.
fn delivery_json(
    state: String,
    attempts: i32,
    next_attempt_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
) -> Value {
    json!({
        "state": state,
        "attempts": attempts,
        "next_attempt_at": next_attempt_at.map(|t| t.to_rfc3339()),
        "last_error": last_error,
    })
}

/// The `follow_delivery` block of one Follow URI — null when the
/// activity or its ledger row does not exist (e.g. the inbox resolved
/// to a local URL, which never gets an HTTP delivery).
async fn delivery_block(pool: &PgPool, follow_uri: &str) -> Result<Option<Value>> {
    sqlx::query_as::<_, (String, i32, Option<DateTime<Utc>>, Option<String>)>(
        "SELECT d.state, d.attempts, d.next_attempt_at, d.last_error \
         FROM activities a JOIN deliveries d ON d.activity_id = a.id \
         WHERE a.activity_id = $1",
    )
    .bind(follow_uri)
    .fetch_optional(pool)
    .await
    .map(|row| row.map(|(s, a, n, e)| delivery_json(s, a, n, e)))
    .map_err(Error::Database)
}

/// All relays, oldest first, each with the delivery-ledger status of
/// its in-flight Follow (`follow_delivery`: `state`, `attempts`,
/// `next_attempt_at`, `last_error`; null when there is no Follow or no
/// ledger row yet). The relay protocol state and the transport state
/// are orthogonal — a `requested` relay can be waiting for delivery,
/// waiting for the relay's answer, retrying, or permanently refused —
/// and the admin UI composes the two.
pub async fn list(pool: &PgPool) -> Result<Vec<Value>> {
    let rows = sqlx::query_as::<_, Row>(&format!("SELECT {COLUMNS} FROM relays ORDER BY id"))
        .fetch_all(pool)
        .await?;
    let mut entities: Vec<Value> = rows.iter().map(entity).collect();
    let deliveries =
        sqlx::query_as::<_, (i64, String, i32, Option<DateTime<Utc>>, Option<String>)>(
            "SELECT r.id, d.state, d.attempts, d.next_attempt_at, d.last_error \
         FROM relays r \
         JOIN activities a ON a.activity_id = r.follow_activity_id \
         JOIN deliveries d ON d.activity_id = a.id",
        )
        .fetch_all(pool)
        .await?;
    for (id, delivery_state, attempts, next_attempt_at, last_error) in deliveries {
        let id = id.to_string();
        if let Some(entity) = entities
            .iter_mut()
            .find(|e| e["id"].as_str() == Some(id.as_str()))
        {
            entity["follow_delivery"] =
                delivery_json(delivery_state, attempts, next_attempt_at, last_error);
        }
    }
    Ok(entities)
}

/// `inbox_url` rendered safe for errors and audit details: if it
/// parses, credentials, query and fragment are stripped; if it does
/// not, it is never echoed at all.
fn safe_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<invalid url>".to_string(),
    }
}

/// Add a relay by inbox URL — stored `pending`; nothing is delivered
/// to it until `authorize`. The URL must be absolute https.
pub async fn create(state: &AppState, actor_account_id: i64, inbox_url: &str) -> Result<Value> {
    let parsed = url::Url::parse(inbox_url)
        .map_err(|_| Error::Validation("invalid relay URL".to_string()))?;
    if parsed.scheme() != "https" || parsed.host().is_none() {
        return Err(Error::Validation(format!(
            "invalid relay URL {:?}",
            safe_url(inbox_url)
        )));
    }
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, Row>(&format!(
        "INSERT INTO relays (inbox_url) VALUES ($1) RETURNING {COLUMNS}"
    ))
    .bind(inbox_url)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(db_err) if db_err.is_unique_violation() => {
            Error::Conflict(format!("relay {:?} already exists", safe_url(inbox_url)))
        }
        other => Error::Database(other),
    })?;
    crate::moderation::audit::record(
        &mut *tx,
        Some(actor_account_id),
        "relay.create",
        "relay",
        Some(row.0),
        json!({ "inbox_url": safe_url(inbox_url) }),
    )
    .await?;
    tx.commit().await?;
    Ok(entity(&row))
}

/// Send (or re-send) the FEP-ae0c `Follow` handshake: the instance
/// actor follows the Public pseudo-collection, POSTed (through the
/// delivery ledger) to the relay's inbox, and the relay moves to
/// `requested`. Allowed from `pending`, from `requested` (the relay
/// may have missed the first Follow) and from `rejected` (the admin
/// may retry after the relay changed its mind); the relay's
/// `Accept`/`Reject` — settled by [`crate::interactions::inbound`] —
/// completes or cancels the subscription; fan-out starts only on
/// `accepted`.
///
/// Requires the federation context (the instance actor signs the
/// Follow). The Follow URI is unique per attempt, so a re-authorization
/// after a `Reject` cannot be confused with the refused Follow. A
/// failure after the commit rolls the relay back to `pending`, so the
/// admin can simply retry.
pub async fn authorize(state: &AppState, actor_account_id: i64, id: i64) -> Result<Value> {
    let ap = state
        .ap
        .as_ref()
        .ok_or_else(|| Error::Validation("federation is disabled".to_string()))?;
    // Unique per attempt: the relay's Accept answers this URI, and
    // `interactions::inbound` matches it against
    // `relays.follow_activity_id`. A stale Accept for an earlier
    // attempt's Follow no longer matches any row.
    let follow_uri = format!(
        "{}/activities/relay-follow-{id}-{}",
        ap.multi.instance.actor_id,
        Utc::now().timestamp_millis()
    );
    // The Mastodon relay form: object = Public, no addressing
    // (FEP-ae0c §Mastodon, Relay Subscription).
    let follow = pubby_sdk::build_follow_activity(
        &ap.multi.instance.actor_id,
        AS_PUBLIC,
        Some(vec![]),
        None,
        Some(&follow_uri),
        None,
        None,
    );
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, Row>(&format!(
        "UPDATE relays SET state = 'requested', follow_activity_id = $2, updated_at = now() \
         WHERE id = $1 AND state IN ('pending', 'requested', 'rejected') RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(&follow_uri)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(Error::Validation(format!(
            "relay {id} is not pending, requested or rejected"
        )));
    };
    // The delivery ledger references `activities`, so project the
    // Follow before handing it to the fan-out seam.
    crate::activitypub::storage::store_activity_sql(&state.db, &follow_uri, &follow).await?;
    crate::moderation::audit::record(
        &mut *tx,
        Some(actor_account_id),
        "relay.authorize",
        "relay",
        Some(id),
        json!({ "inbox_url": safe_url(&row.1) }),
    )
    .await?;
    tx.commit().await?;
    if let Err(e) = crate::activitypub::delivery::enqueue_delivery(&ap.core, &row.1, &follow).await
    {
        // Compensate: a transient enqueue failure must not wedge the
        // relay in `requested` with no Follow in flight — the admin
        // retry path needs it back in `pending`. The ledger row the
        // failed enqueue may already have written is failed in the same
        // statement, so the sweep never delivers the abandoned Follow.
        if let Err(rollback) = sqlx::query(
            "WITH relay AS ( \
                 UPDATE relays SET state = 'pending', follow_activity_id = NULL, \
                     updated_at = now() WHERE id = $1 AND state = 'requested' AND \
                     follow_activity_id = $2 \
             ) \
             UPDATE deliveries SET state = 'failed', last_error = 'authorize enqueue failed', \
                 updated_at = now() WHERE state = 'pending' AND \
                 activity_id = (SELECT id FROM activities WHERE activity_id = $2)",
        )
        .bind(id)
        .bind(&follow_uri)
        .execute(&state.db)
        .await
        {
            tracing::error!(
                error = %rollback,
                relay = id,
                "relay authorize rollback failed; the relay is stuck in `requested`"
            );
        }
        return Err(e);
    }
    // The response carries the just-enqueued transport status, so the
    // admin UI can show the hint immediately instead of dropping it
    // until the next list load.
    let mut entity = entity(&row);
    if let Some(delivery) = delivery_block(&state.db, &follow_uri).await? {
        entity["follow_delivery"] = delivery;
    }
    Ok(entity)
}

/// Remove a relay row — `pending` or `requested`/`accepted` alike.
/// When a Follow is in flight or accepted, an `Undo(Follow)` (the
/// original Follow embedded, FEP-ae0c §Relay Unsubscription) is
/// delivered to the relay inbox best-effort: removal must succeed even
/// when the relay is unreachable.
pub async fn remove(state: &AppState, actor_account_id: i64, id: i64) -> Result<()> {
    let ap = state.ap.as_ref();
    let mut tx = state.db.begin().await?;
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "DELETE FROM relays WHERE id = $1 \
         RETURNING inbox_url, state, follow_activity_id",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((inbox_url, relay_state, follow_activity_id)) = row else {
        return Err(Error::NotFound("relay".into()));
    };
    crate::moderation::audit::record(
        &mut *tx,
        Some(actor_account_id),
        "relay.remove",
        "relay",
        Some(id),
        json!({ "inbox_url": safe_url(&inbox_url) }),
    )
    .await?;
    tx.commit().await?;
    if let Some(follow_uri) = follow_activity_id {
        if matches!(relay_state.as_str(), "requested" | "accepted") {
            match ap {
                Some(ap) => {
                    if let Err(e) = send_relay_undo(ap, &inbox_url, &follow_uri).await {
                        tracing::warn!(
                            error = %e,
                            relay = %safe_url(&inbox_url),
                            "relay Undo(Follow) enqueue failed; the relay keeps a stale subscription"
                        );
                    }
                }
                None => {
                    tracing::warn!(
                        relay = %safe_url(&inbox_url),
                        "federation is disabled; relay Undo(Follow) not sent — the relay keeps a stale subscription"
                    );
                }
            }
        }
    }
    Ok(())
}

/// Deliver `Undo(Follow)` — the stored Follow embedded — to the relay
/// inbox through the delivery ledger. Best-effort: callers log failures.
async fn send_relay_undo(
    ap: &crate::activitypub::ApContext,
    inbox_url: &str,
    follow_uri: &str,
) -> Result<()> {
    let follow: Option<Value> = sqlx::query_scalar(
        "SELECT object FROM activities WHERE activity_id = $1 AND local AND type = 'Follow'",
    )
    .bind(follow_uri)
    .fetch_optional(&ap.core.db)
    .await?;
    let Some(follow) = follow else {
        return Ok(());
    };
    let undo = pubby_sdk::build_undo_activity(
        &follow,
        &ap.multi.instance.actor_id,
        None,
        None,
        None,
        None,
        None,
    );
    let undo_uri = undo
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    crate::activitypub::storage::store_activity_sql(&ap.core.db, &undo_uri, &undo).await?;
    crate::activitypub::delivery::enqueue_delivery(&ap.core, inbox_url, &undo).await?;
    Ok(())
}
