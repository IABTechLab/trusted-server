//! Cloudflare auction provider mTLS against client-certificate bidders under
//! a local workerd.
//!
//! Wrangler's local dev server does not present `[[mtls_certificates]]`
//! bindings, so these cases start the workerd that Wrangler bundles directly.
//! Each certificate binding is a workerd network service with a client
//! keypair, which is how a deployed Worker sees an uploaded certificate. The
//! Worker is the CI-built bundle from `build.sh`, with the compatibility
//! settings and fictitious secrets of `wrangler.ci.toml`.
//!
//! The protected bidder counts TCP connections before the TLS handshake, so a
//! request that fails policy and then retries without the certificate is
//! still counted.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    AUCTION_SLOT, CONFIG_BLOB_KEY, common, find_subslice, init_logger, post_auction,
    provider_detail,
};

/// Seat the certificate-protected bidder bids for.
const PROTECTED_SEAT: &str = "protected-seat";
/// Seat the plain bidder bids for.
const PLAIN_SEAT: &str = "plain-seat";
/// Both certificate slots the auction can select.
const SLOTS: [&str; 2] = ["blue", "green"];

/// Which local provisioning a case runs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    /// Both slots have a certificate binding and a hosts list naming the protected bidder.
    Present,
    /// Switch to green on the second auction in the same isolate.
    Rotate,
    /// The active slot's certificate binding is absent.
    MissingBinding,
    /// The active slot's hosts list names only the plain bidder.
    DeniedHost,
}

/// Test certificates, all issued by one fixture CA.
struct Certificates {
    ca_der: Vec<u8>,
    ca_pem: String,
    server: rcgen::Certificate,
    server_key: rcgen::KeyPair,
    /// Client certificate and key for each slot in [`SLOTS`] order.
    clients: Vec<(rcgen::Certificate, rcgen::KeyPair)>,
}

impl Certificates {
    /// Issues a fresh CA, a `127.0.0.1` server certificate and one client certificate per slot.
    fn generate() -> Self {
        let ca_key = rcgen::KeyPair::generate().expect("should generate the fixture CA key");
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new())
            .expect("should create the fixture CA parameters");
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Example auction fixture CA");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca = ca_params
            .self_signed(&ca_key)
            .expect("should self-sign the fixture CA");

        let server_key = rcgen::KeyPair::generate().expect("should generate the server key");
        let mut server_params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .expect("should create the server certificate parameters");
        server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let server = server_params
            .signed_by(&server_key, &ca, &ca_key)
            .expect("should sign the server certificate");

        let clients = SLOTS
            .iter()
            .map(|slot| {
                let key = rcgen::KeyPair::generate().expect("should generate a client key");
                let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
                    .expect("should create client certificate parameters");
                params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, format!("Example {slot} client"));
                params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
                let certificate = params
                    .signed_by(&key, &ca, &ca_key)
                    .expect("should sign a client certificate");
                (certificate, key)
            })
            .collect();

        Self {
            ca_der: ca.der().to_vec(),
            ca_pem: ca.pem(),
            server,
            server_key,
            clients,
        }
    }

    /// The DER client certificate of `slot`.
    fn client_der(&self, slot: &str) -> Vec<u8> {
        let index = SLOTS
            .iter()
            .position(|candidate| *candidate == slot)
            .expect("should name a known slot");
        self.clients[index].0.der().to_vec()
    }

    /// A TLS server configuration for a bidder that requests a client certificate from the
    /// fixture CA, and requires one when `require_certificate` is set.
    fn server_config(&self, require_certificate: bool) -> Arc<rustls::ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(self.ca_der.clone()))
            .expect("should trust the fixture CA");
        let builder = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::clone(&provider),
        );
        let verifier = if require_certificate {
            builder.build()
        } else {
            builder.allow_unauthenticated().build()
        }
        .expect("should build the client certificate verifier");
        Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("should select TLS versions")
                .with_client_cert_verifier(verifier)
                .with_single_cert(
                    vec![self.server.der().clone()],
                    rustls::pki_types::PrivateKeyDer::try_from(self.server_key.serialize_der())
                        .expect("should encode the server key"),
                )
                .expect("should build the bidder TLS configuration"),
        )
    }
}

