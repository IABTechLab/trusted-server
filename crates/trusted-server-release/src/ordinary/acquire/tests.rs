use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader, Cursor};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::*;
use crate::ordinary::run::tests::{artifacts, jobs, request};

const REPOSITORY: &str = "example-owner/example-server";
const BLOB: &str = "https://objects.example.com";
const AUTH: &str = "Bearer fictional-token";

struct Reply {
    url: String,
    authenticated: bool,
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Reply {
    fn api(path: &str, body: Vec<u8>) -> Self {
        Self {
            url: format!("{API_ORIGIN}/repos/{REPOSITORY}/actions/{path}"),
            authenticated: true,
            status: 200,
            headers: String::new(),
            body,
        }
    }

    fn redirect(id: u64, location: &str) -> Self {
        Self {
            status: 302,
            headers: format!("Location: {location}\r\n"),
            ..Self::api(&format!("artifacts/{id}/zip"), Vec::new())
        }
    }

    fn blob(id: u64, bytes: &[u8]) -> Self {
        Self {
            url: format!("{BLOB}/{id}?signature=fictional"),
            authenticated: false,
            status: 200,
            headers: String::new(),
            body: bytes.to_vec(),
        }
    }

    // Inspect the production request before routing to a local HTTP-only mock.
    // The real builder is HTTPS-only, and both paths use the real reqwest HTTP
    // response stream with redirects disabled.
    fn send(self, client: &Client, mut request: Request) -> reqwest::Result<Response> {
        assert_eq!(
            request.url().as_str(),
            self.url,
            "should use the fixed API or explicitly checked redirect"
        );
        assert_eq!(request.method(), Method::GET, "should only read");
        assert_eq!(
            request
                .headers()
                .get(AUTHORIZATION)
                .map(HeaderValue::as_bytes),
            self.authenticated.then_some(AUTH.as_bytes()),
            "should send credentials only to the API"
        );
        assert_eq!(
            request.headers().contains_key("X-GitHub-Api-Version"),
            self.authenticated,
            "should confine API headers to the API"
        );
        let within_limit = request.timeout().is_some_and(|timeout| {
            *timeout > Duration::ZERO
                && *timeout
                    <= if request.url().path().contains("/runs/") {
                        METADATA_LIMIT
                    } else {
                        ARCHIVE_LIMIT
                    }
        });
        assert!(within_limit, "should bound each actual request");

        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("should bind local HTTP mock");
        let address = listener.local_addr().expect("should get mock address");
        request
            .url_mut()
            .set_scheme("http")
            .expect("should set test scheme");
        request
            .url_mut()
            .set_host(Some("127.0.0.1"))
            .expect("should use loopback");
        request
            .url_mut()
            .set_port(Some(address.port()))
            .expect("should use test port");
        let worker = thread::spawn(move || {
            let (mut connection, _) = listener.accept().expect("should receive mock request");
            let mut reader = BufReader::new(&connection);
            let mut line = String::new();
            loop {
                line.clear();
                if reader
                    .read_line(&mut line)
                    .expect("should read request header")
                    == 0
                    || line == "\r\n"
                {
                    break;
                }
            }
            write!(
                connection,
                "HTTP/1.1 {} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n{}\r\n",
                self.status,
                self.body.len(),
                self.headers,
            )
            .expect("should write mock response headers");
            connection
                .write_all(&self.body)
                .expect("should write mock response body");
        });
        let result = client.execute(request);
        worker.join().expect("should complete local HTTP exchange");
        result
    }
}

fn mock_transport(
    queue: &RefCell<VecDeque<Reply>>,
) -> Transport<impl Fn(Request) -> reqwest::Result<Response> + '_> {
    let client = client_builder()
        .https_only(false)
        .build()
        .expect("should create HTTP client for local mock");
    Transport {
        authorization: HeaderValue::from_static(AUTH),
        deadline: Instant::now() + TRANSFER_LIMIT,
        retry_delays: [Duration::ZERO; 2],
        send: move |request| {
            queue
                .borrow_mut()
                .pop_front()
                .expect("should not issue an unplanned request")
                .send(&client, request)
        },
    }
}

fn metadata(path: &str, value: &Value) -> Reply {
    let mut raw = serde_json::to_vec_pretty(value).expect("should encode metadata");
    raw.push(b'\n');
    Reply::api(path, raw)
}

