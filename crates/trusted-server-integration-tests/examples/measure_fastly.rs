//! Measure sequential publisher requests against a local Fastly Wasm artifact.
//! See the #855 measurement report for the comparison protocol.

use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::rejection::JsonRejection,
    routing::{get, post},
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use http::{HeaderMap, StatusCode};
use rand::rngs::OsRng;
use reqwest::{Client, redirect::Policy};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const FASTLY: &str = "crates/trusted-server-adapter-fastly/fastly.toml";
const PAGE: &str = r#"<!doctype html><html><head><title>Example</title></head><body><div id="example-slot">measurement sentinel</div></body></html>"#;

fn summary(values: impl Iterator<Item = f64>) -> Value {
    let mut sorted: Vec<_> = values.collect();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    assert!(n > 0, "should have at least one sample");
    let median = (sorted[(n - 1) / 2] + sorted[n / 2]) / 2.0;
    json!({"n":n,"median":median,"p95":sorted[(95*n).div_ceil(100)-1]})
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn check_guest(
    headers: &HeaderMap,
    ordinal: usize,
    guest: &mut String,
    seen: &mut HashSet<String>,
) -> bool {
    let Some(id) = header(headers, "x-ts-sandbox-instance") else {
        return false;
    };
    if matches!(id, "" | "unavailable")
        || header(headers, "x-ts-sandbox-builds") != Some("1")
        || header(headers, "x-ts-sandbox-ordinal").and_then(|s| s.parse().ok()) != Some(ordinal)
    {
        return false;
    }
    if ordinal == 1 {
        if !seen.insert(id.to_owned()) {
            return false;
        }
        id.clone_into(guest);
    }
    guest == id
}

async fn configure(
    dir: &Path,
    origin: &str,
    listener: SocketAddr,
    mode: &str,
    key: &SigningKey,
) -> Result<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cli = env::var_os("TS_BIN")
        .map_or_else(|| root.join("target/debug/ts"), PathBuf::from)
        .canonicalize()?;
    for name in [
        "edgezero.toml",
        "crates/trusted-server-adapter-spin/spin.toml",
        FASTLY,
    ] {
        let dest = dir.join(name);
        fs::create_dir_all(dest.parent().expect("should have a parent"))?;
        fs::copy(root.join(name), dest)?;
    }
    let auction = matches!(mode, "signed" | "unsigned");
    let assembly = if matches!(mode, "esi" | "private" | "bypass") {
        "esi"
    } else {
        "inline"
    };
    let mut config: Value = toml::from_str(&fs::read_to_string(
        root.join("trusted-server.example.toml"),
    )?)?;
    config["auction"]["providers"]["pbs-main"]["endpoint"] = json!(format!("{origin}/bid"));
    config["creative_opportunities"]["assembly_mode"] = json!(assembly);
    config["debug"]["sandbox_metrics_enabled"] = json!(true);
    if auction {
        config["integrations"]["prebid"]["enabled"] = json!(true);
        config["integrations"]["prebid"]["external_bundle_url"] =
            json!("https://assets.example.com/prebid.js");
        config["integrations"]["prebid"]["external_bundle_sha256"] = json!("0".repeat(64));
        config["integrations"]["prebid"]["external_bundle_sri"] =
            json!(format!("sha384-{}", STANDARD.encode([0; 48])));
        config["proxy"]["allowed_domains"] = json!(["assets.example.com", "127.0.0.1"]);
        config["creative_opportunities"]["slot"] = json!([{
            "id":"example-slot", "page_patterns":["/article"], "formats":[{"width":300,"height":250}]
        }]);
    }
    if mode == "signed" {
        config["request_signing"] = json!({
            "enabled":true,"config_store_id":"fixture-config","secret_store_id":"fixture-secret"
        });
    }
    fs::write(dir.join("trusted-server.toml"), toml::to_string(&config)?)?;
    let mut cli = ManagedChild(
        Command::new(cli)
            .current_dir(dir)
            .env_clear()
            .env("PATH", env::var("PATH")?)
            .env("HOME", dir)
            .env("TRUSTED_SERVER__PUBLISHER__DOMAIN", "127.0.0.1")
            .env("TRUSTED_SERVER__PUBLISHER__COOKIE_DOMAIN", "127.0.0.1")
            .env("TRUSTED_SERVER__PUBLISHER__ORIGIN_URL", origin)
            .env(
                "TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN",
                format!("http://{listener}"),
            )
            .env("TRUSTED_SERVER__AUCTION__ENABLED", auction.to_string())
            .env(
                "TRUSTED_SERVER__INTEGRATIONS__DIDOMI__ENABLED",
                auction.to_string(),
            )
            .args([
                "config",
                "push",
                "--adapter",
                "fastly",
                "--local",
                "--yes",
                "--no-diff",
                "--manifest",
                "edgezero.toml",
                "--app-config",
                "trusted-server.toml",
            ])
            .stdout(Stdio::null())
            .spawn()?,
    );
    let start = Instant::now();
    let status = loop {
        if let Some(status) = cli.0.try_wait()? {
            break status;
        }
        if start.elapsed() > Duration::from_secs(15) {
            return Err("local config push timed out".into());
        }
        sleep(Duration::from_millis(10)).await;
    };
    assert!(status.success(), "should push local config");
    let path = dir.join(FASTLY);
    let mut manifest: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
    let local = &mut manifest["local_server"];
    local["secret_stores"]["signing_keys"][0]["data"] = STANDARD.encode(key.to_bytes()).into();
    let contents = local["config_stores"]["trusted_server_config"]["contents"]
        .as_table_mut()
        .ok_or("missing store contents")?;
    let envelope: Value = serde_json::from_str(
        contents["trusted_server_config"]
            .as_str()
            .ok_or("missing envelope")?,
    )?;
    let data = &envelope["data"];
    assert!(
        data["publisher"]["origin_url"] == origin,
        "should target local origin"
    );
    let providers = &data["auction"]["providers"];
    assert!(
        providers.as_object().is_some_and(|p| p.len() == 1)
            && providers["pbs-main"]["endpoint"] == format!("{origin}/bid"),
        "should only use local bidder"
    );
    for (name, value) in [
        ("MAX_REQUESTS", "5"),
        ("MAX_LIFETIME_MS", "30000"),
        ("TIMEOUT_MS", "1000"),
        ("MAX_MEMORY_MIB", "128"),
    ] {
        contents.insert(format!("TS__SANDBOX__{name}"), value.into());
    }
    fs::write(&path, toml::to_string(&manifest)?)?;
    Ok(path)
}

