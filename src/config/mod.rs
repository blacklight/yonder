//! Layered instance configuration.
//!
//! Priority, highest wins:
//!
//! 1. database overlays (`config_overlays` table, set via admin panel/CLI)
//! 2. environment variables (`YONDER_` prefix, `__` as nesting separator)
//! 3. `config.toml`
//! 4. built-in defaults
//!
//! The DB layer is resolved in two passes ([`Config::load_full`]): TOML + env
//! produce the database connection settings, a guarded read of
//! `config_overlays` yields the top layer, and the figment is re-resolved
//! into the effective [`Config`].
//!
//! [`registry`] maps every leaf to both its TOML path (`rate_limit.search.limit`)
//! and its env-var name (`YONDER_RATE_LIMIT__SEARCH__LIMIT`) — the contract the
//! admin panel (epic 22) and `yonder config` (epic 27) consume.

pub mod de;
pub mod overlays;
pub mod registry;

use std::path::{Path, PathBuf};

use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::{db, Result};

/// Environment variable prefix for all configuration overrides.
pub const ENV_PREFIX: &str = "YONDER_";

/// Config file looked up when neither `--config` nor `YONDER_CONFIG` is set.
pub const DEFAULT_CONFIG_PATH: &str = "config.toml";

/// Environment variable naming the config file.
pub const CONFIG_PATH_ENV: &str = "YONDER_CONFIG";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub redis: RedisConfig,
    pub instance: InstanceConfig,
    pub i18n: I18nConfig,
    pub auth: AuthConfig,
    pub federation: FederationConfig,
    pub media: MediaConfig,
    pub email: EmailConfig,
    pub search: SearchConfig,
    pub http: HttpConfig,
    pub rate_limit: RateLimitConfig,
    pub polls: PollsConfig,
    pub events: EventsConfig,
    pub collections: CollectionsConfig,
    pub groups: GroupsConfig,
    pub content: ContentConfig,
    /// LaTeX formula rendering (`$…$`, `$$…$$`, `\(…\)`, `\[…\]`).
    pub math: MathConfig,
    pub admin: AdminConfig,
    pub jobs: JobsConfig,
    pub timelines: TimelinesConfig,
    pub frontends: FrontendsConfig,
    pub webmentions: WebmentionsConfig,
    /// Remote thread expansion — ancestor-path and subtree fetch
    /// budgets, grace periods, counter freshness and pruning.
    pub remote_context: RemoteContextConfig,
}

impl Config {
    /// Resolve the config file path: explicit argument wins, then
    /// `YONDER_CONFIG`, then `config.toml` in the working directory.
    pub fn config_path(path: Option<&Path>) -> PathBuf {
        path.map(PathBuf::from)
            .or_else(|| std::env::var_os(CONFIG_PATH_ENV).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH))
    }

    /// First-pass resolution: defaults + TOML + environment.
    ///
    /// A missing config file is not an error — defaults and env vars alone
    /// must be able to boot the process.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        Self::figment(path).extract().map_err(Into::into)
    }

    /// Re-resolve with database overlays merged on top of the other layers.
    ///
    /// `overlay` keys are dotted TOML paths (`"instance.name"`), matching the
    /// rows stored in `config_overlays`.
    pub fn with_overlays(
        path: Option<&Path>,
        overlays: &[(String, serde_json::Value)],
    ) -> Result<Self> {
        Self::figment(path)
            .merge(overlays::provider(overlays))
            .extract()
            .map_err(Into::into)
    }

    /// Full two-pass resolution: load TOML + env, connect to Postgres, read
    /// `config_overlays` if present, and re-resolve. Returns the effective
    /// config together with the pool used to fetch the overlays.
    pub async fn load_full(path: Option<&Path>) -> Result<(Self, PgPool)> {
        let preliminary = Self::load(path)?;
        let pool = db::connect(&preliminary.database).await?;
        let overlays = db::config_overlays::fetch(&pool).await?;
        let config = if overlays.is_empty() {
            preliminary
        } else {
            Self::with_overlays(path, &overlays)?
        };
        config.validate()?;
        Ok((config, pool))
    }

    /// Cheap semantic validation of the resolved config — catches
    /// combinations that deserialize fine but break at runtime.
    pub fn validate(&self) -> Result<()> {
        for name in [
            "search",
            "feed",
            "timeline",
            "account_creation",
            "relation",
            "status",
            "media",
            "account_move",
            "authentication",
            "federation_inbox",
            "remote_sync",
            "remote_context",
            "webmention",
            "events_rsvp",
            "groups_create",
        ] {
            let limit = self.rate_limit.bucket(name).expect("static bucket name");
            if limit.limit == 0 || limit.period_seconds == 0 {
                return Err(crate::Error::Validation(format!(
                    "rate_limit.{name}: limit and period_seconds must be > 0"
                )));
            }
        }
        if self.jobs.handler_timeout_seconds >= self.jobs.reclaim_idle_seconds {
            return Err(crate::Error::Validation(
                "jobs.handler_timeout_seconds must be < jobs.reclaim_idle_seconds \
                 (otherwise a still-running job is reclaimed and executed twice)"
                    .to_string(),
            ));
        }
        // A remote job reclaimed from the pending list may wait for a
        // permit before its handler runs; that wait plus the full
        // handler run must still fit inside the reclaim window, or the
        // entry would be re-dispatched while running.
        let margin_s = crate::jobs::worker::RECLAIM_SAFETY_MARGIN_MS / 1000;
        if self.jobs.reclaim_idle_seconds
            < self.jobs.handler_timeout_seconds.saturating_add(margin_s)
        {
            return Err(crate::Error::Validation(
                "jobs.reclaim_idle_seconds must exceed jobs.handler_timeout_seconds \
                 by at least the remote-permit safety margin (otherwise a remote job \
                 waiting for a permit can be reclaimed and executed twice)"
                    .to_string(),
            ));
        }
        for (name, value) in [
            ("publish_concurrency", self.jobs.publish_concurrency),
            (
                "remote_status_concurrency",
                self.jobs.remote_status_concurrency,
            ),
            ("remote_concurrency", self.jobs.remote_concurrency),
            ("remote_bulk_concurrency", self.jobs.remote_bulk_concurrency),
            ("bulk_concurrency", self.jobs.bulk_concurrency),
        ] {
            if value == Some(0) {
                return Err(crate::Error::Validation(format!(
                    "jobs.{name} must be > 0 when set (0 would leave the lane with no consumers)"
                )));
            }
        }
        if self.admin.account_deletion_grace_days > 365 {
            return Err(crate::Error::Validation(
                "admin.account_deletion_grace_days must be <= 365".to_string(),
            ));
        }
        if self.jobs.poll_interval_ms == 0 {
            return Err(crate::Error::Validation(
                "jobs.poll_interval_ms must be > 0".to_string(),
            ));
        }
        if self.jobs.remote_circuit_failure_threshold > 0
            && self.jobs.remote_circuit_cooldown_seconds == 0
        {
            return Err(crate::Error::Validation(
                "jobs.remote_circuit_cooldown_seconds must be > 0 when \
                 jobs.remote_circuit_failure_threshold is enabled"
                    .to_string(),
            ));
        }
        if !(1..=200).contains(&self.content.max_feed_items) {
            return Err(crate::Error::Validation(
                "content.max_feed_items must be in 1..=200".to_string(),
            ));
        }
        if !(1..=1000).contains(&self.content.max_filter_keywords) {
            return Err(crate::Error::Validation(
                "content.max_filter_keywords must be in 1..=1000".to_string(),
            ));
        }
        if !(1..=5000).contains(&self.content.max_filters) {
            return Err(crate::Error::Validation(
                "content.max_filters must be in 1..=5000".to_string(),
            ));
        }
        if !(1..=100).contains(&self.timelines.trends_max_limit) {
            return Err(crate::Error::Validation(
                "timelines.trends_max_limit must be in 1..=100".to_string(),
            ));
        }
        if !(1..=720).contains(&self.timelines.trending_posts_window_hours) {
            return Err(crate::Error::Validation(
                "timelines.trending_posts_window_hours must be in 1..=720".to_string(),
            ));
        }
        if !(1..=64).contains(&self.events.max_locations) {
            return Err(crate::Error::Validation(
                "events.max_locations must be in 1..=64".to_string(),
            ));
        }
        if !(1..=32).contains(&self.events.max_categories) {
            return Err(crate::Error::Validation(
                "events.max_categories must be in 1..=32".to_string(),
            ));
        }
        if !matches!(
            self.groups.default_posting_policy.as_str(),
            "anyone" | "members" | "moderators"
        ) {
            return Err(crate::Error::Validation(
                "groups.default_posting_policy must be anyone, members or moderators".to_string(),
            ));
        }
        // The owner always occupies one slot, so 0 would reject every
        // addition — including the owner's own count.
        if self.groups.max_moderators < 1 {
            return Err(crate::Error::Validation(
                "groups.max_moderators must be at least 1".to_string(),
            ));
        }
        if self.math.enabled {
            if self.math.command.trim().is_empty() {
                return Err(crate::Error::Validation(
                    "math.enabled requires math.command".to_string(),
                ));
            }
            if self.math.max_formulas == 0 || self.math.max_formulas > 100 {
                return Err(crate::Error::Validation(
                    "math.max_formulas must be in 1..=100".to_string(),
                ));
            }
            if self.math.max_input_chars == 0 || self.math.max_input_chars > 20_000 {
                return Err(crate::Error::Validation(
                    "math.max_input_chars must be in 1..=20000".to_string(),
                ));
            }
            if self.math.timeout_seconds == 0 || self.math.timeout_seconds > 300 {
                return Err(crate::Error::Validation(
                    "math.timeout_seconds must be in 1..=300".to_string(),
                ));
            }
        }
        if self.timelines.trends_cache_seconds > 86400 {
            return Err(crate::Error::Validation(
                "timelines.trends_cache_seconds must be <= 86400".to_string(),
            ));
        }
        if !(1024..=10_485_760).contains(&self.media.max_emoji_size) {
            return Err(crate::Error::Validation(
                "media.max_emoji_size must be in 1024..=10485760".to_string(),
            ));
        }
        if !(1_048_576..=1_073_741_824).contains(&self.media.max_emoji_zip_uncompressed) {
            return Err(crate::Error::Validation(
                "media.max_emoji_zip_uncompressed must be in 1048576..=1073741824".to_string(),
            ));
        }
        if self.timelines.home_max_entries == 0
            || self.timelines.fanout_batch_size == 0
            || self.timelines.rebuild_page_size == 0
        {
            return Err(crate::Error::Validation(
                "timelines.home_max_entries, timelines.fanout_batch_size and \
                 timelines.rebuild_page_size must all be > 0"
                    .to_string(),
            ));
        }
        if self.remote_context.path_max == 0 {
            return Err(crate::Error::Validation(
                "remote_context.path_max must be > 0".to_string(),
            ));
        }
        if !crate::i18n::SUPPORTED_LOCALES.contains(&self.i18n.fallback_locale.as_str()) {
            return Err(crate::Error::Validation(format!(
                "i18n.fallback_locale must be one of: {}",
                crate::i18n::SUPPORTED_LOCALES.join(", ")
            )));
        }
        if let Some(user) = self.instance.single_user() {
            crate::auth::registration::validate_username(self, user)?;
        }
        Ok(())
    }

    fn figment(path: Option<&Path>) -> Figment {
        let mut figment = Figment::new().merge(Serialized::defaults(Self::default()));
        let path = Self::config_path(path);
        if path.is_file() {
            figment = figment.merge(Toml::file(path));
        }
        figment.merge(Env::prefixed(ENV_PREFIX).split("__"))
    }
}

