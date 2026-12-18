//! Shared guards for remote-controlled URL strings.
//!
//! Actor `url`s, status permalinks, media attachment URLs, quote
//! targets and preview-card links arrive verbatim from remote
//! ActivityPub documents and are stored as received — ingest can't
//! trust them, but the stored value is kept for provenance. Entity
//! rendering re-validates through [`safe_remote_url`] so a hostile or
//! broken document can never emit a non-http(s) URL into the API: a
//! `javascript:` permalink bound to `href`/`window.open` by a client
//! is a stored-XSS vector (the SPA keeps its session token in
//! `localStorage`).

use std::borrow::Cow;

use serde_json::Value;

/// The URL's serialization when `raw` is an absolute `http`/`https`
/// URL with a host; `None` for anything else (`javascript:`, `data:`,
/// relative paths, unparseable input). `mailto:` is deliberately not
/// allowed — these fields are permalink/profile/media links, not
/// contact addresses.
pub(crate) fn safe_remote_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(url.to_string())
}

/// [`safe_remote_url`] mapped into a JSON string, `null` when unsafe —
/// the shape entity fields take when the stored value can't be
/// emitted (Mastodon likewise never serves non-http(s) permalinks).
pub(crate) fn safe_url_json(raw: &str) -> Value {
    safe_remote_url(raw).map_or(Value::Null, Value::String)
}

/// [`safe_url_json`] for an optional stored value.
pub(crate) fn safe_opt_url_json(raw: Option<&str>) -> Value {
    raw.and_then(safe_remote_url)
        .map_or(Value::Null, Value::String)
}

/// Click-ID and email-suite parameters that exist only to attribute a
/// click — exact (case-insensitive) names. Drawn from Firefox's ETP
/// query-stripping list, Brave's, and the ad platforms' own docs:
/// Meta, Google Ads, Microsoft, DoubleClick, X, TikTok, LinkedIn,
/// Reddit, Snapchat, Pinterest, Yandex, Adobe, Impact; Mailchimp,
/// HubSpot, Marketo, Vero, Omeda, MailerLite, Wicked Reports, Drip;
/// Instagram share; Mapp/Webtrekk media code.
const TRACKER_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "gclsrc",
    "gbraid",
    "wbraid",
    "msclkid",
    "dclid",
    "twclid",
    "ttclid",
    "li_fat_id",
    "rdt_cid",
    "sccid",
    "epik",
    "yclid",
    "ysclid",
    "s_kwcid",
    "irclickid",
    "mc_cid",
    "mc_eid",
    "_hsenc",
    "_hsmi",
    "hsctatracking",
    "mkt_tok",
    "vero_id",
    "vero_conv",
    "oly_anon_id",
    "oly_enc_id",
    "ml_subscriber",
    "ml_subscriber_hash",
    "wickedid",
    "__s",
    "igshid",
    "igsh",
    "wt_mc",
    "wtmc",
];

/// Campaign-parameter prefixes owned by the analytics suites that
/// define them: Google Analytics (`utm_`), Matomo (`mtm_`, `pk_`,
/// legacy `piwik_`), etracker (`etcc_`).
const TRACKER_PREFIXES: &[&str] = &["utm_", "mtm_", "pk_", "piwik_", "etcc_"];

fn is_tracker_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    TRACKER_PREFIXES.iter().any(|p| k.starts_with(p)) || TRACKER_PARAMS.contains(&k.as_str())
}

