//! Server-to-server batch sync endpoint (`POST /_ts/api/v1/batch-sync`).
//!
//! Partners send authenticated batch ID sync requests via Bearer token.
//! Each mapping associates an `ec_id` (`{64hex}.{6alnum}`)
//! with the partner's user ID. Mappings are individually validated, then valid
//! mappings are grouped by normalized EC ID before one call to the KV update
//! path per group.
//! Responses still report outcomes per original mapping index.
//!
//! Mapping timestamps are retained in the request schema for client
//! compatibility, but the EC identity graph no longer stores per-partner sync
//! timestamps. The last valid mapping in request order supplies each group's
//! UID; matching live UIDs are accepted without a write, and expired or
//! different UIDs replace the stored value regardless of timestamp.

use std::collections::HashMap;
use std::num::NonZeroU16;

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt};
use http::{Request, Response, StatusCode};
use serde::{Deserialize, Serialize};

use crate::consent_config::ConsentConfig;
use crate::error::TrustedServerError;
use crate::http_util::read_request_body;

use super::auth::authenticate_bearer;
use super::generation::{is_valid_ec_id, normalize_ec_id_for_kv};
use super::kv::{KvIdentityGraph, UpsertResult};
use super::log_id;
use super::rate_limiter::RateLimiter;
use super::registry::PartnerRegistry;

const REASON_INVALID_EC_ID: &str = "invalid_ec_id";
const REASON_INVALID_PARTNER_UID: &str = "invalid_partner_uid";
const REASON_INELIGIBLE: &str = "ineligible";
const REASON_KV_UNAVAILABLE: &str = "kv_unavailable";
const REASON_PROVIDER_OWNED: &str = "provider_owned";
const REASON_ROW_FULL: &str = "row_full";

/// Maximum number of mappings allowed in a single batch request.
const MAX_BATCH_SIZE: usize = 1000;

/// Maximum request body size accepted before mappings are parsed (2 MB).
const MAX_BODY_SIZE: usize = 2 * 1024 * 1024;

use super::kv_types::MAX_UID_LENGTH;

trait BatchSyncWriter {
    async fn upsert_partner_id_if_exists(
        &self,
        ec_id: &str,
        partner_id: &str,
        uid: &str,
        gating_tcf_vendor_ids: &[NonZeroU16],
        consent_config: &ConsentConfig,
    ) -> Result<UpsertResult, Report<TrustedServerError>>;
}

impl BatchSyncWriter for KvIdentityGraph {
    async fn upsert_partner_id_if_exists(
        &self,
        ec_id: &str,
        partner_id: &str,
        uid: &str,
        gating_tcf_vendor_ids: &[NonZeroU16],
        consent_config: &ConsentConfig,
    ) -> Result<UpsertResult, Report<TrustedServerError>> {
        KvIdentityGraph::upsert_partner_id_if_exists(
            self,
            ec_id,
            partner_id,
            uid,
            gating_tcf_vendor_ids,
            consent_config,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct BatchSyncRequest {
    mappings: Vec<SyncMapping>,
}

#[derive(Debug, Deserialize)]
struct SyncMapping {
    ec_id: String,
    partner_uid: String,
    // Retained for API compatibility. The EC KV body no longer stores
    // per-partner timestamps, so this does not order writes.
    #[allow(dead_code)]
    timestamp: u64,
}

#[derive(Debug, Serialize)]
struct BatchSyncResponse {
    accepted: usize,
    rejected: usize,
    errors: Vec<MappingError>,
}

#[derive(Debug, Serialize)]
struct MappingError {
    index: usize,
    reason: &'static str,
}

/// Valid mappings sharing one normalized EC ID.
///
/// `indexes` stays in request order, while the groups themselves stay ordered
/// by first valid occurrence. The lookup map used to locate this structure is
/// never used for processing order.
struct MappingGroup {
    ec_id: String,
    partner_uid: String,
    indexes: Vec<usize>,
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// Handles `POST /_ts/api/v1/batch-sync`.
///
/// A body over the 2 MB cap is answered with a 413 `body_too_large` response.
/// `consent_config` supplies the TCF age limit applied to the consent stored
/// with each EC row.
///
/// # Errors
///
/// Returns [`TrustedServerError`] on serialization or KV store failures, and
/// the [`read_request_body`] error when the body read times out or fails.
pub async fn handle_batch_sync(
    kv: &KvIdentityGraph,
    registry: &PartnerRegistry,
    rate_limiter: &dyn RateLimiter,
    consent_config: &ConsentConfig,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    handle_batch_sync_with_writer(kv, registry, rate_limiter, consent_config, req).await
}

/// Builds the local `501 Not Implemented` response for
/// `POST /_ts/api/v1/batch-sync` on a deployment without an EC record store.
///
/// Adapters return this instead of proxying the request, with its Bearer token
/// and mapping body, to the publisher origin.
///
/// # Panics
///
/// Panics if the response builder rejects the hardcoded status or headers,
/// which cannot happen.
#[must_use]
pub fn batch_sync_not_supported() -> Response<EdgeBody> {
    error_response(StatusCode::NOT_IMPLEMENTED, "ec_store_not_configured")
}

/// Builds the local `405 Method Not Allowed` response for a method other than
/// `POST` on `/_ts/api/v1/batch-sync`.
///
/// Adapters claim every method on the batch-sync path and answer the others
/// with this response, so no request on the path reaches the publisher origin.
///
/// # Panics
///
/// Panics if the response builder rejects the hardcoded status or headers,
/// which cannot happen.
#[must_use]
pub fn batch_sync_method_not_allowed() -> Response<EdgeBody> {
    let mut response = error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    response
        .headers_mut()
        .insert(http::header::ALLOW, http::HeaderValue::from_static("POST"));
    response
}

/// Answers a batch-sync request locally, without the EC record store.
///
/// `POST` returns [`batch_sync_not_supported`]; every other method returns
/// [`batch_sync_method_not_allowed`].
#[must_use]
pub fn answer_batch_sync_locally(req: &Request<EdgeBody>) -> Response<EdgeBody> {
    if req.method() == http::Method::POST {
        batch_sync_not_supported()
    } else {
        batch_sync_method_not_allowed()
    }
}

async fn handle_batch_sync_with_writer<W: BatchSyncWriter>(
    writer: &W,
    registry: &PartnerRegistry,
    rate_limiter: &dyn RateLimiter,
    consent_config: &ConsentConfig,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    // 1. Authenticate
    let Some(partner) = authenticate_bearer(registry, &req) else {
        return Ok(error_response(StatusCode::UNAUTHORIZED, "invalid_token"));
    };

    // 2. Rate limit (per-partner, per-minute via batch_rate_limit)
    let rate_key = format!("batch:{}", partner.source_domain);
    if rate_limiter.exceeded_per_minute(&rate_key, partner.batch_rate_limit)? {
        return Ok(error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_exceeded",
        ));
    }

    // 3. Parse body (with size limit to prevent OOM before validation)
    let (parts, body) = req.into_parts();
    let body_bytes = match read_request_body(&parts.headers, body, MAX_BODY_SIZE).await {
        Ok(bytes) => bytes,
        Err(report)
            if matches!(
                report.current_context(),
                TrustedServerError::RequestTooLarge { .. }
            ) =>
        {
            log::warn!("Rejecting batch sync request: {report:?}");
            return Ok(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
            ));
        }
        Err(report) => return Err(report),
    };
    let body: BatchSyncRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        Report::new(TrustedServerError::BadRequest {
            message: format!("Invalid request body: {e}"),
        })
    })?;