/// `server.log_format` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable, multi-line span/field rendering.
    #[default]
    Pretty,
    /// Single-line compact output.
    Compact,
    /// JSON objects, for log aggregation.
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Filter directive for `tracing_subscriber::EnvFilter`
    /// (e.g. `info`, `debug`, `yonder=debug,sqlx=warn`). `RUST_LOG`
    /// overrides this when set.
    pub log_level: String,
    pub log_format: LogFormat,
    /// Number of trusted reverse-proxy hops used when resolving the real
    /// client IP from `X-Forwarded-For`.
    pub trusted_proxy_hops: u16,
    /// Run pending schema migrations on startup. Disable to manage
    /// migrations explicitly via `yonder migrate`.
    pub migrate_on_start: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3000,
            log_level: "info".to_string(),
            log_format: LogFormat::Pretty,
            trusted_proxy_hops: 0,
            migrate_on_start: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    pub url: String,
    pub max_connections: u32,
    pub min_connections: u32,
    /// Seconds to wait for a pooled connection before failing.
    pub acquire_timeout_seconds: u64,
    /// Seconds an idle pooled connection is kept.
    pub idle_timeout_seconds: u64,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: "postgres://yonder:yonder@localhost:5432/yonder".to_string(),
            max_connections: 10,
            min_connections: 1,
            acquire_timeout_seconds: 5,
            idle_timeout_seconds: 600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RedisConfig {
    pub url: String,
    /// Maximum number of connections in the async pool.
    pub pool_size: u32,
    /// Prefix for every Redis key Yonder writes (`{key_prefix}:…`).
    pub key_prefix: String,
}

