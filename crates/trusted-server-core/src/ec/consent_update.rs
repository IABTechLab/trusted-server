//! First-party reconciliation after the publisher CMP changes its real consent signal.
//!
//! The browser transports consent through the ordinary consent cookies. This endpoint
//! accepts no client-supplied identity, vendor token, or inferred permission grant.

use edgezero_core::body::Body as EdgeBody;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use serde::Deserialize;
use url::Url;

use super::kv::KvIdentityGraph;
use crate::error::IntoHttpResponse as _;
use crate::forwarder::{ForwarderOutcome, forwarder_outcome};
use crate::http_util::{RequestInfo, RequestOriginSource, read_request_body};
use crate::platform::RuntimeServices;
use crate::response_privacy::enforce_terminal_private_cache_privacy;

/// Same-origin path the Sourcepoint module posts consent snapshots to.
pub const CONSENT_UPDATE_PATH: &str = "/_ts/consent";
/// Upper bound, in bytes, on a consent snapshot request body.
///
/// Two browser-cookie-sized signals plus their JSON representation. This is a
/// consent-only transport, not another general auction or identity payload.
pub const MAX_CONSENT_UPDATE_BODY_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConsentSnapshot {
    #[serde(deserialize_with = "required_nullable_gpp")]
    gpp_string: Option<String>,
    applicable_sections: Vec<i32>,
}

fn required_nullable_gpp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Copy, Debug)]
struct ConsentUpdateResponse;

#[derive(Clone, Copy, Debug)]
struct PreparedConsentUpdate;

fn response(status: StatusCode) -> Response<EdgeBody> {
    let mut response = Response::new(EdgeBody::empty());
    *response.status_mut() = status;
    enforce_terminal_private_cache_privacy(&mut response);
    response
}

/// Requires authoritative withdrawal failures to be reported to this caller.
pub(crate) fn require_reconciliation(response: &mut Response<EdgeBody>) {
    response.extensions_mut().insert(ConsentUpdateResponse);
}

/// Marks an accepted consent update whose finalization could not confirm revocation.
/// Ordinary publisher/error responses retain their existing status semantics.
pub(crate) fn mark_reconciliation_failed(response: &mut Response<EdgeBody>) {
    if response
        .extensions()
        .get::<ConsentUpdateResponse>()
        .is_some()
    {
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    }
}

/// Why a request failed the same-origin check, as a fixed log tag.
#[derive(Clone, Copy, Debug, Eq, PartialEq, derive_more::Display)]
enum OriginRejectionReason {
    #[display("missing_origin")]
    MissingOrigin,
    #[display("invalid_origin")]
    InvalidOrigin,
    #[display("non_origin_url")]
    NonOriginUrl,
    #[display("unresolved_request_origin")]
    UnresolvedRequestOrigin,
    #[display("scheme_mismatch")]
    SchemeMismatch,
    #[display("authority_mismatch")]
    AuthorityMismatch,
}

/// A same-origin rejection with the server-side facts that explain it.
///
/// The received `Origin` is never logged. With `source=host`, the resolved
/// origin can use the caller's syntax-validated `Host` or URI authority.
struct OriginRejection {
    reason: OriginRejectionReason,
    /// The resolved request origin and the input that supplied it.
    expected: Option<(Url, RequestOriginSource)>,
    /// Scheme and authority comparison, present only for a mismatch.
    comparison: Option<(bool, bool)>,
    /// Why an authenticated forwarder was accepted or declined.
    forwarder: ForwarderOutcome,
}

impl core::fmt::Display for OriginRejection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "reason={}", self.reason)?;
        match &self.expected {
            Some((expected, source)) => write!(
                f,
                " source={source} expected={}",
                expected.origin().ascii_serialization()
            )?,
            None => f.write_str(" source=- expected=-")?,
        }
        match self.comparison {
            Some((scheme, authority)) => {
                write!(f, " scheme_match={scheme} authority_match={authority}")?;
            }
            None => f.write_str(" scheme_match=- authority_match=-")?,
        }
        write!(f, " forwarder={}", self.forwarder)
    }
}

