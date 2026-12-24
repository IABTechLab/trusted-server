//! Identity lookup endpoint (`GET /_ts/api/v1/identify`).
//!
//! Partners authenticate with a Bearer token and receive only their own
//! synced UID for the active EC ID.

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt};
use http::header::{self, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use url::Url;

use super::auth::authenticate_bearer;
use super::consent::ec_consent_granted;
use crate::consent::allows_eid_persistence;
use crate::error::TrustedServerError;
use crate::openrtb::Eid;
use crate::settings::Settings;

use super::eid_types::UnixSeconds;
use super::eids::{StoredRecordPolicy, StoredUidPolicy, source_views, stored_record_policy};
use super::kv::KvIdentityGraph;
use super::log_id;
use super::registry::PartnerRegistry;
use super::{EcContext, current_timestamp};

/// Handles `GET /_ts/api/v1/identify`.
///
/// Requires Bearer token authentication. Returns only the requesting
/// partner's UID for the active EC ID.
///
/// # Errors
///
/// Returns [`TrustedServerError`] for response serialization issues.
///
/// # Panics
///
/// Panics if response builder produces an invalid status or body, which cannot
/// happen with the hardcoded values used here.
pub async fn handle_identify(
    settings: &Settings,
    kv: &KvIdentityGraph,
    registry: &PartnerRegistry,
    req: &Request<EdgeBody>,
    ec_context: &EcContext,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let allowed_origin = match classify_origin(req, settings) {
        CorsDecision::Denied => return Ok(identify_origin_denied()),
        CorsDecision::NoOrigin => None,
        CorsDecision::Allowed(origin) => Some(origin),
    };

    // Authenticate via Bearer token.
    let Some(partner) = authenticate_bearer(registry, req) else {
        return json_response_with_origin(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({ "error": "invalid_token" }),
            allowed_origin.as_deref(),
        );
    };

    if !ec_consent_granted(ec_context.consent()) || !allows_eid_persistence(ec_context.consent()) {
        return consent_denied(allowed_origin.as_deref());
    }
    // The coordinator never contacts a provider whose TCF vendor the reader
    // refused, or whose own cookie on this request records an opt-out,
    // because a lookup discloses the EC. Identify must not disclose it to
    // that provider's partner either, nor to a partner whose own TCF vendor
    // the reader refused.
    if partner.owner_vendor_consent_denied(ec_context.consent())
        || ec_context.source_opted_out_in_cookies(&partner.source_domain)
    {
        return consent_denied(allowed_origin.as_deref());
    }

    let Some(ec_id) = ec_context.ec_value() else {
        let response = apply_identify_cache_headers(
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(EdgeBody::empty())
                .expect("should build no-content response"),
        );
        return Ok(apply_cors_headers_if_allowed(
            response,
            allowed_origin.as_deref(),
        ));
    };

    let (entry, generation) = match kv.get(ec_id).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return consent_denied(allowed_origin.as_deref()),
        Err(err) => {
            log::warn!(
                "Identify KV read failed for EC ID '{}': {err:?}",
                log_id(ec_id)
            );
            return json_response_with_origin(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "kv_unavailable" }),
                allowed_origin.as_deref(),
            );
        }
    };

    if !entry.consent.ok {
        // Tombstone entries preserve the withdrawal signal for 24 hours.
        // Do not extract IDs or evaluate cluster size because that would
        // write back with the live-entry TTL.
        log::trace!("Identify found tombstone for '{}'", log_id(ec_id));
        return consent_denied(allowed_origin.as_deref());
    }

    // An opt-out from the partner's own provider that the row remembers
    // refuses the EC, as the same opt-out in this request's cookies does.
    let now = UnixSeconds::new(current_timestamp());
    if registry.source_owner_opted_out(&partner.source_domain, &entry, now) {
        return consent_denied(allowed_origin.as_deref());
    }

    // Extract only this partner's first live entry. A source a provider
    // excludes where GDPR applies is withheld for a GDPR visitor, as in the
    // bidstream, while the EC is still returned.
    let source_excluded = partner.excluded_for(ec_context.consent());
    let eid = entry
        .ids
        .get(&partner.source_domain)
        .filter(|record| {
            !source_excluded
                && stored_record_policy(&partner.source_domain, record, &entry, registry, now)
                    == StoredRecordPolicy::Eligible
        })
        .and_then(|record| {
            source_views(
                &partner.source_domain,
                record,
                partner.openrtb_atype,
                StoredUidPolicy::new(registry, ec_context.consent(), now),
            )
            .next()
        })
        .map(Eid::from);

    // Evaluate cluster size lazily for identify responses. Existing
    // stored cluster_size values are reused without a prefix-list call.
    let cluster_size = match kv.evaluate_cluster(ec_id, &entry, generation).await {
        Ok(size) => size,
        Err(err) => {
            log::warn!("Cluster evaluation failed for '{}': {err:?}", log_id(ec_id));
            None
        }
    };

    let uid = eid
        .as_ref()
        .and_then(|eid| eid.uids.first())
        .map(|uid| uid.id.clone());

    let body = IdentifyResponse {
        ec: ec_id.to_owned(),
        consent: "ok".to_owned(),
        degraded: false,
        source_domain: partner.source_domain.clone(),
        uid,
        eid,
        cluster_size,
    };

    json_response_with_origin(StatusCode::OK, &body, allowed_origin.as_deref())
}

