use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

use edgezero_core::outbound::HttpClient;
use edgezero_core::time::MonotonicClock;

use crate::auction::telemetry::{AuctionTelemetrySink, NoopAuctionTelemetrySink};

use super::{
    PlatformConfigStore, PlatformGeo, PlatformKvStore, PlatformSecretStore, PlatformTimer,
};

/// A supplied latitude/longitude pair. Neither coordinate implies a default.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GeoCoordinates {
    /// Latitude coordinate.
    pub latitude: f64,
    /// Longitude coordinate.
    pub longitude: f64,
}

/// Geographic information extracted from a request.
///
/// Country-only results do not imply city or coordinate precision. Populated
/// coordinates retain the flat `latitude`/`longitude` JSON fields used in
/// serialised `AuctionRequest` payloads.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GeoInfo {
    /// City name, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    /// Two-letter country code.
    pub country: String,
    /// Continent name, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continent: Option<String>,
    /// Coordinates, available only as a complete pair.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub coordinates: Option<GeoCoordinates>,
    /// DMA (Designated Market Area) / metro code, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metro_code: Option<i64>,
    /// Region code, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Autonomous System Number (e.g. `7922` = Comcast).
    /// Used to distinguish home ISP vs. corporate VPN.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
}

impl<'de> serde::Deserialize<'de> for GeoInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Deserialising a flattened Option<GeoCoordinates> directly would
        // silently discard an incomplete pair as None. Reject that input.
        #[derive(serde::Deserialize)]
        struct Fields {
            city: Option<String>,
            country: String,
            continent: Option<String>,
            latitude: Option<f64>,
            longitude: Option<f64>,
            metro_code: Option<i64>,
            region: Option<String>,
            asn: Option<u32>,
        }

        let fields = Fields::deserialize(deserializer)?;
        let coordinates = match (fields.latitude, fields.longitude) {
            (Some(latitude), Some(longitude)) => Some(GeoCoordinates {
                latitude,
                longitude,
            }),
            (None, None) => None,
            _ => {
                return Err(serde::de::Error::custom(
                    "latitude and longitude must be supplied together",
                ));
            }
        };
        Ok(Self {
            city: fields.city,
            country: fields.country,
            continent: fields.continent,
            coordinates,
            metro_code: fields.metro_code,
            region: fields.region,
            asn: fields.asn,
        })
    }
}

impl GeoInfo {
    /// Construct country and optional region data without inventing detail.
    #[must_use]
    pub fn country_region(country: impl Into<String>, region: Option<String>) -> Self {
        Self {
            city: None,
            country: country.into(),
            continent: None,
            coordinates: None,
            metro_code: None,
            region,
            asn: None,
        }
    }

    /// Returns supplied coordinates as `"latitude,longitude"`.
    #[must_use]
    pub fn coordinates_string(&self) -> Option<String> {
        self.coordinates
            .map(|coordinates| format!("{},{}", coordinates.latitude, coordinates.longitude))
    }

    /// Checks if a valid metro code is available.
    #[must_use]
    pub fn has_metro_code(&self) -> bool {
        self.metro_code.is_some_and(|code| code > 0)
    }

    /// Returns the trimmed, uppercase two-letter country code.
    ///
    /// # Errors
    ///
    /// Returns [`GeoCodeError::MissingCountry`] for a blank country, and
    /// [`GeoCodeError::InvalidCountry`] unless it is two ASCII letters other
    /// than the unknown-country codes `XX` and `ZZ`.
    pub(crate) fn normalized_country(&self) -> Result<String, GeoCodeError> {
        let country = self.country.trim_ascii().to_ascii_uppercase();
        if country.is_empty() {
            return Err(GeoCodeError::MissingCountry);
        }
        if country.len() != 2
            || !country.bytes().all(|byte| byte.is_ascii_alphabetic())
            || matches!(country.as_str(), "XX" | "ZZ")
        {
            return Err(GeoCodeError::InvalidCountry);
        }
        Ok(country)
    }