impl Default for RedisConfig {
    fn default() -> Self {
        Self {
            url: "redis://localhost:6379/0".to_string(),
            pool_size: 10,
            key_prefix: "yonder".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceConfig {
    /// Acct/WebFinger domain — local handles render as
    /// `@user@{domain}`. Bare hostname, no scheme; may differ from the
    /// host the app is served on (see `federation.base_url` and
    /// `docs/instance.md` "Domains").
    pub domain: String,
    pub name: String,
    pub description: String,
    pub short_description: String,
    /// Long-form "about this server" text served by
    /// `GET /api/v1/instance/extended_description`; unset → 404 like
    /// Mastodon.
    pub extended_description: Option<String>,
    /// BCP-47 languages the instance primarily operates in.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub languages: Vec<String>,
    pub contact_name: Option<String>,
    pub contact_email: Option<String>,
    pub contact_url: Option<String>,
    pub logo_path: Option<String>,
    pub banner_path: Option<String>,
    /// Server rules shown on the /about page.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub rules: Vec<String>,
    /// Publish the list of moderated instances over API/UI.
    pub expose_moderated_instances: bool,
    /// Serve `GET /api/v1/instance/peers` (Mastodon's
    /// `peers_api_enabled`) — off means 404.
    pub peers_api_enabled: bool,
    /// Cron expression for the instance-stats pre-calculation job.
    /// Set to `""` to disable; a cache miss still computes the counts
    /// inline as a fallback.
    pub stats_refresh_schedule: Option<String>,
    /// Enable the global profile directory (the whole known Fediverse).
    pub directory_enabled: bool,
    /// Enable the local profile directory and the inclusion of local
    /// accounts in directory results.
    pub directory_local_enabled: bool,
    /// Domains excluded from the profile directory in every scope,
    /// without otherwise affecting federation with them — for
    /// instances whose automated accounts (news pages, mirror bots)
    /// would dominate the follower-count ordering. Matched against
    /// the account's registration domain, case-insensitively.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub directory_excluded_domains: Vec<String>,
    /// Personal-instance mode: anonymous visitors to `/` are redirected
    /// to this local profile (`/@user`). Unset/empty keeps the public
    /// landing feed. Must be a valid local username — validated in
    /// [`Config::validate`].
    pub single_user: Option<String>,
    /// Admin-provided CSS injected into the built-in SPA's `<head>`
    /// after the factory stylesheets (highest cascade priority).
    /// Empty disables. Multi-line TOML: `custom_css = """…"""`.
    pub custom_css: String,
}

impl InstanceConfig {
    /// The configured single-user profile target, trimmed; empty means
    /// unset so admin overlays can clear it with `""`.
    pub fn single_user(&self) -> Option<&str> {
        self.single_user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl Default for InstanceConfig {
    fn default() -> Self {
        Self {
            domain: "localhost".to_string(),
            name: "Yonder".to_string(),
            description: String::new(),
            short_description: String::new(),
            extended_description: None,
            languages: vec!["en".to_string()],
            contact_name: None,
            contact_email: None,
            contact_url: None,
            logo_path: None,
            banner_path: None,
            rules: Vec::new(),
            expose_moderated_instances: true,
            peers_api_enabled: true,
            stats_refresh_schedule: Some("0 */3 * * *".to_string()),
            directory_enabled: true,
            directory_local_enabled: false,
            directory_excluded_domains: Vec::new(),
            single_user: None,
            custom_css: String::new(),
        }
    }
}

/// Interface-language settings (BOOTSTRAP i18n set: en/es/it/de/ar).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct I18nConfig {
    /// Locale reported when neither the user's stored locale nor the
    /// client's `Accept-Language` is a supported locale. Must be one of
    /// the supported codes — validated in `Config::validate`.
    pub fallback_locale: String,
}

impl Default for I18nConfig {
    fn default() -> Self {
        Self {
            fallback_locale: "en".to_string(),
        }
    }
}

/// `auth.registration_mode` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RegistrationMode {
    /// Everyone can sign up; posting requires email verification when a mail
    /// server is configured.
    #[default]
    Open,
    /// Sign-ups are accepted but must be approved by an admin/moderator.
    ApprovalRequired,
    /// Registrations only via invite links or admin-side creation.
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub registration_mode: RegistrationMode,
    /// Allow non-admin/mod users to generate invite links. Unset means
    /// "enabled when registrations are open, disabled otherwise".
    pub invite_links_enabled: Option<bool>,
    /// Custom message shown in approval-required registration forms
    /// (≤ `content.max_registration_message_length`).
    pub registration_message: Option<String>,
    pub require_email_verification: bool,
    /// Signing secret for session/token material. Prefer
    /// `YONDER_AUTH__SECRET_KEY` over the TOML file.
    pub secret_key: Option<String>,
    /// Lifetime of OAuth access tokens in minutes. `0` means tokens
    /// never expire — the Mastodon behaviour (doorkeeper
    /// `access_token_expires_in nil`): web and mobile sessions stay
    /// valid until explicitly revoked, and `expires_in` is omitted
    /// from `/oauth/token` responses. Set a positive value to force
    /// hard expiry (clients then need the refresh-token grant).
    pub access_token_expiry_minutes: u64,
    /// Lifetime of refresh tokens in days; only relevant while
    /// `access_token_expiry_minutes` is non-zero.
    pub refresh_token_expiry_days: u64,
}

impl AuthConfig {
    /// The effective invite-link policy for non-staff users: an explicit
    /// value wins; unset means "on only while registration is open".
    pub fn invite_links_enabled(&self) -> bool {
        self.invite_links_enabled
            .unwrap_or(matches!(self.registration_mode, RegistrationMode::Open))
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            registration_mode: RegistrationMode::Open,
            invite_links_enabled: None,
            registration_message: None,
            require_email_verification: true,
            secret_key: None,
            access_token_expiry_minutes: 0,
            refresh_token_expiry_days: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FederationConfig {
    /// Master switch for ActivityPub federation.
    pub enabled: bool,
    /// When false, instance content requires authentication to view.
    pub public: bool,
    /// Allow remote relays to subscribe to all public posts.
    pub allow_relays: bool,
    /// Sign outbound object fetches with the instance HTTP signature.
    pub sign_fetches: bool,
    /// Require HTTP signatures on inbound ActivityPub fetches.
    pub authorized_fetch: bool,
    /// Wire format for outbound signed requests (deliveries and object
    /// fetches). Inbound requests are verified in either format.
    pub signature_scheme: SignatureScheme,
    /// Public base URL for ActivityPub identifiers (scheme included,
    /// e.g. `https://example.com`) — the origin actor/object IRIs are
    /// minted under. Defaults to `https://{instance.domain}` at resolve
    /// time — set explicitly for http dev, containerized federation
    /// tests, or a domain split where `instance.domain` stays the
    /// handle domain (see `docs/instance.md` "Domains").
    pub base_url: Option<String>,
    /// Allow federation traffic to loopback/private targets. Dev/test
    /// only — the SSRF guard refuses them otherwise.
    pub allow_private_targets: bool,
    /// Maximum depth of incoming federated reply threads to fetch.
    pub max_reply_depth: u32,
    pub follow_handshake_timeout_seconds: u64,
    /// Timeout for the initiation of outbound HTTP requests.
    pub request_timeout_seconds: u64,
    /// Timeout for the completion of outbound HTTP requests.
    pub receive_timeout_seconds: u64,
    /// Number of outbound HTTP connections to keep open.
    pub pool_size: u32,
    /// Optional proxy for outbound federation traffic.
    pub proxy_url: Option<String>,
    /// User-Agent for outbound federation requests.
    pub user_agent: String,
    /// Maximum number of items to fetch from a remote collection.
    pub max_collection_objects: u32,
    /// Remote activities older than this are pruned when no local user has
    /// interacted with them.
    pub remote_activity_retention_days: u32,
    /// Optional cron expression scheduling remote-activity pruning.
    pub remote_activity_prune_schedule: Option<String>,
    /// Cron expression for the delivery-ledger reconciler — re-enqueues
    /// `deliveries` rows still `pending` past `next_attempt_at` (a lost
    /// `FederationDelivery` job: an enqueue failure or a crash between
    /// the ledger insert and the enqueue). Set to `""` to disable.
    pub delivery_sweep_schedule: Option<String>,
    /// Cron expression for the profile-link `rel="me"` re-verification
    /// sweep (`VerifyProfileLinks` over every local account with
    /// URL-valued fields). Set to `""` to disable; edits always enqueue
    /// their own verification regardless of this schedule.
    pub profile_link_verification_schedule: Option<String>,
    /// Cron expression for the stale-remote-actor sweep — one
    /// `RemoteActorFetch` enqueued per remote account whose
    /// `actor_cache` row is absent or older than the profile-read
    /// refresh window. Catches profile edits whose `Update` activity
    /// never arrived. Unset/`""` disables the sweep; profile reads
    /// still self-refresh stale actors.
    pub remote_actor_refresh_schedule: Option<String>,
    /// NodeInfo `software.name` values whose servers render `Note`
    /// bodies but discard `Page`/`Article`/`Event` content (Mastodon
    /// and its forks). Deliveries to inboxes on those hosts carry a
    /// `Note` variant with the title folded into the body; every other
    /// host receives the canonical document. Case-insensitive.
    pub mastodon_note_software: Vec<String>,
    /// Federation allowlist — bare hostnames (or URLs, normalized at
    /// read time). When any entry is set here or in `domain_allows`,
    /// the instance federates *only* with the listed servers and
    /// treats every other instance as blocked. Mutually exclusive with
    /// `domain_blocks`: a startup check refuses to boot (and write
    /// paths refuse new rows) when both are in use.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub allowed_instances: Vec<String>,
}

impl Default for FederationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            public: true,
            allow_relays: true,
            sign_fetches: true,
            authorized_fetch: false,
            signature_scheme: SignatureScheme::default(),
            base_url: None,
            allow_private_targets: false,
            max_reply_depth: 100,
            follow_handshake_timeout_seconds: 30,
            request_timeout_seconds: 10,
            receive_timeout_seconds: 30,
            pool_size: 10,
            proxy_url: None,
            user_agent: format!("Yonder/{}", env!("CARGO_PKG_VERSION")),
            max_collection_objects: 50,
            remote_activity_retention_days: 30,
            remote_activity_prune_schedule: Some("15 4 * * *".to_string()),
            delivery_sweep_schedule: Some("*/15 * * * *".to_string()),
            profile_link_verification_schedule: Some("0 4 * * *".to_string()),
            remote_actor_refresh_schedule: None,
            mastodon_note_software: ["mastodon", "fedibird", "hometown", "catodon", "ecko"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            allowed_instances: Vec::new(),
        }
    }
}

/// `federation.signature_scheme` values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignatureScheme {
    /// draft-cavage-http-signatures-12 (`Signature` with `keyId`).
    #[default]
    DraftCavage,
    /// RFC 9421 HTTP Message Signatures.
    Rfc9421,
}

impl From<SignatureScheme> for pubby_sdk::crypto::SignatureScheme {
    fn from(scheme: SignatureScheme) -> Self {
        match scheme {
            SignatureScheme::DraftCavage => Self::DraftCavage,
            SignatureScheme::Rfc9421 => Self::Rfc9421,
        }
    }
}

/// `media.backend` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaBackend {
    /// Store uploads on the local filesystem under `media.local_path`.
    #[default]
    Local,
    /// Store uploads on an S3-compatible object store.
    S3,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub backend: MediaBackend,
    pub local_path: String,
    pub s3_endpoint: Option<String>,
    pub s3_bucket: Option<String>,
    /// Prefer `YONDER_MEDIA__S3_ACCESS_KEY` / `YONDER_MEDIA__S3_SECRET_KEY`
    /// for credentials.
    pub s3_access_key: Option<String>,
    pub s3_secret_key: Option<String>,
    pub s3_region: Option<String>,
    /// Path-style bucket addressing — MinIO and most S3-compatible
    /// stores need it (`true`); AWS S3 accepts either.
    pub s3_force_path_style: bool,
    /// Optional public/CDN base URL media is linked from directly.
    /// When unset, media is proxied through `GET /media/{key}`.
    pub s3_public_base_url: Option<String>,
    /// Maximum upload size in bytes (default: 50 MiB).
    pub max_upload_size: u64,
    /// Maximum avatar/banner upload size in bytes (default: 2 MiB).
    pub max_avatar_size: u64,
    /// Fetch and cache remote media attachments instead of serving them
    /// from the remote instance.
    pub fetch_remote_media: bool,
    /// Optional cron expression scheduling remote-media cleanup.
    pub remote_cleanup_schedule: Option<String>,
    /// Cached remote media above this total size becomes eligible for
    /// cleanup (bytes).
    pub remote_cleanup_max_bytes: u64,
    /// Cached remote media older than this becomes eligible for cleanup.
    pub remote_cleanup_max_age_days: u32,
    /// Strip EXIF metadata from uploaded media.
    pub strip_exif: bool,
    /// Maximum custom-emoji file size in bytes (default: 256 KiB).
    pub max_emoji_size: u64,
    /// Cumulative uncompressed-size cap for emoji zip imports
    /// (default: 50 MiB) — the zip-bomb bound.
    pub max_emoji_zip_uncompressed: u64,
    /// Maximum media attachments per post.
    pub max_attachments_per_post: u32,
    /// Unattached uploads older than this are deleted by the orphan
    /// cleanup (days). Media reserved by a scheduled status is never
    /// orphaned.
    pub orphan_retention_days: u32,
    /// Cron expression for the orphan-media cleanup. Set to `""` to
    /// disable.
    pub orphan_cleanup_schedule: Option<String>,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            backend: MediaBackend::Local,
            local_path: "./media".to_string(),
            s3_endpoint: None,
            s3_bucket: None,
            s3_access_key: None,
            s3_secret_key: None,
            s3_region: None,
            s3_force_path_style: true,
            s3_public_base_url: None,
            max_upload_size: 50 * 1024 * 1024,
            max_avatar_size: 2 * 1024 * 1024,
            fetch_remote_media: false,
            remote_cleanup_schedule: None,
            remote_cleanup_max_bytes: 10 * 1024 * 1024 * 1024,
            remote_cleanup_max_age_days: 7,
            strip_exif: true,
            max_emoji_size: 256 * 1024,
            max_emoji_zip_uncompressed: 50 * 1024 * 1024,
            max_attachments_per_post: 4,
            orphan_retention_days: 7,
            orphan_cleanup_schedule: Some("30 3 * * *".to_string()),
        }
    }
}

