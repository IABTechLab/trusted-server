//! Geographic location utilities for the trusted server.
//!
//! This module provides response-header injection for the platform-neutral
//! [`GeoInfo`] type.
//!
//! The [`GeoInfo`] data type is defined in [`crate::platform`] as platform-
//! neutral data; this module re-exports it and adds helper methods for HTTP
//! response header injection.

use edgezero_core::body::Body as EdgeBody;
use http::{HeaderValue, Response};

pub use crate::platform::GeoInfo;

use crate::constants::{
    HEADER_X_GEO_CITY, HEADER_X_GEO_CONTINENT, HEADER_X_GEO_COORDINATES, HEADER_X_GEO_COUNTRY,
    HEADER_X_GEO_INFO_AVAILABLE, HEADER_X_GEO_METRO_CODE, HEADER_X_GEO_REGION,
};

/// Removes the geographic detail headers from a response.
///
/// An origin response may already carry them. Only the request's own geo
/// lookup may supply them, so a response must not keep a location from
/// upstream, whether or not that lookup found one.
pub fn remove_geo_detail_headers(headers: &mut http::HeaderMap) {
    for name in [
        HEADER_X_GEO_CITY,
        HEADER_X_GEO_COUNTRY,
        HEADER_X_GEO_CONTINENT,
        HEADER_X_GEO_COORDINATES,
        HEADER_X_GEO_METRO_CODE,
        HEADER_X_GEO_REGION,
    ] {
        headers.remove(name);
    }
}

impl GeoInfo {
    /// Sets geo information headers on the response.
    ///
    /// Adds available geographic fields and `x-geo-info-available: true`.
    /// Optional fields set to `None` are omitted. Supplied empty city values
    /// and zero coordinates are emitted as supplied. Metro codes are emitted
    /// only when positive, and invalid header values are skipped.
    pub fn set_response_headers(&self, response: &mut Response<EdgeBody>) {
        let headers = response.headers_mut();
        // Missing request detail must not retain a different location from
        // the origin response.
        remove_geo_detail_headers(headers);

        if let Some(ref city) = self.city {
            insert_geo_header(headers, HEADER_X_GEO_CITY, city);
        }
        insert_geo_header(headers, HEADER_X_GEO_COUNTRY, &self.country);
        if let Some(ref continent) = self.continent {
            insert_geo_header(headers, HEADER_X_GEO_CONTINENT, continent);
        }
        if let Some(coordinates) = self.coordinates_string() {
            insert_geo_header(headers, HEADER_X_GEO_COORDINATES, &coordinates);
        }
        if let Some(code) = self.metro_code.filter(|code| *code > 0) {
            let metro_code = code.to_string();
            insert_geo_header(headers, HEADER_X_GEO_METRO_CODE, &metro_code);
        }
        if let Some(ref region) = self.region {
            insert_geo_header(headers, HEADER_X_GEO_REGION, region);
        }
        headers.insert(
            HEADER_X_GEO_INFO_AVAILABLE,
            HeaderValue::from_static("true"),
        );
    }
}

