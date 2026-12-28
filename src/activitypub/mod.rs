//! ActivityPub federation via `pubby-sdk` — epic 06.
//!
//! [`ApContext`] is the shared state: a [`MultiActorHandler`] (instance
//! actor + per-username [`ActorResolver`]), the Postgres storage
//! adapter, the Redis-backed document cache and the job dispatcher.
//!
//! Routing: POST inboxes stay custom (validate → dedupe → enqueue → 202,
//! see [`inbox`]) so processing is durable; every GET goes through
//! pubby's `server::dispatch_multi` behind a thin axum adapter
//! ([`adapter`]) — actor documents, WebFinger, NodeInfo, host-meta,
//! outbox/followers/following and quote authorizations come for free.
//!
//! Requires the multi-thread tokio runtime: `ActivityPubStorage` and
//! the pubby callbacks are synchronous and bridge via `block_in_place`.

pub mod actors;
pub mod adapter;
pub mod c2s;
pub mod context;
pub mod delivery;
pub(crate) mod edge;
pub mod featured;
pub mod follows;
pub mod inbox;
pub mod incoming;
pub mod lookup;
pub mod moderation;
pub mod moderators;
pub mod nodeinfo;
pub mod outbox;
pub mod permalinks;
pub mod posts;
pub mod quote_policy;
pub(crate) mod remote_lists;
pub mod storage;
pub mod thread;
pub mod upcoming;
pub(crate) mod variants;

use std::sync::Arc;

use axum::Router;
use pubby_sdk::handlers::HandlerOptions;
use pubby_sdk::{ActivityPubHandler, DocumentCache, MultiActorHandler};
use sqlx::PgPool;

use crate::cache::Redis;
use crate::config::Config;
use crate::http::AppState;
use crate::jobs::Dispatcher;
use crate::Result;

use actors::HandlerCache;

/// Internals shared by the resolver and the pubby callbacks — kept
/// separate from [`ApContext`] so closures can capture an `Arc` without
/// creating a reference cycle through `multi`.
pub struct ApCore {
    /// PostgreSQL pool.
    pub db: PgPool,
    /// The storage adapter every handler shares.
    pub storage: Arc<storage::PgActivityPubStorage>,
    /// Redis-backed document cache for dereference endpoints.
    pub doc_cache: Arc<DocumentCache>,
    /// Effective configuration.
    pub config: Arc<Config>,
    /// Job enqueue access for callbacks (deliveries, side-effects).
    pub dispatcher: Dispatcher,
    /// Redis handle — the doc cache uses the sync client; timeline
    /// fan-out jobs and stream contexts need the async side too
    /// (epic 15).
    pub redis: crate::cache::Redis,
    /// Streaming event bus — `AppState`'s in the HTTP process, a
    /// detached one elsewhere (epic 15 publishes `update`/`delete`
    /// for remote materialization here).
    pub bus: crate::http::ws::EventBus,
    /// Public AP base URL (`federation.base_url` or
    /// `https://{instance.domain}`).
    pub base_url: String,
    /// Suspended domains (`domain_blocks`, `severity='suspend'`) as
    /// pubby's `blocked_instances` needs them — a `Vec` snapshot, so
    /// handlers built before a block lands keep the old list until
    /// [`crate::moderation::blocks::refresh_blocked`] re-reads the
    /// table and invalidates the handler cache. SQL-facing reads
    /// (inbox edge, timelines, search) are live and don't need it.
    pub blocked: std::sync::RwLock<Vec<String>>,
    /// The federation allowlist (`domain_allows` +
    /// `federation.allowed_instances`) as pubby's `allowed_instances`
    /// needs it — `None` when allowlist mode is off, `Some` when every
    /// non-listed domain is blocked. Refreshed alongside `blocked` by
    /// [`crate::moderation::blocks::refresh_blocked`].
    pub allowed: std::sync::RwLock<Option<Vec<String>>>,
    /// Fan-out failure tracking for activities a caller publishes and
    /// retries on failure (the import publication drain). `deliver_fn`
    /// cannot return errors (pubby's callback is `Fn(&str, &Value) ->
    /// ()`), so a failed `deliveries` ledger enqueue is recorded here
    /// and the caller checks it after `publish` returns.
    pub delivery_watch: DeliveryWatch,
}