/// `email.smtp_tls` values — how the SMTP connection is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SmtpTls {
    /// Cleartext SMTP — credentials cross the wire unencrypted.
    Off,
    /// Plaintext connect, upgrade with STARTTLS (submission, port 587).
    #[default]
    StartTls,
    /// TLS from the first byte (SMTPS, port 465).
    Implicit,
}

impl<'de> Deserialize<'de> for SmtpTls {
    /// Accepts the string modes plus booleans for backwards
    /// compatibility (`true` → `starttls`, `false` → `off`); env vars
    /// always arrive as strings.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = SmtpTls;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(r#""off", "starttls" or "implicit" (or a boolean)"#)
            }

            fn visit_bool<E>(self, value: bool) -> std::result::Result<SmtpTls, E> {
                Ok(if value {
                    SmtpTls::StartTls
                } else {
                    SmtpTls::Off
                })
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<SmtpTls, E>
            where
                E: serde::de::Error,
            {
                match value.to_ascii_lowercase().as_str() {
                    "off" | "none" | "false" => Ok(SmtpTls::Off),
                    "starttls" | "start_tls" | "true" => Ok(SmtpTls::StartTls),
                    "implicit" | "tls" | "smtps" | "ssl" => Ok(SmtpTls::Implicit),
                    other => Err(E::custom(format!(
                        "invalid smtp_tls mode {other:?} — expected \"off\", \
                         \"starttls\" or \"implicit\""
                    ))),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmailConfig {
    /// Outgoing mail server. Unset means email is disabled.
    pub smtp_host: Option<String>,
    pub smtp_port: u16,
    pub smtp_username: Option<String>,
    /// Prefer `YONDER_EMAIL__SMTP_PASSWORD` over the TOML file.
    pub smtp_password: Option<String>,
    /// `off` | `starttls` (plaintext upgraded via STARTTLS, port 587) |
    /// `implicit` (TLS from the first byte — SMTPS, port 465).
    /// Booleans are accepted for compatibility: `true` = `starttls`,
    /// `false` = `off`.
    pub smtp_tls: SmtpTls,
    pub from_address: String,
    /// Send a welcome email to newly registered users.
    pub send_welcome: bool,
    /// Send the address-verification email at signup (epic 22).
    pub send_verification: bool,
    /// Send password-reset emails (epic 22).
    pub send_password_reset: bool,
    /// Email a user when a moderation action changes their account
    /// status (epic 22).
    pub send_account_status: bool,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            smtp_host: None,
            smtp_port: 587,
            smtp_username: None,
            smtp_password: None,
            smtp_tls: SmtpTls::StartTls,
            from_address: "yonder@localhost".to_string(),
            send_welcome: true,
            send_verification: true,
            send_password_reset: true,
            send_account_status: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// Allow unauthenticated users to search.
    pub unauthenticated_enabled: bool,
    /// Fetch remote results (actors, posts) when a search doesn't match
    /// locally.
    pub remote_fetch: bool,
    /// Optional Elasticsearch/OpenSearch URL for indexed search.
    /// When set, an [`crate::search::elasticsearch::ElasticsearchIndex`]
    /// backend replaces the Postgres trigram path; the index is fed by
    /// `SearchIndexSync`/`SearchIndexBackfill` jobs.
    pub elasticsearch_url: Option<String>,
    /// Index-name prefix for the ES backend (`{prefix}-statuses` /
    /// `{prefix}-accounts`).
    pub elasticsearch_index_prefix: String,
    /// Optional cron expression (5-field) that enqueues a full
    /// `SearchIndexBackfill` — periodic reconciliation for any write
    /// path the sync hooks don't cover (e.g. imports). Only registered
    /// when `elasticsearch_url` is set. `""` or unset disables.
    pub reindex_schedule: Option<String>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            unauthenticated_enabled: true,
            remote_fetch: true,
            elasticsearch_url: None,
            elasticsearch_index_prefix: "yonder".to_string(),
            reindex_schedule: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    /// Deprecated — CORS is now `Access-Control-Allow-Origin: *` on
    /// every response (Bearer-only auth needs no origin gating).
    /// Kept for config compatibility; no effect.
    pub cors_enabled: bool,
    /// Deprecated — see `cors_enabled`.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub cors_origins: Vec<String>,
    /// `mailto:` contact embedded in WebPush requests.
    pub webpush_subject: Option<String>,
    /// Prefer `YONDER_HTTP__VAPID_PRIVATE_KEY` for the private key.
    pub vapid_public_key: Option<String>,
    pub vapid_private_key: Option<String>,
}

/// One rate limit: `limit` requests per `period_seconds`, with an optional
/// higher allowance for authenticated users.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimit {
    pub limit: u32,
    pub period_seconds: u64,
    /// Override applied to authenticated requests; unset means `limit`
    /// applies to everyone.
    pub authenticated_limit: Option<u32>,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            limit: 10,
            period_seconds: 60,
            authenticated_limit: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub search: RateLimit,
    /// RSS/Atom feed endpoints (`/users/*.atom|.rss`, `/tags/*`,
    /// `/lists/*`).
    pub feed: RateLimit,
    pub timeline: RateLimit,
    pub account_creation: RateLimit,
    /// Follow/unfollow requests.
    pub relation: RateLimit,
    /// Status create/update/delete.
    pub status: RateLimit,
    /// Media uploads (`/api/v1/media`, `/api/v2/media`).
    pub media: RateLimit,
    /// Password-reauthenticated account moves (`POST/DELETE
    /// `/api/v1/yonder/move`, `POST /api/pleroma/move_account`) —
    /// a password check is a brute-force surface, so the bucket stays
    /// tight even for authenticated callers.
    pub account_move: RateLimit,
    pub authentication: RateLimit,
    /// Inbound ActivityPub inbox POSTs.
    pub federation_inbox: RateLimit,
    /// Remote outbox backfill (`POST …/accounts/{id}/sync_remote`) —
    /// one call can fan out to several remote requests.
    pub remote_sync: RateLimit,
    /// Remote thread-context fetch
    /// (`POST …/statuses/{id}/fetch_remote_context`) — one call can
    /// fan out to several remote requests.
    pub remote_context: RateLimit,
    /// Inbound Webmention receiver (`POST /webmentions`) —
    /// unauthenticated, so the anonymous ceiling is the anti-spam
    /// knob.
    pub webmention: RateLimit,
    /// Event RSVP writes (`POST /yonder/events/{id}/rsvp`, Nicolex
    /// join/leave, participation decisions) — each can fan out
    /// federation deliveries, so it gets its own bucket.
    pub events_rsvp: RateLimit,
    /// Local group creation (`POST /api/v1/yonder/groups`) —
    /// intentionally much tighter than ordinary writes because each
    /// group provisions a federation actor and key material.
    pub groups_create: RateLimit,
}

impl RateLimitConfig {
    /// Look up a named bucket (`"search"`, `"feed"`, `"timeline"`,
    /// `"account_creation"`, `"relation"`, `"status"`, `"media"`,
    /// `"authentication"`, `"federation_inbox"`, `"remote_sync"`,
    /// `"remote_context"`).
    pub fn bucket(&self, name: &str) -> Option<&RateLimit> {
        match name {
            "search" => Some(&self.search),
            "feed" => Some(&self.feed),
            "timeline" => Some(&self.timeline),
            "account_creation" => Some(&self.account_creation),
            "relation" => Some(&self.relation),
            "status" => Some(&self.status),
            "media" => Some(&self.media),
            "account_move" => Some(&self.account_move),
            "authentication" => Some(&self.authentication),
            "federation_inbox" => Some(&self.federation_inbox),
            "remote_sync" => Some(&self.remote_sync),
            "remote_context" => Some(&self.remote_context),
            "webmention" => Some(&self.webmention),
            "events_rsvp" => Some(&self.events_rsvp),
            "groups_create" => Some(&self.groups_create),
            _ => None,
        }
    }
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            search: RateLimit {
                limit: 20,
                period_seconds: 60,
                authenticated_limit: Some(60),
            },
            feed: RateLimit {
                limit: 30,
                period_seconds: 60,
                authenticated_limit: None,
            },
            timeline: RateLimit {
                limit: 5,
                period_seconds: 10,
                authenticated_limit: Some(60),
            },
            account_creation: RateLimit {
                limit: 15,
                period_seconds: 60,
                authenticated_limit: None,
            },
            relation: RateLimit {
                limit: 10,
                period_seconds: 60,
                authenticated_limit: None,
            },
            status: RateLimit {
                limit: 15,
                period_seconds: 60,
                authenticated_limit: None,
            },
            media: RateLimit {
                limit: 30,
                period_seconds: 300,
                authenticated_limit: None,
            },
            // Password verification is already slow (argon2) — keep
            // the bound tight so a compromised-token brute-force can't
            // spin the hasher unthrottled.
            account_move: RateLimit {
                limit: 10,
                period_seconds: 60,
                authenticated_limit: None,
            },
            authentication: RateLimit {
                // OAuth app/authorize/token steps plus verify-
                // credentials land on every third-party-client
                // sign-in — Mastodon's own throttles are far looser.
                limit: 30,
                period_seconds: 60,
                // Verify-credentials and the streaming handshake run
                // on every app boot; the anonymous ceiling stays as
                // the anti-brute-force knob.
                authenticated_limit: Some(300),
            },
            federation_inbox: RateLimit {
                limit: 300,
                period_seconds: 300,
                authenticated_limit: None,
            },
            remote_sync: RateLimit {
                limit: 6,
                period_seconds: 300,
                authenticated_limit: None,
            },
            remote_context: RateLimit {
                limit: 30,
                period_seconds: 300,
                authenticated_limit: None,
            },
            webmention: RateLimit {
                limit: 60,
                period_seconds: 300,
                authenticated_limit: None,
            },
            events_rsvp: RateLimit {
                limit: 30,
                period_seconds: 60,
                authenticated_limit: Some(120),
            },
            groups_create: RateLimit {
                limit: 5,
                period_seconds: 3600,
                authenticated_limit: None,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PollsConfig {
    pub max_options: u32,
    pub max_option_chars: u32,
    pub min_duration_seconds: u64,
    /// Default: 30 days.
    pub max_duration_seconds: u64,
}

impl Default for PollsConfig {
    fn default() -> Self {
        Self {
            max_options: 10,
            max_option_chars: 200,
            min_duration_seconds: 5 * 60,
            max_duration_seconds: 30 * 24 * 60 * 60,
        }
    }
}

/// Local Threadiverse-style groups (`[groups]`). `enabled = false`
/// stops new local group creation and hides the instance feature flag
/// while leaving existing group actors readable; `creation` selects who
/// may create groups.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupsConfig {
    /// Master switch for local group support.
    pub enabled: bool,
    /// Who may create groups: `open` (any approved local user), `admin`
    /// (instance admins only) or `disabled` (nobody).
    pub creation: GroupCreationPolicy,
    /// Maximum live local groups per owner; 0 disables the cap.
    pub max_local_groups: u32,
    /// Default posting policy assigned when create omits one.
    pub default_posting_policy: String,
    /// Maximum moderators per group, including the owner.
    pub max_moderators: u32,
}

impl Default for GroupsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            creation: GroupCreationPolicy::Open,
            max_local_groups: 5,
            default_posting_policy: "anyone".to_string(),
            max_moderators: 10,
        }
    }
}

