//! End-to-end integration tests — every container-backed suite merged
//! into one target so libtest runs them all in parallel (default
//! `--test-threads` = available cores) against a single shared
//! Postgres+Redis pair (`harness` namespaces each test by database and
//! key prefix).
//!
//! `tests/config.rs` stays a separate target: `figment::Jail` mutates
//! process env vars, which must not leak into the shared-infra tests.

mod harness;

mod account_management;
mod activitypub;
mod admin;
mod auth;
mod auto_delete;
mod cli;
mod client_compat;
mod collections;
mod conversations;
mod db;
mod directory;
mod feeds;
mod filters_tags_emoji;
mod frontends;
mod groups;
mod http;
mod interactions;
mod lookup;
mod media;
mod moderation;
mod move_reliability;
mod notifications;
mod posting;
mod profile;
mod redis;
mod remote_sync;
mod remote_thread;
mod search;
mod settings;
mod social_graph;
mod threads;
mod timelines;
mod transfer_archives;
mod two_factor;
mod webmentions;