/// Handles `OPTIONS /_ts/api/v1/identify` CORS preflight.
///
/// # Errors
///
/// Returns [`TrustedServerError`] when response construction fails.
///
/// # Panics
///
/// Panics if response builder produces an invalid status or body, which cannot
/// happen with the hardcoded values used here.
pub fn cors_preflight_identify(
    settings: &Settings,
    req: &Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let response = match classify_origin(req, settings) {
        CorsDecision::Denied => Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(EdgeBody::empty())
            .expect("should build forbidden response"),
        CorsDecision::NoOrigin => Response::builder()
            .status(StatusCode::OK)
            .body(EdgeBody::empty())
            .expect("should build ok response"),
        CorsDecision::Allowed(origin) => {
            let mut response = Response::builder()
                .status(StatusCode::OK)
                .body(EdgeBody::empty())
                .expect("should build ok response");
            apply_cors_headers(&mut response, &origin);
            response
        }
    };

    Ok(apply_identify_cache_headers(response))
}

/// Builds the local `501 Not Implemented` response for `GET /_ts/api/v1/identify`
/// on a deployment without an EC record store.
///
/// Adapters return this instead of proxying the request to the publisher
/// origin, so a partner's Bearer token never leaves Trusted Server. The same
/// origin policy as [`handle_identify`] applies first: a denied browser origin
/// receives `403`, and an allowed one receives reflected CORS headers so it can
/// read the `501`.
///
/// # Panics
///
/// Panics if the response builder rejects the hardcoded status or headers,
/// which cannot happen.
#[must_use]
pub fn identify_not_supported(settings: &Settings, req: &Request<EdgeBody>) -> Response<EdgeBody> {
    let allowed_origin = match classify_origin(req, settings) {
        CorsDecision::Denied => return identify_origin_denied(),
        CorsDecision::NoOrigin => None,
        CorsDecision::Allowed(origin) => Some(origin),
    };
    let body = serde_json::json!({ "error": "ec_store_not_configured" });
    let response = apply_identify_cache_headers(
        Response::builder()
            .status(StatusCode::NOT_IMPLEMENTED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(EdgeBody::from(body.to_string()))
            .expect("should build identify not-supported response"),
    );
    apply_cors_headers_if_allowed(response, allowed_origin.as_deref())
}

/// Builds the local `405 Method Not Allowed` response for a method other than
/// `GET` or `OPTIONS` on `/_ts/api/v1/identify`.
///
/// Adapters claim every method on the identify path and answer the others
/// with this response, so no request on the path reaches the publisher origin.
///
/// # Panics
///
/// Panics if the response builder rejects the hardcoded status or headers,
/// which cannot happen.
#[must_use]
pub fn identify_method_not_allowed() -> Response<EdgeBody> {
    let body = serde_json::json!({ "error": "method_not_allowed" });
    apply_identify_cache_headers(
        Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ALLOW, "GET, OPTIONS")
            .body(EdgeBody::from(body.to_string()))
            .expect("should build identify method-not-allowed response"),
    )
}

/// Answers an identify request locally, without the EC record store.
///
/// `OPTIONS` runs [`cors_preflight_identify`], `GET` returns
/// [`identify_not_supported`], and every other method returns
/// [`identify_method_not_allowed`].
///
/// # Errors
///
/// Returns [`TrustedServerError`] when preflight response construction fails.
pub fn answer_identify_locally(
    settings: &Settings,
    req: &Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    match *req.method() {
        Method::OPTIONS => cors_preflight_identify(settings, req),
        Method::GET => Ok(identify_not_supported(settings, req)),
        _ => Ok(identify_method_not_allowed()),
    }
}

fn identify_origin_denied() -> Response<EdgeBody> {
    apply_identify_cache_headers(
        Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(EdgeBody::empty())
            .expect("should build forbidden response"),
    )
}

#[derive(serde::Serialize)]
struct IdentifyResponse {
    ec: String,
    consent: String,
    /// Retained for wire compatibility; always false. KV read failures return 503.
    degraded: bool,
    source_domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    eid: Option<Eid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster_size: Option<u32>,
}

fn consent_denied(
    allowed_origin: Option<&str>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    json_response_with_origin(
        StatusCode::FORBIDDEN,
        &serde_json::json!({ "consent": "denied" }),
        allowed_origin,
    )
}