const JOBS: &str = "runs/42/attempts/1/jobs?per_page=100";
const ARTIFACTS: &str = "runs/42/artifacts?per_page=100";
const BODIES: [&[u8]; 4] = [
    b"archive A",
    b"observation A",
    b"archive B",
    b"observation B",
];

struct Fixture {
    _temporary: tempfile::TempDir,
    input: PathBuf,
    archives: PathBuf,
    replies: VecDeque<Reply>,
}

fn fixture() -> Fixture {
    let temporary = tempfile::tempdir().expect("should create fixture root");
    let root = fs::canonicalize(temporary.path()).expect("should resolve fixture root");
    let input = root.join("input");
    let archives = root.join("archives");
    fs::create_dir(&input).expect("should create metadata directory");

    let mut context = request();
    let mut artifacts = artifacts();
    for (index, (bytes, (role, kind))) in BODIES
        .iter()
        .zip([
            ("canonical", "artifact"),
            ("canonical", "observation"),
            ("reproduction", "artifact"),
            ("reproduction", "observation"),
        ])
        .enumerate()
    {
        let digest = hex::encode(Sha256::digest(bytes));
        context[role][format!("{kind}_digest")] = json!(digest);
        artifacts["artifacts"][index]["digest"] = json!(format!("sha256:{digest}"));
        artifacts["artifacts"][index]["size_in_bytes"] = json!(bytes.len());
    }
    fs::write(
        input.join("context.json"),
        serde_json::to_vec(&context).expect("should encode workflow context"),
    )
    .expect("should write workflow context");

    Fixture {
        _temporary: temporary,
        input,
        archives,
        replies: [metadata(JOBS, &jobs()), metadata(ARTIFACTS, &artifacts)].into(),
    }
}

