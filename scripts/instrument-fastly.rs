//! Export a fresh source tree with local Fastly timing probes for issue #855.
//!
//! Run from the repository root with a trusted revision and a nonexistent destination.
//! Never deploy this diagnostic build.

use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

fn main() -> io::Result<()> {
    let [_, revision, destination] = env::args()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| io::Error::other("usage: instrument-fastly <revision> <new-directory>"))?;
    let root = Path::new(&destination);
    fs::create_dir(root)?;
    let mut archive = Command::new("git")
        .args(["archive", "--format=tar", "--", &revision])
        .stdout(Stdio::piped())
        .spawn()?;
    let unpack = Command::new("tar")
        .args(["-xf", "-"])
        .current_dir(root)
        .stdin(archive.stdout.take().expect("should pipe archive"))
        .status();
    if !archive.wait()?.success() || !unpack?.success() {
        return Err(io::Error::other("could not export source tree"));
    }
    instrument(&root.canonicalize()?.join("crates"))
}

// Require a single unambiguous source location for every timing boundary.
fn edit(path: &Path, anchor: &str, replacement: &str) -> io::Result<()> {
    if path.canonicalize()? != path {
        return Err(io::Error::other("unexpected symlink in probe destination"));
    }
    let source = fs::read_to_string(path)?;
    if source.matches(anchor).count() != 1 {
        return Err(io::Error::other(format!(
            "expected one {anchor:?} in {}",
            path.display()
        )));
    }
    fs::write(path, source.replacen(anchor, replacement, 1))
}

fn before(path: &Path, anchor: &str, code: &str) -> io::Result<()> {
    let indent = &anchor[..anchor.len() - anchor.trim_start().len()];
    edit(path, anchor, &format!("{indent}{code}\n{anchor}"))
}

fn stage(path: &Path, anchor: &str, name: &str) -> io::Result<()> {
    before(
        path,
        anchor,
        &format!("let _{name} = crate::probe::start({name:?});"),
    )
}

