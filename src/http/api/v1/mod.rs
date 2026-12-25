//! `/api/v1` — Mastodon-compatible REST API.
//!
//! Business routes land in epics 07–22: each adds its handlers here,
//! registers them on [`router`], and lists them in [`ApiDoc`]'s
//! `paths(...)`. Handlers carry `#[utoipa::path]`; keep them thin —
//! logic lives in domain services.

pub mod account_management;
pub mod accounts;
pub mod admin_actions;
pub mod admin_audit;
pub mod admin_domain_allows;
pub mod admin_domain_blocks;
pub mod admin_email;
pub mod admin_frontends;
pub mod admin_relays;
pub mod admin_settings;
pub mod announcements;
pub mod apps;
pub mod blocks;
pub mod collections;
pub mod conversations;
pub mod custom_emojis;
pub mod directory;
pub mod emoji_admin;
pub mod events;
pub mod featured_tags;
pub mod filters;
pub mod follow_requests;
pub mod groups;
pub mod instance;
pub mod interactions;
pub mod invites;
pub mod lists;
pub mod markers;
pub mod media;
pub mod notifications;
pub mod polls;
pub mod push;
pub mod quote_authorizations;
pub mod relationships;
pub mod reports;
pub mod restricted;
pub mod scheduled_statuses;
pub mod search;
pub mod sessions;
pub mod settings;
pub mod statuses;
pub mod tags;
pub mod threads;
pub mod timelines;
pub mod tokens;
pub mod transfer;
pub mod trends;
pub mod two_factor;

use std::sync::Arc;

use axum::{extract::DefaultBodyLimit, routing::get, routing::post, Router};

use crate::{
    http::{middleware::ratelimit, AppState},
    Error, Result,
};

/// An entity id in either wire form. Entities serialize ids as
/// strings — snowflake values exceed JS's `Number.MAX_SAFE_INTEGER`,
/// so round-tripping through a JS number silently corrupts them —
/// but bare JSON numbers are accepted for convenience.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum EntityId {
    /// String form (`"1234"`), matching entity serialization.
    Str(String),
    /// Bare JSON number (`1234`).
    Num(i64),
}

impl EntityId {
    /// Resolve either wire form to the numeric id.
    pub fn to_i64(&self) -> Result<i64> {
        match self {
            EntityId::Num(v) => Ok(*v),
            EntityId::Str(s) => s
                .parse()
                .map_err(|_| Error::Validation("invalid entity id".into())),
        }
    }
}

