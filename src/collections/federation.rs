//! Outbound ActivityPub federation for collections.
//!
//! Delivery combines pubby's ordinary local-follower fan-out with an
//! explicit recipient-inbox ledger for Tier-A subscribers, authors and
//! remove-time recipients. Those explicit rows are resolved from our
//! database rather than by dereferencing actor documents inside pubby,
//! so publishing never performs a synchronous remote fetch.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::{
    activitypub::{context, ApContext},
    collections::{access, serve, store},
    groups::federation as group_federation,
    jobs::{JobContext, JobHandler, JobKind},
    posts::StatusRow,
    Error, Result,
};

use super::model::{CollectionRow, Lifecycle};

const DEBOUNCE_DELAY: Duration = Duration::from_secs(60);
const DEBOUNCE_LOCK_TTL_SECONDS: u64 = 600;

fn federates(collection: &CollectionRow) -> bool {
    matches!(collection.visibility.as_str(), "public" | "followers_only")
}

async fn owner_parts(db: &sqlx::PgPool, account_id: i64) -> Result<(String, String)> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT username, actor_id FROM accounts WHERE id = $1 AND domain IS NULL",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| Error::NotFound("account".into()))
}

fn activity_id(actor_id: &str) -> String {
    format!(
        "{}/activities/{}",
        actor_id.trim_end_matches('/'),
        uuid::Uuid::new_v4()
    )
}

fn audience(actor_id: &str, visibility: &str) -> Vec<String> {
    if visibility == "public" {
        vec![pubby_sdk::AS_PUBLIC.to_string()]
    } else {
        vec![format!("{}/followers", actor_id.trim_end_matches('/'))]
    }
}

fn activity_shell(actor_id: &str, kind: &str, visibility: &str) -> Value {
    json!({
        "@context": context::collection_context(),
        "id": activity_id(actor_id),
        "type": kind,
        "actor": actor_id,
        "to": audience(actor_id, visibility),
        "published": Utc::now().to_rfc3339(),
    })
}

fn dedupe(inboxes: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for inbox in inboxes {
        if !inbox.is_empty() && seen.insert(inbox.clone()) {
            out.push(inbox);
        }
    }
    out.sort();
    out
}

/// Inboxes of remote accepted `yonder` subscribers to this collection.
async fn yonder_subscriber_inboxes(
    core: &crate::activitypub::ApCore,
    collection_id: i64,
) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT COALESCE( \
             NULLIF(a.shared_inbox, ''), \
             NULLIF(a.actor_data->'endpoints'->>'sharedInbox', ''), \
             NULLIF(a.inbox, ''), \
             NULLIF(a.actor_data->>'inbox', ''), \
             '' \
         ) FROM collection_follows cf \
         JOIN accounts a ON a.id = cf.account_id \
         JOIN collections c ON c.id = cf.collection_id \
         WHERE cf.collection_id = $1 AND cf.transport = 'yonder' \
           AND cf.accepted_at IS NOT NULL AND a.domain IS NOT NULL \
           AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM blocks b \
               WHERE (b.account_id = cf.account_id AND b.target_account_id = c.account_id) \
                  OR (b.account_id = c.account_id AND b.target_account_id = cf.account_id))",
    )
    .bind(collection_id)
    .fetch_all(&core.db)
    .await?;
    Ok(rows.into_iter().filter(|inbox| !inbox.is_empty()).collect())
}

/// Remote collection recipients: the owner's followers (Tier B) plus
/// accepted Tier-A subscribers, collapsed to shared inboxes.
pub(crate) async fn recipient_inboxes(
    ap: &ApContext,
    collection: &CollectionRow,
) -> Result<Vec<String>> {
    let followers =
        group_federation::remote_follower_inboxes(&ap.core, collection.account_id).await?;
    let subscribers = yonder_subscriber_inboxes(&ap.core, collection.id).await?;
    Ok(dedupe(followers.into_iter().chain(subscribers)))
}

/// Store the activity and enqueue exactly the recipient set this
/// feature resolved itself. Collection recipients already include the
/// owner's remote followers, so pubby's additional follower fan-out
/// would be redundant work even though the delivery ledger dedupes it.
async fn publish_to_recipients(
    ap: &ApContext,
    activity: &Value,
    recipients: &[String],
) -> Result<()> {
    group_federation::store_and_deliver(&ap.core, activity, recipients).await
}

