use std::time::Duration;

use edgezero_core::body::Body as EdgeBody;
use edgezero_core::http::{HeaderMap, HeaderName, HeaderValue};
use edgezero_core::outbound::{OutboundRequest, OutboundResponse, ResponseDecoding};
use error_stack::Report;
use http::{Method, Request, Response, StatusCode, header};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use crate::error::TrustedServerError;
use crate::http_util::{RequestInfo, is_navigation_request};
use crate::integrations::{
    HeaderMutation, RequestFilterDecision, RequestFilterEffects, RequestFilterInput,
};
use crate::outbound::{
    DEFAULT_BUFFERED_RESPONSE_BYTES, OutboundRequestSource, buffered, outbound_error,
};
use crate::redacted::Redacted;

use super::DataDomeIntegration;
use super::protection_scope::{
    ProtectionRequestFacts, ProtectionScopeDecision, ProtectionSkipReason,
};

const VALIDATE_REQUEST_PATH: &str = "/validate-request";
const REQUEST_MODULE_NAME: &str = "Trusted-Server-Rust";
const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");
const HEADER_DATADOME_RESPONSE: &str = "x-datadomeresponse";
const HEADER_DATADOME_REQUEST_HEADERS: &str = "x-datadome-request-headers";
const HEADER_DATADOME_HEADERS: &str = "x-datadome-headers";
const HEADER_DATADOME_CLIENT_ID: &str = "x-datadome-clientid";
const HEADER_DATADOME_X_SET_COOKIE: &str = "x-datadome-x-set-cookie";
const DATADOME_COOKIE_NAME: &str = "datadome";

enum ProtectionRequestError {
    Setup(Report<TrustedServerError>),
    Runtime(Report<TrustedServerError>),
}

impl DataDomeIntegration {
    pub(super) async fn filter_protection_request(
        &self,
        mut input: RequestFilterInput<'_>,
    ) -> RequestFilterDecision {
        let test_bypass_matched = self.take_protection_test_bypass_header(input.request);
        if test_bypass_matched {
            input
                .request
                .extensions_mut()
                .insert(super::DataDomeClientTagSuppressed);
            log_protection_test_bypass(&input);
            return RequestFilterDecision::Continue(RequestFilterEffects::default());
        }

        if !self.config.enable_protection || !self.is_request_protected(&mut input) {
            return RequestFilterDecision::Continue(RequestFilterEffects::default());
        }

        let request_method = input.request.method().clone();
        match self.filter_protection_request_inner(input).await {
            Ok(decision) => decision,
            Err(ProtectionRequestError::Setup(err)) => {
                log::error!(
                    "[datadome] protection decision=failed_open api_status=none datadome_status=unavailable method={} route=continue failure=setup error={err:?}",
                    request_method,
                );
                RequestFilterDecision::Continue(RequestFilterEffects::default())
            }
            Err(ProtectionRequestError::Runtime(err)) => {
                log::warn!(
                    "[datadome] protection decision=failed_open api_status=none datadome_status=unavailable method={} route=continue failure=runtime error={err:?}",
                    request_method,
                );
                RequestFilterDecision::Continue(RequestFilterEffects::default())
            }
        }
    }

    async fn filter_protection_request_inner(
        &self,
        input: RequestFilterInput<'_>,
    ) -> Result<RequestFilterDecision, ProtectionRequestError> {
        let server_side_key = self
            .server_side_key()
            .map_err(ProtectionRequestError::Setup)?;
        let payload = self.build_protection_payload(&input, server_side_key);

        let mut request =
            OutboundRequest::post(self.protection_validate_url()).map_err(|error| {
                ProtectionRequestError::Setup(outbound_error(
                    error,
                    Self::error("Failed to build DataDome Protection API request"),
                    OutboundRequestSource::Internal,
                ))
            })?;
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        if payload.uses_header_client_id {
            request.headers_mut().insert(
                HeaderName::from_static(HEADER_DATADOME_X_SET_COOKIE),
                HeaderValue::from_static("true"),
            );
        }
        let request = buffered(
            request.body(EdgeBody::from(form_encode(&payload.fields))),
            Duration::from_millis(u64::from(self.config.timeout_ms)),
            DEFAULT_BUFFERED_RESPONSE_BYTES,
            ResponseDecoding::Decode,
        );

        let response = input
            .services
            .outbound_client()
            .send(request)
            .await
            .and_then(OutboundResponse::into_response)
            .map_err(|error| {
                ProtectionRequestError::Runtime(outbound_error(
                    error,
                    Self::error("Failed to call DataDome Protection API"),
                    OutboundRequestSource::Internal,
                ))
            })?;

        let status = response.status();
        let datadome_status = datadome_response_status(response.headers());
        let decision = self.classify_protection_response(response, input.request.method());
        log_protection_result(&input, status, datadome_status, &decision);

        Ok(decision)
    }

    fn is_request_protected(&self, input: &mut RequestFilterInput<'_>) -> bool {
        let req = &*input.request;
        if req.method() == Method::OPTIONS {
            return false;
        }

        if input.is_integration_route {
            return false;
        }

        let path = req.uri().path();
        if is_internal_path(path) {
            return false;
        }

        let facts = ProtectionRequestFacts {
            method: req.method().as_str(),
            path,
            query: req.uri().query(),
            client_ip: input.services.client_info().client_ip,
            asn: input.geo_info.and_then(|geo| geo.asn),
        };
        match self.protection_scope.evaluate(&facts, input.services) {
            ProtectionScopeDecision::Protect => {}
            ProtectionScopeDecision::Skip {
                rule_id,
                reason,
                suppress_client_tag,
            } => {
                if suppress_client_tag {
                    input
                        .request
                        .extensions_mut()
                        .insert(super::DataDomeClientTagSuppressed);
                }
                log_protection_skip(input, &rule_id, reason, suppress_client_tag);
                return false;
            }
        }

        true
    }

    fn take_protection_test_bypass_header(&self, req: &mut Request<EdgeBody>) -> bool {
        let supplied_values = req
            .headers()
            .get_all(super::HEADER_DATADOME_TEST_BYPASS)
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        req.headers_mut().remove(super::HEADER_DATADOME_TEST_BYPASS);
        if supplied_values.is_empty() {
            return false;
        }
        let Some(bypass) = self.active_protection_test_bypass() else {
            return false;
        };
        if supplied_values.len() != 1 {
            log::warn!(
                "[datadome] Multiple DataDome test bypass headers supplied; ignoring bypass"
            );
            return false;
        }

        let Some(credential) = bypass.credential_secret_name.as_ref() else {
            log::warn!(
                "[datadome] DataDome test bypass credential is unavailable; ignoring bypass header"
            );
            return false;
        };
        if credential.expose().len() < super::MIN_TEST_BYPASS_CREDENTIAL_BYTES {
            log::warn!(
                "[datadome] DataDome test bypass credential does not meet security requirements; ignoring bypass header"
            );
            return false;
        }

        let actual = Sha256::digest(supplied_values[0].as_bytes());
        let expected = Sha256::digest(credential.expose().as_bytes());
        bool::from(actual.ct_eq(&expected))
    }

    fn protection_validate_url(&self) -> String {
        format!(
            "{}{}",
            self.config.protection_api_origin.trim_end_matches('/'),
            VALIDATE_REQUEST_PATH
        )
    }

    fn server_side_key(&self) -> Result<&Redacted<String>, Report<TrustedServerError>> {
        self.config
            .server_side_key_secret_name
            .as_ref()
            .ok_or_else(|| {
                Report::new(Self::error(
                    "DataDome server-side key is unavailable after secret resolution",
                ))
            })
    }

