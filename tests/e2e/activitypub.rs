//! Federation integration tests: the Postgres `ActivityPubStorage`
//! adapter, actor provisioning and the `MultiActorHandler` plumbing,
//! run against a real Postgres in a testcontainer.
//!
//! Skipped (with a message, never silently green) when no
//! Docker-compatible container runtime is reachable.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use pubby_sdk::{
    Activity, ActivityDisposition, ActivityPubStorage, FollowRequest, Follower, Interaction,
    InteractionStatus, InteractionType,
};
use redis::AsyncCommands;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use yonder::activitypub::storage::PgActivityPubStorage;
use yonder::activitypub::{self, actors};
use yonder::cache::Redis;
use yonder::config::Config;
use yonder::http::AppState;
use yonder::jobs::{Dispatcher, JobContext, JobEnvelope, JobHandler, JobKind};
use yonder::social;

use crate::harness;

const BASE: &str = "http://127.0.0.1:4000";

async fn test_pool() -> Option<PgPool> {
    let infra = harness::infra().await?;
    Some(harness::provision_db(infra, &harness::test_slug()).await)
}

/// `PgActivityPubStorage` carries a job `Dispatcher` for the search-index
/// sync hooks — provision a scoped Redis namespace like `test_state`.
async fn test_storage(pool: PgPool) -> PgActivityPubStorage {
    let infra = harness::infra().await.unwrap();
    let mut config = Config::default();
    let redis = harness::scoped_redis(infra, &mut config.redis, &harness::test_slug()).await;
    let dispatcher = Dispatcher::new(&redis, &config.jobs);
    PgActivityPubStorage::new(pool, Arc::new(config), dispatcher)
}

/// Seed a provisioned local actor named `username` and return it.
async fn seed_actor(pool: &PgPool, username: &str) -> actors::LocalActor {
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO accounts (domain, username, actor_id) \
         VALUES (NULL, $1, '') RETURNING id",
    )
    .bind(username)
    .fetch_one(pool)
    .await
    .unwrap();
    let (_, updated) = actors::provision_local_actor(pool, BASE, id, username)
        .await
        .unwrap();
    assert!(updated, "fresh account should provision");
    actors::load_local_actor(pool, username)
        .await
        .unwrap()
        .unwrap()
}