    if body.mappings.len() > MAX_BATCH_SIZE {
        return Ok(error_response(StatusCode::BAD_REQUEST, "batch_too_large"));
    }

    // 4. Process mappings with per-item validation and rejection reasons.
    // A mapping is refused while the row's stored consent withholds any
    // vendor that gates the partner's source.
    let gating_tcf_vendor_ids: Vec<NonZeroU16> = partner.gating_tcf_vendor_ids().collect();
    let (accepted, errors) = process_mappings_for_partner(
        writer,
        &partner.source_domain,
        registry.is_provider_owned(&partner.source_domain),
        &gating_tcf_vendor_ids,
        consent_config,
        &body.mappings,
    )
    .await;

    let rejected = errors.len();
    let status = if rejected > 0 {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::OK
    };

    let response_body = BatchSyncResponse {
        accepted,
        rejected,
        errors,
    };

    json_response(status, &response_body)
}

/// Processes mappings for one partner, rejecting all of them when an enabled
/// identity provider owns the partner's source (spec §8.5).
async fn process_mappings_for_partner<W: BatchSyncWriter>(
    writer: &W,
    partner_id: &str,
    provider_owned: bool,
    gating_tcf_vendor_ids: &[NonZeroU16],
    consent_config: &ConsentConfig,
    mappings: &[SyncMapping],
) -> (usize, Vec<MappingError>) {
    if !provider_owned {
        return process_mappings(
            writer,
            partner_id,
            gating_tcf_vendor_ids,
            consent_config,
            mappings,
        )
        .await;
    }
    log::info!(
        "Batch sync: rejecting {} mappings for provider-owned source '{partner_id}'",
        mappings.len()
    );
    let errors = (0..mappings.len())
        .map(|index| MappingError {
            index,
            reason: REASON_PROVIDER_OWNED,
        })
        .collect();
    (0, errors)
}

/// Validates all mappings, then processes each normalized EC ID once.
///
/// Successful and eligibility outcomes fan out to every valid input in a
/// group. On infrastructure failure, the failing group and all unprocessed
/// valid groups are rejected as unavailable; already validated invalid inputs
/// keep their specific errors. Errors are sorted by original input index.
/// A row whose stored consent withholds any of `gating_tcf_vendor_ids` is
/// reported as ineligible, like a missing or withdrawn row.
async fn process_mappings<W: BatchSyncWriter>(
    writer: &W,
    partner_id: &str,
    gating_tcf_vendor_ids: &[NonZeroU16],
    consent_config: &ConsentConfig,
    mappings: &[SyncMapping],
) -> (usize, Vec<MappingError>) {
    let mut errors = Vec::new();
    let mut groups: Vec<MappingGroup> = Vec::new();
    let mut group_indexes: HashMap<String, usize> = HashMap::new();

    // Validate all inputs before beginning KV work. The vector preserves group
    // order; the map only locates an existing group in constant time.
    for (index, mapping) in mappings.iter().enumerate() {
        let ec_id = normalize_ec_id_for_kv(&mapping.ec_id);
        if !is_valid_ec_id(&ec_id) {
            errors.push(MappingError {
                index,
                reason: REASON_INVALID_EC_ID,
            });
            continue;
        }

        if mapping.partner_uid.trim().is_empty() || mapping.partner_uid.len() > MAX_UID_LENGTH {
            errors.push(MappingError {
                index,
                reason: REASON_INVALID_PARTNER_UID,
            });
            continue;
        }

        if let Some(&group_index) = group_indexes.get(&ec_id) {
            let group = &mut groups[group_index];
            group.partner_uid.clone_from(&mapping.partner_uid);
            group.indexes.push(index);
        } else {
            group_indexes.insert(ec_id.clone(), groups.len());
            groups.push(MappingGroup {
                ec_id,
                partner_uid: mapping.partner_uid.clone(),
                indexes: vec![index],
            });
        }
    }

    let mut accepted = 0;
    for (group_index, group) in groups.iter().enumerate() {
        match writer
            .upsert_partner_id_if_exists(
                &group.ec_id,
                partner_id,
                &group.partner_uid,
                gating_tcf_vendor_ids,
                consent_config,
            )
            .await
        {
            Ok(UpsertResult::Written | UpsertResult::Unchanged) => {
                accepted += group.indexes.len();
            }
            Ok(UpsertResult::RowFull) => {
                errors.extend(group.indexes.iter().map(|&index| MappingError {
                    index,
                    reason: REASON_ROW_FULL,
                }));
            }
            Ok(
                UpsertResult::NotFound
                | UpsertResult::ConsentWithdrawn
                | UpsertResult::VendorConsentDenied,
            ) => {
                errors.extend(group.indexes.iter().map(|&index| MappingError {
                    index,
                    reason: REASON_INELIGIBLE,
                }));
            }
            Err(err) => {
                log::warn!(
                    "Batch sync KV write failed for group starting at index {} (ec_id '{}'): {err:?}",
                    group.indexes[0],
                    log_id(&group.ec_id),
                );
                for unavailable_group in &groups[group_index..] {
                    errors.extend(unavailable_group.indexes.iter().map(|&index| MappingError {
                        index,
                        reason: REASON_KV_UNAVAILABLE,
                    }));
                }
                break;
            }
        }
    }

    errors.sort_by_key(|error| error.index);
    debug_assert_eq!(
        accepted + errors.len(),
        mappings.len(),
        "should report exactly one outcome per submitted mapping"
    );
    (accepted, errors)
}