impl ApCore {
    /// The storage as the pubby trait object handlers expect.
    pub fn storage_trait(&self) -> Arc<dyn pubby_sdk::ActivityPubStorage> {
        self.storage.clone()
    }
}

/// Per-activity fan-out failure markers. Only watched activities are
/// tracked, so ordinary publications never accumulate entries here.
#[derive(Default)]
pub struct DeliveryWatch(std::sync::Mutex<std::collections::HashMap<String, (usize, bool)>>);

impl DeliveryWatch {
    fn with<T>(
        &self,
        f: impl FnOnce(&mut std::collections::HashMap<String, (usize, bool)>) -> T,
    ) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Start tracking `activity_id` for the publish about to run.
    pub fn watch(&self, activity_id: &str) {
        self.with(|w| {
            w.entry(activity_id.to_string()).or_default().0 += 1;
        });
    }

    /// Record a failed ledger enqueue — a no-op unless watched.
    pub fn fail(&self, activity_id: &str) {
        self.with(|w| {
            if let Some(failed) = w.get_mut(activity_id) {
                failed.1 = true;
            }
        });
    }

    /// Stop tracking `activity_id`; `true` when a ledger enqueue failed
    /// while it was watched.
    pub fn unwatch(&self, activity_id: &str) -> bool {
        self.with(|w| {
            let Some((users, failed)) = w.get_mut(activity_id) else {
                return false;
            };
            let result = *failed;
            *users -= 1;
            if *users == 0 {
                w.remove(activity_id);
            }
            result
        })
    }
}

/// Federation shared state — `AppState.ap` is `Some` when
/// `federation.enabled`.
#[derive(Clone)]
pub struct ApContext {
    /// Instance actor + per-username resolver.
    pub multi: Arc<MultiActorHandler>,
    /// Shared internals (db, storage, cache, config, dispatcher).
    pub core: Arc<ApCore>,
    /// Per-username handler LRU.
    pub handlers: HandlerCache,
}

/// `HandlerOptions` for a per-user handler: shared options plus the
/// `on_activity`/`on_follow_response`/`on_interaction_received`
/// callbacks and the queued `DeliverFn` seam.
pub fn per_user_handler_options(core: &Arc<ApCore>) -> HandlerOptions {
    let blocked = core
        .blocked
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let allowed = core
        .allowed
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut options =
        actors::handler_options(&core.config, &core.doc_cache, blocked, allowed, None);
    options.deliver = Some(delivery::deliver_fn(core));
    options.on_activity = Some(incoming::on_activity_fn(core));
    options.on_interaction_received = Some(incoming::on_interaction_fn(core));
    options.follow_policy = Some(crate::moderation::blocks::silenced_follow_policy(core));
    options.quote_policy = Some(quote_policy::quote_policy_fn(core));
    options.on_quote_rejected = Some(quote_policy::on_quote_rejected_fn(core));
    options.on_quote_revoked = Some(quote_policy::on_quote_revoked_fn(core));
    options
}

/// Bind the per-actor `on_follow_response` — the callback fires with
/// only the remote target URL, so the local follower is captured here
/// (it is always the handler's own actor id).
pub fn bind_follow_response(
    options: &mut HandlerOptions,
    core: &Arc<ApCore>,
    local_actor_id: &str,
) {
    options.on_follow_response = Some(follows::on_follow_response_fn(core, local_actor_id));
}