fn insert_geo_header(headers: &mut http::HeaderMap, name: http::header::HeaderName, value: &str) {
    match HeaderValue::from_bytes(value.as_bytes()) {
        Ok(header_value) => {
            headers.insert(name, header_value);
        }
        Err(_) => {
            log::warn!("Skipping invalid geo header value for {}", name.as_str());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgezero_core::body::Body as EdgeBody;
    use http::Response as HttpResponse;

    fn sample_geo_info() -> GeoInfo {
        GeoInfo {
            city: Some("San Francisco".to_string()),
            country: "US".to_string(),
            continent: Some("NorthAmerica".to_string()),
            coordinates: Some(crate::platform::GeoCoordinates {
                latitude: 37.7749,
                longitude: -122.4194,
            }),
            metro_code: Some(807),
            region: Some("CA".to_string()),
            asn: None,
        }
    }

    fn build_response() -> HttpResponse<EdgeBody> {
        HttpResponse::builder()
            .status(http::StatusCode::OK)
            .body(EdgeBody::empty())
            .expect("should build response")
    }

    #[test]
    fn set_response_headers_sets_all_geo_headers() {
        let geo = sample_geo_info();
        let mut response = build_response();

        geo.set_response_headers(&mut response);

        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_CITY)
                .expect("should have city header")
                .to_str()
                .expect("should be valid str"),
            "San Francisco",
            "should set city header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_COUNTRY)
                .expect("should have country header")
                .to_str()
                .expect("should be valid str"),
            "US",
            "should set country header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_CONTINENT)
                .expect("should have continent header")
                .to_str()
                .expect("should be valid str"),
            "NorthAmerica",
            "should set continent header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_COORDINATES)
                .expect("should have coordinates header")
                .to_str()
                .expect("should be valid str"),
            "37.7749,-122.4194",
            "should set coordinates header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_METRO_CODE)
                .expect("should have metro code header")
                .to_str()
                .expect("should be valid str"),
            "807",
            "should set metro code header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_REGION)
                .expect("should have region header")
                .to_str()
                .expect("should be valid str"),
            "CA",
            "should set region header"
        );
        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_INFO_AVAILABLE)
                .expect("should have info available header")
                .to_str()
                .expect("should be valid str"),
            "true",
            "should set geo info available to true"
        );
    }

    #[test]
    fn set_response_headers_keeps_non_ascii_place_names() {
        let geo = GeoInfo {
            city: Some("Zürich".to_string()),
            ..sample_geo_info()
        };
        let mut response = build_response();

        geo.set_response_headers(&mut response);

        assert_eq!(
            response
                .headers()
                .get(HEADER_X_GEO_CITY)
                .map(HeaderValue::as_bytes),
            Some("Zürich".as_bytes()),
            "should keep the UTF-8 city octets"
        );
    }

    #[test]
    fn set_response_headers_only_emits_available_detail() {
        let partial = |region| GeoInfo::country_region("US", region);
        for (case, geo, region, city, continent, coordinates, metro) in [
            (
                "partial without region",
                partial(None),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "partial with region",
                partial(Some("CA".to_owned())),
                Some("CA"),
                None,
                None,
                None,
                None,
            ),
            (
                "otherwise complete with no region",
                GeoInfo {
                    region: None,
                    ..sample_geo_info()
                },
                None,
                Some("San Francisco"),
                Some("NorthAmerica"),
                Some("37.7749,-122.4194"),
                Some("807"),
            ),
            (
                "metro zero",
                GeoInfo {
                    metro_code: Some(0),
                    ..sample_geo_info()
                },
                Some("CA"),
                Some("San Francisco"),
                Some("NorthAmerica"),
                Some("37.7749,-122.4194"),
                None,
            ),
            (
                "zero coordinates",
                GeoInfo {
                    coordinates: Some(crate::platform::GeoCoordinates {
                        latitude: 0.0,
                        longitude: 0.0,
                    }),
                    ..partial(None)
                },
                None,
                None,
                None,
                Some("0,0"),
                None,
            ),
        ] {
            let mut response = build_response();
            sample_geo_info().set_response_headers(&mut response);

            geo.set_response_headers(&mut response);

            let headers = response.headers();
            assert_eq!(
                headers[HEADER_X_GEO_COUNTRY], "US",
                "{case}: should retain country"
            );
            assert_eq!(
                headers[HEADER_X_GEO_INFO_AVAILABLE], "true",
                "{case}: should mark geo available"
            );
            for (name, expected) in [
                (HEADER_X_GEO_REGION, region),
                (HEADER_X_GEO_CITY, city),
                (HEADER_X_GEO_CONTINENT, continent),
                (HEADER_X_GEO_COORDINATES, coordinates),
                (HEADER_X_GEO_METRO_CODE, metro),
            ] {
                assert_eq!(
                    headers
                        .get(&name)
                        .map(|value| value.to_str().expect("should be valid header")),
                    expected,
                    "{case}: should emit {name} only when available"
                );
            }
        }
    }
}