    fn build_protection_payload(
        &self,
        input: &RequestFilterInput<'_>,
        server_side_key: &Redacted<String>,
    ) -> ProtectionPayload {
        let req = &*input.request;
        let client_info = input.services.client_info();
        let ingress = req
            .extensions()
            .get::<edgezero_core::ingress::RequestIngress>();
        let (request_host, request_protocol) =
            if crate::forwarder::public_origin(req.extensions()).is_some() || ingress.is_some() {
                match RequestInfo::from_request(req, client_info) {
                    Ok(info) => (info.host, info.scheme),
                    // Managed ingress owns origin evidence. When it cannot be
                    // resolved, report only what ingress itself proves and never
                    // fall back to the raw request target. Empty fields are omitted.
                    Err(_) => (
                        String::new(),
                        ingress
                            .and_then(edgezero_core::ingress::RequestIngress::origin)
                            .map(|origin| origin.scheme().to_owned())
                            .unwrap_or_default(),
                    ),
                }
            } else {
                (
                    request_host(req),
                    req.uri().scheme_str().unwrap_or_default().to_owned(),
                )
            };
        let mut fields = Vec::new();
        let header_client_id = header_value(req, HEADER_DATADOME_CLIENT_ID);
        let cookie_header = header_value(req, header::COOKIE.as_str());
        let cookie_client_id = parse_cookie_value(&cookie_header, DATADOME_COOKIE_NAME);
        let client_id = if header_client_id.is_empty() {
            cookie_client_id.unwrap_or_default()
        } else {
            header_client_id.clone()
        };

        push_field(&mut fields, "Key", server_side_key.expose());
        push_field(
            &mut fields,
            "IP",
            client_info
                .client_ip
                .map(|ip| ip.to_string())
                .unwrap_or_default(),
        );
        push_header_field(&mut fields, req, "Accept", header::ACCEPT.as_str());
        push_header_field(&mut fields, req, "AcceptCharset", "accept-charset");
        push_header_field(
            &mut fields,
            req,
            "AcceptEncoding",
            header::ACCEPT_ENCODING.as_str(),
        );
        push_header_field(
            &mut fields,
            req,
            "AcceptLanguage",
            header::ACCEPT_LANGUAGE.as_str(),
        );
        push_field(
            &mut fields,
            "AuthorizationLen",
            header_value(req, header::AUTHORIZATION.as_str())
                .len()
                .to_string(),
        );
        push_header_field(
            &mut fields,
            req,
            "CacheControl",
            header::CACHE_CONTROL.as_str(),
        );
        push_field(&mut fields, "ClientID", client_id);
        push_header_field(&mut fields, req, "Connection", header::CONNECTION.as_str());
        push_header_field(
            &mut fields,
            req,
            "ContentType",
            header::CONTENT_TYPE.as_str(),
        );
        push_field(&mut fields, "CookiesLen", cookie_header.len().to_string());
        push_header_field(&mut fields, req, "From", "from");
        push_field(&mut fields, "HeadersList", headers_list(req));
        push_field(&mut fields, "Host", &request_host);
        push_field(&mut fields, "Method", req.method().as_str());
        push_field(&mut fields, "ModuleVersion", MODULE_VERSION);
        push_header_field(&mut fields, req, "Origin", header::ORIGIN.as_str());
        push_field(&mut fields, "Port", "0");
        push_header_field(
            &mut fields,
            req,
            "PostParamLen",
            header::CONTENT_LENGTH.as_str(),
        );
        push_header_field(&mut fields, req, "Pragma", header::PRAGMA.as_str());
        push_field(&mut fields, "Protocol", request_protocol);
        push_header_field(&mut fields, req, "Referer", header::REFERER.as_str());
        push_field(&mut fields, "Request", request_path_and_query(req));
        push_field(&mut fields, "RequestModuleName", REQUEST_MODULE_NAME);
        push_header_field(
            &mut fields,
            req,
            "SecCHDeviceMemory",
            "sec-ch-device-memory",
        );
        push_header_field(&mut fields, req, "SecCHUA", "sec-ch-ua");
        push_header_field(&mut fields, req, "SecCHUAArch", "sec-ch-ua-arch");
        push_header_field(
            &mut fields,
            req,
            "SecCHUAFullVersionList",
            "sec-ch-ua-full-version-list",
        );
        push_header_field(&mut fields, req, "SecCHUAMobile", "sec-ch-ua-mobile");
        push_header_field(&mut fields, req, "SecCHUAModel", "sec-ch-ua-model");
        push_header_field(&mut fields, req, "SecCHUAPlatform", "sec-ch-ua-platform");
        push_header_field(&mut fields, req, "SecFetchDest", "sec-fetch-dest");
        push_header_field(&mut fields, req, "SecFetchMode", "sec-fetch-mode");
        push_header_field(&mut fields, req, "SecFetchSite", "sec-fetch-site");
        push_header_field(
            &mut fields,
            req,
            "SecFetchStorageAccess",
            "sec-fetch-storage-access",
        );
        push_header_field(&mut fields, req, "SecFetchUser", "sec-fetch-user");
        push_field(&mut fields, "ServerHostname", &request_host);
        push_field(
            &mut fields,
            "ServerName",
            client_info.server_hostname.as_deref().unwrap_or_default(),
        );
        push_field(
            &mut fields,
            "ServerRegion",
            client_info.server_region.as_deref().unwrap_or_default(),
        );
        push_field(
            &mut fields,
            "TimeRequest",
            chrono::Utc::now().timestamp_micros().to_string(),
        );
        push_header_field(&mut fields, req, "TrueClientIP", "true-client-ip");
        push_header_field(&mut fields, req, "UserAgent", header::USER_AGENT.as_str());
        push_header_field(&mut fields, req, "Via", header::VIA.as_str());
        push_header_field(&mut fields, req, "XForwardedForIP", "x-forwarded-for");
        push_header_field(&mut fields, req, "X-Real-IP", "x-real-ip");
        push_header_field(&mut fields, req, "X-Requested-With", "x-requested-with");
        push_field(
            &mut fields,
            "TlsProtocol",
            client_info.tls_protocol.as_deref().unwrap_or_default(),
        );
        push_field(
            &mut fields,
            "TlsCipher",
            client_info.tls_cipher.as_deref().unwrap_or_default(),
        );
        push_field(
            &mut fields,
            "JA4",
            client_info.tls_ja4.as_deref().unwrap_or_default(),
        );
        push_field(
            &mut fields,
            "H2Fingerprint",
            client_info.h2_fingerprint.as_deref().unwrap_or_default(),
        );

        ProtectionPayload {
            fields,
            uses_header_client_id: !header_client_id.is_empty(),
        }
    }

