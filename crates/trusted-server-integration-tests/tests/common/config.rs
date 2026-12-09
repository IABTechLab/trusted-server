use edgezero_core::blob_envelope::BlobEnvelope;
use error_stack::Report;
use trusted_server_core::config::TrustedServerAppConfig;
use trusted_server_core::config_payload::{CONFIG_BLOB_KEY, DEFAULT_CONFIG_STORE_ID};
use trusted_server_core::redacted::Redacted;
use trusted_server_core::settings::TrustedForwarderConfig;

use crate::common::runtime::{TestError, TestResult};

const GENERATED_AT: &str = "2026-06-23T00:00:00Z";
const APP_CONFIG: &str = include_str!("../../fixtures/configs/trusted-server.integration.toml");

pub fn integration_app_config_envelope(origin_port: u16) -> TestResult<String> {
    app_config_envelope(origin_port, false, |_| Ok(()))
}

/// Generate an isolated runtime fixture with an explicit trace feature setting.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn integration_app_config_envelope_with_trace(
    origin_port: u16,
    trace: bool,
) -> TestResult<String> {
    app_config_envelope(origin_port, trace, |_| Ok(()))
}

/// Builds the integration app-config envelope with `proxy.allowed_domains` set.
///
/// The first-party proxy then checks its signed target and every redirect hop
/// against `allowed_domains`.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn proxy_allowlist_app_config_envelope(
    origin_port: u16,
    allowed_domains: &[&str],
) -> TestResult<String> {
    app_config_envelope(origin_port, false, |table| {
        let allowed_domains = allowed_domains
            .iter()
            .map(|domain| toml::Value::String((*domain).to_owned()))
            .collect();
        let mut proxy = toml::Table::new();
        proxy.insert(
            "allowed_domains".to_owned(),
            toml::Value::Array(allowed_domains),
        );
        table.insert("proxy".to_owned(), toml::Value::Table(proxy));
        Ok(())
    })
}

/// Builds the integration app-config envelope with two S3 `SigV4` asset routes
/// to `asset_origin`.
///
/// `/.sigv4-assets/` signs plain requests and keeps their query.
/// `/.sigv4-images/` adds Image Optimizer, so each request first sends a signed
/// S3 `HEAD` preflight. Both routes sign for `us-east-1` with the
/// `integration_s3_*` secrets of the Viceroy template.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn sigv4_asset_app_config_envelope(origin_port: u16, asset_origin: &str) -> TestResult<String> {
    let assets: toml::Table = toml::from_str(&format!(
        r#"
[[proxy.asset_routes]]
prefix = "/.sigv4-assets/"
origin_url = "{asset_origin}"

[proxy.asset_routes.auth]
type = "s3_sigv4"
region = "us-east-1"
access_key_id = "integration_s3_access_key_id"
secret_access_key = "integration_s3_secret_access_key"

[[proxy.asset_routes]]
prefix = "/.sigv4-images/"
origin_url = "{asset_origin}"

[proxy.asset_routes.auth]
type = "s3_sigv4"
region = "us-east-1"
access_key_id = "integration_s3_access_key_id"
secret_access_key = "integration_s3_secret_access_key"

[proxy.asset_routes.image_optimizer]
enabled = true
region = "us_east"
profile_set = "sigv4_images"

[image_optimizer.profile_sets.sigv4_images]
default_profile = "default"

[image_optimizer.profile_sets.sigv4_images.profiles]
default = "width=640"
"#
    ))
    .map_err(|error| {
        Report::new(TestError::ConfigGeneration)
            .attach(format!("invalid SigV4 asset route fixture: {error}"))
    })?;
    app_config_envelope(origin_port, false, |table| {
        table.extend(assets);
        Ok(())
    })
}

