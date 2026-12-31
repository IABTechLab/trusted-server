//! The `pull-sync` provider: the existing per-partner pull sync, run as an
//! identity provider after a navigation's response has been sent.

use std::borrow::Cow;
use std::num::NonZeroUsize;

use error_stack::Report;
use serde::Deserialize;
use trusted_server_core::ec::eid_types::SourceDomain;
use trusted_server_core::ec::kv_types::MAX_UID_LENGTH;
use trusted_server_core::ec::provider::{
    EidLevelFields, EidShape, IdentityProvider, LookupInput, LookupOutcome, ProviderCapabilities,
    ProviderCommon, ProviderConfigError, ProviderEid, ProviderError, ProviderExpiry, ProviderKind,
    ProviderRequest, ProviderResponse, ProviderUid, SourceCapability, SourceInput,
};
use trusted_server_core::ec::registry::PULL_SYNC_KIND;
use url::Url;

/// `pull-sync` kind.
pub struct PullSync;

/// `pull-sync` has no provider-specific settings; everything comes from the
/// partner's existing pull-sync fields.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullSyncSettings {}

/// A built `pull-sync` provider for one partner.
pub struct PullSyncProvider {
    endpoint: Url,
    source: SourceDomain,
    authorization: Option<http::HeaderValue>,
    capabilities: ProviderCapabilities,
}

#[derive(Deserialize)]
struct PullSyncBody<'a> {
    #[serde(borrow)]
    uid: Option<Cow<'a, str>>,
}

impl ProviderKind for PullSync {
    const KIND: &'static str = PULL_SYNC_KIND;
    type Settings = PullSyncSettings;
    type Provider = PullSyncProvider;

    fn build(
        common: &ProviderCommon<'_>,
        _settings: PullSyncSettings,
    ) -> Result<PullSyncProvider, Report<ProviderConfigError>> {
        let [source] = common.sources else {
            return Err(Report::new(ProviderConfigError::Invalid)
                .attach("pull-sync claims exactly one source"));
        };
        let authorization = common
            .secrets
            .token
            .as_ref()
            .map(|token| {
                let mut value = http::HeaderValue::try_from(format!("Bearer {}", token.expose()))
                    .map_err(|_| Report::new(ProviderConfigError::Invalid))?;
                value.set_sensitive(true);
                Ok::<_, Report<ProviderConfigError>>(value)
            })
            .transpose()?;
        let endpoint = common.endpoint.cloned().ok_or_else(|| {
            Report::new(ProviderConfigError::Invalid)
                .attach("a pull-sync provider needs an endpoint")
        })?;
        let one = NonZeroUsize::MIN;
        Ok(PullSyncProvider {
            endpoint,
            source: source.clone(),
            authorization,
            capabilities: ProviderCapabilities {
                sources: Box::new([SourceCapability {
                    source: source.clone(),
                    input: SourceInput::Anonymous,
                }]),
                shape: EidShape {
                    max_eids: one,
                    max_uids_per_eid: one,
                    eid_level_fields: EidLevelFields::Ignored,
                },
            },
        })
    }
}

impl IdentityProvider for PullSyncProvider {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    fn build_request(
        &self,
        lookup: &LookupInput<'_>,
    ) -> Result<ProviderRequest, Report<ProviderError>> {
        let mut url = self.endpoint.clone();
        url.query_pairs_mut().append_pair("ec_id", lookup.ec_id);
        let mut headers = http::HeaderMap::new();
        if let Some(value) = &self.authorization {
            headers.insert(http::header::AUTHORIZATION, value.clone());
        }
        Ok(ProviderRequest {
            method: http::Method::GET,
            url,
            host_authority: None,
            headers,
            body: bytes::Bytes::new(),
            context: None,
        })
    }

