//! `yonder domain-allow` — federation allowlist CRUD and CSV import
//! over the shared moderation services, mirroring the `domain-block`
//! commands' transaction and audit shape (`domain_allow.create` /
//! `.delete` / `.import`). Allowlist mode and `domain_blocks` rows
//! are mutually exclusive — writes on either side are rejected while
//! the other list is in use.

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde_json::{json, Value};

use crate::{
    moderation::{allowlist, audit, domain::normalize_domain},
    Error, Result,
};

use super::{confirm, context, output::Output};

#[derive(Debug, Subcommand)]
pub enum DomainAllowCommand {
    /// Allow a domain to federate. While any allow entry exists (here
    /// or in federation.allowed_instances), every other instance is
    /// treated as blocked.
    Add {
        /// Domain to allow (bare host or URL — normalized).
        domain: String,
        /// Skip the confirmation prompt (allowlist mode blocks every
        /// non-listed instance — worth confirming).
        #[arg(long)]
        yes: bool,
    },
    /// Bulk-import the allowlist from a CSV file (Mastodon
    /// `#domain`-headed, unprefixed `domain` headers, or a headerless
    /// one-domain-per-line list). Existing entries are skipped.
    Import {
        /// CSV file to import.
        path: PathBuf,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Revoke a domain's allow entry.
    Remove {
        /// Domain to disallow (bare host or URL — normalized).
        domain: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// List allow entries.
    List {
        /// Maximum rows (1–200, default 100).
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
}

/// The projection every `domain-allow` command emits.
fn public_fields(row: &allowlist::AllowRow) -> Value {
    json!({
        "id": row.id,
        "domain": row.domain,
        "created_at": row.created_at.to_rfc3339(),
    })
}

pub async fn run(
    path: Option<&Path>,
    command: DomainAllowCommand,
    out: &Output,
    actor: Option<&str>,
) -> Result<u8> {
    match command {
        DomainAllowCommand::Add { domain, yes } => add(path, &domain, yes, out, actor).await,
        DomainAllowCommand::Import {
            path: import_path,
            yes,
        } => import(path, &import_path, yes, out, actor).await,
        DomainAllowCommand::Remove { domain, yes } => remove(path, &domain, yes, out, actor).await,
        DomainAllowCommand::List { limit } => list(path, limit, out).await,
    }
}

async fn add(
    path: Option<&Path>,
    domain: &str,
    yes: bool,
    out: &Output,
    actor: Option<&str>,
) -> Result<u8> {
    let domain = normalize_domain(domain);
    if domain.is_empty() {
        return Err(Error::Validation("invalid domain".to_string()));
    }
    let ctx = context::load_runtime(path, true).await?;
    if domain == normalize_domain(&ctx.config.instance.domain) {
        return Err(Error::Validation(
            "your own instance is always allowed".to_string(),
        ));
    }
    if !confirm::confirm(
        &format!("allow {domain} to federate (every other instance will be blocked)?"),
        yes,
    )? {
        return confirm::declined(out);
    }
    let actor = context::resolve_actor(&ctx.pool, actor).await?;
    let mut tx = ctx.pool.begin().await?;
    allowlist::ensure_no_allow_conflict_tx(&mut tx).await?;
    let row = allowlist::upsert(&mut *tx, &domain, actor.account_id).await?;
    audit::record(
        &mut *tx,
        Some(actor.account_id),
        "domain_allow.create",
        "domain",
        Some(row.id),
        json!({ "domain": row.domain }),
    )
    .await?;
    tx.commit().await?;
    // Refresh this process's moderation snapshots; a separately
    // running server still needs the admin API or a restart.
    crate::moderation::blocks::refresh_blocked(&ctx.state).await?;

    let entity = public_fields(&row);
    if out.json_mode() {
        out.emit_json(&entity)?;
    } else {
        out.emit_human(&format!("allowed {}", entity["domain"]))?;
    }
    Ok(0)
}

async fn import(
    path: Option<&Path>,
    import_path: &Path,
    yes: bool,
    out: &Output,
    actor: Option<&str>,
) -> Result<u8> {
    let ctx = context::load_runtime(path, true).await?;
    let max_bytes = ctx.config.admin.max_import_size;
    let mut bytes = Vec::new();
    std::fs::File::open(import_path)?
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::Validation(format!(
            "CSV file exceeds the admin.max_import_size cap of {max_bytes} bytes",
        )));
    }
    if bytes.is_empty() {
        return Err(Error::Validation("the CSV file is empty".into()));
    }
    let parsed = allowlist::parse_import(&bytes)?;

    if !parsed.rows.is_empty()
        && !confirm::confirm(
            &format!(
                "allow-list {} domain{} from {} (every other instance will be blocked)?",
                parsed.rows.len(),
                if parsed.rows.len() == 1 { "" } else { "s" },
                import_path.display(),
            ),
            yes,
        )?
    {
        return confirm::declined(out);
    }

    let actor = context::resolve_actor(&ctx.pool, actor).await?;
    let report = allowlist::apply_import(
        &ctx.pool,
        &ctx.config.instance.domain,
        parsed,
        import_path.file_name().and_then(|name| name.to_str()),
        actor.account_id,
    )
    .await?;
    if report.created > 0 {
        crate::moderation::blocks::refresh_blocked(&ctx.state).await?;
    }

    if out.json_mode() {
        out.emit_json(&report.json())?;
        return Ok(0);
    }
    out.emit_human(&format!(
        "import finished: created {}, skipped {} existing, {} invalid, {} duplicates ({} rows)",
        report.created,
        report.skipped_existing,
        report.skipped_invalid,
        report.duplicates,
        report.total_rows,
    ))?;
    for issue in report.errors.iter().take(10) {
        out.emit_human(&format!(
            "line {}: {} — {}",
            issue.line, issue.domain, issue.error
        ))?;
    }
    if report.errors.len() > 10 {
        out.emit_human(&format!(
            "… and {} more row errors",
            report.errors.len() - 10
        ))?;
    }
    Ok(0)
}

async fn remove(
    path: Option<&Path>,
    domain: &str,
    yes: bool,
    out: &Output,
    actor: Option<&str>,
) -> Result<u8> {
    let domain = normalize_domain(domain);
    if domain.is_empty() {
        return Err(Error::Validation("invalid domain".to_string()));
    }
    let ctx = context::load_db(path).await?;
    let row = allowlist::list(&ctx.pool, None, None, 10_000)
        .await?
        .into_iter()
        .find(|row| row.domain == domain)
        .ok_or_else(|| Error::NotFound(format!("domain allow {domain:?}")))?;
    if !confirm::confirm(&format!("revoke the allow entry on {domain}?"), yes)? {
        return confirm::declined(out);
    }
    let actor = context::resolve_actor(&ctx.pool, actor).await?;
    let mut tx = ctx.pool.begin().await?;
    allowlist::delete(&mut *tx, row.id).await?;
    audit::record(
        &mut *tx,
        Some(actor.account_id),
        "domain_allow.delete",
        "domain",
        Some(row.id),
        json!({ "domain": row.domain }),
    )
    .await?;
    tx.commit().await?;

    if out.json_mode() {
        out.emit_json(&json!({"domain": row.domain, "removed": true}))?;
    } else {
        out.emit_human(&format!("removed {domain}"))?;
    }
    Ok(0)
}

async fn list(path: Option<&Path>, limit: u32, out: &Output) -> Result<u8> {
    if !(1..=200).contains(&limit) {
        return Err(Error::Validation("--limit must be in 1..=200".to_string()));
    }
    let ctx = context::load_db(path).await?;
    let rows = allowlist::list(&ctx.pool, None, None, i64::from(limit)).await?;
    if out.json_mode() {
        let entities: Vec<Value> = rows.iter().map(public_fields).collect();
        out.emit_json(&Value::Array(entities))?;
        return Ok(0);
    }
    let table: Vec<Vec<String>> = rows
        .iter()
        .map(|r| vec![r.domain.clone(), r.created_at.to_rfc3339()])
        .collect();
    out.table(&["domain", "created at"], &table)?;
    Ok(0)
}