/// Resolve the request origin as a URL, with the input that supplied it.
fn resolved_request_origin(
    services: &RuntimeServices,
    req: &Request<EdgeBody>,
) -> Option<(Url, RequestOriginSource)> {
    let (info, source) = RequestInfo::from_request_with_source(req, services.client_info()).ok()?;
    let expected = Url::parse(&format!("{}://{}", info.scheme, info.host)).ok()?;
    Some((expected, source))
}

fn check_same_origin(
    services: &RuntimeServices,
    req: &Request<EdgeBody>,
) -> Result<(), OriginRejection> {
    let expected = resolved_request_origin(services, req);
    let forwarder = forwarder_outcome(req.extensions());
    let reject = |reason, comparison| OriginRejection {
        reason,
        expected: expected.clone(),
        comparison,
        forwarder,
    };
    let Some(origin) = req.headers().get(header::ORIGIN) else {
        return Err(reject(OriginRejectionReason::MissingOrigin, None));
    };
    let Some(origin) = origin
        .to_str()
        .ok()
        .and_then(|origin| Url::parse(origin).ok())
    else {
        return Err(reject(OriginRejectionReason::InvalidOrigin, None));
    };
    if !origin.username().is_empty()
        || origin.password().is_some()
        || origin.path() != "/"
        || origin.query().is_some()
        || origin.fragment().is_some()
    {
        return Err(reject(OriginRejectionReason::NonOriginUrl, None));
    }
    let Some((expected_origin, _)) = &expected else {
        return Err(reject(OriginRejectionReason::UnresolvedRequestOrigin, None));
    };
    // The serving origin may be a reviewed demo origin; use normalized trusted
    // ingress, not a hard-coded publisher origin or a viewer-selected header.
    if origin.origin() == expected_origin.origin() {
        return Ok(());
    }
    let scheme_match = origin.scheme() == expected_origin.scheme();
    // Compare the written authority. A scheme's default port is omitted from
    // both, so a scheme-only difference keeps the authority match.
    let authority_match =
        origin.host() == expected_origin.host() && origin.port() == expected_origin.port();
    let reason = if scheme_match {
        OriginRejectionReason::AuthorityMismatch
    } else {
        OriginRejectionReason::SchemeMismatch
    };
    Err(reject(reason, Some((scheme_match, authority_match))))
}

/// Returns whether the browser `Origin` equals the request's trusted origin.
///
/// A rejection logs one `info` line with the reason, the source and value of
/// the resolved origin, which parts differed, and why an authenticated
/// forwarder was accepted or declined. It never logs the received `Origin`,
/// unauthenticated forwarded fields, cookies, body or credentials.
pub(super) fn same_origin(services: &RuntimeServices, req: &Request<EdgeBody>) -> bool {
    match check_same_origin(services, req) {
        Ok(()) => true,
        Err(rejection) => {
            log::info!(
                target: "trusted_server::same_origin",
                "same-origin check rejects request path={} {rejection}",
                req.uri().path()
            );
            false
        }
    }
}

