//! Status HTML rendering — epic 12's hardened pipeline.
//!
//! Two source formats, one output contract: sanitized HTML safe to
//! serve in the Status entity and the AP `content` field.
//!
//! - `text/plain` renders through pubby's [`render_post_html`] (full
//!   escaping, http(s) linkification, `#tag` → `rel="tag"` anchors,
//!   `<br>` newlines); resolved `@mentions` are then turned into
//!   profile anchors by [`enhance_html`].
//! - `text/markdown` renders through `pulldown-cmark` and then the
//!   [`ammonia`] allowlist — no `script`/`style`/`iframe`, `href`/`src`
//!   schemes restricted to `content.valid_url_schemes`. `![alt](url)`
//!   images are the one deliberate exception to the no-`img` rule:
//!   they render inline with the alt text repeated as a visible
//!   caption, and [`markdown_images`] exposes the same URLs/alt text so
//!   ActivityPub can also deliver them as standard attachments for
//!   implementations without inline-image support. The same
//!   [`enhance_html`] pass linkifies bare URLs/`#tags`/`@mentions` in
//!   text nodes only (`code`/`pre`/`a`/caption subtrees are skipped, so
//!   code spans, already-rendered links and captions are never
//!   touched) and collects the hashtag list.
//!
//! [`sanitize_html`] reuses the strict allowlist for inbound remote
//! `content` — remote HTML is never trusted raw.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use pubby_sdk::{
    content::{html_escape, RenderedContent},
    is_linkable_url, render_link_anchor, render_post_html,
};
use regex::Regex;

use crate::config::Config;

/// What a render pass produced: the sanitized HTML plus the normalized
/// hashtag names found (feed `tags`/`status_tags`).
#[derive(Debug, Clone)]
pub struct RenderedPost {
    /// Sanitized HTML — stored in `statuses.content_html`.
    pub html: String,
    /// Normalized (lowercase) hashtag names, in encounter order.
    pub hashtags: Vec<String>,
}

/// A resolved mention for the enhancement pass: the literal `@token`
/// as it appears in source (e.g. `@alice`, `@bob@remote.example`) and
/// the profile/actor URL to link to.
#[derive(Debug, Clone)]
pub struct MentionLink {
    /// The literal mention token in the text, without ambiguity.
    pub token: String,
    /// Absolute URL the anchor points to.
    pub href: String,
    /// The resolved acct without a leading `@` — `alice` for a local
    /// account, `alice@remote.example` for a remote one. Drives the
    /// anchor label (see [`mention_label`]).
    pub acct: String,
}

/// The `#tag` target URL: `{base}/tags/{name}` — Mastodon's shape,
/// with the name percent-encoded as one path segment (`#Scheinkünstler`
/// → `/tags/scheink%C3%BCnstler`).
pub fn hashtag_url(base_url: &str) -> impl Fn(&str) -> String + '_ {
    let base = base_url.trim_end_matches('/');
    move |name: &str| crate::feeds::data::tag_url(base, name)
}

/// Render `source` per `content_type`. `mentions` are the resolved
/// tokens from [`crate::posts::mentions`] (unresolved tokens stay
/// escaped text). Falls back to plain rendering for unknown content
/// types — callers validate the type beforehand.
pub fn render(
    source: &str,
    content_type: &str,
    mentions: &[MentionLink],
    base_url: &str,
    config: &Config,
) -> RenderedPost {
    let tag_url = hashtag_url(base_url);
    match content_type {
        "text/markdown" => {
            let mut html = String::new();
            let options = pulldown_cmark::Options::ENABLE_TABLES
                | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
                | pulldown_cmark::Options::ENABLE_TASKLISTS;
            // Lift math out of the source before pulldown-cmark can
            // eat backslash escapes (`\\` → `\`, `\,` → `,`) — the
            // rendered HTML then carries placeholder tokens swapped
            // for `data-yonder-math` spans below.
            let (masked, math_spans) = if config.math.enabled {
                let protected = markdown_math_protected(source, options);
                super::math::extract_source_math(source, &protected, &config.math)
            } else {
                (source.to_string(), Vec::new())
            };
            let parser = pulldown_cmark::Parser::new_ext(&masked, options);
            pulldown_cmark::html::push_html(&mut html, parser);
            let html = sanitize_markdown_html(&html, config);
            let html = inline_image_spans(&html);
            let (html, hashtags) = enhance_html(&html, mentions, &tag_url, config);
            let html = super::math::materialize_tokens(&html, &math_spans);
            let html = super::math::inject_markers(&html, &config.math);
            RenderedPost { html, hashtags }
        }
        _ => {
            let source = strip_source_url_trackers(source);
            let (masked, math_spans) = if config.math.enabled {
                let protected = plain_url_ranges(&source);
                super::math::extract_source_math(&source, &protected, &config.math)
            } else {
                (source.to_string(), Vec::new())
            };
            let RenderedContent { html, mut hashtags } = render_post_html(&masked, &tag_url);
            let (html, found) = enhance_html(&html, mentions, &tag_url, config);
            for tag in found {
                if !hashtags.contains(&tag) {
                    hashtags.push(tag);
                }
            }
            let html = super::math::materialize_tokens(&html, &math_spans);
            let html = super::math::inject_markers(&html, &config.math);
            RenderedPost { html, hashtags }
        }
    }
}

/// Source byte ranges in Markdown `source` where math must stay
/// literal — inline code, code blocks, raw HTML, footnote refs, and
/// everything inside links/images (matching the `code`/`a` skip list
/// [`super::math::inject_markers`] applies to rendered HTML). Link and
/// image containers are tracked by depth so their text *and*
/// destination stay protected regardless of how pulldown spans the
/// tag events.
fn markdown_math_protected(
    source: &str,
    options: pulldown_cmark::Options,
) -> Vec<std::ops::Range<usize>> {
    use pulldown_cmark::{Event, Tag, TagEnd};
    let mut ranges = Vec::new();
    let mut link_depth = 0usize;
    for (event, range) in pulldown_cmark::Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                link_depth += 1;
                ranges.push(range);
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                link_depth = link_depth.saturating_sub(1);
                ranges.push(range);
            }
            _ if link_depth > 0 => ranges.push(range),
            Event::Code(_)
            | Event::Html(_)
            | Event::InlineHtml(_)
            | Event::FootnoteReference(_) => ranges.push(range),
            _ => {}
        }
    }
    ranges.sort_by_key(|r| r.start);
    ranges
}

/// Source byte ranges of http(s) URLs in plain text — the same pattern
/// pubby's [`render_post_html`] linkifies, so `$…$` inside a URL is
/// never mistaken for math (it would render inside the anchor anyway).
fn plain_url_ranges(source: &str) -> Vec<std::ops::Range<usize>> {
    static URL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"https?://[^\s<>"']+"#).unwrap());
    URL_RE.find_iter(source).map(|m| m.range()).collect()
}

