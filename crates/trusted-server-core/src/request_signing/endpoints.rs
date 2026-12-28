//! HTTP endpoint handlers for request signing operations.
//!
//! This module provides endpoint handlers for JWKS retrieval, signature verification,
//! key rotation, and key deactivation operations.

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt};
use http::{Request, Response, StatusCode, header};
use serde::{Deserialize, Serialize};

use crate::error::{IntoHttpResponse, TrustedServerError};
use crate::http_util::read_request_body;
use crate::platform::RuntimeServices;
use crate::request_signing::discovery::TrustedServerDiscovery;
use crate::request_signing::rotation::KeyRotationManager;
use crate::request_signing::signing;
use crate::settings::Settings;

/// Logs a failed key operation's report once: at warn for a client error, and
/// at error otherwise.
///
/// The response carries only the report's display text, so this line is
/// where an outbound failure's status and kind appear, with its budget source
/// for a timeout and its provider detail when the adapter reports one.
fn log_key_operation_failure(operation: &str, report: &Report<TrustedServerError>) {
    if report.current_context().status_code().is_client_error() {
        log::warn!("{operation} failed: {report:?}");
    } else {
        log::error!("{operation} failed: {report:?}");
    }
}

fn json_response(status: StatusCode, body: String) -> Response<EdgeBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
        .body(EdgeBody::from(body.into_bytes()))
        .expect("should build json response")
}

/// Retrieves and returns the trusted-server discovery document.
///
/// This endpoint provides a standardized discovery mechanism following the IAB
/// Data Subject Rights framework pattern. It returns JWKS keys and API endpoints
/// in a single discoverable location.
///
/// # Errors
///
/// Returns an error if JWKS cannot be retrieved, parsed, or serialized.
pub fn handle_trusted_server_discovery(
    _settings: &Settings,
    services: &RuntimeServices,
    _req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let jwks_json = crate::request_signing::jwks::get_active_jwks(services).change_context(
        TrustedServerError::Configuration {
            message: "failed to retrieve JWKS".into(),
        },
    )?;

    let jwks_value: serde_json::Value =
        serde_json::from_str(&jwks_json).change_context(TrustedServerError::Configuration {
            message: "failed to parse JWKS JSON".into(),
        })?;

    let discovery = TrustedServerDiscovery::new(jwks_value);

    let json = serde_json::to_string_pretty(&discovery).change_context(
        TrustedServerError::Configuration {
            message: "failed to serialize discovery document".into(),
        },
    )?;

    Ok(json_response(StatusCode::OK, json))
}

/// JSON request body for the signature verification endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct VerifySignatureRequest {
    /// Canonical payload that was signed.
    pub payload: String,
    /// Base64-encoded Ed25519 signature to verify.
    pub signature: String,
    /// Key identifier used to look up the public JWK.
    pub kid: String,
}

/// JSON response body for the signature verification endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct VerifySignatureResponse {
    /// Whether signature verification succeeded.
    pub verified: bool,
    /// Key identifier that was used during verification.
    pub kid: String,
    /// Human-readable verification result summary.
    pub message: String,
    /// Error detail when verification fails unexpectedly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const VERIFY_MAX_BODY_BYTES: usize = 4096;
const ADMIN_MAX_BODY_BYTES: usize = 4096;

/// Will verify a signature given a payload and kid
/// Useful for testing integration with signatures
///
/// # Errors
///
/// Returns an error if the request body cannot be read within 4096 bytes (see
/// [`read_request_body`]), cannot be parsed as JSON, or if the response body
/// cannot be serialized.
pub async fn handle_verify_signature(
    _settings: &Settings,
    services: &RuntimeServices,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let (parts, body) = req.into_parts();
    let body = read_request_body(&parts.headers, body, VERIFY_MAX_BODY_BYTES).await?;
    let verify_req: VerifySignatureRequest =
        serde_json::from_slice(&body).change_context(TrustedServerError::Configuration {
            message: "invalid JSON request body".into(),
        })?;

    let verification_result = signing::verify_signature(
        verify_req.payload.as_bytes(),
        &verify_req.signature,
        &verify_req.kid,
        services,
    );

    let response = match verification_result {
        Ok(true) => VerifySignatureResponse {
            verified: true,
            kid: verify_req.kid,
            message: "Signature verified successfully".into(),
            error: None,
        },
        Ok(false) => VerifySignatureResponse {
            verified: false,
            kid: verify_req.kid,
            message: "Signature verification failed".into(),
            error: Some("Invalid signature".into()),
        },
        Err(e) => {
            log::warn!("signature verification failed: {e}");
            VerifySignatureResponse {
                verified: false,
                kid: verify_req.kid,
                message: "Verification error".into(),
                error: Some("internal verification error".into()),
            }
        }
    };

    let response_json = serde_json::to_string(&response).map_err(|e| {
        Report::new(TrustedServerError::Configuration {
            message: format!("failed to serialize response: {}", e),
        })
    })?;

    Ok(json_response(StatusCode::OK, response_json))
}

