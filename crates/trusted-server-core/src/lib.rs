//! Common functionality for the trusted server.
//!
//! This crate provides shared types, utilities, and abstractions used by both
//! the Fastly edge implementation and local development/testing environments.
//!
//! # Modules
//!
//! - [`auth`]: Basic authentication enforcement helpers
//! - [`constants`]: Application-wide constants and configuration values
//! - [`cookies`]: Cookie parsing and generation utilities
//! - [`error`]: Error types and error handling utilities
//! - [`consent`]: Consent signal extraction and logging
//! - [`geo`]: Geographic location utilities and DMA code extraction
//! - [`models`]: Data models for ad serving and callbacks
//! - [`outbound`]: Outbound request settings and failure mapping
//! - [`integrations::prebid`]: Prebid integration and real-time bidding support
//! - [`settings`]: Configuration management and validation
//! - [`streaming_replacer`]: Streaming URL replacement for large responses
//! - [`ec`]: Edge Cookie (EC) identity subsystem — ID generation, consent gating, lifecycle
//! - [`test_support`]: Testing utilities and mocks
//! - [`tester_cookie`]: Optional tester-cookie endpoint helpers

// Unit tests may buffer bodies with `Body::into_bytes`; production code must not.
#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![cfg_attr(
    test,
    allow(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::panic,
        clippy::dbg_macro,
        clippy::unwrap_used,
        reason = "tests use direct diagnostics and panic-on-failure helpers"
    )
)]

pub mod access_telemetry;
pub(crate) mod asset_image_optimizer;
pub mod auction;
pub mod auction_config_types;
pub mod auth;
mod bounded_buffer;
pub mod cache_policy;
pub mod cache_purge;
pub mod config;
pub mod config_payload;
pub mod consent;
pub mod consent_config;
pub mod constants;
pub mod cookies;
pub mod creative;
pub mod creative_opportunities;
pub mod ec;
pub mod edge_app;
pub(crate) mod edge_cookie;
pub mod edgezero_manifest;
pub mod error;
pub mod forwarder;
pub mod geo;
pub mod health;
pub mod host_header;
pub(crate) mod host_rewrite;
pub mod html_processor;
pub mod http_util;
pub mod integrations;
pub mod models;
pub mod openrtb;
pub mod outbound;
pub mod platform;
pub mod price_bucket;
pub mod proxy;
pub mod proxy_policy;
mod proxy_query;
pub mod publisher;
pub mod redacted;
pub mod request_signing;
pub mod request_timing;
mod reserved_path;
pub(crate) mod response_header_rewrite;
pub mod response_privacy;
pub mod rsc_flight;
mod runtime_env;
pub(crate) mod s3_sigv4;
pub mod secret_resolution;
pub mod settings;
pub mod settings_data;
pub mod streaming_processor;
pub mod streaming_replacer;
pub mod test_support;
pub mod tester_cookie;
pub mod trace;
pub mod tsjs;
pub mod version_header;

#[cfg(test)]
mod migration_guards;
