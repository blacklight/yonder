//! POST inbox endpoints — the route side of the inbound pipeline.
//!
//! `dispatch_multi` never sees POSTs: these handlers validate the JSON,
//! run the domain-block checks and verify the HTTP signature at receipt
//! — the 300-second signed-Date window must be measured against arrival
//! time, not whenever the worker gets around to the job, or queue lag
//! turns every valid delivery into a permanent failure the sender (already
//! answered `202`) never retries. Permanent failures are rejected here so
//! the remote sees them and stops; transient key-fetch failures enqueue
//! unverified and are verified by the worker ([`super::incoming`]). The
//! queue still absorbs bursts and survives restarts; only processing is
//! deferred.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::http::AppState;
use crate::jobs::JobKind;

use super::actors::sync_call;
use super::moderation;

/// Body cap matching pubby's `MAX_INBOX_BODY`.
const MAX_INBOX_BODY: usize = 8 * 1024 * 1024;

fn json_resp(status: StatusCode, body: &Value) -> Response {
    (status, Json(body.clone())).into_response()
}

fn err(status: StatusCode, msg: &str) -> Response {
    json_resp(status, &json!({"error": msg}))
}

/// Every `actor` reference in an activity — the field may be a string,
/// an embedded object, or an array of either (multi-actor activities).
fn actor_urls(activity: &Value) -> Vec<String> {
    fn one(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Object(m) => m.get("id").and_then(|i| i.as_str()).map(String::from),
            _ => None,
        }
    }
    match activity.get("actor") {
        Some(Value::Array(list)) => list.iter().filter_map(one).collect(),
        Some(v) => one(v).into_iter().collect(),
        None => Vec::new(),
    }
}

/// `POST /ap/inbox` — the shared inbox; the worker resolves the
/// addressed actor from the activity's recipients.
pub async fn post_shared(State(state): State<Arc<AppState>>, req: Request) -> Response {
    handle(state, None, req).await
}

/// `POST /ap/users/{username}/inbox` — the per-user inbox; the worker
/// resolves the named actor directly.
pub async fn post_per_user(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    req: Request,
) -> Response {
    handle(state, Some(username), req).await
}

