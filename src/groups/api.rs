//! Group service layer.
//!
//! Creation is atomic across `accounts`, `groups` and
//! `group_moderators`; actor keys are provisioned inside the same
//! transaction so a key-generation failure cannot leave a keyless
//! group actor. Federation side effects publish outside the mutating
//! transaction where possible. `Delete` is the deliberate exception:
//! pubby must resolve the group actor to build the fan-out, so every
//! deletion path publishes while the pre-tombstone row is still
//! visible, immediately before its transaction commits. That ordering
//! accepts a known failure mode — a publish that succeeds and a commit
//! that fails tells remotes a group is gone while it survives locally
//! (the same tradeoff account deletion makes). Publishing inside the
//! open transaction also means pubby's resolution borrows a second
//! pooled connection while the caller holds its own. Under a fully
//! saturated pool that checkout cannot starve the caller — the worst
//! case is a bounded `acquire_timeout` error on the publish, never a
//! deadlock — so the extra checkout is accepted rather than
//! re-architected.

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, PgPool, Row};
use utoipa::ToSchema;

use crate::{
    activitypub::{actors, delivery, federation_base_url},
    auth::registration::validate_username,
    config::GroupCreationPolicy,
    http::AppState,
    users::account::{self, AccountRow},
    Error, Result,
};

/// Group creation payload.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateGroup {
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default = "default_true")]
    pub discoverable: bool,
    #[serde(default)]
    pub posting_policy: Option<String>,
    #[serde(default)]
    pub downvote_policy: Option<String>,
    #[serde(default)]
    pub rules: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Group patch payload. Empty strings clear nullable text fields.
#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema)]
pub struct PatchGroup {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub locked: Option<bool>,
    #[serde(default)]
    pub discoverable: Option<bool>,
    #[serde(default)]
    pub posting_policy: Option<String>,
    #[serde(default)]
    pub downvote_policy: Option<String>,
    #[serde(default)]
    pub rules: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub header: Option<String>,
}

/// Maximum length of the group `note` and `rules` free-text fields.
const MAX_LONG_TEXT: usize = 20000;

/// Maximum length of the group display name.
const MAX_DISPLAY_NAME: usize = 500;