    fn classify_protection_response(
        &self,
        response: edgezero_core::http::Response,
        request_method: &Method,
    ) -> RequestFilterDecision {
        let (parts, body) = response.into_parts();
        let status = parts.status;
        let Some(datadome_status) = datadome_response_status(&parts.headers) else {
            log::warn!(
                "[datadome] Protection API response has missing or non-numeric verdict: api_status={} datadome_status=missing_or_invalid",
                status.as_u16()
            );
            return RequestFilterDecision::Continue(RequestFilterEffects::default());
        };

        if datadome_status != status.as_u16() {
            log::warn!(
                "[datadome] Protection API status/verdict mismatch: api_status={} datadome_status={}",
                status.as_u16(),
                datadome_status
            );
            return RequestFilterDecision::Continue(RequestFilterEffects::default());
        }

        let effects = RequestFilterEffects {
            request_headers: extract_header_mutations(
                &parts.headers,
                HEADER_DATADOME_REQUEST_HEADERS,
            ),
            response_headers: extract_header_mutations(&parts.headers, HEADER_DATADOME_HEADERS),
        };

        if status == StatusCode::OK {
            return RequestFilterDecision::Continue(effects);
        }

        if matches!(status.as_u16(), 301 | 302 | 401 | 403 | 429) {
            // The verdict request buffers its response, so the challenge body is in memory.
            let response_body = if request_method == Method::HEAD {
                EdgeBody::empty()
            } else {
                body
            };
            let challenge = Response::builder()
                .status(status)
                .body(response_body)
                .expect("should build DataDome challenge response");
            return RequestFilterDecision::Respond {
                response: Box::new(challenge),
                effects,
            };
        }

        log::warn!(
            "[datadome] Protection API returned unexpected fail-open status: api_status={} datadome_status={}",
            status.as_u16(),
            datadome_status
        );
        RequestFilterDecision::Continue(RequestFilterEffects::default())
    }
}

fn log_protection_test_bypass(input: &RequestFilterInput<'_>) {
    log::info!(
        "[datadome] protection decision=skipped rule=protection-test-bypass reason=test_bypass client_tag=omitted method={}",
        input.request.method(),
    );
}

fn suppression_skip_log_level(suppress_client_tag: bool, is_navigation: bool) -> log::Level {
    if suppress_client_tag && is_navigation {
        log::Level::Info
    } else {
        log::Level::Debug
    }
}

fn log_protection_skip(
    input: &RequestFilterInput<'_>,
    rule_id: &str,
    reason: ProtectionSkipReason,
    suppress_client_tag: bool,
) {
    let level =
        suppression_skip_log_level(suppress_client_tag, is_navigation_request(input.request));
    let client_tag = if suppress_client_tag {
        " client_tag=omitted"
    } else {
        ""
    };
    log::log!(
        level,
        "[datadome] protection decision=skipped rule={} reason={}{} method={}",
        rule_id,
        reason.as_str(),
        client_tag,
        input.request.method(),
    );
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ProtectionResultKind {
    Allowed,
    Blocked,
    FailedOpen,
}

fn classify_logged_protection_result(
    status: StatusCode,
    datadome_status: Option<u16>,
    decision: &RequestFilterDecision,
) -> ProtectionResultKind {
    match decision {
        RequestFilterDecision::Respond { .. } => ProtectionResultKind::Blocked,
        RequestFilterDecision::Continue(_)
            if status == StatusCode::OK && datadome_status == Some(status.as_u16()) =>
        {
            ProtectionResultKind::Allowed
        }
        RequestFilterDecision::Continue(_) => ProtectionResultKind::FailedOpen,
    }
}

fn log_protection_result(
    input: &RequestFilterInput<'_>,
    status: StatusCode,
    datadome_status: Option<u16>,
    decision: &RequestFilterDecision,
) {
    let method = input.request.method();
    let result_kind = classify_logged_protection_result(status, datadome_status, decision);
    let datadome_status = datadome_status
        .map(|value| value.to_string())
        .unwrap_or_else(|| "missing_or_invalid".to_string());

    match result_kind {
        ProtectionResultKind::Blocked => log::info!(
            "[datadome] protection decision=blocked api_status={} datadome_status={} method={} route=short_circuit",
            status.as_u16(),
            datadome_status,
            method,
        ),
        ProtectionResultKind::Allowed => log::info!(
            "[datadome] protection decision=allowed api_status={} datadome_status={} method={} route=continue",
            status.as_u16(),
            datadome_status,
            method,
        ),
        ProtectionResultKind::FailedOpen => log::warn!(
            "[datadome] protection decision=failed_open api_status={} datadome_status={} method={} route=continue",
            status.as_u16(),
            datadome_status,
            method,
        ),
    }
}

struct ProtectionPayload {
    fields: Vec<(String, String)>,
    uses_header_client_id: bool,
}

fn is_internal_path(path: &str) -> bool {
    path.starts_with("/static/tsjs=")
        || path.starts_with("/integrations/")
        || path.starts_with("/first-party/")
        || path == "/.well-known/trusted-server.json"
        || path == "/verify-signature"
        || path.starts_with("/admin/")
        || path.starts_with("/_ts/admin/")
        || path == "/_ts/api/v1/identify"
        || path == "/_ts/api/v1/batch-sync"
}

fn request_host(req: &Request<EdgeBody>) -> String {
    req.headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| req.uri().host())
        .unwrap_or_default()
        .to_string()
}

fn request_path_and_query(req: &Request<EdgeBody>) -> String {
    req.uri()
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string())
}

