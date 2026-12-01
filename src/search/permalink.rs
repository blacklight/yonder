//! HTML-permalink → AP-object URL rewriting for the Threadiverse.
//!
//! Lemmy/PieFed comment permalinks (`/post/{post}/{comment}`) are
//! HTML-only: fetching them with `Accept: application/activity+json`
//! 404s because the AP object lives at `/comment/{comment}`. The
//! rewrite is deliberately narrow — only the exact two-numeric-id
//! shape rewrites; `/c/{name}`, `/u/{name}`, `/post/{id}` and
//! `/comment/{id}` pass through untouched (they are already fetchable
//! or not rewritable), and anything else is left to the plain fetch
//! plus the HTML `<link rel="alternate">` fallback.

use scraper::{Html, Selector};

/// Rewrite `url` to its AP-addressable object URL when it matches a
/// known HTML-only permalink shape. `None` for pass-through shapes and
/// non-matching URLs — the caller then fetches the original.
pub fn rewrite_activity_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = parsed
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let numeric = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    match segments.as_slice() {
        // Lemmy/PieFed `/post/{post_id}/{comment_id}` — the comment's
        // AP object id is `/comment/{comment_id}` on the same origin.
        ["post", post_id, comment_id] if numeric(post_id) && numeric(comment_id) => {
            let mut rewritten = parsed.clone();
            rewritten.set_path(&format!("/comment/{comment_id}"));
            rewritten.set_query(None);
            rewritten.set_fragment(None);
            Some(rewritten.to_string())
        }
        _ => None,
    }
}

/// The `<link rel="alternate" type="application/activity+json">` href
/// of an HTML page — a server's own declaration of the AP object for
/// the page. First match wins; empty hrefs are ignored.
pub fn html_activity_alternate(doc: &str) -> Option<String> {
    let html = Html::parse_document(doc);
    let sel = Selector::parse("link[href]").ok()?;
    html.select(&sel)
        .filter(|e| {
            let rel = e.value().attr("rel").unwrap_or_default();
            let ty = e.value().attr("type").unwrap_or_default();
            rel.split_ascii_whitespace()
                .any(|token| token.eq_ignore_ascii_case("alternate"))
                && ty
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/activity+json")
        })
        .filter_map(|e| e.value().attr("href").map(str::to_string))
        .find(|href| !href.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lemmy_comment_permalink_rewrites_to_comment_object() {
        assert_eq!(
            rewrite_activity_url("https://lemmy.ml/post/53409790/28198594"),
            Some("https://lemmy.ml/comment/28198594".to_string())
        );
        // Query/fragment belong to the web page, not the AP object.
        assert_eq!(
            rewrite_activity_url("https://lemmy.ml/post/53409790/28198594?x=1#top"),
            Some("https://lemmy.ml/comment/28198594".to_string())
        );
    }

    #[test]
    fn pass_through_shapes_do_not_rewrite() {
        for url in [
            "https://lemmy.ml/c/selfhost",
            "https://lemmy.ml/u/alice",
            "https://lemmy.ml/post/53409790",
            "https://lemmy.ml/comment/28198594",
        ] {
            assert_eq!(rewrite_activity_url(url), None, "{url}");
        }
    }

    #[test]
    fn non_numeric_segments_do_not_rewrite() {
        // A non-numeric trailing segment is not a Lemmy comment id.
        assert_eq!(
            rewrite_activity_url("https://lemmy.ml/post/53409790/edit"),
            None
        );
        assert_eq!(
            rewrite_activity_url("https://lemmy.ml/post/x/28198594"),
            None
        );
    }

    #[test]
    fn rewrite_preserves_port_and_scheme() {
        assert_eq!(
            rewrite_activity_url("http://localhost:8536/post/10/20"),
            Some("http://localhost:8536/comment/20".to_string())
        );
    }

    #[test]
    fn html_alternate_extracts_activity_link() {
        let doc = r#"<!doctype html><html><head>
            <link rel="alternate" type="application/activity+json" href="https://lemmy.ml/comment/42"/>
            <link rel="stylesheet" href="/x.css"/>
            </head><body></body></html>"#;
        assert_eq!(
            html_activity_alternate(doc),
            Some("https://lemmy.ml/comment/42".to_string())
        );
        assert_eq!(
            html_activity_alternate("<html><head></head><body>none</body></html>"),
            None
        );
    }

    #[test]
    fn html_alternate_accepts_rel_tokens_case_and_type_parameters() {
        let doc = r#"<!doctype html><html><head>
            <link rel="nofollow alternate" type="Application/Activity+JSON; charset=utf-8"
                  href="https://lemmy.ml/comment/43"/>
            </head><body></body></html>"#;
        assert_eq!(
            html_activity_alternate(doc),
            Some("https://lemmy.ml/comment/43".to_string())
        );
    }
}
