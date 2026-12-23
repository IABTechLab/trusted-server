//! Pure request-rewriting logic: rule matching and header outcomes (spec §8).

use std::net::IpAddr;

use hyper::header::HeaderValue;
use rustls::pki_types::ServerName;

use super::upstream::key::{AddressPolicy, OriginKey, ReferenceIdentity, Transport, VerifyMode};

/// A rewrite-target authority: host plus a resolved port and its scheme default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    /// Hostname only — never used with a port for SNI.
    host: String,
    /// Resolved port (explicit, or the scheme default).
    pub port: u16,
    /// Scheme default for this authority (443 for TLS, 80 for plaintext).
    default_port: u16,
}

/// Errors from parsing/validating rules.
#[derive(Debug, derive_more::Display)]
pub enum RuleError {
    /// The `--map FROM=TO` value was not `FROM=TO`.
    #[display("expected FROM=TO, got `{value}`")]
    Map { value: String },
    /// The authority port was not a valid `u16`.
    #[display("invalid port in `{value}`")]
    Port { value: String },
    /// The authority host was empty.
    #[display("empty host in `{value}`")]
    EmptyHost { value: String },
    /// A derived HTTP header was invalid.
    #[display("invalid HTTP header derived from `{value}`")]
    Header { value: String },
    /// A TLS upstream identity was not a valid DNS name or IP address.
    #[display("invalid TLS server identity `{value}`")]
    ServerName { value: String },
}

impl core::error::Error for RuleError {}