/// Builds the integration app-config envelope after `customize` edits the
/// parsed fixture.
fn app_config_envelope(
    origin_port: u16,
    trace: bool,
    customize: impl FnOnce(&mut toml::Table) -> TestResult<()>,
) -> TestResult<String> {
    let origin_url = format!("http://127.0.0.1:{origin_port}");
    let mut table: toml::Table = toml::from_str(APP_CONFIG).map_err(|error| {
        Report::new(TestError::ConfigGeneration).attach(format!(
            "invalid Trusted Server integration config: {error}"
        ))
    })?;
    // The source keeps its provider-less [ec.storage]: Fastly runtimes open
    // that store, and the native, Cloudflare and Spin runtimes run without one.
    customize(&mut table)?;
    let app_config: TrustedServerAppConfig =
        toml::Value::Table(table).try_into().map_err(|error| {
            Report::new(TestError::ConfigGeneration).attach(format!(
                "invalid customized Trusted Server integration config: {error}"
            ))
        })?;
    let mut settings = app_config.into_settings();
    settings.publisher.origin_url = origin_url;
    if trace {
        settings
            .integrations
            .insert_config(
                "gpt_diagnostics",
                &serde_json::json!({"enabled":true,"trace_page_enabled":true}),
            )
            .map_err(|report| {
                Report::new(TestError::ConfigGeneration)
                    .attach(format!("invalid trace fixture config: {report:?}"))
            })?;
    }
    let app_config = TrustedServerAppConfig::new(settings).map_err(|report| {
        Report::new(TestError::ConfigGeneration)
            .attach(format!("invalid generated integration config: {report:?}"))
    })?;

    let data = serde_json::to_value(&app_config).map_err(|error| {
        Report::new(TestError::ConfigGeneration)
            .attach(format!("failed to serialize integration settings: {error}"))
    })?;
    let envelope = BlobEnvelope::new(data, GENERATED_AT.to_string());
    serde_json::to_string(&envelope).map_err(|error| {
        Report::new(TestError::ConfigGeneration).attach(format!(
            "failed to serialize integration app-config envelope: {error}"
        ))
    })
}

pub fn cloudflare_config_json(origin_port: u16) -> TestResult<String> {
    let envelope = integration_app_config_envelope(origin_port)?;
    cloudflare_binding_json(&serde_json::json!({ CONFIG_BLOB_KEY: envelope }))
}

/// Builds a Cloudflare config binding with server-side auctions enabled.
///
/// The fixture's providers are removed so the enabled auction completes
/// through the orchestrator and telemetry without any outbound provider call.
pub fn cloudflare_auction_config_json(origin_port: u16) -> TestResult<String> {
    let envelope = app_config_envelope(origin_port, false, |table| {
        let auction = table_mut(table, "auction")?;
        auction.insert("enabled".to_string(), toml::Value::Boolean(true));
        auction.remove("providers");
        auction.remove("bidders");
        Ok(())
    })?;
    cloudflare_binding_json(&serde_json::json!({ CONFIG_BLOB_KEY: envelope }))
}

/// One `OpenRTB` provider in an auction fixture.
///
/// Without `prebid_server_bidder` it is a standard provider that receives every eligible slot.
pub struct AuctionBidderFixture {
    /// Provider ID.
    pub id: String,
    /// Provider endpoint, such as a loopback bidder's `http://127.0.0.1:<port>/bid`.
    pub endpoint: String,
    /// Configured provider timeout.
    pub timeout_ms: u32,
    /// Makes the provider a `prebid-server` provider with explicit routing, and routes this
    /// bidder code to it.
    pub prebid_server_bidder: Option<String>,
    /// Sets the provider's `mtls`.
    pub mtls: bool,
}

/// Builds the integration app-config envelope with the auction enabled over `bidders`.
///
/// The fixture's own providers and bidder routes are replaced, so only `bidders` take part.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn auction_app_config_envelope(
    origin_port: u16,
    bidders: &[AuctionBidderFixture],
    auction_timeout_ms: u32,
) -> TestResult<String> {
    app_config_envelope(origin_port, false, |table| {
        enable_auction(table, bidders, auction_timeout_ms)
    })
}

