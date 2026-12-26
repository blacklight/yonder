//! FEP-044f quote-consent decisions and inbound quote-state callbacks.
//!
//! The policy callback is synchronous because Pubby's inbox hook is
//! synchronous; like the storage adapter it bridges to sqlx through
//! [`super::actors::sync_block`]. Decisions fail closed: once a local
//! quoted post resolves to a restrictive policy, a lookup error is a
//! rejection rather than a silent approval.

use std::sync::Arc;

use pubby_sdk::handlers::{OnQuoteRejected, OnQuoteRevoked, QuotePolicyDecision, QuotePolicyFn};
use pubby_sdk::ActivityPubStorage;
use serde_json::{json, Value};

use crate::jobs::JobKind;
use crate::posts;
use crate::Result;

use super::{actors, delivery, federation_base_url, ApCore};

struct QuotedPost {
    status_id: i64,
    author_account_id: i64,
    author_actor_id: String,
    policy: String,
}

async fn quoted_post(core: &ApCore, quoted_uri: &str) -> Result<Option<QuotedPost>> {
    let row = sqlx::query(
        "SELECT s.id, s.quote_policy, a.id AS author_account_id, a.actor_id, a.quote_policy AS account_policy \
         FROM statuses s JOIN accounts a ON a.id = s.account_id \
         WHERE s.uri = $1 AND s.local AND NOT s.tombstone",
    )
    .bind(quoted_uri)
    .fetch_optional(&core.db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    use sqlx::Row;
    let post_override: Option<String> = row.get("quote_policy");
    let account_default: String = row.get("account_policy");
    Ok(Some(QuotedPost {
        status_id: row.get("id"),
        author_account_id: row.get("author_account_id"),
        author_actor_id: row.get("actor_id"),
        policy: posts::effective_quote_policy(post_override.as_deref(), &account_default)
            .to_string(),
    }))
}

pub(crate) async fn requester_follows_author(
    db: &sqlx::PgPool,
    author_account_id: i64,
    requester_actor_id: &str,
) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS( \
             SELECT 1 FROM follows f JOIN accounts requester ON requester.id = f.account_id \
             WHERE f.target_account_id = $1 AND requester.actor_id = $2 \
         )",
    )
    .bind(author_account_id)
    .bind(requester_actor_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

pub(crate) async fn requester_is_mentioned(
    db: &sqlx::PgPool,
    status_id: i64,
    requester_actor_id: &str,
) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS( \
             SELECT 1 FROM status_mentions sm JOIN accounts requester ON requester.id = sm.account_id \
             WHERE sm.status_id = $1 AND requester.actor_id = $2 \
         )",
    )
    .bind(status_id)
    .bind(requester_actor_id)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Object references on authorization documents are usually bare URIs,
/// but the FEP does not forbid embedding the object. Accept both shapes
/// (and the first entry of an array) wherever the quote pair is read.
fn json_uri(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(o)) => o
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Some(Value::Array(items)) => items.first().and_then(|first| json_uri(Some(first))),
        _ => None,
    }
}

pub(crate) fn same_local_domain(config: &crate::config::Config, actor_id: &str) -> bool {
    // `local` means this instance's authority, not merely the same host:
    // development and multi-instance deployments can serve different
    // fediverse instances from different ports on one host.
    match (
        url::Url::parse(actor_id),
        url::Url::parse(&federation_base_url(config)),
    ) {
        (Ok(actor), Ok(base)) => {
            actor.host_str().is_some()
                && actor
                    .host_str()
                    .zip(base.host_str())
                    .is_some_and(|(actor_host, base_host)| {
                        actor_host.eq_ignore_ascii_case(base_host)
                    })
                && actor.port_or_known_default() == base.port_or_known_default()
        }
        _ => false,
    }
}