/// `groups.creation` values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupCreationPolicy {
    /// Any approved local account may create a group.
    #[default]
    Open,
    /// Only users with the `admin` role may create groups.
    Admin,
    /// Nobody may create new groups; existing groups remain usable.
    Disabled,
}

impl GroupCreationPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Admin => "admin",
            Self::Disabled => "disabled",
        }
    }
}

/// User-curated collections (`[collections]`). `enabled = false` keeps
/// every collection surface and schedule off; `pixelfed_push` is a
/// reserved phase-2 gate for accepting pushes to cached Pixelfed
/// `PostCollection` documents.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectionsConfig {
    /// Master feature gate.
    pub enabled: bool,
    /// Reserved phase-2 inbound-push gate (Pixelfed `PostCollection`).
    pub pixelfed_push: bool,
    /// Cron schedule for the consent/follower reconciliation sweep —
    /// empty disables it.
    pub followers_sweep_schedule: Option<String>,
    /// Cron schedule for refreshing `pull` remote collection follows —
    /// empty disables it.
    pub pull_refresh_schedule: Option<String>,
}

impl Default for CollectionsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pixelfed_push: false,
            followers_sweep_schedule: Some("0 4 * * *".to_string()),
            pull_refresh_schedule: Some("0 * * * *".to_string()),
        }
    }
}