/// A remote actor row, minimal.
async fn seed_remote(pool: &PgPool, actor_id: &str, username: &str) {
    sqlx::query(
        "INSERT INTO accounts (domain, username, actor_id, url, inbox) \
         VALUES ('remote.example', $1, $2, $2, 'https://remote.example/inbox') \
         ON CONFLICT (actor_id) DO NOTHING",
    )
    .bind(username)
    .bind(actor_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Cache the actor document pubby's recipient collector reads when fanning
/// out a directed activity. Without it the collector would try live HTTP.
async fn seed_remote_document(pool: &PgPool, actor_id: &str) {
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data) VALUES ($1, $2) \
         ON CONFLICT (actor_id) DO UPDATE SET actor_data = EXCLUDED.actor_data",
    )
    .bind(actor_id)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": actor_id.rsplit('/').next().unwrap_or("remote"),
        "inbox": "https://remote.example/inbox",
    }))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_0009_adds_federation_columns() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let has_key: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'accounts' AND column_name = 'private_key_pem')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_key);
    let has_qa: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.tables \
         WHERE table_name = 'quote_authorizations')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_qa);
    let has_processed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'activities' AND column_name = 'processed_at')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_processed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provision_local_actor_sets_identity_and_key() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let actor = seed_actor(&pool, "alice").await;
    assert_eq!(actor.actor_id, format!("{BASE}/ap/users/alice"));
    let pem = actor.private_key_pem.expect("provisioned key");
    assert!(pem.contains("PRIVATE KEY"));
    // Re-provisioning keeps the same key (no silent rekey) and reports
    // the stored identity with `updated=false`.
    let before = pem.clone();
    let (actor_id, updated) = actors::provision_local_actor(&pool, BASE, actor.id, "alice")
        .await
        .unwrap();
    assert!(!updated);
    assert_eq!(actor_id, actor.actor_id);
    let after = actors::load_local_actor(&pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .private_key_pem
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_follower_roundtrip_and_scoping() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let bob = seed_actor(&pool, "bob").await;
    let storage = test_storage(pool.clone()).await;
    let remote = "https://remote.example/ap/users/carol";

    for target in [&alice.actor_id, &bob.actor_id] {
        storage
            .store_follower(&Follower {
                actor_id: remote.to_string(),
                inbox: "https://remote.example/inbox".into(),
                shared_inbox: String::new(),
                followed_at: None,
                actor_data: Map::new(),
                target_actor_id: target.clone(),
            })
            .unwrap();
    }

    // Scoped reads don't leak across actors.
    let alice_followers = storage.get_followers(Some(&alice.actor_id)).unwrap();
    assert_eq!(alice_followers.len(), 1);
    assert_eq!(alice_followers[0].target_actor_id, alice.actor_id);
    let all = storage.get_followers(None).unwrap();
    assert_eq!(all.len(), 2);

    // Undo Follow for one target leaves the other intact.
    storage.remove_follower(remote, &alice.actor_id).unwrap();
    assert_eq!(
        storage.get_followers(Some(&alice.actor_id)).unwrap().len(),
        0
    );
    assert_eq!(storage.get_followers(Some(&bob.actor_id)).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_get_following_returns_accepted_outbound() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let remote = "https://remote.example/ap/users/dave";
    seed_remote(&pool, remote, "dave").await;
    let storage = test_storage(pool.clone()).await;

    assert!(storage
        .get_following(&alice.actor_id, 10, 0)
        .unwrap()
        .is_empty());
    // A local→remote follows row = accepted outbound follow.
    sqlx::query(
        "INSERT INTO follows (account_id, target_account_id) \
         SELECT la.id, ra.id FROM accounts la, accounts ra \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(remote)
    .execute(&pool)
    .await
    .unwrap();
    let following = storage.get_following(&alice.actor_id, 10, 0).unwrap();
    assert_eq!(following, vec![remote.to_string()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_follow_request_lifecycle() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let storage = test_storage(pool.clone()).await;
    let remote = "https://remote.example/ap/users/erin";

    let request = FollowRequest {
        actor_id: remote.to_string(),
        target_actor_id: alice.actor_id.clone(),
        inbox: "https://remote.example/inbox".into(),
        shared_inbox: String::new(),
        actor_data: Map::new(),
        activity: json!({"type": "Follow", "actor": remote})
            .as_object()
            .unwrap()
            .clone(),
        requested_at: None,
    };
    storage.store_follow_request(&request).unwrap();
    let pending = storage.get_follow_requests(Some(&alice.actor_id)).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].actor_id, remote);
    assert!(storage
        .get_follow_request(remote, &alice.actor_id)
        .unwrap()
        .is_some());
    assert!(storage
        .remove_follow_request(remote, &alice.actor_id)
        .unwrap());
    assert!(storage
        .get_follow_requests(Some(&alice.actor_id))
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_activities_scoping() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let bob = seed_actor(&pool, "bob").await;
    let storage = test_storage(pool.clone()).await;

    storage
        .store_activity(
            &format!("{}/activities/1", alice.actor_id),
            &json!({"type": "Create", "actor": alice.actor_id, "object": {"id": "o1"}}),
        )
        .unwrap();
    storage
        .store_activity(
            &format!("{}/activities/2", bob.actor_id),
            &json!({"type": "Like", "actor": bob.actor_id}),
        )
        .unwrap();

    let all = storage.get_activities(50, 0).unwrap();
    assert_eq!(all.len(), 2);
    let alice_acts = storage
        .get_activities_for_actor(&alice.actor_id, 50, 0)
        .unwrap();
    assert_eq!(alice_acts.len(), 1);
    assert_eq!(alice_acts[0]["type"], "Create");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_interactions_and_mentions() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let storage = test_storage(pool.clone()).await;

    let mut i = Interaction::new(
        "https://remote.example/ap/users/fred",
        &alice.actor_id,
        InteractionType::Like,
    );
    i.object_id = "https://remote.example/objects/1".into();
    i.mentioned_actors = vec![alice.actor_id.clone()];
    storage.store_interaction(&i).unwrap();

    let likes = storage
        .get_interactions(
            &alice.actor_id,
            Some(InteractionType::Like),
            InteractionStatus::Confirmed,
        )
        .unwrap();
    assert_eq!(likes.len(), 1);
    assert_eq!(likes[0].mentioned_actors, vec![alice.actor_id.clone()]);

    let mentioned = storage
        .get_interactions_mentioning(&alice.actor_id, None, InteractionStatus::Confirmed)
        .unwrap();
    assert_eq!(mentioned.len(), 1);

    storage
        .delete_interaction(&i.source_actor_id, &alice.actor_id, InteractionType::Like)
        .unwrap();
    assert!(storage
        .get_interactions(
            &alice.actor_id,
            Some(InteractionType::Like),
            InteractionStatus::Confirmed
        )
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_actor_cache_and_quote_authorizations() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let storage = test_storage(pool.clone()).await;

    let doc = json!({"id": "https://remote.example/ap/users/greg", "type": "Person"});
    storage
        .cache_remote_actor("https://remote.example/ap/users/greg", &doc, None)
        .unwrap();
    let cached = storage
        .get_cached_actor("https://remote.example/ap/users/greg", 3600.0)
        .unwrap()
        .expect("fresh cache entry");
    assert_eq!(cached["type"], "Person");

    // The cache write also projects the document into `accounts` — a
    // cache hit must not leave the profile as a bare stub waiting on
    // `RemoteActorFetch`.
    let (username, actor_data): (String, Value) =
        sqlx::query_as("SELECT username, actor_data FROM accounts WHERE actor_id = $1")
            .bind("https://remote.example/ap/users/greg")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(username, "greg");
    assert_eq!(actor_data["type"], "Person");
    // A zero max-age always misses.
    assert!(storage
        .get_cached_actor("https://remote.example/ap/users/greg", 0.0)
        .unwrap()
        .is_none());

    let auth = json!({"type": "QuoteAuthorization", "id": "auth-1"});
    storage.store_quote_authorization("auth-1", &auth).unwrap();
    assert_eq!(
        storage.get_quote_authorization("auth-1").unwrap().unwrap(),
        auth
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_actor_ed25519_key_is_stable_backfilled_and_advertised() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let ed_pem = alice
        .ed25519_private_key_pem
        .clone()
        .expect("provisioned actors carry an ed25519 key");
    assert!(ed_pem.contains("PRIVATE KEY"));

    // Rows provisioned before migration 0053 have no Ed25519 key yet:
    // the first load backfills it, and later loads keep the same key.
    sqlx::query("UPDATE accounts SET ed25519_private_key_pem = NULL WHERE id = $1")
        .bind(alice.id)
        .execute(&pool)
        .await
        .unwrap();
    let backfilled = actors::load_local_actor(&pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .ed25519_private_key_pem
        .expect("backfilled on load");
    let again = actors::load_local_actor(&pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .ed25519_private_key_pem;
    assert_eq!(again.as_deref(), Some(backfilled.as_str()));

    let storage: Arc<dyn ActivityPubStorage> = Arc::new(test_storage(pool.clone()).await);
    let actor = actors::load_local_actor(&pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let handler = actors::handler_for(
        storage,
        &Config::default(),
        BASE,
        &actor,
        &actors::actor_path("alice"),
        pubby_sdk::handlers::HandlerOptions::default(),
        &pool,
    )
    .unwrap()
    .expect("handler for provisioned actor");
    let doc: Value = handler.get_actor_document();
    let key = &doc["additionalPublicKeys"][0];
    assert_eq!(key["id"], format!("{BASE}/ap/users/alice#ed25519-key"));
    assert_eq!(key["owner"], format!("{BASE}/ap/users/alice"));
    assert!(key["publicKeyPem"]
        .as_str()
        .unwrap()
        .starts_with("-----BEGIN PUBLIC KEY-----"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_instance_actor_is_idempotent() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut config = Config::default();
    let infra = harness::infra().await.unwrap();
    let redis = harness::scoped_redis(infra, &mut config.redis, &harness::test_slug()).await;
    let dispatcher = Dispatcher::new(&redis, &config.jobs);
    let first = actors::ensure_instance_actor(&pool, BASE, &config, &dispatcher)
        .await
        .unwrap();
    assert_eq!(first.username, actors::INSTANCE_USERNAME);
    assert!(first.private_key_pem.is_some());
    let second = actors::ensure_instance_actor(&pool, BASE, &config, &dispatcher)
        .await
        .unwrap();
    assert_eq!(first.private_key_pem, second.private_key_pem);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_doc_advertises_per_actor_endpoints() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut alice = seed_actor(&pool, "alice").await;
    alice.banner_path = Some("headers/test.png".into());
    let storage: Arc<dyn ActivityPubStorage> = Arc::new(test_storage(pool.clone()).await);
    let handler = actors::handler_for(
        storage,
        &Config::default(),
        BASE,
        &alice,
        &actors::actor_path("alice"),
        pubby_sdk::handlers::HandlerOptions::default(),
        &pool,
    )
    .unwrap()
    .expect("handler for provisioned actor");
    let doc: Value = handler.get_actor_document();
    assert_eq!(doc["id"], format!("{BASE}/ap/users/alice"));
    assert_eq!(doc["inbox"], format!("{BASE}/ap/users/alice/inbox"));
    assert_eq!(doc["outbox"], format!("{BASE}/ap/users/alice/outbox"));
    assert_eq!(doc["followers"], format!("{BASE}/ap/users/alice/followers"));
    assert_eq!(doc["following"], format!("{BASE}/ap/users/alice/following"));
    assert_eq!(doc["endpoints"]["sharedInbox"], format!("{BASE}/ap/inbox"));
    assert_eq!(
        doc["publicKey"]["id"],
        format!("{BASE}/ap/users/alice#main-key")
    );
    // The banner federates as `image` (Mastodon's profile header).
    assert_eq!(doc["image"]["type"], "Image");
    assert!(doc["image"]["url"]
        .as_str()
        .unwrap()
        .ends_with("/headers/test.png"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_doc_links_bio_hashtags_and_emits_tag() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO custom_emojis (shortcode, image_path) VALUES \
         ('arch', 'emoji/arch.png'), ('tools', 'emoji/tools.png')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut alice = seed_actor(&pool, "alice").await;
    alice.display_name = Some("Alice :arch:".into());
    alice.bio = Some("I post about #Yonder, #FOSS and #Scheinkünstler :arch:".into());
    // A shortcode used only in a field *name* still needs its `Emoji`
    // tag — remote instances expand `attachment.name` from `tag`.
    alice.profile_fields = json!([{ "name": ":tools: toolbox", "value": "https://tools.example" }]);
    let storage: Arc<dyn ActivityPubStorage> = Arc::new(test_storage(pool.clone()).await);
    let handler = actors::handler_for(
        storage,
        &Config::default(),
        BASE,
        &alice,
        &actors::actor_path("alice"),
        pubby_sdk::handlers::HandlerOptions::default(),
        &pool,
    )
    .unwrap()
    .expect("handler for provisioned actor");
    let doc: Value = handler.get_actor_document();
    // Bio hashtags must link to absolute /tags/ URLs — remote instances
    // strip relative hrefs.
    let summary = doc["summary"].as_str().unwrap();
    assert!(
        summary.contains(&format!(
            r#"<a href="{BASE}/tags/yonder" rel="tag">#Yonder</a>"#
        )),
        "{summary}"
    );
    // Non-ASCII names linkify too (Mastodon's `HASHTAG_NAME_PAT`), and
    // their href is percent-encoded as one path segment.
    assert!(
        summary.contains(&format!(
            r#"<a href="{BASE}/tags/scheink%C3%BCnstler" rel="tag">#Scheinkünstler</a>"#
        )),
        "{summary}"
    );
    // `tag` carries a Hashtag entry per bio hashtag (deduplicated) and
    // an Emoji entry per `:code:` used in name/bio/fields — remote
    // instances render profile emojis from it.
    let tags = doc["tag"].as_array().expect("actor tag array");
    let hashtag_names: Vec<&str> = tags
        .iter()
        .filter(|t| t["type"] == "Hashtag")
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        hashtag_names,
        ["#yonder", "#foss", "#scheinkünstler"],
        "{tags:?}"
    );
    let emoji: Vec<&Value> = tags.iter().filter(|t| t["type"] == "Emoji").collect();
    assert_eq!(emoji.len(), 2, "{tags:?}");
    let mut emoji_names: Vec<&str> = emoji.iter().filter_map(|t| t["name"].as_str()).collect();
    emoji_names.sort();
    assert_eq!(emoji_names, [":arch:", ":tools:"]);
    assert_eq!(emoji[0]["icon"]["type"], "Image");
    assert!(emoji[0]["icon"]["url"].as_str().unwrap().contains(".png"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderation_domain_block_merge() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('evil.example', 'suspend')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('quiet.example', 'silence')")
        .execute(&pool)
        .await
        .unwrap();
    let config = yonder::config::Config::default();
    let blocked = yonder::activitypub::moderation::blocked_domains(&pool, &config)
        .await
        .unwrap();
    assert_eq!(blocked, vec!["evil.example".to_string()]);
    assert!(
        yonder::activitypub::moderation::is_blocked(&pool, &config, "evil.example")
            .await
            .unwrap()
    );
    assert!(
        !yonder::activitypub::moderation::is_blocked(&pool, &config, "quiet.example")
            .await
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moderation_allowlist_merge() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    // A `domain_allows` row puts the instance in allowlist mode: only
    // listed domains federate, everything else is transport-blocked.
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&pool)
        .await
        .unwrap();
    let config = yonder::config::Config::default();
    assert!(
        !yonder::activitypub::moderation::is_blocked(&pool, &config, "friend.example")
            .await
            .unwrap()
    );
    assert!(
        yonder::activitypub::moderation::is_blocked(&pool, &config, "stranger.example")
            .await
            .unwrap()
    );

    // The config key merges with the stored rows.
    let mut config = yonder::config::Config::default();
    config.federation.allowed_instances = vec!["https://Neighbor.example:443/x".into()];
    assert!(
        !yonder::activitypub::moderation::is_blocked(&pool, &config, "NEIGHBOR.example")
            .await
            .unwrap()
    );
    assert!(
        !yonder::activitypub::moderation::is_blocked(&pool, &config, "friend.example")
            .await
            .unwrap()
    );
    assert!(
        yonder::activitypub::moderation::is_blocked(&pool, &config, "stranger.example")
            .await
            .unwrap()
    );

    // An active allowlist by itself is a valid federation mode, not a
    // boot-time conflict.
    let infra = harness::infra().await.unwrap();
    let mut redis_config = config.redis.clone();
    let redis = harness::scoped_redis(
        infra,
        &mut redis_config,
        &format!("{}-allowlist", harness::test_slug()),
    )
    .await;
    let dispatcher = yonder::jobs::Dispatcher::new(&redis, &config.jobs);
    let bus = yonder::http::ws::EventBus::default();
    assert!(
        yonder::activitypub::build(&config, &pool, &redis, &dispatcher, &bus)
            .await
            .is_ok()
    );

    // The two lists are mutually exclusive: an active allowlist plus a
    // `domain_blocks` row is a boot-time error that tells the operator
    // which side to remove.
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('evil.example', 'suspend')")
        .execute(&pool)
        .await
        .unwrap();
    let err = match yonder::activitypub::build(&config, &pool, &redis, &dispatcher, &bus).await {
        Ok(_) => panic!("conflicting lists must not boot"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("mutually exclusive")
            && message.contains("remove either")
            && message.contains("domain_blocks"),
        "unexpected boot error: {message}"
    );
}

// ---------- Route / worker / on_activity coverage ----------

/// Fresh per-test database + Redis namespace on the shared
/// containers, a built `ApContext` and the full `AppState` — the
/// pieces the route and job tests need.
async fn test_state() -> Option<Arc<AppState>> {
    let infra = harness::infra().await?;
    let slug = harness::test_slug();
    let pool = harness::provision_db(infra, &slug).await;
    let mut config = Config::default();
    let redis = harness::scoped_redis(infra, &mut config.redis, &slug).await;
    config.federation.enabled = true;
    config.federation.base_url = Some(BASE.to_string());
    config.federation.allow_private_targets = true;
    let dispatcher = Dispatcher::new(&redis, &config.jobs);
    let mut state = AppState::new(config, pool, redis);
    let ap = activitypub::build(
        state.config().as_ref(),
        &state.db,
        &state.redis,
        &dispatcher,
        &state.bus,
    )
    .await
    .unwrap();
    state.ap = Some(ap);
    Some(Arc::new(state))
}

fn job_ctx(state: &AppState) -> JobContext {
    JobContext {
        db: state.db.clone(),
        redis: state.redis.clone(),
        config: state.config().clone(),
        media: state.media.clone(),
    }
}

fn ap_router(state: &Arc<AppState>) -> axum::Router {
    activitypub::router(state).with_state(state.clone())
}

async fn post(app: &axum::Router, path: &str, body: Vec<u8>) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/activity+json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// A remote signer: an RSA keypair plus the cached actor document
/// pubby's key resolution reads, so receipt-time inbox verification
/// stays inside the test process.
struct TestSigner {
    actor_id: String,
    key_id: String,
    private_key: rsa::RsaPrivateKey,
}

async fn seed_signer(pool: &PgPool, username: &str) -> TestSigner {
    let actor_id = format!("https://remote.example/users/{username}");
    let key_id = format!("{actor_id}#main-key");
    let (private_key, public_key) = pubby_sdk::crypto::generate_rsa_keypair(2048).unwrap();
    let pem = pubby_sdk::crypto::export_public_key_pem(&public_key).unwrap();
    sqlx::query(
        "INSERT INTO actor_cache (actor_id, actor_data, fetched_at) VALUES ($1, $2, now()) \
         ON CONFLICT (actor_id) DO UPDATE SET actor_data = EXCLUDED.actor_data, \
         fetched_at = EXCLUDED.fetched_at",
    )
    .bind(&actor_id)
    .bind(json!({
        "id": actor_id,
        "type": "Person",
        "preferredUsername": username,
        "inbox": "https://remote.example/inbox",
        "publicKey": {"id": key_id, "owner": actor_id, "publicKeyPem": pem},
    }))
    .execute(pool)
    .await
    .unwrap();
    TestSigner {
        actor_id,
        key_id,
        private_key,
    }
}

/// POST `body` signed like a real remote delivery. `extra_headers`
/// overrides what `sign_request` would generate (e.g. a stale Date).
async fn post_signed(
    app: &axum::Router,
    signer: &TestSigner,
    path: &str,
    body: Vec<u8>,
    extra_headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut preset = std::collections::HashMap::new();
    for (k, v) in extra_headers {
        preset.insert(k.to_string(), v.to_string());
    }
    let headers = pubby_sdk::crypto::sign_request(
        &signer.private_key,
        &signer.key_id,
        "POST",
        &format!("{BASE}{path}"),
        Some(&body),
        &pubby_sdk::crypto::signatures::SignOptions {
            headers: preset,
            signed_headers: None,
        },
    )
    .unwrap();
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/activity+json");
    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    app.clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn stream_len(redis: &Redis, queue: &str) -> usize {
    let mut conn = redis.conn().await.unwrap();
    conn.xlen(redis.key(&format!("queue:{queue}")))
        .await
        .unwrap()
}

async fn delayed_envelopes(redis: &Redis) -> Vec<JobEnvelope> {
    let mut conn = redis.conn().await.unwrap();
    let bodies: Vec<String> = conn.zrange(redis.key("jobs:delayed"), 0, -1).await.unwrap();
    bodies
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .collect()
}

fn retry_envelope_for(
    envelopes: &[JobEnvelope],
    account_id: i64,
    target_account_id: i64,
    send_number: i64,
) -> Option<JobEnvelope> {
    envelopes
        .iter()
        .filter(|envelope| envelope.kind == JobKind::OutboundFollowRetry)
        .find(|envelope| {
            envelope.payload.get("account_id").and_then(Value::as_i64) == Some(account_id)
                && envelope
                    .payload
                    .get("target_account_id")
                    .and_then(Value::as_i64)
                    == Some(target_account_id)
                && envelope.payload.get("send_number").and_then(Value::as_i64) == Some(send_number)
        })
        .cloned()
}

fn retry_envelope_count(
    envelopes: &[JobEnvelope],
    account_id: i64,
    target_account_id: i64,
    send_number: i64,
) -> usize {
    envelopes
        .iter()
        .filter(|envelope| envelope.kind == JobKind::OutboundFollowRetry)
        .filter(|envelope| {
            envelope.payload.get("account_id").and_then(Value::as_i64) == Some(account_id)
                && envelope
                    .payload
                    .get("target_account_id")
                    .and_then(Value::as_i64)
                    == Some(target_account_id)
                && envelope.payload.get("send_number").and_then(Value::as_i64) == Some(send_number)
        })
        .count()
}

async fn remove_retry_envelopes(
    redis: &Redis,
    account_id: i64,
    target_account_id: i64,
    send_number: i64,
) {
    let mut conn = redis.conn().await.unwrap();
    let bodies: Vec<String> = conn.zrange(redis.key("jobs:delayed"), 0, -1).await.unwrap();
    for body in bodies {
        let envelope: JobEnvelope = serde_json::from_str(&body).unwrap();
        if envelope.kind == JobKind::OutboundFollowRetry
            && envelope.payload.get("account_id").and_then(Value::as_i64) == Some(account_id)
            && envelope
                .payload
                .get("target_account_id")
                .and_then(Value::as_i64)
                == Some(target_account_id)
            && envelope.payload.get("send_number").and_then(Value::as_i64) == Some(send_number)
        {
            if let Some(key) = &envelope.dedupe_key {
                let _: i64 = conn
                    .del(redis.key(&format!("jobs:dedupe:{key}")))
                    .await
                    .unwrap();
            }
            let removed: i64 = conn.zrem(redis.key("jobs:delayed"), &body).await.unwrap();
            assert_eq!(removed, 1);
        }
    }
}

async fn pending_follow_activity(pool: &PgPool, account_id: i64, target_account_id: i64) -> Value {
    sqlx::query_scalar(
        "SELECT activity FROM follow_requests \
         WHERE account_id = $1 AND target_account_id = $2",
    )
    .bind(account_id)
    .bind(target_account_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn local_follow_activity_count(pool: &PgPool, actor: &str, object: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM activities \
         WHERE local AND type = 'Follow' \
           AND object->>'actor' = $1 AND object->>'object' = $2",
    )
    .bind(actor)
    .bind(object)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_follow_retry_retransmits_fresh_follow_and_stops_after_accept() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let target = "https://remote.example/users/community";
    seed_remote(&state.db, target, "community").await;
    seed_remote_document(&state.db, target).await;
    let target_account_id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NOT NULL",
    )
    .bind(target)
    .fetch_one(&state.db)
    .await
    .unwrap();

    let config = state.config();
    let rel_ctx =
        yonder::users::relationships::Ctx::for_parts(&state.db, &config, state.ap.as_ref());
    let outcome = yonder::users::relationships::follow(
        rel_ctx,
        alice.id,
        target_account_id,
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        yonder::users::relationships::FollowOutcome::Requested
    );

    let original = pending_follow_activity(&state.db, alice.id, target_account_id).await;
    let original_id = original.get("id").and_then(Value::as_str).unwrap();
    let first = retry_envelope_for(
        &delayed_envelopes(&state.redis).await,
        alice.id,
        target_account_id,
        2,
    )
    .expect("initial follow should schedule retry send 2");
    assert_eq!(
        first
            .payload
            .get("expected_activity_id")
            .and_then(Value::as_str),
        Some(original_id)
    );

    // Startup recovery rediscovers the same pending row, but payload
    // dedupe suppresses the already-live chain link instead of stacking
    // a duplicate delayed job.
    yonder::users::relationships::schedule_pending_outbound_follow_retries(
        &state.db,
        &state.ap.as_ref().unwrap().core.dispatcher,
    )
    .await
    .unwrap();
    assert_eq!(
        retry_envelope_count(
            &delayed_envelopes(&state.redis).await,
            alice.id,
            target_account_id,
            2,
        ),
        1
    );

    let job = social::jobs::OutboundFollowRetryJob::new(state.ap.as_ref().unwrap().clone());
    job.run(&job_ctx(&state), &first.payload).await.unwrap();

    let retry = pending_follow_activity(&state.db, alice.id, target_account_id).await;
    let retry_id = retry.get("id").and_then(Value::as_str).unwrap();
    assert_ne!(retry_id, original_id);
    assert_eq!(
        Some(retry_id),
        first
            .payload
            .get("retry_activity_id")
            .and_then(Value::as_str)
    );
    assert_eq!(retry.get("type").and_then(Value::as_str), Some("Follow"));
    assert_eq!(
        retry.get("actor").and_then(Value::as_str),
        Some(&*alice.actor_id)
    );
    assert_eq!(retry.get("object").and_then(Value::as_str), Some(target));

    // The retry is a real outbound activity with its own durable delivery.
    let stored: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM activities WHERE activity_id = $1 AND local AND type = 'Follow')",
    )
    .bind(retry_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(stored);
    let delivery_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id \
         WHERE a.activity_id = $1",
    )
    .bind(retry_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(delivery_rows, 1);

    // A worker retry of the same envelope must not republish the retry:
    // the row already carries this payload's activity id, so the rerun
    // only ensures the next chain link exists.
    let before_rerun = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    job.run(&job_ctx(&state), &first.payload).await.unwrap();
    let after_rerun = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    assert_eq!(before_rerun, after_rerun);

    // If the process died after committing the retry but before its
    // chain enqueue, the worker retry must heal that missing link
    // without publishing another copy of the same wire Follow.
    remove_retry_envelopes(&state.redis, alice.id, target_account_id, 3).await;
    job.run(&job_ctx(&state), &first.payload).await.unwrap();
    assert_eq!(
        before_rerun,
        local_follow_activity_count(&state.db, &alice.actor_id, target).await
    );

    let next = retry_envelope_for(
        &delayed_envelopes(&state.redis).await,
        alice.id,
        target_account_id,
        3,
    )
    .expect("successful retry should chain send 3");
    assert_eq!(
        next.payload
            .get("expected_activity_id")
            .and_then(Value::as_str),
        Some(retry_id)
    );

    // An Accept for any of the pair's Follow activities settles the
    // handshake. Once the pending row is gone, the already-scheduled
    // next retry is a no-op rather than resurrecting the request.
    let accept = json!({
        "id": format!("{target}#accepts/follows/retry-test"),
        "type": "Accept",
        "actor": target,
        "object": original,
    });
    let activity = Activity::from_json(&accept);
    let disposition =
        yonder::interactions::inbound::handle(&state.ap.as_ref().unwrap().core, &activity, &accept)
            .unwrap();
    assert!(matches!(disposition, ActivityDisposition::Handled));
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows WHERE account_id = $1 AND target_account_id = $2)",
    )
    .bind(alice.id)
    .bind(target_account_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(following);

    let before = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    job.run(&job_ctx(&state), &next.payload).await.unwrap();
    let after = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    assert_eq!(before, after);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_follow_retry_is_bounded_and_remote_only() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let locked = seed_actor(&state.db, "locked").await;
    sqlx::query("UPDATE accounts SET locked = true WHERE id = $1")
        .bind(locked.id)
        .execute(&state.db)
        .await
        .unwrap();

    let config = state.config();
    let rel_ctx =
        yonder::users::relationships::Ctx::for_parts(&state.db, &config, state.ap.as_ref());
    let outcome =
        yonder::users::relationships::follow(rel_ctx, alice.id, locked.id, Default::default())
            .await
            .unwrap();
    assert_eq!(
        outcome,
        yonder::users::relationships::FollowOutcome::Requested
    );
    assert!(retry_envelope_for(
        &delayed_envelopes(&state.redis).await,
        alice.id,
        locked.id,
        2,
    )
    .is_none());

    let target = "https://remote.example/users/bounded";
    seed_remote(&state.db, target, "bounded").await;
    seed_remote_document(&state.db, target).await;
    let target_account_id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NOT NULL",
    )
    .bind(target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let outcome = yonder::users::relationships::follow(
        rel_ctx,
        alice.id,
        target_account_id,
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        yonder::users::relationships::FollowOutcome::Requested
    );

    let current = pending_follow_activity(&state.db, alice.id, target_account_id).await;
    let current_id = current.get("id").and_then(Value::as_str).unwrap();
    let final_retry_id = format!("{}#follows/retry-5-final-test", alice.actor_id);
    let final_payload = json!({
        "account_id": alice.id,
        "target_account_id": target_account_id,
        "expected_activity_id": current_id,
        "retry_activity_id": final_retry_id,
        "send_number": yonder::users::relationships::OUTBOUND_FOLLOW_MAX_SENDS,
    });
    let job = social::jobs::OutboundFollowRetryJob::new(state.ap.as_ref().unwrap().clone());
    job.run(&job_ctx(&state), &final_payload).await.unwrap();

    assert!(retry_envelope_for(
        &delayed_envelopes(&state.redis).await,
        alice.id,
        target_account_id,
        yonder::users::relationships::OUTBOUND_FOLLOW_MAX_SENDS + 1,
    )
    .is_none());

    // Startup recovery parses the retry ordinal too: a row already at
    // the final send is left in `requested` state without a new chain.
    yonder::users::relationships::schedule_pending_outbound_follow_retries(
        &state.db,
        &state.ap.as_ref().unwrap().core.dispatcher,
    )
    .await
    .unwrap();
    assert!(retry_envelope_for(
        &delayed_envelopes(&state.redis).await,
        alice.id,
        target_account_id,
        yonder::users::relationships::OUTBOUND_FOLLOW_MAX_SENDS + 1,
    )
    .is_none());

    let before = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    let beyond_payload = json!({
        "account_id": alice.id,
        "target_account_id": target_account_id,
        "expected_activity_id": final_retry_id,
        "retry_activity_id": format!("{}#follows/beyond-test", alice.actor_id),
        "send_number": yonder::users::relationships::OUTBOUND_FOLLOW_MAX_SENDS + 1,
    });
    job.run(&job_ctx(&state), &beyond_payload).await.unwrap();
    let after = local_follow_activity_count(&state.db, &alice.actor_id, target).await;
    assert_eq!(before, after);

    // A pending row written before this mechanism existed has no live
    // delayed job. Startup recovery adopts it exactly once (payload
    // dedupe makes a repeated scan return the existing chain link).
    let legacy = "https://remote.example/users/legacy";
    seed_remote(&state.db, legacy, "legacy").await;
    let legacy_target_id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NOT NULL",
    )
    .bind(legacy)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let legacy_follow = json!({
        "id": format!("{}#follows/legacy-original", alice.actor_id),
        "type": "Follow",
        "actor": alice.actor_id,
        "object": legacy,
    });
    sqlx::query(
        "INSERT INTO follow_requests (account_id, target_account_id, activity) \
         VALUES ($1, $2, $3)",
    )
    .bind(alice.id)
    .bind(legacy_target_id)
    .bind(&legacy_follow)
    .execute(&state.db)
    .await
    .unwrap();
    for _ in 0..2 {
        yonder::users::relationships::schedule_pending_outbound_follow_retries(
            &state.db,
            &state.ap.as_ref().unwrap().core.dispatcher,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        retry_envelope_count(
            &delayed_envelopes(&state.redis).await,
            alice.id,
            legacy_target_id,
            2,
        ),
        1
    );

    // Withdrawing a pending remote follow terminally cancels its queued
    // Follow deliveries before the Undo is published. Otherwise a slow
    // first delivery — or one of these retries — could arrive after the
    // Undo and resurrect the relationship on the remote.
    let withdrawn = "https://remote.example/users/withdrawn";
    seed_remote(&state.db, withdrawn, "withdrawn").await;
    seed_remote_document(&state.db, withdrawn).await;
    let withdrawn_target_id = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM accounts WHERE actor_id = $1 AND domain IS NOT NULL",
    )
    .bind(withdrawn)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let outcome = yonder::users::relationships::follow(
        rel_ctx,
        alice.id,
        withdrawn_target_id,
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        yonder::users::relationships::FollowOutcome::Requested
    );
    let pending_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id          WHERE d.state = 'pending' AND a.type = 'Follow' \
           AND a.actor_id = $1 AND a.object_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(withdrawn)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending_before, 1);

    let removed = yonder::users::relationships::unfollow(rel_ctx, alice.id, withdrawn_target_id)
        .await
        .unwrap();
    assert!(removed);
    let pending_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries d JOIN activities a ON a.id = d.activity_id          WHERE d.state = 'pending' AND a.type = 'Follow' \
           AND a.actor_id = $1 AND a.object_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(withdrawn)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending_after, 0);
    let cancelled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM deliveries d JOIN activities a ON a.id = d.activity_id          WHERE d.state = 'failed' AND d.last_error = 'superseded by Undo(Follow)' \
           AND a.type = 'Follow' AND a.actor_id = $1 AND a.object_id = $2)",
    )
    .bind(&alice.actor_id)
    .bind(withdrawn)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_route_validates_dedupes_and_blocks() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let app = ap_router(&state);
    let alice = seed_actor(&state.db, "alice").await;
    let fred = seed_signer(&state.db, "fred").await;
    sqlx::query("INSERT INTO domain_blocks (domain, severity) VALUES ('evil.example', 'suspend')")
        .execute(&state.db)
        .await
        .unwrap();

    let activity = json!({
        "type": "Follow",
        "id": "https://remote.example/activities/f1",
        "actor": fred.actor_id,
        "object": alice.actor_id,
    });
    let body = serde_json::to_vec(&activity).unwrap();

    // Valid, correctly signed → 202, dedupe row, one queued job.
    let resp = post_signed(&app, &fred, "/ap/inbox", body.clone(), &[]).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let seen: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM activities WHERE activity_id = $1 AND NOT local)",
    )
    .bind("https://remote.example/activities/f1")
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(seen);
    assert_eq!(stream_len(&state.redis, "federation").await, 1);

    // Same id again → 202 without a second job or row.
    let resp = post_signed(&app, &fred, "/ap/inbox", body, &[]).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(stream_len(&state.redis, "federation").await, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM activities WHERE activity_id = $1")
        .bind("https://remote.example/activities/f1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // Per-user inbox route also accepts.
    let per_user = json!({
        "type": "Like",
        "id": "https://remote.example/activities/l1",
        "actor": fred.actor_id,
        "object": format!("{}/statuses/1", alice.actor_id),
    });
    let resp = post_signed(
        &app,
        &fred,
        "/ap/users/alice/inbox",
        serde_json::to_vec(&per_user).unwrap(),
        &[],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(stream_len(&state.redis, "federation").await, 2);

    // Suspended domain, single-string actor → 403 at the edge.
    let blocked = json!({
        "type": "Follow",
        "id": "https://evil.example/activities/b1",
        "actor": "https://evil.example/users/mallory",
        "object": alice.actor_id,
    });
    let resp = post(&app, "/ap/inbox", serde_json::to_vec(&blocked).unwrap()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // …and in array form (the D1 regression — previously skipped the
    // check entirely).
    let blocked_array = json!({
        "type": "Follow",
        "id": "https://ok.example/activities/b2",
        "actor": ["https://ok.example/users/a", {"id": "https://evil.example/users/b"}],
        "object": alice.actor_id,
    });
    let resp = post(
        &app,
        "/ap/inbox",
        serde_json::to_vec(&blocked_array).unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Malformed JSON → 400.
    let resp = post(&app, "/ap/inbox", b"not json".to_vec()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Over the 8 MiB cap → 413.
    let resp = post(&app, "/ap/inbox", vec![b' '; 8 * 1024 * 1024 + 1]).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_route_rejects_non_allowlisted_domain() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let app = ap_router(&state);
    let alice = seed_actor(&state.db, "alice").await;
    // Activate allowlist mode after the runtime snapshot exists: the
    // inbox edge is the live check and must enforce it immediately.
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&state.db)
        .await
        .unwrap();

    let activity = json!({
        "type": "Follow",
        "id": "https://stranger.example/activities/f1",
        "actor": "https://stranger.example/users/mallory",
        "object": alice.actor_id,
    });
    let resp = post(&app, "/ap/inbox", serde_json::to_vec(&activity).unwrap()).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(stream_len(&state.redis, "federation").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_marks_non_allowlisted_recipient_failed() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local)          VALUES ('a1','Create','x','{}'::jsonb,true)",
    )
    .execute(&state.db)
    .await
    .unwrap();
    let delivery_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO deliveries (activity_id, inbox_url)          SELECT id, 'https://stranger.example/inbox' FROM activities          WHERE activity_id = 'a1' RETURNING id",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    // The row was ledgered before allowlist mode became active; the
    // send-time check is the backstop for exactly this case.
    sqlx::query("INSERT INTO domain_allows (domain) VALUES ('friend.example')")
        .execute(&state.db)
        .await
        .unwrap();

    activitypub::delivery::FederationDeliveryJob::new(state.ap.as_ref().unwrap().clone())
        .run(&job_ctx(&state), &json!({"delivery_id": delivery_id}))
        .await
        .unwrap();

    let (delivery_state, last_error): (String, Option<String>) =
        sqlx::query_as("SELECT state, last_error FROM deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(delivery_state, "failed");
    assert_eq!(last_error.as_deref(), Some("domain is blocked"));
}

/// Read the `payload` of every job envelope on `queue`'s stream.
async fn stream_payloads(redis: &Redis, queue: &str) -> Vec<Value> {
    let mut conn = redis.conn().await.unwrap();
    let reply: redis::streams::StreamRangeReply = conn
        .xrange(redis.key(&format!("queue:{queue}")), "-", "+")
        .await
        .unwrap();
    reply
        .ids
        .iter()
        .filter_map(|id| {
            let raw: String = redis::from_redis_value(id.map.get("job")?).ok()?;
            serde_json::from_str::<Value>(&raw)
                .ok()?
                .get("payload")
                .cloned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_route_rejects_bad_signatures_at_receipt() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let app = ap_router(&state);
    let alice = seed_actor(&state.db, "alice").await;
    let fred = seed_signer(&state.db, "fred").await;

    let activity = json!({
        "type": "Follow",
        "id": "https://remote.example/activities/u1",
        "actor": fred.actor_id,
        "object": alice.actor_id,
    });
    let body = serde_json::to_vec(&activity).unwrap();

    // No signature at all → 401, neither a dedupe row nor a job.
    let resp = post(&app, "/ap/inbox", body.clone()).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let seen: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM activities WHERE activity_id = $1)")
            .bind("https://remote.example/activities/u1")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert!(!seen);
    assert_eq!(stream_len(&state.redis, "federation").await, 0);

    // A signature over a different body → 401. Sign the original, then
    // post a tampered copy under the same headers — the Digest no longer
    // matches.
    let mut tampered = activity.clone();
    tampered["object"] = json!(format!("{}/statuses/99", alice.actor_id));
    let tampered_body = serde_json::to_vec(&tampered).unwrap();
    let headers = pubby_sdk::crypto::sign_request(
        &fred.private_key,
        &fred.key_id,
        "POST",
        &format!("{BASE}/ap/inbox"),
        Some(&body),
        &pubby_sdk::crypto::signatures::SignOptions {
            headers: Default::default(),
            signed_headers: None,
        },
    )
    .unwrap();
    let mut builder = Request::builder()
        .method("POST")
        .uri("/ap/inbox")
        .header("content-type", "application/activity+json");
    for (k, v) in &headers {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(tampered_body)).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(stream_len(&state.redis, "federation").await, 0);

    // A correctly signed request whose Date is hours old → 401 at
    // receipt. Measured against arrival time, this can never pass again —
    // the sender must be told instead of holding a 202 it believes in.
    let stale = post_signed(
        &app,
        &fred,
        "/ap/inbox",
        body.clone(),
        &[("date", "Thu, 01 Jan 1970 00:00:00 GMT")],
    )
    .await;
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(stream_len(&state.redis, "federation").await, 0);

    // The correctly signed original still passes — and the job payload
    // carries the receipt-time verification proof for the worker.
    let resp = post_signed(&app, &fred, "/ap/inbox", body, &[]).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let payloads = stream_payloads(&state.redis, "federation").await;
    assert_eq!(payloads.len(), 1);
    assert_eq!(
        payloads[0].get("verified").and_then(Value::as_bool),
        Some(true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_incoming_job_skips_worker_reverification() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let ap = state.ap.clone().unwrap();
    let fred_actor = "https://remote.example/users/fred";
    seed_remote(&state.db, fred_actor, "fred").await;
    seed_remote_document(&state.db, fred_actor).await;

    // What the route enqueues after a successful receipt-time
    // verification: `verified` set, even though the job itself carries
    // no signature material the worker could check.
    let raw = json!({
        "type": "Follow",
        "id": "https://remote.example/activities/f10",
        "actor": fred_actor,
        "object": alice.actor_id,
    });
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,'Follow',$2,$3,false)",
    )
    .bind("https://remote.example/activities/f10")
    .bind(fred_actor)
    .bind(&raw)
    .execute(&state.db)
    .await
    .unwrap();

    let payload = json!({
        "activity": raw,
        "activity_id": "https://remote.example/activities/f10",
        "username": "alice",
        "path": "/ap/users/alice/inbox",
        "headers": {},
        "body_hex": "",
        "verified": true,
    });
    let job = activitypub::incoming::FederationIncomingJob::new(ap);
    job.run(&job_ctx(&state), &payload).await.unwrap();

    // Processing completed: the row is marked, not dropped.
    let processed: bool = sqlx::query_scalar(
        "SELECT processed_at IS NOT NULL FROM activities WHERE activity_id = $1",
    )
    .bind("https://remote.example/activities/f10")
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(processed);

    // …and the follow actually landed. Alice isn't locked, so pubby
    // auto-accepts: the follower relationship is in `follows`, not
    // pending in `follow_requests`.
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows f \
         JOIN accounts la ON la.id = f.target_account_id \
         JOIN accounts ra ON ra.id = f.account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2)",
    )
    .bind(&alice.actor_id)
    .bind(fred_actor)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(following);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_signature_failure_releases_dedupe_row() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let ap = state.ap.clone().unwrap();

    // What the inbox route would have written for this activity.
    let raw = json!({
        "type": "Follow",
        "id": "https://remote.example/activities/f9",
        "actor": "https://remote.example/users/fred",
        "object": alice.actor_id,
    });
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,'Follow',$2,$3,false)",
    )
    .bind("https://remote.example/activities/f9")
    .bind("https://remote.example/users/fred")
    .bind(&raw)
    .execute(&state.db)
    .await
    .unwrap();

    let payload = json!({
        "activity": raw,
        "activity_id": "https://remote.example/activities/f9",
        "username": "alice",
        "path": "/ap/users/alice/inbox",
        "headers": {}, // no Signature → verification fails
        "body_hex": "",
    });
    let job = activitypub::incoming::FederationIncomingJob::new(ap);
    job.run(&job_ctx(&state), &payload).await.unwrap();

    // The dedupe claim is released so a correctly-signed redelivery
    // can be processed later.
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM activities WHERE activity_id = $1)")
            .bind("https://remote.example/activities/f9")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert!(!exists);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_follow_response_settles_unaddressed_outbound_follow() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let bob = seed_actor(&state.db, "bob").await;
    let accepted_target = "https://remote.example/users/spacecom";
    let rejected_target = "https://remote.example/users/refused";
    seed_remote(&state.db, accepted_target, "spacecom").await;
    seed_remote(&state.db, rejected_target, "refused").await;
    let core = state.ap.as_ref().unwrap().core.clone();

    for (local, remote) in [
        (&alice.actor_id, accepted_target),
        (&bob.actor_id, rejected_target),
    ] {
        sqlx::query(
            "INSERT INTO follow_requests (account_id, target_account_id, activity) \
             SELECT la.id, ra.id, $3 FROM accounts la, accounts ra \
             WHERE la.actor_id = $1 AND ra.actor_id = $2",
        )
        .bind(local)
        .bind(remote)
        .bind(json!({
            "id": format!("{local}#follows/test"),
            "type": "Follow",
            "actor": local,
            "object": remote,
        }))
        .execute(&state.db)
        .await
        .unwrap();
    }

    let follow = json!({
        "id": format!("{}#follows/test", alice.actor_id),
        "type": "Follow",
        "actor": alice.actor_id,
        "object": accepted_target,
        "to": accepted_target,
    });
    let accept = json!({
        "id": format!("{accepted_target}#accepts/follows/"),
        "type": "Accept",
        "actor": accepted_target,
        "object": follow,
    });
    let activity = Activity::from_json(&accept);
    let disposition = yonder::interactions::inbound::handle(&core, &activity, &accept).unwrap();
    assert!(matches!(disposition, ActivityDisposition::Handled));

    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM follow_requests fr \
         JOIN accounts la ON la.id = fr.account_id \
         JOIN accounts ra ON ra.id = fr.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(accepted_target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows f \
         JOIN accounts la ON la.id = f.account_id \
         JOIN accounts ra ON ra.id = f.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2)",
    )
    .bind(&alice.actor_id)
    .bind(accepted_target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(following);

    let follow = json!({
        "id": format!("{}#follows/test", bob.actor_id),
        "type": "Follow",
        "actor": bob.actor_id,
        "object": rejected_target,
    });
    let reject = json!({
        "id": format!("{rejected_target}#rejects/follows/test"),
        "type": "Reject",
        "actor": rejected_target,
        "object": follow,
    });
    let activity = Activity::from_json(&reject);
    let disposition = yonder::interactions::inbound::handle(&core, &activity, &reject).unwrap();
    assert!(matches!(disposition, ActivityDisposition::Handled));

    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM follow_requests fr \
         JOIN accounts la ON la.id = fr.account_id \
         JOIN accounts ra ON ra.id = fr.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&bob.actor_id)
    .bind(rejected_target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows f \
         JOIN accounts la ON la.id = f.account_id \
         JOIN accounts ra ON ra.id = f.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2)",
    )
    .bind(&bob.actor_id)
    .bind(rejected_target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(!following);

    // A response actor that doesn't match the embedded Follow's target
    // is dropped — it must not settle (or forge) another follow.
    let carol = seed_actor(&state.db, "carol").await;
    let mallory = "https://remote.example/users/mallory";
    seed_remote(&state.db, mallory, "mallory").await;
    sqlx::query(
        "INSERT INTO follow_requests (account_id, target_account_id, activity) \
         SELECT la.id, ra.id, $3 FROM accounts la, accounts ra \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&carol.actor_id)
    .bind(mallory)
    .bind(json!({
        "id": format!("{}#follows/test", carol.actor_id),
        "type": "Follow",
        "actor": carol.actor_id,
        "object": mallory,
    }))
    .execute(&state.db)
    .await
    .unwrap();
    let spoofed = json!({
        "id": format!("{mallory}#accepts/follows/spoofed"),
        "type": "Accept",
        "actor": mallory,
        "object": {
            "id": format!("{}#follows/test", carol.actor_id),
            "type": "Follow",
            "actor": carol.actor_id,
            "object": accepted_target,
        },
    });
    let activity = Activity::from_json(&spoofed);
    let disposition = yonder::interactions::inbound::handle(&core, &activity, &spoofed).unwrap();
    assert!(matches!(disposition, ActivityDisposition::Handled));
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM follow_requests fr \
         JOIN accounts la ON la.id = fr.account_id \
         JOIN accounts ra ON ra.id = fr.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&carol.actor_id)
    .bind(mallory)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_follow_response_settles_referenced_follow() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let target = "https://remote.example/users/tagspub";
    seed_remote(&state.db, target, "tagspub").await;
    let core = state.ap.as_ref().unwrap().core.clone();

    let follow_id = format!("{}#follows/ref1", alice.actor_id);
    let follow = json!({
        "id": follow_id,
        "type": "Follow",
        "actor": alice.actor_id,
        "object": target,
        "to": target,
    });
    // What publishing stores: the outbound Follow lands in `activities`
    // (local) and `follow_requests` carries the same document.
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ($1,'Follow',$2,$3,true)",
    )
    .bind(&follow_id)
    .bind(&alice.actor_id)
    .bind(&follow)
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO follow_requests (account_id, target_account_id, activity) \
         SELECT la.id, ra.id, $3 FROM accounts la, accounts ra \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(target)
    .bind(&follow)
    .execute(&state.db)
    .await
    .unwrap();

    // tags.pub-style Accept: `object` is the Follow's id, not an
    // embedded document.
    let accept = json!({
        "id": format!("{target}#accepts/follows/ref1"),
        "type": "Accept",
        "actor": target,
        "object": follow_id,
    });
    let activity = Activity::from_json(&accept);
    let disposition = yonder::interactions::inbound::handle(&core, &activity, &accept).unwrap();
    assert!(matches!(disposition, ActivityDisposition::Handled));

    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM follow_requests fr \
         JOIN accounts la ON la.id = fr.account_id \
         JOIN accounts ra ON ra.id = fr.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2",
    )
    .bind(&alice.actor_id)
    .bind(target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let following: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM follows f \
         JOIN accounts la ON la.id = f.account_id \
         JOIN accounts ra ON ra.id = f.target_account_id \
         WHERE la.actor_id = $1 AND ra.actor_id = $2)",
    )
    .bind(&alice.actor_id)
    .bind(target)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(following);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handle_flag_reports_resolvable_objects() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let pool = &state.db;
    let alice = seed_actor(pool, "alice").await;
    let status_id: i64 = sqlx::query_scalar(
        "INSERT INTO statuses (account_id, uri, content) \
         SELECT id, $2, 'a post' FROM accounts WHERE id = $1 RETURNING id",
    )
    .bind(alice.id)
    .bind(format!("{}/statuses/1", alice.actor_id))
    .fetch_one(pool)
    .await
    .unwrap();
    let status_uri = format!("{}/statuses/1", alice.actor_id);
    let reporter = "https://remote.example/users/fred";

    let raw = json!({
        "type": "Flag",
        "id": "https://remote.example/activities/flag1",
        "actor": reporter,
        "content": "spam ".repeat(2000), // 10k chars → truncated to the config cap (2000)
        "object": [
            alice.actor_id,                  // account → target_account_id
            status_uri,                      // status → status_id + author
            "https://remote.example/o/404",  // unresolvable → skipped
        ],
    });
    let activity = Activity::from_json(&raw);
    let core = state.ap.as_ref().unwrap().core.clone();
    activitypub::incoming::handle_flag(&core, &activity, &raw)
        .await
        .unwrap();

    // Two reports: one account-targeted, one status-targeted. The
    // unresolvable URL produced neither a report nor an accounts row.
    let reports: Vec<(i64, Option<i64>, i64)> = sqlx::query_as(
        "SELECT target_account_id, status_id, char_length(comment)::bigint \
         FROM reports ORDER BY status_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0], (alice.id, None, 2000));
    assert_eq!(reports[1], (alice.id, Some(status_id), 2000));

    let fabricated: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE actor_id = $1)")
            .bind("https://remote.example/o/404")
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(!fabricated, "status URI must not become an accounts row");

    // The reporter (a real actor) was upserted as the reporting account.
    let reporter_row: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE actor_id = $1)")
            .bind(reporter)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(reporter_row);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handle_move_enqueues_verification_and_writes_nothing() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let alice = seed_actor(&state.db, "alice").await;
    let core = state.ap.as_ref().unwrap().core.clone();

    // An actor claiming to move onto a local account defers to
    // MigrateFollowers — verification (target alsoKnownAs) and all
    // writes happen in the job, never inline.
    let raw = json!({
        "type": "Move",
        "actor": "https://remote.example/users/mover",
        "object": "https://remote.example/users/mover",
        "target": alice.actor_id,
    });
    let activity = Activity::from_json(&raw);
    activitypub::incoming::handle_move(&core, &activity, &raw)
        .await
        .unwrap();
    assert_eq!(stream_len(&state.redis, "bulk").await, 1);

    // No rows may be written before the target's alsoKnownAs is
    // verified — in particular no alias letting a foreign actor pose
    // as a local account's old address.
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE actor_id = $1)"
    )
    .bind("https://remote.example/users/mover")
    .fetch_one(&state.db)
    .await
    .unwrap());
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM account_aliases WHERE account_id = $1)"
    )
    .bind(alice.id)
    .fetch_one(&state.db)
    .await
    .unwrap());

    // Self-moves are dropped before enqueueing.
    let raw = json!({
        "type": "Move",
        "actor": "https://remote.example/users/self",
        "object": "https://remote.example/users/self",
        "target": "https://remote.example/users/self",
    });
    let activity = Activity::from_json(&raw);
    activitypub::incoming::handle_move(&core, &activity, &raw)
        .await
        .unwrap();
    assert_eq!(stream_len(&state.redis, "bulk").await, 1);

    // A move where `object` differs from `actor` (moving someone else)
    // is dropped too.
    let raw = json!({
        "type": "Move",
        "actor": "https://remote.example/users/attacker",
        "object": "https://remote.example/users/victim",
        "target": alice.actor_id,
    });
    let activity = Activity::from_json(&raw);
    activitypub::incoming::handle_move(&core, &activity, &raw)
        .await
        .unwrap();
    assert_eq!(stream_len(&state.redis, "bulk").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_unhandled_records_interaction() {
    let _permit = harness::acquire().await;
    let Some(pool) = test_pool().await else {
        return;
    };
    let alice = seed_actor(&pool, "alice").await;
    let storage = test_storage(pool.clone()).await;
    let raw = json!({
        "type": "Block",
        "id": "https://remote.example/activities/b9",
        "actor": "https://remote.example/users/fred",
        "object": alice.actor_id,
    });
    let activity = Activity::from_json(&raw);
    activitypub::incoming::store_unhandled(&storage, &activity, &raw)
        .await
        .unwrap();
    let rows = storage
        .get_interactions(
            &alice.actor_id,
            Some(InteractionType::Mention),
            InteractionStatus::Confirmed,
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].object_id, alice.actor_id);
    assert_eq!(rows[0].metadata["ap_type"], "Block");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_sweep_requeues_only_stale_pending() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO activities (activity_id, type, actor_id, object, local) \
         VALUES ('a1','Create','x','{}'::jsonb,true)",
    )
    .execute(&state.db)
    .await
    .unwrap();
    // One stale pending row (its job was lost) and one fresh one.
    sqlx::query(
        "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at) \
         SELECT id, 'https://remote.example/inbox', now() - interval '1 minute' \
         FROM activities WHERE activity_id = 'a1'",
    )
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO deliveries (activity_id, inbox_url, next_attempt_at) \
         SELECT id, 'https://remote.example/other', now() + interval '1 hour' \
         FROM activities WHERE activity_id = 'a1'",
    )
    .execute(&state.db)
    .await
    .unwrap();

    activitypub::delivery::FederationDeliverySweepJob
        .run(&job_ctx(&state), &json!({}))
        .await
        .unwrap();

    // The stale row got a new job + a fresh deadline; the fresh row
    // was left alone.
    assert_eq!(stream_len(&state.redis, "federation").await, 1);
    let stale_future: bool = sqlx::query_scalar(
        "SELECT next_attempt_at > now() FROM deliveries \
         WHERE inbox_url = 'https://remote.example/inbox'",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(stale_future);
    let fresh_unchanged: bool = sqlx::query_scalar(
        "SELECT next_attempt_at > now() + interval '30 minutes' FROM deliveries \
         WHERE inbox_url = 'https://remote.example/other'",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(fresh_unchanged);
}

async fn get(
    app: &axum::Router,
    path: &str,
    headers: &[(&'static str, &'static str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method("GET").uri(path);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// The edge-cache contract (`src/activitypub/edge.rs`): anonymous
/// AP-JSON fetches get `X-Accel-Expires` + a public `Cache-Control`,
/// credential-bearing ones get `X-Accel-Expires: 0` + `no-store`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dereference_routes_emit_edge_cache_headers() {
    let _permit = harness::acquire().await;
    let Some(state) = test_state().await else {
        return;
    };
    let app = ap_router(&state);
    seed_actor(&state.db, "alice").await;

    // Anonymous fetch of a public actor doc → cacheable.
    let resp = get(
        &app,
        "/ap/users/alice",
        &[("accept", "application/activity+json")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-accel-expires"], "15");
    assert_eq!(resp.headers()["cache-control"], "public, max-age=15");

    // The same fetch carrying credentials → explicitly uncacheable.
    let resp = get(
        &app,
        "/ap/users/alice",
        &[
            ("accept", "application/activity+json"),
            ("authorization", "Bearer x"),
        ],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-accel-expires"], "0");
    assert_eq!(resp.headers()["cache-control"], "no-store");

    // An anonymous miss → cacheable 404 (signers bypass the edge
    // cache, so it can't hide a private document from them).
    let resp = get(
        &app,
        "/ap/users/nobody",
        &[("accept", "application/activity+json")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(resp.headers()["x-accel-expires"], "15");
}
