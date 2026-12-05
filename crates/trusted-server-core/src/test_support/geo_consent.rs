//! Geo-to-consent cases shared by application-path adapter runners.
//!
//! The hook receives raw source inputs, never a jurisdiction or decoded consent.
//! It must execute the real router and finalizer, consume the response, and
//! return actual response headers and requests received by its bidder transport.

use super::identity_conformance::RecordingStore;
use crate::ec::kv::KvIdentityGraph;
use crate::ec::normalize_ec_id_for_kv;
use futures::executor::block_on;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};

use super::identity_conformance::{IdentityJar, tcf_consent_cookie, tcf_purposes_cookie};
use crate::settings::Settings;

static GRANTED: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| tcf_purposes_cookie(true, false));
static DENIED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| tcf_consent_cookie(false));

/// Local geo producer state to exercise through the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize)]
pub enum Source {
    /// The configured producer receives country/subdivision input.
    Located,
    /// A forged source on an untrusted hop.
    Untrusted,
    /// A selected provider reports failure.
    Error,
    /// No geo provider is selected (native only).
    Unselected,
}

/// Expected current policy, independent of the implementation under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum Policy {
    /// GDPR opt-in.
    Gdpr,
    /// US state rules requiring a usable signal, including the country-only
    /// fallback for a missing or unreadable subdivision.
    UsState,
    /// A known location outside configured regulated jurisdictions.
    NonRegulated,
    /// No usable trusted location.
    Unknown,
}

/// One row of the shared location table.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct Location {
    /// Stable case name.
    pub name: &'static str,
    /// Raw producer country, including deliberately invalid values.
    pub country: Option<&'static str>,
    /// Raw producer subdivision.
    pub region: Option<&'static str>,
    /// Producer outcome/trust control.
    pub source: Source,
    /// Independently specified policy expectation.
    pub policy: Policy,
    /// Fastly expectation when its local producer differs from protected `CloudFront`.
    #[serde(default)]
    pub fastly_policy: Option<Policy>,
    /// Fastly retains the country but drops this malformed subdivision.
    #[serde(default)]
    pub fastly_drop_region: bool,
}

/// Shared locations. US without a readable subdivision uses the strict US rules.
pub static LOCATIONS: std::sync::LazyLock<Vec<Location>> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("fixtures/geo-consent.json"))
        .expect("should parse shared geo cases")
});

/// Consent signals sent through the actual request parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// No signal.
    None,
    /// Effective TCF Purpose 1.
    Purpose1,
    /// TCF without Purpose 1.
    Denied,
    /// GPP containing current TCF and US Privacy sections.
    GppTcf,
    /// GPP section 7 with US sale allowed.
    GppUs,
    /// GPP section 9 with US sale opted out.
    GppOptOut,
    /// US Privacy without sale opt-out.
    UsPrivacy,
    /// Global Privacy Control.
    Gpc,
}

impl Signal {
    /// Raw cookies to exercise extraction and forwarding.
    #[must_use]
    pub fn cookie(self) -> String {
        match self {
            Self::Purpose1 => GRANTED.clone(),
            Self::Denied => DENIED.clone(),
            Self::GppTcf => format!(
                "__gpp=DBACNY~{}~1YNN; __gpp_sid=2,6",
                GRANTED.trim_start_matches("euconsent-v2=")
            ),
            Self::GppUs => "__gpp=DBABLA~BVQqAAAAAgA.QA; __gpp_sid=7".to_owned(),
            Self::GppOptOut => "__gpp=DBABRg~BVVVVVVVVWA.AA; __gpp_sid=9".to_owned(),
            Self::UsPrivacy => "us_privacy=1YNN".to_owned(),
            Self::None | Self::Gpc => String::new(),
        }
    }

    fn grants_storage(self) -> bool {
        matches!(self, Self::Purpose1 | Self::GppTcf)
    }
}

