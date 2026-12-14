//! Real-process SIGTERM drain tests for the shared after-response runner.
//!
//! A controlled fixture store and scripted pull-sync partner make the
//! follow-up timing observable; production work registers through the same
//! [`IdentityApp::schedule_after_response`].

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use edgezero_adapter_axum::dev_server::run_production_app;
use edgezero_core::app::Hooks;
use edgezero_core::body::Body;
use edgezero_core::context::RequestContext;
use edgezero_core::error::EdgeError;
use edgezero_core::http::{Method, Response, StatusCode};
use edgezero_core::outbound::{HttpClient, OutboundRequest};
use edgezero_core::router::RouterService;
use error_stack::Report;
use tempfile::TempDir;
use trusted_server_core::ec::EcContext;
use trusted_server_core::ec::app::{
    AfterResponseLookups, IdentityApp, IdentityPlatform, joined_cookie_header,
};
use trusted_server_core::ec::current_timestamp;
use trusted_server_core::ec::eid_types::UnixSeconds;
use trusted_server_core::ec::finalize::{FinalizeRequest, ec_finalize_response};
use trusted_server_core::ec::kv_backend::{
    EcKvLookup, EcKvPlan, EcKvStore, EcKvUpdate, EcKvUpdateError, EcKvUpdateOutcome, EcKvWrite,
    EcKvWriteMode, EcKvWriteOutcome,
};
use trusted_server_core::ec::kv_types::KvEntry;
use trusted_server_core::ec::page_load::NavigationPermit;
use trusted_server_core::ec::rate_limiter::NoRateLimit;
use trusted_server_core::ec::sharedid::SharedIdRequest;
use trusted_server_core::error::TrustedServerError;
use trusted_server_core::geo::GeoInfo;
use trusted_server_core::test_support::nextjs_auction;
use trusted_server_core::test_support::scripted_client::{
    ScriptedHttpClient, ScriptedReply, TestClock,
};

const EC_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ABC123";
const LOOKUP: &str = "https://sync.example.com/pull";
const RESPONSE_PREFIX: &[u8] = b"partial-";
const RESPONSE_SUFFIX: &[u8] = b"complete-response";
const BODY_OBSERVATION: Duration = Duration::from_millis(200);
const EXIT_OBSERVATION_ALLOWANCE: Duration = Duration::from_secs(1);
const REQUEST_GRACE_CONSUMPTION: Duration = Duration::from_secs(2);
// These wire diagnostics come from the pinned EdgeZero Axum adapter's
// dev_server.rs: log_native_lifecycle and the listener bind error mapping.
// HTTP readiness alone cannot prove which child owns a listener after a
// port-allocation race.
const READY_EVENT: &str = "event=lifecycle phase=ready reason=ready";
const BIND_IN_USE: &str = "startup bind: listener: address in use";

