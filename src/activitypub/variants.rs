//! Per-recipient wire variants (`features/mastodon-note-variants`).
//!
//! Mastodon discards `content` for every object type in its
//! `CONVERTED_TYPES` list (`Image, Audio, Video, Article, Page, Event`)
//! and renders only `<h2>{name}</h2>` plus a link. Yonder group threads
//! (`Page`), articles (`Article`) and events (`Event`) therefore show up
//! bodyless there. Lemmy, PieFed, Mbin and Friendica render those types
//! correctly — and Mbin would demote a top-level `Note` to an untitled
//! microblog — so the canonical document never changes. Instead,
//! deliveries to inboxes on hosts whose NodeInfo `software.name` is in
//! `[federation].mastodon_note_software` carry a derived `Note` variant
//! of the same object (same `id`): the type is rewritten and the title
//! is folded into `content`, because Mastodon ignores `name` on a
//! `Note`.
//!
//! The transform is a pure function of the stored activity document —
//! retries and the delivery sweep re-derive it without extra state.

use serde_json::{json, Value};

use crate::config::FederationConfig;

/// True when `software` is a Mastodon-family NodeInfo `software.name`
/// per the configured match list. Unknown software (`None`) is `false` —
/// the canonical, Threadiverse-native document is the safer default.
pub(crate) fn is_mastodon_like_software(software: Option<&str>, config: &FederationConfig) -> bool {
    software.is_some_and(|s| {
        config
            .mastodon_note_software
            .iter()
            .any(|name| name.eq_ignore_ascii_case(s))
    })
}

/// The delivery-time `Note` variant of an outbound activity, or `None`
/// when the activity doesn't carry an eligible embedded object — the
/// caller then POSTs the canonical document unchanged.
///
/// Eligible shapes: `Create`/`Update` with an embedded object, and
/// `Announce` either wrapping an inner `Create`/`Update` or carrying
/// the bare content object directly (the Lemmy-style twin). The object
/// itself must be a `Page`, `Article` or `Event` with a non-empty
/// `content` string — polls (`Question`), ordinary `Note`s, bare-URI
/// objects and title-only posts (empty content) pass through.
pub(crate) fn note_variant(activity: &Value) -> Option<Value> {
    let kind = activity.get("type").and_then(Value::as_str)?;
    let mut out = activity.clone();
    match kind {
        "Create" | "Update" => {
            let object = out.get_mut("object")?;
            *object = note_object(object)?;
            Some(out)
        }
        "Announce" => {
            let inner = out.get_mut("object")?;
            match inner.get("type").and_then(Value::as_str) {
                Some("Create" | "Update") => {
                    let object = inner.get_mut("object")?;
                    *object = note_object(object)?;
                    Some(out)
                }
                _ => {
                    *inner = note_object(inner)?;
                    Some(out)
                }
            }
        }
        _ => None,
    }
}

