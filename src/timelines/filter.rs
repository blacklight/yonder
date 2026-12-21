//! The shared WHERE-predicate builder every timeline scope uses.
//!
//! Generated clauses reference two query aliases — `s` for `statuses`
//! and `a` for the author's `accounts` row — so callers must shape
//! their FROM as `statuses s JOIN accounts a ON a.id = s.account_id`.
//!
//! Bind convention: when `Filters::viewer` is `Some`, the viewer
//! account id is bind `$1` — exactly what the epic-14 `*_EXCLUSION`
//! fragments in `social::visibility` expect. Every other bind is
//! allocated in order after it.

use crate::social::visibility;

use super::scope::{RepliesPolicy, TimelineScope};

/// A query bind parameter, in `$n` order.
#[derive(Debug, Clone)]
pub enum Bind {
    /// BIGINT.
    I64(i64),
    /// BIGINT[] (`= ANY($n)`).
    I64s(Vec<i64>),
    /// TEXT.
    Text(String),
    /// TEXT[] (`= ANY($n)`).
    Texts(Vec<String>),
}

/// Read filters applied on top of a scope — all evaluated at read
/// time so settings changes never require re-fanning out.
#[derive(Debug, Clone)]
pub struct Filters {
    /// The viewing `accounts.id` — `None` for anonymous requests.
    /// Bound as `$1` when `Some`; required for `Home`/`List`.
    pub viewer: Option<i64>,
    /// `users.filter_languages` — statuses posted in these languages
    /// are hidden (a `NULL` language always passes).
    pub hidden_languages: Vec<String>,
    /// Mastodon's `?only_media=` — only statuses with attachments.
    pub only_media: bool,
    /// Mastodon's `?exclude_replies=` on the account tab — replies are
    /// hidden, except the author's own threads (self-replies stay).
    pub exclude_replies: bool,
    /// Mastodon's `?exclude_reblogs=` on the account tab — boost rows
    /// (`reblog_of_id IS NOT NULL`) are hidden.
    pub exclude_reblogs: bool,
    /// Feed-only restriction (epic 19): `public` posts exclusively,
    /// tightening scopes that would otherwise admit `unlisted` — e.g.
    /// the anonymous `Account` scope on profile feeds.
    pub public_only: bool,
    /// Feed-only restriction: `local` posts excluded even though the
    /// (local) owner is the `viewer` — public feed documents must not
    /// carry instance-only content.
    pub exclude_local: bool,
    /// Server-side `hide` filters (epic 20): the viewer's compiled
    /// `NOT (…)` predicate for one context. `None` when the viewer has
    /// no active hide rules — the common case, zero extra SQL.
    pub hide: Option<HideClause>,
    /// Ancestor cap for the home thread-subscription branch. Mirrors
    /// `remote_context.path_max`; the default is written out here so
    /// feed/RSS callers that never use `Home` need no config plumbing.
    pub thread_path_max: u32,
}

impl Default for Filters {
    fn default() -> Self {
        Filters {
            viewer: None,
            hidden_languages: Vec::new(),
            only_media: false,
            exclude_replies: false,
            exclude_reblogs: false,
            public_only: false,
            exclude_local: false,
            hide: None,
            thread_path_max: crate::config::DEFAULT_PATH_MAX,
        }
    }
}

/// A precompiled `hide` predicate piece for epic-20 filters: clause
/// text with `@{k}@` placeholders plus the binds to apply. Lives here
/// (not in `filters::apply`) because `apply` already depends on this
/// module for [`Bind`].
#[derive(Debug, Clone)]
pub struct HideClause {
    /// `NOT (…)` — always wrapped so it ands cleanly.
    pub sql: String,
    /// Binds for the clause, in `@{k}@` order (relative — the caller
    /// renumbers after its own binds).
    pub binds: Vec<Bind>,
}

impl HideClause {
    /// The raw `m1 OR m2 OR …` expression inside `sql`'s `NOT (…)`
    /// wrapper — for callers embedding the match in a larger
    /// predicate (e.g. a `NOT EXISTS` over one status).
    pub fn inner_sql(&self) -> &str {
        self.sql
            .strip_prefix("NOT (")
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(&self.sql)
    }

    /// Renumber every `@{k}@` placeholder to the absolute `$offset+k`
    /// and hand back the clause + binds to append.
    pub fn numbered(&self, offset: usize) -> (String, Vec<Bind>) {
        let (inner, binds) = self.numbered_inner(offset);
        (format!("NOT ({inner})"), binds)
    }