// Keep wire order independent of serde_json map ordering and the server's signer.
#[derive(serde::Serialize)]
struct BidPayload<'a> {
    version: &'a Value,
    kid: &'a Value,
    host: &'a Value,
    scheme: &'a Value,
    id: &'a Value,
    ts: &'a Value,
}

fn valid_bid(request: &Value, mode: &str, key: &VerifyingKey) -> bool {
    let ext = &request["ext"]["trusted_server"];
    if !ext.is_object() {
        return false;
    }
    if mode == "unsigned" {
        return ext.get("signature").is_none();
    }
    let Some(signature) = ext["signature"]
        .as_str()
        .and_then(|v| URL_SAFE_NO_PAD.decode(v).ok())
        .and_then(|v| Signature::from_slice(&v).ok())
    else {
        return false;
    };
    let payload = serde_json::to_vec(&BidPayload {
        version: &ext["version"],
        kid: &ext["kid"],
        host: &ext["request_host"],
        scheme: &ext["request_scheme"],
        id: &request["id"],
        ts: &ext["ts"],
    })
    .expect("should serialize signature payload");
    mode == "signed" && ext["version"] == "1.1" && key.verify_strict(&payload, &signature).is_ok()
}

#[derive(Default)]
struct Counts {
    origins: AtomicUsize,
    bids: AtomicUsize,
    rejected: AtomicBool,
}

impl Counts {
    fn current(&self) -> Result<(usize, usize)> {
        if self.rejected.load(Ordering::SeqCst) {
            return Err("local bidder rejected a request".into());
        }
        Ok((
            self.origins.load(Ordering::SeqCst),
            self.bids.load(Ordering::SeqCst),
        ))
    }
}