impl Authority {
    /// Parses `HOST[:PORT]`, defaulting the port from `plaintext` (80) or TLS (443).
    ///
    /// # Errors
    ///
    /// Returns [`RuleError`] on an empty host or an unparseable port.
    pub fn parse(raw: &str, plaintext: bool) -> Result<Self, RuleError> {
        let default_port = if plaintext { 80 } else { 443 };
        let (host, port) = if let Ok(address) = raw.parse::<IpAddr>() {
            (address.to_string(), default_port)
        } else if let Some(bracketed) = raw.strip_prefix('[') {
            let (host, remainder) =
                bracketed
                    .split_once(']')
                    .ok_or_else(|| RuleError::EmptyHost {
                        value: raw.to_string(),
                    })?;
            let address = host.parse::<IpAddr>().map_err(|_| RuleError::EmptyHost {
                value: raw.to_string(),
            })?;
            let port = if remainder.is_empty() {
                default_port
            } else {
                let value = remainder.strip_prefix(':').ok_or_else(|| RuleError::Port {
                    value: raw.to_string(),
                })?;
                value.parse::<u16>().map_err(|_| RuleError::Port {
                    value: raw.to_string(),
                })?
            };
            (address.to_string(), port)
        } else {
            match raw.rsplit_once(':') {
                Some((host, value)) => {
                    if value.is_empty() {
                        return Err(RuleError::Port {
                            value: raw.to_string(),
                        });
                    }
                    let port = value.parse::<u16>().map_err(|_| RuleError::Port {
                        value: raw.to_string(),
                    })?;
                    (host.to_string(), port)
                }
                None => (raw.to_string(), default_port),
            }
        };
        if host.is_empty() {
            return Err(RuleError::EmptyHost {
                value: raw.to_string(),
            });
        }
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
            default_port,
        })
    }

    /// The bare hostname (for SNI and connection target).
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Whether the port equals this authority's scheme default (443 TLS / 80
    /// plaintext) — so `:port` is omitted from the `Host` header.
    #[must_use]
    pub fn is_default_port(&self) -> bool {
        self.port == self.default_port
    }

    /// `host`, plus `:port` only when the port is non-default — for the `Host` header.
    #[must_use]
    pub fn host_with_port(&self) -> String {
        let host = if matches!(self.host.parse::<IpAddr>(), Ok(IpAddr::V6(_))) {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.is_default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// A single rewrite rule.
#[derive(Debug, Clone)]
pub struct Rule {
    /// Production hostname to match (stored lowercase, port-stripped).
    pub from: String,
    /// Upstream target — kept a hostname so the SNI/certificate stay valid; the
    /// actual connection address may be pinned via `--resolve`.
    pub to: Authority,
    outcome: RewriteOutcome,
    origin_key: OriginKey,
}

impl Rule {
    /// Builds a rule and validates all values used on the request path.
    ///
    /// # Errors
    ///
    /// Returns [`RuleError`] if a derived header or TLS server name is invalid.
    pub fn new(
        from: String,
        to: Authority,
        rewrite_host: bool,
        plaintext: bool,
        insecure: bool,
        address_policy: AddressPolicy,
    ) -> Result<Self, RuleError> {
        let host_header_text = if rewrite_host {
            to.host_with_port()
        } else {
            from.clone()
        };
        let host_header =
            HeaderValue::from_str(&host_header_text).map_err(|_| RuleError::Header {
                value: host_header_text.clone(),
            })?;
        let orig_host = HeaderValue::from_str(&from).map_err(|_| RuleError::Header {
            value: from.clone(),
        })?;
        let reference = match to.host().parse::<IpAddr>() {
            Ok(address) => ReferenceIdentity::ip(address),
            Err(_) => ReferenceIdentity::dns(to.host()),
        };
        let sni = if plaintext {
            None
        } else {
            Some(ServerName::try_from(to.host().to_string()).map_err(|_| {
                RuleError::ServerName {
                    value: to.host().to_string(),
                }
            })?)
        };
        let transport = if plaintext {
            Transport::Plaintext
        } else {
            Transport::Tls
        };
        let verify = if insecure {
            VerifyMode::Insecure
        } else {
            VerifyMode::Secure
        };
        let origin_key = OriginKey::new(transport, reference, to.port, verify, address_policy);
        let outcome = RewriteOutcome {
            sni,
            host_header,
            orig_host,
            scheme_is_tls: !plaintext,
        };
        Ok(Self {
            from,
            to,
            outcome,
            origin_key,
        })
    }

    #[must_use]
    pub fn origin_key(&self) -> &OriginKey {
        &self.origin_key
    }

    pub(crate) fn set_address_policy(&mut self, address_policy: AddressPolicy) {
        self.origin_key.set_address_policy(address_policy);
    }
}

/// An ordered set of rules; first match wins.
#[derive(Debug, Clone, Default)]
pub struct RuleTable(pub Vec<Rule>);

impl RuleTable {
    /// Returns the first rule matching `host`, comparing case-insensitively and
    /// ignoring any `:port`.
    #[must_use]
    pub fn first_match(&self, host: &str) -> Option<&Rule> {
        // `from` is stored lowercase (see `Rule::from`); compare
        // case-insensitively against the port-stripped host without allocating.
        let needle = host.rsplit_once(':').map_or(host, |(h, _)| h);
        self.0.iter().find(|r| r.from.eq_ignore_ascii_case(needle))
    }
}

/// The header/SNI decisions for a matched rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteOutcome {
    /// SNI to present upstream — always the `TO` host; never carries a port.
    pub sni: Option<ServerName<'static>>,
    /// Value for the upstream `Host` header.
    pub host_header: HeaderValue,
    /// The original first-party host (always FROM); sent upstream as
    /// `X-Forwarded-Host` (functional) and `X-Orig-Host` (informational).
    pub orig_host: HeaderValue,
    /// Whether the upstream leg is TLS (`!plaintext`).
    pub scheme_is_tls: bool,
}

/// Computes the rewrite outcome for a matched rule (spec §8.3).
#[must_use]
pub fn rewrite_for(rule: &Rule) -> &RewriteOutcome {
    &rule.outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(from: &str, to: &str, rewrite_host: bool, plaintext: bool) -> Rule {
        Rule::new(
            from.to_string(),
            Authority::parse(to, plaintext).expect("should parse authority"),
            rewrite_host,
            plaintext,
            false,
            AddressPolicy::Dns,
        )
        .expect("should build rule")
    }

    #[test]
    fn authority_parsing_keeps_wire_host_and_connection_identity_distinct() {
        for (case, input, plaintext, host, port, default, header) in [
            (
                "TLS default",
                "staging.example.net",
                false,
                "staging.example.net",
                443,
                true,
                "staging.example.net",
            ),
            (
                "plaintext default",
                "localhost",
                true,
                "localhost",
                80,
                true,
                "localhost",
            ),
            (
                "plaintext custom port",
                "localhost:3000",
                true,
                "localhost",
                3000,
                false,
                "localhost:3000",
            ),
            (
                "IPv6 custom port",
                "[::1]:8443",
                false,
                "::1",
                8443,
                false,
                "[::1]:8443",
            ),
            ("bare IPv6", "::1", false, "::1", 443, true, "[::1]"),
            (
                "TLS on port 80",
                "host.example.com:80",
                false,
                "host.example.com",
                80,
                false,
                "host.example.com:80",
            ),
            (
                "plaintext on port 443",
                "host.example.com:443",
                true,
                "host.example.com",
                443,
                false,
                "host.example.com:443",
            ),
        ] {
            let authority = Authority::parse(input, plaintext).expect("should parse authority");
            assert_eq!(
                authority.host(),
                host,
                "{case}: should report identity without brackets or port"
            );
            assert_eq!(authority.port, port, "{case}: should use the expected port");
            assert_eq!(
                authority.is_default_port(),
                default,
                "{case}: should recognize defaults relative to scheme"
            );
            assert_eq!(
                authority.host_with_port(),
                header,
                "{case}: should render the wire Host field"
            );
        }

        let error =
            Authority::parse("host.example.com:", true).expect_err("should reject trailing colon");
        assert!(
            matches!(error, RuleError::Port { .. }),
            "trailing colon: should report a port error"
        );
    }

    #[test]
    fn matching_is_case_insensitive_and_port_stripped() {
        let table = RuleTable(vec![
            rule(
                "www.example-publisher.com",
                "first.edgecompute.app",
                false,
                false,
            ),
            rule(
                "www.example-publisher.com",
                "second.edgecompute.app",
                false,
                false,
            ),
        ]);
        let m = table
            .first_match("WWW.Example-Publisher.COM:443")
            .expect("should match");
        assert_eq!(
            m.from, "www.example-publisher.com",
            "match ignores case and port"
        );
        assert_eq!(
            m.to.host(),
            "first.edgecompute.app",
            "should use the first matching rule"
        );
        assert!(
            table.first_match("other.example.com").is_none(),
            "unmatched host returns None"
        );
    }

    #[test]
    fn request_local_host_rewrite_does_not_split_http1_pool() {
        let preserved = rule(
            "www.example-publisher.com",
            "to.edgecompute.app",
            false,
            false,
        );
        let rewritten = rule(
            "www.example-publisher.com",
            "to.edgecompute.app",
            true,
            false,
        );

        assert_eq!(
            preserved.origin_key(),
            rewritten.origin_key(),
            "request-local Host choice must not split retained HTTP/1 connections"
        );
    }

    #[test]
    fn rewrite_outcome_preserves_the_original_host_and_uses_scheme_relative_sni() {
        let from = "www.example-publisher.com";
        for (case, to, rewrite_host, plaintext, host, sni) in [
            (
                "TLS with preserved Host",
                "to.edgecompute.app:8443",
                false,
                false,
                from,
                Some("to.edgecompute.app"),
            ),
            (
                "rewritten plaintext Host",
                "localhost:3000",
                true,
                true,
                "localhost:3000",
                None,
            ),
        ] {
            let configured = rule(from, to, rewrite_host, plaintext);
            let out = rewrite_for(&configured);
            let sni = sni.map(|name| ServerName::try_from(name).expect("should parse named SNI"));

            assert_eq!(
                out.sni, sni,
                "{case}: should set SNI only for TLS and without a port"
            );
            assert_eq!(
                out.host_header, host,
                "{case}: should use the configured Host"
            );
            assert_eq!(
                out.orig_host, from,
                "{case}: should retain the original host"
            );
            assert_eq!(
                out.scheme_is_tls, !plaintext,
                "{case}: should retain the transport"
            );
        }
    }
}