/// Validate → block-check → dedupe → enqueue → 202.
async fn handle(state: Arc<AppState>, username: Option<String>, req: Request) -> Response {
    if state.ap.is_none() {
        return err(StatusCode::NOT_FOUND, "federation disabled");
    }
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let mut headers: HashMap<String, String> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_lowercase(),
                v.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    // HTTP/2 carries the authority in the URI, not a `host` field; RFC
    // 9421's `@authority` needs it either way.
    if let Some(authority) = parts.uri.authority() {
        headers
            .entry("host".to_string())
            .or_insert_with(|| authority.as_str().to_string());
    }
    let body = match to_bytes(body, MAX_INBOX_BODY).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "inbox body too large"),
    };
    let activity: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return err(StatusCode::BAD_REQUEST, "invalid JSON"),
    };

    // Domain moderation is cheap (indexed) and checked at the edge so
    // a suspended (or, under an allowlist, non-allowed) domain doesn't
    // even enqueue. `actor` may be a string, an embedded object, or an
    // array of either — check every element.
    let actor_urls = actor_urls(&activity);
    for actor_url in &actor_urls {
        if let Some(domain) = moderation::actor_domain(actor_url) {
            match moderation::is_blocked(&state.db, &state.config(), &domain).await {
                Ok(true) => return err(StatusCode::FORBIDDEN, "domain is blocked"),
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(error = %e, domain, "domain moderation check failed");
                    return err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "domain moderation check unavailable",
                    );
                }
            }
        }
    }

    // Verify the HTTP signature now, while the signed Date is fresh.
    // The instance handler is enough: verification only fetches the
    // signing actor's key — nothing actor-specific on our side. Any
    // handler would do; this avoids the addressee resolution the worker
    // still performs. Runs on the blocking pool: key resolution may be
    // a network fetch. `expected_actor` mirrors pubby's own extraction
    // in `process` — a bare string or an embedded object's `id`.
    let handler = state
        .ap
        .as_ref()
        .expect("checked above")
        .multi
        .instance
        .clone();
    let expected_actor = activity
        .get("actor")
        .and_then(|v| {
            if v.is_object() {
                v.get("id").and_then(|i| i.as_str())
            } else {
                v.as_str()
            }
        })
        .map(str::to_string);
    // Computed before verification so rejections can name the activity
    // in the log — the dedupe insert below reuses it.
    let activity_id = activity
        .get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("urn:sha256:{}", hex::encode(Sha256::digest(&body))));
    let verify = {
        let path = path.clone();
        let headers = headers.clone();
        let body = body.clone();
        sync_call(move || {
            handler.inbox.verify_signature(
                "POST",
                &path,
                &headers,
                Some(&body),
                expected_actor.as_deref(),
            )
        })
        .await
    };
    let verified = match verify {
        Ok(_) => true,
        Err(e) if transient_key_fetch(&e) => {
            // The key couldn't be fetched right now — that's not proof
            // of forgery. Enqueue unverified: the worker verifies when
            // it processes the job, and the Date is still fresh enough
            // under normal queue lag.
            tracing::warn!(error = %e, activity_id = %activity_id, "inbox key fetch failed at receipt; deferring verification");
            false
        }
        Err(e) => {
            // Bad signature, wrong key, stale or future Date — the
            // sender must see this: answering 202 would silently drop
            // the activity, since no remote retries a success.
            //
            // Proof crypto failures ("did not verify") are the one
            // class that can't be diagnosed from the error alone: the
            // body isn't stored (the dedupe insert follows
            // verification), and telling a spoof attempt from a
            // canonicalization divergence requires the signed bytes.
            // They are rare — capture the body for offline
            // reproduction. It may carry non-public content; it goes
            // to the operator's own journal only.
            if e.to_string().contains("did not verify") {
                const CAPTURE_LIMIT: usize = 64 * 1024;
                let captured = String::from_utf8_lossy(&body[..body.len().min(CAPTURE_LIMIT)]);
                tracing::warn!(
                    error = %e,
                    activity_id = %activity_id,
                    captured_body = %captured,
                    "inbox signature verification failed at receipt"
                );
            } else {
                tracing::warn!(error = %e, activity_id = %activity_id, "inbox signature verification failed at receipt");
            }
            return err(StatusCode::UNAUTHORIZED, "signature verification failed");
        }
    };

    // Dedupe: one `local=false` row per activity_id. Activities without
    // an `id` dedupe on their body hash.
    let activity_type = activity
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let inserted: Option<i64> = match sqlx::query_scalar(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,$2,$3,$4,false) ON CONFLICT (activity_id) DO NOTHING \
         RETURNING id",
    )
    .bind(&activity_id)
    .bind(&activity_type)
    .bind(actor_urls.first().cloned().unwrap_or_default())
    .bind(&activity)
    .fetch_optional(&state.db)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "inbox dedupe insert failed");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    if inserted.is_none() {
        // Already seen — acknowledge without re-enqueueing.
        return json_resp(StatusCode::ACCEPTED, &json!({"status": "ok"}));
    }

    // `body_hex` carries the raw request body — pubby needs the exact
    // bytes to verify HTTP-signature digests in the worker.
    let payload = json!({
        "activity": activity,
        "activity_id": activity_id,
        "username": username,
        "method": "POST",
        "path": path,
        "headers": headers,
        "body_hex": hex::encode(&body),
        "verified": verified,
    });
    match state
        .dispatcher
        .enqueue(JobKind::FederationIncoming, payload)
        .await
    {
        Ok(_) => json_resp(StatusCode::ACCEPTED, &json!({"status": "ok"})),
        Err(e) => {
            tracing::error!(error = %e, "inbox enqueue failed");
            err(StatusCode::INTERNAL_SERVER_ERROR, "enqueue failed")
        }
    }
}

/// Verification failures that mean "couldn't reach the key", not
/// "the signature is wrong" — pubby reports both as
/// `SignatureVerification` strings, so the distinction is textual.
/// A missing actor document, an unreachable host or a rotated key the
/// cache hasn't caught up with may heal by the time the worker runs;
/// a signature mismatch, stale Date or unowned key never does.
fn transient_key_fetch(e: &pubby_sdk::ActivityPubError) -> bool {
    let msg = e.to_string();
    msg.contains("Cannot fetch actor for key verification")
        || msg.contains("Cannot fetch expected actor for key ownership check")
        // pubby 0.7.3: the embedded-proof path reports an unreachable
        // claimed-actor document with its own wording — same
        // "couldn't reach the key right now" semantics.
        || msg.contains("Cannot fetch expected actor for embedded proof verification")
}