/// `HandlerOptions` for the instance actor — same callbacks plus
/// `nodeinfo_stats` (the report lives on the instance actor's handler).
fn instance_handler_options(core: &Arc<ApCore>) -> HandlerOptions {
    let mut options = per_user_handler_options(core);
    options.nodeinfo_stats = Some(actors::nodeinfo_stats_fn(core.clone()));
    options.follow_policy = Some(Arc::new(|_: &str, _: &str| {
        Some(pubby_sdk::FollowPolicy::Accept)
    }));
    // The instance actor authors no statuses; keeping the shared policy
    // callback there would reject every request as unresolvable.
    options.quote_policy = Some(Arc::new(|_: &str, _: &str, _: &str| {
        Some(pubby_sdk::handlers::QuotePolicyDecision::Approve)
    }));
    options
}

/// Build [`ApContext`] at startup: storage, document cache, instance
/// actor, resolver and `MultiActorHandler`.
pub async fn build(
    config: &Config,
    pool: &PgPool,
    redis: &Redis,
    dispatcher: &Dispatcher,
    bus: &crate::http::ws::EventBus,
) -> Result<ApContext> {
    let base_url = federation_base_url(config);
    // The allowlist/blocklist mutual exclusion is a boot-time
    // invariant: an allowlist makes every non-listed domain fully
    // defederated, so `domain_blocks` rows could never take effect.
    // Failing here (serve *and* worker) exits the process with a
    // clear message instead of silently ignoring one of the lists.
    crate::moderation::allowlist::ensure_no_ambiguous_configuration(pool, config).await?;
    let shared_config = Arc::new(config.clone());
    let storage = Arc::new(storage::PgActivityPubStorage::new(
        pool.clone(),
        shared_config.clone(),
        dispatcher.clone(),
    ));
    let doc_cache = Arc::new(DocumentCache::new(
        Some(Arc::new(pubby_sdk::RedisDocumentStore::with_prefix(
            redis.client().clone(),
            format!("{}:ap:", redis.prefix()),
        ))),
        pubby_sdk::cache::DEFAULT_MAX_ENTRIES,
        60.0,
        pubby_sdk::cache::DEFAULT_MISS_TTL,
        pubby_sdk::cache::DEFAULT_STALE_FACTOR,
        Some(30.0),
    ));
    let core = Arc::new(ApCore {
        db: pool.clone(),
        storage,
        doc_cache,
        config: shared_config,
        dispatcher: dispatcher.clone(),
        redis: redis.clone(),
        bus: bus.clone(),
        base_url: base_url.clone(),
        blocked: std::sync::RwLock::new(moderation::blocked_domains(pool, config).await?),
        allowed: std::sync::RwLock::new({
            let list = moderation::allowed_domains(pool, config).await?;
            (!list.is_empty()).then_some(list)
        }),
        delivery_watch: DeliveryWatch::default(),
    });

    let instance_actor = actors::ensure_instance_actor(pool, &base_url, config, dispatcher).await?;
    let mut instance_options = instance_handler_options(&core);
    bind_follow_response(&mut instance_options, &core, &instance_actor.actor_id);
    let instance = actors::handler_for(
        core.storage_trait(),
        config,
        &base_url,
        &instance_actor,
        "/ap/actor",
        instance_options,
        pool,
    )?
    .ok_or_else(|| crate::Error::Internal("instance actor provisioning failed".to_string()))?;

    let handlers = actors::HandlerCache::default();
    let resolver = actors::make_resolver(core.clone(), handlers.clone());
    let multi = Arc::new(actors::build_multi(
        instance,
        resolver,
        &config.instance.domain,
    ));

    Ok(ApContext {
        multi,
        core,
        handlers,
    })
}

/// Remote actor rows whose `actor_cache` is older than this are
/// treated as stale — profile reads enqueue a `RemoteActorFetch`
/// (`http::api::v1::accounts::maybe_refresh_remote`) and the
/// `remote_actor_refresh_schedule` sweep uses the same window.
pub const REMOTE_ACTOR_STALE_SECONDS: i64 = 24 * 60 * 60;