async fn decide_inner(
    core: &ApCore,
    quoted_uri: &str,
    requester_actor_id: &str,
) -> Result<QuotePolicyDecision> {
    let Some(post) = quoted_post(core, quoted_uri).await? else {
        // Pubby only calls the hook for objects it considers local, but a
        // local-looking URI that does not resolve to a live local post has
        // no policy to evaluate — never fall through to auto-approval.
        return Ok(QuotePolicyDecision::Reject);
    };
    if requester_actor_id == post.author_actor_id {
        return Ok(QuotePolicyDecision::Approve);
    }
    let allowed = match post.policy.as_str() {
        "anyone" => true,
        "followers" => {
            requester_follows_author(&core.db, post.author_account_id, requester_actor_id).await?
        }
        "local" => same_local_domain(&core.config, requester_actor_id),
        "mentioned" => requester_is_mentioned(&core.db, post.status_id, requester_actor_id).await?,
        "nobody" => false,
        _ => false,
    };
    Ok(if allowed {
        QuotePolicyDecision::Approve
    } else {
        QuotePolicyDecision::Reject
    })
}

/// The `quote_policy` hook for per-user handlers.
pub fn quote_policy_fn(core: &Arc<ApCore>) -> QuotePolicyFn {
    let core = core.clone();
    Arc::new(move |quoted_uri, _quoting_uri, requester_actor_id| {
        actors::sync_block(async {
            match decide_inner(&core, quoted_uri, requester_actor_id).await {
                Ok(decision) => Some(decision),
                Err(e) => {
                    tracing::warn!(
                        quoted_uri,
                        requester_actor_id,
                        error = %e,
                        "quote policy decision failed closed"
                    );
                    Some(QuotePolicyDecision::Reject)
                }
            }
        })
    })
}

async fn local_quoting_status(
    core: &ApCore,
    quoting_uri: &str,
) -> Result<Option<posts::StatusRow>> {
    let id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM statuses WHERE uri = $1 AND local AND NOT tombstone",
    )
    .bind(quoting_uri)
    .fetch_optional(&core.db)
    .await?;
    let Some(id) = id else { return Ok(None) };
    posts::load(&core.db, id).await
}

pub(crate) async fn quoted_author_actor(
    core: &ApCore,
    status: &posts::StatusRow,
) -> Result<Option<String>> {
    let Some(target_id) = status.quote_of_id else {
        return Ok(None);
    };
    sqlx::query_scalar::<_, String>(
        "SELECT a.actor_id FROM statuses s JOIN accounts a ON a.id = s.account_id WHERE s.id = $1",
    )
    .bind(target_id)
    .fetch_optional(&core.db)
    .await
    .map_err(Into::into)
}

async fn enqueue_stamp_removal(
    core: &ApCore,
    status_id: i64,
    authorization_uri: &str,
    quoted_uri: &str,
) {
    if let Err(e) = core
        .dispatcher
        .enqueue(
            JobKind::QuoteAuthorization,
            json!({
                "status_id": status_id,
                "authorization_uri": authorization_uri,
                "quoted_uri": quoted_uri,
                "remove": true,
            }),
        )
        .await
    {
        tracing::warn!(status_id, error = %e, "quote withdrawal enqueue failed");
    }
}

