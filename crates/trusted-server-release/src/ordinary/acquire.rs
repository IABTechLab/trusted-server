//! Read-only transport for the exact ordinary archives bound to the current run.

use std::env;
use std::fs::{self, DirBuilder};
use std::io::{self, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use error_stack::Report;
use reqwest::blocking::{Client, ClientBuilder, Request, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, LOCATION};
use reqwest::{Method, StatusCode, Url};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use super::commands::{ARCHIVES, bind, directory};
use super::root;
use super::run::{Archive, positive, repository};
use crate::documents::Role;
use crate::error::ReleaseError;

const API_ORIGIN: &str = "https://api.github.com"; // allow-domain: api.github.com
const TRANSFER_LIMIT: Duration = Duration::from_secs(300);
const METADATA_LIMIT: Duration = Duration::from_secs(10);
const ARCHIVE_LIMIT: Duration = Duration::from_secs(60);
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

type TransferError = Report<ReleaseError>;

/// Acquires the four exact current-run archives through read-only authenticated GETs.
///
/// # Errors
///
/// Refuses invalid run identity or destinations, unbound artifact IDs, unsafe
/// redirects, responses outside the byte and time bounds, and persistence or
/// digest failures. No API credential is sent to a blob destination.
pub(crate) fn acquire_transfers(input: &Path, archives: &Path) -> Result<(), TransferError> {
    let repository = env::var("GITHUB_REPOSITORY")
        .ok()
        .filter(|value| repository(value))
        .ok_or_else(|| rejected("ordinary repository identity is missing or invalid"))?;
    let run = github_id("GITHUB_RUN_ID")?;
    let attempt = github_id("GITHUB_RUN_ATTEMPT")?;
    let token = env::var("GH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| rejected("ordinary read-only API credential is missing"))?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| rejected("ordinary read-only API credential is invalid"))?;
    authorization.set_sensitive(true);

    let client = client_builder()
        .build()
        .map_err(|_| rejected("ordinary HTTPS client could not be initialized"))?;
    let transport = Transport {
        authorization,
        deadline: Instant::now() + TRANSFER_LIMIT,
        retry_delays: RETRY_DELAYS,
        send: |request| client.execute(request),
    };
    acquire(input, archives, &repository, run, attempt, &transport)
}

fn github_id(name: &str) -> Result<u64, TransferError> {
    env::var(name)
        .ok()
        .and_then(|value| {
            value
                .parse()
                .ok()
                .filter(|&id: &u64| positive(id) && value == id.to_string())
        })
        .ok_or_else(|| rejected("ordinary run identity is missing or invalid"))
}

fn client_builder() -> ClientBuilder {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .retry(reqwest::retry::never())
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .user_agent("trusted-server-release")
}

fn acquire(
    input: &Path,
    archives: &Path,
    repository: &str,
    run: u64,
    attempt: u64,
    transport: &Transport<impl Fn(Request) -> reqwest::Result<Response>>,
) -> Result<(), TransferError> {
    directory(input)?;
    let parent = archives
        .parent()
        .filter(|_| archives.to_str().is_some_and(root))
        .ok_or_else(|| rejected("ordinary archive destination is invalid"))?;
    directory(parent)?;

    let scope = format!("/repos/{repository}/actions/runs/{run}");
    for (name, path) in [
        (
            "jobs.json",
            format!("{scope}/attempts/{attempt}/jobs?per_page=100"),
        ),
        ("artifacts.json", format!("{scope}/artifacts?per_page=100")),
    ] {
        transport.metadata(&path, &input.join(name))?;
    }

    let bindings = bind(input)?;
    let context = bindings.context();
    if context.repository != repository || context.run_id != run || context.run_attempt != attempt {
        return Err(rejected(
            "ordinary transfer context disagrees with the current run",
        ));
    }

    let [canonical, reproduction] = bindings.builds();
    let bound = [
        (&canonical.artifact, Role::ArtifactArchive),
        (&canonical.observation, Role::ObservationArchive),
        (&reproduction.artifact, Role::ArtifactArchive),
        (&reproduction.observation, Role::ObservationArchive),
    ];
    DirBuilder::new()
        .mode(0o700)
        .create(archives)
        .map_err(|error| disk_error("could not create private archive directory", error))?;
    let result = bound
        .into_iter()
        .zip(ARCHIVES)
        .try_for_each(|((archive, role), name)| {
            transport.archive(repository, archive, role, &archives.join(name))
        });
    if result.is_err() {
        // Only this invocation created this private directory.
        let _ = fs::remove_dir_all(archives);
    }
    result
}

struct Transport<F> {
    authorization: HeaderValue,
    deadline: Instant,
    retry_delays: [Duration; 2],
    send: F,
}

impl<F> Transport<F>
where
    F: Fn(Request) -> reqwest::Result<Response>,
{
    fn metadata(&self, path: &str, destination: &Path) -> Result<(), TransferError> {
        let (mut response, deadline) = self.retry(|| {
            let deadline = self.attempt_deadline(METADATA_LIMIT);
            let response = self.api_get(path, deadline)?;
            Ok((expected(response, StatusCode::OK)?, deadline))
        })?;
        let mut file = stage(destination)?;
        read_stream(&mut response, Role::Metadata.limit(), deadline, |chunk| {
            file.write_all(chunk)
                .map_err(|error| disk_error("could not write ordinary metadata", error))
        })?;
        persist(file, destination, deadline)
    }

    fn archive(
        &self,
        repository: &str,
        archive: &Archive,
        role: Role,
        destination: &Path,
    ) -> Result<(), TransferError> {
        if archive.size > role.limit() {
            return Err(rejected("ordinary archive exceeds its role byte limit"));
        }
        let path = format!("/repos/{repository}/actions/artifacts/{}/zip", archive.id);
        let (mut response, deadline) = self.retry(|| {
            // Each retry starts with a fresh, short-lived signed redirect. Both
            // requests share one deadline. There is no retry of a failed body.
            let deadline = self.attempt_deadline(ARCHIVE_LIMIT);
            let redirect = expected(self.api_get(&path, deadline)?, StatusCode::FOUND)?;
            let url = blob_url(&redirect)?;
            drop(redirect);
            let request = Request::new(Method::GET, url);
            Ok((
                expected(self.get(request, deadline)?, StatusCode::OK)?,
                deadline,
            ))
        })?;

        let mut file = stage(destination)?;
        let mut digest = Sha256::new();
        let size = read_stream(&mut response, archive.size, deadline, |chunk| {
            digest.update(chunk);
            file.write_all(chunk)
                .map_err(|error| disk_error("could not write ordinary archive", error))
        })?;
        if size != archive.size || hex::encode(digest.finalize()) != archive.sha256 {
            return Err(rejected("ordinary archive digest or size mismatch"));
        }
        persist(file, destination, deadline)
    }

    fn api_get(&self, path: &str, deadline: Instant) -> Result<Response, ReadFailure> {
        let url = Url::parse(&format!("{API_ORIGIN}{path}"))
            .map_err(|_| rejected("ordinary API route is invalid"))?;
        let mut request = Request::new(Method::GET, url);
        let headers = request.headers_mut();
        headers.insert(AUTHORIZATION, self.authorization.clone());
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );
        self.get(request, deadline)
    }

    fn get(&self, mut request: Request, deadline: Instant) -> Result<Response, ReadFailure> {
        *request.timeout_mut() = Some(remaining(deadline).map_err(ReadFailure::Retry)?);
        // Client errors may contain the signed URL. Use a fixed diagnostic.
        (self.send)(request).map_err(|_| {
            ReadFailure::Retry(rejected("ordinary read-only request did not complete"))
        })
    }

    fn attempt_deadline(&self, duration: Duration) -> Instant {
        self.deadline.min(Instant::now() + duration)
    }

    fn retry<T>(
        &self,
        mut operation: impl FnMut() -> Result<T, ReadFailure>,
    ) -> Result<T, TransferError> {
        let mut delays = self.retry_delays.into_iter();
        loop {
            remaining(self.deadline)?;
            match operation() {
                Ok(result) => return Ok(result),
                Err(ReadFailure::Terminal(error)) => return Err(error),
                Err(ReadFailure::Retry(error)) => {
                    let Some(delay) = delays.next() else {
                        return Err(error);
                    };
                    if remaining(self.deadline)? <= delay {
                        return Err(rejected("ordinary transfer deadline exhausted"));
                    }
                    thread::sleep(delay);
                }
            }
        }
    }
}

enum ReadFailure {
    Retry(TransferError),
    Terminal(TransferError),
}

impl From<TransferError> for ReadFailure {
    fn from(error: TransferError) -> Self {
        Self::Terminal(error)
    }
}

fn expected(response: Response, wanted: StatusCode) -> Result<Response, ReadFailure> {
    let received = response.status();
    if received == wanted {
        return Ok(response);
    }
    let error = rejected("ordinary read-only endpoint returned an unexpected HTTP status")
        .attach(received.as_u16());
    if received == StatusCode::TOO_MANY_REQUESTS || received.is_server_error() {
        Err(ReadFailure::Retry(error))
    } else {
        Err(ReadFailure::Terminal(error))
    }
}

fn blob_url(response: &Response) -> Result<Url, TransferError> {
    let mut values = response.headers().get_all(LOCATION).iter();
    let location = values
        .next()
        .filter(|_| values.next().is_none())
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| rejected("ordinary archive API did not return a single redirect"))?;
    if !location.starts_with("https://") {
        return Err(rejected("ordinary archive redirect rejected"));
    }
    Url::parse(location)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.fragment().is_none()
        })
        .ok_or_else(|| rejected("ordinary archive redirect rejected"))
}