/// Captures the request signals the shared runner hands to providers.
fn lookups_for(
    coordinator: Arc<trusted_server_core::ec::coordinator::ProviderCoordinator>,
    request: &edgezero_core::http::Request,
) -> AfterResponseLookups {
    AfterResponseLookups {
        coordinator,
        ec_id: EC_ID.to_owned(),
        client_ip: None,
        user_agent: request
            .headers()
            .get(edgezero_core::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        referer: request
            .headers()
            .get(edgezero_core::http::header::REFERER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        accept_language: request
            .headers()
            .get(edgezero_core::http::header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        cookie_header: joined_cookie_header(request),
    }
}

/// Libtest name of [`runtime_child`], derived from this module's path so the
/// re-executed child still finds it if the module moves.
fn runtime_child_test_name() -> String {
    let path = module_path!();
    let module = path
        .split_once("::")
        .map_or(path, |(_crate_name, module)| module);
    format!("{module}::runtime_child")
}

struct FixtureStore {
    entries: Mutex<BTreeMap<String, EcKvLookup>>,
    root: PathBuf,
    delay: Duration,
    armed: AtomicBool,
    task_started: AtomicBool,
    client: HttpClient,
    probe: String,
}

#[async_trait(?Send)]
impl EcKvStore for FixtureStore {
    fn store_name(&self) -> &str {
        "after-response-fixture"
    }

    async fn lookup(&self, key: &str) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
        // This real SDK request starts only in the after-response callback.
        // The provider response itself is scripted; this independently checks scope ownership.
        if self.armed.swap(false, Ordering::SeqCst) {
            self.task_started.store(true, Ordering::SeqCst);
            fs::write(self.root.join("task-started"), b"started")
                .expect("should record actual after-response task entry");
            let response = self
                .client
                .send(
                    OutboundRequest::get(self.probe.as_str())
                        .expect("should build loopback scope probe"),
                )
                .await
                .expect("should send from the fresh after-response scope");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "should receive SDK probe response"
            );
            fs::write(self.root.join("probe"), b"completed").expect("should record SDK probe");
        }
        Ok(self
            .entries
            .lock()
            .expect("should read fixture row")
            .get(key)
            .cloned())
    }

    async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
        Ok(self
            .entries
            .lock()
            .expect("should inspect fixture row")
            .contains_key(key))
    }

    async fn insert(
        &self,
        key: &str,
        write: EcKvWrite<'_>,
    ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
        let follow_up = self.task_started.load(Ordering::SeqCst)
            && matches!(write.mode, EcKvWriteMode::IfGenerationMatch(_));
        if follow_up {
            fs::write(self.root.join("writing"), b"started")
                .expect("should record follow-up start");
            tokio::time::sleep(self.delay).await;
            while self.root.join("hold-write").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let mut entries = self.entries.lock().expect("should lock fixture row");
        let generation = entries.get(key).map(|row| row.generation);
        if matches!(write.mode, EcKvWriteMode::Add) && generation.is_some()
            || matches!(write.mode, EcKvWriteMode::IfGenerationMatch(expected) if generation != Some(expected))
        {
            return Ok(EcKvWriteOutcome::PreconditionFailed);
        }
        entries.insert(
            key.to_owned(),
            EcKvLookup {
                body: write.body.as_bytes().to_vec(),
                metadata: Some(write.metadata.as_bytes().to_vec()),
                generation: generation.unwrap_or(0) + 1,
            },
        );
        if follow_up {
            let entry: KvEntry =
                serde_json::from_str(write.body).expect("should decode guarded update");
            assert_eq!(
                entry.ids["sync.example.com"].uid, "fixture-uid",
                "should persist the real pull-sync result"
            );
            fs::write(self.root.join("written"), b"fixture-uid")
                .expect("should record guarded update");
        }
        Ok(EcKvWriteOutcome::Written)
    }

    // The follow-up write goes through update. Keep it on this fixture's own
    // guarded insert, where its markers and held write live, with EdgeZero's
    // RecordHandle::update contract: read, plan, write under the read
    // generation, and re-read after a lost precondition.
    async fn update(&self, key: &str, attempts: NonZeroU8, plan: &mut EcKvPlan<'_>) -> EcKvUpdate {
        let mut conflicts = 0_u8;
        let mut rejected: Option<Option<u64>> = None;
        for _ in 0..attempts.get() {
            let current = match self.lookup(key).await {
                Ok(current) => current,
                Err(error) => {
                    return EcKvUpdate {
                        conflicts,
                        result: Err(EcKvUpdateError::Store(error)),
                    };
                }
            };
            let read = current.as_ref().map(|row| row.generation);
            if rejected.is_some_and(|lost| read.is_none() || read == lost) {
                return EcKvUpdate {
                    conflicts,
                    result: Ok(EcKvUpdateOutcome::StaleRead),
                };
            }
            let Some(replacement) = plan(current.as_ref()) else {
                return EcKvUpdate {
                    conflicts,
                    result: Ok(EcKvUpdateOutcome::Skipped),
                };
            };
            let write = EcKvWrite {
                body: &replacement.body,
                metadata: &replacement.metadata,
                ttl: replacement.ttl,
                mode: read.map_or(EcKvWriteMode::Add, EcKvWriteMode::IfGenerationMatch),
            };
            match self.insert(key, write).await {
                Ok(EcKvWriteOutcome::Written) => {
                    return EcKvUpdate {
                        conflicts,
                        result: Ok(EcKvUpdateOutcome::Written),
                    };
                }
                Ok(EcKvWriteOutcome::PreconditionFailed) => {
                    conflicts = conflicts.saturating_add(1);
                    rejected = Some(read);
                }
                Err(error) => {
                    return EcKvUpdate {
                        conflicts,
                        result: Err(EcKvUpdateError::Store(error)),
                    };
                }
            }
        }
        EcKvUpdate {
            conflicts,
            result: Ok(EcKvUpdateOutcome::Conflict),
        }
    }

    async fn list_keys_with_prefix(
        &self,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<String>, Report<TrustedServerError>> {
        Ok(self
            .entries
            .lock()
            .expect("should list fixture rows")
            .keys()
            .filter(|key| key.starts_with(prefix))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
        self.entries
            .lock()
            .expect("should delete fixture row")
            .remove(key);
        Ok(())
    }
}

struct FixtureApp;

impl Hooks for FixtureApp {
    fn name() -> &'static str {
        "AfterResponseFixture"
    }

    fn routes() -> Result<RouterService, EdgeError> {
        Ok(RouterService::builder()
            .with_state(Arc::new(crate::startup::NativeStoreSnapshot::empty()))
            .route("/health", Method::GET, |_ctx: RequestContext| async {
                Ok::<_, EdgeError>(Response::new(Body::from("ok")))
            })
            .route("/held", Method::GET, |ctx: RequestContext| async move {
                let root = PathBuf::from(
                    std::env::var_os("TS_TEST_TASK_ROOT").expect("should select fixture root"),
                );
                let delay = std::env::var("TS_TEST_TASK_DELAY_MS")
                    .expect("should select delay")
                    .parse::<u64>()
                    .expect("should parse delay");
                let budget = std::env::var("TS_TEST_TASK_BUDGET_MS")
                    .expect("should select task budget")
                    .parse::<u64>()
                    .expect("should parse budget");
                let probe = std::env::var("TS_TEST_TASK_PROBE").expect("should select probe");
                let enabled = std::env::var("TS_TEST_TASK_ENABLED")
                    .expect("should select registration")
                    == "1";
                let handle = ctx
                    .parts()
                    .extensions
                    .get::<edgezero_core::after_response::AfterResponseHandle>()
                    .cloned();
                let services = crate::platform::build_runtime_services(&ctx)?;
                let store = Arc::new(FixtureStore {
                    entries: Mutex::new(BTreeMap::new()),
                    root: root.clone(),
                    delay: Duration::from_millis(delay),
                    armed: AtomicBool::new(false),
                    task_started: AtomicBool::new(false),
                    client: ctx.http_client().expect("should receive SDK client"),
                    probe,
                });
                let mut settings = nextjs_auction::settings();
                settings.ec.ec_store = Some("fixture".to_owned());
                settings.ec.identity_after_response_budget_ms = budget;
                settings.ec.partners = vec![serde_json::from_value(serde_json::json!({
                    "name": "sync", "source_domain": "sync.example.com", "bidstream_enabled": true,
                    "pull_sync_enabled": true, "pull_sync_url": LOOKUP,
                    "pull_sync_allowed_domains": ["sync.example.com"], "pull_sync_rate_limit": 100,
                    "ts_pull_token": "example-fixture-pull-token",
                })).expect("should build pull-sync partner")];
                let partners = Arc::new(
                    trusted_server_identity_providers::partner_registry(&settings.ec)
                        .expect("should build partners"),
                );
                let coordinator = Arc::new(
                    trusted_server_identity_providers::build_after_response_coordinator(
                        &settings,
                        Arc::clone(&partners),
                    )
                    .expect("should build pull-sync coordinator")
                    .expect("should have after-response work"),
                );
                let identity = IdentityApp::build(
                    Arc::new(settings),
                    IdentityPlatform {
                        record_store: Some(store.clone()),
                        rate_limiter: Some(Arc::new(NoRateLimit)),
                        providers: None,
                    },
                )
                .expect("should build fixture identity");
                let graph = identity
                    .identity_graph()
                    .expect("should have fixture graph");
                let mut entry = KvEntry::tombstone(trusted_server_core::ec::current_timestamp());
                entry.consent.ok = true;
                graph
                    .create(EC_ID, &entry)
                    .await
                    .expect("should seed live row");
                let req = ctx.into_request()?;
                let geo = GeoInfo {
                    city: Some("Example".to_owned()),
                    country: "JP".to_owned(),
                    continent: Some("Asia".to_owned()),
                    coordinates: Some(trusted_server_core::platform::GeoCoordinates {
                        latitude: 0.0,
                        longitude: 0.0,
                    }),
                    metro_code: Some(0),
                    region: None,
                    asn: None,
                };
                let mut ec = EcContext::read_from_request_with_geo(
                    identity.settings(),
                    &req,
                    &services,
                    Some(&geo),
                )
                .expect("should read returning consented identity");
                assert_eq!(
                    ec.ec_value(),
                    Some(EC_ID),
                    "should retain returning fixture identity"
                );
                ec.set_navigation_permit(
                    NavigationPermit::classify(&req).expect("should classify navigation"),
                );
                ec.set_kv_snapshot(graph.load_snapshot(EC_ID).await);
                let body =
                    futures::stream::unfold((0_u8, root.clone()), |(stage, root)| async move {
                        match stage {
                            0 => Some((Ok::<_, EdgeError>(From::from(RESPONSE_PREFIX)), (1, root))),
                            1 => {
                                fs::write(root.join("body-pending"), b"pending")
                                    .expect("should expose the pending final response frame");
                                while !root.join("release-body").exists() {
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                Some((Ok::<_, EdgeError>(From::from(RESPONSE_SUFFIX)), (2, root)))
                            }
                            _ => None,
                        }
                    });
                let mut response = Response::new(Body::from_stream(body));
                response.headers_mut().insert(
                    edgezero_core::http::header::CONTENT_LENGTH,
                    edgezero_core::http::HeaderValue::from_str(
                        &(RESPONSE_PREFIX.len() + RESPONSE_SUFFIX.len()).to_string(),
                    )
                    .expect("should declare the complete streamed response length"),
                );
                ec_finalize_response(
                    identity.settings(),
                    &mut ec,
                    Some(&graph),
                    identity.partners(),
                    &FinalizeRequest {
                        eids_cookie: None,
                        sharedid: &SharedIdRequest::default(),
                        now: Some(UnixSeconds::new(current_timestamp())),
                    },
                    &mut response,
                )
                .await;
                let lookups = lookups_for(coordinator, &req);
                let clock = TestClock::new();
                let scripted = ScriptedHttpClient::new(&clock).with_request_observer({
                    let root = root.clone();
                    move |_request| {
                        fs::write(root.join("lookup"), b"dispatched")
                            .expect("should record pull sync dispatch");
                    }
                });
                scripted.respond_to(
                    Method::GET,
                    &format!("{LOOKUP}?ec_id={EC_ID}"),
                    ScriptedReply::status(StatusCode::OK)
                        .body(serde_json::json!({"uid":"fixture-uid"}).to_string()),
                );
                store.armed.store(true, Ordering::SeqCst);
                if enabled {
                    assert!(
                        identity.schedule_after_response(
                            ec,
                            Some(lookups),
                            handle,
                            scripted.http_client()
                        ),
                        "should register eligible work"
                    );
                }
                fs::write(root.join("registered"), b"request-held")
                    .expect("should expose request stage");
                while !root.join("release").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(
                    !root.join("lookup").exists(),
                    "should not dispatch pull sync before response release"
                );
                assert!(
                    !root.join("written").exists(),
                    "should not write before response release"
                );
                Ok::<_, EdgeError>(response)
            })
            .build())
    }
}

#[test]
#[ignore = "subprocess fixture, invoked only by parent acceptance tests"]
fn runtime_child() {
    if std::env::var_os("TS_TEST_TASK_ROOT").is_none() {
        return;
    }
    let result = run_production_app::<FixtureApp>();
    // The parent reads a bind conflict from this report and retries on a new port.
    if let Err(error) = &result {
        log::error!("runtime fixture failed: {error:#}");
    }
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

fn read_probe_headers(socket: &mut TcpStream) {
    socket
        .set_nonblocking(false)
        .expect("should make the accepted probe socket blocking");
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("should bound probe read");
    let mut request = [0; 4096];
    let mut received = 0;
    loop {
        assert!(
            received < request.len(),
            "should bound probe request headers"
        );
        let count = socket
            .read(&mut request[received..])
            .expect("should read probe request headers");
        assert!(count > 0, "should receive complete probe request headers");
        received += count;
        if request[..received]
            .windows(4)
            .any(|bytes| bytes == b"\r\n\r\n")
        {
            return;
        }
    }
}

#[test]
fn probe_waits_for_complete_fragmented_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("should bind fragmented probe");
    let mut client = TcpStream::connect(listener.local_addr().expect("should read probe address"))
        .expect("should connect fragmented probe");
    client
        .write_all(b"GET /scope HTTP/1.1\r\nHost: publisher.example.com\r\n")
        .expect("should send incomplete request headers");
    let (mut accepted, _) = listener.accept().expect("should accept fragmented probe");
    accepted
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("should bound initial probe observation");
    let mut first_byte = [0; 1];
    assert_eq!(
        accepted
            .peek(&mut first_byte)
            .expect("should observe queued request bytes"),
        1,
        "should establish actual partial request input"
    );
    assert_eq!(
        first_byte, *b"G",
        "should observe the actual request prefix"
    );
    accepted
        .set_nonblocking(true)
        .expect("should exercise inherited nonblocking socket behavior");
    let (finished_sender, finished_receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        read_probe_headers(&mut accepted);
        finished_sender
            .send(())
            .expect("should report complete headers");
    });

    let early = finished_receiver.recv_timeout(Duration::from_millis(100));
    assert!(
        matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
        "should wait for the terminal header delimiter, observed {early:?}"
    );
    client
        .write_all(b"\r\n")
        .expect("should complete request headers");
    finished_receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("should complete after the terminal delimiter");
    worker.join().expect("should join the fragmented probe");
}

struct Probe {
    stopping: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("should join owned probe");
        }
    }
}