/// JSON request body for the key-rotation endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct RotateKeyRequest {
    /// Optional explicit key identifier for the new signing key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
}

/// JSON response body for the key-rotation endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct RotateKeyResponse {
    /// Whether the rotation operation succeeded.
    pub success: bool,
    /// Human-readable summary of the rotation result.
    pub message: String,
    /// Newly generated or supplied key identifier.
    pub new_kid: String,
    /// Previously active key identifier, if one existed.
    pub previous_kid: Option<String>,
    /// Active key identifiers after the rotation completes.
    pub active_kids: Vec<String>,
    /// Public JWK associated with the newly active key.
    pub jwk: serde_json::Value,
    /// Error detail when rotation fails.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct SigningStoreIds<'a> {
    config_store_id: &'a str,
    secret_store_id: &'a str,
}

const MAX_KID_LENGTH: usize = 128;

fn signing_store_ids(
    settings: &Settings,
) -> Result<SigningStoreIds<'_>, Report<TrustedServerError>> {
    settings
        .request_signing
        .as_ref()
        .map(|setting| SigningStoreIds {
            config_store_id: setting.config_store_id.as_str(),
            secret_store_id: setting.secret_store_id.as_str(),
        })
        .ok_or_else(|| {
            TrustedServerError::Configuration {
                message: "missing signing storage configuration".to_string(),
            }
            .into()
        })
}

/// Validates the structural constraints every kid must satisfy regardless of
/// operation: non-empty, length-bounded, and limited to a safe charset so a kid
/// cannot smuggle a CSV separator or other control characters into storage.
pub(super) fn validate_kid_format(kid: &str) -> Result<(), Report<TrustedServerError>> {
    if matches!(kid, "active-kids" | "current-kid" | "." | "..") {
        return Err(Report::new(TrustedServerError::BadRequest {
            message: "kid is reserved".to_owned(),
        }));
    }

    if kid.is_empty() || kid.len() > MAX_KID_LENGTH {
        return Err(Report::new(TrustedServerError::BadRequest {
            message: format!("kid must be 1..={MAX_KID_LENGTH} characters"),
        }));
    }

    if !kid
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(Report::new(TrustedServerError::BadRequest {
            message: "kid must contain only ASCII alphanumerics, '-', '_', '.', ':'".into(),
        }));
    }

    Ok(())
}

/// Validates a kid for creation/rotation.
///
/// Enforces the **portable-KID contract**: a kid created through any adapter must
/// be storable by every platform's key-name encoder, so create/rotate validates
/// against the strictest common denominator. Concretely the kid must start with a
/// lowercase ASCII letter, on top of the structural [`validate_kid_format`]
/// charset checks.
///
/// That floor is currently set by the Fermyon Spin variable encoder
/// (`spin_variable_name` in the Spin adapter's `platform.rs`), which requires a
/// lowercase ASCII leading character: it would otherwise alias digit-leading keys
/// (`1foo` and `n1foo` both map to `v_n1foo`) or reject uppercase/punctuation
/// leading keys (`KidA`, `_kid`, `-kid`, `.kid`, `:kid`) at storage time.
/// Enforcing the floor here turns those into a client-correctable 400 on every
/// adapter instead of a runtime 5xx on Spin. [`kid_is_creatable`] exposes this
/// predicate so adapter crates can pin the contract with a test — core must never
/// accept a kid its encoder rejects. System-generated KIDs (`ts-YYYY-MM-DD`)
/// start with `t` and are unaffected.
///
/// Deactivation/deletion deliberately uses the looser [`validate_kid_format`] so
/// legacy KIDs created under earlier validation rules remain removable.
pub(super) fn validate_kid(kid: &str) -> Result<(), Report<TrustedServerError>> {
    validate_kid_format(kid)?;

    if !kid.starts_with(|c: char| c.is_ascii_lowercase()) {
        return Err(Report::new(TrustedServerError::BadRequest {
            message: "kid must start with a lowercase ASCII letter".into(),
        }));
    }

    Ok(())
}

/// Returns whether `kid` satisfies the create/rotate portable-KID contract
/// enforced by [`validate_kid`].
///
/// Exposed so platform adapter crates can assert their key-name encoder accepts
/// every kid this validation admits, pinning the cross-adapter contract against
/// silent drift between this validation floor and an adapter's storage encoder.
#[must_use]
pub fn kid_is_creatable(kid: &str) -> bool {
    validate_kid(kid).is_ok()
}

