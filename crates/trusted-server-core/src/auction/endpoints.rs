//! HTTP endpoint handlers for auction requests.

use std::collections::HashMap;

use edgezero_core::body::Body as EdgeBody;
use error_stack::{Report, ResultExt};
use http::{Request, Response, StatusCode, header};
use serde_json::Value as JsonValue;

use crate::auction::formats::AdRequest;
use crate::auction::orchestrator::OrchestrationResult;
use crate::consent::{
    allows_eid_persistence, consent_allows_server_side_auction, gate_eids_by_consent,
};
use crate::constants::COOKIE_TS_EIDS;
use crate::cookies::extract_cookie_value;
use crate::ec::EcContext;
use crate::ec::EcKvSnapshot;
use crate::ec::current_timestamp;
use crate::ec::eid_types::UnixSeconds;
use crate::ec::kv::KvIdentityGraph;
use crate::ec::kv_types::{MAX_STORED_UID_LENGTH, MAX_UID_LENGTH};
use crate::ec::page_load::KvWriteError;
use crate::ec::partner::normalize_partner_source_domain;
use crate::ec::prebid_eids::{collect_eid_updates, parse_prebid_eids_cookie};
use crate::ec::registry::PartnerRegistry;
use crate::ec::sharedid::{
    canonical_source, canonicalize_sharedid_eid, prebid_user_ids_opted_out, sharedid_opted_out,
    strip_opted_out_sharedid_eids,
};
use crate::error::TrustedServerError;
use crate::http_util::{endpoint_turned_off_response, read_request_body};
use crate::openrtb::{Eid, Uid};
use crate::platform::RuntimeServices;
use crate::settings::Settings;
use crate::trace::{
    TraceAuctionCarry, TraceAuctionSource, TraceAuctionTerminalReason, TraceAuctionTerminalStatus,
    TraceCaptureGate, TraceClientSlotRefs,
};

use super::AuctionOrchestrator;
use super::formats::{convert_to_openrtb_response_with_trace, convert_tsjs_to_auction_request};
use super::orchestrator::failed_dispatch_responses;
use super::telemetry::{
    AuctionObservationContext, AuctionSource, AuctionTerminalOutcome, build_auction_events,
    emit_auction_events_best_effort_lazy,
};
use super::types::{AuctionContext, AuctionRequest};

const MAX_CLIENT_EID_SOURCES: usize = 64;
const MAX_CLIENT_UIDS_PER_SOURCE: usize = 32;
const MAX_CLIENT_EID_SOURCE_BYTES: usize = 255;

/// Maximum accepted JSON body size for `/auction`. Picked to comfortably fit
/// the largest realistic Prebid-derived auction request (hundreds of ad units
/// with EID arrays) while preventing an authenticated client from consuming
/// arbitrary WASM linear memory.
const MAX_AUCTION_BODY_SIZE: usize = 256 * 1024;

/// Builds the `text/plain` 413 answered for an auction body over [`MAX_AUCTION_BODY_SIZE`].
///
/// # Errors
///
/// Returns [`TrustedServerError::Auction`] when the response cannot be built.
fn auction_body_too_large_response() -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    Response::builder()
        .status(StatusCode::PAYLOAD_TOO_LARGE)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(EdgeBody::from(format!(
            "Request body exceeds {MAX_AUCTION_BODY_SIZE} byte limit"
        )))
        .change_context(TrustedServerError::Auction {
            message: "Auction request body exceeded maximum size".to_string(),
        })
}

/// The identity record service and partner registry one `/auction` call uses.
///
/// The default has no record service and writes nothing.
#[derive(Clone, Copy, Default)]
pub struct AuctionIdentity<'a> {
    /// Record service that decides whether bidders receive the EC as `user.id`
    /// and supplies the record's stored EIDs, read for every client.
    pub graph: Option<&'a KvIdentityGraph>,
    /// Partner registry that resolves stored and client EIDs.
    pub registry: Option<&'a PartnerRegistry>,
    /// Whether explicit body EIDs may be written to the EC's record.
    ///
    /// Clients refused identity creation keep `graph` for `user.id` validation
    /// but never write.
    pub persist_body: bool,
}

/// Handle auction request from `POST /auction`.
///
/// Accepts a JSON body matching [`AdRequest`][`super::formats::AdRequest`].
/// The minimum valid request is:
///
/// ```json
/// {
///   "adUnits": [{
///     "code": "atf_sidebar_ad",
///     "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
///   }]
/// }
/// ```
///
/// ## Bidder params: inline vs. stored-request
///
/// Each ad unit's `bids` array is **optional**. When absent or empty the PBS
/// integration falls back to a stored-request keyed by the unit's `code`
/// field (`imp.ext.prebid.storedrequest = { id: "<code>" }`). A PBS stored
/// request must therefore exist for every slot code that omits inline params.
///
/// When `bids` is supplied, each entry's `bidder`/`params` pair is forwarded
/// directly as `imp.ext.prebid.bidder.<bidder>`.
///
/// APS `OpenRTB` demand is never forwarded through Prebid Server. An ad unit
/// whose only bidder is `aps` intentionally does not use PBS stored-request
/// fallback; configure a non-APS PBS bidder for stored-request demand instead.
///
/// ## Context passthrough (`config`)
///
/// The optional `config` object is filtered through
/// [`auction.allowed_context_keys`][`crate::settings::AuctionConfig::allowed_context_keys`].
/// Only keys listed there reach the auction providers (e.g. `"permutive_segments"`).
/// All other keys are silently dropped. Values must be either strings or arrays of
/// strings.
///
/// ## Client EIDs (`eids` and `forwardOnlyEids`)
///
/// Both lists pass the same identity-consent, opt-out and provider-policy
/// filters before they reach bidders as `user.eids`, after the EC record's
/// stored EIDs. Body `eids` may also fill missing partner UIDs in the record.
/// `forwardOnlyEids` are never stored, and a forward-only UID for a
/// provider-owned source the record already supplies is dropped.
///
/// ## Response
///
/// Returns an `OpenRTB 2.x` response. Creative HTML is inlined in each bid's
/// `adm` field after optional sanitization
/// ([`auction.sanitize_creatives`][`crate::auction_config_types::AuctionConfig::sanitize_creatives`]).
/// First-party asset rewriting
/// ([`auction.rewrite_creatives`][`crate::auction_config_types::AuctionConfig::rewrite_creatives`])
/// and click wrapping
/// ([`auction.rewrite_clicks`][`crate::auction_config_types::AuctionConfig::rewrite_clicks`])
/// are enabled by default. When either is on, a bidder `<base>` loses its
/// `href` (a `target` is kept) and creative TSJS is injected.
///
/// While the auction is off ([`AuctionOrchestrator::is_enabled`] is `false`,
/// which production sets from
/// [`auction.enabled`][`crate::auction_config_types::AuctionConfig::enabled`]),
/// it instead answers the turned-off `404` from
/// [`endpoint_turned_off_response`] before it checks the body size or reads the
/// body, and records no trace or telemetry.
///
/// ## Scroll, refresh, and SPA navigation
///
/// This endpoint is intended for **initial page render** and **programmatic
/// callers** (e.g. slim-Prebid, native apps, server-to-server integrations).
/// It is **not** the intended path for scroll or GPT refresh events.
///
/// **SPA navigation** is handled by `GET /_ts/page-bids`: the client-side SPA
/// hook (`installSpaAuctionHook`) intercepts `pushState`/`replaceState`/`popstate`
/// events and calls that endpoint to fetch fresh slots and bids for each new
/// route, then invokes `window.tsjs.adInit()` with the updated data.
///
/// **Scroll and GPT refresh** are owned by slim-Prebid in Phase 1: it runs
/// post-`window.load`, listens for GPT refresh events, and runs client-side
/// auctions independently of this endpoint.
///
/// A slot-template-aware refresh API (`POST /auction/refresh`) is deferred to a
/// future phase and not designed here.
///
/// # Errors
///
/// Returns an error if:
/// - The request body cannot be read (see [`read_request_body`]); a body over
///   256 KiB is answered with a `text/plain` 413 instead
/// - The request body cannot be parsed
/// - The auction request conversion fails (e.g., invalid ad units)
/// - The auction execution fails
/// - The response cannot be serialized
pub async fn handle_auction(
    settings: &Settings,
    orchestrator: &AuctionOrchestrator,
    identity: AuctionIdentity<'_>,
    ec_context: &mut EcContext,
    services: &RuntimeServices,
    req: Request<EdgeBody>,
) -> Result<Response<EdgeBody>, Report<TrustedServerError>> {
    if !orchestrator.is_enabled() {
        return Ok(endpoint_turned_off_response("/auction", "auction.enabled"));
    }

    let AuctionIdentity {
        graph: kv,
        registry,
        persist_body,
    } = identity;
    // The bounded read rejects a declared overflow before polling the body and
    // stops a streamed body at the first chunk past the cap, so a client that
    // omits or understates `Content-Length` is still held to it.
    let (parts, body) = req.into_parts();
    let body_bytes = match read_request_body(&parts.headers, body, MAX_AUCTION_BODY_SIZE).await {
        Ok(bytes) => bytes,
        Err(report)
            if matches!(
                report.current_context(),
                TrustedServerError::RequestTooLarge { .. }
            ) =>
        {
            log::warn!("Rejecting auction request: {report:?}");
            return auction_body_too_large_response();
        }
        Err(report) => return Err(report),
    };
    let body: AdRequest =
        serde_json::from_slice(&body_bytes).change_context(TrustedServerError::BadRequest {
            message: "Failed to parse auction request body".to_string(),
        })?;

    log::info!(
        "Auction request received for {} ad units",
        body.ad_units.len()
    );

    let mut http_req = Request::from_parts(parts, EdgeBody::empty());
    if http_req
        .extensions()
        .get::<TraceCaptureGate>()
        .is_some_and(TraceCaptureGate::base_active)
    {
        http_req
            .extensions_mut()
            .insert(TraceClientSlotRefs::from_raw(&body_bytes));
    }

    // Auctions consume an existing EC and never generate identity.
    // Explicit body EIDs can update its live row after the consent checks below.
    // Only forward the EC ID to auction partners when consent allows it.
    // Owned so the identity-graph snapshot can be stored back on `ec_context`
    // below without holding a borrow of it across the mutation.
    let ec_id = if ec_context.ec_allowed() {
        ec_context.ec_value().map(str::to_owned)
    } else {
        None
    };
    let consent_context = ec_context.consent().clone();

    // Identity ingestion runs before the consent gate below, so it does not
    // depend on whether bidders run. A turned-off auction has already answered.
    let body_snapshot = if persist_body {
        persist_auction_body(kv, registry, ec_context, &http_req, body.eids.as_ref()).await
    } else {
        None
    };

    // Server-side auction consent gate. The publisher-navigation and
    // `/_ts/page-bids` paths fail closed for GDPR/unknown jurisdictions that
    // lack effective TCF Purpose 1. `/auction` is the programmatic entry point
    // for the same server-side auction, so it must gate identically: returning
    // a no-bid response here prevents outbound PBS/APS calls and the forwarding
    // of request-derived signals (UA/IP/geo, and cookies under some Prebid
    // consent-forwarding modes) for traffic that must not run an auction.
    if !consent_allows_server_side_auction(&consent_context) {
        log::info!(
            "/auction: server-side auction consent gate denied; returning no-bid response without contacting providers"
        );
        // Build the request shape locally (no outbound calls, no geo lookup, no
        // EID resolution) so the no-bid OpenRTB response echoes the request id.
        let auction_request = convert_tsjs_to_auction_request(
            &body,
            settings,
            services,
            &http_req,
            consent_context,
            ec_id.as_deref(),
            None,
        )?;
        let trace = capture_api_trace(&mut http_req, &auction_request);
        if let Some(trace) = &trace {
            trace.finish(
                TraceAuctionTerminalStatus::Skipped,
                Some(TraceAuctionTerminalReason::PolicySkipped),
            );
        }
        let observation = AuctionObservationContext::from_auction_request(
            AuctionSource::AuctionApi,
            &auction_request,
            ec_context,
        );
        emit_auction_events_best_effort_lazy(services, || {
            build_auction_events(
                observation,
                AuctionTerminalOutcome::Skipped {
                    reason: "consent_denied",
                    elapsed_ms: 0,
                },
            )
        })
        .await;

        let empty_result = OrchestrationResult {
            provider_responses: Vec::new(),
            mediator_response: None,
            winning_bids: HashMap::new(),
            total_time_ms: 0,
            metadata: HashMap::new(),
        };
        return convert_to_openrtb_response_with_trace(
            &empty_result,
            settings,
            &auction_request,
            ec_context.ec_allowed(),
            trace.as_ref(),
        )
        .map(|conversion| retain_private_trace(conversion.response, trace));
    }

    // Parse client-provided EIDs from the current request body. When the
    // current request does not include them, fall back to the persisted
    // `ts-eids` cookie so later requests can still forward the browser's
    // full OpenRTB-style EID structure.
    //
    // Gate this on the same identity-consent condition as the EC ID
    // (`ec_id.is_some()`, which is already filtered by `ec_context.ec_allowed()`).
    // Otherwise a US/GPC or US-Privacy opt-out context — where EC identity use is
    // denied but a non-personalized auction may still run — could forward
    // persistent client EIDs from the body/cookie, since `gate_eids_by_consent`
    // only strips on TCF/GDPR signals. This matches the publisher and
    // `/_ts/page-bids` paths, which also resolve client EIDs only when
    // `ec_id.is_some()`.
    let client_eids = ec_id
        .is_some()
        .then(|| {
            resolve_client_auction_eids(
                body.eids.as_ref(),
                extract_cookie_value(&http_req, COOKIE_TS_EIDS).as_deref(),
            )
        })
        .flatten();
    // EIDs present only in this auction's first-party data, such as a Prebid
    // RTD provider's, pass the same identity-consent gate. They are never
    // stored: `persist_auction_body` above reads only `eids`.
    let forward_only_eids = ec_id
        .is_some()
        .then(|| parse_client_auction_eids(body.forward_only_eids.as_ref()))
        .flatten();
    // Read the EC's row whenever an EC store exists: it decides whether the
    // EC may go to bidders as `user.id` (see `bidder_ec_id`), and with a
    // partner registry it supplies the server-side EIDs.
    let auction_kv_snapshot = match body_snapshot {
        Some(snapshot) => snapshot,
        None => match (kv, ec_id.as_deref()) {
            (Some(graph), Some(ec_id)) => graph.load_snapshot(ec_id).await,
            _ => EcKvSnapshot::NotRead,
        },
    };
    if !matches!(auction_kv_snapshot, EcKvSnapshot::NotRead) {
        ec_context.set_kv_snapshot(auction_kv_snapshot.clone());
    }
    let eids = resolve_auction_eids(&auction_kv_snapshot, registry, ec_context);
    let bidder_ec_id = bidder_ec_id(ec_id.as_deref(), kv, &auction_kv_snapshot);

    // Look up geo for device info.
    let geo = services
        .geo()
        .lookup(services.client_info().client_ip)
        .unwrap_or_else(|e| {
            log::warn!("geo lookup failed: {e}");
            None
        });

    // Convert tsjs request format to auction request
    let mut auction_request = convert_tsjs_to_auction_request(
        &body,
        settings,
        services,
        &http_req,
        consent_context,
        bidder_ec_id,
        geo,
    )?;

    // Merge current-request client EIDs with KV-resolved EIDs, then apply
    // consent gating before attaching them to the auction request.
    let client_eids = filter_client_eids_by_provider_policy(
        client_eids,
        registry,
        &auction_kv_snapshot,
        ec_context,
    );
    let forward_only_eids = without_stored_provider_sources(
        filter_client_eids_by_provider_policy(
            forward_only_eids,
            registry,
            &auction_kv_snapshot,
            ec_context,
        ),
        eids.as_deref(),
        registry,
    );
    // Forward-only EIDs merge after the stored and client EIDs, so an
    // existing UID keeps its position and fields.
    let merged_eids = strip_opted_out_sharedid_eids(
        merge_auction_eids(forward_only_eids, merge_auction_eids(client_eids, eids)),
        sharedid_opted_out(&http_req),
    )
    .filter(|_| !prebid_user_ids_opted_out(&http_req));
    let had_eids = merged_eids.as_ref().is_some_and(|v| !v.is_empty());
    auction_request.user.eids =
        gate_eids_by_consent(merged_eids, auction_request.user.consent.as_ref());
    if had_eids && auction_request.user.eids.is_none() {
        log::warn!("Auction EIDs stripped by TCF consent gating");
    }

    let trace = capture_api_trace(&mut http_req, &auction_request);
    let _trace_cancellation = trace.as_ref().map(TraceAuctionCarry::cancellation_guard);

    // Create auction context
    let context = AuctionContext {
        settings,
        request: &http_req,
        timeout_ms: settings.auction.timeout_ms,
        provider_responses: None,
        services,
    };

    let observation = AuctionObservationContext::from_auction_request(
        AuctionSource::AuctionApi,
        &auction_request,
        ec_context,
    );

    // Run the auction
    let result = match orchestrator.run_auction(&auction_request, &context).await {
        Ok(result) => result,
        Err(err) => {
            let elapsed_ms = observation.elapsed_ms();
            emit_auction_events_best_effort_lazy(services, || {
                build_auction_events(
                    observation,
                    AuctionTerminalOutcome::ExecutionFailed {
                        request: Some(&auction_request),
                        provider_responses: failed_dispatch_responses(&err),
                        reason: "execution_failed",
                        elapsed_ms,
                    },
                )
            })
            .await;
            return Err(err.change_context(TrustedServerError::Auction {
                message: "Auction orchestration failed".to_string(),
            }));
        }
    };

    let conversion = match convert_to_openrtb_response_with_trace(
        &result,
        settings,
        &auction_request,
        ec_context.ec_allowed(),
        trace.as_ref(),
    ) {
        Ok(conversion) => conversion,
        Err(error) => {
            let elapsed_ms = observation.elapsed_ms();
            emit_auction_events_best_effort_lazy(services, || {
                build_auction_events(
                    observation,
                    AuctionTerminalOutcome::ExecutionFailed {
                        request: Some(&auction_request),
                        provider_responses: &result.provider_responses,
                        reason: "response_conversion_failed",
                        elapsed_ms,
                    },
                )
            })
            .await;
            return Err(error);
        }
    };

    emit_auction_events_best_effort_lazy(services, || {
        build_auction_events(
            observation,
            AuctionTerminalOutcome::Completed {
                request: &auction_request,
                result: &result,
                delivered_winner_slots: Some(&conversion.delivery.delivered_winner_slots),
            },
        )
    })
    .await;

    log::info!(
        "Auction completed: {} providers, {} delivered winning bids, {} dropped winners, {}ms total",
        result.provider_responses.len(),
        conversion.delivery.delivered_winner_slots.len(),
        conversion.delivery.dropped_winner_count,
        result.total_time_ms
    );

    Ok(retain_private_trace(conversion.response, trace))
}

fn capture_api_trace(
    request: &mut Request<EdgeBody>,
    auction: &AuctionRequest,
) -> Option<TraceAuctionCarry> {
    let active = request
        .extensions()
        .get::<TraceCaptureGate>()
        .is_some_and(TraceCaptureGate::base_active);
    let carry = TraceAuctionCarry::capture_if_enabled(
        active,
        TraceAuctionSource::AuctionApi,
        &auction.slots,
    )?;
    if let Some(refs) = request
        .extensions()
        .get::<TraceClientSlotRefs>()
        .and_then(TraceClientSlotRefs::accepted_refs)
    {
        carry.bind_client_refs(&refs);
    }
    request.extensions_mut().insert(carry.clone());
    Some(carry)
}