async fn serve(mode: &str, key: VerifyingKey, counts: &Arc<Counts>) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let cache = if mode == "esi" {
        "public, max-age=300"
    } else {
        "private, no-store"
    };
    let mode = mode.to_owned();
    let pages = Arc::clone(counts);
    let bidder = Arc::clone(counts);
    let router = Router::new()
        .route(
            "/article",
            get(move || async move {
                pages.origins.fetch_add(1, Ordering::SeqCst);
                (
                    [
                        ("content-type", "text/html; charset=utf-8"),
                        ("cache-control", cache),
                    ],
                    PAGE,
                )
            }),
        )
        .route(
            "/bid",
            post(
                move |body: std::result::Result<Json<Value>, JsonRejection>| async move {
                    if !body.is_ok_and(|Json(request)| valid_bid(&request, &mode, &key)) {
                        bidder.rejected.store(true, Ordering::SeqCst);
                        return StatusCode::BAD_REQUEST;
                    }
                    bidder.bids.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                },
            ),
        );
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("should serve origin");
    });
    Ok(format!("http://{address}"))
}

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stages(log: &str) -> Vec<&str> {
    log.lines()
        .filter_map(|line| line.find("TS855 ").map(|i| &line[i..]))
        .collect()
}

fn verify_stages(rows: &[&str], step: usize, count: usize) -> bool {
    rows.len() == count * step
        && rows.iter().enumerate().all(|(i, row)| {
            let mut fields = row.split_whitespace().skip(1);
            fields.next().and_then(|s| s.parse().ok()) == Some(i % step + 1)
                && fields.clone().next().is_some()
                && fields.all(|field| {
                    field.split_once('=').is_some_and(|(name, nanos)| {
                        !name.is_empty() && nanos.parse::<u128>().is_ok()
                    })
                })
        })
}

async fn check_scripts(client: &Client, base: &str, scripts: &[String]) -> Result<()> {
    for src in scripts {
        let (path, version) = src.split_once("?v=").ok_or("missing script version")?;
        let module = path
            .strip_prefix("/static/tsjs=tsjs-")
            .and_then(|s| s.strip_suffix(".min.js"))
            .ok_or("unexpected script path")?;
        assert!(
            !module.is_empty() && module.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "should have a module name"
        );
        assert!(
            version.len() == 64 && version.bytes().all(|b| b.is_ascii_hexdigit()),
            "should have a SHA-256 version"
        );
        let response = client
            .get(format!("{base}{src}"))
            .header("accept-encoding", "identity")
            .send()
            .await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "should serve injected script"
        );
        assert!(
            header(response.headers(), "cache-control").is_some_and(|v| v.contains("immutable")),
            "should serve immutable JS"
        );
        assert_eq!(
            hex::encode(Sha256::digest(response.bytes().await?)),
            version,
            "should version served bytes"
        );
    }
    Ok(())
}

fn digest(file: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(file)?)))
}

