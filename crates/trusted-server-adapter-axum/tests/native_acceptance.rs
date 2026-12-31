//! Subprocess acceptance for strict native startup and managed TS requests.

#[cfg(feature = "geo-cloudfront")]
#[path = "fixtures/native/https_provider.rs"]
mod https_provider;
#[path = "fixtures/native/listener.rs"]
mod listener;
#[path = "fixtures/native/origin.rs"]
mod origin;
#[path = "fixtures/native/proxy.rs"]
mod proxy;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(feature = "geo-cloudfront")]
use base64::Engine as _;
use edgezero_core::blob_envelope::BlobEnvelope;
use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};
use tempfile::TempDir;
use trusted_server_core::config::TrustedServerAppConfig;
use trusted_server_core::config_payload::{
    CONFIG_BLOB_KEY, DEFAULT_CONFIG_STORE_ID, VerifiedConfigBlob,
};
use trusted_server_core::test_support::nextjs_auction;

#[cfg(all(feature = "celld-ec", feature = "geo-cloudfront"))]
#[path = "support/celld.rs"]
mod celld_fixture;
#[cfg(all(feature = "celld-ec", feature = "geo-cloudfront"))]
use base64::engine::general_purpose::STANDARD;
use listener::connected_to_listener;
#[cfg(feature = "geo-cloudfront")]
use trusted_server_core::ec::kv_backend::{
    EcKvStore as _, EcKvWrite, EcKvWriteMode, EcKvWriteOutcome,
};

#[cfg(feature = "geo-cloudfront")]
use edgezero_adapter_axum::key_value_store::PersistentKvStore;
#[cfg(feature = "geo-cloudfront")]
use edgezero_core::key_value_store::KvHandle;
#[cfg(feature = "geo-cloudfront")]
use edgezero_core::record_store::RecordLayout;
#[cfg(feature = "geo-cloudfront")]
use trusted_server_core::ec::eid_types::{ProviderId, UnixSeconds};
#[cfg(feature = "geo-cloudfront")]
use trusted_server_core::ec::kv_types::{KvEntry, KvMetadata, KvPartnerId, opt_out_uid_hash};
#[cfg(feature = "geo-cloudfront")]
use trusted_server_core::ec::record_backend::{EcRecordLayout, RecordEcKvStore};
use trusted_server_core::test_support::ja4::CHROMIUM_JA4;
#[cfg(feature = "geo-cloudfront")]
use trusted_server_core::test_support::ja4::{CHROME_USER_AGENT, PYTHON_JA4};

const ADMIN_PASSWORD: &str = "native-admin-password-32-bytes-example";
const PROXY_SECRET: &str = "native-proxy-secret-32-bytes-example";
const EC_PASSPHRASE: &str = "native-ec-passphrase-32-bytes-example";
const FORWARDER_AUTH_HEADER: &str = "x-ts-forwarder-auth";
const FORWARDER_SECRET: &str = "native-forwarder-secret-32-bytes-example";
// Under the 32-byte minimum, and unique so any logged copy is detectable.
const SHORT_EC_PASSPHRASE: &str = "SENTINEL-short-ec-7f3a";
const SECRETS: [&str; 5] = [
    ADMIN_PASSWORD,
    PROXY_SECRET,
    EC_PASSPHRASE,
    FORWARDER_SECRET,
    SHORT_EC_PASSPHRASE,
];
// These wire diagnostics come from the pinned EdgeZero Axum adapter's
// dev_server.rs: log_native_lifecycle and the listener bind error mapping.
// Check both contracts when updating the dependency; HTTP readiness alone
// cannot prove which child owns a listener after a port-allocation race.
const READY_EVENT: &str = "event=lifecycle phase=ready reason=ready";
const BIND_IN_USE: &str = "startup bind: listener: address in use";

#[cfg(feature = "geo-cloudfront")]
fn ec_response_cookie(response: &Response) -> Option<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            value.strip_prefix("ts-ec=").map(|value| {
                value
                    .split(';')
                    .next()
                    .expect("should contain cookie value")
                    .to_owned()
            })
        })
}

#[cfg(all(feature = "celld-ec", feature = "geo-cloudfront"))]
#[test]
#[ignore = "requires official CELLD_EC_TEST_BINARY, matching EDGEZERO_CELLD_STORE_SERVICE and celld-ec,geo-cloudfront"]
fn real_celld_envelope_drives_native_http_issuance_withdrawal_restart_and_outage() {
    let mut celld = celld_fixture::CelldFixture::new();
    let origin = origin::Origin::start("celld-ec-http");
    let mut prepared = Prepared::new(&origin.base_url);
    prepared.data["ec"]["storage"] = json!({"provider":"records","store":"trusted_server_kv"});
    prepared.record_binding(
        serde_json::to_value(celld.settings()).expect("should serialize native binding"),
    );
    prepared.data["ec"]["partners"] = json!([{"name":"Fixture partner","source_domain":"partner.example.com","bidstream_enabled":true,"pull_sync_enabled":false}]);
    prepared.publish();
    let profile = prepared.workspace.path().join("native-geo.toml");
    fs::write(&profile,"version = 1\n[geo]\nprovider = \"cloudfront\"\nalb_peer_cidrs = [\"127.0.0.1/32\"]\norigin_credential_header_name = \"x-origin-synthetic-fixture\"\n").expect("should write synthetic local protected-ingress profile");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("should drive typed record inspection");
    let store = runtime.block_on(celld.store());
    let client = client();
    let document = |server: &Running, country: &str, cookie: Option<&str>, withdrawal: bool| {
        let mut request = client
            .get(format!("{}/article", server.base_url()))
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .header("sec-fetch-mode", "navigate")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
            .header("cloudfront-viewer-country", country)
            .header("cloudfront-viewer-country-region", "TN")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        if withdrawal {
            request = request.header("sec-gpc", "1");
        }
        request
            .send()
            .expect("should complete actual native publisher HTTP request")
    };
    let mut app = prepared.spawn_with_geo(true, Some(&profile));
    app.ready();
    let issued = document(&app, "AU", None, false);
    assert_eq!(issued.status().as_u16(), 200);
    assert_eq!(
        issued
            .headers()
            .get("x-geo-country")
            .expect("should admit checked synthetic geography"),
        "AU"
    );
    let ec = ec_response_cookie(&issued)
        .expect("should issue only with confirmed real record persistence");
    let created = runtime
        .block_on(store.lookup(&ec))
        .expect("should read actual persisted identity")
        .expect("should retain issued identity");
    let eids = STANDARD.encode(
        json!([{"source":"partner.example.com","uids":[{"id":"fixture-uid","atype":1}]}])
            .to_string(),
    );
    let cookie = format!("ts-ec={ec}; ts-eids={eids}");
    let updated = document(&app, "AU", Some(&cookie), false);
    assert_eq!(updated.status().as_u16(), 200);
    let updated = runtime
        .block_on(store.lookup(&ec))
        .expect("should read real native EID update")
        .expect("should retain updated identity");
    let row: Value =
        serde_json::from_slice(&updated.body).expect("should decode persisted graph schema");
    assert_eq!(row["ids"]["partner.example.com"]["uid"], "fixture-uid");
    assert!(updated.generation > created.generation);
    drop(app);
    app = prepared.spawn_with_geo(true, Some(&profile));
    app.ready();
    assert!(
        ec_response_cookie(&document(&app, "AU", Some(&cookie), false)).is_none(),
        "should reuse identity across application recreation"
    );
    let withdrawn = document(&app, "US", Some(&cookie), true);
    assert_eq!(ec_response_cookie(&withdrawn).as_deref(), Some(""));
    let tombstone = runtime
        .block_on(store.lookup(&ec))
        .expect("should read acknowledged native withdrawal")
        .expect("should retain tombstone");
    let row: Value =
        serde_json::from_slice(&tombstone.body).expect("should decode actual tombstone");
    assert_eq!(row["consent"]["ok"], false);
    celld.stop();
    assert!(
        ec_response_cookie(&document(&app, "AU", None, false)).is_none(),
        "should not issue unsupported cookie during real storage outage"
    );
    drop(app);
    celld.restart();
    prepared.record_binding(
        serde_json::to_value(celld.settings())
            .expect("should update native endpoint after restart"),
    );
    prepared.publish();
    app = prepared.spawn_with_geo(true, Some(&profile));
    app.ready();
    assert!(
        ec_response_cookie(&document(&app, "AU", Some(&cookie), false)).is_none(),
        "should not revive withdrawal after server and application restart"
    );
    let store = runtime.block_on(celld.store());
    let restored = runtime
        .block_on(store.lookup(&ec))
        .expect("should read recovered tombstone")
        .expect("should restore withdrawal");
    assert_eq!(restored.body, tombstone.body);
    assert_eq!(
        runtime
            .block_on(store.insert(
                &ec,
                EcKvWrite {
                    body: std::str::from_utf8(&updated.body).expect("should decode old entry"),
                    metadata: "{}",
                    ttl: Duration::from_secs(60),
                    mode: EcKvWriteMode::IfGenerationMatch(updated.generation)
                }
            ))
            .expect("should reject stale writer"),
        EcKvWriteOutcome::PreconditionFailed
    );
}

struct Prepared {
    workspace: TempDir,
    data: Value,
    secrets: BTreeMap<String, String>,
    /// Header a loopback proxy writes JA4 to, trusted through `EdgeZero`'s
    /// `EDGEZERO__ADAPTER__JA4_*` settings when set.
    ja4_proxy_header: Option<&'static str>,
}

impl Prepared {
    fn new(origin: &str) -> Self {
        // Reuse core's typed Next.js fixture and the production BlobEnvelope.
        // Only the existing TS shape is customized, never another config format.
        let mut settings = nextjs_auction::settings();
        settings.publisher.domain = "publisher.example.com".to_owned();
        settings.publisher.cookie_domain = ".publisher.example.com".to_owned();
        settings.publisher.origin_url = origin.to_owned();
        settings.auction.enabled = false;
        settings.auction.providers.clear();
        settings.creative_opportunities = None;
        let config =
            TrustedServerAppConfig::new(settings).expect("should validate fixture settings");
        let mut data = serde_json::to_value(config).expect("should serialize typed TS config");
        data["handlers"][0]["password"] = json!("native_admin");
        let mut protected_handler = data["handlers"][0].clone();
        protected_handler["path"] = json!("^/protected");
        data["handlers"]
            .as_array_mut()
            .expect("should have fixture handlers")
            .push(protected_handler);
        data["publisher"]["proxy_secret"] = json!("native_proxy");
        data["ec"]["passphrase"] = json!("native_ec");
        data["trusted_forwarder"] = json!({
            "auth_header": FORWARDER_AUTH_HEADER,
            "shared_secret": "native_forwarder",
        });
        let fixture = Self {
            workspace: tempfile::tempdir().expect("should create isolated prepared-store root"),
            data,
            secrets: BTreeMap::from([
                ("native_admin".to_owned(), ADMIN_PASSWORD.to_owned()),
                ("native_proxy".to_owned(), PROXY_SECRET.to_owned()),
                ("native_ec".to_owned(), EC_PASSPHRASE.to_owned()),
                ("native_forwarder".to_owned(), FORWARDER_SECRET.to_owned()),
            ]),
            ja4_proxy_header: None,
        };
        let verified = VerifiedConfigBlob::parse(&fixture.envelope())
            .expect("should verify production envelope");
        assert_eq!(
            verified
                .required_secret_keys()
                .expect("should read active references"),
            fixture.secrets.keys().cloned().collect::<BTreeSet<_>>(),
            "should prepare exactly active fixture secrets"
        );
        fixture.publish();
        fixture
    }

