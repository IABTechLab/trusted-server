//! Task-owned HTTPS provider with a private CA and independent request receipts.
//!
//! The server runs in this test process on its own Tokio runtime. Only its CA
//! certificate is written to disk, so a child process can trust it.

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;

/// Largest request head or body the fixture reads, as an ID5 lookup needs far less.
const MAX_BYTES: usize = 64 * 1024;
const LOOKUP_PATH: &str = "/gs/v2/123.json";
const OPTED_OUT: &[u8] = br#"{"universal_uid":"0"}"#;

type Receipts = Arc<Mutex<BTreeMap<&'static str, Vec<Value>>>>;

pub(super) struct HttpsProvider {
    root: TempDir,
    receipts: Receipts,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<()>>,
    pub(super) endpoint: String,
}

fn record(receipts: &Receipts, name: &'static str, value: Value) {
    receipts
        .lock()
        .expect("should record a TLS fixture receipt")
        .entry(name)
        .or_default()
        .push(value);
}

/// Mints a one-run CA and a loopback leaf it signs, for `127.0.0.1` only.
fn certificates() -> (String, ServerConfig) {
    let ca_key = KeyPair::generate().expect("should generate the fixture CA key");
    let mut ca_params =
        CertificateParams::new(Vec::<String>::new()).expect("should describe the fixture CA");
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Example fixture CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca = ca_params
        .self_signed(&ca_key)
        .expect("should self-sign the fixture CA");

    let leaf_key = KeyPair::generate().expect("should generate the loopback leaf key");
    let mut leaf_params =
        CertificateParams::new(Vec::<String>::new()).expect("should describe the loopback leaf");
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "Example loopback fixture");
    leaf_params.subject_alt_names = vec![SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST))];
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf_params
        .signed_by(&leaf_key, &ca, &ca_key)
        .expect("should sign the loopback leaf with the fixture CA");

    let key = PrivateKeyDer::try_from(leaf_key.serialize_der())
        .expect("should encode the loopback leaf key");
    let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone()];
    // Name the provider: other crates in this test build can enable a second one.
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("should support the default TLS versions")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("should serve the loopback leaf");
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    (ca.pem(), config)
}

/// Reads one HTTP/1.1 request: its request line, lower-case headers and body.
///
/// Returns the status to answer with when the request is malformed or too large.
async fn read_request<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(String, String, Vec<u8>), u16> {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if buffer.len() > MAX_BYTES {
            return Err(431);
        }
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
        if read == 0 {
            return Err(400);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8(buffer[..head_end].to_vec()).map_err(|_| 400_u16)?;
    let mut rest = buffer[head_end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        read_chunked(stream, &mut rest).await?
    } else {
        let length: usize = headers
            .get("content-length")
            .map_or(Ok(0), |value| value.parse())
            .map_err(|_| 400_u16)?;
        if length > MAX_BYTES {
            return Err(413);
        }
        while rest.len() < length {
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
            if read == 0 {
                return Err(400);
            }
            rest.extend_from_slice(&chunk[..read]);
        }
        rest.truncate(length);
        rest
    };
    Ok((method, path, body))
}

/// Decodes a chunked body from what is buffered in `rest` and the stream after it.
async fn read_chunked<S: AsyncRead + Unpin>(
    stream: &mut S,
    rest: &mut Vec<u8>,
) -> Result<Vec<u8>, u16> {
    let mut body = Vec::new();
    loop {
        let line_end = loop {
            if let Some(end) = rest.windows(2).position(|window| window == b"\r\n") {
                break end;
            }
            if rest.len() > 128 {
                return Err(400);
            }
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
            if read == 0 {
                return Err(400);
            }
            rest.extend_from_slice(&chunk[..read]);
        };
        let size_field = String::from_utf8_lossy(&rest[..line_end]).into_owned();
        let size = usize::from_str_radix(size_field.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| 400_u16)?;
        rest.drain(..line_end + 2);
        if size == 0 {
            return Ok(body);
        }
        if body.len() + size > MAX_BYTES {
            return Err(413);
        }
        while rest.len() < size + 2 {
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).await.map_err(|_| 400_u16)?;
            if read == 0 {
                return Err(400);
            }
            rest.extend_from_slice(&chunk[..read]);
        }
        if &rest[size..size + 2] != b"\r\n" {
            return Err(400);
        }
        body.extend_from_slice(&rest[..size]);
        rest.drain(..size + 2);
    }
}

async fn respond<S: AsyncWrite + Unpin>(stream: &mut S, status: u16, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Not Implemented",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    // The client can go away; the receipts already hold what this test checks.
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

/// Answers one connection: the TLS handshake, then one ID5 lookup.
async fn serve_connection(acceptor: TlsAcceptor, tcp: tokio::net::TcpStream, receipts: Receipts) {
    let handshake = tokio::time::timeout(Duration::from_secs(2), acceptor.accept(tcp)).await;
    let mut stream = match handshake {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            record(
                &receipts,
                "handshakes.jsonl",
                json!({ "error": error.to_string() }),
            );
            return;
        }
        Err(_) => {
            record(&receipts, "handshakes.jsonl", json!({ "error": "timeout" }));
            return;
        }
    };
    let (method, path, body) = match read_request(&mut stream).await {
        Ok(request) => request,
        Err(status) => return respond(&mut stream, status, b"").await,
    };
    if method != "POST" {
        return respond(&mut stream, 501, b"").await;
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return respond(&mut stream, 400, b"").await;
    };
    record(
        &receipts,
        "requests.jsonl",
        json!({ "method": method, "path": path, "body": body }),
    );
    if path != LOOKUP_PATH {
        return respond(&mut stream, 404, b"").await;
    }
    respond(&mut stream, 200, OPTED_OUT).await;
    record(
        &receipts,
        "responses.jsonl",
        json!({
            "status": 200,
            "body": serde_json::from_slice::<Value>(OPTED_OUT)
                .expect("should decode the fixed opted-out reply"),
        }),
    );
}

impl HttpsProvider {
    pub(super) fn start() -> Self {
        let root = tempfile::tempdir().expect("should isolate the HTTPS fixture CA");
        let (ca_pem, config) = certificates();
        fs::write(root.path().join("ca.pem"), ca_pem).expect("should publish the fixture CA");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("should bind the HTTPS fixture");
        let port = listener
            .local_addr()
            .expect("should read the HTTPS fixture port")
            .port();
        listener
            .set_nonblocking(true)
            .expect("should hand the listener to Tokio");
        let receipts = Receipts::default();
        let (shutdown, mut stopped) = oneshot::channel();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let connection_receipts = Arc::clone(&receipts);
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("should build the HTTPS fixture runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)
                    .expect("should serve the HTTPS fixture listener");
                loop {
                    tokio::select! {
                        _ = &mut stopped => return,
                        accepted = listener.accept() => {
                            let Ok((tcp, _)) = accepted else { continue };
                            tokio::spawn(serve_connection(
                                acceptor.clone(),
                                tcp,
                                Arc::clone(&connection_receipts),
                            ));
                        }
                    }
                }
            });
        });
        Self {
            root,
            receipts,
            shutdown: Some(shutdown),
            server: Some(server),
            endpoint: format!("https://127.0.0.1:{port}/gs/v2"),
        }
    }

    pub(super) fn ca_file(&self) -> PathBuf {
        self.root.path().join("ca.pem")
    }

    pub(super) fn receipts(&self, name: &str) -> Vec<Value> {
        self.receipts
            .lock()
            .expect("should read TLS fixture receipts")
            .get(name)
            .cloned()
            .unwrap_or_default()
    }
}

impl Drop for HttpsProvider {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}
