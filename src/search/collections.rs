//! Collection search — ILIKE over local `title`/`description` and
//! cached remote `title`/`summary`, gated by the same visibility rules
//! as the collections API. Trigram GIN indexes (migration 0076) serve
//! the local substring scans. Local rows are searched directly; remote
//! rows are the discovery cache, so a collection is searchable once
//! this instance has seen it (profile discovery, subscription or push).

use sqlx::PgPool;

use crate::collections::{
    access,
    model::{CollectionRow, RemoteCollectionRow},
    store,
};
use crate::Result;

use super::like_pattern;
use super::params::{QueryKind, SearchParams};

/// Candidate rows read per keyset page. Visibility is checked in Rust,
/// so a page of hidden collections costs another query, never a missed
/// match further down the list.
const CANDIDATE_BATCH: i64 = 100;

/// Text matches over collections the viewer may view. Other query
/// kinds cannot name a collection: FQN names an account, a hashtag
/// names a tag, and a URL is resolved through `resolve` (collection
/// document URLs are a follow-up there). Local hits come first, remote
/// hits fill the remainder, so `offset` pages the concatenation.
pub async fn search(
    db: &PgPool,
    viewer: Option<i64>,
    allowed: Option<&[String]>,
    params: &SearchParams,
    kind: &QueryKind,
) -> Result<(Vec<CollectionRow>, Vec<RemoteCollectionRow>)> {
    let QueryKind::Text(text) = kind else {
        return Ok((Vec::new(), Vec::new()));
    };
    // `like_pattern` escapes the text itself; pass it raw.
    let pattern = like_pattern(text, false);
    let limit = usize::try_from(params.limit).unwrap_or(40);
    let mut skipped = usize::try_from(params.offset).unwrap_or(usize::MAX);
    let mut local = Vec::new();
    let mut remote = Vec::new();

    let mut before_id = None;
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
            if skipped > 0 {
                skipped -= 1;
                continue;
            }
            if local.len() < limit {
                local.push(row);
            }
            if local.len() == limit {
                return Ok((local, remote));
            }
        }
        if exhausted {
            break;
        }
    }

    let mut before_id = None;
    loop {
        let candidates = store::search_remote_collections(
            db,
            &pattern,
            allowed,
            viewer,
            before_id,
            CANDIDATE_BATCH,
        )
        .await?;
        let exhausted = i64::try_from(candidates.len()).unwrap_or(0) < CANDIDATE_BATCH;
        before_id = candidates.last().map(|row| row.id);
        for row in candidates {
            let facts = store::remote_viewer_facts(db, &row, viewer).await?;
            if !access::can_view(&row.visibility_hint, facts) {
                continue;
            }
            if skipped > 0 {
                skipped -= 1;
                continue;
            }
            if local.len() + remote.len() < limit {
                remote.push(row);
            }
            if local.len() + remote.len() == limit {
                return Ok((local, remote));
            }
        }
        if exhausted {
            return Ok((local, remote));
        }
    }
}