/// FEP-8a8e event support (`[events]`). `enabled = false` blocks new
/// event creation (`post_type=event`) and is advertised to clients via
/// `yonder.events_enabled` / the pleroma `features` list; inbound
/// parsing and existing events are unaffected.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EventsConfig {
    /// Gates new event authoring + the SPA's event surfaces.
    pub enabled: bool,
    /// Inferred `endTime` for open-ended local events and remote
    /// events lacking `endTime` (Gancio uses 3 h).
    pub default_duration_minutes: u32,
    pub max_locations: u32,
    pub max_categories: u32,
    /// Accept category tokens outside the FEP list.
    pub allow_custom_categories: bool,
    /// Minutes before start that `pleroma:event_reminder` fires.
    pub reminder_lead_minutes: u32,
    /// Minutes before a remote event is considered stale and
    /// re-fetchable on participant view.
    pub remote_refresh_after_minutes: u32,
    /// Cron schedule for the `event_reminder_sweep` job — empty
    /// disables reminders.
    pub reminder_sweep_schedule: Option<String>,
    /// Map link target for physical event locations.
    pub map_provider: EventMapProvider,
    /// Optional server-side place lookup (`[events.geocoding]`).
    pub geocoding: EventsGeocodingConfig,
}

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_duration_minutes: 180,
            max_locations: 5,
            max_categories: 3,
            allow_custom_categories: false,
            reminder_lead_minutes: 60,
            remote_refresh_after_minutes: 360,
            reminder_sweep_schedule: Some("*/5 * * * *".to_string()),
            map_provider: EventMapProvider::Osm,
            geocoding: EventsGeocodingConfig::default(),
        }
    }
}

/// `events.map_provider` values — the link target rendered for
/// physical event locations.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventMapProvider {
    #[default]
    Osm,
    Google,
}

impl EventMapProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Osm => "osm",
            Self::Google => "google",
        }
    }
}

/// `events.geocoding.provider` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GeocodingProvider {
    #[default]
    None,
    Nominatim,
    Google,
}

impl GeocodingProvider {
    /// Wire name emitted on the instance entity (`null` for `None`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Nominatim => "nominatim",
            Self::Google => "google",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EventsGeocodingConfig {
    pub provider: GeocodingProvider,
    pub nominatim_url: String,
    /// Required by Nominatim's usage policy; ignored by other providers.
    pub user_agent: String,
    /// Google Geocoding API key — required when `provider = "google"`.
    /// Prefer the `YONDER_EVENTS__GEOCODING__GOOGLE_API_KEY` env var.
    pub google_api_key: String,
}

impl Default for EventsGeocodingConfig {
    fn default() -> Self {
        Self {
            provider: GeocodingProvider::None,
            nominatim_url: "https://nominatim.openstreetmap.org".to_string(),
            user_agent: String::new(),
            google_api_key: String::new(),
        }
    }
}

/// `content.translation_backend` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranslationBackend {
    /// Google Translate via the frontend scraper endpoint.
    #[default]
    GoogleWeb,
    /// Google Translate API (requires `google_translate_api_key`).
    GoogleApi,
    /// DeepL API (requires `deepl_api_key`).
    DeepL,
    /// Self-hosted LibreTranslate (requires `libretranslate_url`).
    LibreTranslate,
}

/// `content.default_post_content_type` values.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub enum PostContentType {
    #[default]
    #[serde(rename = "text/plain")]
    TextPlain,
    #[serde(rename = "text/markdown")]
    TextMarkdown,
}

impl PostContentType {
    /// The wire/`content_type` string for this variant.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TextPlain => "text/plain",
            Self::TextMarkdown => "text/markdown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentConfig {
    pub max_post_length: u32,
    pub max_bio_length: u32,
    /// Display-name cap — deliberately under the `accounts.display_name`
    /// CHECK of 500.
    pub max_display_name_length: u32,
    pub max_profile_fields: u32,
    pub max_profile_field_name_length: u32,
    pub max_profile_field_value_length: u32,
    pub max_username_length: u32,
    pub max_registration_message_length: u32,
    pub max_report_comment: u32,
    /// Maximum number of items in RSS/Atom feeds.
    pub max_feed_items: u32,
    /// Maximum number of keywords per filter (epic 20).
    pub max_filter_keywords: u32,
    /// Maximum number of filters per account (epic 20) — the `hide`
    /// clause cost scales with it on every filtered read.
    pub max_filters: u32,
    /// Maximum number of pinned posts per account.
    pub max_pinned_posts: u32,
    /// URL schemes accepted in posts, profile fields and link preview fetches.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub valid_url_schemes: Vec<String>,
    pub translation_backend: TranslationBackend,
    /// Prefer env vars for API keys (`YONDER_CONTENT__GOOGLE_TRANSLATE_API_KEY`,
    /// `YONDER_CONTENT__DEEPL_API_KEY`).
    pub google_translate_api_key: Option<String>,
    pub deepl_api_key: Option<String>,
    /// DeepL endpoint — defaults to the free tier
    /// (`https://api-free.deepl.com`); pro keys use
    /// `https://api.deepl.com`.
    pub deepl_api_url: Option<String>,
    pub libretranslate_url: Option<String>,
    /// Some LibreTranslate deployments require an API key.
    pub libretranslate_api_key: Option<String>,
    pub default_post_content_type: PostContentType,
    /// Fetch Open Graph metadata for the first link of a status.
    pub link_previews: bool,
    /// Redis TTL for per-URL link-preview metadata (hours).
    pub link_preview_cache_hours: u32,
    /// Cron expression re-enqueueing due scheduled statuses (lost-job
    /// recovery). Set to `""` to disable.
    pub scheduled_status_sweep_schedule: Option<String>,
    /// Cron expression enqueueing due scheduled status deletions
    /// (`users.scheduled_deletion_days`). Set to `""` to disable.
    pub scheduled_deletion_sweep_schedule: Option<String>,
    /// Cron expression stamping already-old posts of users with
    /// `scheduled_deletion_days > 0` into the scheduled-deletion
    /// pipeline (retroactive auto-delete). Set to `""` to disable.
    pub auto_delete_sweep_schedule: Option<String>,
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            max_post_length: 5000,
            max_bio_length: 5000,
            max_display_name_length: 100,
            max_profile_fields: 10,
            max_profile_field_name_length: 250,
            max_profile_field_value_length: 2000,
            max_username_length: 100,
            max_registration_message_length: 5000,
            max_report_comment: 2000,
            max_feed_items: 50,
            max_filter_keywords: 100,
            max_filters: 100,
            max_pinned_posts: 5,
            valid_url_schemes: vec!["http".to_string(), "https".to_string()],
            translation_backend: TranslationBackend::GoogleWeb,
            google_translate_api_key: None,
            deepl_api_key: None,
            deepl_api_url: None,
            libretranslate_url: None,
            libretranslate_api_key: None,
            default_post_content_type: PostContentType::TextPlain,
            link_previews: true,
            link_preview_cache_hours: 24,
            scheduled_status_sweep_schedule: Some("0 * * * *".to_string()),
            scheduled_deletion_sweep_schedule: Some("0 * * * *".to_string()),
            auto_delete_sweep_schedule: Some("0 4 * * *".to_string()),
        }
    }
}

