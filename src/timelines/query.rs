//! Paginated timeline reads — the SQL half of every scope.
//!
//! Chronological order is `(created_at, id)`: `created_at` carries the
//! remote `published` time on federated statuses, so a late-fetched
//! object sorts by its real date rather than jumping to the top just
//! because it was ingested last. Cursor semantics follow
//! [`crate::http::paginate`]: `max_id`/`since_id` stay status ids on
//! the wire and are translated to the cursor row's `(created_at, id)`
//! by a scalar subquery (`max_id` pages older, `since_id` newer). A
//! `since_id` page runs `ASC` then reverses so the wire order is
//! always newest-first, matching Mastodon.

use sqlx::{postgres::PgArguments, query::Query, PgPool};

use crate::{
    http::paginate::Page,
    posts::{row_to_status, StatusRow, STATUS_COLS},
    Result,
};

use super::{
    filter::{build_where, Bind, Filters},
    scope::TimelineScope,
};

/// `STATUS_COLS` re-aliased for the joined query (`s.<col>`).
/// `pub(crate)` — epic-17 search builds the same joined select.
pub(crate) fn select_cols() -> String {
    STATUS_COLS
        .split(',')
        .map(|c| format!("s.{}", c.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn bind_all<'a>(
    mut q: Query<'a, sqlx::Postgres, PgArguments>,
    binds: impl Iterator<Item = &'a Bind>,
) -> Query<'a, sqlx::Postgres, PgArguments> {
    for bind in binds {
        q = match bind {
            Bind::I64(v) => q.bind(*v),
            Bind::I64s(v) => q.bind(v.clone()),
            Bind::Text(v) => q.bind(v.clone()),
            Bind::Texts(v) => q.bind(v.clone()),
        };
    }
    q
}

/// Fetch one page of `scope`, newest-first. `page.max_id` reads
/// older; `page.since_id` reads the `limit` ids immediately newer and
/// reverses them back into descending order.
pub async fn fetch(
    db: &PgPool,
    scope: &TimelineScope,
    filters: &Filters,
    page: &Page,
) -> Result<Vec<StatusRow>> {
    let wh = build_where(scope, filters);
    let mut extra: Vec<Bind> = Vec::new();
    let mut suffix = String::new();
    let mut alloc = |bind: Bind| {
        extra.push(bind);
        format!("${}", wh.binds.len() + extra.len())
    };
    // Cursor rows translate an id back to its `(created_at, id)`
    // position; a vanished cursor row (hard-deleted status) yields an
    // empty page — the safe end of either pagination direction.
    if let Some(max_id) = page.max_id {
        let p = alloc(Bind::I64(max_id));
        suffix.push_str(&format!(
            " AND (s.created_at, s.id) < \
             (SELECT c.created_at, c.id FROM statuses c WHERE c.id = {p})"
        ));
    }
    let asc = page.since_id.is_some();
    if let Some(since_id) = page.since_id {
        let p = alloc(Bind::I64(since_id));
        suffix.push_str(&format!(
            " AND (s.created_at, s.id) > \
             (SELECT c.created_at, c.id FROM statuses c WHERE c.id = {p})"
        ));
    }
    let dir = if asc { "ASC" } else { "DESC" };
    let limit = alloc(Bind::I64(page.limit));
    let sql = format!(
        "SELECT {} FROM statuses s JOIN accounts a ON a.id = s.account_id \
         WHERE {}{suffix} ORDER BY s.created_at {dir}, s.id {dir} LIMIT {limit}",
        select_cols(),
        wh.sql,
    );
    let rows = bind_all(sqlx::query(&sql), wh.binds.iter().chain(extra.iter()))
        .fetch_all(db)
        .await?;
    let mut statuses: Vec<StatusRow> = rows.iter().map(row_to_status).collect();
    if asc {
        statuses.reverse();
    }
    Ok(statuses)
}

/// Load the statuses in `ids` that still satisfy `scope` + `filters`,
/// in the order `ids` gave them. The Redis home index is validated
/// through here — stale members (unfollows, blocks, tombstones) drop
/// out of the page rather than leaking.
pub async fn fetch_by_ids(
    db: &PgPool,
    scope: &TimelineScope,
    filters: &Filters,
    ids: &[i64],
) -> Result<Vec<StatusRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let wh = build_where(scope, filters);
    let sql = format!(
        "SELECT {} FROM statuses s JOIN accounts a ON a.id = s.account_id \
         WHERE {} AND s.id = ANY(${})",
        select_cols(),
        wh.sql,
        wh.binds.len() + 1,
    );
    let rows = bind_all(
        sqlx::query(&sql),
        wh.binds.iter().chain([Bind::I64s(ids.to_vec())].iter()),
    )
    .fetch_all(db)
    .await?;
    let mut statuses: Vec<StatusRow> = rows.iter().map(row_to_status).collect();
    // `= ANY` doesn't preserve order — restore the caller's input
    // order (newest-first for timeline indexes, rank order for trends).
    statuses.sort_by_key(|s| ids.iter().position(|id| *id == s.id).unwrap_or(usize::MAX));
    Ok(statuses)
}

/// The status ids of a page, fed to `paginate::headers` as cursors.
pub fn cursors(rows: &[StatusRow]) -> Vec<i64> {
    rows.iter().map(|s| s.id).collect()
}
