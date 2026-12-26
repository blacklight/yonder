//! Mastodon Account entity mapper — built from Yonder's own tables
//! (pubby's single-user shape is the wire-format reference only).
//! First consumer: `GET /api/v1/accounts/verify_credentials`; epics
//! 09/14/16 reuse it.

use serde_json::{json, Value};
use sqlx::Row;

use crate::Result;

/// An `accounts` row mapped to the Mastodon Account entity.
pub struct AccountRow {
    pub id: i64,
    pub username: String,
    pub domain: Option<String>,
    pub actor_id: String,
    pub url: Option<String>,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub locked: bool,
    pub bot: bool,
    /// `accounts.actor_type` (`Person`/`Group`/…). Only `Group` maps to
    /// the Mastodon entity's `group` flag.
    pub actor_type: String,
    pub discoverable: bool,
    pub avatar_path: Option<String>,
    pub banner_path: Option<String>,
    pub avatar_remote_url: Option<String>,
    pub banner_remote_url: Option<String>,
    pub avatar_blurhash: Option<String>,
    pub header_blurhash: Option<String>,
    pub profile_fields: Value,
    pub followers_count: i32,
    pub following_count: i32,
    pub statuses_count: i32,
    /// `users.indexable` for local accounts (`None` for remote rows,
    /// which have no `users` row).
    pub indexable: Option<bool>,
    /// FEP-044f quote-consent default (`anyone` for rows predating the
    /// column). Meaningful as an author default only on local accounts;
    /// remote rows carry the column too because it is NOT NULL.
    pub quote_policy: String,
    /// Reply-consent default (same vocabulary; `anyone` for rows
    /// predating the column). Meaningful as an author default only on
    /// local accounts; remote rows carry the column too because it is
    /// NOT NULL.
    pub reply_policy: String,
    /// Staff role (`user`/`moderator`/`admin`) — surfaced on local
    /// accounts only so the profile badge cannot mark remote rows.
    pub role: String,
    /// Instance silence — Mastodon's public `limited` flag.
    pub limited_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Instance suspension — public reads render the account with a
    /// `suspended` flag (the profile shows a tombstone-style badge).
    pub suspended_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Move target — the `moved` entity renders it nested.
    pub moved_to_account_id: Option<i64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The `accounts`/`users` projection [`load`] and [`load_many`] share.
const ACCOUNT_COLS: &str = "a.id, a.username, a.domain, a.actor_id, a.url, a.display_name, \
        a.bio, a.locked, a.bot, a.actor_type, a.discoverable, a.avatar_path, \
        a.banner_path, a.avatar_remote_url, a.banner_remote_url, \
        a.avatar_blurhash, a.header_blurhash, \
        a.profile_fields, a.followers_count, a.following_count, \
        a.statuses_count, a.created_at, u.indexable, a.quote_policy, a.reply_policy, a.moved_to_account_id, a.suspended_at, \
        a.role, a.limited_at";

/// Load an `accounts` row by primary key. The `users` LEFT JOIN is how
/// `noindex` gets its value for local accounts; remote rows have no
/// `users` row and keep the historical `noindex: false`.
pub async fn load(pool: &sqlx::PgPool, account_id: i64) -> Result<Option<AccountRow>> {
    let row = sqlx::query(&format!(
        "SELECT {ACCOUNT_COLS} \
         FROM accounts a LEFT JOIN users u ON u.account_id = a.id \
         WHERE a.id = $1 AND a.deleted_at IS NULL"
    ))
    .bind(account_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| account_row(&r)))
}

/// Load a local `accounts` row by username (case-insensitive, matching
/// the actor-lookup rule). Suspended and deleted accounts resolve to
/// `None` — callers serving them would leak their tombstone state.
pub async fn load_local_by_username(
    pool: &sqlx::PgPool,
    username: &str,
) -> Result<Option<AccountRow>> {
    let row = sqlx::query(&format!(
        "SELECT {ACCOUNT_COLS} \
         FROM accounts a LEFT JOIN users u ON u.account_id = a.id \
         WHERE lower(a.username) = $1 AND a.domain IS NULL \
           AND a.suspended_at IS NULL AND a.deleted_at IS NULL"
    ))
    .bind(username.to_lowercase())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| account_row(&r)))
}

