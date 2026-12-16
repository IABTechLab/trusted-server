use auctioneer_openrtb::ext::bid::ExtBid as SharedBidExt;
use auctioneer_openrtb::ext::imp::ImpExt as SharedImpExt;
use auctioneer_openrtb::ext::misc::{RegsExt as SharedRegsExt, UserExt as SharedUserExt};
use auctioneer_openrtb::types::bid_request::BidRequestExt;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::auction::types::{BidRenderer, OrchestratorExt};

pub type OpenRtbRequest = auctioneer_openrtb::types::bid_request::BidRequest;
/// Shared `OpenRTB` response wire model.
pub type OpenRtbResponse = auctioneer_openrtb::types::bid_response::BidResponse;
/// Shared `OpenRTB` bid wire model.
pub type OpenRtbBid = auctioneer_openrtb::types::bid_response::Bid;
/// `OpenRTB` 2.6 `user.eids` entry.
pub type OpenRtbEid = auctioneer_openrtb::types::user::Eid;
/// An identifier in the shared `OpenRTB` EID wire model.
pub type OpenRtbUid = auctioneer_openrtb::types::user::EidUid;

pub use auctioneer_openrtb::types::bid_request::{Banner, Format, Imp};
pub use auctioneer_openrtb::types::bid_response::{Bid, BidResponse, SeatBid};
pub use auctioneer_openrtb::types::device::{Device, Geo};
pub use auctioneer_openrtb::types::field::JsonField;
pub use auctioneer_openrtb::types::inventory::{Publisher, Site};
pub use auctioneer_openrtb::types::regs::Regs;
pub use auctioneer_openrtb::types::user::User;

/// Serialize a host-owned extension, omitting objects with no selected fields.
///
/// Extension types opt in explicitly so unrelated serializable types do not
/// acquire this helper.
pub trait ToExt: Serialize {
    /// Return the nonempty JSON object, or `None` for empty or invalid output.
    #[inline]
    fn to_ext(&self) -> Option<Map<String, Value>> {
        match serde_json::to_value(self) {
            Ok(Value::Object(map)) if !map.is_empty() => Some(map),
            _ => None,
        }
    }
}

/// Preserve selected bid extensions without interpreting named engine fields.
pub(crate) fn bid_extension(other: Map<String, Value>) -> SharedBidExt {
    SharedBidExt {
        other,
        ..Default::default()
    }
}

/// Preserve already-selected request extensions without engine interpretation.
pub(crate) fn request_extension(other: Map<String, Value>) -> BidRequestExt {
    BidRequestExt {
        other,
        ..Default::default()
    }
}

/// Preserve already-selected impression extensions without engine interpretation.
pub(crate) fn impression_extension(other: Map<String, Value>) -> SharedImpExt {
    SharedImpExt {
        other,
        ..Default::default()
    }
}

/// Preserve the host's permitted user extension fields and their placement.
pub(crate) fn user_extension(other: Map<String, Value>) -> SharedUserExt {
    SharedUserExt {
        other,
        ..Default::default()
    }
}

/// Preserve the host's consent extension fields and their placement.
pub(crate) fn regs_extension(other: Map<String, Value>) -> SharedRegsExt {
    SharedRegsExt {
        other,
        ..Default::default()
    }
}

/// Encode already-normalized extension JSON for shared UID storage.
pub(crate) fn uid_extension(value: &Value) -> Option<Box<RawValue>> {
    serde_json::value::to_raw_value(value).ok()
}

/// Convert a `u32` value to `i32` for `OpenRTB` fields, logging a warning and
/// returning `None` if the value exceeds `i32::MAX`.
#[must_use]
pub fn to_openrtb_i32(value: u32, field_name: &str, context: &str) -> Option<i32> {
    if let Ok(converted) = i32::try_from(value) {
        Some(converted)
    } else {
        log::warn!(
            "openrtb: omitting {field_name}={value} for {context} because value exceeds i32::MAX"
        );
        None
    }
}

// ============================================================================
// Extension types (project-specific, not part of the OpenRTB spec)
// ============================================================================