/// `source` with `utm_*` parameters stripped from every http(s) URL
/// token — pubby's [`render_post_html`] linkifies tokens verbatim, so
/// the strip must happen before it. Only the rendered HTML is cleaned;
/// the caller keeps storing the author's source text untouched.
fn strip_source_url_trackers(source: &str) -> Cow<'_, str> {
    let ranges = plain_url_ranges(source);
    if ranges.is_empty() {
        return Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len());
    let mut last = 0usize;
    for r in ranges {
        out.push_str(&source[last..r.start]);
        out.push_str(&crate::urls::strip_trackers(&source[r.clone()]));
        last = r.end;
    }
    out.push_str(&source[last..]);
    Cow::Owned(out)
}

/// A Markdown `![alt](url)` image, normalized for federation: the URL
/// is scheme-checked against `content.valid_url_schemes` and the alt
/// text is the flattened image description (capped like media alt
/// text). Deduplicated by `(url, alt)` in source order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// The image URL as written in the Markdown source.
    pub url: String,
    /// Flattened alt text (empty when the image has none).
    pub alt: String,
}

/// Extract the renderable inline images from Markdown `source`.
/// `pulldown-cmark` only reports image syntax — code spans/blocks and
/// raw HTML never produce events — and the same scheme allowlist the
/// HTML sanitizer applies keeps `javascript:`/`data:` URLs out of the
/// ActivityPub `attachment` list.
pub fn markdown_images(source: &str, config: &Config) -> Vec<InlineImage> {
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS;
    let mut events = pulldown_cmark::Parser::new_ext(source, options);
    let mut images = Vec::new();
    let mut seen = HashSet::new();

    while let Some(event) = events.next() {
        let pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) = event
        else {
            continue;
        };
        let mut alt = String::new();
        let mut depth = 0usize;
        for event in events.by_ref() {
            match event {
                pulldown_cmark::Event::Start(_) => depth += 1,
                pulldown_cmark::Event::End(pulldown_cmark::TagEnd::Image) if depth == 0 => break,
                pulldown_cmark::Event::End(_) => depth = depth.saturating_sub(1),
                pulldown_cmark::Event::Text(text) | pulldown_cmark::Event::Code(text) => {
                    alt.push_str(&text);
                }
                pulldown_cmark::Event::InlineMath(text)
                | pulldown_cmark::Event::DisplayMath(text) => {
                    alt.push('$');
                    alt.push_str(&text);
                    alt.push('$');
                }
                pulldown_cmark::Event::SoftBreak | pulldown_cmark::Event::HardBreak => {
                    alt.push(' ');
                }
                _ => {}
            }
        }
        let alt: String = alt.split_whitespace().collect::<Vec<_>>().join(" ");
        let alt: String = alt.chars().take(5000).collect();
        // The attachment URL federates — strip its trackers too, so it
        // matches the sanitized inline `<img src>` (also stripped).
        let dest_url = crate::urls::strip_trackers(&dest_url).into_owned();
        if !scheme_allowed(&dest_url, config) || !seen.insert((dest_url.clone(), alt.clone())) {
            continue;
        }
        images.push(InlineImage {
            url: dest_url.to_string(),
            alt,
        });
    }
    images
}

/// Plain text of an HTML fragment, whitespace-collapsed and capped at
/// 20000 chars — the searchable `content` of a remote status that
/// carries no `source` text.
///
/// Anchors are tokens, not containers. A link whose visible text is
/// itself a URL — Mastodon renders links as `href` +
/// `<span class="invisible">scheme</span>` + truncated/ellipsis spans,
/// which flattens to a broken `https:// host/…` — emits its `href`:
/// the href is the whole URL, so search and the link-preview
/// extractor see the real target. `@`/`#` single-token anchors
/// (mentions, hashtags) emit their text compacted (`@ user` →
/// `@user`). Descriptive anchors keep their text — a link the author
/// didn't spell out never becomes a preview candidate.
pub fn html_to_text(html: &str) -> String {
    use scraper::node::Node;
    fn walk(el: &scraper::ElementRef<'_>, out: &mut Vec<String>) {
        for child in el.children() {
            match child.value() {
                Node::Text(text) => out.extend(text.split_whitespace().map(str::to_string)),
                Node::Element(elem) => {
                    let Some(eref) = scraper::ElementRef::wrap(child) else {
                        continue;
                    };
                    if elem.name() == "a" {
                        let text: String = eref.text().collect();
                        let trimmed = text.trim();
                        let compact: String =
                            trimmed.chars().filter(|c| !c.is_whitespace()).collect();
                        if compact.starts_with("http://") || compact.starts_with("https://") {
                            if let Some(href) = elem
                                .attr("href")
                                .filter(|h| h.starts_with("http://") || h.starts_with("https://"))
                            {
                                out.push(href.to_string());
                                continue;
                            }
                        }
                        if let Some(rest) = trimmed.strip_prefix(['@', '#']) {
                            let rest = rest.trim();
                            if !rest.is_empty() && !rest.contains(char::is_whitespace) {
                                out.push(compact);
                                continue;
                            }
                        }
                    }
                    if elem.name() == "span" {
                        // A materialized formula (`<img>` + numbered
                        // fallback link) flattens to the LaTeX source
                        // carried in the img's `alt` — keeps `content`
                        // searchable instead of leaving the "(N)" link
                        // text.
                        if elem.attr("data-yonder-math-image").is_some() {
                            let alt = eref
                                .children()
                                .filter_map(scraper::ElementRef::wrap)
                                .find(|c| c.value().name() == "img")
                                .and_then(|img| img.value().attr("alt"))
                                .unwrap_or("");
                            out.extend(alt.split_whitespace().map(str::to_string));
                            continue;
                        }
                        // A math placeholder flattens back to its
                        // delimited source so `content` keeps `$…$`.
                        if let Some(mode) = elem.attr("data-yonder-math") {
                            let inner: String = eref.text().collect();
                            let d = if mode == "display" { "$$" } else { "$" };
                            out.push(format!("{d}{inner}{d}"));
                            continue;
                        }
                    }
                    walk(&eref, out);
                }
                _ => {}
            }
        }
    }
    let fragment = scraper::Html::parse_fragment(html);
    let mut out = Vec::new();
    walk(&fragment.root_element(), &mut out);
    out.join(" ").chars().take(20000).collect()
}

/// The hardened allowlist applied to inbound remote HTML. `a[href]`
/// is limited to `content.valid_url_schemes`; every other attribute is
/// stripped.
pub fn sanitize_html(html: &str, config: &Config) -> String {
    sanitize_html_inner(html, config, false)
}

/// Markdown output gets the same allowlist plus `img[src,alt]` — the
/// only way `![alt](url)` can render. The scheme allowlist still
/// applies to `src`, so `javascript:`/`data:` images never survive.
fn sanitize_markdown_html(html: &str, config: &Config) -> String {
    sanitize_html_inner(html, config, true)
}

/// Remote HTML ingest: same allowlist with `img` permitted so the
/// caller can keep attachment-backed/long-form inline images and drop
/// everything else ([`inline_remote_images`]).
pub(crate) fn sanitize_html_allowing_images(html: &str, config: &Config) -> String {
    sanitize_html_inner(html, config, true)
}