/// Trim an optional free-text field: `None` stays `None`, an
/// empty/whitespace value collapses to `None`, and anything longer
/// than `max` characters is a validation error.
fn normalize_text(input: Option<&str>, max: usize, label: &str) -> Result<Option<String>> {
    let Some(value) = input else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max {
        return Err(Error::Validation(format!(
            "{label} exceeds {max} characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Validate a posting policy value. `rules` length is enforced by
/// [`normalize_text`] at every call site.
fn validate_posting_policy(value: &str) -> Result<()> {
    if !matches!(value, "anyone" | "members" | "moderators") {
        return Err(Error::Validation(
            "posting_policy must be anyone, members or moderators".into(),
        ));
    }
    Ok(())
}

/// Validate a downvote policy value.
fn validate_downvote_policy(value: &str) -> Result<()> {
    if !matches!(value, "all" | "local" | "subscribed" | "disabled") {
        return Err(Error::Validation(
            "downvote_policy must be all, local, subscribed or disabled".into(),
        ));
    }
    Ok(())
}

/// Load a live local group account.
pub async fn load_local_group(db: &PgPool, group_id: i64) -> Result<AccountRow> {
    let account = account::load(db, group_id)
        .await?
        .ok_or_else(|| Error::NotFound("group".into()))?;
    if account.actor_type != "Group" || account.domain.is_some() {
        return Err(Error::NotFound("group".into()));
    }
    Ok(account)
}

/// Mutable fields of a live group, read under its row lock.
struct LockedGroup {
    display_name: Option<String>,
    bio: Option<String>,
    locked: bool,
    discoverable: bool,
    avatar_path: Option<String>,
    avatar_blurhash: Option<String>,
    banner_path: Option<String>,
    header_blurhash: Option<String>,
}

/// Lock a live local group row for the rest of the caller's
/// transaction and return its mutable fields as they stand now. A
/// concurrent delete holds the same row, so a writer that waited for it
/// gets `NotFound` instead of writing onto a tombstone. Reading under
/// the lock (rather than from a snapshot taken earlier) is what keeps
/// unchanged fields from being written back stale.
async fn lock_live_group(conn: &mut PgConnection, group_id: i64) -> Result<LockedGroup> {
    let row = sqlx::query(
        "SELECT display_name, bio, locked, discoverable, avatar_path, avatar_blurhash, \
                banner_path, header_blurhash FROM accounts \
         WHERE id=$1 AND actor_type='Group' AND domain IS NULL AND deleted_at IS NULL \
         FOR UPDATE",
    )
    .bind(group_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::NotFound("group".into()))?;
    Ok(LockedGroup {
        display_name: row.get("display_name"),
        bio: row.get("bio"),
        locked: row.get("locked"),
        discoverable: row.get("discoverable"),
        avatar_path: row.get("avatar_path"),
        avatar_blurhash: row.get("avatar_blurhash"),
        banner_path: row.get("banner_path"),
        header_blurhash: row.get("header_blurhash"),
    })
}

/// The caller's membership role, read `FOR SHARE` inside the caller's
/// transaction. A concurrent demotion or removal must take the row
/// exclusively, so it cannot slip between this check and the write.
/// Callers take this before the group row lock, the same order the
/// owner-loss path uses (membership row, then group row).
async fn member_role_locked(
    conn: &mut PgConnection,
    group_id: i64,
    account_id: i64,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id=$1 AND account_id=$2 FOR SHARE",
    )
    .bind(group_id)
    .bind(account_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Lock every membership row of a group `FOR UPDATE` inside the
/// caller's transaction, in a deterministic order. Mutations that
/// delete membership rows (a tombstone, a moderator removal) must take
/// these locks *before* the group row lock: every path then acquires
/// locks in the same order — membership rows first, then the group
/// row — and a writer holding one of them `FOR SHARE` for its role
/// check only ever waits for the group row, never the other way round.
/// Taking them after the group row inverts that order and deadlocks
/// against such a writer (verified on Postgres 17, review W-10).
async fn lock_member_rows(conn: &mut PgConnection, group_id: i64) -> Result<()> {
    sqlx::query(
        "SELECT 1 FROM group_moderators WHERE group_account_id=$1 ORDER BY account_id FOR UPDATE",
    )
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Enforce the role read by [`member_role_locked`]: an owner always
/// passes; a moderator passes unless `owner_only` is set.
fn check_role(role: Option<&str>, owner_only: bool) -> Result<()> {
    match role {
        Some("owner") => Ok(()),
        Some(_) if !owner_only => Ok(()),
        _ if owner_only => Err(Error::Forbidden("group owner role required")),
        _ => Err(Error::Forbidden("group moderator role required")),
    }
}

/// Queue deletion of profile images that no longer belong to a live
/// group (replaced or tombstoned). Only local storage keys are removed;
/// remote URLs never reach this path.
pub async fn enqueue_image_deletes(
    dispatcher: &crate::jobs::Dispatcher,
    keys: impl IntoIterator<Item = String>,
) {
    for key in keys {
        if !key.starts_with("avatars/") && !key.starts_with("headers/") {
            continue;
        }
        if let Err(e) = dispatcher
            .enqueue_delayed(
                crate::jobs::JobKind::DeleteMediaObject,
                json!({ "key": key }),
                crate::users::profile::STALE_PROFILE_IMAGE_GRACE,
            )
            .await
        {
            tracing::warn!(key = %key, error = %e, "stale group image delete enqueue failed");
        }
    }
}

/// The caller's moderator role in the group (`owner`/`moderator`).
pub async fn role_of(db: &PgPool, group_id: i64, account_id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT role FROM group_moderators WHERE group_account_id = $1 AND account_id = $2",
    )
    .bind(group_id)
    .bind(account_id)
    .fetch_optional(db)
    .await?)
}

/// Owner or moderator required.
pub async fn require_moderator(db: &PgPool, group_id: i64, account_id: i64) -> Result<String> {
    role_of(db, group_id, account_id)
        .await?
        .ok_or(Error::Forbidden("group moderator role required"))
}

/// Owner required.
pub async fn require_owner(db: &PgPool, group_id: i64, account_id: i64) -> Result<()> {
    match role_of(db, group_id, account_id).await?.as_deref() {
        Some("owner") => Ok(()),
        _ => Err(Error::Forbidden("group owner role required")),
    }
}

/// Create a local group with the caller's role considered explicitly.
/// Split from [`create_inner`] so the route can pass the authenticated role
/// without hiding the admin policy gate in extractor state.
pub async fn create_with_role(
    state: &AppState,
    creator_account_id: i64,
    creator_role: &str,
    input: CreateGroup,
) -> Result<i64> {
    let config = state.config();
    if !config.groups.enabled {
        return Err(Error::Forbidden("group creation is disabled"));
    }
    if matches!(config.groups.creation, GroupCreationPolicy::Disabled) {
        return Err(Error::Forbidden("group creation is disabled"));
    }
    if matches!(config.groups.creation, GroupCreationPolicy::Admin) && creator_role != "admin" {
        return Err(Error::Forbidden("group creation is restricted to admins"));
    }
    create_inner(state, creator_account_id, input).await
}

async fn create_inner(
    state: &AppState,
    creator_account_id: i64,
    input: CreateGroup,
) -> Result<i64> {
    let config = state.config();
    let username = input.username.trim().to_lowercase();
    validate_username(&config, &username)?;
    let display_name = normalize_text(
        input.display_name.as_deref(),
        MAX_DISPLAY_NAME,
        "display name",
    )?;
    let note = normalize_text(input.note.as_deref(), MAX_LONG_TEXT, "note")?;
    let rules = normalize_text(input.rules.as_deref(), MAX_LONG_TEXT, "rules")?;
    let posting_policy = input
        .posting_policy
        .as_deref()
        .unwrap_or(&config.groups.default_posting_policy);
    let downvote_policy = input.downvote_policy.as_deref().unwrap_or("all");
    validate_posting_policy(posting_policy)?;
    validate_downvote_policy(downvote_policy)?;

    let base_url = federation_base_url(&config);
    let actor_id = actors::actor_id(&base_url, &username);
    let mut tx = state.db.begin().await?;
    // Serialize creation per owner inside the transaction. This is both
    // the ownership-cap mutex and the owner-loss mutex: a group must
    // never appear after the owner's deletion/suspension transaction
    // has already scanned their owned groups.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("group-create:{creator_account_id}"))
        .execute(&mut *tx)
        .await?;
    // Once owner loss has committed, a creation that was waiting on the
    // lock must not mint a group for an owner who is now inactive.
    let creator_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND domain IS NULL \
           AND suspended_at IS NULL AND deleted_at IS NULL)",
    )
    .bind(creator_account_id)
    .fetch_one(&mut *tx)
    .await?;
    if !creator_active {
        return Err(Error::Forbidden(
            "group creation requires an active account",
        ));
    }
    if config.groups.max_local_groups > 0 {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM group_moderators gm \
             JOIN accounts a ON a.id = gm.group_account_id \
             WHERE gm.account_id = $1 AND gm.role = 'owner' AND a.deleted_at IS NULL",
        )
        .bind(creator_account_id)
        .fetch_one(&mut *tx)
        .await?;
        if count >= i64::from(config.groups.max_local_groups) {
            return Err(Error::Validation("group ownership limit reached".into()));
        }
    }
    // Friendly pre-check with the kind-aware message (plan §4.4 — one
    // namespace per host): a name held by a user account reads "in use
    // by an account", not a bare "taken". The insert below is still the
    // uniqueness race arbiter.
    let holder_kind: Option<String> = sqlx::query_scalar(
        "SELECT actor_type FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL ORDER BY id LIMIT 1",
    )
    .bind(&username)
    .fetch_optional(&mut *tx)
    .await?;
    if holder_kind.is_some() {
        return Err(Error::Conflict(
            crate::auth::registration::username_taken_message_for_kind(holder_kind.as_deref()),
        ));
    }
    // The insert itself is the uniqueness race arbiter; translating
    // the database error keeps two simultaneous creates from producing
    // a keyless partial group.
    let group_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id, actor_type, bot, locked, discoverable, \
                display_name, bio, default_visibility) \
         VALUES (NULL, $1, $2, 'Group', false, $3, $4, $5, $6, 'public') RETURNING id",
    )
    .bind(&username)
    .bind(&actor_id)
    .bind(input.locked)
    .bind(input.discoverable)
    .bind(&display_name)
    .bind(&note)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            Error::Conflict("username is already taken".into())
        }
        other => Error::Database(other),
    })?;
    actors::provision_local_conn(&mut tx, &base_url, group_id, &username).await?;
    sqlx::query(
        "INSERT INTO groups (account_id, posting_policy, downvote_policy, rules) \
         VALUES ($1,$2,$3,$4)",
    )
    .bind(group_id)
    .bind(posting_policy)
    .bind(downvote_policy)
    .bind(&rules)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO group_moderators (group_account_id, account_id, role) \
         VALUES ($1,$2,'owner')",
    )
    .bind(group_id)
    .bind(creator_account_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    crate::search::index::enqueue_index(&state.dispatcher, &config, "account", group_id).await;
    Ok(group_id)
}

