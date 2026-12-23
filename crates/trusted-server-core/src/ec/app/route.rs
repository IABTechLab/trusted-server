//! Same-origin EC HTTP contract, independent of the serving adapter.

use std::sync::Arc;

use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, Request, Response, StatusCode, header};
use edgezero_core::router::RouterBuilder;
use serde::Deserialize;

use super::lifecycle::EcRouteResponse;
use super::{AfterResponseLookups, IdentityApp};
use crate::ec::EcContext;
use crate::ec::EidSyncSource;
use crate::ec::finalize::expire_mirror_cookie;
use crate::ec::mirror::MirrorCookie;
use crate::ec::page_load::NavigationPermit;
use crate::ec::sharedid::{
    SharedIdWriteBackTime, apply_sharedid_write_back, expire_sharedid_on_denied_consent,
};
use crate::error::{IntoHttpResponse as _, http_error};
use crate::http_util::read_request_body;
use crate::platform::RuntimeServices;
use crate::response_privacy::enforce_terminal_private_cache_privacy;

/// The first-party identity endpoint.
pub const EC_PATH: &str = "/_ts/api/v1/ec";

/// Standard HTTP methods claimed locally for [`EC_PATH`].
///
/// Unsupported methods reach the EC contract's `405` response instead of a
/// publisher fallback. All adapters use this catalog with their own delivery handoff.
pub const EC_ROUTE_METHODS: [Method; 9] = [
    Method::GET,
    Method::POST,
    Method::HEAD,
    Method::OPTIONS,
    Method::PUT,
    Method::PATCH,
    Method::DELETE,
    Method::TRACE,
    Method::CONNECT,
];

const MAX_BODY: usize = 16 * 1024;
const MAX_SIGNAL: usize = 8 * 1024;
/// The EC POST body when the response carries no mirror.
const EMPTY_MIRROR_JSON: &str = r#"{"v":1,"eids":[]}"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ConsentSnapshot {
    #[serde(default, rename = "tcString", deserialize_with = "posted_field")]
    tcf_string: Option<String>,
    #[serde(default, deserialize_with = "posted_field")]
    gpp_string: Option<String>,
    #[serde(default, deserialize_with = "posted_field")]
    applicable_sections: Option<Vec<i32>>,
}