fn sanitize_html_inner(html: &str, config: &Config, allow_images: bool) -> String {
    let mut tags: HashSet<&'static str> = [
        "p",
        "br",
        "a",
        "em",
        "strong",
        "b",
        "i",
        "u",
        "s",
        "del",
        "code",
        "pre",
        "blockquote",
        "ul",
        "ol",
        "li",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hr",
        "span",
        "sub",
        "sup",
        "table",
        "thead",
        "tbody",
        "tr",
        "th",
        "td",
    ]
    .into_iter()
    .collect();
    if allow_images {
        tags.insert("img");
    }
    let schemes: HashSet<&str> = config
        .content
        .valid_url_schemes
        .iter()
        .map(String::as_str)
        .collect();
    // `data-yonder-math-image`/`data-yonder-math-alt` mark server-rendered
    // formula markup on inbound posts — without them a Yonder→Yonder
    // round-trip loses the inline/display styling and the LaTeX-source
    // fallback link.
    let a_attrs: HashSet<&'static str> = ["href", "data-yonder-math-alt"].into_iter().collect();
    let span_attrs: HashSet<&'static str> = ["data-yonder-math-image"].into_iter().collect();
    let mut builder = ammonia::Builder::default();
    builder
        .tags(tags)
        .link_rel(Some("nofollow noopener"))
        .url_schemes(schemes);
    // `class` survives only on `code`/`pre` — pulldown-cmark emits
    // `language-*` on fenced blocks and clients use it for syntax
    // highlighting. Everywhere else class is still stripped (mention/
    // hashtag markers must not reach the client).
    let code_attrs: HashSet<&'static str> = ["class"].into_iter().collect();
    let img_attrs: HashSet<&'static str> = ["src", "alt"].into_iter().collect();
    let mut tag_attrs = std::collections::HashMap::new();
    tag_attrs.insert("a", a_attrs);
    tag_attrs.insert("span", span_attrs);
    tag_attrs.insert("code", code_attrs.clone());
    tag_attrs.insert("pre", code_attrs);
    if allow_images {
        tag_attrs.insert("img", img_attrs);
    }
    builder.tag_attributes(tag_attrs);
    // Link/image URLs lose their `utm_*` trackers here — the one pass
    // every sanitized HTML takes, so markdown output, inbound remote
    // content, webmentions and restores all come out clean.
    builder.attribute_filter(|element, attribute, value| match (element, attribute) {
        ("a", "href") | ("img", "src") => Some(crate::urls::strip_trackers(value)),
        _ => Some(Cow::Borrowed(value)),
    });
    // Anchor *text* is not an attribute, so ammonia can't touch it —
    // URL-shaped anchor text is re-emitted from the stripped href here.
    strip_anchor_text_trackers(&builder.clean(html).to_string()).into_owned()
}

static ANCHOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<a\b([^>]*)>(.*?)</a>"#).unwrap());
static ANCHOR_HREF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bhref="([^"]*)""#).unwrap());
static ANY_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<[^>]*>"#).unwrap());

/// Rewrite `<a>` anchors whose visible text *is* the linked URL: the
/// href loses its trackers and the text is re-emitted from the stripped
/// href. Remote content renders the URL as the anchor text (Mastodon's
/// invisible-span markup), so a sanitized href beside tracker-laden
/// text still displayed `utm_*` to readers. Descriptive anchors are
/// untouched; idempotent, so it also runs over already-sanitized
/// stored HTML (rows ingested before the href strip landed).
pub(crate) fn strip_anchor_text_trackers(html: &str) -> Cow<'_, str> {
    if !html.contains("<a") {
        return Cow::Borrowed(html);
    }
    let mut changed = false;
    let out = ANCHOR_RE.replace_all(html, |caps: &regex::Captures| {
        let (attrs, inner) = (&caps[1], &caps[2]);
        let Some(href) = ANCHOR_HREF_RE
            .captures(attrs)
            .and_then(|c| c.get(1))
            .map(|m| decode_html_entities(m.as_str()))
        else {
            return caps[0].to_string();
        };
        let stripped = crate::urls::strip_trackers(&href).into_owned();
        let open = if stripped == href {
            attrs.to_string()
        } else {
            changed = true;
            ANCHOR_HREF_RE
                .replace(attrs, format!("href=\"{}\"", html_escape(&stripped)))
                .into_owned()
        };
        // Mastodon splits the URL across spans — flatten before comparing.
        let text = decode_html_entities(&ANY_TAG_RE.replace_all(inner, "").to_string());
        let text = text.trim();
        if is_linkable_url(text)
            && text != stripped
            && crate::urls::strip_trackers(text).into_owned() == stripped
        {
            changed = true;
            format!("<a{open}>{}</a>", html_escape(&stripped))
        } else {
            format!("<a{open}>{inner}</a>")
        }
    });
    if changed {
        Cow::Owned(out.into_owned())
    } else {
        Cow::Borrowed(html)
    }
}

/// The CW/summary render: escaped plain text, never markup.
pub fn render_spoiler(text: &str) -> String {
    html_escape(text)
}

// ---------------------------------------------------------------------------
// Inline images
// ---------------------------------------------------------------------------

static IMG_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<img\b[^>]*>"#).unwrap());
static IMG_ALT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\balt="([^"]*)""#).unwrap());
static IMG_SRC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\bsrc="([^"]*)""#).unwrap());

/// Wrap every sanitized `<img>` in a `data-yonder-inline-image` span and
/// repeat its alt text as a visible caption. The span stays phrasing
/// content (valid inside `<p>` and `<a>`) while the frontend styles it
/// as a block; `data-*` markers survive sanitizing because the markup
/// is generated after the allowlist runs.
fn inline_image_spans(html: &str) -> String {
    inline_image_spans_where(html, |_| true).0
}

/// [`inline_image_spans`] generalized: `keep(src)` decides whether an
/// `<img>` becomes an inline image (kept `src`s are returned for the
/// caller's attachment bookkeeping) or is dropped entirely.
fn inline_image_spans_where(html: &str, keep: impl Fn(&str) -> bool) -> (String, Vec<String>) {
    if !html.contains("<img") {
        return (html.to_string(), Vec::new());
    }
    let mut kept = Vec::new();
    let out = IMG_TAG_RE
        .replace_all(html, |caps: &regex::Captures| {
            let tag = caps.get(0).unwrap().as_str();
            let Some(src) = IMG_SRC_RE
                .captures(tag)
                .and_then(|c| c.get(1))
                .map(|m| decode_html_entities(m.as_str()))
            else {
                return String::new();
            };
            if !keep(&src) {
                return String::new();
            }
            let alt = IMG_ALT_RE
                .captures(tag)
                .and_then(|c| c.get(1))
                .map(|m| decode_html_entities(m.as_str()))
                .unwrap_or_default();
            let alt = alt.trim();
            // Mastodon-style: the caption is a link to the image, so
            // the alt text doubles as the "open full image" affordance
            // when the image itself can't be shown.
            let wrapped = if alt.is_empty() {
                format!("<span data-yonder-inline-image>{tag}</span>")
            } else {
                format!(
                    "<span data-yonder-inline-image>{tag}<small data-yonder-inline-image-alt><a href=\"{}\">{}</a></small></span>",
                    html_escape(&src),
                    html_escape(alt)
                )
            };
            kept.push(src);
            wrapped
        })
        .to_string();
    (out, kept)
}