/// Rotates the current active kid by generating and saving a new one.
///
/// # Response contract
///
/// Returns `200 OK` with `success: true` on success, `400 Bad Request` for an
/// invalid operator-supplied `kid`, or `500 Internal Server Error` when rotation
/// fails. Failure responses include `success: false` and a populated `error`
/// field. Unlike [`handle_verify_signature`], the error field contains internal
/// detail — this is intentional because this endpoint is auth-gated and
/// operator-facing only.
///
/// # Errors
///
/// Returns an error if the request signing settings are missing, the request body
/// cannot be read within 4096 bytes (see [`read_request_body`]), or JSON parsing fails.
pub async fn handle_rotate_key(
    settings: &Settings,
    services: &RuntimeServices,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let SigningStoreIds {
        config_store_id,
        secret_store_id,
    } = signing_store_ids(settings)?;

    let (parts, body) = req.into_parts();
    let body = read_request_body(&parts.headers, body, ADMIN_MAX_BODY_BYTES).await?;
    let rotate_req: RotateKeyRequest = if body.is_empty() {
        RotateKeyRequest { kid: None }
    } else {
        serde_json::from_slice(&body).change_context(TrustedServerError::Configuration {
            message: "invalid JSON request body".into(),
        })?
    };

    let manager = KeyRotationManager::new(config_store_id, secret_store_id);
    match manager.rotate_key(services, rotate_req.kid).await {
        Ok(result) => {
            let jwk_value = serde_json::to_value(&result.jwk).map_err(|e| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("failed to serialize JWK: {}", e),
                })
            })?;

            let response = RotateKeyResponse {
                success: true,
                message: "Key rotated successfully".to_string(),
                new_kid: result.new_kid,
                previous_kid: result.previous_kid,
                active_kids: result.active_kids,
                jwk: jwk_value,
                error: None,
            };

            let response_json = serde_json::to_string(&response).map_err(|e| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("failed to serialize response: {}", e),
                })
            })?;

            Ok(json_response(StatusCode::OK, response_json))
        }
        Err(e) => {
            log_key_operation_failure("Key rotation", &e);
            let status = e.current_context().status_code();
            let response = RotateKeyResponse {
                success: false,
                message: "Key rotation failed".to_string(),
                new_kid: String::new(),
                previous_kid: None,
                active_kids: vec![],
                jwk: serde_json::json!({}),
                error: Some(format!("{}", e)),
            };

            let response_json = serde_json::to_string(&response).map_err(|e| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("failed to serialize response: {}", e),
                })
            })?;

            Ok(json_response(status, response_json))
        }
    }
}

/// JSON request body for the key-deactivation endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct DeactivateKeyRequest {
    /// Key identifier to deactivate or delete.
    pub kid: String,
    /// Whether the key should be deleted from storage after deactivation.
    #[serde(default)]
    pub delete: bool,
}

/// JSON response body for the key-deactivation endpoint.
#[derive(Debug, Deserialize, Serialize)]
pub struct DeactivateKeyResponse {
    /// Whether the deactivation or deletion succeeded.
    pub success: bool,
    /// Human-readable summary of the operation result.
    pub message: String,
    /// Key identifier that was deactivated or deleted.
    pub deactivated_kid: String,
    /// Whether the key was deleted from storage.
    pub deleted: bool,
    /// Active key identifiers remaining after the operation.
    pub remaining_active_kids: Vec<String>,
    /// Error detail when the operation fails.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Deactivates or deletes an active signing key.
///
/// # Response contract
///
/// Returns `200 OK` with `success: true` on success, `400 Bad Request` for an
/// invalid operator-supplied `kid`, or `500 Internal Server Error` when
/// deactivation fails. Failure responses include `success: false` and a populated
/// `error` field. Like [`handle_rotate_key`] and unlike
/// [`handle_verify_signature`], the error field contains internal detail — this
/// is intentional because this endpoint is auth-gated and operator-facing only.
///
/// # Errors
///
/// Returns an error if the request signing settings are missing, the request body
/// cannot be read within 4096 bytes (see [`read_request_body`]), or JSON parsing fails.
pub async fn handle_deactivate_key(
    settings: &Settings,
    services: &RuntimeServices,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let SigningStoreIds {
        config_store_id,
        secret_store_id,
    } = signing_store_ids(settings)?;

    let (parts, body) = req.into_parts();
    let body = read_request_body(&parts.headers, body, ADMIN_MAX_BODY_BYTES).await?;
    let deactivate_req: DeactivateKeyRequest =
        serde_json::from_slice(&body).change_context(TrustedServerError::Configuration {
            message: "invalid JSON request body".into(),
        })?;

    let manager = KeyRotationManager::new(config_store_id, secret_store_id);

    match manager
        .retire_key(services, &deactivate_req.kid, deactivate_req.delete)
        .await
    {
        Ok(remaining_keys) => {
            let response = DeactivateKeyResponse {
                success: true,
                message: if deactivate_req.delete {
                    "Key deleted successfully".to_string()
                } else {
                    "Key deactivated successfully".to_string()
                },
                deactivated_kid: deactivate_req.kid,
                deleted: deactivate_req.delete,
                remaining_active_kids: remaining_keys,
                error: None,
            };

            let response_json = serde_json::to_string(&response).map_err(|e| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("failed to serialize response: {}", e),
                })
            })?;

