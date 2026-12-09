//! Federation-facing instance moderation — the merge of the config
//! allowlist with `domain_blocks` rows.
//!
//! Two independent gates compose into one transport-level answer:
//!
//! - **Allowlist mode** (`domain_allows` rows or
//!   `federation.allowed_instances`): only listed domains federate;
//!   everything else is treated as blocked. Mutually exclusive with
//!   block rows — `crate::moderation::allowlist` owns that invariant.
//! - **Block rows**: only `severity='suspend'` blocks federation
//!   traffic both ways — the weaker actions (`limit`, …) change
//!   visibility, not transport. Epic 21 owns the moderation surface;
//!   this module only reads it.
//!
//! [`is_blocked`] is the per-request edge check (inbox POSTs,
//! webmentions) so new rows take effect without a restart;
//! [`blocked_domains`]/[`allowed_domains`] feed pubby's snapshot-based
//! `HandlerOptions`.

use sqlx::PgPool;

use crate::config::Config;
use crate::Result;

/// Host part of an actor or inbox URL, lowercased — `None` when the
/// URL doesn't parse.
pub fn actor_domain(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(crate::moderation::domain::normalize_domain)
        })
        .filter(|domain| !domain.is_empty())
}

/// Suspended domains from `domain_blocks` (`severity='suspend'`).
pub async fn blocked_domains(pool: &PgPool, _config: &Config) -> Result<Vec<String>> {
    sqlx::query_scalar::<_, String>("SELECT domain FROM domain_blocks WHERE severity = 'suspend'")
        .fetch_all(pool)
        .await
        .map_err(Into::into)
}

/// The effective federation allowlist (`domain_allows` rows +
/// `federation.allowed_instances`). Empty means allowlist mode is off.
pub async fn allowed_domains(pool: &PgPool, config: &Config) -> Result<Vec<String>> {
    crate::moderation::allowlist::effective(pool, config).await
}

/// Whether `domain` is blocked at the federation transport level:
/// suspended via `domain_blocks`, or — under an active allowlist —
/// not in the allowlist. Checked per inbound activity so new rows
/// take effect without a restart.
pub async fn is_blocked(pool: &PgPool, config: &Config, domain: &str) -> Result<bool> {
    let allowed = allowed_domains(pool, config).await?;
    let normalized = crate::moderation::domain::normalize_domain(domain);
    if !allowed.is_empty() {
        return Ok(!allowed.iter().any(|d| d == &normalized));
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM domain_blocks WHERE domain = $1 AND severity = 'suspend')",
    )
    .bind(normalized)
    .fetch_one(pool)
    .await
    .map_err(Into::into)
}