fn read_stream(
    response: &mut impl io::Read,
    limit: u64,
    deadline: Instant,
    mut retain: impl FnMut(&[u8]) -> Result<(), TransferError>,
) -> Result<u64, TransferError> {
    let mut buffer = [0u8; 16 * 1024];
    let mut total = 0;
    loop {
        remaining(deadline)?;
        let count = response
            .read(&mut buffer)
            .map_err(|_| rejected("ordinary response body failed its bounded read"))?;
        remaining(deadline)?;
        if count == 0 {
            return Ok(total);
        }
        total += count as u64;
        if total > limit {
            return Err(rejected("ordinary response exceeds its byte limit"));
        }
        retain(&buffer[..count])?;
    }
}

fn stage(destination: &Path) -> Result<NamedTempFile, TransferError> {
    let parent = destination
        .parent()
        .ok_or_else(|| rejected("ordinary transfer destination is invalid"))?;
    NamedTempFile::new_in(parent)
        .map_err(|error| disk_error("could not stage ordinary transfer output", error))
}

fn persist(
    file: NamedTempFile,
    destination: &Path,
    deadline: Instant,
) -> Result<(), TransferError> {
    file.as_file()
        .sync_all()
        .map_err(|error| disk_error("could not sync ordinary transfer output", error))?;
    remaining(deadline)?;
    file.persist_noclobber(destination)
        .map_err(|error| disk_error("could not persist ordinary transfer output", error.error))?;
    Ok(())
}

fn remaining(deadline: Instant) -> Result<Duration, TransferError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| rejected("ordinary transfer deadline exhausted"))
}

fn rejected(message: &'static str) -> TransferError {
    Report::new(ReleaseError::Transfer).attach(message)
}

fn disk_error(message: &'static str, error: io::Error) -> TransferError {
    rejected(message).attach(error)
}

#[cfg(test)]
mod tests;