/// Builds [`auction_app_config_envelope`] with `auction.mtls_slot` set to `mtls_slot`.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn auction_app_config_envelope_with_mtls_slot(
    origin_port: u16,
    bidders: &[AuctionBidderFixture],
    auction_timeout_ms: u32,
    mtls_slot: &str,
) -> TestResult<String> {
    app_config_envelope(origin_port, false, |table| {
        enable_auction(table, bidders, auction_timeout_ms)?;
        table_mut(table, "auction")?.insert(
            "mtls_slot".to_string(),
            toml::Value::String(mtls_slot.to_owned()),
        );
        Ok(())
    })
}

/// Enables the auction in `table` over `bidders` alone, with `auction_timeout_ms`.
fn enable_auction(
    table: &mut toml::Table,
    bidders: &[AuctionBidderFixture],
    auction_timeout_ms: u32,
) -> TestResult<()> {
    let mut providers = toml::Table::new();
    let mut routes = toml::Table::new();
    for bidder in bidders {
        let (profile, routing) = match &bidder.prebid_server_bidder {
            Some(code) => {
                let mut route = toml::Table::new();
                route.insert(
                    "provider".to_string(),
                    toml::Value::String(bidder.id.clone()),
                );
                routes.insert(code.clone(), toml::Value::Table(route));
                ("prebid-server", "explicit")
            }
            None => ("standard", "all_eligible"),
        };
        let provider: toml::Table = toml::from_str(&format!(
            "protocol = \"openrtb-2.6\"\nprofile = \"{profile}\"\nendpoint = \"{}\"\ntimeout_ms = {}\nrouting = \"{routing}\"\nmtls = {}\n",
            bidder.endpoint, bidder.timeout_ms, bidder.mtls
        ))
        .map_err(|error| {
            Report::new(TestError::ConfigGeneration)
                .attach(format!("invalid auction bidder fixture: {error}"))
        })?;
        providers.insert(bidder.id.clone(), toml::Value::Table(provider));
    }
    let auction = table_mut(table, "auction")?;
    auction.insert("enabled".to_string(), toml::Value::Boolean(true));
    auction.insert(
        "timeout_ms".to_string(),
        toml::Value::Integer(i64::from(auction_timeout_ms)),
    );
    auction.insert("providers".to_string(), toml::Value::Table(providers));
    if routes.is_empty() {
        auction.remove("bidders");
    } else {
        auction.insert("bidders".to_string(), toml::Value::Table(routes));
    }
    Ok(())
}

/// Builds [`auction_app_config_envelope`] with server-side ad templates on `path`.
///
/// Each slot is a 300x250 creative opportunity on `path`, and navigations to `path` run
/// their auction with `auction_timeout_ms`.
///
/// # Errors
///
/// Returns a fixture-generation error when configuration validation fails.
pub fn navigation_auction_app_config_envelope(
    origin_port: u16,
    bidders: &[AuctionBidderFixture],
    auction_timeout_ms: u32,
    path: &str,
    slots: &[&str],
) -> TestResult<String> {
    let mut slot_tables = Vec::new();
    for slot in slots {
        let slot: toml::Table = toml::from_str(&format!(
            "id = \"{slot}\"\npage_patterns = [\"{path}\"]\nformats = [{{ width = 300, height = 250 }}]\n"
        ))
        .map_err(|error| {
            Report::new(TestError::ConfigGeneration)
                .attach(format!("invalid creative opportunity slot fixture: {error}"))
        })?;
        slot_tables.push(toml::Value::Table(slot));
    }
    app_config_envelope(origin_port, false, |table| {
        enable_auction(table, bidders, auction_timeout_ms)?;
        let mut creative_opportunities = toml::Table::new();
        creative_opportunities.insert(
            "gam_network_id".to_string(),
            toml::Value::String("12345".to_owned()),
        );
        creative_opportunities.insert(
            "auction_timeout_ms".to_string(),
            toml::Value::Integer(i64::from(auction_timeout_ms)),
        );
        creative_opportunities.insert("slot".to_string(), toml::Value::Array(slot_tables));
        table.insert(
            "creative_opportunities".to_string(),
            toml::Value::Table(creative_opportunities),
        );
        Ok(())
    })
}