/// Remote-HTML inline-image pass. `allowed_srcs` are normalized
/// attachment URLs; `allow_all` keeps every sanitized `<img>` (used for
/// converted long-form objects whose images are content, not
/// attachments). Returns the rewritten HTML plus the normalized `src`s
/// that were kept inline — the caller uses them to skip duplicate
/// `media_attachments` rows.
pub(crate) fn inline_remote_images(
    html: &str,
    allowed_srcs: &HashSet<String>,
    allow_all: bool,
) -> (String, HashSet<String>) {
    let (html, kept) = inline_image_spans_where(html, |src| {
        allow_all || normalize_url_for_match(src).is_some_and(|u| allowed_srcs.contains(&u))
    });
    let kept: HashSet<String> = kept
        .into_iter()
        .filter_map(|s| normalize_url_for_match(&s))
        .collect();
    (html, kept)
}

/// Remote `content` HTML ingest pipeline: undo our own inline-image
/// wrapper markup back to bare `<img>`s (so captions aren't
/// duplicated), sanitize with `img` permitted, then keep only the
/// inline images [`inline_remote_images`] allows. Returns the HTML
/// plus the normalized `src`s kept inline.
pub(crate) fn render_remote_html(
    html: &str,
    config: &Config,
    allowed_srcs: &HashSet<String>,
    allow_all: bool,
) -> (String, HashSet<String>) {
    let html = strip_inline_image_markup(html);
    let html = sanitize_html_allowing_images(&html, config);
    inline_remote_images(&html, allowed_srcs, allow_all)
}

static INLINE_IMAGE_SPAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)<span data-yonder-inline-image>\s*(<img\b[^>]*>)(?:<small data-yonder-inline-image-alt>.*?</small>)?\s*</span>"#,
    )
    .unwrap()
});

/// Collapse `<span data-yonder-inline-image><img>…</span>` markup (as
/// emitted by [`inline_image_spans`]) back to the bare `<img>` so a
/// remote round-trip doesn't double-wrap or duplicate captions.
fn strip_inline_image_markup(html: &str) -> String {
    if !html.contains("data-yonder-inline-image") {
        return html.to_string();
    }
    INLINE_IMAGE_SPAN_RE.replace_all(html, "$1").to_string()
}

/// Normalized `src`s of every `<img>` in already-rendered inline-image
/// markup — used to deduplicate `media_attachments` rows against
/// images that stayed in the post body.
pub(crate) fn inline_image_srcs(html: &str) -> HashSet<String> {
    IMG_TAG_RE
        .captures_iter(html)
        .filter_map(|c| IMG_SRC_RE.captures(c.get(0)?.as_str()))
        .filter_map(|c| c.get(1))
        .map(|m| decode_html_entities(m.as_str()))
        .filter_map(|s| normalize_url_for_match(&s))
        .collect()
}

/// Normalize a URL for inline-vs-attachment comparison: absolute
/// http(s) only, parsed through `url::Url` so trivial differences
/// (default ports, percent-encoding case, trailing `/` on the path)
/// still match. `None` for relative/non-http(s) values.
pub(crate) fn normalize_url_for_match(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let strip_trailing = url.path().len() > 1;
    let mut normalized: String = url.into();
    if strip_trailing && normalized.ends_with('/') {
        normalized.pop();
    }
    Some(normalized)
}

/// Decode the small entity set `html_escape`/pulldown-cmark emit, in a
/// single pass so `&amp;lt;` stays literal `&lt;` rather than `<`.
pub(crate) fn decode_html_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        let Some(end) = after.find(';') else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        if end > 10 {
            out.push('&');
            rest = &after[1..];
            continue;
        }
        let entity = &after[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&after[..=end]);
                rest = &after[end + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Text-node enhancement
// ---------------------------------------------------------------------------

/// Elements whose subtrees are never tokenized: existing anchors and
/// code/preformatted content stay verbatim.
const SKIP_TAGS: &[&str] = &["a", "code", "pre", "script", "style", "small"];

/// Linkify bare URLs, `#hashtags` and resolved `@mentions` inside the
/// *text* of an HTML document, skipping [`SKIP_TAGS`] subtrees.
/// `html` must already be sanitized — text outside tags passes through
/// untouched, tags are copied verbatim.
///
/// Returns `(html, hashtags)` — the normalized hashtag names linked.
pub fn enhance_html(
    html: &str,
    mentions: &[MentionLink],
    hashtag_url: &dyn Fn(&str) -> String,
    config: &Config,
) -> (String, Vec<String>) {
    let mut out = String::with_capacity(html.len() + html.len() / 4);
    let mut hashtags: Vec<String> = Vec::new();
    let mut skip_depth: usize = 0;
    let mut pos = 0usize;
    let bytes = html.as_bytes();

    while pos < html.len() {
        if bytes[pos] == b'<' {
            if let Some(end) = html[pos..].find('>') {
                let tag = &html[pos..pos + end + 1];
                update_skip(tag, &mut skip_depth);
                out.push_str(tag);
                pos += end + 1;
                continue;
            }
        }
        // Text run up to the next tag. An unterminated `<` is text:
        // search past it, or the same `<` is found again and the loop
        // never advances.
        let search = if bytes[pos] == b'<' { pos + 1 } else { pos };
        let end = html[search..].find('<').map_or(html.len(), |e| search + e);
        let segment = &html[pos..end];
        if skip_depth == 0 {
            let (rendered, found) = enhance_segment(segment, mentions, hashtag_url, config);
            out.push_str(&rendered);
            for tag in found {
                if !hashtags.contains(&tag) {
                    hashtags.push(tag);
                }
            }
        } else {
            out.push_str(segment);
        }
        pos = end;
    }
    (out, hashtags)
}

/// Track entry into / exit from a [`SKIP_TAGS`] element. Tag text like
/// `<a href=…>` or `</code>` — attributes never reach here malformed
/// since the input is sanitized.
fn update_skip(tag: &str, depth: &mut usize) {
    let closing = tag.starts_with("</");
    let name: String = tag
        .trim_start_matches('<')
        .trim_start_matches('/')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if !SKIP_TAGS.contains(&name.as_str()) {
        return;
    }
    if closing {
        *depth = depth.saturating_sub(1);
    } else if !tag.ends_with("/>") {
        *depth += 1;
    }
}

/// Whether the character before a `#`/`@` candidate disqualifies it
/// (same rule as pubby's `hashtag_start_ok`): word chars, `_`, `&`
/// (entity), `#`/`＃` (nested).
fn boundary_ok(text: &str, start: usize) -> bool {
    match text[..start].chars().last() {
        None => true,
        Some(c) => !(c.is_alphanumeric() || c == '_' || c == '&' || c == '#' || c == '＃'),
    }
}

/// A `#hashtag` token at the start of a text segment — Mastodon's
/// grammar (`Tag::HASHTAG_NAME_PAT` in `tag.rb`, the same pattern
/// pubby's `HASHTAG_RE` uses): Unicode word chars — letters, combining
/// marks, numbers, connector punctuation — with `·`, `・`, ZWNJ/ZWJ as
/// mid-tag separators and the fullwidth `＃` accepted as the marker.
/// Names start and end on a word char, so separators can't lead or
/// trail. Anchored: candidates further into the segment are found by
/// the scanner's own advance.
static HASHTAG_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^[#＃][\p{L}\p{M}\p{N}\p{Pc}]",
        r"(?:[\p{L}\p{M}\p{N}\p{Pc}·・\u{200C}\u{200D}]*[\p{L}\p{M}\p{N}\p{Pc}])?"
    ))
    .unwrap()
});

