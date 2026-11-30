//! Native startup contracts exercised through the real production binary.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use edgezero_core::app::{Hooks as _, StoreMetadata};
use trusted_server_adapter_axum::app::TrustedServerApp;
use trusted_server_core::config_payload::{DEFAULT_CONFIG_STORE_ID, DEFAULT_SECRET_STORE_ID};

// The hash covers the sorted, compact data object, using the existing TS
// BlobEnvelope v1 format. All values are synthetic local fixture inputs.
const ENVELOPE: &str = r#"{"data":{"ec":{"passphrase":"ec_key"},"handlers":[{"password":"admin_key","path":"^/_ts/admin","username":"admin"}],"publisher":{"cookie_domain":".publisher.example.com","domain":"publisher.example.com","origin_url":"https://origin.publisher.example.com","proxy_secret":"proxy_key"},"request_signing":null},"sha256":"f4dc03017deb24bfd589efde7dce0f9f8a20d952c28ebcbdb6141b08661cd137","version":1,"generated_at":"2026-10-20T00:00:00Z"}"#;
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
const PROXY_SECRET: &str = "native-fixture-proxy-secret-32-bytes";
const ADMIN_PASSWORD: &str = "native-fixture-admin-password";
const EC_PASSPHRASE: &str = "native-fixture-passphrase-32-bytes-minimum";
// Under the 32-byte minimum, and unique so any logged copy is detectable.
const SHORT_EC_PASSPHRASE: &str = "SENTINEL-short-ec-7f3a";
const FIXTURE_SECRETS: [&str; 4] = [
    PROXY_SECRET,
    ADMIN_PASSWORD,
    EC_PASSPHRASE,
    SHORT_EC_PASSPHRASE,
];

struct ServerFixture {
    root: PathBuf,
    addr: SocketAddr,
    child: Option<Child>,
}

fn reserve_port() -> tokio::net::TcpSocket {
    // Bind without listening so another test's startup probe cannot connect.
    // The caller drops this socket after reading the port, so the child gets a
    // free ephemeral port, not a held reservation; parallel tests can still race.
    let socket = tokio::net::TcpSocket::new_v4().expect("should create a port reservation");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("should bind without creating a listener");
    socket
}

#[test]
fn fixture_port_reservation_does_not_create_a_listener() {
    let reservation = reserve_port();
    let address = reservation
        .local_addr()
        .expect("should read the reserved address");
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_millis(20)).is_err(),
        "port allocation itself must not create a listener observed by concurrent startup probes"
    );
}

fn connected_to_listener(stream: &TcpStream) -> bool {
    // Linux can self-connect when the ephemeral source port equals the target.
    // That connection has no listener; a real listener has distinct endpoints.
    stream.local_addr().ok() != stream.peer_addr().ok()
}

