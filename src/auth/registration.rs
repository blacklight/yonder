//! Registration: username validation, registration-mode policy, and the
//! account → user → ActivityPub-actor transaction.

use serde::Deserialize;

use crate::{
    activitypub::{self, actors::provision_local_conn},
    auth::{
        password::{hash_password_async, MIN_PASSWORD_LENGTH},
        scopes::requires_email_verification,
        tokens::{self, random_secret},
    },
    config::RegistrationMode,
    http::AppState,
    jobs::JobKind,
    Error, Result,
};

/// Local usernames that must never be registered — the instance actor
/// owns `yonder.instance`.
const RESERVED_USERNAMES: &[&str] = &["yonder.instance", "instance"];

/// Redis TTL for email-verification tokens.
const EMAIL_VERIFY_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Validated `POST /api/v1/accounts` input.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterParams {
    pub username: String,
    pub email: String,
    pub password: String,
    pub agreement: Option<bool>,
    pub locale: Option<String>,
    /// Approval-required registration reason.
    pub reason: Option<String>,
    /// Invite code — bypasses `closed` registration and auto-approves
    /// under `approval-required` (Mastodon's `invite_code` parameter).
    pub invite_code: Option<String>,
}

/// What a successful [`register`] produced.
#[derive(Debug)]
pub struct Registered {
    pub user_id: i64,
    pub account_id: i64,
    /// `true` when an email-verification token was issued (the account
    /// is unverified until `verify_email` consumes it).
    pub verification_pending: bool,
}

/// Validate a candidate username per ActivityPub rules: `[a-zA-Z0-9_]`
/// only (no hyphens), length ≤ `content.max_username_length`, not
/// reserved (case-insensitive).
pub fn validate_username(config: &crate::config::Config, username: &str) -> Result<()> {
    let max = config.content.max_username_length as usize;
    if username.is_empty() || username.chars().count() > max {
        return Err(Error::Validation(format!(
            "username must be 1–{max} characters"
        )));
    }
    // Reserved names are checked before the charset: `yonder.instance`
    // can't pass the charset anyway (`.`), but the reserved error is
    // the honest one — and keeps the guard reachable.
    if RESERVED_USERNAMES.contains(&username.to_lowercase().as_str()) {
        return Err(Error::Validation("username is reserved".to_string()));
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(Error::Validation(
            "username may only contain letters, numbers and underscores".to_string(),
        ));
    }
    Ok(())
}

/// The account-creation core shared by self-service [`register`] and
/// admin-side [`create_admin_account`]: insert the `accounts` +
/// `users` rows and provision the ActivityPub actor inside the
/// caller's transaction. Returns `(account_id, user_id)`. Token
/// issuance, invite consumption, audit and email enqueueing stay with
/// the callers — the transaction boundary is theirs.
#[allow(clippy::too_many_arguments)]
pub async fn create_local_account(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    base_url: &str,
    username: &str,
    email: &str,
    password_hash: &str,
    approved: bool,
    email_verified: bool,
    reason: Option<&str>,
    locale: Option<&str>,
    invite_id: Option<i64>,
) -> Result<(i64, i64)> {
    let actor_id = format!("{base_url}/ap/users/{username}");
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (domain, username, actor_id) VALUES (NULL, $1, $2) RETURNING id",
    )
    .bind(username)
    .bind(&actor_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(registration_db_error)?;
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users \
         (account_id, email, password_hash, approved_at, email_verified_at, registration_reason, locale, invite_id) \
         VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END, CASE WHEN $5 THEN now() END, $6, $7, $8) \
         RETURNING id",
    )
    .bind(account_id)
    .bind(email)
    .bind(password_hash)
    .bind(approved)
    .bind(email_verified)
    .bind(reason)
    .bind(locale)
    .bind(invite_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(registration_db_error)?;
    provision_local_conn(&mut *tx, base_url, account_id, username).await?;
    Ok((account_id, user_id))
}

