//! Explicit application-owned composition of the native Geo provider.
//!
//! An explicit legacy TS boot profile overrides EdgeZero's native Geo settings.
//! When absent, EdgeZero resolves the provider before listening.

use std::env::VarError;
use std::fs;

use edgezero_adapter_axum::dev_server::AxumRunOptions;
use edgezero_adapter_axum::geo::{NativeGeoCapability, NativeGeoSelection, ProtectedCloudFrontAlb};
use edgezero_core::geo::GeoProviderId;
use error_stack::Report;
use serde::Deserialize;

/// Path to the separately delivered TS native Geo boot profile.
pub const PROFILE_FILE_ENV: &str = "TRUSTED_SERVER__NATIVE_GEO_PROFILE_FILE";

pub(crate) const GEO_STORE_ID: &str = "geo_index";

/// `EdgeZero`'s native Geo provider setting, which [`AxumRunOptions`] reads when no TS
/// profile is supplied.
#[cfg(test)]
const EDGEZERO_GEO_PROVIDER_ENV: &str = "EDGEZERO__ADAPTER__GEO__PROVIDER";

/// Declare the Geo store only for deployments selecting KV Geo through native settings.
pub(crate) fn kv_selected() -> bool {
    cfg!(feature = "geo-kv")
        && trusted_server_core::runtime_env!(PROFILE_FILE_ENV, os).is_none()
        && AxumRunOptions::from_env()
            .ok()
            .and_then(|options| {
                options
                    .geo_capability_for::<crate::app::TrustedServerApp>()
                    .ok()
            })
            .is_some_and(|capability| {
                matches!(capability, NativeGeoCapability::Selected { provider, .. }
                    if provider == GeoProviderId::kv())
            })
}

/// Safe startup categories that never retain profile bytes or policy inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum NativeGeoProfileError {
    /// A selected profile file could not be read.
    #[display("native Geo profile could not be read")]
    Unavailable,
    /// The file is not the supported typed profile.
    #[display("native Geo profile is invalid")]
    InvalidProfile,
    /// `EdgeZero` rejected the protected source or credential removal policy.
    #[display("native Geo protected source policy is invalid")]
    InvalidPolicy,
}

impl core::error::Error for NativeGeoProfileError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeGeoProfile {
    version: u32,
    geo: GeoSelection,
}

#[derive(Deserialize)]
#[serde(tag = "provider", deny_unknown_fields)]
enum GeoSelection {
    #[serde(rename = "off")]
    Off {},
    #[serde(rename = "cloudfront")]
    CloudFront {
        alb_peer_cidrs: Vec<String>,
        origin_credential_header_name: String,
    },
}

/// Capture the application-owned selection once before starting the runner.
///
/// An absent profile defers provider selection to `EdgeZero`. A supplied
/// unreadable or invalid file is an error, never a silent fallback.
///
/// # Errors
/// Returns a bounded category without the file path, input bytes, CIDRs or name.
pub fn load_selection() -> Result<Option<NativeGeoSelection>, Report<NativeGeoProfileError>> {
    let path = match trusted_server_core::runtime_env!(PROFILE_FILE_ENV) {
        Ok(path) => path,
        Err(VarError::NotPresent) => return Ok(None),
        // The checked environment reader rejects non-Unicode values.
        Err(VarError::NotUnicode(_)) => {
            return Err(Report::new(NativeGeoProfileError::Unavailable));
        }
    };
    let bytes =
        fs::read_to_string(path).map_err(|_| Report::new(NativeGeoProfileError::Unavailable))?;
    parse_selection(&bytes).map(Some)
}