/// Publish a collection lifecycle activity (`Create`/`Update`/`Delete`).
pub async fn publish_collection(
    ap: &ApContext,
    collection: &CollectionRow,
    kind: Lifecycle,
) -> Result<()> {
    publish_collection_with_revision(ap, collection, kind, None).await
}

/// Publish a lifecycle activity with an immutable caller-supplied
/// revision token. Debounce jobs use this so a concurrent content edit
/// cannot collide with the activity id their window already claimed.
async fn publish_collection_with_revision(
    ap: &ApContext,
    collection: &CollectionRow,
    kind: Lifecycle,
    revision: Option<&str>,
) -> Result<()> {
    if !ap.core.config.collections.enabled {
        return Ok(());
    }
    let ledger = if kind == Lifecycle::Delete {
        store::ledger_inboxes(&ap.core.db, collection.id, None).await?
    } else {
        Vec::new()
    };
    // A Delete still has to reach inboxes that knew the collection even
    // when the row was narrowed before deletion. Other lifecycle events
    // belong only to federated visibilities.
    if !federates(collection) && !(kind == Lifecycle::Delete && !ledger.is_empty()) {
        return Ok(());
    }
    let (_username, actor_id) = owner_parts(&ap.core.db, collection.account_id).await?;
    let mut document_collection = collection.clone();
    if kind == Lifecycle::Create {
        let published_at = sqlx::query_scalar::<_, DateTime<Utc>>(
            "UPDATE collections SET published_at = COALESCE(published_at, now()) \
             WHERE id = $1 RETURNING published_at",
        )
        .bind(collection.id)
        .fetch_one(&ap.core.db)
        .await?;
        document_collection.published_at = Some(published_at);
    }

    let document =
        serve::remote_document(&ap.core.db, &ap.core.base_url, &document_collection).await?;
    let kind_str = match kind {
        Lifecycle::Create => "Create",
        Lifecycle::Update => "Update",
        Lifecycle::Delete => "Delete",
    };
    let mut activity = activity_shell(&actor_id, kind_str, &collection.visibility);
    // Lifecycle jobs are retryable, so their activity id derives from a
    // stable revision token instead of a fresh UUID: a redelivered job
    // republishes the same activity and the delivery ledger suppresses a
    // second wire copy, while the next real update gets a new id.
    let revision = revision
        .filter(|revision| !revision.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| collection.updated_at.timestamp_micros().to_string());
    activity["id"] = json!(format!(
        "{}/activities/collection-{}-{}-{}",
        actor_id.trim_end_matches('/'),
        collection.id,
        kind_str.to_ascii_lowercase(),
        revision
    ));
    activity["object"] = document;

    let mut recipients = recipient_inboxes(ap, collection).await?;
    if kind == Lifecycle::Delete {
        recipients.extend(ledger);
        recipients = dedupe(recipients);
    }
    publish_to_recipients(ap, &activity, &recipients).await?;
    if kind == Lifecycle::Delete {
        store::ledger_clear(&ap.core.db, collection.id, None).await?;
    }
    Ok(())
}

fn item_activity(
    actor_id: &str,
    collection_uri: &str,
    status_uri: &str,
    visibility: &str,
    kind: &str,
) -> Value {
    let mut activity = activity_shell(actor_id, kind, visibility);
    activity["object"] = json!(status_uri);
    activity["target"] = json!(collection_uri);
    activity
}

async fn author_inbox_if_in_audience(
    ap: &ApContext,
    collection: &CollectionRow,
    status: &StatusRow,
) -> Result<Option<String>> {
    let row = sqlx::query_as::<_, (Option<String>,)>("SELECT domain FROM accounts WHERE id = $1")
        .bind(status.account_id)
        .fetch_optional(&ap.core.db)
        .await?;
    let Some((domain,)) = row else {
        return Ok(None);
    };
    let author_is_local = domain.is_none();
    if author_is_local || status.account_id == collection.account_id {
        return Ok(None);
    }
    let author_follows_owner = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM follows \
         WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(status.account_id)
    .bind(collection.account_id)
    .fetch_one(&ap.core.db)
    .await?;
    if !access::author_in_audience(
        &collection.visibility,
        author_is_local,
        author_follows_owner,
    ) {
        return Ok(None);
    }
    group_federation::actor_inbox(&ap.core, status.account_id).await
}