/// Inputs for [`create_admin_account`]. `actor_id` attributes the
/// `account.create` audit row — the instance actor normally, an
/// explicit `--actor` when given, `None` only for bootstrap creates
/// before the instance actor exists.
pub struct AdminCreateParams<'a> {
    pub username: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub role: &'a str,
    /// Skip the email-verification requirement: the account is
    /// created already verified. Implied for `moderator`/`admin`
    /// roles — staff are operator-provisioned, and an unverifiable
    /// staff account would lock itself out of every write.
    pub skip_verification: bool,
    pub locale: Option<&'a str>,
    pub actor_id: Option<i64>,
}

/// Admin-side account creation (`yonder user create`). Same core as
/// [`register`] with `approved = true`, the requested role written in
/// the same transaction, no OAuth tokens, the same
/// verification-email flow when verification is required and not
/// skipped, and the same best-effort auto-follow after commit.
/// Registration mode does not gate this path — the CLI is a
/// privileged admin surface.
pub async fn create_admin_account(
    state: &AppState,
    params: &AdminCreateParams<'_>,
) -> Result<Registered> {
    let config = &state.config();
    if !matches!(params.role, "user" | "moderator" | "admin") {
        return Err(Error::Validation(format!("invalid role {:?}", params.role)));
    }
    // Local usernames are stored lowercase (Mastodon convention): the
    // stored form bakes into actor_id/profile URLs while every lookup
    // and the unique index are case-insensitive anyway.
    let username = params.username.trim().to_lowercase();
    validate_username(config, &username)?;
    let email = params.email.trim();
    if email.is_empty() || !email.contains('@') || email.chars().count() > 500 {
        return Err(Error::Validation("a valid email is required".to_string()));
    }
    let locale = params
        .locale
        .map(crate::users::settings::normalize_locale)
        .filter(|l| !l.is_empty());
    if let Some(locale) = &locale {
        crate::users::settings::validate_supported_locale("locale", locale)?;
    }
    // Staff accounts skip the mailbox round-trip: the CLI is already
    // the trust anchor, an admin can disable the requirement anyway,
    // and an unverifiable first admin would silently lock the whole
    // web app out of writes. Regular users keep proving ownership.
    let email_verified = params.skip_verification
        || params.role != "user"
        || !crate::auth::scopes::requires_email_verification(config);

    // Same friendly pre-checks as `register`; the unique indexes
    // still guard the race.
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE lower(username) = lower($1) AND domain IS NULL)",
    )
    .bind(&username)
    .fetch_one(&state.db)
    .await?;
    if taken {
        return Err(Error::Validation(
            username_taken_message(&state.db, &username).await,
        ));
    }
    let email_taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE lower(email) = lower($1))")
            .bind(email)
            .fetch_one(&state.db)
            .await?;
    if email_taken {
        return Err(Error::Validation("email is already taken".to_string()));
    }

    let base_url = activitypub::federation_base_url(config);
    let mut tx = state.db.begin().await?;
    let (account_id, user_id) = create_local_account(
        &mut tx,
        &base_url,
        &username,
        email,
        params.password_hash,
        true,
        email_verified,
        None,
        locale.as_deref(),
        None,
    )
    .await?;
    if params.role != "user" {
        sqlx::query("UPDATE accounts SET role = $2, updated_at = now() WHERE id = $1")
            .bind(account_id)
            .bind(params.role)
            .execute(&mut *tx)
            .await?;
    }
    crate::moderation::audit::record(
        &mut *tx,
        params.actor_id,
        "account.create",
        "account",
        Some(account_id),
        serde_json::json!({ "username": username, "role": params.role }),
    )
    .await?;
    let verification_pending = !email_verified;
    if verification_pending {
        enqueue_verification_email(state, user_id, email).await?;
    }
    tx.commit().await?;
    crate::search::index::enqueue_index(&state.dispatcher, &state.config(), "account", account_id)
        .await;

    let af = crate::users::auto_follow::AutoFollowCtx {
        db: state.db.clone(),
        config: state.config().clone(),
        ap: state.ap.clone(),
    };
    tokio::spawn(async move {
        if let Err(e) = crate::users::auto_follow::apply(&af, account_id).await {
            tracing::warn!(account_id, error = %e, "auto-follow failed");
        }
    });

    Ok(Registered {
        user_id,
        account_id,
        verification_pending,
    })
}

