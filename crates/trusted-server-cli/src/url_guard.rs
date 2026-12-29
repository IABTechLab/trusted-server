//! Transport checks shared by the commands that send an operator's credentials to a URL.
//!
//! One implementation rather than one per command: a second copy is a second place for the
//! loopback exemption to drift, and every command that gets this wrong sends a session
//! cookie or an admin password over the wire in the clear.

use crate::error::{CliResult, cli_error};

/// Whether the URL names a loopback host a developer runs a service on.
fn is_loopback(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Refuse a URL that would carry a credential in the clear, or inside its own userinfo.
///
/// `flag` names the option being validated, so the message points at what the operator
/// typed rather than at an internal value.
///
/// # Errors
///
/// Returns an error when the scheme is not HTTPS and the host is not loopback, or when the
/// URL embeds a username or password.
pub(crate) fn require_credential_safe_transport(url: &reqwest::Url, flag: &str) -> CliResult<()> {
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback(url)) {
        return cli_error(format!(
            "{flag} requires HTTPS to protect the credentials sent with the request; HTTP is \
             allowed only for loopback development services"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return cli_error(format!(
            "{flag} must not embed credentials in the URL; userinfo is logged by proxies and \
             is sent before any transport check can protect it"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(url: &str) -> CliResult<()> {
        let parsed = reqwest::Url::parse(url).expect("should parse the test URL");
        require_credential_safe_transport(&parsed, "--url")
    }

    #[test]
    fn credential_transport_requires_https_or_loopback_and_no_userinfo() {
        for (case, url, accepted) in [
            ("HTTPS", "https://example.com/article", true),
            ("remote HTTP hostname", "http://example.com/article", false),
            (
                "remote HTTP address",
                "http://192.0.2.10:8080/article", // allow-domain: 192.0.2.10
                false,
            ),
            ("HTTP IPv4 loopback", "http://127.0.0.1:8080/article", true),
            ("HTTP localhost", "http://localhost:8080/article", true),
            ("HTTP IPv6 loopback", "http://[::1]:8080/article", true),
            (
                "HTTPS embedded password",
                "https://user:example-password@example.com/",
                false,
            ),
            (
                "HTTPS embedded username",
                "https://user@example.com/",
                false,
            ),
        ] {
            let result = check(url);
            assert_eq!(
                result.is_ok(),
                accepted,
                "{case}: should enforce safe credential transport: {result:?}"
            );
        }
    }
}