fn retain_private_trace(
    mut response: Response<EdgeBody>,
    trace: Option<TraceAuctionCarry>,
) -> Response<EdgeBody> {
    if let Some(trace) = trace {
        response.extensions_mut().insert(trace);
    }
    response
}

/// Persists explicit body EIDs before bidder dispatch.
///
/// [`handle_auction`] calls this only while the auction is on, since a
/// turned-off `/auction` answers before it reads the body. No body, denied
/// identity consent or no usable updates costs no record read.
async fn persist_auction_body(
    kv: Option<&KvIdentityGraph>,
    registry: Option<&PartnerRegistry>,
    context: &mut EcContext,
    request: &Request<EdgeBody>,
    raw: Option<&JsonValue>,
) -> Option<EcKvSnapshot> {
    if prebid_user_ids_opted_out(request)
        || !context.ec_allowed()
        || !allows_eid_persistence(context.consent())
    {
        return None;
    }
    let (Some(graph), Some(registry), Some(ec_id)) =
        (kv, registry, context.ec_value().map(str::to_owned))
    else {
        return None;
    };
    let body_eids = strip_opted_out_sharedid_eids(
        filter_client_eids_by_provider_policy(
            parse_client_auction_eids(raw),
            Some(registry),
            context.kv_snapshot(),
            context,
        ),
        sharedid_opted_out(request),
    );
    let updates = collect_eid_updates(
        None,
        None,
        body_eids.as_deref(),
        registry,
        context.consent(),
    )
    .storable;
    if updates.is_empty() {
        return None;
    }
    let mut snapshot = graph.load_snapshot(&ec_id).await;
    match graph
        .commit_auction_body(&ec_id, &snapshot, &updates, registry)
        .await
    {
        Ok(Some(entry)) => {
            snapshot = EcKvSnapshot::Present {
                ec_id,
                entry: Box::new(entry),
                // The provider returns no fresh generation after the CAS.
                generation: None,
            };
        }
        Ok(None) => {}
        Err(error) => {
            if matches!(error.current_context(), KvWriteError::Conflict) {
                // The failed generation check proves the disclosure snapshot is stale.
                snapshot = EcKvSnapshot::Failed { ec_id };
            }
            log::warn!("Auction body EID persistence failed: {error:?}");
        }
    }
    context.set_kv_snapshot(snapshot.clone());
    Some(snapshot)
}

/// Resolves partner EIDs from the KV identity graph for bidstream decoration.
///
/// Returns `None` when any prerequisite is missing (no KV store, no partner
/// store, no EC, consent denied). On KV or partner-resolution errors, logs a
/// warning and returns empty EIDs so the auction can proceed in degraded mode.
pub(crate) fn resolve_auction_eids(
    snapshot: &EcKvSnapshot,
    registry: Option<&PartnerRegistry>,
    ec_context: &EcContext,
) -> Option<Vec<Eid>> {
    if ec_context.partner_ids_opted_out() {
        return None;
    }
    let registry = registry?;

    if !ec_context.ec_allowed() {
        return None;
    }

    let ec_id = ec_context.ec_value()?;

    let Some(entry) = snapshot.entry_for(ec_id) else {
        return Some(Vec::new());
    };

    if !entry.consent.ok {
        return Some(Vec::new());
    }

    let now = UnixSeconds::new(current_timestamp());
    // A source a provider's cookies on this request opted out of is withheld
    // before the navigation's write clears it from the row.
    Some(
        entry
            .live_eids(registry, ec_context.consent(), now)
            .map(Eid::from)
            .filter(|eid| !ec_context.source_opted_out_in_cookies(&eid.source))
            .collect(),
    )
}

/// The EC ID bidders may receive as `user.id`.
///
/// With an EC store, only an EC whose consented row `snapshot` holds is sent,
/// the rule identity providers follow: a cookie EC with no row may never have
/// been issued, and orphan recovery replaces it on the navigation. Without an
/// EC store no EC has a row or is replaced, so `ec_id` passes unchanged.
/// [`super::types::UserInfo::for_auction`] then applies the EID consent rule.
pub(crate) fn bidder_ec_id<'ec>(
    ec_id: Option<&'ec str>,
    kv: Option<&KvIdentityGraph>,
    snapshot: &EcKvSnapshot,
) -> Option<&'ec str> {
    let ec_id = ec_id?;
    if kv.is_none() {
        return Some(ec_id);
    }
    snapshot
        .entry_for(ec_id)
        .is_some_and(|entry| entry.consent.ok)
        .then_some(ec_id)
}

pub(crate) fn resolve_client_auction_eids(
    raw: Option<&JsonValue>,
    cookie_value: Option<&str>,
) -> Option<Vec<Eid>> {
    parse_client_auction_eids(raw).or_else(|| parse_cookie_auction_eids(cookie_value))
}

fn parse_cookie_auction_eids(cookie_value: Option<&str>) -> Option<Vec<Eid>> {
    let cookie_value = cookie_value?;
    match parse_prebid_eids_cookie(cookie_value) {
        Ok(eids) if eids.is_empty() => None,
        Ok(eids) => Some(eids),
        Err(_) => {
            log::trace!("Auction EIDs: failed to parse ts-eids cookie; dropping");
            None
        }
    }
}

fn parse_client_auction_eids(raw: Option<&JsonValue>) -> Option<Vec<Eid>> {
    let Some(JsonValue::Array(entries)) = raw else {
        return None;
    };

    let mut eids = Vec::new();

    for entry in entries {
        if eids.len() >= MAX_CLIENT_EID_SOURCES {
            log::debug!(
                "Auction EIDs: reached max client EID source count ({MAX_CLIENT_EID_SOURCES})"
            );
            break;
        }
        let JsonValue::Object(entry) = entry else {
            log::debug!("Auction EIDs: dropping malformed client EID entry");
            continue;
        };

        let Some(source) = entry
            .get("source")
            .and_then(JsonValue::as_str)
            .filter(|source| !source.trim().is_empty())
            .filter(|source| source.len() <= MAX_CLIENT_EID_SOURCE_BYTES)
            .map(str::to_owned)
        else {
            continue;
        };

        let Some(JsonValue::Array(raw_uids)) = entry.get("uids") else {
            continue;
        };

        let uids: Vec<_> = raw_uids
            .iter()
            .filter_map(parse_client_auction_uid)
            .take(MAX_CLIENT_UIDS_PER_SOURCE)
            .collect();
        if uids.is_empty() {
            continue;
        }

        eids.push(Eid::new(source, uids));
    }

    if eids.is_empty() { None } else { Some(eids) }
}

fn parse_client_auction_uid(raw: &JsonValue) -> Option<Uid> {
    let JsonValue::Object(uid) = raw else {
        return None;
    };

    let id = uid
        .get("id")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.trim().is_empty())
        .filter(|id| id.len() <= MAX_UID_LENGTH)?
        .to_owned();

    let atype = uid
        .get("atype")
        .and_then(JsonValue::as_u64)
        .and_then(|atype| i32::try_from(atype).ok());

    let ext = match uid.get("ext") {
        Some(JsonValue::Object(_)) => uid.get("ext").cloned(),
        _ => None,
    };

    Some(Uid { id, atype, ext })
}

/// Filters client EIDs using provider consent, request cookies and matching-row policy.
///
/// A matching persisted row independently withholds sources while an enabled
/// owner has remembered an opt-out. Missing, failed, not-read or mismatched
/// snapshots do not establish remembered opt-outs. Request-cookie opt-outs,
/// vendor consent and GDPR exclusions remain effective independently of the row.
/// With no providers configured, unrelated and unregistered sources retain
/// their existing forwarding behavior.
pub(crate) fn filter_client_eids_by_provider_policy(
    client_eids: Option<Vec<Eid>>,
    registry: Option<&PartnerRegistry>,
    snapshot: &EcKvSnapshot,
    ec_context: &EcContext,
) -> Option<Vec<Eid>> {
    if ec_context.partner_ids_opted_out() {
        return None;
    }
    let Some(registry) = registry else {
        return client_eids;
    };
    let consent = ec_context.consent();
    let mut eids = client_eids?;
    let entry = ec_context.ec_value().and_then(|id| snapshot.entry_for(id));
    let now = UnixSeconds::new(current_timestamp());
    let denied = |source: &str| {
        entry.is_some_and(|entry| registry.source_owner_opted_out(source, entry, now))
            || ec_context.source_opted_out_in_cookies(source)
            || registry.get(source).is_some_and(|partner| {
                partner.withheld_by_consent(consent)
                    || ec_context.source_opted_out_in_cookies(&partner.source_domain)
            })
    };
    // A SharedID EID is sent as `pubcid.org`, so that source's gate applies
    // to it under either SharedID source.
    eids.retain(|eid| !denied(&eid.source) && !denied(canonical_source(&eid.source)));
    Some(eids)
}

/// Drops forward-only EIDs for provider-owned sources that `stored_eids`
/// already carries.
///
/// An enabled identity provider owns its source's value, so a stored UID wins
/// and the auction sends that source once. Other sources pass unchanged and
/// [`merge_auction_eids`] appends their UIDs after the stored and client ones.
fn without_stored_provider_sources(
    forward_only_eids: Option<Vec<Eid>>,
    stored_eids: Option<&[Eid]>,
    registry: Option<&PartnerRegistry>,
) -> Option<Vec<Eid>> {
    let (Some(registry), Some(stored_eids)) = (registry, stored_eids) else {
        return forward_only_eids;
    };
    let mut eids = forward_only_eids?;
    eids.retain(|eid| {
        if !registry.source_has_enabled_provider_owner(&eid.source) {
            return true;
        }
        let source = emitted_source(&eid.source);
        !stored_eids.iter().any(|stored| {
            !stored.uids.is_empty() && source.is_some() && emitted_source(&stored.source) == source
        })
    });
    Some(eids)
}

/// The normalized source an EID is sent under, with either `SharedID` source
/// as `pubcid.org`.
fn emitted_source(source: &str) -> Option<String> {
    let normalized = normalize_partner_source_domain(source).ok()?;
    Some(canonical_source(&normalized).to_owned())
}