/// Split trailing punctuation/entities off a URL token — the same
/// rule pubby applies (sentence-final `.` `,` `)` … and HTML entities
/// that closed the sentence are not part of the link). `pub(crate)`
/// for the link-preview extractor.
pub(crate) fn split_url_trailing(token: &str) -> (&str, &str) {
    let mut end = token.len();
    loop {
        let s = &token[..end];
        if s.ends_with("&amp;") || s.ends_with("&quot;") || s.ends_with("&#39;") {
            end = s.rfind('&').unwrap_or(end);
            continue;
        }
        match s.chars().last() {
            Some(last)
                if matches!(
                    last,
                    '.' | ',' | '!' | '?' | ':' | ';' | '\'' | '"' | ')' | ']' | '}'
                ) =>
            {
                end -= last.len_utf8();
            }
            _ => break,
        }
    }
    (&token[..end], &token[end..])
}

/// Whether `url`'s scheme is allowed by `content.valid_url_schemes`.
/// `pub(crate)` for the link-preview extractor.
pub(crate) fn scheme_allowed(url: &str, config: &Config) -> bool {
    match url.split_once("://") {
        Some((scheme, _)) => config
            .content
            .valid_url_schemes
            .iter()
            .any(|s| s.eq_ignore_ascii_case(scheme)),
        None => false,
    }
}

/// Mastodon's mention-label rule: `@user`, unless another resolved
/// mention shares the username under a different acct — then the
/// domain stays on every colliding label so the links remain
/// distinguishable. A Threadiverse `!group@domain` token is the
/// exception: it renders as typed — the community sigil must survive
/// rendering, and Lemmy's matching never reads the label anyway (it
/// matches on `href`).
fn mention_label(m: &MentionLink, mentions: &[MentionLink]) -> String {
    if m.token.starts_with('!') {
        return m.token.clone();
    }
    let user = m.acct.split('@').next().unwrap_or(m.acct.as_str());
    let ambiguous = mentions.iter().any(|o| {
        o.acct != m.acct
            && o.acct
                .split('@')
                .next()
                .map(|u| u.eq_ignore_ascii_case(user))
                .unwrap_or(false)
    });
    if ambiguous {
        format!("@{}", m.acct)
    } else {
        format!("@{user}")
    }
}

