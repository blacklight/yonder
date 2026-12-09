//! Federation allowlist — the inverse of [`super::blocks`].
//!
//! When any allow entry exists (the `domain_allows` table or the
//! `federation.allowed_instances` config key), the instance federates
//! *only* with the listed servers and treats every other instance as
//! blocked. An allow entry has no degrees — a domain either federates
//! or it does not — so unlike `domain_blocks` there is no severity
//! machinery, just domains.
//!
//! Running an allowlist alongside `domain_blocks` rows is an ambiguous
//! configuration (everything not allow-listed is already fully
//! blocked, so block rows could never take effect) and is rejected:
//! [`ensure_no_block_conflict_tx`] guards block writes,
//! [`ensure_no_allow_conflict_tx`] guards allow writes (both inside the write
//! transaction under a shared advisory lock), and the startup path in
//! `crate::activitypub::build` refuses to boot when both are in use.

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Row};

use crate::{config::Config, Error, Result};

use super::{audit, csv::ImportReport, domain::normalize_domain};

/// A `domain_allows` row.
#[derive(Debug, Clone)]
pub struct AllowRow {
    pub id: i64,
    pub domain: String,
    pub created_by_account_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

fn allow_row(r: &sqlx::postgres::PgRow) -> AllowRow {
    AllowRow {
        id: r.get("id"),
        domain: r.get("domain"),
        created_by_account_id: r.get("created_by_account_id"),
        created_at: r.get("created_at"),
    }
}

const ALLOW_COLS: &str = "id, domain, created_by_account_id, created_at";

/// Create the allow entry for `domain` (already normalized), updating
/// `created_by`/`created_at` semantics on conflict the way
/// [`super::blocks::upsert`] does — the domain stays, the audit actor
/// moves forward. `db` is any sqlx executor so routes can commit the
/// write atomically with its audit row.
pub async fn upsert<'e, E>(db: E, domain: &str, created_by: i64) -> Result<AllowRow>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    if domain.is_empty() {
        return Err(Error::Validation("invalid domain".into()));
    }
    let row = sqlx::query(&format!(
        "INSERT INTO domain_allows (domain, created_by_account_id) VALUES ($1, $2) \
         ON CONFLICT (domain) DO UPDATE SET created_by_account_id = EXCLUDED.created_by_account_id \
         RETURNING {ALLOW_COLS}"
    ))
    .bind(domain)
    .bind(created_by)
    .fetch_one(db)
    .await?;
    Ok(allow_row(&row))
}

/// Insert without touching an existing row. `Ok(None)` means the
/// domain was already allowed — the bulk-import race closer, mirroring
/// [`super::blocks::insert`].
pub async fn insert<'e, E>(db: E, domain: &str, created_by: i64) -> Result<Option<AllowRow>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    if domain.is_empty() {
        return Err(Error::Validation("invalid domain".into()));
    }
    let row = sqlx::query(&format!(
        "INSERT INTO domain_allows (domain, created_by_account_id) VALUES ($1, $2) \
         ON CONFLICT (domain) DO NOTHING RETURNING {ALLOW_COLS}"
    ))
    .bind(domain)
    .bind(created_by)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(allow_row))
}

/// Load an allow entry by id.
pub async fn get(db: &PgPool, id: i64) -> Result<AllowRow> {
    let row = sqlx::query(&format!(
        "SELECT {ALLOW_COLS} FROM domain_allows WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| Error::NotFound("domain allow".into()))?;
    Ok(allow_row(&row))
}

/// All allow entries, newest first (admin listing; keyset pagination
/// on id, same shape as [`super::blocks::list`]).
pub async fn list(
    db: &PgPool,
    max_id: Option<i64>,
    since_id: Option<i64>,
    limit: i64,
) -> Result<Vec<AllowRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {ALLOW_COLS} FROM domain_allows \
         WHERE ($1::bigint IS NULL OR id < $1) \
           AND ($2::bigint IS NULL OR id > $2) \
         ORDER BY id DESC LIMIT $3"
    ))
    .bind(max_id)
    .bind(since_id)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(allow_row).collect())
}