/// `[math]` — LaTeX formula rendering. Formulas are detected in post
/// text (`$…$`, `$$…$$`, `\(…\)`, `\[…\]`), rendered to images by an
/// administrator-provided command, and stored as ordinary
/// `media_attachments` rows so the ActivityPub `attachment` list
/// carries them for clients without inline-image support.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MathConfig {
    /// Master switch — formulas stay literal text when `false`.
    pub enabled: bool,
    /// Renderer command, split on whitespace into argv (no shell).
    /// Contract: invoked as `<command>… inline|display`, the LaTeX
    /// source (without delimiters) on stdin, PNG bytes on stdout;
    /// non-zero exit, timeout or empty stdout leaves the formula as
    /// text. Empty disables rendering even when `enabled`.
    pub command: String,
    /// Maximum distinct formulas rendered per post.
    pub max_formulas: u32,
    /// Maximum LaTeX source length per formula (characters).
    pub max_input_chars: usize,
    /// Per-formula renderer timeout in seconds.
    pub timeout_seconds: u64,
}

impl Default for MathConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            command: String::new(),
            max_formulas: 20,
            max_input_chars: 2000,
            timeout_seconds: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelinesConfig {
    /// Entries kept per Redis home-feed index. Older entries are
    /// trimmed on fan-out; the SQL read path always holds the full
    /// truth, so this only bounds cache size (Mastodon uses 800).
    pub home_max_entries: u32,
    /// Followers processed per fan-out batch (`ZADD` pipeline).
    pub fanout_batch_size: u32,
    /// Statuses pulled per round-trip when a home feed is rebuilt
    /// from Postgres (cache miss or cold start).
    pub rebuild_page_size: u32,
    /// Whether trending hashtags count remote (federated) statuses in
    /// addition to local ones.
    pub trends_include_remote: bool,
    /// Redis TTL for cached trend rankings (seconds).
    pub trends_cache_seconds: u64,
    /// Upper bound on `GET /api/v1/trends/*?limit=`.
    pub trends_max_limit: u32,
    /// Hours of interaction history considered when ranking trending
    /// posts. Six hours keeps the chart close to Mastodon's fast-moving
    /// trends while giving small instances enough signal.
    pub trending_posts_window_hours: u32,
    /// Minimum distinct accounts that must have used a tag for it to
    /// trend (keeps single-user spam off the list).
    pub trends_min_accounts: u32,
}

impl Default for TimelinesConfig {
    fn default() -> Self {
        TimelinesConfig {
            home_max_entries: 800,
            fanout_batch_size: 500,
            rebuild_page_size: 400,
            trends_include_remote: true,
            trends_cache_seconds: 300,
            trends_max_limit: 20,
            trending_posts_window_hours: 6,
            trends_min_accounts: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminConfig {
    /// Remove follow relationships in both directions when a user blocks
    /// another user.
    pub unfollow_blocked: bool,
    /// Let a user see the (limited) profile of someone who blocked them.
    pub blockers_visible: bool,
    /// Accounts that newly registered users automatically follow.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub auto_follow_accounts: Vec<String>,
    /// Accounts that automatically follow every newly registered user.
    #[serde(deserialize_with = "de::string_or_seq")]
    pub auto_followed_by: Vec<String>,
    /// Frontend served by default; alternative frontends can be installed
    /// and selected per user.
    pub default_frontend: String,
    /// Days to retain moderation audit log entries.
    pub audit_log_retention_days: u32,
    /// Cron expression for the `audit_log` retention sweep — deletes
    /// entries older than `audit_log_retention_days`. Set to `""` to
    /// disable.
    pub audit_log_sweep_schedule: Option<String>,
    /// Grace period between a self-service account-deletion request and
    /// the federated `Delete` + purge. `0` (Mastodon's behavior) deletes
    /// immediately; during a non-zero grace the account stays
    /// deactivated and an admin can still cancel.
    pub account_deletion_grace_days: u32,
    /// Cron expression for the `account_deletions` sweep that executes
    /// due deletions. Set to `""` to disable.
    pub account_deletion_sweep_schedule: Option<String>,
    /// Cron expression for expired archive-export cleanup. Set to `""`
    /// to disable.
    pub export_cleanup_schedule: Option<String>,
    /// Cron expression for the import sweep — re-enqueues
    /// `archive_imports` rows stuck `pending` or waiting on a lost
    /// delayed retry, and drains `publication_work` left behind by a
    /// lost `ImportPublish` enqueue. Set to `""` to disable.
    pub import_sweep_schedule: Option<String>,
    /// Multipart size cap for `/api/v1/yonder/imports` uploads (bytes).
    pub max_import_size: u64,
    /// Root directory for admin filesystem emoji imports
    /// (`POST /api/v1/yonder/emoji/import_path`). Unset disables the
    /// endpoint — paths are canonicalized and must stay inside it.
    pub emoji_import_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FrontendsConfig {
    /// Directory holding installed alternative frontends, one
    /// subdirectory per frontend containing a `frontend.json` manifest.
    pub dir: String,
    /// Directory containing the built `yonder` frontend
    /// (`frontend/dist` after `npm run build`). Served at `/` by
    /// default; when it has no `index.html` the server answers with a
    /// built-in placeholder page.
    pub builtin_dir: String,
    /// Multipart size cap for `POST /api/v1/yonder/admin/frontends`
    /// zip uploads (bytes).
    pub max_upload_size: u64,
    /// Total uncompressed-size cap applied while extracting a frontend
    /// archive — zip-bomb protection (bytes).
    pub max_uncompressed_size: u64,
    /// Root directory for filesystem frontend installs
    /// (`source = "path"`). Unset disables that source — paths are
    /// canonicalized and must stay inside it.
    pub install_from_path_root: Option<String>,
    /// Allow installing frontends from a Git repository
    /// (`source = "git"`). Disabled by default — the operation shells
    /// out to `git clone` and fetches remote content.
    pub git_enabled: bool,
}

impl Default for FrontendsConfig {
    fn default() -> Self {
        Self {
            dir: "./frontends".to_string(),
            builtin_dir: "./frontend/dist".to_string(),
            max_upload_size: 50 * 1024 * 1024,
            max_uncompressed_size: 200 * 1024 * 1024,
            install_from_path_root: None,
            git_enabled: false,
        }
    }
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            unfollow_blocked: true,
            blockers_visible: false,
            auto_follow_accounts: Vec::new(),
            auto_followed_by: Vec::new(),
            default_frontend: "yonder".to_string(),
            audit_log_retention_days: 365,
            audit_log_sweep_schedule: Some("0 4 * * *".to_string()),
            account_deletion_grace_days: 0,
            account_deletion_sweep_schedule: Some("*/15 * * * *".to_string()),
            export_cleanup_schedule: Some("0 3 * * *".to_string()),
            import_sweep_schedule: Some("*/10 * * * *".to_string()),
            max_import_size: 50 * 1024 * 1024,
            emoji_import_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct JobsConfig {
    /// Run the background worker in-process with `serve`; disable to run
    /// the dedicated `yonder worker` binary instead.
    pub enabled: bool,
    /// Worker tasks draining each queue concurrently.
    pub concurrency: u32,
    /// Consumer override for the `publish` queue (scheduled status
    /// publishes, quote authorization). Unset uses `concurrency`.
    pub publish_concurrency: Option<u32>,
    /// Consumer override for the `remote_status` queue (quote/pin/media
    /// refresh fetches). Unset uses `concurrency`.
    pub remote_status_concurrency: Option<u32>,
    /// Consumer override for the `remote` queue (actor/network/media/
    /// Webmention fetches). Unset uses `concurrency * 2`.
    pub remote_concurrency: Option<u32>,
    /// Consumer override for the `remote_bulk` queue (large remote
    /// walks). Unset uses `concurrency`.
    pub remote_bulk_concurrency: Option<u32>,
    /// Consumer override for the `bulk` queue. Unset uses `concurrency`.
    pub bulk_concurrency: Option<u32>,
    /// Global cap on concurrently executing remote-queue jobs across
    /// `remote_status`, `remote` and `remote_bulk`. Unset/`0` disables
    /// the cap — remote lanes are still isolated from critical queues.
    pub remote_max_in_flight: Option<u32>,
    /// Per-domain enqueue budget for remote fetch/sync jobs, in jobs per
    /// minute. `0` disables the limiter. Protects against one broken or
    /// hostile domain filling the remote queues.
    pub remote_enqueue_per_domain_per_minute: u32,
    /// Consecutive remote-job failures to one domain before fetches to
    /// that domain pause for `remote_circuit_cooldown_seconds`.
    /// `0` disables the circuit breaker.
    pub remote_circuit_failure_threshold: u32,
    /// How long a tripped remote-domain circuit stays open, in seconds.
    pub remote_circuit_cooldown_seconds: u64,
    /// Delivery attempts before a job is dead-lettered. The default
    /// keeps a failing job retrying for roughly a day — federation
    /// delivery must survive remote deploys and outages.
    pub max_attempts: u32,
    /// Exponential backoff base in seconds (`base ^ attempt`).
    pub backoff_base_seconds: u64,
    /// Cap for the retry backoff in seconds.
    pub backoff_max_seconds: u64,
    /// Maximum execution time per job attempt in seconds; a timed-out
    /// job fails and retries normally. Must stay under
    /// `reclaim_idle_seconds` so a still-running job is never
    /// reclaimed and executed twice.
    pub handler_timeout_seconds: u64,
    /// Pending entries idle this long are reclaimed from dead workers
    /// (`XAUTOCLAIM` threshold).
    pub reclaim_idle_seconds: u64,
    /// Approximate maximum length of each queue's dead-letter stream
    /// (`XTRIM MAXLEN ~`); live queues are never trimmed by length.
    pub stream_maxlen: u64,
    /// Delayed-job poll cadence in milliseconds.
    pub poll_interval_ms: u64,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            concurrency: 4,
            publish_concurrency: None,
            remote_status_concurrency: None,
            remote_concurrency: None,
            remote_bulk_concurrency: None,
            bulk_concurrency: None,
            remote_max_in_flight: None,
            remote_enqueue_per_domain_per_minute: 120,
            remote_circuit_failure_threshold: 5,
            remote_circuit_cooldown_seconds: 900,
            max_attempts: 16,
            backoff_base_seconds: 10,
            backoff_max_seconds: 3600,
            handler_timeout_seconds: 240,
            reclaim_idle_seconds: 300,
            stream_maxlen: 10_000,
            poll_interval_ms: 1_000,
        }
    }
}

/// `[webmentions]` — W3C Webmention send/receive (see
/// `docs/webmentions.md`). Incoming mentions materialize as replies
/// authored by a pseudo-actor; outgoing delivery scans links in
/// public/unlisted local posts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebmentionsConfig {
    /// Master switch for both directions (receiver route, source
    /// page and the processing jobs).
    pub enabled: bool,
    /// Timeout for remote HTTP fetches (source verification,
    /// endpoint discovery), in seconds.
    pub request_timeout_seconds: u64,
    /// Maximum response body size when discovering a remote
    /// Webmention endpoint from target HTML, in bytes.
    pub discovery_max_bytes: u64,
    /// Maximum response body size when fetching an incoming
    /// mention's source page, in bytes.
    pub source_max_bytes: u64,
    /// Allow Webmention traffic to loopback/private targets.
    /// Dev/test only — the SSRF guard refuses them otherwise.
    pub allow_private_targets: bool,
}

impl Default for WebmentionsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            request_timeout_seconds: 10,
            discovery_max_bytes: 1024 * 1024,
            source_max_bytes: 1024 * 1024,
            allow_private_targets: false,
        }
    }
}