/// Record the items embedded in a widened collection document as
/// delivered to the document's recipients, without re-sending `Add`
/// activities for them. Widening deliberately uses the document as the
/// replication artifact, but remove-time delivery still needs the same
/// per-item ledger an `Add` would have written.
pub async fn ledger_record_widened_items(ap: &ApContext, collection: &CollectionRow) -> Result<()> {
    if !federates(collection) {
        return Ok(());
    }
    let recipients = recipient_inboxes(ap, collection).await?;
    if recipients.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO collection_federation \
             (collection_id, status_id, recipient_inbox) \
         SELECT $1, ci.status_id, inbox \
         FROM collection_items ci \
         JOIN statuses s ON s.id = ci.status_id \
         CROSS JOIN UNNEST($2::text[]) AS inbox \
         WHERE ci.collection_id = $1 AND ci.state = 'approved' \
           AND s.visibility IN ('public','unlisted') AND NOT s.tombstone \
         ON CONFLICT (collection_id, status_id, recipient_inbox) \
         DO UPDATE SET sent_at = now()",
    )
    .bind(collection.id)
    .bind(&recipients)
    .execute(&ap.core.db)
    .await?;
    Ok(())
}

fn debounce_key(ap: &ApContext, collection_id: i64) -> String {
    ap.core
        .redis
        .key(&format!("collections:update-debounce:{collection_id}"))
}

async fn enqueue_debounce(ap: &ApContext, collection_id: i64) -> Result<()> {
    let key = debounce_key(ap, collection_id);
    let mut conn = ap.core.redis.conn().await?;
    let claimed: Option<String> = redis::cmd("SET")
        .arg(&key)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(DEBOUNCE_LOCK_TTL_SECONDS)
        .query_async(&mut *conn)
        .await?;
    drop(conn);
    if claimed.is_none() {
        return Ok(());
    }
    // Item adds do not otherwise touch `updated_at`. Advancing it once
    // per claimed window keeps ordinary content-edit ids distinct, while
    // the UUID in the job payload is the immutable identity of this
    // debounced window across retries and concurrent edits.
    if let Err(error) = sqlx::query("UPDATE collections SET updated_at = now() WHERE id = $1")
        .bind(collection_id)
        .execute(&ap.core.db)
        .await
    {
        if let Ok(mut conn) = ap.core.redis.conn().await {
            let _: redis::RedisResult<()> =
                redis::cmd("DEL").arg(&key).query_async(&mut *conn).await;
        }
        return Err(error.into());
    }
    let payload = json!({
        "collection_id": collection_id,
        "revision": uuid::Uuid::new_v4().to_string(),
    });
    if let Err(error) = ap
        .core
        .dispatcher
        .enqueue_delayed(JobKind::CollectionUpdateDebounce, payload, DEBOUNCE_DELAY)
        .await
    {
        if let Ok(mut conn) = ap.core.redis.conn().await {
            let _: redis::RedisResult<()> =
                redis::cmd("DEL").arg(&key).query_async(&mut *conn).await;
        }
        return Err(error);
    }
    Ok(())
}