    fn envelope(&self) -> String {
        serde_json::to_string(&BlobEnvelope::new(
            self.data.clone(),
            "2026-10-20T00:00:00Z".to_owned(),
        ))
        .expect("should serialize production envelope")
    }

    fn config_path(&self) -> PathBuf {
        self.workspace
            .path()
            .join(format!("local-config-{DEFAULT_CONFIG_STORE_ID}.json"))
    }

    fn publish(&self) {
        fs::write(
            self.config_path(),
            serde_json::to_vec(&json!({ CONFIG_BLOB_KEY: self.envelope() }))
                .expect("should serialize local store map"),
        )
        .expect("should publish local prepared config");
    }

    #[cfg(all(feature = "celld-ec", feature = "geo-cloudfront"))]
    fn record_binding(&self, mut binding: Value) {
        binding["provider"] = json!("celld-records");
        fs::write(
            self.workspace.path().join("native-bindings.toml"),
            toml::to_string(&json!({"version":1,"kv":{"trusted_server_kv":binding}}))
                .expect("should encode native connector settings"),
        )
        .expect("should write native connector settings");
    }

    /// Seeds only this isolated fixture's existing EC record through production CAS.
    #[cfg(feature = "geo-cloudfront")]
    fn edit_sharedid_record<T>(&self, ec_id: &str, edit: impl FnOnce(&mut KvEntry) -> T) -> T {
        // The local adapter's default binding uses this slug and a hash suffix.
        // Discover the already-created database; never create a guessed store.
        let databases: Vec<_> = fs::read_dir(self.workspace.path())
            .expect("should inspect the isolated data directory")
            .map(|entry| entry.expect("should inspect fixture entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("kv-trusted-server-kv-") && name.ends_with(".redb")
                    })
            })
            .collect();
        assert_eq!(
            databases.len(),
            1,
            "should find the existing EC record database"
        );
        let store = PersistentKvStore::new_records(
            &databases[0],
            RecordLayout::new(EcRecordLayout).expect("should build EC layout"),
        )
        .expect("should open the existing record database");
        let handle = KvHandle::new(std::sync::Arc::new(store));
        let records = RecordEcKvStore::new("trusted_server_kv".to_owned(), &handle)
            .expect("should use production record adapter");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("should drive bounded fixture record administration");
        runtime.block_on(async {
            let existing = records
                .lookup(ec_id)
                .await
                .expect("should read the issued record")
                .expect("should never manufacture an unissued identity");
            let mut row: KvEntry =
                serde_json::from_slice(&existing.body).expect("should parse production record");
            let result = edit(&mut row);
            let body = serde_json::to_string(&row).expect("should encode seeded fixture row");
            let metadata = serde_json::to_string(&KvMetadata::from_entry(&row))
                .expect("should encode production metadata");
            assert_eq!(
                records
                    .insert(
                        ec_id,
                        EcKvWrite {
                            body: &body,
                            metadata: &metadata,
                            ttl: Duration::from_secs(24 * 60 * 60),
                            mode: EcKvWriteMode::IfGenerationMatch(existing.generation)
                        }
                    )
                    .await
                    .expect("should seed only the exact observed generation"),
                EcKvWriteOutcome::Written,
                "should preserve normal record write preconditions"
            );
            result
        })
    }

    fn spawn(&self, trusted_proxy: bool) -> Running {
        self.spawn_with_geo(trusted_proxy, None)
    }

    fn spawn_with_geo(
        &self,
        trusted_proxy: bool,
        geo_profile: Option<&std::path::Path>,
    ) -> Running {
        self.spawn_with_geo_options(trusted_proxy, geo_profile, false)
    }

    fn spawn_with_geo_options(
        &self,
        trusted_proxy: bool,
        geo_profile: Option<&std::path::Path>,
        cloudfront: bool,
    ) -> Running {
        self.spawn_with_ca(trusted_proxy, geo_profile, cloudfront, None)
    }

    fn spawn_with_ca(
        &self,
        trusted_proxy: bool,
        geo_profile: Option<&std::path::Path>,
        cloudfront: bool,
        ca_file: Option<&std::path::Path>,
    ) -> Running {
        let port = reserve_port()
            .local_addr()
            .expect("should read reserved port")
            .port();
        self.spawn_on_port(trusted_proxy, port, geo_profile, cloudfront, ca_file)
    }

    fn spawn_on_port(
        &self,
        trusted_proxy: bool,
        port: u16,
        geo_profile: Option<&std::path::Path>,
        cloudfront: bool,
        ca_file: Option<&std::path::Path>,
    ) -> Running {
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let root = self
            .workspace
            .path()
            .canonicalize()
            .expect("should use absolute store roots");
        let log_path = root.join(format!("native-{port}.log"));
        let log = File::create(&log_path).expect("should create child log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_trusted-server-axum"));
        command
            .env_clear()
            .current_dir(&root)
            .env("EDGEZERO__LOGGING__LEVEL", "info")
            .env("EDGEZERO__ADAPTER__HOST", "127.0.0.1")
            .env("EDGEZERO__ADAPTER__PORT", port.to_string())
            .env("EDGEZERO__ADAPTER__CONFIG_DIR", &root)
            .env("EDGEZERO__ADAPTER__DATA_DIR", &root)
            .env("EDGEZERO__ADAPTER__SHUTDOWN_GRACE_SECONDS", "1")
            // A valid old bridge cannot rescue missing prepared inputs. An
            // invalid settings override cannot poison a valid prepared input.
            .env(
                "TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG",
                self.envelope(),
            )
            .env(
                "TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_NATIVE_ADMIN",
                ADMIN_PASSWORD,
            )
            .env(
                "TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_NATIVE_PROXY",
                PROXY_SECRET,
            )
            .env(
                "TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_NATIVE_EC",
                EC_PASSPHRASE,
            )
            .env(
                "TRUSTED_SERVER__PUBLISHER__ORIGIN_URL",
                "http://poison.example.com",
            )
            .env("TRUSTED_SERVER__EC__PASSPHRASE", "poison")
            .stdout(Stdio::from(
                log.try_clone().expect("should clone child log"),
            ))
            .stderr(Stdio::from(log));
        if let Some(ca_file) = ca_file {
            // Linux's platform verifier reads this process-local root file.
            // The child starts with env_clear, so no other trust override leaks in.
            command.env("SSL_CERT_FILE", ca_file);
        }
        for (key, value) in &self.secrets {
            command.env(
                format!("EDGEZERO__SECRETS__{}", key.to_ascii_uppercase()),
                value,
            );
        }
        let bindings = root.join("native-bindings.toml");
        if bindings.is_file() {
            command.env("EDGEZERO__STORE_BINDINGS_FILE", bindings);
        }
        if trusted_proxy {
            command
                .env("EDGEZERO__ADAPTER__TRUSTED_PROXY_CIDRS", "127.0.0.1/32")
                .env("EDGEZERO__ADAPTER__FORWARDING_HEADER_FAMILY", "forwarded");
        }
        if let Some(profile) = geo_profile {
            command.env("TRUSTED_SERVER__NATIVE_GEO_PROFILE_FILE", profile);
        }
        if let Some(header) = self.ja4_proxy_header {
            command
                .env("EDGEZERO__ADAPTER__JA4_HEADER", header)
                .env("EDGEZERO__ADAPTER__JA4_TRUSTED_PROXY_CIDRS", "127.0.0.1/32");
        }
        if cloudfront {
            command
                .env("EDGEZERO__ADAPTER__GEO__PROVIDER", "cloudfront")
                .env("EDGEZERO__ADAPTER__GEO__ALB_PEER_CIDRS", "127.0.0.1/32")
                .env(
                    "EDGEZERO__ADAPTER__GEO__ORIGIN_CREDENTIAL_HEADER_NAME",
                    "x-origin-synthetic-fixture",
                );
        }
        let child = command
            .spawn()
            .expect("should launch real native TS binary");
        Running {
            child,
            command,
            root,
            address,
            log_path,
        }
    }
}

struct Running {
    child: Child,
    command: Command,
    root: PathBuf,
    address: SocketAddr,
    log_path: PathBuf,
}

impl Running {
    fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    /// Restarts the child on a new port, logging to a new file.
    fn relaunch_on_free_port(&mut self) {
        let port = reserve_port()
            .local_addr()
            .expect("should read reserved port")
            .port();
        let log_path = self.root.join(format!("native-{port}.log"));
        let log = File::create(&log_path).expect("should create child log");
        self.child = self
            .command
            .env("EDGEZERO__ADAPTER__PORT", port.to_string())
            .stdout(Stdio::from(
                log.try_clone().expect("should clone child log"),
            ))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("should relaunch real native TS binary");
        self.address = SocketAddr::from(([127, 0, 0, 1], port));
        self.log_path = log_path;
    }

