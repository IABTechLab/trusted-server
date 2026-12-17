//! Platform abstraction layer for `trusted-server-core`.
//!
//! This module defines platform-neutral service contracts and request-scoped
//! runtime state. Concrete implementations live in adapter crates such as
//! `trusted-server-adapter-fastly`.
//!
//! ## Traits
//!
//! - [`PlatformConfigStore`] — key-value config store access
//! - [`PlatformSecretStore`] — encrypted secret store access
//! - [`PlatformKvStore`] — (re-exported from `edgezero_core`)
//! - [`PlatformGeo`] — geographic information lookup
//! - [`PlatformTemplateAssembler`] — cold-response shared-template assembly
//! - [`PlatformTemplateCache`] — shared transformed-template caching
//!
//! ## Platform-Agnostic Components
//!
//! The following components were evaluated for platform-specific behavior
//! (verified 2026-03-31; see `docs/superpowers/plans/2026-03-31-pr8-content-rewriting-verification.md`)
//! and found to have a platform-agnostic rewriting pipeline. No
//! platform trait is required; future adapters (Cloudflare Workers, Axum, Spin) need not provide
//! any content-rewriting implementation:
//!
//! - **Content rewriting** — `html_processor`, `streaming_processor`,
//!   `streaming_replacer`, and `rsc_flight` modules use only standard Rust
//!   (`std::io::Read`/`Write`, `lol_html`, `flate2`, `brotli`). The pipeline
//!   is accessed via [`StreamingPipeline::process`](crate::streaming_processor::StreamingPipeline::process) which
//!   accepts any reader that implements `std::io::Read`.
//!
//!   No `PlatformContentRewriter` trait exists or is needed.
//!

mod error;
mod kv;
mod template_assembly;
mod template_cache;
#[cfg(test)]
pub(crate) mod test_support;
mod timed_kv;
mod timer;
mod traits;
mod types;