/// Every entry oldest-first, for backup-style CSV export —
/// intentionally unbounded like [`super::blocks::list_export`].
pub async fn list_export(db: &PgPool) -> Result<Vec<AllowRow>> {
    let rows = sqlx::query(&format!(
        "SELECT {ALLOW_COLS} FROM domain_allows ORDER BY id ASC"
    ))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(allow_row).collect())
}

/// Delete an allow entry by id. Returns `false` when absent. `db` is
/// any sqlx executor — the route passes `&mut *tx` to commit with
/// audit.
pub async fn delete<'e, E>(db: E, id: i64) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    Ok(sqlx::query("DELETE FROM domain_allows WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?
        .rows_affected()
        > 0)
}

/// The config half of the effective allowlist — normalized, deduped,
/// sorted. Empty entries (unparseable input) are dropped.
pub fn config_allowlist(config: &Config) -> Vec<String> {
    let mut domains: Vec<String> = config
        .federation
        .allowed_instances
        .iter()
        .map(|d| normalize_domain(d))
        .filter(|d| !d.is_empty())
        .collect();
    domains.sort();
    domains.dedup();
    domains
}

/// The effective allowlist: `federation.allowed_instances` plus the
/// `domain_allows` rows. Empty means allowlist mode is off.
pub async fn effective(db: &PgPool, config: &Config) -> Result<Vec<String>> {
    let mut domains = config_allowlist(config);
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT domain FROM domain_allows ORDER BY domain")
            .fetch_all(db)
            .await?;
    domains.extend(stored);
    domains.sort();
    domains.dedup();
    Ok(domains)
}

/// Whether any `domain_blocks` row exists — "a blocklist is in use"
/// for the mutual-exclusion checks. Every severity counts: under an
/// allowlist, non-listed domains are already fully defederated, so
/// silence/noop rows could never take effect either.
pub async fn blocks_present(db: &PgPool) -> Result<bool> {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM domain_blocks)")
        .fetch_one(db)
        .await
        .map_err(Into::into)
}

fn block_write_conflict() -> Error {
    Error::Validation(
        "a federation allowlist is active — domain blocks are mutually exclusive \
         with it; remove the allowlist (domain_allows rows and \
         federation.allowed_instances) before blocking domains"
            .into(),
    )
}

fn allow_write_conflict() -> Error {
    Error::Validation(
        "domain blocks exist — the federation allowlist is mutually exclusive \
         with them; remove the domain_blocks rows before allow-listing domains"
            .into(),
    )
}

/// Startup invariant: refuse an ambiguous configuration only when both
/// sides are actually in use. This is deliberately different from the
/// write guards — an active allowlist alone is valid, as are block rows
/// alone.
pub async fn ensure_no_ambiguous_configuration(db: &PgPool, config: &Config) -> Result<()> {
    if effective(db, config).await?.is_empty() || !blocks_present(db).await? {
        return Ok(());
    }
    Err(Error::Validation(
        concat!(
            "the federation allowlist and domain blocks are mutually exclusive; ",
            "remove either the allowlist (domain_allows rows and ",
            "federation.allowed_instances entries) or the domain_blocks rows before ",
            "starting — `yonder domain-allow remove` and `yonder domain-block remove` ",
            "use the CLI's DB-only path and remain available while the server cannot boot",
        )
        .into(),
    ))
}

/// Serialize the check-then-write sequence across the two moderation
/// domain lists. The key is arbitrary; only agreement across callers
/// matters. Transaction-scoped, so commit/rollback releases it.
async fn lock_domain_policy(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind("yonder.domain-moderation-policy")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn allows_present_tx(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<bool> {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM domain_allows)")
        .fetch_one(&mut **tx)
        .await
        .map_err(Into::into)
}

async fn blocks_present_tx(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<bool> {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM domain_blocks)")
        .fetch_one(&mut **tx)
        .await
        .map_err(Into::into)
}

/// Transactional guard for domain-block writes. Callers must use this
/// inside the write transaction rather than only pre-checking on the
/// pool: the advisory lock serializes allowlist/blocklist mutations,
/// so a concurrent allow write cannot pass its own check after this
/// one and commit first.
pub async fn ensure_no_block_conflict_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    config: &Config,
) -> Result<()> {
    lock_domain_policy(tx).await?;
    if config_allowlist(config).is_empty() && !allows_present_tx(tx).await? {
        return Ok(());
    }
    Err(block_write_conflict())
}

