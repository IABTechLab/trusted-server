pub mod axum;
pub mod cloudflare;
pub mod fastly;

use crate::common::runtime::{RuntimeEnvironment, TestError, TestResult};
use error_stack::Report;
use std::time::Duration;

/// Runtime factory function type — avoids trait object static initialization issues.
type RuntimeFactory = fn() -> Box<dyn RuntimeEnvironment>;

/// Registry of all supported runtime environments.
///
/// Uses function pointers instead of `&[&dyn RuntimeEnvironment]` because trait
/// objects cannot be constructed in `const` context for types with non-trivial
/// constructors.
///
/// # Adding a new runtime
///
/// 1. Create `tests/environments/<platform>.rs`
/// 2. Implement [`RuntimeEnvironment`] trait
/// 3. Add factory closure here
pub static RUNTIME_ENVIRONMENTS: &[RuntimeFactory] = &[
    || Box::new(fastly::FastlyViceroy),
    || Box::new(axum::AxumDevServer),
    || Box::new(cloudflare::CloudflareWorkers),
];

/// Readiness polling configuration for runtimes and frontend containers.
pub(crate) struct ReadyCheckOptions {
    pub(crate) max_attempts: usize,
    pub(crate) interval: Duration,
    pub(crate) timeout_error: TestError,
    pub(crate) timeout_message: String,
}

/// Find an available TCP port for the runtime to bind to.
///
/// Binds to port 0, which asks the OS to assign a random available port,
/// then immediately closes the listener and returns the assigned port.
///
/// # Known limitation — TOCTOU race
///
/// There is an inherent time-of-check/time-of-use (TOCTOU) race between
/// closing the probe listener here and the caller binding the port. Another
/// process can claim the port in that window. In practice the window is
/// negligible — integration tests run with `--test-threads=1` and no other
/// test process competes for ports — but a flake is theoretically possible
/// on heavily loaded CI runners. If the spawn call returns an address-in-use
/// error, the caller should retry with a freshly allocated port.
///
/// # Errors
///
/// Returns [`TestError::NoPortAvailable`] if no port can be allocated.
pub fn find_available_port() -> TestResult<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|_| Report::new(TestError::NoPortAvailable))?;

    let port = listener
        .local_addr()
        .map_err(|_| Report::new(TestError::NoPortAvailable))?
        .port();

    Ok(port)
}

/// Selects application startup readiness or frontend-origin availability.
#[derive(Clone, Copy)]
pub(crate) enum ReadyTarget<'a> {
    Application,
    Origin(&'a str),
}

/// Requires a direct HTTP 200 from the application's fixed readiness endpoint.
///
/// # Errors
///
/// Returns [`TestError::RuntimeNotReady`] after 30 attempts with 500ms intervals.
pub fn wait_for_ready(base_url: &str) -> TestResult<()> {
    wait_for_http_ready(
        base_url,
        ReadyTarget::Application,
        ReadyCheckOptions {
            max_attempts: 30,
            interval: Duration::from_millis(500),
            timeout_error: TestError::RuntimeNotReady,
            timeout_message: format!("Runtime at {base_url} not ready after 15s"),
        },
    )
}

/// Polls the selected target without treating origin redirects as application readiness.
///
/// # Errors
///
/// Returns the configured error if the client cannot be built or the target never becomes ready.
pub(crate) fn wait_for_http_ready(
    base_url: &str,
    target: ReadyTarget<'_>,
    options: ReadyCheckOptions,
) -> TestResult<()> {
    let (path, redirects) = match target {
        ReadyTarget::Application => ("/ready", reqwest::redirect::Policy::none()),
        ReadyTarget::Origin(path) => (path, reqwest::redirect::Policy::limited(10)),
    };
    let client = match reqwest::blocking::Client::builder()
        .redirect(redirects)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return Err(Report::new(options.timeout_error).attach(error.to_string()));
        }
    };
    let url = format!("{base_url}{path}");
    for _ in 0..options.max_attempts {
        if let Ok(response) = client.get(&url).send()
            && match target {
                ReadyTarget::Application => response.status().as_u16() == 200,
                ReadyTarget::Origin(_) => response.status().is_success(),
            }
        {
            return Ok(());
        }
        std::thread::sleep(options.interval);
    }
    Err(Report::new(options.timeout_error).attach(options.timeout_message))
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn check(status: u16, application: bool) -> (bool, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("should bind fixture");
        listener
            .set_nonblocking(true)
            .expect("should configure listener");
        let address = listener.local_addr().expect("should read fixture address");
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_stopped = Arc::clone(&stopped);
        let server_requests = Arc::clone(&requests);
        let server = thread::spawn(move || {
            while !server_stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut connection, _)) => {
                        connection
                            .set_nonblocking(false)
                            .expect("should configure fixture connection");
                        connection
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .expect("should bound fixture read");
                        let mut input = [0; 4096];
                        let size = connection.read(&mut input).expect("should read request");
                        let request = String::from_utf8_lossy(&input[..size]);
                        let path = request
                            .split_whitespace()
                            .nth(1)
                            .expect("should have request path");
                        server_requests
                            .lock()
                            .expect("should lock requests")
                            .push(path.to_owned());
                        let response_status = if path == "/landing" { 200 } else { status };
                        write!(connection, "HTTP/1.1 {response_status} Fixture\r\nLocation: /landing\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").expect("should write response");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(error) => panic!("should accept fixture request: {error}"),
                }
            }
        });
        let result = wait_for_http_ready(
            &format!("http://{address}"),
            if application {
                ReadyTarget::Application
            } else {
                ReadyTarget::Origin("/")
            },
            ReadyCheckOptions {
                max_attempts: 1,
                interval: Duration::ZERO,
                timeout_error: TestError::RuntimeNotReady,
                timeout_message: "fixture unavailable".to_owned(),
            },
        );
        stopped.store(true, Ordering::SeqCst);
        server.join().expect("should join fixture");
        let paths = requests.lock().expect("should lock requests").clone();
        (result.is_ok(), paths)
    }

    #[test]
    fn readiness_requires_direct_application_200_but_allows_origin_redirects() {
        assert_eq!(
            check(200, true),
            (true, vec!["/ready".to_owned()]),
            "should accept direct application readiness"
        );
        assert_eq!(
            check(302, true),
            (false, vec!["/ready".to_owned()]),
            "should reject redirect without requesting its destination"
        );
        assert_eq!(
            check(302, false),
            (true, vec!["/".to_owned(), "/landing".to_owned()]),
            "should follow origin redirects"
        );
        assert!(
            !check(204, true).0,
            "should reject application status other than 200"
        );
        assert!(
            check(204, false).0,
            "should accept successful origin status"
        );
    }
}