/// A loopback HTTPS bidder that answers each request with one bid for its seat.
struct TlsBidder {
    port: u16,
    /// TCP connections accepted, counted before the TLS handshake.
    connections: Arc<AtomicUsize>,
    /// The client certificate each request arrived with, in arrival order.
    certificates: Arc<Mutex<Vec<Option<Vec<u8>>>>>,
    shutdown_tx: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
}

impl TlsBidder {
    /// Starts the bidder on an ephemeral loopback port.
    fn start(seat: &'static str, price: f64, tls_config: Arc<rustls::ServerConfig>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("should bind a TLS bidder");
        let port = listener
            .local_addr()
            .expect("should read the TLS bidder address")
            .port();
        listener
            .set_nonblocking(true)
            .expect("should set the TLS bidder listener nonblocking");
        let connections = Arc::new(AtomicUsize::new(0));
        let certificates = Arc::new(Mutex::new(Vec::new()));
        let (accepted, recorded) = (Arc::clone(&connections), Arc::clone(&certificates));
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            while matches!(shutdown_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                match listener.accept() {
                    Ok((stream, _address)) => {
                        accepted.fetch_add(1, Ordering::SeqCst);
                        let (tls_config, recorded) =
                            (Arc::clone(&tls_config), Arc::clone(&recorded));
                        thread::spawn(move || {
                            serve_bid(stream, tls_config, &recorded, seat, price);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            connections,
            certificates,
            shutdown_tx,
            handle: Some(handle),
        }
    }

    /// The bidder's HTTPS origin.
    fn origin(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    /// The client certificate each request arrived with so far.
    fn certificates(&self) -> Vec<Option<Vec<u8>>> {
        self.certificates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for TlsBidder {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Completes the TLS handshake, records the client certificate, reads one request and
/// answers it with one bid.
fn serve_bid(
    mut stream: TcpStream,
    tls_config: Arc<rustls::ServerConfig>,
    recorded: &Mutex<Vec<Option<Vec<u8>>>>,
    seat: &str,
    price: f64,
) {
    if stream.set_nonblocking(false).is_err()
        || stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .is_err()
    {
        return;
    }
    let Ok(mut connection) = rustls::ServerConnection::new(tls_config) else {
        return;
    };
    while connection.is_handshaking() {
        if connection.complete_io(&mut stream).is_err() {
            return;
        }
    }
    let certificate = connection
        .peer_certificates()
        .and_then(|chain| chain.first())
        .map(|certificate| certificate.to_vec());
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let mut received = Vec::new();
    let head_end = loop {
        if let Some(position) = find_subslice(&received, b"\r\n\r\n") {
            break position;
        }
        let mut chunk = [0_u8; 4096];
        match tls.read(&mut chunk) {
            Ok(read) if read > 0 => received.extend_from_slice(&chunk[..read]),
            _ => return,
        }
    };
    let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
    let content_length = head
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim() == "content-length")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    let chunked = head.contains("transfer-encoding: chunked");
    let mut body = received[head_end + 4..].to_vec();
    loop {
        let complete = match content_length {
            Some(length) => body.len() >= length,
            None => !chunked || find_subslice(&body, b"0\r\n\r\n").is_some(),
        };
        if complete {
            break;
        }
        let mut chunk = [0_u8; 4096];
        match tls.read(&mut chunk) {
            Ok(read) if read > 0 => body.extend_from_slice(&chunk[..read]),
            _ => return,
        }
    }
    recorded
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(certificate);

    let response = serde_json::to_vec(&serde_json::json!({
        "seatbid": [{"seat": seat, "bid": [{
            "id": seat,
            "impid": AUCTION_SLOT,
            "price": price,
            "adm": "<div>fixture</div>",
            "w": 300,
            "h": 250
        }]}]
    }))
    .expect("should serialize the fixture bid");
    let response_head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    );
    let _ = tls.write_all(response_head.as_bytes());
    let _ = tls.write_all(&response);
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

/// Find the package owning the executable without assuming a bin directory layout.
fn wrangler_package(executable: &Path) -> Option<PathBuf> {
    executable
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("package.json"))
        .find(|path| {
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|manifest| manifest["name"] == "wrangler")
        })
}

#[test]
fn wrangler_package_skips_unrelated_manifests_cloudflare() {
    let root = tempfile::tempdir().expect("should create fixture package");
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).expect("should create bin directory");
    let executable = bin.join("wrangler");
    std::fs::write(
        bin.join("package.json"),
        serde_json::json!({"name": "shim"}).to_string(),
    )
    .expect("should write shim manifest");
    assert_eq!(
        wrangler_package(&executable),
        None,
        "should reject an unrelated package"
    );
    let manifest = root.path().join("package.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"name": "wrangler"}).to_string(),
    )
    .expect("should write Wrangler manifest");
    assert_eq!(
        wrangler_package(&executable),
        Some(manifest),
        "should find the owning package"
    );
}

/// Locates workerd: `WORKERD` when set, otherwise the binary bundled with the `wrangler`
/// on `PATH`.
fn workerd_path() -> PathBuf {
    if let Some(path) = std::env::var_os("WORKERD") {
        let path = PathBuf::from(path);
        // workerd runs from its workspace, so resolve an explicit path against this
        // process's directory; a bare name still resolves through PATH.
        return if path.components().count() > 1 {
            std::path::absolute(&path).expect("should resolve the WORKERD path")
        } else {
            path
        };
    }
    let wrangler = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("wrangler"))
        .find(|candidate| candidate.is_file())
        .expect("should find wrangler on PATH, or set WORKERD");
    let executable =
        std::fs::canonicalize(&wrangler).expect("should resolve the wrangler executable");
    let package = wrangler_package(&executable)
        .expect("should locate the Wrangler package; for a version manager shim, set WORKERD to the workerd executable");
    let output = Command::new("node")
        .arg("-e")
        .arg("console.log(require('module').createRequire(process.argv[1])('workerd').default)")
        .arg(&package)
        .output()
        .expect("should run node to resolve Wrangler's workerd");
    assert!(
        output.status.success(),
        "should resolve workerd from {}: {}",
        package.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
}

/// The Cloudflare adapter crate, which holds `wrangler.ci.toml` and the `build.sh` bundle.
///
/// `CLOUDFLARE_WRANGLER_DIR` overrides it, as for the `wrangler dev` environment.
fn cloudflare_adapter_dir() -> PathBuf {
    std::env::var_os("CLOUDFLARE_WRANGLER_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../trusted-server-adapter-cloudflare"),
        PathBuf::from,
    )
}

/// A capnp text literal for `value`; JSON string escapes are valid capnp escapes.
fn capnp_text(value: &str) -> String {
    serde_json::to_string(value).expect("should encode a capnp text literal")
}

/// One text binding in a workerd config.
fn text_binding(name: &str, value: &str) -> String {
    format!(
        "(name = {}, text = {})",
        capnp_text(name),
        capnp_text(value)
    )
}

/// Inputs for one workerd config.
struct WorkerSetup<'a> {
    certificates: &'a Certificates,
    config_binding: String,
    rotated_config: Option<String>,
    protected_origin: String,
    plain_origin: String,
    slot: &'a str,
    control: Control,
}

/// Renders the workerd config: the Worker with its bindings, an `internet` service that
/// trusts the fixture CA, and one client-identity service per slot.
fn worker_config(setup: &WorkerSetup<'_>) -> String {
    let manifest: toml::Table = toml::from_str(
        &std::fs::read_to_string(cloudflare_adapter_dir().join("wrangler.ci.toml"))
            .expect("should read wrangler.ci.toml"),
    )
    .expect("should parse wrangler.ci.toml");
    let compatibility_date = manifest["compatibility_date"]
        .as_str()
        .expect("should set compatibility_date in wrangler.ci.toml");
    let compatibility_flags = manifest["compatibility_flags"]
        .as_array()
        .expect("should set compatibility_flags in wrangler.ci.toml")
        .iter()
        .map(|flag| capnp_text(flag.as_str().expect("should list text flags")))
        .collect::<Vec<_>>()
        .join(", ");

    let mut bindings = vec![text_binding("TRUSTED_SERVER_CONFIG", &setup.config_binding)];
    for (name, value) in manifest["vars"]
        .as_table()
        .expect("should define [vars] in wrangler.ci.toml")
    {
        if name != "TRUSTED_SERVER_CONFIG" {
            bindings.push(text_binding(
                name,
                value.as_str().expect("should define text vars"),
            ));
        }
    }
    // Only the rotation test wraps the production entrypoint. A new isolate starts
    // its counter at zero, so it cannot satisfy the second certificate assertion.
    let entry = if let Some(config) = &setup.rotated_config {
        bindings.push(text_binding("GREEN_CONFIG", config));
        let wrapper = r#"
            import Worker from './index.js';
            let auctions = 0;
            export default {
                fetch(request, env, ctx) {
                    const current = { ...env };
                    const query = new URL(request.url).search;
                    if (request.method === 'POST') {
                        if (++auctions === 2) current.TRUSTED_SERVER_CONFIG = env.GREEN_CONFIG;
                    } else if (query === '?missing-secret') {
                        delete current.integration_ec_passphrase;
                    } else if (query === '?missing-config') {
                        delete current.TRUSTED_SERVER_CONFIG;
                    }
                    return new Worker(ctx, current).fetch(request);
                }
            };
        "#;
        format!(
            r#"(name = "rotate.js", esModule = {}),"#,
            capnp_text(wrapper)
        )
    } else {
        String::new()
    };
    let mut identities = Vec::new();
    for (index, identity) in SLOTS.iter().enumerate() {
        let suffix = identity.to_ascii_uppercase();
        let active = *identity == setup.slot;
        let hosts = if active && setup.control == Control::DeniedHost {
            &setup.plain_origin
        } else {
            &setup.protected_origin
        };
        bindings.push(text_binding(
            &format!("EDGEZERO_MTLS_HOSTS_AUCTION_PROVIDERS_{suffix}"),
            hosts,
        ));
        if !(active && setup.control == Control::MissingBinding) {
            bindings.push(format!(
                "(name = \"EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_{suffix}\", service = \"{identity}\")"
            ));
        }
        let (certificate, key) = &setup.certificates.clients[index];
        identities.push(format!(
            "(name = \"{identity}\", network = (allow = [\"local\"], tlsOptions = (\
             trustedCertificates = [{}], keypair = (privateKey = {}, certificateChain = {}))))",
            capnp_text(&setup.certificates.ca_pem),
            capnp_text(&key.serialize_pem()),
            capnp_text(&certificate.pem()),
        ));
    }

    format!(
        "using Workerd = import \"/workerd/workerd.capnp\";\n\
         const config :Workerd.Config = (\n\
         services = [\n\
         (name = \"fixture\", worker = (\n\
         compatibilityDate = {date},\n\
         compatibilityFlags = [{compatibility_flags}],\n\
         modules = [{entry}\n\
         (name = \"index.js\", esModule = embed \"index.js\"),\n\
         (name = \"index_bg.wasm\", wasm = embed \"index_bg.wasm\")\n\
         ],\n\
         bindings = [{bindings}]\n\
         )),\n\
         (name = \"internet\", network = (allow = [\"local\"], tlsOptions = (trustedCertificates = [{ca}]))),\n\
         {identities}\n\
         ],\n\
         sockets = [(name = \"http\", address = \"127.0.0.1:0\", http = (), service = \"fixture\")]\n\
         );\n",
        date = capnp_text(compatibility_date),
        bindings = bindings.join(",\n"),
        ca = capnp_text(&setup.certificates.ca_pem),
        identities = identities.join(",\n"),
    )
}

/// Workers and workspaces to remove when the test process is interrupted.
static RUNNING_WORKERS: Mutex<Vec<(u32, PathBuf)>> = Mutex::new(Vec::new());

/// Installs, once, a SIGINT and SIGTERM watcher that kills every running workerd, removes
/// its workspace with the generated keys, and exits as the signal would.
fn watch_interrupts() {
    static WATCHER: OnceLock<()> = OnceLock::new();
    WATCHER.get_or_init(|| {
        let (installed_tx, installed_rx) = mpsc::channel();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .expect("should build the interrupt watcher runtime");
            runtime.block_on(async move {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("should watch SIGTERM");
                let mut interrupt =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .expect("should watch SIGINT");
                let _ = installed_tx.send(());
                let signal = tokio::select! {
                    _ = terminate.recv() => libc::SIGTERM,
                    _ = interrupt.recv() => libc::SIGINT,
                };
                let workers = RUNNING_WORKERS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for (process_id, workspace) in workers.iter() {
                    if let Ok(process_id) = libc::pid_t::try_from(*process_id) {
                        // The ID belongs to a workerd child this process started and has
                        // not reaped.
                        unsafe {
                            libc::kill(process_id, libc::SIGKILL);
                        }
                    }
                    let _ = std::fs::remove_dir_all(workspace);
                }
                std::process::exit(128 + signal);
            });
        });
        installed_rx
            .recv()
            .expect("should install the interrupt watcher");
    });
}

