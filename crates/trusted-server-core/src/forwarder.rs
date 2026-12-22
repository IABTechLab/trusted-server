//! Authenticated browser-facing origin metadata, separate from transport evidence.

use edgezero_core::http::{Extensions, RequestParts};
use http::{HeaderMap, HeaderName};
use url::Url;

use crate::settings::{Settings, TrustedForwarderConfig};

/// The default credential header emitted by the development proxy.
pub const FORWARDER_AUTH_HEADER: &str = "x-ts-forwarder-auth";

/// A frozen forwarding decision captured before transport header sanitation.
///
/// A rejected decision carries no origin or authentication material. Adapters
/// may carry this decision across conversion without changing runtime ingress.
#[derive(Clone, Debug, Default)]
pub struct ForwarderPreparation {
    origin: Option<PublicOrigin>,
    outcome: ForwarderOutcome,
}

/// Why a forwarding decision was accepted or declined, as a fixed log tag.
///
/// It holds no received value, so diagnostics can log it without exposing a
/// forwarded field or the credential.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, derive_more::Display)]
pub(crate) enum ForwarderOutcome {
    /// `[trusted_forwarder]` is not configured, or no decision was captured.
    #[default]
    #[display("-")]
    NoDecision,
    /// The credential matched and the forwarded origin was accepted.
    #[display("accepted")]
    Accepted,
    /// The request carried no credential field.
    #[display("no_credential")]
    NoCredential,
    /// The credential was wrong, repeated or not text.
    #[display("bad_credential")]
    BadCredential,
    /// `X-Forwarded-Host` or `X-Forwarded-Proto` was absent.
    #[display("missing_field")]
    MissingField,
    /// `X-Forwarded-Host` or `X-Forwarded-Proto` appeared more than once.
    #[display("repeated_field")]
    RepeatedField,
    /// A field was not a single valid scheme or authority, such as a list.
    #[display("invalid_field")]
    InvalidField,
    /// The forwarded hostname is neither `publisher.domain` nor its subdomain.
    #[display("outside_publisher_domain")]
    OutsidePublisherDomain,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PublicOrigin {
    pub(crate) scheme: String,
    pub(crate) authority: String,
}

impl PublicOrigin {
    pub(crate) fn serialized(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }
}

impl ForwarderPreparation {
    /// Capture only authenticated, publisher-bounded forwarding metadata.
    ///
    /// Invalid or missing inputs produce a decision with no origin that
    /// records only why it declined. This does not change the supplied fields
    /// or retain a credential.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let prepared = ForwarderPreparation::capture(request.headers(), &settings);
    /// request.extensions_mut().insert(prepared);
    /// ```
    #[must_use]
    pub fn capture(headers: &HeaderMap, settings: &Settings) -> Self {
        let Some(config) = settings.trusted_forwarder.as_ref() else {
            return Self::default();
        };
        match authenticated_public_origin(headers, config, &settings.publisher.domain) {
            Ok(origin) => Self {
                origin: Some(origin),
                outcome: ForwarderOutcome::Accepted,
            },
            Err(outcome) => Self {
                origin: None,
                outcome,
            },
        }
    }
}

/// Freeze forwarding metadata and remove forwarding credentials before routing.
///
/// Repeated calls retain the first decision, including a rejected decision.
/// Runtime ingress and browser Origin remain untouched.
///
/// # Examples
///
/// ```ignore
/// prepare_trusted_forwarder(request.parts_mut(), &settings);
/// ```
pub fn prepare_trusted_forwarder(parts: &mut RequestParts, settings: &Settings) {
    if parts.extensions.get::<ForwarderPreparation>().is_none() {
        let prepared = ForwarderPreparation::capture(&parts.headers, settings);
        parts.extensions.insert(prepared);
    }
    parts.headers.remove(FORWARDER_AUTH_HEADER);
    if let Some(config) = &settings.trusted_forwarder {
        parts.headers.remove(config.auth_header.as_str());
    }
    // The decision is now typed metadata. Raw forwarding fields must not
    // influence later consumers or escape to publishers and vendors.
    for name in ["forwarded", "x-forwarded-host", "x-forwarded-proto"] {
        parts.headers.remove(name);
    }
}

fn authenticated_public_origin(
    headers: &HeaderMap,
    config: &TrustedForwarderConfig,
    publisher_domain: &str,
) -> Result<PublicOrigin, ForwarderOutcome> {
    let credential = single_field(headers, &config.auth_header).map_err(|outcome| {
        if outcome == ForwarderOutcome::MissingField {
            ForwarderOutcome::NoCredential
        } else {
            ForwarderOutcome::BadCredential
        }
    })?;
    if !config.authenticates(credential) {
        return Err(ForwarderOutcome::BadCredential);
    }
    let scheme = single_field(headers, "x-forwarded-proto")?;
    let authority = single_field(headers, "x-forwarded-host")?;
    let origin = parse_public_origin(scheme, authority).ok_or(ForwarderOutcome::InvalidField)?;
    let url = Url::parse(&origin.serialized()).map_err(|_| ForwarderOutcome::InvalidField)?;
    let hostname = url.host_str().ok_or(ForwarderOutcome::InvalidField)?;
    let publisher = publisher_domain.to_ascii_lowercase();
    if hostname != publisher
        && !hostname
            .strip_suffix(&publisher)
            .is_some_and(|prefix| prefix.ends_with('.'))
    {
        return Err(ForwarderOutcome::OutsidePublisherDomain);
    }
    Ok(origin)
}

/// Reads exactly one text field, or names why there is not exactly one.
fn single_field<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ForwarderOutcome> {
    let name =
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| ForwarderOutcome::MissingField)?;
    let mut fields = headers.get_all(name).iter();
    let field = fields.next().ok_or(ForwarderOutcome::MissingField)?;
    if fields.next().is_some() {
        return Err(ForwarderOutcome::RepeatedField);
    }
    core::str::from_utf8(field.as_bytes()).map_err(|_| ForwarderOutcome::InvalidField)
}