/// Enables `[request_signing]` in an existing fixture.
///
/// # Errors
///
/// Returns a fixture-generation error when the envelope is invalid or has no
/// `[request_signing]` section.
pub fn envelope_with_request_signing(envelope_json: &str) -> TestResult<String> {
    let envelope: BlobEnvelope = serde_json::from_str(envelope_json)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    envelope
        .verify()
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let app_config: TrustedServerAppConfig = serde_json::from_value(envelope.data)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let mut settings = app_config.into_settings();
    settings
        .request_signing
        .as_mut()
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration)
                .attach("fixture should configure [request_signing]")
        })?
        .enabled = true;
    let app_config = TrustedServerAppConfig::new(settings)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(format!("{error:?}")))?;
    let data = serde_json::to_value(app_config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    serde_json::to_string(&BlobEnvelope::new(data, envelope.generated_at))
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))
}

/// Retargets an existing fixture without changing its policies or secret references.
pub fn envelope_with_public_origin(envelope_json: &str, public_origin: &str) -> TestResult<String> {
    let envelope: BlobEnvelope = serde_json::from_str(envelope_json)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    envelope
        .verify()
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let app_config: TrustedServerAppConfig = serde_json::from_value(envelope.data)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let mut settings = app_config.into_settings();
    settings.publisher.public_origin = Some(public_origin.to_owned());
    let app_config = TrustedServerAppConfig::new(settings)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(format!("{error:?}")))?;
    let data = serde_json::to_value(app_config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    serde_json::to_string(&BlobEnvelope::new(data, envelope.generated_at))
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))
}

pub fn cloudflare_config_with_public_origin(
    config_json: &str,
    public_origin: &str,
) -> TestResult<String> {
    let mut binding: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let envelope = binding[CONFIG_BLOB_KEY].as_str().ok_or_else(|| {
        Report::new(TestError::ConfigGeneration).attach("missing Cloudflare app-config blob")
    })?;
    binding[CONFIG_BLOB_KEY] =
        serde_json::Value::String(envelope_with_public_origin(envelope, public_origin)?);
    cloudflare_binding_json(&binding)
}

pub fn viceroy_config_with_public_origin(config: &str, public_origin: &str) -> TestResult<String> {
    let mut config: toml::Value = toml::from_str(config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let contents = config
        .get_mut("local_server")
        .and_then(|value| value.get_mut("config_stores"))
        .and_then(|value| value.get_mut(DEFAULT_CONFIG_STORE_ID))
        .and_then(|value| value.get_mut("contents"))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach("missing Viceroy app-config store")
        })?;
    let envelope = contents
        .get(CONFIG_BLOB_KEY)
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach("missing Viceroy app-config blob")
        })?;
    contents[CONFIG_BLOB_KEY] =
        toml::Value::String(envelope_with_public_origin(envelope, public_origin)?);
    toml::to_string(&config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))
}

/// A synthetic `[trusted_forwarder]` credential for a generated runtime config.
pub struct FixtureForwarder<'a> {
    /// Header that carries the credential.
    pub auth_header: &'a str,
    /// Key of the credential in the `trusted_server_secrets` store.
    pub secret_key: &'a str,
    /// Synthetic credential value stored under `secret_key`.
    pub secret_value: &'a str,
}

