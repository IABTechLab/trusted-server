//! Shared Bearer-token authentication helpers for EC partner endpoints.
//!
//! Used by both `/_ts/api/v1/identify` and `/_ts/api/v1/batch-sync` so
//! authentication hardening stays consistent across endpoints.

use edgezero_core::body::Body as EdgeBody;
use http::Request;

use super::partner::hash_api_key;
use super::registry::{PartnerConfig, PartnerRegistry};

/// Authenticates a request via Bearer token, returning the matching partner.
pub(super) fn authenticate_bearer<'r>(
    registry: &'r PartnerRegistry,
    req: &Request<EdgeBody>,
) -> Option<&'r PartnerConfig> {
    let header_value = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())?;
    let token = parse_bearer_token(header_value)?;
    let key_hash = hash_api_key(token);
    registry.find_by_api_key_hash(&key_hash)
}

fn parse_bearer_token(header_value: &str) -> Option<&str> {
    let mut parts = header_value.split_whitespace();
    let scheme = parts.next()?;
    let token = parts.next()?;

    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return None;
    }
    if parts.next().is_some() {
        return None;
    }

    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;

    const VALID_API_TOKEN: &str = "auth-test-token-32-bytes-minimum";

    fn make_test_partner(source_domain: &str, api_token: &str) -> EcPartner {
        EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: true,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(api_token.to_owned())),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: vec![],
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: None,
            tcf_vendor_id: None,
        }
    }

    #[test]
    fn bearer_parser_accepts_only_a_token_after_the_scheme() {
        for (header, expected) in [
            ("Bearer tok", Some("tok")),
            ("bearer tok", Some("tok")),
            ("BEARER tok", Some("tok")),
            ("Bearer", None),
            ("Bearer ", None),
            ("Basic abc", None),
            ("Bearer a b", None),
        ] {
            assert_eq!(
                parse_bearer_token(header),
                expected,
                "{header:?}: should parse a valid bearer token only"
            );
        }
    }

    #[test]
    fn authenticates_only_a_configured_bearer_token() {
        let allowed =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build authorized partner registry");
        let mut disabled_partner = make_test_partner("ssp.example.com", VALID_API_TOKEN);
        disabled_partner.api_token = None;
        let disabled = PartnerRegistry::from_config(&[disabled_partner])
            .expect("should build registry without token");
        let empty = PartnerRegistry::empty();
        let bearer = format!("Bearer {VALID_API_TOKEN}");

        for (case, registry, header, expected) in [
            (
                "configured bearer",
                &allowed,
                Some(bearer.as_str()),
                Some("ssp.example.com"),
            ),
            ("missing authorization", &empty, None, None),
            (
                "non-bearer authorization",
                &empty,
                Some("Basic dXNlcjpwYXNz"),
                None,
            ),
            (
                "partner without API access",
                &disabled,
                Some(bearer.as_str()),
                None,
            ),
        ] {
            let mut builder = Request::builder()
                .method("GET")
                .uri("https://edge.example.com/_ts/api/v1/identify");
            if let Some(header) = header {
                builder = builder.header("authorization", header);
            }
            let request = builder
                .body(EdgeBody::empty())
                .expect("should build test request");

            let partner = authenticate_bearer(registry, &request);
            assert_eq!(
                partner.map(|entry| entry.source_domain.as_str()),
                expected,
                "{case}: should authenticate only the matching partner"
            );
        }
    }
}