/// Mark a local account's email verified inside the caller's
/// transaction — `yonder user verify-email` pairs it with an
/// `account.verify_email` audit row so the change and its record
/// commit atomically. Returns whether a `users` row was updated.
pub async fn admin_verify_email(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: i64,
) -> Result<bool> {
    let updated = sqlx::query(
        "UPDATE users SET email_verified_at = now(), updated_at = now() \
             WHERE account_id = $1",
    )
    .bind(account_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(updated > 0)
}

/// Create the local `accounts` + `users` rows, provision the
/// ActivityPub actor, and issue the caller's first token pair — one
/// transaction, so a failure anywhere (actor provisioning, token
/// insert) rolls the whole registration back rather than leaving an
/// account the client cannot log into.
///
/// The optional bearer **app token** binds the issued tokens to that
/// application and records the `oauth_authorizations` row in the same
/// transaction. Email verification (Redis token + `EmailSend` enqueue)
/// runs *before* commit: a Redis outage aborts cleanly with no account
/// row, at the cost of a stray TTL'd verify key if the commit itself
/// fails afterwards.
///
/// `accounts.actor_id` is `NOT NULL UNIQUE` — the deterministic actor
/// URL is written on insert (an empty placeholder would collide across
/// concurrent sign-ups) and `provision_local_conn` fills keys/URLs.
pub async fn register(
    state: &AppState,
    params: &RegisterParams,
    app: Option<&tokens::AppAuth>,
) -> Result<(Registered, tokens::IssuedTokens)> {
    if !params.agreement.unwrap_or(false) {
        return Err(Error::Validation(
            "agreement to the instance rules is required".to_string(),
        ));
    }
    let config = &state.config();
    let reason = params
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    // The length bound applies whenever a reason is present — the
    // column CHECK would otherwise surface an over-limit reason in
    // `open` mode as a 500.
    if reason.is_some_and(|r| {
        r.chars().count() > config.content.max_registration_message_length as usize
    }) {
        return Err(Error::Validation(format!(
            "reason is longer than {} characters",
            config.content.max_registration_message_length
        )));
    }
    let invite_code = params
        .invite_code
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    match config.auth.registration_mode {
        // An invite code bypasses the closed gate; its validity is
        // checked (and consumed atomically) inside the transaction.
        RegistrationMode::Closed if invite_code.is_none() => {
            return Err(Error::Forbidden("registration is closed"));
        }
        RegistrationMode::ApprovalRequired if reason.is_none() && invite_code.is_none() => {
            return Err(Error::Validation(
                "reason is required when registrations need approval".to_string(),
            ));
        }
        _ => {}
    }
    // Local usernames are stored lowercase (Mastodon convention): the
    // stored form bakes into actor_id/profile URLs while every lookup
    // and the unique index are case-insensitive anyway.
    let username = params.username.trim().to_lowercase();
    validate_username(config, &username)?;
    let email = params.email.trim();
    if email.is_empty() || !email.contains('@') || email.chars().count() > 500 {
        return Err(Error::Validation("a valid email is required".to_string()));
    }
    if params.password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(Error::Validation(format!(
            "password must be at least {MIN_PASSWORD_LENGTH} characters"
        )));
    }
    let password_hash = hash_password_async(&params.password).await?;
    // The registration `locale` feeds `users.locale` — the same
    // supported set the settings API validates against (epic 10).
    let locale = params
        .locale
        .as_deref()
        .map(crate::users::settings::normalize_locale)
        .filter(|l| !l.is_empty());
    if let Some(locale) = &locale {
        crate::users::settings::validate_supported_locale("locale", locale)?;
    }
    let base_url = activitypub::federation_base_url(config);
    let email_verified = !requires_email_verification(config);
    // Open registrations are active at once; under approval-required an
    // invite auto-approves (Mastodon behavior). Closed registrations
    // only get here with an invite, which also approves immediately.
    let approved = matches!(
        config.auth.registration_mode,
        RegistrationMode::Open | RegistrationMode::Closed
    ) || invite_code.is_some();

    // Friendly pre-checks; the unique indexes still guard the race.
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE lower(username) = lower($1) AND domain IS NULL)",
    )
    .bind(&username)
    .fetch_one(&state.db)
    .await?;
    if taken {
        return Err(Error::Validation(
            username_taken_message(&state.db, &username).await,
        ));
    }
    let email_taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE lower(email) = lower($1))")
            .bind(email)
            .fetch_one(&state.db)
            .await?;
    if email_taken {
        return Err(Error::Validation("email is already taken".to_string()));
    }

    let mut tx = state.db.begin().await?;
    // A presented-but-invalid invite is a 422 in every mode — consumed
    // atomically here so concurrent sign-ups can't exceed max_uses.
    let invite_id = match invite_code {
        Some(code) => crate::users::invites::consume(&mut tx, code)
            .await?
            .ok_or_else(|| Error::Validation("invite code is invalid or exhausted".to_string()))
            .map(Some)?,
        None => None,
    };
    let (account_id, user_id) = create_local_account(
        &mut tx,
        &base_url,
        &username,
        email,
        &password_hash,
        approved,
        email_verified,
        reason,
        locale.as_deref(),
        invite_id,
    )
    .await?;

    // The first token pair (+ the authorization record for app-bound
    // registrations) commits with the account, not after it.
    // First-party (app-less) registrations get the same scope set the
    // first-party OAuth flow requests minus `follow`/`admin` — `push`
    // included, or a user who registers through the SPA could never
    // enable push notifications without re-signing-in.
    let scopes = app
        .map(|a| a.scopes.clone())
        .unwrap_or_else(|| "read write push".to_string());
    let issued = tokens::issue_token_pair_conn(
        &mut tx,
        config,
        app.map(|a| a.application_id),
        user_id,
        &scopes,
        None,
        None,
    )
    .await?;
    if let Some(app) = app {
        tokens::record_authorization(&mut *tx, user_id, app.application_id, &scopes).await?;
    }
    // Redis work runs before commit — a Redis outage rolls everything
    // back so the client can retry cleanly.
    let verification_pending = !email_verified;
    if verification_pending {
        enqueue_verification_email(state, user_id, email).await?;
    }
    tx.commit().await?;
    crate::search::index::enqueue_index(&state.dispatcher, &state.config(), "account", account_id)
        .await;

    // Auto-follow runs once the account is active — invited users are
    // approved at registration, so they qualify too. Fire-and-forget:
    // remote resolution must not add WebFinger latency to sign-up, and
    // auto-follow failures must never fail a committed registration.
    if approved {
        let af = crate::users::auto_follow::AutoFollowCtx {
            db: state.db.clone(),
            config: state.config().clone(),
            ap: state.ap.clone(),
        };
        tokio::spawn(async move {
            if let Err(e) = crate::users::auto_follow::apply(&af, account_id).await {
                tracing::warn!(account_id, error = %e, "auto-follow failed");
            }
        });
    }

    Ok((
        Registered {
            user_id,
            account_id,
            verification_pending,
        },
        issued,
    ))
}