fn json_response_with_origin<T: serde::Serialize>(
    status: StatusCode,
    body: &T,
    allowed_origin: Option<&str>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let body_str = serde_json::to_string(body).change_context(TrustedServerError::EdgeCookie {
        message: "Failed to serialize identify response".to_owned(),
    })?;

    let response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(EdgeBody::from(body_str))
        .expect("should build identify response");
    let response = apply_identify_cache_headers(response);

    Ok(apply_cors_headers_if_allowed(response, allowed_origin))
}

enum CorsDecision {
    NoOrigin,
    Allowed(String),
    Denied,
}

fn classify_origin(req: &Request<EdgeBody>, settings: &Settings) -> CorsDecision {
    let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return CorsDecision::NoOrigin;
    };

    let Ok(origin_url) = Url::parse(origin) else {
        return CorsDecision::Denied;
    };

    if origin_url.scheme() != "https" {
        return CorsDecision::Denied;
    }

    let Some(host) = origin_url.host_str() else {
        return CorsDecision::Denied;
    };

    let publisher_host = settings
        .publisher
        .domain
        .trim_end_matches('.')
        .to_ascii_lowercase();

    if origin_authority_contains_uppercase_host(origin) {
        return CorsDecision::Denied;
    }

    let host = host.to_ascii_lowercase();
    if host == publisher_host || host.ends_with(&format!(".{publisher_host}")) {
        return CorsDecision::Allowed(origin.to_owned());
    }

    CorsDecision::Denied
}

fn origin_authority_contains_uppercase_host(origin: &str) -> bool {
    let Some(after_scheme) = origin.strip_prefix("https://") else {
        return false;
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host);

    host.bytes().any(|byte| byte.is_ascii_uppercase())
}

fn apply_identify_cache_headers(mut response: Response<EdgeBody>) -> Response<EdgeBody> {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Origin, Authorization"),
    );
    response
}

fn apply_cors_headers_if_allowed(
    mut response: Response<EdgeBody>,
    allowed_origin: Option<&str>,
) -> Response<EdgeBody> {
    if let Some(origin) = allowed_origin {
        apply_cors_headers(&mut response, origin);
    }
    response
}

