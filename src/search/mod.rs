//! Search (accounts, statuses, hashtags) and remote fetch resolution.
//!
//! `GET /api/v2/search` and `GET /api/v1/search` share one pipeline:
//! [`params`] classifies `q`, the domain modules match it against the
//! trigram-indexed tables, [`resolve`] handles remote FQN/URL
//! lookups, and [`render`] emits the Mastodon response shape.
//!
//! Autocomplete is not a separate endpoint: the frontend calls
//! `/api/v2/search` with `type`, `limit=5` and `resolve=false` —
//! account/tag matching runs in prefix mode there.

pub mod accounts;
pub mod collections;
pub mod elasticsearch;
pub mod hashtags;
pub mod index;
pub mod jobs;
pub mod params;
pub mod permalink;
pub mod resolve;
pub mod statuses;

use serde_json::{json, Value};

use crate::auth::scopes::require_scope;
use crate::http::middleware::auth::AuthContext;
use crate::http::AppState;
use crate::posts::{self, PostContext, StatusRow};
use crate::users::account as account_mapper;
use crate::{Error, Result};

use hashtags::TagHit;
use params::{QueryKind, SearchParams, SearchType};
use resolve::ResolvedHit;

/// Escape `\`, `%`, `_` for a Postgres LIKE/ILIKE pattern (the
/// default escape char is backslash).
pub(crate) fn escape_like(q: &str) -> String {
    q.chars()
        .flat_map(|c| match c {
            '\\' | '%' | '_' => vec!['\\', c],
            c => vec![c],
        })
        .collect()
}

/// `%{q}%` for substring matching, `{q}%` for prefix (autocomplete)
/// mode.
pub(crate) fn like_pattern(q: &str, prefix: bool) -> String {
    let e = escape_like(q);
    if prefix {
        format!("{e}%")
    } else {
        format!("%{e}%")
    }
}

/// Unrendered results — the HTTP layer picks the v1/v2 shape.
#[derive(Default)]
pub struct RawResults {
    /// The viewer's Public-context filter rules — loaded once in
    /// [`search`] and reused by [`render`] for `filtered` attributes.
    pub rules: Vec<crate::filters::Rule>,
    pub account_ids: Vec<i64>,
    pub statuses: Vec<StatusRow>,
    pub tags: Vec<TagHit>,
    pub collections: Vec<crate::collections::model::CollectionRow>,
    pub remote_collections: Vec<crate::collections::model::RemoteCollectionRow>,
}

/// Gate a search request. Authenticated callers need `read:search`
/// (base `read` covers it); anonymous callers need
/// `search.unauthenticated_enabled`.
pub fn authorize(state: &AppState, caller: Option<AuthContext>) -> Result<Option<AuthContext>> {
    match &caller {
        Some(a) => require_scope(&state.config(), a, "read:search")?,
        None if !state.config().search.unauthenticated_enabled => return Err(Error::Unauthorized),
        None => {}
    }
    Ok(caller)
}

