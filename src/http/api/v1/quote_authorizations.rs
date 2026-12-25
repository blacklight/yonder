//! `/api/v1/yonder/quote_authorizations*` — list and revoke the
//! FEP-044f stamps the caller issued for quotes of their posts.

use std::sync::Arc;

use axum::{extract::Request, extract::State, Json};
use serde_json::{json, Value};
use sqlx::Row;

use crate::{
    activitypub::{actors::sync_call, handler_for_username, lookup},
    auth::scopes::require_scope,
    http::{middleware::auth::AuthContext, AppState},
    Error, Result,
};

fn first_param(
    params: &std::collections::HashMap<String, Vec<String>>,
    key: &str,
) -> Option<String> {
    params.get(key).and_then(|v| v.first()).cloned()
}

fn object_uri(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(o)) => o
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Some(Value::Array(items)) => items.first().and_then(|first| object_uri(Some(first))),
        _ => None,
    }
}

fn attributed_to(object: &Value) -> Option<String> {
    match object.get("attributedTo") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(o)) => o.get("id").and_then(|v| v.as_str()).map(str::to_string),
        Some(Value::Array(a)) => a.first().and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
        }),
        _ => None,
    }
}

fn audience_actor_ids(doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for field in ["to", "cc"] {
        let values: Vec<&str> = match doc.get(field) {
            Some(Value::String(s)) => vec![s.as_str()],
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for value in values {
            if value == pubby_sdk::model::AS_PUBLIC
                || value.ends_with("/followers")
                || value.ends_with("/following")
                || value.ends_with("/collections/featured")
                || out.iter().any(|known| known == value)
            {
                continue;
            }
            out.push(value.to_string());
        }
    }
    out
}

async fn local_actor_parts(state: &AppState, account_id: i64) -> Result<(String, String)> {
    let row =
        sqlx::query("SELECT username, actor_id FROM accounts WHERE id = $1 AND domain IS NULL")
            .bind(account_id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| Error::NotFound("local account".into()))?;
    Ok((row.get("username"), row.get("actor_id")))
}

/// Recover the quote author and audience from the original inbound
/// `QuoteRequest`. The request is retained in the inbox activity ledger even
/// when the quote post itself never materialized locally, which matters for
/// followers-only quotes the author can no longer dereference at revocation
/// time.
async fn quote_requester_from_activity(
    state: &AppState,
    quoting_uri: &str,
    quoted_uri: &str,
) -> Result<Option<(String, Vec<String>)>> {
    let rows = sqlx::query(
        "SELECT actor_id, object FROM activities \
         WHERE type = 'QuoteRequest' AND NOT local \
           AND (object->>'object' = $1 OR object->'object'->>'id' = $1) \
         ORDER BY id DESC LIMIT 50",
    )
    .bind(quoted_uri)
    .fetch_all(&state.db)
    .await?;
    for row in rows {
        let activity: Value = row.get("object");
        if object_uri(activity.get("object")).as_deref() != Some(quoted_uri)
            || object_uri(activity.get("instrument")).as_deref() != Some(quoting_uri)
        {
            continue;
        }
        let actor = object_uri(activity.get("actor"))
            .or_else(|| Some(row.get::<String, _>("actor_id")))
            .filter(|actor| !actor.is_empty());
        let Some(actor) = actor else { continue };
        let audience = match activity.get("instrument") {
            Some(Value::Object(_)) => audience_actor_ids(&activity["instrument"]),
            _ => Vec::new(),
        };
        return Ok(Some((actor, audience)));
    }
    Ok(None)
}

/// `GET /api/v1/yonder/quote_authorizations` — stamps issued by the
/// caller, newest first.
#[utoipa::path(
    get,
    path = "/api/v1/yonder/quote_authorizations",
    tag = "statuses",
    responses(
        (status = 200, description = "Quote authorizations issued by the caller"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
    )
)]
pub async fn list(State(state): State<Arc<AppState>>, auth: AuthContext) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "read:statuses")?;
    let (_username, actor_id) = local_actor_parts(&state, auth.account_id).await?;
    let rows = sqlx::query(
        "SELECT authorization_id, data, created_at FROM quote_authorizations \
         WHERE data->>'attributedTo' = $1 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(&actor_id)
    .fetch_all(&state.db)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let data: Value = row.get("data");
            json!({
                "id": row.get::<String, _>("authorization_id"),
                "interacting_object": data.get("interactingObject").cloned().unwrap_or(Value::Null),
                "interaction_target": data.get("interactionTarget").cloned().unwrap_or(Value::Null),
                "created_at": row.get::<chrono::DateTime<chrono::Utc>, _>("created_at").to_rfc3339(),
                "data": data,
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// `POST /api/v1/yonder/quote_authorizations/revoke` — revoke every
/// stamp the caller issued for the quote pair named by one stamp.
#[utoipa::path(
    post,
    path = "/api/v1/yonder/quote_authorizations/revoke",
    tag = "statuses",
    responses(
        (status = 200, description = "The quote authorization was revoked"),
        (status = 401, description = "Missing or invalid token", body = crate::error::ErrorBody),
        (status = 404, description = "Authorization not found", body = crate::error::ErrorBody),
        (status = 422, description = "Federation disabled or quoting author unresolved", body = crate::error::ErrorBody),
    )
)]
pub async fn revoke(
    State(state): State<Arc<AppState>>,
    auth: AuthContext,
    request: Request,
) -> Result<Json<Value>> {
    require_scope(&state.config(), &auth, "write:statuses")?;
    let Some(ap) = state.ap.as_ref() else {
        return Err(Error::Validation("federation is not enabled".into()));
    };
    let params = super::relationships::body_params(request).await?;
    let authorization_id = first_param(&params, "authorization_id")
        .or_else(|| first_param(&params, "id"))
        .ok_or_else(|| Error::Validation("authorization_id is required".into()))?;
    let (username, actor_id) = local_actor_parts(&state, auth.account_id).await?;
    let data: Option<Value> =
        sqlx::query_scalar("SELECT data FROM quote_authorizations WHERE authorization_id = $1")
            .bind(&authorization_id)
            .fetch_optional(&state.db)
            .await?;
    let Some(data) = data else {
        return Err(Error::NotFound("quote authorization".into()));
    };
    if data.get("attributedTo").and_then(Value::as_str) != Some(actor_id.as_str()) {
        // The table also stores stamps remote authors issued to us; those
        // are not the caller's to revoke, and their existence is not leaked.
        return Err(Error::NotFound("quote authorization".into()));
    }
    let quoting_uri = object_uri(data.get("interactingObject"))
        .ok_or_else(|| Error::Validation("authorization lacks interactingObject".into()))?;
    let quoted_uri = object_uri(data.get("interactionTarget"))
        .ok_or_else(|| Error::Validation("authorization lacks interactionTarget".into()))?;

    let mut extra_recipients: Vec<String> = Vec::new();
    let quoting_row: Option<(String, i64, i64, String)> = sqlx::query_as(
        "SELECT a.actor_id, s.id, s.account_id, s.visibility \
         FROM statuses s JOIN accounts a ON a.id = s.account_id WHERE s.uri = $1",
    )
    .bind(&quoting_uri)
    .fetch_optional(&state.db)
    .await?;
    let mut quoting_actor = quoting_row.as_ref().map(|row| row.0.clone());
    if let Some((_, quoting_status_id, quoting_account_id, visibility)) = &quoting_row {
        // The revocation should reach the audience that plausibly received
        // the quote post, not just its author. Local-only posts never
        // federated; direct posts reached their mentions but not followers.
        if visibility != "local" {
            if visibility != "direct" {
                let followers: Vec<String> = sqlx::query_scalar(
                    "SELECT a.actor_id FROM follows f JOIN accounts a ON a.id = f.account_id \
                     WHERE f.target_account_id = $1 AND a.domain IS NOT NULL ORDER BY a.id",
                )
                .bind(quoting_account_id)
                .fetch_all(&state.db)
                .await?;
                for recipient in followers {
                    if !extra_recipients.contains(&recipient) {
                        extra_recipients.push(recipient);
                    }
                }
            }
            let mentioned: Vec<String> = sqlx::query_scalar(
                "SELECT a.actor_id FROM status_mentions sm JOIN accounts a ON a.id = sm.account_id \
                 WHERE sm.status_id = $1 AND a.domain IS NOT NULL ORDER BY a.id",
            )
            .bind(quoting_status_id)
            .fetch_all(&state.db)
            .await?;
            for recipient in mentioned {
                if !extra_recipients.contains(&recipient) {
                    extra_recipients.push(recipient);
                }
            }
        }
    }
    if quoting_actor.is_none() {
        if let Some((requester, audience)) =
            quote_requester_from_activity(&state, &quoting_uri, &quoted_uri).await?
        {
            quoting_actor = Some(requester);
            for recipient in audience {
                if !extra_recipients.contains(&recipient) {
                    extra_recipients.push(recipient);
                }
            }
        }
    }
    if quoting_actor.is_none() {
        let fetched = lookup::fetch_remote_object(ap, &quoting_uri)
            .await?
            .ok_or_else(|| Error::Validation("could not resolve the quoting object".into()))?;
        quoting_actor = attributed_to(&fetched.doc);
        for recipient in audience_actor_ids(&fetched.doc) {
            if !extra_recipients.contains(&recipient) {
                extra_recipients.push(recipient);
            }
        }
    }
    let Some(quoting_actor) = quoting_actor else {
        return Err(Error::Validation(
            "could not resolve the quoting author".into(),
        ));
    };

    // Revoke every stored stamp for the quote pair. Pre-deterministic-ID
    // approvals and redelivered requests can leave more than one valid
    // stamp; revoking only the requested id would leave the quote valid.
    // Object references are usually bare URIs but may legally be embedded
    // objects or arrays; canonicalize in Rust rather than baking one JSON
    // shape into the query.
    let rows = sqlx::query(
        "SELECT authorization_id, data FROM quote_authorizations \
         WHERE data->>'attributedTo' = $1 ORDER BY created_at",
    )
    .bind(&actor_id)
    .fetch_all(&state.db)
    .await?;
    let mut ids = Vec::new();
    for row in rows {
        let data: Value = row.get("data");
        if object_uri(data.get("interactingObject")).as_deref() == Some(quoting_uri.as_str())
            && object_uri(data.get("interactionTarget")).as_deref() == Some(quoted_uri.as_str())
        {
            ids.push(row.get::<String, _>("authorization_id"));
        }
    }
    if ids.is_empty() {
        return Err(Error::NotFound("quote authorization".into()));
    }
    let handler = handler_for_username(ap, &username)?
        .ok_or_else(|| Error::NotFound(format!("actor {username}")))?;
    let mut revoked = 0usize;
    for id in &ids {
        let handler = handler.clone();
        let id_owned = id.clone();
        let quoting_actor_owned = quoting_actor.clone();
        let recipients = extra_recipients.clone();
        let did = sync_call(move || {
            handler.revoke_quote_authorization(
                &id_owned,
                &quoting_actor_owned,
                Some(recipients.as_slice()),
            )
        })
        .await
        .map_err(crate::Error::Federation)?;
        if did {
            revoked += 1;
        }
    }
    Ok(Json(json!({
        "revoked": revoked,
        "authorization_ids": ids,
    })))
}