impl ServerFixture {
    fn new(envelope: Option<&str>) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ts-native-startup-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).expect("should create isolated native config directory");
        if let Some(envelope) = envelope {
            // The fixed fixture is ASCII; Debug escaping yields the JSON string
            // value required by the local provider's outer key-to-string map.
            fs::write(
                root.join(format!("local-config-{DEFAULT_CONFIG_STORE_ID}.json")),
                format!("{{{DEFAULT_CONFIG_STORE_ID:?}:{envelope:?}}}"),
            )
            .expect("should write a local config envelope map");
        }
        let reservation = reserve_port();
        let addr = reservation
            .local_addr()
            .expect("should read the test address");
        drop(reservation);
        Self {
            root,
            addr,
            child: None,
        }
    }

    fn spawn(&mut self, missing_secret: bool, short_passphrase: bool) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_trusted-server-axum"));
        command
            .env_clear()
            .env("EDGEZERO__LOGGING__LEVEL", "info")
            .env("EDGEZERO__ADAPTER__HOST", "127.0.0.1")
            .env("EDGEZERO__ADAPTER__PORT", self.addr.port().to_string())
            .env("EDGEZERO__ADAPTER__CONFIG_DIR", &self.root)
            .env("EDGEZERO__SECRETS__PROXY_KEY", PROXY_SECRET)
            .env("EDGEZERO__SECRETS__ADMIN_KEY", ADMIN_PASSWORD)
            // These poisoned legacy values must never become native inputs.
            .env(
                "TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG",
                "poisoned-legacy-config",
            )
            .env(
                "TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_EC_KEY",
                "poisoned-legacy-secret",
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !missing_secret {
            command.env(
                "EDGEZERO__SECRETS__EC_KEY",
                if short_passphrase {
                    SHORT_EC_PASSPHRASE
                } else {
                    EC_PASSPHRASE
                },
            );
        }
        self.child = Some(
            command
                .spawn()
                .expect("should spawn production native binary"),
        );
    }

    fn assert_failed_before_listen(&mut self, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let listener_reachable =
                TcpStream::connect_timeout(&self.addr, Duration::from_millis(20))
                    .is_ok_and(|stream| connected_to_listener(&stream));
            assert!(
                !listener_reachable,
                "should not listen while required startup inputs are invalid"
            );
            if let Some(status) = self
                .child
                .as_mut()
                .expect("should own child")
                .try_wait()
                .expect("should poll production child")
            {
                assert!(
                    !status.success(),
                    "should exit nonzero on initialization failure"
                );
                let output = self
                    .child
                    .take()
                    .expect("should own child output")
                    .wait_with_output()
                    .expect("should collect startup diagnostics");
                let diagnostic = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    diagnostic.contains(expected),
                    "should explain startup failure: {diagnostic}"
                );
                assert!(
                    !diagnostic.contains("poisoned-legacy"),
                    "should not expose legacy inputs"
                );
                for secret in FIXTURE_SECRETS {
                    assert!(
                        !diagnostic.contains(secret),
                        "should not expose resolved secrets: {diagnostic}"
                    );
                }
                return;
            }
            assert!(
                Instant::now() < deadline,
                "should fail startup within the test bound"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_ready(&mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(response) = self.get("/health") {
                assert!(
                    response.starts_with("HTTP/1.1 200"),
                    "should become healthy only after successful initialization: {response}"
                );
                return response;
            }
            let status = self
                .child
                .as_mut()
                .expect("should own child")
                .try_wait()
                .expect("should poll child");
            let diagnostic = if status.is_some() {
                let output = self
                    .child
                    .take()
                    .expect("should own failed child")
                    .wait_with_output()
                    .expect("should collect startup diagnostics");
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            } else {
                String::new()
            };
            assert!(
                status.is_none(),
                "should keep running after valid prepared-store initialization: {diagnostic}"
            );
            assert!(
                Instant::now() < deadline,
                "should become ready within the test bound"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn get(&self, path: &str) -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100))?;
        if !connected_to_listener(&stream) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "self-connection is not a listener",
            ));
        }
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: publisher.example.com\r\nConnection: close\r\n\r\n"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }
}

impl Drop for ServerFixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn missing_config_fails_before_listen_without_legacy_fallback() {
    let mut server = ServerFixture::new(None);
    server.spawn(false, false);
    // Local preparation itself rejects an absent required file. A legacy
    // fallback would fail differently or start, so require this exact cause.
    server.assert_failed_before_listen("required snapshot missing");
}

#[test]
fn missing_secret_fails_before_listen_without_legacy_fallback() {
    let mut server = ServerFixture::new(Some(ENVELOPE));
    server.spawn(true, false);
    server.assert_failed_before_listen("required app-config secret is missing");
}

#[test]
fn runtime_secret_validation_fails_before_listen() {
    let mut server = ServerFixture::new(Some(ENVELOPE));
    server.spawn(false, true);
    server.assert_failed_before_listen("passphrase");
}

#[test]
fn tampered_envelope_fails_before_listen() {
    let tampered = ENVELOPE.replace("f4dc0301", "00000000");
    let mut server = ServerFixture::new(Some(&tampered));
    server.spawn(false, false);
    server.assert_failed_before_listen("integrity verification");
}