/// Patch a group. Visible-profile changes publish an actor `Update`.
pub async fn update(
    state: &AppState,
    group_id: i64,
    caller_account_id: i64,
    patch: PatchGroup,
    avatar: Option<Option<crate::media::StoredImage>>,
    header: Option<Option<crate::media::StoredImage>>,
) -> Result<()> {
    let group = load_local_group(&state.db, group_id).await?;
    // Profile imagery is ownership-level branding; text/settings edits
    // are shared with moderators. The role is read under the same
    // locks as the write, so a concurrent demotion cannot slip past it.
    let owner_only = avatar.is_some() || header.is_some();
    let mut tx = state.db.begin().await?;
    check_role(
        member_role_locked(&mut tx, group_id, caller_account_id)
            .await?
            .as_deref(),
        owner_only,
    )?;
    let current = lock_live_group(&mut tx, group_id).await?;

    let display_name = normalize_text(
        patch.display_name.as_deref(),
        MAX_DISPLAY_NAME,
        "display name",
    )?;
    let note = normalize_text(patch.note.as_deref(), MAX_LONG_TEXT, "note")?;
    let rules = normalize_text(patch.rules.as_deref(), MAX_LONG_TEXT, "rules")?;
    if let Some(posting) = patch.posting_policy.as_deref() {
        validate_posting_policy(posting)?;
    }
    if let Some(downvote) = patch.downvote_policy.as_deref() {
        validate_downvote_policy(downvote)?;
    }

    let old_avatar = current.avatar_path.clone();
    let old_header = current.banner_path.clone();
    let avatar_path = avatar
        .as_ref()
        .map(|op| op.as_ref().map(|s| s.key.clone()))
        .unwrap_or(old_avatar.clone());
    let avatar_blurhash = avatar
        .as_ref()
        .map(|op| op.as_ref().map(|s| s.blurhash.clone()))
        .unwrap_or(current.avatar_blurhash);
    let header_path = header
        .as_ref()
        .map(|op| op.as_ref().map(|s| s.key.clone()))
        .unwrap_or(old_header.clone());
    let header_blurhash = header
        .as_ref()
        .map(|op| op.as_ref().map(|s| s.blurhash.clone()))
        .unwrap_or(current.header_blurhash);

    // An explicit empty string clears the stored value (the API doc
    // promises this), so presence in the patch — not the normalized
    // `Some` — decides between "keep" and "clear", like the `rules`
    // CASE below does.
    let display_name = if patch.display_name.is_some() {
        display_name
    } else {
        current.display_name
    };
    let note = if patch.note.is_some() {
        note
    } else {
        current.bio
    };
    let locked = patch.locked.unwrap_or(current.locked);
    let discoverable = patch.discoverable.unwrap_or(current.discoverable);

    sqlx::query(
        "UPDATE accounts SET display_name=$2, bio=$3, locked=$4, discoverable=$5, \
                avatar_path=$6, avatar_blurhash=$7, banner_path=$8, header_blurhash=$9, \
                updated_at=now() WHERE id=$1",
    )
    .bind(group_id)
    .bind(&display_name)
    .bind(&note)
    .bind(locked)
    .bind(discoverable)
    .bind(&avatar_path)
    .bind(&avatar_blurhash)
    .bind(&header_path)
    .bind(&header_blurhash)
    .execute(&mut *tx)
    .await?;
    if patch.posting_policy.is_some() || patch.downvote_policy.is_some() || patch.rules.is_some() {
        sqlx::query(
            "UPDATE groups SET \
                    posting_policy=CASE WHEN $2 THEN $3 ELSE posting_policy END, \
                    downvote_policy=CASE WHEN $4 THEN $5 ELSE downvote_policy END, \
                    rules=CASE WHEN $6 THEN $7 ELSE rules END, \
                    updated_at=now() WHERE account_id=$1",
        )
        .bind(group_id)
        .bind(patch.posting_policy.is_some())
        .bind(patch.posting_policy.as_deref())
        .bind(patch.downvote_policy.is_some())
        .bind(patch.downvote_policy.as_deref())
        .bind(patch.rules.is_some())
        .bind(rules.as_deref())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let mut replaced = Vec::new();
    for (old, new) in [(old_avatar, &avatar_path), (old_header, &header_path)] {
        replaced.extend(old.filter(|old| new.as_deref() != Some(old.as_str())));
    }
    enqueue_image_deletes(&state.dispatcher, replaced).await;

    if let Some(ap) = &state.ap {
        if let Err(e) = delivery::publish_actor_update(ap, &group.username).await {
            tracing::error!(error = %e, group_id, "group actor Update publish failed");
        }
    }
    crate::search::index::enqueue_index(&state.dispatcher, &state.config(), "account", group_id)
        .await;
    Ok(())
}

/// Tombstone a group's own boost rows inside the caller's transaction.
async fn tombstone_group_boosts(conn: &mut PgConnection, group_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE statuses SET tombstone = true, updated_at = now() \
         WHERE account_id = $1 AND reblog_of_id IS NOT NULL AND NOT tombstone",
    )
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Tombstone a group inside the caller's transaction: its own boost
/// rows, the account row (username stays reserved) and the settings/
/// moderator rows. Shared by direct deletion and owner-loss.
async fn tombstone_group_row(conn: &mut PgConnection, group_id: i64) -> Result<()> {
    tombstone_group_boosts(conn, group_id).await?;
    sqlx::query(
        "UPDATE accounts SET deleted_at=now(), display_name=NULL, bio=NULL, \
                profile_fields='[]'::jsonb, avatar_path=NULL, banner_path=NULL, \
                avatar_blurhash=NULL, header_blurhash=NULL, locked=false, \
                discoverable=false, directory_opt_in=false, \
                private_key_pem=NULL, ed25519_private_key_pem=NULL, updated_at=now() \
         WHERE id=$1",
    )
    .bind(group_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM groups WHERE account_id=$1")
        .bind(group_id)
        .execute(&mut *conn)
        .await?;
    // The account is only soft-deleted, so the foreign-key cascade
    // never fires; remove the role rows explicitly.
    sqlx::query("DELETE FROM group_moderators WHERE group_account_id=$1")
        .bind(group_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Publish a group `Delete` activity. Best-effort: caller-side
/// logging mirrors account deletion — the tombstone must not be
/// rolled back by a federation outage. The caller must invoke this
/// while the group's pre-tombstone row is still visible — pubby
/// cannot resolve a deleted actor to build the fan-out. Callers
/// without an `AppState` (the deletion purge job) pass the AP
/// context directly; `None` is a silent no-op (federation disabled).
pub async fn publish_delete_ap(
    ap: Option<&crate::activitypub::ApContext>,
    username: &str,
    actor_id: &str,
    group_id: i64,
) {
    let Some(ap) = ap else { return };
    let activity = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{actor_id}#delete"),
        "type": "Delete",
        "actor": actor_id,
        "object": {"id": actor_id, "type": "Group"},
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [format!("{actor_id}/followers")],
    });
    if let Err(e) = delivery::publish(ap, username, &activity).await {
        tracing::error!(error = %e, group_id, "Delete(Group) publish failed");
    }
}

/// Delete a local group: tombstone the account and its boost rows,
/// remove the group settings/moderator rows, and publish `Delete`.
/// The publish runs inside the transaction, immediately before commit,
/// while the pre-tombstone row is still visible to pubby's resolver
/// (see the module header for the accepted failure mode). The
/// username remains reserved on the tombstoned account row.
pub async fn delete_group(
    state: &AppState,
    group_id: i64,
    caller_account_id: i64,
    caller_role: &str,
) -> Result<()> {
    let group = load_local_group(&state.db, group_id).await?;
    let mut tx = state.db.begin().await?;
    // The tombstone deletes every membership row; lock them before the
    // role check and the group row so the acquisition order never
    // inverts, and so the caller's own row is never upgraded from
    // `FOR SHARE` (see `lock_member_rows`).
    lock_member_rows(&mut tx, group_id).await?;
    if caller_role != "admin" {
        check_role(
            member_role_locked(&mut tx, group_id, caller_account_id)
                .await?
                .as_deref(),
            true,
        )?;
    }
    let current = lock_live_group(&mut tx, group_id).await?;
    tombstone_group_row(&mut tx, group_id).await?;
    publish_delete_ap(
        state.ap.as_ref(),
        &group.username,
        &group.actor_id,
        group.id,
    )
    .await;
    tx.commit().await?;
    enqueue_image_deletes(
        &state.dispatcher,
        [current.avatar_path, current.banner_path]
            .into_iter()
            .flatten(),
    )
    .await;
    if let Some(ap) = &state.ap {
        actors::invalidate_handlers(&ap.handlers, Some(&group.username));
    }
    crate::search::index::enqueue_remove(&state.dispatcher, &state.config(), "account", group_id)
        .await;
    Ok(())
}

/// Publish a moderator `Add`/`Remove` activity from the group.
pub async fn publish_membership_activity(
    state: &AppState,
    group: &AccountRow,
    verb: &str,
    target_actor_id: &str,
) {
    let Some(ap) = &state.ap else { return };
    let collection = format!("{}/collections/moderators", group.actor_id);
    let activity = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{}/activities/{}", group.actor_id, uuid::Uuid::new_v4()),
        "type": verb,
        "actor": group.actor_id,
        "object": target_actor_id,
        "target": collection,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "cc": [format!("{}/followers", group.actor_id)],
    });
    if let Err(e) = delivery::publish(ap, &group.username, &activity).await {
        tracing::error!(error = %e, group_id = group.id, verb, "group membership activity publish failed");
    }
}