/// Tokenize one text segment and emit enhanced HTML. URLs become
/// anchors (scheme-less label via pubby's `render_link_anchor` default
/// label), `#tags` get `rel="tag"` and resolved `@mentions` get
/// profile anchors; everything else passes through verbatim.
fn enhance_segment(
    segment: &str,
    mentions: &[MentionLink],
    hashtag_url: &dyn Fn(&str) -> String,
    config: &Config,
) -> (String, Vec<String>) {
    let mut out = String::with_capacity(segment.len() + segment.len() / 4);
    let mut hashtags: Vec<String> = Vec::new();
    let bytes = segment.as_bytes();
    let mut pos = 0usize;

    while pos < segment.len() {
        let rest = &segment[pos..];
        let c = bytes[pos];
        // URL token — `http(s)://` or another allowed scheme.
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|ch: char| {
                    ch.is_whitespace() || ch == '<' || ch == '>' || ch == '"' || ch == '\''
                })
                .map(|e| pos + e)
                .unwrap_or(segment.len());
            let raw = &segment[pos..end];
            let (url, tail) = split_url_trailing(raw);
            // Text nodes carry pulldown/pubby-escaped entities — a
            // query `&` arrives as `&`. Decode before matching so
            // the anchor (and the tracker strip) sees the real URL;
            // the escaped original goes back out when not linkable.
            let decoded = decode_html_entities(url);
            if decoded.len() > "https://".len()
                && scheme_allowed(&decoded, config)
                && is_linkable_url(&decoded)
            {
                out.push_str(&render_link_anchor(
                    &crate::urls::strip_trackers(&decoded),
                    None,
                    None,
                ));
            } else {
                out.push_str(&html_escape(&decoded));
            }
            // Anything stripped as trailing punctuation is plain text.
            out.push_str(tail);
            pos = end;
            continue;
        }
        if c == b'#' || rest.starts_with('＃') {
            let marker_len = rest.chars().next().unwrap().len_utf8();
            if let Some(m) = HASHTAG_TOKEN_RE.find(rest) {
                let name_end = pos + m.end();
                let name = &rest[marker_len..m.end()];
                if name.chars().any(|ch| ch.is_alphabetic()) && boundary_ok(segment, pos) {
                    let normalized = name.to_lowercase();
                    // Mastodon's `class="mention hashtag" rel="tag"` markup
                    // — remote card scanners skip tagged anchors on both
                    // signals (pubby's anchor helper can't emit `class`).
                    out.push_str(&format!(
                        "<a href=\"{}\" class=\"mention hashtag\" rel=\"tag\">{}</a>",
                        html_escape(&hashtag_url(&normalized)),
                        html_escape(&segment[pos..name_end]),
                    ));
                    if !hashtags.contains(&normalized) {
                        hashtags.push(normalized);
                    }
                } else {
                    out.push_str(&segment[pos..name_end]);
                }
                pos = name_end;
            } else {
                // A `#`/`＃` not followed by a name char — emit the
                // marker alone and keep scanning.
                out.push_str(&rest[..marker_len]);
                pos += marker_len;
            }
            continue;
        }
        if c == b'@' || c == b'!' {
            // `@user`/`@user@domain` mentions and the Threadiverse
            // `!group@domain` community form — the resolved token
            // carries its own sigil, so one matcher covers both.
            if let Some(m) = mentions
                .iter()
                .find(|m| rest.starts_with(&m.token) && boundary_ok(segment, pos))
            {
                let end = pos + m.token.len();
                // The token must terminate — a longer handle would mean
                // a different (unresolved) mention.
                let terminates = match segment[end..].chars().next() {
                    None => true,
                    Some(ch) => !(ch.is_alphanumeric() || ch == '_' || ch == '@'),
                };
                if terminates {
                    // `class="u-url mention"` is what remote servers
                    // (and card scanners) use to spot mention anchors.
                    out.push_str(&format!(
                        "<a href=\"{}\" class=\"u-url mention\">{}</a>",
                        html_escape(&m.href),
                        html_escape(&mention_label(m, mentions)),
                    ));
                    pos = end;
                    continue;
                }
            }
            out.push(c as char);
            pos += 1;
            continue;
        }
        out.push(segment[pos..].chars().next().unwrap());
        pos += segment[pos..].chars().next().unwrap().len_utf8();
    }
    (out, hashtags)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn enhance_html_bare_angle_bracket_terminates() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (html, _) = enhance_html("a <3 #Rust and <b", &[], &|t| t.to_string(), &cfg());
            let _ = tx.send(html);
        });
        let html = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("enhance_html never returned: unterminated '<' spins forever");
        assert!(html.ends_with("<b"));
    }

    #[test]
    fn plain_links_hashtags_newlines() {
        let r = render(
            "hi https://example.com/x #Rust\nnext",
            "text/plain",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains("href=\"https://example.com/x\""));
        assert!(r.html.contains("rel=\"tag\""));
        assert!(r.html.contains("#Rust"));
        assert!(r.html.contains("<br>"));
        assert_eq!(r.hashtags, vec!["rust"]);
    }

    #[test]
    fn html_to_text_url_anchor_emits_href() {
        // Mastodon's invisible-span markup flattens to a broken
        // `scheme:// rest` — the href is the real URL.
        let html = "<p>see <a href=\"https://youtu.be/abc123\">\
                    <span class=\"invisible\">https://</span>\
                    <span>youtu.be/abc123</span></a> now</p>";
        assert_eq!(html_to_text(html), "see https://youtu.be/abc123 now");

        // Truncated ellipsis markup — still the full href.
        let html = "<p><a href=\"https://example.com/very/long/path\">\
                    <span class=\"invisible\">https://</span>\
                    <span class=\"ellipsis\">example.com/very/lon…</span></a></p>";
        assert_eq!(html_to_text(html), "https://example.com/very/long/path");

        // A non-http href never lands in the text.
        let html = "<p><a href=\"javascript:x\">https://example.com</a></p>";
        assert_eq!(html_to_text(html), "https://example.com");
    }

    #[test]
    fn html_to_text_descriptive_and_token_anchors() {
        // Descriptive text stays text — no URL leak into the
        // searchable content.
        let html = "<p>see <a href=\"https://example.com/a\">this article</a></p>";
        assert_eq!(html_to_text(html), "see this article");

        // Mention/hashtag anchors compact to their token.
        let html = "<p><a href=\"https://mas.to/@nemo\" class=\"mention\">\
                    @<span>nemo</span></a> said \
                    <a href=\"https://mas.to/tags/rust\" rel=\"tag\">\
                    #<span>rust</span></a></p>";
        assert_eq!(html_to_text(html), "@nemo said #rust");

        // Multi-word anchor text is not a token — kept verbatim.
        let html = "<p><a href=\"https://x.test\">@ our team</a></p>";
        assert_eq!(html_to_text(html), "@ our team");
    }

    #[test]
    fn html_to_text_math_image_flattens_to_alt() {
        // The materialized formula span keeps the LaTeX source in the
        // img `alt`; flattening must emit that, not the "(N)" fallback
        // link text.
        let html = "<p>energy <span data-yonder-math-image=\"inline\">\
                    <img src=\"https://x.test/m/1.png\" alt=\"E = mc^2\" width=\"60\" height=\"20\">\
                    <a data-yonder-math-alt href=\"https://x.test/m/1.png\">(1)</a></span> holds</p>";
        assert_eq!(html_to_text(html), "energy E = mc^2 holds");

        // An image-less span (shouldn't happen, but degrade quietly).
        let html = "<p><span data-yonder-math-image=\"display\">\
                    <a data-yonder-math-alt href=\"https://x.test/m/2.png\">(1)</a></span></p>";
        assert_eq!(html_to_text(html), "");
    }

    #[test]
    fn mention_anchor_plain() {
        let mentions = vec![MentionLink {
            token: "@alice".to_string(),
            href: "https://y.test/@alice".to_string(),
            acct: "alice".to_string(),
        }];
        let r = render(
            "hey @alice, look",
            "text/plain",
            &mentions,
            "https://y.test",
            &cfg(),
        );
        assert!(r
            .html
            .contains("<a href=\"https://y.test/@alice\" class=\"u-url mention\">@alice</a>"));
    }

    #[test]
    fn mention_remote_label_drops_domain() {
        // Mastodon convention: the anchor text is `@user`, the domain
        // only lives in the href.
        let mentions = vec![MentionLink {
            token: "@alice@remote.example".to_string(),
            href: "https://remote.example/@alice".to_string(),
            acct: "alice@remote.example".to_string(),
        }];
        let r = render(
            "hey @alice@remote.example, look",
            "text/plain",
            &mentions,
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains(
            "<a href=\"https://remote.example/@alice\" class=\"u-url mention\">@alice</a>"
        ));
    }

    #[test]
    fn mention_label_keeps_domain_when_ambiguous() {
        // Same username on two domains — labels stay fully qualified.
        let mentions = vec![
            MentionLink {
                token: "@alice@a.example".to_string(),
                href: "https://a.example/@alice".to_string(),
                acct: "alice@a.example".to_string(),
            },
            MentionLink {
                token: "@alice@b.example".to_string(),
                href: "https://b.example/users/alice".to_string(),
                acct: "alice@b.example".to_string(),
            },
        ];
        let r = render(
            "cc @alice@a.example @alice@b.example",
            "text/plain",
            &mentions,
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains(">@alice@a.example</a>"));
        assert!(r.html.contains(">@alice@b.example</a>"));
    }

    #[test]
    fn bang_community_renders_as_typed() {
        let mentions = vec![MentionLink {
            token: "!selfhost@lemmy.ml".to_string(),
            href: "https://lemmy.ml/c/selfhost".to_string(),
            acct: "selfhost@lemmy.ml".to_string(),
        }];
        let r = render(
            "posting to !selfhost@lemmy.ml now",
            "text/plain",
            &mentions,
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains(
            "<a href=\"https://lemmy.ml/c/selfhost\" class=\"u-url mention\">!selfhost@lemmy.ml</a>"
        ));
    }

    #[test]
    fn unresolved_bang_stays_plain_text() {
        // No resolved mention — the sigil is ordinary text.
        let r = render("wow! amazing", "text/plain", &[], "https://y.test", &cfg());
        assert!(!r.html.contains("<a"));
        assert!(r.html.contains("wow! amazing"));
    }

    #[test]
    fn mention_inside_url_not_double_linked() {
        let mentions = vec![MentionLink {
            token: "@alice".to_string(),
            href: "https://y.test/@alice".to_string(),
            acct: "alice".to_string(),
        }];
        let r = render(
            "see https://ex.com/@alice here",
            "text/plain",
            &mentions,
            "https://y.test",
            &cfg(),
        );
        // One anchor for the URL only; no mention anchor inside it.
        assert_eq!(r.html.matches("href=").count(), 1);
    }

    #[test]
    fn markdown_renders_and_sanitizes() {
        let r = render(
            "# Title\n\n**bold** <script>alert(1)</script> [x](javascript:alert(1))",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains("<h1>"));
        assert!(r.html.contains("<strong>bold</strong>"));
        assert!(!r.html.contains("<script>"));
        assert!(!r.html.contains("javascript:"));
    }

    #[test]
    fn markdown_code_untouched() {
        let r = render(
            "text `#not_a_tag http://not.a/link` end",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains("<code>"));
        assert_eq!(r.hashtags.len(), 0);
        assert!(!r.html.contains("not.a/link\""));
    }

    #[test]
    fn markdown_fence_keeps_language_class() {
        let r = render(
            "```python\ndef f():\n    pass\n```\n\n```\nplain\n```",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        // The language class is what clients highlight on; it must
        // survive the allowlist (class is otherwise stripped).
        assert!(r.html.contains("language-python"), "{}", r.html);
        assert!(r.html.contains("<pre><code"), "{}", r.html);
    }

    #[test]
    fn markdown_image_renders_inline_with_caption() {
        let r = render(
            "before ![Alt text](https://img.example/pic.png) after",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(
            r.html.contains(
                "<span data-yonder-inline-image><img src=\"https://img.example/pic.png\" alt=\"Alt text\"><small data-yonder-inline-image-alt><a href=\"https://img.example/pic.png\">Alt text</a></small></span>"
            ),
            "{}",
            r.html
        );
        // The caption links to the image exactly once — the image
        // itself isn't wrapped in an anchor.
        assert_eq!(
            r.html
                .matches("<a href=\"https://img.example/pic.png\"")
                .count(),
            1,
            "{}",
            r.html
        );
    }

    #[test]
    fn markdown_image_escapes_caption_and_rejects_bad_scheme() {
        let r = render(
            "![a <b> & 'q'](https://img.example/x.png) ![x](javascript:alert(1))",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(
            r.html.contains("a &lt;b&gt; &amp; &#x27;q&#x27;"),
            "{}",
            r.html
        );
        assert!(!r.html.contains("javascript:"), "{}", r.html);
        assert_eq!(
            markdown_images("![x](javascript:alert(1))", &cfg()).len(),
            0
        );
    }

    #[test]
    fn markdown_images_extracts_url_and_alt() {
        let images = markdown_images(
            "![one](https://a.example/1.png) text ![two *em*](https://a.example/2.jpg) ![one](https://a.example/1.png)",
            &cfg(),
        );
        assert_eq!(
            images,
            vec![
                InlineImage {
                    url: "https://a.example/1.png".to_string(),
                    alt: "one".to_string(),
                },
                InlineImage {
                    url: "https://a.example/2.jpg".to_string(),
                    alt: "two em".to_string(),
                },
            ]
        );
        // Code spans never produce images.
        assert!(markdown_images("`![x](https://a.example/x.png)`", &cfg()).is_empty());
    }

    #[test]
    fn markdown_enhances_bare_url_and_tag() {
        let r = render(
            "para https://example.com #tag",
            "text/markdown",
            &[],
            "https://y.test",
            &cfg(),
        );
        assert!(r.html.contains("href=\"https://example.com\""));
        assert!(r.html.contains("rel=\"tag\""));
        assert_eq!(r.hashtags, vec!["tag"]);
    }

    #[test]
    fn plain_and_markdown_links_lose_utm_trackers() {
        // Plain: pubby linkifies the pre-stripped source token;
        // markdown: enhance_segment strips before `render_link_anchor`.
        for content_type in ["text/plain", "text/markdown"] {
            let r = render(
                "see https://example.com/post?utm_source=rss&id=1 today",
                content_type,
                &[],
                "https://y.test",
                &cfg(),
            );
            assert!(
                r.html.contains("href=\"https://example.com/post?id=1\""),
                "{content_type}: {}",
                r.html
            );
            assert!(!r.html.contains("utm_"), "{content_type}: {}", r.html);
        }
    }

    #[test]
    fn plain_source_strip_touches_only_url_tokens() {
        assert_eq!(
            strip_source_url_trackers("a https://e.com/p?utm_source=x&utm_i=1&b=2 b"),
            "a https://e.com/p?b=2 b"
        );
        assert_eq!(strip_source_url_trackers("no urls here"), "no urls here");
        assert_eq!(strip_source_url_trackers(""), "");
    }

    #[test]
    fn sanitized_html_loses_utm_trackers() {
        let html = sanitize_html(
            "<p><a href=\"https://example.com/a?utm_source=m&id=2\">x</a></p>",
            &cfg(),
        );
        assert!(
            html.contains("href=\"https://example.com/a?id=2\""),
            "{html}"
        );
        assert!(!html.contains("utm_"), "{html}");
    }

    #[test]
    fn remote_html_utm_image_matches_stripped_attachment() {
        // The inline `<img src>` is stripped by the sanitizer, so an
        // attachment URL without trackers still matches and the image
        // stays inline instead of duplicating as a media row.
        let allowed: HashSet<String> = ["https://img.example/pic.png".to_string()].into();
        let (html, kept) = render_remote_html(
            "<p><img src=\"https://img.example/pic.png?utm_source=rss\" alt=\"a cat\"></p>",
            &cfg(),
            &allowed,
            false,
        );
        assert_eq!(kept.len(), 1, "{html}");
    }

    #[test]
    fn markdown_images_strip_utm() {
        let imgs = markdown_images("![alt](https://img.example/pic.png?utm_source=rss)", &cfg());
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].url, "https://img.example/pic.png");
    }

    #[test]
    fn remote_anchor_text_loses_utm_trackers() {
        // Mastodon renders the URL as the anchor text across spans; the
        // href is already stripped, the text is not.
        let html = sanitize_html(
            "<p>x <a href=\"https://www.comicsands.com/trump-threatens-epstein-veto\" \
             rel=\"nofollow noopener\"><span>https://www.</span><span>comicsands.com/\
             trump-threatens</span><span>-epstein-veto?utm_source=mastodon&utm_medium=\
             infeed&utm_campaign=linkprogram</span></a></p>",
            &cfg(),
        );
        assert!(
            html.contains(">https://www.comicsands.com/trump-threatens-epstein-veto</a>"),
            "text not rewritten: {html}"
        );
        assert!(!html.contains("utm_"), "{html}");
    }

    #[test]
    fn legacy_anchor_href_and_text_lose_utm_trackers() {
        // Rows stored before the href strip: trackers in both attribute
        // and text.
        let cleaned = strip_anchor_text_trackers(
            "<a href=\"https://e.com/p?utm_source=m&id=2\"><span>https://e.com/p?\
             utm_source=m&id=2</span></a>",
        );
        assert_eq!(
            cleaned,
            "<a href=\"https://e.com/p?id=2\">https://e.com/p?id=2</a>"
        );
        // Idempotent — a second pass is a no-op.
        assert_eq!(strip_anchor_text_trackers(&cleaned), cleaned);
    }

    #[test]
    fn descriptive_anchor_text_is_untouched() {
        let html = sanitize_html(
            "<p><a href=\"https://e.com/a?utm_source=m\">read this</a></p>",
            &cfg(),
        );
        assert!(html.contains("href=\"https://e.com/a\""), "{html}");
        assert!(html.contains(">read this</a>"), "{html}");
        assert!(!html.contains("utm_"), "{html}");
    }

    #[test]
    fn unicode_hashtags_linkify_and_encode() {
        // Mastodon's `Tag::HASHTAG_NAME_PAT` — letters/marks/digits in
        // any script, `·`/ZWNJ mid-tag, `＃` marker, names end on a
        // word char. Markdown path (enhance_segment) and plain path
        // (pubby render_post_html) agree.
        for content_type in ["text/markdown", "text/plain"] {
            let r = render(
                "Ich #Scheinkünstler und #हिंदी, #a·b, #tag· rest #123",
                content_type,
                &[],
                "https://y.test",
                &cfg(),
            );
            for tag in ["scheinkünstler", "हिंदी", "a·b", "tag"] {
                assert!(
                    r.hashtags.contains(&tag.to_string()),
                    "{content_type}: {tag}"
                );
            }
            assert!(
                r.html.contains("/tags/scheink%C3%BCnstler"),
                "{content_type}"
            );
            assert!(r.html.contains("#tag</a>· rest #123"), "{content_type}");
        }
    }

    #[test]
    fn cw_is_escaped() {
        assert_eq!(render_spoiler("<b>x</b>"), "&lt;b&gt;x&lt;/b&gt;");
    }

    #[test]
    fn remote_html_keeps_attachment_backed_image_inline() {
        let url = "https://img.example/pic.png";
        let allowed: HashSet<String> = [url.to_string()].into_iter().collect();
        let (html, kept) = render_remote_html(
            &format!("<p>look <img src=\"{url}\" alt=\"a cat\"></p>"),
            &cfg(),
            &allowed,
            false,
        );
        assert!(
            html.contains(
                "<span data-yonder-inline-image><img src=\"https://img.example/pic.png\" alt=\"a cat\"><small data-yonder-inline-image-alt><a href=\"https://img.example/pic.png\">a cat</a></small></span>"
            ),
            "{html}"
        );
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn remote_html_drops_unattached_image() {
        let (html, kept) = render_remote_html(
            "<p><img src=\"https://t.example/px.png\"></p>",
            &cfg(),
            &HashSet::new(),
            false,
        );
        assert!(!html.contains("<img"), "{html}");
        assert!(!html.contains("data-yonder-inline-image"), "{html}");
        assert!(kept.is_empty());
    }

    #[test]
    fn remote_html_allow_all_keeps_images() {
        // Converted long-form objects (Friendica articles) carry
        // images only in `content` — no attachment to match against.
        let (html, kept) = render_remote_html(
            "<p><img src=\"https://img.example/a.png\" alt=\"x\"></p>",
            &cfg(),
            &HashSet::new(),
            true,
        );
        assert!(html.contains("data-yonder-inline-image"), "{html}");
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn remote_html_own_markup_does_not_duplicate_caption() {
        // A remote Yonder post round-trips our wrapper markup; it must
        // collapse back to one inline image + one caption.
        let url = "https://img.example/pic.png";
        let allowed: HashSet<String> = [url.to_string()].into_iter().collect();
        let src = format!(
            "<p><span data-yonder-inline-image><img src=\"{url}\" alt=\"cap\"><small data-yonder-inline-image-alt>cap</small></span></p>"
        );
        let (html, _) = render_remote_html(&src, &cfg(), &allowed, false);
        assert_eq!(
            html.matches("<span data-yonder-inline-image>").count(),
            1,
            "{html}"
        );
        assert_eq!(
            html.matches("data-yonder-inline-image-alt").count(),
            1,
            "{html}"
        );
    }

    #[test]
    fn normalize_url_for_match_handles_trivial_differences() {
        let a = normalize_url_for_match("https://Ex.com:443/a/b/").unwrap();
        let b = normalize_url_for_match("https://ex.com/a/b").unwrap();
        assert_eq!(a, b);
        assert!(normalize_url_for_match("javascript:alert(1)").is_none());
        assert!(normalize_url_for_match("/relative.png").is_none());
    }

    #[test]
    fn inline_image_srcs_collects_normalized_urls() {
        let srcs = inline_image_srcs(
            "<span data-yonder-inline-image><img src=\"https://a.example/x.png\" alt=\"\"></span><p>no img</p>",
        );
        assert_eq!(srcs.len(), 1);
        assert!(srcs.contains("https://a.example/x.png"));
    }

    // -- math source extraction ----------------------------------------

    fn math_cfg() -> Config {
        let mut c = cfg();
        c.math.enabled = true;
        c.math.command = "true".to_string();
        c
    }

    #[test]
    fn markdown_multiline_display_math_survives() {
        // Regression: pulldown-cmark eats backslash escapes (`\\` → `\`,
        // `\,` → `,`) — extraction must happen on the raw source so
        // `aligned` row separators and `\\[4pt]` spacing reach the
        // renderer verbatim.
        let src = "intro\n$$\n\\begin{aligned}\n\\text{(A1)}\\quad & a \\\\\n b &= c \\\\[4pt]\n\\end{aligned}\n$$\noutro";
        let r = render(src, "text/markdown", &[], "https://y.test", &math_cfg());
        assert!(
            r.html.contains("data-yonder-math=\"display\""),
            "{}",
            r.html
        );
        assert!(r.html.contains("\\begin{aligned}"), "{}", r.html);
        assert!(r.html.contains("\\\\"), "row sep lost: {}", r.html);
        assert!(r.html.contains("\\\\[4pt]"), "spacing lost: {}", r.html);
        assert!(r.html.contains("intro"), "{}", r.html);
        assert!(r.html.contains("outro"), "{}", r.html);
    }

    #[test]
    fn plain_multiline_display_math_survives() {
        // Regression: the plain-text renderer inserts `<br>` per line,
        // splitting `$$…$$` across text nodes so the HTML scanner
        // never matched. Extraction on the source fixes it.
        let src = "x\n$$\n\\begin{aligned}\na &= b \\\\\n\\end{aligned}\n$$\ny";
        let r = render(src, "text/plain", &[], "https://y.test", &math_cfg());
        assert!(
            r.html.contains("data-yonder-math=\"display\""),
            "{}",
            r.html
        );
        assert!(r.html.contains("\\begin{aligned}"), "{}", r.html);
    }

    #[test]
    fn markdown_math_in_code_links_stays_literal() {
        // Same exclusions as the HTML scanner: code spans and link
        // text/destinations keep `$…$` literal; only the bare `$z$`
        // becomes a placeholder.
        let src = "`$x$` and [$y$](https://e.com) and $z$";
        let r = render(src, "text/markdown", &[], "https://y.test", &math_cfg());
        assert_eq!(
            r.html.matches("data-yonder-math=\"").count(),
            1,
            "{}",
            r.html
        );
        assert!(r.html.contains("<code>$x$</code>"), "{}", r.html);
        assert!(r.html.contains(">$y$</a>"), "{}", r.html);
        assert!(r.html.contains("data-yonder-math-src=\"z\""), "{}", r.html);
    }

    #[test]
    fn markdown_disabled_math_renders_normally() {
        // With [math] off the source is untouched — Markdown still
        // eats the backslashes (pre-existing behaviour).
        let src = "$$\na \\\\ b\n$$";
        let r = render(src, "text/markdown", &[], "https://y.test", &cfg());
        assert!(!r.html.contains("data-yonder-math"), "{}", r.html);
    }
}
