//! Lemmy-compatible REST thread hydration.
//!
//! Lemmy and PieFed threads often do not expose a usable ActivityPub
//! `replies` collection. Their client REST API can index the whole
//! comment tree, but that payload is unsigned client data rather than
//! authoritative ActivityPub. This module therefore applies a narrow
//! trust boundary:
//!
//! - same-host comments may be materialized from the REST payload after
//!   conversion to synthetic AP `Note`s;
//! - foreign-host comments are only an index of AP ids and are
//!   dereferenced from their own origin through the normal signed fetch;
//! - comments whose object and creator origins disagree are rejected.
//!
//! REST calls are unsigned JSON GETs through pubby's SSRF-guarded,
//! body-capped client. Domain blocks and the status-class remote
//! circuit are checked before any request is made.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::activitypub::{actors::sync_call, delivery, ApCore};
use crate::cache::RedisCache;
use crate::jobs::remote_gate::{self, GateClass};
use crate::Result;

/// Response bodies are bounded thread indexes/count snapshots. Keep a
/// tighter cap than pubby's generic federation-document ceiling while
/// leaving room for a 50-comment page of long Lemmy posts.
const REST_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// A parsed subset of Lemmy's `CommentView` needed for hydration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentViewData {
    /// The host-local numeric id. Lemmy's `comment.path` is expressed
    /// in these ids, not in AP ids, so parent reconstruction needs it.
    pub local_id: u64,
    pub ap_id: String,
    pub creator_actor_id: String,
    pub content: String,
    pub published: Option<String>,
    pub path: String,
    pub community_ap_id: Option<String>,
    pub deleted: bool,
    pub removed: bool,
    pub upvotes: Option<i32>,
    pub downvotes: Option<i32>,
}

/// Remote vote totals exposed by Lemmy's post/comment endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VoteCounts {
    pub upvotes: i32,
    pub downvotes: i32,
}

/// A recognised `comment/list` envelope. `skipped` counts rows that were
/// present but lacked the ids needed to index them.
#[derive(Debug)]
pub(crate) struct CommentPage {
    pub comments: Vec<CommentViewData>,
    pub skipped: usize,
}

/// Outcome of a `comment/list` probe. `Unsupported` is the double-404
/// capability negative; `Failed` is transient or malformed data.
#[derive(Debug)]
pub(crate) enum CommentListOutcome {
    Comments {
        comments: Vec<CommentViewData>,
        skipped: usize,
        served_url: String,
    },
    Unsupported,
    Failed,
}

/// Outcome of a vote-count probe.
#[derive(Debug)]
pub(crate) enum CountsOutcome {
    Counts(VoteCounts),
    Unsupported,
    Failed,
}

enum RestOutcome {
    Json { doc: Value, final_url: String },
    NotFound,
    Failed,
}

/// `(scheme, lowercase host, explicit port)` — the shared parse behind
/// the three URL helpers below.
fn host_parts(url: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = url::Url::parse(url).ok()?;
    Some((
        parsed.scheme().to_string(),
        parsed.host_str()?.to_lowercase(),
        parsed.port(),
    ))
}

fn host(url: &str) -> Option<String> {
    host_parts(url).map(|(_, host, _)| host)
}