/// The v1 router. Merge feature subrouters here.
///
/// Layer order matters: `route_layer` wraps only the routes registered
/// *before* it — registration is added last so it counts solely against
/// `account_creation`, not both buckets.
pub fn router(state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/accounts/verify_email",
            post(accounts::verify_email),
        )
        .route(
            "/api/v1/accounts/password_reset",
            post(accounts::redeem_password_reset),
        )
        .route(
            "/api/v1/accounts/verify_credentials",
            get(accounts::verify_credentials),
        )
        // Profile editing (epic 09). Multipart's extractor applies
        // `DefaultBodyLimit` (2 MiB) on top of the route cap, so it is
        // disabled here — the `RequestBodyLimitLayer` below (two
        // uploads + slack) is the real limit.
        .route(
            "/api/v1/accounts/update_credentials",
            axum::routing::patch(accounts::update_credentials)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_avatar_size as usize * 2 + 64 * 1024,
                )),
        )
        .route("/api/v1/apps", post(apps::create_app))
        .route(
            "/api/v1/apps/verify_credentials",
            get(apps::verify_credentials),
        )
        .route(
            "/api/v1/oauth/authorized_applications",
            get(apps::authorized_applications),
        )
        .route(
            "/api/v1/oauth/authorized_applications/{id}",
            axum::routing::delete(apps::revoke_authorization),
        )
        .route(
            "/api/v1/tokens",
            post(tokens::create_token).get(tokens::list_tokens),
        )
        .route(
            "/api/v1/tokens/{id}",
            axum::routing::delete(tokens::revoke_token),
        )
        .route("/api/v1/sessions", get(sessions::list_sessions))
        .route(
            "/api/v1/sessions/{id}",
            axum::routing::delete(sessions::revoke_session),
        )
        // 2FA management (epic 08) — inside the `authentication` bucket.
        .route(
            "/api/v1/2fa",
            get(two_factor::status).delete(two_factor::disable),
        )
        .route("/api/v1/2fa/totp/setup", post(two_factor::totp_setup))
        .route("/api/v1/2fa/totp/confirm", post(two_factor::totp_confirm))
        .route(
            "/api/v1/2fa/totp",
            axum::routing::delete(two_factor::totp_delete),
        )
        .route("/api/v1/2fa/backup_codes", post(two_factor::backup_codes))
        .route(
            "/api/v1/2fa/webauthn/register/begin",
            post(two_factor::webauthn_register_begin),
        )
        .route(
            "/api/v1/2fa/webauthn/register",
            post(two_factor::webauthn_register),
        )
        .route(
            "/api/v1/2fa/webauthn/credentials",
            get(two_factor::webauthn_credentials),
        )
        .route(
            "/api/v1/2fa/webauthn/credentials/{id}/rename",
            post(two_factor::webauthn_rename),
        )
        .route(
            "/api/v1/2fa/webauthn/credentials/{id}",
            axum::routing::delete(two_factor::webauthn_delete),
        )
        // The `authentication` bucket covers only the auth-adjacent
        // endpoints registered above (credential verification, app and
        // token management, sessions, 2FA). Everything below is either
        // unlayered (cheap reads) or carries its own bucket — axum's
        // `route_layer` wraps only routes registered *before* it.
        .route_layer(ratelimit::layer(state, "authentication"))
        // Public profile directory — scope-specific instance gates live
        // in the handler so global and local directories can be toggled
        // independently.
        .route("/api/v1/directory", get(directory::list_directory))
        .route("/api/v1/instance", get(instance::instance))
        // Long-form about text — static segment must outrank
        // `/instance/{anything}` fallthroughs; it doesn't conflict
        // with `peers`/`domain_blocks` either.
        .route(
            "/api/v1/instance/extended_description",
            get(instance::extended_description),
        )
        // Known remote domains (Mastodon's peers listing).
        .route("/api/v1/instance/peers", get(instance::peers))
        // Epic 21 — public moderated-instances listing.
        .route(
            "/api/v1/instance/domain_blocks",
            get(instance::domain_blocks),
        )
        // Branding assets the /about page and the entity's
        // `thumbnail`/`icon` fields reference.
        .route("/api/v1/instance/logo", get(instance::logo))
        .route("/api/v1/instance/banner", get(instance::banner))
        // Epic 21 — user report filing.
        .route("/api/v1/reports", post(reports::file))
        // Epic 21 — moderator report queue.
        .route("/api/v1/admin/reports", get(reports::admin_list))
        .route("/api/v1/admin/reports/{id}", get(reports::admin_show))
        .route(
            "/api/v1/admin/reports/{id}/resolve",
            post(reports::admin_resolve),
        )
        .route(
            "/api/v1/admin/reports/{id}/reopen",
            post(reports::admin_reopen),
        )
        .route(
            "/api/v1/admin/reports/{id}/assign_to_self",
            post(reports::admin_assign_self),
        )
        .route(
            "/api/v1/admin/reports/{id}/unassign",
            post(reports::admin_unassign),
        )
        // Epic 21 — account actions, reversals, roles, state.
        .route(
            "/api/v1/admin/accounts/{id}/action",
            post(admin_actions::action),
        )
        // Epic 24 — status-level actions (sensitive, delete).
        .route(
            "/api/v1/admin/statuses/{id}/action",
            post(admin_actions::status_action),
        )
        .route(
            "/api/v1/admin/accounts/{id}/role",
            post(admin_actions::set_role),
        )
        .route(
            "/api/v1/admin/accounts/{id}/{verb}",
            post(admin_actions::reverse),
        )
        // Epic 22 — admin account-hygiene actions (reset links).
        .route(
            "/api/v1/admin/accounts/{id}/reset_password",
            post(admin_actions::reset_password),
        )
        .route(
            "/api/v1/admin/accounts/{id}/email_reset",
            post(admin_actions::email_reset),
        )
        // Account index + admin-side provisioning (epic 25's panel):
        // Mastodon's filtered list, Yonder's create/REST-delete.
        .route(
            "/api/v1/admin/accounts",
            get(admin_actions::list).post(admin_actions::create),
        )
        .route(
            "/api/v1/admin/accounts/{id}",
            get(admin_actions::show).delete(admin_actions::remove),
        )
        // Epic 22 — audit log reader.
        .route("/api/v1/admin/audit_log", get(admin_audit::list))
        // Epic 22 — relays (manual accept, no Follow handshake).
        .route(
            "/api/v1/admin/relays",
            post(admin_relays::create).get(admin_relays::list),
        )
        .route(
            "/api/v1/admin/relays/{id}/authorize",
            post(admin_relays::authorize),
        )
        .route(
            "/api/v1/admin/relays/{id}",
            axum::routing::delete(admin_relays::remove),
        )
        // Epic 21 — domain blocks (instance moderation).
        .route(
            "/api/v1/admin/domain_blocks",
            post(admin_domain_blocks::create).get(admin_domain_blocks::list),
        )
        .route(
            "/api/v1/admin/domain_blocks/export",
            get(admin_domain_blocks::export_csv),
        )
        .route(
            "/api/v1/admin/domain_blocks/import",
            post(admin_domain_blocks::import_csv)
                // 20k rows plus comments need more than axum's 2 MiB
                // multipart default; reuse the admin import cap plus
                // multipart framing overhead.
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().admin.max_import_size as usize + 64 * 1024,
                )),
        )
        .route(
            "/api/v1/admin/domain_blocks/{id}",
            get(admin_domain_blocks::show)
                .patch(admin_domain_blocks::update)
                .delete(admin_domain_blocks::delete_block),
        )
        // Federation allowlist — mutually exclusive with domain
        // blocks (enforced on writes and at startup).
        .route(
            "/api/v1/admin/domain_allows",
            post(admin_domain_allows::create).get(admin_domain_allows::list),
        )
        .route(
            "/api/v1/admin/domain_allows/export",
            get(admin_domain_allows::export_csv),
        )
        .route(
            "/api/v1/admin/domain_allows/import",
            post(admin_domain_allows::import_csv)
                // Same body cap as the blocklist import: 20k rows
                // plus multipart framing overhead.
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().admin.max_import_size as usize + 64 * 1024,
                )),
        )
        .route(
            "/api/v1/admin/domain_allows/{id}",
            get(admin_domain_allows::show).delete(admin_domain_allows::delete_allow),
        )
        // User settings (epic 10).
        .route("/api/v1/preferences", get(settings::preferences))
        .route(
            "/api/v1/yonder/settings",
            get(settings::get_settings).patch(settings::patch_settings),
        )
        .route(
            "/api/v1/yonder/quote_authorizations",
            get(quote_authorizations::list),
        )
        .route(
            "/api/v1/yonder/quote_authorizations/revoke",
            post(quote_authorizations::revoke),
        )
        // Epic 22 — Yonder-specific admin surfaces: config overlays,
        // frontend selection, VAPID keys, mail templates.
        .route(
            "/api/v1/yonder/admin/settings",
            get(admin_settings::list_settings),
        )
        .route(
            "/api/v1/yonder/admin/settings/{key}",
            get(admin_settings::show_setting)
                .put(admin_settings::set_setting)
                .delete(admin_settings::reset_setting),
        )
        .route(
            "/api/v1/yonder/admin/frontend",
            get(admin_settings::get_frontend).put(admin_settings::set_frontend),
        )
        // Epic 23 — alternative frontends: admin CRUD plus the
        // user-facing list behind the settings picker. Zip installs
        // carry their own body cap, scoped to POST only.
        .route(
            "/api/v1/yonder/admin/frontends",
            get(admin_frontends::list_frontends),
        )
        .route(
            "/api/v1/yonder/admin/frontends",
            post(admin_frontends::install_frontend)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().frontends.max_upload_size as usize + 64 * 1024,
                )),
        )
        .route(
            "/api/v1/yonder/admin/frontends/{name}",
            axum::routing::delete(admin_frontends::delete_frontend),
        )
        .route(
            "/api/v1/yonder/frontends",
            get(admin_frontends::list_available),
        )
        .route(
            "/api/v1/yonder/admin/webpush/generate_keys",
            post(admin_settings::generate_webpush_keys),
        )
        .route(
            "/api/v1/yonder/admin/email_templates/{kind}",
            get(admin_email::get_template).put(admin_email::put_template),
        )
        .route(
            "/api/v1/yonder/admin/email/test",
            post(admin_email::send_test),
        )
        // Account management (epic 11).
        .route(
            "/api/v1/yonder/aliases",
            get(account_management::list_aliases)
                .post(account_management::add_alias)
                .delete(account_management::remove_alias),
        )
        // The two password-reauthenticated moves land on the tight
        // `account_move` bucket; the read-only state GET stays free.
        .route(
            "/api/v1/yonder/move",
            post(account_management::move_account)
                .delete(account_management::cancel_move)
                .route_layer(ratelimit::layer(state, "account_move")),
        )
        .route("/api/v1/yonder/move", get(account_management::get_move))
        .route(
            "/api/v1/yonder/account/delete",
            post(account_management::delete_account),
        )
        .route(
            "/api/v1/yonder/account/password",
            post(account_management::change_password),
        )
        .route(
            "/api/v1/yonder/invites",
            post(invites::create_invite).get(invites::list_invites),
        )
        .route(
            "/api/v1/yonder/invites/{id}",
            axum::routing::delete(invites::revoke_invite),
        )
        .route(
            "/api/v1/yonder/exports",
            post(transfer::create_export).get(transfer::list_exports),
        )
        .route("/api/v1/yonder/exports/{id}", get(transfer::get_export))
        .route(
            "/api/v1/yonder/exports/{id}/download",
            get(transfer::download_export),
        )
        .route(
            "/api/v1/yonder/imports",
            post(transfer::create_import)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().admin.max_import_size as usize + 64 * 1024,
                ))
                .get(transfer::list_imports),
        )
        .route("/api/v1/yonder/imports/{id}", get(transfer::get_import))
        .route(
            "/api/v1/yonder/imports/{id}/cancel",
            post(transfer::cancel_import),
        )
        .route(
            "/api/v1/yonder/imports/{id}/resume",
            post(transfer::resume_import),
        )
        .route(
            "/api/v1/yonder/import_sessions",
            post(transfer::create_import_session),
        )
        .route(
            "/api/v1/yonder/import_connections",
            post(transfer::begin_connection).get(transfer::list_connections),
        )
        .route(
            "/api/v1/yonder/import_connections/callback",
            get(transfer::connection_callback),
        )
        .route(
            "/api/v1/yonder/import_connections/{id}",
            axum::routing::delete(transfer::revoke_connection),
        )
        .route(
            "/api/v1/yonder/statuses/{id}/history",
            get(transfer::status_history),
        )
        // Threadiverse groups (Section 8). Creation carries its own
        // tight bucket; only the follow-request decisions use the
        // ordinary relation bucket below — the remaining group mutations
        // (patch/delete, imagery, moderator add/remove) are unbucketed,
        // matching the `update_credentials` precedent for owner-driven
        // federation writes. Two declarations for one path:
        // `route_layer` covers every method on the route, and the
        // creation bucket must not throttle directory reads.
        .route(
            "/api/v1/yonder/groups",
            post(groups::create_group).route_layer(ratelimit::layer(state, "groups_create")),
        )
        .route("/api/v1/yonder/groups", get(groups::list_groups))
        .route(
            "/api/v1/yonder/groups/{id}",
            get(groups::show_group).delete(groups::delete_group),
        )
        // Group profile editing accepts avatar+header multipart uploads;
        // mirror update_credentials: disable Multipart's own 2 MiB
        // default and enforce the two-upload cap at the route boundary.
        .route(
            "/api/v1/yonder/groups/{id}",
            axum::routing::patch(groups::update_group)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_avatar_size as usize * 2 + 64 * 1024,
                )),
        )
        .route(
            "/api/v1/yonder/groups/{id}/avatar",
            post(groups::upload_avatar)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_avatar_size as usize + 32 * 1024,
                )),
        )
        .route(
            "/api/v1/yonder/groups/{id}/header",
            post(groups::upload_header)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_avatar_size as usize + 32 * 1024,
                )),
        )
        .route(
            "/api/v1/yonder/groups/{id}/moderators",
            get(groups::list_moderators).post(groups::add_moderator),
        )
        .route(
            "/api/v1/yonder/groups/{id}/moderators/{account_id}",
            axum::routing::delete(groups::remove_moderator),
        )
        .route(
            "/api/v1/yonder/groups/{id}/transfer",
            post(groups::transfer_ownership),
        )
        .route(
            "/api/v1/yonder/groups/{id}/follow_requests",
            get(groups::follow_requests),
        )
        .route(
            "/api/v1/yonder/groups/{id}/follow_requests/{account_id}/authorize",
            post(groups::authorize_follow_request).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/groups/{id}/follow_requests/{account_id}/reject",
            post(groups::reject_follow_request).route_layer(ratelimit::layer(state, "relation")),
        )
        // Thread subscriptions (Section 12) — reads behave like
        // timelines, mutations like relationship writes.
        .route(
            "/api/v1/yonder/threads",
            get(threads::list_subscribed).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/statuses/{id}/thread_subscription",
            get(threads::state).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/statuses/{id}/thread_subscription",
            post(threads::subscribe)
                .delete(threads::unsubscribe)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        // Collections (FEP-400e) — every handler 404s while
        // `collections.enabled` is off; reads behave like timelines,
        // mutations like relationship writes.
        .route(
            "/api/v1/yonder/collections",
            get(collections::list).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/collections",
            post(collections::create).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/collections/{id}",
            get(collections::show).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/collections/{id}",
            axum::routing::put(collections::update)
                .delete(collections::delete_collection)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/collections/{id}/statuses",
            get(collections::statuses).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/collections/{id}/statuses/{status_id}",
            post(collections::add_status)
                .delete(collections::remove_status)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/statuses/{id}/collections",
            get(collections::status_collections).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/collections/{id}/follow",
            post(collections::follow)
                .delete(collections::unfollow)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/collections/{id}/owner-follow",
            post(collections::owner_follow)
                .delete(collections::owner_unfollow)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/remote-collections/follow",
            post(collections::remote_follow)
                .delete(collections::remote_unfollow)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/remote-collections/refresh",
            post(collections::remote_refresh).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/yonder/remote-collections/{id}",
            get(collections::remote_show).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/remote-collections/{id}/statuses",
            get(collections::remote_statuses).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/yonder/accounts/{id}/collections",
            get(collections::account_collections).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route("/api/v1/yonder/events/{id}/ics", get(events::event_ics))
        // Section 11 RSVP + organizer management — dedicated
        // `events_rsvp` bucket (RSVP fan-out can be chatty).
        .route(
            "/api/v1/yonder/events/{id}/rsvp",
            axum::routing::post(events::event_rsvp)
                .route_layer(ratelimit::layer(state, "events_rsvp")),
        )
        .route(
            "/api/v1/yonder/events/{id}/invitees",
            axum::routing::post(events::event_invitees)
                .route_layer(ratelimit::layer(state, "events_rsvp")),
        )
        .route(
            "/api/v1/yonder/events/{id}/dm-invites",
            axum::routing::post(events::event_dm_invites)
                .route_layer(ratelimit::layer(state, "events_rsvp")),
        )
        .route(
            "/api/v1/yonder/events/{id}/participants/{account_id}",
            axum::routing::delete(events::event_remove_participant)
                .route_layer(ratelimit::layer(state, "events_rsvp")),
        )
        .route(
            "/api/v1/yonder/events/{id}/participation_requests/{account_id}/{decision}",
            axum::routing::post(events::event_decide_request)
                .route_layer(ratelimit::layer(state, "events_rsvp")),
        )
        .route(
            "/api/v1/yonder/events/{id}/participations",
            get(events::event_participations),
        )
        // Composer address autocomplete — `[events.geocoding]` proxy.
        .route(
            "/api/v1/yonder/geocoding/search",
            get(events::geocoding_search).route_layer(ratelimit::layer(state, "search")),
        )
        // Personalized calendar subscription token (Section 18).
        .route(
            "/api/v1/yonder/calendar/token",
            axum::routing::post(events::calendar_token_create)
                .delete(events::calendar_token_revoke),
        )
        // Events list (Section 15) — `MaybeAuth`, `status` bucket.
        .route(
            "/api/v1/yonder/events",
            get(events::events_list).route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/yonder/history/messages",
            get(transfer::history_messages),
        )
        .route(
            "/api/v1/yonder/history/messages/{id}/media/{index}",
            get(transfer::history_media),
        )
        // Restricted (suspended-account) surface — export-only.
        .route(
            "/api/v1/yonder/restricted/session",
            get(restricted::restricted_session),
        )
        .route(
            "/api/v1/yonder/restricted/logout",
            post(restricted::restricted_logout),
        )
        // Posting (epic 12) — outside the `authentication` bucket;
        // Writes carry their own buckets. `DefaultBodyLimit::max`
        // mirrors the explicit 2 MiB `to_bytes` cap in `parse_body`
        // so the multipart path (Mastodon clients) gets the same
        // limit instead of axum's extractor default.
        .route(
            "/api/v1/statuses",
            axum::routing::post(statuses::create)
                .get(statuses::list_by_ids)
                .route_layer(DefaultBodyLimit::max(2 * 1024 * 1024))
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}",
            get(statuses::show)
                .put(statuses::update)
                .delete(statuses::delete_status)
                .route_layer(DefaultBodyLimit::max(2 * 1024 * 1024))
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route("/api/v1/statuses/{id}/context", get(statuses::context))
        // Lazy remote-thread expansion: one call can fan out to many
        // remote GETs — dedicated `remote_context` bucket.
        .route(
            "/api/v1/statuses/{id}/fetch_remote_context",
            axum::routing::post(statuses::fetch_remote_context)
                .route_layer(ratelimit::layer(state, "remote_context")),
        )
        // Epic 26 — raw source (edit composer) + edit history.
        .route("/api/v1/statuses/{id}/source", get(statuses::source))
        .route("/api/v1/statuses/{id}/history", get(statuses::history))
        // Epic 26 — conversation mutes.
        .route(
            "/api/v1/statuses/{id}/mute",
            axum::routing::post(statuses::mute_conversation)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/statuses/{id}/unmute",
            axum::routing::post(statuses::unmute_conversation)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/statuses/{id}/translate",
            axum::routing::post(statuses::translate)
                .route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/media",
            axum::routing::post(media::upload)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_upload_size as usize + 64 * 1024,
                ))
                .route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/media/{id}",
            axum::routing::put(media::update).get(media::show),
        )
        // Interactions (epic 13) — writes carry the `status` bucket.
        .route(
            "/api/v1/statuses/{id}/favourite",
            axum::routing::post(interactions::favourite)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/yonder/statuses/{id}/downvote",
            axum::routing::post(interactions::downvote)
                .delete(interactions::undownvote)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}/unfavourite",
            axum::routing::post(interactions::unfavourite)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route("/api/v1/favourites", get(interactions::favourites_list))
        .route(
            "/api/v1/statuses/{id}/favourited_by",
            get(interactions::favourited_by),
        )
        .route(
            "/api/v1/statuses/{id}/reblog",
            axum::routing::post(interactions::reblog)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}/unreblog",
            axum::routing::post(interactions::unreblog)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}/reblogged_by",
            get(interactions::reblogged_by),
        )
        .route("/api/v1/statuses/{id}/quotes", get(interactions::quotes))
        .route(
            "/api/v1/statuses/{id}/bookmark",
            axum::routing::post(interactions::bookmark)
                .delete(interactions::unbookmark)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}/unbookmark",
            axum::routing::post(interactions::unbookmark)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route("/api/v1/bookmarks", get(interactions::bookmarks_list))
        .route(
            "/api/v1/statuses/{id}/pin",
            axum::routing::post(interactions::pin).route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/statuses/{id}/unpin",
            axum::routing::post(interactions::unpin).route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/pleroma/statuses/{id}/reactions/{emoji}",
            axum::routing::put(interactions::react)
                .post(interactions::react)
                .delete(interactions::unreact)
                .route_layer(ratelimit::layer(state, "status")),
        )
        .route(
            "/api/v1/pleroma/statuses/{id}/reactions",
            get(interactions::reactions_list),
        )
        // Social graph (epic 14) — reads are unlayered; writes carry
        // the `relation` bucket.
        .route(
            "/api/v1/accounts/relationships",
            get(relationships::relationships),
        )
        .route(
            "/api/v1/accounts/{id}/follow",
            post(relationships::follow)
                .delete(relationships::unfollow)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/unfollow",
            post(relationships::unfollow).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/follows",
            post(relationships::follow_by_uri).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/followers",
            get(relationships::followers),
        )
        .route(
            "/api/v1/accounts/{id}/following",
            get(relationships::following),
        )
        .route("/api/v1/accounts/{id}/lists", get(lists::account_lists))
        .route(
            "/api/v1/accounts/{id}/note",
            post(relationships::note).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/subscribe",
            post(relationships::subscribe_account)
                .delete(relationships::unsubscribe_account)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/unsubscribe",
            post(relationships::unsubscribe_account)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        // Remote outbox backfill — the "sync posts from remote"
        // profile action. Dedicated `remote_sync` bucket: one call can
        // fan out to several remote requests.
        .route(
            "/api/v1/accounts/{id}/sync_remote",
            post(accounts::sync_remote).route_layer(ratelimit::layer(state, "remote_sync")),
        )
        .route("/api/v1/follow_requests", get(follow_requests::list))
        .route(
            "/api/v1/follow_requests/{id}/authorize",
            post(follow_requests::authorize).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/follow_requests/{id}/reject",
            post(follow_requests::reject).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/follow_requests/{id}",
            axum::routing::delete(follow_requests::reject)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/block",
            post(blocks::block)
                .delete(blocks::unblock)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/unblock",
            post(blocks::unblock).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/mute",
            post(blocks::mute)
                .delete(blocks::unmute)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/accounts/{id}/unmute",
            post(blocks::unmute).route_layer(ratelimit::layer(state, "relation")),
        )
        .route("/api/v1/blocks", get(blocks::blocked))
        .route("/api/v1/mutes", get(blocks::muted))
        .route("/api/v1/domain_blocks", get(blocks::domain_blocks))
        .route(
            "/api/v1/domain_blocks",
            post(blocks::block_domain)
                .delete(blocks::unblock_domain)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route("/api/v1/lists", get(lists::list))
        .route(
            "/api/v1/lists",
            post(lists::create).route_layer(ratelimit::layer(state, "relation")),
        )
        .route("/api/v1/lists/{id}", get(lists::show))
        .route(
            "/api/v1/lists/{id}",
            axum::routing::put(lists::update)
                .delete(lists::delete_list)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route("/api/v1/lists/{id}/accounts", get(lists::members))
        .route(
            "/api/v1/lists/{id}/accounts",
            post(lists::add_accounts)
                .delete(lists::remove_accounts)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route("/api/v1/polls/{id}", get(polls::show))
        .route(
            "/api/v1/polls/{id}/votes",
            axum::routing::post(polls::vote).route_layer(ratelimit::layer(state, "status")),
        )
        .route("/api/v1/scheduled_statuses", get(scheduled_statuses::list))
        .route(
            "/api/v1/scheduled_statuses/{id}",
            get(scheduled_statuses::show)
                .put(scheduled_statuses::update)
                .delete(scheduled_statuses::cancel),
        )
        // Registration gets only the dedicated `account_creation`
        // bucket — registered after the `authentication` route_layer
        // above so it isn't double-counted.
        .route(
            "/api/v1/accounts",
            post(accounts::register).route_layer(ratelimit::layer(state, "account_creation")),
        )
        // Public invite check — outside the `authentication` bucket,
        // counted against `account_creation` like registration itself.
        .route(
            "/api/v1/yonder/invites/check/{code}",
            get(invites::check_invite).route_layer(ratelimit::layer(state, "account_creation")),
        )
        // Profile pages (epic 18) — public reads registered after the
        // `authentication` layer so they count solely against the
        // `timeline` read bucket, like the timeline endpoints below.
        .route(
            "/api/v1/accounts/{id}",
            get(accounts::get_account).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/accounts/{id}/statuses",
            get(accounts::account_statuses).route_layer(ratelimit::layer(state, "timeline")),
        )
        // Epic 25 — handle lookup for `/@acct` profile URLs. Public
        // like the profile reads above; counted against `search`
        // (bounded remote-resolve amplification, see `accounts::lookup`).
        .route(
            "/api/v1/accounts/lookup",
            get(accounts::lookup).route_layer(ratelimit::layer(state, "search")),
        )
        // Epic 25 — direct-message conversations: reads on `timeline`,
        // marker writes on `relation`.
        .route(
            "/api/v1/conversations",
            get(conversations::list_conversations).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/conversations/{id}/statuses",
            get(conversations::conversation_statuses)
                .route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/conversations/{id}/read",
            post(conversations::mark_conversation_read)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/conversations/{id}",
            axum::routing::delete(conversations::delete_conversation)
                .route_layer(ratelimit::layer(state, "relation")),
        )
        // Timelines (epic 15) — registered after the `authentication`
        // layer so reads count solely against the `timeline` bucket.
        .route(
            "/api/v1/timelines/home",
            get(timelines::home).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/timelines/public",
            get(timelines::public).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/timelines/list/{id}",
            get(timelines::list_timeline).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/timelines/tag/{hashtag}",
            get(timelines::tag).route_layer(ratelimit::layer(state, "timeline")),
        )
        // Epic 20 — hashtags and trends (timeline read bucket / relation writes).
        .route(
            "/api/v1/tags/{name}",
            get(tags::show).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/tags/{name}/follow",
            post(tags::follow).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/tags/{name}/unfollow",
            post(tags::unfollow).route_layer(ratelimit::layer(state, "relation")),
        )
        .route(
            "/api/v1/followed_tags",
            get(tags::followed_tags).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/trends/tags",
            get(trends::tags_trending).route_layer(ratelimit::layer(state, "timeline")),
        )
        // Epic 26 — trending statuses/links + the deprecated
        // `/trends` alias older apps still poll.
        .route(
            "/api/v1/trends/statuses",
            get(trends::statuses_trending).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/trends/links",
            get(trends::links_trending).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/trends",
            get(trends::trends_legacy).route_layer(ratelimit::layer(state, "timeline")),
        )
        // Epic 20 — custom emoji. Public catalogue on the timeline
        // bucket; admin surface on `media` (upload-shaped writes).
        .route(
            "/api/v1/custom_emojis",
            get(custom_emojis::list).route_layer(ratelimit::layer(state, "timeline")),
        )
        .route(
            "/api/v1/admin/emojis",
            post(emoji_admin::create)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_emoji_size as usize + 64 * 1024,
                ))
                .get(emoji_admin::list)
                .route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/admin/emojis/import_zip",
            post(emoji_admin::import_zip)
                .route_layer(DefaultBodyLimit::disable())
                .route_layer(tower_http::limit::RequestBodyLimitLayer::new(
                    state.config().media.max_emoji_zip_uncompressed as usize + 64 * 1024,
                ))
                .route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/admin/emojis/import_dir",
            post(emoji_admin::import_dir).route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/admin/emojis/{id}",
            get(emoji_admin::show)
                .patch(emoji_admin::update)
                .delete(emoji_admin::delete_emoji)
                .route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/admin/emoji_packs",
            post(emoji_admin::create_pack)
                .get(emoji_admin::list_packs)
                .route_layer(ratelimit::layer(state, "media")),
        )
        .route(
            "/api/v1/admin/emoji_packs/{id}",
            axum::routing::patch(emoji_admin::update_pack)
                .delete(emoji_admin::delete_pack)
                .route_layer(ratelimit::layer(state, "media")),
        )
        // Epic 16 — notifications (no rate-limit bucket; Mastodon
        // doesn't throttle these). Static segments (`policy`,
        // `requests`) win over `/notifications/{id}` by routing
        // precedence — `{id}` can no longer 400 on the word.
        .route("/api/v1/notifications", get(notifications::list))
        .route(
            "/api/v1/notifications/policy",
            get(notifications::get_policy).put(notifications::put_policy),
        )
        .route(
            "/api/v1/notifications/requests",
            get(notifications::requests),
        )
        .route(
            "/api/v1/notifications/requests/{id}/accept",
            post(notifications::accept_request),
        )
        .route(
            "/api/v1/notifications/requests/{id}/dismiss",
            post(notifications::dismiss_request),
        )
        .route("/api/v1/notifications/clear", post(notifications::clear))
        .route("/api/v1/notifications/read", post(notifications::mark_read))
        .route(
            "/api/v1/notifications/unread_count",
            get(notifications::unread_count),
        )
        .route("/api/v1/notifications/{id}", get(notifications::show))
        .route(
            "/api/v1/notifications/{id}/dismiss",
            post(notifications::dismiss),
        )
        // Epic 17 — search (own `search` bucket, like timelines).
        .route(
            "/api/v1/search",
            get(search::search_v1).route_layer(ratelimit::layer(state, "search")),
        )
        // Epic 26 — client-API compat endpoints the mobile apps hit.
        // Timeline markers (Mastodon home/notifications last-read).
        .route(
            "/api/v1/markers",
            get(markers::get_markers).post(markers::save_markers),
        )
        // Announcements (always empty — no announcement feature yet).
        .route("/api/v1/announcements", get(announcements::list))
        .route(
            "/api/v1/announcements/{id}/dismiss",
            post(announcements::dismiss),
        )
        .route(
            "/api/v1/announcements/{id}/reactions/{name}",
            axum::routing::put(announcements::add_reaction).delete(announcements::delete_reaction),
        )
        // Legacy v1 filters — compat shim over the v2 storage.
        .route("/api/v1/filters", get(filters::list).post(filters::create))
        .route(
            "/api/v1/filters/{id}",
            get(filters::show)
                .put(filters::update)
                .delete(filters::delete_filter),
        )
        // WebPush subscription CRUD.
        .route(
            "/api/v1/push/subscription",
            get(push::show)
                .post(push::create)
                .put(push::update)
                .delete(push::delete_subscription),
        )
        // Featured hashtags (own list + management).
        .route(
            "/api/v1/featured_tags",
            get(featured_tags::list).post(featured_tags::create),
        )
        .route(
            "/api/v1/featured_tags/suggestions",
            get(featured_tags::suggestions),
        )
        .route(
            "/api/v1/featured_tags/{id}",
            axum::routing::delete(featured_tags::unfeature),
        )
        // Account search + familiar followers + per-account featured
        // tags — static segments outrank `/accounts/{id}`.
        .route("/api/v1/accounts/search", get(accounts::search_accounts))
        .route(
            "/api/v1/accounts/familiar_followers",
            get(accounts::familiar_followers),
        )
        .route(
            "/api/v1/accounts/{id}/featured_tags",
            get(accounts::account_featured_tags),
        )
        // Domain-block preview (block-confirmation sheet counts).
        .route(
            "/api/v1/domain_blocks/preview",
            get(blocks::domain_block_preview),
        )
        // Resend the verification mail (onboarding activation).
        .route(
            "/api/v1/emails/confirmations",
            post(accounts::resend_confirmation),
        )
}

/// OpenAPI fragment merged into the root document.
#[derive(utoipa::OpenApi)]
#[openapi(paths(
    accounts::register,
    accounts::verify_credentials,
    accounts::update_credentials,
    accounts::verify_email,
    accounts::redeem_password_reset,
    accounts::get_account,
    accounts::account_statuses,
    apps::create_app,
    apps::verify_credentials,
    apps::authorized_applications,
    apps::revoke_authorization,
    tokens::create_token,
    tokens::list_tokens,
    tokens::revoke_token,
    sessions::list_sessions,
    sessions::revoke_session,
    two_factor::status,
    two_factor::totp_setup,
    two_factor::totp_confirm,
    two_factor::totp_delete,
    two_factor::backup_codes,
    two_factor::webauthn_register_begin,
    two_factor::webauthn_register,
    two_factor::webauthn_credentials,
    two_factor::webauthn_rename,
    two_factor::webauthn_delete,
    two_factor::disable,
    instance::instance,
    instance::peers,
    instance::logo,
    instance::banner,
    instance::domain_blocks,
    settings::preferences,
    settings::get_settings,
    settings::patch_settings,
    quote_authorizations::list,
    quote_authorizations::revoke,
    account_management::list_aliases,
    account_management::add_alias,
    account_management::remove_alias,
    account_management::move_account,
    account_management::cancel_move,
    account_management::delete_account,
    account_management::change_password,
    invites::create_invite,
    invites::list_invites,
    invites::revoke_invite,
    invites::check_invite,
    transfer::create_export,
    transfer::list_exports,
    transfer::get_export,
    transfer::download_export,
    transfer::begin_connection,
    transfer::list_connections,
    transfer::connection_callback,
    transfer::revoke_connection,
    transfer::create_import_session,
    transfer::cancel_import,
    transfer::resume_import,
    transfer::status_history,
    transfer::history_messages,
    transfer::history_media,
    transfer::create_import,
    transfer::list_imports,
    transfer::get_import,
    restricted::restricted_session,
    restricted::restricted_logout,
    statuses::create,
    statuses::show,
    statuses::context,
    statuses::fetch_remote_context,
    statuses::translate,
    statuses::update,
    statuses::delete_status,
    statuses::source,
    statuses::history,
    statuses::list_by_ids,
    statuses::mute_conversation,
    statuses::unmute_conversation,
    interactions::favourite,
    interactions::unfavourite,
    interactions::downvote,
    interactions::undownvote,
    interactions::favourites_list,
    interactions::favourited_by,
    interactions::reblog,
    interactions::unreblog,
    interactions::reblogged_by,
    interactions::quotes,
    interactions::bookmark,
    interactions::unbookmark,
    interactions::bookmarks_list,
    interactions::pin,
    interactions::unpin,
    interactions::react,
    relationships::follow,
    relationships::unfollow,
    relationships::follow_by_uri,
    relationships::relationships,
    relationships::followers,
    relationships::following,
    relationships::note,
    relationships::subscribe_account,
    relationships::unsubscribe_account,
    follow_requests::list,
    follow_requests::authorize,
    follow_requests::reject,
    blocks::block,
    blocks::unblock,
    blocks::mute,
    blocks::unmute,
    blocks::blocked,
    blocks::muted,
    blocks::domain_blocks,
    blocks::block_domain,
    blocks::unblock_domain,
    lists::list,
    lists::create,
    lists::show,
    lists::update,
    lists::delete_list,
    lists::members,
    lists::add_accounts,
    lists::remove_accounts,
    lists::account_lists,
    interactions::unreact,
    interactions::reactions_list,
    media::upload,
    media::update,
    polls::show,
    polls::vote,
    timelines::home,
    timelines::public,
    timelines::list_timeline,
    timelines::tag,
    notifications::list,
    notifications::show,
    notifications::clear,
    notifications::mark_read,
    notifications::dismiss,
    notifications::unread_count,
    notifications::get_policy,
    notifications::put_policy,
    notifications::requests,
    notifications::accept_request,
    notifications::dismiss_request,
    scheduled_statuses::list,
    scheduled_statuses::show,
    scheduled_statuses::update,
    scheduled_statuses::cancel,
    search::search_v1,
    accounts::lookup,
    accounts::search_accounts,
    accounts::familiar_followers,
    accounts::account_featured_tags,
    accounts::sync_remote,
    accounts::resend_confirmation,
    directory::list_directory,
    markers::get_markers,
    markers::save_markers,
    announcements::list,
    announcements::dismiss,
    announcements::add_reaction,
    announcements::delete_reaction,
    filters::list,
    filters::show,
    filters::create,
    filters::update,
    filters::delete_filter,
    push::show,
    push::create,
    push::update,
    push::delete_subscription,
    featured_tags::list,
    featured_tags::create,
    featured_tags::unfeature,
    featured_tags::suggestions,
    blocks::domain_block_preview,
    instance::extended_description,
    media::show,
    conversations::list_conversations,
    conversations::conversation_statuses,
    conversations::mark_conversation_read,
    conversations::delete_conversation,
    tags::show,
    tags::follow,
    tags::unfollow,
    tags::followed_tags,
    trends::tags_trending,
    trends::statuses_trending,
    trends::links_trending,
    trends::trends_legacy,
    custom_emojis::list,
    emoji_admin::create,
    emoji_admin::list,
    emoji_admin::show,
    emoji_admin::update,
    emoji_admin::delete_emoji,
    emoji_admin::import_zip,
    emoji_admin::import_dir,
    emoji_admin::create_pack,
    emoji_admin::list_packs,
    emoji_admin::update_pack,
    emoji_admin::delete_pack,
    reports::file,
    reports::admin_list,
    reports::admin_show,
    reports::admin_resolve,
    reports::admin_reopen,
    reports::admin_assign_self,
    reports::admin_unassign,
    admin_actions::list,
    admin_actions::create,
    admin_actions::remove,
    admin_actions::action,
    admin_actions::reverse,
    admin_actions::set_role,
    admin_actions::status_action,
    admin_actions::show,
    admin_actions::reset_password,
    admin_actions::email_reset,
    admin_audit::list,
    admin_relays::list,
    admin_relays::create,
    admin_relays::authorize,
    admin_relays::remove,
    admin_settings::list_settings,
    admin_settings::show_setting,
    admin_settings::set_setting,
    admin_settings::reset_setting,
    admin_settings::get_frontend,
    admin_settings::set_frontend,
    admin_frontends::list_frontends,
    admin_frontends::install_frontend,
    admin_frontends::delete_frontend,
    admin_frontends::list_available,
    admin_settings::generate_webpush_keys,
    admin_email::get_template,
    admin_email::put_template,
    admin_email::send_test,
    admin_domain_blocks::create,
    admin_domain_blocks::list,
    admin_domain_blocks::show,
    admin_domain_blocks::update,
    admin_domain_blocks::delete_block,
    admin_domain_blocks::export_csv,
    admin_domain_blocks::import_csv,
    admin_domain_allows::create,
    admin_domain_allows::list,
    admin_domain_allows::show,
    admin_domain_allows::delete_allow,
    admin_domain_allows::export_csv,
    admin_domain_allows::import_csv,
    groups::list_groups,
    groups::create_group,
    groups::show_group,
    groups::update_group,
    groups::delete_group,
    groups::upload_avatar,
    groups::upload_header,
    groups::list_moderators,
    groups::add_moderator,
    groups::remove_moderator,
    groups::transfer_ownership,
    groups::follow_requests,
    groups::authorize_follow_request,
    groups::reject_follow_request,
    threads::subscribe,
    threads::state,
    threads::unsubscribe,
    threads::list_subscribed,
    events::event_ics,
    events::event_rsvp,
    events::event_invitees,
    events::event_dm_invites,
    events::event_remove_participant,
    events::event_decide_request,
    events::event_participations,
    events::calendar_token_create,
    events::calendar_token_revoke,
    events::events_list,
    collections::list,
    collections::create,
    collections::show,
    collections::update,
    collections::delete_collection,
    collections::statuses,
    collections::add_status,
    collections::remove_status,
    collections::status_collections,
    collections::follow,
    collections::unfollow,
    collections::owner_follow,
    collections::owner_unfollow,
    collections::remote_follow,
    collections::remote_unfollow,
    collections::remote_refresh,
    collections::remote_show,
    collections::remote_statuses,
    collections::account_collections
))]
pub struct ApiDoc;