fn apply_cors_headers(response: &mut Response<EdgeBody>, origin: &str) {
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_str(origin).expect("should be valid origin header value"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, OPTIONS"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response.headers_mut().insert(
        header::VARY,
        HeaderValue::from_static("Origin, Authorization"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::{ConsentContext, ConsentSource};
    use crate::ec::app::{IdentityApp, IdentityPlatform};
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue, UnixSeconds};
    use crate::ec::kv_types::{KvEid, KvEntry, KvNetwork, KvPartnerId, KvUid};
    use crate::ec::registry::PartnerRegistry;
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;
    use crate::test_support::tests::{
        VALID_SYNTHETIC_ID, consent_granting_vendors, create_test_settings,
        purpose_one_only_consent,
    };
    use std::num::NonZeroU16;
    use std::sync::Arc;

    const VALID_API_TOKEN: &str = "identify-test-token-32-bytes-min";

    fn assert_no_store(response: &Response<EdgeBody>) {
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "identify responses should not be cached"
        );
    }

    fn local_identify_request(method: &str, origin: Option<&str>) -> Request<EdgeBody> {
        let mut builder = Request::builder()
            .method(method)
            .uri("https://edge.publisher.example.com/_ts/api/v1/identify")
            .header("authorization", format!("Bearer {VALID_API_TOKEN}"));
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        builder
            .body(EdgeBody::empty())
            .expect("should build local identify request")
    }

    fn local_identify_settings() -> Settings {
        let mut settings = create_test_settings();
        settings.publisher.domain = "publisher.example.com".to_owned();
        settings
    }

    #[test]
    fn identify_without_store_preserves_origin_policy() {
        let settings = local_identify_settings();
        for (case, origin, status, reflected) in [
            (
                "publisher subdomain",
                Some("https://www.publisher.example.com"),
                StatusCode::NOT_IMPLEMENTED,
                Some("https://www.publisher.example.com"),
            ),
            (
                "mismatched origin",
                Some("https://evil.example"),
                StatusCode::FORBIDDEN,
                None,
            ),
            ("no origin", None, StatusCode::NOT_IMPLEMENTED, None),
        ] {
            let response =
                identify_not_supported(&settings, &local_identify_request("GET", origin));
            assert_eq!(
                response.status(),
                status,
                "{case}: should classify the lookup"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{case}: should not cache identity responses"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                reflected,
                "{case}: should reflect only an allowed origin"
            );
            if status == StatusCode::NOT_IMPLEMENTED {
                let bytes = response
                    .into_body()
                    .into_bytes()
                    .expect("should buffer response");
                let body: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("should decode JSON");
                assert_eq!(
                    body,
                    serde_json::json!({"error": "ec_store_not_configured"}),
                    "{case}: should name the missing store"
                );
            }
        }
    }

    #[test]
    fn answer_identify_locally_dispatches_by_method() {
        let settings = local_identify_settings();

        let get = answer_identify_locally(&settings, &local_identify_request("GET", None))
            .expect("should answer GET locally");
        let options = answer_identify_locally(&settings, &local_identify_request("OPTIONS", None))
            .expect("should answer OPTIONS locally");

        assert_eq!(get.status(), StatusCode::NOT_IMPLEMENTED, "GET should 501");
        assert_eq!(options.status(), StatusCode::OK, "OPTIONS should preflight");
        for method in ["HEAD", "POST", "PUT", "PATCH", "DELETE"] {
            let response =
                answer_identify_locally(&settings, &local_identify_request(method, None))
                    .expect("should answer unsupported method locally");
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} identify should answer 405"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::ALLOW)
                    .and_then(|v| v.to_str().ok()),
                Some("GET, OPTIONS"),
                "{method} identify should advertise the allowed methods"
            );
            assert_no_store(&response);
        }
    }

    fn make_ec_context(jurisdiction: Jurisdiction, ec_value: Option<&str>) -> EcContext {
        let consent = ConsentContext {
            jurisdiction,
            source: ConsentSource::Cookie,
            ..ConsentContext::default()
        };
        EcContext::new_for_test(ec_value.map(str::to_owned), consent)
    }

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
    fn classify_origin_allows_only_publisher_https_or_absent_origin() {
        let settings = local_identify_settings();
        for (case, origin, expected) in [
            (
                "publisher subdomain",
                Some("https://www.publisher.example.com"),
                "allowed",
            ),
            ("different host", Some("https://evil.example"), "denied"),
            (
                "mixed case",
                Some("https://Foo.publisher.example.com"),
                "denied",
            ),
            (
                "non-HTTPS",
                Some("http://www.publisher.example.com"),
                "denied",
            ),
            ("no origin", None, "absent"),
        ] {
            let request = local_identify_request("GET", origin);
            let actual = match classify_origin(&request, &settings) {
                CorsDecision::Allowed(_) => "allowed",
                CorsDecision::Denied => "denied",
                CorsDecision::NoOrigin => "absent",
            };
            assert_eq!(actual, expected, "{case}: should apply the origin policy");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identify_rejects_missing_and_invalid_bearer_tokens() {
        let settings = create_test_settings();
        let kv = KvIdentityGraph::failing("missing_store");
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build registry");
        let ec_context = make_ec_context(Jurisdiction::NonRegulated, None);

        for (case, token) in [("missing", None), ("invalid", Some("Bearer wrong-token"))] {
            let mut req = local_identify_request("GET", None);
            match token {
                Some(token) => {
                    req.headers_mut()
                        .insert(header::AUTHORIZATION, HeaderValue::from_static(token));
                }
                None => {
                    req.headers_mut().remove(header::AUTHORIZATION);
                }
            }

            let response = handle_identify(&settings, &kv, &registry, &req, &ec_context)
                .await
                .expect("should construct unauthorized response");

            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{case}: should return 401"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{case}: should not cache"
            );
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                "{case}: should omit CORS without Origin"
            );
            let bytes = response
                .into_body()
                .into_bytes()
                .expect("should buffer response");
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).expect("should decode JSON");
            assert_eq!(
                body["error"], "invalid_token",
                "{case}: should report invalid_token"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identify_withholding_classifies_consent_and_store_failures() {
        let tombstone = KvEntry::tombstone(1000);
        let live = live_entry();
        for (
            case,
            consent,
            grants_purpose_one,
            carries_ec,
            seed,
            check_unchanged,
            failing,
            status,
        ) in [
            (
                "unknown jurisdiction",
                ConsentContext {
                    jurisdiction: Jurisdiction::Unknown,
                    source: ConsentSource::Cookie,
                    ..ConsentContext::default()
                },
                false,
                false,
                None,
                false,
                true,
                StatusCode::FORBIDDEN,
            ),
            (
                "Purpose 4 refusal",
                purpose_one_only_consent(),
                true,
                true,
                Some(&live),
                false,
                false,
                StatusCode::FORBIDDEN,
            ),
            (
                "withdrawn identity",
                full_consent(),
                true,
                true,
                Some(&tombstone),
                true,
                false,
                StatusCode::FORBIDDEN,
            ),
            (
                "missing row",
                full_consent(),
                true,
                true,
                None,
                false,
                false,
                StatusCode::FORBIDDEN,
            ),
            (
                "store unavailable",
                full_consent(),
                true,
                true,
                None,
                false,
                true,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let kv = if failing {
                KvIdentityGraph::failing("unavailable_store")
            } else {
                KvIdentityGraph::in_memory("identify_store")
            };
            if let Some(entry) = seed {
                kv.create(VALID_SYNTHETIC_ID, entry)
                    .await
                    .unwrap_or_else(|error| panic!("{case}: should seed row: {error:?}"));
            }
            let before = if check_unchanged {
                let before = kv
                    .get(VALID_SYNTHETIC_ID)
                    .await
                    .unwrap_or_else(|error| panic!("{case}: should read seeded row: {error:?}"));
                assert!(
                    before.is_some(),
                    "{case}: should snapshot the seeded row before the lookup"
                );
                before
            } else {
                None
            };
            assert_eq!(
                ec_consent_granted(&consent),
                grants_purpose_one,
                "{case}: should decide Purpose 1 storage consent"
            );

            let response =
                identify_for_ec(&kv, consent, carries_ec.then_some(VALID_SYNTHETIC_ID)).await;

            assert_withheld_for(case, response, status);
            if check_unchanged {
                assert_eq!(
                    kv.get(VALID_SYNTHETIC_ID)
                        .await
                        .unwrap_or_else(|error| panic!(
                            "{case}: should read unchanged row: {error:?}"
                        )),
                    before,
                    "{case}: should not refresh the tombstone or evaluate its cluster"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_identify_without_ec_returns_204() {
        let settings = create_test_settings();
        let kv = KvIdentityGraph::failing("missing_store");
        let partners = vec![make_test_partner("ssp.example.com", VALID_API_TOKEN)];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let req = Request::builder()
            .method("GET")
            .uri("https://edge.test-publisher.com/identify")
            .header("authorization", format!("Bearer {VALID_API_TOKEN}"))
            .body(EdgeBody::empty())
            .expect("should build test request");
        let ec_context = make_ec_context(Jurisdiction::NonRegulated, None);

        let response = handle_identify(&settings, &kv, &registry, &req, &ec_context)
            .await
            .expect("should construct no-content response");

        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "should return 204 when EC is unavailable"
        );
        assert_no_store(&response);
    }

    fn full_consent() -> ConsentContext {
        let mut consent = purpose_one_only_consent();
        consent
            .tcf
            .as_mut()
            .expect("should have TCF consent")
            .purpose_consents[3] = true;
        consent
    }

    async fn identify_with_consent(
        kv: &KvIdentityGraph,
        consent: ConsentContext,
    ) -> Response<EdgeBody> {
        identify_for_ec(kv, consent, Some(VALID_SYNTHETIC_ID)).await
    }

    async fn identify_for_ec(
        kv: &KvIdentityGraph,
        consent: ConsentContext,
        carried_ec: Option<&str>,
    ) -> Response<EdgeBody> {
        let settings = create_test_settings();
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build registry");
        let req = Request::builder()
            .method("GET")
            .uri("https://edge.example.com/_ts/api/v1/identify")
            .header("authorization", format!("Bearer {VALID_API_TOKEN}"))
            .body(EdgeBody::empty())
            .expect("should build identify request");
        let ec_context = EcContext::new_for_test(carried_ec.map(str::to_owned), consent);
        handle_identify(&settings, kv, &registry, &req, &ec_context)
            .await
            .expect("should construct identify response")
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry.network = Some(KvNetwork {
            cluster_size: Some(3),
        });
        entry.ids.insert(
            "ssp.example.com".to_owned(),
            KvPartnerId::single("example-partner-uid"),
        );
        entry
    }

    fn assert_withheld(response: Response<EdgeBody>, expected_status: StatusCode) {
        assert_withheld_for("withheld identity", response, expected_status);
    }

    fn assert_withheld_for(case: &str, response: Response<EdgeBody>, expected_status: StatusCode) {
        assert_eq!(
            response.status(),
            expected_status,
            "{case}: should return withholding status"
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "{case}: should not cache"
        );
        assert!(
            response.headers().get("x-ts-ec").is_none(),
            "{case}: should omit EC header"
        );
        let body: serde_json::Value = serde_json::from_slice(
            &response
                .into_body()
                .into_bytes()
                .expect("should read response body"),
        )
        .expect("should decode identify response");
        assert!(body.get("ec").is_none(), "{case}: should omit EC key");
        assert!(body.get("uid").is_none(), "{case}: should omit partner UID");
        assert!(body.get("eid").is_none(), "{case}: should omit EID");
        if expected_status == StatusCode::FORBIDDEN {
            assert_eq!(
                body,
                serde_json::json!({ "consent": "denied" }),
                "{case}: should deny consent"
            );
        } else {
            assert_eq!(
                body,
                serde_json::json!({ "error": "kv_unavailable" }),
                "{case}: should identify the unavailable KV store"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_identify_full_consent_preserves_success_shape() {
        let kv = KvIdentityGraph::in_memory("identify_store");
        kv.create(VALID_SYNTHETIC_ID, &live_entry())
            .await
            .expect("should seed live entry");

        let response = identify_with_consent(&kv, full_consent()).await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should return identity with full consent"
        );
        assert_no_store(&response);
        let body: serde_json::Value = serde_json::from_slice(
            &response
                .into_body()
                .into_bytes()
                .expect("should read response body"),
        )
        .expect("should decode identify response");
        assert_eq!(
            body,
            serde_json::json!({
                "ec": VALID_SYNTHETIC_ID,
                "consent": "ok",
                "degraded": false,
                "source_domain": "ssp.example.com",
                "uid": "example-partner-uid",
                "eid": { "source": "ssp.example.com", "uids": [
                    { "id": "example-partner-uid", "atype": 3 }
                ] },
                "cluster_size": 3
            }),
            "should preserve the allowed response shape"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identify_get_reflects_only_permitted_browser_origins() {
        let settings = local_identify_settings();
        let kv = KvIdentityGraph::failing("missing_store");
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build registry");
        let ec_context = make_ec_context(Jurisdiction::NonRegulated, None);
        let bearer = HeaderValue::from_str(&format!("Bearer {VALID_API_TOKEN}"))
            .expect("should encode bearer");

        for (case, origin, status, reflected) in [
            (
                "publisher subdomain",
                "https://www.publisher.example.com",
                StatusCode::NO_CONTENT,
                Some("https://www.publisher.example.com"),
            ),
            (
                "mismatched origin",
                "https://evil.example",
                StatusCode::FORBIDDEN,
                None,
            ),
        ] {
            let mut req = local_identify_request("GET", Some(origin));
            req.headers_mut()
                .insert(header::AUTHORIZATION, bearer.clone());

            let response = handle_identify(&settings, &kv, &registry, &req, &ec_context)
                .await
                .expect("should construct identify response");

            assert_eq!(
                response.status(),
                status,
                "{case}: should apply origin policy"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{case}: should not cache"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                reflected,
                "{case}: should reflect only a permitted origin"
            );
            if reflected.is_some() {
                assert_eq!(
                    response
                        .headers()
                        .get(header::VARY)
                        .and_then(|v| v.to_str().ok()),
                    Some("Origin, Authorization"),
                    "{case}: should vary on both request inputs"
                );
            }
        }
    }

    #[test]
    fn identify_preflight_requires_a_permitted_origin() {
        let settings = local_identify_settings();
        for (origin, status) in [
            ("https://www.publisher.example.com", StatusCode::OK),
            ("https://evil.example", StatusCode::FORBIDDEN),
        ] {
            let request = local_identify_request("OPTIONS", Some(origin));
            let response =
                cors_preflight_identify(&settings, &request).expect("should construct preflight");

            assert_eq!(
                response.status(),
                status,
                "{origin}: should apply origin policy to preflight"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "{origin}: should not cache"
            );
            if status == StatusCode::OK {
                assert_eq!(
                    response
                        .headers()
                        .get(header::VARY)
                        .and_then(|v| v.to_str().ok()),
                    Some("Origin, Authorization"),
                    "{origin}: should vary on both request inputs"
                );
            }
        }
    }

    fn provider_record(id: &str, expiry: Expiry) -> KvPartnerId {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            expiry,
        );
        let fields = EidFields {
            inserter: Some("inserter.example.com".into()),
            ..EidFields::default()
        };
        KvPartnerId::from_eids(vec![KvEid::new(fields, vec![uid])], UnixSeconds::new(0))
            .expect("should build record")
    }

    async fn identify_body_for_record(record: KvPartnerId) -> serde_json::Value {
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build registry")
                .with_stored_owner("example-provider", &["ssp.example.com"], Some(9999));
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            source: ConsentSource::Cookie,
            ..ConsentContext::default()
        };
        identify_body_with(record, &registry, consent).await
    }

    async fn identify_body_with(
        record: KvPartnerId,
        registry: &PartnerRegistry,
        consent: ConsentContext,
    ) -> serde_json::Value {
        identify_body_with_cookie_opt_outs(record, registry, consent, &[]).await
    }

    async fn identify_body_with_cookie_opt_outs(
        record: KvPartnerId,
        registry: &PartnerRegistry,
        consent: ConsentContext,
        cookie_opted_out_sources: &[&str],
    ) -> serde_json::Value {
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1);
        entry.ids.insert("ssp.example.com".to_owned(), record);
        identify_entry_body_with(&entry, registry, consent, cookie_opted_out_sources).await
    }

    async fn identify_entry_body_with(
        entry: &KvEntry,
        registry: &PartnerRegistry,
        consent: ConsentContext,
        cookie_opted_out_sources: &[&str],
    ) -> serde_json::Value {
        let response =
            identify_entry_response_with(entry, registry, consent, cookie_opted_out_sources).await;
        assert_eq!(response.status(), StatusCode::OK, "should return 200");
        serde_json::from_slice::<serde_json::Value>(
            &response.into_body().into_bytes().unwrap_or_default(),
        )
        .expect("should decode identify response JSON")
    }

    async fn identify_entry_response_with(
        entry: &KvEntry,
        registry: &PartnerRegistry,
        consent: ConsentContext,
        cookie_opted_out_sources: &[&str],
    ) -> Response<EdgeBody> {
        let settings = create_test_settings();
        let kv = KvIdentityGraph::in_memory("identify_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        kv.create(&ec_id, entry)
            .await
            .expect("should seed KV entry");
        let req = Request::builder()
            .method("GET")
            .uri("https://edge.example.com/identify")
            .header("authorization", format!("Bearer {VALID_API_TOKEN}"))
            .body(EdgeBody::empty())
            .expect("should build test request");
        let mut ec_context = EcContext::new_for_test(Some(ec_id), consent);
        ec_context.set_cookie_opted_out_sources(
            cookie_opted_out_sources
                .iter()
                .map(|source| (*source).to_owned())
                .collect(),
        );

        handle_identify(&settings, &kv, registry, &req, &ec_context)
            .await
            .expect("should construct identify response")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identify_only_discloses_live_uids_permitted_by_source_policy() {
        let partner = || make_test_partner("ssp.example.com", VALID_API_TOKEN);
        let default_registry = || {
            PartnerRegistry::from_config(&[partner()])
                .expect("should build registry")
                .with_stored_owner("example-provider", &["ssp.example.com"], Some(9999))
        };
        let ordinary = default_registry();
        let mut vendor = default_registry();
        assert!(
            vendor.mark_provider_owned(
                "ssp.example.com",
                ProviderId::new("example-provider"),
                NonZeroU16::new(9999)
            ),
            "vendor-ownership cases: should mark source owned"
        );
        let mut excluded = default_registry();
        assert!(
            excluded.exclude_where_gdpr_applies("ssp.example.com"),
            "regional exclusion cases: should mark source excluded"
        );

        let mut settings = create_test_settings();
        settings.ec.partners = vec![partner()];
        settings.ec.identity_providers =
            vec![toml::from_str(
            "id = \"example-provider\"\nkind = \"example\"\nsources = [\"ssp.example.com\"]",
        ).expect("should parse provider")];
        let owned = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build registry");
        let consent = || ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            source: ConsentSource::Cookie,
            ..ConsentContext::default()
        };
        let live = || provider_record("live", Expiry::Never);

        for (case, registry, consent, record, opted_out, remembered, status, uid) in [
            (
                "vendor denial",
                &vendor,
                consent_granting_vendors(vec![1]),
                live(),
                &[][..],
                false,
                StatusCode::FORBIDDEN,
                None,
            ),
            (
                "vendor grant",
                &vendor,
                consent_granting_vendors(vec![9999]),
                live(),
                &[],
                false,
                StatusCode::OK,
                Some("live"),
            ),
            (
                "older record under new ownership",
                &owned,
                consent(),
                KvPartnerId::single("legacy"),
                &[],
                false,
                StatusCode::OK,
                None,
            ),
            (
                "live record under new ownership",
                &owned,
                consent(),
                live(),
                &[],
                false,
                StatusCode::OK,
                Some("live"),
            ),
            (
                "remembered provider opt-out",
                &owned,
                consent(),
                live(),
                &[],
                true,
                StatusCode::FORBIDDEN,
                None,
            ),
            (
                "excluded under GDPR",
                &excluded,
                consent_granting_vendors(vec![1]),
                live(),
                &[],
                false,
                StatusCode::OK,
                None,
            ),
            (
                "same source outside GDPR",
                &excluded,
                consent(),
                live(),
                &[],
                false,
                StatusCode::OK,
                Some("live"),
            ),
            (
                "requested source opted out",
                &ordinary,
                consent(),
                provider_record("held-id", Expiry::Never),
                &["ssp.example.com"],
                false,
                StatusCode::FORBIDDEN,
                None,
            ),
            (
                "other source opted out",
                &ordinary,
                consent(),
                provider_record("held-id", Expiry::Never),
                &["other.example.com"],
                false,
                StatusCode::OK,
                Some("held-id"),
            ),
            (
                "expired UID",
                &ordinary,
                consent(),
                provider_record("old", Expiry::At(UnixSeconds::new(1))),
                &[],
                false,
                StatusCode::OK,
                None,
            ),
        ] {
            let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1);
            entry.ids.insert("ssp.example.com".to_owned(), record);
            if remembered {
                entry
                    .opt_outs
                    .insert(ProviderId::new("example-provider"), u64::MAX);
            }

            let response = identify_entry_response_with(&entry, registry, consent, opted_out).await;

            if status == StatusCode::FORBIDDEN {
                assert_withheld_for(case, response, status);
                continue;
            }
            assert_eq!(
                response.status(),
                status,
                "{case}: should return identity status"
            );
            let bytes = response
                .into_body()
                .into_bytes()
                .expect("should buffer response");
            let body: serde_json::Value =
                serde_json::from_slice(&bytes).expect("should decode response");
            assert_eq!(
                body.get("uid").and_then(serde_json::Value::as_str),
                uid,
                "{case}: should disclose only an eligible UID"
            );
            if uid.is_none() {
                assert!(
                    body.get("uid").is_none() && body.get("eid").is_none(),
                    "{case}: should omit both UID and EID"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_identify_denies_a_partner_whose_own_vendor_lacks_consent() {
        // Arrange: no provider claims the source; only the partner's own
        // vendor gates it. Both consents grant Purposes 1 and 4.
        let mut partner = make_test_partner("ssp.example.com", VALID_API_TOKEN);
        partner.tcf_vendor_id = NonZeroU16::new(9999);
        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let record = || KvPartnerId::single("partner-uid".to_owned());
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1);
        entry.ids.insert("ssp.example.com".to_owned(), record());

        // Act
        let denied =
            identify_entry_response_with(&entry, &registry, consent_granting_vendors(vec![1]), &[])
                .await;
        let granted =
            identify_body_with(record(), &registry, consent_granting_vendors(vec![9999])).await;

        // Assert
        assert_withheld(denied, StatusCode::FORBIDDEN);
        assert!(
            granted.get("ec").is_some(),
            "should return the EC with the partner's vendor consent"
        );
        assert_eq!(
            granted["uid"], "partner-uid",
            "should return the partner's UID with its vendor consent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_identify_denies_the_sharedid_partner_after_pubcid_optout() {
        // Arrange
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("pubcid.org", VALID_API_TOKEN)])
                .expect("should build registry");
        let settings = create_test_settings();
        let app = IdentityApp::build(
            Arc::new(create_test_settings()),
            IdentityPlatform::default(),
        )
        .expect("should build identity app");
        let kv = KvIdentityGraph::in_memory("identify_pubcid_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut entry = KvEntry::minimal("other.example.com", "other-uid", 1);
        entry.ids.insert(
            "pubcid.org".to_owned(),
            KvPartnerId::single("11111111-1111-4111-8111-111111111111"),
        );
        kv.create(&ec_id, &entry)
            .await
            .expect("should seed KV entry");
        let request = |cookie: Option<&str>| {
            let mut builder = Request::builder()
                .method("GET")
                .uri("https://edge.example.com/identify")
                .header("authorization", format!("Bearer {VALID_API_TOKEN}"));
            if let Some(cookie) = cookie {
                builder = builder.header(header::COOKIE, cookie);
            }
            builder
                .body(EdgeBody::empty())
                .expect("should build test request")
        };
        let context_for = |request: &Request<EdgeBody>| {
            let mut ec_context = EcContext::new_for_test(
                Some(ec_id.clone()),
                ConsentContext {
                    jurisdiction: Jurisdiction::NonRegulated,
                    source: ConsentSource::Cookie,
                    ..ConsentContext::default()
                },
            );
            app.apply_cookie_opt_outs(request, &mut ec_context);
            ec_context
        };
        let plain = request(None);
        let opted_out_request = request(Some("_pubcid_optout=1"));

        // Act
        let allowed = handle_identify(&settings, &kv, &registry, &plain, &context_for(&plain))
            .await
            .expect("should construct identify response");
        let opted_out = handle_identify(
            &settings,
            &kv,
            &registry,
            &opted_out_request,
            &context_for(&opted_out_request),
        )
        .await
        .expect("should construct identify response");

        // Assert
        let allowed_body: serde_json::Value = serde_json::from_slice(
            &allowed
                .into_body()
                .into_bytes()
                .expect("should read response body"),
        )
        .expect("should decode identify response");
        assert_eq!(
            allowed_body["uid"], "11111111-1111-4111-8111-111111111111",
            "should return the SharedID without an opt-out"
        );
        assert_withheld(opted_out, StatusCode::FORBIDDEN);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_identify_returns_live_provider_eid_with_eid_fields() {
        let body = identify_body_for_record(provider_record("live", Expiry::Never)).await;

        assert_eq!(body["uid"], "live", "should return live provider uid");
        assert_eq!(
            body["eid"]["inserter"], "inserter.example.com",
            "should keep provider EID-level fields"
        );
        assert_eq!(
            body["eid"]["uids"][0]["atype"], 1,
            "should use the provider atype"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn identify_does_not_export_a_removed_owners_uid_or_eid() {
        // Arrange
        let registry =
            PartnerRegistry::from_config(&[make_test_partner("ssp.example.com", VALID_API_TOKEN)])
                .expect("should build registry without providers");

        // Act
        let body = identify_body_with(
            provider_record("removed-owner-uid", Expiry::Never),
            &registry,
            ConsentContext {
                jurisdiction: Jurisdiction::NonRegulated,
                source: ConsentSource::Cookie,
                ..ConsentContext::default()
            },
        )
        .await;

        // Assert
        assert!(
            body.get("uid").is_none() && body.get("eid").is_none(),
            "should withhold both UID representations after owner removal"
        );
    }
}