/// Timeout for the synchronous actor probe validating a remote
/// moderator candidate — interactive budget in the same order as
/// search resolution, so an unreachable host cannot hold the settings
/// form open.
const MODERATOR_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);

/// Resolve a free-text moderator query — an acct (`user`,
/// `@user@domain`) or an actor URL — to an account id, fetching
/// remote actors when the interactive-resolution gates hold
/// (`search.remote_fetch` + federation up; the caller is always
/// authenticated here). Rows already in the database resolve without
/// network or gates. A URL that resolves to a status rather than an
/// account is a miss.
pub async fn resolve_moderator_candidate(state: &AppState, query: &str) -> Result<i64> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::Validation("moderator query is required".into()));
    }
    let fetch_remote = state.config().search.remote_fetch && state.ap.is_some();
    if query.starts_with("https://") || query.starts_with("http://") {
        return match crate::search::resolve::lookup_url(state, query, fetch_remote).await? {
            Some(crate::search::resolve::ResolvedHit::Account(id)) => Ok(id),
            _ => Err(Error::NotFound("account".into())),
        };
    }
    // `!group@domain` names a community — never a moderator.
    if query.starts_with('!') {
        return Err(Error::Validation("invalid acct".into()));
    }
    // `user@<our-domain>` normalizes to the bare local handle exactly
    // like `GET /accounts/lookup` — local rows carry `domain IS NULL`.
    let body = query.strip_prefix('@').unwrap_or(query);
    let normalized = match body.rsplit_once('@') {
        Some((user, d)) if d.eq_ignore_ascii_case(&state.config().instance.domain) => {
            user.to_string()
        }
        _ => query.to_string(),
    };
    let (username, domain) = crate::search::params::parse_acct(&normalized)?;
    let known: Option<i64> = match &domain {
        None => {
            sqlx::query_scalar(
                "SELECT id FROM accounts                  WHERE lower(username) = lower($1) AND domain IS NULL AND deleted_at IS NULL",
            )
            .bind(&username)
            .fetch_optional(&state.db)
            .await?
        }
        Some(d) => {
            sqlx::query_scalar(
                "SELECT id FROM accounts                  WHERE lower(username) = lower($1) AND lower(domain) = lower($2)                    AND deleted_at IS NULL",
            )
            .bind(&username)
            .bind(d)
            .fetch_optional(&state.db)
            .await?
        }
    };
    if let Some(id) = known {
        return Ok(id);
    }
    let Some(domain) = domain else {
        return Err(Error::NotFound("account".into()));
    };
    if !fetch_remote {
        return Err(Error::NotFound("account".into()));
    }
    // `prefer_group=false`: a user/community collision on the remote
    // host must pick the person — communities cannot moderate.
    match crate::search::resolve::lookup_fqn(state, &username, &domain, false).await? {
        Some(id) => Ok(id),
        None => Err(Error::NotFound("account".into())),
    }
}