/// Transactional guard for domain-allow writes — the inverse side of
/// [`ensure_no_block_conflict_tx`].
pub async fn ensure_no_allow_conflict_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<()> {
    lock_domain_policy(tx).await?;
    if !blocks_present_tx(tx).await? {
        return Ok(());
    }
    Err(allow_write_conflict())
}

/// Serialize allow entries as Mastodon's `domain_allows` CSV: a
/// `#domain` header plus one domain per row.
pub fn export_csv(rows: &[AllowRow]) -> Result<Vec<u8>> {
    use csv::WriterBuilder;
    let mut writer = WriterBuilder::new().from_writer(vec![]);
    writer
        .write_record(["#domain"])
        .map_err(|e| Error::Validation(format!("CSV serialization failed: {e}")))?;
    for row in rows {
        writer
            .write_record([row.domain.as_str()])
            .map_err(|e| Error::Validation(format!("CSV serialization failed: {e}")))?;
    }
    writer
        .into_inner()
        .map_err(|e| Error::Validation(format!("CSV serialization failed: {e}")))
}

/// One parsed import row — a normalized domain plus its source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRow {
    /// 1-based physical CSV line where the record starts.
    pub line: u64,
    pub domain: String,
}

/// Valid rows plus row-level validation issues — the allowlist's
/// counterpart of [`super::csv::ImportParse`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportParse {
    pub rows: Vec<ImportRow>,
    pub issues: Vec<super::csv::ImportIssue>,
    /// Data rows seen before row-level validation.
    pub total_rows: usize,
}

/// Parse an allowlist CSV upload: Mastodon's `#domain`-headed shape,
/// unprefixed `domain` headers, or a headerless one-domain-per-line
/// list (the shape most Pleroma/Akkoma allowlists circulate in).
/// Anything else in a row is an issue, not a fatal error.
pub fn parse_import(bytes: &[u8]) -> Result<ImportParse> {
    use csv::{ReaderBuilder, StringRecord, Trim};

    fn csv_error(e: impl std::fmt::Display) -> Error {
        Error::Validation(format!("invalid CSV file: {e}"))
    }

    // Excel-originated CSVs often carry a UTF-8 BOM; it is metadata,
    // not part of the first domain/header cell.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut reader = ReaderBuilder::new()
        .flexible(true)
        .trim(Trim::All)
        .from_reader(bytes);
    let headers = reader.headers().map_err(csv_error)?.clone();
    if headers.is_empty() {
        return Ok(ImportParse::default());
    }
    let headed = super::csv::normalize_header(headers.get(0).unwrap_or_default()) == "domain";

    let mut out = ImportParse::default();
    let push = |record: &StringRecord, line: u64, out: &mut ImportParse| -> Result<()> {
        out.total_rows += 1;
        if out.total_rows > super::csv::ROWS_PROCESSING_LIMIT {
            return Err(Error::Validation(format!(
                "CSV files are limited to {} rows",
                super::csv::ROWS_PROCESSING_LIMIT
            )));
        }
        let raw = record.get(0).unwrap_or_default().trim();
        let domain = normalize_domain(raw);
        if domain.is_empty() {
            out.issues.push(super::csv::ImportIssue {
                line,
                domain: raw.to_string(),
                error: "invalid domain".into(),
            });
        } else {
            out.rows.push(ImportRow { line, domain });
        }
        Ok(())
    };

    if !headed {
        let line = headers.position().map(|p| p.line()).unwrap_or(1);
        push(&headers, line, &mut out)?;
    }
    for record in reader.records() {
        let record = record.map_err(csv_error)?;
        let line = record.position().map(|p| p.line()).unwrap_or(0);
        push(&record, line, &mut out)?;
    }
    Ok(out)
}