/// A remote actor confirmed gone (404/410, or an unfetchable URL) is
/// re-probed after this window instead of the normal stale cadence —
/// restores happen, but probing a dead actor every cycle is a wasted
/// retry storm. Stamped as the `actor_gone` `remote_network_syncs`
/// marker by `RemoteActorFetch`.
pub const GONE_RECHECK_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Whether `domain` names this instance — `instance.domain` (the
/// WebFinger identity) or the [`federation_base_url`] host (domain-split
/// deployments where the AP origin differs). Case-insensitive. Remote
/// materialization must never fabricate `accounts` rows with this
/// domain — those identities are local (`domain IS NULL`).
pub fn own_domain(config: &Config, domain: &str) -> bool {
    domain.eq_ignore_ascii_case(&config.instance.domain)
        || url::Url::parse(&federation_base_url(config))
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .is_some_and(|host| host.eq_ignore_ascii_case(domain))
}

/// The effective public base URL: `federation.base_url` when set,
/// otherwise `https://{instance.domain}` (trimmed).
pub fn federation_base_url(config: &Config) -> String {
    config
        .federation
        .base_url
        .clone()
        .unwrap_or_else(|| format!("https://{}", config.instance.domain))
        .trim_end_matches('/')
        .to_string()
}

/// Register the real federation job handlers, replacing the stubs for
/// `FederationDelivery`/`FederationIncoming`/`RemoteActorFetch`.
///
/// `RemoteActorFetch` gets its real handler (refresh `actor_cache` +
/// `accounts`) via [`incoming`]; the other two are the inbound and
/// outbound pipelines.
pub fn register_handlers(registry: &mut crate::jobs::Registry, ctx: &ApContext) {
    registry.register(
        crate::jobs::JobKind::FederationIncoming,
        incoming::FederationIncomingJob::new(ctx.clone()),
    );
    registry.register(
        crate::jobs::JobKind::FederationDelivery,
        delivery::FederationDeliveryJob::new(ctx.clone()),
    );
    registry.register(
        crate::jobs::JobKind::RemoteActorFetch,
        incoming::RemoteActorFetchJob::new(ctx.clone()),
    );
    registry.register(
        crate::jobs::JobKind::RemoteActorResolve,
        incoming::RemoteActorResolveJob::new(ctx.clone()),
    );
    registry.register(
        crate::jobs::JobKind::FederationDeliverySweep,
        delivery::FederationDeliverySweepJob,
    );
    // Thread expansion — the `/context` continuation and the
    // followed-author ancestor-path job.
    thread::register(registry, ctx);
}

/// Build the federation router. Merged in [`crate::http::build_router`]
/// when `federation.enabled`; the AP surface lives outside `/api` and is
/// excluded from the OpenAPI document.
pub fn router(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    use axum::routing::{get, post};

    let serve = |s: &Arc<AppState>| {
        let s = s.clone();
        move |req| adapter::serve(s.clone(), req)
    };
    Router::new()
        // POST inboxes: custom durable pipeline (not dispatch_multi —
        // pubby would process inline on the runtime thread). The
        // unprefixed aliases match software that assumes the AP inbox
        // lives at `https://domain/inbox` (e.g. BirdsiteLive posts
        // Accept/Reject there).
        .route("/ap/inbox", post(inbox::post_shared))
        .route("/inbox", post(inbox::post_shared))
        .route("/ap/users/{username}/inbox", post(inbox::post_per_user))
        // The instance actor's personal inbox — the actor document
        // advertises it, and relays that answer our FEP-ae0c Follow
        // handshake deliver their Accept there (yukimochi Activity-Relay
        // auto-accepts to `actor.inbox`, not the shared inbox). Without
        // this route those Accepts 405 and the subscription stays
        // `requested` forever while the relay already forwards content.
        .route("/ap/actor/inbox", post(inbox::post_shared))
        // C2S outbox — authenticated AP writes (Fedifox). Shares the
        // inbox bucket: it's the same untrusted-write surface.
        .route("/ap/users/{username}/outbox", post(c2s::post_outbox))
        .route_layer(crate::http::middleware::ratelimit::layer(
            state,
            "federation_inbox",
        ))
        // Status object documents — visibility-scoped, custom handler
        // (registered before the dispatch_multi catch-all).
        .route(
            "/ap/users/{username}/statuses/{id}",
            get(posts::serve_object),
        )
        // Featured (pinned) collection — pubby serves an empty one
        // (registered before the dispatch_multi catch-all).
        .route(
            "/ap/users/{username}/collections/featured",
            get(featured::serve_featured),
        )
        // FEP-8a8e upcoming-events collection (§16) — pubby has no
        // route for this path.
        .route(
            "/ap/users/{username}/collections/upcoming_events",
            get(upcoming::serve_upcoming_events),
        )
        // FEP-1b12 group moderators collection — public, groups only.
        .route(
            "/ap/users/{username}/collections/moderators",
            get(moderators::serve_moderators),
        )
        // User-curated collections: the public index advertised on the
        // actor, then individual collection documents and pages.
        .route(
            "/ap/users/{username}/collections",
            get(crate::collections::serve::serve_collections_index),
        )
        .route(
            "/ap/users/{username}/collections/{id}",
            get(crate::collections::serve::serve_collection),
        )
        // FEP-8a8e attendees/organizers collections — custom handlers
        // (attendees_visibility gating isn't expressible in pubby's
        // static collection config).
        .route(
            "/ap/users/{username}/statuses/{id}/attendees",
            get(posts::serve_event_collection),
        )
        .route(
            "/ap/users/{username}/statuses/{id}/organizers",
            get(posts::serve_event_collection),
        )
        // Every GET under /ap/* fans into dispatch_multi.
        .route("/ap/{*rest}", get(serve(state)))
        // Well-known + nodeinfo endpoints.
        .route("/.well-known/webfinger", get(serve(state)))
        .route("/.well-known/nodeinfo", get(serve(state)))
        .route("/.well-known/host-meta", get(serve(state)))
        .route("/.well-known/host-meta.json", get(serve(state)))
        .route("/nodeinfo/{version}", get(serve(state)))
}

/// Convenience for tests and future call sites: the resolved handler
/// for `username` (`None` for unknown users).
pub fn handler_for_username(
    ctx: &ApContext,
    username: &str,
) -> Result<Option<Arc<ActivityPubHandler>>> {
    ctx.multi
        .for_username(username)
        .map_err(|e| crate::Error::Internal(format!("resolver failed: {e}")))
}

#[cfg(test)]
mod delivery_watch_tests {
    use super::DeliveryWatch;

    #[test]
    fn overlapping_watchers_preserve_failures_until_the_last_unwatch() {
        let watch = DeliveryWatch::default();
        watch.watch("activity");
        watch.fail("activity");
        watch.watch("activity");
        assert!(watch.unwatch("activity"));
        watch.fail("activity");
        assert!(watch.unwatch("activity"));
        watch.watch("activity");
        assert!(!watch.unwatch("activity"));
    }

    #[test]
    fn only_watched_activities_record_ledger_failures() {
        let watch = DeliveryWatch::default();
        watch.fail("https://yonder.test/unwatched#1");
        watch.watch("https://yonder.test/import#1");
        watch.fail("https://yonder.test/import#1");
        assert!(watch.unwatch("https://yonder.test/import#1"));
        assert!(!watch.unwatch("https://yonder.test/unwatched#1"));
    }

    #[test]
    fn a_clean_publish_reports_no_failure_and_forgets_the_watch() {
        let watch = DeliveryWatch::default();
        watch.watch("https://yonder.test/import#2");
        assert!(!watch.unwatch("https://yonder.test/import#2"));
        watch.fail("https://yonder.test/import#2");
        assert!(!watch.unwatch("https://yonder.test/import#2"));
    }
}
