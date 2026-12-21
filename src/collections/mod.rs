//! User-curated collections of posts.
//!
//! The module is split into a row model and store, pure access rules,
//! AP document serving, outbound federation, subscriptions, transition
//! jobs and remote ingest. Feature behaviour is gated by
//! `collections.enabled`; schema and inert job registrations exist even
//! when the gate is off.

pub mod access;
pub mod federation;
pub mod follows;
pub mod ingest;
pub mod jobs;
pub mod model;
pub mod serve;
pub mod store;

/// Register every collection job handler. `ap` is optional because the
/// worker registry is built even when federation is disabled; the real
/// handlers degrade to local/no-op work in that case.
pub fn register_jobs(
    registry: &mut crate::jobs::Registry,
    ap: Option<&crate::activitypub::ApContext>,
) {
    let ap = ap.cloned();
    registry.register(
        crate::jobs::JobKind::CollectionUpdateDebounce,
        federation::UpdateDebounceJob::new(ap.clone()),
    );
    registry.register(
        crate::jobs::JobKind::CollectionReconcile,
        jobs::ReconcileJob::new(ap.clone()),
    );
    registry.register(
        crate::jobs::JobKind::CollectionFollowersSweep,
        jobs::FollowersSweepJob::new(ap.clone()),
    );
    registry.register(
        crate::jobs::JobKind::CollectionPullRefresh,
        ingest::PullRefreshJob::new(ap.clone()),
    );
    registry.register(
        crate::jobs::JobKind::CollectionInbound,
        ingest::InboundJob::new(ap),
    );
}
