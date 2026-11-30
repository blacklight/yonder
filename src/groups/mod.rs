//! Local Threadiverse-style groups (communities).
//!
//! A local group is a first-class `accounts` row with
//! `actor_type='Group'` and no `users` row. This module owns the
//! service-layer rules: creation/update/delete, moderator management,
//! and ownership reassignment used by the REST and account-lifecycle
//! surfaces.

pub mod api;