    /// [`numbered`] over [`inner_sql`](Self::inner_sql) — the
    /// unwrapped match expression with absolute placeholders.
    pub fn numbered_inner(&self, offset: usize) -> (String, Vec<Bind>) {
        let mut sql = self.inner_sql().to_string();
        for i in 0..self.binds.len() {
            sql = sql.replace(&format!("@{}@", i + 1), &format!("${}", offset + i + 1));
        }
        (sql, self.binds.clone())
    }
}

/// A finished predicate: clause(s) joined by `AND` plus the binds to
/// apply, in order.
pub struct Where {
    /// `a AND b AND …` — always non-empty (`tombstone`/`VISIBLE`
    /// clauses are unconditional).
    pub sql: String,
    /// Binds for `$1..$n`, in order.
    pub binds: Vec<Bind>,
}

struct Builder {
    clauses: Vec<String>,
    binds: Vec<Bind>,
}

impl Builder {
    fn clause(&mut self, clause: impl Into<String>) {
        self.clauses.push(clause.into());
    }

    /// Allocate a bind and return its `$n` placeholder. The returned
    /// placeholder may be referenced by several clauses.
    fn param(&mut self, bind: Bind) -> String {
        self.binds.push(bind);
        format!("${}", self.binds.len())
    }
}

/// Build the WHERE clause for `scope` + `filters`. `Home` and `List`
/// are auth-required scopes; with `viewer: None` they emit a `FALSE`
/// clause (empty result) instead of misbinding `$1`.
pub fn build_where(scope: &TimelineScope, filters: &Filters) -> Where {
    let mut b = Builder {
        clauses: Vec::new(),
        binds: Vec::new(),
    };
    // $1 is the viewer whenever one exists — the epic-14 fragments
    // interpolate `$1` literally.
    if let Some(viewer) = filters.viewer {
        b.binds.push(Bind::I64(viewer));
    }

    b.clause("NOT s.tombstone");
    b.clause(format!("({})", visibility::VISIBLE));
    if filters.viewer.is_some() {
        // `ANY(<uncorrelated subquery>)` forms: each viewer exclusion
        // materializes once into a hash probe rather than re-probing
        // indexes per candidate row — on a bulk statuses scan the
        // correlated `NOT EXISTS` shape dominated the read.
        b.clause(visibility::BLOCKS_EXCLUSION_ANY);
        b.clause(visibility::MUTES_EXCLUSION_ANY);
        b.clause(visibility::DOMAIN_BLOCKS_EXCLUSION_ANY);
    }

    // Instance moderation: suspended domains vanish everywhere;
    // silenced domains only vanish from the public scopes — followers
    // keep seeing them in home. Limited *accounts* (account-level
    // silence, `a.limited_at`) follow the same public-scope rule.
    // The `Account` (profile) scope is deliberately excluded: the
    // owner and their followers must always see the profile
    // timeline, and non-followers get a "limited" notice with an
    // opt-in reveal — the hiding is client-side, like Mastodon's.
    // `a.domain IS NOT NULL` guards local accounts — `NULL = ANY(...)`
    // is NULL rather than false, which would silently drop every local
    // status whenever the table is non-empty.
    b.clause(
        "NOT (a.domain IS NOT NULL AND a.domain = ANY(SELECT domain FROM domain_blocks \
         WHERE severity = 'suspend'))",
    );
    if matches!(
        scope,
        TimelineScope::Local | TimelineScope::Federated { .. } | TimelineScope::Tag { .. }
    ) {
        b.clause(
            "NOT (a.domain IS NOT NULL AND a.domain = ANY(SELECT domain FROM domain_blocks \
             WHERE severity = 'silence'))",
        );
        b.clause("a.limited_at IS NULL");
    }

    if !filters.hidden_languages.is_empty() {
        let p = b.param(Bind::Texts(filters.hidden_languages.clone()));
        b.clause(format!(
            "(s.language IS NULL OR NOT (s.language = ANY({p})))"
        ));
    }
    if filters.only_media {
        b.clause("EXISTS (SELECT 1 FROM media_attachments ma WHERE ma.status_id = s.id)");
    }
    if filters.exclude_replies {
        b.clause("(s.in_reply_to_id IS NULL OR s.in_reply_to_account_id = s.account_id)");
    }
    if filters.exclude_reblogs {
        b.clause("s.reblog_of_id IS NULL");
    }
    if filters.public_only {
        b.clause("s.visibility = 'public'");
    }
    if filters.exclude_local {
        b.clause("s.visibility <> 'local'");
    }
    if let Some(hide) = &filters.hide {
        let (sql, binds) = hide.numbered(b.binds.len());
        for bind in binds {
            b.binds.push(bind);
        }
        b.clause(sql);
    }

    // Viewer-scoped timelines can't resolve without $1 — emit an
    // empty match rather than a misbound clause.
    if matches!(scope, TimelineScope::Home | TimelineScope::List { .. }) && filters.viewer.is_none()
    {
        b.clause("FALSE");
    } else {
        scope_clauses(&mut b, scope, filters);
    }
    Where {
        sql: b.clauses.join(" AND "),
        binds: b.binds,
    }
}