async fn measure(file: &Path, reuse: bool, mode: &str, count: usize) -> Result<Value> {
    let dir = tempfile::tempdir()?;
    let key = SigningKey::generate(&mut OsRng);
    let counts = Arc::new(Counts::default());
    let origin = serve(mode, key.verifying_key(), &counts).await?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let base = format!("http://{address}");
    let manifest = configure(dir.path(), &origin, address, mode, &key).await?;
    let before = digest(file)?;
    let log = dir.path().join("viceroy.log");
    let output = File::create(&log)?;
    drop(listener);
    let mut server = ManagedChild(
        Command::new("viceroy")
            .current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", env::var("PATH")?)
            .env("FASTLY_KEY", "local-fixture")
            .arg("--addr")
            .arg(address.to_string())
            .arg("-C")
            .arg(manifest)
            .arg(file)
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()?,
    );
    let startup = Instant::now();
    while TcpStream::connect(address).is_err() {
        if server.0.try_wait()?.is_some() || startup.elapsed() > Duration::from_secs(150) {
            return Err("Viceroy did not start".into());
        }
        sleep(Duration::from_millis(50)).await;
    }
    let client = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    let selector =
        Selector::parse(r#"script[src^="/static/tsjs="]"#).expect("should parse script selector");
    let step = if reuse { 5 } else { 1 };
    let auction = matches!(mode, "signed" | "unsigned");
    let mut seen = HashSet::new();
    let mut guest = String::new();
    let mut scripts = None;
    let mut timings = Vec::new();
    let mut heaps = vec![BTreeSet::new(); step];
    let mut caches = Vec::new();
    for group in 0..count {
        let mut url = format!("{base}/article");
        if mode == "esi" {
            url.push_str(&format!("?group={group}"));
        }
        for (index, heap) in heaps.iter_mut().enumerate() {
            let mut request = client
                .get(&url)
                .header("accept-encoding", "identity")
                .header("sec-fetch-mode", "navigate")
                .header("sec-fetch-dest", "document")
                .header("accept", "text/html")
                .header(
                    "user-agent",
                    "Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Safari/605.1.15",
                );
            if mode == "bypass" {
                request = request.bearer_auth("fixture");
            }
            let (origins, bids) = counts.current()?;
            let start = Instant::now();
            let response = request.send().await?;
            let first = start.elapsed();
            let headers = response.headers().clone();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "should serve publisher page"
            );
            let body = response.bytes().await?;
            timings.push([
                first.as_secs_f64() * 1000.,
                start.elapsed().as_secs_f64() * 1000.,
            ]);
            let html = std::str::from_utf8(&body)?;
            assert!(
                html.split_once("measurement sentinel")
                    .is_some_and(|(_, tail)| tail.contains("</html>")),
                "should deliver complete HTML"
            );
            let urls = Html::parse_document(html)
                .select(&selector)
                .filter_map(|tag| tag.attr("src").map(str::to_owned))
                .collect::<Vec<_>>();
            assert!(
                urls.iter()
                    .any(|s| s.starts_with("/static/tsjs=tsjs-unified.min.js?v=")),
                "should inject unified JS"
            );
            if auction {
                assert!(
                    html.contains(r#"<script src="/integrations/prebid/bundle.js?v="#),
                    "should inject the external Prebid bundle"
                );
            }
            assert_eq!(
                &urls,
                scripts.get_or_insert_with(|| urls.clone()),
                "should keep injected versions stable"
            );
            let cache = header(&headers, "x-ts-template-cache");
            let expected = match mode {
                "esi" if index == 0 => Some("miss-stored"),
                "esi" => Some("hit"),
                "private" => Some("bypass-response"),
                "bypass" => Some("bypass-request"),
                _ => None,
            };
            assert_eq!(cache, expected, "should observe intended template path");
            if group == 0 {
                caches.push(expected.unwrap_or("null"));
            }
            assert_eq!(
                counts.current()?,
                (
                    origins + usize::from(cache != Some("hit")),
                    bids + usize::from(auction)
                ),
                "should reach expected origin and bidder"
            );
            let control = header(&headers, "cache-control").ok_or("missing cache control")?;
            assert!(
                control.contains("private") && control.contains("no-store"),
                "should keep metrics private"
            );
            assert!(
                check_guest(&headers, index + 1, &mut guest, &mut seen),
                "should observe uninterrupted guest sequence"
            );
            heap.insert(
                header(&headers, "x-ts-sandbox-heap-mib")
                    .ok_or("missing heap counter")?
                    .to_owned(),
            );
            sleep(Duration::from_millis(5)).await;
        }
    }
    let probes = env::var("EXPECT_STAGES").is_ok_and(|v| v == "1");
    let mut text = fs::read_to_string(&log)?;
    if probes {
        for _ in 0..100 {
            if stages(&text).len() >= timings.len() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
            text = fs::read_to_string(&log)?;
        }
    }
    let rows = stages(&text);
    assert!(
        if probes {
            verify_stages(&rows, step, count)
        } else {
            rows.is_empty()
        },
        "should match expected probe mode and ordinals"
    );
    let scripts = scripts.ok_or("missing scripts")?;
    check_scripts(&client, &base, &scripts).await?;
    let final_log = fs::read_to_string(&log)?;
    for error in [
        "application body failed after commitment",
        "routed response ended",
        "detached response body source failed",
    ] {
        assert!(!final_log.contains(error), "should complete delivery");
    }
    assert_eq!(digest(file)?, before, "should preserve Wasm");
    let groups = heaps
        .iter()
        .enumerate()
        .map(|(i, heap)| {
            let samples = timings.iter().skip(i).step_by(step);
            json!({
                "group": format!("{} {}", i+1, caches[i]),
                "headersMs": summary(samples.clone().map(|t| t[0])),
                "bodyMs": summary(samples.map(|t| t[1])),
                "heapMiB": heap,
            })
        })
        .collect::<Vec<_>>();
    let (origins, bids) = counts.current()?;
    Ok(json!({
        "digest":before, "mode":mode, "reuse":reuse, "origins":origins,
        "bids":bids, "scripts":scripts, "groups":groups, "timings":timings, "stages":rows,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let file = PathBuf::from(args.next().ok_or("expected Wasm path")?).canonicalize()?;
    let reuse = match args.next().as_deref() {
        Some("cold") => false,
        Some("reuse") => true,
        _ => return Err("expected cold or reuse".into()),
    };
    let mode = args.next().unwrap_or_else(|| "inline".to_owned());
    let count = args.next().as_deref().unwrap_or("30").parse()?;
    if count == 0
        || args.next().is_some()
        || !matches!(
            mode.as_str(),
            "inline" | "esi" | "signed" | "unsigned" | "private" | "bypass"
        )
    {
        return Err("expected a supported mode and a positive group count".into());
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let result = measure(&file, reuse, &mode, count).await?;
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &result)?;
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(instance: &str, ordinal: usize, builds: usize) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ts-sandbox-instance",
            instance.parse().expect("should parse instance"),
        );
        headers.insert("x-ts-sandbox-ordinal", ordinal.into());
        headers.insert("x-ts-sandbox-builds", builds.into());
        headers
    }

    #[test]
    fn requires_uninterrupted_reuse_and_a_new_instance_per_group() {
        let mut seen = HashSet::new();
        let mut guest = String::new();
        for ordinal in 1..=5 {
            assert!(
                check_guest(
                    &headers("first", ordinal, 1),
                    ordinal,
                    &mut guest,
                    &mut seen
                ),
                "should accept request {ordinal} in the same guest"
            );
        }
        for invalid in [
            headers("other", 2, 1),
            headers("first", 4, 1),
            headers("first", 2, 2),
            HeaderMap::new(),
        ] {
            assert!(
                !check_guest(&invalid, 2, &mut guest, &mut seen),
                "should reject interrupted or unverified reuse with {invalid:?}"
            );
        }
        for invalid in ["first", "", "unavailable"] {
            assert!(
                !check_guest(&headers(invalid, 1, 1), 1, &mut guest, &mut seen),
                "should reject a reused or missing guest ID {invalid:?}"
            );
        }
        assert!(
            check_guest(&headers("second", 1, 1), 1, &mut guest, &mut seen),
            "should allow a distinct guest to start the next group"
        );
    }

    #[test]
    fn reports_median_and_nearest_rank_p95() {
        assert_eq!(
            summary((1..=30).rev().map(f64::from)),
            json!({"n":30,"median":15.5,"p95":29.0}),
            "should average the middle pair and select rank 29 for p95"
        );
    }

    #[test]
    fn rejects_incomplete_or_malformed_probe_logs() {
        let rows = stages("TS855 1 geo=10\nTS855 2 geo=25\n");
        assert!(
            verify_stages(&rows, 2, 1),
            "should accept one complete two-request sequence"
        );
        assert!(
            !verify_stages(&rows, 5, 1),
            "should reject an incomplete five-request sequence"
        );
        assert!(
            !verify_stages(&rows, 1, 2),
            "should require ordinal one for each fresh guest"
        );
        assert!(
            !verify_stages(&["TS855 1 geo=bad"], 1, 1),
            "should reject a nonnumeric stage duration"
        );
    }

    #[tokio::test]
    async fn rejected_bid_is_not_hidden_by_a_retry() -> Result<()> {
        let counts = Arc::new(Counts::default());
        let key = SigningKey::generate(&mut OsRng);
        let origin = serve("unsigned", key.verifying_key(), &counts).await?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder().no_proxy().build()?;
        let url = format!("{origin}/bid");
        let invalid = client.post(&url).body("invalid").send().await?;
        assert!(
            invalid.status().is_client_error(),
            "should reject malformed bids"
        );
        let valid = client
            .post(url)
            .json(&json!({"ext":{"trusted_server":{}}}))
            .send()
            .await?;
        assert_eq!(
            valid.status(),
            StatusCode::NO_CONTENT,
            "should accept unsigned control"
        );
        assert!(
            counts.current().is_err(),
            "should retain evidence of rejected bid"
        );
        Ok(())
    }
}