/// Run the search. `caller` is `None` for anonymous requests
/// (allowed per `search.unauthenticated_enabled`; enforced by
/// [`authorize`]). Remote lookup needs the full gate chain:
/// authenticated + `resolve=true` + `search.remote_fetch` + federation
/// up.
pub async fn search(
    state: &AppState,
    caller: Option<&AuthContext>,
    params: &SearchParams,
) -> Result<RawResults> {
    let viewer = caller.map(|a| a.account_id);
    let rules = match viewer {
        Some(v) => {
            crate::filters::rules::load_active(&state.db, v, crate::filters::FilterContext::Public)
                .await?
        }
        None => Vec::new(),
    };
    let hide = crate::filters::apply::hide_clause(&rules);
    // Allowlist mode is a search visibility boundary too: cached
    // remote rows from before the policy changed must not surface.
    let allowed = crate::moderation::allowlist::effective(&state.db, &state.config()).await?;
    let allowed = (!allowed.is_empty()).then_some(allowed);
    let index = state.search_index.clone();
    // Community intent applies to every account-search shape, not only
    // exact FQNs: composer autocomplete issues partial `!name` text
    // queries, and those must rank/filter groups rather than people.
    let effective_params;
    let params = if params.q.trim_start().starts_with('!') && !params.groups_only {
        effective_params = SearchParams {
            groups_only: true,
            ..params.clone()
        };
        &effective_params
    } else {
        params
    };
    let kind = params::effective_kind(params, params::classify(&params.q));
    let prefix = params::is_prefix_mode(params, &kind);
    let can_resolve = caller.is_some()
        && params.resolve
        && state.config().search.remote_fetch
        && state.ap.is_some();
    let wants = |t: SearchType| params.r#type.is_none() || params.r#type == Some(t);
    // Lookups are single-hit: they answer page one only, or every
    // page would repeat the same entity.
    let first_page = params.offset == 0;

    let mut out = RawResults {
        rules,
        ..Default::default()
    };
    match &kind {
        QueryKind::Fqn { username, domain } => {
            if wants(SearchType::Accounts) {
                // A `!`-prefixed community query restricts account
                // results to Group actors on every path: community
                // intent must never surface a same-named user, whether
                // the actor is cached locally (the exact index match)
                // or freshly resolved (where `resolve_group_actor_url`
                // already fails closed on unmarked links). The effective
                // `groups_only` parameter was applied above for both
                // exact and partial queries.
                out.account_ids = index
                    .search_accounts(&state.db, viewer, allowed.as_deref(), params, &kind)
                    .await?;
                // Remote resolve only on a local miss — the cached row
                // wins and no WebFinger is issued for known actors.
                if out.account_ids.is_empty() && can_resolve && first_page {
                    // A community-aware query (`!group@domain` or a
                    // group-only search) prefers the Group link when
                    // the remote acct serves both a user and a
                    // community — the Lemmy collision shape.
                    let prefer_group = params.groups_only || params.q.trim_start().starts_with('!');
                    if let Some(id) =
                        resolve::lookup_fqn(state, username, domain, prefer_group).await?
                    {
                        if accounts::visible(
                            &state.db,
                            viewer,
                            allowed.as_deref(),
                            id,
                            params.groups_only,
                        )
                        .await?
                        {
                            out.account_ids.push(id);
                        }
                    }
                }
            }
            // FQN + type=statuses/hashtags is empty — the query can
            // only name an account.
        }
        QueryKind::Url(url) => {
            let hit = if first_page {
                resolve::lookup_url(state, url, can_resolve).await?
            } else {
                None
            };
            match hit {
                Some(ResolvedHit::Account(id)) if wants(SearchType::Accounts) => {
                    if accounts::visible(
                        &state.db,
                        viewer,
                        allowed.as_deref(),
                        id,
                        params.groups_only,
                    )
                    .await?
                    {
                        out.account_ids.push(id);
                    }
                }
                Some(ResolvedHit::Status(id)) if wants(SearchType::Statuses) => {
                    if let Some(row) = statuses::visible_row(
                        &state.db,
                        viewer,
                        allowed.as_deref(),
                        id,
                        hide.as_ref(),
                    )
                    .await?
                    {
                        out.statuses.push(row);
                    }
                }
                _ => {}
            }
        }
        QueryKind::Hashtag(tag) => {
            if wants(SearchType::Hashtags) {
                out.tags = index
                    .search_hashtags(
                        &state.db,
                        viewer,
                        allowed.as_deref(),
                        tag,
                        prefix,
                        params.limit,
                        params.offset,
                        hide.as_ref(),
                    )
                    .await?;
            }
        }
        QueryKind::Text(_) => {
            if wants(SearchType::Accounts) {
                out.account_ids = index
                    .search_accounts(&state.db, viewer, allowed.as_deref(), params, &kind)
                    .await?;
            }
            if wants(SearchType::Statuses) {
                out.statuses = index
                    .search_statuses(
                        &state.db,
                        viewer,
                        allowed.as_deref(),
                        params,
                        &kind,
                        hide.as_ref(),
                    )
                    .await?;
            }
            if wants(SearchType::Hashtags) {
                // Text searches match tag names exactly; prefix
                // matching only fires in autocomplete mode.
                out.tags = index
                    .search_hashtags(
                        &state.db,
                        viewer,
                        allowed.as_deref(),
                        &params.q,
                        prefix,
                        params.limit,
                        params.offset,
                        hide.as_ref(),
                    )
                    .await?;
            }
            if wants(SearchType::Collections) {
                let (collections, remote_collections) = index
                    .search_collections(&state.db, viewer, allowed.as_deref(), params, &kind)
                    .await?;
                out.collections = collections;
                out.remote_collections = remote_collections;
            }
        }
    }
    Ok(out)
}