fn parse_selection(bytes: &str) -> Result<NativeGeoSelection, Report<NativeGeoProfileError>> {
    let profile: NativeGeoProfile =
        toml::from_str(bytes).map_err(|_| Report::new(NativeGeoProfileError::InvalidProfile))?;
    if profile.version != 1 {
        return Err(Report::new(NativeGeoProfileError::InvalidProfile));
    }
    match profile.geo {
        GeoSelection::Off {} => Ok(NativeGeoSelection::Off),
        GeoSelection::CloudFront {
            alb_peer_cidrs,
            origin_credential_header_name,
        } => ProtectedCloudFrontAlb::new(alb_peer_cidrs, &origin_credential_header_name)
            .map(|policy| NativeGeoSelection::CloudFront { policy })
            .map_err(|_| Report::new(NativeGeoProfileError::InvalidPolicy)),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::OsString;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt as _;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(target_os = "linux")]
    use std::path::{Path, PathBuf};

    use super::*;

    #[cfg(target_os = "linux")]
    fn readable_non_unicode_off_profile(directory: &Path) -> PathBuf {
        let path = directory.join(std::ffi::OsStr::from_bytes(b"profile-\xff.toml"));
        fs::write(&path, "version = 1\n[geo]\nprovider = 'off'\n")
            .expect("should write a readable valid non-Unicode profile");
        path
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_unicode_profile_path_is_unavailable() {
        let directory = tempfile::tempdir().expect("should create profile directory");
        let path = readable_non_unicode_off_profile(directory.path());
        temp_env::with_var(PROFILE_FILE_ENV, Some(path.as_os_str()), || {
            // Control: the old loader reads this same valid file through var_os.
            let old_path =
                std::env::var_os(PROFILE_FILE_ENV).expect("should obtain the raw OS path");
            assert!(
                matches!(
                    parse_selection(
                        &fs::read_to_string(old_path)
                            .expect("should read the original OS-path input")
                    )
                    .expect("should parse the readable fixture"),
                    NativeGeoSelection::Off
                ),
                "should establish that the original loader would accept the selected file"
            );
            let error = load_selection().expect_err("should reject a non-Unicode profile path");
            assert_eq!(
                *error.current_context(),
                NativeGeoProfileError::Unavailable,
                "should report a non-Unicode profile path as unavailable"
            );
        });
    }

    #[cfg(all(target_os = "linux", feature = "geo-kv"))]
    #[test]
    fn geo_kv_store_declaration_distinguishes_absent_and_non_unicode_profiles() {
        let directory = tempfile::tempdir().expect("should create Geo profile directory");
        let path = readable_non_unicode_off_profile(directory.path());
        let mut selected = vec![(PROFILE_FILE_ENV, None)];
        selected.extend(native_kv_selection());
        temp_env::with_vars(selected, || {
            assert!(
                kv_selected(),
                "should declare the Geo store when KV is selected without a profile"
            );
            temp_env::with_var(PROFILE_FILE_ENV, Some(path.as_os_str()), || {
                assert!(
                    !kv_selected(),
                    "should not declare the Geo store when a non-Unicode profile is supplied"
                );
            });
        });
    }

    /// A valid `EdgeZero` KV Geo pin: a 64-hex generation and a 32-byte digest.
    const KV_GEO_PIN: &str = concat!(
        "0000000000000000000000000000000000000000000000000000000000000000",
        "@",
        "0000000000000000000000000000000000000000000000000000000000000000",
    );

    /// A complete native KV Geo selection. [`kv_selected`] resolves it through
    /// [`AxumRunOptions`], which needs every KV field, not only the provider.
    fn native_kv_selection() -> Vec<(&'static str, Option<&'static str>)> {
        vec![
            (EDGEZERO_GEO_PROVIDER_ENV, Some("kv")),
            ("EDGEZERO__ADAPTER__GEO__STORE_ID", Some(GEO_STORE_ID)),
            ("EDGEZERO__ADAPTER__GEO__PIN", Some(KV_GEO_PIN)),
            ("EDGEZERO__ADAPTER__GEO__READER_IP", Some("direct-peer")),
            ("EDGEZERO__ADAPTER__GEO__LOOKUP_TIMEOUT_MS", Some("200")),
            ("EDGEZERO__ADAPTER__GEO__MAX_IN_FLIGHT", Some("4")),
        ]
    }

    const PROFILE: &str = r#"version = 1
[geo]
provider = "cloudfront"
alb_peer_cidrs = ["127.0.0.1/32"]
origin_credential_header_name = "x-origin-fixture-private-name"
"#;

    #[test]
    fn absent_profile_defers_to_sdk() {
        temp_env::with_var_unset(PROFILE_FILE_ENV, || {
            assert!(
                load_selection()
                    .expect("should retain absent selection")
                    .is_none(),
                "should let EdgeZero select Geo when no profile is selected"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn selected_profile_preserves_non_unicode_path_input() {
        let directory = tempfile::tempdir().expect("should create profile directory");
        let path = directory.path().join(OsString::from_vec(vec![0xff]));
        temp_env::with_var(PROFILE_FILE_ENV, Some(path.as_os_str()), || {
            assert_eq!(
                trusted_server_core::runtime_env!(PROFILE_FILE_ENV, os).as_deref(),
                Some(path.as_os_str()),
                "should preserve the original OS-string path"
            );
            let error = load_selection()
                .expect_err("should reject an unavailable selected path without falling back");
            assert_eq!(
                *error.current_context(),
                NativeGeoProfileError::Unavailable,
                "should treat the input as a selected path"
            );
        });
    }

    #[test]
    fn kv_store_is_declared_only_for_native_kv_selection_without_a_profile() {
        let mut selected = vec![(PROFILE_FILE_ENV, None)];
        selected.extend(native_kv_selection());
        temp_env::with_vars(selected, || {
            assert_eq!(
                kv_selected(),
                cfg!(feature = "geo-kv"),
                "should declare the Geo store for native KV selection only when geo-kv is compiled"
            );
        });
        let mut overridden = vec![(
            PROFILE_FILE_ENV,
            Some("/nonexistent/native-geo-profile.toml"),
        )];
        overridden.extend(native_kv_selection());
        temp_env::with_vars(overridden, || {
            assert!(
                !kv_selected(),
                "should not declare the Geo store when a TS profile overrides native settings"
            );
        });
        for provider in [None, Some("off"), Some("cloudfront")] {
            temp_env::with_vars(
                [
                    (PROFILE_FILE_ENV, None),
                    (EDGEZERO_GEO_PROVIDER_ENV, provider),
                ],
                || {
                    assert!(
                        !kv_selected(),
                        "should not declare the Geo store for native provider {provider:?}"
                    );
                },
            );
        }
    }

    #[test]
    fn explicit_off_is_a_complete_selection() {
        assert!(
            matches!(
                parse_selection("version = 1\n[geo]\nprovider = 'off'")
                    .expect("should parse explicit off"),
                NativeGeoSelection::Off
            ),
            "should retain the explicit off selection"
        );
        assert!(
            parse_selection("version = 1\n[geo]\nprovider = 'off'\nalb_peer_cidrs = []").is_err(),
            "should reject source policy fields on an off selection"
        );
    }

    #[test]
    fn invalid_selected_file_does_not_fall_back() {
        let directory = tempfile::tempdir().expect("should create profile directory");
        let path = directory.path().join("missing-profile.toml");
        temp_env::with_var(PROFILE_FILE_ENV, Some(path.as_os_str()), || {
            let unavailable =
                load_selection().expect_err("should report a missing selected profile");
            assert_eq!(
                *unavailable.current_context(),
                NativeGeoProfileError::Unavailable,
                "should retain the typed missing-profile category"
            );
            assert_eq!(
                unavailable.to_string(),
                "native Geo profile could not be read",
                "should preserve the bounded missing-profile diagnostic"
            );
            assert!(
                !format!("{unavailable:?}")
                    .contains(path.to_str().expect("should have fixture path")),
                "should not retain the selected path in report frames"
            );
            fs::write(&path, "credential-sensitive malformed input")
                .expect("should write invalid profile");
            let invalid = load_selection().expect_err("should report a malformed selected profile");
            assert_eq!(
                *invalid.current_context(),
                NativeGeoProfileError::InvalidProfile,
                "should retain the typed malformed-profile category"
            );
            assert_eq!(
                invalid.to_string(),
                "native Geo profile is invalid",
                "should preserve the bounded malformed-profile diagnostic"
            );
            assert!(
                !format!("{invalid:?}").contains("credential-sensitive"),
                "should not retain parser input in report frames"
            );
        });
    }

    #[test]
    fn invalid_policy_diagnostics_do_not_disclose_inputs() {
        for (bytes, expected) in [
            (
                PROFILE.replace("127.0.0.1/32", "0.0.0.0/0"),
                NativeGeoProfileError::InvalidPolicy,
            ),
            (
                PROFILE.replace("x-origin-fixture-private-name", "authorization"),
                NativeGeoProfileError::InvalidPolicy,
            ),
            (
                PROFILE.replace("version = 1", "version = 2"),
                NativeGeoProfileError::InvalidProfile,
            ),
            (
                format!(
                    "{PROFILE}origin_credential_value = 'fixture-credential-never-supported'\n"
                ),
                NativeGeoProfileError::InvalidProfile,
            ),
        ] {
            let error =
                parse_selection(&bytes).expect_err("should reject unsupported native Geo profile");
            assert_eq!(
                *error.current_context(),
                expected,
                "should retain the typed redacted profile failure"
            );
            assert_eq!(
                error.to_string(),
                expected.to_string(),
                "should preserve the operator-facing failure category"
            );
            let diagnostic = format!("{error:?}: {error}");
            for sensitive in [
                "127.0.0.1",
                "0.0.0.0",
                "x-origin-fixture-private-name",
                "authorization",
                "fixture-credential-never-supported",
            ] {
                assert!(
                    !diagnostic.contains(sensitive),
                    "should redact profile inputs"
                );
            }
        }
    }

    #[test]
    fn selected_implementation_is_explicitly_validated() {
        let selection = parse_selection(PROFILE).expect("should compose protected source policy");
        let options = AxumRunOptions::new("127.0.0.1:8787".parse().expect("should parse address"))
            .expect("should construct options")
            .with_geo(selection);
        #[cfg(feature = "geo-cloudfront")]
        assert!(
            matches!(
                options
                    .geo_capability()
                    .expect("should validate selected implementation"),
                NativeGeoCapability::Selected { .. }
            ),
            "should validate the compiled-in selected provider"
        );
        #[cfg(not(feature = "geo-cloudfront"))]
        {
            assert!(
                options.geo_capability().is_err(),
                "should reject compiled-out Geo"
            );
            let off = options.with_geo(NativeGeoSelection::Off);
            assert_eq!(
                off.geo_capability().expect("should permit off"),
                NativeGeoCapability::Off,
                "should retain off capability when the provider is compiled out"
            );
        }
    }
}