fn instrument(crates: &Path) -> io::Result<()> {
    let fastly = crates.join("trusted-server-adapter-fastly/src");
    let core = crates.join("trusted-server-core/src");
    let js = crates.join("trusted-server-js/src");

    edit(
        &fastly.join("main.rs"),
        "let ordinal = sandbox.requests();",
        r#"let ordinal = sandbox.requests();
    let _probe = trusted_server_core::probe::Request(ordinal);
    drop(trusted_server_core::probe::start("clock"));"#,
    )?;
    let app = fastly.join("app.rs");
    before(
        &app,
        "    let registry = IntegrationRegistry::with_plan(&settings, plan)?;",
        r#"let _registry = trusted_server_core::probe::start("registry");"#,
    )?;
    before(
        &app,
        "    let default_kv_store = Arc::new(UnavailableKvStore)",
        "drop(_registry);",
    )?;
    edit(
        &fastly.join("platform.rs"),
        ".and_then(geo_lookup)",
        r#".and_then(|ip| {
                    let _geo = trusted_server_core::probe::start("geo");
                    geo_lookup(ip)
                })"#,
    )?;
    before(
        &fastly.join("sandbox.rs"),
        "        match lookup(key) {",
        r#"let _bound = trusted_server_core::probe::start("bound");"#,
    )?;

    before(
        &core.join("lib.rs"),
        "pub mod auth;",
        "pub use trusted_server_js::probe;\n",
    )?;
    let data = core.join("settings_data.rs");
    stage(&data, "    let raw_value = read_config_entry", "app_read")?;
    before(
        &data,
        "    settings_from_config_blob(&envelope_json,",
        "drop(_app_read);",
    )?;
    let config = core.join("config_payload.rs");
    stage(&config, "        let envelope: BlobEnvelope =", "envelope")?;
    stage(
        &config,
        "        resolve_secret_references::<TrustedServerAppConfig>(",
        "secret",
    )?;
    before(
        &config,
        "        let settings = Settings::from_json_value(self.data)?;",
        "drop(_secret);",
    )?;
    stage(
        &config,
        "        crate::config::validate_settings_for_runtime(&settings)?;",
        "validation",
    )?;
    let settings = core.join("settings.rs");
    stage(
        &settings,
        "        let settings: Self =\n            serde_json::from_value(value)",
        "parse",
    )?;
    let end = "Failed to deserialize JSON configuration\".to_string(),\n            })?;\n";
    edit(&settings, end, &format!("{end}\n        drop(_parse);"))?;
    stage(
        &settings,
        "        settings.normalize_deserialized()?;",
        "finalize",
    )?;
    stage(
        &core.join("proxy_policy.rs"),
        "        let mut ids = HashSet::new();",
        "proxy_policy",
    )?;
    stage(
        &core.join("auction/mod.rs"),
        "    AuctionPlan::compile(plan::AuctionPlanConfig {",
        "auction",
    )?;

    let signing = core.join("request_signing/signing.rs");
    stage(&signing, "        let key_id =", "signer")?;
    stage(&signing, "        let key_id =", "kid")?;
    before(&signing, "        let key_bytes = services", "drop(_kid);")?;
    stage(&signing, "        let key_bytes = services", "key_read")?;
    before(
        &signing,
        "        let signing_key = parse_ed25519_signing_key",
        "drop(_key_read);",
    )?;
    stage(
        &signing,
        "        let signing_key = parse_ed25519_signing_key",
        "decode",
    )?;
    stage(
        &signing,
        "        let payload = params.build_payload",
        "sign",
    )?;

    let publisher = core.join("publisher.rs");
    stage(
        &publisher,
        "    template_fingerprint_with_build_digest(settings, TEMPLATE_BUILD_DIGEST)",
        "fingerprint",
    )?;
    edit(
        &publisher,
        "trusted_server_js::concatenated_hash(trusted_server_js::all_module_ids()).as_bytes(),",
        r#"trusted_server_js::bundle::measured_hash(
            trusted_server_js::all_module_ids(),
            "full_hit",
            "full_miss",
        )
        .as_bytes(),"#,
    )?;
    stage(
        &publisher,
        "    let canonical = serde_json::to_value(settings)",
        "serialize",
    )?;
    before(
        &publisher,
        "    hasher.update(canonical);",
        "drop(_serialize);",
    )?;
    let bundle = js.join("bundle.rs");
    edit(
        &bundle,
        "pub fn concatenated_hash(ids: &[&str]) -> String {",
        r#"pub fn concatenated_hash(ids: &[&str]) -> String {
    measured_hash(ids, "immediate_hit", "immediate_miss")
}

pub fn measured_hash(ids: &[&str], hit: &'static str, miss: &'static str) -> String {
    let mut stage = crate::probe::start(hit);"#,
    )?;
    before(
        &bundle,
        "    let hash = hash_concatenated_modules(&key);",
        "stage.0 = miss;",
    )?;
    edit(&js.join("lib.rs"), "pub mod bundle;\n", PROBE)
}

const PROBE: &str = r#"pub mod bundle;

pub mod probe {
    use std::cell::RefCell;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::time::Instant;

    thread_local! {
        static EVENTS: RefCell<Vec<(&'static str, u128)>> = const { RefCell::new(Vec::new()) };
    }

    pub struct Request(pub u64);

    impl Drop for Request {
        fn drop(&mut self) {
            let mut out = format!("TS855 {}", self.0);
            EVENTS.with_borrow_mut(|events| {
                for (name, nanos) in events.drain(..) {
                    let _ = write!(out, " {name}={nanos}");
                }
            });
            out.push('\n');
            let _ = std::io::stderr().write_all(out.as_bytes());
        }
    }

    pub struct Stage(pub &'static str, Instant);

    pub fn start(name: &'static str) -> Stage {
        Stage(name, Instant::now())
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            let nanos = self.1.elapsed().as_nanos();
            EVENTS.with_borrow_mut(|events| events.push((self.0, nanos)));
        }
    }
}
"#;