#[test]
fn valid_prepared_inputs_serve_real_routes_and_ignore_changed_config_while_running() {
    let mut server = ServerFixture::new(Some(ENVELOPE));
    server.spawn(false, false);
    let health = server.wait_ready();
    assert!(
        health.to_ascii_lowercase().contains("x-ts-version:"),
        "should finalize health responses: {health}"
    );
    let tsjs = server
        .get("/static/tsjs=0000000000000000")
        .expect("should reach TSJS route");
    assert!(
        tsjs.starts_with("HTTP/1.1 404"),
        "should execute unknown-hash TSJS handler: {tsjs}"
    );
    assert!(
        tsjs.to_ascii_lowercase()
            .contains("x-geo-info-available: false"),
        "should report unavailable native geography: {tsjs}"
    );
    fs::write(
        server
            .root
            .join(format!("local-config-{DEFAULT_CONFIG_STORE_ID}.json")),
        "invalid-changed-config",
    )
    .expect("should replace fixture publication input");
    assert!(
        server
            .get("/health")
            .expect("should retain initialized state")
            .starts_with("HTTP/1.1 200"),
        "should keep serving the startup snapshot after its input changes"
    );
}

#[test]
fn legacy_live_framing_headers_load_without_reapplying_operator_push_rules() {
    let original: edgezero_core::blob_envelope::BlobEnvelope =
        serde_json::from_str(ENVELOPE).expect("should parse the valid existing live fixture");
    let mut data = original.into_data();
    data["response_headers"] = serde_json::json!({
        "Content-Length": "999",
        "Transfer-Encoding": "chunked",
        "Connection": "close",
        "X-Example": "preserved"
    });
    let envelope =
        edgezero_core::blob_envelope::BlobEnvelope::new(data, "2026-11-12T00:00:00Z".to_owned());
    let envelope = serde_json::to_string(&envelope)
        .expect("should serialize a correctly hashed existing live fixture");
    let mut server = ServerFixture::new(Some(&envelope));
    server.spawn(false, false);
    let health = server.wait_ready();
    let headers = health.to_ascii_lowercase();
    assert!(
        headers.contains("x-example: preserved"),
        "should preserve safe existing runtime headers"
    );
    assert!(
        !headers.contains("content-length: 999"),
        "should not install an operator framing value on the real response"
    );
}

#[test]
fn handwritten_store_metadata_matches_the_manifest() {
    let manifest = include_str!("../../../edgezero.toml");
    let stores = TrustedServerApp::stores();
    for (kind, metadata) in [("config", stores.config), ("secrets", stores.secrets)] {
        let StoreMetadata { default, ids } =
            metadata.expect("should declare required native store");
        let section = manifest
            .split(&format!("[stores.{kind}]\n"))
            .nth(1)
            .expect("should declare the same store kind in the manifest")
            .split("\n[")
            .next()
            .expect("should read store section");
        let quoted_values = |name: &str| -> Vec<&str> {
            section
                .lines()
                .find_map(|line| line.trim().strip_prefix(&format!("{name} = ")))
                .expect("should contain the portable store field")
                .split('"')
                .enumerate()
                .filter_map(|(index, part)| (index % 2 == 1).then_some(part))
                .collect()
        };
        assert_eq!(
            quoted_values("default"),
            vec![default],
            "should match the manifest's default {kind} store"
        );
        assert_eq!(
            quoted_values("ids"),
            ids,
            "should match the manifest's {kind} store ids"
        );
    }
    assert_eq!(
        stores.config.expect("should declare config").default,
        DEFAULT_CONFIG_STORE_ID,
        "should default to the core config store id"
    );
    assert_eq!(
        stores.secrets.expect("should declare secrets").default,
        DEFAULT_SECRET_STORE_ID,
        "should default to the core secret store id"
    );
    assert!(stores.kv.is_none(), "should not prepare unused generic KV");
    // The portable manifest may declare KV for other adapters. Native startup
    // selects only its handwritten config/secret metadata above.
}