    /// Returns the trimmed, uppercase subdivision code within `country`
    /// (`CA` for both `ca` and `US-CA`).
    ///
    /// `country` must come from [`GeoInfo::normalized_country`].
    ///
    /// # Errors
    ///
    /// Returns [`GeoCodeError::MissingRegion`] for an absent or blank region,
    /// and [`GeoCodeError::InvalidRegion`] for another country's prefix or a
    /// code that is not one to three ASCII letters or digits.
    pub(crate) fn normalized_region(&self, country: &str) -> Result<String, GeoCodeError> {
        let region = self
            .region
            .as_deref()
            .map(|region| region.trim_ascii().to_ascii_uppercase())
            .filter(|region| !region.is_empty())
            .ok_or(GeoCodeError::MissingRegion)?;
        let subdivision = match region.split_once('-') {
            Some((prefix, subdivision)) if prefix == country => subdivision,
            Some(_) => return Err(GeoCodeError::InvalidRegion),
            None => region.as_str(),
        };
        if !(1..=3).contains(&subdivision.len())
            || !subdivision.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(GeoCodeError::InvalidRegion);
        }
        Ok(subdivision.to_string())
    }
}

/// Why a [`GeoInfo`] cannot supply a usable country or region code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GeoCodeError {
    MissingCountry,
    InvalidCountry,
    MissingRegion,
    InvalidRegion,
}

impl GeoCodeError {
    /// Stable snake-case reason for logs.
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::MissingCountry => "missing_country",
            Self::InvalidCountry => "invalid_country",
            Self::MissingRegion => "missing_region",
            Self::InvalidRegion => "invalid_region",
        }
    }
}

/// Per-request client metadata extracted once at the adapter entry point.
#[derive(Debug, Clone, Default)]
pub struct ClientInfo {
    /// Client IP address, if available.
    pub client_ip: Option<IpAddr>,
    /// TLS protocol version string, if the connection used TLS.
    pub tls_protocol: Option<String>,
    /// OpenSSL cipher name, if the connection used TLS.
    pub tls_cipher: Option<String>,
    /// TLS JA4 fingerprint, if the platform exposes it.
    pub tls_ja4: Option<String>,
    /// HTTP/2 client fingerprint, if the platform exposes it.
    pub h2_fingerprint: Option<String>,
    /// Edge server hostname, if available.
    pub server_hostname: Option<String>,
    /// Edge server region, if available.
    pub server_region: Option<String>,
}

/// Edge-visible name used to open a config or secret store at runtime.
///
/// Passed to read methods on [`super::PlatformConfigStore`] and
/// [`super::PlatformSecretStore`]. Distinct from [`StoreId`] to prevent
/// accidentally passing a management API identifier where a runtime name is
/// expected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, derive_more::Display)]
pub struct StoreName(String);

impl From<String> for StoreName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for StoreName {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl AsRef<str> for StoreName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Management API identifier used to write to a config or secret store.
///
/// Passed to write methods on [`super::PlatformConfigStore`] and
/// [`super::PlatformSecretStore`]. Distinct from [`StoreName`] to prevent
/// accidentally passing a runtime store name where a management API
/// identifier is expected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, derive_more::Display)]
pub struct StoreId(String);

impl From<String> for StoreId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for StoreId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl AsRef<str> for StoreId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Cloneable container of platform services for a single request.
#[derive(Clone)]
pub struct RuntimeServices {
    pub(crate) signing_snapshot: Option<Arc<crate::request_signing::SigningSnapshot>>,
    /// Access to key-value config stores.
    pub(crate) config_store: Arc<dyn PlatformConfigStore>,
    /// Access to encrypted secret stores.
    pub(crate) secret_store: Arc<dyn PlatformSecretStore>,
    /// Generic runtime KV store.
    ///
    /// No adapter provides one: every adapter passes an unavailable store, so
    /// reads and writes answer `KvError::Unavailable`. Identity records use
    /// `EdgeZero`'s prepared record service instead.
    pub(crate) kv_store: Arc<dyn PlatformKvStore>,
    /// Shared transformed-template cache. Defaults to
    /// [`UnavailableTemplateCache`], so adapters without one degrade to transforming
    /// per request rather than failing. See
    /// [`crate::platform::template_cache`].
    pub(crate) template_cache: Arc<dyn super::PlatformTemplateCache>,
    /// Platform-specific cold-response template assembler.
    ///
    /// Defaults to [`super::UnavailableTemplateAssembler`]. Core retains a portable
    /// byte-seam fallback when this service is unavailable or rejects a document.
    pub(crate) template_assembler: Arc<dyn super::PlatformTemplateAssembler>,
    /// `EdgeZero` outbound HTTP client for this request, with the proxy marker off.
    pub(crate) outbound_client: HttpClient,
    /// Monotonic clock paired with this request's admitted ingress lifetime.
    ///
    /// Outbound deadlines and post-delivery budgets read this clock, so they
    /// share one clock domain with the outbound client.
    pub(crate) clock: MonotonicClock,
    /// Geographic information lookup.
    pub(crate) geo: Arc<dyn PlatformGeo>,
    /// Auction telemetry sink.
    pub(crate) auction_telemetry_sink: Arc<dyn AuctionTelemetrySink>,
    /// Per-request client metadata extracted at the entry point.
    pub(crate) client_info: ClientInfo,
    /// Optional cooperative timer; absent on blocking host runtimes.
    pub(crate) timer: Option<Arc<dyn PlatformTimer>>,
}

impl RuntimeServices {
    /// Attach the immutable signing state selected at application startup.
    ///
    /// # Examples
    /// ```ignore
    /// let services = services.with_signing_snapshot(snapshot.as_ref());
    /// ```
    #[must_use]
    pub fn with_signing_snapshot(
        mut self,
        snapshot: Option<&Arc<crate::request_signing::SigningSnapshot>>,
    ) -> Self {
        self.signing_snapshot = snapshot.cloned();
        self
    }