fn scope_clauses(b: &mut Builder, scope: &TimelineScope, filters: &Filters) {
    match scope {
        TimelineScope::Local => {
            b.clause("a.domain IS NULL");
            // `local`-visibility posts are instance-only — they join
            // the local timeline for authenticated viewers only.
            if filters.viewer.is_some() {
                b.clause(format!(
                    "(s.visibility = 'public' OR {})",
                    crate::posts::local_predicate("s")
                ));
            } else {
                b.clause("s.visibility = 'public'");
            }
        }
        TimelineScope::Federated { remote_only } => {
            b.clause("s.visibility = 'public'");
            if *remote_only {
                b.clause("a.domain IS NOT NULL");
            }
        }
        TimelineScope::Tag { name, local_only } => {
            let p = b.param(Bind::Text(name.clone()));
            b.clause(format!(
                "s.id = ANY(SELECT st.status_id FROM status_tags st \
                 JOIN tags t ON t.id = st.tag_id WHERE lower(t.name) = lower({p}))"
            ));
            b.clause("s.visibility = 'public'");
            if *local_only {
                b.clause("a.domain IS NULL");
            }
        }
        TimelineScope::Home => home_clauses(b, filters.thread_path_max),
        TimelineScope::List {
            list_id,
            replies_policy,
        } => list_clauses(b, *list_id, *replies_policy),
        TimelineScope::Account { account_id } => account_clauses(b, *account_id, filters),
    }
}

/// The profile-page tab: the account's own statuses, gated on the
/// viewer. Anonymous viewers see `public`/`unlisted` only; the owner
/// sees everything but `direct`; followers also see the
/// follower-gated visibilities.
fn account_clauses(b: &mut Builder, account_id: i64, filters: &Filters) {
    let ap = b.param(Bind::I64(account_id));
    b.clause(format!("s.account_id = {ap}"));
    if filters.viewer.is_some() {
        b.clause(format!(
            "(s.visibility IN ('public', 'unlisted') \
             OR {} \
             OR (s.account_id = $1 AND s.visibility <> 'direct') \
             OR {})",
            crate::posts::local_predicate("s"),
            crate::posts::followers_only_predicate("s")
        ));
    } else {
        b.clause("s.visibility IN ('public', 'unlisted')");
    }
}

/// Home's author-audience follow gate. Unlike the visibility gate in
/// `posts`, this source excludes collection-only edges: those edges are
/// real followers for privacy purposes, but they exist only to receive
/// collection federation and must not feed ordinary posts into home.
fn home_author_follow_gate(alias: &str, viewer: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM follows f \
                 WHERE f.account_id = {viewer} AND f.target_account_id = {alias}.account_id \
                   AND NOT f.collection_only) \
         AND NOT EXISTS (SELECT 1 FROM status_groups sg \
                         WHERE sg.status_id = {alias}.id \
                           AND sg.audience_scope = 'community'))"
    )
}

/// Collection items are a home audience source only for an accepted
/// `yonder`/`actor` subscription. Tier B additionally requires the owner
/// edge to be active, mirroring `accepted_subscribers`; `pull` is only a
/// cache refresh transport and never feeds home by itself.
fn home_collection_item_source(alias: &str, viewer: &str) -> String {
    format!(
        "({alias}.id = ANY(SELECT ci.status_id FROM collection_items ci               JOIN collections c ON c.id = ci.collection_id               JOIN collection_follows cf ON cf.collection_id = ci.collection_id               WHERE cf.account_id = {viewer} AND ci.state = 'approved'                 AND c.visibility <> 'private'                 AND cf.transport IN ('yonder','actor') AND cf.accepted_at IS NOT NULL                 AND (cf.transport = 'yonder' OR EXISTS(SELECT 1 FROM follows f                     WHERE f.account_id = cf.account_id AND f.target_account_id = c.account_id)))          OR {alias}.id = ANY(SELECT rci.status_id FROM remote_collection_items rci               JOIN remote_collections rc ON rc.id = rci.remote_collection_id               JOIN collection_follows cf ON cf.remote_collection_id = rci.remote_collection_id               WHERE cf.account_id = {viewer} AND rci.status_id IS NOT NULL                 AND rc.visibility_hint <> 'private'                 AND cf.transport IN ('yonder','actor') AND cf.accepted_at IS NOT NULL                 AND (cf.transport = 'yonder' OR EXISTS(SELECT 1 FROM follows f                     WHERE f.account_id = cf.account_id AND f.target_account_id = rc.owner_account_id))))"
    )
}