/// Enables `[trusted_forwarder]` in a generated Viceroy config and stores its
/// synthetic credential in the local `trusted_server_secrets` store.
///
/// Requests that do not carry the credential behave exactly as before.
///
/// # Errors
///
/// Returns a fixture-generation error when the config, its app-config blob or
/// its `trusted_server_secrets` store is missing or invalid.
pub fn viceroy_config_with_trusted_forwarder(
    config: &str,
    forwarder: &FixtureForwarder<'_>,
) -> TestResult<String> {
    let mut config: toml::Value = toml::from_str(config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let local_server = config
        .get_mut("local_server")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach("missing Viceroy local_server table")
        })?;
    let contents = local_server
        .get_mut("config_stores")
        .and_then(|value| value.get_mut(DEFAULT_CONFIG_STORE_ID))
        .and_then(|value| value.get_mut("contents"))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach("missing Viceroy app-config store")
        })?;
    let envelope = contents
        .get(CONFIG_BLOB_KEY)
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach("missing Viceroy app-config blob")
        })?;
    contents[CONFIG_BLOB_KEY] = toml::Value::String(envelope_with_trusted_forwarder(
        envelope,
        forwarder.auth_header,
        forwarder.secret_key,
    )?);
    let secrets = local_server
        .get_mut("secret_stores")
        .and_then(|value| value.get_mut("trusted_server_secrets"))
        .and_then(toml::Value::as_array_mut)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration)
                .attach("missing Viceroy trusted_server_secrets store")
        })?;
    let mut secret = toml::Table::new();
    secret.insert(
        "key".to_owned(),
        toml::Value::String(forwarder.secret_key.to_owned()),
    );
    secret.insert(
        "data".to_owned(),
        toml::Value::String(forwarder.secret_value.to_owned()),
    );
    secrets.push(toml::Value::Table(secret));
    toml::to_string(&config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))
}

/// Adds `[trusted_forwarder]` to an existing fixture without changing anything else.
fn envelope_with_trusted_forwarder(
    envelope_json: &str,
    auth_header: &str,
    secret_key: &str,
) -> TestResult<String> {
    let envelope: BlobEnvelope = serde_json::from_str(envelope_json)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    envelope
        .verify()
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let app_config: TrustedServerAppConfig = serde_json::from_value(envelope.data)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    let mut settings = app_config.into_settings();
    settings.trusted_forwarder = Some(TrustedForwarderConfig {
        auth_header: auth_header.to_owned(),
        shared_secret: Redacted::new(secret_key.to_owned()),
    });
    let app_config = TrustedServerAppConfig::new(settings)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(format!("{error:?}")))?;
    let data = serde_json::to_value(app_config)
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))?;
    serde_json::to_string(&BlobEnvelope::new(data, envelope.generated_at))
        .map_err(|error| Report::new(TestError::ConfigGeneration).attach(error.to_string()))
}

fn table_mut<'a>(table: &'a mut toml::Table, key: &str) -> TestResult<&'a mut toml::Table> {
    table
        .get_mut(key)
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            Report::new(TestError::ConfigGeneration).attach(format!(
                "integration config should contain a `[{key}]` table"
            ))
        })
}