            Ok(json_response(StatusCode::OK, response_json))
        }
        Err(e) => {
            log_key_operation_failure(
                if deactivate_req.delete {
                    "Key deletion"
                } else {
                    "Key deactivation"
                },
                &e,
            );
            let status = e.current_context().status_code();
            let response = DeactivateKeyResponse {
                success: false,
                message: if deactivate_req.delete {
                    "Key deletion failed".to_string()
                } else {
                    "Key deactivation failed".to_string()
                },
                deactivated_kid: deactivate_req.kid.clone(),
                deleted: false,
                remaining_active_kids: vec![],
                error: Some(format!("{}", e)),
            };

            let response_json = serde_json::to_string(&response).map_err(|e| {
                Report::new(TrustedServerError::Configuration {
                    message: format!("failed to serialize response: {}", e),
                })
            })?;

            Ok(json_response(status, response_json))
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use edgezero_core::body::Body as EdgeBody;
    use error_stack::Report;
    use http::{Method, Request as HttpRequest, StatusCode, header};

    use crate::error::IntoHttpResponse;
    use crate::platform::{
        PlatformConfigStore, PlatformError, StoreId, StoreName,
        test_support::{build_request_signing_services, build_services_with_config, noop_services},
    };

    use super::*;
    use crate::test_support::body_read::body_read_failure_cases;
    use crate::test_support::logging::LogCapture;

    fn build_request(method: Method, uri: &str, body: Option<&str>) -> HttpRequest<EdgeBody> {
        let body = match body {
            Some(body) => EdgeBody::from(body.as_bytes().to_vec()),
            None => EdgeBody::empty(),
        };

        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .body(body)
            .expect("should build request")
    }

    /// Builds a request whose `body` arrives as a stream of two chunks.
    fn build_streaming_request(method: Method, uri: &str, body: &[u8]) -> HttpRequest<EdgeBody> {
        let (head, tail) = body.split_at(body.len() / 2);
        let stream =
            futures::stream::iter([Bytes::copy_from_slice(head), Bytes::copy_from_slice(tail)]);
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .body(EdgeBody::stream(stream))
            .expect("should build streaming request")
    }

    fn response_body_string(response: http::Response<EdgeBody>) -> String {
        String::from_utf8(
            response
                .into_body()
                .into_bytes()
                .unwrap_or_default()
                .to_vec(),
        )
        .expect("should decode response body")
    }

    // Management writes succeed before the edge read snapshot refreshes.
    struct DelayedConfigStore;

    #[async_trait::async_trait(?Send)]
    impl PlatformConfigStore for DelayedConfigStore {
        fn get(&self, _: &StoreName, key: &str) -> Result<String, Report<PlatformError>> {
            match key {
                "active-kids" => Ok("old,current".to_owned()),
                "current-kid" => Ok("current".to_owned()),
                _ => Err(Report::new(PlatformError::ConfigEntryMissing)),
            }
        }

        async fn put(
            &self,
            _: &StoreId,
            key: &str,
            value: &str,
        ) -> Result<(), Report<PlatformError>> {
            assert_eq!(
                (key, value),
                ("active-kids", "current"),
                "should publish only the current key"
            );
            Ok(())
        }

        async fn delete(&self, _: &StoreId, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
    }

    #[tokio::test]
    async fn deactivation_reports_the_published_list_before_edge_reads_refresh() {
        let settings = crate::test_support::tests::create_test_settings();
        let services = build_services_with_config(DelayedConfigStore);
        let body = serde_json::json!({"kid":"old"}).to_string();
        let request = build_request(Method::POST, "/_ts/admin/keys/deactivate", Some(&body));
        let response = handle_deactivate_key(&settings, &services, request)
            .await
            .expect("should answer");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should accept retirement"
        );
        let reply: DeactivateKeyResponse =
            serde_json::from_str(&response_body_string(response)).expect("should decode response");
        assert_eq!(
            reply.remaining_active_kids,
            ["current"],
            "should report the accepted update"
        );
    }

    /// Config store stub that returns a minimal JWKS with one Ed25519 key.
    struct StubJwksConfigStore;

    #[async_trait::async_trait(?Send)]
    impl PlatformConfigStore for StubJwksConfigStore {
        fn get(&self, _store_name: &StoreName, key: &str) -> Result<String, Report<PlatformError>> {
            match key {
                "active-kids" => Ok("test-kid-1".to_string()),
                "test-kid-1" => Ok(
                    r#"{"kty":"OKP","crv":"Ed25519","x":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","kid":"test-kid-1","alg":"EdDSA"}"#
                        .to_string(),
                ),
                _ => Err(Report::new(PlatformError::ConfigStore)),
            }
        }

        async fn put(&self, _: &StoreId, _: &str, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }

        async fn delete(&self, _: &StoreId, _: &str) -> Result<(), Report<PlatformError>> {
            Err(Report::new(PlatformError::ConfigStore))
        }
    }

    #[tokio::test]
    async fn verification_distinguishes_valid_mismatched_and_malformed_requests() {
        let settings = crate::test_support::tests::create_test_settings();
        let services = build_request_signing_services();
        let signer = crate::request_signing::RequestSigner::from_services(&services)
            .expect("should create signer from services");
        let payload = "test message";
        for (label, signed_payload, expected) in [
            ("authentic", payload, true),
            ("mismatch", "different payload", false),
        ] {
            let body = serde_json::to_string(&VerifySignatureRequest {
                payload: payload.to_owned(),
                signature: signer
                    .sign(signed_payload.as_bytes())
                    .expect("should sign payload"),
                kid: signer.kid.clone(),
            })
            .expect("should serialize verification request");
            let request = build_request(
                Method::POST,
                "https://example.com/verify-signature",
                Some(&body),
            );
            let response = handle_verify_signature(&settings, &services, request)
                .await
                .expect("should answer verification request");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{label}: should answer 200"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/json"),
                "{label}: should answer with JSON"
            );
            let verified: VerifySignatureResponse =
                serde_json::from_str(&response_body_string(response))
                    .expect("should deserialize verification reply");
            assert_eq!(
                verified.verified, expected,
                "{label}: should return the expected decision"
            );
            assert_eq!(verified.kid, signer.kid, "{label}: should echo the key ID");
            assert_eq!(
                verified.error.is_none(),
                expected,
                "{label}: should report an error only for a mismatch"
            );
        }

        let request = build_request(
            Method::POST,
            "https://example.com/verify-signature",
            Some("not valid json"),
        );
        let result = handle_verify_signature(&settings, &services, request).await;
        assert!(
            result.is_err(),
            "malformed JSON: should fail before verifying a signature"
        );
    }

    #[tokio::test]
    async fn test_handle_verify_signature_hides_internal_error_details() {
        let settings = crate::test_support::tests::create_test_settings();

        let verify_req = VerifySignatureRequest {
            payload: "test message".to_string(),
            signature: "any-signature".to_string(),
            kid: "missing-kid".to_string(),
        };

        let body = serde_json::to_string(&verify_req).expect("should serialize verify request");
        let req = build_request(
            Method::POST,
            "https://test.com/verify-signature",
            Some(&body),
        );

        let services = noop_services();
        let resp = handle_verify_signature(&settings, &services, req)
            .await
            .expect("should return a verification response for internal errors");

        assert_eq!(resp.status(), StatusCode::OK, "should return 200 OK");

        let resp_body = response_body_string(resp);
        let verify_resp: VerifySignatureResponse =
            serde_json::from_str(&resp_body).expect("should deserialize verify response");

        assert!(
            !verify_resp.verified,
            "should mark internal verification errors as unverified"
        );
        assert_eq!(verify_resp.kid, "missing-kid");
        assert_eq!(verify_resp.message, "Verification error");
        assert_eq!(
            verify_resp.error.as_deref(),
            Some("internal verification error"),
            "should return a generic error to unauthenticated callers"
        );
        assert!(
            !resp_body.contains("failed"),
            "should not leak internal error details in the response body"
        );
    }

    #[tokio::test]
    async fn key_rotation_with_or_without_a_custom_kid_reports_store_failure() {
        let settings = crate::test_support::tests::create_test_settings();
        let body = serde_json::to_string(&RotateKeyRequest {
            kid: Some("test-custom-key".to_owned()),
        })
        .expect("should serialize rotate request");
        for (label, body) in [("generated kid", None), ("custom kid", Some(body.as_str()))] {
            let request =
                build_request(Method::POST, "https://example.com/admin/keys/rotate", body);
            let capture = LogCapture::start();
            let response = handle_rotate_key(&settings, &noop_services(), request)
                .await
                .expect("should answer even when stores are unavailable");
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label}: should report a store write failure"
            );
            let records = capture.take_all();
            assert!(
                matches!(
                    records.as_slice(),
                    [record] if record.level == log::Level::Error
                        && record.message.starts_with("Key rotation failed: ")
                ),
                "{label}: should log the failure once, at error"
            );
            let response: RotateKeyResponse = serde_json::from_str(&response_body_string(response))
                .expect("should deserialize rotate response");
            assert!(!response.success, "{label}: should not report success");
            assert!(
                response.error.is_some(),
                "{label}: should include failure details"
            );
        }
    }

    #[tokio::test]
    async fn key_management_rejects_invalid_json() {
        enum KeyEndpoint {
            Rotate,
            Deactivate,
        }

        let settings = crate::test_support::tests::create_test_settings();
        let services = noop_services();
        for (label, endpoint, uri) in [
            (
                "rotate",
                KeyEndpoint::Rotate,
                "https://example.com/admin/keys/rotate",
            ),
            (
                "deactivate",
                KeyEndpoint::Deactivate,
                "https://example.com/admin/keys/deactivate",
            ),
        ] {
            let request = build_request(Method::POST, uri, Some("invalid json"));
            let result = match endpoint {
                KeyEndpoint::Rotate => handle_rotate_key(&settings, &services, request).await,
                KeyEndpoint::Deactivate => {
                    handle_deactivate_key(&settings, &services, request).await
                }
            };
            assert!(result.is_err(), "{label}: should reject invalid JSON");
        }
    }

    #[tokio::test]
    async fn test_handle_rotate_key_rejects_invalid_kid() {
        let settings = crate::test_support::tests::create_test_settings();

        let req_body = RotateKeyRequest {
            kid: Some("bad,kid".to_string()),
        };

        let body_json = serde_json::to_string(&req_body).expect("should serialize rotate request");
        let req = build_request(
            Method::POST,
            "https://test.com/admin/keys/rotate",
            Some(&body_json),
        );
        let capture = LogCapture::start();

        let resp = handle_rotate_key(&settings, &noop_services(), req)
            .await
            .expect("should return a response for invalid kid");

        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "should reject malformed kid as a bad request"
        );
        let records = capture.take_all();
        assert!(
            matches!(
                records.as_slice(),
                [record] if record.level == log::Level::Warn
                    && record.message.starts_with("Key rotation failed: ")
            ),
            "should log the rejected rotation once, at warn"
        );

        let body = response_body_string(resp);
        let response: RotateKeyResponse =
            serde_json::from_str(&body).expect("should deserialize rotate response");

        assert!(
            !response.success,
            "should report failure when supplied kid is invalid"
        );
        assert!(
            response
                .error
                .as_deref()
                .is_some_and(|error| error.contains("kid must contain only")),
            "should explain the kid character restrictions"
        );
    }

    #[tokio::test]
    async fn key_deactivation_and_deletion_report_store_failure() {
        let settings = crate::test_support::tests::create_test_settings();
        for (label, delete, operation) in [
            ("deactivate", false, "Key deactivation failed: "),
            ("delete", true, "Key deletion failed: "),
        ] {
            // Send the documented wire body so a renamed `delete` field fails here.
            let body = serde_json::json!({ "kid": "test-old-key", "delete": delete }).to_string();
            let request = build_request(
                Method::POST,
                "https://example.com/admin/keys/deactivate",
                Some(&body),
            );
            let capture = LogCapture::start();
            let response = handle_deactivate_key(&settings, &noop_services(), request)
                .await
                .expect("should answer even when stores are unavailable");
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label}: should fail when active-kids cannot be read"
            );
            let records = capture.take_all();
            assert!(
                matches!(
                    records.as_slice(),
                    [record] if record.level == log::Level::Error
                        && record.message.starts_with(operation)
                ),
                "{label}: should log the failure once, at error"
            );
            let response: DeactivateKeyResponse =
                serde_json::from_str(&response_body_string(response))
                    .expect("should deserialize deactivate response");
            assert!(!response.success, "{label}: should not report success");
            assert!(!response.deleted, "{label}: should not report deletion");
            assert_eq!(
                response.deactivated_kid, "test-old-key",
                "{label}: should identify the requested key"
            );
            assert!(
                response.error.is_some(),
                "{label}: should include failure details"
            );
        }
    }

    #[tokio::test]
    async fn test_handle_deactivate_key_rejects_invalid_kid() {
        let settings = crate::test_support::tests::create_test_settings();

        let req_body = DeactivateKeyRequest {
            kid: "bad kid".to_string(),
            delete: false,
        };

        let body_json =
            serde_json::to_string(&req_body).expect("should serialize deactivate request");
        let req = build_request(
            Method::POST,
            "https://test.com/admin/keys/deactivate",
            Some(&body_json),
        );
        let capture = LogCapture::start();

        let resp = handle_deactivate_key(&settings, &noop_services(), req)
            .await
            .expect("should return a response for invalid kid");

        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "should reject malformed kid as a bad request"
        );
        let records = capture.take_all();
        assert!(
            matches!(
                records.as_slice(),
                [record] if record.level == log::Level::Warn
                    && record.message.starts_with("Key deactivation failed: ")
            ),
            "should log the rejected deactivation once, at warn"
        );

        let body = response_body_string(resp);
        let response: DeactivateKeyResponse =
            serde_json::from_str(&body).expect("should deserialize deactivate response");

        assert!(
            !response.success,
            "should report failure when supplied kid is invalid"
        );
        assert!(
            response
                .error
                .as_deref()
                .is_some_and(|error| error.contains("kid must contain only")),
            "should explain the kid character restrictions"
        );
    }

    #[tokio::test]
    async fn verify_signature_rejects_oversized_body() {
        let settings = crate::test_support::tests::create_test_settings();
        let oversized = "x".repeat(VERIFY_MAX_BODY_BYTES + 1);
        let req = build_request(
            Method::POST,
            "https://test.com/verify-signature",
            Some(&oversized),
        );
        let err = handle_verify_signature(&settings, &noop_services(), req)
            .await
            .expect_err("should reject oversized body");
        assert_eq!(
            err.current_context().status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "should return 413 for verify-signature body over limit"
        );
    }

    #[tokio::test]
    async fn verify_signature_reads_a_streamed_body() {
        let settings = crate::test_support::tests::create_test_settings();
        let services = build_request_signing_services();
        let signer = crate::request_signing::RequestSigner::from_services(&services)
            .expect("should create signer from services");
        let verify_req = VerifySignatureRequest {
            payload: "test message".to_string(),
            signature: signer.sign(b"test message").expect("should sign payload"),
            kid: signer.kid.clone(),
        };
        let body = serde_json::to_vec(&verify_req).expect("should serialize verify request");
        let req = build_streaming_request(
            Method::POST,
            "https://edge.example.com/verify-signature",
            &body,
        );

        let resp = handle_verify_signature(&settings, &services, req)
            .await
            .expect("should verify a streamed body");

        assert_eq!(resp.status(), StatusCode::OK);
        let verify_resp: VerifySignatureResponse =
            serde_json::from_str(&response_body_string(resp))
                .expect("should deserialize verify response");
        assert!(
            verify_resp.verified,
            "should verify the signature read from a streamed body"
        );
    }

    #[tokio::test]
    async fn verify_signature_body_read_failures_map_to_statuses() {
        let settings = crate::test_support::tests::create_test_settings();
        for case in body_read_failure_cases(VERIFY_MAX_BODY_BYTES) {
            let (req, expectation) = case.into_request(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("https://edge.example.com/verify-signature"),
            );

            let outcome = handle_verify_signature(&settings, &noop_services(), req).await;

            expectation.assert_outcome("verify-signature", &outcome);
        }
    }

    #[tokio::test]
    async fn rotate_key_rejects_oversized_body() {
        let settings = crate::test_support::tests::create_test_settings();
        let oversized = "x".repeat(ADMIN_MAX_BODY_BYTES + 1);
        let req = build_request(
            Method::POST,
            "https://test.com/admin/keys/rotate",
            Some(&oversized),
        );
        let err = handle_rotate_key(&settings, &noop_services(), req)
            .await
            .expect_err("should reject oversized body");
        assert_eq!(
            err.current_context().status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "should return 413 for rotate-key body over limit"
        );
    }

    #[tokio::test]
    async fn rotate_key_reads_a_streamed_body() {
        let settings = crate::test_support::tests::create_test_settings();
        let req = build_streaming_request(
            Method::POST,
            "https://edge.example.com/admin/keys/rotate",
            br#"{"kid":"bad,kid"}"#,
        );

        let resp = handle_rotate_key(&settings, &noop_services(), req)
            .await
            .expect("should return a response for the streamed kid");

        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "should validate the kid read from a streamed body"
        );
    }

    #[tokio::test]
    async fn rotate_key_body_read_failures_map_to_statuses() {
        let settings = crate::test_support::tests::create_test_settings();
        for case in body_read_failure_cases(ADMIN_MAX_BODY_BYTES) {
            let (req, expectation) = case.into_request(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("https://edge.example.com/admin/keys/rotate"),
            );

            let outcome = handle_rotate_key(&settings, &noop_services(), req).await;

            expectation.assert_outcome("rotate-key", &outcome);
        }
    }

    #[tokio::test]
    async fn deactivate_key_body_read_failures_map_to_statuses() {
        let settings = crate::test_support::tests::create_test_settings();
        for case in body_read_failure_cases(ADMIN_MAX_BODY_BYTES) {
            let (req, expectation) = case.into_request(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("https://edge.example.com/admin/keys/deactivate"),
            );

            let outcome = handle_deactivate_key(&settings, &noop_services(), req).await;

            expectation.assert_outcome("deactivate-key", &outcome);
        }
    }

    #[tokio::test]
    async fn deactivate_key_rejects_oversized_body() {
        let settings = crate::test_support::tests::create_test_settings();
        let oversized = "x".repeat(ADMIN_MAX_BODY_BYTES + 1);
        let req = build_request(
            Method::POST,
            "https://test.com/admin/keys/deactivate",
            Some(&oversized),
        );
        let err = handle_deactivate_key(&settings, &noop_services(), req)
            .await
            .expect_err("should reject oversized body");
        assert_eq!(
            err.current_context().status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "should return 413 for deactivate-key body over limit"
        );
    }

    #[test]
    fn kid_validation_preserves_legacy_removal_without_allowing_legacy_creation() {
        let overlong = "a".repeat(129);
        // Spin requires lowercase-leading variable names when writing new records.
        // Existing digit-, uppercase- and punctuation-leading keys can still be removed.
        for (kid, format, create) in [
            ("azAZ09-_.:", true, true),
            ("", false, false),
            (overlong.as_str(), false, false),
            ("kid-a,kid-b", false, false),
            ("2026-key", true, false),
            ("0abc", true, false),
            ("9xyz", true, false),
            ("1-key", true, false),
            ("KidA", true, false),
            ("_kid", true, false),
            ("-kid", true, false),
            (".kid", true, false),
            (":kid", true, false),
        ] {
            assert_eq!(
                validate_kid_format(kid).is_ok(),
                format,
                "{kid:?}: should check key ID syntax for removal"
            );
            assert_eq!(
                validate_kid(kid).is_ok(),
                create,
                "{kid:?}: should enforce creation and rotation rules"
            );
        }
    }

    #[tokio::test]
    async fn deactivate_allows_legacy_digit_leading_kid_past_validation() {
        // A digit-leading legacy kid must pass validation and reach storage
        // (which fails with the noop test stores -> 500) rather than being
        // rejected up front as a 400 bad request.
        let settings = crate::test_support::tests::create_test_settings();
        let req_body = DeactivateKeyRequest {
            kid: "1legacy-key".to_string(),
            delete: true,
        };
        let body_json =
            serde_json::to_string(&req_body).expect("should serialize deactivate request");
        let req = build_request(
            Method::POST,
            "https://test.com/admin/keys/deactivate",
            Some(&body_json),
        );

        let resp = handle_deactivate_key(&settings, &noop_services(), req)
            .await
            .expect("should return a response for a legacy digit-leading kid");

        assert_ne!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "legacy digit-leading kid must not be rejected as a bad request on deactivation"
        );
    }

    #[test]
    fn trusted_server_discovery_returns_jwks_document_or_propagates_store_errors() {
        let settings = crate::test_support::tests::create_test_settings();
        let request = || {
            build_request(
                Method::GET,
                "https://example.com/.well-known/trusted-server.json",
                None,
            )
        };

        let services = build_services_with_config(StubJwksConfigStore);
        let resp = handle_trusted_server_discovery(&settings, &services, request())
            .expect("should return discovery document when config store is populated");

        assert_eq!(resp.status(), StatusCode::OK, "should return 200 OK");

        let body = response_body_string(resp);
        let discovery: serde_json::Value =
            serde_json::from_str(&body).expect("should parse discovery document as JSON");

        assert_eq!(discovery["version"], "1.0", "should return version 1.0");

        let keys = discovery["jwks"]["keys"]
            .as_array()
            .expect("should have jwks.keys array");
        assert_eq!(keys.len(), 1, "should contain exactly one key");
        assert_eq!(
            keys[0]["kid"], "test-kid-1",
            "should include the active key ID"
        );
        assert_eq!(keys[0]["crv"], "Ed25519", "should be an Ed25519 key");

        // noop_services() config store always returns Err, so the discovery
        // handler propagates the error rather than absorbing it into a 500.
        let result = handle_trusted_server_discovery(&settings, &noop_services(), request());

        assert!(
            result.is_err(),
            "should propagate store errors when JWKS cannot be retrieved"
        );
    }
}
