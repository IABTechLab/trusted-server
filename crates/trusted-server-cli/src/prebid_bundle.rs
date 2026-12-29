//! Package an already-built publisher Prebid.js script with the release's TS installer.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use serde::Serialize;
use sha2::{Digest as _, Sha256, Sha384};
use trusted_server_core::constants::TS_GIT_VERSION;
use trusted_server_js::{PREBID_REHOST_PRELUDE, PREBID_REHOST_PROTOCOL_VERSION, module_bundle};

use crate::error::report_error;
use crate::fs_util::{NewFileAccess, write_file_atomically_with_access};

#[derive(Args, Debug)]
pub(crate) struct PrebidBundleArgs {
    /// Already-built publisher Prebid.js file. No network or npm access is needed.
    #[arg(long, value_name = "PATH")]
    pub(crate) from_bundle: PathBuf,
    /// Directory for the packaged script and manifest.
    #[arg(long, default_value = "dist/prebid", value_name = "DIR")]
    pub(crate) out: PathBuf,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest<'a> {
    schema_version: u8,
    rehost_protocol_version: u8,
    ts_git_version: Option<&'a str>,
    publisher_sha256: String,
    shim_sha256: String,
    filename: String,
    sha256: String,
    sri: String,
}

pub(crate) fn run_bundle(args: &PrebidBundleArgs, out: &mut impl Write) -> Result<(), String> {
    let source = &args.from_bundle;
    let metadata = fs::metadata(source).map_err(|error| {
        report_error(format!(
            "failed to open publisher bundle {}: {error}",
            source.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(report_error(format!(
            "{} must be a publisher JavaScript file",
            source.display()
        )));
    }
    let publisher = fs::read_to_string(source).map_err(|error| {
        report_error(format!(
            "failed to read UTF-8 publisher bundle {}: {error}",
            source.display()
        ))
    })?;
    // Browsers drop a leading byte-order mark only at the start of a script, so a
    // hashbang behind one is a syntax error once the installer precedes it. The
    // mark itself is kept: mid-script it is ordinary ECMAScript whitespace.
    let script = publisher.trim_start_matches('\u{feff}');
    if script.trim().is_empty() || script.starts_with("#!") {
        return Err(report_error(format!(
            "{} must contain a nonempty classic Prebid script without a hashbang",
            source.display()
        )));
    }
    let shim = module_bundle("prebid")
        .ok_or_else(|| report_error("release is missing its embedded Prebid installer"))?;
    let (bundle, manifest) = package(&publisher, shim, TS_GIT_VERSION)?;
    let source = source
        .canonicalize()
        .map_err(|error| report_error(format!("failed to resolve publisher bundle: {error}")))?;
    fs::create_dir_all(&args.out).map_err(|error| {
        report_error(format!("failed to create {}: {error}", args.out.display()))
    })?;
    let output = args.out.canonicalize().map_err(|error| {
        report_error(format!("failed to resolve {}: {error}", args.out.display()))
    })?;
    let script_path = output.join(&manifest.filename);
    let manifest_path = output.join("manifest.json");
    for path in [&script_path, &manifest_path] {
        if *path == source || path.canonicalize().is_ok_and(|resolved| resolved == source) {
            return Err(report_error(format!(
                "output would overwrite publisher input: {}",
                path.display()
            )));
        }
    }
    let mut manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|error| report_error(format!("failed to serialize Prebid manifest: {error}")))?;
    manifest_json.push('\n');
    // Both files are published, often by a web server running as another user,
    // so new ones must not stay owner-only.
    for (path, contents) in [
        (&script_path, bundle.as_str()),
        (&manifest_path, manifest_json.as_str()),
    ] {
        write_file_atomically_with_access(path, contents, NewFileAccess::Public).map_err(
            |error| report_error(format!("failed to write {}: {error}", path.display())),
        )?;
    }
    writeln!(
        out,
        "Bundle: {}\nManifest: {}\nSHA-256: {}\nSRI: {}",
        script_path.display(),
        manifest_path.display(),
        manifest.sha256,
        manifest.sri
    )
    .map_err(|error| report_error(format!("failed to report Prebid artifact: {error}")))
}

fn package<'a>(
    publisher: &str,
    shim: &str,
    version: Option<&'a str>,
) -> Result<(String, Manifest<'a>), String> {
    let version_literal = serde_json::to_string(&version)
        .map_err(|error| report_error(format!("failed to serialize TS version: {error}")))?;
    let mut bundle = PREBID_REHOST_PRELUDE
        .replace(
            "__TS_REHOST_PROTOCOL__",
            &PREBID_REHOST_PROTOCOL_VERSION.to_string(),
        )
        .replace("__TS_REHOST_GIT_VERSION__", &version_literal)
        .replace("/* TS_PREBID_INSTALLER */", shim);
    bundle.push_str(publisher);
    let combined_sha256 = sha256(&bundle);
    let manifest = Manifest {
        schema_version: 2,
        rehost_protocol_version: PREBID_REHOST_PROTOCOL_VERSION,
        ts_git_version: version,
        publisher_sha256: sha256(publisher),
        shim_sha256: sha256(shim),
        filename: format!("trusted-prebid-{combined_sha256}.js"),
        sha256: combined_sha256,
        sri: format!(
            "sha384-{}",
            STANDARD.encode(Sha384::digest(bundle.as_bytes()))
        ),
    };
    Ok((bundle, manifest))
}

fn sha256(contents: &str) -> String {
    hex::encode(Sha256::digest(contents.as_bytes()))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn writes_new_artifact_and_manifest_world_readable() {
        let dir = tempfile::tempdir().expect("should make scratch directory");
        let args = PrebidBundleArgs {
            from_bundle: dir.path().join("publisher.js"),
            out: dir.path().join("out"),
        };
        fs::write(&args.from_bundle, "window.pbjs.processQueue();\n")
            .expect("should write publisher fixture");

        run_bundle(&args, &mut Vec::new()).expect("should write package");

        let manifest_path = args.out.join("manifest.json");
        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&manifest_path).expect("should have manifest"),
        )
        .expect("should have valid JSON");
        let script_path = args.out.join(
            manifest["filename"]
                .as_str()
                .expect("should identify script"),
        );
        for path in [&script_path, &manifest_path] {
            let mode = fs::metadata(path)
                .expect("should stat packaged output")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o644,
                "should publish {} readable by other users",
                path.display()
            );
        }
    }

    #[test]
    fn packages_exact_suffix_and_reproducible_integrity() {
        let publisher = "/* publisher */\r\nwindow.pbjs.processQueue();\r\n";
        let shim = "window.tsInstalled = true; // trailing comment";
        let (bundle, manifest) = package(publisher, shim, Some("example-release"))
            .expect("should assemble the combined script");
        assert!(
            bundle.as_bytes().ends_with(publisher.as_bytes()),
            "should preserve exact publisher bytes"
        );
        assert!(
            bundle.contains("// trailing comment\n  };"),
            "should close the callback on a new line"
        );
        assert_eq!(manifest.publisher_sha256, sha256(publisher));
        assert_eq!(manifest.shim_sha256, sha256(shim));
        assert_eq!(manifest.sha256, sha256(&bundle));
        assert_eq!(
            manifest.sri,
            format!(
                "sha384-{}",
                STANDARD.encode(Sha384::digest(bundle.as_bytes()))
            )
        );
        assert_eq!(
            manifest.filename,
            format!("trusted-prebid-{}.js", manifest.sha256)
        );
        assert_eq!(
            bundle,
            package(publisher, shim, Some("example-release"))
                .expect("should repackage same inputs")
                .0
        );
    }

    #[test]
    fn publishes_artifact_then_manifest_and_preserves_input() {
        let dir = tempfile::tempdir().expect("should make scratch directory");
        let publisher = "window.pbjs.processQueue();\r\n";
        let args = PrebidBundleArgs {
            from_bundle: dir.path().join("publisher.js"),
            out: dir.path().join("out"),
        };
        fs::write(&args.from_bundle, publisher).expect("should write publisher fixture");
        fs::create_dir(&args.out).expect("should create output directory");
        let unrelated = args.out.join("notes.txt");
        fs::write(&unrelated, "leave alone").expect("should create unrelated file");
        run_bundle(&args, &mut Vec::new()).expect("should write package");
        let manifest_path = args.out.join("manifest.json");
        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&manifest_path).expect("should have manifest"),
        )
        .expect("should have valid JSON");
        assert_eq!(manifest["schemaVersion"], 2);
        let bundle = fs::read_to_string(
            args.out.join(
                manifest["filename"]
                    .as_str()
                    .expect("should identify script"),
            ),
        )
        .expect("should have output script");
        assert!(bundle.ends_with(publisher));
        assert_eq!(
            fs::read_to_string(&args.from_bundle).expect("should retain publisher file"),
            publisher
        );
        assert_eq!(
            fs::read_to_string(unrelated).expect("should retain unrelated file"),
            "leave alone"
        );
    }

    #[test]
    fn refuses_missing_empty_and_non_file_input_without_creating_output() {
        let dir = tempfile::tempdir().expect("should make scratch directory");
        let mut inputs = vec![dir.path().join("missing"), dir.path().to_path_buf()];
        for (name, contents) in [
            ("empty.js", ""),
            ("bom-only.js", "\u{feff}\n"),
            (
                "hashbang.js",
                "#!/usr/bin/env node\nwindow.pbjs.processQueue();\n",
            ),
            (
                "bom-hashbang.js",
                "\u{feff}#!/usr/bin/env node\nwindow.pbjs.processQueue();\n",
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, contents).expect("should create invalid input fixture");
            inputs.push(path);
        }
        for from_bundle in inputs {
            let args = PrebidBundleArgs {
                from_bundle,
                out: dir.path().join("out"),
            };
            assert!(
                run_bundle(&args, &mut Vec::new()).is_err(),
                "should reject invalid input"
            );
            assert!(
                !args.out.exists(),
                "should not create output on invalid input"
            );
        }
    }

    #[test]
    fn keeps_a_leading_byte_order_mark_in_accepted_input() {
        let dir = tempfile::tempdir().expect("should make scratch directory");
        let publisher = "\u{feff}window.pbjs.processQueue();\n";
        let args = PrebidBundleArgs {
            from_bundle: dir.path().join("publisher.js"),
            out: dir.path().join("out"),
        };
        fs::write(&args.from_bundle, publisher).expect("should write publisher fixture");
        run_bundle(&args, &mut Vec::new()).expect("should accept a script behind a BOM");
        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(args.out.join("manifest.json")).expect("should have manifest"),
        )
        .expect("should have valid JSON");
        assert_eq!(manifest["publisherSha256"], sha256(publisher));
        let bundle = fs::read_to_string(
            args.out.join(
                manifest["filename"]
                    .as_str()
                    .expect("should identify script"),
            ),
        )
        .expect("should have output script");
        assert!(
            bundle.ends_with(publisher),
            "should preserve the publisher bytes, including the BOM"
        );
    }

    #[test]
    fn does_not_replace_manifest_on_failed_artifact_write() {
        let dir = tempfile::tempdir().expect("should make scratch directory");
        let args = PrebidBundleArgs {
            from_bundle: dir.path().join("publisher.js"),
            out: dir.path().to_path_buf(),
        };
        let publisher = "window.pbjs.processQueue();";
        fs::write(&args.from_bundle, publisher).expect("should create publisher fixture");
        let shim = module_bundle("prebid").expect("should embed installer");
        let (_, manifest) =
            package(publisher, shim, TS_GIT_VERSION).expect("should compute output path");
        fs::create_dir(args.out.join(manifest.filename)).expect("should block output path");
        let old_manifest = args.out.join("manifest.json");
        fs::write(&old_manifest, "previous manifest").expect("should create previous manifest");
        run_bundle(&args, &mut Vec::new())
            .expect_err("should fail to overwrite directory with artifact");
        assert_eq!(
            fs::read_to_string(old_manifest).expect("should retain old manifest"),
            "previous manifest"
        );
    }
}