    /// Waits for this child's own ready event before any HTTP probe.
    ///
    /// Any server on the port answers a probe; only the child's own event
    /// shows that it holds the listener. A parallel test can bind the dropped
    /// port reservation first, so a bind conflict relaunches on a new port.
    fn own_listener(&mut self, deadline: Instant) {
        let mut relaunches = 0;
        loop {
            let exited = self
                .child
                .try_wait()
                .expect("should poll child exit")
                .is_some();
            if exited && relaunches < 4 && self.log().contains(BIND_IN_USE) {
                relaunches += 1;
                self.relaunch_on_free_port();
                continue;
            }
            assert!(
                !exited,
                "should keep running until it listens: {}",
                self.log()
            );
            if self.log().contains(READY_EVENT) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "should log its own ready event within the deadline: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ready(&mut self) {
        let client = client();
        let deadline = Instant::now() + Duration::from_secs(15);
        self.own_listener(deadline);
        while Instant::now() < deadline {
            assert!(
                self.child
                    .try_wait()
                    .expect("should poll child exit")
                    .is_none(),
                "should not exit before readiness: {}",
                self.log()
            );
            // Liveness stays up after a caught initialization failure, so only
            // readiness shows that the application router is installed.
            if let Ok(response) = client.get(format!("{}/ready", self.base_url())).send()
                && response.status().as_u16() == 200
                && response.text().is_ok_and(|body| body == "ready")
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            Instant::now() < deadline,
            "should reach exact HTTP 200 ready body ready: {}",
            self.log()
        );
    }

    /// Asserts that a caught initialization failure serves the failure
    /// router: liveness stays `200`, while readiness and the publisher page
    /// answer the fixed `503`. Returns the log for further checks.
    fn unavailable(&mut self, diagnostic: &str) -> String {
        let client = client();
        let deadline = Instant::now() + Duration::from_secs(15);
        self.own_listener(deadline);
        loop {
            assert!(
                self.child
                    .try_wait()
                    .expect("should poll child exit")
                    .is_none(),
                "should keep serving after an initialization failure: {}",
                self.log()
            );
            if let Ok(response) = client.get(format!("{}/health", self.base_url())).send()
                && response.status().as_u16() == 200
                && response.text().is_ok_and(|body| body == "ok")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "should keep liveness up after an initialization failure: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        for path in ["/ready", "/"] {
            let response = client
                .get(format!("{}{path}", self.base_url()))
                .send()
                .expect("should answer from the failure router");
            assert_eq!(
                response.status().as_u16(),
                503,
                "should answer {path} with the fixed unavailable status"
            );
            assert_eq!(
                response.text().expect("should read the unavailable body"),
                "Service Unavailable\n",
                "should answer {path} with the fixed unavailable body"
            );
        }
        let log = self.log();
        assert!(
            log.contains(diagnostic),
            "should report {diagnostic}: {log}"
        );
        assert_no_secrets(&log);
        log
    }

    fn rejected(&mut self, diagnostic: &str) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let listener_reachable =
                TcpStream::connect_timeout(&self.address, Duration::from_millis(30))
                    .is_ok_and(|stream| connected_to_listener(&stream));
            assert!(
                !listener_reachable,
                "should fail before opening listener: {}",
                self.log()
            );
            if let Some(status) = self.child.try_wait().expect("should poll rejected child") {
                assert!(!status.success(), "should exit nonzero for invalid startup");
                let log = self.log();
                assert!(
                    log.contains(diagnostic),
                    "should report {diagnostic}: {log}"
                );
                assert_no_secrets(&log);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "should reject startup within deadline: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Running {
    /// Stops the server, then checks everything it logged for secret values.
    fn stop_and_assert_no_secret_logs(&mut self) {
        self.child.kill().expect("should stop the running server");
        self.child.wait().expect("should reap the running server");
        assert_no_secrets(&self.log());
    }
}

fn assert_no_secrets(log: &str) {
    for secret in SECRETS {
        assert!(!log.contains(secret), "should not log secret values");
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        log::error!(
            "native child did not exit within bounded teardown: {}",
            self.log()
        );
    }
}

fn reserve_port() -> tokio::net::TcpSocket {
    // Bind without listening so another test's startup probe cannot connect.
    // The caller drops this socket after reading the port, so the child gets a
    // free ephemeral port, not a held reservation; parallel tests can still race.
    let socket = tokio::net::TcpSocket::new_v4().expect("should create port reservation");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("should reserve isolated port without listening");
    socket
}

/// Starts a listener that answers every request as a ready TS server would.
///
/// Returns its port and the count of requests it has answered.
fn foreign_ready_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("should occupy a fixture port");
    let port = listener
        .local_addr()
        .expect("should read the occupied port")
        .port();
    let answered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&answered);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0_u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let read = stream.read(&mut request).unwrap_or(0);
            count.fetch_add(1, Ordering::SeqCst);
            // Answer each readiness probe exactly as a ready TS server does.
            let body: &[u8] = if request[..read].starts_with(b"GET /ready") {
                b"ready"
            } else {
                b"ok"
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (port, answered)
}

#[test]
fn foreign_listener_on_the_child_port_cannot_satisfy_readiness() {
    // A parallel test's server can take a dropped port reservation before the
    // child binds it, and answer the readiness probe exactly as the child would.
    let (foreign_port, answered) = foreign_ready_listener();
    let fixture = Prepared::new("http://127.0.0.1:9");
    let mut app = fixture.spawn_on_port(false, foreign_port, None, false, None);
    app.ready();
    assert_ne!(
        app.address.port(),
        foreign_port,
        "should move the child off a port another listener holds: {}",
        app.log()
    );
    assert_eq!(
        answered.load(Ordering::SeqCst),
        0,
        "should never take the foreign listener's answer as the child's readiness"
    );
}

#[test]
fn port_reservation_does_not_listen() {
    let reservation = reserve_port();
    let address = reservation
        .local_addr()
        .expect("should read reserved address");
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_millis(30)).is_err(),
        "should allocate a fixture port without creating a listener seen by startup probes"
    );
}

#[test]
fn startup_probe_detects_a_real_listener() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .expect("should start a real listener for the positive control");
    let address = listener.local_addr().expect("should read listener address");
    let stream = TcpStream::connect_timeout(&address, Duration::from_millis(30))
        .expect("should connect to the real listener");
    assert!(
        connected_to_listener(&stream),
        "should not exempt a connection to a real listener"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn startup_probe_excludes_a_reflexive_connection_without_a_listener() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("should build the local probe runtime");
    let socket = tokio::net::TcpSocket::new_v4().expect("should create probe socket");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("should bind a source port without listening");
    let address = socket.local_addr().expect("should read probe source port");
    let stream = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(1), socket.connect(address))
                .await
                .expect("should bound the Linux self-connection")
                .expect("should reproduce the Linux self-connection")
        })
        .into_std()
        .expect("should inspect the self-connected socket");
    assert!(
        !connected_to_listener(&stream),
        "should not mistake a reflexive connection for a listening server"
    );
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .expect("should build bounded local client")
}

fn successful_body(response: Response) -> String {
    assert_eq!(
        response.status().as_u16(),
        200,
        "should serve real TS request"
    );
    response.text().expect("should collect TS response")
}

fn page(client: &Client, base_url: &str) -> String {
    successful_body(
        client
            .get(format!("{base_url}/"))
            .send()
            .expect("should fetch TS publisher page"),
    )
}

fn assert_rewrite(body: &str, public_origin: &str, origin: &str) {
    assert!(
        body.contains(&format!("href=\"{public_origin}/asset\"")),
        "should rewrite using request-local checked public URL: {body}"
    );
    assert!(
        !body.contains(&format!("href=\"{origin}/asset\"")),
        "should not leak origin href"
    );
}

#[test]
fn ja4_debug_route_uses_managed_proxy_capture() {
    const JA4_HEADER: &str = "x-ja4-fixture";
    let origin = origin::Origin::start("ja4-debug");
    let mut prepared = Prepared::new(&origin.base_url);
    prepared.ja4_proxy_header = Some(JA4_HEADER);
    let mut handler = prepared.data["handlers"][0].clone();
    handler["path"] = json!("^/_ts/debug");
    prepared.data["handlers"]
        .as_array_mut()
        .expect("should have fixture handlers")
        .push(handler);
    prepared.data["response_headers"] = json!({
        "Content-Type": "application/json",
        "Vary": "Accept-Encoding",
        "Cache-Control": "public, max-age=3600",
        "X-Example": "present",
    });
    let client = client();

    for enabled in [false, true] {
        prepared.data["debug"]["ja4_endpoint_enabled"] = json!(enabled);
        prepared.publish();
        let mut app = prepared.spawn(false);
        app.ready();
        let url = format!("{}/_ts/debug/ja4", app.base_url());
        let challenge = client.get(&url).send().expect("should reach auth");
        assert_eq!(
            challenge.status().as_u16(),
            401,
            "should authenticate before checking the debug flag"
        );
        for (value, expected) in [(CHROMIUM_JA4, CHROMIUM_JA4), ("invalid", "unavailable")] {
            let response = client
                .get(&url)
                .basic_auth("admin", Some(ADMIN_PASSWORD))
                .header(JA4_HEADER, value)
                .send()
                .expect("should reach the managed debug route");
            assert_eq!(
                response.status().as_u16(),
                if enabled { 200 } else { 404 },
                "should enforce the flag"
            );
            let headers = response.headers();
            assert_eq!(
                headers["x-example"], "present",
                "should apply unrelated overrides"
            );
            if enabled {
                assert_eq!(
                    headers["content-type"], "text/plain; charset=utf-8",
                    "should describe the diagnostic body"
                );
                assert_eq!(
                    headers["vary"], "User-Agent, Sec-CH-UA-Mobile, Sec-CH-UA-Platform",
                    "should vary on reflected headers"
                );
                assert_eq!(
                    headers["cache-control"], "no-store, private",
                    "should keep the diagnostic private"
                );
            }
            let body = response.text().expect("should read the debug response");
            if enabled {
                assert!(
                    body.starts_with(&format!("ja4:         {expected}\n")),
                    "should show the trusted capture or its fallback: {body}"
                );
            } else {
                assert_eq!(
                    body,
                    trusted_server_core::http_util::ENDPOINT_TURNED_OFF_BODY,
                    "should answer locally"
                );
            }
        }
        app.stop_and_assert_no_secret_logs();
    }
}