    fn parse_response<'body>(
        &self,
        response: ProviderResponse<'body>,
    ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
        let body: PullSyncBody<'body> = serde_json::from_slice(response.body)
            .map_err(|_| Report::new(ProviderError::InvalidResponse))?;
        let Some(uid) = body.uid.filter(|uid| !uid.trim().is_empty()) else {
            return Ok(LookupOutcome::NoMatch);
        };
        // Pull sync ran before identity providers existed, so its UIDs keep
        // the legacy 512-byte limit: an older build rejects a row holding a
        // longer UID whole, which would break rollback for every deployment
        // that already pulls.
        if uid.len() > MAX_UID_LENGTH {
            log::warn!(
                "Pull sync: partner '{}' returned a UID over {MAX_UID_LENGTH} bytes ({}), ignoring it",
                self.source.as_str(),
                uid.len()
            );
            return Ok(LookupOutcome::NoMatch);
        }
        Ok(LookupOutcome::Found(vec![ProviderEid {
            source: Cow::Owned(self.source.as_str().to_owned()),
            inserter: None,
            matcher: None,
            mm: None,
            ext: None,
            uids: vec![ProviderUid {
                id: uid,
                atype: None,
                ext: None,
                expiry: ProviderExpiry::Unspecified,
                refresh: None,
            }],
        }]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trusted_server_core::consent::ConsentContext;
    use trusted_server_core::ec::eid_types::UnixSeconds;
    use trusted_server_core::ec::provider::{ClientSignals, OwnedEntries, RequestCookies};
    use trusted_server_core::redacted::Redacted;
    use trusted_server_core::settings::ProviderSecrets;

    fn provider() -> PullSyncProvider {
        let endpoint = Url::parse("https://sync.example.com/pull?x=1").expect("should parse");
        let sources = [SourceDomain::try_from("partner.example.com").expect("should parse")];
        let secrets = ProviderSecrets {
            token: Some(Redacted::new("example-token".to_owned())),
        };
        PullSync::build(
            &ProviderCommon {
                id: "pull-sync:partner.example.com",
                endpoint: Some(&endpoint),
                sources: &sources,
                secrets: &secrets,
            },
            PullSyncSettings {},
        )
        .expect("should build")
    }

    #[test]
    fn request_carries_ec_id_and_sensitive_bearer_token() {
        let provider = provider();
        let consent = ConsentContext::default();
        let due = [SourceDomain::try_from("partner.example.com").expect("should parse")];

        let request = provider
            .build_request(&LookupInput {
                ec_id: "abc.DEF123",
                consent: &consent,
                client: ClientSignals {
                    ip: None,
                    user_agent: None,
                    referer: None,
                    accept_language: None,
                },
                publisher_domain: "www.example.com",
                due_sources: &due,
                current: OwnedEntries::empty(),
                cookies: RequestCookies::default(),
                hashed_email: None,
                now: UnixSeconds::new(1_700_000_000),
            })
            .expect("should build request");

        assert_eq!(
            request.url.as_str(),
            "https://sync.example.com/pull?x=1&ec_id=abc.DEF123",
            "should append ec_id"
        );
        let auth = request
            .headers
            .get(http::header::AUTHORIZATION)
            .expect("should send token");
        assert_eq!(auth, "Bearer example-token", "should use bearer auth");
        assert!(auth.is_sensitive(), "should mark the token sensitive");
    }

    #[test]
    fn parses_pull_sync_uid_with_the_legacy_limit() {
        let provider = provider();
        let headers = http::HeaderMap::new();
        let at_limit = "a".repeat(MAX_UID_LENGTH);
        for (case, body, expected_uid) in [
            (
                "valid",
                serde_json::json!({ "uid": "u-1" }).to_string(),
                Some("u-1"),
            ),
            ("null", serde_json::json!({ "uid": null }).to_string(), None),
            (
                "blank",
                serde_json::json!({ "uid": "  " }).to_string(),
                None,
            ),
            (
                "at limit",
                serde_json::json!({ "uid": at_limit }).to_string(),
                Some(at_limit.as_str()),
            ),
            (
                "over limit",
                serde_json::json!({ "uid": "a".repeat(MAX_UID_LENGTH + 1) }).to_string(),
                None,
            ),
        ] {
            let outcome = provider
                .parse_response(ProviderResponse {
                    status: http::StatusCode::OK,
                    headers: &headers,
                    body: body.as_bytes(),
                    context: None,
                })
                .expect("should parse pull-sync JSON");

            if let Some(uid) = expected_uid {
                let LookupOutcome::Found(eids) = outcome else {
                    panic!("{case}: should find UID");
                };
                assert_eq!(
                    eids[0].source, "partner.example.com",
                    "{case}: should use partner source"
                );
                assert_eq!(
                    eids[0].uids[0].id, uid,
                    "{case}: should return the expected UID"
                );
            } else {
                assert!(
                    matches!(outcome, LookupOutcome::NoMatch),
                    "{case}: should not match a usable UID"
                );
            }
        }

        assert!(
            provider
                .parse_response(ProviderResponse {
                    status: http::StatusCode::OK,
                    headers: &headers,
                    body: b"not json",
                    context: None,
                })
                .is_err(),
            "invalid JSON: should reject the body"
        );
    }
}
