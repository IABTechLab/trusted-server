use std::collections::BTreeSet;

// Strips lines whose first non-whitespace token is `//`.
//
// Known limitations (both produce false positives, never false negatives):
// - String literals: `"fastly::Request"` in a test assertion would trigger a
//   spurious failure even though it is not a real Fastly dependency.
// - Block comments: `/* fastly::Request */` is not stripped. A banned pattern
//   inside a block comment causes a spurious failure; one hidden *outside* a
//   block comment is still caught by the non-comment portions of the line.
//
// False positives are safe for a guard test — they cause a noisy failure that
// forces investigation rather than letting a real regression slip through
// silently. False negatives are not possible with the current banned-pattern
// list because none of the migrated files use block comments in practice.
fn strip_line_comments(source: &str) -> String {
    source
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fastly_sdk_pattern() -> regex::Regex {
    regex::Regex::new(r"\b(?:use\s+fastly\b|fastly::)")
        .expect("should compile migration guard regex")
}

// Use the same literal for the inventory and the source that gets scanned.
macro_rules! checked_sources {
    ($($path:literal),+ $(,)?) => {
        &[$(($path, include_str!($path))),+]
    };
}

const CHECKED_SOURCES: &[(&str, &str)] = checked_sources![
    "asset_image_optimizer.rs",
    "asset_path.rs",
    "auction/config.rs",
    "auction/context.rs",
    "auction/endpoints.rs",
    "auction/formats.rs",
    "auction/mod.rs",
    "auction/openrtb.rs",
    "auction/openrtb/tests.rs",
    "auction/orchestrator.rs",
    "auction/plan.rs",
    "auction/profile.rs",
    "auction/provider.rs",
    "auction/routing.rs",
    "auction/telemetry.rs",
    "auction/test_support.rs",
    "auction/types.rs",
    "auction_config_types.rs",
    "auth.rs",
    "bounded_buffer.rs",
    "cache_policy.rs",
    "cache_purge.rs",
    "config.rs",
    "config_payload.rs",
    "consent/extraction.rs",
    "consent/gpp.rs",
    "consent/gpp/posted_tcf.rs",
    "consent/jurisdiction.rs",
    "consent/mod.rs",
    "consent/tcf.rs",
    "consent/types.rs",
    "consent/us_privacy.rs",
    "consent_config.rs",
    "constants.rs",
    "cookies.rs",
    "cookies/template_cache_policy.rs",
    "creative.rs",
    "creative_opportunities.rs",
    "ec/admin.rs",
    "ec/after_response.rs",
    "ec/app.rs",
    "ec/app/lifecycle.rs",
    "ec/app/lookups.rs",
    "ec/app/route.rs",
    "ec/app/route_tests.rs",
    "ec/app/sliding_tests.rs",
    "ec/auth.rs",
    "ec/batch_sync.rs",
    "ec/consent.rs",
    "ec/consent_update.rs",
    "ec/cookies.rs",
    "ec/coordinator/mod.rs",
    "ec/coordinator/results.rs",
    "ec/coordinator/transport.rs",
    "ec/coordinator/validate.rs",
    "ec/device.rs",
    "ec/eid_types.rs",
    "ec/eids.rs",
    "ec/finalize.rs",
    "ec/generation.rs",
    "ec/identify.rs",
    "ec/ja4_family.rs",
    "ec/kv.rs",
    "ec/kv_backend.rs",
    "ec/kv_types.rs",
    "ec/mirror.rs",
    "ec/mod.rs",
    "ec/page_load.rs",
    "ec/partner.rs",
    "ec/prebid_eids.rs",
    "ec/provider.rs",
    "ec/provider_defaults.rs",
    "ec/rate_limiter.rs",
    "ec/record_backend.rs",
    "ec/registry.rs",
    "ec/sharedid.rs",
    "ec/storage.rs",
    "ec/write_plan.rs",
    "edge_app.rs",
    "edge_cookie.rs",
    "edgezero_manifest.rs",
    "error.rs",
    "forwarder.rs",
    "geo.rs",
    "health.rs",
    "host_header.rs",
    "host_rewrite.rs",
    "html_processor.rs",
    "html_processor/finish.rs",
    "http_util.rs",
    "integrations/adserver_mock.rs",
    "integrations/aps.rs",
    "integrations/datadome.rs",
    "integrations/datadome/protection.rs",
    "integrations/datadome/protection_scope.rs",
    "integrations/didomi.rs",
    "integrations/google_tag_manager.rs",
    "integrations/gpt.rs",
    "integrations/gpt_diagnostics.rs",
    "integrations/js_asset_proxy.rs",
    "integrations/lockr.rs",
    "integrations/mod.rs",
    "integrations/nextjs/mod.rs",
    "integrations/nextjs/rsc.rs",
    "integrations/nextjs/rsc_placeholders.rs",
    "integrations/nextjs/rsc_stream.rs",
    "integrations/nextjs/script_lexer.rs",
    "integrations/nextjs/script_rewriter.rs",
    "integrations/nextjs/shared.rs",
    "integrations/osano.rs",
    "integrations/permutive.rs",
    "integrations/prebid.rs",
    "integrations/registry.rs",
    "integrations/sdk_url.rs",
    "integrations/sdk_url_test_support.rs",
    "integrations/sourcepoint.rs",
    "integrations/testlight.rs",
    "ja4_debug.rs",
    "lib.rs",
    "openrtb.rs",
    "outbound.rs",
    "platform/error.rs",
    "platform/kv.rs",
    "platform/mod.rs",
    "platform/template_assembly.rs",
    "platform/template_cache.rs",
    "platform/test_support.rs",
    "platform/timer.rs",
    "platform/traits.rs",
    "platform/types.rs",
    "price_bucket.rs",
    "proxy.rs",
    "proxy_policy.rs",
    "proxy_query.rs",
    "publisher.rs",
    "publisher/html_finalization.rs",
    "publisher/tests/owner_tests.rs",
    "redacted.rs",
    "request_signing/discovery.rs",
    "request_signing/endpoints.rs",
    "request_signing/jwks.rs",
    "request_signing/mod.rs",
    "request_signing/rotation.rs",
    "request_signing/signing.rs",
    "reserved_path.rs",
    "response_header_rewrite.rs",
    "response_privacy.rs",
    "rsc_flight.rs",
    "runtime_env.rs",
    "s3_sigv4.rs",
    "secret_resolution.rs",
    "settings.rs",
    "settings_data.rs",
    "signed_url.rs",
    "streaming_processor.rs",
    "streaming_processor/finish.rs",
    "streaming_replacer.rs",
    "test_support.rs",
    "test_support/async_html_finalization.rs",
    "test_support/body_read.rs",
    "test_support/geo_consent.rs",
    "test_support/identity_conformance.rs",
    "test_support/ja4.rs",
    "test_support/logging.rs",
    "test_support/named_route_inputs.rs",
    "test_support/publisher_input_cap.rs",
    "test_support/record_ec.rs",
    "test_support/scripted_client.rs",
    "test_support/telemetry.rs",
    "tester_cookie.rs",
    "trace/actions.rs",
    "trace/auction.rs",
    "trace/carry.rs",
    "trace/context.rs",
    "trace/cookies.rs",
    "trace/dispatch.rs",
    "trace/mod.rs",
    "trace/routes.rs",
    "trace/shell.rs",
    "trace/slot_refs.rs",
    "trace/types.rs",
    "tsjs.rs",
    "version_header.rs",
];

#[test]
fn core_modules_do_not_reference_the_fastly_sdk() {
    let banned = fastly_sdk_pattern();

    for &(path, source) in CHECKED_SOURCES {
        let uncommented = strip_line_comments(source);
        assert!(
            !banned.is_match(&uncommented),
            "{path} should not reference the Fastly SDK — core is platform-agnostic"
        );
    }
}

#[test]
fn every_core_source_is_checked_exactly_once() {
    let sources: &[&str] = include!(concat!(env!("OUT_DIR"), "/rust_sources.rs"));
    let mut remaining: BTreeSet<_> = sources.iter().copied().collect();
    // This file contains the forbidden patterns themselves.
    remaining.remove("migration_guards.rs");
    for &(path, _) in CHECKED_SOURCES {
        assert!(
            remaining.remove(path),
            "{path} should be a unique core source"
        );
    }
    assert!(
        remaining.is_empty(),
        "should add unchecked sources to CHECKED_SOURCES: {remaining:?}"
    );
}