#[derive(Debug, Serialize)]
pub struct UserExt {
    /// TCF v2 consent string (Prebid reads `user.ext.consent`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consent: Option<String>,
    /// Google Additional Consent settings for Ad Manager / `AdX` demand.
    #[serde(
        rename = "ConsentedProvidersSettings",
        skip_serializing_if = "Option::is_none"
    )]
    pub consented_providers_settings: Option<ConsentedProvidersSettings>,
}

impl ToExt for UserExt {}

/// `user.ext` for APS requests.
///
/// The Prebid.js APS adapter that these requests mirror sends EIDs in
/// `user.ext.eids`, the field Prebid's User ID module fills. APS requests
/// therefore repeat `user.eids` there. No other request writes
/// `user.ext.eids`.
#[derive(Debug, Serialize)]
pub(crate) struct ApsUserExt {
    /// TCF v2 consent string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) consent: Option<String>,
    /// Copy of `user.eids`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) eids: Vec<OpenRtbEid>,
}

impl ToExt for ApsUserExt {}

/// Google Additional Consent (AC) string container.
///
/// Covers ad tech providers not in the IAB Global Vendor List but
/// participating in the Google ecosystem. Required for Google Ad Manager
/// and `AdX` demand.
///
/// Format: `{version}~{provider_ids}~dv.` where provider IDs are
/// dot-separated Google ATP IDs.
#[derive(Debug, Serialize, Default)]
pub struct ConsentedProvidersSettings {
    /// The AC string value (e.g. `"2~2628.2316.3119~dv."`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consented_providers: Option<String>,
}

/// An Extended User ID entry from an identity provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eid {
    /// Identity provider domain (e.g. `"id5-sync.com"`).
    pub source: String,
    /// `OpenRTB` `inserter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inserter: Option<String>,
    /// `OpenRTB` `matcher`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// `OpenRTB` `mm` (match method).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mm: Option<i32>,
    /// EID-level extension data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ext: Option<Value>,
    /// One or more user IDs from this provider.
    pub uids: Vec<Uid>,
}

impl Eid {
    /// Builds an entry with no EID-level fields.
    #[must_use]
    pub fn new(source: impl Into<String>, uids: Vec<Uid>) -> Self {
        Self {
            source: source.into(),
            inserter: None,
            matcher: None,
            mm: None,
            ext: None,
            uids,
        }
    }
}

/// A single user identifier within an [`Eid`] entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Uid {
    /// The identifier value.
    pub id: String,
    /// `OpenRTB` agent type, including vendor-specific values such as PAIR's `571187`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atype: Option<i32>,
    /// Provider-specific extension data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<Value>,
}

/// Converts an [`Eid`] to its `OpenRTB` 2.6 wire form.
///
/// `OpenRTB` requires every `ext` to be an object, so a non-object EID or UID
/// extension is dropped.
impl From<&Eid> for OpenRtbEid {
    fn from(eid: &Eid) -> Self {
        let mut other = Map::new();
        if let Some(inserter) = &eid.inserter {
            other.insert("inserter".to_owned(), Value::String(inserter.clone()));
        }
        if let Some(matcher) = &eid.matcher {
            other.insert("matcher".to_owned(), Value::String(matcher.clone()));
        }
        if let Some(method) = eid.mm {
            other.insert("mm".to_owned(), Value::from(method));
        }
        if let Some(extension) = eid.ext.as_ref().and_then(Value::as_object) {
            other.insert("ext".to_owned(), Value::Object(extension.clone()));
        }
        Self {
            source: Some(eid.source.clone()),
            uids: (!eid.uids.is_empty()).then(|| eid.uids.iter().map(OpenRtbUid::from).collect()),
            other,
        }
    }
}

impl From<&Uid> for OpenRtbUid {
    fn from(uid: &Uid) -> Self {
        Self {
            id: uid.id.clone(),
            atype: uid.atype,
            ext: uid
                .ext
                .as_ref()
                .filter(|value| value.is_object())
                .and_then(uid_extension),
            ..Default::default()
        }
    }
}

/// Builds the `OpenRTB` 2.6 `user.eids` list from resolved EIDs.
///
/// EIDs go in `user.eids`. Only APS also gets the pre-2.6 `user.ext.eids`
/// placement, through [`ApsUserExt`].
#[must_use]
pub(crate) fn to_openrtb_user_eids(eids: Option<&[Eid]>) -> Vec<OpenRtbEid> {
    eids.unwrap_or_default()
        .iter()
        .map(OpenRtbEid::from)
        .collect()
}