fn parse_public_origin(scheme: &str, authority: &str) -> Option<PublicOrigin> {
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.is_empty()
        || !authority
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-:[]".contains(&byte))
    {
        return None;
    }
    let port = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let suffix = &authority[end + 1..];
        if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        }
    } else {
        let (hostname, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        if hostname.len() > 253
            || hostname.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return None;
        }
        port
    };
    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().ok().is_none_or(|port| port == 0))
    {
        return None;
    }
    let url = Url::parse(&format!("{}://{authority}", scheme.to_ascii_lowercase())).ok()?;
    let serialized = url.origin().ascii_serialization();
    let (scheme, authority) = serialized.split_once("://")?;
    Some(PublicOrigin {
        scheme: scheme.to_owned(),
        authority: authority.to_owned(),
    })
}

pub(crate) fn public_origin(extensions: &Extensions) -> Option<&PublicOrigin> {
    extensions
        .get::<ForwarderPreparation>()
        .and_then(|prepared| prepared.origin.as_ref())
}

/// The outcome of the captured forwarding decision, if any.
pub(crate) fn forwarder_outcome(extensions: &Extensions) -> ForwarderOutcome {
    extensions
        .get::<ForwarderPreparation>()
        .map_or(ForwarderOutcome::NoDecision, |prepared| prepared.outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgezero_core::body::Body;
    use edgezero_core::ingress::{
        CapturedTarget, HeaderFidelity, InboundOrigin, OriginSource, RequestIngress,
        TargetUnavailable,
    };
    use http::{HeaderValue, Request, header};

    use crate::http_util::RequestInfo;
    use crate::platform::ClientInfo;
    use crate::test_support::tests::{create_test_settings, with_request_parts};
    use crate::trace::inspect_cookies;

    const SECRET: &str = "fictional-forwarder-secret-0123456789";

    fn settings() -> Settings {
        let mut value = serde_json::to_value(create_test_settings())
            .expect("should serialize example settings");
        value["publisher"]["domain"] = serde_json::json!("publisher.example.com");
        value["trusted_forwarder"] = serde_json::json!({
            "auth_header": FORWARDER_AUTH_HEADER,
            "shared_secret": SECRET,
        });
        Settings::from_json_value(value).expect("should parse forwarder configuration")
    }

    fn request() -> Request<Body> {
        Request::builder()
            .uri("http://upstream.example.com/path")
            .header(header::HOST, "upstream.example.com")
            .header(header::ORIGIN, "https://publisher.example.com:8443")
            .header(FORWARDER_AUTH_HEADER, SECRET)
            .header("x-forwarded-host", "PUBLISHER.example.com:8443")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .expect("should construct forwarded request")
    }

    #[test]
    fn authenticated_origin_overrides_transport_without_mutating_it() {
        let mut request = request();
        let original_uri = request.uri().clone();
        with_request_parts(&mut request, |parts| {
            prepare_trusted_forwarder(parts, &settings())
        });

        let info = RequestInfo::from_request(&request, &ClientInfo::default())
            .expect("should accept request metadata");
        assert_eq!(
            info.host, "publisher.example.com:8443",
            "should retain the public port"
        );
        assert_eq!(info.scheme, "https", "should use the public scheme");
        assert_eq!(request.uri(), &original_uri, "should retain transport URI");
        assert_eq!(
            request.headers()[header::HOST],
            "upstream.example.com",
            "should retain transport Host"
        );
        assert_eq!(
            request.headers()[header::ORIGIN],
            "https://publisher.example.com:8443",
            "should retain browser Origin"
        );
        for name in [
            FORWARDER_AUTH_HEADER,
            "forwarded",
            "x-forwarded-host",
            "x-forwarded-proto",
        ] {
            assert!(
                !request.headers().contains_key(name),
                "should remove forwarding field {name}"
            );
        }
    }

    #[test]
    fn capture_accepts_canonical_publisher_origins_and_subdomains() {
        for (host, scheme, expected) in [
            (
                "publisher.example.com:443",
                "HTTPS",
                "https://publisher.example.com",
            ),
            (
                "a.publisher.example.com:8443",
                "https",
                "https://a.publisher.example.com:8443",
            ),
            (
                "publisher.example.com:80",
                "http",
                "http://publisher.example.com",
            ),
        ] {
            let mut request = request();
            request
                .headers_mut()
                .insert("x-forwarded-host", HeaderValue::from_static(host));
            request
                .headers_mut()
                .insert("x-forwarded-proto", HeaderValue::from_static(scheme));
            let prepared = ForwarderPreparation::capture(request.headers(), &settings());
            assert_eq!(
                prepared
                    .origin
                    .as_ref()
                    .map(PublicOrigin::serialized)
                    .as_deref(),
                Some(expected),
                "should canonicalize an allowed public origin"
            );
            assert_eq!(
                prepared.outcome,
                ForwarderOutcome::Accepted,
                "should record the accepted decision"
            );
            assert!(
                !format!("{prepared:?}").contains(SECRET),
                "should not retain authentication material"
            );
        }
    }

    #[test]
    fn capture_rejects_unauthenticated_ambiguous_and_malformed_forwarding() {
        for (name, values, outcome) in [
            (
                FORWARDER_AUTH_HEADER,
                vec![],
                ForwarderOutcome::NoCredential,
            ),
            (
                FORWARDER_AUTH_HEADER,
                vec!["fictional-wrong-secret-0123456789"],
                ForwarderOutcome::BadCredential,
            ),
            (
                FORWARDER_AUTH_HEADER,
                vec![SECRET, SECRET],
                ForwarderOutcome::BadCredential,
            ),
            ("x-forwarded-host", vec![], ForwarderOutcome::MissingField),
            (
                "x-forwarded-host",
                vec!["publisher.example.com", "publisher.example.com"],
                ForwarderOutcome::RepeatedField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com, publisher.example.com"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["other.example.com"],
                ForwarderOutcome::OutsidePublisherDomain,
            ),
            (
                "x-forwarded-host",
                vec!["evilpublisher.example.com"],
                ForwarderOutcome::OutsidePublisherDomain,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com.evil.example.com"],
                ForwarderOutcome::OutsidePublisherDomain,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com/"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com?"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com#"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["@publisher.example.com"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec![" publisher.example.com"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com "],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com:"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com:0"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com:65536"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-host",
                vec!["publisher.example.com:+443"],
                ForwarderOutcome::InvalidField,
            ),
            ("x-forwarded-proto", vec![], ForwarderOutcome::MissingField),
            (
                "x-forwarded-proto",
                vec!["https", "https"],
                ForwarderOutcome::RepeatedField,
            ),
            (
                "x-forwarded-proto",
                vec!["https, http"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-proto",
                vec![" https"],
                ForwarderOutcome::InvalidField,
            ),
            (
                "x-forwarded-proto",
                vec!["ftp"],
                ForwarderOutcome::InvalidField,
            ),
        ] {
            let mut request = request();
            request.headers_mut().remove(name);
            for value in &values {
                request
                    .headers_mut()
                    .append(name, HeaderValue::from_static(value));
            }
            with_request_parts(&mut request, |parts| {
                prepare_trusted_forwarder(parts, &settings())
            });
            assert!(
                public_origin(request.extensions()).is_none(),
                "should reject invalid {name}"
            );
            assert_eq!(
                forwarder_outcome(request.extensions()),
                outcome,
                "should name why {name} {values:?} was declined"
            );
            assert!(
                !request.headers().contains_key(FORWARDER_AUTH_HEADER),
                "should strip credentials on rejection"
            );
            let info = RequestInfo::from_request(&request, &ClientInfo::default())
                .expect("should accept request metadata");
            assert_eq!(
                info.host, "upstream.example.com",
                "should fall back to received Host"
            );
            assert_eq!(info.scheme, "http", "should fall back to transport scheme");
        }
    }

    #[test]
    fn capture_checks_the_credential_first_and_names_unreadable_values() {
        let host: &[u8] = b"publisher.example.com";
        for (name, credentials, hosts, outcome) in [
            (
                "wrong credential and no host",
                vec![b"fictional-wrong-secret-0123456789" as &[u8]],
                vec![],
                ForwarderOutcome::BadCredential,
            ),
            (
                "no credential and a repeated host",
                vec![],
                vec![host, host],
                ForwarderOutcome::NoCredential,
            ),
            (
                "empty credential",
                vec![b"" as &[u8]],
                vec![host],
                ForwarderOutcome::BadCredential,
            ),
            (
                "non-UTF-8 credential",
                vec![b"fictional-\xff-secret-0123456789" as &[u8]],
                vec![host],
                ForwarderOutcome::BadCredential,
            ),
            (
                "non-UTF-8 host",
                vec![SECRET.as_bytes()],
                vec![b"publisher\xff.example.com" as &[u8]],
                ForwarderOutcome::InvalidField,
            ),
        ] {
            let mut headers = HeaderMap::new();
            for value in credentials {
                headers.append(
                    FORWARDER_AUTH_HEADER,
                    HeaderValue::from_bytes(value).expect("should build a fixture credential"),
                );
            }
            for value in hosts {
                headers.append(
                    "x-forwarded-host",
                    HeaderValue::from_bytes(value).expect("should build a fixture host"),
                );
            }
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));

            let prepared = ForwarderPreparation::capture(&headers, &settings());

            assert!(prepared.origin.is_none(), "{name}: should decline");
            assert_eq!(prepared.outcome, outcome, "{name}: should name why");
        }
    }

    #[test]
    fn forwarder_outcome_displays_stable_log_tags() {
        for (outcome, expected) in [
            (ForwarderOutcome::NoDecision, "-"),
            (ForwarderOutcome::Accepted, "accepted"),
            (ForwarderOutcome::NoCredential, "no_credential"),
            (ForwarderOutcome::BadCredential, "bad_credential"),
            (ForwarderOutcome::MissingField, "missing_field"),
            (ForwarderOutcome::RepeatedField, "repeated_field"),
            (ForwarderOutcome::InvalidField, "invalid_field"),
            (
                ForwarderOutcome::OutsidePublisherDomain,
                "outside_publisher_domain",
            ),
        ] {
            assert_eq!(
                outcome.to_string(),
                expected,
                "should log a fixed tag for {outcome:?}"
            );
        }
    }

    #[test]
    fn preparation_is_frozen_even_when_the_first_decision_rejects() {
        for valid in [true, false] {
            let mut request = request();
            if !valid {
                request.headers_mut().remove(FORWARDER_AUTH_HEADER);
            }
            with_request_parts(&mut request, |parts| {
                prepare_trusted_forwarder(parts, &settings())
            });
            let first = public_origin(request.extensions()).cloned();
            request
                .headers_mut()
                .insert(FORWARDER_AUTH_HEADER, HeaderValue::from_static(SECRET));
            request.headers_mut().insert(
                "x-forwarded-host",
                HeaderValue::from_static("a.publisher.example.com"),
            );
            request
                .headers_mut()
                .insert("x-forwarded-proto", HeaderValue::from_static("http"));
            with_request_parts(&mut request, |parts| {
                prepare_trusted_forwarder(parts, &settings())
            });
            assert_eq!(
                public_origin(request.extensions()),
                first.as_ref(),
                "should retain the first forwarding decision"
            );
            assert!(
                !request.headers().contains_key(FORWARDER_AUTH_HEADER),
                "should strip credentials on repeated preparation"
            );
        }
    }

    #[test]
    fn disabled_forwarding_ignores_and_strips_spoofed_metadata() {
        let mut request = request();
        with_request_parts(&mut request, |parts| {
            prepare_trusted_forwarder(parts, &create_test_settings());
        });
        assert!(
            public_origin(request.extensions()).is_none(),
            "should require explicit configuration"
        );
        assert_eq!(
            forwarder_outcome(request.extensions()),
            ForwarderOutcome::NoDecision,
            "should report no decision without configuration"
        );
        assert!(
            !request.headers().contains_key(FORWARDER_AUTH_HEADER),
            "should remove the known credential header even when disabled"
        );
        let info = RequestInfo::from_request(&request, &ClientInfo::default())
            .expect("should accept request metadata");
        assert_eq!(
            info.host, "upstream.example.com",
            "should ignore spoofed forwarding"
        );
    }

    #[test]
    fn custom_credentials_are_consumed_without_leaving_default_copies() {
        let mut settings = settings();
        settings
            .trusted_forwarder
            .as_mut()
            .expect("should configure forwarding")
            .auth_header = "x-example-forwarder-auth".to_owned();
        let mut request = request();
        request
            .headers_mut()
            .insert("x-example-forwarder-auth", HeaderValue::from_static(SECRET));

        with_request_parts(&mut request, |parts| {
            prepare_trusted_forwarder(parts, &settings)
        });

        assert!(
            public_origin(request.extensions()).is_some(),
            "should authenticate the configured credential field"
        );
        for name in ["x-example-forwarder-auth", FORWARDER_AUTH_HEADER] {
            assert!(
                !request.headers().contains_key(name),
                "should strip both configured and known credential fields"
            );
        }
    }

    #[test]
    fn forwarding_cannot_upgrade_ingress_or_cookie_fidelity() {
        for accepted in [true, false] {
            let mut request = request();
            let ingress = RequestIngress::new(
                CapturedTarget::Unavailable(TargetUnavailable::NotExposed),
                Some(
                    InboundOrigin::parse("http", "upstream.example.com", OriginSource::RuntimeUri)
                        .expect("should construct immutable transport origin"),
                ),
                HeaderFidelity::default(),
            );
            let original_fidelity = ingress.header_fidelity(&header::COOKIE);
            request.extensions_mut().insert(ingress);
            request.headers_mut().insert(
                header::COOKIE,
                HeaderValue::from_static("__Host-ts-console=1, unrelated=1"),
            );
            let health = inspect_cookies(
                request.headers(),
                request.extensions().get::<RequestIngress>(),
            );
            if !accepted {
                request.headers_mut().remove(FORWARDER_AUTH_HEADER);
                request
                    .headers_mut()
                    .insert(header::HOST, HeaderValue::from_static("other.example.com"));
            }

            with_request_parts(&mut request, |parts| {
                prepare_trusted_forwarder(parts, &settings())
            });

            let retained = request
                .extensions()
                .get::<RequestIngress>()
                .expect("should retain runtime ingress");
            assert!(
                matches!(
                    retained.target(),
                    CapturedTarget::Unavailable(TargetUnavailable::NotExposed)
                ),
                "should retain unavailable target evidence"
            );
            let origin = retained.origin().expect("should retain transport origin");
            assert_eq!(origin.scheme(), "http", "should retain transport scheme");
            assert_eq!(
                origin.authority(),
                "upstream.example.com",
                "should retain transport authority"
            );
            assert_eq!(
                retained.header_fidelity(&header::COOKIE),
                original_fidelity,
                "should retain cookie header fidelity"
            );
            assert_eq!(
                inspect_cookies(request.headers(), Some(retained)),
                health,
                "should preserve ambiguous cookie health"
            );
            assert!(
                !health.observed_active(),
                "should never treat folded cookies as a verified session"
            );
            let info = RequestInfo::from_request(&request, &ClientInfo::default())
                .expect("should accept request metadata");
            assert_eq!(
                info.host,
                if accepted {
                    "publisher.example.com:8443"
                } else {
                    "upstream.example.com"
                },
                "should use one trusted origin instead of mixed mutable facts"
            );
        }
    }
}
