use crate::common::config::{envelope_with_public_origin, integration_app_config_envelope};
use crate::common::runtime::{
    RuntimeEnvironment, RuntimeProcess, RuntimeProcessHandle, TestError, TestResult, origin_port,
};
use error_stack::ResultExt as _;
use serde_json::json;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;
use trusted_server_core::config_payload::{CONFIG_BLOB_KEY, DEFAULT_CONFIG_STORE_ID};

/// Default port the Axum dev server binds to when no free port is discovered.
const AXUM_DEFAULT_PORT: u16 = 8787;

/// Secret-store entries referenced by the integration app-config fixture.
const INTEGRATION_SECRET_ENV: &[(&str, &str)] = &[
    (
        "EDGEZERO__SECRETS__INTEGRATION_ADMIN_PASSWORD",
        "integration-admin-password-32-bytes-ok",
    ),
    (
        "EDGEZERO__SECRETS__INTEGRATION_PROXY_SECRET",
        "integration-test-proxy-secret-32-bytes-ok",
    ),
    (
        "EDGEZERO__SECRETS__INTEGRATION_EC_PASSPHRASE",
        "integration-test-ec-secret-padded-32",
    ),
    (
        "EDGEZERO__SECRETS__INTEGRATION_PARTNER_TOKEN_ALPHA",
        "integration-test-token-alpha-32-bytes-ok",
    ),
    (
        "EDGEZERO__SECRETS__INTEGRATION_PARTNER_TOKEN_BRAVO",
        "integration-test-token-bravo-32-bytes-ok",
    ),
];

/// Axum native dev-server runtime environment.
///
/// Spawns the pre-built `trusted-server-axum` binary directly (no WASM, no
/// Viceroy). The binary must have been built before running integration tests:
///
/// ```sh
/// cargo build -p trusted-server-adapter-axum
/// ```
///
/// The WASM binary path argument is unused — it exists only to satisfy the
/// [`RuntimeEnvironment`] trait shared with Fastly.
pub struct AxumDevServer;

impl RuntimeEnvironment for AxumDevServer {
    fn id(&self) -> &'static str {
        "axum"
    }

    fn spawn(&self, _wasm_path: &Path) -> TestResult<RuntimeProcess> {
        let app_config = integration_app_config_envelope(origin_port())?;
        self.spawn_with_app_config(&app_config, &[])
    }

    fn health_check_path(&self) -> &str {
        "/health"
    }
}

impl AxumDevServer {
    /// Spawn the real native binary with an isolated app-config envelope.
    ///
    /// `env` adds environment variables, such as `EDGEZERO__ADAPTER__INGRESS__*`
    /// limits. Normal [`RuntimeEnvironment::spawn`] retains its disabled
    /// baseline config.
    ///
    /// # Errors
    ///
    /// Returns a spawn or readiness error if the native process is unavailable.
    pub(crate) fn spawn_with_app_config(
        &self,
        app_config: &str,
        env: &[(&str, &str)],
    ) -> TestResult<RuntimeProcess> {
        let binary = self.binary_path();
        let port = super::find_available_port().unwrap_or(AXUM_DEFAULT_PORT);

        let base_url = format!("http://127.0.0.1:{port}");
        let app_config = envelope_with_public_origin(app_config, &base_url)?;

        let (mut command, config_dir) = self.command(&app_config, port)?;
        let mut child = command
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .change_context(TestError::RuntimeSpawn)
            .attach(format!(
                "Failed to spawn trusted-server-axum binary at {}",
                binary.display()
            ))?;

        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if !line.is_empty() {
                        log::debug!("axum: {line}");
                    }
                }
            });
        }

        let handle = AxumHandle {
            child,
            _config_dir: config_dir,
        };

        // The Axum dev server returns 403 at root (no publisher config in test env),
        // so we poll until we get any HTTP response rather than a specific status.
        wait_for_any_response(&base_url)?;

        Ok(RuntimeProcess {
            inner: Box::new(handle),
            base_url,
        })
    }

    /// The command that runs the binary on `port` with a prepared local config
    /// directory for `app_config` and the integration secrets.
    ///
    /// Keep the returned [`TempDir`] alive until the spawned child exits.
    ///
    /// # Errors
    ///
    /// Returns a spawn error if the temporary prepared config directory cannot
    /// be created or written.
    pub(crate) fn command(&self, app_config: &str, port: u16) -> TestResult<(Command, TempDir)> {
        let config_dir = TempDir::new()
            .change_context(TestError::RuntimeSpawn)
            .attach("Failed to create prepared Axum config directory")?;
        let config_path = config_dir
            .path()
            .join(format!("local-config-{DEFAULT_CONFIG_STORE_ID}.json"));
        let payload = serde_json::to_vec(&json!({ CONFIG_BLOB_KEY: app_config }))
            .change_context(TestError::RuntimeSpawn)
            .attach("Failed to serialize prepared Axum config map")?;
        std::fs::write(&config_path, payload)
            .change_context(TestError::RuntimeSpawn)
            .attach(format!(
                "Failed to write prepared Axum config map at {}",
                config_path.display()
            ))?;

        let mut command = Command::new(self.binary_path());
        command
            .env("EDGEZERO__ADAPTER__HOST", "127.0.0.1")
            .env("EDGEZERO__ADAPTER__PORT", port.to_string())
            .env("EDGEZERO__ADAPTER__CONFIG_DIR", config_dir.path())
            .env("EDGEZERO__LOGGING__LEVEL", "info")
            .envs(INTEGRATION_SECRET_ENV.iter().copied());
        Ok((command, config_dir))
    }

    /// Resolve the path to the compiled `trusted-server-axum` binary.
    ///
    /// Respects the `AXUM_BINARY_PATH` environment variable for CI overrides.
    /// Falls back to the workspace `target/debug/` directory.
    fn binary_path(&self) -> std::path::PathBuf {
        if let Ok(path) = std::env::var("AXUM_BINARY_PATH") {
            return std::path::PathBuf::from(path);
        }

        // CARGO_MANIFEST_DIR is crates/trusted-server-integration-tests -> go up two levels to workspace root
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/debug/trusted-server-axum")
    }
}

/// Poll until the Axum dev server responds with any HTTP status code.
///
/// The Axum server returns 403 at root when no publisher config is present,
/// which is neither success nor 404, so the standard [`super::wait_for_ready`]
/// helper cannot be used. Any HTTP response means the server is up.
fn wait_for_any_response(base_url: &str) -> TestResult<()> {
    use error_stack::Report;

    let url = format!("{base_url}/");
    for _ in 0..30 {
        if reqwest::blocking::get(&url).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(Report::new(TestError::RuntimeNotReady)
        .attach(format!("Axum dev server at {base_url} not ready after 15s")))
}

/// Process handle for a running Axum dev-server instance.
///
/// Implements [`Drop`] to ensure the process is killed on test cleanup.
struct AxumHandle {
    child: Child,
    _config_dir: TempDir,
}

impl RuntimeProcessHandle for AxumHandle {}

impl Drop for AxumHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