/// Prebid-compatible `regs.ext` consent fields.
///
/// Prebid Server reads consent signals from `regs.ext.*` rather than the
/// `OpenRTB` 2.6 top-level locations. We populate both to maximise
/// compatibility (see proposal Key Decision #2 — Dual-Placement).
#[derive(Debug, Clone, Serialize, Default)]
pub struct RegsExt {
    /// GDPR applicability flag (mirrors `regs.gdpr`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gdpr: Option<u8>,
    /// US Privacy string (mirrors `regs.us_privacy`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_privacy: Option<String>,
    /// GPP consent string (mirrors `regs.gpp`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpp: Option<String>,
    /// GPP section ID list (mirrors `regs.gpp_sid`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpp_sid: Option<Vec<i32>>,
}

impl ToExt for RegsExt {}

#[derive(Debug, Serialize)]
pub struct RequestExt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prebid: Option<PrebidExt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_server: Option<TrustedServerExt>,
}

#[derive(Debug, Serialize, serde::Deserialize)]
pub struct PrebidExt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returnallbidstatus: Option<bool>,
}

impl ToExt for RequestExt {}

#[derive(Debug, Serialize)]
pub struct TrustedServerExt {
    /// Version of the signing protocol (e.g., "1.1")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_scheme: Option<String>,
    /// Unix timestamp in milliseconds for replay protection
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ImpExt {
    pub prebid: PrebidImpExt,
}

impl ToExt for ImpExt {}

#[derive(Debug, Default, Serialize)]
pub struct PrebidImpExt {
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub bidder: std::collections::HashMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storedrequest: Option<ImpStoredRequest>,
}

/// PBS imp-level stored request reference.
///
/// PBS merges the stored imp JSON (keyed by `id`) into the outgoing request,
/// populating bidder params that are not sent inline.
#[derive(Debug, Serialize)]
pub struct ImpStoredRequest {
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct BidExt<'a> {
    pub trusted_server: BidTrustedServerExt<'a>,
}

impl ToExt for BidExt<'_> {}

#[derive(Debug, Serialize)]
pub struct BidTrustedServerExt<'a> {
    pub renderer: &'a BidRenderer,
}

#[derive(Debug, Serialize)]
pub struct ResponseExt {
    pub orchestrator: OrchestratorExt,
    /// Optional request-scoped trace transport under its own namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_server: Option<TraceResponseExt>,
}

impl ToExt for ResponseExt {}

/// Request-scoped trace data beside ordinary orchestration metadata.
///
/// The closed [`crate::trace::TraceAuctionTransportV1`] contains bounded evidence
/// or its exclusive unavailable marker; provider payloads never use this type.
#[derive(Debug, Serialize)]
pub struct TraceResponseExt {
    /// Checked evidence or its fixed projection-failure transport envelope.
    pub trace_auction: crate::trace::TraceAuctionTransportV1,
}

#[cfg(test)]
mod tests {
    use core::any::TypeId;

    use super::*;
    use crate::auction::types::OrchestratorExt;

    #[test]
    fn openrtb_shared_types_request_has_upstream_type_identity() {
        assert_eq!(
            TypeId::of::<OpenRtbRequest>(),
            TypeId::of::<auctioneer_openrtb::types::bid_request::BidRequest>(),
            "should use the shared request type in default builds"
        );
    }

    #[test]
    fn openrtb_shared_types_identity_entities_have_upstream_type_identity() {
        assert_eq!(
            TypeId::of::<OpenRtbEid>(),
            TypeId::of::<auctioneer_openrtb::types::user::Eid>(),
            "should use the shared EID type"
        );
        assert_eq!(
            TypeId::of::<OpenRtbUid>(),
            TypeId::of::<auctioneer_openrtb::types::user::EidUid>(),
            "should use the shared UID type"
        );
    }