pub(crate) fn merge_auction_eids(
    client_eids: Option<Vec<Eid>>,
    resolved_eids: Option<Vec<Eid>>,
) -> Option<Vec<Eid>> {
    let mut merged: Vec<Eid> = Vec::new();

    // Server-resolved entries come first so their fields win on duplicates.
    for mut eid in resolved_eids
        .into_iter()
        .flatten()
        .chain(client_eids.into_iter().flatten())
    {
        if eid.source.is_empty() {
            continue;
        }
        // Either SharedID source is sent as `pubcid.org` with atype 1, so the
        // same ID from the record, cookie and body merges into one EID.
        canonicalize_sharedid_eid(&mut eid);
        let Eid {
            source,
            inserter,
            matcher,
            mm,
            ext,
            uids,
        } = eid;
        let mut kept = Vec::with_capacity(uids.len());
        for uid in uids {
            // Stored provider UIDs may reach the stored limit; client UIDs
            // were already capped at `MAX_UID_LENGTH` when parsed.
            if uid.id.trim().is_empty() || uid.id.len() > MAX_STORED_UID_LENGTH {
                continue;
            }
            // A duplicate keeps the earlier UID's fields but fills its
            // missing `atype` and `ext` from the later one.
            let duplicate = merged
                .iter_mut()
                .filter(|existing| existing.source == source)
                .flat_map(|existing| existing.uids.iter_mut())
                .chain(kept.iter_mut())
                .find(|existing: &&mut Uid| existing.id == uid.id);
            match duplicate {
                Some(existing) => {
                    if existing.atype.is_none() {
                        existing.atype = uid.atype;
                    }
                    if existing.ext.is_none() {
                        existing.ext = uid.ext;
                    }
                }
                None => kept.push(uid),
            }
        }
        if kept.is_empty() {
            continue;
        }
        // Entries are distinct when any EID-level field differs, including
        // `ext` (compared by JSON value), so no entry's fields are lost.
        let same_entry = merged.iter_mut().find(|existing| {
            existing.source == source
                && existing.inserter == inserter
                && existing.matcher == matcher
                && existing.mm == mm
                && existing.ext == ext
        });
        match same_entry {
            Some(existing) => existing.uids.extend(kept),
            None => merged.push(Eid {
                source,
                inserter,
                matcher,
                mm,
                ext,
                uids: kept,
            }),
        }
    }

    (!merged.is_empty()).then_some(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auction::config::AuctionConfig;

    use crate::auction::plan::{
        BidderRouteConfig, NotificationConfig, ProviderConfig, RoutingMode,
    };
    use crate::auction::telemetry::{AuctionEventBatch, AuctionTelemetrySink};
    use crate::auction::test_support::{
        assert_launch_failure_telemetry, assert_no_user_eids, user_eids,
    };

    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::ConsentContext;
    use crate::error::http_error;

    use crate::ec::EidSyncSource;
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, UidValue};
    use crate::ec::finalize::{FinalizeRequest, ec_finalize_response};
    use crate::ec::kv_backend::test_support::ConditionalWriteCountingEcKv;
    use crate::ec::kv_types::{KvEid, KvEntry, KvPartnerId, KvUid};
    use crate::ec::page_load::NavigationPermit;
    use crate::ec::sharedid::SharedIdRequest;
    use crate::integrations::adserver_mock::{AdServerMockConfig, AdServerMockProvider};
    use crate::openrtb::Uid;
    use crate::platform::ClientInfo;
    use crate::platform::test_support::{
        NoopConfigStore, NoopGeo, NoopSecretStore, build_services_with_outbound_client,
        noop_services,
    };
    use crate::test_support::body_read::body_read_failure_cases;
    use crate::test_support::logging::{LogCapture, RecordCapture};
    use crate::test_support::scripted_client::{ScriptedHttpClient, ScriptedReply, TestClock};
    use crate::test_support::tests::{
        assert_endpoint_turned_off, assert_turned_off_log, crate_test_settings_str,
        create_test_settings, run_pre_dispatch_hook,
    };
    use crate::trace::TracePreDispatchHook;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use edgezero_core::error::{BadGatewayReason, EdgeError};
    use edgezero_core::{FastlyFailureCause, ProviderFailureDetail, ProviderFailurePhase};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecordingTelemetrySink {
        batches: Mutex<Vec<AuctionEventBatch>>,
    }

    #[async_trait::async_trait(?Send)]
    impl AuctionTelemetrySink for RecordingTelemetrySink {
        async fn emit_auction_events(
            &self,
            _services: &RuntimeServices,
            batch: AuctionEventBatch,
        ) -> Result<(), Report<TrustedServerError>> {
            self.batches
                .lock()
                .expect("should lock telemetry batches")
                .push(batch);
            Ok(())
        }
    }

    fn services_with_telemetry(sink: Arc<RecordingTelemetrySink>) -> RuntimeServices {
        let telemetry_sink: Arc<dyn AuctionTelemetrySink> = sink;
        RuntimeServices::builder()
            .config_store(Arc::new(NoopConfigStore))
            .secret_store(Arc::new(NoopSecretStore))
            .kv_store(Arc::new(edgezero_core::key_value_store::NoopKvStore))
            .outbound_client(ScriptedHttpClient::forbidding().http_client())
            .clock(TestClock::new().monotonic_clock())
            .geo(Arc::new(NoopGeo))
            .auction_telemetry_sink(telemetry_sink)
            .client_info(ClientInfo::default())
            .build()
    }

    fn vendor_denied_context() -> EcContext {
        EcContext::new_for_test(None, vendor_denied_consent())
    }

    fn vendor_denied_consent() -> ConsentContext {
        let mut purposes = vec![false; 24];
        purposes[0] = true;
        purposes[3] = true;
        ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            tcf: Some(crate::consent::types::TcfConsent {
                version: 2,
                cmp_id: 1,
                cmp_version: 1,
                consent_screen: 0,
                consent_language: "EN".to_owned(),
                vendor_list_version: 1,
                tcf_policy_version: 4,
                created_ds: 0,
                last_updated_ds: 0,
                purpose_consents: purposes,
                purpose_legitimate_interests: vec![false; 24],
                vendor_consents: Vec::new(),
                vendor_legitimate_interests: Vec::new(),
                special_feature_opt_ins: vec![false; 12],
            }),
            ..ConsentContext::default()
        }
    }

    fn client_eids_for(sources: &[&str]) -> Option<Vec<Eid>> {
        Some(
            sources
                .iter()
                .map(|source| {
                    Eid::new(
                        *source,
                        vec![Uid {
                            id: format!("uid-{source}"),
                            atype: Some(1),
                            ext: None,
                        }],
                    )
                })
                .collect(),
        )
    }

    fn partner_registry(sources: &[&str]) -> PartnerRegistry {
        let partners: Vec<crate::settings::EcPartner> = sources
            .iter()
            .map(|source| {
                serde_json::from_value(json!({
                    "name": source, "source_domain": source, "bidstream_enabled": true
                }))
                .expect("should build partner")
            })
            .collect();
        PartnerRegistry::from_config(&partners).expect("should build registry")
    }

    #[test]
    fn client_eids_of_a_vendor_denied_provider_source_are_dropped() {
        // Arrange
        let mut registry = partner_registry(&["ids.example.com", "other.example.com"]);
        assert!(
            registry.mark_provider_owned(
                "ids.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                std::num::NonZeroU16::new(42)
            ),
            "should mark the provider source"
        );
        let client = client_eids_for(&["ids.example.com", "other.example.com"]);

        // Act
        let kept = filter_client_eids_by_provider_policy(
            client,
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &vendor_denied_context(),
        )
        .expect("should keep the list");

        // Assert
        let sources: Vec<&str> = kept.iter().map(|eid| eid.source.as_str()).collect();
        assert_eq!(
            sources,
            vec!["other.example.com"],
            "should drop only the vendor-denied provider source"
        );
    }

    #[test]
    fn client_eids_of_a_gdpr_excluded_source_are_dropped_where_gdpr_applies() {
        // Arrange: the browser sends a UID2 EID; the visitor is under GDPR
        // with TCF Purposes 1 and 4 granted.
        let mut registry = partner_registry(&["uidapi.com", "ids.example.com"]);
        assert!(
            registry.exclude_where_gdpr_applies("uidapi.com"),
            "should mark the UID2 source"
        );
        let gdpr = crate::test_support::tests::consent_granting_vendors(vec![1]);

        // Act
        let under_gdpr = filter_client_eids_by_provider_policy(
            client_eids_for(&["uidapi.com", "ids.example.com"]),
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &EcContext::new_for_test(None, gdpr),
        )
        .expect("should keep the list");
        let elsewhere = filter_client_eids_by_provider_policy(
            client_eids_for(&["uidapi.com", "ids.example.com"]),
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &EcContext::new_for_test(None, ConsentContext::default()),
        )
        .expect("should keep the list");

        // Assert
        let sources =
            |eids: &[Eid]| -> Vec<String> { eids.iter().map(|eid| eid.source.clone()).collect() };
        assert_eq!(
            sources(&under_gdpr),
            vec!["ids.example.com"],
            "should not send the GDPR-excluded browser EID to bidders"
        );
        assert_eq!(
            sources(&elsewhere),
            vec!["uidapi.com", "ids.example.com"],
            "should keep the browser EID outside GDPR"
        );
    }

    #[test]
    fn legacy_sharedid_client_eid_follows_the_pubcid_vendor_gate() {
        let mut registry = partner_registry(&["pubcid.org", "ids.example.com"]);
        assert!(
            registry.mark_provider_owned(
                "pubcid.org",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                std::num::NonZeroU16::new(42)
            ),
            "should mark the SharedID source"
        );

        let kept = filter_client_eids_by_provider_policy(
            client_eids_for(&["sharedid.org", "ids.example.com"]),
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &vendor_denied_context(),
        )
        .expect("should keep the list");

        assert_eq!(
            kept.iter()
                .map(|eid| eid.source.as_str())
                .collect::<Vec<_>>(),
            vec!["ids.example.com"],
            "should drop a sharedid.org EID when the pubcid.org vendor is denied"
        );
    }

    #[test]
    fn client_eids_of_a_source_opted_out_in_provider_cookies_are_dropped() {
        // Arrange
        let mut registry = partner_registry(&["ids.example.com", "other.example.com"]);
        assert!(
            registry.mark_provider_owned(
                "ids.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                None
            ),
            "should mark the provider source"
        );
        let mut ec_context = EcContext::new_for_test(None, ConsentContext::default());
        ec_context.set_cookie_opted_out_sources(vec!["ids.example.com".to_owned()]);

        // Act
        let kept = filter_client_eids_by_provider_policy(
            client_eids_for(&["IDS.example.com", "other.example.com"]),
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &ec_context,
        )
        .expect("should keep the list");

        // Assert
        let sources: Vec<&str> = kept.iter().map(|eid| eid.source.as_str()).collect();
        assert_eq!(
            sources,
            vec!["other.example.com"],
            "should drop the browser EID of the opted-out source"
        );
    }

    #[test]
    fn client_opt_out_filter_uses_only_the_matching_snapshot() {
        // Arrange
        let mut ec = create_test_settings().ec;
        ec.partners = vec![counting_test_partner("ids.example.com")];
        ec.identity_providers = vec![
            toml::from_str(
                "id = \"example-provider\"\nkind = \"test\"\nsources = [\"ids.example.com\"]",
            )
            .expect("should parse provider"),
        ];
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        let mut entry = crate::ec::kv_types::KvEntry::tombstone(1);
        entry.consent.ok = true;
        entry.opt_outs.insert(
            crate::ec::eid_types::ProviderId::new("example-provider"),
            u64::MAX,
        );
        let context = make_ec_context(Jurisdiction::NonRegulated, Some("example-ec"));
        let snapshot = EcKvSnapshot::Present {
            ec_id: "another-ec".to_owned(),
            entry: Box::new(entry),
            generation: None,
        };

        // Act and assert
        for snapshot in [
            snapshot,
            EcKvSnapshot::NotRead,
            EcKvSnapshot::Missing {
                ec_id: "example-ec".to_owned(),
            },
            EcKvSnapshot::Failed {
                ec_id: "example-ec".to_owned(),
            },
        ] {
            let result = filter_client_eids_by_provider_policy(
                client_eids_for(&["ids.example.com"]),
                Some(&registry),
                &snapshot,
                &context,
            )
            .expect("should preserve list");
            assert_eq!(
                result.len(),
                1,
                "should not borrow an absent or another visitor's opt-out"
            );
        }
    }

    #[test]
    fn remembered_opt_out_covers_both_sharedid_aliases_and_normalized_inputs() {
        for owner_source in ["pubcid.org", "sharedid.org"] {
            for client_source in ["pubcid.org", "sharedid.org", "PUBCID.ORG.", "SHAREDID.ORG."] {
                let mut ec = create_test_settings().ec;
                ec.partners = vec![
                    counting_test_partner("pubcid.org"),
                    counting_test_partner("sharedid.org"),
                ];
                ec.identity_providers =
                    vec![toml::from_str(&format!(
                    "id = \"example-provider\"\nkind = \"test\"\nsources = [\"{owner_source}\"]"
                )).expect("should parse provider")];
                let registry = PartnerRegistry::from_ec_with_kinds(&ec, |_| true)
                    .expect("should build registry");
                let mut entry = crate::ec::kv_types::KvEntry::tombstone(1);
                entry.consent.ok = true;
                entry.opt_outs.insert(
                    crate::ec::eid_types::ProviderId::new("example-provider"),
                    u64::MAX,
                );
                let context = make_ec_context(Jurisdiction::NonRegulated, Some("example-ec"));
                let snapshot = EcKvSnapshot::Present {
                    ec_id: "example-ec".to_owned(),
                    entry: Box::new(entry),
                    generation: None,
                };
                let result = filter_client_eids_by_provider_policy(
                    client_eids_for(&[client_source, "other.example.com"]),
                    Some(&registry),
                    &snapshot,
                    &context,
                )
                .expect("should retain unrelated EID");
                assert_eq!(
                    result
                        .iter()
                        .map(|eid| eid.source.as_str())
                        .collect::<Vec<_>>(),
                    vec!["other.example.com"],
                    "should suppress either SharedID alias: owner={owner_source}, client={client_source}"
                );
            }
        }
    }

    #[test]
    fn client_eids_are_unchanged_without_providers() {
        // Arrange
        let registry = partner_registry(&["ids.example.com"]);
        let client = client_eids_for(&["ids.example.com", "unregistered.example.com"]);
        let before = serde_json::to_string(&client).expect("should serialize");

        // Act
        let kept = filter_client_eids_by_provider_policy(
            client,
            Some(&registry),
            &EcKvSnapshot::NotRead,
            &vendor_denied_context(),
        );

        // Assert
        assert_eq!(
            serde_json::to_string(&kept).expect("should serialize"),
            before,
            "should leave client EIDs byte-identical with no providers"
        );
    }

    /// Endpoint of the `eid-capture` provider that `legacy_provider_map` configures.
    const EID_CAPTURE_ENDPOINT: &str = "https://eid-capture.example/openrtb2/auction";

    /// Builds the plan-backed orchestrator for test settings with `auction` in place.
    fn orchestrator_with(auction: AuctionConfig) -> AuctionOrchestrator {
        let mut settings = create_test_settings();
        settings.auction = auction;
        crate::auction::build_orchestrator(&settings).expect("should build the orchestrator")
    }

    fn make_ec_context(jurisdiction: Jurisdiction, ec_value: Option<&str>) -> EcContext {
        EcContext::new_for_test(
            ec_value.map(str::to_owned),
            ConsentContext {
                jurisdiction,
                ..ConsentContext::default()
            },
        )
    }

    fn counting_test_partner(source_domain: &str) -> crate::settings::EcPartner {
        crate::settings::EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: crate::settings::EcPartner::default_openrtb_atype(),
            bidstream_enabled: true,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(crate::redacted::Redacted::new(format!(
                "token-{source_domain}-32-bytes-minimum-value"
            ))),
            batch_rate_limit: crate::settings::EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: vec![],
            pull_sync_ttl_sec: crate::settings::EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: crate::settings::EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: None,
            tcf_vendor_id: None,
        }
    }

    #[tokio::test]
    async fn auction_endpoint_reads_the_row_once_and_writes_nothing_without_body_eids() {
        // `/auction` loads the identity-graph row once to resolve server-side
        // EIDs and hands that snapshot to the request context. Explicit body
        // ingestion belongs to the endpoint (ID-8); this request has no body
        // updates, so the row stays unchanged.
        let settings = create_test_settings();
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        });
        let registry = PartnerRegistry::from_config(&[counting_test_partner("sharedid.org")])
            .expect("should build partner registry");

        let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let graph = KvIdentityGraph::counting("counting-store", Arc::clone(&lookups));
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live row");
        lookups.store(0, std::sync::atomic::Ordering::Relaxed);

        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [
                        {
                            "code": "div-gpt-ad-1",
                            "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                        }
                    ]
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        // The capturing provider deliberately fails its launch; identity
        // resolution — the subject of this test — completes before dispatch.
        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut ec_context,
            &noop_services(),
            req,
        )
        .await;

        assert_eq!(
            lookups.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the endpoint should read the identity row exactly once"
        );
        assert!(
            ec_context.kv_snapshot().entry_for(&ec_id).is_some(),
            "the endpoint must hand its snapshot to the request context"
        );

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("row should exist");
        assert!(
            stored.ids.is_empty(),
            "an auction request must leave the row unchanged"
        );
    }

    #[tokio::test]
    async fn auction_body_eids_are_persisted_before_response() {
        // A body UID must reach the existing record before the auction returns.
        let settings = create_test_settings();
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        });
        let registry = PartnerRegistry::from_config(&[counting_test_partner("id5-sync.com")])
            .expect("should build partner registry");

        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.eidbdy", "a".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live row");

        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
        ec_context.set_eid_sync_source(crate::ec::EidSyncSource::Auction);
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [
                        {
                            "code": "div-gpt-ad-1",
                            "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                        }
                    ],
                    "eids": [
                        {"source": "id5-sync.com", "uids": [{"id": "ID5_from_body", "atype": 1}]}
                    ]
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        // The capturing provider deliberately fails its launch; identity
        // resolution — the subject of this test — completes before dispatch.
        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut ec_context,
            &noop_services(),
            req,
        )
        .await;

        assert_eq!(
            graph
                .get(&ec_id)
                .await
                .expect("should read body persistence")
                .expect("should retain live row")
                .0
                .ids
                .get("id5-sync.com")
                .map(|record| record.uid.as_str()),
            Some("ID5_from_body"),
            "should persist body data before the endpoint returns"
        );

        let mut response = http::Response::new(EdgeBody::empty());
        crate::ec::finalize::ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &crate::ec::finalize::FinalizeRequest {
                // No `ts-eids` cookie on this request at all.
                eids_cookie: None,
                sharedid: &crate::ec::sharedid::SharedIdRequest::default(),
                now: Some(crate::ec::eid_types::UnixSeconds::new(
                    crate::ec::current_timestamp(),
                )),
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("row should exist");
        assert_eq!(
            stored
                .ids
                .get("id5-sync.com")
                .map(|record| record.uid.as_str()),
            Some("ID5_from_body"),
            "should save the body's EID in the existing record"
        );
        assert!(
            !response.headers().contains_key(header::SET_COOKIE),
            "should ingest an auction body without identity cookies"
        );
    }

    #[tokio::test]
    async fn turned_off_auction_persists_no_body_eids() {
        let settings = create_test_settings();
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: false,
            ..Default::default()
        });
        let registry = PartnerRegistry::from_config(&[counting_test_partner("ids.example.com")])
            .expect("should build registry");
        let graph = KvIdentityGraph::in_memory("disabled-auction-body");
        let ec_id = format!("{}.body01", "a".repeat(64));
        let mut entry = crate::ec::kv_types::KvEntry::tombstone(1000);
        entry.consent.ok = true;
        graph
            .create(&ec_id, &entry)
            .await
            .expect("should seed live row");
        let mut context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
        let request = body_ingest_request(Some(
            json!([{"source":"ids.example.com","uids":[{"id":"disabled-body-uid","atype":1}]}]),
        ));
        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut context,
            &noop_services(),
            request,
        )
        .await
        .expect("should answer the turned-off auction locally");

        let row = graph
            .get(&ec_id)
            .await
            .expect("should read record")
            .expect("should retain existing record")
            .0;
        assert!(
            !row.ids.contains_key("ids.example.com"),
            "should persist no body EIDs while the auction is turned off"
        );
        assert_endpoint_turned_off(response, "POST /auction with body EIDs and the auction off");
    }

    fn body_ingest_request(body_eids: Option<JsonValue>) -> Request<EdgeBody> {
        let mut body = json!({
            "adUnits": [{ "code": "slot", "mediaTypes": { "banner": { "sizes": [[300, 250]] } } }],
        });
        body["eids"] = body_eids.unwrap_or(JsonValue::Null);
        Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize auction body"),
            ))
            .expect("should build auction request")
    }

    async fn ingest_body_for_test(
        graph: &KvIdentityGraph,
        registry: &PartnerRegistry,
        ec: &mut EcContext,
        request: Request<EdgeBody>,
    ) {
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            ..Default::default()
        });
        let _ = handle_auction(
            &create_test_settings(),
            &orchestrator,
            AuctionIdentity {
                graph: Some(graph),
                registry: Some(registry),
                persist_body: true,
            },
            ec,
            &noop_services(),
            request,
        )
        .await;
    }

    async fn auction_then_finalize(
        settings: &Settings,
        graph: &KvIdentityGraph,
        registry: &PartnerRegistry,
        ec_id: &str,
        body: Vec<Eid>,
    ) {
        let cookie = BASE64.encode(
            json!([{"source":"cookie.example.com","uids":[{"id":"cookie-uid","atype":1}]}])
                .to_string(),
        );
        let mut request = body_ingest_request(Some(
            serde_json::to_value(body).expect("should encode body EIDs"),
        ));
        request.headers_mut().insert(
            header::COOKIE,
            format!("ts-eids={cookie}")
                .parse()
                .expect("should build cookie"),
        );
        let mut context = make_ec_context(Jurisdiction::NonRegulated, Some(ec_id));
        context.set_eid_sync_source(crate::ec::EidSyncSource::Auction);
        ingest_body_for_test(graph, registry, &mut context, request).await;
        let mut response = Response::new(EdgeBody::empty());
        crate::ec::finalize::ec_finalize_response(
            settings,
            &mut context,
            Some(graph),
            registry,
            &crate::ec::finalize::FinalizeRequest {
                eids_cookie: Some(&cookie),
                sharedid: &crate::ec::sharedid::SharedIdRequest::default(),
                now: Some(crate::ec::eid_types::UnixSeconds::new(
                    crate::ec::current_timestamp(),
                )),
            },
            &mut response,
        )
        .await;
    }

    fn body_eid(source: &str, id: &str) -> Eid {
        Eid::new(
            source.to_owned(),
            vec![Uid {
                id: id.to_owned(),
                atype: Some(1),
                ext: None,
            }],
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_saves_body_eids_to_missing_partner_uids() {
        // `/auction` body EIDs are saved to the live row (ID-8) under browser
        // ingest rules: they fill missing partner UIDs only, and the request's
        // `ts-eids` cookie is left to the next navigation.
        let settings = create_test_settings();
        let ec_id = format!("{}.cleids1", "a".repeat(64));
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &make_ec_context(Jurisdiction::NonRegulated, None)
                .consent()
                .clone(),
            None,
            crate::ec::current_timestamp(),
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row this request updates");
        let partners = vec![
            counting_test_partner("first.example.com"),
            counting_test_partner("second.example.com"),
            counting_test_partner("cookie.example.com"),
        ];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");

        auction_then_finalize(
            &settings,
            &graph,
            &registry,
            &ec_id,
            vec![
                body_eid("first.example.com", "first-body-uid"),
                body_eid("second.example.com", "second-body-uid"),
            ],
        )
        .await;
        auction_then_finalize(
            &settings,
            &graph,
            &registry,
            &ec_id,
            vec![body_eid("second.example.com", "later-body-uid")],
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        let uid = |source: &str| stored.ids.get(source).map(|id| id.uid.as_str());
        assert_eq!(
            uid("first.example.com"),
            Some("first-body-uid"),
            "should save the body EID"
        );
        assert_eq!(
            uid("second.example.com"),
            Some("second-body-uid"),
            "should keep the stored UID over a later body value"
        );
        assert_eq!(
            uid("cookie.example.com"),
            None,
            "should not save the auction request's cookie EIDs"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_body_eids_never_create_a_row() {
        let settings = create_test_settings();
        let ec_id = format!("{}.cleids2", "a".repeat(64));
        let graph = KvIdentityGraph::in_memory("test_store");
        let registry = PartnerRegistry::from_config(&[counting_test_partner("first.example.com")])
            .expect("should build registry");

        auction_then_finalize(
            &settings,
            &graph,
            &registry,
            &ec_id,
            vec![body_eid("first.example.com", "first-body-uid")],
        )
        .await;

        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "should not create a row from an auction request"
        );
    }

    #[tokio::test]
    async fn auction_and_finalization_make_at_most_one_conditional_write() {
        for (name, has_body, conflict_first, preseed_uid, expected) in [
            ("new body UID", true, false, false, 1),
            ("first CAS conflicts", true, true, false, 1),
            ("cookie only", false, false, false, 0),
            ("existing UID", true, false, true, 0),
        ] {
            let writes = Arc::new(AtomicUsize::new(0));
            let graph = KvIdentityGraph::new(ConditionalWriteCountingEcKv::new(
                Arc::clone(&writes),
                conflict_first,
            ));
            let registry = partner_registry(&["ids.example.com", "cookie.example.com"]);
            let ec_id = format!("{}.once01", "c".repeat(64));
            let mut entry = KvEntry::tombstone(crate::ec::current_timestamp());
            entry.consent.ok = true;
            if preseed_uid {
                entry.ids.insert(
                    "ids.example.com".to_owned(),
                    KvPartnerId::single("original-uid".to_owned()),
                );
            }
            graph
                .create(&ec_id, &entry)
                .await
                .expect("should seed live row");
            let cookie = BASE64.encode(
                json!([{"source":"cookie.example.com","uids":[{"id":"cookie-uid","atype":1}]}])
                    .to_string(),
            );
            let mut request = body_ingest_request(has_body.then(|| {
                json!([
                    {"source":"ids.example.com","uids":[{"id":"body-uid","atype":1}]}
                ])
            }));
            request.headers_mut().insert(
                header::COOKIE,
                format!("ts-eids={cookie}")
                    .parse()
                    .expect("should set cookie fallback"),
            );
            let mut context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
            context.set_eid_sync_source(crate::ec::EidSyncSource::Auction);
            ingest_body_for_test(&graph, &registry, &mut context, request).await;
            if conflict_first {
                assert!(
                    matches!(context.kv_snapshot(), EcKvSnapshot::Failed { .. }),
                    "should discard the stale consented snapshot after a conditional write conflict"
                );
            }

            let mut response = Response::new(EdgeBody::empty());
            crate::ec::finalize::ec_finalize_response(
                &create_test_settings(),
                &mut context,
                Some(&graph),
                &registry,
                &crate::ec::finalize::FinalizeRequest {
                    eids_cookie: Some(&cookie),
                    sharedid: &crate::ec::sharedid::SharedIdRequest::default(),
                    now: Some(crate::ec::eid_types::UnixSeconds::new(
                        crate::ec::current_timestamp(),
                    )),
                },
                &mut response,
            )
            .await;
            assert_eq!(
                writes.load(Ordering::Relaxed),
                expected,
                "should count conditional attempts across handler AND finalization: {name}"
            );
            let row = graph
                .get(&ec_id)
                .await
                .expect("should read record")
                .expect("should retain record")
                .0;
            let expected_uid = if preseed_uid {
                Some("original-uid")
            } else if has_body && !conflict_first {
                Some("body-uid")
            } else {
                None
            };
            assert_eq!(
                row.ids
                    .get("ids.example.com")
                    .map(|record| record.uid.as_str()),
                expected_uid,
                "should preserve planned outcome: {name}"
            );
            assert!(
                !row.ids.contains_key("cookie.example.com"),
                "should never ingest cookie fallback: {name}"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should emit no auction identity cookies: {name}"
            );
        }
    }

    #[tokio::test]
    async fn auction_body_ingest_preserves_missing_and_withdrawn_rows() {
        let graph = KvIdentityGraph::in_memory("body-ingest");
        let registry = partner_registry(&["ids.example.com"]);
        for withdrawn in [false, true] {
            let ec_id = format!("{}.bodyid", if withdrawn { "b" } else { "a" }.repeat(64));
            if withdrawn {
                graph
                    .create(&ec_id, &crate::ec::kv_types::KvEntry::tombstone(1000))
                    .await
                    .expect("should seed withdrawn row");
            }
            let before = graph
                .get(&ec_id)
                .await
                .expect("should inspect original row");
            let mut ec = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
            ingest_body_for_test(
                &graph,
                &registry,
                &mut ec,
                body_ingest_request(Some(json!([
                    {"source": "ids.example.com", "uids": [{"id": "body-uid", "atype": 1}]}
                ]))),
            )
            .await;
            let after = graph
                .get(&ec_id)
                .await
                .expect("should inspect retained row");
            assert_eq!(
                after, before,
                "should neither create a missing row nor revive a withdrawn row"
            );
        }
    }

    #[tokio::test]
    async fn auction_body_ingest_requires_identity_and_eid_consent() {
        let registry = partner_registry(&["ids.example.com"]);
        let ec_id = format!("{}.bodyid", "c".repeat(64));
        for purposes in [[false, false], [true, false], [false, true], [true, true]] {
            let graph = KvIdentityGraph::in_memory("body-consent");
            let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
            live.consent.ok = true;
            graph
                .create(&ec_id, &live)
                .await
                .expect("should seed live identity");
            let mut consent = vendor_denied_consent();
            let tcf = consent.tcf.as_mut().expect("should have TCF consent");
            tcf.purpose_consents[0] = purposes[0];
            tcf.purpose_consents[3] = purposes[1];
            let mut ec = EcContext::new_for_test(Some(ec_id.clone()), consent);
            ingest_body_for_test(
                &graph,
                &registry,
                &mut ec,
                body_ingest_request(Some(json!([
                    {"source": "ids.example.com", "uids": [{"id": "body-uid", "atype": 1}]}
                ]))),
            )
            .await;
            let row = graph
                .get(&ec_id)
                .await
                .expect("should inspect record")
                .expect("should retain record")
                .0;
            assert_eq!(
                row.ids.contains_key("ids.example.com"),
                purposes == [true, true],
                "should require Purposes 1 and 4 for body persistence"
            );
        }
    }

    #[tokio::test]
    async fn auction_body_ingest_ignores_cookie_fallback_and_unknown_jurisdiction() {
        let registry = partner_registry(&["ids.example.com"]);
        let ec_id = format!("{}.bodyid", "e".repeat(64));
        for unknown in [false, true] {
            let graph = KvIdentityGraph::in_memory("body-only");
            let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
            live.consent.ok = true;
            graph
                .create(&ec_id, &live)
                .await
                .expect("should seed live identity");
            let mut ec = make_ec_context(
                if unknown {
                    Jurisdiction::Unknown
                } else {
                    Jurisdiction::NonRegulated
                },
                Some(&ec_id),
            );
            let eids =
                json!([{ "source": "ids.example.com", "uids": [{"id": "body-uid", "atype": 1}] }]);
            let mut request = body_ingest_request(unknown.then(|| eids.clone()));
            if !unknown {
                request.headers_mut().insert(
                    header::COOKIE,
                    format!("ts-eids={}", BASE64.encode(eids.to_string()))
                        .parse()
                        .expect("should set cookie fallback"),
                );
            }
            ingest_body_for_test(&graph, &registry, &mut ec, request).await;
            let row = graph
                .get(&ec_id)
                .await
                .expect("should inspect record")
                .expect("should retain record")
                .0;
            assert!(
                row.ids.is_empty(),
                "should persist neither cookie-only fallback nor body data with unknown consent"
            );
        }
    }

    #[tokio::test]
    async fn auction_body_ingest_preserves_provider_ownership_and_cookie_optouts() {
        let graph = KvIdentityGraph::in_memory("body-ownership");
        let mut registry = partner_registry(&[
            "owned.example.com",
            "optout.example.com",
            "pubcid.org",
            "unowned.example.com",
        ]);
        assert!(
            registry.mark_provider_owned(
                "owned.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                std::num::NonZeroU16::new(42)
            ),
            "should mark source owner"
        );
        let ec_id = format!("{}.bodyid", "d".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live identity");
        let mut ec = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
        ec.set_cookie_opted_out_sources(vec!["optout.example.com".to_owned()]);
        let mut request = body_ingest_request(Some(json!([
            {"source": "owned.example.com", "uids": [{"id": "owned-uid", "atype": 1}]},
            {"source": "optout.example.com", "uids": [{"id": "optout-uid", "atype": 1}]},
            {"source": "sharedid.org", "uids": [{"id": "11111111-1111-4111-8111-111111111111", "atype": 1}]},
            {"source": "unowned.example.com", "uids": [{"id": "body-uid", "atype": 1}]}
        ])));
        request.headers_mut().append(
            header::COOKIE,
            "unrelated=present"
                .parse()
                .expect("should set first cookie field"),
        );
        request.headers_mut().append(
            header::COOKIE,
            "_pubcid_optout=1"
                .parse()
                .expect("should set optout cookie"),
        );
        ingest_body_for_test(&graph, &registry, &mut ec, request).await;
        let row = graph
            .get(&ec_id)
            .await
            .expect("should inspect record")
            .expect("should retain record")
            .0;
        assert_eq!(
            row.ids.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["unowned.example.com"],
            "should ingest only unowned sources without optouts"
        );
    }

    #[tokio::test]
    async fn direct_auction_remains_available_when_templates_are_disabled() {
        let settings_toml = format!(
            "{}\n[auction]\nenabled = true\n\n[auction.providers.template-switch-probe]\nprotocol = \"openrtb-2.6\"\nendpoint = \"https://bidder.example/auction\"\nrouting = \"all_eligible\"\n\n[creative_opportunities]\nenabled = false\ngam_network_id = \"12345\"\n",
            crate_test_settings_str()
        );
        let settings = Settings::from_toml(&settings_toml)
            .expect("should parse settings with disabled templates");
        let orchestrator =
            crate::auction::build_orchestrator(&settings).expect("should build the orchestrator");
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            "https://bidder.example/auction",
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, None);
        let body = json!({
            "adUnits": [{
                "code": "div-gpt-ad-1",
                "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
            }]
        });
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize body"),
            ))
            .expect("should build auction request");

        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await
        .expect("direct auction should remain available");

        assert_eq!(
            bidders.requests().len(),
            1,
            "disabling publisher templates must not disable direct /auction"
        );
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn all_planned_launch_failures_return_bad_gateway_and_attributed_telemetry() {
        // The plan accepts a backslash in the endpoint query, but EdgeZero
        // cannot build a request for it. The second bidder fails registration.
        let unbuildable = r"https://build-failure.example/auction?x=\";
        let unregistered = "https://registration-failure.example/auction";
        let settings_toml = format!(
            r#"{}
[auction]
enabled = true

[auction.providers.build-failure]
protocol = "openrtb-2.6"
endpoint = '{unbuildable}'
routing = "all_eligible"

[auction.providers.registration-failure]
protocol = "openrtb-2.6"
endpoint = '{unregistered}'
routing = "all_eligible"

[auction.providers.ineligible]
protocol = "openrtb-2.6"
endpoint = "https://ineligible.example/auction"
routing = "explicit"
"#,
            crate_test_settings_str()
        );
        let settings =
            Settings::from_toml(&settings_toml).expect("should parse launch-failure settings");
        let orchestrator =
            crate::auction::build_orchestrator(&settings).expect("should build the orchestrator");
        let telemetry_sink = Arc::new(RecordingTelemetrySink::default());
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            unregistered,
            ScriptedReply::error(EdgeError::bad_gateway_with_detail(
                "Fastly failed to register a dynamic backend",
                BadGatewayReason::Unspecified,
                ProviderFailureDetail::Fastly {
                    phase: ProviderFailurePhase::BackendRegistration,
                    cause: FastlyFailureCause::BackendHostError { status: 1 },
                },
            )),
        );
        let services = RuntimeServices {
            outbound_client: bidders.http_client(),
            clock: clock.monotonic_clock(),
            ..services_with_telemetry(Arc::clone(&telemetry_sink))
        };
        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, None);
        let body = json!({
            "adUnits": [{
                "code": "div-gpt-ad-1",
                "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
            }]
        });
        let request = Request::builder()
            .method("POST")
            .uri("https://test-publisher.example/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize launch-failure body"),
            ))
            .expect("should build launch-failure request");

        let error = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            request,
        )
        .await
        .expect_err("should fail the auction endpoint when every planned launch fails");

        assert_eq!(
            http_error(&error).status(),
            StatusCode::BAD_GATEWAY,
            "should answer 502 when all launches fail"
        );
        let requests = bidders.requests();
        assert_eq!(
            requests.len(),
            1,
            "only registration should reach the client"
        );
        assert_eq!(requests[0].uri, unregistered, "should attempt registration");
        let batches = telemetry_sink
            .batches
            .lock()
            .expect("should lock telemetry batches");
        assert_launch_failure_telemetry(
            &batches,
            "auction_api",
            &["build-failure", "registration-failure"],
        );
    }

    #[tokio::test]
    async fn turned_off_auction_endpoint_answers_404_without_work() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &json!({"enabled":true,"trace_page_enabled":true}),
            )
            .expect("should enable trace capture");
        let settings = Arc::new(settings);
        let config = AuctionConfig {
            enabled: false,
            providers: AuctionConfig::legacy_provider_map(&["never-contacted"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        };
        let orchestrator = orchestrator_with(config);
        let telemetry_sink = Arc::new(RecordingTelemetrySink::default());
        let bidders = ScriptedHttpClient::forbidding();
        let services = RuntimeServices {
            outbound_client: bidders.http_client(),
            ..services_with_telemetry(Arc::clone(&telemetry_sink))
        };
        for (label, length, body) in [
            ("invalid JSON", None, EdgeBody::from("not json")),
            (
                "oversized Content-Length",
                Some(MAX_AUCTION_BODY_SIZE + 1),
                EdgeBody::empty(),
            ),
        ] {
            let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, None);
            let mut request = Request::builder()
                .method("POST")
                .header("cookie", "__Host-ts-console=1")
                .uri("https://test-publisher.example/auction");
            if let Some(length) = length {
                request = request.header(header::CONTENT_LENGTH, length.to_string());
            }
            let request = request
                .body(body)
                .expect("should build turned-off auction request");
            let hook = TracePreDispatchHook::new(
                Arc::clone(&settings),
                Arc::new(|_| panic!("should not load setup metadata on API capture")),
            );
            let request = run_pre_dispatch_hook(hook, request)
                .await
                .expect("should retain ordinary API routing");

            let capture = RecordCapture::start();
            let response = handle_auction(
                &settings,
                &orchestrator,
                AuctionIdentity::default(),
                &mut ec_context,
                &services,
                request,
            )
            .await
            .expect("should answer the turned-off auction locally");
            let records = capture.take();

            assert_turned_off_log(&records, "/auction", "auction.enabled", label);
            assert!(
                telemetry_sink
                    .batches
                    .lock()
                    .expect("should lock telemetry batches")
                    .is_empty(),
                "{label}: should emit no telemetry"
            );
            assert!(
                response
                    .extensions()
                    .get::<crate::trace::TraceAuctionCarry>()
                    .is_none(),
                "{label}: should capture no trace"
            );
            assert_endpoint_turned_off(response, label);
            bidders.assert_no_requests();
        }
    }

    #[tokio::test]
    async fn trace_slot_conversion_api_keeps_refs_out_of_actual_bidder_and_mediator_payloads() {
        const SLOT_REF: &str = "ts-slot-00000000-0000-4000-8000-000000000001";
        let settings_toml = format!(
            "{}\n[auction]\nenabled = true\n\n[auction.providers.bidder]\nprotocol = \"openrtb-2.6\"\nprofile = \"standard\"\nendpoint = \"https://bidder.example.com/auction\"\nrouting = \"all_eligible\"\n",
            crate_test_settings_str()
        );
        let mut settings =
            Settings::from_toml(&settings_toml).expect("should parse live provider settings");
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &json!({"enabled":true,"trace_page_enabled":true}),
            )
            .expect("should enable trace");
        let settings = Arc::new(settings);
        let plan = Arc::new(
            crate::auction::compile_auction_plan(&settings)
                .expect("should compile production provider plan"),
        );
        let mediator = AdServerMockProvider::new(AdServerMockConfig {
            enabled: true,
            endpoint: "https://mediator.example.com/auction".to_string(),
            timeout_ms: 500,
            ..Default::default()
        });
        let orchestrator = AuctionOrchestrator::from_plan(plan, Some(Arc::new(mediator)));
        let clock = TestClock::new();
        let http = ScriptedHttpClient::new(&clock);
        for endpoint in [
            "https://bidder.example.com/auction",
            "https://mediator.example.com/auction",
        ] {
            http.respond_to(
                http::Method::POST,
                endpoint,
                ScriptedReply::status(StatusCode::NO_CONTENT),
            );
        }
        let services = build_services_with_outbound_client(&http, &clock);
        let body = json!({"adUnits":[{"code":"slot","mediaTypes":{"banner":{"sizes":[[300,250]]}},"ext":{"trusted_server":{"trace_slot_ref":SLOT_REF}}}]});
        let request = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .header(header::COOKIE, "__Host-ts-console=1")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should encode source token"),
            ))
            .expect("should build request");
        let request = run_pre_dispatch_hook(
            TracePreDispatchHook::new(
                Arc::clone(&settings),
                Arc::new(|_| panic!("should not load API setup metadata")),
            ),
            request,
        )
        .await
        .expect("should freeze trace gate");
        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, None);
        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            request,
        )
        .await
        .expect("should execute bidder and mediator");
        let bytes = response
            .into_body()
            .into_bytes()
            .expect("should collect API evidence");
        let value: JsonValue = serde_json::from_slice(&bytes).expect("should decode response");
        let evidence = &value["ext"]["trusted_server"]["trace_auction"]["evidence"];
        let auction_token = evidence["diagnostic_auction_id"]
            .as_str()
            .expect("should deliver auction token");
        assert_eq!(
            evidence["slots"][0]["slot_ref"], SLOT_REF,
            "should echo exact accepted ref"
        );
        assert_eq!(
            evidence["terminal_status"], "completed",
            "should preserve completed zero bids"
        );
        assert_eq!(
            evidence["slots"][0]["candidate"], "no_candidate",
            "should observe no delivered candidate"
        );
        let sent = http.requests();
        assert_eq!(
            sent.len(),
            2,
            "should actually serialize bidder and mediator requests"
        );
        for request in sent {
            let body = String::from_utf8(request.body.to_vec())
                .expect("should serialize UTF-8 outbound JSON");
            for private in [
                SLOT_REF,
                auction_token,
                "trace_slot_ref",
                "trace_auction",
                "diagnostic_auction_id",
            ] {
                assert!(
                    !body.contains(private),
                    "should keep trace association out of outbound JSON: {private}"
                );
            }
        }
    }

    const FLOOR_PBS_ENDPOINT: &str = "https://pbs.example.com/openrtb2/auction";
    const FLOOR_APS_ENDPOINT: &str = "https://aps.example.com/e/pb/bid";

    /// Runs `/auction` for one ad unit carrying `floor_fields` against Prebid
    /// Server and APS providers. Prebid Server answers with a 0.50 bid and APS
    /// with no bid.
    ///
    /// Returns the `/auction` response body and each provider's request body,
    /// keyed by endpoint.
    async fn run_floored_auction(
        floor_fields: &JsonValue,
    ) -> (JsonValue, HashMap<String, JsonValue>) {
        let settings_toml = format!(
            "{}\n[auction]\nenabled = true\n\n\
             [auction.providers.pbs-main]\nprotocol = \"openrtb-2.6\"\nprofile = \"prebid-server\"\nendpoint = \"{FLOOR_PBS_ENDPOINT}\"\nrouting = \"explicit\"\n\n\
             [auction.providers.aps-main]\nprotocol = \"openrtb-2.6\"\nprofile = \"aps\"\nendpoint = \"{FLOOR_APS_ENDPOINT}\"\nrouting = \"all_eligible\"\n\n\
             [auction.providers.aps-main.profile_config]\naccount_id = \"example-aps-account-id\"\n\n\
             [auction.bidders.example-bidder]\nprovider = \"pbs-main\"\n",
            crate_test_settings_str()
        );
        let settings =
            Settings::from_toml(&settings_toml).expect("should parse floor provider settings");
        let plan = Arc::new(
            crate::auction::compile_auction_plan(&settings)
                .expect("should compile floor provider plan"),
        );
        let orchestrator = AuctionOrchestrator::from_plan(plan, None);
        let clock = TestClock::new();
        let http = ScriptedHttpClient::new(&clock);
        http.respond_to(
            http::Method::POST,
            FLOOR_PBS_ENDPOINT,
            ScriptedReply::status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(
                    serde_json::to_vec(&json!({
                        "id": "example-response",
                        "cur": "USD",
                        "seatbid": [{"seat": "example-bidder", "bid": [{
                            "id": "example-bid", "impid": "div-gpt-floor", "price": 0.5,
                            "adm": "<div>Example creative</div>", "w": 300, "h": 250,
                            "crid": "example-creative"
                        }]}]
                    }))
                    .expect("should serialize PBS response"),
                ),
        );
        http.respond_to(
            http::Method::POST,
            FLOOR_APS_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&http, &clock);
        let mut unit = json!({
            "code": "div-gpt-floor",
            "mediaTypes": {"banner": {"sizes": [[300, 250]]}},
            "bids": [{
                "bidder": "trustedServer",
                "params": {"bidderParams": {"example-bidder": {"placementId": 1}}}
            }]
        });
        for (key, value) in floor_fields
            .as_object()
            .expect("should pass floor fields as an object")
        {
            unit[key] = value.clone();
        }
        let request = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({"adUnits": [unit]})).expect("should encode body"),
            ))
            .expect("should build auction request");
        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, None);

        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            request,
        )
        .await
        .expect("should run the floored auction");

        let response_body: JsonValue = serde_json::from_slice(
            &response
                .into_body()
                .into_bytes()
                .expect("should collect auction response"),
        )
        .expect("should decode auction response");
        let provider_bodies = http
            .requests()
            .into_iter()
            .map(|sent| {
                (
                    sent.uri.to_string(),
                    serde_json::from_slice(&sent.body).expect("should send JSON bid requests"),
                )
            })
            .collect();
        (response_body, provider_bodies)
    }

    fn delivered_prices(response: &JsonValue) -> Vec<f64> {
        response["seatbid"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|seatbid| seatbid["bid"].as_array().into_iter().flatten())
            .filter_map(|bid| bid["price"].as_f64())
            .collect()
    }

    #[tokio::test]
    async fn auction_body_floor_reaches_pbs_and_aps_and_keeps_a_lower_winner() {
        let (response, provider_bodies) =
            run_floored_auction(&json!({"bidfloor": 1.0, "bidfloorcur": "USD"})).await;

        for endpoint in [FLOOR_PBS_ENDPOINT, FLOOR_APS_ENDPOINT] {
            let imp = &provider_bodies
                .get(endpoint)
                .unwrap_or_else(|| panic!("should send a bid request to {endpoint}"))["imp"][0];
            assert_eq!(
                imp["bidfloor"],
                json!(1.0),
                "should send imp.bidfloor to {endpoint}"
            );
            assert_eq!(
                imp["bidfloorcur"],
                json!("USD"),
                "should send imp.bidfloorcur to {endpoint}"
            );
        }
        // The server only passes the floor to bidders. The caller judges the
        // returned bids: `priceFloors` in Prebid.js does so by each bid's own
        // size, deal status and the publisher's enforcement settings.
        assert_eq!(
            delivered_prices(&response),
            vec![0.5],
            "should keep the 0.50 winning bid below the 1.00 floor for the caller to judge: {response}"
        );
    }

    #[tokio::test]
    async fn auction_body_without_usable_floor_sends_no_bidfloor_and_keeps_the_winner() {
        // A missing floor, and floors of the wrong JSON type, which cost only
        // the floor and not the impression.
        for floor_fields in [
            json!({}),
            json!({"bidfloor": "1.0", "bidfloorcur": "USD"}),
            json!({"bidfloor": 1.0, "bidfloorcur": 840}),
        ] {
            let (response, provider_bodies) = run_floored_auction(&floor_fields).await;

            for endpoint in [FLOOR_PBS_ENDPOINT, FLOOR_APS_ENDPOINT] {
                let imp = &provider_bodies.get(endpoint).unwrap_or_else(|| {
                    panic!("should send a bid request to {endpoint} for {floor_fields}")
                })["imp"][0];
                assert!(
                    imp.get("bidfloor").is_none() && imp.get("bidfloorcur").is_none(),
                    "should send no floor to {endpoint} for {floor_fields}: {imp}"
                );
            }
            assert_eq!(
                delivered_prices(&response),
                vec![0.5],
                "should deliver the 0.50 winner for {floor_fields}: {response}"
            );
        }
    }

    #[tokio::test]
    async fn trace_slot_conversion_api_echoes_only_unique_accepted_refs_when_frozen_active() {
        const FIRST: &str = "ts-slot-00000000-0000-4000-8000-000000000001";
        const SECOND: &str = "ts-slot-00000000-0000-4000-8000-000000000002";
        for active in [false, true] {
            let mut settings = create_test_settings();
            settings
                .integrations
                .insert_config(
                    "gpt_diagnostics",
                    &json!({"enabled":true,"trace_page_enabled":true}),
                )
                .expect("should enable trace feature");
            let settings = Arc::new(settings);
            let orchestrator = orchestrator_with(AuctionConfig {
                enabled: true,
                ..Default::default()
            });
            let services = services_with_telemetry(Arc::new(RecordingTelemetrySink::default()));
            let mut ec_context = make_ec_context(Jurisdiction::Unknown, None);
            let body = json!({"adUnits":[
                {"code":"filtered","mediaTypes":{"video":{}},"ext":{"trusted_server":{"trace_slot_ref":SECOND}}},
                {"code":"duplicate","mediaTypes":{"banner":{"sizes":[[300,250]]}},"ext":{"trusted_server":{"trace_slot_ref":FIRST}}},
                {"code":"duplicate","mediaTypes":{"banner":{"sizes":[[300,250]]}},"ext":{"trusted_server":{"trace_slot_ref":FIRST}}},
                {"code":"unique","mediaTypes":{"banner":{"sizes":[[300,250]]}},"ext":{"trusted_server":{"trace_slot_ref":SECOND}}}
            ]});
            let mut request = Request::builder()
                .method("POST")
                .uri("https://publisher.example.com/auction")
                .body(EdgeBody::from(
                    serde_json::to_vec(&body).expect("should serialize request"),
                ))
                .expect("should build request");
            if active {
                request.headers_mut().insert(
                    header::COOKIE,
                    "__Host-ts-console=1".parse().expect("should build cookie"),
                );
            }
            let request = run_pre_dispatch_hook(
                TracePreDispatchHook::new(
                    Arc::clone(&settings),
                    Arc::new(|_| panic!("should not load API setup metadata")),
                ),
                request,
            )
            .await
            .expect("should freeze cookie gate");
            let response = handle_auction(
                &settings,
                &orchestrator,
                AuctionIdentity::default(),
                &mut ec_context,
                &services,
                request,
            )
            .await
            .expect("should preserve accepted ordinary ads request");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "should preserve no-bid status"
            );
            assert!(
                !response.headers().contains_key(header::SET_COOKIE),
                "should not refresh console cookie"
            );
            assert_eq!(
                response
                    .extensions()
                    .get::<crate::response_privacy::TerminalPrivateResponse>()
                    .is_some(),
                active,
                "should gate private evidence response"
            );
            let bytes = response
                .into_body()
                .into_bytes()
                .expect("should collect response");
            let value: JsonValue = serde_json::from_slice(&bytes).expect("should decode response");
            let transport = &value["ext"]["trusted_server"]["trace_auction"];
            if !active {
                assert!(transport.is_null(), "should omit inactive transport");
                continue;
            }
            let evidence = &transport["evidence"];
            assert_eq!(
                evidence["source"], "auction_api",
                "should observe API source"
            );
            assert_eq!(
                evidence["terminal_reason"], "policy_skipped",
                "should retain skipped reason"
            );
            let slots = evidence["slots"]
                .as_array()
                .expect("should publish accepted slots");
            assert_eq!(slots.len(), 3, "should exclude filtered occurrence");
            assert_ne!(
                slots[0]["slot_ref"], FIRST,
                "should replace repeated accepted token"
            );
            assert_ne!(
                slots[1]["slot_ref"], FIRST,
                "should replace every repeated token occurrence"
            );
            assert_ne!(
                slots[0]["slot_ref"], slots[1]["slot_ref"],
                "should preserve distinct occurrence refs"
            );
            assert_eq!(
                slots[2]["slot_ref"], SECOND,
                "should ignore filtered token repetition"
            );
            for (index, slot) in slots.iter().enumerate() {
                assert_eq!(
                    slot["slot_number"],
                    index + 1,
                    "should number accepted occurrences"
                );
            }
        }
    }

    #[tokio::test]
    async fn trace_auction_api_frozen_consent_denied_capture_delivers_private_evidence() {
        let mut settings = create_test_settings();
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &json!({"enabled":true,"trace_page_enabled":true}),
            )
            .expect("should enable trace capture");
        let settings = Arc::new(settings);

        let config = AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["never-contacted"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        };
        let orchestrator = orchestrator_with(config);
        let telemetry_sink = Arc::new(RecordingTelemetrySink::default());
        let bidders = ScriptedHttpClient::forbidding();
        let services = RuntimeServices {
            outbound_client: bidders.http_client(),
            ..services_with_telemetry(Arc::clone(&telemetry_sink))
        };
        let mut ec_context = make_ec_context(Jurisdiction::Unknown, None);
        let body = json!({
            "adUnits": [{
                "code": "div-gpt-ad-1",
                "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
            }]
        });
        let request = Request::builder()
            .method("POST")
            .header("cookie", "__Host-ts-console=1")
            .uri("https://test-publisher.example/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize consent-denied auction body"),
            ))
            .expect("should build consent-denied auction request");

        let hook = TracePreDispatchHook::new(
            Arc::clone(&settings),
            Arc::new(|_| panic!("should not load setup metadata on API capture")),
        );
        let request = run_pre_dispatch_hook(hook, request)
            .await
            .expect("should retain ordinary API routing");

        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            request,
        )
        .await
        .expect("should return a no-bid response when consent is denied");

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "consent-denied auction should return a 200 no-bid response"
        );
        let carry = response
            .extensions()
            .get::<crate::trace::TraceAuctionCarry>()
            .expect("should retain private API terminal facts");
        let facts = serde_json::to_value(
            carry
                .transport()
                .expect("should finish the skipped API carry"),
        )
        .expect("should serialize public-safe facts");
        assert_eq!(
            facts["evidence"]["source"], "auction_api",
            "should preserve the real API source"
        );
        assert_eq!(
            facts["evidence"]["terminal_reason"], "policy_skipped",
            "should observe the explicit consent-denied policy"
        );
        let bytes = response
            .into_body()
            .into_bytes()
            .expect("should preserve the ordinary OpenRTB response");
        let response: JsonValue =
            serde_json::from_slice(&bytes).expect("should decode response evidence");
        assert_eq!(
            response["ext"]["trusted_server"]["trace_auction"], facts,
            "should deliver the same checked terminal facts"
        );
        bidders.assert_no_requests();
    }

    #[tokio::test]
    async fn auction_endpoint_consent_gate_returns_no_bid_without_contacting_providers() {
        // GDPR/unknown jurisdiction lacking effective TCF Purpose 1 must not run
        // a server-side auction. The /auction endpoint must short-circuit to a
        // no-bid response before dispatching to any provider — matching the
        // publisher-navigation and /_ts/page-bids paths.
        let settings = create_test_settings();
        let config = AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["never-contacted"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        };
        let orchestrator = orchestrator_with(config);
        let telemetry_sink = Arc::new(RecordingTelemetrySink::default());
        let bidders = ScriptedHttpClient::forbidding();
        let services = RuntimeServices {
            outbound_client: bidders.http_client(),
            ..services_with_telemetry(Arc::clone(&telemetry_sink))
        };
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut ec_context = make_ec_context(Jurisdiction::Unknown, Some(&ec_id));

        let body = json!({
            "adUnits": [
                {
                    "code": "div-gpt-ad-1",
                    "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                }
            ]
        });
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize body"),
            ))
            .expect("should build auction request");

        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await
        .expect("gated auction should still return a valid response");

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "gated auction should return a 200 no-bid response"
        );
        let body_bytes = response.into_body().into_bytes().unwrap_or_default();
        let parsed: JsonValue =
            serde_json::from_slice(&body_bytes).expect("response body should be valid JSON");
        let seatbid_empty = match parsed.get("seatbid").and_then(JsonValue::as_array) {
            Some(seatbid) => seatbid.is_empty(),
            None => true,
        };
        assert!(
            seatbid_empty,
            "gated auction must return no bids, got: {parsed}"
        );

        let batches = telemetry_sink
            .batches
            .lock()
            .expect("should lock telemetry batches");
        assert_eq!(batches.len(), 1, "should emit one telemetry batch");
        let rows = batches[0].rows();
        assert_eq!(rows.len(), 1, "skipped auction should emit one summary row");
        assert_eq!(rows[0].event_kind, "summary");
        assert_eq!(rows[0].terminal_status.as_deref(), Some("skipped"));
        assert_eq!(rows[0].terminal_reason.as_deref(), Some("consent_denied"));
        let ndjson = batches[0]
            .to_ndjson(16 * 1024)
            .expect("should serialize telemetry");
        assert!(
            !ndjson.contains(&ec_id),
            "telemetry must not serialize EC identifiers"
        );
        bidders.assert_no_requests();
    }

    /// Runs one `/auction` request against a record holding `stored` under
    /// `sharedid.org` and returns the EIDs the bidder received.
    async fn sharedid_auction_eids(
        consent: ConsentContext,
        cookies: &str,
        body_eids: serde_json::Value,
    ) -> serde_json::Value {
        let settings = create_test_settings();
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        });
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            EID_CAPTURE_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let registry = partner_registry(&["pubcid.org", "sharedid.org"]);
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.shrdid", "a".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        live.ids.insert(
            "sharedid.org".to_owned(),
            crate::ec::kv_types::KvPartnerId::single(SHAREDID_UUID),
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the record");
        let mut ec_context = EcContext::new_for_test(Some(ec_id), consent);
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .header("cookie", cookies)
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [
                        {
                            "code": "div-gpt-ad-1",
                            "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                        }
                    ],
                    "eids": body_eids
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        // The assertion is on the EIDs the bidder received, not the auction result.
        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut ec_context,
            &services,
            req,
        )
        .await;

        let sent = bidders.requests();
        assert_eq!(
            sent.len(),
            1,
            "should send the auction request to the bidder"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request");
        assert!(
            body["user"]["ext"].get("eids").is_none(),
            "should not write user.ext.eids"
        );
        body["user"]["eids"].clone()
    }

    const SHAREDID_UUID: &str = "11111111-2222-4333-8444-555555555555";

    fn non_regulated_consent() -> ConsentContext {
        ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            ..ConsentContext::default()
        }
    }

    #[tokio::test]
    async fn auction_sends_no_stored_sharedid_when_purpose_four_is_denied() {
        let eids = sharedid_auction_eids(
            crate::test_support::tests::purpose_one_only_consent(),
            "other=1",
            json!([]),
        )
        .await;

        assert!(
            eids.as_array()
                .is_none_or(|eids| !eids.iter().any(|eid| eid["source"] == "pubcid.org")),
            "should send no stored SharedID with Purpose 1 granted and Purpose 4 denied: {eids}"
        );
    }

    #[tokio::test]
    async fn auction_sends_one_canonical_sharedid_eid() {
        let ts_eids = BASE64.encode(
            serde_json::to_vec(&json!([
                { "source": "pubcid.org", "uids": [{ "id": SHAREDID_UUID, "atype": 3 }] }
            ]))
            .expect("should serialize ts-eids"),
        );

        let eids = sharedid_auction_eids(
            non_regulated_consent(),
            &format!("ts-eids={ts_eids}; _pubcid={SHAREDID_UUID}"),
            json!([
                { "source": "sharedid.org", "uids": [{ "id": SHAREDID_UUID, "atype": 3 }] },
                { "source": "pubcid.org", "uids": [{ "id": SHAREDID_UUID }] }
            ]),
        )
        .await;

        assert_eq!(
            eids,
            json!([{ "source": "pubcid.org", "uids": [{ "id": SHAREDID_UUID, "atype": 1 }] }]),
            "should send the SharedID from record, cookie and body as one pubcid.org EID with atype 1"
        );
    }

    #[tokio::test]
    async fn auction_sends_no_sharedid_eid_for_an_opted_out_reader() {
        let eids = sharedid_auction_eids(
            non_regulated_consent(),
            "_pubcid_optout=1",
            json!([{ "source": "pubcid.org", "uids": [{ "id": SHAREDID_UUID, "atype": 1 }] }]),
        )
        .await;

        assert!(
            eids.as_array()
                .is_none_or(|eids| !eids.iter().any(|eid| eid["source"] == "pubcid.org")),
            "should send no SharedID EID after an opt-out: {eids}"
        );
    }

    #[tokio::test]
    async fn auction_remembered_opt_out_filters_cookie_and_body_on_repeated_visits() {
        for enabled in [false, true] {
            for from_cookie in [false, true] {
                for opted_out in [false, true] {
                    // Arrange
                    let mut settings = create_test_settings();
                    settings.ec.partners = vec![
                        counting_test_partner("ids.example.com"),
                        counting_test_partner("other.example.com"),
                    ];
                    if enabled {
                        settings.ec.identity_providers = vec![toml::from_str(
                            "id = \"example-provider\"\nkind = \"test\"\nsources = [\"ids.example.com\"]"
                        ).expect("should parse provider")];
                    }
                    let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
                        .expect("should build registry");
                    let orchestrator = orchestrator_with(AuctionConfig {
                        enabled: true,
                        providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
                        timeout_ms: 2000,
                        ..Default::default()
                    });
                    let clock = TestClock::new();
                    let bidder = ScriptedHttpClient::new(&clock);
                    let services = build_services_with_outbound_client(&bidder, &clock);
                    let graph = KvIdentityGraph::in_memory("opt-out-store");
                    let ec_id = format!("{}.opt001", "a".repeat(64));
                    let mut entry = crate::ec::kv_types::KvEntry::tombstone(1000);
                    entry.consent.ok = true;
                    entry.opt_outs.insert(
                        crate::ec::eid_types::ProviderId::new("example-provider"),
                        if opted_out { u64::MAX } else { 1 },
                    );
                    graph.create(&ec_id, &entry).await.expect("should seed row");
                    let client = json!([
                        {"source": if enabled && opted_out { "IDS.EXAMPLE.COM." } else { "ids.example.com" },"uids":[{"id":"owned-client","atype":1}]},
                        {"source":"other.example.com","uids":[{"id":"unrelated-client","atype":1}]}
                    ]);
                    for visit in 0..2 {
                        bidder.respond_to(
                            http::Method::POST,
                            EID_CAPTURE_ENDPOINT,
                            ScriptedReply::status(StatusCode::NO_CONTENT),
                        );
                        let mut body = json!({"adUnits":[{"code":"example-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]});
                        let mut request = Request::builder()
                            .method("POST")
                            .uri("https://publisher.example.com/auction");
                        if from_cookie {
                            request = request.header(
                                "cookie",
                                format!(
                                    "ts-eids={}",
                                    BASE64.encode(
                                        serde_json::to_vec(&client).expect("should encode EIDs")
                                    )
                                ),
                            );
                        } else {
                            body["eids"] = client.clone();
                        }
                        let request = request
                            .body(EdgeBody::from(
                                serde_json::to_vec(&body).expect("should encode request"),
                            ))
                            .expect("should build request");
                        let mut context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
                        // Act
                        handle_auction(
                            &settings,
                            &orchestrator,
                            AuctionIdentity {
                                graph: Some(&graph),
                                registry: Some(&registry),
                                persist_body: true,
                            },
                            &mut context,
                            &services,
                            request,
                        )
                        .await
                        .expect("should handle auction");
                        // Assert on delivery, including the positive and no-provider controls.
                        let sent = bidder.requests();
                        assert_eq!(sent.len(), visit + 1, "should dispatch every visit");
                        let payload: serde_json::Value = serde_json::from_slice(&sent[visit].body)
                            .expect("should decode bidder request");
                        let mut sources: Vec<&str> = payload["user"]["eids"]
                            .as_array()
                            .expect("should deliver unrelated EID")
                            .iter()
                            .filter_map(|eid| eid["source"].as_str())
                            .collect();
                        sources.sort_unstable();
                        let expected = if enabled && opted_out {
                            vec!["other.example.com"]
                        } else {
                            vec!["ids.example.com", "other.example.com"]
                        };
                        assert_eq!(
                            sources, expected,
                            "should honor remembered policy: enabled={enabled}, cookie={from_cookie}, opted_out={opted_out}, visit={visit}"
                        );
                        let stored = graph
                            .get(&ec_id)
                            .await
                            .expect("should read row")
                            .expect("should retain row")
                            .0;
                        if opted_out {
                            assert_eq!(
                                stored.opt_outs, entry.opt_outs,
                                "should never clear active memory from client IDs"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A store holding an empty live row, and that row's EC ID.
    async fn graph_with_empty_live_row() -> (KvIdentityGraph, String) {
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.parity", "a".repeat(64));
        let mut live = KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live row");
        (graph, ec_id)
    }

    /// The UIDs the row holds, by the source each is stored under.
    async fn stored_uids(graph: &KvIdentityGraph, ec_id: &str) -> Vec<(String, String)> {
        let (row, _) = graph
            .get(ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        row.ids
            .iter()
            .map(|(source, id)| (source.clone(), id.uid.clone()))
            .collect()
    }

    /// What a page view stores from a `ts-eids` cookie holding `eids`.
    async fn stored_by_page_view(
        registry: &PartnerRegistry,
        consent: ConsentContext,
        eids: &JsonValue,
    ) -> Vec<(String, String)> {
        let (graph, ec_id) = graph_with_empty_live_row().await;
        let mut context = EcContext::new_for_test(Some(ec_id.clone()), consent);
        context.set_eid_sync_source(EidSyncSource::Navigation);
        context.set_navigation_permit(NavigationPermit::for_test());
        ec_finalize_response(
            &create_test_settings(),
            &mut context,
            Some(&graph),
            registry,
            &FinalizeRequest {
                eids_cookie: Some(&BASE64.encode(eids.to_string())),
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(2000)),
            },
            &mut Response::new(EdgeBody::empty()),
        )
        .await;
        stored_uids(&graph, &ec_id).await
    }

    /// What `/auction` stores from a request body holding `eids`.
    async fn stored_by_auction_body(
        registry: &PartnerRegistry,
        consent: ConsentContext,
        eids: &JsonValue,
    ) -> Vec<(String, String)> {
        let (graph, ec_id) = graph_with_empty_live_row().await;
        let mut context = EcContext::new_for_test(Some(ec_id.clone()), consent);
        let request = Request::new(EdgeBody::empty());
        persist_auction_body(
            Some(&graph),
            Some(registry),
            &mut context,
            &request,
            Some(eids),
        )
        .await;
        stored_uids(&graph, &ec_id).await
    }

    #[tokio::test]
    async fn page_views_and_auction_bodies_store_the_same_browser_ids() {
        // Each case lists the registered partners with their TCF vendor, the
        // sources the browser sends an ID for, and where each stored ID came
        // from. Purposes 1 and 4 are granted and every vendor is refused.
        for (case, partners, sent, expected) in [
            (
                "partner's own vendor refused",
                vec![("ids.example.com", Some(42)), ("other.example.com", None)],
                vec!["ids.example.com", "other.example.com"],
                vec![("other.example.com", "other.example.com")],
            ),
            (
                "gated sharedid.org beside an ungated pubcid.org",
                vec![("pubcid.org", None), ("sharedid.org", Some(42))],
                vec!["sharedid.org"],
                vec![],
            ),
            (
                "a refused sharedid.org ID after a permitted pubcid.org ID",
                vec![("pubcid.org", None), ("sharedid.org", Some(42))],
                vec!["pubcid.org", "sharedid.org"],
                vec![("pubcid.org", "pubcid.org")],
            ),
            (
                "pubcid.org ID filed under a gated sharedid.org",
                vec![("sharedid.org", Some(42))],
                vec!["pubcid.org"],
                vec![],
            ),
            (
                "pubcid.org ID filed under an ungated sharedid.org",
                vec![("sharedid.org", None)],
                vec!["pubcid.org"],
                vec![("sharedid.org", "pubcid.org")],
            ),
            (
                "gated pubcid.org beside an ungated sharedid.org",
                vec![("pubcid.org", Some(42)), ("sharedid.org", None)],
                vec!["sharedid.org"],
                vec![],
            ),
        ] {
            // Arrange
            let partners: Vec<crate::settings::EcPartner> = partners
                .into_iter()
                .map(|(source, vendor)| {
                    serde_json::from_value(json!({
                        "name": source, "source_domain": source, "bidstream_enabled": true,
                        "tcf_vendor_id": vendor
                    }))
                    .expect("should build partner")
                })
                .collect();
            let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
            let eids: JsonValue = sent
                .iter()
                .map(|source| json!({ "source": source, "uids": [{ "id": format!("uid-{source}"), "atype": 1 }] }))
                .collect();
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(stored, sent)| (stored.to_owned(), format!("uid-{sent}")))
                .collect();

            // Act
            let page_view = stored_by_page_view(&registry, vendor_denied_consent(), &eids).await;
            let auction = stored_by_auction_body(&registry, vendor_denied_consent(), &eids).await;

            // Assert
            assert_eq!(
                page_view, expected,
                "{case}: page view should follow the rule"
            );
            assert_eq!(auction, expected, "{case}: /auction should follow the rule");
        }
    }

    #[tokio::test]
    async fn auction_drops_vendor_denied_body_eids() {
        // Arrange: a provider with vendor 42 owns one source, consent denies it.
        let settings = create_test_settings();
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        });
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            EID_CAPTURE_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let mut registry = partner_registry(&["ids.example.com", "other.example.com"]);
        assert!(
            registry.mark_provider_owned(
                "ids.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                std::num::NonZeroU16::new(42)
            ),
            "should mark the provider source"
        );
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.vndbdy", "a".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live row");
        let mut ec_context = EcContext::new_for_test(Some(ec_id.clone()), vendor_denied_consent());
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [
                        {
                            "code": "div-gpt-ad-1",
                            "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                        }
                    ],
                    "eids": [
                        {"source": "ids.example.com", "uids": [{"id": "owned-uid", "atype": 1}]},
                        {"source": "other.example.com", "uids": [{"id": "other-uid", "atype": 1}]}
                    ]
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        // Act
        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut ec_context,
            &services,
            req,
        )
        .await;

        // Assert
        let sent = bidders.requests();
        assert_eq!(
            sent.len(),
            1,
            "should send the auction request to the bidder"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request");
        let sources: Vec<&str> = user_eids(&body, "should send the kept EIDs")
            .iter()
            .filter_map(|eid| eid["source"].as_str())
            .collect();
        assert_eq!(
            sources,
            vec!["other.example.com"],
            "should drop the body EID of the vendor-denied provider source"
        );
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert_eq!(
            stored.ids.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["other.example.com"],
            "should not store the body EID of the vendor-denied provider source"
        );
    }

    /// Runs `/auction` for a cookie EC against `graph` and returns the bid
    /// request the bidder received.
    async fn bid_request_for_cookie_ec(graph: &KvIdentityGraph, ec_id: &str) -> serde_json::Value {
        bid_request_with(
            AuctionIdentity {
                graph: Some(graph),
                registry: None,
                persist_body: true,
            },
            ec_id,
            JsonValue::Null,
        )
        .await
    }

    async fn bid_request_with(
        identity: AuctionIdentity<'_>,
        ec_id: &str,
        body_eids: JsonValue,
    ) -> serde_json::Value {
        let mut settings = capturing_auction_settings();
        settings.ec.send_to_bidders = true;
        bid_request_with_settings(
            &settings,
            identity,
            &mut make_ec_context(Jurisdiction::NonRegulated, Some(ec_id)),
            json!({ "eids": body_eids }),
            &[],
        )
        .await
    }

    async fn bid_request_with_headers(
        identity: AuctionIdentity<'_>,
        ec_id: &str,
        body_eids: JsonValue,
        cookie_fields: &[&str],
    ) -> serde_json::Value {
        bid_request_for_body(
            identity,
            &mut make_ec_context(Jurisdiction::NonRegulated, Some(ec_id)),
            json!({ "eids": body_eids }),
            cookie_fields,
        )
        .await
    }

    async fn bid_request_for_body(
        identity: AuctionIdentity<'_>,
        ec_context: &mut EcContext,
        body_eids: JsonValue,
        cookie_fields: &[&str],
    ) -> serde_json::Value {
        bid_request_with_settings(
            &capturing_auction_settings(),
            identity,
            ec_context,
            body_eids,
            cookie_fields,
        )
        .await
    }

    fn capturing_auction_settings() -> Settings {
        let mut settings = create_test_settings();
        settings.auction = AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        };
        settings
    }

    /// Runs `/auction` with one banner unit plus the `eids` fields of
    /// `body_eids` and returns the bid request the bidder received.
    async fn bid_request_with_settings(
        settings: &Settings,
        identity: AuctionIdentity<'_>,
        ec_context: &mut EcContext,
        body_eids: JsonValue,
        cookie_fields: &[&str],
    ) -> serde_json::Value {
        let orchestrator = crate::auction::build_orchestrator(settings)
            .expect("should compile the capture provider");
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            EID_CAPTURE_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let mut body = json!({
            "adUnits": [
                {
                    "code": "div-gpt-ad-1",
                    "bids": [{"bidder": "example-bidder", "params": {"placement": "example"}}],
                    "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                }
            ]
        });
        if let (JsonValue::Object(body), JsonValue::Object(fields)) = (&mut body, body_eids) {
            body.extend(fields);
        }
        let mut req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize body"),
            ))
            .expect("should build auction request");

        for value in cookie_fields {
            req.headers_mut().append(
                header::COOKIE,
                value.parse().expect("should encode split fixture cookie"),
            );
        }

        let _ = handle_auction(
            settings,
            &orchestrator,
            identity,
            ec_context,
            &services,
            req,
        )
        .await;

        let sent = bidders.requests();
        assert_eq!(
            sent.len(),
            1,
            "should send the auction request to the bidder"
        );
        serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request")
    }

    const PERMUTIVE_PBS_ENDPOINT: &str = "https://pbs.example/openrtb2/auction";

    /// Send one `/auction` request carrying Permutive context through a Prebid
    /// Server provider under `consent` and return the outbound bid request.
    async fn permutive_pbs_bid_request(
        allowed_context_keys: &[&str],
        consent: ConsentContext,
    ) -> serde_json::Value {
        let provider_id: crate::auction::plan::ProviderId =
            "fictional-pbs".parse().expect("should parse provider");
        let mut settings = create_test_settings();
        settings.auction = AuctionConfig {
            enabled: true,
            providers: BTreeMap::from([(
                provider_id.clone(),
                ProviderConfig {
                    allow_insecure_http: false,
                    mtls: false,
                    protocol: "openrtb-2.6".to_string(),
                    profile: "prebid-server".to_string(),
                    endpoint: PERMUTIVE_PBS_ENDPOINT.to_string(),
                    timeout_ms: None,
                    routing: RoutingMode::Explicit,
                    notifications: NotificationConfig::default(),
                    profile_config: json!({}),
                },
            )]),
            bidders: BTreeMap::from([(
                "exampleBidder".parse().expect("should parse bidder"),
                BidderRouteConfig {
                    provider: provider_id,
                },
            )]),
            allowed_context_keys: allowed_context_keys
                .iter()
                .map(|key| (*key).to_string())
                .collect(),
            timeout_ms: 2000,
            ..Default::default()
        };
        let orchestrator =
            crate::auction::build_orchestrator(&settings).expect("should build the orchestrator");
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            PERMUTIVE_PBS_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let mut ec_context = EcContext::new_for_test(None, consent);
        let fragment = json!({
            "user": {
                "data": [{"name": "permutive.com", "segment": [{"id": "20000001"}]}],
                "keywords": "p_standard=20000001"
            }
        });
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [{
                        "code": "div-gpt-ad-1",
                        "mediaTypes": { "banner": { "sizes": [[300, 250]] } },
                        "bids": [{
                            "bidder": "trustedServer",
                            "params": {"bidderParams": {"exampleBidder": {"placement": "p"}}}
                        }]
                    }],
                    "config": {
                        "permutive_segments": ["90000001"],
                        "permutive_bidder_ortb2": {
                            "exampleBidder": fragment,
                            "otherBidder": fragment
                        }
                    }
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await;

        let sent = bidders.requests();
        assert_eq!(sent.len(), 1, "should send the auction to Prebid Server");
        serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request")
    }

    #[tokio::test]
    async fn allowed_permutive_bidder_ortb2_reaches_prebid_server_bidderconfig() {
        let sent = permutive_pbs_bid_request(
            &["permutive_segments", "permutive_bidder_ortb2"],
            non_regulated_consent(),
        )
        .await;

        assert_eq!(
            sent["ext"]["prebid"]["bidderconfig"],
            json!([{
                "bidders": ["exampleBidder"],
                "config": {"ortb2": {"user": {
                    "data": [{"name": "permutive.com", "segment": [{"id": "20000001"}]}],
                    "keywords": "p_standard=20000001"
                }}}
            }]),
            "should carry the routed bidder's fragment only"
        );
        assert!(
            !sent.to_string().contains("90000001"),
            "should never send permutive_segments to a bidder"
        );
    }

    #[tokio::test]
    async fn permutive_bidder_ortb2_is_withheld_from_an_opted_out_reader() {
        // GPC in a US state still runs the auction, but withholds audience data.
        let sent = permutive_pbs_bid_request(
            &["permutive_segments", "permutive_bidder_ortb2"],
            ConsentContext {
                jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                gpc: true,
                ..ConsentContext::default()
            },
        )
        .await;

        assert_eq!(
            sent["ext"]["prebid"],
            json!({}),
            "should write no bidderconfig when consent withholds audience data"
        );
        assert!(
            !sent.to_string().contains("20000001"),
            "should carry no Permutive cohort"
        );
    }

    #[tokio::test]
    async fn permutive_bidder_ortb2_without_the_allowed_key_changes_nothing() {
        let sent =
            permutive_pbs_bid_request(&["permutive_segments"], non_regulated_consent()).await;

        assert_eq!(
            sent["ext"]["prebid"],
            json!({}),
            "should write no bidderconfig when the key is not allowed"
        );
        assert!(
            !sent.to_string().contains("20000001"),
            "should carry no Permutive cohort"
        );
    }

    #[tokio::test]
    async fn prebid_user_id_optout_withholds_all_eids_from_actual_bidder() {
        for with_registry in [true, false] {
            let graph = KvIdentityGraph::in_memory("prebid-optout-bidder");
            let registry = partner_registry(&["stored.example.com", "body.example.com"]);
            let ec_id = format!("{}.optout", "a".repeat(64));
            let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
            row.consent.ok = true;
            row.ids.insert(
                "stored.example.com".to_owned(),
                KvPartnerId::single("stored-id"),
            );
            graph
                .create(&ec_id, &row)
                .await
                .expect("should seed live partner identity");
            for value in ["1", "yes", "0", ""] {
                let marker = format!("_pbjs_id_optout={value}");
                let sent = bid_request_with_headers(
                    AuctionIdentity {
                        graph: Some(&graph),
                        registry: with_registry.then_some(&registry),
                        persist_body: true,
                    },
                    &ec_id,
                    json!([
                        {"source":"body.example.com","uids":[{"id":"body-id","atype":1}]},
                        {"source":"unregistered.example.com","uids":[{"id":"client-id","atype":1}]}
                    ]),
                    &["unrelated=present", &marker],
                )
                .await;
                assert!(
                    sent["user"].get("eids").is_none(),
                    "should omit every EID regardless of registry: {sent}"
                );
                let stored = graph
                    .get(&ec_id)
                    .await
                    .expect("should inspect row")
                    .expect("should retain EC row")
                    .0;
                assert_eq!(
                    stored.ids, row.ids,
                    "should not ingest opted-out client identity"
                );
            }
        }
    }

    #[tokio::test]
    async fn split_cookie_optout_withholds_sharedid_from_actual_bidder() {
        let graph = KvIdentityGraph::in_memory("split-sharedid-bidder");
        let registry = partner_registry(&["pubcid.org", "other.example.com"]);
        let ec_id = format!("{}.split1", "a".repeat(64));
        let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
        row.consent.ok = true;
        row.ids.insert(
            "pubcid.org".to_owned(),
            KvPartnerId::single("11111111-1111-4111-8111-111111111111".to_owned()),
        );
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed stored SharedID");
        let sent = bid_request_with_headers(
            AuctionIdentity { graph: Some(&graph), registry: Some(&registry), persist_body: true },
            &ec_id,
            json!([
                {"source":"sharedid.org","uids":[{"id":"22222222-2222-4222-8222-222222222222","atype":1}]},
                {"source":"other.example.com","uids":[{"id":"other-uid","atype":1}]}
            ]),
            &["unrelated=present", "_pubcid_optout=1"],
        ).await;
        let encoded = sent.to_string();
        assert!(
            !encoded.contains("11111111") && !encoded.contains("22222222"),
            "should remove both stored and explicit alias SharedID from bidder output"
        );
        assert!(
            encoded.contains("other-uid"),
            "should preserve unrelated current-request identity"
        );
    }

    /// The UID ids `user.eids` carries for each source, in order.
    fn sent_uids(request: &JsonValue, context: &str) -> Vec<(String, Vec<String>)> {
        user_eids(request, context)
            .iter()
            .map(|eid| {
                let ids = eid["uids"]
                    .as_array()
                    .expect("should send uids")
                    .iter()
                    .filter_map(|uid| uid["id"].as_str().map(str::to_owned))
                    .collect();
                (
                    eid["source"]
                        .as_str()
                        .expect("should send a source")
                        .to_owned(),
                    ids,
                )
            })
            .collect()
    }

    fn uids_of(source: &str, ids: &[&str]) -> (String, Vec<String>) {
        (
            source.to_owned(),
            ids.iter().map(|id| (*id).to_owned()).collect(),
        )
    }

    #[tokio::test]
    async fn forward_only_eids_reach_bidders_after_stored_and_client_eids() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("forward-only-order");
        let registry = partner_registry(&["stored.example.com"]);
        let ec_id = format!("{}.fwd001", "a".repeat(64));
        let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
        row.consent.ok = true;
        row.ids.insert(
            "stored.example.com".to_owned(),
            KvPartnerId::single("stored-uid"),
        );
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed live row");

        // Act
        let sent = bid_request_for_body(
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &mut make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id)),
            json!({
                "eids": [{"source":"client.example.com","uids":[{"id":"client-uid","atype":1}]}],
                "forwardOnlyEids": [
                    {"source":"rtd.example.com","uids":[{"id":"rtd-uid","atype":3}]},
                    {"source":"client.example.com","uids":[{"id":"client-uid","atype":1}]},
                    {"source":"stored.example.com","uids":[
                        {"id":"stored-uid","atype":1},
                        {"id":"rtd-stored-uid","atype":3}
                    ]}
                ]
            }),
            &[],
        )
        .await;

        // Assert: a source no provider owns keeps the general merge rule.
        assert_eq!(
            sent_uids(&sent, "should send the merged EIDs"),
            vec![
                uids_of("stored.example.com", &["stored-uid", "rtd-stored-uid"]),
                uids_of("client.example.com", &["client-uid"]),
                uids_of("rtd.example.com", &["rtd-uid"]),
            ],
            "should append forward-only UIDs after the stored and client ones, once each"
        );
    }

    #[tokio::test]
    async fn forward_only_eids_are_never_stored() {
        for field in ["eids", "forwardOnlyEids"] {
            // Arrange: a registered partner source with no stored UID, which
            // body `eids` fill.
            let writes = Arc::new(AtomicUsize::new(0));
            let graph = KvIdentityGraph::new(ConditionalWriteCountingEcKv::new(
                Arc::clone(&writes),
                false,
            ));
            let registry = partner_registry(&["rtd.example.com"]);
            let ec_id = format!("{}.fwd002", "a".repeat(64));
            let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
            row.consent.ok = true;
            graph
                .create(&ec_id, &row)
                .await
                .expect("should seed live row");

            // Act
            let sent = bid_request_for_body(
                AuctionIdentity {
                    graph: Some(&graph),
                    registry: Some(&registry),
                    persist_body: true,
                },
                &mut make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id)),
                json!({
                    field: [{"source":"rtd.example.com","uids":[{"id":"rtd-uid","atype":3}]}]
                }),
                &[],
            )
            .await;

            // Assert
            assert_eq!(
                sent_uids(&sent, field),
                vec![uids_of("rtd.example.com", &["rtd-uid"])],
                "should send the {field} UID to the bidder"
            );
            let stored = graph
                .get(&ec_id)
                .await
                .expect("should read record")
                .expect("should retain record")
                .0;
            let expect_stored = field == "eids";
            assert_eq!(
                writes.load(Ordering::Relaxed),
                usize::from(expect_stored),
                "should write the record only for body eids, not {field}"
            );
            assert_eq!(
                stored.ids.contains_key("rtd.example.com"),
                expect_stored,
                "should store the UID only from body eids, not {field}"
            );
        }
    }

    #[tokio::test]
    async fn forward_only_eids_follow_the_client_eid_filters() {
        let forward_only = json!({
            "forwardOnlyEids": [
                {"source":"owned.example.com","uids":[{"id":"owned-uid","atype":3}]},
                {"source":"optout.example.com","uids":[{"id":"optout-uid","atype":3}]},
                {"source":"sharedid.org","uids":[{"id":"33333333-3333-4333-8333-333333333333","atype":1}]},
                {"source":"rtd.example.com","uids":[{"id":"rtd-uid","atype":3}]}
            ]
        });
        let mut registry =
            partner_registry(&["owned.example.com", "optout.example.com", "pubcid.org"]);
        assert!(
            registry.mark_provider_owned(
                "owned.example.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                std::num::NonZeroU16::new(42)
            ),
            "should mark the provider source"
        );
        let ec_id = format!("{}.fwd003", "a".repeat(64));
        let graph = KvIdentityGraph::in_memory("forward-only-filters");
        let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
        row.consent.ok = true;
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed live row");
        let identity = AuctionIdentity {
            graph: Some(&graph),
            registry: Some(&registry),
            persist_body: true,
        };

        // Vendor consent, provider cookie opt-outs and the SharedID opt-out
        // each withhold their source.
        let mut ec_context = EcContext::new_for_test(Some(ec_id.clone()), vendor_denied_consent());
        ec_context.set_cookie_opted_out_sources(vec!["optout.example.com".to_owned()]);
        let sent = bid_request_for_body(
            identity,
            &mut ec_context,
            forward_only.clone(),
            &["unrelated=present", "_pubcid_optout=1"],
        )
        .await;
        assert_eq!(
            sent_uids(&sent, "should send the kept forward-only EID"),
            vec![uids_of("rtd.example.com", &["rtd-uid"])],
            "should drop vendor-denied, cookie opted-out and SharedID forward-only EIDs"
        );

        // Prebid's user ID opt-out withholds every EID.
        let sent = bid_request_for_body(
            identity,
            &mut make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id)),
            forward_only,
            &["_pbjs_id_optout=1"],
        )
        .await;
        assert_no_user_eids(
            &sent,
            "should send no forward-only EIDs after a Prebid opt-out",
        );
    }

    /// A provider-written record holding one live UID.
    fn provider_record(id: &str) -> KvPartnerId {
        let uid = KvUid::new(
            UidValue::try_from(id).expect("should build uid"),
            AgentType::try_from(3).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::Never,
        );
        KvPartnerId::from_eids(
            vec![KvEid::new(EidFields::default(), vec![uid])],
            UnixSeconds::new(0),
        )
        .expect("should build provider record")
    }

    #[tokio::test]
    async fn forward_only_uid_yields_to_a_stored_provider_owned_uid() {
        let mut registry = partner_registry(&["uidapi.com"]);
        assert!(
            registry.mark_provider_owned("uidapi.com", ProviderId::new("example-provider"), None),
            "should mark the provider source"
        );
        for (stored, expected) in [(Some("stored-token"), "stored-token"), (None, "rtd-token")] {
            // Arrange
            let graph = KvIdentityGraph::in_memory("forward-only-provider");
            let ec_id = format!("{}.fwd004", "a".repeat(64));
            let mut row = KvEntry::tombstone(crate::ec::current_timestamp());
            row.consent.ok = true;
            if let Some(stored) = stored {
                row.ids
                    .insert("uidapi.com".to_owned(), provider_record(stored));
            }
            graph
                .create(&ec_id, &row)
                .await
                .expect("should seed live row");

            // Act
            let sent = bid_request_for_body(
                AuctionIdentity {
                    graph: Some(&graph),
                    registry: Some(&registry),
                    persist_body: true,
                },
                &mut make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id)),
                json!({
                    "forwardOnlyEids": [
                        {"source":"UIDAPI.com","uids":[{"id":"rtd-token","atype":3}]}
                    ]
                }),
                &[],
            )
            .await;

            // Assert
            assert_eq!(
                sent_uids(&sent, "should send one uidapi.com UID"),
                vec![uids_of(
                    if stored.is_some() {
                        "uidapi.com"
                    } else {
                        "UIDAPI.com"
                    },
                    &[expected]
                )],
                "should send only {expected} with stored value {stored:?}"
            );
        }
    }

    #[tokio::test]
    async fn auction_conflict_with_concurrent_deletion_withholds_stored_identity_from_bidder() {
        let writes = Arc::new(AtomicUsize::new(0));
        let graph = KvIdentityGraph::new(ConditionalWriteCountingEcKv::deleting_on_conflict(
            Arc::clone(&writes),
        ));
        let registry = partner_registry(&["stored.example.com", "body.example.com"]);
        let ec_id = format!("{}.cas001", "a".repeat(64));
        let mut entry = KvEntry::tombstone(crate::ec::current_timestamp());
        entry.consent.ok = true;
        entry.ids.insert(
            "stored.example.com".to_owned(),
            KvPartnerId::single("stored-uid".to_owned()),
        );
        graph
            .create(&ec_id, &entry)
            .await
            .expect("should seed consented record");
        let sent = bid_request_with(
            AuctionIdentity {
                graph: Some(&graph),
                registry: Some(&registry),
                persist_body: true,
            },
            &ec_id,
            json!([{"source":"body.example.com","uids":[{"id":"body-uid","atype":1}]}]),
        )
        .await;
        assert_eq!(
            writes.load(Ordering::Relaxed),
            1,
            "should attempt only one conditional write"
        );
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should inspect concurrently deleted record")
                .is_none(),
            "should preserve the concurrent deletion"
        );
        assert!(
            sent["user"]["id"].is_null(),
            "should withhold EC after conflict"
        );
        assert!(
            !sent.to_string().contains(&ec_id),
            "should disclose no EC in any bidder field"
        );
        assert!(
            !sent.to_string().contains("stored-uid"),
            "should withhold stale stored EIDs"
        );
        assert!(
            sent.to_string().contains("body-uid"),
            "should retain independently supplied current-request EIDs"
        );
    }

    #[tokio::test]
    async fn cookie_ec_is_exported_only_if_its_consented_record_exists() {
        for (label, suffix, has_record) in [
            ("missing row", "norow1", false),
            ("consented row", "hasrow", true),
        ] {
            let graph = KvIdentityGraph::in_memory("test_store");
            let ec_id = format!("{}.{suffix}", "a".repeat(64));
            if has_record {
                let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
                live.consent.ok = true;
                graph
                    .create(&ec_id, &live)
                    .await
                    .expect("should seed live row");
            }
            let body = bid_request_for_cookie_ec(&graph, &ec_id).await;
            if has_record {
                assert_eq!(
                    body["user"]["id"].as_str(),
                    Some(ec_id.as_str()),
                    "{label}: should forward the EC as user.id"
                );
            } else {
                assert!(
                    body["user"]["id"].is_null(),
                    "{label}: should omit user.id: {body}"
                );
                assert!(
                    !body.to_string().contains(&ec_id),
                    "{label}: should omit the EC from every request field"
                );
            }
        }
    }

    #[tokio::test]
    async fn auction_sends_ec_only_when_opted_in_across_profiles() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.hasrow", "a".repeat(64));
        let registry = partner_registry(&["stored.example.com"]);
        let mut live = KvEntry::tombstone(crate::ec::current_timestamp());
        live.consent.ok = true;
        live.ids.insert(
            "stored.example.com".to_owned(),
            KvPartnerId::single("stored-id"),
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed live row");

        for (profile, routing, profile_config) in [
            ("prebid-server", "explicit", json!({})),
            (
                "aps",
                "all_eligible",
                json!({"account_id": "example-account"}),
            ),
            ("standard", "all_eligible", json!({})),
        ] {
            for opt_in in [None, Some(false), Some(true)] {
                let mut settings = capturing_auction_settings();
                if let Some(enabled) = opt_in {
                    settings.ec.send_to_bidders = enabled;
                }
                settings.auction.providers = serde_json::from_value(json!({
                    "eid-capture": {
                        "protocol": "openrtb-2.6",
                        "profile": profile,
                        "endpoint": EID_CAPTURE_ENDPOINT,
                        "routing": routing,
                        "profile_config": profile_config
                    }
                }))
                .expect("should configure provider");
                settings.auction.bidders = serde_json::from_value(json!({
                    "example-bidder": {"provider": "eid-capture"}
                }))
                .expect("should configure matching bidder route");

                let mut ec_context = EcContext::new_for_test(
                    Some(ec_id.clone()),
                    crate::test_support::tests::purpose_one_and_four_consent(),
                );
                let body = bid_request_with_settings(
                    &settings,
                    AuctionIdentity {
                        graph: Some(&graph),
                        registry: Some(&registry),
                        persist_body: false,
                    },
                    &mut ec_context,
                    json!({ "eids": [{
                        "source": "browser.example.com",
                        "uids": [{"id": "browser-id", "atype": 1}]
                    }] }),
                    &[],
                )
                .await;

                let expected_id = opt_in.filter(|enabled| *enabled).map(|_| json!(ec_id));
                assert_eq!(
                    body["user"].get("id"),
                    expected_id.as_ref(),
                    "{profile} {opt_in:?}: should forward the EC only when opted in: {body}"
                );
                let wire = body.to_string();
                assert_eq!(
                    wire.matches(&ec_id).count(),
                    usize::from(expected_id.is_some()),
                    "{profile} {opt_in:?}: should carry the EC only as user.id"
                );
                for uid in ["stored-id", "browser-id"] {
                    let eids = [&body["user"]["eids"], &body["user"]["ext"]["eids"]];
                    assert!(
                        eids.iter()
                            .filter_map(|value| value.as_array())
                            .flatten()
                            .any(|eid| {
                                eid["uids"]
                                    .as_array()
                                    .is_some_and(|uids| uids.iter().any(|entry| entry["id"] == uid))
                            }),
                        "{profile} {opt_in:?}: should preserve {uid}: {body}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn refused_client_auction_validates_its_ec_without_writing() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("test_store");
        let registry = partner_registry(&["ids.example.com"]);
        let missing = format!("{}.refuse", "a".repeat(64));
        let withdrawn = format!("{}.refuse", "b".repeat(64));
        let consented = format!("{}.refuse", "c".repeat(64));
        graph
            .create(&withdrawn, &crate::ec::kv_types::KvEntry::tombstone(1000))
            .await
            .expect("should seed withdrawn row");
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        graph
            .create(&consented, &live)
            .await
            .expect("should seed consented row");

        for (ec_id, forwarded) in [(&missing, false), (&withdrawn, false), (&consented, true)] {
            let before = graph.get(ec_id).await.expect("should read the row");

            // Act
            let body = bid_request_with(
                AuctionIdentity {
                    graph: Some(&graph),
                    registry: Some(&registry),
                    persist_body: false,
                },
                ec_id,
                json!([{"source": "ids.example.com", "uids": [{"id": "body-uid", "atype": 1}]}]),
            )
            .await;

            // Assert
            assert_eq!(
                body["user"]["id"].as_str(),
                forwarded.then_some(ec_id.as_str()),
                "should send a refused client's EC as user.id only with a consented row: {body}"
            );
            assert_eq!(
                graph.get(ec_id).await.expect("should reread the row"),
                before,
                "should not write a refused client's body EIDs"
            );
        }
    }

    #[test]
    fn bidder_ec_id_checks_consent_when_a_store_is_available() {
        // Arrange
        let graph = KvIdentityGraph::in_memory("test_store");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut live = crate::ec::kv_types::KvEntry::tombstone(1000);
        live.consent.ok = true;
        let present = |entry: &crate::ec::kv_types::KvEntry| EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(entry.clone()),
            generation: Some(1),
        };
        let cases = [
            (EcKvSnapshot::NotRead, None, "an unread row"),
            (
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
                None,
                "a missing row",
            ),
            (
                EcKvSnapshot::Failed {
                    ec_id: ec_id.clone(),
                },
                None,
                "an unreadable row",
            ),
            (
                present(&crate::ec::kv_types::KvEntry::tombstone(1000)),
                None,
                "a withdrawal tombstone",
            ),
            (present(&live), Some(ec_id.as_str()), "a consented row"),
        ];

        for (snapshot, expected, label) in cases {
            // Act
            let sent = bidder_ec_id(Some(&ec_id), Some(&graph), &snapshot);

            // Assert
            assert_eq!(sent, expected, "should decide user.id for {label}");
        }

        let sent = bidder_ec_id(Some(&ec_id), None, &EcKvSnapshot::NotRead);
        assert_eq!(
            sent,
            Some(ec_id.as_str()),
            "no store: should retain the EC where no store holds rows"
        );
    }

    /// Runs `/auction` for an active EC under `consent`, without an EC store,
    /// and returns the bid request the bidder received.
    async fn bid_request_under_consent(ec_id: &str, consent: ConsentContext) -> serde_json::Value {
        let mut settings = create_test_settings();
        settings.ec.send_to_bidders = true;
        let orchestrator = orchestrator_with(AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        });
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            EID_CAPTURE_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);
        let mut ec_context = EcContext::new_for_test(Some(ec_id.to_owned()), consent);
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .body(EdgeBody::from(
                serde_json::to_vec(&json!({
                    "adUnits": [
                        {
                            "code": "div-gpt-ad-1",
                            "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                        }
                    ]
                }))
                .expect("should serialize body"),
            ))
            .expect("should build auction request");

        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await;

        let sent = bidders.requests();
        assert_eq!(
            sent.len(),
            1,
            "should send the auction request to the bidder"
        );
        serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request")
    }

    #[tokio::test]
    async fn bidder_receives_the_ec_exactly_once_and_only_with_purpose_four_consent() {
        let prefix = "a".repeat(64);
        let ec_id = format!("{prefix}.ABC123");
        for (label, consent, expected_count) in [
            (
                "purpose one only",
                crate::test_support::tests::purpose_one_only_consent(),
                0,
            ),
            (
                "purposes one and four",
                crate::test_support::tests::purpose_one_and_four_consent(),
                1,
            ),
        ] {
            let sent = bid_request_under_consent(&ec_id, consent).await;
            let encoded = sent.to_string();
            assert_eq!(
                encoded.matches(&prefix).count(),
                expected_count,
                "{label}: should disclose the EC only with consent and in at most one field: {encoded}"
            );
            if expected_count != 0 {
                assert_eq!(
                    sent["user"]["id"],
                    json!(ec_id),
                    "{label}: should place the EC in user.id"
                );
            }
        }
    }

    #[tokio::test]
    async fn auction_strips_client_eids_when_ec_identity_denied() {
        // US-state opt-out via GPC: the server-side auction consent gate still
        // allows a non-personalized auction, but EC identity use is denied
        // (`ec_allowed()` is false) and `gate_eids_by_consent` does not strip
        // because no TCF signal is present and GDPR does not apply. Client EIDs
        // supplied in the request body/cookie must NOT be forwarded — the
        // outgoing auction request must have `user.eids == None`.
        let settings = create_test_settings();
        let config = AuctionConfig {
            enabled: true,
            providers: AuctionConfig::legacy_provider_map(&["eid-capture"]),
            timeout_ms: 2000,
            mediator: None,
            ..Default::default()
        };
        let orchestrator = orchestrator_with(config);
        let clock = TestClock::new();
        let bidders = ScriptedHttpClient::new(&clock);
        bidders.respond_to(
            http::Method::POST,
            EID_CAPTURE_ENDPOINT,
            ScriptedReply::status(StatusCode::NO_CONTENT),
        );
        let services = build_services_with_outbound_client(&bidders, &clock);

        // US-state jurisdiction with an explicit GPC opt-out: auction allowed,
        // EC identity denied.
        let mut ec_context = EcContext::new_for_test(
            None,
            ConsentContext {
                jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                gpc: true,
                ..ConsentContext::default()
            },
        );

        // Persistent EIDs supplied in both the request body and the ts-eids cookie.
        let cookie_payload = json!([
            {
                "source": "sharedid.org",
                "uids": [{ "id": "cookie_uid", "atype": 3 }]
            }
        ]);
        let encoded_cookie = BASE64
            .encode(serde_json::to_vec(&cookie_payload).expect("should serialize cookie payload"));
        let body = json!({
            "adUnits": [
                {
                    "code": "div-gpt-ad-1",
                    "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
                }
            ],
            "eids": [
                {
                    "source": "id5-sync.com",
                    "uids": [{ "id": "body_uid", "atype": 1 }]
                }
            ],
            "forwardOnlyEids": [
                {
                    "source": "rtd.example.com",
                    "uids": [{ "id": "forward_only_uid", "atype": 3 }]
                }
            ]
        });
        let req = Request::builder()
            .method("POST")
            .uri("https://publisher.example.com/auction")
            .header("cookie", format!("{COOKIE_TS_EIDS}={encoded_cookie}"))
            .body(EdgeBody::from(
                serde_json::to_vec(&body).expect("should serialize body"),
            ))
            .expect("should build auction request");

        // The assertion is on the EIDs the bidder received, not the auction result.
        let _ = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await;

        let sent = bidders.requests();
        assert_eq!(
            sent.len(),
            1,
            "should send the auction request to the bidder"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&sent[0].body).expect("should send a JSON bid request");
        assert_no_user_eids(
            &body,
            &format!(
                "outgoing auction request must carry no EIDs when EC identity is denied: {body}"
            ),
        );
    }

    #[test]
    fn resolving_auction_eids_distinguishes_missing_prerequisites_from_a_failed_read() {
        let registry = PartnerRegistry::empty();
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        for (label, registry, jurisdiction, ec, snapshot, expect_empty) in [
            (
                "not read",
                Some(&registry),
                Jurisdiction::NonRegulated,
                Some(ec_id.as_str()),
                EcKvSnapshot::NotRead,
                true,
            ),
            (
                "no registry",
                None,
                Jurisdiction::NonRegulated,
                Some(ec_id.as_str()),
                EcKvSnapshot::NotRead,
                false,
            ),
            (
                "consent denied",
                Some(&registry),
                Jurisdiction::Unknown,
                Some(ec_id.as_str()),
                EcKvSnapshot::NotRead,
                false,
            ),
            (
                "no EC",
                Some(&registry),
                Jurisdiction::NonRegulated,
                None,
                EcKvSnapshot::NotRead,
                false,
            ),
            (
                "failed read",
                Some(&registry),
                Jurisdiction::NonRegulated,
                Some(ec_id.as_str()),
                EcKvSnapshot::Failed {
                    ec_id: ec_id.clone(),
                },
                true,
            ),
        ] {
            let ec_context = make_ec_context(jurisdiction, ec);
            let resolved = resolve_auction_eids(&snapshot, registry, &ec_context);
            if expect_empty {
                assert!(
                    resolved.is_some_and(|eids| eids.is_empty()),
                    "{label}: should report an empty set in degraded mode"
                );
            } else {
                assert!(
                    resolved.is_none(),
                    "{label}: should not resolve EIDs without prerequisites"
                );
            }
        }
    }

    #[test]
    fn resolve_auction_eids_withholds_a_gdpr_excluded_source_where_gdpr_applies() {
        // Arrange: the row holds a UID2 UID written while the visitor was
        // outside GDPR; the visitor now arrives under GDPR with TCF Purposes
        // 1 and 4 granted.
        let mut registry = partner_registry(&["uidapi.com", "ids.example.com"]);
        assert!(
            registry.exclude_where_gdpr_applies("uidapi.com"),
            "should mark the UID2 source"
        );
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut entry = crate::ec::kv_types::KvEntry::minimal("uidapi.com", "uid2-token", 1);
        entry.ids.insert(
            "ids.example.com".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("other-uid"),
        );
        entry.consent.ok = true;
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(entry),
            generation: None,
        };
        let ec_context = EcContext::new_for_test(
            Some(ec_id),
            crate::test_support::tests::consent_granting_vendors(vec![1]),
        );

        // Act
        let eids = resolve_auction_eids(&snapshot, Some(&registry), &ec_context)
            .expect("should resolve EIDs under granted consent");

        // Assert
        let sources: Vec<&str> = eids.iter().map(|eid| eid.source.as_str()).collect();
        assert_eq!(
            sources,
            vec!["ids.example.com"],
            "should not send the GDPR-excluded source to bidders"
        );
    }

    #[test]
    fn resolve_auction_eids_withholds_a_source_opted_out_in_provider_cookies() {
        // Arrange: the row still holds the provider's UID; this request's
        // cookies record the opt-out the navigation's write has not applied.
        let registry = partner_registry(&["ids.example.com", "other.example.com"]);
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        let mut entry = crate::ec::kv_types::KvEntry::minimal("ids.example.com", "held-id", 1);
        entry.ids.insert(
            "other.example.com".to_owned(),
            crate::ec::kv_types::KvPartnerId::single("other-uid"),
        );
        let snapshot = EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(entry),
            generation: None,
        };
        let mut ec_context = make_ec_context(Jurisdiction::NonRegulated, Some(&ec_id));
        ec_context.set_cookie_opted_out_sources(vec!["ids.example.com".to_owned()]);

        // Act
        let eids = resolve_auction_eids(&snapshot, Some(&registry), &ec_context)
            .expect("should resolve EIDs");

        // Assert
        let sources: Vec<&str> = eids.iter().map(|eid| eid.source.as_str()).collect();
        assert_eq!(
            sources,
            vec!["other.example.com"],
            "should not send the opted-out source to bidders"
        );
    }

    #[test]
    fn resolve_client_auction_eids_falls_back_to_ts_eids_cookie() {
        let cookie_payload = json!([
            {
                "source": "sharedid.org",
                "uids": [
                    { "id": "shared_cookie", "atype": 3 },
                    { "id": "shared_cookie_2", "ext": { "provider": "example" } }
                ]
            }
        ]);
        let encoded = BASE64
            .encode(serde_json::to_vec(&cookie_payload).expect("should serialize cookie payload"));

        let resolved = resolve_client_auction_eids(None, Some(&encoded))
            .expect("should fall back to structured ts-eids cookie");

        assert_eq!(resolved.len(), 1, "should preserve cookie source entry");
        assert_eq!(resolved[0].source, "sharedid.org");
        assert_eq!(
            resolved[0].uids.len(),
            2,
            "should preserve multiple cookie UIDs"
        );
        assert_eq!(resolved[0].uids[0].id, "shared_cookie");
        assert_eq!(
            resolved[0].uids[1].ext,
            Some(json!({ "provider": "example" })),
            "should preserve UID ext from cookie fallback"
        );
    }

    #[test]
    fn resolve_client_auction_eids_prefers_request_body_over_cookie() {
        let raw = json!([
            {
                "source": "id5-sync.com",
                "uids": [{ "id": "body_uid", "atype": 1 }]
            }
        ]);
        let cookie_payload = json!([
            {
                "source": "sharedid.org",
                "uids": [{ "id": "cookie_uid", "atype": 3 }]
            }
        ]);
        let encoded = BASE64
            .encode(serde_json::to_vec(&cookie_payload).expect("should serialize cookie payload"));

        let resolved = resolve_client_auction_eids(Some(&raw), Some(&encoded))
            .expect("should prefer request body EIDs");

        assert_eq!(resolved.len(), 1, "should use request body when present");
        assert_eq!(resolved[0].source, "id5-sync.com");
        assert_eq!(resolved[0].uids[0].id, "body_uid");
    }

    #[test]
    fn parse_client_auction_eids_ignores_malformed_entries() {
        let raw = json!([
            {
                "source": "id5-sync.com",
                "uids": [{ "id": "ID5_abc", "atype": 1 }]
            },
            {
                "source": "broken.example",
                "uids": "not-an-array"
            },
            {
                "source": "sharedid.org",
                "uids": [{ "id": "shared_123" }, { "id": "" }]
            }
        ]);

        let parsed = parse_client_auction_eids(Some(&raw)).expect("should parse valid EIDs");

        assert_eq!(parsed.len(), 2, "should keep only valid EID entries");
        assert_eq!(parsed[0].source, "id5-sync.com");
        assert_eq!(parsed[0].uids.len(), 1, "should keep valid UID");
        assert_eq!(parsed[1].source, "sharedid.org");
        assert_eq!(parsed[1].uids.len(), 1, "should drop empty UID values");
    }

    #[test]
    fn parse_client_auction_eids_caps_sources_and_uids() {
        let entries: Vec<_> = (0..(MAX_CLIENT_EID_SOURCES + 5))
            .map(|source_index| {
                let uids: Vec<_> = (0..(MAX_CLIENT_UIDS_PER_SOURCE + 5))
                    .map(|uid_index| json!({ "id": format!("uid-{source_index}-{uid_index}") }))
                    .collect();
                json!({
                    "source": format!("source-{source_index}.example.com"),
                    "uids": uids,
                })
            })
            .collect();
        let raw = JsonValue::Array(entries);

        let parsed = parse_client_auction_eids(Some(&raw)).expect("should parse capped EIDs");

        assert_eq!(
            parsed.len(),
            MAX_CLIENT_EID_SOURCES,
            "should cap client EID sources"
        );
        assert!(
            parsed
                .iter()
                .all(|eid| eid.uids.len() == MAX_CLIENT_UIDS_PER_SOURCE),
            "should cap UIDs per source"
        );
    }

    #[test]
    fn parse_client_auction_eids_drops_whitespace_and_oversized_uids() {
        let raw = json!([
            {
                "source": "id5-sync.com",
                "uids": [
                    { "id": "   " },
                    { "id": "x".repeat(MAX_UID_LENGTH + 1) },
                    { "id": "valid" }
                ]
            }
        ]);

        let parsed = parse_client_auction_eids(Some(&raw)).expect("should parse valid UID");

        assert_eq!(parsed.len(), 1, "should retain source with valid UID");
        assert_eq!(parsed[0].uids.len(), 1, "should drop invalid UIDs");
        assert_eq!(parsed[0].uids[0].id, "valid", "should keep valid UID");
    }

    #[test]
    fn parse_client_auction_eids_preserves_pair_atype() {
        let raw = json!([
            {
                "source": "google.com",
                "uids": [{ "id": "pair-id", "atype": 571187 }]
            }
        ]);

        let parsed = parse_client_auction_eids(Some(&raw)).expect("should parse PAIR EID");

        assert_eq!(
            parsed[0].uids[0].atype,
            Some(571187),
            "should preserve PAIR's vendor-specific atype"
        );
    }

    #[test]
    fn parse_client_auction_eids_preserves_uid_ext_and_sanitizes_invalid_atype() {
        let raw = json!([
            {
                "source": "adserver.org",
                "uids": [
                    {
                        "id": "uid-with-ext",
                        "atype": 1,
                        "ext": { "provider": "liveintent.com", "rtiPartner": "TDID" }
                    },
                    {
                        "id": "uid-bad-atype",
                        "atype": 2_147_483_648_u64,
                        "ext": { "keep": true }
                    },
                    {
                        "id": "uid-float-atype",
                        "atype": 1.5
                    }
                ]
            }
        ]);

        let parsed = parse_client_auction_eids(Some(&raw)).expect("should parse valid EIDs");

        assert_eq!(parsed.len(), 1, "should keep valid source");
        assert_eq!(parsed[0].uids.len(), 3, "should keep valid UIDs");
        assert_eq!(
            parsed[0].uids[0].atype,
            Some(1),
            "should preserve valid atype"
        );
        assert_eq!(
            parsed[0].uids[0].ext,
            Some(json!({ "provider": "liveintent.com", "rtiPartner": "TDID" })),
            "should preserve uid ext"
        );
        assert_eq!(
            parsed[0].uids[1].atype, None,
            "should drop out-of-range atype without dropping uid"
        );
        assert_eq!(
            parsed[0].uids[1].ext,
            Some(json!({ "keep": true })),
            "should preserve ext when atype is invalid"
        );
        assert_eq!(
            parsed[0].uids[2].atype, None,
            "should drop non-integer atype without dropping uid"
        );
    }

    #[test]
    fn merge_auction_eids_keeps_distinct_eid_level_entries_per_source() {
        let resolved = Some(vec![Eid {
            inserter: Some("a.example.com".to_owned()),
            ..Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "u1".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            )
        }]);
        let client = Some(vec![
            Eid {
                inserter: Some("b.example.com".to_owned()),
                ..Eid::new(
                    "ids.example.com",
                    vec![Uid {
                        id: "u2".to_owned(),
                        atype: Some(1),
                        ext: None,
                    }],
                )
            },
            Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "u1".to_owned(),
                    atype: Some(2),
                    ext: None,
                }],
            ),
        ]);

        let merged = merge_auction_eids(client, resolved).expect("should merge");

        assert_eq!(
            merged.len(),
            2,
            "should keep entries with different inserters"
        );
        assert_eq!(
            merged[0].uids.len(),
            1,
            "should drop duplicate u1 from client"
        );
        assert_eq!(
            merged[0].uids[0].atype,
            Some(1),
            "should keep server fields for duplicate"
        );
        assert_eq!(
            merged[1].uids[0].id, "u2",
            "should keep distinct client uid"
        );
    }

    #[test]
    fn merge_auction_eids_keeps_entries_with_different_ext_separate() {
        let resolved = Some(vec![Eid {
            ext: Some(json!({ "k": "server" })),
            ..Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "u1".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            )
        }]);
        let client = Some(vec![Eid {
            ext: Some(json!({ "k": "client" })),
            ..Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "u2".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            )
        }]);

        let merged = merge_auction_eids(client, resolved).expect("should merge");

        assert_eq!(merged.len(), 2, "should keep entries with different ext");
        assert_eq!(
            merged[0].ext,
            Some(json!({ "k": "server" })),
            "should keep server entry ext"
        );
        assert_eq!(
            merged[1].ext,
            Some(json!({ "k": "client" })),
            "should keep client entry ext"
        );
        assert_eq!(merged[1].uids[0].id, "u2", "should keep client uid");
    }

    #[test]
    fn merge_auction_eids_keeps_a_stored_provider_uid_past_the_ingest_limit() {
        let long = "p".repeat(MAX_UID_LENGTH + 100);
        let resolved_eids = Some(vec![Eid::new(
            "ids.example.com".to_string(),
            vec![Uid {
                id: long.clone(),
                atype: Some(1),
                ext: None,
            }],
        )]);

        let merged = merge_auction_eids(None, resolved_eids).expect("should merge EIDs");

        assert_eq!(
            merged[0].uids[0].id, long,
            "should send a stored UID within the stored limit"
        );
    }

    #[test]
    fn merge_auction_eids_deduplicates_client_and_resolved_ids() {
        let client_eids = Some(vec![Eid::new(
            "id5-sync.com".to_string(),
            vec![Uid {
                id: "ID5_abc".to_string(),
                atype: Some(1),
                ext: None,
            }],
        )]);
        let resolved_eids = Some(vec![
            Eid::new(
                "id5-sync.com".to_string(),
                vec![Uid {
                    id: "ID5_abc".to_string(),
                    atype: Some(1),
                    ext: None,
                }],
            ),
            Eid::new(
                "liveramp.com".to_string(),
                vec![Uid {
                    id: "LR_xyz".to_string(),
                    atype: Some(3),
                    ext: None,
                }],
            ),
        ]);

        let merged = merge_auction_eids(client_eids, resolved_eids).expect("should merge EIDs");

        assert_eq!(merged.len(), 2, "should retain distinct EID sources");
        assert_eq!(merged[0].source, "id5-sync.com");
        assert_eq!(merged[0].uids.len(), 1, "should deduplicate matching UIDs");
        assert_eq!(merged[1].source, "liveramp.com");
        assert_eq!(merged[1].uids[0].id, "LR_xyz");
    }

    #[test]
    fn merge_auction_eids_keeps_one_sharedid_across_sources() {
        let uid = |atype| Uid {
            id: "11111111-2222-4333-8444-555555555555".to_owned(),
            atype,
            ext: None,
        };
        let resolved_eids = Some(vec![Eid::new("sharedid.org", vec![uid(Some(3))])]);
        let client_eids = Some(vec![
            Eid::new("pubcid.org", vec![uid(None)]),
            Eid::new("sharedid.org", vec![uid(Some(3))]),
        ]);

        let merged = merge_auction_eids(client_eids, resolved_eids).expect("should merge EIDs");

        assert_eq!(
            serde_json::to_value(&merged).expect("should serialize merged EIDs"),
            json!([{
                "source": "pubcid.org",
                "uids": [{ "id": "11111111-2222-4333-8444-555555555555", "atype": 1 }]
            }]),
            "should keep one pubcid.org EID with atype 1"
        );
    }

    #[test]
    fn merge_auction_eids_preserves_multiple_uids_per_source() {
        let client_eids = Some(vec![Eid::new(
            "sharedid.org".to_string(),
            vec![Uid {
                id: "shared_client".to_string(),
                atype: None,
                ext: None,
            }],
        )]);
        let resolved_eids = Some(vec![Eid::new(
            "sharedid.org".to_string(),
            vec![Uid {
                id: "shared_server".to_string(),
                atype: Some(3),
                ext: None,
            }],
        )]);

        let merged = merge_auction_eids(client_eids, resolved_eids).expect("should merge EIDs");

        assert_eq!(merged.len(), 1, "should merge same-source entries");
        assert_eq!(merged[0].uids.len(), 2, "should preserve distinct UIDs");
        assert_eq!(merged[0].uids[0].id, "shared_server");
        assert_eq!(merged[0].uids[1].id, "shared_client");
    }

    #[test]
    fn merge_auction_eids_prefers_server_resolved_metadata_on_conflict() {
        let client_eids = Some(vec![Eid::new(
            "adserver.org".to_string(),
            vec![Uid {
                id: "shared_uid".to_string(),
                atype: Some(1),
                ext: Some(json!({ "provider": "client" })),
            }],
        )]);
        let resolved_eids = Some(vec![Eid::new(
            "adserver.org".to_string(),
            vec![Uid {
                id: "shared_uid".to_string(),
                atype: Some(3),
                ext: Some(json!({ "provider": "server" })),
            }],
        )]);

        let merged = merge_auction_eids(client_eids, resolved_eids).expect("should merge EIDs");

        assert_eq!(merged.len(), 1, "should merge duplicate source");
        assert_eq!(merged[0].uids.len(), 1, "should deduplicate duplicate uid");
        assert_eq!(
            merged[0].uids[0].atype,
            Some(3),
            "should prefer resolved atype"
        );
        assert_eq!(
            merged[0].uids[0].ext,
            Some(json!({ "provider": "server" })),
            "should prefer resolved ext"
        );
    }

    #[test]
    fn merge_auction_eids_fills_missing_atype_and_ext_from_duplicate() {
        let client_eids = Some(vec![Eid::new(
            "adserver.org".to_string(),
            vec![Uid {
                id: "shared_uid".to_string(),
                atype: Some(1),
                ext: Some(json!({ "provider": "client" })),
            }],
        )]);
        let resolved_eids = Some(vec![Eid::new(
            "adserver.org".to_string(),
            vec![Uid {
                id: "shared_uid".to_string(),
                atype: None,
                ext: None,
            }],
        )]);

        let merged = merge_auction_eids(client_eids, resolved_eids).expect("should merge EIDs");

        assert_eq!(merged[0].uids.len(), 1, "should deduplicate duplicate uid");
        assert_eq!(
            merged[0].uids[0].atype,
            Some(1),
            "should fill missing atype from the duplicate"
        );
        assert_eq!(
            merged[0].uids[0].ext,
            Some(json!({ "provider": "client" })),
            "should fill missing ext from the duplicate"
        );
    }

    #[tokio::test]
    async fn auction_rejects_oversized_body() {
        use edgezero_core::body::Body as EdgeBody;
        use http::{Method, Request as HttpRequest, StatusCode};

        use crate::auction::build_orchestrator;
        use crate::consent::ConsentContext;
        use crate::ec::EcContext;
        use crate::platform::test_support::noop_services;
        use crate::test_support::tests::create_test_settings;

        let mut settings = create_test_settings();
        settings.auction.enabled = true;
        let orchestrator = build_orchestrator(&settings).expect("should build orchestrator");
        let services = noop_services();
        let mut ec_context = EcContext::new_for_test(None, ConsentContext::default());
        let oversized = vec![b'x'; MAX_AUCTION_BODY_SIZE + 1];
        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri("https://test-publisher.example/auction")
            .body(EdgeBody::from(oversized))
            .expect("should build request");
        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            req,
        )
        .await
        .expect("should return 413 response for oversized body");
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "should return 413 for auction body over limit"
        );
    }

    /// Returns an orchestrator with the auction on and no providers, so a parsed
    /// body under these tests' unknown-jurisdiction consent gets the consent
    /// gate's 200 no-bid. A turned-off auction answers before it reads the body.
    fn enabled_orchestrator() -> AuctionOrchestrator {
        orchestrator_with(AuctionConfig {
            enabled: true,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn auction_reads_a_streamed_body() {
        let settings = create_test_settings();
        let orchestrator = enabled_orchestrator();
        let services = noop_services();
        let mut ec_context = EcContext::new_for_test(None, ConsentContext::default());
        let body = serde_json::to_vec(&json!({
            "adUnits": [{
                "code": "div-gpt-ad-1",
                "mediaTypes": { "banner": { "sizes": [[300, 250]] } }
            }]
        }))
        .expect("should serialize the auction body");
        let (head, tail) = body.split_at(body.len() / 2);
        let chunks = [
            bytes::Bytes::copy_from_slice(head),
            bytes::Bytes::copy_from_slice(tail),
        ];
        let request = Request::builder()
            .method("POST")
            .uri("https://test-publisher.example/auction")
            .body(EdgeBody::stream(futures::stream::iter(chunks)))
            .expect("should build the streamed auction request");

        let response = handle_auction(
            &settings,
            &orchestrator,
            AuctionIdentity::default(),
            &mut ec_context,
            &services,
            request,
        )
        .await
        .expect("should parse a streamed auction body");

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should answer a streamed body as it answers a buffered one"
        );
    }

    #[tokio::test]
    async fn auction_body_read_failures_map_to_statuses() {
        let settings = create_test_settings();
        let orchestrator = enabled_orchestrator();
        let services = noop_services();

        for case in body_read_failure_cases(MAX_AUCTION_BODY_SIZE) {
            let mut ec_context = EcContext::new_for_test(None, ConsentContext::default());
            let (request, expectation) = case.into_request(
                Request::builder()
                    .method("POST")
                    .uri("https://test-publisher.example/auction"),
            );

            let capture = LogCapture::start();
            let outcome = handle_auction(
                &settings,
                &orchestrator,
                AuctionIdentity::default(),
                &mut ec_context,
                &services,
                request,
            )
            .await;

            expectation.assert_outcome("/auction", &outcome);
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
                    response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok()),
                    Some("text/plain"),
                    "should keep the text/plain 413 body for the {} case",
                    expectation.name()
                );
            }
        }
    }
}
