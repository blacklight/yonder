//! Yonder — a Mastodon-compatible ActivityPub server in Rust.
//!
//! This crate is the single `yonder` binary's library half: every epic adds
//! its domain code as a module here while `main.rs` stays a thin shell over
//! [`cli::main`].

pub mod activitypub;
pub mod admin;
pub mod auth;
pub mod banner;
pub mod cache;
pub mod cli;
pub mod collections;
pub mod config;
pub mod db;
pub mod emoji;
pub mod error;
pub mod events;
pub mod feeds;
pub mod filters;
pub mod frontends;
pub mod groups;
pub mod http;
pub mod i18n;
pub mod instance_stats;
pub mod interactions;
pub mod jobs;
pub mod logging;
pub mod media;
pub mod moderation;
pub mod notifications;
pub mod posts;
pub mod search;
pub mod social;
pub mod tags;
pub mod timelines;
pub mod translation;
pub mod urls;
pub mod users;
pub mod webmentions;

pub use error::{Error, Result};