    #[test]
    fn openrtb_shared_types_response_entities_have_upstream_type_identity() {
        assert_eq!(
            TypeId::of::<OpenRtbResponse>(),
            TypeId::of::<auctioneer_openrtb::types::bid_response::BidResponse>(),
            "should use the shared response type in default builds"
        );
        assert_eq!(
            TypeId::of::<OpenRtbBid>(),
            TypeId::of::<auctioneer_openrtb::types::bid_response::Bid>(),
            "should use the shared bid type"
        );
        assert_eq!(
            TypeId::of::<SeatBid>(),
            TypeId::of::<auctioneer_openrtb::types::bid_response::SeatBid>(),
            "should use the shared seat type"
        );
    }

    #[test]
    fn openrtb_shared_types_response_currency_preserves_omission_and_value() {
        for populated in [false, true] {
            let mut response = auctioneer_openrtb::types::bid_response::BidResponse {
                id: "auction-1".to_owned(),
                ..Default::default()
            };
            if populated {
                response
                    .seatbid
                    .push(auctioneer_openrtb::types::bid_response::SeatBid {
                        seat: "bidder-a".to_owned(),
                        bid: vec![auctioneer_openrtb::types::bid_response::Bid {
                            id: "bid-1".to_owned(),
                            impid: "slot-1".to_owned(),
                            price: 1.25,
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
            }
            let omitted = serde_json::to_value(&response).expect("should serialize response");
            assert!(
                omitted.get("cur").is_none(),
                "should omit unspecified currency"
            );
            response.cur = "USD".to_owned();
            let explicit = serde_json::to_value(&response).expect("should serialize currency");
            assert_eq!(explicit["cur"], "USD", "should preserve explicit currency");
            assert_eq!(
                explicit.get("seatbid"),
                omitted.get("seatbid"),
                "should preserve bids"
            );
        }
    }

    #[test]
    fn openrtb_shared_types_preserves_openrtb_26_privacy_dooh_and_refresh_fields() {
        let payload = serde_json::json!({
            "id": "request-1",
            "imp": [
                {
                    "id": "imp-1",
                    "banner": {
                        "w": 300_i32,
                        "h": 250_i32
                    },
                    "qty": {
                        "multiplier": 14.2_f64,
                        "sourcetype": 1_i32,
                        "vendor": "measurement.example"
                    },
                    "dt": 1_735_689_600_000.0_f64,
                    "refresh": {
                        "refsettings": [
                            {
                                "reftype": 1_i32,
                                "minint": 30_i32
                            }
                        ],
                        "count": 2_i32
                    },
                    "video": {
                        "mimes": ["video/mp4"],
                        "durfloors": [
                            {
                                "mindur": 1_i32,
                                "bidfloor": 5.0_f64
                            }
                        ]
                    }
                }
            ],
            "dooh": {
                "id": "screen-group-1",
                "venuetype": ["retail"],
                "venuetypetax": 1_i32,
                "domain": "inventory.example"
            },
            "regs": {
                "gpp": "DBABMA~CPXxRfAPXxRfAAfKABENB-CgAAAAAAAAAAYgAAAAAAAA",
                "gpp_sid": [7_i32],
                "gdpr": 1_i32
            },
            "acat": ["IAB1"]
        });

        let bid_request: OpenRtbRequest =
            serde_json::from_value(payload.clone()).expect("should deserialize OpenRTB 2.6 fields");
        let serialized =
            serde_json::to_value(&bid_request).expect("should serialize OpenRTB 2.6 fields");

        assert_eq!(
            serialized["regs"]["gpp"], payload["regs"]["gpp"],
            "should preserve regs.gpp"
        );
        assert_eq!(
            serialized["regs"]["gpp_sid"], payload["regs"]["gpp_sid"],
            "should preserve regs.gpp_sid"
        );
        assert_eq!(
            serialized["regs"]["gdpr"], payload["regs"]["gdpr"],
            "should preserve regs.gdpr"
        );
        assert_eq!(
            serialized["acat"], payload["acat"],
            "should preserve bidrequest.acat"
        );
        assert_eq!(
            serialized["dooh"], payload["dooh"],
            "should preserve bidrequest.dooh"
        );
        assert_eq!(
            serialized["imp"][0]["qty"], payload["imp"][0]["qty"],
            "should preserve imp.qty"
        );
        assert_eq!(
            serialized["imp"][0]["dt"], payload["imp"][0]["dt"],
            "should preserve imp.dt"
        );
        assert_eq!(
            serialized["imp"][0]["refresh"], payload["imp"][0]["refresh"],
            "should preserve imp.refresh"
        );
        assert_eq!(
            serialized["imp"][0]["video"]["durfloors"], payload["imp"][0]["video"]["durfloors"],
            "should preserve video.durfloors"
        );
    }

    #[test]
    fn openrtb_shared_types_bid_extension_preserves_selected_json_shapes() {
        for key in ["prebid", "origbidcpm", "origbidcur", "host_selected"] {
            for value in [
                Value::Null,
                serde_json::json!(true),
                serde_json::json!(1.25),
                serde_json::json!("selected"),
                serde_json::json!([1, null]),
                serde_json::json!({"targeting": {"key": "value"}}),
            ] {
                let response = OpenRtbBid {
                    id: "bid-1".to_owned(),
                    impid: "slot-1".to_owned(),
                    price: 1.25,
                    ext: Some(bid_extension(Map::from_iter([(
                        key.to_owned(),
                        value.clone(),
                    )]))),
                    ..Default::default()
                };
                let encoded =
                    serde_json::to_string(&response).expect("should serialize selected extension");
                let wire: Value = serde_json::from_str(&encoded).expect("should decode output");
                assert_eq!(
                    wire["ext"],
                    serde_json::json!({key: value}),
                    "should preserve selected extension shape"
                );
                assert_eq!(
                    encoded.matches(&format!("\"{key}\":")).count(),
                    1,
                    "should emit each selected key exactly once"
                );
            }
        }
        let bid = OpenRtbBid {
            id: "bid-1".to_owned(),
            impid: "slot-1".to_owned(),
            price: 1.25,
            ..Default::default()
        };
        let wire = serde_json::to_value(bid).expect("should serialize bid without extensions");
        assert!(wire.get("ext").is_none(), "should retain absent extension");
    }

    #[test]
    fn openrtb_response_round_trips_with_struct_literals() {
        let bid = OpenRtbBid {
            id: "bidder-a-slot-1".to_owned(),
            impid: "slot-1".to_owned(),
            price: 1.25,
            adm: Some("<div>Test Creative HTML</div>".to_owned()),
            crid: Some("bidder-a-creative".to_owned()),
            w: Some(300),
            h: Some(250),
            other: Map::from_iter([("adomain".to_owned(), serde_json::json!(["example.com"]))]),
            ..Default::default()
        };

        let seatbid = SeatBid {
            seat: "bidder-a".to_owned(),
            bid: vec![bid],
            ..Default::default()
        };

        let ext = ResponseExt {
            trusted_server: None,
            orchestrator: OrchestratorExt {
                strategy: "parallel_only".to_owned(),
                providers: 2,
                total_bids: 3,
                time_ms: 12,
                provider_details: vec![],
                dropped_winner_count: 0,
                dropped_winner_reasons: Default::default(),
            },
        }
        .to_ext();

        let response = OpenRtbResponse {
            id: "auction-1".to_owned(),
            seatbid: vec![seatbid],
            ext: ext.map(Value::Object),
            ..Default::default()
        };

        let serialized = serde_json::to_value(&response).expect("should serialize");
        let expected = serde_json::json!({
            "id": "auction-1",
            "seatbid": [{
                "seat": "bidder-a",
                "bid": [{
                    "id": "bidder-a-slot-1",
                    "impid": "slot-1",
                    "price": 1.25,
                    "adm": "<div>Test Creative HTML</div>",
                    "crid": "bidder-a-creative",
                    "w": 300,
                    "h": 250,
                    "adomain": ["example.com"]
                }]
            }],
            "ext": {
                "orchestrator": {
                    "strategy": "parallel_only",
                    "providers": 2,
                    "total_bids": 3,
                    "time_ms": 12,
                    "provider_details": []
                }
            }
        });

        assert_eq!(serialized, expected);
    }

    #[test]
    fn regs_serializes_dual_placement_consent_fields() {
        // Mirror the production pattern: build ext, then duplicate into top-level.
        let ext = RegsExt {
            gdpr: Some(1),
            us_privacy: Some("1YNN".to_owned()),
            gpp: Some("DBACNY~CPXxRfA".to_owned()),
            gpp_sid: Some(vec![2, 6]),
        };
        let regs = Regs {
            coppa: None,
            gdpr: Some(1),
            us_privacy: ext.us_privacy.clone(),
            gpp: ext.gpp.clone(),
            gpp_sid: ext.gpp_sid.clone(),
            ext: ext.to_ext().map(regs_extension),
            ..Default::default()
        };

        let serialized = serde_json::to_value(&regs).expect("should serialize");
        // Top-level fields
        assert_eq!(serialized["gdpr"], 1, "top-level gdpr should be 1");
        assert_eq!(
            serialized["us_privacy"], "1YNN",
            "top-level us_privacy should match"
        );
        assert_eq!(
            serialized["gpp"], "DBACNY~CPXxRfA",
            "top-level gpp should match"
        );
        assert_eq!(
            serialized["gpp_sid"],
            serde_json::json!([2, 6]),
            "top-level gpp_sid should match"
        );
        // ext-based fields (Prebid reads these)
        let ext = &serialized["ext"];
        assert_eq!(ext["gdpr"], 1, "ext gdpr should mirror top-level");
        assert_eq!(
            ext["us_privacy"], "1YNN",
            "ext us_privacy should mirror top-level"
        );
        assert_eq!(
            ext["gpp"], "DBACNY~CPXxRfA",
            "ext gpp should mirror top-level"
        );
        assert_eq!(
            ext["gpp_sid"],
            serde_json::json!([2, 6]),
            "ext gpp_sid should mirror top-level"
        );
    }

    #[test]
    fn regs_serializes_not_applicable_gpp_sid_sentinel() {
        let ext = RegsExt {
            gpp: Some("DBACNY~CPXxRfA".to_owned()),
            gpp_sid: Some(vec![-1]),
            ..Default::default()
        };
        let regs = Regs {
            coppa: None,
            gdpr: None,
            us_privacy: None,
            gpp: ext.gpp.clone(),
            gpp_sid: ext.gpp_sid.clone(),
            ext: ext.to_ext().map(regs_extension),
            ..Default::default()
        };

        let serialized = serde_json::to_value(&regs).expect("should serialize");
        assert_eq!(
            serialized["gpp_sid"],
            serde_json::json!([-1]),
            "should serialize -1 sentinel in top-level regs.gpp_sid"
        );
        assert_eq!(
            serialized["ext"]["gpp_sid"],
            serde_json::json!([-1]),
            "should mirror -1 sentinel in regs.ext.gpp_sid"
        );
    }

    #[test]
    fn regs_omits_none_fields() {
        let regs = Regs::default();
        let serialized = serde_json::to_value(&regs).expect("should serialize");
        let obj = serialized.as_object().expect("should be object");
        assert!(
            obj.is_empty(),
            "all-None regs should serialize as empty object"
        );
    }

    #[test]
    fn regs_ext_omits_none_fields() {
        let ext = RegsExt::default();
        let serialized = serde_json::to_value(&ext).expect("should serialize");
        let obj = serialized.as_object().expect("should be object");
        assert!(
            obj.is_empty(),
            "all-None RegsExt should serialize as empty object"
        );
    }

    #[test]
    fn user_serializes_dual_placement_consent() {
        let user = User {
            id: Some("user-1".to_owned()),
            consent: Some("CPXxGfAPXxGfA".to_owned()),
            ext: UserExt {
                consent: Some("CPXxGfAPXxGfA".to_owned()),
                consented_providers_settings: Some(ConsentedProvidersSettings {
                    consented_providers: Some("2~2628.2316~dv.".to_owned()),
                }),
            }
            .to_ext()
            .map(user_extension),
            ..Default::default()
        };

        let serialized = serde_json::to_value(&user).expect("should serialize");
        assert_eq!(
            serialized["consent"], "CPXxGfAPXxGfA",
            "top-level user.consent should be set"
        );
        assert_eq!(
            serialized["ext"]["consent"], "CPXxGfAPXxGfA",
            "user.ext.consent should mirror top-level"
        );
        assert_eq!(
            serialized["ext"]["ConsentedProvidersSettings"]["consented_providers"],
            "2~2628.2316~dv.",
            "AC string should be present"
        );
    }

    #[test]
    fn user_omits_consent_when_none() {
        let user = User {
            id: Some("user-1".to_owned()),
            consent: None,
            ext: None,
            ..Default::default()
        };

        let serialized = serde_json::to_value(&user).expect("should serialize");
        assert!(
            serialized.get("consent").is_none(),
            "consent should be omitted when None"
        );
    }

    #[test]
    fn eid_serializes_eid_level_fields_only_when_present() {
        let plain = Eid::new("ids.example.com", vec![]);
        assert_eq!(
            serde_json::to_value(&plain).expect("should serialize"),
            serde_json::json!({ "source": "ids.example.com", "uids": [] }),
            "should omit absent EID-level fields"
        );
        let full = Eid {
            inserter: Some("inserter.example.com".to_owned()),
            matcher: Some("matcher.example.com".to_owned()),
            mm: Some(3),
            ext: Some(serde_json::json!({ "k": 1 })),
            ..Eid::new("ids.example.com", vec![])
        };
        let value = serde_json::to_value(&full).expect("should serialize");
        assert_eq!(
            value["inserter"],
            serde_json::json!("inserter.example.com"),
            "should write inserter"
        );
        assert_eq!(value["mm"], serde_json::json!(3), "should write mm");
        let back: Eid = serde_json::from_value(value).expect("should accept EID-level fields");
        assert_eq!(
            back.matcher.as_deref(),
            Some("matcher.example.com"),
            "should read matcher"
        );
    }

    #[test]
    fn eid_converts_to_openrtb_26_eid() {
        let eid = Eid {
            inserter: Some("inserter.example.com".to_owned()),
            matcher: Some("matcher.example.com".to_owned()),
            mm: Some(3),
            ext: Some(serde_json::json!({ "k": 1 })),
            ..Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "fictional-uid".to_owned(),
                    atype: Some(571_187),
                    ext: Some(serde_json::json!({ "stype": "ppuid" })),
                }],
            )
        };

        let converted = OpenRtbEid::from(&eid);

        assert_eq!(
            serde_json::to_value(&converted).expect("should serialize converted EID"),
            serde_json::to_value(&eid).expect("should serialize EID"),
            "should carry every EID and UID field unchanged"
        );
    }

    #[test]
    fn eid_conversion_drops_non_object_extensions() {
        let eid = Eid {
            ext: Some(serde_json::json!("not-an-object")),
            ..Eid::new(
                "ids.example.com",
                vec![Uid {
                    id: "fictional-uid".to_owned(),
                    atype: None,
                    ext: Some(serde_json::json!([1, 2])),
                }],
            )
        };

        let converted = OpenRtbEid::from(&eid);

        assert_eq!(
            serde_json::to_value(&converted).expect("should serialize converted EID"),
            serde_json::json!({ "source": "ids.example.com", "uids": [{ "id": "fictional-uid" }] }),
            "should drop extensions OpenRTB requires to be objects"
        );
    }

    #[test]
    fn eid_serializes_correctly() {
        let eid = Eid::new(
            "id5-sync.com".to_owned(),
            vec![Uid {
                id: "ID5-abc123".to_owned(),
                atype: Some(1),
                ext: None,
            }],
        );

        let serialized = serde_json::to_value(&eid).expect("should serialize");
        assert_eq!(serialized["source"], "id5-sync.com", "source should match");
        assert_eq!(
            serialized["uids"][0]["id"], "ID5-abc123",
            "uid id should match"
        );
        assert_eq!(serialized["uids"][0]["atype"], 1, "atype should be 1");
        assert!(
            serialized["uids"][0].get("ext").is_none(),
            "ext should be omitted when None"
        );
    }

    #[test]
    fn eid_serializes_vendor_specific_atype() {
        let eid = Eid::new(
            "google.com".to_owned(),
            vec![Uid {
                id: "pair-id".to_owned(),
                atype: Some(571187),
                ext: None,
            }],
        );

        let serialized = serde_json::to_value(&eid).expect("should serialize");

        assert_eq!(
            serialized["uids"][0]["atype"], 571187,
            "should preserve PAIR's vendor-specific atype"
        );
    }
}