fn cloudflare_binding_json(binding: &serde_json::Value) -> TestResult<String> {
    serde_json::to_string(binding).map_err(|error| {
        Report::new(TestError::ConfigGeneration).attach(format!(
            "failed to serialize Cloudflare config binding: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use trusted_server_core::ec::storage::{EcRuntime, EcStorageSelection};

    #[test]
    fn fastly_ec_fixture_selects_the_declared_logical_store() {
        for config in [
            APP_CONFIG,
            include_str!("../../fixtures/configs/trusted-server.trace.toml"),
            include_str!("../../fixtures/configs/trusted-server.trace-auth.toml"),
        ] {
            let settings = toml::from_str::<TrustedServerAppConfig>(config)
                .expect("should parse the integration configuration")
                .into_settings();
            let selected = settings
                .ec
                .resolve_storage(EcRuntime::Fastly)
                .expect("should resolve Fastly storage without provider preparation");
            assert!(
                matches!(
                    selected,
                    Some(
                        EcStorageSelection::Fastly("trusted_server_kv")
                            | EcStorageSelection::Records("trusted_server_kv")
                    )
                ),
                "should select the logical record store declared by the Fastly application"
            );
        }
    }

    #[test]
    fn fastly_ec_fixture_exposes_seeded_rows_under_the_logical_store() {
        let template: toml::Value = toml::from_str(VICEROY_TEMPLATE)
            .expect("should parse the integration Viceroy template");
        let entries = template["local_server"]["kv_stores"]["trusted_server_kv"]
            .as_array()
            .expect("should expose the declared logical record store");
        for (index, prefix) in ['a', 'b', 'c', 'd', 'e'].into_iter().enumerate() {
            let key = format!("{}.test0{}", prefix.to_string().repeat(64), index + 1);
            assert!(
                entries
                    .iter()
                    .any(|entry| entry["key"].as_str() == Some(&key)),
                "should preserve the seeded EC row {key}"
            );
        }
    }

    #[test]
    fn sigv4_asset_fixture_validates_both_signed_routes() {
        let envelope: serde_json::Value = serde_json::from_str(
            &sigv4_asset_app_config_envelope(8888, "https://127.0.0.1:8443")
                .expect("should generate the SigV4 asset fixture"),
        )
        .expect("should parse the SigV4 asset envelope");
        let routes = envelope["data"]["proxy"]["asset_routes"]
            .as_array()
            .expect("should carry the asset routes");

        assert_eq!(
            routes
                .iter()
                .map(|route| route["prefix"].as_str())
                .collect::<Vec<_>>(),
            vec![Some("/.sigv4-assets/"), Some("/.sigv4-images/")],
            "should keep the plain and the Image Optimizer route"
        );
        assert_eq!(
            routes[1]["image_optimizer"]["enabled"], true,
            "should enable Image Optimizer on the preflight route"
        );
    }

    #[test]
    fn trace_browser_fixture_keeps_auctions_and_shared_assembly_disabled() {
        let envelope: serde_json::Value = serde_json::from_str(
            &integration_app_config_envelope_with_trace(8888, true)
                .expect("should generate normal-browser trace fixture"),
        )
        .expect("should parse trace browser envelope");
        assert_eq!(
            envelope["data"]["auction"]["enabled"], false,
            "should keep the normal browser workflow independent of bidder transport"
        );
        assert!(
            envelope["data"]
                .get("creative_opportunities")
                .is_none_or(serde_json::Value::is_null),
            "should keep shared assembly and configured server slots out of this fixture"
        );
        assert_eq!(
            envelope["data"]["integrations"]["gpt_diagnostics"]["trace_page_enabled"], true,
            "should activate trace only through the explicit isolated configuration"
        );
    }

    #[test]
    fn trace_runtime_boundary_config_enables_only_explicit_fixture() {
        let baseline: serde_json::Value = serde_json::from_str(
            &integration_app_config_envelope(8888).expect("should generate baseline envelope"),
        )
        .expect("should parse baseline envelope");
        assert_ne!(
            baseline["data"]["integrations"]["gpt_diagnostics"]["trace_page_enabled"], true,
            "should keep the trace feature disabled in the ordinary baseline"
        );
        let enabled: serde_json::Value = serde_json::from_str(
            &integration_app_config_envelope_with_trace(8888, true)
                .expect("should generate trace fixture envelope"),
        )
        .expect("should parse trace envelope");
        assert_eq!(
            enabled["data"]["integrations"]["gpt_diagnostics"]["trace_page_enabled"], true,
            "should explicitly enable isolated trace fixture"
        );
    }
    /// Asserts that an envelope's EC storage opens the store only on Fastly.
    fn assert_fastly_only_storage(envelope: &str, fixture: &str) {
        let envelope: edgezero_core::blob_envelope::BlobEnvelope =
            serde_json::from_str(envelope).expect("should parse fixture envelope");
        let settings = serde_json::from_value::<TrustedServerAppConfig>(envelope.data)
            .expect("should read fixture settings")
            .into_settings();
        assert!(
            matches!(
                settings.ec.resolve_storage(EcRuntime::Fastly),
                Ok(Some(EcStorageSelection::Fastly("trusted_server_kv")))
            ),
            "{fixture} should open the identity graph on Fastly"
        );
        for runtime in [EcRuntime::Native, EcRuntime::Cloudflare, EcRuntime::Spin] {
            assert!(
                matches!(settings.ec.resolve_storage(runtime), Ok(None)),
                "{fixture} should run without EC storage on {runtime:?}"
            );
        }
    }

    #[test]
    fn fixtures_select_ec_storage_only_on_fastly() {
        let native = super::integration_app_config_envelope(8888)
            .expect("should generate native fixture envelope");
        assert_fastly_only_storage(&native, "integration");
        for binding in [
            super::cloudflare_config_json(8888),
            super::cloudflare_auction_config_json(8888),
        ] {
            let binding: serde_json::Value =
                serde_json::from_str(&binding.expect("should generate Cloudflare fixture"))
                    .expect("should parse Cloudflare binding");
            let encoded = binding[trusted_server_core::config_payload::CONFIG_BLOB_KEY]
                .as_str()
                .expect("should contain existing envelope");
            assert_fastly_only_storage(encoded, "Cloudflare");
        }
    }

    const FASTLY_CONFIG: &str = include_str!("../../../../fastly.toml");
    const VICEROY_TEMPLATE: &str = include_str!("../../fixtures/configs/viceroy-template.toml");
    const LOGICAL_SECRET_STORE_ID: &str = "trusted_server_secrets";

    #[test]
    fn integration_config_uses_each_runtime_origin_without_changing_upstream() {
        for port in [43121, 43122] {
            let public_origin = format!("http://127.0.0.1:{port}");
            let original =
                integration_app_config_envelope(9999).expect("should build baseline config");
            let json = envelope_with_public_origin(&original, &public_origin)
                .expect("should build runtime-specific config");
            let envelope: BlobEnvelope =
                serde_json::from_str(&json).expect("should parse runtime-specific envelope");
            envelope
                .verify()
                .expect("should verify runtime-specific envelope");

            assert_eq!(
                envelope.data["publisher"]["public_origin"], public_origin,
                "should use the selected runtime listener"
            );
            assert_eq!(
                envelope.data["publisher"]["origin_url"], "http://127.0.0.1:9999",
                "should keep the upstream separate from the runtime listener"
            );
        }
    }

    #[test]
    fn runtime_origin_preserves_custom_trace_config() {
        let original = integration_app_config_envelope_with_trace(9999, true)
            .expect("should build isolated trace config");
        let retargeted = envelope_with_public_origin(&original, "http://127.0.0.1:43132")
            .expect("should retarget trace config");
        let mut before: BlobEnvelope =
            serde_json::from_str(&original).expect("should parse original trace envelope");
        let after: BlobEnvelope =
            serde_json::from_str(&retargeted).expect("should parse retargeted trace envelope");
        after
            .verify()
            .expect("should verify retargeted trace envelope");
        before.data["publisher"]["public_origin"] = serde_json::json!("http://127.0.0.1:43132");
        assert_eq!(
            after.data, before.data,
            "should preserve the isolated trace fixture and all policies when selecting a runtime origin"
        );
        assert_eq!(
            after.data["integrations"]["gpt_diagnostics"]["trace_page_enabled"], true,
            "should keep trace enabled for the custom runtime fixture"
        );
    }

    #[test]
    fn cloudflare_runtime_origin_preserves_custom_auction_config() {
        let original = cloudflare_auction_config_json(9999).expect("should build auction config");
        let retargeted = cloudflare_config_with_public_origin(&original, "http://127.0.0.1:43123")
            .expect("should retarget auction config");
        let original: serde_json::Value =
            serde_json::from_str(&original).expect("should parse original binding");
        let retargeted: serde_json::Value =
            serde_json::from_str(&retargeted).expect("should parse retargeted binding");
        let mut before: BlobEnvelope = serde_json::from_str(
            original[CONFIG_BLOB_KEY]
                .as_str()
                .expect("should contain original blob"),
        )
        .expect("should parse original blob");
        let after: BlobEnvelope = serde_json::from_str(
            retargeted[CONFIG_BLOB_KEY]
                .as_str()
                .expect("should contain retargeted blob"),
        )
        .expect("should parse retargeted blob");
        after.verify().expect("should verify retargeted blob");
        before.data["publisher"]["public_origin"] = serde_json::json!("http://127.0.0.1:43123");
        assert_eq!(
            after.data, before.data,
            "should change only the runtime public origin"
        );
        assert_eq!(
            after.data["auction"]["enabled"], true,
            "should preserve enabled auctions"
        );
    }

    #[test]
    fn viceroy_runtime_origin_preserves_resources_and_config_policy() {
        let envelope = app_config_envelope(9999, false, |_| Ok(()))
            .expect("should build legacy config without a public origin");
        let stores = format!(
            "[local_server.config_stores.{DEFAULT_CONFIG_STORE_ID}]\nformat = \"inline-toml\"\n[local_server.config_stores.{DEFAULT_CONFIG_STORE_ID}.contents]\n{CONFIG_BLOB_KEY} = '''{envelope}'''"
        );
        let config = VICEROY_TEMPLATE.replace("# GENERATED_TRUSTED_SERVER_CONFIG_STORES", &stores);
        let original: toml::Value = toml::from_str(&config).expect("should parse original config");
        let retargeted = viceroy_config_with_public_origin(&config, "http://127.0.0.1:43124")
            .expect("should retarget Viceroy config");
        let mut retargeted: toml::Value =
            toml::from_str(&retargeted).expect("should parse retargeted Viceroy config");
        let contents =
            &mut retargeted["local_server"]["config_stores"][DEFAULT_CONFIG_STORE_ID]["contents"];
        let after: BlobEnvelope = serde_json::from_str(
            contents[CONFIG_BLOB_KEY]
                .as_str()
                .expect("should contain app-config blob"),
        )
        .expect("should parse retargeted blob");
        after.verify().expect("should verify retargeted blob");
        let mut before: BlobEnvelope =
            serde_json::from_str(&envelope).expect("should parse original blob");
        before.data["publisher"]["public_origin"] = serde_json::json!("http://127.0.0.1:43124");
        assert_eq!(
            after.data, before.data,
            "should preserve upstream and config policy"
        );
        contents[CONFIG_BLOB_KEY] = toml::Value::String(envelope);
        assert_eq!(
            retargeted, original,
            "should preserve all other Viceroy resources"
        );
    }

    #[test]
    fn local_fastly_config_defines_runtime_kv_stores() {
        let parsed: toml::Value =
            toml::from_str(FASTLY_CONFIG).expect("should parse root fastly.toml");
        let stores = &parsed["local_server"]["kv_stores"];

        assert!(
            stores.get("counter_store").is_none(),
            "fastly.toml should not declare the Edge Rate Limiting counter as a KV store"
        );
        let ec_entries = stores["trusted_server_kv"]
            .as_array()
            .expect("fastly.toml should expose EC under its declared logical store ID");
        assert!(
            ec_entries.iter().any(|entry| {
                entry["key"].as_str()
                    == Some(
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.test01",
                    )
            }),
            "fastly.toml should preserve the pre-seeded local EC test row"
        );
    }

    #[test]
    fn local_fastly_secret_store_is_exposed_under_its_logical_id() {
        for (name, config) in [
            ("fastly.toml", FASTLY_CONFIG),
            ("Viceroy integration template", VICEROY_TEMPLATE),
        ] {
            let parsed: toml::Value =
                toml::from_str(config).expect("should parse Fastly configuration");
            let local_server = &parsed["local_server"];

            assert!(
                local_server["secret_stores"][LOGICAL_SECRET_STORE_ID].is_array(),
                "{name} should expose the secret store under its logical ID"
            );
            assert!(
                local_server["secret_stores"].get("ts_secrets").is_none(),
                "{name} should not define the legacy physical secret store"
            );
            assert!(
                local_server["config_stores"]
                    .get("edgezero_runtime_env")
                    .is_none(),
                "{name} should not define the legacy runtime selector store"
            );
        }
    }

    #[test]
    fn local_fastly_config_defines_starter_secret_references() {
        let parsed: toml::Value =
            toml::from_str(FASTLY_CONFIG).expect("should parse root fastly.toml");
        let entries = parsed["local_server"]["secret_stores"][LOGICAL_SECRET_STORE_ID]
            .as_array()
            .expect("fastly.toml should define trusted_server_secrets");

        for key in [
            "publisher_proxy_secret",
            "ec_passphrase",
            "handler_password",
        ] {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry["key"].as_str() == Some(key)),
                "fastly.toml should define local value for starter secret `{key}`"
            );
        }
    }
}