// Keep omission distinct from a posted empty array; posted fields must have
// their declared type, so null cannot silently stand in for a CMP reading.
fn posted_field<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl IdentityApp {
    /// Mounts the EC HTTP contract using an adapter's platform-service factory.
    ///
    /// Services supply trusted ingress and outbound capabilities, never identity
    /// policy. Every method is claimed locally, including unsupported ones.
    #[must_use]
    pub fn mount_ec_route<F>(
        self: &Arc<Self>,
        mut router: RouterBuilder,
        services: F,
    ) -> RouterBuilder
    where
        F: Fn(&RequestContext) -> Result<RuntimeServices, EdgeError> + Send + Sync + 'static,
    {
        let services = Arc::new(services);
        for method in EC_ROUTE_METHODS {
            let app = Arc::clone(self);
            let services = Arc::clone(&services);
            router = router.route(EC_PATH, method, move |context: RequestContext| {
                let app = Arc::clone(&app);
                let services = services(&context);
                async move {
                    let services = services?;
                    let request = context.into_request()?;
                    Ok::<_, EdgeError>(app.ec_route(&services, request).await)
                }
            });
        }
        router
    }

    /// Processes an explicit EC request without forwarding it to the publisher.
    pub async fn ec_route(
        self: &Arc<Self>,
        services: &RuntimeServices,
        request: Request,
    ) -> Response {
        let scheduler = request
            .extensions()
            .get::<edgezero_core::after_response::AfterResponseHandle>()
            .cloned();
        self.ec_route_with_after_response(services, request, |context, lookups, _response| {
            // Registration failures are logged inside; the response is sent either way.
            let _registered = self.schedule_after_response(
                context,
                lookups,
                scheduler,
                services.outbound_client().clone(),
            );
        })
        .await
    }

    /// Processes an EC request and hands finalized follow-up work to the adapter.
    ///
    /// Fastly uses this handoff to wait for committed application delivery;
    /// [`Self::ec_route`] uses the native drained scheduler instead.
    pub async fn ec_route_with_after_response<F>(
        self: &Arc<Self>,
        services: &RuntimeServices,
        request: Request,
        finalized: F,
    ) -> Response
    where
        F: FnOnce(EcContext, Option<AfterResponseLookups>, &mut Response),
    {
        if request.method() != Method::GET && request.method() != Method::POST {
            let mut response = response(StatusCode::METHOD_NOT_ALLOWED);
            response
                .headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static("GET, POST"));
            return response;
        }
        if self.identity_graph().is_none() {
            return response(StatusCode::NOT_IMPLEMENTED);
        }
        // Validate the original fields before diagnostics drops non-UTF-8 cookies.
        let request = if request.method() == Method::POST {
            match prepare_snapshot(services, request).await {
                Ok(request) => request,
                Err(response) => return *response,
            }
        } else {
            request
        };
        let request = match self.prepare(request) {
            Ok(request) => request,
            Err(error) => return private_error(http_error(&error)),
        };
        if request.method() == Method::GET {
            let mut response = response(StatusCode::NO_CONTENT);
            let mut observations = request.headers().get_all("x-ts-prebid-tcf").iter();
            let observation = if let Some(value) = observations.next() {
                let parsed = value
                    .to_str()
                    .ok()
                    .and_then(|value| crate::ec::sharedid::PrebidTcf::parse(value, MAX_SIGNAL));
                if parsed.is_none() || observations.next().is_some() {
                    return self::response(StatusCode::BAD_REQUEST);
                }
                parsed
            } else {
                None
            };
            if let Ok(mut identity) = self.read_request(services, &request) {
                if let Some(observation) = observation {
                    identity.sharedid.observe_tcf_for_hash(observation);
                }
                self.apply_cookie_opt_outs(&request, &mut identity.context);
                // Opt-out cleanup is independent of EC presence and creation
                // eligibility, and never grants a record-write permit.
                if identity.context.partner_ids_opted_out() {
                    expire_sharedid_on_denied_consent(
                        &self.settings,
                        &identity.sharedid,
                        &mut response,
                    );
                    expire_mirror_cookie(&identity.context, &mut response);
                    return response;
                }
                // A client refused creation never receives a SharedID cookie.
                if identity.creation_allowed
                    && identity.context.ec_allowed()
                    && let Some(graph) = identity.graph.as_ref()
                {
                    apply_sharedid_write_back(
                        &self.settings,
                        &mut identity.context,
                        graph,
                        &self.partners,
                        &identity.sharedid,
                        SharedIdWriteBackTime::EcGet,
                        &mut response,
                    )
                    .await;
                }
            }
            return response;
        }
        let mut identity = match self.read_request(services, &request) {
            Ok(identity) => identity,
            Err(error) => return private_error(http_error(&error)),
        };
        self.apply_cookie_opt_outs(&request, &mut identity.context);
        // An EC POST has its own write authority; it is a same-origin document
        // consent event, not an auction or partner API masquerading as one.
        // A client refused creation gets no write authority.
        if identity.creation_allowed {
            identity
                .context
                .set_eid_sync_source(EidSyncSource::Navigation);
            identity
                .context
                .set_navigation_permit(NavigationPermit::for_ec_route());
        }
        self.prepare_creation(&mut identity.context, identity.creation_allowed)
            .await;
        let after_response = self.prepare_after_response_lookups(
            services,
            &request,
            &identity.context,
            identity.graph.as_ref(),
            identity.creation_allowed,
        );
        let lookups = if identity.creation_allowed {
            self.dispatch_identity_lookups(
                services,
                &request,
                &mut identity.context,
                identity.graph.as_ref(),
            )
            .await
        } else {
            None
        };
        if let Some(lookups) = lookups {
            self.collect_identity_lookups(lookups, &mut identity.context)
                .await;
        }
        let mut result = response(StatusCode::OK);
        result.extensions_mut().insert(EcRouteResponse);
        result.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        crate::ec::consent_update::require_reconciliation(&mut result);
        // The body holds what WB-4 puts in the mirror cookie on this
        // response: the value set, or kept unchanged, when finalize builds
        // one. When finalize expires the mirror, or leaves it untouched
        // because it cannot rebuild it (no readable row, or a live row and no
        // clock to judge UID liveness and `exp` by), the body lists no EIDs. A
        // carried cookie the server could not verify is never echoed, so the
        // body then need not match the cookie the browser keeps. ID-9 adds
        // the SharedID the response leaves the reader with, only where SID-2
        // and SID-6 allow it.
        let use_store = identity.store_writes_allowed();
        let mirror = self
            .finalize(
                &mut identity.context,
                identity.eids_cookie.as_deref(),
                &identity.sharedid,
                use_store,
                &mut result,
            )
            .await;
        let mirror_json = match &mirror {
            Some(MirrorCookie::Set(value)) => value.json(),
            Some(MirrorCookie::Expire) | None => EMPTY_MIRROR_JSON,
        };
        *result.body_mut() = edgezero_core::body::Body::from(route_json(
            mirror_json,
            identity.context.kept_sharedid(),
        ));
        finalized(identity.context, after_response, &mut result);
        result
    }
}