/// Apply a parsed import atomically, mirroring
/// [`super::csv::apply_import`]'s counters and audit shape. Duplicate
/// rows inside the file are collapsed before counting so the counters
/// reflect the same final state the blocklist import produces.
pub async fn apply_import(
    db: &PgPool,
    instance_domain: &str,
    parsed: ImportParse,
    filename: Option<&str>,
    actor_id: i64,
) -> Result<ImportReport> {
    let own_domain = normalize_domain(instance_domain);
    let mut issues = parsed.issues;
    let mut rows = Vec::new();
    for row in parsed.rows {
        if row.domain == own_domain {
            issues.push(super::csv::ImportIssue {
                line: row.line,
                domain: row.domain,
                error: "your own instance is always allowed".into(),
            });
        } else {
            rows.push(row);
        }
    }

    // Applying rows in file order would make the last duplicate win;
    // dedupe first so the counters reflect the same final state.
    let mut deduped: Vec<ImportRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut duplicates = 0usize;
    for row in rows {
        if seen.insert(row.domain.clone()) {
            deduped.push(row);
        } else {
            duplicates += 1;
        }
    }

    let mut created = 0usize;
    let mut skipped_existing = 0usize;
    if !deduped.is_empty() {
        let mut tx = db.begin().await?;
        ensure_no_allow_conflict_tx(&mut tx).await?;
        for row in &deduped {
            if insert(&mut *tx, &row.domain, actor_id).await?.is_some() {
                created += 1;
            } else {
                skipped_existing += 1;
            }
        }
        if created > 0 {
            audit::record(
                &mut *tx,
                Some(actor_id),
                "domain_allow.import",
                "domain",
                None,
                json!({
                    "filename": filename,
                    "created": created,
                    "skipped_existing": skipped_existing,
                    "skipped_invalid": issues.len(),
                    "duplicates": duplicates,
                    "total_rows": parsed.total_rows,
                }),
            )
            .await?;
        }
        tx.commit().await?;
    }

    Ok(ImportReport {
        created,
        updated: 0,
        skipped_existing,
        skipped_invalid: issues.len(),
        duplicates,
        total_rows: parsed.total_rows,
        errors: issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mastodon_allow_export_shape() {
        let parsed =
            parse_import(b"#domain\nallowed.example\nhttps://Other.example/path\n").unwrap();
        assert_eq!(parsed.total_rows, 2);
        assert!(parsed.issues.is_empty());
        assert_eq!(parsed.rows[0].domain, "allowed.example");
        assert_eq!(parsed.rows[1].domain, "other.example");
    }

    #[test]
    fn parses_headerless_and_unprefixed_lists() {
        let parsed = parse_import(b"allowed.example\nother.example\n").unwrap();
        assert_eq!(parsed.rows.len(), 2);
        let parsed = parse_import(b"domain\nallowed.example\n").unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].domain, "allowed.example");
    }

    #[test]
    fn bad_rows_become_issues_not_failures() {
        // Blank lines are not records for the csv crate; "bad domain"
        // normalizes to "" and becomes an issue, not a parse failure.
        let parsed = parse_import(b"#domain\nallowed.example\n\nbad domain\n").unwrap();
        assert_eq!(parsed.total_rows, 2);
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.issues.len(), 1);
        assert_eq!(parsed.issues[0].error, "invalid domain");
    }

    #[test]
    fn export_uses_mastodon_header() {
        let csv = String::from_utf8(
            export_csv(&[AllowRow {
                id: 1,
                domain: "allowed.example".into(),
                created_by_account_id: None,
                created_at: Utc::now(),
            }])
            .unwrap(),
        )
        .unwrap();
        assert_eq!(csv, "#domain\nallowed.example\n");
    }

    #[test]
    fn config_allowlist_normalizes_and_dedupes() {
        let mut config = Config::default();
        config.federation.allowed_instances = vec![
            "https://Example.com:443/x".into(),
            "example.com".into(),
            "Other.Example".into(),
            "".into(),
        ];
        assert_eq!(
            config_allowlist(&config),
            vec!["example.com", "other.example"]
        );
    }
}