fn json_response<T: serde::Serialize>(
    status: StatusCode,
    body: &T,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    let body_str = serde_json::to_string(body).change_context(TrustedServerError::EdgeCookie {
        message: "Failed to serialize batch sync response".to_owned(),
    })?;
    Ok(Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(EdgeBody::from(body_str))
        .expect("should build json response"))
}

fn error_response(status: StatusCode, reason: &str) -> Response<EdgeBody> {
    let body = serde_json::json!({ "error": reason });
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(EdgeBody::from(body.to_string()))
        .expect("should build error response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use crate::error::TrustedServerError;
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;
    use crate::test_support::body_read::{body_read_failure_cases, streamed_over};
    use crate::test_support::logging::LogCapture;

    #[test]
    fn batch_sync_not_supported_returns_501() {
        let response = batch_sync_not_supported();

        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "should answer 501 without a record store"
        );
        assert_eq!(
            response_json(response),
            serde_json::json!({ "error": "ec_store_not_configured" }),
            "should name the missing record store"
        );
    }

    fn local_batch_sync_request(method: &str) -> Request<EdgeBody> {
        Request::builder()
            .method(method)
            .uri("https://edge.example.com/_ts/api/v1/batch-sync")
            .header("authorization", "Bearer fictional-partner-token-0123456789")
            .body(EdgeBody::from(r#"{"mappings":[]}"#))
            .expect("should build local batch-sync request")
    }

    #[test]
    fn answer_batch_sync_locally_dispatches_by_method() {
        let post = answer_batch_sync_locally(&local_batch_sync_request("POST"));

        assert_eq!(
            post.status(),
            StatusCode::NOT_IMPLEMENTED,
            "POST should answer 501 without a record store"
        );
        for method in ["GET", "HEAD", "OPTIONS", "PUT", "PATCH", "DELETE"] {
            let response = answer_batch_sync_locally(&local_batch_sync_request(method));
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} batch sync should answer 405"
            );
            assert_eq!(
                response
                    .headers()
                    .get(http::header::ALLOW)
                    .and_then(|v| v.to_str().ok()),
                Some("POST"),
                "{method} batch sync should advertise POST"
            );
        }
    }

    struct MockRateLimiter {
        should_exceed: bool,
    }

    impl RateLimiter for MockRateLimiter {
        fn exceeded(
            &self,
            _key: &str,
            _hourly_limit: u32,
        ) -> Result<bool, Report<TrustedServerError>> {
            Ok(self.should_exceed)
        }

        fn exceeded_per_minute(
            &self,
            _key: &str,
            _per_minute_limit: u32,
        ) -> Result<bool, Report<TrustedServerError>> {
            Ok(self.should_exceed)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct WriterCall {
        ec_id: String,
        partner_id: String,
        uid: String,
    }

    struct MockWriter {
        results: std::cell::RefCell<VecDeque<Result<UpsertResult, Report<TrustedServerError>>>>,
        calls: std::cell::RefCell<Vec<WriterCall>>,
        gates: std::cell::RefCell<Vec<Vec<NonZeroU16>>>,
    }

    impl MockWriter {
        fn new(results: Vec<Result<UpsertResult, Report<TrustedServerError>>>) -> Self {
            Self {
                results: std::cell::RefCell::new(results.into()),
                calls: std::cell::RefCell::new(Vec::new()),
                gates: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn gates(&self) -> Vec<Vec<NonZeroU16>> {
            self.gates.borrow().clone()
        }

        fn calls(&self) -> Vec<WriterCall> {
            self.calls.borrow().clone()
        }
    }

    impl BatchSyncWriter for MockWriter {
        async fn upsert_partner_id_if_exists(
            &self,
            ec_id: &str,
            partner_id: &str,
            uid: &str,
            gating_tcf_vendor_ids: &[NonZeroU16],
            _consent_config: &ConsentConfig,
        ) -> Result<UpsertResult, Report<TrustedServerError>> {
            self.calls.borrow_mut().push(WriterCall {
                ec_id: ec_id.to_owned(),
                partner_id: partner_id.to_owned(),
                uid: uid.to_owned(),
            });
            self.gates.borrow_mut().push(gating_tcf_vendor_ids.to_vec());
            self.results
                .borrow_mut()
                .pop_front()
                .expect("should provide mock result for each group")
        }
    }

    fn mapping(ec_id: &str, partner_uid: &str, timestamp: u64) -> SyncMapping {
        SyncMapping {
            ec_id: ec_id.to_owned(),
            partner_uid: partner_uid.to_owned(),
            timestamp,
        }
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

    fn authorized_batch_request(body: &str) -> Request<EdgeBody> {
        Request::builder()
            .method("POST")
            .uri("https://edge.example.com/_ts/api/v1/batch-sync")
            .header("authorization", "Bearer test-token-32-bytes-minimum-value")
            .body(EdgeBody::from(body.to_owned()))
            .expect("should build authorized batch request")
    }

    fn response_json(response: Response<EdgeBody>) -> serde_json::Value {
        let body = response
            .into_body()
            .into_bytes()
            .expect("should contain batch-sync response");
        serde_json::from_slice(&body).expect("should deserialize batch-sync response")
    }

    fn test_registry() -> PartnerRegistry {
        let partners = vec![make_test_partner(
            "ssp.example.com",
            "test-token-32-bytes-minimum-value",
        )];
        PartnerRegistry::from_config(&partners).expect("should build registry")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_enforces_advertised_and_actual_body_limits() {
        let registry = test_registry();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        for (case, length, body) in [
            ("advertised over cap", "2097153", EdgeBody::from("not-json")),
            (
                "malformed length and over-cap body",
                "not-a-number",
                EdgeBody::from("{".repeat(MAX_BODY_SIZE + 1)),
            ),
            (
                "stream beyond declared length and cap",
                "2",
                streamed_over(MAX_BODY_SIZE),
            ),
        ] {
            let writer = MockWriter::new(vec![]);
            let request = authorized_batch_builder()
                .header("content-length", length)
                .body(body)
                .expect("should build request");

            let response = handle_batch_sync_with_writer(
                &writer,
                &registry,
                &limiter,
                &ConsentConfig::default(),
                request,
            )
            .await
            .expect("should return oversized response");

            assert_eq!(
                response.status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "{case}: should reject request"
            );
            assert_eq!(
                response_json(response),
                serde_json::json!({ "error": "body_too_large" }),
                "{case}: should keep wire error"
            );
            assert!(
                writer.calls().is_empty(),
                "{case}: should not write mappings"
            );
        }
    }

    /// Returns an authorized batch-sync request builder with no body yet.
    fn authorized_batch_builder() -> http::request::Builder {
        Request::builder()
            .method("POST")
            .uri("https://edge.example.com/_ts/api/v1/batch-sync")
            .header("authorization", "Bearer test-token-32-bytes-minimum-value")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn batch_sync_body_read_failures_map_to_statuses() {
        let registry = test_registry();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };

        for case in body_read_failure_cases(MAX_BODY_SIZE) {
            let writer = MockWriter::new(vec![]);
            let (req, expectation) = case.into_request(authorized_batch_builder());

            let capture = LogCapture::start();
            let outcome = handle_batch_sync_with_writer(
                &writer,
                &registry,
                &limiter,
                &ConsentConfig::default(),
                req,
            )
            .await;

            expectation.assert_outcome("batch sync", &outcome);
            assert!(
                writer.calls().is_empty(),
                "should not write any mapping for the {} case",
                expectation.name()
            );
            if expectation.expected() == StatusCode::PAYLOAD_TOO_LARGE {
                let levels: Vec<log::Level> = capture
                    .take_all()
                    .iter()
                    .map(|record| record.level)
                    .collect();
                assert_eq!(
                    levels,
                    [log::Level::Warn],
                    "should log the {} case once, at warn",
                    expectation.name()
                );
                let response = outcome.expect("should answer an overflow with a response");
                assert_eq!(
                    response_json(response),
                    serde_json::json!({ "error": "body_too_large" }),
                    "should keep the body_too_large error body for the {} case",
                    expectation.name()
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_returns_multistatus_errors_per_mapping() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written)]);
        let mappings = vec![
            mapping("x", "u1", 1),
            mapping(&format!("{}.ABC123", "a".repeat(64)), "", 1),
            mapping(&format!("{}.ABC123", "a".repeat(64)), "u3", 1),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 1, "should count successful writes as accepted");
        assert_eq!(errors.len(), 2, "should reject invalid mappings only");
        assert_eq!(errors[0].index, 0);
        assert_eq!(errors[0].reason, REASON_INVALID_EC_ID);
        assert_eq!(errors[1].index, 1);
        assert_eq!(errors[1].reason, REASON_INVALID_PARTNER_UID);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_owned_source_rejects_every_mapping() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written), Ok(UpsertResult::Written)]);
        let mappings = vec![
            mapping(&format!("{}.ABC123", "a".repeat(64)), "u1", 1),
            mapping(&format!("{}.ABC123", "b".repeat(64)), "u2", 1),
        ];

        let (accepted, errors) = process_mappings_for_partner(
            &writer,
            "ids.example.com",
            true,
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 0, "should accept nothing");
        assert_eq!(errors.len(), 2, "should reject each mapping");
        assert!(
            errors
                .iter()
                .all(|error| error.reason == REASON_PROVIDER_OWNED),
            "should report provider_owned"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_reports_a_full_row_and_continues() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::RowFull), Ok(UpsertResult::Written)]);

        let mappings = vec![
            mapping(&format!("{}.ABC123", "a".repeat(64)), "u1", 1),
            mapping(&format!("{}.ABC123", "b".repeat(64)), "u2", 1),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 1, "should accept the mapping after the full row");
        assert_eq!(errors.len(), 1, "should report only the full row");
        assert_eq!(errors[0].index, 0, "should report the full row's index");
        assert_eq!(
            errors[0].reason, REASON_ROW_FULL,
            "should give a full row its own reason"
        );
        assert_eq!(writer.calls().len(), 2, "should continue past a full row");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_aborts_on_kv_unavailable() {
        let writer = MockWriter::new(vec![
            Ok(UpsertResult::Written),
            Err(Report::new(TrustedServerError::KvStore {
                store_name: "ec_store".to_owned(),
                message: "down".to_owned(),
            })),
        ]);

        let mappings = vec![
            mapping(&format!("{}.ABC123", "a".repeat(64)), "u1", 1),
            mapping(&format!("{}.ABC123", "b".repeat(64)), "u2", 1),
            mapping(&format!("{}.ABC123", "c".repeat(64)), "u3", 1),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 1, "should keep accepted count before failure");
        assert_eq!(
            errors.len(),
            2,
            "should mark current and remaining as unavailable"
        );
        assert_eq!(errors[0].index, 1);
        assert_eq!(errors[0].reason, REASON_KV_UNAVAILABLE);
        assert_eq!(errors[1].index, 2);
        assert_eq!(errors[1].reason, REASON_KV_UNAVAILABLE);
        assert_eq!(
            writer.calls().len(),
            2,
            "should stop after the failing group"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_rejects_missing_auth() {
        let kv = KvIdentityGraph::failing("test_store");
        let registry = PartnerRegistry::empty();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let req = Request::builder()
            .method("POST")
            .uri("https://edge.example.com/_ts/api/v1/batch-sync")
            .body(EdgeBody::empty())
            .expect("should build test request");

        let response = handle_batch_sync(&kv, &registry, &limiter, &ConsentConfig::default(), req)
            .await
            .expect("should return response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "should return 401 for missing auth"
        );
    }

    #[test]
    fn batch_sync_wire_format_requires_a_timestamp() {
        let complete = serde_json::json!({"mappings": [{
            "ec_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123",
            "partner_uid": "u1", "timestamp": 100,
        }]});
        let parsed: BatchSyncRequest =
            serde_json::from_value(complete).expect("should deserialize batch sync request");

        assert_eq!(parsed.mappings.len(), 1, "should decode one mapping");
        assert_eq!(
            parsed.mappings[0].ec_id,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123",
            "should preserve EC ID"
        );
        assert_eq!(
            parsed.mappings[0].partner_uid, "u1",
            "should preserve partner UID"
        );
        assert_eq!(
            parsed.mappings[0].timestamp, 100,
            "should preserve timestamp"
        );

        let missing = serde_json::json!({"mappings": [{
            "ec_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.ABC123",
            "partner_uid": "u2",
        }]});
        assert!(
            serde_json::from_value::<BatchSyncRequest>(missing).is_err(),
            "should reject mapping without required timestamp"
        );
    }

    #[test]
    fn batch_sync_response_serializes_correctly() {
        let response = BatchSyncResponse {
            accepted: 5,
            rejected: 1,
            errors: vec![MappingError {
                index: 3,
                reason: REASON_INELIGIBLE,
            }],
        };

        let json: serde_json::Value =
            serde_json::to_value(&response).expect("should serialize batch sync response");
        assert_eq!(json["accepted"], 5);
        assert_eq!(json["rejected"], 1);
        assert_eq!(json["errors"][0]["index"], 3);
        assert_eq!(json["errors"][0]["reason"], REASON_INELIGIBLE);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_collapses_missing_and_withdrawn_to_ineligible() {
        let writer = MockWriter::new(vec![
            Ok(UpsertResult::NotFound),
            Ok(UpsertResult::ConsentWithdrawn),
        ]);
        let missing_ec_id = format!("{}.ABC123", "a".repeat(64));
        let withdrawn_ec_id = format!("{}.ABC123", "b".repeat(64));
        let mappings = vec![
            mapping(&missing_ec_id, "uid-1", 100),
            mapping(&withdrawn_ec_id, "uid-2", 101),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 0, "should not accept ineligible mappings");
        assert_eq!(errors.len(), 2, "should report both errors");
        assert_eq!(errors[0].index, 0);
        assert_eq!(errors[0].reason, REASON_INELIGIBLE);
        assert_eq!(errors[1].index, 1);
        assert_eq!(errors[1].reason, REASON_INELIGIBLE);
        assert_eq!(writer.calls().len(), 2, "should exercise both outcomes");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn batch_sync_replaces_an_expired_matching_uid_but_keeps_a_live_match() {
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let source = "ids.example.com";
        let now = crate::ec::current_timestamp();
        for (expiry, should_write) in [(now - 1, true), (now + 3600, false)] {
            // Arrange: another live UID must not make the expired matching UID live.
            let mut partner = make_test_partner(source, "fictional-partner-token-0123456789");
            partner.pull_sync_url = Some("https://sync.example.com/pull".to_owned());
            let ec = crate::settings::Ec {
                partners: vec![partner],
                ..crate::settings::Ec::default()
            };
            let registry = PartnerRegistry::from_ec(&ec).expect("should build registry");
            let graph = KvIdentityGraph::in_memory("batch-expiry")
                .with_registry(std::sync::Arc::new(registry));
            let mut row = serde_json::to_value(crate::ec::kv_types::KvEntry::minimal(
                source,
                "matching-uid",
                now - 3600,
            ))
            .expect("should encode row");
            row["ids"][source]["eids"] = serde_json::json!([{"uids": [
                {
                    "id": "matching-uid", "atype": 1,
                    "owner": "pull-sync:ids.example.com", "exp": expiry
                },
                {
                    "id": "another-uid", "atype": 1,
                    "owner": "pull-sync:ids.example.com", "exp": now + 3600
                }
            ]}]);
            let row = serde_json::from_value(row).expect("should decode row");
            graph.create(&ec_id, &row).await.expect("should seed row");
            let (_, generation) = graph
                .get(&ec_id)
                .await
                .expect("should read")
                .expect("should have row");
            let mappings = [mapping(&ec_id, "matching-uid", now)];

            // Act
            let (accepted, errors) =
                process_mappings(&graph, source, &[], &ConsentConfig::default(), &mappings).await;
            let (stored, next_generation) = graph
                .get(&ec_id)
                .await
                .expect("should read")
                .expect("should have row");

            // Assert
            assert_eq!(accepted, 1, "should accept the mapping");
            assert!(errors.is_empty(), "should report no errors");
            assert_eq!(
                next_generation != generation,
                should_write,
                "should write only for the expired matching UID"
            );
            assert_eq!(
                stored.ids[source].uid, "matching-uid",
                "should retain the submitted value"
            );
            assert_eq!(
                stored.ids[source].is_provider_written(),
                !should_write,
                "should replace the expired value with a batch mapping"
            );
            assert_eq!(
                process_mappings(&graph, source, &[], &ConsentConfig::default(), &mappings)
                    .await
                    .0,
                1,
                "should accept the repeated mapping"
            );
            assert_eq!(
                graph
                    .get(&ec_id)
                    .await
                    .expect("should read")
                    .expect("should have row")
                    .1,
                next_generation,
                "should skip a repeat write"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_fans_out_success_and_ineligibility_to_group_members() {
        let a = format!("{}.ABC123", "a".repeat(64));
        let b = format!("{}.ABC123", "b".repeat(64));
        for (case, outcomes, mappings, expected_accepted, rejected_indices) in [
            (
                "unchanged",
                vec![Ok(UpsertResult::Unchanged)],
                vec![mapping(&a, "uid-1", 100), mapping(&a, "uid-1", 101)],
                2,
                vec![],
            ),
            (
                "missing and withdrawn groups",
                vec![
                    Ok(UpsertResult::NotFound),
                    Ok(UpsertResult::ConsentWithdrawn),
                ],
                vec![
                    mapping(&a, "a-1", 1),
                    mapping(&b, "b-1", 2),
                    mapping(&a, "a-2", 3),
                    mapping(&b, "b-2", 4),
                ],
                0,
                vec![0, 1, 2, 3],
            ),
        ] {
            let groups = outcomes.len();
            let writer = MockWriter::new(outcomes);

            let (accepted, errors) = process_mappings(
                &writer,
                "partner",
                &[],
                &ConsentConfig::default(),
                &mappings,
            )
            .await;

            assert_eq!(
                accepted, expected_accepted,
                "{case}: should count each accepted input"
            );
            assert_eq!(
                errors.iter().map(|error| error.index).collect::<Vec<_>>(),
                rejected_indices,
                "{case}: should report one error per rejected input in input order"
            );
            assert!(
                errors.iter().all(|error| error.reason == REASON_INELIGIBLE),
                "{case}: should report each rejection as ineligible"
            );
            assert_eq!(
                writer.calls().len(),
                groups,
                "{case}: should write once per group"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_does_not_order_by_timestamp() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written)]);
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mappings = vec![
            mapping(&ec_id, "uid-new", 200),
            mapping(&ec_id, "uid-old", 100),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(
            accepted, 2,
            "timestamps are compatibility fields and should not reject older mappings"
        );
        assert!(errors.is_empty(), "should accept valid mappings");
        assert_eq!(
            writer.calls(),
            vec![WriterCall {
                ec_id,
                partner_id: "partner".to_owned(),
                uid: "uid-old".to_owned(),
            }],
            "should persist the last valid UID with one writer call"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_groups_normalized_ids_in_first_occurrence_order() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written), Ok(UpsertResult::Unchanged)]);
        let ec_id_a = format!("{}.ABC123", "a".repeat(64));
        let ec_id_a_upper = format!("{}.ABC123", "A".repeat(64));
        let ec_id_b = format!("{}.ABC123", "b".repeat(64));
        let mappings = vec![
            mapping(&ec_id_a, "a-first", 1),
            mapping(&ec_id_b, "b-only", 2),
            mapping(&ec_id_a_upper, "a-last", 3),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 3, "should accept every valid group member");
        assert!(errors.is_empty(), "should report no errors");
        assert_eq!(
            writer.calls(),
            vec![
                WriterCall {
                    ec_id: ec_id_a,
                    partner_id: "partner".to_owned(),
                    uid: "a-last".to_owned(),
                },
                WriterCall {
                    ec_id: ec_id_b,
                    partner_id: "partner".to_owned(),
                    uid: "b-only".to_owned(),
                },
            ],
            "should make one ordered call per normalized EC ID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_bounds_writer_calls_at_max_batch_size() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written)]);
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mappings = (0..MAX_BATCH_SIZE)
            .map(|index| mapping(&ec_id, &format!("uid-{index}"), index as u64))
            .collect::<Vec<_>>();

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(
            accepted, MAX_BATCH_SIZE,
            "should accept every mapping in the repeated group"
        );
        assert!(errors.is_empty(), "should report no errors");
        assert_eq!(
            writer.calls(),
            vec![WriterCall {
                ec_id,
                partner_id: "partner".to_owned(),
                uid: format!("uid-{}", MAX_BATCH_SIZE - 1),
            }],
            "should call the writer once with the last UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_keeps_suffix_case_distinct() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written), Ok(UpsertResult::Written)]);
        let upper_suffix = format!("{}.ABC123", "a".repeat(64));
        let mixed_suffix = format!("{}.AbC123", "a".repeat(64));
        let mappings = vec![
            mapping(&upper_suffix, "upper", 1),
            mapping(&mixed_suffix, "mixed", 2),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 2, "should accept both distinct EC IDs");
        assert!(errors.is_empty(), "should report no errors");
        assert_eq!(
            writer.calls(),
            vec![
                WriterCall {
                    ec_id: upper_suffix,
                    partner_id: "partner".to_owned(),
                    uid: "upper".to_owned(),
                },
                WriterCall {
                    ec_id: mixed_suffix,
                    partner_id: "partner".to_owned(),
                    uid: "mixed".to_owned(),
                },
            ],
            "normalization must preserve suffix case"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_invalid_duplicate_does_not_replace_last_valid_uid() {
        let writer = MockWriter::new(vec![Ok(UpsertResult::Written)]);
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mappings = vec![
            mapping(&ec_id, "first", 1),
            mapping(&ec_id, "last", 2),
            mapping(&ec_id, "   ", 3),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(accepted, 2, "should accept valid group members");
        assert_eq!(errors.len(), 1, "should retain the invalid UID error");
        assert_eq!(errors[0].index, 2, "should retain original error index");
        assert_eq!(errors[0].reason, REASON_INVALID_PARTNER_UID);
        assert_eq!(
            writer.calls()[0].uid,
            "last",
            "invalid duplicates must not replace the final valid UID"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn process_mappings_aborts_by_group_and_preserves_sorted_accounting() {
        let writer = MockWriter::new(vec![
            Ok(UpsertResult::Written),
            Err(Report::new(TrustedServerError::KvStore {
                store_name: "ec_store".to_owned(),
                message: "down".to_owned(),
            })),
        ]);
        let ec_id_a = format!("{}.ABC123", "a".repeat(64));
        let ec_id_b = format!("{}.ABC123", "b".repeat(64));
        let ec_id_c = format!("{}.ABC123", "c".repeat(64));
        let mappings = vec![
            mapping("invalid", "bad-id", 1),
            mapping(&ec_id_a, "a-first", 2),
            mapping(&ec_id_b, "b-only", 3),
            mapping(&ec_id_a, "a-last", 4),
            mapping(&ec_id_c, "c-only", 5),
            mapping(&ec_id_c, "", 6),
        ];

        let (accepted, errors) = process_mappings(
            &writer,
            "partner",
            &[],
            &ConsentConfig::default(),
            &mappings,
        )
        .await;

        assert_eq!(
            accepted, 2,
            "successful groups should accept every member, including later duplicates"
        );
        assert_eq!(
            errors
                .iter()
                .map(|error| (error.index, error.reason))
                .collect::<Vec<_>>(),
            vec![
                (0, REASON_INVALID_EC_ID),
                (2, REASON_KV_UNAVAILABLE),
                (4, REASON_KV_UNAVAILABLE),
                (5, REASON_INVALID_PARTNER_UID),
            ],
            "should preserve validation errors and fan out failed/unprocessed groups in input order"
        );
        assert_eq!(
            accepted + errors.len(),
            mappings.len(),
            "should account for every input exactly once"
        );
        assert_eq!(
            writer.calls().len(),
            2,
            "should stop after the failing group"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_only_accepts_pull_sync_owned_sources() {
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let body =
            serde_json::json!({"mappings": [{"ec_id": ec_id,"partner_uid":"one","timestamp":1}]})
                .to_string();
        for (case, provider_owned, status, accepted) in [
            ("pull sync", false, StatusCode::OK, 1),
            ("configured provider", true, StatusCode::MULTI_STATUS, 0),
        ] {
            let mut registry = test_registry();
            if provider_owned {
                assert!(
                    registry.mark_provider_owned(
                        "ssp.example.com",
                        crate::ec::eid_types::ProviderId::new("example-provider"),
                        None
                    ),
                    "{case}: should mark configured provider ownership"
                );
            }
            let writer = MockWriter::new(vec![Ok(UpsertResult::Written)]);

            let response = handle_batch_sync_with_writer(
                &writer,
                &registry,
                &limiter,
                &ConsentConfig::default(),
                authorized_batch_request(&body),
            )
            .await
            .expect("should return batch result");

            assert_eq!(
                response.status(),
                status,
                "{case}: should reflect source eligibility"
            );
            let json = response_json(response);
            assert_eq!(
                json["accepted"], accepted,
                "{case}: should count accepted mappings"
            );
            if provider_owned {
                assert_eq!(
                    json["errors"][0]["reason"], REASON_PROVIDER_OWNED,
                    "{case}: should explain rejection"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_accounts_for_every_member_of_each_group() {
        let registry = test_registry();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let body = serde_json::json!({"mappings": [
            {"ec_id": ec_id, "partner_uid": "one", "timestamp": 1},
            {"ec_id": ec_id, "partner_uid": "two", "timestamp": 2}
        ]})
        .to_string();
        for (case, outcome, status, accepted) in [
            ("written group", UpsertResult::Written, StatusCode::OK, 2),
            (
                "ineligible group",
                UpsertResult::NotFound,
                StatusCode::MULTI_STATUS,
                0,
            ),
        ] {
            let writer = MockWriter::new(vec![Ok(outcome)]);

            let response = handle_batch_sync_with_writer(
                &writer,
                &registry,
                &limiter,
                &ConsentConfig::default(),
                authorized_batch_request(&body),
            )
            .await
            .expect("should return batch result");

            assert_eq!(
                response.status(),
                status,
                "{case}: should report group outcome"
            );
            let json = response_json(response);
            assert_eq!(
                json["accepted"], accepted,
                "{case}: should count accepted mappings"
            );
            assert_eq!(
                json["rejected"],
                2 - accepted,
                "{case}: should count rejected mappings"
            );
            if accepted == 0 {
                assert_eq!(
                    json["errors"],
                    serde_json::json!([
                        {"index": 0, "reason": REASON_INELIGIBLE},
                        {"index": 1, "reason": REASON_INELIGIBLE},
                    ]),
                    "{case}: should report each rejected member"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_answers_ineligible_while_the_partner_vendor_is_refused() {
        // Arrange: the partner's vendor 7 gates its writes. Both rows were
        // created with TCF Purposes 1 and 4; only one grants vendor 7.
        let mut partner = make_test_partner("ssp.example.com", "test-token-32-bytes-minimum-value");
        partner.tcf_vendor_id = NonZeroU16::new(7);
        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let kv = KvIdentityGraph::in_memory("test_store");
        let refused_id = format!("{}.ABC123", "a".repeat(64));
        let granted_id = format!("{}.ABC123", "b".repeat(64));
        for (ec_id, vendors) in [(&refused_id, vec![3]), (&granted_id, vec![3, 7])] {
            let mut entry = crate::ec::kv_types::KvEntry::tombstone(1000);
            entry.consent.ok = true;
            entry.consent.tcf = Some(crate::test_support::tests::encode_tc_string(
                &[1, 4],
                &vendors,
            ));
            kv.create(ec_id, &entry).await.expect("should create row");
        }
        let body = serde_json::json!({"mappings": [
            {"ec_id": refused_id, "partner_uid": "one", "timestamp": 1},
            {"ec_id": granted_id, "partner_uid": "two", "timestamp": 2},
        ]})
        .to_string();

        // Act
        let response = handle_batch_sync_with_writer(
            &kv,
            &registry,
            &limiter,
            &ConsentConfig::default(),
            authorized_batch_request(&body),
        )
        .await
        .expect("should return multi-status response");

        // Assert
        assert_eq!(
            response.status(),
            StatusCode::MULTI_STATUS,
            "should report the refused mapping"
        );
        let json = response_json(response);
        assert_eq!(json["accepted"], 1, "should accept the consented row");
        assert_eq!(
            json["errors"],
            serde_json::json!([{"index": 0, "reason": REASON_INELIGIBLE}]),
            "should answer the refused row as ineligible"
        );
        let (granted, _) = kv
            .get(&granted_id)
            .await
            .expect("should read granted row")
            .expect("should keep granted row");
        assert_eq!(
            granted.ids.get("ssp.example.com").map(|id| id.uid.as_str()),
            Some("two"),
            "should write the consented mapping"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_passes_every_gating_vendor_to_the_writer() {
        // Arrange: the partner sets vendor 7, and a disabled provider that
        // claims its source keeps vendor 42 in the gate without making the
        // source provider-owned.
        let mut partner = make_test_partner("ssp.example.com", "test-token-32-bytes-minimum-value");
        partner.tcf_vendor_id = NonZeroU16::new(7);
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        ec.partners = vec![partner];
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"retired\"\nkind = \"k\"\nenabled = false\nsources = [\"ssp.example.com\"]\ntcf_vendor_id = 42",
            )
            .expect("should parse the disabled provider"),
        ];
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let writer = MockWriter::new(vec![Ok(UpsertResult::VendorConsentDenied)]);
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let body = serde_json::json!({"mappings": [
            {"ec_id": ec_id, "partner_uid": "one", "timestamp": 1},
        ]})
        .to_string();

        let response = handle_batch_sync_with_writer(
            &writer,
            &registry,
            &limiter,
            &ConsentConfig::default(),
            authorized_batch_request(&body),
        )
        .await
        .expect("should return multi-status response");

        assert_eq!(
            writer.gates(),
            vec![vec![
                NonZeroU16::new(7).expect("should be nonzero"),
                NonZeroU16::new(42).expect("should be nonzero"),
            ]],
            "should gate the write on the partner's vendor and the disabled provider's"
        );
        assert_eq!(
            response_json(response)["errors"],
            serde_json::json!([{"index": 0, "reason": REASON_INELIGIBLE}]),
            "should map a vendor refusal to ineligible"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_reports_validation_errors_without_writer_calls() {
        let writer = MockWriter::new(vec![]);
        let registry = test_registry();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let valid_ec_id = format!("{}.ABC123", "a".repeat(64));
        let body = format!(
            r#"{{"mappings":[{{"ec_id":"invalid","partner_uid":"one","timestamp":1}},{{"ec_id":"{valid_ec_id}","partner_uid":"","timestamp":2}}]}}"#
        );

        let response = handle_batch_sync_with_writer(
            &writer,
            &registry,
            &limiter,
            &ConsentConfig::default(),
            authorized_batch_request(&body),
        )
        .await
        .expect("should return validation response");

        assert_eq!(response.status(), StatusCode::MULTI_STATUS);
        let response = response_json(response);
        assert_eq!(response["accepted"], 0);
        assert_eq!(response["rejected"], 2);
        assert_eq!(
            response["errors"],
            serde_json::json!([
                {"index": 0, "reason": REASON_INVALID_EC_ID},
                {"index": 1, "reason": REASON_INVALID_PARTNER_UID},
            ])
        );
        assert!(
            writer.calls().is_empty(),
            "invalid-only requests should not call the writer"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handle_batch_sync_reports_grouped_infrastructure_failure() {
        let writer = MockWriter::new(vec![
            Ok(UpsertResult::Written),
            Err(Report::new(TrustedServerError::KvStore {
                store_name: "ec_store".to_owned(),
                message: "down".to_owned(),
            })),
        ]);
        let registry = test_registry();
        let limiter = MockRateLimiter {
            should_exceed: false,
        };
        let ec_id_a = format!("{}.ABC123", "a".repeat(64));
        let ec_id_b = format!("{}.ABC123", "b".repeat(64));
        let ec_id_c = format!("{}.ABC123", "c".repeat(64));
        let body = format!(
            r#"{{"mappings":[{{"ec_id":"{ec_id_a}","partner_uid":"a-first","timestamp":1}},{{"ec_id":"{ec_id_b}","partner_uid":"b","timestamp":2}},{{"ec_id":"{ec_id_a}","partner_uid":"a-last","timestamp":3}},{{"ec_id":"{ec_id_c}","partner_uid":"c","timestamp":4}}]}}"#
        );

        let response = handle_batch_sync_with_writer(
            &writer,
            &registry,
            &limiter,
            &ConsentConfig::default(),
            authorized_batch_request(&body),
        )
        .await
        .expect("should return infrastructure failure response");

        assert_eq!(response.status(), StatusCode::MULTI_STATUS);
        let response = response_json(response);
        assert_eq!(response["accepted"], 2);
        assert_eq!(response["rejected"], 2);
        assert_eq!(
            response["errors"],
            serde_json::json!([
                {"index": 1, "reason": REASON_KV_UNAVAILABLE},
                {"index": 3, "reason": REASON_KV_UNAVAILABLE},
            ])
        );
        assert_eq!(
            writer.calls(),
            vec![
                WriterCall {
                    ec_id: ec_id_a,
                    partner_id: "ssp.example.com".to_owned(),
                    uid: "a-last".to_owned(),
                },
                WriterCall {
                    ec_id: ec_id_b,
                    partner_id: "ssp.example.com".to_owned(),
                    uid: "b".to_owned(),
                },
            ],
            "should stop after the failing group and accept A's later duplicate"
        );
    }
}