/// Validate a moderator candidate and return the account id the
/// membership must bind — the input everywhere except a probe that
/// discovers the actor's canonical id differs from the stub's: the
/// enriched row is the correct membership target then. Local and
/// remote accounts must be live `Person` rows. A remote row whose
/// stored actor document carries no type evidence yet (a bare stub
/// minted by the resolution path moments ago) is probed
/// synchronously under [`MODERATOR_PROBE_BUDGET`]: the document must
/// claim a same-origin `Person` actor, and the upsert enriches the
/// row in the same step. Network in this pre-transaction phase keeps
/// the mutating transaction itself free of remote I/O.
async fn validate_moderator_candidate(state: &AppState, account_id: i64) -> Result<i64> {
    let row = sqlx::query(
        "SELECT actor_id, domain, actor_type, actor_data, suspended_at, deleted_at          FROM accounts WHERE id=$1",
    )
    .bind(account_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| Error::NotFound("account".into()))?;
    if row
        .get::<Option<chrono::DateTime<chrono::Utc>>, _>("suspended_at")
        .is_some()
        || row
            .get::<Option<chrono::DateTime<chrono::Utc>>, _>("deleted_at")
            .is_some()
    {
        return Err(Error::NotFound("account".into()));
    }
    let actor_id: String = row.get("actor_id");
    let domain: Option<String> = row.get("domain");
    let actor_type: String = row.get("actor_type");
    if domain.is_none() {
        if actor_type != "Person" {
            return Err(Error::Validation(
                "only person accounts can moderate a group".into(),
            ));
        }
        return Ok(account_id);
    }
    let actor_data: serde_json::Value = row.get("actor_data");
    if let Some(kind) = crate::activitypub::storage::actor_type_from_document(&actor_data) {
        if kind != "Person" {
            return Err(Error::Validation(
                "only person accounts can moderate a group".into(),
            ));
        }
        return Ok(account_id);
    }
    // Unproven stub — confirm the actor document synchronously rather
    // than trusting the schema-default `Person` column.
    let Some(ap) = &state.ap else {
        return Err(Error::Validation(
            "the remote account cannot be verified while federation is disabled".into(),
        ));
    };
    use crate::activitypub::lookup::RemoteFetch;
    match crate::activitypub::lookup::fetch_remote_object_detailed_bounded(
        ap,
        &actor_id,
        MODERATOR_PROBE_BUDGET,
    )
    .await?
    {
        RemoteFetch::Doc(fetched) => {
            let claimed_id = fetched
                .doc
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&actor_id);
            let same_origin = crate::search::resolve::same_origin(claimed_id, &fetched.url)
                || crate::search::resolve::same_origin(claimed_id, &actor_id);
            let kind = crate::activitypub::storage::actor_type_from_document(&fetched.doc);
            if !same_origin || kind != Some("Person") {
                return Err(Error::Validation(
                    "only person accounts can moderate a group".into(),
                ));
            }
            // Bind the enriched row when the canonical id differs from
            // the stub's — otherwise the membership would key on a row
            // that never receives the actor document.
            let upserted = crate::activitypub::storage::upsert_remote_actor_row(
                &state.db,
                &state.config(),
                claimed_id,
                &fetched.doc,
                &state.dispatcher,
            )
            .await?
            .unwrap_or(account_id);
            Ok(upserted)
        }
        RemoteFetch::Deleted { .. } | RemoteFetch::Gone => Err(Error::NotFound("account".into())),
        RemoteFetch::RateLimited | RemoteFetch::Failed => Err(Error::Validation(
            "the remote account could not be verified right now; try again later".into(),
        )),
    }
}