/// Register the search job handlers (ES index sync + backfill) —
/// replaces the stubs; called by [`crate::cli::build_registry`].
pub fn register_jobs(registry: &mut crate::jobs::Registry) {
    jobs::register(registry);
}

/// Render [`RawResults`] to the response body. `v1` picks the
/// Mastodon v1 hashtag shape (plain strings); v2 emits Tag objects.
pub async fn render(
    state: &AppState,
    results: &RawResults,
    caller: Option<&crate::http::middleware::auth::AuthContext>,
    v1: bool,
) -> Result<Value> {
    let viewer = caller.map(|a| a.account_id);
    let ctx = PostContext::new(state).with_client_app(caller.and_then(|a| a.app_name.as_deref()));
    let base_url = ctx.base_url();

    let mut accounts = Vec::with_capacity(results.account_ids.len());
    for account in account_mapper::load_many(&state.db, &results.account_ids).await? {
        accounts.push(
            account_mapper::account_entity(&state.db, &state.config(), &base_url, &account).await?,
        );
    }

    // Collection cards carry their owner's account entity, rendered in
    // one batch the same way the collections API renders its cards.
    // Owner ids are deduplicated first: several results can share one
    // owner, and the batch load returns one row per distinct id.
    let mut owner_ids: Vec<i64> = results.collections.iter().map(|c| c.account_id).collect();
    owner_ids.extend(
        results
            .remote_collections
            .iter()
            .map(|c| c.owner_account_id),
    );
    owner_ids.sort_unstable();
    owner_ids.dedup();
    let owner_accounts = account_mapper::load_many(&state.db, &owner_ids).await?;
    let owner_entities =
        account_mapper::account_entities(&state.db, &state.config(), &base_url, &owner_accounts)
            .await?;
    let owners: std::collections::HashMap<i64, &Value> = owner_accounts
        .iter()
        .map(|a| a.id)
        .zip(owner_entities.iter())
        .collect();
    let mut collections: Vec<Value> = results
        .collections
        .iter()
        .filter_map(|collection| {
            let account = owners.get(&collection.account_id)?;
            Some(json!({
                "id": collection.id.to_string(),
                "title": collection.title,
                "description": collection.description,
                "visibility": collection.visibility,
                "sensitive": collection.sensitive,
                "account": account,
            }))
        })
        .collect();
    collections.extend(results.remote_collections.iter().filter_map(|collection| {
        let account = owners.get(&collection.owner_account_id)?;
        Some(json!({
            "id": format!("remote:{}", collection.id),
            "title": collection.title.clone().unwrap_or_default(),
            "description": collection.summary,
            "visibility": collection.visibility_hint,
            "sensitive": collection.sensitive,
            "account": account,
        }))
    }));

    let mut statuses = posts::entity::status_entities(&ctx, &results.statuses, viewer).await?;
    crate::filters::apply::attach_filtered(
        &state.db,
        &results.rules,
        &results.statuses,
        &mut statuses,
    )
    .await?;

    let hashtags: Vec<Value> = results
        .tags
        .iter()
        .map(|t| {
            if v1 {
                json!(t.name)
            } else {
                let mut v = crate::tags::entity::tag_json(
                    &base_url,
                    &crate::tags::TagInfo {
                        id: t.tag_id,
                        name: t.name.clone(),
                        following: t.following,
                        history: Vec::new(),
                    },
                );
                v["yonder"] = json!({ "statuses_count": t.statuses_count });
                v
            }
        })
        .collect();

    Ok(json!({
        "accounts": accounts,
        "statuses": statuses,
        "hashtags": hashtags,
        "collections": collections,
    }))
}
