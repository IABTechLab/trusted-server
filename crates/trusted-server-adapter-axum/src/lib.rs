//! Native Axum adapter with strict prepared-store startup.
//!
//! Runtime settings and immutable store snapshots are validated before the RC
//! listener becomes ready. Reader geography remains unavailable on native.

// Unit tests may buffer bodies with `Body::into_bytes`; production code must not.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

/// Application routing and handler registration for the Axum dev server.
pub mod app;
/// Request middleware (auth, response finalisation).
pub mod middleware;
/// Native platform services using the incoming request's `EdgeZero` client.
pub mod platform;
/// Prepared-store initialization and immutable native snapshots.
pub mod startup;