/// The `Note` rewrite of one content object, or `None` when the object
/// is ineligible. `contentMap` is dropped (the fold is
/// language-neutral); `name`/`nameMap` are kept — harmless for
/// Mastodon, useful for any titled-Note consumer. `summary` is dropped:
/// on a `Note` Mastodon turns it into the content warning, which would
/// hide the body behind the converted-type teaser. Every other field
/// (`attachment`, `tag`, `source`, event extras, `preview`) passes
/// through verbatim.
fn note_object(object: &Value) -> Option<Value> {
    let kind = object.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "Page" | "Article" | "Event") {
        return None;
    }
    let content = object.get("content").and_then(Value::as_str)?;
    if content.trim().is_empty() {
        return None;
    }
    let mut out = object.clone();
    out["type"] = json!("Note");
    out.as_object_mut()?.remove("contentMap");
    out.as_object_mut()?.remove("summary");
    if let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty())
    {
        let escaped = pubby_sdk::content::html_escape(name);
        out["content"] = json!(format!("<p><strong>{escaped}</strong></p>\n{content}"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> FederationConfig {
        FederationConfig::default()
    }

    #[test]
    fn classification_matches_mastodon_family_only() {
        let config = config();
        assert!(is_mastodon_like_software(Some("mastodon"), &config));
        assert!(is_mastodon_like_software(Some("Mastodon"), &config));
        assert!(is_mastodon_like_software(Some("fedibird"), &config));
        assert!(is_mastodon_like_software(Some("hometown"), &config));
        assert!(is_mastodon_like_software(Some("catodon"), &config));
        assert!(is_mastodon_like_software(Some("ecko"), &config));
        assert!(!is_mastodon_like_software(Some("lemmy"), &config));
        assert!(!is_mastodon_like_software(Some("piefed"), &config));
        assert!(!is_mastodon_like_software(Some("mbin"), &config));
        assert!(!is_mastodon_like_software(Some("friendica"), &config));
        assert!(!is_mastodon_like_software(Some("akkoma"), &config));
        assert!(!is_mastodon_like_software(None, &config));
    }

    #[test]
    fn classification_uses_the_configured_list() {
        let mut config = config();
        config.mastodon_note_software = vec!["customfork".to_string()];
        assert!(is_mastodon_like_software(Some("customfork"), &config));
        assert!(!is_mastodon_like_software(Some("mastodon"), &config));
    }

    fn page_object() -> Value {
        json!({
            "id": "https://yonder.example/ap/users/alice/statuses/1",
            "type": "Page",
            "name": "Thread title",
            "nameMap": {"en": "Thread title"},
            "content": "<p>Body text</p>",
            "contentMap": {"en": "<p>Body text</p>"},
            "summary": "the cw",
            "audience": "https://yonder.example/ap/users/rust",
        })
    }

    #[test]
    fn create_with_page_becomes_create_with_folded_note() {
        let activity = json!({
            "id": "https://yonder.example/activities/1",
            "type": "Create",
            "actor": "https://yonder.example/ap/users/alice",
            "object": page_object(),
        });
        let variant = note_variant(&activity).expect("eligible");
        assert_eq!(variant["type"], "Create");
        assert_eq!(variant["id"], activity["id"], "envelope unchanged");
        let object = &variant["object"];
        assert_eq!(object["type"], "Note");
        assert_eq!(
            object["content"],
            "<p><strong>Thread title</strong></p>\n<p>Body text</p>"
        );
        assert!(object.get("contentMap").is_none(), "contentMap dropped");
        assert_eq!(object["name"], "Thread title", "name kept");
        assert!(
            object.get("summary").is_none(),
            "summary dropped: it would become a CW"
        );
        assert_eq!(object["audience"], page_object()["audience"]);
    }

    #[test]
    fn title_is_html_escaped_in_the_fold() {
        let mut object = page_object();
        object["name"] = json!("A <b> & \"c\"");
        let activity = json!({"type": "Create", "object": object});
        let variant = note_variant(&activity).unwrap();
        assert_eq!(
            variant["object"]["content"],
            "<p><strong>A &lt;b&gt; &amp; &quot;c&quot;</strong></p>\n<p>Body text</p>"
        );
    }

    #[test]
    fn object_without_name_only_retypes() {
        let mut object = page_object();
        object.as_object_mut().unwrap().remove("name");
        let activity = json!({"type": "Update", "object": object});
        let variant = note_variant(&activity).unwrap();
        assert_eq!(variant["object"]["type"], "Note");
        assert_eq!(variant["object"]["content"], "<p>Body text</p>");
    }

    #[test]
    fn announce_wrapping_create_is_rewritten_in_the_nested_object() {
        let activity = json!({
            "type": "Announce",
            "actor": "https://yonder.example/ap/users/rust",
            "object": {
                "type": "Create",
                "actor": "https://yonder.example/ap/users/alice",
                "object": page_object(),
            },
        });
        let variant = note_variant(&activity).expect("eligible");
        assert_eq!(variant["object"]["type"], "Create");
        assert_eq!(variant["object"]["object"]["type"], "Note");
        assert_eq!(
            variant["object"]["object"]["content"],
            "<p><strong>Thread title</strong></p>\n<p>Body text</p>"
        );
    }

    #[test]
    fn announce_with_bare_object_is_rewritten_directly() {
        let activity = json!({
            "type": "Announce",
            "actor": "https://yonder.example/ap/users/rust",
            "object": page_object(),
        });
        let variant = note_variant(&activity).expect("eligible");
        assert_eq!(variant["object"]["type"], "Note");
    }

    #[test]
    fn article_and_event_are_eligible() {
        for kind in ["Article", "Event"] {
            let mut object = page_object();
            object["type"] = json!(kind);
            let activity = json!({"type": "Create", "object": object});
            let variant = note_variant(&activity).unwrap_or_else(|| panic!("{kind} eligible"));
            assert_eq!(variant["object"]["type"], "Note");
        }
    }

    #[test]
    fn event_extras_pass_through() {
        let mut object = page_object();
        object["type"] = json!("Event");
        object["startTime"] = json!("2027-01-01T10:00:00Z");
        object["location"] = json!({"name": "online"});
        let activity = json!({"type": "Create", "object": object});
        let variant = note_variant(&activity).unwrap();
        assert_eq!(variant["object"]["startTime"], "2027-01-01T10:00:00Z");
        assert_eq!(variant["object"]["location"]["name"], "online");
    }

    #[test]
    fn ineligible_shapes_pass_through() {
        // Ordinary Note.
        let mut object = page_object();
        object["type"] = json!("Note");
        let activity = json!({"type": "Create", "object": object});
        assert!(note_variant(&activity).is_none());

        // Poll.
        let mut object = page_object();
        object["type"] = json!("Question");
        let activity = json!({"type": "Create", "object": object});
        assert!(note_variant(&activity).is_none());

        // Empty content (title-only group post).
        let mut object = page_object();
        object["content"] = json!("");
        let activity = json!({"type": "Create", "object": object});
        assert!(note_variant(&activity).is_none());

        // Bare-URI object.
        let activity = json!({
            "type": "Create",
            "object": "https://yonder.example/ap/users/alice/statuses/1",
        });
        assert!(note_variant(&activity).is_none());

        // Not a content activity at all.
        let activity = json!({"type": "Like", "object": page_object()});
        assert!(note_variant(&activity).is_none());
        let activity = json!({"type": "Delete", "object": {"type": "Tombstone"}});
        assert!(note_variant(&activity).is_none());
    }
}