/// A running workerd that serves the fixture Worker; dropping it stops workerd and removes
/// its workspace.
struct Worker {
    child: Child,
    workspace: tempfile::TempDir,
    stderr: Arc<Mutex<String>>,
}

impl Worker {
    /// Starts workerd and returns its URL once `/ready` answers.
    fn start(setup: &WorkerSetup<'_>) -> (Self, String) {
        watch_interrupts();
        let workerd = workerd_path();
        let config = worker_config(setup);
        // Exclude the watcher from workspace creation through registration. On a
        // write or spawn failure the directory drops before the guard unlocks.
        let mut running_workers = RUNNING_WORKERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let workspace = tempfile::Builder::new()
            .prefix("ts-worker-mtls-")
            .tempdir()
            .expect("should create the workerd workspace");
        let bundle = cloudflare_adapter_dir().join("build");
        for module in ["index.js", "index_bg.wasm"] {
            let copied = std::fs::copy(bundle.join(module), workspace.path().join(module));
            assert!(
                copied.is_ok(),
                "should copy {module} from the Worker bundle in {} (run build.sh first): {copied:?}",
                bundle.display()
            );
        }
        std::fs::write(workspace.path().join("worker.capnp"), config)
            .expect("should write the workerd config");

        let spawned = Command::new(&workerd)
            .args(["serve", "worker.capnp", "--control-fd=1"])
            .current_dir(workspace.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        assert!(
            spawned.is_ok(),
            "should start {}: {spawned:?}",
            workerd.display()
        );
        let mut child = spawned.expect("should have started workerd");
        running_workers.push((child.id(), workspace.path().to_path_buf()));
        drop(running_workers);
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(pipe) = child.stderr.take() {
            let collected = Arc::clone(&stderr);
            thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let mut collected = collected.lock().unwrap_or_else(PoisonError::into_inner);
                    collected.push_str(&line);
                    collected.push('\n');
                }
            });
        }
        let mut worker = Self {
            child,
            workspace,
            stderr,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let port = worker.listen_port(deadline);
        let base_url = format!("http://127.0.0.1:{port}");
        worker.wait_until_ready(&base_url, deadline);
        (worker, base_url)
    }

    /// Reads workerd's control message for the socket it bound on port zero.
    fn listen_port(&mut self, deadline: Instant) -> u16 {
        let stdout = self
            .child
            .stdout
            .take()
            .expect("should pipe workerd control output");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let line = BufReader::new(stdout).lines().next().transpose();
            let _ = sender.send(line);
        });

        let message = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        assert!(
            matches!(message, Ok(Ok(Some(_)))),
            "should receive the workerd listen event: {message:?}\nworkerd stderr:\n{}",
            self.stderr()
        );
        let line = message
            .expect("should receive the workerd output reader result")
            .expect("should read the workerd control output")
            .expect("should have a workerd control message");
        let event: serde_json::Value =
            serde_json::from_str(&line).expect("should parse the workerd listen event");
        assert_eq!(event["event"], "listen", "should report a listen event");
        assert_eq!(event["socket"], "http", "should report the HTTP socket");
        event["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .expect("should report a nonzero HTTP port")
    }

    /// Polls `/ready` until it answers `200`.
    ///
    /// # Panics
    ///
    /// Panics with workerd's stderr if it exits or is not ready within 30 seconds.
    fn wait_until_ready(&mut self, base_url: &str, deadline: Instant) {
        let client = reqwest::blocking::Client::new();
        let mut ready = false;
        while !ready && Instant::now() < deadline {
            let exited = {
                let mut workers = RUNNING_WORKERS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let exited = self.child.try_wait().ok().flatten();
                if exited.is_some() {
                    self.unregister(&mut workers);
                }
                exited
            };
            assert!(
                exited.is_none(),
                "should keep workerd running, but it exited with {exited:?}\nworkerd stderr:\n{}",
                self.stderr()
            );
            match client
                .get(format!("{base_url}/ready"))
                .timeout(Duration::from_millis(500))
                .send()
            {
                Ok(response) => {
                    let status = response.status().as_u16();
                    assert_eq!(
                        status,
                        200,
                        "should report the Worker ready: {}\nworkerd stderr:\n{}",
                        response.text().unwrap_or_default(),
                        self.stderr()
                    );
                    ready = true;
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
        assert!(
            ready,
            "should answer /ready within 30 seconds\nworkerd stderr:\n{}",
            self.stderr()
        );
    }

    // The watcher exits without running TempDir destructors. Remove keys before
    // forgetting this workspace, including when workerd exits during startup.
    fn unregister(&self, workers: &mut Vec<(u32, PathBuf)>) {
        let workspace = self.workspace.path();
        let _ = std::fs::remove_file(workspace.join("worker.capnp"));
        workers.retain(|(_, path)| path != workspace);
    }

    /// What workerd wrote to stderr so far.
    fn stderr(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Hold the registry across kill, reap and removal, as `start` does across spawn
        // and registration, so the interrupt watcher never signals a reaped process ID.
        let mut running_workers = RUNNING_WORKERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.unregister(&mut running_workers);
    }
}

/// Runs one auction with `auction.mtls_slot = slot` under `control`, and checks which
/// bidder won, which certificates each bidder saw, and whether the protected bidder was
/// contacted.
fn run_case(slot: &str, control: Control) {
    init_logger();
    let certificates = Certificates::generate();
    let protected = TlsBidder::start(PROTECTED_SEAT, 3.5, certificates.server_config(true));
    let plain = TlsBidder::start(PLAIN_SEAT, 1.25, certificates.server_config(false));
    let provider =
        |id: &str, bidder: &TlsBidder, mtls: bool| common::config::AuctionBidderFixture {
            id: id.to_owned(),
            endpoint: format!("{}/openrtb2/auction", bidder.origin()),
            timeout_ms: 3000,
            prebid_server_bidder: None,
            mtls,
        };
    let config = |slot: &str| {
        let envelope = common::config::auction_app_config_envelope_with_mtls_slot(
            common::runtime::origin_port(),
            &[
                provider("protected", &protected, true),
                provider("plain", &plain, false),
            ],
            4000,
            slot,
        )
        .expect("should build the Cloudflare mTLS auction config");
        serde_json::json!({ CONFIG_BLOB_KEY: envelope }).to_string()
    };
    let (worker, base_url) = Worker::start(&WorkerSetup {
        certificates: &certificates,
        config_binding: config(slot),
        rotated_config: (control == Control::Rotate).then(|| config("green")),
        protected_origin: protected.origin(),
        plain_origin: plain.origin(),
        slot,
        control,
    });

    let response = post_auction(&base_url);

    let expected_winner = if matches!(control, Control::Present | Control::Rotate) {
        PROTECTED_SEAT
    } else {
        PLAIN_SEAT
    };
    assert_eq!(
        response["seatbid"][0]["bid"][0]["id"], expected_winner,
        "should return the expected winning bid: {response}"
    );
    let plain_detail = provider_detail(&response, "plain");
    assert_eq!(
        (&plain_detail["bid_count"], &plain_detail["bidders"]),
        (&serde_json::json!(1), &serde_json::json!([PLAIN_SEAT])),
        "should keep the plain bidder's bid: {response}"
    );
    assert_eq!(
        plain.certificates(),
        vec![None],
        "should present no client certificate to the plain bidder"
    );
    let protected_detail = provider_detail(&response, "protected");
    if matches!(control, Control::Present | Control::Rotate) {
        assert_eq!(
            protected.certificates(),
            vec![Some(certificates.client_der(slot))],
            "should present the {slot} certificate to the protected bidder"
        );
        assert_eq!(
            (&protected_detail["bid_count"], &protected_detail["bidders"]),
            (&serde_json::json!(1), &serde_json::json!([PROTECTED_SEAT])),
            "should return the protected bidder's bid: {response}"
        );
    } else {
        assert_eq!(
            (
                &protected_detail["bid_count"],
                &protected_detail["metadata"]["error_type"]
            ),
            (&serde_json::json!(0), &serde_json::json!("transport")),
            "should fail the protected provider as a transport failure: {response}"
        );
        assert_eq!(
            protected.connections.load(Ordering::SeqCst),
            0,
            "should fail policy before the first TCP connection to the protected bidder"
        );
    }
    if control == Control::Rotate {
        let rotated = post_auction(&base_url);
        assert_eq!(
            rotated["seatbid"][0]["bid"][0]["id"], PROTECTED_SEAT,
            "should keep the protected bid after rotation"
        );
        assert!(
            protected.certificates()
                == vec![
                    Some(certificates.client_der("blue")),
                    Some(certificates.client_der("green"))
                ],
            "should switch from blue to green in the same isolate"
        );
        assert_eq!(
            plain.certificates(),
            vec![None, None],
            "should keep plain requests anonymous"
        );
        let client = reqwest::blocking::Client::new();
        for missing in ["secret", "config"] {
            let ready = client
                .get(format!("{base_url}/ready?missing-{missing}"))
                .timeout(Duration::from_secs(5))
                .send()
                .expect("should check readiness with a missing binding");
            assert_eq!(
                ready.status().as_u16(),
                503,
                "should discard the prior {missing} when its binding disappears"
            );
        }
        check_concurrent_bindings(&client, &base_url);
    }
    drop(worker);
}

/// Sends `/ready` requests with and without the config binding to one isolate at the same
/// time, and checks that each one is answered from its own bindings.
///
/// The Worker passes its bindings to the route builder through isolate-wide state. If
/// `EdgeZero` yielded before building routes, concurrent requests would lose or swap them.
fn check_concurrent_bindings(client: &reqwest::blocking::Client, base_url: &str) {
    let statuses: Vec<(u16, u16)> = thread::scope(|scope| {
        let requests: Vec<_> = (0..32)
            .map(|index| {
                let (query, expected) = if index % 2 == 0 {
                    ("", 200)
                } else {
                    ("?missing-config", 503)
                };
                scope.spawn(move || {
                    let response = client
                        .get(format!("{base_url}/ready{query}"))
                        .timeout(Duration::from_secs(10))
                        .send()
                        .expect("should check readiness concurrently");
                    (expected, response.status().as_u16())
                })
            })
            .collect();
        requests
            .into_iter()
            .map(|request| request.join().expect("should finish the readiness check"))
            .collect()
    });
    assert!(
        statuses.iter().all(|(expected, status)| expected == status),
        "should answer each concurrent request from its own bindings, \
         got (expected, actual) statuses {statuses:?}"
    );
}

#[test]
#[ignore = "requires workerd from the pinned Wrangler and a prebuilt Cloudflare Workers bundle (run build.sh first)"]
fn rotate_mtls_slot_in_one_isolate_cloudflare() {
    run_case("blue", Control::Rotate);
}

#[test]
#[ignore = "requires workerd from the pinned Wrangler and a prebuilt Cloudflare Workers bundle (run build.sh first)"]
fn blue_mtls_slot_presents_the_blue_certificate_cloudflare() {
    run_case("blue", Control::Present);
}

#[test]
#[ignore = "requires workerd from the pinned Wrangler and a prebuilt Cloudflare Workers bundle (run build.sh first)"]
fn green_mtls_slot_presents_the_green_certificate_cloudflare() {
    run_case("green", Control::Present);
}

#[test]
#[ignore = "requires workerd from the pinned Wrangler and a prebuilt Cloudflare Workers bundle (run build.sh first)"]
fn missing_mtls_certificate_binding_fails_before_connecting_cloudflare() {
    run_case("blue", Control::MissingBinding);
}

#[test]
#[ignore = "requires workerd from the pinned Wrangler and a prebuilt Cloudflare Workers bundle (run build.sh first)"]
fn mtls_origin_outside_the_hosts_list_fails_before_connecting_cloudflare() {
    run_case("green", Control::DeniedHost);
}
