//! Pure collection access rules.
//!
//! These functions take already-loaded facts and never query the
//! database, so every rule can be exhaustively unit-tested here while
//! callers decide how to load those facts.

/// Viewer facts relevant to collection visibility.
#[derive(Debug, Clone, Copy, Default)]
pub struct Viewer {
    pub is_owner: bool,
    pub is_local: bool,
    pub follows_owner: bool,
    pub is_tier_a_subscriber: bool,
    /// Safety or account-state override: blocks in either direction,
    /// suspension and deletion close even a nominally public collection.
    pub access_revoked: bool,
}

/// Whether `viewer` may read a collection with `visibility`.
pub fn can_view(visibility: &str, viewer: Viewer) -> bool {
    if viewer.access_revoked {
        return false;
    }
    match visibility {
        "public" => true,
        "local" => viewer.is_owner || viewer.is_local,
        "followers_only" => viewer.is_owner || viewer.follows_owner || viewer.is_tier_a_subscriber,
        "private" => viewer.is_owner,
        _ => false,
    }
}

fn audience_rank(visibility: &str) -> Option<u8> {
    match visibility {
        "private" => Some(0),
        "followers_only" => Some(1),
        "local" => Some(2),
        // `unlisted` is world-readable like `public`; it only opts out
        // of public timeline indexing.
        "unlisted" | "public" => Some(3),
        _ => None,
    }
}

/// Whether a post of `post_visibility` may sit in a collection of
/// `collection_visibility` — a collection may never be wider than the
/// post. A `direct` post fits only a private collection.
pub fn post_fits(post_visibility: &str, collection_visibility: &str) -> bool {
    if post_visibility == "direct" {
        return collection_visibility == "private";
    }
    match (
        audience_rank(post_visibility),
        audience_rank(collection_visibility),
    ) {
        (Some(post), Some(collection)) => collection <= post,
        _ => false,
    }
}

/// Whether the author's `canCollect` policy permits adding their post.
/// Own posts and private collections are exempt; otherwise `everyone`
/// permits, `followers` requires the collection owner to follow the
/// author, and `nobody` refuses.
pub fn consent(
    policy: &str,
    is_own_post: bool,
    owner_follows_author: bool,
    collection_visibility: &str,
) -> bool {
    if is_own_post || collection_visibility == "private" {
        return true;
    }
    match policy {
        "everyone" => true,
        "followers" => owner_follows_author,
        "nobody" => false,
        // Unknown or unsupported remote policies fail closed.
        _ => false,
    }
}

/// Whether the post's author is inside the collection audience and may
/// therefore be sent author-side `Add`/`Remove` artifacts without
/// leaking the collection's existence.
pub fn author_in_audience(
    collection_visibility: &str,
    author_is_local: bool,
    author_follows_owner: bool,
) -> bool {
    match collection_visibility {
        "public" => true,
        "local" => author_is_local,
        "followers_only" => author_follows_owner,
        // Private collections never federate author-side artifacts.
        "private" => false,
        _ => false,
    }
}

/// Pixelfed-compatible add burst limit: more than ten adds in one
/// minute switches push delivery to a debounced collection `Update`.
pub fn add_rate_limited(adds_in_last_minute: i64) -> bool {
    adds_in_last_minute > 10
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(
        is_owner: bool,
        is_local: bool,
        follows_owner: bool,
        is_tier_a_subscriber: bool,
    ) -> Viewer {
        Viewer {
            is_owner,
            is_local,
            follows_owner,
            is_tier_a_subscriber,
            access_revoked: false,
        }
    }

    #[test]
    fn can_view_matrix() {
        let cases = [
            // owner, local, follower, tier-a
            (true, false, false, false),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
            (false, false, false, false),
        ];
        for visibility in ["public", "local", "followers_only", "private"] {
            for (owner, local, follower, tier_a) in cases {
                let got = can_view(visibility, viewer(owner, local, follower, tier_a));
                let want = owner
                    || match visibility {
                        "public" => true,
                        "local" => local,
                        "followers_only" => follower || tier_a,
                        "private" => false,
                        _ => unreachable!(),
                    };
                assert_eq!(
                    got, want,
                    "{visibility} owner={owner} local={local} follower={follower} tier_a={tier_a}"
                );
            }
        }
        assert!(!can_view("bogus", viewer(true, true, true, true)));
        for visibility in ["public", "local", "followers_only", "private"] {
            assert!(!can_view(
                visibility,
                Viewer {
                    access_revoked: true,
                    ..Viewer::default()
                }
            ));
        }
    }

    #[test]
    fn post_fits_visibility_order() {
        for collection in ["private", "followers_only", "local", "public"] {
            assert!(post_fits("public", collection), "public in {collection}");
            assert!(
                post_fits("unlisted", collection),
                "unlisted in {collection}"
            );
        }
        assert!(post_fits("local", "local"));
        assert!(post_fits("local", "followers_only"));
        assert!(post_fits("local", "private"));
        assert!(!post_fits("local", "public"));

        assert!(post_fits("followers_only", "followers_only"));
        assert!(post_fits("followers_only", "private"));
        assert!(!post_fits("followers_only", "local"));
        assert!(!post_fits("followers_only", "public"));

        assert!(post_fits("private", "private"));
        assert!(!post_fits("private", "followers_only"));
        assert!(!post_fits("private", "local"));
        assert!(!post_fits("private", "public"));

        for collection in ["followers_only", "local", "public"] {
            assert!(!post_fits("direct", collection), "direct in {collection}");
        }
        assert!(post_fits("direct", "private"));
        assert!(!post_fits("bogus", "public"));
        assert!(!post_fits("public", "bogus"));
    }

    #[test]
    fn consent_table() {
        for visibility in ["public", "local", "followers_only"] {
            assert!(consent("everyone", false, false, visibility));
            assert!(!consent("followers", false, false, visibility));
            assert!(consent("followers", false, true, visibility));
            assert!(!consent("nobody", false, true, visibility));
            assert!(consent("nobody", true, false, visibility));
        }
        for policy in ["everyone", "followers", "nobody", "manual"] {
            assert!(consent(policy, false, false, "private"));
        }
        assert!(!consent("manual", false, true, "public"));
    }

    #[test]
    fn author_audience_rule() {
        assert!(author_in_audience("public", false, false));
        assert!(author_in_audience("local", true, false));
        assert!(!author_in_audience("local", false, true));
        assert!(author_in_audience("followers_only", false, true));
        assert!(!author_in_audience("followers_only", true, false));
        assert!(!author_in_audience("private", true, true));
    }

    #[test]
    fn add_rate_limit_threshold() {
        assert!(!add_rate_limited(9));
        assert!(!add_rate_limited(10));
        assert!(add_rate_limited(11));
    }
}