/// Store a verification token (Redis, sha256-keyed, single-use) and
/// enqueue the `EmailSend` job. The sender is a stub until epic 22 —
/// the payload carries the token but must never reach logs.
async fn enqueue_verification_email(state: &AppState, user_id: i64, email: &str) -> Result<()> {
    let token = random_secret();
    crate::auth::tokens::set_secret_key(
        state,
        "email-verify",
        &token,
        &serde_json::json!(user_id),
        EMAIL_VERIFY_TTL_SECONDS,
    )
    .await?;
    let base = activitypub::federation_base_url(&state.config());
    // The SPA route POSTs the token to `/api/v1/accounts/verify_email` —
    // keeping the side effect on POST means mail scanners that prefetch
    // links can't burn the single-use token.
    let url = format!("{base}/verify-email/{token}");
    let days = EMAIL_VERIFY_TTL_SECONDS / (24 * 60 * 60);
    state
        .dispatcher
        .enqueue(
            JobKind::EmailSend,
            serde_json::json!({
                "kind": "verify_email",
                "to": email,
                "subject": "Verify your Yonder account",
                "text_body": format!(
                    "Verify your email address by opening this link:\n\n{url}\n\nThe link expires in {days} days and can be used once."
                ),
                "html_body": format!(
                    "<p>Verify your email address:</p>\n<p><a href=\"{url}\">{url}</a></p>\n<p>The link expires in {days} days and can be used once.</p>"
                ),
            }),
        )
        .await?;
    Ok(())
}