pub use edgezero_core::key_value_store::{KvError, KvHandle, KvStore as PlatformKvStore};
pub use edgezero_core::outbound::HttpClient;
pub use edgezero_core::time::MonotonicClock;
pub use error::PlatformError;
pub use kv::UnavailableKvStore;
pub use template_assembly::{
    PlatformTemplateAssembler, TemplateAssemblyError, UnavailableTemplateAssembler,
    contains_publisher_esi_directive,
};
pub use template_cache::{
    PlatformTemplateCache, PlatformTemplateCacheReservation, REPLAYABLE_POLICY_HEADERS,
    TEMPLATE_CACHE_PURGE_ALL_SURROGATE_KEY, TEMPLATE_SCHEMA_VERSION, TemplateCacheError,
    TemplateCacheKey, TemplateCacheLookup, TemplateCacheMiss, TemplateCacheReservation,
    TemplateCookieValue, TemplateEntry, TemplateMetadata, TemplateMetadataEncodeError,
    UnavailableTemplateCache, VaryHeaderValues, VarySpec, reader_url_surrogate_key,
};
pub use timed_kv::TimedKvStore;
pub use timer::PlatformTimer;
pub use traits::{PlatformConfigStore, PlatformGeo, PlatformSecretStore};
pub(crate) use types::GeoCodeError;
pub use types::{
    ClientInfo, GeoCoordinates, GeoInfo, RuntimeServices, RuntimeServicesBuilder, StoreId,
    StoreName,
};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use edgezero_core::key_value_store::KvPage;

    use super::test_support::{noop_services, noop_services_with_client_ip};
    use super::*;

    #[test]
    fn runtime_timer_is_optional() {
        let services = noop_services();
        assert!(
            services.timer().is_none(),
            "should allow platforms without cooperative timers"
        );
    }

    struct MarkerKvStore(&'static str);

    #[async_trait(?Send)]
    impl PlatformKvStore for MarkerKvStore {
        async fn get_bytes(&self, key: &str) -> Result<Option<Bytes>, KvError> {
            if key == "marker" {
                Ok(Some(Bytes::from(self.0.to_owned())))
            } else {
                Ok(None)
            }
        }

        async fn put_bytes(&self, _key: &str, _value: Bytes) -> Result<(), KvError> {
            Ok(())
        }

        async fn put_bytes_with_ttl(
            &self,
            _key: &str,
            _value: Bytes,
            _ttl: Duration,
        ) -> Result<(), KvError> {
            Ok(())
        }

        async fn delete(&self, _key: &str) -> Result<(), KvError> {
            Ok(())
        }

        async fn list_keys_page(
            &self,
            _prefix: &str,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> Result<KvPage, KvError> {
            Ok(KvPage::default())
        }
    }

    fn _assert_config_store_object_safe(_: &dyn PlatformConfigStore) {}
    fn _assert_secret_store_object_safe(_: &dyn PlatformSecretStore) {}
    fn _assert_kv_store_object_safe(_: &dyn PlatformKvStore) {}
    fn _assert_geo_object_safe(_: &dyn PlatformGeo) {}
    // Arc<dyn Trait> requires the trait impl to be Send + Sync. The assertion
    // below documents that RuntimeServices itself satisfies those bounds — the
    // compiler verifies this at the point where RuntimeServices is constructed.
    fn _assert_runtime_services_send_sync()
    where
        RuntimeServices: Send + Sync,
    {
    }

    #[test]
    fn runtime_services_can_be_constructed_and_cloned() {
        let services = noop_services();
        let cloned = services.clone();

        assert!(
            cloned.client_info().client_ip.is_none(),
            "should preserve client_ip through clone"
        );
        assert!(
            cloned.client_info().tls_protocol.is_none(),
            "should preserve tls_protocol through clone"
        );
    }

    struct MarkerTimer;
    impl PlatformTimer for MarkerTimer {
        fn delay(&self, _: Duration) -> futures::future::LocalBoxFuture<'static, ()> {
            Box::pin(futures::future::ready(()))
        }
    }

    #[test]
    fn runtime_timer_survives_cloning_and_service_replacement() {
        let mut services = noop_services();
        services.timer = Some(Arc::new(MarkerTimer));
        let replaced = services
            .clone()
            .with_kv_store(Arc::new(MarkerKvStore("example")))
            .with_template_cache(Arc::new(UnavailableTemplateCache))
            .with_template_assembler(Arc::new(UnavailableTemplateAssembler));
        assert!(
            Arc::ptr_eq(
                services
                    .timer
                    .as_ref()
                    .expect("should retain the original timer"),
                replaced
                    .timer
                    .as_ref()
                    .expect("should preserve the timer through service replacement")
            ),
            "should preserve the same timer capability"
        );
        futures::executor::block_on(
            replaced
                .timer()
                .expect("should expose the installed timer")
                .delay(Duration::ZERO),
        );
    }

    #[test]
    fn runtime_services_geo_lookup_returns_none_for_no_ip() {
        let services = noop_services();
        let result = services
            .geo()
            .lookup(services.client_info().client_ip)
            .expect("should not fail for noop geo with no ip");
        assert!(result.is_none(), "should return None when no IP is present");
    }

    #[test]
    fn runtime_services_with_kv_store_replaces_only_the_new_clone() {
        let services = noop_services_with_client_ip(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)));
        let replaced = services
            .clone()
            .with_kv_store(Arc::new(MarkerKvStore("replaced")));

        let original_value = futures::executor::block_on(services.kv_store().get_bytes("marker"))
            .expect("should query the original noop store");
        let replaced_value = futures::executor::block_on(replaced.kv_store().get_bytes("marker"))
            .expect("should query the replaced marker store");

        assert_eq!(
            original_value, None,
            "should keep the original RuntimeServices KV store unchanged"
        );
        assert_eq!(
            replaced_value,
            Some(Bytes::from_static(b"replaced")),
            "should expose the replacement KV store through kv_store()"
        );
        assert_eq!(
            replaced.client_info().client_ip,
            services.client_info().client_ip,
            "should preserve client_info through with_kv_store"
        );
    }

    #[test]
    fn geo_info_coordinates_string_formats_correctly() {
        let geo = GeoInfo {
            city: Some("New York".to_owned()),
            country: "US".to_owned(),
            continent: Some("NorthAmerica".to_owned()),
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 40.7128,
                longitude: -74.0060,
            }),
            metro_code: Some(501),
            region: Some("NY".to_owned()),
            asn: None,
        };

        assert_eq!(
            geo.coordinates_string(),
            Some("40.7128,-74.006".to_owned()),
            "should format coordinates as lat,lon"
        );
    }

    #[test]
    fn geo_info_full_serialization_preserves_flat_fields() {
        let original = serde_json::json!({
            "city": "San Francisco",
            "country": "US",
            "continent": "NorthAmerica",
            "latitude": 37.7749,
            "longitude": -122.4194,
            "metro_code": 807,
            "region": "CA",
            "asn": 7922
        });
        let geo: GeoInfo = serde_json::from_value(original.clone())
            .expect("should deserialize the existing populated wire format");
        assert_eq!(
            geo.coordinates,
            Some(GeoCoordinates {
                latitude: 37.7749,
                longitude: -122.4194,
            }),
            "should deserialize the supplied San Francisco latitude and longitude as a pair"
        );
        assert_eq!(
            serde_json::to_value(&geo).expect("should serialize geo"),
            original,
            "should preserve all supplied full Geo fields when serializing to JSON"
        );
        assert_eq!(
            serde_json::to_string(&geo).expect("should serialize full geo"),
            r#"{"city":"San Francisco","country":"US","continent":"NorthAmerica","latitude":37.7749,"longitude":-122.4194,"metro_code":807,"region":"CA","asn":7922}"#,
            "should retain the existing flat field order for fully populated Geo JSON"
        );
    }

    #[test]
    fn geo_info_partial_serialization_omits_unavailable_fields() {
        for region in [None, Some("CA".to_owned())] {
            let geo = GeoInfo::country_region("US", region.clone());
            let mut expected = serde_json::json!({"country": "US"});
            if let Some(region) = region {
                expected["region"] = serde_json::json!(region);
            }
            let serialized = serde_json::to_value(&geo).expect("should serialize partial geo");
            assert_eq!(
                serialized, expected,
                "should serialize only country and the supplied region for partial Geo: {geo:?}"
            );
            assert_eq!(
                serde_json::from_value::<GeoInfo>(serialized)
                    .expect("should deserialize country without coordinates"),
                geo,
                "should round-trip partial US Geo without inventing detail: {geo:?}"
            );
            assert_eq!(
                geo.coordinates_string(),
                None,
                "should omit coordinates for partial US Geo: {geo:?}"
            );
            assert!(
                !geo.has_metro_code(),
                "should report no metro code for partial US Geo: {geo:?}"
            );
        }
    }

    #[test]
    fn geo_info_rejects_incomplete_coordinate_pairs() {
        for input in [
            serde_json::json!({"country": "US", "latitude": 0.0}),
            serde_json::json!({"country": "US", "longitude": 0.0}),
            serde_json::json!({"country": "US", "latitude": 0.0, "longitude": null}),
        ] {
            let error = serde_json::from_value::<GeoInfo>(input)
                .expect_err("should reject half a coordinate pair");
            assert!(
                error.to_string().contains("supplied together"),
                "should explain that incomplete or null coordinate pairs must be supplied together"
            );
        }
    }

    #[test]
    fn geo_info_preserves_supplied_zero_coordinates() {
        let original = serde_json::json!({"country": "US", "latitude": 0.0, "longitude": 0.0});
        let geo: GeoInfo = serde_json::from_value(original.clone())
            .expect("should accept a supplied zero coordinate pair");
        assert_eq!(
            geo.coordinates_string().as_deref(),
            Some("0,0"),
            "should format a supplied zero coordinate pair rather than omit it"
        );
        assert_eq!(
            serde_json::to_value(geo).expect("should serialize geo"),
            original,
            "should preserve supplied zero latitude and longitude when serializing Geo"
        );
    }

    #[test]
    fn geo_info_has_metro_code_returns_true_for_nonzero() {
        let geo = GeoInfo {
            city: None,
            country: String::new(),
            continent: None,
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            }),
            metro_code: Some(807),
            region: None,
            asn: None,
        };
        assert!(
            geo.has_metro_code(),
            "should return true for non-zero metro code"
        );
    }

    #[test]
    fn geo_info_has_metro_code_returns_false_for_zero() {
        let geo = GeoInfo {
            city: None,
            country: String::new(),
            continent: None,
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 0.0,
                longitude: 0.0,
            }),
            metro_code: Some(0),
            region: None,
            asn: None,
        };
        assert!(
            !geo.has_metro_code(),
            "should return false for zero metro code"
        );
    }
}