/// Add a person as moderator; owner-only. Local and remote accounts
/// are both eligible — a remote moderator cannot use this instance's
/// API, so the role is federation-visible (the moderators collection,
/// the posting-policy bypass when their posts arrive federated)
/// rather than locally actionable. No-op when already present. The
/// owner row can never be downgraded through this path.
pub async fn add_moderator(
    state: &AppState,
    group_id: i64,
    caller_account_id: i64,
    target_account_id: i64,
) -> Result<bool> {
    let group = load_local_group(&state.db, group_id).await?;
    // Cheap owner pre-check before any network I/O: the probe below
    // fetches a remote document, and unauthorized callers must not be
    // able to trigger that. The authoritative role check re-runs under
    // row locks inside the transaction.
    check_role(
        role_of(&state.db, group_id, caller_account_id)
            .await?
            .as_deref(),
        true,
    )?;
    // Validate — and probe unproven remote stubs — before the
    // transaction opens: the probe is bounded network I/O that must
    // not hold a database connection or row locks.
    let target_account_id = validate_moderator_candidate(state, target_account_id).await?;
    let mut tx = state.db.begin().await?;
    // Serialize the count+insert per group: two concurrent additions
    // otherwise read the same pre-insert count and can exceed the cap.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("group-moderators:{group_id}"))
        .execute(&mut *tx)
        .await?;
    check_role(
        member_role_locked(&mut tx, group_id, caller_account_id)
            .await?
            .as_deref(),
        true,
    )?;
    lock_live_group(&mut tx, group_id).await?;
    // The target check takes no row lock, so a suspension that commits
    // between it and the insert can leave an inert membership row for a
    // suspended account. Every view and the cap count filter suspended
    // accounts, and unsuspend restores the row (review N39).
    let target_actor_id: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE id=$1 AND actor_type='Person' \
           AND suspended_at IS NULL AND deleted_at IS NULL",
    )
    .bind(target_account_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::NotFound("account".into()))?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM group_moderators gm \
         JOIN accounts a ON a.id = gm.account_id \
         WHERE gm.group_account_id=$1 AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
    )
    .bind(group_id)
    .fetch_one(&mut *tx)
    .await?;
    if count >= i64::from(state.config().groups.max_moderators) {
        return Err(Error::Validation("group moderator limit reached".into()));
    }
    let inserted = sqlx::query(
        "INSERT INTO group_moderators (group_account_id, account_id, role) VALUES ($1,$2,'moderator') \
         ON CONFLICT DO NOTHING",
    )
    .bind(group_id)
    .bind(target_account_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    if inserted {
        publish_membership_activity(state, &group, "Add", &target_actor_id).await;
    }
    Ok(inserted)
}