/// Reads one bounded CMP snapshot before adapters construct the EC context.
///
/// Each request carries its own snapshot: a withdrawal must not accidentally
/// read a later grant from cookies by the time network dispatch occurs.
/// Only GPP consent headers are replaced; identity and other privacy signals remain.
///
/// # Errors
///
/// Returns a private HTTP error for unsupported methods, invalid origins,
/// oversized bodies, or malformed snapshots. Error responses are boxed so the
/// successful request path does not carry a large error variant.
pub async fn prepare_consent_update(
    services: &RuntimeServices,
    req: Request<EdgeBody>,
) -> Result<Request<EdgeBody>, Box<Response<EdgeBody>>> {
    if req.method() != Method::POST {
        let mut response = response(StatusCode::METHOD_NOT_ALLOWED);
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        return Err(Box::new(response));
    }
    if !same_origin(services, &req) {
        return Err(Box::new(response(StatusCode::FORBIDDEN)));
    }
    let (mut parts, body) = req.into_parts();
    let bytes = read_request_body(&parts.headers, body, MAX_CONSENT_UPDATE_BODY_BYTES)
        .await
        .map_err(|error| response(error.current_context().status_code()))?;
    let snapshot: ConsentSnapshot =
        serde_json::from_slice(&bytes).map_err(|_| response(StatusCode::BAD_REQUEST))?;
    // The EC route validates each posted value with the same rules. This
    // endpoint replaces the GPP pair as a unit, so sections need a string.
    if let Some(gpp) = &snapshot.gpp_string {
        if !crate::consent::gpp::valid_posted_gpp_string(gpp)
            || !crate::consent::gpp::valid_posted_gpp_sections(&snapshot.applicable_sections)
        {
            return Err(Box::new(response(StatusCode::BAD_REQUEST)));
        }
    } else if !snapshot.applicable_sections.is_empty() {
        return Err(Box::new(response(StatusCode::BAD_REQUEST)));
    }
    let mut cookies = Vec::new();
    for header in parts.headers.get_all(header::COOKIE) {
        let value = crate::cookies::cookie_field_text(header)
            .ok_or_else(|| response(StatusCode::BAD_REQUEST))?;
        for pair in value
            .split(';')
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
        {
            let name = pair.split_once('=').map_or(pair, |(name, _)| name.trim());
            if name != "__gpp" && name != "__gpp_sid" {
                cookies.push(pair.to_owned());
            }
        }
    }
    if let Some(gpp) = snapshot.gpp_string {
        cookies.push(format!("__gpp={gpp}"));
        if !snapshot.applicable_sections.is_empty() {
            cookies.push(format!(
                "__gpp_sid={}",
                snapshot
                    .applicable_sections
                    .iter()
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
    }
    parts.headers.remove(header::COOKIE);
    if !cookies.is_empty() {
        let value = HeaderValue::from_bytes(cookies.join("; ").as_bytes())
            .map_err(|_| response(StatusCode::BAD_REQUEST))?;
        parts.headers.insert(header::COOKIE, value);
    }
    let mut req = Request::from_parts(parts, EdgeBody::empty());
    req.extensions_mut().insert(PreparedConsentUpdate);
    Ok(req)
}

/// Acknowledges a prepared snapshot through the ordinary EC finalization path.
///
/// Adapters must prepare the snapshot before extracting EC/consent context, run
/// their usual request filters, and finalize exactly once before headers commit.
/// This endpoint never mints an identity or restores EIDs. Thus an older grant
/// response cannot recreate an identity after a concurrent withdrawal. Creation
/// remains on eligible publisher navigation; partner identify remains read-only.
pub fn handle_consent_update(
    req: &Request<EdgeBody>,
    graph: Option<&KvIdentityGraph>,
) -> Response<EdgeBody> {
    if req.extensions().get::<PreparedConsentUpdate>().is_none() {
        return response(StatusCode::BAD_REQUEST);
    }
    let mut response = response(if graph.is_some() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    });
    require_reconciliation(&mut response);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::{ConsentContext, jurisdiction::Jurisdiction};
    use crate::ec::eid_types::UnixSeconds;
    use crate::ec::finalize::FinalizeRequest;
    use crate::ec::{
        EcContext, current_timestamp, finalize::ec_finalize_response, registry::PartnerRegistry,
        sharedid::SharedIdRequest,
    };
    use crate::http_util::RuntimeRequestOrigin;
    use crate::platform::test_support::noop_services;
    use crate::test_support::body_read::body_read_failure_cases;
    use crate::test_support::tests::create_test_settings;
    use edgezero_core::ingress::{
        CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress,
        TargetUnavailable,
    };

    const GPP: &str = "DBABLA~BVQqAAAAAgA.QA";
    const UNDECODABLE_SECTION_GPP: &str = "DBABLA~not-a-valid-usnat-section";
    const EC: &str = "aaaaaaaabbbbbbbbccccccccddddddddeeeeeeeeffffffff0000000011111111.abc123";

    fn request(
        method: Method,
        origin: Option<&str>,
        body: impl Into<serde_json::Value>,
    ) -> Request<EdgeBody> {
        let mut builder = Request::builder()
            .method(method)
            .uri("https://publisher.example/_ts/consent")
            .header(header::HOST, "publisher.example")
            .header("x-forwarded-proto", "https")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        let mut request = builder
            .body(EdgeBody::from(body.into().to_string()))
            .expect("should construct the consent fixture request");
        request.extensions_mut().insert(RuntimeRequestOrigin::new(
            InboundOrigin::parse("https", "publisher.example", OriginSource::RuntimeUri)
                .expect("should establish the fixture's HTTPS runtime origin"),
        ));
        request
    }

    fn snapshot() -> serde_json::Value {
        serde_json::json!({ "gppString": GPP, "applicableSections": [7] })
    }

    #[tokio::test]
    async fn consent_body_read_failures_preserve_the_shared_status_classification() {
        for case in body_read_failure_cases(MAX_CONSENT_UPDATE_BODY_BYTES) {
            let builder = Request::builder()
                .method(Method::POST)
                .uri("https://publisher.example/_ts/consent")
                .header(header::HOST, "publisher.example")
                .header(header::ORIGIN, "https://publisher.example");
            let (mut req, expectation) = case.into_request(builder);
            req.extensions_mut().insert(RuntimeRequestOrigin::new(
                InboundOrigin::parse("https", "publisher.example", OriginSource::RuntimeUri)
                    .expect("should establish the fixture runtime origin"),
            ));
            let response = prepare_consent_update(&noop_services(), req)
                .await
                .expect_err("should reject the failing consent body before reconciliation");
            assert_eq!(
                response.status(),
                expectation.expected(),
                "should preserve the shared status for {}",
                expectation.name()
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should not set cookies when rejecting {}",
                expectation.name()
            );
            assert!(
                response.headers()[header::CACHE_CONTROL]
                    .to_str()
                    .expect("should emit a private cache policy")
                    .contains("no-store"),
                "should keep the rejection out of caches for {}",
                expectation.name()
            );
        }
    }

    #[tokio::test]
    async fn snapshot_replaces_only_gpp_headers_and_preserves_identity_and_gpc() {
        let mut req = request(Method::POST, Some("https://publisher.example"), snapshot());
        req.headers_mut().insert(
            header::COOKIE,
            HeaderValue::from_str(&format!(
                "__gpp=synthetic-later-state; __gpp_sid=2; us_privacy=1YNN; ts-ec={EC}"
            ))
            .expect("should build the fixture cookie header"),
        );
        req.headers_mut()
            .insert("sec-gpc", HeaderValue::from_static("1"));
        let req = prepare_consent_update(&noop_services(), req)
            .await
            .expect("should accept the valid snapshot");
        let cookies = crate::cookies::handle_request_cookies(&req)
            .expect("should parse the request cookies")
            .expect("should carry a cookie jar");
        assert_eq!(
            cookies
                .get("__gpp")
                .expect("should carry the GPP cookie")
                .value(),
            GPP,
            "should replace __gpp with the snapshot"
        );
        assert_eq!(
            cookies
                .get("__gpp_sid")
                .expect("should carry the GPP section cookie")
                .value(),
            "7",
            "should replace __gpp_sid with the snapshot sections"
        );
        assert_eq!(
            cookies
                .get("ts-ec")
                .expect("should preserve the EC cookie")
                .value(),
            EC,
            "should preserve the EC cookie"
        );
        assert_eq!(
            cookies
                .get("us_privacy")
                .expect("should preserve the us_privacy cookie")
                .value(),
            "1YNN",
            "should preserve the us_privacy signal"
        );
        assert_eq!(
            req.headers()["sec-gpc"],
            "1",
            "should preserve the GPC header"
        );
    }

    #[tokio::test]
    async fn missing_signal_is_not_synthesized_as_an_opt_out_or_grant() {
        let mut req = request(
            Method::POST,
            Some("https://publisher.example"),
            serde_json::json!({
                "gppString": null, "applicableSections": []
            }),
        );
        req.headers_mut().insert(
            header::COOKIE,
            HeaderValue::from_static("__gpp=stale; __gpp_sid=7; ordinary=retained"),
        );
        let req = prepare_consent_update(&noop_services(), req)
            .await
            .expect("should accept the missing-signal snapshot");
        let jar = crate::cookies::handle_request_cookies(&req)
            .expect("should parse the request cookies")
            .expect("should carry a cookie jar");
        assert!(
            jar.get("__gpp").is_none(),
            "should drop the stale __gpp cookie"
        );
        assert!(
            jar.get("__gpp_sid").is_none(),
            "should drop the stale __gpp_sid cookie"
        );
        assert!(
            jar.get("ordinary").is_some(),
            "should keep unrelated cookies"
        );
    }

    #[tokio::test]
    async fn rejects_missing_or_foreign_origins_and_non_origin_urls() {
        for origin in [
            None,
            Some("null"),
            Some("https://attacker.invalid"),
            Some("https://publisher.example/path"),
            Some("https://user@publisher.example"),
        ] {
            let response =
                prepare_consent_update(&noop_services(), request(Method::POST, origin, snapshot()))
                    .await
                    .expect_err("should reject the origin");
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "should forbid origin {origin:?}"
            );
        }
    }

    fn rejection_log(records: &[crate::test_support::logging::CapturedRecord]) -> &str {
        let matched: Vec<_> = records
            .iter()
            .filter(|record| {
                record
                    .message
                    .starts_with("same-origin check rejects request")
            })
            .collect();
        assert_eq!(
            matched.len(),
            1,
            "should log exactly one rejection line, got {matched:?}"
        );
        assert_eq!(
            matched[0].level,
            log::Level::Info,
            "should log the rejection at info"
        );
        matched[0].message.as_str()
    }

    #[tokio::test]
    async fn rejection_names_the_reason_source_and_resolved_origin() {
        for (origin, expected_line) in [
            (
                None,
                "same-origin check rejects request path=/_ts/consent reason=missing_origin source=runtime expected=https://publisher.example scheme_match=- authority_match=- forwarder=-",
            ),
            (
                Some("null"),
                "same-origin check rejects request path=/_ts/consent reason=invalid_origin source=runtime expected=https://publisher.example scheme_match=- authority_match=- forwarder=-",
            ),
            (
                Some("https://publisher.example/path"),
                "same-origin check rejects request path=/_ts/consent reason=non_origin_url source=runtime expected=https://publisher.example scheme_match=- authority_match=- forwarder=-",
            ),
            (
                Some("http://publisher.example"),
                "same-origin check rejects request path=/_ts/consent reason=scheme_mismatch source=runtime expected=https://publisher.example scheme_match=false authority_match=true forwarder=-",
            ),
            (
                Some("https://edge.publisher.example"),
                "same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=runtime expected=https://publisher.example scheme_match=true authority_match=false forwarder=-",
            ),
            (
                Some("http://edge.publisher.example"),
                "same-origin check rejects request path=/_ts/consent reason=scheme_mismatch source=runtime expected=https://publisher.example scheme_match=false authority_match=false forwarder=-",
            ),
            (
                Some("https://publisher.example:8443"),
                "same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=runtime expected=https://publisher.example scheme_match=true authority_match=false forwarder=-",
            ),
        ] {
            let capture = crate::test_support::logging::RecordCapture::start();
            let response =
                prepare_consent_update(&noop_services(), request(Method::POST, origin, snapshot()))
                    .await
                    .expect_err("should reject the origin");
            let records = capture.take();

            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "should keep the 403 for {origin:?}"
            );
            assert_eq!(
                rejection_log(&records),
                expected_line,
                "should explain the rejection of {origin:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejection_reports_an_unresolvable_request_origin() {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/_ts/consent")
            .header(header::HOST, "bad host!")
            .header(header::ORIGIN, "https://publisher.example")
            .body(EdgeBody::from(snapshot().to_string()))
            .expect("should construct the consent fixture request");
        let capture = crate::test_support::logging::RecordCapture::start();

        let response = prepare_consent_update(&noop_services(), req)
            .await
            .expect_err("should reject an unresolvable request origin");
        let records = capture.take();

        assert_eq!(response.status(), StatusCode::FORBIDDEN, "should keep 403");
        assert_eq!(
            rejection_log(&records),
            "same-origin check rejects request path=/_ts/consent reason=unresolved_request_origin source=- expected=- scheme_match=- authority_match=- forwarder=-",
            "should report that no request origin was resolved"
        );
    }

    #[tokio::test]
    async fn rejection_reports_ingress_and_forwarder_sources() {
        let mut settings = create_test_settings();
        settings.publisher.domain = "www.publisher.example".to_owned();
        settings.trusted_forwarder = Some(crate::settings::TrustedForwarderConfig {
            auth_header: crate::forwarder::FORWARDER_AUTH_HEADER.to_owned(),
            shared_secret: crate::redacted::Redacted::new(
                "fictional-forwarder-secret-0123456789".to_owned(),
            ),
        });
        for (credential, expected_line) in [
            (
                None,
                "same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=ingress expected=https://edge.publisher.example scheme_match=true authority_match=false forwarder=no_credential",
            ),
            (
                Some("fictional-wrong-secret-0123456789"),
                "same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=ingress expected=https://edge.publisher.example scheme_match=true authority_match=false forwarder=bad_credential",
            ),
            (
                Some("fictional-forwarder-secret-0123456789"),
                "same-origin check rejects request path=/_ts/consent reason=authority_mismatch source=forwarder expected=https://www.publisher.example scheme_match=true authority_match=false forwarder=accepted",
            ),
        ] {
            let mut req = Request::builder()
                .method(Method::POST)
                .uri("/_ts/consent")
                .header(header::HOST, "edge.publisher.example")
                .header(header::ORIGIN, "https://cross-site.example")
                .header("x-forwarded-host", "www.publisher.example")
                .header("x-forwarded-proto", "https")
                .body(EdgeBody::from(snapshot().to_string()))
                .expect("should construct the consent fixture request");
            if let Some(credential) = credential {
                req.headers_mut().insert(
                    crate::forwarder::FORWARDER_AUTH_HEADER,
                    HeaderValue::from_static(credential),
                );
            }
            req.extensions_mut().insert(RequestIngress::new(
                CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                Some(
                    InboundOrigin::parse(
                        "https",
                        "edge.publisher.example",
                        OriginSource::RuntimeUri,
                    )
                    .expect("should establish the fixture ingress origin"),
                ),
                HeaderFidelity::default(),
            ));
            crate::test_support::tests::with_request_parts(&mut req, |parts| {
                crate::forwarder::prepare_trusted_forwarder(parts, &settings);
            });
            let capture = crate::test_support::logging::RecordCapture::start();

            let response = prepare_consent_update(&noop_services(), req)
                .await
                .expect_err("should reject the cross-site origin");
            let records = capture.take();

            assert_eq!(response.status(), StatusCode::FORBIDDEN, "should keep 403");
            assert_eq!(
                rejection_log(&records),
                expected_line,
                "should name the origin source and why the forwarder was accepted or declined"
            );
            assert!(
                records.iter().all(|record| {
                    !record.message.contains("cross-site.example")
                        && !record.message.contains("fictional-forwarder-secret")
                        && credential.is_none_or(|credential| !record.message.contains(credential))
                }),
                "should never log the received Origin or the forwarder credential"
            );
        }
    }

    #[tokio::test]
    async fn accepted_origins_log_nothing() {
        let capture = crate::test_support::logging::RecordCapture::start();

        prepare_consent_update(
            &noop_services(),
            request(Method::POST, Some("https://publisher.example"), snapshot()),
        )
        .await
        .expect("should accept the same-origin snapshot");

        assert!(
            capture
                .take()
                .iter()
                .all(|record| !record.message.starts_with("same-origin check")),
            "should log only rejections"
        );
    }

    #[tokio::test]
    async fn rejects_unclaimed_methods_locally() {
        for method in [Method::GET, Method::OPTIONS, Method::HEAD] {
            let response = prepare_consent_update(
                &noop_services(),
                request(
                    method.clone(),
                    Some("https://publisher.example"),
                    snapshot(),
                ),
            )
            .await
            .expect_err("should reject the method");
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "should reject {method} locally"
            );
            assert_eq!(
                response.headers()[header::ALLOW],
                "POST",
                "should advertise POST for {method}"
            );
        }
    }

    #[tokio::test]
    async fn validates_snapshot_payload_and_section_count() {
        for (case, body, allowed) in [
            ("empty", serde_json::json!({}), false),
            (
                "malformed GPP",
                serde_json::json!({"gppString": "invalid", "applicableSections": [7]}),
                false,
            ),
            (
                "sections without GPP",
                serde_json::json!({"gppString": null, "applicableSections": [7]}),
                false,
            ),
            (
                "negative section ID",
                serde_json::json!({"gppString": GPP, "applicableSections": [-2]}),
                false,
            ),
            (
                "section ID too large",
                serde_json::json!({"gppString": GPP, "applicableSections": [70000]}),
                false,
            ),
            (
                "unknown field",
                serde_json::json!({"gppString": GPP, "applicableSections": [7], "identity": "not-accepted"}),
                false,
            ),
            (
                "undecodable section",
                serde_json::json!({"gppString": UNDECODABLE_SECTION_GPP, "applicableSections": [7]}),
                false,
            ),
            (
                "33 sections",
                serde_json::json!({"gppString": GPP, "applicableSections": vec![7; 33]}),
                false,
            ),
            (
                "32 sections",
                serde_json::json!({"gppString": GPP, "applicableSections": vec![7; 32]}),
                true,
            ),
        ] {
            let result = prepare_consent_update(
                &noop_services(),
                request(Method::POST, Some("https://publisher.example"), body),
            )
            .await;
            if allowed {
                assert!(result.is_ok(), "{case}: should accept the snapshot");
            } else {
                let Err(error) = result else {
                    panic!("{case}: should reject the snapshot");
                };
                assert_eq!(
                    error.status(),
                    StatusCode::BAD_REQUEST,
                    "{case}: should reject the snapshot"
                );
            }
        }
    }

    #[tokio::test]
    async fn accepts_gpp_sentinel_sections() {
        for (sections, expected) in [(-1, "-1"), (0, "0")] {
            let req = prepare_consent_update(
                &noop_services(),
                request(
                    Method::POST,
                    Some("https://publisher.example"),
                    serde_json::json!({ "gppString": GPP, "applicableSections": [sections] }),
                ),
            )
            .await
            .expect("should accept a GPP sentinel section");
            let cookies = crate::cookies::handle_request_cookies(&req)
                .expect("should parse the request cookies")
                .expect("should carry a cookie jar");
            assert_eq!(
                cookies
                    .get("__gpp_sid")
                    .expect("should carry the GPP section cookie")
                    .value(),
                expected,
                "should mirror the CMP sentinel into __gpp_sid"
            );
        }
    }

    #[tokio::test]
    async fn consent_post_rejects_invalid_utf8_in_a_later_cookie_field() {
        let mut req = request(Method::POST, Some("https://publisher.example"), snapshot());
        req.headers_mut()
            .append(header::COOKIE, HeaderValue::from_static("other=1"));
        req.headers_mut().append(
            header::COOKIE,
            HeaderValue::from_bytes(b"city=\xff").expect("should build opaque field"),
        );

        let response = prepare_consent_update(&noop_services(), req)
            .await
            .expect_err("should reject malformed Cookie field");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn real_opt_out_snapshot_tombstones_the_existing_row_despite_later_grant_cookies() {
        // Synthetic protocol fixtures only, never visitor consent or identities.
        const OPT_OUT: &str = "DBABRg~BVVVVVVVVWA.AA";
        let settings = create_test_settings();
        let services = noop_services();
        let graph = KvIdentityGraph::in_memory("consent-revoke-test");
        let mut original = EcContext::new_for_test_with_ip(
            None,
            ConsentContext {
                jurisdiction: Jurisdiction::NonRegulated,
                ..Default::default()
            },
            Some("198.51.100.24".to_owned()),
        );
        original
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should generate the fixture identity");
        // The row is written by the page-load commit, not by generation.
        original.set_navigation_permit(crate::ec::page_load::NavigationPermit::for_test());
        ec_finalize_response(
            &settings,
            &mut original,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut Response::new(EdgeBody::empty()),
        )
        .await;
        let id = original
            .ec_value()
            .expect("should hold the fixture EC ID")
            .to_owned();
        let mut req = request(
            Method::POST,
            Some("https://publisher.example"),
            serde_json::json!({
                "gppString": OPT_OUT, "applicableSections": [9]
            }),
        );
        req.headers_mut().append(
            header::COOKIE,
            HeaderValue::from_bytes("city=Zürich".as_bytes()).expect("should build UTF-8 field"),
        );
        req.headers_mut().append(
            header::COOKIE,
            HeaderValue::from_str(&format!("ts-ec={id}; __gpp={GPP}; __gpp_sid=7"))
                .expect("should build the fixture cookie header"),
        );
        let req = prepare_consent_update(&services, req)
            .await
            .expect("should accept the opt-out snapshot");
        assert_eq!(
            crate::cookies::extract_cookie_value(&req, "city").as_deref(),
            Some("Zürich"),
            "should preserve a valid UTF-8 cookie while replacing consent"
        );
        let geo = crate::geo::GeoInfo::country_region("US", Some("TN".into()));
        let mut ec = EcContext::read_from_request_with_geo(&settings, &req, &services, Some(&geo))
            .expect("should build the consent context");
        assert_eq!(
            ec.consent().gpp.as_ref().and_then(|gpp| gpp.us_opt_out),
            Some(true),
            "should read the opt-out from the snapshot, not the later cookies"
        );
        let mut response = handle_consent_update(&req, Some(&graph));
        ec_finalize_response(
            &settings,
            &mut ec,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut response,
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "should acknowledge the persisted withdrawal"
        );
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| value.to_str().is_ok_and(
                    |cookie| cookie.starts_with("ts-ec=;") && cookie.contains("Max-Age=0")
                )),
            "should expire the held EC cookie"
        );
        assert!(
            !graph
                .get(&id)
                .await
                .expect("should read the identity row")
                .expect("should keep the tombstoned row")
                .0
                .consent
                .ok,
            "should tombstone the existing row"
        );

        // A concurrent older grant may arrive after withdrawal. This endpoint
        // does not generate/recover identities or ingest EIDs, so it cannot
        // restore the tombstoned row or issue a live EC cookie.
        let grant_req = prepare_consent_update(
            &services,
            request(Method::POST, Some("https://publisher.example"), snapshot()),
        )
        .await
        .expect("should accept the grant snapshot");
        let mut late = EcContext::new_for_test(
            Some(id.clone()),
            ConsentContext {
                jurisdiction: Jurisdiction::NonRegulated,
                ..Default::default()
            },
        );
        let mut response = handle_consent_update(&grant_req, Some(&graph));
        ec_finalize_response(
            &settings,
            &mut late,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut response,
        )
        .await;
        assert!(
            !graph
                .get(&id)
                .await
                .expect("should read the identity row")
                .expect("should keep the tombstoned row")
                .0
                .consent
                .ok,
            "should not restore the tombstoned row for a later grant"
        );
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .all(|value| {
                    value.to_str().is_ok_and(|value| {
                        !value.starts_with("ts-ec=") || value.contains("Max-Age=0")
                    })
                }),
            "should not issue a live EC cookie after withdrawal"
        );
    }

    #[tokio::test]
    async fn bounds_snapshot_body_before_parsing() {
        let response = prepare_consent_update(&noop_services(), request(Method::POST, Some("https://publisher.example"), serde_json::json!({
            "gppString": "x".repeat(MAX_CONSENT_UPDATE_BODY_BYTES + 1), "applicableSections": [7]
        }))).await.expect_err("should reject the oversized snapshot");
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "should bound the body before parsing"
        );
    }

    #[tokio::test]
    async fn unavailable_store_is_not_acknowledged_as_success() {
        let req = prepare_consent_update(
            &noop_services(),
            request(Method::POST, Some("https://publisher.example"), snapshot()),
        )
        .await
        .expect("should accept the valid snapshot");
        let mut response = handle_consent_update(&req, None);
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "should not acknowledge without a store"
        );
        let mut settings = create_test_settings();
        settings
            .response_headers
            .insert("Cache-Control".into(), "public, max-age=300".into());
        crate::response_privacy::apply_response_headers_with_cache_privacy(
            &settings,
            &mut response,
        );
        let cache = response.headers()[header::CACHE_CONTROL]
            .to_str()
            .expect("should emit a cache policy");
        assert!(
            cache.contains("private") && cache.contains("no-store"),
            "should keep the failure private and uncached: {cache}"
        );
    }

    #[tokio::test]
    async fn failed_revocation_returns_failure_while_expiring_the_browser_cookie() {
        let settings = create_test_settings();
        let req = prepare_consent_update(
            &noop_services(),
            request(Method::POST, Some("https://publisher.example"), snapshot()),
        )
        .await
        .expect("should accept the valid snapshot");
        let graph = KvIdentityGraph::failing("unavailable-test-store");
        let mut ec = EcContext::new_for_test(
            Some(EC.to_owned()),
            ConsentContext {
                jurisdiction: Jurisdiction::UsState("TN".to_owned()),
                gpc: true,
                ..Default::default()
            },
        );
        let mut response = handle_consent_update(&req, Some(&graph));
        ec_finalize_response(
            &settings,
            &mut ec,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut response,
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| value
                    .to_str()
                    .is_ok_and(|value| value.starts_with("ts-ec=") && value.contains("Max-Age=0")))
        );
    }
}