/// Publish `Add{object: status, target: collection}`.
pub async fn publish_add(
    ap: &ApContext,
    collection: &CollectionRow,
    status: &StatusRow,
) -> Result<()> {
    if !ap.core.config.collections.enabled || !federates(collection) {
        return Ok(());
    }
    let status_uri = status
        .uri
        .as_deref()
        .ok_or_else(|| Error::Validation("status has no AP uri".into()))?;
    let (username, actor_id) = owner_parts(&ap.core.db, collection.account_id).await?;

    // Round-2 W1: remote receivers cannot verify non-public statuses,
    // so only public/unlisted items get pushed. The author is an
    // audience-aware addition, not an exception to that rule.
    let mut recipients = if matches!(status.visibility.as_str(), "public" | "unlisted") {
        recipient_inboxes(ap, collection).await?
    } else {
        Vec::new()
    };
    if matches!(status.visibility.as_str(), "public" | "unlisted") {
        if let Some(inbox) = author_inbox_if_in_audience(ap, collection, status).await? {
            recipients.push(inbox);
        }
    }
    recipients = dedupe(recipients);

    // Ledger first: rows are the remove-time delivery set even when the
    // add burst is folded into the debounced document Update below.
    store::ledger_record(&ap.core.db, collection.id, status.id, &recipients).await?;
    let adds_in_last_minute = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT status_id) FROM collection_federation \
         WHERE collection_id = $1 AND sent_at > now() - interval '60 seconds'",
    )
    .bind(collection.id)
    .fetch_one(&ap.core.db)
    .await?;
    if access::add_rate_limited(adds_in_last_minute) {
        enqueue_debounce(ap, collection.id).await?;
        return Ok(());
    }
    // Never let pubby's addressing-driven follower fan-out widen a
    // non-public status (or an add with no resolved remote audience)
    // beyond the explicit recipient set.
    if recipients.is_empty() {
        return Ok(());
    }

    let collection_uri = serve::document_id(&ap.core.base_url, &username, collection.id);
    let activity = item_activity(
        &actor_id,
        &collection_uri,
        status_uri,
        &collection.visibility,
        "Add",
    );
    publish_to_recipients(ap, &activity, &recipients).await
}

/// Publish `Remove{object: status, target: collection}`.
pub async fn publish_remove(
    ap: &ApContext,
    collection: &CollectionRow,
    status: &StatusRow,
) -> Result<()> {
    if !ap.core.config.collections.enabled {
        return Ok(());
    }
    let status_uri = status
        .uri
        .as_deref()
        .ok_or_else(|| Error::Validation("status has no AP uri".into()))?;
    let inboxes = store::ledger_inboxes(&ap.core.db, collection.id, Some(status.id)).await?;
    publish_remove_to_inboxes(ap, collection, status_uri, &inboxes).await?;
    store::ledger_clear(&ap.core.db, collection.id, Some(status.id)).await?;
    Ok(())
}

/// Publish a `Remove` for a status URI to an explicit ledger inbox set.
pub async fn publish_remove_to_inboxes(
    ap: &ApContext,
    collection: &CollectionRow,
    status_uri: &str,
    inboxes: &[String],
) -> Result<()> {
    if !ap.core.config.collections.enabled {
        return Ok(());
    }
    let (username, actor_id) = owner_parts(&ap.core.db, collection.account_id).await?;
    let collection_uri = serve::document_id(&ap.core.base_url, &username, collection.id);
    let activity = item_activity(
        &actor_id,
        &collection_uri,
        status_uri,
        &collection.visibility,
        "Remove",
    );
    let recipients = dedupe(inboxes.iter().cloned());
    // Removes are ledger-exact. Pubby's follower fan-out would widen a
    // narrow or partially-delivered item back to every follower, so this
    // path stores the activity and enqueues only the recorded inboxes.
    group_federation::store_and_deliver(&ap.core, &activity, &recipients).await
}

/// Debounced collection-document `Update` after an add burst.
pub struct UpdateDebounceJob {
    ap: Option<ApContext>,
}

impl UpdateDebounceJob {
    /// Create the handler. Federation is optional because the worker
    /// registry is built even when the AP gate is off.
    pub fn new(ap: Option<ApContext>) -> Self {
        Self { ap }
    }
}

#[async_trait::async_trait]
impl JobHandler for UpdateDebounceJob {
    async fn run(&self, ctx: &JobContext, payload: &Value) -> Result<()> {
        let collection_id = payload
            .get("collection_id")
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::Validation("collection debounce lacks collection_id".into()))?;
        let Some(ap) = &self.ap else {
            return Ok(());
        };
        if !ctx.config.collections.enabled {
            return Ok(());
        }
        let revision = payload
            .get("revision")
            .and_then(Value::as_str)
            .filter(|revision| !revision.is_empty());
        let collection = store::get(&ctx.db, collection_id).await?;
        let outcome = match &collection {
            Some(collection) => {
                publish_collection_with_revision(ap, collection, Lifecycle::Update, revision).await
            }
            None => Ok(()),
        };
        if outcome.is_ok() {
            let key = debounce_key(ap, collection_id);
            if let Ok(mut conn) = ctx.redis.conn().await {
                let _: redis::RedisResult<()> =
                    redis::cmd("DEL").arg(&key).query_async(&mut *conn).await;
            }
        }
        outcome
    }
}