struct Running {
    child: Child,
    root: TempDir,
    address: SocketAddr,
    shutdown_grace: Duration,
    _probe: Probe,
}

struct FixtureTiming {
    write_delay: Duration,
    task_budget: Duration,
    shutdown_grace: Duration,
    register_work: bool,
}

/// A free loopback address; a parallel test can still take it before the child binds it.
fn free_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("should reserve app port");
    listener.local_addr().expect("should read port")
}

/// Launches the runtime child on `port`, capturing its output under `root`.
fn launch_child(
    timing: &FixtureTiming,
    root: &Path,
    probe_address: SocketAddr,
    port: u16,
) -> Child {
    let output = File::create(root.join("output")).expect("should capture child output");
    Command::new(std::env::current_exe().expect("should locate test executable"))
        .args([
            "--exact",
            runtime_child_test_name().as_str(),
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").expect("should retain tool PATH"),
        )
        .env("TS_TEST_TASK_ROOT", root)
        .env(
            "TS_TEST_TASK_DELAY_MS",
            fixture_milliseconds(timing.write_delay).to_string(),
        )
        .env(
            "TS_TEST_TASK_BUDGET_MS",
            fixture_milliseconds(timing.task_budget).to_string(),
        )
        .env(
            "TS_TEST_TASK_ENABLED",
            if timing.register_work { "1" } else { "0" },
        )
        .env(
            "TS_TEST_TASK_PROBE",
            format!("http://{probe_address}/scope"),
        )
        .env("EDGEZERO__ADAPTER__HOST", "127.0.0.1")
        .env("EDGEZERO__ADAPTER__PORT", port.to_string())
        .env(
            "EDGEZERO__ADAPTER__SHUTDOWN_GRACE_SECONDS",
            timing.shutdown_grace.as_secs().to_string(),
        )
        .stdout(output.try_clone().expect("should copy output handle"))
        .stderr(output)
        .spawn()
        .expect("should launch runtime child")
}

fn fixture_milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).expect("should represent fixture milliseconds")
}

