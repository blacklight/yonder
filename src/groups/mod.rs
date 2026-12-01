//! Local Threadiverse-style groups (communities).
//!
//! A local group is a first-class `accounts` row with
//! `actor_type='Group'` and no `users` row. This module owns the
//! service-layer rules: creation/update/delete, moderator management,
//! and ownership reassignment used by the REST and account-lifecycle
//! surfaces.

pub mod announce;
pub mod api;
pub mod context;
pub mod federation;
pub mod inbound;
pub mod lemmy;
pub mod threads;