/// Load a local account for an admin-side mutation by username
/// (case-insensitive). Unlike [`load_local_by_username`] this
/// resolves suspended accounts — admin actions must still reach
/// them — but the `users` INNER JOIN keeps it to real local users:
/// remote rows and the `yonder.instance` actor (no `users` row) are
/// excluded. Deleted accounts still return `None`.
pub async fn load_local_admin_view(
    pool: &sqlx::PgPool,
    username: &str,
) -> Result<Option<AccountRow>> {
    let row = sqlx::query(&format!(
        "SELECT {ACCOUNT_COLS} \
         FROM accounts a JOIN users u ON u.account_id = a.id \
         WHERE lower(a.username) = $1 AND a.domain IS NULL \
           AND a.deleted_at IS NULL"
    ))
    .bind(username.to_lowercase())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| account_row(&r)))
}

/// Local user accounts for `yonder user list`: every non-deleted
/// account with a `users` row (remote accounts and the instance
/// actor have none). `suspended` selects the suspended subset —
/// active accounts are the default view. `search` is a
/// case-insensitive substring match on username or email; every
/// filter is a bound parameter.
pub async fn admin_list(
    pool: &sqlx::PgPool,
    role: Option<&str>,
    suspended: bool,
    search: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>> {
    let pattern = search.map(|s| {
        let escaped: String = s
            .chars()
            .take(100)
            .flat_map(|c| {
                if matches!(c, '%' | '_' | '\\') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        format!("%{escaped}%")
    });
    let rows = sqlx::query(
        "SELECT a.id, a.username, a.role, u.email, a.suspended_at, a.created_at \
         FROM accounts a JOIN users u ON u.account_id = a.id \
         WHERE a.domain IS NULL AND a.deleted_at IS NULL \
           AND ($1::text IS NULL OR a.role = $1) \
           AND (a.suspended_at IS NOT NULL) = $2 \
           AND ($3::text IS NULL OR a.username ILIKE $3 ESCAPE '\\' \
                OR u.email ILIKE $3 ESCAPE '\\') \
         ORDER BY a.id LIMIT $4",
    )
    .bind(role)
    .bind(suspended)
    .bind(pattern)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "account_id": r.get::<i64, _>("id"),
                "username": r.get::<String, _>("username"),
                "role": r.get::<String, _>("role"),
                "email": r.get::<String, _>("email"),
                "suspended": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("suspended_at").is_some(),
                "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at").to_rfc3339(),
            })
        })
        .collect())
}

/// Load many `accounts` rows in one query — the listing form of
/// [`load`]. Result order matches `ids`; missing/deleted/suspended
/// ids are dropped (the caller loses the position). Admin surfaces
/// needing suspended rows query `accounts` directly.
pub async fn load_many(pool: &sqlx::PgPool, ids: &[i64]) -> Result<Vec<AccountRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {ACCOUNT_COLS} \
         FROM accounts a LEFT JOIN users u ON u.account_id = a.id \
         WHERE a.id = ANY($1) AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
         ORDER BY array_position($1::bigint[], a.id)"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(account_row).collect())
}

/// [`load`] for a set of ids in one round-trip — same `deleted_at`
/// filter as `load` but *no* `suspended_at` exclusion: suspended
/// accounts still render, exactly like the single-row path. Result
/// order is unspecified; callers index by `id`.
pub(crate) async fn load_many_incl_suspended(
    pool: &sqlx::PgPool,
    ids: &[i64],
) -> Result<Vec<AccountRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {ACCOUNT_COLS} \
         FROM accounts a LEFT JOIN users u ON u.account_id = a.id \
         WHERE a.id = ANY($1) AND a.deleted_at IS NULL"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(account_row).collect())
}

fn account_row(r: &sqlx::postgres::PgRow) -> AccountRow {
    AccountRow {
        id: r.get("id"),
        username: r.get("username"),
        domain: r.get("domain"),
        actor_id: r.get("actor_id"),
        url: r.get("url"),
        display_name: r.get("display_name"),
        bio: r.get("bio"),
        locked: r.get("locked"),
        bot: r.get("bot"),
        actor_type: r.get("actor_type"),
        discoverable: r.get("discoverable"),
        avatar_path: r.get("avatar_path"),
        banner_path: r.get("banner_path"),
        avatar_remote_url: r.get("avatar_remote_url"),
        banner_remote_url: r.get("banner_remote_url"),
        avatar_blurhash: r.get("avatar_blurhash"),
        header_blurhash: r.get("header_blurhash"),
        profile_fields: r.get("profile_fields"),
        followers_count: r.get("followers_count"),
        following_count: r.get("following_count"),
        statuses_count: r.get("statuses_count"),
        indexable: r.get("indexable"),
        quote_policy: r.get("quote_policy"),
        reply_policy: r.get("reply_policy"),
        moved_to_account_id: r.get("moved_to_account_id"),
        suspended_at: r.get("suspended_at"),
        role: r.get("role"),
        limited_at: r.get("limited_at"),
        created_at: r.get("created_at"),
    }
}