/// `POST /api/v1/emails/confirmations` — resend the verification mail
/// for an unverified user. Silent no-ops (unknown email, already
/// verified) keep the endpoint from leaking account existence.
pub async fn resend_confirmation_email(state: &AppState, email: &str) -> Result<()> {
    let row = sqlx::query_as::<_, (i64, bool)>(
        "SELECT id, email_verified_at IS NOT NULL FROM users WHERE lower(email) = lower($1)",
    )
    .bind(email.trim())
    .fetch_optional(&state.db)
    .await?;
    let Some((user_id, verified)) = row else {
        return Ok(());
    };
    if verified {
        return Ok(());
    }
    enqueue_verification_email(state, user_id, email).await
}

/// `POST /api/v1/accounts/verify_email` — consume the Redis token and
/// mark the user's email verified.
pub async fn verify_email(state: &AppState, token: &str) -> Result<bool> {
    let user_id: Option<i64> =
        crate::auth::tokens::take_secret_key(state, "email-verify", token).await?;
    let Some(user_id) = user_id else {
        return Ok(false);
    };
    let updated =
        sqlx::query("UPDATE users SET email_verified_at = now(), updated_at = now() WHERE id = $1")
            .bind(user_id)
            .execute(&state.db)
            .await?
            .rows_affected()
            > 0;
    Ok(updated)
}

/// Kind-aware username-taken message (plan §4.4): users and
/// communities share one namespace per host, so a registration or
/// group creation colliding with the *other* kind says what holds the
/// name rather than emitting a bare "taken". Same-kind collisions use
/// the same phrasing — the caller can't tell them apart anyway.
pub(crate) fn username_taken_message_for_kind(kind: Option<&str>) -> String {
    match kind {
        Some("Group") => "username is in use by a community".to_string(),
        Some(_) => "username is in use by an account".to_string(),
        None => "username is already taken".to_string(),
    }
}

pub(crate) async fn username_taken_message(db: &sqlx::PgPool, username: &str) -> String {
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT actor_type FROM accounts \
         WHERE lower(username) = lower($1) AND domain IS NULL ORDER BY id LIMIT 1",
    )
    .bind(username)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();
    username_taken_message_for_kind(kind.as_deref())
}

/// Map unique violations to friendly 422s; other DB errors pass through.
fn registration_db_error(e: sqlx::Error) -> Error {
    if let sqlx::Error::Database(db) = &e {
        if db.is_unique_violation() {
            let msg = db.constraint().unwrap_or_default();
            if msg.contains("username") {
                return Error::Validation("username is already taken".to_string());
            }
            if msg.contains("email") {
                return Error::Validation("email is already taken".to_string());
            }
            return Error::Validation("duplicate value".to_string());
        }
    }
    Error::Database(e)
}