/// `scheme://host[:port]` for `url` — REST ids are host-local, so every
/// Lemmy API call goes back to the post's own origin.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    host_parts(url).map(|(scheme, host, port)| match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// Host plus non-default/explicit port — the `accounts.domain` netloc
/// convention, matching the per-host NodeInfo cache keys used in tests
/// and development deployments.
pub(crate) fn host_with_port(url: &str) -> Option<String> {
    host_parts(url).map(|(_, host, port)| match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

fn numeric_path_id(ap_id: &str, kind: &str) -> Option<u64> {
    let parsed = url::Url::parse(ap_id).ok()?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.len() == 2 && segments[0] == kind {
        segments[1].parse().ok()
    } else {
        None
    }
}

/// Lemmy's host-local post id parsed from `/post/{n}`.
pub(crate) fn post_id_from_ap_id(ap_id: &str) -> Option<u64> {
    numeric_path_id(ap_id, "post")
}

/// Lemmy's host-local comment id parsed from `/comment/{n}`.
pub(crate) fn comment_id_from_ap_id(ap_id: &str) -> Option<u64> {
    numeric_path_id(ap_id, "comment")
}

fn ref_id(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(map)) => map
            .get("actor_id")
            .or_else(|| map.get("ap_id"))
            .or_else(|| map.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn comment_array(doc: &Value) -> Option<&[Value]> {
    if let Some(items) = doc.as_array() {
        return Some(items);
    }
    doc.get("comments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn view_of(item: &Value) -> &Value {
    item.get("comment_view")
        .filter(|v| v.is_object())
        .unwrap_or(item)
}

fn parse_comment_view(item: &Value) -> Option<CommentViewData> {
    let view = view_of(item);
    let comment = view.get("comment").filter(|c| c.is_object())?;
    let local_id = comment.get("id").and_then(Value::as_u64)?;
    let ap_id = comment
        .get("ap_id")
        .or_else(|| comment.get("actor_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let creator_actor_id = ref_id(view.get("creator"))?;
    Some(CommentViewData {
        local_id,
        ap_id,
        creator_actor_id,
        content: comment
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        published: comment
            .get("published")
            .and_then(Value::as_str)
            .map(str::to_string),
        path: comment
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .to_string(),
        community_ap_id: ref_id(view.get("community")),
        deleted: comment
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        removed: comment
            .get("removed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        upvotes: view
            .get("counts")
            .and_then(|c| c.get("upvotes"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok()),
        downvotes: view
            .get("counts")
            .and_then(|c| c.get("downvotes"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok()),
    })
}

/// Parse both observed `comment/list` envelopes: the v3-style
/// `{"comments": [...]}` object and the bare-array shape used by newer
/// Lemmy-compatible deployments. Unusable rows are counted in `skipped`
/// rather than poisoning the whole index. Returns `None` for an
/// unrecognised envelope, or a non-empty one with no usable row: both
/// are remote drift, which must not read as an empty thread.
pub(crate) fn parse_comment_list(doc: &Value) -> Option<CommentPage> {
    let items = comment_array(doc)?;
    let comments: Vec<CommentViewData> = items.iter().filter_map(parse_comment_view).collect();
    if !items.is_empty() && comments.is_empty() {
        return None;
    }
    Some(CommentPage {
        skipped: items.len() - comments.len(),
        comments,
    })
}

/// Depth ordering for Lemmy `comment.path` (`0` + comment ids). Sorting
/// by path length parents-first is sufficient because every child path
/// extends its parent's path.
pub(crate) fn path_depth(path: &str) -> usize {
    path.split('.').filter(|part| !part.is_empty()).count()
}

pub(crate) fn parent_comment_number(path: &str) -> Option<&str> {
    let parts: Vec<&str> = path.split('.').filter(|part| !part.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    parts
        .get(parts.len() - 2)
        .copied()
        .filter(|part| *part != "0" && part.parse::<u64>().is_ok())
}

/// How much trust the REST payload may receive for one comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadTrust {
    /// Object and creator are both on the queried host: the payload is
    /// equivalent to a document served by that host after the synthetic
    /// AP conversion.
    Materialize,
    /// Object and creator share a foreign origin: use the REST row only
    /// as an index entry and dereference the object over AP.
    Dereference,
    /// Object/creator origins disagree — reject the row outright.
    Reject,
}

/// Classify a comment against the queried origin.
pub(crate) fn payload_trust(view: &CommentViewData, query_origin: &str) -> PayloadTrust {
    if !crate::search::resolve::same_origin(&view.ap_id, &view.creator_actor_id) {
        return PayloadTrust::Reject;
    }
    if crate::search::resolve::same_origin(&view.ap_id, query_origin) {
        PayloadTrust::Materialize
    } else {
        PayloadTrust::Dereference
    }
}

/// Convert a trusted same-host `CommentView` into the synthetic AP
/// `Note` shape described by the implementation contract. `post_ap_id`
/// is the fallback parent for top-level comments.
pub(crate) fn synthetic_note(
    view: &CommentViewData,
    query_origin: &str,
    post_ap_id: &str,
    indexed_parent_ap_id: Option<&str>,
) -> Value {
    // `path` is a chain of host-local numeric comment ids. Prefer the
    // indexed row's canonical AP id for the parent — federated Lemmy
    // comments often have object ids on their author's instance, so
    // blindly reconstructing `{origin}/comment/{id}` would point at
    // the wrong object. The reconstructed URL remains only a fallback
    // for an ancestor omitted from the index page.
    let parent = parent_comment_number(&view.path)
        .map(|id| {
            indexed_parent_ap_id
                .map(str::to_string)
                .unwrap_or_else(|| format!("{query_origin}/comment/{id}"))
        })
        .unwrap_or_else(|| post_ap_id.to_string());
    let mut note = json!({
        "type": "Note",
        "id": view.ap_id.clone(),
        "attributedTo": view.creator_actor_id.clone(),
        "content": view.content.clone(),
        // Lemmy/PieFed comment bodies are Markdown source, not the
        // rendered HTML their AP representation carries.
        "mediaType": "text/markdown",
        "inReplyTo": parent,
        "to": [pubby_sdk::AS_PUBLIC],
    });
    if let Some(published) = &view.published {
        note["published"] = json!(published);
    }
    if let Some(community) = view
        .community_ap_id
        .as_deref()
        .filter(|community| crate::search::resolve::same_origin(community, query_origin))
    {
        note["audience"] = json!(community);
        note["cc"] = json!([community]);
    }
    note
}

/// One unsigned JSON GET through the SSRF guard. A 404 is a successful
/// remote answer for circuit purposes; transport failures, 5xx and 429
/// count toward the domain circuit. Local validation/database errors do
/// not reach the breaker.
async fn rest_get(core: &ApCore, url: &str, timeout: Duration) -> Result<RestOutcome> {
    let Some(domain) = host(url) else {
        return Ok(RestOutcome::Failed);
    };
    if crate::search::resolve::domain_suspended(&core.db, &domain).await? {
        return Ok(RestOutcome::Failed);
    }
    if remote_gate::circuit_open(&core.redis, &domain, GateClass::Status).await {
        return Ok(RestOutcome::Failed);
    }

    // `host()` is port-stripped on purpose: circuit and suspension keys
    // follow the `actor_domain` convention, not the backend netloc.
    let mut http = delivery::http_client_core_with_timeout(core, timeout);
    http.max_body_bytes(REST_MAX_BODY_BYTES);
    let user_agent = core.config.federation.user_agent.clone();
    let url_owned = url.to_string();
    let (status, body) = sync_call(move || {
        let headers: HashMap<String, String> = [
            ("Accept".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), user_agent),
        ]
        .into_iter()
        .collect();
        match http.get(&url_owned, &headers) {
            Ok(resp) => (resp.status, Ok((resp.final_url.clone(), resp.json().ok()))),
            Err(e) => (0, Err(e.to_string())),
        }
    })
    .await;

    match (status, body) {
        (s, Ok((final_url, Some(doc)))) if (200..300).contains(&s) => {
            remote_gate::record_success(&core.redis, &domain, GateClass::Status).await;
            Ok(RestOutcome::Json { doc, final_url })
        }
        (s, Ok(_)) if (200..300).contains(&s) => {
            // A malformed JSON payload is a failed remote response, not
            // a local error — it may be transient implementation drift.
            remote_gate::record_failure(&core.redis, &core.config.jobs, &domain, GateClass::Status)
                .await;
            Ok(RestOutcome::Failed)
        }
        (404, Ok(_)) => {
            remote_gate::record_success(&core.redis, &domain, GateClass::Status).await;
            Ok(RestOutcome::NotFound)
        }
        _ => {
            remote_gate::record_failure(&core.redis, &core.config.jobs, &domain, GateClass::Status)
                .await;
            Ok(RestOutcome::Failed)
        }
    }
}

/// How long a double-404 capability negative is remembered per object.
/// Matches the NodeInfo negative TTL: a walk that re-probed every time
/// would repeat up to four unsigned GETs per `/context` read.
const UNSUPPORTED_TTL: Duration = Duration::from_secs(3600);

async fn unsupported_cached(core: &ApCore, key: &str) -> bool {
    RedisCache::new(core.redis.clone())
        .get(key)
        .await
        .ok()
        .flatten()
        .is_some()
}

async fn remember_unsupported(core: &ApCore, key: &str) {
    let _ = RedisCache::new(core.redis.clone())
        .set(key, &true, UNSUPPORTED_TTL)
        .await;
}

/// Fetch Lemmy's comment index for `post_id`, probing API v3 first and
/// v4 only when v3 is absent. The returned `u32` is the number of
/// remote GETs attempted so the caller can charge its walk budget.
pub(crate) async fn comment_list(
    core: &ApCore,
    origin: &str,
    post_id: u64,
    max_depth: u32,
    limit: u32,
    timeout: Duration,
) -> Result<(CommentListOutcome, u32)> {
    let unsupported_key = format!("lemmy:unsupported:comments:{origin}:{post_id}");
    if unsupported_cached(core, &unsupported_key).await {
        return Ok((CommentListOutcome::Unsupported, 0));
    }
    let mut requests = 0;
    for version in ["v3", "v4"] {
        let url = format!(
            "{origin}/api/{version}/comment/list?post_id={post_id}&max_depth={}&limit={}&sort=Old&type_=All",
            max_depth.max(1),
            limit.clamp(1, 50),
        );
        requests += 1;
        match rest_get(core, &url, timeout).await? {
            RestOutcome::Json { doc, final_url } => {
                // Unrecognised drift fails the probe so the AP fallback
                // runs, instead of reading as an empty thread.
                let Some(page) = parse_comment_list(&doc) else {
                    return Ok((CommentListOutcome::Failed, requests));
                };
                return Ok((
                    CommentListOutcome::Comments {
                        comments: page.comments,
                        skipped: page.skipped,
                        served_url: final_url,
                    },
                    requests,
                ));
            }
            // Only a missing v3 endpoint triggers the v4 probe. Any
            // other failure is transient/remote data trouble, not
            // evidence of a versioned capability change.
            RestOutcome::NotFound if version == "v3" => continue,
            RestOutcome::NotFound => {
                remember_unsupported(core, &unsupported_key).await;
                return Ok((CommentListOutcome::Unsupported, requests));
            }
            RestOutcome::Failed => return Ok((CommentListOutcome::Failed, requests)),
        }
    }
    Ok((CommentListOutcome::Unsupported, requests))
}

fn counts_from_view(view: &Value) -> Option<VoteCounts> {
    let counts = view
        .get("counts")
        .or_else(|| view.get("post").and_then(|p| p.get("counts")))
        .or_else(|| view.get("comment").and_then(|c| c.get("counts")))?;
    Some(VoteCounts {
        upvotes: i32::try_from(counts.get("upvotes").and_then(Value::as_i64)?).ok()?,
        downvotes: i32::try_from(counts.get("downvotes").and_then(Value::as_i64)?).ok()?,
    })
}

/// Parse the post/comment count response. Both wrapper-shaped and
/// already-unwrapped view objects are accepted; `score` is deliberately
/// ignored because it is a net value, not a vote total.
pub(crate) fn parse_counts(doc: &Value) -> Option<VoteCounts> {
    for key in ["post_view", "comment_view", "view"] {
        if let Some(view) = doc.get(key) {
            if let Some(counts) = counts_from_view(view) {
                return Some(counts);
            }
        }
    }
    counts_from_view(doc)
}

/// Fetch vote totals for a Lemmy `/post/{n}` or `/comment/{n}` AP id.
/// v4 is probed only when v3 is absent, mirroring `comment/list`; the
/// returned `u32` is the number of remote GETs attempted.
pub(crate) async fn vote_counts(
    core: &ApCore,
    ap_id: &str,
    timeout: Duration,
) -> Result<(CountsOutcome, u32)> {
    let Some(origin) = origin_of(ap_id) else {
        return Ok((CountsOutcome::Unsupported, 0));
    };
    let (kind, id) = if let Some(id) = post_id_from_ap_id(ap_id) {
        ("post", id)
    } else if let Some(id) = comment_id_from_ap_id(ap_id) {
        ("comment", id)
    } else {
        return Ok((CountsOutcome::Unsupported, 0));
    };
    let unsupported_key = format!("lemmy:unsupported:counts:{ap_id}");
    if unsupported_cached(core, &unsupported_key).await {
        return Ok((CountsOutcome::Unsupported, 0));
    }
    let mut requests = 0;
    for version in ["v3", "v4"] {
        let url = format!("{origin}/api/{version}/{kind}?id={id}");
        requests += 1;
        match rest_get(core, &url, timeout).await? {
            RestOutcome::Json { doc, final_url } => {
                // A cross-origin redirect means the counts were served
                // by a host other than the object's own origin — fail
                // closed exactly like the comment list does.
                if !crate::search::resolve::same_origin(&final_url, &origin) {
                    return Ok((CountsOutcome::Failed, requests));
                }
                let outcome = match parse_counts(&doc) {
                    Some(counts) => CountsOutcome::Counts(counts),
                    None => {
                        tracing::debug!(%url, "lemmy count payload lacks vote totals");
                        CountsOutcome::Failed
                    }
                };
                return Ok((outcome, requests));
            }
            RestOutcome::NotFound if version == "v3" => continue,
            RestOutcome::NotFound => {
                remember_unsupported(core, &unsupported_key).await;
                return Ok((CountsOutcome::Unsupported, requests));
            }
            RestOutcome::Failed => return Ok((CountsOutcome::Failed, requests)),
        }
    }
    Ok((CountsOutcome::Unsupported, requests))
}

/// Whether a NodeInfo `software.name` selects the Lemmy-like REST
/// backend (`lemmy`/`piefed`). Kept pure so backend selection is
/// unit-testable without a NodeInfo fetch.
pub(crate) fn is_lemmy_like_software(software: Option<&str>) -> bool {
    matches!(software, Some("lemmy" | "piefed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_selection_matches_lemmy_compatible_software() {
        assert!(is_lemmy_like_software(Some("lemmy")));
        assert!(is_lemmy_like_software(Some("piefed")));
        assert!(!is_lemmy_like_software(Some("mbin")));
        assert!(!is_lemmy_like_software(Some("mastodon")));
        assert!(!is_lemmy_like_software(None));
    }

    #[test]
    fn parses_wrapped_and_bare_comment_lists() {
        let comment = json!({
            "comment": {
                "id": 12, "ap_id": "https://lemmy.test/comment/12",
                "content": "<p>hello</p>", "published": "2026-01-01T00:00:00Z",
                "path": "0.12", "deleted": true, "removed": false
            },
            "creator": {"actor_id": "https://lemmy.test/u/alice"},
            "community": {"actor_id": "https://lemmy.test/c/rust"},
            "counts": {"upvotes": 5, "downvotes": 2, "score": 3}
        });
        let wrapped = parse_comment_list(&json!({"comments": [comment]}))
            .unwrap()
            .comments;
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].ap_id, "https://lemmy.test/comment/12");
        assert_eq!(path_depth(&wrapped[0].path), 2);
        assert_eq!(wrapped[0].upvotes, Some(5));
        assert_eq!(wrapped[0].downvotes, Some(2));
        assert!(wrapped[0].deleted);
        assert!(!wrapped[0].removed);
        let bare = parse_comment_list(&json!([comment, {"unexpected": true}])).unwrap();
        assert_eq!(bare.comments.len(), 1);
        assert_eq!(bare.skipped, 1);
        assert!(parse_comment_list(&json!({"comments": []}))
            .unwrap()
            .comments
            .is_empty());
    }

    #[test]
    fn unrecognised_comment_list_shapes_are_not_an_empty_thread() {
        for doc in [
            json!({"unexpected": []}),
            json!({"data": "unexpected"}),
            json!({"data": [{"comment": {"id": 1, "ap_id": "https://lemmy.test/comment/1"}, "creator": {"actor_id": "https://lemmy.test/u/a"}}]}),
            json!(null),
            json!({"comments": [{"foo": 1}]}),
        ] {
            assert!(parse_comment_list(&doc).is_none(), "{doc}");
        }
    }

    #[test]
    fn trust_rule_distinguishes_local_foreign_and_mismatched_rows() {
        let base = CommentViewData {
            local_id: 1,
            ap_id: "https://lemmy.test/comment/1".to_string(),
            creator_actor_id: "https://lemmy.test/u/alice".to_string(),
            content: String::new(),
            published: None,
            path: "0.1".to_string(),
            community_ap_id: None,
            deleted: false,
            removed: false,
            upvotes: None,
            downvotes: None,
        };
        assert_eq!(
            payload_trust(&base, "https://lemmy.test"),
            PayloadTrust::Materialize
        );
        let foreign = CommentViewData {
            ap_id: "https://other.test/comment/9".to_string(),
            creator_actor_id: "https://other.test/u/bob".to_string(),
            ..base.clone()
        };
        assert_eq!(
            payload_trust(&foreign, "https://lemmy.test"),
            PayloadTrust::Dereference
        );
        let mismatched = CommentViewData {
            creator_actor_id: "https://other.test/u/bob".to_string(),
            ..base
        };
        assert_eq!(
            payload_trust(&mismatched, "https://lemmy.test"),
            PayloadTrust::Reject
        );
    }

    #[test]
    fn synthetic_note_maps_parent_published_and_audience() {
        let view = CommentViewData {
            local_id: 22,
            ap_id: "https://lemmy.test/comment/22".to_string(),
            creator_actor_id: "https://lemmy.test/u/alice".to_string(),
            content: "<p>child</p>".to_string(),
            published: Some("2026-01-01T00:00:00Z".to_string()),
            path: "0.10.22".to_string(),
            community_ap_id: Some("https://lemmy.test/c/rust".to_string()),
            deleted: false,
            removed: false,
            upvotes: None,
            downvotes: None,
        };
        let note = synthetic_note(
            &view,
            "https://lemmy.test",
            "https://lemmy.test/post/7",
            None,
        );
        assert_eq!(note["inReplyTo"], "https://lemmy.test/comment/10");
        let indexed = synthetic_note(
            &view,
            "https://lemmy.test",
            "https://lemmy.test/post/7",
            Some("https://author.example/comment/99"),
        );
        assert_eq!(indexed["inReplyTo"], "https://author.example/comment/99");
        assert_eq!(note["audience"], "https://lemmy.test/c/rust");
        assert_eq!(note["to"][0], pubby_sdk::AS_PUBLIC);
        assert_eq!(note["mediaType"], "text/markdown");
        assert_eq!(note["published"], "2026-01-01T00:00:00Z");
        let foreign_community = synthetic_note(
            &CommentViewData {
                community_ap_id: Some("https://other.test/c/rust".to_string()),
                ..view.clone()
            },
            "https://lemmy.test",
            "https://lemmy.test/post/7",
            None,
        );
        assert!(foreign_community.get("audience").is_none());
        assert!(foreign_community.get("cc").is_none());
        let root = CommentViewData {
            path: "0.22".to_string(),
            ..view
        };
        let note = synthetic_note(
            &root,
            "https://lemmy.test",
            "https://lemmy.test/post/7",
            None,
        );
        assert_eq!(note["inReplyTo"], "https://lemmy.test/post/7");
    }

    #[test]
    fn parses_vote_counts_without_using_score() {
        let doc = json!({"post_view": {"counts": {"upvotes": 10, "downvotes": 4, "score": 6}}});
        assert_eq!(
            parse_counts(&doc),
            Some(VoteCounts {
                upvotes: 10,
                downvotes: 4
            })
        );
        assert!(parse_counts(&json!({"post_view": {"counts": {"score": 6}}})).is_none());
    }

    #[test]
    fn parses_host_local_ids_and_origins() {
        assert_eq!(post_id_from_ap_id("https://lemmy.test/post/42"), Some(42));
        assert_eq!(
            comment_id_from_ap_id("https://lemmy.test/comment/43"),
            Some(43)
        );
        assert_eq!(post_id_from_ap_id("https://lemmy.test/comment/42"), None);
        assert_eq!(
            origin_of("https://lemmy.test:8443/post/42").as_deref(),
            Some("https://lemmy.test:8443")
        );
        assert_eq!(
            host_with_port("http://127.0.0.1:4000/post/42").as_deref(),
            Some("127.0.0.1:4000")
        );
    }
}