fn header_value(req: &Request<EdgeBody>, name: &str) -> String {
    req.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn headers_list(req: &Request<EdgeBody>) -> String {
    req.headers()
        .keys()
        .map(HeaderName::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

fn push_header_field(
    fields: &mut Vec<(String, String)>,
    req: &Request<EdgeBody>,
    field_name: &'static str,
    header_name: &str,
) {
    push_field(fields, field_name, header_value(req, header_name));
}

fn push_field(fields: &mut Vec<(String, String)>, key: &'static str, value: impl AsRef<str>) {
    let value = value.as_ref();
    if value.is_empty() {
        return;
    }

    fields.push((key.to_string(), truncate_field(key, value)));
}

fn form_encode(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding::encode(key),
                urlencoding::encode(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn datadome_response_status(headers: &HeaderMap) -> Option<u16> {
    headers
        .get(HEADER_DATADOME_RESPONSE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u16>().ok())
}

fn extract_header_mutations(headers: &HeaderMap, pointer_header: &str) -> Vec<HeaderMutation> {
    let mut mutations = Vec::new();

    for pointer_value in headers.get_all(pointer_header) {
        let Ok(pointer_value) = pointer_value.to_str() else {
            continue;
        };

        for header_name in pointer_value.split_whitespace() {
            if header_name.eq_ignore_ascii_case(HEADER_DATADOME_HEADERS)
                || header_name.eq_ignore_ascii_case(HEADER_DATADOME_REQUEST_HEADERS)
                || header_name.eq_ignore_ascii_case(HEADER_DATADOME_RESPONSE)
            {
                continue;
            }

            let Ok(parsed_name) = HeaderName::from_bytes(header_name.as_bytes()) else {
                log::warn!("[datadome] Ignoring invalid pointer header name: {header_name}");
                continue;
            };

            for value in headers.get_all(&parsed_name) {
                let Ok(value) = value.to_str() else {
                    continue;
                };
                if parsed_name
                    .as_str()
                    .eq_ignore_ascii_case(header::SET_COOKIE.as_str())
                {
                    mutations.push(HeaderMutation::append(parsed_name.as_str(), value));
                } else {
                    mutations.push(HeaderMutation::set(parsed_name.as_str(), value));
                }
            }
        }
    }

    mutations
}

fn parse_cookie_value(cookie_header: &str, name: &str) -> Option<String> {
    for pair in cookie_header.split(';') {
        let trimmed = pair.trim();
        let Some((cookie_name, cookie_value)) = trimmed.split_once('=') else {
            continue;
        };
        if cookie_name == name {
            let unquoted = cookie_value.trim_matches('"');
            return Some(
                urlencoding::decode(unquoted)
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_else(|_| unquoted.to_string()),
            );
        }
    }

    None
}

fn truncate_field(key: &str, value: &str) -> String {
    let limit = field_limit(key);
    if limit == 0 {
        return value.to_string();
    }

    truncate_utf8(value, limit)
}

fn field_limit(key: &str) -> i32 {
    match key.to_ascii_lowercase().as_str() {
        "jsonrpcversion"
        | "secchdevicememory"
        | "secchuamobile"
        | "secfetchstorageaccess"
        | "secfetchuser" => 8,
        "mcpparamsclientinfoversion" | "mcpprotocolversion" | "secchuaarch" => 16,
        "secchuaplatform" | "secfetchdest" | "secfetchmode" => 32,
        "contenttype"
        | "jsonrpcrequestid"
        | "mcpmethod"
        | "mcpparamsclientinfoname"
        | "mcpparamstoolname"
        | "mcpsessionid"
        | "secfetchsite"
        | "tlscipher" => 64,
        "acceptcharset"
        | "acceptencoding"
        | "cachecontrol"
        | "connection"
        | "from"
        | "graphqloperationname"
        | "pragma"
        | "secchua"
        | "secchuamodel"
        | "trueclientip"
        | "userid"
        | "x-real-ip"
        | "x-requested-with"
        | "productid" => 128,
        "acceptlanguage" | "secchuafullversionlist" | "via" => 256,
        "accept" | "clientid" | "headerslist" | "host" | "origin" | "serverhostname"
        | "servername" | "signature" | "signatureagent" => 512,
        "xforwardedforip" => -512,
        "useragent" => 768,
        "cookieslist" | "referer" => 1024,
        "request" | "signatureinput" => 2048,
        _ => 0,
    }
}

fn truncate_utf8(value: &str, limit: i32) -> String {
    let max = limit.unsigned_abs() as usize;
    if value.len() <= max {
        return value.to_string();
    }

    if limit > 0 {
        let mut end = 0;
        for (idx, ch) in value.char_indices() {
            let next = idx + ch.len_utf8();
            if next > max {
                break;
            }
            end = next;
        }
        value[..end].to_string()
    } else {
        let mut start = value.len();
        let mut used = 0;
        for (idx, ch) in value.char_indices().rev() {
            let next = used + ch.len_utf8();
            if next > max {
                break;
            }
            used = next;
            start = idx;
        }
        value[start..].to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};

    use crate::integrations::datadome::{
        DataDomeConfig, ProtectionExclusionRuleConfig, ProtectionMatcherConfig,
        ProtectionTestBypassConfig,
    };
    use crate::platform::test_support::{
        HashMapConfigStore, NoopConfigStore, NoopSecretStore,
        build_services_with_config_and_secret, build_services_with_config_and_secret_and_client_ip,
        build_services_with_outbound_client, noop_services_with_client_ip,
    };
    use crate::platform::{GeoInfo, RuntimeServices};
    use crate::settings::Settings;
    use crate::test_support::scripted_client::{
        ExpectedTransport, ScriptedHttpClient, ScriptedReply, TestClock,
    };
    use edgezero_core::http::request_builder;
    use edgezero_core::ingress::{
        CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress,
        TargetUnavailable,
    };
    use edgezero_core::outbound::{OutboundCachePolicy, ResponseMode};

    use super::*;

    static FASTLY_IS_STAGING_ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Verdict endpoint of [`protection_config`].
    const PROTECTION_VALIDATE_URL: &str = "https://protection.example.com/validate-request";

    fn protection_config() -> DataDomeConfig {
        DataDomeConfig {
            enabled: true,
            enable_protection: true,
            server_side_key_secret_name: Some(Redacted::new("server-side-key".to_string())),
            protection_api_origin: "https://protection.example.com".to_string(),
            ..DataDomeConfig::default()
        }
    }

    /// Services whose Protection API answers one verdict request with an allow.
    fn services_with_allowing_protection_api() -> (ScriptedHttpClient, RuntimeServices) {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            PROTECTION_VALIDATE_URL,
            ScriptedReply::status(StatusCode::OK).header(HEADER_DATADOME_RESPONSE, "200"),
        );
        let services = build_services_with_outbound_client(&client, &clock);
        (client, services)
    }

    /// Services that fail the test's assertions if the Protection API is called.
    fn services_without_protection_api() -> (ScriptedHttpClient, RuntimeServices) {
        let client = ScriptedHttpClient::forbidding();
        let services = build_services_with_outbound_client(&client, &TestClock::new());
        (client, services)
    }

    #[test]
    fn protection_api_request_readback() {
        let (client, services) = services_with_allowing_protection_api();
        let config = DataDomeConfig {
            timeout_ms: 750,
            ..protection_config()
        };
        let integration =
            DataDomeIntegration::try_new(config).expect("should create DataDome integration");
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            HEADER_DATADOME_CLIENT_ID,
            edgezero_core::http::HeaderValue::from_static("client-123"),
        );

        let decision = futures::executor::block_on(integration.filter_protection_request(
            RequestFilterInput {
                settings: &settings,
                services: &services,
                request: &mut request,
                geo_info: None,
                is_integration_route: false,
            },
        ));

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "an allow verdict should continue"
        );
        let requests = client.requests();
        assert_eq!(requests.len(), 1, "should send one verdict request");
        let validate = &requests[0];
        assert_eq!(
            (&validate.method, validate.uri.to_string()),
            (&Method::POST, PROTECTION_VALIDATE_URL.to_owned()),
            "should post to the validate endpoint"
        );
        validate.assert_headers(&[
            ("content-type", "application/x-www-form-urlencoded"),
            (HEADER_DATADOME_X_SET_COOKIE, "true"),
        ]);
        let body = std::str::from_utf8(&validate.body).expect("should send a UTF-8 form body");
        assert!(
            body.starts_with("Key=server-side-key&") && body.contains("&ClientID=client-123&"),
            "should send the server-side key and client ID in the form body: {body}"
        );
        validate.assert_transport(ExpectedTransport {
            timeout: Duration::from_millis(750),
            response_mode: ResponseMode::Buffered {
                max_bytes: DEFAULT_BUFFERED_RESPONSE_BYTES,
            },
            response_decoding: ResponseDecoding::Decode,
            cache_policy: OutboundCachePolicy::PlatformDefault,
        });
    }

    fn protection_integration() -> Arc<DataDomeIntegration> {
        DataDomeIntegration::try_new(protection_config()).expect("should create integration")
    }

    fn request_for_filter() -> Request<EdgeBody> {
        request_builder()
            .method(Method::GET.as_str())
            .uri("https://publisher.example/page")
            .body(EdgeBody::empty())
            .expect("should build filter request")
    }

    fn filter_with_staging(
        integration: &DataDomeIntegration,
        settings: &Settings,
        services: &RuntimeServices,
        request: &mut Request<EdgeBody>,
    ) -> RequestFilterDecision {
        let _guard = FASTLY_IS_STAGING_ENV_LOCK
            .lock()
            .expect("should lock staging environment test guard");
        temp_env::with_var(crate::constants::ENV_FASTLY_IS_STAGING, Some("1"), || {
            futures::executor::block_on(integration.filter_protection_request(RequestFilterInput {
                settings,
                services,
                request,
                geo_info: None,
                is_integration_route: false,
            }))
        })
    }

    fn filter_marks_request(
        config: DataDomeConfig,
        services: &RuntimeServices,
    ) -> Request<EdgeBody> {
        filter_marks_request_with_geo(config, services, None)
    }

    fn filter_marks_request_with_geo(
        config: DataDomeConfig,
        services: &RuntimeServices,
        geo_info: Option<&GeoInfo>,
    ) -> Request<EdgeBody> {
        filter_marks_request_for_uri(config, services, geo_info, "https://publisher.example/page")
    }

    fn filter_marks_request_for_uri(
        config: DataDomeConfig,
        services: &RuntimeServices,
        geo_info: Option<&GeoInfo>,
        uri: &str,
    ) -> Request<EdgeBody> {
        let integration =
            DataDomeIntegration::try_new(config).expect("should create DataDome integration");
        let settings = Settings::default();
        let mut request = request_builder()
            .method(Method::GET.as_str())
            .uri(uri)
            .body(EdgeBody::empty())
            .expect("should build filter request");
        let decision = futures::executor::block_on(integration.filter_protection_request(
            RequestFilterInput {
                settings: &settings,
                services,
                request: &mut request,
                geo_info,
                is_integration_route: false,
            },
        ));
        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "an excluded request should continue without a Protection API response"
        );
        request
    }

    fn has_client_tag_suppression_marker(request: &Request<EdgeBody>) -> bool {
        request
            .extensions()
            .get::<super::super::DataDomeClientTagSuppressed>()
            .is_some()
    }

    #[test]
    fn managed_datadome_payload_uses_origin_evidence_instead_of_absolute_target() {
        let integration = protection_integration();
        let settings = Settings::default();
        let services = crate::platform::test_support::noop_services();
        for scheme in [Some("http"), None] {
            let mut request = Request::builder()
                .uri("https://target.example.com/page")
                .header(header::HOST, "listener.example.com")
                .body(EdgeBody::empty())
                .expect("should construct a contradictory absolute request target");
            let origin = scheme.map(|scheme| {
                InboundOrigin::parse(
                    scheme,
                    "listener.example.com",
                    OriginSource::TransportBinding,
                )
                .expect("should validate the runtime-owned origin")
            });
            request.extensions_mut().insert(RequestIngress::new(
                CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                origin,
                HeaderFidelity::default(),
            ));
            let payload = integration.build_protection_payload(
                &RequestFilterInput {
                    settings: &settings,
                    services: &services,
                    request: &mut request,
                    geo_info: None,
                    is_integration_route: false,
                },
                &Redacted::new("fictional-server-side-key".to_owned()),
            );
            let fields: HashMap<_, _> = payload.fields.into_iter().collect();
            assert_eq!(
                fields["Host"], "listener.example.com",
                "should not report a raw target authority as runtime evidence"
            );
            assert_eq!(
                fields["Protocol"], "http",
                "should not report a raw target scheme as runtime evidence"
            );
        }
    }

    #[test]
    fn managed_datadome_payload_omits_host_and_protocol_when_request_info_fails() {
        let integration = protection_integration();
        let settings = Settings::default();
        let services = crate::platform::test_support::noop_services();
        for host in [
            HeaderValue::from_bytes(b"listener-\xff.example.com")
                .expect("should build a non-text host header"),
            HeaderValue::from_static("not a host"),
        ] {
            let mut request = Request::builder()
                .uri("https://target.example.com/page")
                .body(EdgeBody::empty())
                .expect("should construct an absolute request target");
            request.headers_mut().insert(header::HOST, host);
            request.extensions_mut().insert(RequestIngress::new(
                CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                None,
                HeaderFidelity::default(),
            ));
            let payload = integration.build_protection_payload(
                &RequestFilterInput {
                    settings: &settings,
                    services: &services,
                    request: &mut request,
                    geo_info: None,
                    is_integration_route: false,
                },
                &Redacted::new("fictional-server-side-key".to_owned()),
            );
            let fields: HashMap<_, _> = payload.fields.into_iter().collect();
            assert!(
                !fields.contains_key("Host"),
                "should not report an unchecked host when request info fails: {fields:?}"
            );
            assert!(
                !fields.contains_key("Protocol"),
                "should not report an unchecked scheme when request info fails: {fields:?}"
            );
            assert!(
                !fields.contains_key("ServerHostname"),
                "should not report an unchecked server hostname when request info fails: {fields:?}"
            );
        }
    }

    #[test]
    fn unresolvable_managed_ingress_omits_host_and_protocol_instead_of_raw_target() {
        let integration = protection_integration();
        let settings = Settings::default();
        let services = crate::platform::test_support::noop_services();
        let mut request = Request::builder()
            .uri("https://target.example.com/page")
            .header(
                header::HOST,
                HeaderValue::from_bytes(b"bad\xffhost").expect("should allow opaque bytes"),
            )
            .body(EdgeBody::empty())
            .expect("should construct a request with a non-text Host");
        request.extensions_mut().insert(RequestIngress::new(
            CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
            None,
            HeaderFidelity::default(),
        ));
        let payload = integration.build_protection_payload(
            &RequestFilterInput {
                settings: &settings,
                services: &services,
                request: &mut request,
                geo_info: None,
                is_integration_route: false,
            },
            &Redacted::new("fictional-server-side-key".to_owned()),
        );
        let fields: HashMap<_, _> = payload.fields.into_iter().collect();
        for name in ["Host", "ServerHostname", "Protocol"] {
            assert!(
                !fields.contains_key(name),
                "should omit {name} rather than report raw target evidence: {fields:?}"
            );
        }
    }

    #[test]
    fn public_origin_datadome_payload_preserves_transport_tls_metadata() {
        let mut settings = crate::test_support::tests::create_test_settings();
        settings.publisher.domain = "publisher.example.com".to_owned();
        settings.trusted_forwarder = Some(crate::settings::TrustedForwarderConfig {
            auth_header: crate::forwarder::FORWARDER_AUTH_HEADER.to_owned(),
            shared_secret: crate::redacted::Redacted::new(
                "fictional-forwarder-secret-0123456789".to_owned(),
            ),
        });
        let integration = protection_integration();
        let mut services = crate::platform::test_support::noop_services();
        services.client_info.server_hostname = Some("transport.example.com".to_owned());
        services.client_info.tls_protocol = Some("TLSv1.3".to_owned());
        services.client_info.tls_cipher = Some("transport-cipher".to_owned());
        for authenticated in [true, false] {
            let mut request = Request::builder()
                .uri("http://internal.example.com/page?x=1")
                .header(header::HOST, "internal.example.com")
                .header(
                    crate::forwarder::FORWARDER_AUTH_HEADER,
                    "fictional-forwarder-secret-0123456789",
                )
                .header("x-forwarded-host", "publisher.example.com:8443")
                .header("x-forwarded-proto", "https")
                .body(EdgeBody::empty())
                .expect("should construct filter request");
            if !authenticated {
                request
                    .headers_mut()
                    .remove(crate::forwarder::FORWARDER_AUTH_HEADER);
            }
            crate::test_support::tests::with_request_parts(&mut request, |parts| {
                crate::forwarder::prepare_trusted_forwarder(parts, &settings);
            });
            let payload = integration.build_protection_payload(
                &RequestFilterInput {
                    settings: &settings,
                    services: &services,
                    request: &mut request,
                    geo_info: None,
                    is_integration_route: false,
                },
                &Redacted::new("fictional-server-side-key".to_owned()),
            );
            let fields: HashMap<_, _> = payload.fields.into_iter().collect();
            let host = if authenticated {
                "publisher.example.com:8443"
            } else {
                "internal.example.com"
            };
            assert_eq!(
                fields["Host"], host,
                "should send effective browser authority"
            );
            assert_eq!(
                fields["ServerHostname"], host,
                "should send effective browser server hostname"
            );
            assert_eq!(
                fields["Protocol"],
                if authenticated { "https" } else { "http" },
                "should retain legacy URI protocol without authentication"
            );
            assert_eq!(
                fields["ServerName"], "transport.example.com",
                "should retain actual runtime server name"
            );
            assert_eq!(
                fields["TlsProtocol"], "TLSv1.3",
                "should retain actual TLS protocol"
            );
            assert_eq!(
                fields["TlsCipher"], "transport-cipher",
                "should retain actual TLS cipher"
            );
            assert_eq!(
                fields["Request"], "/page?x=1",
                "should retain request path and query"
            );
        }
    }

    #[test]
    fn protection_test_bypass_skips_api_suppresses_tag_and_strips_header() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
            ..protection_config()
        };
        let integration = DataDomeIntegration::try_new(config).expect("should create integration");
        let (client, services) = services_without_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            super::super::HEADER_DATADOME_TEST_BYPASS,
            edgezero_core::http::HeaderValue::from_static("temporary-test-credential-32-bytes!"),
        );

        let decision = filter_with_staging(&integration, &settings, &services, &mut request);

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "a matching test credential should continue without a challenge"
        );
        assert!(
            has_client_tag_suppression_marker(&request),
            "the bypass should suppress the automatic DataDome client tag"
        );
        assert!(
            request
                .headers()
                .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                .is_none(),
            "the bypass credential must not reach the publisher origin"
        );
        assert!(
            client.requests().is_empty(),
            "a matching test credential must not call the Protection API"
        );
    }

    #[test]
    fn protection_test_bypass_header_is_stripped_when_unconfigured_or_disabled() {
        for protection_test_bypass in [
            None,
            Some(ProtectionTestBypassConfig {
                enabled: false,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
        ] {
            let config = DataDomeConfig {
                enabled: true,
                enable_protection: true,
                protection_test_bypass,
                ..protection_config()
            };
            let integration =
                DataDomeIntegration::try_new(config).expect("should create integration");
            let (client, services) = services_with_allowing_protection_api();
            let settings = Settings::default();
            let mut request = request_for_filter();
            request.headers_mut().insert(
                super::super::HEADER_DATADOME_TEST_BYPASS,
                edgezero_core::http::HeaderValue::from_static("stale-test-credential"),
            );

            let decision = filter_with_staging(&integration, &settings, &services, &mut request);

            assert!(
                matches!(decision, RequestFilterDecision::Continue(_)),
                "an allowed Protection API response should continue"
            );
            assert!(
                request
                    .headers()
                    .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                    .is_none(),
                "the bypass header must be stripped when the bypass is unconfigured or disabled"
            );
            assert!(
                !has_client_tag_suppression_marker(&request),
                "an inactive bypass must not suppress the DataDome client tag"
            );
            assert_eq!(
                client.requests().len(),
                1,
                "an inactive bypass must still call the Protection API"
            );
        }
    }

    #[test]
    fn protection_test_bypass_is_inactive_outside_staging() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
            ..protection_config()
        };
        let integration = DataDomeIntegration::try_new(config).expect("should create integration");
        let (client, services) = services_with_allowing_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            super::super::HEADER_DATADOME_TEST_BYPASS,
            edgezero_core::http::HeaderValue::from_static("temporary-test-credential-32-bytes!"),
        );

        let _guard = FASTLY_IS_STAGING_ENV_LOCK
            .lock()
            .expect("should lock staging environment test guard");
        let decision = temp_env::with_var(
            crate::constants::ENV_FASTLY_IS_STAGING,
            None::<&str>,
            || {
                futures::executor::block_on(integration.filter_protection_request(
                    RequestFilterInput {
                        settings: &settings,
                        services: &services,
                        request: &mut request,
                        geo_info: None,
                        is_integration_route: false,
                    },
                ))
            },
        );

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "an allowed Protection API response should continue"
        );
        assert!(
            request
                .headers()
                .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                .is_none(),
            "the bypass credential must be stripped outside staging"
        );
        assert!(
            !has_client_tag_suppression_marker(&request),
            "the bypass must not suppress the DataDome client tag outside staging"
        );
        assert_eq!(
            client.requests().len(),
            1,
            "the bypass must still call the Protection API outside staging"
        );
    }

    #[test]
    fn protection_test_bypass_wins_over_other_exclusions() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_exclusion_rules: vec![ProtectionExclusionRuleConfig {
                id: "staging-page-exclusion".to_string(),
                enabled: true,
                methods: Vec::new(),
                matcher: ProtectionMatcherConfig::PathExact {
                    paths: vec!["/page".to_string()],
                },
            }],
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
            ..protection_config()
        };
        let integration = DataDomeIntegration::try_new(config).expect("should create integration");
        let (client, services) = services_without_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            super::super::HEADER_DATADOME_TEST_BYPASS,
            edgezero_core::http::HeaderValue::from_static("temporary-test-credential-32-bytes!"),
        );

        let decision = filter_with_staging(&integration, &settings, &services, &mut request);

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "a matching test credential should continue"
        );
        assert!(
            has_client_tag_suppression_marker(&request),
            "a matching test credential should suppress the tag even on an excluded path"
        );
        assert!(
            client.requests().is_empty(),
            "a matching test credential must not call the Protection API"
        );
    }

    #[test]
    fn protection_test_bypass_strips_invalid_credential_without_bypassing() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
            ..protection_config()
        };
        let integration = DataDomeIntegration::try_new(config).expect("should create integration");
        let (client, services) = services_with_allowing_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            super::super::HEADER_DATADOME_TEST_BYPASS,
            edgezero_core::http::HeaderValue::from_static("wrong-credential"),
        );

        let decision = filter_with_staging(&integration, &settings, &services, &mut request);

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "an allowed Protection API response should continue"
        );
        assert!(
            !has_client_tag_suppression_marker(&request),
            "a non-matching credential must not suppress the DataDome client tag"
        );
        assert!(
            request
                .headers()
                .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                .is_none(),
            "an invalid bypass credential must not reach the publisher origin"
        );
        assert_eq!(
            client.requests().len(),
            1,
            "a non-matching credential must still call the Protection API"
        );
    }

    #[test]
    fn duplicate_test_bypass_headers_fail_closed_and_are_all_stripped() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new(
                    "temporary-test-credential-32-bytes!".to_string(),
                )),
            }),
            ..protection_config()
        };
        let integration = DataDomeIntegration::try_new(config).expect("should create integration");
        let (client, services) = services_with_allowing_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        for value in [
            "temporary-test-credential-32-bytes!",
            "temporary-test-credential-32-bytes!",
        ] {
            request.headers_mut().append(
                super::super::HEADER_DATADOME_TEST_BYPASS,
                edgezero_core::http::HeaderValue::from_static(value),
            );
        }

        let decision = filter_with_staging(&integration, &settings, &services, &mut request);

        assert!(matches!(decision, RequestFilterDecision::Continue(_)));
        assert!(
            request
                .headers()
                .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                .is_none(),
            "all duplicate bypass values should be stripped"
        );
        assert!(!has_client_tag_suppression_marker(&request));
        assert_eq!(client.requests().len(), 1);
    }

    #[test]
    fn short_test_bypass_credential_is_ignored_without_failing_startup() {
        let config = DataDomeConfig {
            protection_test_bypass: Some(ProtectionTestBypassConfig {
                enabled: true,
                credential_secret_store: None,
                credential_secret_name: Some(Redacted::new("short".to_string())),
            }),
            ..protection_config()
        };
        let integration =
            DataDomeIntegration::try_new(config).expect("should accept short bypass credential");
        let (client, services) = services_with_allowing_protection_api();
        let settings = Settings::default();
        let mut request = request_for_filter();
        request.headers_mut().insert(
            super::super::HEADER_DATADOME_TEST_BYPASS,
            edgezero_core::http::HeaderValue::from_static("short"),
        );

        let decision = filter_with_staging(&integration, &settings, &services, &mut request);

        assert!(matches!(decision, RequestFilterDecision::Continue(_)));
        assert!(
            request
                .headers()
                .get(super::super::HEADER_DATADOME_TEST_BYPASS)
                .is_none(),
            "the invalid bypass credential should not reach the publisher origin"
        );
        assert!(!has_client_tag_suppression_marker(&request));
        assert_eq!(
            client.requests().len(),
            1,
            "a short credential should not bypass the Protection API"
        );
    }

    #[test]
    fn protection_result_classifier_and_suppression_log_level_cover_outcomes() {
        let continue_decision = RequestFilterDecision::Continue(RequestFilterEffects::default());
        let blocked_decision = RequestFilterDecision::Respond {
            response: Box::new(Response::new(EdgeBody::empty())),
            effects: RequestFilterEffects::default(),
        };

        assert_eq!(
            classify_logged_protection_result(StatusCode::OK, Some(200), &continue_decision),
            ProtectionResultKind::Allowed
        );
        assert_eq!(
            classify_logged_protection_result(StatusCode::FORBIDDEN, Some(403), &blocked_decision),
            ProtectionResultKind::Blocked
        );
        for (status, datadome_status) in [
            (StatusCode::OK, None),
            (StatusCode::OK, Some(403)),
            (StatusCode::CREATED, Some(201)),
        ] {
            assert_eq!(
                classify_logged_protection_result(status, datadome_status, &continue_decision),
                ProtectionResultKind::FailedOpen
            );
        }
        assert_eq!(suppression_skip_log_level(true, true), log::Level::Info);
        assert_eq!(suppression_skip_log_level(true, false), log::Level::Debug);
    }

    #[test]
    fn ip_exclusions_mark_requests_for_client_tag_suppression() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let mut inline = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_excluded_ip_cidrs: vec!["192.0.2.0/24".to_string()],
            ..protection_config()
        };
        let inline_request =
            filter_marks_request(inline.clone(), &noop_services_with_client_ip(ip));
        assert!(
            has_client_tag_suppression_marker(&inline_request),
            "inline IP exclusions should mark the request"
        );

        inline.protection_excluded_ip_cidrs.clear();
        inline.protection_excluded_ip_cidr_sources =
            vec![super::super::ProtectionIpCidrSourceConfig {
                config_store: "datadome-test-source".to_string(),
                key: "inline-source".to_string(),
            }];
        let mut source_values = HashMap::new();
        source_values.insert("inline-source".to_string(), "192.0.2.0/24".to_string());
        let source_services = build_services_with_config_and_secret_and_client_ip(
            HashMapConfigStore::new(source_values),
            NoopSecretStore,
            ip,
        );
        let source_request = filter_marks_request(inline, &source_services);
        assert!(
            has_client_tag_suppression_marker(&source_request),
            "Config Store IP exclusions should mark the request"
        );

        let structured_ip = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_exclusion_rules: vec![ProtectionExclusionRuleConfig {
                id: "structured-ip".to_string(),
                enabled: true,
                methods: Vec::new(),
                matcher: ProtectionMatcherConfig::IpCidr {
                    cidrs: vec!["192.0.2.0/24".to_string()],
                },
            }],
            ..protection_config()
        };
        let structured_request =
            filter_marks_request(structured_ip, &noop_services_with_client_ip(ip));
        assert!(
            has_client_tag_suppression_marker(&structured_request),
            "structured IP exclusions should mark the request"
        );

        let structured_source = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_exclusion_rules: vec![ProtectionExclusionRuleConfig {
                id: "structured-ip-source".to_string(),
                enabled: true,
                methods: Vec::new(),
                matcher: ProtectionMatcherConfig::IpCidrSource {
                    config_store: "datadome-test-source".to_string(),
                    key: "structured-source".to_string(),
                },
            }],
            ..protection_config()
        };
        let mut structured_values = HashMap::new();
        structured_values.insert("structured-source".to_string(), "192.0.2.0/24".to_string());
        let structured_services = build_services_with_config_and_secret_and_client_ip(
            HashMapConfigStore::new(structured_values),
            NoopSecretStore,
            ip,
        );
        let structured_source_request =
            filter_marks_request(structured_source, &structured_services);
        assert!(
            has_client_tag_suppression_marker(&structured_source_request),
            "structured Config Store IP exclusions should mark the request"
        );
    }

    #[test]
    fn non_ip_exclusions_do_not_mark_requests_for_client_tag_suppression() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let cases = [
            (
                ProtectionMatcherConfig::PathExact {
                    paths: vec!["/exact".to_string()],
                },
                "https://publisher.example/exact",
            ),
            (
                ProtectionMatcherConfig::PathPrefix {
                    prefixes: vec!["/prefix/".to_string()],
                },
                "https://publisher.example/prefix/page",
            ),
            (
                ProtectionMatcherConfig::PathRegex {
                    patterns: vec![r"^/regex/[0-9]+$".to_string()],
                },
                "https://publisher.example/regex/42",
            ),
            (
                ProtectionMatcherConfig::QueryParamNonEmpty {
                    names: vec!["skip".to_string()],
                },
                "https://publisher.example/page?skip=yes",
            ),
        ];

        for (matcher, uri) in cases {
            let config = DataDomeConfig {
                enabled: true,
                enable_protection: true,
                protection_exclusion_rules: vec![ProtectionExclusionRuleConfig {
                    id: "non-ip".to_string(),
                    enabled: true,
                    methods: Vec::new(),
                    matcher,
                }],
                ..protection_config()
            };
            let request =
                filter_marks_request_for_uri(config, &noop_services_with_client_ip(ip), None, uri);
            assert!(
                !has_client_tag_suppression_marker(&request),
                "matching non-IP exclusion should not mark {uri}"
            );
        }
    }

    #[test]
    fn overlapping_path_and_ip_exclusions_still_mark_request() {
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_exclusion_rules: vec![
                ProtectionExclusionRuleConfig {
                    id: "path-first".to_string(),
                    enabled: true,
                    methods: Vec::new(),
                    matcher: ProtectionMatcherConfig::PathExact {
                        paths: vec!["/page".to_string()],
                    },
                },
                ProtectionExclusionRuleConfig {
                    id: "ip-second".to_string(),
                    enabled: true,
                    methods: Vec::new(),
                    matcher: ProtectionMatcherConfig::IpCidr {
                        cidrs: vec!["192.0.2.0/24".to_string()],
                    },
                },
            ],
            ..protection_config()
        };

        let request = filter_marks_request(config, &noop_services_with_client_ip(ip));

        assert!(
            has_client_tag_suppression_marker(&request),
            "overlapping IP exclusion should suppress even when path remains the primary reason"
        );
    }

    #[test]
    fn asn_exclusions_do_not_mark_requests_for_client_tag_suppression() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_excluded_asns: vec![64500],
            ..protection_config()
        };
        let geo_info = GeoInfo {
            city: None,
            country: String::new(),
            continent: None,
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            }),
            metro_code: Some(0),
            region: None,
            asn: Some(64500),
        };
        let request = filter_marks_request_with_geo(
            config,
            &noop_services_with_client_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
            Some(&geo_info),
        );
        assert!(
            !has_client_tag_suppression_marker(&request),
            "ASN exclusions should not mark the request"
        );
    }

    #[test]
    fn non_matching_ip_does_not_mark_request_for_client_tag_suppression() {
        let config = DataDomeConfig {
            enabled: true,
            enable_protection: true,
            protection_excluded_ip_cidrs: vec!["192.0.2.0/24".to_string()],
            ..protection_config()
        };
        let request = filter_marks_request(
            config,
            &noop_services_with_client_ip(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10))),
        );
        assert!(
            !has_client_tag_suppression_marker(&request),
            "a non-matching IP should not mark the request"
        );
    }

    #[test]
    fn server_side_key_uses_resolved_config_value() {
        let integration = protection_integration();

        let key = integration
            .server_side_key()
            .expect("should contain resolved server-side key");

        assert_eq!(key.expose(), "server-side-key");
    }

    #[test]
    fn protection_startup_rejects_missing_resolved_server_side_key() {
        let config = DataDomeConfig {
            server_side_key_secret_name: None,
            ..protection_config()
        };

        assert!(
            DataDomeIntegration::try_new(config).is_err(),
            "should reject a missing resolved server-side key"
        );
    }

    #[test]
    fn extract_header_mutations_appends_set_cookie_and_sets_other_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER_DATADOME_HEADERS,
            edgezero_core::http::HeaderValue::from_static("Set-Cookie X-DD-B"),
        );
        headers.append(
            header::SET_COOKIE.as_str(),
            edgezero_core::http::HeaderValue::from_static("datadome=abc; Path=/"),
        );
        headers.insert("x-dd-b", edgezero_core::http::HeaderValue::from_static("1"));

        let mutations = extract_header_mutations(&headers, HEADER_DATADOME_HEADERS);

        assert_eq!(
            mutations,
            vec![
                HeaderMutation::append("set-cookie", "datadome=abc; Path=/"),
                HeaderMutation::set("x-dd-b", "1"),
            ],
            "should append Set-Cookie while replacing non-cookie headers"
        );
    }

    #[test]
    fn parse_cookie_value_decodes_datadome_cookie() {
        let value = parse_cookie_value("a=1; datadome=abc%20123; b=2", "datadome")
            .expect("should parse datadome cookie");
        assert_eq!(value, "abc 123");
    }

    #[test]
    fn truncate_utf8_preserves_char_boundaries() {
        assert_eq!(truncate_utf8("ééé", 4), "éé");
        assert_eq!(truncate_utf8("ééé", -4), "éé");
    }

    #[test]
    fn protection_skips_options_preflight_to_preserve_cors() {
        // CORS preflight guard: OPTIONS requests pass through the integration
        // request-filter pipeline before `cors_preflight_identify`. DataDome must
        // not challenge a preflight — browsers do not follow a challenge response
        // on a preflight, so a challenged OPTIONS would silently break the
        // identify API's CORS. The filter must return Continue without calling
        // the Protection API.
        let services = build_services_with_config_and_secret(NoopConfigStore, NoopSecretStore);
        let settings = Settings::default();
        let mut request = request_builder()
            .method(Method::OPTIONS.as_str())
            .uri("https://publisher.example/_ts/api/v1/identify")
            .body(EdgeBody::empty())
            .expect("should build OPTIONS preflight request");
        let integration = protection_integration();

        let decision = futures::executor::block_on(integration.filter_protection_request(
            RequestFilterInput {
                settings: &settings,
                services: &services,
                request: &mut request,
                geo_info: None,
                is_integration_route: false,
            },
        ));

        assert!(
            matches!(decision, RequestFilterDecision::Continue(_)),
            "DataDome must not challenge an OPTIONS preflight; a challenge would break CORS for the identify API"
        );
    }

    #[test]
    fn get_challenge_passes_the_verdict_body_through() {
        let clock = TestClock::new();
        let client = ScriptedHttpClient::new(&clock);
        client.respond_to(
            Method::POST,
            PROTECTION_VALIDATE_URL,
            ScriptedReply::status(StatusCode::FORBIDDEN)
                .header(HEADER_DATADOME_RESPONSE, "403")
                .body("challenge"),
        );
        let services = build_services_with_outbound_client(&client, &clock);
        let integration = DataDomeIntegration::try_new(protection_config())
            .expect("should create DataDome integration");
        let settings = Settings::default();
        let mut request = request_for_filter();

        let decision = futures::executor::block_on(integration.filter_protection_request(
            RequestFilterInput {
                settings: &settings,
                services: &services,
                request: &mut request,
                geo_info: None,
                is_integration_route: false,
            },
        ));

        let RequestFilterDecision::Respond { response, .. } = decision else {
            panic!("should challenge the GET on a DataDome 403 verdict");
        };
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "should keep the challenge status"
        );
        assert_eq!(
            response
                .into_body()
                .into_bytes()
                .expect("should hold the buffered challenge body")
                .as_ref(),
            b"challenge",
            "should answer a GET with the verdict's challenge body"
        );
    }

    #[test]
    fn classify_head_challenge_omits_response_body() {
        let integration = protection_integration();
        let response = edgezero_core::http::response_builder()
            .status(StatusCode::FORBIDDEN)
            .header(HEADER_DATADOME_RESPONSE, "403")
            .body(EdgeBody::from("blocked"))
            .expect("should build DataDome response");

        let decision = integration.classify_protection_response(response, &Method::HEAD);

        let RequestFilterDecision::Respond { response, .. } = decision else {
            panic!("should return a challenge response for DataDome 403");
        };
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "should preserve challenge status"
        );
        assert_eq!(
            response
                .into_body()
                .into_bytes()
                .unwrap_or_default()
                .as_ref(),
            b"",
            "HEAD challenges should not include a response body"
        );
    }

    #[test]
    fn classify_redirect_challenge_preserves_location_as_response_effect() {
        let integration = protection_integration();
        let response = edgezero_core::http::response_builder()
            .status(StatusCode::FOUND)
            .header(HEADER_DATADOME_RESPONSE, "302")
            .header(HEADER_DATADOME_HEADERS, "Location")
            .header(header::LOCATION, "/challenge")
            .body(EdgeBody::empty())
            .expect("should build DataDome redirect response");

        let decision = integration.classify_protection_response(response, &Method::GET);

        let RequestFilterDecision::Respond { response, effects } = decision else {
            panic!("should return a redirect challenge response");
        };
        assert_eq!(
            response.status(),
            StatusCode::FOUND,
            "should preserve redirect status"
        );
        assert_eq!(
            effects.response_headers,
            vec![HeaderMutation::set("location", "/challenge")],
            "should carry Location through response effects"
        );
    }

    #[test]
    fn classify_ok_response_preserves_request_header_effects() {
        let integration = protection_integration();
        let response = edgezero_core::http::response_builder()
            .status(StatusCode::OK)
            .header(HEADER_DATADOME_RESPONSE, "200")
            .header(HEADER_DATADOME_REQUEST_HEADERS, "X-DataDome-ClientID")
            .header(HEADER_DATADOME_CLIENT_ID, "client-123")
            .body(EdgeBody::empty())
            .expect("should build DataDome allow response");

        let decision = integration.classify_protection_response(response, &Method::GET);

        let RequestFilterDecision::Continue(effects) = decision else {
            panic!("should continue with request header effects");
        };
        assert_eq!(
            effects.request_headers,
            vec![HeaderMutation::set(HEADER_DATADOME_CLIENT_ID, "client-123")],
            "should carry requested upstream headers through effects"
        );
    }

    #[test]
    fn form_encode_url_encodes_values() {
        let encoded = form_encode(&[("Key".to_string(), "a b+c".to_string())]);
        assert_eq!(encoded, "Key=a%20b%2Bc");
    }
}