#[test]
fn retains_raw_metadata_and_only_bound_archives_without_forwarding_credentials() {
    let mut fixture = fixture();
    let raw_jobs = fixture.replies[0].body.clone();
    let raw_artifacts = fixture.replies[1].body.clone();
    for (id, bytes) in (200..204).zip(BODIES) {
        let mut blob = Reply::blob(id, bytes);
        if id == 200 {
            blob.status = 503;
            fixture.replies.push_back(Reply::redirect(id, &blob.url));
            fixture.replies.push_back(blob);
            blob = Reply::blob(id, bytes);
        }
        fixture.replies.push_back(Reply::redirect(id, &blob.url));
        fixture.replies.push_back(blob);
    }
    let queue = RefCell::new(fixture.replies);
    acquire(
        &fixture.input,
        &fixture.archives,
        REPOSITORY,
        42,
        1,
        &mock_transport(&queue),
    )
    .expect("should acquire the four bound archives");
    assert!(
        queue.borrow().is_empty(),
        "should use the exact request sequence"
    );
    for (name, bytes) in [("jobs.json", raw_jobs), ("artifacts.json", raw_artifacts)] {
        assert_eq!(
            fs::read(fixture.input.join(name)).expect("should read retained raw response"),
            bytes,
            "should preserve metadata JSON bytes without conversion"
        );
    }
    for (name, expected) in ARCHIVES.into_iter().zip(BODIES) {
        let path = fixture.archives.join(name);
        assert_eq!(
            fs::read(&path).expect("should read bound archive"),
            expected
        );
        assert_eq!(
            fs::metadata(path)
                .expect("should read archive metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "should keep archive files private"
        );
    }
}

#[test]
fn retains_duplicate_keys_for_rust_to_reject_without_downloading_an_archive() {
    let mut fixture = fixture();
    fixture.replies[0]
        .body
        .splice(1..1, b"\"total_count\":2,".iter().copied());
    let raw_jobs = fixture.replies[0].body.clone();
    let queue = RefCell::new(fixture.replies);
    assert!(
        acquire(
            &fixture.input,
            &fixture.archives,
            REPOSITORY,
            42,
            1,
            &mock_transport(&queue)
        )
        .is_err(),
        "should pass raw duplicate keys to the strict binding parser"
    );
    assert!(queue.borrow().is_empty(), "should stop after metadata");
    assert!(
        !fixture.archives.exists(),
        "should leave no archive directory"
    );
    assert_eq!(
        fs::read(fixture.input.join("jobs.json")).expect("should read raw job response"),
        raw_jobs,
        "should never silently normalize away duplicate keys"
    );
}

#[test]
fn refuses_invalid_or_ambiguous_redirects_and_never_follows_a_blob_redirect() {
    let temporary = tempfile::tempdir().expect("should create archive destination");
    let destination = temporary.path().join("canonical.zip");
    let archive = Archive {
        id: 200,
        name: "fictional-archive".to_owned(),
        size: 1,
        sha256: "a".repeat(64),
    };
    let blob = Reply::blob(200, b"X");
    for location in [
        "/relative",
        "http://objects.example.com/path",
        "https://fictional:credential@objects.example.com/path",
        "https://objects.example.com:8443/path",
        "https://objects.example.com/path#fragment",
    ] {
        let queue = RefCell::new([Reply::redirect(200, location)].into());
        let error = mock_transport(&queue)
            .archive(REPOSITORY, &archive, Role::ArtifactArchive, &destination)
            .expect_err("should reject invalid archive redirect");
        assert!(
            format!("{error:?}").contains("redirect rejected"),
            "should reject the redirect before making a blob request"
        );
    }

    let mut duplicate = Reply::redirect(200, &blob.url);
    duplicate.headers += "Location: https://second.example.com/path\r\n";
    let queue = RefCell::new([duplicate].into());
    let error = mock_transport(&queue)
        .archive(REPOSITORY, &archive, Role::ArtifactArchive, &destination)
        .expect_err("should reject two redirect locations");
    assert!(format!("{error:?}").contains("single redirect"));

    let mut redirected_blob = blob;
    redirected_blob.status = 302;
    redirected_blob.headers = "Location: https://second.example.com/path\r\n".to_owned();
    let queue = RefCell::new([Reply::redirect(200, &redirected_blob.url), redirected_blob].into());
    let error = mock_transport(&queue)
        .archive(REPOSITORY, &archive, Role::ArtifactArchive, &destination)
        .expect_err("should reject a second redirect");
    assert!(format!("{error:?}").contains("unexpected HTTP status"));
    assert!(
        queue.borrow().is_empty(),
        "should reach the blob's terminal response"
    );
    assert!(
        !destination.exists(),
        "should retain no blob on redirect failure"
    );
}

#[test]
fn rolls_back_archives_on_a_later_digest_failure() {
    let mut fixture = fixture();
    let blob = Reply::blob(200, BODIES[0]);
    fixture.replies.push_back(Reply::redirect(200, &blob.url));
    fixture.replies.push_back(blob);
    let next = Reply::blob(201, b"observation X");
    assert_eq!(
        next.body.len(),
        BODIES[1].len(),
        "should reach digest comparison after the size check"
    );
    fixture.replies.push_back(Reply::redirect(201, &next.url));
    fixture.replies.push_back(next);
    let queue = RefCell::new(fixture.replies);
    let error = acquire(
        &fixture.input,
        &fixture.archives,
        REPOSITORY,
        42,
        1,
        &mock_transport(&queue),
    )
    .expect_err("should reject same-size corrupt blob");
    let diagnostic = format!("{error:?}");
    assert!(diagnostic.contains("digest or size mismatch"));
    assert!(
        !diagnostic.contains("signature=") && !diagnostic.contains(AUTH),
        "should avoid credentials in diagnostics"
    );
    assert!(
        queue.borrow().is_empty(),
        "should stop at the failed transfer"
    );
    assert!(
        !fixture.archives.exists(),
        "should remove earlier archive on failure"
    );
}

#[test]
fn refuses_oversized_or_expired_streams_before_writing_over_budget() {
    let mut bytes = Cursor::new(b"four");
    let mut written = Vec::new();
    let error = read_stream(
        &mut bytes,
        3,
        Instant::now() + Duration::from_secs(1),
        |chunk| {
            written.extend_from_slice(chunk);
            Ok(())
        },
    )
    .expect_err("should reject bytes beyond the bound");
    assert!(format!("{error:?}").contains("exceeds its byte limit"));
    assert!(written.len() <= 3, "should not write excess bytes");

    let error = read_stream(&mut Cursor::new(b"one"), 3, Instant::now(), |_| {
        panic!("should not retain bytes after deadline")
    })
    .expect_err("should reject an expired deadline");
    assert!(format!("{error:?}").contains("deadline exhausted"));
}