    /// Create a builder for [`RuntimeServices`].
    ///
    /// Adapter crates should use this builder rather than constructing
    /// [`RuntimeServices`] directly, so that any future invariants on the
    /// struct are enforced in one place.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let services = RuntimeServices::builder()
    ///     .config_store(Arc::new(MyConfigStore))
    ///     .secret_store(Arc::new(MySecretStore))
    ///     .kv_store(kv_store)
    ///     .outbound_client(outbound_client.with_proxy_marker(false))
    ///     .clock(ctx.monotonic_clock())
    ///     .geo(Arc::new(MyGeo))
    ///     .client_info(client_info)
    ///     .build();
    /// ```
    #[must_use]
    pub fn builder() -> RuntimeServicesBuilder {
        RuntimeServicesBuilder::new()
    }

    /// Return the request's optional cooperative timer.
    #[must_use]
    pub fn timer(&self) -> Option<&dyn PlatformTimer> {
        self.timer.as_deref()
    }

    /// Returns the config store service.
    #[must_use]
    pub fn config_store(&self) -> &dyn PlatformConfigStore {
        &*self.config_store
    }

    /// Returns the secret store service.
    #[must_use]
    pub fn secret_store(&self) -> &dyn PlatformSecretStore {
        &*self.secret_store
    }

    /// Returns the KV store service.
    #[must_use]
    pub fn kv_store(&self) -> &dyn PlatformKvStore {
        &*self.kv_store
    }

    /// The shared transformed-template cache.
    #[must_use]
    pub fn template_cache(&self) -> &dyn super::PlatformTemplateCache {
        &*self.template_cache
    }

    /// Returns the platform-specific cold-response template assembler.
    #[must_use]
    pub fn template_assembler(&self) -> &dyn super::PlatformTemplateAssembler {
        &*self.template_assembler
    }

    /// Returns the request's `EdgeZero` outbound HTTP client.
    #[must_use]
    pub fn outbound_client(&self) -> &HttpClient {
        &self.outbound_client
    }

    /// Returns the monotonic clock paired with this request.
    #[must_use]
    pub fn clock(&self) -> &MonotonicClock {
        &self.clock
    }

    /// Returns the platform geo lookup service.
    #[must_use]
    pub fn geo(&self) -> &dyn PlatformGeo {
        &*self.geo
    }

    /// Returns the auction telemetry sink.
    #[must_use]
    pub fn auction_telemetry_sink(&self) -> &dyn AuctionTelemetrySink {
        &*self.auction_telemetry_sink
    }

    /// Returns per-request client metadata (IP address, TLS details).
    #[must_use]
    pub fn client_info(&self) -> &ClientInfo {
        &self.client_info
    }

    /// Wrap the KV store in a [`super::KvHandle`] for ergonomic access to
    /// JSON helpers, pagination, and validation.
    #[must_use]
    pub fn kv_handle(&self) -> super::KvHandle {
        super::KvHandle::new(self.kv_store.clone())
    }