async fn handle_rejected(
    core: &ApCore,
    quoted_uri: &str,
    quoting_uri: &str,
    responder_actor_id: &str,
) -> Result<()> {
    let Some(status) = local_quoting_status(core, quoting_uri).await? else {
        return Ok(());
    };
    if posts::quote_target_uri(&core.db, &status).await?.as_deref() != Some(quoted_uri) {
        return Ok(());
    }
    // Pubby verifies only that the responder is on the quoted object's
    // host; the stamp is meaningful only when the quoted author itself
    // answered, so compare the actor here before trusting the rejection.
    if quoted_author_actor(core, &status).await?.as_deref() != Some(responder_actor_id) {
        return Ok(());
    }
    let rows = sqlx::query(
        "SELECT authorization_id, data FROM quote_authorizations \
         WHERE data->>'attributedTo' = $1 \
            OR data->'attributedTo'->>'id' = $1 \
            OR data->'attributedTo' IS NULL",
    )
    .bind(responder_actor_id)
    .fetch_all(&core.db)
    .await?;
    let mut ids = Vec::new();
    for row in rows {
        use sqlx::Row;
        let data: Value = row.get("data");
        if json_uri(data.get("interactionTarget")).as_deref() == Some(quoted_uri)
            && json_uri(data.get("interactingObject")).as_deref() == Some(quoting_uri)
        {
            ids.push(row.get::<String, _>("authorization_id"));
        }
    }
    if !ids.is_empty() {
        sqlx::query("DELETE FROM quote_authorizations WHERE authorization_id = ANY($1)")
            .bind(&ids)
            .execute(&core.db)
            .await?;
    }
    if let Some(authorization_uri) = status.quote_authorization_uri.as_deref() {
        enqueue_stamp_removal(core, status.id, authorization_uri, quoted_uri).await;
    }
    Ok(())
}

/// Callback for a remote quoted author's `Reject(QuoteRequest)`.
pub fn on_quote_rejected_fn(core: &Arc<ApCore>) -> OnQuoteRejected {
    let core = core.clone();
    Arc::new(move |quoted_uri, quoting_uri, responder_actor_id| {
        actors::sync_block(async {
            if let Err(e) =
                handle_rejected(&core, quoted_uri, quoting_uri, responder_actor_id).await
            {
                tracing::warn!(error = %e, "quote rejection bookkeeping failed");
            }
        })
    })
}

async fn handle_revoked(core: &ApCore, authorization_id: &str, actor_id: &str) -> Result<()> {
    let Some(doc) = core
        .storage
        .get_quote_authorization(authorization_id)
        .map_err(crate::Error::Federation)?
    else {
        return Ok(());
    };
    let Some(quoting_uri) = json_uri(doc.get("interactingObject")) else {
        return Ok(());
    };
    let Some(quoted_uri) = json_uri(doc.get("interactionTarget")) else {
        return Ok(());
    };
    let Some(status) = local_quoting_status(core, &quoting_uri).await? else {
        return Ok(());
    };
    if posts::quote_target_uri(&core.db, &status).await?.as_deref() != Some(quoted_uri.as_str()) {
        return Ok(());
    }
    if quoted_author_actor(core, &status).await?.as_deref() != Some(actor_id) {
        return Ok(());
    }
    // A revocation is terminal until the quote is explicitly requested
    // and approved again: tombstone the authorization so a replayed
    // Accept cannot resurrect the stamp it withdraws.
    core.storage
        .mark_quote_revoked(authorization_id)
        .map_err(crate::Error::Federation)?;
    if status.quote_authorization_uri.as_deref() == Some(authorization_id) {
        enqueue_stamp_removal(core, status.id, authorization_id, &quoted_uri).await;
    }
    Ok(())
}

