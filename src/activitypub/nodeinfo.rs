//! Remote instance software detection via NodeInfo — used by the
//! event RSVP protocol selection (plan.md §7.3): Friendica/Hubzilla
//! answer `Accept`/`Reject` on the event itself, everyone else takes
//! `Join`.
//!
//! `software_of(host)` fetches `https://{host}/.well-known/nodeinfo`,
//! follows the `links[]` entry with rel
//! `http://nodeinfo.diaspora.software/ns/doc/2.0` (falling back to any
//! `…/ns/doc/` link), and reads `software.name`. Fetches go through
//! pubby's SSRF-guarded [`HttpClient`] — unsigned is fine, NodeInfo
//! documents are public. Results cache in Redis: 24 h positive,
//! 1 h negative.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cache::RedisCache;

use super::{actors::sync_call, ApCore};

const POSITIVE_TTL: Duration = Duration::from_secs(24 * 3600);
const NEGATIVE_TTL: Duration = Duration::from_secs(3600);

fn cache_key(host: &str) -> String {
    format!("nodeinfo:software:{host}")
}

pub(crate) struct SoftwareLookup {
    pub software: Option<String>,
    pub requests: u32,
    /// `false` when the walk deadline truncated the probe — the caller
    /// treats the lookup as incomplete rather than a negative answer.
    pub completed: bool,
}

struct SoftwareProbe {
    software: Option<String>,
    requests: u32,
    completed: bool,
}

pub(crate) async fn cached_software_of(core: &ApCore, host: &str) -> Option<Option<String>> {
    let cache = RedisCache::new(core.redis.clone());
    let cached = cache.get(&cache_key(host)).await.ok()??;
    Some(cached.get("s").and_then(|v| v.as_str()).map(str::to_string))
}

/// The software name a host's NodeInfo advertises, or `None` when it
/// can't be determined (fetch failed, no doc link, no `software.name`).
/// Cached — repeat calls for the same host are Redis reads.
pub async fn software_of(core: &ApCore, host: &str) -> Option<String> {
    software_lookup(core, host, None).await.software
}

pub(crate) async fn software_lookup_within(
    core: &ApCore,
    host: &str,
    deadline: Instant,
) -> SoftwareLookup {
    software_lookup(core, host, Some(deadline)).await
}

async fn software_lookup(core: &ApCore, host: &str, deadline: Option<Instant>) -> SoftwareLookup {
    if let Some(software) = cached_software_of(core, host).await {
        return SoftwareLookup {
            software,
            requests: 0,
            completed: true,
        };
    }
    let probe = fetch_software(core, host, deadline).await;
    if probe.completed {
        let cache = RedisCache::new(core.redis.clone());
        let value = json!({"s": probe.software});
        let ttl = if probe.software.is_some() {
            POSITIVE_TTL
        } else {
            NEGATIVE_TTL
        };
        let _ = cache.set(&cache_key(host), &value, ttl).await;
    }
    SoftwareLookup {
        software: probe.software,
        requests: probe.requests,
        completed: probe.completed,
    }
}

/// One SSRF-guarded GET → parsed JSON, or `None` on any failure.
async fn fetch_json(core: &ApCore, url: &str, timeout: Duration) -> Option<Value> {
    let url = url.to_string();
    let relaxed = core.config.federation.allow_private_targets;
    sync_call(move || {
        let http = if relaxed {
            pubby_sdk::http::HttpClient::new_relaxed(timeout)
        } else {
            pubby_sdk::http::HttpClient::new(timeout)
        };
        let headers: HashMap<String, String> = [(
            "Accept".to_string(),
            "application/json, application/activity+json".to_string(),
        )]
        .into_iter()
        .collect();
        let resp = http.get(&url, &headers).ok()?;
        if !resp.is_success() {
            return None;
        }
        resp.json().ok()
    })
    .await
}

fn request_timeout(core: &ApCore, deadline: Option<Instant>) -> Option<Duration> {
    let configured = Duration::from_secs(core.config.federation.request_timeout_seconds);
    let Some(deadline) = deadline else {
        return Some(configured);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        None
    } else {
        Some(configured.min(remaining))
    }
}

async fn fetch_software(core: &ApCore, host: &str, deadline: Option<Instant>) -> SoftwareProbe {
    let mut probe = SoftwareProbe {
        software: None,
        requests: 0,
        completed: false,
    };
    let Some(timeout) = request_timeout(core, deadline) else {
        return probe;
    };
    let well_known = format!("https://{host}/.well-known/nodeinfo");
    probe.requests += 1;
    let Some(doc) = fetch_json(core, &well_known, timeout).await else {
        probe.completed = deadline.is_none_or(|deadline| Instant::now() < deadline);
        return probe;
    };
    let Some(href) = nodeinfo_doc_href(&doc) else {
        probe.completed = true;
        return probe;
    };
    let Some(timeout) = request_timeout(core, deadline) else {
        return probe;
    };
    probe.requests += 1;
    let Some(doc2) = fetch_json(core, &href, timeout).await else {
        probe.completed = deadline.is_none_or(|deadline| Instant::now() < deadline);
        return probe;
    };
    probe.completed = true;
    probe.software = doc2
        .get("software")
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(str::to_lowercase);
    probe
}

/// Pick the nodeinfo document link: prefer the 2.0 rel, else any
/// `…/ns/doc/…` href.
fn nodeinfo_doc_href(doc: &Value) -> Option<String> {
    let links = doc.get("links").and_then(Value::as_array)?;
    let mut fallback = None;
    for link in links {
        let Some(href) = link.get("href").and_then(Value::as_str) else {
            continue;
        };
        let rel = link.get("rel").and_then(Value::as_str).unwrap_or("");
        if rel == "http://nodeinfo.diaspora.software/ns/doc/2.0" {
            return Some(href.to_string());
        }
        if rel.contains("/ns/doc/") && fallback.is_none() {
            fallback = Some(href.to_string());
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_20_link_then_any_doc_link() {
        let doc = json!({
            "links": [
                {"rel": "http://nodeinfo.diaspora.software/ns/doc/1.0", "href": "https://h/ni/1"},
                {"rel": "http://nodeinfo.diaspora.software/ns/doc/2.0", "href": "https://h/ni/2"},
            ]
        });
        assert_eq!(nodeinfo_doc_href(&doc).as_deref(), Some("https://h/ni/2"));
        let doc = json!({
            "links": [
                {"rel": "self", "href": "https://h/x"},
                {"rel": "http://nodeinfo.diaspora.software/ns/doc/1.0", "href": "https://h/ni/1"},
            ]
        });
        assert_eq!(nodeinfo_doc_href(&doc).as_deref(), Some("https://h/ni/1"));
        assert!(nodeinfo_doc_href(&json!({"links": []})).is_none());
    }
}