/// `raw` with every tracking query parameter removed — `utm_*`, the
/// ad-platform click IDs and the email/analytics campaign families
/// (see [`TRACKER_PARAMS`]/[`TRACKER_PREFIXES`]). Trackers have no
/// place in content Yonder stores, serves or fetches, inbound or
/// outbound. Returns `raw` untouched when no parameter matches or the
/// value doesn't parse: only a real match rewrites, so no url-crate
/// normalization leaks into otherwise-verbatim hrefs.
pub(crate) fn strip_trackers(raw: &str) -> Cow<'_, str> {
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return Cow::Borrowed(raw);
    };
    if !url.query_pairs().any(|(k, _)| is_tracker_key(k.as_ref())) {
        return Cow::Borrowed(raw);
    }
    let mut clean = url.clone();
    clean.query_pairs_mut().clear().extend_pairs(
        url.query_pairs()
            .filter(|(k, _)| !is_tracker_key(k.as_ref())),
    );
    if clean.query() == Some("") {
        clean.set_query(None);
    }
    Cow::Owned(clean.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn accepts_http_and_https() {
        assert_eq!(
            safe_remote_url("https://example.com/@alice").as_deref(),
            Some("https://example.com/@alice")
        );
        assert_eq!(
            safe_remote_url("http://example.com:8080/s/1").as_deref(),
            Some("http://example.com:8080/s/1")
        );
    }

    #[test]
    fn rejects_unsafe_and_hostless() {
        for raw in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "mailto:a@b.c",
            "ftp://example.com/x",
            "/relative/path",
            "not a url",
            "",
        ] {
            assert_eq!(safe_remote_url(raw), None, "{raw}");
        }
    }

    #[test]
    fn json_helpers_emit_null_when_unsafe() {
        assert_eq!(safe_url_json("javascript:alert(1)"), Value::Null);
        assert_eq!(
            safe_url_json("https://x.test/s/1"),
            json!("https://x.test/s/1")
        );
        assert_eq!(safe_opt_url_json(None), Value::Null);
        assert_eq!(
            safe_opt_url_json(Some("https://x.test")),
            json!("https://x.test/")
        );
    }

    #[test]
    fn strips_utm_parameters() {
        assert_eq!(
            strip_trackers("https://example.com/post?a=1&utm_source=rss&utm_medium=social&b=2"),
            "https://example.com/post?a=1&b=2"
        );
        // Only-utm queries lose the `?` entirely.
        assert_eq!(
            strip_trackers("https://example.com/post?utm_campaign=x"),
            "https://example.com/post"
        );
        // Case-insensitive match on the parameter name.
        assert_eq!(
            strip_trackers("https://example.com/p?UTM_Source=x&keep=1"),
            "https://example.com/p?keep=1"
        );
        // A parameter merely containing `utm` survives; `utm_` prefix
        // decides.
        assert_eq!(
            strip_trackers("https://example.com/p?notutm_source=x&utm_x=1"),
            "https://example.com/p?notutm_source=x"
        );
    }

    #[test]
    fn strips_known_click_ids_and_campaign_families() {
        assert_eq!(
            strip_trackers(
                "https://example.com/p?fbclid=AbC&id=1&gclid=E_f&wt_mc=newsletter.n1.x\
                 &mtm_campaign=c&etcc_med=mail&pk_kwd=k&piwik_campaign=old&keep=2"
            ),
            "https://example.com/p?id=1&keep=2"
        );
        // Case-insensitive on both families and exact names.
        assert_eq!(
            strip_trackers("https://example.com/p?FbClId=x&WT_MC=y"),
            "https://example.com/p"
        );
        // Borderline generic names stay — they can carry functional
        // values on unrelated sites.
        assert_eq!(
            strip_trackers("https://example.com/p?ref=main&si=1&spm=x"),
            "https://example.com/p?ref=main&si=1&spm=x"
        );
    }

    #[test]
    fn leaves_clean_and_unparseable_urls_untouched() {
        for raw in [
            "https://example.com/post",
            "https://example.com/post?a=1&utm=not-a-prefix", // `utm=` without `_`
            "https://example.com/post?source=rss",
            "/relative/path",
            "mailto:a@b.c",
            "not a url",
            "",
        ] {
            assert_eq!(strip_trackers(raw), raw, "{raw}");
        }
    }
}