impl Drop for Running {
    fn drop(&mut self) {
        if self
            .child
            .try_wait()
            .expect("should inspect owned child")
            .is_none()
        {
            self.child.kill().expect("should stop owned child");
        }
        self.child.wait().expect("should reap owned child");
    }
}

impl Running {
    fn start(timing: &FixtureTiming) -> Self {
        Self::start_on(timing, free_address())
    }

    /// Starts the runtime child on `address`, or on a fresh port when a
    /// parallel test took that one first.
    fn start_on(timing: &FixtureTiming, mut address: SocketAddr) -> Self {
        assert_eq!(
            timing.shutdown_grace.subsec_nanos(),
            0,
            "should configure whole-second shutdown grace"
        );
        let root = tempfile::tempdir().expect("should create runtime root");
        let upstream = TcpListener::bind("127.0.0.1:0").expect("should bind SDK probe");
        let probe_address = upstream.local_addr().expect("should read probe port");
        upstream
            .set_nonblocking(true)
            .expect("should set probe nonblocking");
        let stop_probe = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop_probe);
        let worker = thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                if let Ok((mut socket, _)) = upstream.accept() {
                    read_probe_headers(&mut socket);
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .expect("should answer SDK probe");
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        let probe = Probe {
            stopping: stop_probe,
            worker: Some(worker),
        };
        let mut child = launch_child(timing, root.path(), probe_address, address.port());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut relaunches = 0;
        // Any listener on the port answers the readiness probe below; only the
        // child's own ready event shows that it holds the listener.
        loop {
            let log = fs::read_to_string(root.path().join("output")).unwrap_or_default();
            let exited = child.try_wait().expect("should poll startup").is_some();
            if exited && relaunches < 4 && log.contains(BIND_IN_USE) {
                relaunches += 1;
                address = free_address();
                child = launch_child(timing, root.path(), probe_address, address.port());
                continue;
            }
            assert!(!exited, "should remain alive: {log}");
            if log.contains(READY_EVENT) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "should log its own ready event: {log}"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let mut app = Self {
            child,
            root,
            address,
            shutdown_grace: timing.shutdown_grace,
            _probe: probe,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut stream) =
                TcpStream::connect_timeout(&app.address, Duration::from_millis(50))
            {
                stream.write_all(b"GET /health HTTP/1.1\r\nHost: publisher.example.com\r\nConnection: close\r\n\r\n").expect("should send readiness probe");
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .expect("should bound readiness");
                let mut response = String::new();
                stream
                    .read_to_string(&mut response)
                    .expect("should receive readiness");
                if response.contains("200 OK") {
                    break;
                }
            }
            assert!(
                app.child.try_wait().expect("should poll startup").is_none(),
                "should remain alive: {}",
                app.log()
            );
            assert!(
                Instant::now() < deadline,
                "should become ready: {}",
                app.log()
            );
            thread::sleep(Duration::from_millis(5));
        }
        app
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.path().join("output")).expect("should read child output")
    }
    fn marker(&self, name: &str) -> bool {
        self.root.path().join(name).exists()
    }
    fn wait_marker(&mut self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.marker(name) {
            assert!(
                self.child
                    .try_wait()
                    .expect("should inspect marker progress")
                    .is_none(),
                "should reach {name}: {}",
                self.log()
            );
            assert!(
                Instant::now() < deadline,
                "should reach {name}: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn wait_log(&mut self, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let output = self.log();
            assert!(
                self.child
                    .try_wait()
                    .expect("should inspect log progress")
                    .is_none(),
                "should remain alive before shutdown: {output}"
            );
            if output.contains(expected) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "should observe the independent task-budget cancellation ({expected}) before shutdown: {output}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn assert_healthy(&mut self) {
        assert!(
            self.child
                .try_wait()
                .expect("should inspect running child")
                .is_none(),
            "should still serve requests before SIGTERM: {}",
            self.log()
        );
        let mut stream =
            TcpStream::connect(self.address).expect("should connect a new health request");
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("should bound health response");
        stream
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: publisher.example.com\r\nConnection: close\r\n\r\n",
            )
            .expect("should request health before shutdown");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("should receive the live health response");
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "should still accept health before SIGTERM: {response}"
        );
        assert_eq!(
            response.split_once("\r\n\r\n").map(|(_, body)| body),
            Some("ok"),
            "should receive the fixture's genuine health response"
        );
    }
    fn request(&self) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).expect("should connect held request");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("should bound held request");
        write!(stream, "GET /held HTTP/1.1\r\nHost: publisher.example.com\r\nCookie: ts-ec={EC_ID}\r\nSec-Fetch-Dest: document\r\nSec-Fetch-Mode: navigate\r\nConnection: close\r\n\r\n").expect("should send held navigation");
        stream
    }
    fn terminate(&mut self) -> Instant {
        let start = Instant::now();
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .expect("should signal owned child")
                .success(),
            "should send SIGTERM"
        );
        start
    }
    fn release_handler(&self) {
        fs::write(self.root.path().join("release"), b"release").expect("should release response");
    }
    fn release_body(&self) {
        fs::write(self.root.path().join("release-body"), b"release")
            .expect("should release the final response frame");
    }
    fn release(&self) {
        self.release_handler();
        self.release_body();
    }
    fn exited(&mut self, start: Instant) -> ExitStatus {
        let limit = self.shutdown_grace + EXIT_OBSERVATION_ALLOWANCE;
        loop {
            if let Some(status) = self.child.try_wait().expect("should observe exit") {
                let elapsed = start.elapsed();
                assert!(
                    elapsed < limit,
                    "should observe exit within the original shutdown window plus harness allowance: {elapsed:?} < {limit:?}: {}",
                    self.log()
                );
                return status;
            }
            assert!(
                start.elapsed() < limit,
                "should observe exit before a fresh second shutdown grace: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn complete_response(stream: &mut TcpStream) {
    finish_streamed_response(stream, Vec::new());
}

fn read_response_prefix(stream: &mut TcpStream) -> Vec<u8> {
    let mut received = Vec::with_capacity(512);
    while !received.ends_with(b"\r\n\r\n") {
        assert!(received.len() < 4096, "should bound response headers");
        let mut byte = [0; 1];
        stream
            .read_exact(&mut byte)
            .expect("should receive complete response headers");
        received.push(byte[0]);
    }
    let headers = std::str::from_utf8(&received).expect("should receive ASCII response headers");
    assert!(
        headers.starts_with("HTTP/1.1 200"),
        "should receive a successful streamed response"
    );
    let content_length = headers
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| {
            value
                .trim()
                .parse::<usize>()
                .expect("should parse response length")
        });
    assert_eq!(
        content_length,
        Some(RESPONSE_PREFIX.len() + RESPONSE_SUFFIX.len()),
        "should declare the complete streamed response length"
    );
    assert!(
        !headers
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding")),
        "should retain fixed-length response framing"
    );
    let mut prefix = [0; RESPONSE_PREFIX.len()];
    stream
        .read_exact(&mut prefix)
        .expect("should receive the initial response frame");
    assert_eq!(
        prefix.as_slice(),
        RESPONSE_PREFIX,
        "should observe the actual first response frame"
    );
    received.extend_from_slice(&prefix);
    received
}

fn finish_streamed_response(stream: &mut TcpStream, mut received: Vec<u8>) {
    stream
        .read_to_end(&mut received)
        .expect("should finish the streamed response");
    let response = String::from_utf8(received).expect("should receive the ASCII fixture response");
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .expect("should separate response body");
    assert!(
        headers.starts_with("HTTP/1.1 200"),
        "should preserve successful response status"
    );
    assert_eq!(
        body.as_bytes(),
        [RESPONSE_PREFIX, RESPONSE_SUFFIX].concat().as_slice(),
        "should deliver the exact complete streamed body"
    );
}

#[test]
fn sigterm_drains_the_registered_lookup_and_guarded_write_after_response() {
    let mut app = Running::start(&FixtureTiming {
        write_delay: Duration::ZERO,
        task_budget: Duration::from_secs(2),
        shutdown_grace: Duration::from_secs(2),
        register_work: true,
    });
    fs::write(app.root.path().join("hold-write"), b"hold")
        .expect("should gate follow-up completion");
    let mut stream = app.request();
    app.wait_marker("registered");
    app.release_handler();
    let received = read_response_prefix(&mut stream);
    app.wait_marker("body-pending");
    assert!(
        !app.marker("release-body"),
        "should still hold the final response frame"
    );
    let start = app.terminate();
    let observation = Instant::now();
    while observation.elapsed() < BODY_OBSERVATION {
        assert!(
            app.child
                .try_wait()
                .expect("should inspect held response")
                .is_none(),
            "should retain the pending response body: {}",
            app.log()
        );
        for marker in ["task-started", "probe", "lookup", "writing", "written"] {
            assert!(
                !app.marker(marker),
                "should defer {marker} until response body release: {}",
                app.log()
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
    app.release_body();
    finish_streamed_response(&mut stream, received);
    app.wait_marker("writing");
    assert!(
        !app.marker("written"),
        "should deliver response before the held write completes"
    );
    fs::remove_file(app.root.path().join("hold-write")).expect("should allow follow-up completion");
    assert!(
        app.exited(start).success(),
        "should exit successfully: {}",
        app.log()
    );
    assert!(
        app.marker("probe"),
        "should complete real SDK call in fresh task scope"
    );
    assert!(
        app.marker("lookup"),
        "should reach the real pull-sync coordinator"
    );
    assert!(
        app.marker("written"),
        "should complete guarded fixture write before exit"
    );
}

#[test]
fn foreign_listener_on_the_app_port_cannot_satisfy_readiness() {
    // A parallel test's server can take a dropped port reservation before the
    // child binds it, and answer the readiness probe exactly as the child would.
    let foreign = TcpListener::bind("127.0.0.1:0").expect("should occupy a fixture port");
    let foreign_address = foreign.local_addr().expect("should read the occupied port");
    let answered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&answered);
    thread::spawn(move || {
        for mut stream in foreign.incoming().flatten() {
            let mut request = [0_u8; 4096];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = stream.read(&mut request);
            count.fetch_add(1, Ordering::SeqCst);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    let app = Running::start_on(
        &FixtureTiming {
            write_delay: Duration::ZERO,
            task_budget: Duration::from_secs(2),
            shutdown_grace: Duration::from_secs(1),
            register_work: false,
        },
        foreign_address,
    );
    assert_ne!(
        app.address,
        foreign_address,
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
fn disabled_registration_control_delivers_response_without_the_follow_up() {
    let mut app = Running::start(&FixtureTiming {
        write_delay: Duration::ZERO,
        task_budget: Duration::from_secs(2),
        shutdown_grace: Duration::from_secs(2),
        register_work: false,
    });
    let mut stream = app.request();
    app.wait_marker("registered");
    let start = app.terminate();
    app.release();
    complete_response(&mut stream);
    assert!(
        app.exited(start).success(),
        "should gracefully drain response"
    );
    assert!(
        !app.marker("lookup") && !app.marker("written"),
        "should distinguish missing registration from successful delivery"
    );
}

#[test]
fn request_and_task_share_the_shutdown_grace() {
    let mut app = Running::start(&FixtureTiming {
        write_delay: Duration::ZERO,
        task_budget: Duration::from_secs(5),
        shutdown_grace: Duration::from_secs(4),
        register_work: true,
    });
    fs::write(app.root.path().join("hold-write"), b"hold")
        .expect("should hold the guarded write through shutdown");
    let mut stream = app.request();
    app.wait_marker("registered");
    app.release_handler();
    let received = read_response_prefix(&mut stream);
    app.wait_marker("body-pending");
    let start = app.terminate();
    app.wait_log("event=lifecycle phase=draining reason=drain_requested");
    let consuming_grace = Instant::now();
    while consuming_grace.elapsed() < REQUEST_GRACE_CONSUMPTION {
        assert!(
            app.child
                .try_wait()
                .expect("should inspect draining process")
                .is_none(),
            "should retain the pending response during shared grace: {}",
            app.log()
        );
        assert!(
            !app.marker("task-started"),
            "should not start the task while its body is pending"
        );
        thread::sleep(Duration::from_millis(5));
    }
    app.release_body();
    finish_streamed_response(&mut stream, received);
    app.wait_marker("writing");
    let status = app.exited(start);
    assert!(!status.success(), "should exhaust shared grace");
    assert_eq!(
        status.code(),
        Some(1),
        "should return the runtime's unsuccessful drain status"
    );
    let output = app.log();
    assert!(
        output.lines().any(|line| {
            line.split_whitespace()
                .any(|field| field == "event=lifecycle")
                && line
                    .split_whitespace()
                    .any(|field| field == "phase=draining")
                && line
                    .split_whitespace()
                    .any(|field| field == "reason=grace_exhausted")
        }),
        "should report shared grace exhaustion rather than an early stop: {output}"
    );
    assert!(
        !output.lines().any(|line| line
            .split_whitespace()
            .any(|field| field == "reason=forced_stop")),
        "should not accept a forced stop as shared grace exhaustion: {output}"
    );
    assert!(
        !app.marker("written"),
        "should cancel task rather than grant a second grace"
    );
    assert!(
        app.marker("writing"),
        "should actually enter the delayed write before cancellation"
    );
}

#[test]
fn task_budget_cancels_work_independently_of_shutdown_grace() {
    let mut app = Running::start(&FixtureTiming {
        write_delay: Duration::ZERO,
        task_budget: Duration::from_millis(100),
        shutdown_grace: Duration::from_secs(2),
        register_work: true,
    });
    fs::write(app.root.path().join("hold-write"), b"hold")
        .expect("should prevent completion independently of the task budget");
    let mut stream = app.request();
    app.wait_marker("registered");
    app.release();
    complete_response(&mut stream);
    app.wait_marker("writing");
    app.wait_log("after-response task exceeded its 100ms budget and was cancelled");
    assert!(
        !app.marker("written"),
        "should cancel the guarded write before any shutdown signal"
    );
    app.assert_healthy();
    let start = app.terminate();
    assert!(
        app.exited(start).success(),
        "should have no task left to drain"
    );
    assert!(
        !app.marker("written"),
        "should cancel at the independent task budget"
    );
}

#[test]
fn client_disconnect_still_releases_registered_work() {
    let mut app = Running::start(&FixtureTiming {
        write_delay: Duration::from_millis(50),
        task_budget: Duration::from_secs(2),
        shutdown_grace: Duration::from_secs(2),
        register_work: true,
    });
    let mut stream = app.request();
    app.wait_marker("registered");
    app.release_handler();
    let _received = read_response_prefix(&mut stream);
    app.wait_marker("body-pending");
    assert!(
        !app.marker("task-started"),
        "should retain registered work while the returned body is pending"
    );
    drop(stream);
    app.wait_marker("written");
    let start = app.terminate();
    assert!(
        app.exited(start).success(),
        "should drain disconnected request's work"
    );
}

#[tokio::test]
async fn no_work_does_not_reach_scheduler_despite_a_valid_permit() {
    let fixture = registration_case(true).await;
    assert!(
        fixture.context.has_after_response_permit(),
        "should hold the original permit so only work is missing"
    );
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handle = edgezero_core::after_response::AfterResponseHandle::new(RejectingScheduler(
        Arc::clone(&calls),
    ));
    assert!(
        !fixture.identity.schedule_after_response(
            fixture.context,
            None,
            Some(handle),
            fixture.client.http_client()
        ),
        "should not register a no-op task"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "should not call the scheduler for absent work"
    );
    fixture.client.assert_no_requests();
    for marker in ["task-started", "probe", "lookup", "writing", "written"] {
        assert!(
            !fixture.root.path().join(marker).exists(),
            "should not produce {marker} without follow-up work"
        );
    }
}

struct RegistrationCase {
    root: TempDir,
    identity: Arc<IdentityApp>,
    context: EcContext,
    work: AfterResponseLookups,
    client: ScriptedHttpClient,
}

async fn registration_case(permit: bool) -> RegistrationCase {
    let root = tempfile::tempdir().expect("should create registration fixture");
    let clock = TestClock::new();
    let client = ScriptedHttpClient::forbidding();
    let store = Arc::new(FixtureStore {
        entries: Mutex::new(BTreeMap::new()),
        root: root.path().to_path_buf(),
        delay: Duration::ZERO,
        armed: AtomicBool::new(false),
        task_started: AtomicBool::new(false),
        client: client.http_client(),
        probe: "http://127.0.0.1:1/unreachable".to_owned(),
    });
    let mut settings = nextjs_auction::settings();
    settings.ec.ec_store = Some("fixture".to_owned());
    settings.ec.partners = vec![
        serde_json::from_value(serde_json::json!({
            "name": "sync", "source_domain": "sync.example.com", "bidstream_enabled": true,
            "pull_sync_enabled": true, "pull_sync_url": LOOKUP,
            "pull_sync_allowed_domains": ["sync.example.com"], "pull_sync_rate_limit": 100,
            "ts_pull_token": "example-fixture-pull-token",
        }))
        .expect("should build fixture partner"),
    ];
    let partners = Arc::new(
        trusted_server_identity_providers::partner_registry(&settings.ec)
            .expect("should build partners"),
    );
    let coordinator = Arc::new(
        trusted_server_identity_providers::build_after_response_coordinator(
            &settings,
            Arc::clone(&partners),
        )
        .expect("should build coordinator")
        .expect("should have pull-sync work"),
    );
    let identity = IdentityApp::build(
        Arc::new(settings),
        IdentityPlatform {
            record_store: Some(store.clone()),
            rate_limiter: Some(Arc::new(NoRateLimit)),
            providers: None,
        },
    )
    .expect("should build fixture identity");
    let graph = identity
        .identity_graph()
        .expect("should have fixture graph");
    let mut entry = KvEntry::tombstone(trusted_server_core::ec::current_timestamp());
    entry.consent.ok = true;
    graph
        .create(EC_ID, &entry)
        .await
        .expect("should seed live row");
    let request = edgezero_core::http::request_builder()
        .uri("https://publisher.example.com/article")
        .header("cookie", format!("ts-ec={EC_ID}"))
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .body(Body::empty())
        .expect("should build fixture navigation");
    let geo = GeoInfo {
        city: Some("Example".to_owned()),
        country: "JP".to_owned(),
        continent: Some("Asia".to_owned()),
        coordinates: Some(trusted_server_core::platform::GeoCoordinates {
            latitude: 0.0,
            longitude: 0.0,
        }),
        metro_code: Some(0),
        region: None,
        asn: None,
    };
    let services = nextjs_auction::services_with_outbound_client(&client, &clock);
    let mut context =
        EcContext::read_from_request_with_geo(identity.settings(), &request, &services, Some(&geo))
            .expect("should read fixture context");
    context.set_kv_snapshot(graph.load_snapshot(EC_ID).await);
    if permit {
        context.set_navigation_permit(
            NavigationPermit::classify(&request).expect("should classify navigation"),
        );
        ec_finalize_response(
            identity.settings(),
            &mut context,
            Some(&graph),
            identity.partners(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: Some(UnixSeconds::new(current_timestamp())),
            },
            &mut Response::new(Body::empty()),
        )
        .await;
    }
    let work = lookups_for(coordinator, &request);
    store.armed.store(true, Ordering::SeqCst);
    RegistrationCase {
        root,
        identity,
        context,
        work,
        client,
    }
}

struct RejectingScheduler(Arc<std::sync::atomic::AtomicUsize>);

impl edgezero_core::after_response::AfterResponseScheduler for RejectingScheduler {
    fn schedule(
        &self,
        _budget: Duration,
        _task: futures::future::LocalBoxFuture<'static, ()>,
    ) -> Result<(), EdgeError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(EdgeError::validation("fixture registration refused"))
    }
}

#[tokio::test]
async fn work_without_a_permit_registers_nothing() {
    let fixture = registration_case(false).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handle = edgezero_core::after_response::AfterResponseHandle::new(RejectingScheduler(
        Arc::clone(&calls),
    ));
    assert!(
        !fixture.identity.schedule_after_response(
            fixture.context,
            Some(fixture.work),
            Some(handle),
            fixture.client.http_client()
        ),
        "should not register unauthorized work"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "should not call scheduler");
    fixture.client.assert_no_requests();
}

#[tokio::test]
async fn eligible_work_without_a_scheduler_is_dropped_without_running() {
    let fixture = registration_case(true).await;
    assert!(
        fixture.context.has_after_response_permit(),
        "should hold a follow-up permit, so only the scheduler is missing"
    );
    assert!(
        !fixture.identity.schedule_after_response(
            fixture.context,
            Some(fixture.work),
            None,
            fixture.client.http_client()
        ),
        "should not register eligible work without a scheduler"
    );
    fixture.client.assert_no_requests();
    assert!(
        !fixture.root.path().join("probe").exists(),
        "should not poll work that was never registered"
    );
}

#[tokio::test]
async fn cloning_a_context_does_not_duplicate_a_follow_up_permit() {
    let fixture = registration_case(true).await;
    let cloned = fixture.context.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handle = edgezero_core::after_response::AfterResponseHandle::new(RejectingScheduler(
        Arc::clone(&calls),
    ));
    assert!(
        !fixture.identity.schedule_after_response(
            cloned,
            Some(fixture.work),
            Some(handle),
            fixture.client.http_client()
        ),
        "should never authorize the cloned context"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "should skip the cloned context before reaching the scheduler"
    );
    let mut original = fixture.context;
    assert!(
        original.take_after_response_permit().is_some(),
        "should retain original single-use permit"
    );
    assert!(
        original.take_after_response_permit().is_none(),
        "should consume permit once"
    );
    fixture.client.assert_no_requests();
}

#[tokio::test]
async fn rejected_registration_drops_work_without_executing_it() {
    let fixture = registration_case(true).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handle = edgezero_core::after_response::AfterResponseHandle::new(RejectingScheduler(
        Arc::clone(&calls),
    ));
    assert!(
        !fixture.identity.schedule_after_response(
            fixture.context,
            Some(fixture.work),
            Some(handle),
            fixture.client.http_client()
        ),
        "should report rejected registration as not registered"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "should attempt registration only once"
    );
    fixture.client.assert_no_requests();
    assert!(
        !fixture.root.path().join("probe").exists(),
        "should not poll rejected work"
    );
}