/// Actual application entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Publisher document navigation, including SSAT.
    Document,
    /// Read-only EC endpoint.
    EcGet,
    /// Same-origin EC consent snapshot endpoint.
    EcPost,
    /// Programmatic server-side auction.
    Auction,
    /// Publisher asset request.
    Asset,
    /// Publisher API request.
    Api,
}

/// Raw input for the adapter hook.
pub struct Exchange<'a> {
    /// Producer row; never inject its expected policy into the application.
    pub location: Location,
    /// Consent representation to put on the request.
    pub signal: Signal,
    /// Route and Fetch Metadata to exercise.
    pub kind: Kind,
    /// Previously issued identity to replay.
    pub ec: Option<&'a str>,
}

impl Exchange<'_> {
    /// HTTP method and path for this entry point.
    #[must_use]
    pub fn target(&self) -> (Method, &'static str) {
        match self.kind {
            Kind::Document => (Method::GET, "/article"),
            Kind::EcGet => (Method::GET, "/_ts/api/v1/ec"),
            Kind::EcPost => (Method::POST, "/_ts/api/v1/ec"),
            Kind::Auction => (Method::POST, "/auction"),
            Kind::Asset => (Method::GET, "/image.png"),
            Kind::Api => (Method::GET, "/api/example"),
        }
    }

    /// Raw request headers, including same-origin proof for EC POST.
    #[must_use]
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut cookie = self.signal.cookie();
        if let Some(ec) = self.ec {
            cookie.push_str(&format!("; ts-ec={ec}"));
        }
        let mut headers = vec![
            ("host", "publisher.example.com".to_owned()),
            (
                "user-agent",
                "Mozilla/5.0 AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36".to_owned(),
            ),
            ("cookie", cookie),
            ("origin", "https://publisher.example.com".to_owned()),
            ("content-type", "application/json".to_owned()),
            ("sec-fetch-site", "same-origin".to_owned()),
        ];
        if self.kind == Kind::Document {
            headers.extend([
                ("sec-fetch-dest", "document".to_owned()),
                ("sec-fetch-mode", "navigate".to_owned()),
                ("accept", "text/html".to_owned()),
            ]);
        }
        if self.signal == Signal::Gpc {
            headers.push(("sec-gpc", "1".to_owned()));
        }
        headers
    }

    /// Independent expectation for actual bidder dispatch by this request.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// if exchange.expects_dispatch() {
    ///     bids.push(local_bidder.receive());
    /// }
    /// ```
    #[must_use]
    pub fn expects_dispatch(&self) -> bool {
        self.signal != Signal::Denied
            && (self.signal.grants_storage()
                || !matches!(self.location.policy, Policy::Gdpr | Policy::Unknown))
            && matches!(self.kind, Kind::Auction | Kind::Document)
    }

    /// Wire body for the selected route.
    #[must_use]
    pub fn body(&self) -> String {
        if self.kind == Kind::Auction {
            json!({"adUnits":[{"code":"example-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]}).to_string()
        } else if self.kind == Kind::EcPost {
            json!({}).to_string()
        } else {
            String::new()
        }
    }
}

/// Outside observations after consuming the complete finalized response.
pub struct Observed {
    /// Actual HTTP status.
    pub status: StatusCode,
    /// Actual finalized response headers, including every Set-Cookie.
    pub headers: HeaderMap,
    /// `OpenRTB` bodies actually received by the bidder transport.
    pub bids: Vec<Value>,
}

/// The runner the shared geo consent matrix drives; Axum and Fastly implement it.
pub trait Adapter {
    /// Drives real middleware, routing, source resolution and finalization.
    fn exchange(&mut self, request: &Exchange<'_>) -> Observed;
    /// Inspects authoritative storage, which has no response-header signal.
    fn record_is_live(&self, identity: &str) -> bool;
}

/// Reads the recording store after a completed response.
///
/// This is the suite's internal observation: cookie retention alone cannot
/// distinguish a live record from a silent tombstone.
///
/// # Panics
/// Panics if the fixture store cannot be read.
#[must_use]
pub fn record_is_live(store: &RecordingStore, identity: &str) -> bool {
    block_on(KvIdentityGraph::new(store.clone()).get(&normalize_ec_id_for_kv(identity)))
        .expect("should inspect authoritative fixture record")
        .is_some_and(|(record, _)| record.consent.ok)
}

/// Configures identical actual bidder and HTML slot behavior on each runner.
///
/// # Panics
/// Panics if the static fictional configuration is invalid.
pub fn configure(settings: &mut Settings) {
    settings.consent.check_expiration = false;
    settings.auction = serde_json::from_value(json!({"enabled":true,"providers":{"example-bidder":{"protocol":"openrtb-2.6","profile":"standard","endpoint":BIDDER,"routing":"all_eligible"}}})).expect("should configure capturing bidder");
    settings.creative_opportunities = Some(serde_json::from_value(json!({"gam_network_id":"12345","slot":[{"id":"example-slot","page_patterns":["/*"],"formats":[{"width":300,"height":250,"media_type":"banner"}]}]})).expect("should configure HTML auction slot"));
}

/// Fictional bidder transport destination.
pub const BIDDER: &str = "https://bidder.example.com/bid";

fn cookies(response: &Observed) -> Vec<String> {
    response
        .headers
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().expect("should decode cookie").to_owned())
        .filter(|value| value.starts_with("ts-ec="))
        .collect()
}

/// Executes the shared matrix with independent policy expectations.
///
/// `canonical` selects the current protected Axum profile (`true`) or Fastly
/// profile (`false`), including casing and table-specified producer projections.
/// Expectations are applied after exchange; the adapter always receives raw input.
/// `unselected` is false on Fastly, whose local lookup has no provider selector.
///
/// # Panics
/// Panics on a violated application-path expectation.
pub fn verify(adapter: &mut impl Adapter, canonical: bool, unselected: bool) {
    for &location in LOCATIONS.iter() {
        if location.source == Source::Unselected && !unselected {
            continue;
        }
        for signal in [
            Signal::None,
            Signal::Purpose1,
            Signal::Denied,
            Signal::GppTcf,
            Signal::GppUs,
            Signal::GppOptOut,
            Signal::UsPrivacy,
            Signal::Gpc,
        ] {
            for kind in [
                Kind::Document,
                Kind::EcGet,
                Kind::EcPost,
                Kind::Auction,
                Kind::Asset,
                Kind::Api,
            ] {
                for returning in [false, true] {
                    let identity = returning.then(|| seed_identity(adapter));
                    verify_exchange(
                        adapter,
                        &Exchange {
                            location,
                            signal,
                            kind,
                            ec: identity.as_deref(),
                        },
                        canonical,
                    );
                }
            }
        }
    }
}

fn seed_identity(adapter: &mut impl Adapter) -> String {
    let seed = adapter.exchange(&Exchange {
        location: *LOCATIONS
            .iter()
            .find(|location| location.name == "jp")
            .expect("should have non-regulated seed case"),
        signal: Signal::None,
        kind: Kind::EcPost,
        ec: None,
    });
    let identity = cookies(&seed)
        .first()
        .expect("should issue seed EC")
        .split(';')
        .next()
        .expect("should have cookie pair")
        .trim_start_matches("ts-ec=")
        .to_owned();
    assert!(
        adapter.record_is_live(&identity),
        "should persist live seed before replay"
    );
    identity
}

fn verify_exchange(adapter: &mut impl Adapter, request: &Exchange<'_>, canonical: bool) {
    let observed = adapter.exchange(request);
    // Expected producer projection is applied only after the real exchange.
    // Never pass these expectations into ingress or application services.
    let mut expected = Exchange { ..*request };
    if !canonical {
        expected.location.policy = request
            .location
            .fastly_policy
            .unwrap_or(request.location.policy);
        if request.location.fastly_drop_region {
            expected.location.region = None;
        }
    }
    let request = &expected;
    let context = format!(
        "{} {:?} {:?} returning={}",
        request.location.name,
        request.signal,
        request.kind,
        request.ec.is_some()
    );
    assert!(
        !observed.status.is_server_error(),
        "should not fail request: {context}"
    );
    assert!(
        observed.status.is_success(),
        "should accept request: {context}, status={}",
        observed.status
    );
    verify_identity(adapter, request, &observed, &context);
    verify_dispatch(request, &observed, &context);
    verify_geo(request, &observed, canonical, &context);
}

fn verify_identity(
    adapter: &impl Adapter,
    request: &Exchange<'_>,
    observed: &Observed,
    context: &str,
) {
    let location = request.location;
    let signal = request.signal;
    let kind = request.kind;
    let identity = request.ec;
    let returning = identity.is_some();
    // An explicit refusal withdraws a held EC outside GDPR too, including in
    // non-regulated and unknown jurisdictions; a missing signal never does.
    let refusal = matches!(signal, Signal::Denied | Signal::Gpc | Signal::GppOptOut);
    let withdrawal = returning
        && match location.policy {
            Policy::Gdpr => signal == Signal::Denied,
            Policy::UsState | Policy::NonRegulated | Policy::Unknown => refusal,
        };
    // EC GET is read-only and does not run identity finalization.
    let withdrawal = withdrawal && kind != Kind::EcGet;
    let allowed = match location.policy {
        Policy::Gdpr => signal.grants_storage(),
        Policy::UsState => {
            signal.grants_storage() || matches!(signal, Signal::GppUs | Signal::UsPrivacy)
        }
        Policy::NonRegulated => !refusal,
        Policy::Unknown => false,
    };
    let ec = cookies(observed);
    let mut jar = IdentityJar(identity.map(str::to_owned));
    jar.apply_cookies(&ec);
    if withdrawal {
        assert!(
            !ec.is_empty() && jar.0.is_none(),
            "should apply jurisdiction-specific withdrawal: {context}; cookies={ec:?}"
        );
    } else if returning {
        assert_eq!(
            jar.0.as_deref(),
            identity,
            "should retain the reader's cookie: {context}; cookies={ec:?}"
        );
    } else {
        assert_eq!(
            jar.0.is_some(),
            allowed && matches!(kind, Kind::Document | Kind::EcPost),
            "should gate EC creation: {context}; cookies={ec:?}"
        );
    }
    if let Some(identity) = identity {
        assert_eq!(
            adapter.record_is_live(identity),
            !withdrawal,
            "should preserve or withdraw authoritative record: {context}"
        );
    }
}

/// Checks the shared auction admission, geo and privacy expectations.
///
/// The caller supplies finalized response headers and bidder bodies captured
/// from its actual transport. Process runners can share the matrix's oracle
/// while retaining independent runtime and bidder observation.
///
/// # Panics
/// Panics unless this is an auction exchange or an expectation is violated.
///
/// # Examples
///
/// ```ignore
/// verify_auction(&exchange, &captured_response, true);
/// ```
pub fn verify_auction(request: &Exchange<'_>, observed: &Observed, canonical: bool) {
    assert_eq!(
        request.kind,
        Kind::Auction,
        "should verify an auction exchange"
    );
    let context = format!(
        "process {} {:?} {:?}",
        request.location.name, request.signal, request.kind
    );
    assert_eq!(
        observed.status,
        StatusCode::OK,
        "should accept auction: {context}"
    );
    verify_dispatch(request, observed, &context);
    verify_geo(request, observed, canonical, &context);
}

fn verify_dispatch(request: &Exchange<'_>, observed: &Observed, context: &str) {
    assert_eq!(
        observed.bids.len(),
        usize::from(request.expects_dispatch()),
        "should gate actual bidder dispatch: {context}"
    );
}

fn verify_geo(request: &Exchange<'_>, observed: &Observed, canonical: bool, context: &str) {
    let location = request.location;
    let located = location.policy != Policy::Unknown;
    let expected_country = location.country.map(|value| {
        if canonical {
            value.to_ascii_uppercase()
        } else {
            value.to_owned()
        }
    });
    let expected_region = location.region.map(|value| {
        if canonical {
            value.to_ascii_uppercase()
        } else {
            value.to_owned()
        }
    });
    assert_eq!(
        observed
            .headers
            .get("x-geo-info-available")
            .and_then(|value| value.to_str().ok()),
        Some(if located { "true" } else { "false" }),
        "should report managed availability: {context}"
    );
    for name in ["country", "region"] {
        let expected = if !located {
            None
        } else if name == "country" {
            expected_country.as_deref()
        } else {
            expected_region.as_deref()
        };
        assert_eq!(
            observed
                .headers
                .get(format!("x-geo-{name}"))
                .and_then(|value| value.to_str().ok()),
            expected,
            "should report same producer {name}: {context}"
        );
    }
    for bid in &observed.bids {
        assert_eq!(
            bid["device"]["geo"]["country"].as_str(),
            located.then_some(expected_country.as_deref()).flatten(),
            "should export same country: {context}"
        );
        assert_eq!(
            bid["device"]["geo"]["region"].as_str(),
            located.then_some(expected_region.as_deref()).flatten(),
            "should export same subdivision: {context}"
        );
        verify_privacy_fields(bid, location, request.signal, context);
    }
}

fn verify_privacy_fields(bid: &Value, location: Location, signal: Signal, context: &str) {
    if signal.grants_storage() {
        assert_eq!(
            bid["regs"]["gdpr"],
            json!(1),
            "should forward effective EU consent: {context}"
        );
    }
    if matches!(signal, Signal::GppUs | Signal::GppOptOut | Signal::GppTcf) {
        let raw = signal.cookie();
        let gpp = raw
            .trim_start_matches("__gpp=")
            .split(';')
            .next()
            .expect("should have GPP");
        assert_eq!(
            bid["regs"]["gpp"],
            json!(gpp),
            "should forward GPP: {context}"
        );
        assert_eq!(
            bid["regs"]["gpp_sid"],
            if signal == Signal::GppTcf {
                json!([2, 6])
            } else if signal == Signal::GppUs {
                json!([7])
            } else {
                json!([9])
            },
            "should forward relevant GPP sections: {context}"
        );
    }
    if !signal.grants_storage() {
        let expected = if signal == Signal::None {
            Value::Null
        } else {
            json!(0)
        };
        assert_eq!(
            bid["regs"]["gdpr"], expected,
            "should forward current non-GDPR regs semantics: {context}"
        );
    }
    if signal == Signal::Gpc {
        assert_eq!(
            bid["regs"]["us_privacy"],
            if location.policy == Policy::UsState {
                json!("1YYN")
            } else {
                Value::Null
            },
            "should synthesize US Privacy only for applicable GPC jurisdiction: {context}"
        );
    }
    if signal == Signal::UsPrivacy {
        assert_eq!(
            bid["regs"]["us_privacy"],
            json!("1YNN"),
            "should forward US Privacy: {context}"
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::consent::{RawConsentSignals, build_context_from_signals};
    use std::panic::catch_unwind;

    const IDENTITY: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.Ab1234";

    struct LiveRecord;

    impl Adapter for LiveRecord {
        fn exchange(&mut self, _: &Exchange<'_>) -> Observed {
            unreachable!("should inspect supplied observations only")
        }

        fn record_is_live(&self, _: &str) -> bool {
            true
        }
    }

    fn request(returning: bool) -> Exchange<'static> {
        Exchange {
            location: *LOCATIONS
                .iter()
                .find(|row| row.name == "jp")
                .expect("should find non-regulated location"),
            signal: Signal::None,
            kind: Kind::Document,
            ec: returning.then_some(IDENTITY),
        }
    }

    fn observed(cookies: &[String]) -> Observed {
        let mut headers = HeaderMap::new();
        for cookie in cookies {
            headers.append("set-cookie", cookie.parse().expect("should encode cookie"));
        }
        Observed {
            status: StatusCode::OK,
            headers,
            bids: Vec::new(),
        }
    }

    #[test]
    fn geo_grants_only_purpose_one_in_standalone_and_gpp() {
        for signal in [Signal::Purpose1, Signal::GppTcf] {
            let cookie = signal.cookie();
            let signals = if signal == Signal::Purpose1 {
                RawConsentSignals {
                    raw_tc_string: Some(cookie.trim_start_matches("euconsent-v2=").to_owned()),
                    ..RawConsentSignals::default()
                }
            } else {
                RawConsentSignals {
                    raw_gpp_string: Some(
                        cookie
                            .trim_start_matches("__gpp=")
                            .split(';')
                            .next()
                            .expect("should have GPP")
                            .to_owned(),
                    ),
                    raw_gpp_sid: Some("2,6".to_owned()),
                    ..RawConsentSignals::default()
                }
            };
            let context = build_context_from_signals(&signals);
            let tcf = context
                .tcf
                .as_ref()
                .or_else(|| context.gpp.as_ref().and_then(|gpp| gpp.eu_tcf.as_ref()))
                .expect("should deliver effective TCF through the production decoder");
            assert!(
                tcf.has_purpose_consent(1),
                "should grant storage for {signal:?}"
            );
            assert!(
                !tcf.has_purpose_consent(4),
                "should exercise Purpose 1 alone for {signal:?}"
            );
        }
        let identity_cookie = tcf_consent_cookie(true);
        let identity_tcf = crate::consent::tcf::decode_tc_string(
            identity_cookie.trim_start_matches("euconsent-v2="),
        )
        .expect("should decode identity fixture");
        assert!(
            identity_tcf.has_purpose_consent(4),
            "should preserve identity suite EID consent"
        );
    }

    #[test]
    fn geo_identity_rejects_expired_cookie_with_live_record() {
        for returning in [false, true] {
            for expiry in [
                "Max-Age=-1",
                "Max-Age=0",
                "Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            ] {
                let observation = observed(&[format!("ts-ec={IDENTITY}; {expiry}")]);
                let rejected = catch_unwind(|| {
                    verify_identity(
                        &LiveRecord,
                        &request(returning),
                        &observation,
                        "expiry control",
                    )
                });
                let panic =
                    rejected.expect_err("should reject browser deletion despite live record");
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .expect("should explain the rejected observation");
                assert!(
                    message.contains(if returning {
                        "should retain the reader's cookie"
                    } else {
                        "should gate EC creation"
                    }),
                    "should reject the cookie state rather than an unrelated failure: returning={returning} {expiry}: {message}"
                );
            }
        }
    }

    #[test]
    fn geo_identity_accepts_browser_retention_and_max_age_precedence() {
        verify_identity(
            &LiveRecord,
            &request(true),
            &observed(&[]),
            "unchanged cookie",
        );
        for returning in [false, true] {
            verify_identity(
                &LiveRecord,
                &request(returning),
                &observed(&[format!(
                    "ts-ec={IDENTITY}; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
                )]),
                "Max-Age precedence",
            );
            verify_identity(
                &LiveRecord,
                &request(returning),
                &observed(&[
                    "ts-ec=; Max-Age=0".to_owned(),
                    format!("ts-ec={IDENTITY}; Max-Age=3600"),
                ]),
                "replacement after expiry",
            );
        }
    }
}