/// Remove a moderator; owner-only. The owner cannot remove themselves.
pub async fn remove_moderator(
    state: &AppState,
    group_id: i64,
    caller_account_id: i64,
    target_account_id: i64,
) -> Result<()> {
    let group = load_local_group(&state.db, group_id).await?;
    let mut tx = state.db.begin().await?;
    // The removal deletes a membership row; lock the rows before the
    // role check and the group row so the acquisition order never
    // inverts (see `lock_member_rows`).
    lock_member_rows(&mut tx, group_id).await?;
    check_role(
        member_role_locked(&mut tx, group_id, caller_account_id)
            .await?
            .as_deref(),
        true,
    )?;
    lock_live_group(&mut tx, group_id).await?;
    if caller_account_id == target_account_id {
        return Err(Error::Validation(
            "the group owner cannot remove themselves".into(),
        ));
    }
    let target_actor: Option<String> =
        sqlx::query_scalar("SELECT actor_id FROM accounts WHERE id=$1")
            .bind(target_account_id)
            .fetch_optional(&mut *tx)
            .await?;
    let removed = sqlx::query(
        "DELETE FROM group_moderators WHERE group_account_id=$1 AND account_id=$2 AND role='moderator'",
    )
    .bind(group_id)
    .bind(target_account_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if !removed {
        return Err(Error::NotFound("moderator".into()));
    }
    tx.commit().await?;
    if let Some(actor_id) = target_actor {
        publish_membership_activity(state, &group, "Remove", &actor_id).await;
    }
    Ok(())
}

/// Transfer ownership to a local account; the previous owner is
/// demoted to plain moderator (their row stays — a transfer is not a
/// removal). The admin escape hatch for a group whose owner is remote
/// or otherwise not locally actionable: the target must be a live
/// *local* `Person`, because ownership that cannot use this
/// instance's API is exactly the state this path exists to fix. When
/// the target is not yet a moderator their insert counts against the
/// cap, exactly like an owner-driven addition. No-op (`Ok(false)`)
/// when the target already owns the group. Publishes a membership
/// `Add` only when the target newly joins the collection — a
/// promotion changes ordering, not membership.
pub async fn transfer_ownership(
    state: &AppState,
    group_id: i64,
    actor_account_id: i64,
    target_account_id: i64,
) -> Result<bool> {
    let group = load_local_group(&state.db, group_id).await?;
    let target_actor_id: String = sqlx::query_scalar(
        "SELECT actor_id FROM accounts WHERE id=$1 AND domain IS NULL AND actor_type='Person' \
           AND suspended_at IS NULL AND deleted_at IS NULL",
    )
    .bind(target_account_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        Error::Validation("ownership can only transfer to a live local person".into())
    })?;
    let mut tx = state.db.begin().await?;
    // Serialize against concurrent membership mutations in the same
    // order every other membership-deleting path uses.
    lock_member_rows(&mut tx, group_id).await?;
    lock_live_group(&mut tx, group_id).await?;
    let current_owner: Option<i64> = sqlx::query_scalar(
        "SELECT account_id FROM group_moderators WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await?;
    if current_owner == Some(target_account_id) {
        return Ok(false);
    }
    let target_is_member: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_moderators WHERE group_account_id=$1 AND account_id=$2)",
    )
    .bind(group_id)
    .bind(target_account_id)
    .fetch_one(&mut *tx)
    .await?;
    if !target_is_member {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM group_moderators gm \
             JOIN accounts a ON a.id = gm.account_id \
             WHERE gm.group_account_id=$1 AND a.deleted_at IS NULL AND a.suspended_at IS NULL",
        )
        .bind(group_id)
        .fetch_one(&mut *tx)
        .await?;
        if count >= i64::from(state.config().groups.max_moderators) {
            return Err(Error::Validation("group moderator limit reached".into()));
        }
    }
    // Demote before promoting: the unique owner index admits exactly
    // one owner row per group, and the ordering keeps the group
    // owned at every instant inside the transaction.
    sqlx::query(
        "UPDATE group_moderators SET role='moderator' WHERE group_account_id=$1 AND role='owner'",
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await?;
    if target_is_member {
        sqlx::query(
            "UPDATE group_moderators SET role='owner' WHERE group_account_id=$1 AND account_id=$2",
        )
        .bind(group_id)
        .bind(target_account_id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO group_moderators (group_account_id, account_id, role) VALUES ($1,$2,'owner')",
        )
        .bind(group_id)
        .bind(target_account_id)
        .execute(&mut *tx)
        .await?;
    }
    crate::moderation::audit::record(
        &mut *tx,
        Some(actor_account_id),
        "group.transfer_ownership",
        "account",
        Some(group_id),
        json!({
            "target_account_id": target_account_id,
            "previous_owner_account_id": current_owner,
        }),
    )
    .await?;
    tx.commit().await?;
    if !target_is_member {
        publish_membership_activity(state, &group, "Add", &target_actor_id).await;
    }
    Ok(true)
}

/// A group tombstoned because its owner had no active successor. The
/// caller must publish its `Delete` before committing the owner-loss
/// transaction: after commit pubby can no longer resolve the actor.
/// Its `image_keys` are queued for deletion once that transaction has
/// committed (see [`enqueue_image_deletes`]).
#[derive(Debug, Clone)]
pub struct OrphanedGroup {
    pub id: i64,
    pub username: String,
    pub actor_id: String,
    pub image_keys: Vec<String>,
}