fn home_clauses(b: &mut Builder, thread_path_max: u32) {
    let cap = b.param(Bind::I64(thread_path_max.max(1) as i64));
    // The subscription chain predicate is needed twice: once as an
    // audience source and once as an exception to home's ordinary
    // reply-to rule. PostgreSQL cannot share an EXISTS-scoped CTE
    // across clauses, so the text repeats while the cap bind is shared.
    // The leading subscription check is uncorrelated with the scanned
    // row, so PostgreSQL evaluates it once per query as an InitPlan and
    // skips the recursive chain walk entirely for viewers with no
    // `in_timeline` subscriptions.
    let thread_match = format!(
        "EXISTS(SELECT 1 FROM thread_subscriptions ts0 \
             WHERE ts0.account_id = $1 AND ts0.in_timeline) \
         AND EXISTS( \
             WITH RECURSIVE chain(id, parent, depth) AS ( \
                 SELECT st.id, st.in_reply_to_id, 0 FROM statuses st WHERE st.id = s.id \
                 UNION ALL \
                 SELECT st.id, st.in_reply_to_id, chain.depth + 1 \
                 FROM statuses st JOIN chain ON st.id = chain.parent \
                 WHERE chain.depth < {cap} \
             ) \
             SELECT 1 FROM chain \
             JOIN thread_subscriptions ts ON ts.root_status_id = chain.id \
             WHERE ts.account_id = $1 AND ts.in_timeline \
         )"
    );
    // Every audience/relation check is an uncorrelated `ANY(subquery)`
    // — materialized once into a hash probe. The correlated `EXISTS`
    // forms re-probed an index per scanned status, which dominated
    // this fallback query once the feed carried enough remote posts.
    // Audience: own statuses plus followed authors' (the join doubles
    // as the followers_only gate) plus public posts carrying a tag the
    // viewer follows (epic 20 — followed hashtags land in home).
    b.clause(format!(
        "(s.account_id = $1 \
         OR {} \
         OR (s.visibility = 'public' \
             AND s.id = ANY(SELECT st.status_id FROM status_tags st \
                            JOIN tag_follows tf ON tf.tag_id = st.tag_id \
                            WHERE tf.account_id = $1)) \
         OR (EXISTS(SELECT 1 FROM status_groups sg \
                    JOIN follows gf ON gf.target_account_id = sg.group_id AND gf.account_id = $1 \
                      AND NOT gf.collection_only \
                    JOIN accounts ga ON ga.id = sg.group_id \
                      AND ga.deleted_at IS NULL AND ga.suspended_at IS NULL \
                    WHERE sg.status_id = s.id AND sg.source IN ('local','announce') \
                      AND (s.visibility IN ('public','unlisted') \
                           OR (s.visibility IN ('followers_only','private') \
                               AND sg.followers_addressed \
                               AND sg.audience_scope IN ('community','combined')) \
                           OR (s.visibility = 'local' AND sg.audience_scope = 'community')))) \
         OR (({}) AND (s.visibility IN ('public','unlisted') \
                  OR {} \
                  OR {} \
                  OR s.id = ANY(SELECT status_id FROM status_mentions WHERE account_id = $1))) \
         OR ((s.in_reply_to_id IS NOT NULL OR s.in_reply_to_uri IS NOT NULL) \
             AND {thread_match} \
             AND (s.visibility IN ('public','unlisted') \
                  OR s.account_id = $1 \
                  OR {} \
                  OR {} \
                  OR s.id = ANY(SELECT status_id FROM status_mentions WHERE account_id = $1))))",
        home_author_follow_gate("s", "$1"),
        home_collection_item_source("s", "$1"),
        crate::posts::followers_only_predicate("s"),
        crate::posts::local_predicate("s"),
        crate::posts::followers_only_predicate("s"),
        crate::posts::local_predicate("s"),
    ));
    // `direct` needs a mention; the rest pass through the author gate.
    b.clause(
        "(s.account_id = $1 OR s.visibility <> 'direct' \
         OR s.id = ANY(SELECT status_id FROM status_mentions \
                      WHERE account_id = $1))",
    );
    // Hide-boosts: a followee's boosts disappear when
    // `follows.show_reblogs` is off. Own boosts always show.
    b.clause(
        "NOT (s.reblog_of_id IS NOT NULL AND s.account_id <> $1 \
         AND s.account_id = ANY(SELECT target_account_id FROM follows \
                              WHERE account_id = $1 AND NOT show_reblogs))",
    );
    // Exclusive lists remove their members from home.
    b.clause(
        "NOT (s.account_id = ANY(SELECT la.account_id FROM list_accounts la \
             JOIN lists l ON l.id = la.list_id \
             WHERE l.account_id = $1 AND l.exclusive))",
    );
    // Replies land in home when addressed to the viewer, to the
    // author itself, or to someone the viewer follows — or when the
    // viewer subscribed to their thread with `in_timeline`. Audience
    // and visibility are still decided by the clause above; this OR
    // only exempts the reply from the follow-centric threading rule.
    b.clause(format!(
        "(s.in_reply_to_account_id IS NULL \
         OR s.in_reply_to_account_id = $1 \
         OR s.in_reply_to_account_id = s.account_id \
         OR s.in_reply_to_account_id = ANY(SELECT target_account_id FROM follows \
                                         WHERE account_id = $1 AND NOT collection_only) \
         OR {thread_match})"
    ));
}