    /// Returns a clone of this instance with the KV store replaced by `store`.
    ///
    /// Adapters use this to lazily inject the request-specific KV store for
    /// handlers that require one without rebuilding the rest of the runtime
    /// services graph.
    #[must_use]
    pub fn with_kv_store(self, store: Arc<dyn PlatformKvStore>) -> Self {
        Self {
            kv_store: store,
            ..self
        }
    }

    /// Returns a clone of this instance with the template cache replaced.
    #[must_use]
    pub fn with_template_cache(self, cache: Arc<dyn super::PlatformTemplateCache>) -> Self {
        Self {
            template_cache: cache,
            ..self
        }
    }

    /// Returns a clone of this instance with the template assembler replaced.
    #[must_use]
    pub fn with_template_assembler(
        self,
        assembler: Arc<dyn super::PlatformTemplateAssembler>,
    ) -> Self {
        Self {
            template_assembler: assembler,
            ..self
        }
    }
}

impl fmt::Debug for RuntimeServices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeServices")
            .field("client_info", &self.client_info)
            .finish_non_exhaustive()
    }
}

/// Builder for [`RuntimeServices`].
///
/// Obtain a builder via [`RuntimeServices::builder`] and set each service
/// before calling [`RuntimeServicesBuilder::build`].
pub struct RuntimeServicesBuilder {
    config_store: Option<Arc<dyn PlatformConfigStore>>,
    secret_store: Option<Arc<dyn PlatformSecretStore>>,
    kv_store: Option<Arc<dyn PlatformKvStore>>,
    template_cache: Option<Arc<dyn super::PlatformTemplateCache>>,
    template_assembler: Option<Arc<dyn super::PlatformTemplateAssembler>>,
    outbound_client: Option<HttpClient>,
    clock: Option<MonotonicClock>,
    geo: Option<Arc<dyn PlatformGeo>>,
    auction_telemetry_sink: Option<Arc<dyn AuctionTelemetrySink>>,
    client_info: Option<ClientInfo>,
    timer: Option<Arc<dyn PlatformTimer>>,
}

impl RuntimeServicesBuilder {
    fn new() -> Self {
        Self {
            config_store: None,
            secret_store: None,
            kv_store: None,
            template_cache: None,
            template_assembler: None,
            outbound_client: None,
            clock: None,
            geo: None,
            auction_telemetry_sink: None,
            client_info: None,
            timer: None,
        }
    }

    /// Set the cooperative timer for request-time yielding work.
    #[must_use]
    pub fn timer(mut self, timer: Arc<dyn PlatformTimer>) -> Self {
        self.timer = Some(timer);
        self
    }

    /// Set the config store implementation.
    #[must_use]
    pub fn config_store(mut self, config_store: Arc<dyn PlatformConfigStore>) -> Self {
        self.config_store = Some(config_store);
        self
    }

    /// Set the secret store implementation.
    #[must_use]
    pub fn secret_store(mut self, secret_store: Arc<dyn PlatformSecretStore>) -> Self {
        self.secret_store = Some(secret_store);
        self
    }

    /// Set the shared transformed-template cache.
    #[must_use]
    pub fn template_cache(mut self, cache: Arc<dyn super::PlatformTemplateCache>) -> Self {
        self.template_cache = Some(cache);
        self
    }

    /// Set the platform-specific cold-response template assembler.
    #[must_use]
    pub fn template_assembler(
        mut self,
        assembler: Arc<dyn super::PlatformTemplateAssembler>,
    ) -> Self {
        self.template_assembler = Some(assembler);
        self
    }

    /// Set the KV store implementation.
    #[must_use]
    pub fn kv_store(mut self, kv_store: Arc<dyn PlatformKvStore>) -> Self {
        self.kv_store = Some(kv_store);
        self
    }

    /// Set the request's `EdgeZero` outbound HTTP client.
    ///
    /// Adapters pass the client from the request context with the proxy
    /// marker off.
    #[must_use]
    pub fn outbound_client(mut self, outbound_client: HttpClient) -> Self {
        self.outbound_client = Some(outbound_client);
        self
    }

    /// Set the monotonic clock paired with the request.
    #[must_use]
    pub fn clock(mut self, clock: MonotonicClock) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Set the geo lookup implementation.
    #[must_use]
    pub fn geo(mut self, geo: Arc<dyn PlatformGeo>) -> Self {
        self.geo = Some(geo);
        self
    }

