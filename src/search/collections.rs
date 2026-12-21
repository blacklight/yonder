//! Collection search — ILIKE over `title`/`description`, gated by the
//! same visibility rule as the collections API. Trigram GIN indexes
//! (migration 0076) serve the substring scans. Only local collections
//! are searched: cached remote rows are discovery artifacts of other
//! servers, and their visibility hints describe the *fetching*
//! instance's view.

use sqlx::PgPool;

use crate::collections::{access, model::CollectionRow, store};
use crate::Result;

use super::like_pattern;
use super::params::{QueryKind, SearchParams};

/// Candidate rows read per keyset page. Visibility is checked in Rust,
/// so a page of hidden collections costs another query, never a missed
/// match further down the list.
const CANDIDATE_BATCH: i64 = 100;

/// Text matches over local collections the viewer may view. Other
/// query kinds cannot name a collection: FQN names an account, a
/// hashtag names a tag, and a URL is resolved through `resolve`
/// (collection document URLs are a follow-up there).
pub async fn search(
    db: &PgPool,
    viewer: Option<i64>,
    params: &SearchParams,
    kind: &QueryKind,
) -> Result<Vec<CollectionRow>> {
    let QueryKind::Text(text) = kind else {
        return Ok(Vec::new());
    };
    // `like_pattern` escapes the text itself; pass it raw.
    let pattern = like_pattern(text, false);
    let limit = usize::try_from(params.limit).unwrap_or(40);
    let mut skipped = 0usize;
    let mut before_id = None;
    let mut out = Vec::with_capacity(limit);
    loop {
        let candidates =
            store::search_local_collections(db, &pattern, before_id, CANDIDATE_BATCH).await?;
        let exhausted = i64::try_from(candidates.len()).unwrap_or(0) < CANDIDATE_BATCH;
        before_id = candidates.last().map(|row| row.id);
        for row in candidates {
            let facts = store::viewer_facts(db, &row, viewer).await?;
            if !access::can_view(&row.visibility, facts) {
                continue;
            }
            if skipped < usize::try_from(params.offset).unwrap_or(usize::MAX) {
                skipped += 1;
                continue;
            }
            out.push(row);
            if out.len() >= limit {
                return Ok(out);
            }
        }
        if exhausted {
            return Ok(out);
        }
    }
}