async fn prepare_snapshot(
    services: &RuntimeServices,
    request: Request,
) -> Result<Request, Box<Response>> {
    if !crate::ec::consent_update::same_origin(services, &request) {
        return Err(Box::new(response(StatusCode::FORBIDDEN)));
    }
    let (mut parts, body) = request.into_parts();
    let bytes = read_request_body(&parts.headers, body, MAX_BODY)
        .await
        .map_err(|error| Box::new(response(error.current_context().status_code())))?;
    let snapshot: ConsentSnapshot =
        serde_json::from_slice(&bytes).map_err(|_| Box::new(response(StatusCode::BAD_REQUEST)))?;
    // `/_ts/consent` validates each GPP value with the same rules. This route
    // replaces each posted field on its own and keeps absent ones.
    if snapshot.tcf_string.as_ref().is_some_and(|value| {
        value.len() > MAX_SIGNAL
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || crate::consent::tcf::decode_tc_string(value).is_err()
    }) || snapshot
        .gpp_string
        .as_deref()
        .is_some_and(|value| !crate::consent::gpp::valid_posted_gpp_string(value))
        || snapshot
            .applicable_sections
            .as_deref()
            .is_some_and(|sections| !crate::consent::gpp::valid_posted_gpp_sections(sections))
    {
        return Err(Box::new(response(StatusCode::BAD_REQUEST)));
    }
    let mut cookies = Vec::new();
    for value in parts.headers.get_all(header::COOKIE) {
        let value = crate::cookies::cookie_field_text(value)
            .ok_or_else(|| Box::new(response(StatusCode::BAD_REQUEST)))?;
        for pair in value.split(';').map(str::trim) {
            let name = pair.split_once('=').map_or(pair, |(name, _)| name.trim());
            let replaced = match name {
                "euconsent-v2" => snapshot.tcf_string.is_some(),
                "__gpp" => snapshot.gpp_string.is_some(),
                "__gpp_sid" => snapshot.applicable_sections.is_some(),
                _ => false,
            };
            if !replaced {
                cookies.push(pair.to_owned());
            }
        }
    }
    if let Some(tcf) = snapshot.tcf_string {
        cookies.push(format!("euconsent-v2={tcf}"));
    }
    if let Some(gpp) = snapshot.gpp_string {
        cookies.push(format!("__gpp={gpp}"));
    }
    if let Some(sections) = snapshot.applicable_sections
        && !sections.is_empty()
    {
        cookies.push(format!(
            "__gpp_sid={}",
            sections
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    parts.headers.remove(header::COOKIE);
    if !cookies.is_empty() {
        parts.headers.insert(
            header::COOKIE,
            header::HeaderValue::from_bytes(cookies.join("; ").as_bytes())
                .map_err(|_| Box::new(response(StatusCode::BAD_REQUEST)))?,
        );
    }
    Ok(Request::from_parts(
        parts,
        edgezero_core::body::Body::empty(),
    ))
}

/// The EC POST body: the mirror JSON, with the reader's `SharedID` under
/// `sharedId` when the write-back kept one.
fn route_json(mirror_json: &str, sharedid: Option<&str>) -> String {
    let Some(sharedid) = sharedid else {
        return mirror_json.to_owned();
    };
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(mirror_json) {
        Ok(mut object) => {
            object.insert("sharedId".to_owned(), serde_json::Value::from(sharedid));
            serde_json::Value::Object(object).to_string()
        }
        Err(_) => {
            log::warn!("EC route: mirror JSON is not an object, answering without SharedID");
            mirror_json.to_owned()
        }
    }
}

fn response(status: StatusCode) -> Response {
    let mut response = Response::new(edgezero_core::body::Body::empty());
    *response.status_mut() = status;
    private_error(response)
}
fn private_error(mut response: Response) -> Response {
    enforce_terminal_private_cache_privacy(&mut response);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_util::RuntimeRequestOrigin;
    use crate::platform::test_support::noop_services;
    use edgezero_core::body::Body;
    use edgezero_core::ingress::{InboundOrigin, OriginSource};
    use serde_json::json;

    #[test]
    fn shared_browser_contract_matches_ec_route_limits() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../trusted-server-js/lib/test/fixtures/ec-route-contract.json"
        ))
        .expect("should parse the shared browser/server contract");
        assert_eq!(
            fixture["limits"]["requestBodyBytes"],
            json!(MAX_BODY),
            "should match the browser request-body boundary"
        );
        assert_eq!(
            fixture["limits"]["signalBytes"],
            json!(MAX_SIGNAL),
            "should match the browser signal boundary"
        );
    }

    async fn snapshot(body: serde_json::Value) -> Result<Request, Box<Response>> {
        let mut request = edgezero_core::http::request_builder()
            .method(Method::POST)
            .uri("https://publisher.example.com/_ts/api/v1/ec")
            .header(header::ORIGIN, "https://publisher.example.com")
            .header(
                header::COOKIE,
                "euconsent-v2=old-tcf; __gpp=old-gpp; __gpp_sid=7; unrelated=keep",
            )
            .body(Body::from(body.to_string()))
            .expect("should build snapshot request");
        request.headers_mut().append(
            header::COOKIE,
            header::HeaderValue::from_static("other=keep-too"),
        );
        request.extensions_mut().insert(RuntimeRequestOrigin::new(
            InboundOrigin::parse("https", "publisher.example.com", OriginSource::RuntimeUri)
                .expect("should parse public origin"),
        ));
        prepare_snapshot(&noop_services(), request).await
    }

    #[tokio::test]
    async fn absent_snapshot_fields_keep_each_request_cookie() {
        for (body, expected) in [
            (
                json!({}),
                "euconsent-v2=old-tcf; __gpp=old-gpp; __gpp_sid=7; unrelated=keep; other=keep-too",
            ),
            (
                json!({"tcString": "CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA"}),
                "__gpp=old-gpp; __gpp_sid=7; unrelated=keep; other=keep-too; euconsent-v2=CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA",
            ),
            (
                json!({"applicableSections": []}),
                "euconsent-v2=old-tcf; __gpp=old-gpp; unrelated=keep; other=keep-too",
            ),
            (
                json!({"applicableSections": [1, 65535]}),
                "euconsent-v2=old-tcf; __gpp=old-gpp; unrelated=keep; other=keep-too; __gpp_sid=1,65535",
            ),
            (
                json!({"applicableSections": [-1]}),
                "euconsent-v2=old-tcf; __gpp=old-gpp; unrelated=keep; other=keep-too; __gpp_sid=-1",
            ),
            (
                json!({"applicableSections": [0]}),
                "euconsent-v2=old-tcf; __gpp=old-gpp; unrelated=keep; other=keep-too; __gpp_sid=0",
            ),
            (
                json!({"gppString": "DBABLA~BVQqAAAAAgA.QA"}),
                "euconsent-v2=old-tcf; __gpp_sid=7; unrelated=keep; other=keep-too; __gpp=DBABLA~BVQqAAAAAgA.QA",
            ),
        ] {
            let request = snapshot(body).await.expect("should accept optional fields");
            assert_eq!(
                request.headers()[header::COOKIE],
                expected,
                "should replace only posted consent cookies"
            );
        }
    }

    #[tokio::test]
    async fn snapshot_rejects_unknown_fields_and_invalid_sections() {
        let tcf = "CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA";
        for (case, body) in [
            (
                "misspelled TCF field",
                json!({"tcfString": "CAAAAAAAAAAAAAAAAAAAAAAAAJAAAAAAAAAAAAAAAAA"}),
            ),
            ("malformed TCF", json!({"tcString": "invalid"})),
            ("truncated GPP", json!({"gppString": "DBABLA~A"})),
            (
                "undecodable US section",
                json!({"gppString": "DBABLA~not-a-valid-usnat-section"}),
            ),
            ("unknown key", json!({"unknown": true})),
            ("null TCF", json!({"tcString": null})),
            ("null GPP", json!({"gppString": null})),
            ("null sections", json!({"applicableSections": null})),
            ("section too large", json!({"applicableSections": [65536]})),
            ("invalid sentinel", json!({"applicableSections": [-2]})),
            ("fractional section", json!({"applicableSections": [1.5]})),
            ("33 sections", json!({"applicableSections": vec![7; 33]})),
            (
                "delimiter in posted TCF string",
                json!({"tcString": format!("{tcf}.; ts-ec=injected")}),
            ),
        ] {
            assert_eq!(
                snapshot(body)
                    .await
                    .expect_err("should reject invalid contract")
                    .status(),
                StatusCode::BAD_REQUEST,
                "{case}: should reject invalid snapshot"
            );
        }
        assert!(
            snapshot(json!({"applicableSections": vec![7; 32]}))
                .await
                .is_ok(),
            "should accept exactly 32 section IDs"
        );
    }
}