    /// Set the auction telemetry sink.
    #[must_use]
    pub fn auction_telemetry_sink(
        mut self,
        auction_telemetry_sink: Arc<dyn AuctionTelemetrySink>,
    ) -> Self {
        self.auction_telemetry_sink = Some(auction_telemetry_sink);
        self
    }

    /// Set the per-request client metadata.
    #[must_use]
    pub fn client_info(mut self, client_info: ClientInfo) -> Self {
        self.client_info = Some(client_info);
        self
    }

    /// Construct [`RuntimeServices`] from the accumulated configuration.
    ///
    /// # Panics
    ///
    /// Panics if any required service has not been set via the builder methods.
    #[must_use]
    pub fn build(self) -> RuntimeServices {
        RuntimeServices {
            signing_snapshot: None,
            timer: self.timer,
            config_store: self
                .config_store
                .expect("should set config_store before building RuntimeServices"),
            secret_store: self
                .secret_store
                .expect("should set secret_store before building RuntimeServices"),
            kv_store: self
                .kv_store
                .expect("should set kv_store before building RuntimeServices"),
            // Defaulted rather than required: an adapter with no template cache
            // should degrade to transforming per request, not fail to build.
            template_cache: self
                .template_cache
                .unwrap_or_else(|| Arc::new(super::UnavailableTemplateCache)),
            template_assembler: self
                .template_assembler
                .unwrap_or_else(|| Arc::new(super::UnavailableTemplateAssembler)),
            outbound_client: self
                .outbound_client
                .expect("should set outbound_client before building RuntimeServices"),
            clock: self
                .clock
                .expect("should set clock before building RuntimeServices"),
            geo: self
                .geo
                .expect("should set geo before building RuntimeServices"),
            auction_telemetry_sink: self
                .auction_telemetry_sink
                .unwrap_or_else(|| Arc::new(NoopAuctionTelemetrySink)),
            client_info: self
                .client_info
                .expect("should set client_info before building RuntimeServices"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GeoCodeError, GeoInfo};

    #[test]
    fn normalizes_country_and_region_codes() {
        for (country, region, expected) in [
            (" us \n", Some(" ca\t"), Ok(("US", Ok("CA")))),
            ("us", Some("us-ca"), Ok(("US", Ok("CA")))),
            ("GB", Some("ENG"), Ok(("GB", Ok("ENG")))),
            ("FR", Some("75"), Ok(("FR", Ok("75")))),
            ("US", None, Ok(("US", Err(GeoCodeError::MissingRegion)))),
            (
                "US",
                Some(" "),
                Ok(("US", Err(GeoCodeError::MissingRegion))),
            ),
            (
                "US",
                Some("C-A"),
                Ok(("US", Err(GeoCodeError::InvalidRegion))),
            ),
            (
                "US",
                Some("US-"),
                Ok(("US", Err(GeoCodeError::InvalidRegion))),
            ),
            (
                "US",
                Some("CAL1"),
                Ok(("US", Err(GeoCodeError::InvalidRegion))),
            ),
            (
                "US",
                Some("CA!"),
                Ok(("US", Err(GeoCodeError::InvalidRegion))),
            ),
            (
                "US",
                Some("GB-LND"),
                Ok(("US", Err(GeoCodeError::InvalidRegion))),
            ),
            ("", Some("CA"), Err(GeoCodeError::MissingCountry)),
            (" ", None, Err(GeoCodeError::MissingCountry)),
            ("XX", Some("CA"), Err(GeoCodeError::InvalidCountry)),
            ("ZZ", Some("CA"), Err(GeoCodeError::InvalidCountry)),
            ("U1", Some("CA"), Err(GeoCodeError::InvalidCountry)),
            ("USA", Some("CA"), Err(GeoCodeError::InvalidCountry)),
            ("ÜS", Some("CA"), Err(GeoCodeError::InvalidCountry)),
        ] {
            let geo = GeoInfo::country_region(country, region.map(str::to_string));
            let actual = geo.normalized_country().map(|country| {
                let region = geo.normalized_region(&country);
                (country, region)
            });
            let expected =
                expected.map(|(country, region)| (country.to_string(), region.map(str::to_string)));

            assert_eq!(
                actual, expected,
                "should normalize country {country:?} and region {region:?}"
            );
        }
    }
}