/// Reassign or delete every group owned by `owner_account_id` inside
/// an existing transaction. Used before the owner is purged
/// (deletion) or suspended (moderation): the oldest remaining active
/// local moderator becomes owner, falling back to the oldest active
/// remote moderator when no local one remains — a remote owner cannot
/// use this instance's API, so the group's settings freeze, but the
/// forum keeps federating and the handoff stays reversible where a
/// tombstone is not.
///
/// `tombstone_orphans` controls groups with no successor. The purge
/// passes `true`: the deletion is final, so an owner-less group is
/// tombstoned and returned for the caller to publish its `Delete`
/// before commit. Suspension passes `false`: suspension is
/// reversible, and a tombstone plus federated `Delete` is not, so the
/// group stays live and the owner row is kept in place. Moderator
/// views and the cap count filter suspended accounts, so the group
/// reads as owner-less while the suspension lasts — but `unsuspend`
/// restores control automatically, the same model the non-owner
/// moderator rows use. (When a successor exists the owner row is
/// deleted for good: reassigning back on unsuspend would surprise the
/// successor.)
pub async fn reassign_owned_groups_conn(
    conn: &mut PgConnection,
    owner_account_id: i64,
    tombstone_orphans: bool,
) -> Result<Vec<OrphanedGroup>> {
    // Group creation takes the same per-owner key. This ordering closes
    // the race in which a create commits after the scan below and leaves
    // a new group owned by the suspended/deleted account.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("group-create:{owner_account_id}"))
        .execute(&mut *conn)
        .await?;
    let groups = sqlx::query(
        "SELECT gm.group_account_id, a.username, a.actor_id \
         FROM group_moderators gm JOIN accounts a ON a.id = gm.group_account_id \
         WHERE gm.account_id=$1 AND gm.role='owner'",
    )
    .bind(owner_account_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut orphaned = Vec::new();
    for row in groups {
        let group_id: i64 = row.get("group_account_id");
        // Lock the group's membership rows before reading the successor
        // or deleting the owner's row, in the same `account_id` order the
        // delete and removal paths use. Otherwise the owner-then-successor
        // order here can close a cycle with an admin delete (review W-12).
        lock_member_rows(conn, group_id).await?;
        // Local moderators inherit before remote ones: a remote owner
        // cannot use this instance's API, so their ownership freezes
        // settings, imagery and moderator management (the forum itself
        // keeps federating). Remote successors still beat orphaning —
        // a frozen group is reversible, a tombstone is not.
        let successor: Option<i64> = sqlx::query_scalar(
            "SELECT gm.account_id FROM group_moderators gm \
             JOIN accounts a ON a.id = gm.account_id \
             WHERE gm.group_account_id=$1 AND gm.role='moderator' \
               AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
             ORDER BY a.domain IS NOT NULL, gm.created_at, gm.account_id LIMIT 1",
        )
        .bind(group_id)
        .fetch_optional(&mut *conn)
        .await?;
        if successor.is_some() || tombstone_orphans {
            // The old owner's row goes only when ownership actually
            // moves (a successor is promoted) or the group dies with
            // its owner (final purge). A reversible suspension with no
            // successor keeps the row so `unsuspend` restores control.
            sqlx::query("DELETE FROM group_moderators WHERE group_account_id=$1 AND account_id=$2")
                .bind(group_id)
                .bind(owner_account_id)
                .execute(&mut *conn)
                .await?;
        }
        if let Some(successor) = successor {
            sqlx::query(
                "UPDATE group_moderators SET role='owner' \
                 WHERE group_account_id=$1 AND account_id=$2",
            )
            .bind(group_id)
            .bind(successor)
            .execute(&mut *conn)
            .await?;
        } else if tombstone_orphans {
            // Read the keys under the row lock the tombstone is about to
            // take, so an upload that committed a moment ago is not missed.
            let (avatar_path, banner_path): (Option<String>, Option<String>) = sqlx::query_as(
                "SELECT avatar_path, banner_path FROM accounts WHERE id=$1 FOR UPDATE",
            )
            .bind(group_id)
            .fetch_one(&mut *conn)
            .await?;
            orphaned.push(OrphanedGroup {
                id: group_id,
                username: row.get("username"),
                actor_id: row.get("actor_id"),
                image_keys: [avatar_path, banner_path].into_iter().flatten().collect(),
            });
            tombstone_group_row(conn, group_id).await?;
        }
    }
    Ok(orphaned)
}

/// Group moderator actor ids, owner first, for API/collection output.
/// Only live moderators (not deleted or suspended) are returned — the
/// same predicate the AP collection and the cap count use, so the
/// views cannot disagree.
pub async fn moderator_ids(db: &PgPool, group_id: i64) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT gm.account_id FROM group_moderators gm \
         JOIN accounts a ON a.id = gm.account_id \
         WHERE gm.group_account_id=$1 AND a.deleted_at IS NULL AND a.suspended_at IS NULL \
         ORDER BY gm.role <> 'owner', gm.created_at, gm.account_id",
    )
    .bind(group_id)
    .fetch_all(db)
    .await?)
}

/// Group posting policy (`anyone` fallback for a corrupt partial row).
pub async fn posting_policy(db: &PgPool, group_id: i64) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT posting_policy FROM groups WHERE account_id=$1")
            .bind(group_id)
            .fetch_optional(db)
            .await?
            .unwrap_or_else(|| "anyone".to_string()),
    )
}