fn list_clauses(b: &mut Builder, list_id: i64, replies_policy: RepliesPolicy) {
    let lp = b.param(Bind::I64(list_id));
    b.clause(format!(
        "EXISTS (SELECT 1 FROM list_accounts la \
         WHERE la.list_id = {lp} AND la.account_id = s.account_id)"
    ));
    // List members are followed accounts, so the whole follower-gated
    // set is fair; `direct` stays out. `local` posts are instance-only
    // — every list viewer is a local account, so they pass too.
    b.clause("s.visibility IN ('public', 'unlisted', 'followers_only', 'private', 'local')");
    match replies_policy {
        RepliesPolicy::None => b.clause("s.in_reply_to_id IS NULL"),
        RepliesPolicy::List => b.clause(format!(
            "(s.in_reply_to_id IS NULL OR s.in_reply_to_account_id = s.account_id \
             OR EXISTS (SELECT 1 FROM list_accounts lr \
                        WHERE lr.list_id = {lp} \
                          AND lr.account_id = s.in_reply_to_account_id))"
        )),
        RepliesPolicy::Followed => b.clause(
            "(s.in_reply_to_id IS NULL OR s.in_reply_to_account_id = s.account_id \
             OR s.in_reply_to_account_id = $1 \
             OR s.in_reply_to_account_id = ANY(SELECT target_account_id FROM follows \
                                             WHERE account_id = $1))",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn where_for(scope: &TimelineScope, viewer: Option<i64>) -> Where {
        build_where(
            scope,
            &Filters {
                viewer,
                hidden_languages: Vec::new(),
                only_media: false,
                exclude_replies: false,
                exclude_reblogs: false,
                public_only: false,
                exclude_local: false,
                hide: None,
                thread_path_max: crate::config::DEFAULT_PATH_MAX,
            },
        )
    }

    #[test]
    fn default_thread_path_max_matches_remote_context_default() {
        assert_eq!(
            Filters::default().thread_path_max,
            crate::config::DEFAULT_PATH_MAX
        );
    }

    #[test]
    fn public_only_adds_visibility_clause() {
        let scope = TimelineScope::Account { account_id: 3 };
        let open = build_where(&scope, &Filters::default());
        assert!(!open.sql.contains("s.visibility = 'public'"));
        let strict = build_where(
            &scope,
            &Filters {
                public_only: true,
                ..Default::default()
            },
        );
        assert!(strict.sql.contains("s.visibility = 'public'"));
    }

    #[test]
    fn viewer_is_bind_one() {
        let w = where_for(&TimelineScope::Home, Some(7));
        assert!(matches!(w.binds.first(), Some(Bind::I64(7))));
        assert_eq!(w.binds.len(), 2);
        // The epic-14 fragments expect alias `a` and the `$1` viewer.
        assert!(w.sql.contains("target_account_id FROM blocks"));
        assert!(w.sql.contains(visibility::MUTES_EXCLUSION_ANY));
        assert!(w.sql.contains(visibility::DOMAIN_BLOCKS_EXCLUSION_ANY));
    }

    #[test]
    fn home_predicates() {
        let w = where_for(&TimelineScope::Home, Some(1));
        assert!(w.sql.contains("NOT show_reblogs"));
        assert!(w.sql.contains("status_mentions"));
        assert!(w.sql.contains("l.exclusive"));
        assert!(w.sql.contains("in_reply_to_account_id"));
        assert!(w.sql.contains("severity = 'suspend'"));
        assert!(!w.sql.contains("'remove_from_timeline'"));
    }

    #[test]
    fn home_excludes_collection_only_follows_but_lists_do_not() {
        let home = where_for(&TimelineScope::Home, Some(1));
        assert!(home.sql.contains("AND NOT f.collection_only"));

        let list = where_for(
            &TimelineScope::List {
                list_id: 5,
                replies_policy: RepliesPolicy::Followed,
            },
            Some(1),
        );
        assert!(!list.sql.contains("collection_only"));
    }

    #[test]
    fn public_scopes_are_public_only() {
        for scope in [
            TimelineScope::Local,
            TimelineScope::Federated { remote_only: false },
            TimelineScope::Tag {
                name: "rust".into(),
                local_only: false,
            },
        ] {
            let w = where_for(&scope, None);
            assert!(w.sql.contains("s.visibility = 'public'"), "{scope:?}");
            assert!(w.sql.contains("severity = 'silence'"), "{scope:?}");
            assert!(w.sql.contains("a.limited_at IS NULL"), "{scope:?}");
            // No viewer → no block/mute fragments and no binds.
            assert!(w.binds.is_empty() || matches!(scope, TimelineScope::Tag { .. }));
        }
        let w = where_for(&TimelineScope::Local, None);
        assert!(w.sql.contains("a.domain IS NULL"));
        let w = where_for(&TimelineScope::Federated { remote_only: true }, Some(3));
        assert!(w.sql.contains("a.domain IS NOT NULL"));
        assert_eq!(w.binds.len(), 1);
    }

    #[test]
    fn account_scope_keeps_limited_and_silenced_authors() {
        // Profile timelines are not a public scope: owners and
        // followers always see limited accounts, and non-followers
        // get a client-side notice + opt-in reveal.
        for viewer in [None, Some(2)] {
            let w = where_for(&TimelineScope::Account { account_id: 3 }, viewer);
            assert!(!w.sql.contains("a.limited_at"), "{}", w.sql);
            assert!(!w.sql.contains("idb.severity = 'silence'"), "{}", w.sql);
        }
    }

    #[test]
    fn tag_binds_the_name() {
        let w = where_for(
            &TimelineScope::Tag {
                name: "Rust".into(),
                local_only: false,
            },
            None,
        );
        assert!(matches!(w.binds.first(), Some(Bind::Text(n)) if n == "Rust"));
        assert!(w.sql.contains("lower(t.name) = lower($1)"));
    }

    #[test]
    fn list_policies() {
        let none = where_for(
            &TimelineScope::List {
                list_id: 5,
                replies_policy: RepliesPolicy::None,
            },
            Some(1),
        );
        assert!(none.sql.contains("s.in_reply_to_id IS NULL"));
        assert!(none.sql.contains("la.list_id = $2"));
        let list = where_for(
            &TimelineScope::List {
                list_id: 5,
                replies_policy: RepliesPolicy::List,
            },
            Some(1),
        );
        assert!(list.sql.contains("lr.list_id = $2"));
        let followed = where_for(
            &TimelineScope::List {
                list_id: 5,
                replies_policy: RepliesPolicy::Followed,
            },
            Some(1),
        );
        assert!(followed.sql.contains("target_account_id FROM follows"));
    }

    #[test]
    fn language_and_media_filters() {
        let w = build_where(
            &TimelineScope::Local,
            &Filters {
                viewer: None,
                hidden_languages: vec!["fr".into(), "de".into()],
                only_media: true,
                exclude_replies: false,
                exclude_reblogs: false,
                public_only: false,
                exclude_local: false,
                hide: None,
                thread_path_max: crate::config::DEFAULT_PATH_MAX,
            },
        );
        assert!(w.sql.contains("s.language = ANY($1)"));
        assert!(w.sql.contains("media_attachments ma"));
        assert!(matches!(w.binds.first(), Some(Bind::Texts(l)) if l.len() == 2));
    }
}