#[test]
fn prepared_envelope_serves_real_health_tsjs_and_rewritten_page() {
    let origin = origin::Origin::start("native-page");
    let fixture = Prepared::new(&origin.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let client = client();
    let body = page(&client, &app.base_url());
    assert!(
        body.contains("native-page"),
        "should reach actual configured origin"
    );
    assert!(
        body.contains("self.__next_f.push"),
        "should retain core Next.js fixture Flight data"
    );
    assert_rewrite(&body, &app.base_url(), &origin.base_url);
    let start = body
        .find("/static/tsjs=")
        .expect("should inject real TSJS URL");
    let end = body[start..]
        .find('"')
        .expect("should terminate TSJS source attribute");
    let script = body[start..start + end].replace("&amp;", "&");
    let response = client
        .get(format!("{}{script}", app.base_url()))
        .send()
        .expect("should fetch injected TSJS URL");
    assert!(
        response
            .headers()
            .get("content-type")
            .expect("should serve script content type")
            .to_str()
            .expect("should read content type")
            .contains("javascript"),
        "should serve the injected TSJS URL as JavaScript"
    );
    assert!(
        successful_body(response).len() > 100,
        "should serve embedded bundle, not an empty router"
    );
    assert_eq!(
        app.log()
            .matches("generic runtime KV is unavailable (UnavailableKvStore)")
            .count(),
        1,
        "should serve publisher and script requests while reporting unavailable KV once"
    );
    app.stop_and_assert_no_secret_logs();
}

#[test]
fn missing_prepared_store_exits_and_invalid_inputs_serve_the_failure_router() {
    let origin = origin::Origin::start("unused");
    let fixture = Prepared::new(&origin.base_url);
    // Store preparation runs before the initializer, so it still stops startup.
    fs::remove_file(fixture.config_path()).expect("should remove required config snapshot");
    fixture.spawn(false).rejected("required snapshot missing");
    fs::write(fixture.config_path(), "{}").expect("should publish empty config map");
    fixture
        .spawn(false)
        .unavailable("config envelope is missing");
    fixture.publish();
    let references = [
        ("native_admin", "`handlers[0].password`"),
        ("native_proxy", "`publisher.proxy_secret`"),
        ("native_ec", "`ec.passphrase`"),
        ("native_forwarder", "`trusted_forwarder.shared_secret`"),
    ];
    for (key, path) in references {
        let mut incomplete = Prepared::new(&origin.base_url);
        incomplete.secrets.remove(key);
        let log = incomplete
            .spawn(false)
            .unavailable("required app-config secret at ");
        assert!(
            log.contains(path),
            "should name the config path {path} of the missing secret: {log}"
        );
        // A key is an operator-supplied string that could hold a misplaced
        // secret, so diagnostics name config paths and never keys.
        for (other_key, other_path) in references {
            assert!(
                !log.contains(other_key),
                "should not print the reference key {other_key}: {log}"
            );
            if other_key != key {
                assert!(
                    !log.contains(other_path),
                    "should name only the missing secret's path, not {other_path}: {log}"
                );
            }
        }
    }
    let mut invalid = Prepared::new(&origin.base_url);
    invalid.data["publisher"]["origin_url"] = json!("not-a-valid-url");
    invalid.publish();
    invalid
        .spawn(false)
        .unavailable("Trusted Server initialization failed");
    let mut invalid = Prepared::new(&origin.base_url);
    invalid
        .secrets
        .insert("native_ec".to_owned(), SHORT_EC_PASSPHRASE.to_owned());
    invalid
        .spawn(false)
        .unavailable("Trusted Server initialization failed");
}

#[test]
fn absolute_request_target_cannot_override_checked_public_scheme() {
    let origin = origin::Origin::start("checked-target");
    let fixture = Prepared::new(&origin.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let mut socket =
        TcpStream::connect(app.address).expect("should connect directly to native ingress");
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("should bound the response read");
    socket.write_all(b"GET https://publisher.example.com/first-party/sign?url=%2F%2Fads.example.com%2Fcreative HTTP/1.1\r\nHost: publisher.example.com\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n")
        .expect("should submit an absolute request target with a spoofed scheme");
    let mut response = String::new();
    socket
        .take(64 * 1024)
        .read_to_string(&mut response)
        .expect("should read a bounded native response");
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "should execute the local signing route: {response}"
    );
    assert!(
        response.contains("http://ads.example.com"),
        "should use checked direct HTTP for the protocol-relative target: {response}"
    );
    assert!(
        !response.contains("https://ads.example.com"),
        "should not adopt a raw target or unauthenticated forwarding scheme"
    );
    assert!(
        response.contains("\"href\":\"https://publisher.example.com/first-party/proxy?"),
        "should retain main's configured absolute first-party proxy URL"
    );
}

#[test]
fn managed_post_bodies_reach_buffered_api_handlers_and_keep_their_limits() {
    let origin = origin::Origin::start("buffered-api");
    let mut fixture = Prepared::new(&origin.base_url);
    // A turned-off `/auction` answers before it reads the body.
    fixture.data["auction"]["enabled"] = json!(true);
    fixture.publish();
    let mut app = fixture.spawn(false);
    app.ready();
    let client = client();
    let auction = client
        .post(format!("{}/auction", app.base_url()))
        .json(&json!({"adUnits": []}))
        .send()
        .expect("should submit a lazy managed auction body");
    assert_eq!(
        auction.status().as_u16(),
        200,
        "should buffer and answer the managed auction body"
    );
    let auction: Value = auction
        .json()
        .expect("should receive a real OpenRTB no-bid response");
    assert!(
        auction
            .get("seatbid")
            .is_none_or(|bids| bids.as_array().is_some_and(Vec::is_empty)),
        "should return no bids without configured providers: {auction}"
    );
    let signed = client
        .post(format!("{}/first-party/sign", app.base_url()))
        .json(&json!({"url": "https://ads.example.com/creative"}))
        .send()
        .expect("should submit first-party signing JSON");
    assert_eq!(
        signed.status().as_u16(),
        200,
        "should buffer the lazy request before the existing synchronous parser"
    );
    let verified = client
        .post(format!("{}/verify-signature", app.base_url()))
        .json(&json!({"payload": "fixture", "signature": "invalid", "kid": "fixture"}))
        .send()
        .expect("should submit verification JSON");
    assert_eq!(
        verified.status().as_u16(),
        200,
        "missing key is a verification result, not a discarded-body parse failure"
    );
    let oversized = client
        .post(format!("{}/verify-signature", app.base_url()))
        .json(&json!({"payload": "x".repeat(4096), "signature": "invalid", "kid": "fixture"}))
        .send()
        .expect("should reject the bounded API upload");
    assert_eq!(
        oversized.status().as_u16(),
        413,
        "should reject an API body over its buffer limit"
    );
}

#[test]
fn running_snapshot_is_immutable_and_restart_adopts_config_and_secret() {
    let first = origin::Origin::start("snapshot-first");
    let second = origin::Origin::start("snapshot-second");
    let mut fixture = Prepared::new(&first.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let client = client();
    assert!(
        page(&client, &app.base_url()).contains("snapshot-first"),
        "should serve the first prepared origin"
    );
    fixture.data["publisher"]["origin_url"] = json!(second.base_url);
    fixture.secrets.insert(
        "native_admin".to_owned(),
        "replacement-admin-password-32-bytes-example".to_owned(),
    );
    fixture.publish();
    assert!(
        page(&client, &app.base_url()).contains("snapshot-first"),
        "should not reload edited config under a running app"
    );
    let protected = format!("{}/protected", app.base_url());
    assert_eq!(
        client
            .get(&protected)
            .basic_auth("admin", Some(ADMIN_PASSWORD))
            .send()
            .expect("should authorize old snapshot password")
            .status()
            .as_u16(),
        200,
        "should keep authorizing the startup password"
    );
    assert_eq!(
        client
            .get(&protected)
            .basic_auth("admin", fixture.secrets.get("native_admin"))
            .send()
            .expect("should send the replacement password")
            .status()
            .as_u16(),
        401,
        // A running child's environment cannot change, so this half only sets
        // up restart adoption below. Provider acceptance in
        // scripts/test-native-providers.mjs covers running secret immutability.
        "should not know the replacement password before restart"
    );
    drop(app);
    let mut app = fixture.spawn(false);
    app.ready();
    assert!(
        page(&client, &app.base_url()).contains("snapshot-second"),
        "should adopt config on restart"
    );
    let protected = format!("{}/protected", app.base_url());
    assert_eq!(
        client
            .get(&protected)
            .basic_auth("admin", Some(ADMIN_PASSWORD))
            .send()
            .expect("should reject superseded password")
            .status()
            .as_u16(),
        401,
        "should reject the superseded password after restart"
    );
    assert_eq!(
        client
            .get(&protected)
            .basic_auth("admin", fixture.secrets.get("native_admin"))
            .send()
            .expect("should authorize restarted secret")
            .status()
            .as_u16(),
        200,
        "should adopt the replacement password after restart"
    );
}

#[test]
fn managed_ingress_ignores_direct_spoof_and_isolates_two_gateway_clients() {
    let origin = origin::Origin::start("ingress-page");
    let fixture = Prepared::new(&origin.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let visitor = client();
    let response = visitor
        .get(app.base_url())
        .header(
            "forwarded",
            "for=192.0.2.99;host=spoof.example.com;proto=https",
        )
        .header("x-forwarded-host", "spoof.example.com")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-for", "192.0.2.99")
        .send()
        .expect("should send untrusted forwarding assertions");
    let body = successful_body(response);
    assert_rewrite(&body, &app.base_url(), &origin.base_url);
    assert!(
        !body.contains("https://spoof.example.com/asset"),
        "should ignore a direct spoofed public origin"
    );
    drop(app);

    let mut app = fixture.spawn(true);
    app.ready();
    // Managed ingress now trusts the loopback peer that every client here
    // shares. A spoofed assertion sent directly from that trusted peer still
    // sets no public origin, because only the forwarder credential does.
    // Each visitor has its own client, so the two gateways never share a
    // connection pool.
    let alpha_client = client();
    let beta_client = client();
    let direct = alpha_client
        .get(app.base_url())
        .header(
            "forwarded",
            "for=192.0.2.99;host=spoof.example.com;proto=https",
        )
        .send()
        .expect("should send a spoofed assertion from the trusted peer");
    assert_rewrite(&successful_body(direct), &app.base_url(), &origin.base_url);
    // Trusted transport provenance alone does not authorize publisher forwarding.
    for (host, credential) in [
        ("alpha.publisher.example.com", None),
        (
            "alpha.publisher.example.com",
            Some("invalid-forwarder-secret"),
        ),
        ("outside.example.com", Some(FORWARDER_SECRET)),
    ] {
        let gateway = proxy::Proxy::start(&app.base_url(), host, "192.0.2.10", credential);
        assert_rewrite(
            &page(&alpha_client, &gateway.base_url),
            &app.base_url(),
            &origin.base_url,
        );
    }
    let alpha = proxy::Proxy::start(
        &app.base_url(),
        "alpha.publisher.example.com",
        "192.0.2.10",
        Some(FORWARDER_SECRET),
    );
    let beta = proxy::Proxy::start(
        &app.base_url(),
        "beta.publisher.example.com",
        "192.0.2.20",
        Some(FORWARDER_SECRET),
    );
    std::thread::scope(|scope| {
        let alpha_request = scope.spawn(|| page(&alpha_client, &alpha.base_url));
        let beta_request = scope.spawn(|| page(&beta_client, &beta.base_url));
        let alpha_body = alpha_request.join().expect("should complete alpha request");
        let beta_body = beta_request.join().expect("should complete beta request");
        assert_rewrite(
            &alpha_body,
            "https://alpha.publisher.example.com",
            &origin.base_url,
        );
        assert_rewrite(
            &beta_body,
            "https://beta.publisher.example.com",
            &origin.base_url,
        );
        assert!(
            !alpha_body.contains("https://beta.publisher.example.com/asset"),
            "should not leak beta's public origin to alpha"
        );
        assert!(
            !beta_body.contains("https://alpha.publisher.example.com/asset"),
            "should not leak alpha's public origin to beta"
        );
    });
    assert_rewrite(
        &page(&alpha_client, &alpha.base_url),
        "https://alpha.publisher.example.com",
        &origin.base_url,
    );
    assert!(
        origin
            .received
            .lock()
            .expect("should inspect origin requests")
            .iter()
            .all(|request| !request.leaked_forwarding),
        "should strip forwarding fields and credentials before contacting the publisher"
    );
}

#[test]
fn trace_page_reports_the_checked_forwarded_client() {
    let mut fixture = Prepared::new("http://127.0.0.1:9");
    fixture.data["integrations"]["gpt_diagnostics"] =
        json!({ "enabled": true, "trace_page_enabled": true });
    fixture.publish();
    let mut app = fixture.spawn(true);
    app.ready();
    // Managed ingress trusts the loopback gateway, so the checked client is
    // the address it forwards, as every other handler sees it.
    let response = client()
        .get(format!("{}/_ts/trace", app.base_url()))
        .header("forwarded", "for=198.51.100.24;proto=http")
        .send()
        .expect("should request the trace page through the trusted gateway");
    let body = successful_body(response);
    assert!(
        body.contains("198.51.100.0/24"),
        "should show the forwarded client masked: {body}"
    );
    assert!(
        !body.contains("127.0.0.0/24"),
        "should not show the gateway peer as the client: {body}"
    );
}

#[cfg(unix)]
#[test]
fn production_sigterm_drains_the_admitted_publisher_response() {
    let origin = origin::Origin::start("drain");
    let fixture = Prepared::new(&origin.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let url = format!("{}/drain", app.base_url());
    let request = std::thread::spawn(move || {
        successful_body(
            client()
                .get(url)
                .send()
                .expect("should finish the admitted publisher request"),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !origin
        .received
        .lock()
        .expect("should inspect origin admission")
        .iter()
        .any(|request| request.path == "/drain")
    {
        assert!(
            Instant::now() < deadline,
            "should reach the controlled origin before termination"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let signal = Command::new("kill")
        .args(["-TERM", &app.child.id().to_string()])
        .status()
        .expect("should signal only the owned production child");
    assert!(
        signal.success(),
        "should deliver SIGTERM to the production runner"
    );
    while !app.log().contains("phase=draining") {
        assert!(
            Instant::now() < deadline,
            "should enter framework draining: {}",
            app.log()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.child
            .try_wait()
            .expect("should poll the draining child")
            .is_none(),
        "should not exit while the admitted origin response is held"
    );
    let late_client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(100))
        .build()
        .expect("should bound the late admission probe");
    if let Ok(response) = late_client.get(format!("{}/health", app.base_url())).send() {
        assert_eq!(
            response.status().as_u16(),
            503,
            "should reject new application admission during drain"
        );
    }
    origin.drain_release.notify_one();
    assert_eq!(
        request.join().expect("should join the admitted request"),
        "drained",
        "should retain response ownership through framework drain"
    );
    loop {
        if let Some(status) = app
            .child
            .try_wait()
            .expect("should observe graceful completion")
        {
            assert!(
                status.success(),
                "should finish graceful shutdown without a forced exit: {}",
                app.log()
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "should finish within the configured grace: {}",
            app.log()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.log().contains("phase=stopped"),
        "should report framework shutdown completion"
    );
}

fn truncate_inbound_post(app: &Running) {
    let mut socket = TcpStream::connect_timeout(&app.address, Duration::from_secs(1))
        .expect("should connect partial POST");
    socket
        .set_write_timeout(Some(Duration::from_secs(1)))
        .expect("should bound partial write");
    write!(socket,
        "POST /action HTTP/1.1\r\nHost: {}\r\nNext-Action: native-action\r\nContent-Type: text/plain\r\nContent-Length: 128\r\n\r\n[",
        app.address,
    ).expect("should write deliberately incomplete POST");
    // Closing without the declared bytes reproduces an aborted upload.
    drop(socket);
}

#[test]
fn truncated_post_then_action_and_api_keep_using_the_same_live_origin() {
    let origin = origin::Origin::start("transport-sequence");
    let fixture = Prepared::new(&origin.base_url);
    let mut app = fixture.spawn(false);
    app.ready();
    let client = client();
    truncate_inbound_post(&app);
    let broken = client
        .post(format!("{}/truncate-response", app.base_url()))
        .body("[]")
        .send();
    match broken {
        Err(_) => {}
        Ok(response) if response.status().is_server_error() => {}
        Ok(response) => assert!(
            response.bytes().is_err(),
            "should expose truncated origin response"
        ),
    }
    for _ in 0..3 {
        let response = client
            .post(format!("{}/action", app.base_url()))
            .header("next-action", "native-action")
            .header("content-type", "text/plain;charset=UTF-8")
            .body("[\"synthetic-action\"]")
            .send()
            .expect("should forward action after truncated POST");
        assert_eq!(
            successful_body(response),
            "0:{\"accepted\":true}\n",
            "should return the origin's action result"
        );
        let body = successful_body(
            client
                .get(format!("{}/api/data", app.base_url()))
                .send()
                .expect("should forward API after action"),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("should retain API JSON"),
            json!({"native": "transport-sequence"}),
            "should return the origin's API body after the action"
        );
    }
    let received = origin
        .received
        .lock()
        .expect("should read origin observations");
    assert_eq!(
        received
            .iter()
            .filter(|request| request.path == "/action"
                && request.body == b"[\"synthetic-action\"]"
                && request.next_action.as_deref() == Some("native-action"))
            .count(),
        3,
        "should deliver three complete action bodies despite preceding truncated POST"
    );
    // The truncated upload must not reach the origin as a complete body either.
    assert_eq!(
        received
            .iter()
            .filter(|request| request.path == "/action")
            .count(),
        3,
        "should never deliver the aborted upload as a complete action"
    );
    drop(received);
    app.stop_and_assert_no_secret_logs();
}

/// The ordinary origin above checks wire contracts, not a real Next.js runtime.
/// Run this separately against the real server-action fixture described in
/// tests/fixtures/native/README.md. Missing external setup is never a pass.
#[test]
#[ignore = "requires the local real Next.js fixture and NATIVE_NEXTJS_ORIGIN"]
fn real_nextjs_action_and_api_after_truncated_post() {
    let origin = std::env::var("NATIVE_NEXTJS_ORIGIN")
        .expect("should explicitly supply local real Next.js origin");
    let url = reqwest::Url::parse(&origin).expect("should parse local Next.js URL");
    assert_eq!(
        url.scheme(),
        "http",
        "should use account-free local HTTP fixture"
    );
    assert!(
        matches!(url.host_str(), Some("127.0.0.1" | "localhost")),
        "should never contact external origin"
    );
    let fixture = Prepared::new(&origin);
    let mut app = fixture.spawn(false);
    app.ready();
    let client = client();
    // The fixture instructions prewarm Next's compiler before this test.
    let body = page(&client, &app.base_url());
    let marker = "$ACTION_ID_";
    let start = body
        .find(marker)
        .expect("should find actual compiled server-action form")
        + marker.len();
    let end = body[start..]
        .find('"')
        .expect("should terminate compiled action identifier");
    let action = &body[start..start + end];
    assert!(
        !action.is_empty(),
        "should extract nonempty real server-action ID"
    );
    truncate_inbound_post(&app);
    let boundary = "native-acceptance-boundary";
    let form = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"$ACTION_ID_{action}\"\r\n\r\n\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\nnative-acceptance\r\n--{boundary}--\r\n"
    );
    let response = client
        .post(app.base_url())
        .header("origin", "http://publisher.example.com")
        .header("host", "publisher.example.com")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(form)
        .send()
        .expect("should invoke real Next.js server action after truncated upload");
    assert_eq!(
        response.status().as_u16(),
        303,
        "should execute real action redirect, not accept unknown-ID 404"
    );
    assert!(
        response
            .headers()
            .get("location")
            .expect("should redirect from action")
            .to_str()
            .expect("should read action redirect")
            .contains("action=accepted"),
        "should redirect to the accepted action page"
    );
    let body = successful_body(
        client
            .get(format!("{}/api/data", app.base_url()))
            .send()
            .expect("should reach real Next.js API after real action"),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("should parse real API response"),
        json!({"native": "real-nextjs-api"}),
        "should return the real Next.js API body"
    );
}

#[cfg(feature = "geo-cloudfront")]
#[test]
fn prepared_provider_opt_out_filters_cookie_and_body_on_repeated_visits() {
    let origin = origin::Origin::start("provider-opt-out");
    let mut prepared = Prepared::new(&origin.base_url);
    prepared.data["ec"]["storage"] = json!({"provider":"records","store":"trusted_server_kv"});
    prepared.data["ec"]["partners"] =
        json!([{"name":"SharedID fixture","source_domain":"pubcid.org","bidstream_enabled":true}]);
    prepared.data["ec"]["identity_providers"] = json!([{"id":"sharedid","kind":"sharedid"}]);
    prepared.data["auction"] = json!({"enabled":true,"providers":{"fixture":{"protocol":"openrtb-2.6","profile":"standard","endpoint":format!("{}/bid", origin.base_url),"routing":"all_eligible"}}});
    prepared.publish();
    let mut running = prepared.spawn_with_geo_options(true, None, true);
    running.ready();
    let client = client();
    let ingress = |request: reqwest::blocking::RequestBuilder| {
        request
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
    };
    let navigate = |cookies: &str| {
        ingress(client.get(format!("{}/article", running.base_url())))
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .header("cookie", cookies)
            .send()
            .expect("should navigate through prepared production startup")
    };
    let issued = navigate("_pubcid=11111111-1111-4111-8111-111111111111");
    assert_eq!(issued.status().as_u16(), 200, "should reach publisher");
    let ec = ec_response_cookie(&issued)
        .expect("should issue EC using prepared persistent records and protected country");
    let auction = |cookie: &str, body_eids: Option<Value>| {
        let before = origin
            .received
            .lock()
            .expect("should lock captures")
            .iter()
            .filter(|received| received.path == "/bid")
            .count();
        let mut body = json!({"adUnits":[{"code":"fixture-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]});
        if let Some(eids) = body_eids {
            body["eids"] = eids;
        }
        let response = ingress(client.post(format!("{}/auction", running.base_url())))
            .header("referer", "https://publisher.example.com/article")
            .header("sec-fetch-site", "same-origin")
            .header("cookie", cookie)
            .json(&body)
            .send()
            .expect("should dispatch real auction");
        assert_eq!(
            response.status().as_u16(),
            200,
            "should return auction response"
        );
        let received = origin.received.lock().expect("should lock captures");
        let bids: Vec<_> = received
            .iter()
            .filter(|received| received.path == "/bid")
            .collect();
        assert_eq!(
            bids.len(),
            before + 1,
            "should capture one actual bidder request"
        );
        let payload: Value = serde_json::from_slice(&bids.last().expect("should capture bid").body)
            .expect("should decode bidder request");
        payload["user"]["eids"].clone()
    };
    let cookie = format!("ts-ec={ec}");
    assert!(
        auction(&cookie, None)
            .as_array()
            .expect("should deliver provider EID")
            .iter()
            .any(|eid| eid["source"] == "pubcid.org"),
        "should prove positive provider delivery"
    );
    let opted_out = format!("{cookie}; _pubcid_optout=1");
    assert_eq!(
        navigate(&opted_out).status().as_u16(),
        200,
        "should apply provider cookie opt-out"
    );
    let forged = json!([{ "source":"pubcid.org","uids":[{"id":"forged-client-copy","atype":1}] },{ "source":"other.example.com","uids":[{"id":"unrelated-client","atype":1}] }]);
    for _ in 0..2 {
        assert_eq!(
            navigate(&opted_out).status().as_u16(),
            200,
            "should keep repeated visits working"
        );
        for from_cookie in [false, true] {
            let cookies = if from_cookie {
                format!(
                    "{opted_out}; ts-eids={}",
                    base64::engine::general_purpose::STANDARD
                        .encode(serde_json::to_vec(&forged).expect("should encode EIDs"))
                )
            } else {
                opted_out.clone()
            };
            let delivered = auction(&cookies, (!from_cookie).then(|| forged.clone()));
            let sources: Vec<_> = delivered
                .as_array()
                .expect("should retain unrelated EID")
                .iter()
                .filter_map(|eid| eid["source"].as_str())
                .collect();
            assert_eq!(
                sources,
                vec!["other.example.com"],
                "should suppress owned browser and client EIDs on every visit"
            );
        }
    }
    assert_eq!(
        navigate(&format!(
            "{cookie}; _pubcid=22222222-2222-4222-8222-222222222222"
        ))
        .status()
        .as_u16(),
        200,
        "should opt back in through provider cookie"
    );
    let restored = auction(&cookie, None);
    assert!(
        restored
            .as_array()
            .expect("should restore provider delivery")
            .iter()
            .any(|eid| eid["source"] == "pubcid.org"
                && eid["uids"][0]["id"] == "22222222-2222-4222-8222-222222222222"),
        "should restore provider EID after opt-back-in"
    );
}

#[cfg(feature = "geo-cloudfront")]
#[test]
fn native_ja4_contradiction_refuses_creation() {
    // Arrange: the real binary trusts JA4 from a loopback proxy header through
    // EdgeZero's ingress settings, with protected Geo and a record store.
    const JA4_HEADER: &str = "x-ja4-fixture";
    let origin = origin::Origin::start("ja4-contradiction");
    let mut prepared = Prepared::new(&origin.base_url);
    prepared.data["ec"]["storage"] = json!({"provider":"records","store":"trusted_server_kv"});
    prepared.ja4_proxy_header = Some(JA4_HEADER);
    prepared.publish();
    let mut running = prepared.spawn_with_geo_options(true, None, true);
    running.ready();
    let client = client();
    let navigate = |ja4: &str| {
        client
            .get(format!("{}/article", running.base_url()))
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header("user-agent", CHROME_USER_AGENT)
            .header(JA4_HEADER, ja4)
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .send()
            .expect("should navigate through managed native ingress")
    };

    // Act: a Chrome User-Agent over Python's TLS stack, then over Chromium's.
    let contradicted = navigate(PYTHON_JA4);
    let consistent = navigate(CHROMIUM_JA4);

    // Assert
    assert_eq!(
        contradicted.status().as_u16(),
        200,
        "should still serve the publisher page"
    );
    assert_eq!(
        ec_response_cookie(&contradicted),
        None,
        "should create no EC when the trusted JA4 contradicts the User-Agent"
    );
    assert!(
        ec_response_cookie(&consistent).is_some_and(|ec| !ec.is_empty()),
        "should create an EC when the trusted JA4 matches the User-Agent"
    );
    running.stop_and_assert_no_secret_logs();
}

#[cfg(feature = "geo-cloudfront")]
fn prepared_managed_sharedid(origin: &str) -> Prepared {
    let mut prepared = Prepared::new(origin);
    prepared.data["ec"]["storage"] = json!({"provider":"records","store":"trusted_server_kv"});
    prepared.data["ec"]["partners"] =
        json!([{"name":"SharedID fixture","source_domain":"pubcid.org","bidstream_enabled":true}]);
    prepared.data["ec"]["identity_providers"] =
        json!([{"id":"sharedid","kind":"sharedid","settings":{"generate":false}}]);
    prepared.data["proxy"]["allowed_domains"]
        .as_array_mut()
        .expect("should retain typed proxy allowlist")
        .push(json!("assets.example"));
    prepared.data["integrations"]["prebid"] = json!({"enabled":true,
        "external_bundle_url":"https://assets.example/prebid/trusted-prebid.js",
        "external_bundle_sha256": "a".repeat(64),
        "external_bundle_sri": format!("sha384-{}", "A".repeat(64)),
        "managed_user_ids":[{"name":"sharedId","storage":{"type":"cookie","name":"_pubcid"}}]
    });
    prepared.publish();
    prepared
}

#[cfg(feature = "geo-cloudfront")]
#[test]
fn prepared_prebid_optout_withholds_all_partner_identity() {
    let origin = origin::Origin::start("prebid-optout");
    let mut prepared = prepared_managed_sharedid(&origin.base_url);
    prepared.data["ec"]["partners"] = json!([
        {"name":"SharedID fixture","source_domain":"pubcid.org","bidstream_enabled":true,"mirror_enabled":true},
        {"name":"Other fixture","source_domain":"other.example.com","bidstream_enabled":true}
    ]);
    prepared.data["ec"]["identity_providers"][0]["settings"]["generate"] = json!(true);
    prepared.data["auction"] = json!({"enabled":true,"providers":{"fixture":{
        "protocol":"openrtb-2.6","profile":"standard",
        "endpoint":format!("{}/bid", origin.base_url),"routing":"all_eligible"
    }}});
    prepared.publish();
    let mut running = prepared.spawn_with_geo_options(true, None, true);
    running.ready();
    let client = client();
    let consent = trusted_server_core::test_support::identity_conformance::tcf_consent_cookie(true);
    let tc_string = consent
        .strip_prefix("euconsent-v2=")
        .expect("should extract TCF signal");
    let ingress = |request: reqwest::blocking::RequestBuilder, cookies: &str| {
        request
            .header("host", "publisher.example.com")
            .header(FORWARDER_AUTH_HEADER, FORWARDER_SECRET)
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "DE")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
            .header("cookie", format!("{consent}; {cookies}"))
    };
    let navigate = |cookies: &str| {
        let response = ingress(
            client.get(format!("{}/article", running.base_url())),
            cookies,
        )
        .header("accept", "text/html")
        .header("sec-fetch-dest", "document")
        .send()
        .expect("should navigate through actual Axum app");
        assert_eq!(response.status().as_u16(), 200, "should reach publisher");
        response
    };
    let cookie_headers = |response: &Response| -> Vec<String> {
        response
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|value| {
                value
                    .to_str()
                    .expect("should read cookie header")
                    .to_owned()
            })
            .collect()
    };
    let issued = navigate("");
    let ec = ec_response_cookie(&issued).expect("should issue a persisted EC");
    let issued_headers = cookie_headers(&issued);
    let sharedid = issued_headers
        .iter()
        .find(|value| value.starts_with("_pubcid="))
        .expect("should generate SharedID without opt-out")
        .split(';')
        .next()
        .expect("should retain SharedID pair")
        .to_owned();
    // The navigation defers the consent companion until the page reports its
    // settled TCF state to the EC route.
    let reported = ingress(
        client.get(format!("{}/_ts/api/v1/ec", running.base_url())),
        &format!("ts-ec={ec}; {sharedid}"),
    )
    .header("x-ts-prebid-tcf", format!("1:{tc_string}"))
    .send()
    .expect("should report TCF through actual EC route");
    assert_eq!(
        reported.status().as_u16(),
        204,
        "should accept the settled TCF observation"
    );
    let companion = cookie_headers(&reported)
        .iter()
        .find(|value| value.starts_with("_pubcid_cst="))
        .expect("should set consent companion after the TCF report")
        .split(';')
        .next()
        .expect("should retain companion pair")
        .to_owned();
    let mirror = issued_headers
        .iter()
        .find(|value| value.starts_with("__Host-ts-eids-mirror="))
        .expect("should set provider mirror")
        .split(';')
        .next()
        .expect("should retain mirror pair")
        .to_owned();
    let cookies = format!("ts-ec={ec}; {sharedid}; {companion}; {mirror}");
    let ec_post = |cookies: &str| {
        let response = ingress(
            client.post(format!("{}/_ts/api/v1/ec", running.base_url())),
            cookies,
        )
        .header("origin", "https://publisher.example.com")
        .json(&json!({"tcString":tc_string}))
        .send()
        .expect("should post consent through actual EC route");
        assert_eq!(
            response.status().as_u16(),
            200,
            "should accept same-origin EC POST"
        );
        let headers = cookie_headers(&response);
        (
            headers,
            response.json::<Value>().expect("should decode EC JSON"),
        )
    };
    let auction = |cookies: &str, from_cookie: bool| {
        let eids = json!([
            {"source":"pubcid.org","uids":[{"id":"11111111-1111-4111-8111-111111111111","atype":1}]},
            {"source":"other.example.com","uids":[{"id":"example-partner-id","atype":1}]},
            {"source":"unregistered.example.com","uids":[{"id":"example-client-id","atype":1}]}
        ]);
        let before = origin
            .received
            .lock()
            .expect("should lock captures")
            .iter()
            .filter(|received| received.path == "/bid")
            .count();
        let mut body = json!({"adUnits":[{"code":"fixture-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]});
        let cookies = if from_cookie {
            format!(
                "{cookies}; ts-eids={}",
                base64::engine::general_purpose::STANDARD.encode(eids.to_string())
            )
        } else {
            body["eids"] = eids;
            cookies.to_owned()
        };
        let response = ingress(
            client.post(format!("{}/auction", running.base_url())),
            &cookies,
        )
        .header("referer", "https://publisher.example.com/article")
        .header("sec-fetch-site", "same-origin")
        .json(&body)
        .send()
        .expect("should dispatch actual auction");
        assert_eq!(response.status().as_u16(), 200, "should answer auction");
        let received = origin.received.lock().expect("should lock bidder captures");
        let bids: Vec<_> = received
            .iter()
            .filter(|received| received.path == "/bid")
            .collect();
        assert_eq!(
            bids.len(),
            before + 1,
            "should reach actual bidder despite opt-out"
        );
        serde_json::from_slice::<Value>(&bids.last().expect("should capture bid").body)
            .expect("should decode actual bidder body")
    };
    let get_control = ingress(
        client.get(format!("{}/_ts/api/v1/ec", running.base_url())),
        &cookies,
    )
    .send()
    .expect("should get EC without opt-out");
    assert_eq!(
        get_control.status().as_u16(),
        204,
        "should preserve ordinary EC GET"
    );
    assert!(
        cookie_headers(&get_control).is_empty(),
        "should leave unchanged cookies alone on EC GET"
    );
    let (_, positive_ec) = ec_post(&cookies);
    assert!(
        !positive_ec["eids"]
            .as_array()
            .expect("should return mirror EIDs")
            .is_empty(),
        "should prove positive EC mirror delivery"
    );
    let positive_bid = auction(&cookies, false);
    for source in [
        "pubcid.org",
        "other.example.com",
        "unregistered.example.com",
    ] {
        assert!(
            positive_bid["user"]["eids"]
                .as_array()
                .expect("should deliver EIDs")
                .iter()
                .any(|eid| eid["source"] == source),
            "should deliver {source} without opt-out"
        );
    }
    let mut evidence = vec![
        json!({"marker":null,"set_cookie":issued_headers,"ec":positive_ec,"bidder_request":positive_bid}),
    ];
    for value in ["1", "yes", "0", ""] {
        let opted_out = format!("{cookies}; _pbjs_id_optout={value}");
        for get_cookies in [
            &opted_out,
            &format!("{sharedid}; {companion}; {mirror}; _pbjs_id_optout={value}"),
        ] {
            let response = ingress(
                client.get(format!("{}/_ts/api/v1/ec", running.base_url())),
                get_cookies,
            )
            .send()
            .expect("should get EC through actual app");
            assert_eq!(
                response.status().as_u16(),
                204,
                "should answer read-only EC GET"
            );
            let headers = cookie_headers(&response);
            for name in ["_pubcid", "_pubcid_cst", "__Host-ts-eids-mirror"] {
                assert!(
                    headers
                        .iter()
                        .any(|cookie| cookie.starts_with(&format!("{name}=;"))
                            && cookie.contains("Max-Age=0")),
                    "should expire {name} on EC GET even without EC: {headers:?}"
                );
            }
        }
        let headers = cookie_headers(&navigate(&opted_out));
        for name in ["_pubcid", "_pubcid_cst", "__Host-ts-eids-mirror"] {
            assert!(
                headers
                    .iter()
                    .any(|cookie| cookie.starts_with(&format!("{name}=;"))
                        && cookie.contains("Max-Age=0")),
                "should expire {name} for marker value {value}: {headers:?}"
            );
            assert!(
                !headers
                    .iter()
                    .any(|cookie| cookie.starts_with(&format!("{name}="))
                        && !cookie.contains("Max-Age=0")),
                "should not issue {name} while opted out"
            );
        }
        let (ec_headers, answer) = ec_post(&opted_out);
        assert_eq!(
            answer["eids"],
            json!([]),
            "should withhold the entire mirror"
        );
        // This base does not yet emit sharedId; positive response-field
        // qualification belongs to the higher EC-route branch.
        assert!(
            answer.get("sharedId").is_none(),
            "should omit SharedID response field"
        );
        for from_cookie in [false, true] {
            let bid = auction(&opted_out, from_cookie);
            assert!(
                bid["user"].get("eids").is_none(),
                "should omit all partner and client EIDs: {bid}"
            );
            evidence.push(
                json!({"marker":value,"from_cookie":from_cookie,"set_cookie":headers,
                "ec_set_cookie":ec_headers,"ec":answer,"bidder_request":bid}),
            );
        }
        let fresh = cookie_headers(&navigate(&format!("_pbjs_id_optout={value}")));
        assert!(
            !fresh.iter().any(
                |cookie| ["_pubcid=", "_pubcid_cst=", "__Host-ts-eids-mirror="]
                    .iter()
                    .any(|name| cookie.starts_with(name))
                    && !cookie.contains("Max-Age=0")
            ),
            "should create no partner cookie for a fresh opted-out reader: {fresh:?}"
        );
    }
    // Optional local receipts contain only this fixture's fictional inputs.
    if let Some(path) = std::env::var_os("TS_OPTOUT_EVIDENCE") {
        fs::write(
            path,
            serde_json::to_vec_pretty(&evidence).expect("should serialize evidence"),
        )
        .expect("should retain requested local evidence");
    }
    running.stop_and_assert_no_secret_logs();
}

#[cfg(feature = "geo-cloudfront")]
#[test]
fn prepared_seeded_sharedid_memory_expires_old_cookie_and_allows_new_opt_back_in() {
    let origin = origin::Origin::start("sharedid-memory-preservation");
    let prepared = prepared_managed_sharedid(&origin.base_url);
    let client = client();
    let navigate = |server: &Running, cookies: &str| {
        client
            .get(format!("{}/article", server.base_url()))
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .header("cookie", cookies)
            .send()
            .expect("should navigate through prepared protected ingress")
    };
    let old = "11111111-1111-4111-8111-111111111111";
    let renewed = "22222222-2222-4222-8222-222222222222";
    let mut first = prepared.spawn_with_geo_options(true, None, true);
    first.ready();
    let issued = navigate(&first, &format!("_pubcid={old}"));
    assert_eq!(
        issued.status().as_u16(),
        200,
        "should issue through normal provider-cookie collection"
    );
    let ec = ec_response_cookie(&issued).expect("should issue a persisted EC");
    first.stop_and_assert_no_secret_logs();
    assert!(
        first
            .child
            .try_wait()
            .expect("should inspect stopped child")
            .is_some(),
        "should close the database before fixture administration"
    );
    drop(first);
    let deadline = prepared.edit_sharedid_record(&ec, |row| {
        let owner = ProviderId::new("sharedid");
        row.remember_opt_out(
            &owner,
            UnixSeconds::new(trusted_server_core::ec::current_timestamp()),
            &[opt_out_uid_hash(old)],
        );
        row.ids.remove("pubcid.org");
        *row.opt_outs
            .get(&owner)
            .expect("should retain seeded memory deadline")
    });
    let mut running = prepared.spawn_with_geo_options(true, None, true);
    running.ready();
    let ec_get = |cookies: &str| {
        client
            .get(format!("{}/_ts/api/v1/ec", running.base_url()))
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
            .header("cookie", cookies)
            .send()
            .expect("should exercise actual EC GET writeback caller")
    };

    let repeated = navigate(
        &running,
        &format!("ts-ec={ec}; _pubcid={old}; _pubcid_cst=old; unrelated=keep"),
    );
    assert_eq!(
        repeated.status().as_u16(),
        200,
        "should retain repeated navigation"
    );
    let expired: Vec<_> = repeated
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|cookie| cookie.contains("Max-Age=0"))
        .collect();
    assert!(
        expired.iter().any(|cookie| cookie.starts_with("_pubcid=;")),
        "should expire the repeated opted-out managed UID"
    );
    assert!(
        expired
            .iter()
            .any(|cookie| cookie.starts_with("_pubcid_cst=;")),
        "should expire its carried companion"
    );
    assert!(
        expired
            .iter()
            .all(|cookie| !cookie.starts_with("unrelated=")),
        "should leave unrelated cookies alone"
    );
    let inspect = || {
        let response = client
            .get(format!("{}/_ts/admin/ec/{ec}", running.base_url()))
            .header("host", "publisher.example.com")
            .basic_auth("admin", Some(ADMIN_PASSWORD))
            .send()
            .expect("should inspect actual persisted memory");
        serde_json::from_str::<Value>(&successful_body(response))
            .expect("should decode raw admin record")
    };
    let remembered = inspect();
    assert_eq!(
        remembered["entry"]["opt_outs"]["sharedid"].as_u64(),
        Some(deadline),
        "should not restart or clear memory for a repeated old cookie"
    );

    let denied_get = ec_get(&format!("ts-ec={ec}; _pubcid={old}; _pubcid_cst=old"));
    assert_eq!(
        denied_get.status().as_u16(),
        204,
        "should retain the EC GET contract"
    );
    for name in ["_pubcid", "_pubcid_cst"] {
        assert!(denied_get.headers().get_all("set-cookie").iter().filter_map(|value| value.to_str().ok())
            .any(|value| value.starts_with(&format!("{name}=;")) && value.contains("Max-Age=0")),
            "should expire carried {name} through actual EC GET");
    }

    let opted_in = navigate(&running, &format!("ts-ec={ec}; _pubcid={renewed}"));
    assert_eq!(
        opted_in.status().as_u16(),
        200,
        "should accept a genuinely new provider cookie"
    );
    assert!(
        !opted_in
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|cookie| cookie.starts_with("_pubcid") && cookie.contains("Max-Age=0")),
        "should preserve the renewed managed cookie on opt-back-in"
    );
    let restored = inspect();
    assert!(
        restored["entry"].is_object(),
        "should retain the actual committed record"
    );
    assert!(
        restored["entry"]["opt_outs"].get("sharedid").is_none(),
        "should clear provider memory at navigation commit"
    );
    assert!(
        restored["entry"]["opt_out_uids"].get("sharedid").is_none(),
        "should clear the old UID hashes with memory"
    );
    assert_eq!(
        restored["entry"]["ids"]["pubcid.org"]["uid"].as_str(),
        Some(renewed),
        "should commit the renewed provider-written UID"
    );
    let restored_get = ec_get(&format!("ts-ec={ec}"));
    assert_eq!(
        restored_get.status().as_u16(),
        204,
        "should retain EC GET after opt-back-in"
    );
    assert!(
        restored_get
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.starts_with(&format!("_pubcid={renewed};"))
                && !value.contains("Max-Age=0")),
        "should preserve lazy timed positive writeback through the actual EC GET caller"
    );
    running.stop_and_assert_no_secret_logs();
}

#[cfg(feature = "geo-cloudfront")]
#[test]
fn prepared_legacy_sharedid_is_replaced_by_valid_cookie_without_generation() {
    let origin = origin::Origin::start("legacy-sharedid-replacement");
    let prepared = prepared_managed_sharedid(&origin.base_url);
    let client = client();
    let navigate = |server: &Running, cookies: &str| {
        client
            .get(format!("{}/article", server.base_url()))
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .header("cookie", cookies)
            .send()
            .expect("should navigate through protected ingress")
    };
    let old = "11111111-1111-4111-8111-111111111111";
    let renewed = "22222222-2222-4222-8222-222222222222";
    let mut first = prepared.spawn_with_geo_options(true, None, true);
    first.ready();
    let issued = navigate(&first, &format!("_pubcid={old}"));
    let ec = ec_response_cookie(&issued).expect("should issue persisted EC");
    first.stop_and_assert_no_secret_logs();
    drop(first);
    prepared.edit_sharedid_record(&ec, |row| {
        row.ids
            .insert("pubcid.org".to_owned(), KvPartnerId::single(old));
        row.opt_outs.clear();
        row.opt_out_uids.clear();
    });
    let mut running = prepared.spawn_with_geo_options(true, None, true);
    running.ready();

    let response = navigate(&running, &format!("ts-ec={ec}; _pubcid={renewed}"));

    assert_eq!(
        response.status().as_u16(),
        200,
        "should retain navigation with generation disabled"
    );
    let inspected = client
        .get(format!("{}/_ts/admin/ec/{ec}", running.base_url()))
        .header("host", "publisher.example.com")
        .basic_auth("admin", Some(ADMIN_PASSWORD))
        .send()
        .expect("should inspect actual committed replacement");
    let inspected: Value =
        serde_json::from_str(&successful_body(inspected)).expect("should decode actual record");
    let stored = &inspected["entry"]["ids"]["pubcid.org"];
    assert_eq!(
        stored["uid"].as_str(),
        Some(renewed),
        "should replace immediately expired legacy storage from the valid cookie"
    );
    assert!(
        stored["eids"]
            .as_array()
            .is_some_and(|eids| !eids.is_empty()),
        "should commit provider-written full-fidelity storage"
    );
}

/// Qualifies the real HTTPS response, production provider decode and persisted memory.
///
/// Linux's production platform verifier supports process-local `SSL_CERT_FILE`.
/// macOS uses the system verifier, so this portable fixture is compiled there
/// but must not be reported as a successful native provider qualification.
#[cfg(feature = "geo-cloudfront")]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "requires Linux process-local TLS trust"
)]
fn prepared_https_provider_opt_out_is_remembered_before_cookie_free_auction() {
    assert_https_provider_opt_out_memory(true);
}

/// Refuses an untrusted provider certificate before any HTTP request, records
/// no opt-out from that failure and keeps the carried EID for the bidder.
///
/// The child trusts nothing extra here, so this half needs no process-local
/// trust and runs on every host.
#[cfg(feature = "geo-cloudfront")]
#[test]
fn prepared_https_provider_untrusted_tls_leaves_no_opt_out_memory() {
    assert_https_provider_opt_out_memory(false);
}

#[cfg(feature = "geo-cloudfront")]
fn assert_https_provider_opt_out_memory(trusted: bool) {
    let provider = https_provider::HttpsProvider::start();
    let origin = origin::Origin::start("https-provider-memory");
    let mut prepared = Prepared::new(&origin.base_url);
    prepared.data["ec"]["storage"] = json!({"provider":"records","store":"trusted_server_kv"});
    prepared.data["ec"]["partners"] = json!([{"name":"HTTPS fixture","source_domain":"ids.example.com","bidstream_enabled":true,"mirror_enabled":true}]);
    prepared.data["ec"]["identity_providers"] = json!([{
        "id":"id5","kind":"id5","collect":"after_response",
        "endpoint":provider.endpoint,"allowed_domains":["127.0.0.1"],
        "sources":["ids.example.com"],"settings":{"partner_id":123}
    }]);
    prepared.data["auction"] = json!({"enabled":true,"providers":{"fixture":{"protocol":"openrtb-2.6","profile":"standard","endpoint":format!("{}/bid", origin.base_url),"routing":"all_eligible"}}});
    prepared.publish();
    let ca = provider.ca_file();
    let mut running = prepared.spawn_with_ca(true, None, true, trusted.then_some(ca.as_path()));
    running.ready();
    let client = client();
    let ingress = |request: reqwest::blocking::RequestBuilder| {
        request
            .header("host", "publisher.example.com")
            .header(
                "forwarded",
                "for=198.51.100.24;proto=https;host=publisher.example.com",
            )
            .header("cloudfront-viewer-country", "AU")
            .header("x-origin-synthetic-fixture", "synthetic-fixture-only")
            .header(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36",
            )
    };
    let navigate = |cookies: &str| {
        ingress(client.get(format!("{}/article", running.base_url())))
            .header("accept", "text/html")
            .header("sec-fetch-dest", "document")
            .header("cookie", cookies)
            .send()
            .expect("should navigate through actual protected production ingress")
    };
    let issued = navigate("");
    assert_eq!(
        issued.status().as_u16(),
        200,
        "should reach eligible publisher document"
    );
    let ec = ec_response_cookie(&issued).expect("should mint through supported protected ingress");
    assert!(
        provider.receipts("requests.jsonl").is_empty(),
        "should not collect after-response providers on the minting navigation"
    );
    assert_eq!(
        navigate(&format!("ts-ec={ec}")).status().as_u16(),
        200,
        "should collect after-response provider on the returning navigation"
    );
    let inspect = || {
        let response = client
            .get(format!("{}/_ts/admin/ec/{ec}", running.base_url()))
            .header("host", "publisher.example.com")
            .basic_auth("admin", Some(ADMIN_PASSWORD))
            .send()
            .expect("should inspect actual provider-produced record");
        serde_json::from_str::<Value>(&successful_body(response))
            .expect("should decode authenticated persisted record")
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    let record = loop {
        let record = inspect();
        let observed = if trusted {
            record["entry"]["opt_outs"]["id5"].as_u64().is_some()
                && !provider.receipts("responses.jsonl").is_empty()
        } else {
            !provider.receipts("handshakes.jsonl").is_empty()
        };
        if observed {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "should observe actual HTTPS provider result before deadline: {}",
            running.log()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    if trusted {
        assert_eq!(
            provider.receipts("requests.jsonl")[0]["path"],
            "/gs/v2/123.json",
            "should reach the real ID5 request path"
        );
        assert_eq!(
            provider.receipts("responses.jsonl")[0],
            json!({"status":200,"body":{"universal_uid":"0"}}),
            "should witness provider OptedOut response independently"
        );
        assert!(
            record["entry"]["opt_outs"]["id5"]
                .as_u64()
                .is_some_and(|until| until > trusted_server_core::ec::current_timestamp()),
            "should persist a live owner opt-out from the actual HTTPS reply"
        );
    } else {
        assert!(
            provider.receipts("requests.jsonl").is_empty(),
            "should reject untrusted TLS before HTTP dispatch"
        );
        assert!(
            record["entry"]["opt_outs"].get("id5").is_none(),
            "should not manufacture opt-out memory from TLS failure"
        );
    }
    let offered = json!([
        {"source":"ids.example.com","uids":[{"id":"carried-owned-uid","atype":1}]},
        {"source":"other.example.com","uids":[{"id":"unrelated-client-uid","atype":1}]}
    ]);
    let mut mirror_eids = offered.clone();
    for eid in mirror_eids.as_array_mut().expect("should hold mirror EIDs") {
        for uid in eid["uids"].as_array_mut().expect("should hold mirror UIDs") {
            uid["exp"] = json!(trusted_server_core::ec::current_timestamp() + 24 * 60 * 60);
        }
    }
    let mirror = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({"v":1,"eids":mirror_eids}))
            .expect("should encode carried mirror control"),
    );
    for client_eids in [false, true] {
        let before = origin
            .received
            .lock()
            .expect("should inspect bidder receipt count")
            .iter()
            .filter(|request| request.path == "/bid")
            .count();
        let mut body = json!({"adUnits":[{"code":"fixture-slot","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]});
        if client_eids {
            body["eids"] = offered.clone();
        }
        let response = ingress(client.post(format!("{}/auction", running.base_url())))
            .header("referer", "https://publisher.example.com/article")
            .header("sec-fetch-site", "same-origin")
            // No provider opt-out cookie is supplied on this later request.
            .header(
                "cookie",
                format!("ts-ec={ec}; __Host-ts-eids-mirror={mirror}"),
            )
            .json(&body)
            .send()
            .expect("should dispatch later cookie-free-of-opt-out auction");
        assert_eq!(
            response.status().as_u16(),
            200,
            "should preserve actual auction response"
        );
        let cookies: Vec<_> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert_eq!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("__Host-ts-eids-mirror=;")
                    && cookie.contains("Max-Age=0")),
            trusted,
            "should expire carried mirror exactly when actual provider memory denies its source"
        );
        if client_eids {
            let received = origin
                .received
                .lock()
                .expect("should inspect actual bidder requests");
            let bids: Vec<_> = received
                .iter()
                .filter(|request| request.path == "/bid")
                .collect();
            assert_eq!(
                bids.len(),
                before + 1,
                "should prove the supported bidder path was reached"
            );
            let payload: Value =
                serde_json::from_slice(&bids.last().expect("should capture bidder request").body)
                    .expect("should decode actual bidder payload");
            let sources: Vec<_> = payload["user"]["eids"]
                .as_array()
                .expect("should preserve unrelated client EID")
                .iter()
                .filter_map(|eid| eid["source"].as_str())
                .collect();
            assert_eq!(
                sources.contains(&"ids.example.com"),
                !trusted,
                "should enforce persisted memory without an opt-out cookie and preserve negative control"
            );
            assert!(
                sources.contains(&"other.example.com"),
                "should preserve unrelated EID through actual bidder delivery"
            );
        }
    }
    running.stop_and_assert_no_secret_logs();
}

/// Validates portable fixture certificates and receipts without claiming adapter trust.
#[cfg(feature = "geo-cloudfront")]
#[test]
fn https_provider_fixture_requires_its_ephemeral_ca() {
    let provider = https_provider::HttpsProvider::start();
    let endpoint = format!("{}/123.json", provider.endpoint);
    let untrusted = client()
        .post(&endpoint)
        .json(&json!({"partner":123}))
        .send();
    assert!(
        untrusted.is_err(),
        "should reject the untrusted fixture certificate"
    );
    let certificate = reqwest::Certificate::from_pem(
        &fs::read(provider.ca_file()).expect("should read only the fixture CA"),
    )
    .expect("should parse ephemeral CA");
    let client = Client::builder()
        .timeout(Duration::from_secs(3))
        .tls_built_in_root_certs(false)
        .add_root_certificate(certificate)
        .build()
        .expect("should construct fixture-only trust verifier");
    let response = client
        .post(&endpoint)
        .json(&json!({"partner":123}))
        .send()
        .expect("should verify fixture leaf against the private CA and IP SAN");
    assert_eq!(
        response.status().as_u16(),
        200,
        "should serve actual HTTPS response"
    );
    assert_eq!(
        response
            .json::<Value>()
            .expect("should decode fixture response"),
        json!({"universal_uid":"0"}),
        "should expose the exact opted-out reply"
    );
    assert_eq!(
        provider.receipts("requests.jsonl").len(),
        1,
        "should witness only verified HTTP request"
    );
    assert!(
        !provider.receipts("handshakes.jsonl").is_empty(),
        "should witness the negative TLS control"
    );
}