fn deleted_authorization_id(raw: &Value) -> Option<&str> {
    match raw.get("object")? {
        Value::String(uri) => Some(uri),
        Value::Object(object) => {
            let object_type = object
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if object_type.is_empty() || object_type == "QuoteAuthorization" {
                object.get("id").and_then(Value::as_str)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn push_audience_inbox(inboxes: &mut Vec<String>, actor_id: &str, inbox: String, excluded: &str) {
    if actor_id != excluded && !inbox.is_empty() && !inboxes.contains(&inbox) {
        inboxes.push(inbox);
    }
}

/// The remote inboxes the local quote post plausibly reached: its remote
/// followers plus mentioned remote actors. Direct posts omit followers;
/// local-only posts never federated and therefore have no remote audience.
async fn quote_audience_inboxes(
    core: &ApCore,
    status: &posts::StatusRow,
    excluded_actor: &str,
) -> Result<Vec<String>> {
    let mut inboxes = Vec::new();
    if status.visibility == "local" {
        return Ok(inboxes);
    }
    if status.visibility != "direct" {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT DISTINCT a.actor_id, \
                 COALESCE(NULLIF(f.shared_inbox, ''), NULLIF(f.inbox, ''), \
                          NULLIF(a.shared_inbox, ''), NULLIF(a.inbox, ''), '') \
             FROM follows f JOIN accounts a ON a.id = f.account_id \
             WHERE f.target_account_id = $1 AND a.domain IS NOT NULL",
        )
        .bind(status.account_id)
        .fetch_all(&core.db)
        .await?;
        for (actor_id, inbox) in rows {
            push_audience_inbox(&mut inboxes, &actor_id, inbox, excluded_actor);
        }
    }
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT DISTINCT a.actor_id, \
             COALESCE(NULLIF(a.shared_inbox, ''), NULLIF(a.inbox, ''), '') \
         FROM status_mentions sm JOIN accounts a ON a.id = sm.account_id \
         WHERE sm.status_id = $1 AND a.domain IS NOT NULL",
    )
    .bind(status.id)
    .fetch_all(&core.db)
    .await?;
    for (actor_id, inbox) in rows {
        push_audience_inbox(&mut inboxes, &actor_id, inbox, excluded_actor);
    }
    Ok(inboxes)
}

/// Forward an inbound `Delete(QuoteAuthorization)` when the revoked quote
/// post is local. FEP-044f makes the quote owner's server responsible for
/// relaying the revocation to everyone the quote post reached. The payload
/// is forwarded verbatim; the delivery ledger's signer override makes the
/// local quote author sign the HTTP POST.
pub(crate) async fn forward_revocation(
    core: &ApCore,
    activity: &pubby_sdk::Activity,
    raw: &Value,
) -> Result<bool> {
    if activity.activity_type != "Delete" {
        return Ok(false);
    }
    let Some(authorization_id) = deleted_authorization_id(raw) else {
        return Ok(false);
    };
    let Some(doc) = core
        .storage
        .get_quote_authorization(authorization_id)
        .map_err(crate::Error::Federation)?
    else {
        return Ok(false);
    };
    // Stamps recorded before the Accept ingest persisted `attributedTo`
    // lack the field; the exact quoted-author comparison below is the
    // authoritative ownership check for those legacy rows.
    if json_uri(doc.get("attributedTo")).is_some_and(|attributed| attributed != activity.actor) {
        return Ok(false);
    }
    let Some(quoting_uri) = json_uri(doc.get("interactingObject")) else {
        return Ok(false);
    };
    let Some(quoted_uri) = json_uri(doc.get("interactionTarget")) else {
        return Ok(false);
    };
    let Some(status) = local_quoting_status(core, &quoting_uri).await? else {
        return Ok(false);
    };
    if posts::quote_target_uri(&core.db, &status).await?.as_deref() != Some(quoted_uri.as_str()) {
        return Ok(false);
    }
    if quoted_author_actor(core, &status).await?.as_deref() != Some(activity.actor.as_str()) {
        return Ok(false);
    }
    let Some(signer_actor_id) = sqlx::query_scalar::<_, String>(
        "SELECT actor_id FROM accounts WHERE id = $1 AND domain IS NULL",
    )
    .bind(status.account_id)
    .fetch_optional(&core.db)
    .await?
    else {
        return Ok(false);
    };
    for inbox in quote_audience_inboxes(core, &status, &activity.actor).await? {
        delivery::enqueue_delivery_with_signer(core, &inbox, raw, Some(&signer_actor_id)).await?;
    }
    Ok(true)
}

/// Callback for a remote author's `Delete(QuoteAuthorization)`.
pub fn on_quote_revoked_fn(core: &Arc<ApCore>) -> OnQuoteRevoked {
    let core = core.clone();
    Arc::new(move |authorization_id, actor_id| {
        actors::sync_block(async {
            if let Err(e) = handle_revoked(&core, authorization_id, actor_id).await {
                tracing::warn!(error = %e, "quote revocation bookkeeping failed");
            }
        })
    })
}