/// Default ancestor cap shared by `RemoteContextConfig` and the home
/// timeline's thread-subscription branch (`Filters::thread_path_max`).
pub const DEFAULT_PATH_MAX: u32 = 20;

/// `[remote_context]` — remote thread expansion (see
/// `docs/posting.md` "Remote thread fetch"). Ancestor paths are
/// fetched eagerly for followed authors' replies; subtrees and
/// engagement counters are expanded when a local viewer opens the
/// status. Grace periods keep repeated reads from re-fetching;
/// context-only rows are pruned periodically and re-hydrate on later
/// reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteContextConfig {
    /// Maximum ancestors a path walk climbs before leaving a gap
    /// (`GET /context` can continue it later).
    pub path_max: u32,
    /// Replies-expansion depth per selected status — deeper subtrees
    /// stay lazy and expand when their own status is selected.
    pub descendant_depth: u32,
    /// `replies` items materialized per expanded status level.
    pub descendant_breadth: u32,
    /// Wall-clock budget for an inline `GET /context` expansion
    /// (milliseconds). Whatever the budget misses continues in a
    /// background job.
    pub quick_budget_ms: u64,
    /// Remote object GETs a single inline expansion may issue.
    pub quick_max_fetches: u32,
    /// Seconds a status's expansion stays fresh — `/context` reads
    /// within the window make no remote calls.
    pub expansion_grace_seconds: u64,
    /// Seconds fetched like/boost/quote totals stay fresh.
    pub counts_grace_seconds: u64,
    /// Redis TTL (seconds) for proxied liker/booster collection pages
    /// and their pagination-cursor mappings.
    pub liker_page_cache_ttl_seconds: u64,
    /// Days without a `/context` read or local interaction before a
    /// context-only remote status is prune-eligible.
    pub retention_days: u32,
    /// Maximum context-only rows one pruning sweep deletes.
    pub prune_batch: u32,
    /// Path-fetch jobs one remote author may trigger per hour —
    /// bounds amplification from a spammy followed account.
    pub path_jobs_per_author_hour: u32,
    /// Optional cron expression (5-field) refreshing subscribed remote
    /// thread roots. Unset/empty disables the sweep; each root expands
    /// through the ordinary `ThreadExpand` job and its caps.
    pub thread_refresh_schedule: Option<String>,
}

impl Default for RemoteContextConfig {
    fn default() -> Self {
        Self {
            path_max: DEFAULT_PATH_MAX,
            descendant_depth: 2,
            descendant_breadth: 20,
            quick_budget_ms: 3000,
            quick_max_fetches: 10,
            expansion_grace_seconds: 600,
            counts_grace_seconds: 900,
            liker_page_cache_ttl_seconds: 300,
            retention_days: 30,
            prune_batch: 500,
            path_jobs_per_author_hour: 20,
            thread_refresh_schedule: None,
        }
    }
}

#[cfg(test)]
mod signature_scheme_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_kebab_case_values() {
        for (raw, expected) in [
            ("draft-cavage", SignatureScheme::DraftCavage),
            ("rfc9421", SignatureScheme::Rfc9421),
        ] {
            let federation: FederationConfig =
                serde_json::from_value(json!({"signature_scheme": raw})).unwrap();
            assert_eq!(federation.signature_scheme, expected, "{raw}");
        }
        assert!(
            serde_json::from_value::<FederationConfig>(json!({"signature_scheme": "rfc9999"}))
                .is_err()
        );
    }
}

#[cfg(test)]
mod groups_validation_tests {
    use super::*;

    #[test]
    fn rejects_zero_max_moderators() {
        let mut config = Config::default();
        config.groups.max_moderators = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_moderators"), "{err}");
    }

    #[test]
    fn accepts_positive_max_moderators() {
        let mut config = Config::default();
        config.groups.max_moderators = 1;
        config.validate().unwrap();
    }
}