/// Public media URL for a stored key (`avatars/…`, `headers/…`) or the
/// remote URL — the remote value wins for remote rows (which never
/// carry a local key).
pub(crate) fn media_url(
    config: &crate::config::Config,
    base_url: &str,
    local_key: &Option<String>,
    remote: &Option<String>,
) -> String {
    let local = local_key
        .as_ref()
        .map(|k| crate::media::public_url(config, base_url, k));
    // Remote avatar/banner URLs are remote-controlled — only http(s)
    // values may be emitted (a `javascript:` avatar URL is a stored-XSS
    // sink for clients that link it).
    let remote = remote.as_deref().and_then(crate::urls::safe_remote_url);
    // With remote-media caching on, a locally cached copy wins; off,
    // the remote URL is served directly.
    if config.media.fetch_remote_media {
        local.or(remote).unwrap_or_default()
    } else {
        remote.or(local).unwrap_or_default()
    }
}

/// `profile_fields` → the public REST `fields` projection
/// (`{name, value(html), verified_at}`): internal `value_raw` is
/// stripped; rows from before `verified_at` get a null.
fn public_fields(profile_fields: &Value) -> Vec<Value> {
    profile_fields
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.get("name").cloned().unwrap_or(Value::Null),
                "value": entry.get("value").cloned().unwrap_or(Value::Null),
                "verified_at": entry.get("verified_at").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// `profile_fields` → the `source.fields` projection
/// (`{name, value: raw}`) — what the edit UI shows.
pub fn source_fields(profile_fields: &Value) -> Vec<Value> {
    profile_fields
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.get("name").cloned().unwrap_or(Value::Null),
                "value": entry
                    .get("value_raw")
                    .cloned()
                    .or_else(|| {
                        // Legacy entries without `value_raw`: echoing
                        // the rendered `value` back makes it editable,
                        // but a subsequent save would store the markup
                        // itself as the raw value. Recover the editable
                        // text instead — `rel="me"`/`href==text` anchors
                        // → the URL, other anchors → their label,
                        // non-anchor values stay as-is.
                        entry.get("value").and_then(Value::as_str).map(|v| {
                            json!(sole_anchor_raw(v).unwrap_or_else(|| v.to_string()))
                        })
                    })
                    .unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// Recover the editable raw value for a legacy field entry whose
/// `value` is a single `<a>` element: `rel="me"` markers and anchors
/// whose text equals their href map back to the URL itself; labelled
/// anchors map to their text. `None` for non-anchor or multi-element
/// values (the rendered HTML is returned unchanged instead).
pub(crate) fn sole_anchor_raw(html: &str) -> Option<String> {
    let frag = scraper::Html::parse_fragment(html);
    let elements = scraper::Selector::parse("*").ok()?;
    if frag.select(&elements).count() != 1 {
        return None;
    }
    let a = frag
        .select(&scraper::Selector::parse("a[href]").ok()?)
        .next()?;
    let href = a.value().attr("href")?.to_string();
    let text: String = a.text().collect();
    let rel_me = a
        .value()
        .attr("rel")
        .map(|r| r.split_whitespace().any(|w| w == "me"))
        .unwrap_or(false);
    if rel_me || text.trim() == href {
        Some(href)
    } else {
        Some(text.trim().to_string())
    }
}

/// Map an `accounts` row to a Mastodon Account entity. `base_url` is
/// the public federation base (media keys render to absolute URLs
/// against it). `source` (privacy etc.) is added by the caller for
/// own-account responses.
pub fn to_account(account: &AccountRow, base_url: &str, config: &crate::config::Config) -> Value {
    let acct = match &account.domain {
        Some(domain) => format!("{}@{domain}", account.username),
        None => account.username.clone(),
    };
    // Local bios are stored raw and rendered on read; remote rows keep
    // their stored HTML `summary`.
    let note = match (&account.domain, &account.bio) {
        (None, Some(raw)) => {
            pubby_sdk::render_bio_html(raw, crate::posts::render::hashtag_url(base_url)).html
        }
        (_, bio) => bio.clone().unwrap_or_default(),
    };
    let mut yonder = json!({
        "avatar_blurhash": account.avatar_blurhash,
        "header_blurhash": account.header_blurhash,
    });
    // The staff badge is a local-instance concept — remote rows share
    // the `role` column but the instance cannot certify their staff.
    if account.domain.is_none() && account.role != "user" {
        yonder["role"] = json!(account.role);
    }
    json!({
        "id": account.id.to_string(),
        "username": account.username,
        "acct": acct,
        "display_name": account.display_name.clone().unwrap_or_else(|| account.username.clone()),
        "note": note,
        // `url`/`uri` are remote-controlled on remote rows — emit them
        // only when they parse as http(s); `null` otherwise (a
        // `javascript:` profile URL is a stored-XSS sink).
        "url": crate::urls::safe_url_json(
            account.url.as_deref().unwrap_or(&account.actor_id),
        ),
        "uri": crate::urls::safe_url_json(&account.actor_id),
        "avatar": media_url(config, base_url, &account.avatar_path, &account.avatar_remote_url),
        "avatar_static": media_url(config, base_url, &account.avatar_path, &account.avatar_remote_url),
        "header": media_url(config, base_url, &account.banner_path, &account.banner_remote_url),
        "header_static": media_url(config, base_url, &account.banner_path, &account.banner_remote_url),
        "locked": account.locked,
        "bot": account.bot,
        "group": account.actor_type == "Group",
        "discoverable": account.discoverable,
        // Local accounts honor the search-engine opt-out; remote rows
        // carry no users.indexable and stay unmarked.
        "noindex": !account.indexable.unwrap_or(true),
        "created_at": account.created_at.to_rfc3339(),
        "last_status_at": Value::Null,
        "followers_count": account.followers_count,
        "following_count": account.following_count,
        "statuses_count": account.statuses_count,
        "fields": public_fields(&account.profile_fields),
        // CONTRACT: `moved` is a *placeholder* — `to_account` is
        // synchronous and cannot load the nested entity. Every caller
        // rendering an Account for a possibly-moved account MUST
        // overwrite this with `moves::moved_account_json` (see
        // `verify_credentials`); otherwise a moved account silently
        // renders `"moved": null` and clients won't redirect.
        "moved": Value::Null,
        "emojis": [],
        // Instance moderation flags surface on the public entity so
        // profiles can badge them: `limited` is Mastodon's silenced
        // flag; `suspended` is emitted on suspended accounts, which
        // still render (badge + grayed avatar) rather than 404.
        "limited": account.limited_at.is_some(),
        "suspended": account.suspended_at.is_some(),
        "yonder": yonder,
    })
}

/// The texts that can hold a `:code:` for one account — bio,
/// display name and each profile field's name/value. Deliberately
/// NOT the serialized `profile_fields` JSON: its `"name":`
/// punctuation would defeat [`EmojiMap::for_author_texts`]'s
/// short-circuit on every account.
pub(crate) fn emoji_texts(account: &AccountRow) -> Vec<&str> {
    let mut texts: Vec<&str> = vec![
        account.bio.as_deref().unwrap_or_default(),
        account.display_name.as_deref().unwrap_or_default(),
    ];
    if let Some(fields) = account.profile_fields.as_array() {
        for f in fields {
            for key in ["name", "value", "value_raw"] {
                if let Some(v) = f.get(key).and_then(Value::as_str) {
                    texts.push(v);
                }
            }
        }
    }
    texts
}

/// Batch-load the `yonder.group` metadata for a page of accounts.
/// Local groups expose their posting policy, owner and moderator ids;
/// remote groups only expose `is_local: false`. Missing local settings
/// (an inconsistent partial row) degrade to the same minimal shape.
async fn load_group_meta(
    db: &sqlx::PgPool,
    accounts: &[AccountRow],
) -> Result<std::collections::HashMap<i64, Value>> {
    use sqlx::Row;
    let ids: Vec<i64> = accounts
        .iter()
        .filter(|a| a.actor_type == "Group")
        .map(|a| a.id)
        .collect();
    let mut out = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    for account in accounts.iter().filter(|a| a.actor_type == "Group") {
        out.insert(account.id, json!({"is_local": account.domain.is_none()}));
    }
    let local_rows =
        sqlx::query("SELECT account_id, posting_policy, downvote_policy, rules FROM groups WHERE account_id = ANY($1)")
            .bind(&ids)
            .fetch_all(db)
            .await?;
    for row in &local_rows {
        let id: i64 = row.get("account_id");
        if let Some(meta) = out.get_mut(&id) {
            meta["posting_policy"] = row.get::<String, _>("posting_policy").into();
            meta["downvote_policy"] = row.get::<String, _>("downvote_policy").into();
            meta["rules"] = row
                .get::<Option<String>, _>("rules")
                .map(Into::into)
                .unwrap_or(Value::Null);
        }
    }
    // Raw bio for owner/moderator edit forms — the public `note` field is
    // rendered HTML and must not round-trip through a textarea. Only local
    // groups are editable through this instance, so remote groups do not
    // expose a second copy of their stored bio here.
    for account in accounts
        .iter()
        .filter(|a| a.actor_type == "Group" && a.domain.is_none())
    {
        if let Some(meta) = out.get_mut(&account.id) {
            meta["note"] = account.bio.clone().map(Into::into).unwrap_or(Value::Null);
        }
    }
    let moderator_rows = sqlx::query(
        "SELECT gm.group_account_id, gm.account_id, gm.role FROM group_moderators gm \
         JOIN accounts a ON a.id = gm.account_id \
         WHERE gm.group_account_id = ANY($1) AND a.deleted_at IS NULL \
           AND a.suspended_at IS NULL \
         ORDER BY gm.created_at, gm.account_id",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    let mut moderators: std::collections::HashMap<i64, Vec<String>> =
        std::collections::HashMap::new();
    for row in &moderator_rows {
        let group_id: i64 = row.get("group_account_id");
        let account_id: i64 = row.get("account_id");
        let role: String = row.get("role");
        if let Some(meta) = out.get_mut(&group_id) {
            if role == "owner" {
                meta["owner"] = json!(account_id.to_string());
            } else {
                moderators
                    .entry(group_id)
                    .or_default()
                    .push(account_id.to_string());
            }
        }
    }
    for (group_id, ids) in moderators {
        if let Some(meta) = out.get_mut(&group_id) {
            meta["moderators"] = json!(ids);
        }
    }
    Ok(out)
}

/// The full Account entity every API surface should emit:
/// `to_account` + the nested `moved` target + the epic-20 emoji
/// pass (`note`/`fields` `<img>` substitution and the `emojis`
/// array, domain-scoped). `to_account` alone leaves `:code:`
/// unrendered and `moved` unset — prefer this.
pub async fn account_entity(
    db: &sqlx::PgPool,
    config: &crate::config::Config,
    base_url: &str,
    account: &AccountRow,
) -> Result<Value> {
    Ok(
        account_entities(db, config, base_url, std::slice::from_ref(account))
            .await?
            .into_iter()
            .next()
            .expect("one entity per account"),
    )
}

/// `account_entity` for a page of accounts: the emoji map is loaded
/// once per distinct author domain (the common case is one local
/// map for the whole page) and only when some account's text could
/// hold a `:code:` — a 40-account list issues at most one
/// `custom_emojis` read instead of one per entity.
pub async fn account_entities(
    db: &sqlx::PgPool,
    config: &crate::config::Config,
    base_url: &str,
    accounts: &[AccountRow],
) -> Result<Vec<Value>> {
    use crate::emoji::render::{apply_account_with_map, has_shortcode_candidate, EmojiMap};
    let mut maps: std::collections::HashMap<Option<String>, EmojiMap> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(accounts.len());
    let group_meta = load_group_meta(db, accounts).await?;
    for account in accounts {
        let mut entity = to_account(account, base_url, config);
        entity["moved"] =
            crate::users::moves::moved_account_json(db, account, base_url, config).await;
        // A dangling `moved_to_account_id` (deleted or unresolvable
        // destination) serializes `moved: null` like Mastodon, but
        // flag it so a client can still show "moved to unavailable".
        if account.moved_to_account_id.is_some() && entity["moved"].is_null() {
            entity["yonder"]["moved_unavailable"] = json!(true);
        }
        if account.actor_type == "Group" {
            entity["yonder"]["group"] = group_meta
                .get(&account.id)
                .cloned()
                .unwrap_or_else(|| json!({"is_local": account.domain.is_none()}));
        }
        if emoji_texts(account)
            .iter()
            .any(|t| has_shortcode_candidate(t))
        {
            let key = account.domain.clone();
            if !maps.contains_key(&key) {
                maps.insert(
                    key.clone(),
                    EmojiMap::for_author(db, config, base_url, key.as_deref()).await?,
                );
            }
            apply_account_with_map(&mut entity, &maps[&key]);
        }
        out.push(entity);
    }
    Ok(out)
}
