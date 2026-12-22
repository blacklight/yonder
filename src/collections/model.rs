//! Row models and wire entities for collections.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

/// Maximum number of collection items replicated in one pull or pushed
/// lifecycle document. Receivers apply the same cap to inbound membership.
pub(crate) const REPLICATION_ITEM_CAP: usize = 200;

/// A local `collections` row.
#[derive(Debug, Clone)]
pub struct CollectionRow {
    pub id: i64,
    pub account_id: i64,
    pub title: String,
    pub description: Option<String>,
    pub visibility: String,
    pub curation: String,
    pub sensitive: bool,
    pub published_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Viewer- and deployment-dependent fields of the collection API
/// entity. The store row cannot know the rendered owner account or the
/// instance base URL, so the HTTP layer supplies them here.
#[derive(Debug, Clone, Default)]
pub struct CollectionViewerState {
    /// The viewer-dependent owner account entity.
    pub account: Value,
    /// Canonical local ActivityPub URI, when federation is enabled.
    pub uri: Option<String>,
    /// The viewer's subscription transport (`yonder`/`actor`/`pull`).
    pub subscribed: Option<String>,
}

impl CollectionRow {
    /// The collection entity shape consumed by the API. `viewer_state`
    /// carries the parts only the HTTP layer can render (the owner
    /// account entity and canonical URI) plus the viewer's subscription.
    pub fn entity(&self, items_count: i64, viewer_state: CollectionViewerState) -> Value {
        let mut entity = json!({
            "id": self.id.to_string(),
            "title": self.title,
            "description": self.description,
            "visibility": self.visibility,
            "curation": self.curation,
            "sensitive": self.sensitive,
            "items_count": items_count,
            "created_at": self.created_at.to_rfc3339(),
            "updated_at": self.updated_at.to_rfc3339(),
            "account": viewer_state.account,
            "source": "local",
            "subscribed": viewer_state.subscribed,
        });
        if let Some(uri) = viewer_state.uri {
            entity["uri"] = Value::String(uri);
        }
        entity
    }
}

/// A `collection_items` row.
#[derive(Debug, Clone)]
pub struct CollectionItemRow {
    pub collection_id: i64,
    pub status_id: i64,
    pub added_by_account_id: i64,
    pub added_at: DateTime<Utc>,
    pub state: String,
}

/// A `collection_follows` row.
#[derive(Debug, Clone)]
pub struct CollectionFollowRow {
    pub id: i64,
    pub account_id: i64,
    pub collection_id: Option<i64>,
    pub remote_collection_id: Option<i64>,
    pub transport: String,
    pub accepted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// A cached remote collection document.
#[derive(Debug, Clone)]
pub struct RemoteCollectionRow {
    pub id: i64,
    pub uri: String,
    pub owner_account_id: i64,
    pub doc_type: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub sensitive: bool,
    pub visibility_hint: String,
    pub total_items: Option<i32>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub etag: Option<String>,
    pub remote_updated: Option<DateTime<Utc>>,
    pub remote_hash: Option<String>,
}

/// One item in a cached remote collection document.
#[derive(Debug, Clone)]
pub struct RemoteCollectionItemRow {
    pub remote_collection_id: i64,
    pub status_id: Option<i64>,
    pub remote_status_uri: String,
    pub position: i32,
    /// The item joined a subscribed collection by a pushed document and
    /// still owes its subscribers a boost, once its status materializes.
    pub boost_pending: bool,
}

/// A collection target, local by id or remote by canonical URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionRef {
    Local(i64),
    Remote(String),
}

/// Collection lifecycle activity kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Create,
    Update,
    Delete,
}
