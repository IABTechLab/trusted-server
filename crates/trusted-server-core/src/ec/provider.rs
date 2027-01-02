//! Identity provider interface (spec §7).
//!
//! Providers are pure: they build a lookup request and parse its response.
//! They never perform HTTP, KV, cookie or clock work; the coordinator in
//! [`crate::ec::coordinator`] executes requests and applies consent,
//! transport, validation, expiry and persistence policy.
//!
//! Provider implementations live in the `trusted-server-identity-providers`
//! crate, which depends on core; core never depends on it.

use core::fmt;
use std::borrow::Cow;
use std::collections::HashSet;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use error_stack::{Report, ResultExt as _};
use serde::Deserialize as _;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::consent::ConsentContext;
use crate::ec::eid_types::{ProviderId, SourceDomain, UnixSeconds};
use crate::ec::kv_types::{KvEid, KvEntry};
use crate::ec::registry::PartnerRegistry;
use crate::error::TrustedServerError;
use crate::settings::{Ec, IdentityProviderConfig, ProviderSecrets};

/// Builds lookup requests and parses lookup responses for one identity provider.
///
/// Implementations must not perform I/O or read the clock; the coordinator
/// executes requests and applies consent, transport, validation, expiry and
/// persistence policy. Coordinators are built once and shared for the
/// application's lifetime, so implementations are `Send + Sync`.
pub trait IdentityProvider: Send + Sync {
    /// Describes which sources and EID shapes this provider can return.
    fn capabilities(&self) -> &ProviderCapabilities;

    /// Builds the lookup request for the given due sources.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::NoLookup`] when the provider makes no lookup
    /// for this request, for example a kind that only reads cookies or one
    /// missing a per-request input such as a routable client IP, and
    /// [`ProviderError::Request`] when the input cannot form a request.
    fn build_request(
        &self,
        lookup: &LookupInput<'_>,
    ) -> Result<ProviderRequest, Report<ProviderError>>;

    /// Parses a provider response, borrowing from its body.
    ///
    /// A `404` is reported as no match before this is called; every other
    /// status, `204` included, is handed to the provider, which decides
    /// whether it means no match, an opt-out or an error.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::InvalidResponse`] when the body cannot be
    /// parsed at all. Individually malformed entries are returned and dropped
    /// by the coordinator's validation, not reported as an error.
    fn parse_response<'body>(
        &self,
        response: ProviderResponse<'body>,
    ) -> Result<LookupOutcome<'body>, Report<ProviderError>>;

    /// Creates IDs for due sources without a lookup, for a provider whose
    /// IDs the operator owns rather than a vendor server.
    ///
    /// Runs when a source is due. A returned entry goes through the same
    /// validation and write plan as a lookup result, and no request is built.
    /// The default creates nothing.
    fn generate(&self, lookup: &LookupInput<'_>) -> Option<Vec<ProviderEid<'static>>> {
        let _ = lookup;
        None
    }

    /// Reads IDs from the vendor's own first-party cookies on the request.
    ///
    /// Runs on every consented navigation, before the due check, so a
    /// changed cookie or an opt-out is noticed even while the provider's
    /// sources hold live UIDs. Returned entries go through the same
    /// validation, consent gates and write plan as lookup results, and a
    /// kept UID makes the provider skip its lookup for this navigation.
    /// [`CookieRead::OptedOut`] skips the lookup and removes the provider's
    /// stored UIDs. The default reads nothing.
    fn read_request_cookies<'cookie>(
        &self,
        cookies: RequestCookies<'cookie>,
    ) -> CookieRead<'cookie> {
        let _ = cookies;
        CookieRead::Absent
    }

    /// Whether `source`'s IDs must not be collected or kept where GDPR applies.
    ///
    /// Where the visitor's jurisdiction is GDPR, the coordinator neither looks
    /// up nor stores an excluded source and removes the UIDs the row holds for
    /// it. A provider whose every source is excluded is skipped entirely: its
    /// cookies are not read and no lookup is made. The default excludes
    /// nothing.
    fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
        let _ = source;
        false
    }

    /// Whether a stored UID that outlives the one a result carries is kept
    /// over the result's.
    ///
    /// For a provider that refreshes its IDs server side, a refresh updates
    /// the row but not the browser's cookie, so the next navigation's older
    /// cookie would otherwise roll the refreshed UID back. When this returns
    /// `true`, a cookie UID whose absolute expiry is earlier than a live
    /// stored UID's is ignored; a cookie opt-out still wins. The write
    /// planner applies the same rule to every result of the provider against
    /// the row it writes, so a request that stored a fresher UID while the
    /// lookup was in flight is not rolled back. The default always takes the
    /// result.
    fn keeps_fresher_stored_uids(&self) -> bool {
        false
    }

    /// Whether a live stored UID is kept over any UID a cookie carries.
    ///
    /// For a publisher first-party ID such as `SharedID`, the stored value
    /// wins over a different browser value and the response writes it back.
    /// When this returns `true`, a cookie UID for a source the row holds a
    /// live UID for is ignored; a cookie opt-out still wins. The default
    /// always takes the cookie.
    fn keeps_stored_uids(&self) -> bool {
        false
    }

    /// Whether this provider's request carries the EC ID.
    ///
    /// A provider that does not send it may run on the navigation that mints
    /// the EC, before the EC's row exists: a failed row write then exposes
    /// nothing. The default is `true`, so a provider runs on a minted EC only
    /// when it opts out.
    fn sends_ec_id(&self) -> bool {
        true
    }

    /// Where this provider's hashed email sits in the publisher's status
    /// response (spec §8.7); `None` when it uses none.
    ///
    /// The coordinator calls the status endpoint only for providers that
    /// return a path, and passes the value it finds there in
    /// [`LookupInput::hashed_email`]. The default is `None`.
    fn hashed_email_path(&self) -> Option<&HashedEmailPath> {
        None
    }
}

impl<P: IdentityProvider + ?Sized> IdentityProvider for Box<P> {
    fn capabilities(&self) -> &ProviderCapabilities {
        (**self).capabilities()
    }

    fn build_request(
        &self,
        lookup: &LookupInput<'_>,
    ) -> Result<ProviderRequest, Report<ProviderError>> {
        (**self).build_request(lookup)
    }

    fn parse_response<'body>(
        &self,
        response: ProviderResponse<'body>,
    ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
        (**self).parse_response(response)
    }

    fn generate(&self, lookup: &LookupInput<'_>) -> Option<Vec<ProviderEid<'static>>> {
        (**self).generate(lookup)
    }

    fn sends_ec_id(&self) -> bool {
        (**self).sends_ec_id()
    }

    fn read_request_cookies<'cookie>(
        &self,
        cookies: RequestCookies<'cookie>,
    ) -> CookieRead<'cookie> {
        (**self).read_request_cookies(cookies)
    }

    fn excluded_where_gdpr_applies(&self, source: &SourceDomain) -> bool {
        (**self).excluded_where_gdpr_applies(source)
    }

    fn keeps_fresher_stored_uids(&self) -> bool {
        (**self).keeps_fresher_stored_uids()
    }

    fn keeps_stored_uids(&self) -> bool {
        (**self).keeps_stored_uids()
    }

    fn hashed_email_path(&self) -> Option<&HashedEmailPath> {
        (**self).hashed_email_path()
    }
}

/// What a provider found in the vendor's own first-party cookies.
#[derive(Debug)]
pub enum CookieRead<'cookie> {
    /// The cookies hold IDs.
    Found(Vec<ProviderEid<'cookie>>),
    /// The cookies record that the user opted out of the vendor.
    OptedOut,
    /// The cookies hold no usable ID and no opt-out.
    Absent,
}

impl<'cookie> CookieRead<'cookie> {
    /// The IDs found, or `None` for an opt-out or no ID.
    #[must_use]
    pub fn into_found(self) -> Option<Vec<ProviderEid<'cookie>>> {
        match self {
            Self::Found(eids) => Some(eids),
            Self::OptedOut | Self::Absent => None,
        }
    }
}

impl<'cookie> From<Option<Vec<ProviderEid<'cookie>>>> for CookieRead<'cookie> {
    fn from(eids: Option<Vec<ProviderEid<'cookie>>>) -> Self {
        eids.map_or(Self::Absent, Self::Found)
    }
}

/// The request's `Cookie` header, lent to providers that read their own
/// first-party cookies.
///
/// It also carries the request time, so a provider judges a cookie's stated
/// expiry against the navigation's one clock reading rather than its own.
/// Its `Debug` output names the cookies but never prints their values.
#[derive(Clone, Copy)]
pub struct RequestCookies<'a> {
    header: &'a str,
    now: UnixSeconds,
    gdpr_applies: bool,
}

impl Default for RequestCookies<'_> {
    fn default() -> Self {
        Self::new("")
    }
}

impl core::fmt::Debug for RequestCookies<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_list()
            .entries(
                self.header
                    .split(';')
                    .filter_map(|pair| pair.split_once('='))
                    .map(|(name, _)| name.trim()),
            )
            .finish()
    }
}

impl<'a> RequestCookies<'a> {
    /// Wraps a `Cookie` header value (pairs separated by `;`).
    #[must_use]
    pub fn new(header: &'a str) -> Self {
        Self {
            header,
            now: UnixSeconds::new(0),
            gdpr_applies: false,
        }
    }

    /// The same cookies, for a request where GDPR does or does not apply.
    ///
    /// The coordinator sets it from the request consent's EU TCF signal
    /// ([`crate::consent::types::ConsentContext::gdpr_applies`]), for readers
    /// whose cookie writers stay off where GDPR applies. That signal is
    /// present whenever a TC string is, so it is broader than the visitor's
    /// detected jurisdiction, which decides the sources a provider excludes
    /// where GDPR applies.
    #[must_use]
    pub fn where_gdpr_applies(self, gdpr_applies: bool) -> Self {
        Self {
            gdpr_applies,
            ..self
        }
    }

    /// The whole `Cookie` header, as the request carried it.
    pub(crate) fn header(&self) -> &'a str {
        self.header
    }

    /// Whether GDPR applies to the request.
    #[must_use]
    pub fn gdpr_applies(&self) -> bool {
        self.gdpr_applies
    }

    /// The same cookies, read at request time `now`.
    ///
    /// The coordinator sets it before handing the cookies to a provider.
    #[must_use]
    pub fn at(self, now: UnixSeconds) -> Self {
        Self { now, ..self }
    }

    /// The request time the cookies are read at.
    #[must_use]
    pub fn now(&self) -> UnixSeconds {
        self.now
    }

    /// Returns whether cookie `name` is present, including an empty value.
    ///
    /// Presence-only opt-out markers must not use [`Self::get`], which skips
    /// empty values.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::ec::provider::RequestCookies;
    /// assert!(RequestCookies::new("optout=").contains("optout"));
    /// ```
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.header
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .any(|(key, _)| key.trim() == name)
    }

    /// Returns the first non-empty value of cookie `name`, undecoded and
    /// unquoted.
    ///
    /// Empty values are skipped, so an empty duplicate (another path or
    /// domain) does not hide a later value; a name with only empty values
    /// reads as absent.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.get_all(name).next()
    }

    /// Every non-empty value of the cookie `name`, in header order.
    ///
    /// A request can carry several cookies with one name (set on different
    /// paths or domains); opt-out checks must look at all of them.
    pub fn get_all<'name>(&self, name: &'name str) -> impl Iterator<Item = &'a str> + 'name
    where
        'a: 'name,
    {
        self.header
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .filter(move |(key, _)| key.trim() == name)
            .map(|(_, value)| value.trim().trim_matches('"'))
            .filter(|value| !value.is_empty())
    }
}

/// What a provider can return, used by the coordinator to apply shared policy.
#[derive(Debug, Clone)]
pub struct ProviderCapabilities {
    /// Sources this implementation can return and the input each needs.
    pub sources: Box<[SourceCapability]>,
    /// Limits and fields accepted from one response.
    pub shape: EidShape,
}

/// One source a provider can return.
#[derive(Debug, Clone)]
pub struct SourceCapability {
    /// The source domain.
    pub source: SourceDomain,
    /// Visitor input the source needs.
    pub input: SourceInput,
}

/// Visitor input a source needs before it can be looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceInput {
    /// Works for any visitor.
    Anonymous,
    /// Needs a hashed email to be looked up, unless its stored UID is due
    /// for a refresh (spec §8.7). Skipped when the provider gets none.
    HashedEmail,
}

/// Limits a provider declares for one response.
#[derive(Debug, Clone, Copy)]
pub struct EidShape {
    /// Maximum EID entries kept from one response.
    pub max_eids: NonZeroUsize,
    /// Maximum UIDs kept per EID entry.
    pub max_uids_per_eid: NonZeroUsize,
    /// Whether EID-level fields are kept.
    pub eid_level_fields: EidLevelFields,
}

/// Whether `inserter`, `matcher`, `mm` and EID `ext` are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EidLevelFields {
    /// The fields are validated and stored.
    Preserved,
    /// The fields are dropped without rejecting the entry.
    Ignored,
}

/// Request-scoped data the coordinator lends to a provider.
#[derive(Debug, Clone, Copy)]
pub struct LookupInput<'a> {
    /// Active EC ID.
    pub ec_id: &'a str,
    /// Request consent.
    pub consent: &'a ConsentContext,
    /// Client signals.
    pub client: ClientSignals<'a>,
    /// Publisher domain.
    pub publisher_domain: &'a str,
    /// Sources due for this provider, already filtered by consent and input.
    pub due_sources: &'a [SourceDomain],
    /// This provider's currently stored entries, borrowed from the row.
    pub current: OwnedEntries<'a>,
    /// The request's cookies, for a vendor first-party cookie a lookup
    /// sends as input.
    pub cookies: RequestCookies<'a>,
    /// Request time; providers use it instead of reading the clock.
    pub now: UnixSeconds,
    /// The hashed email the publisher's status endpoint returned at this
    /// provider's [`IdentityProvider::hashed_email_path`] (spec §8.7);
    /// `None` without one.
    pub hashed_email: Option<&'a HashedEmail>,
}

/// Client signals lent to providers.
#[derive(Debug, Clone, Copy)]
pub struct ClientSignals<'a> {
    /// Client IP address.
    pub ip: Option<IpAddr>,
    /// Client `User-Agent`.
    pub user_agent: Option<&'a str>,
    /// Client `Referer`, as sent.
    pub referer: Option<&'a str>,
    /// Client `Accept-Language`, as sent.
    pub accept_language: Option<&'a str>,
}

/// This provider's stored entries, borrowed from the row.
///
/// Only entries whose every UID this provider wrote are visible, so another
/// provider's refresh state never reaches it.
#[derive(Debug, Clone, Copy)]
pub struct OwnedEntries<'a> {
    entry: Option<&'a KvEntry>,
    sources: &'a [SourceDomain],
    owner: Option<&'a ProviderId>,
}

impl<'a> OwnedEntries<'a> {
    /// Views the entries of `entry` for `sources` that `owner` wrote.
    #[must_use]
    pub fn new(
        entry: Option<&'a KvEntry>,
        sources: &'a [SourceDomain],
        owner: &'a ProviderId,
    ) -> Self {
        Self {
            entry,
            sources,
            owner: Some(owner),
        }
    }

    /// A view holding no entries, for a provider with nothing stored.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            entry: None,
            sources: &[],
            owner: None,
        }
    }

    /// Iterates `(source, entry)` pairs in source order.
    pub fn iter(&self) -> impl Iterator<Item = (&'a str, &'a KvEid)> + 'a {
        let entry = self.entry;
        let owner = self.owner;
        self.sources.iter().flat_map(move |source| {
            entry
                .and_then(|entry| entry.ids.get_key_value(source.as_str()))
                .into_iter()
                .flat_map(move |(key, record)| {
                    record
                        .eids()
                        .iter()
                        .filter(move |eid| eid.uids().iter().all(|uid| uid.owner() == owner))
                        .map(move |eid| (key.as_str(), eid))
                })
        })
    }
}

/// Largest hashed email accepted from the publisher's status endpoint.
pub const MAX_HASHED_EMAIL_BYTES: usize = 512;

/// A visitor's hashed email, as the publisher's status endpoint returned it
/// (spec §8.7).
///
/// The value is opaque: Trusted Server neither normalises nor hashes it, and
/// checks only its length and that it cannot be a plain email address, unless
/// the endpoint returns a plain email that [`HashedEmail::from_plain_email`]
/// hashes. It lives for one request and is never stored or logged, so `Debug`
/// hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct HashedEmail(Box<str>);

impl HashedEmail {
    /// Wraps a value returned by the publisher's status endpoint.
    ///
    /// Returns `None` for an empty value, one longer than
    /// [`MAX_HASHED_EMAIL_BYTES`], or one holding `@` or whitespace. No
    /// digest the vendors take holds either, so such a value is most likely a
    /// plain email address read from the wrong `path`, which must never leave
    /// the server.
    #[must_use]
    pub fn new(value: &str) -> Option<Self> {
        let digest_shaped = !value.is_empty()
            && value.len() <= MAX_HASHED_EMAIL_BYTES
            && !value
                .chars()
                .any(|character| character == '@' || character.is_whitespace());
        digest_shaped.then(|| Self(Box::from(value)))
    }

    /// Hashes a plain email from the publisher's status endpoint
    /// (`hash = "sha256"`, spec §8.7).
    ///
    /// Trims surrounding whitespace, lowercases the email and returns the
    /// lowercase hex SHA-256 of the result. Returns `None` for a value longer
    /// than [`MAX_HASHED_EMAIL_BYTES`], or one that is not an email: without
    /// exactly one `@`, with an empty part on either side of it, or with
    /// whitespace inside it. The email itself is never kept.
    #[must_use]
    pub fn from_plain_email(value: &str) -> Option<Self> {
        if value.len() > MAX_HASHED_EMAIL_BYTES {
            return None;
        }
        let email = value.trim().to_lowercase();
        let (local, domain) = email.split_once('@')?;
        let email_shaped = !local.is_empty()
            && !domain.is_empty()
            && !domain.contains('@')
            && !email.chars().any(char::is_whitespace);
        email_shaped.then(|| Self(Box::from(hex::encode(Sha256::digest(email.as_bytes())))))
    }

    /// Returns the value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for HashedEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HashedEmail(..)")
    }
}

/// Where a provider's hashed email sits in the publisher's status response:
/// a subset of jq path syntax (spec §8.7).
///
/// A path starts with `.` and is a sequence of `.key`, `."quoted key"` and
/// `[index]` segments, for example `.user.hashes.sha256` or
/// `.ids[0]."ats-hash"`. Pipes, filters, slices, negative indexes and the
/// bare `.` are rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashedEmailPath {
    segments: Box<[PathSegment]>,
}

/// One step of a [`HashedEmailPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSegment {
    /// An object member.
    Key(Box<str>),
    /// An array element.
    Index(usize),
}

impl HashedEmailPath {
    /// Parses a jq-style path.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError::Invalid`] when `path` is not a
    /// non-empty sequence of `.key`, `."quoted key"` and `[index]` segments
    /// starting with `.`.
    ///
    /// # Examples
    ///
    /// ```
    /// use trusted_server_core::ec::provider::HashedEmailPath;
    ///
    /// let path = HashedEmailPath::parse(".user.hashes[0]").expect("should parse");
    /// let body = serde_json::json!({ "user": { "hashes": ["abc"] } });
    /// assert_eq!(path.read(&body), Some("abc"));
    /// ```
    pub fn parse(path: &str) -> Result<Self, Report<ProviderConfigError>> {
        let invalid = |reason: &str| {
            Report::new(ProviderConfigError::Invalid)
                .attach(format!("hashed_email path `{path}` {reason}"))
        };
        let mut chars = path.trim().chars().peekable();
        if chars.next() != Some('.') {
            return Err(invalid("must start with `.`"));
        }
        let mut segments = Vec::new();
        // The leading `.` may be followed directly by a key or an index.
        let mut after_dot = true;
        loop {
            if after_dot {
                after_dot = false;
                match chars.peek() {
                    Some('"') => {
                        chars.next();
                        segments.push(PathSegment::Key(quoted_key(&mut chars).ok_or_else(
                            || invalid("has an unterminated or invalid quoted key"),
                        )?));
                    }
                    Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
                        let mut key = String::new();
                        while let Some(c) =
                            chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_')
                        {
                            key.push(c);
                        }
                        segments.push(PathSegment::Key(key.into_boxed_str()));
                    }
                    Some('[') if segments.is_empty() => {}
                    _ => return Err(invalid("has a `.` not followed by a key")),
                }
                continue;
            }
            match chars.next() {
                None => break,
                Some('.') => after_dot = true,
                Some('[') => {
                    let mut digits = String::new();
                    while let Some(c) = chars.next_if(char::is_ascii_digit) {
                        digits.push(c);
                    }
                    if chars.next() != Some(']') {
                        return Err(invalid("has an index that is not a non-negative integer"));
                    }
                    let index = digits
                        .parse::<usize>()
                        .map_err(|_| invalid("has an index that is not a non-negative integer"))?;
                    segments.push(PathSegment::Index(index));
                }
                Some(_) => return Err(invalid("uses syntax outside `.key`, `.\"key\"` and `[n]`")),
            }
        }
        if segments.is_empty() {
            return Err(invalid("selects no member"));
        }
        Ok(Self {
            segments: segments.into_boxed_slice(),
        })
    }

    /// Reads the string at this path, or `None` when a member or element is
    /// missing or the value is not a string.
    #[must_use]
    pub fn read<'value>(&self, value: &'value serde_json::Value) -> Option<&'value str> {
        self.find(value)?.as_str()
    }

    /// Finds the JSON value at this path, of any type, or `None` when a
    /// member or element is missing.
    #[must_use]
    pub fn find<'value>(
        &self,
        value: &'value serde_json::Value,
    ) -> Option<&'value serde_json::Value> {
        let mut current = value;
        for segment in &self.segments {
            current = match segment {
                PathSegment::Key(key) => current.as_object()?.get(key.as_ref())?,
                PathSegment::Index(index) => current.as_array()?.get(*index)?,
            };
        }
        Some(current)
    }
}

/// Reads a quoted key after its opening `"`, accepting `\"` and `\\`
/// escapes. Returns `None` when the key is unterminated, empty or holds
/// another escape.
fn quoted_key(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Box<str>> {
    let mut key = String::new();
    loop {
        match chars.next()? {
            '"' => break,
            '\\' => match chars.next()? {
                escaped @ ('"' | '\\') => key.push(escaped),
                _ => return None,
            },
            c => key.push(c),
        }
    }
    (!key.is_empty()).then(|| key.into_boxed_str())
}

/// An outbound request description. The coordinator, not the provider, sends it.
///
/// `Debug` is implemented by hand and prints only the method and host, because
/// headers and query strings may carry secrets. Providers mark secret headers
/// with `HeaderValue::set_sensitive(true)`.
pub struct ProviderRequest {
    /// HTTP method.
    pub method: http::Method,
    /// Request URL; must be `https` with an allowlisted host.
    pub url: Url,
    /// `Host` to send instead of the authority of `url`.
    pub host_authority: Option<String>,
    /// Request headers.
    pub headers: http::HeaderMap,
    /// Request body.
    pub body: bytes::Bytes,
    /// Provider state returned with the response in
    /// [`ProviderResponse::context`]; never sent.
    pub context: Option<String>,
}

impl fmt::Debug for ProviderRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRequest")
            .field("method", &self.method)
            .field("host", &self.url.host_str())
            .finish_non_exhaustive()
    }
}

/// A provider response, borrowed from the transport.
///
/// Its `Debug` output omits the body, headers and context, which can hold
/// identifiers or a reply-decryption key.
#[derive(Clone, Copy)]
pub struct ProviderResponse<'body> {
    /// Response status.
    pub status: http::StatusCode,
    /// Response headers.
    pub headers: &'body http::HeaderMap,
    /// Response body.
    pub body: &'body [u8],
    /// The [`ProviderRequest::context`] of the request this answers.
    pub context: Option<&'body str>,
}

impl fmt::Debug for ProviderResponse<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .field("has_context", &self.context.is_some())
            .finish_non_exhaustive()
    }
}

/// A parsed provider response.
#[derive(Debug)]
pub enum LookupOutcome<'body> {
    /// Entries were returned.
    Found(Vec<ProviderEid<'body>>),
    /// The provider knows no ID for this visitor.
    NoMatch,
    /// The visitor opted out with the provider; its stored UIDs are removed.
    OptedOut,
}

/// One entry as returned by a provider, before validation.
#[derive(Debug)]
pub struct ProviderEid<'body> {
    /// EID source domain.
    pub source: Cow<'body, str>,
    /// `OpenRTB` `inserter`.
    pub inserter: Option<Cow<'body, str>>,
    /// `OpenRTB` `matcher`.
    pub matcher: Option<Cow<'body, str>>,
    /// `OpenRTB` `mm`.
    pub mm: Option<i32>,
    /// EID-level `ext`, borrowed from the body or built by the provider.
    pub ext: Option<Cow<'body, RawValue>>,
    /// UIDs of the entry.
    pub uids: Vec<ProviderUid<'body>>,
}

/// One UID as returned by a provider, before validation.
#[derive(Debug)]
pub struct ProviderUid<'body> {
    /// UID value.
    pub id: Cow<'body, str>,
    /// Agent type; filled from partner config when missing.
    pub atype: Option<i32>,
    /// UID-level `ext`, borrowed from the body or built by the provider.
    pub ext: Option<Cow<'body, RawValue>>,
    /// Expiry as the provider states it.
    pub expiry: ProviderExpiry,
    /// Private refresh state kept with the UID in the row and never served.
    pub refresh: Option<ProviderRefresh<'body>>,
}

/// Refresh state a provider asks the framework to keep with a UID.
///
/// The stored UID's source becomes due again at `from`, and the state is
/// handed back through [`LookupInput::current`]. `Debug` hides the state,
/// which may hold a credential.
pub struct ProviderRefresh<'body> {
    /// Provider-defined state, such as a refresh token.
    pub state: Cow<'body, str>,
    /// When the provider should be asked to refresh the UID.
    pub from: ProviderExpiry,
}

impl fmt::Debug for ProviderRefresh<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRefresh")
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

/// Expiry as a provider states it. The coordinator turns it into
/// [`crate::ec::eid_types::Expiry`] using its own clock, so providers never
/// read time.
#[derive(Debug, Clone, Copy)]
pub enum ProviderExpiry {
    /// No expiry was stated.
    Unspecified,
    /// Expires at this time.
    At(UnixSeconds),
    /// Expires this long after the request.
    After(Duration),
}

/// Why a provider could not build a request or parse a response.
#[derive(Debug, derive_more::Display)]
pub enum ProviderError {
    /// The provider makes no lookup for this request: its kind never calls a
    /// server, or a per-request input it needs is missing. Not a failure.
    #[display("provider makes no lookup for this request")]
    NoLookup,
    /// The input cannot form a request.
    #[display("provider request could not be built")]
    Request,
    /// The body cannot be parsed at all.
    #[display("provider response could not be parsed")]
    InvalidResponse,
}

impl core::error::Error for ProviderError {}

/// Typed constructor for one provider implementation.
pub trait ProviderKind {
    /// Value of `kind` in `[[ec.identity_providers]]`.
    const KIND: &'static str;
    /// The provider-specific `settings` table.
    type Settings: DeserializeOwned;
    /// The constructed provider.
    type Provider: IdentityProvider + 'static;

    /// Builds the provider from shared and provider-specific configuration.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderConfigError::Invalid`] when the settings are unusable.
    fn build(
        common: &ProviderCommon<'_>,
        settings: Self::Settings,
    ) -> Result<Self::Provider, Report<ProviderConfigError>>;
}

/// Shared configuration every provider receives at build time.
#[derive(Debug, Clone, Copy)]
pub struct ProviderCommon<'a> {
    /// Configured provider ID, for logs that must tell instances apart.
    pub id: &'a str,
    /// Configured lookup endpoint, absent for cookie-only kinds.
    pub endpoint: Option<&'a Url>,
    /// Configured sources.
    pub sources: &'a [SourceDomain],
    /// Resolved secrets.
    pub secrets: &'a ProviderSecrets,
}

/// Why a provider configuration was rejected.
#[derive(Debug, derive_more::Display)]
pub enum ProviderConfigError {
    /// No implementation is registered for the configured `kind`.
    #[display("provider kind is not registered")]
    UnknownKind,
    /// The configuration is unusable.
    #[display("provider configuration is invalid")]
    Invalid,
}

impl core::error::Error for ProviderConfigError {}

/// Parses `config.settings` for `K` and builds a boxed provider.
///
/// # Errors
///
/// Returns [`ProviderConfigError::Invalid`] when the settings do not
/// deserialize into `K::Settings`, a source or the endpoint is invalid, or
/// [`ProviderKind::build`] rejects them.
pub fn build_kind<K: ProviderKind>(
    config: &IdentityProviderConfig,
    secrets: &ProviderSecrets,
) -> Result<Box<dyn IdentityProvider>, Report<ProviderConfigError>> {
    let settings = K::Settings::deserialize(serde_json::Value::Object(config.settings.clone()))
        .change_context(ProviderConfigError::Invalid)
        .attach_with(|| format!("settings for provider `{}` are invalid", config.id))?;
    let endpoint = parse_endpoint(config)?;
    let sources = parse_sources(config)?;
    let common = ProviderCommon {
        id: &config.id,
        endpoint: endpoint.as_ref(),
        sources: &sources,
        secrets,
    };
    let provider = K::build(&common, settings)?;
    Ok(Box::new(provider))
}

/// Parses a provider's configured endpoint, when one is set.
fn parse_endpoint(
    config: &IdentityProviderConfig,
) -> Result<Option<Url>, Report<ProviderConfigError>> {
    config
        .endpoint
        .as_deref()
        .map(|endpoint| {
            Url::parse(endpoint)
                .change_context(ProviderConfigError::Invalid)
                .attach_with(|| format!("endpoint for provider `{}` is not a URL", config.id))
        })
        .transpose()
}

/// Parses and normalizes a provider's configured sources.
pub(crate) fn parse_sources(
    config: &IdentityProviderConfig,
) -> Result<Box<[SourceDomain]>, Report<ProviderConfigError>> {
    config
        .sources
        .iter()
        .map(|source| SourceDomain::try_from(source.as_str()))
        .collect::<Result<Box<[_]>, _>>()
        .change_context(ProviderConfigError::Invalid)
        .attach_with(|| format!("provider `{}` has an invalid source", config.id))
}

/// Whether `url` is `https` and its host is one of `allowed_domains`,
/// compared ASCII case-insensitively, ignoring a trailing dot on the host.
#[must_use]
pub(crate) fn destination_allowed<S: AsRef<str>>(url: &Url, allowed_domains: &[S]) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            let host = host.strip_suffix('.').unwrap_or(host);
            allowed_domains
                .iter()
                .any(|allowed| allowed.as_ref().eq_ignore_ascii_case(host))
        })
}

/// Checks the configuration rules core owns for every enabled provider
/// (spec §12.1): a configured endpoint is an `https` URL whose host is in
/// `allowed_domains`, it claims at least one source, every source has an
/// `[[ec.partners]]` entry, no source is claimed by two enabled providers, and
/// every enabled provider has a non-empty id of its own.
///
/// Unknown kinds and capability checks need the provider crate; the adapter
/// builds the coordinators at startup and fails to start on either.
///
/// # Errors
///
/// Returns [`ProviderConfigError::Invalid`] naming the first offending
/// provider.
pub fn validate_enabled_configs<'a>(
    configs: impl IntoIterator<Item = &'a IdentityProviderConfig>,
    partners: &PartnerRegistry,
) -> Result<(), Report<ProviderConfigError>> {
    let mut claimed: HashSet<SourceDomain> = HashSet::new();
    let mut ids: HashSet<&str> = HashSet::new();
    for config in configs.into_iter().filter(|config| config.enabled) {
        // The id keys UID ownership, opt-outs and the rate-limit bucket in
        // the row, so two providers sharing one would read, refresh and clear
        // each other's IDs.
        let id = config.id.trim();
        if id.is_empty() || !ids.insert(id) {
            return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                "provider id `{}` is empty or used by another enabled provider",
                config.id
            )));
        }
        let endpoint = parse_endpoint(config)?;
        if endpoint.is_some_and(|endpoint| !destination_allowed(&endpoint, &config.allowed_domains))
        {
            return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                "endpoint for provider `{}` must be https with a host in allowed_domains",
                config.id
            )));
        }
        let sources = parse_sources(config)?;
        if sources.is_empty() {
            return Err(Report::new(ProviderConfigError::Invalid)
                .attach(format!("provider `{}` claims no sources", config.id)));
        }
        for source in sources {
            if partners.find_by_source_domain(source.as_str()).is_none() {
                return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                    "source `{source}` of provider `{}` has no [[ec.partners]] entry",
                    config.id
                )));
            }
            if !claimed.insert(source.clone()) {
                return Err(Report::new(ProviderConfigError::Invalid).attach(format!(
                    "source `{source}` of provider `{}` is claimed by another enabled provider",
                    config.id
                )));
            }
        }
    }
    Ok(())
}

/// Fails when `[ec]` enables an identity provider on an adapter that has no
/// provider implementations.
///
/// Ignoring the provider would leave its sources open to browser ingest with
/// no sign that it never runs.
///
/// # Errors
///
/// Returns [`TrustedServerError::Configuration`] naming the first enabled
/// provider.
pub fn reject_enabled_providers(ec: &Ec, adapter: &str) -> Result<(), Report<TrustedServerError>> {
    match ec.identity_providers.iter().find(|config| config.enabled) {
        Some(config) => Err(Report::new(TrustedServerError::Configuration {
            message: format!(
                "identity provider `{}` is enabled, but the {adapter} adapter does not run identity providers",
                config.id
            ),
        })),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn a_plain_email_is_trimmed_lowercased_and_hashed() {
        let hashed = HashedEmail::from_plain_email(" Visitor@Example.COM\t")
            .expect("should hash a plain email");

        assert_eq!(
            hashed.as_str(),
            "01a57457d5887a322fbfbefe0e99c7dc86826610c9fee7e6b122b5e79e7726d1",
            "should be the lowercase hex SHA-256 of visitor@example.com"
        );
    }

    #[test]
    fn values_that_are_not_emails_are_not_hashed() {
        let too_long = format!("a@{}", "b".repeat(MAX_HASHED_EMAIL_BYTES));
        for value in [
            "",
            "0123456789abcdef",
            "@example.com",
            "visitor@",
            "a@b@example.com",
            "vis itor@example.com",
            too_long.as_str(),
        ] {
            assert!(
                HashedEmail::from_plain_email(value).is_none(),
                "should refuse {value:?} as not an email"
            );
        }
    }

    #[test]
    fn the_length_cap_applies_before_trimming() {
        let padded = format!("{}a@example.com", " ".repeat(MAX_HASHED_EMAIL_BYTES));

        assert!(
            HashedEmail::from_plain_email(&padded).is_none(),
            "should apply the length cap before trimming"
        );
    }

    #[test]
    fn hashed_email_path_reads_keys_quoted_keys_and_indexes() {
        let body = json!({
            "user": { "hashes": ["first", "second"], "ats-hash": "quoted" },
            "list": [{ "value": "nested" }],
            "flag": true
        });

        for (path, expected) in [
            (".user.hashes[1]", Some("second")),
            (".user.\"ats-hash\"", Some("quoted")),
            (" .list[0].value ", Some("nested")),
            (".[0]", None),
            (".user.missing", None),
            (".user.hashes[5]", None),
            (".flag", None),
            (".user", None),
        ] {
            let parsed = HashedEmailPath::parse(path).expect("should parse the path");

            assert_eq!(parsed.read(&body), expected, "should read {path}");
        }
        let parsed = HashedEmailPath::parse(".[1]").expect("should parse the path");
        assert_eq!(
            parsed.read(&json!(["a", "b"])),
            Some("b"),
            "top-level array: should index the array itself"
        );
    }

    #[test]
    fn hashed_email_path_rejects_syntax_outside_the_subset() {
        for path in [
            "",
            ".",
            "user",
            ".user | .hash",
            ".user // .hash",
            ".user[-1]",
            ".user[1:2]",
            ".user[]",
            ".user.",
            ".user..hash",
            ".\"unterminated",
            ".\"\"",
            ".\"bad\\nescape\"",
            ".user.[0]",
            ".1abc",
            ".user[x]",
        ] {
            assert!(
                HashedEmailPath::parse(path).is_err(),
                "should reject {path:?}"
            );
        }
    }

    #[test]
    fn hashed_email_accepts_only_bounded_opaque_values_and_redacts_debug() {
        let oversized = "a".repeat(MAX_HASHED_EMAIL_BYTES + 1);
        let at_limit = "a".repeat(MAX_HASHED_EMAIL_BYTES);
        for (case, input, accepted) in [
            ("empty", "", false),
            ("oversized", oversized.as_str(), false),
            ("at limit", at_limit.as_str(), true),
            ("plain email", "reader@example.com", false),
            ("spaces", "ab cd", false),
            ("newline", "abcd\n", false),
            ("tab", "\tabcd", false),
            ("opaque digest", "ab+c/=d", true),
        ] {
            let value = HashedEmail::new(input);
            assert_eq!(
                value.is_some(),
                accepted,
                "{case}: should accept only bounded opaque values"
            );
            if let Some(value) = value {
                assert_eq!(value.as_str(), input, "{case}: should preserve value");
                assert_eq!(
                    format!("{value:?}"),
                    "HashedEmail(..)",
                    "{case}: should hide value in Debug"
                );
            }
        }
    }

    struct Fixed(ProviderCapabilities);

    impl IdentityProvider for Fixed {
        fn capabilities(&self) -> &ProviderCapabilities {
            &self.0
        }

        fn build_request(
            &self,
            _lookup: &LookupInput<'_>,
        ) -> Result<ProviderRequest, Report<ProviderError>> {
            Err(Report::new(ProviderError::Request))
        }

        fn parse_response<'body>(
            &self,
            _response: ProviderResponse<'body>,
        ) -> Result<LookupOutcome<'body>, Report<ProviderError>> {
            Ok(LookupOutcome::NoMatch)
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FixedSettings {
        max_eids: usize,
    }

    struct FixedKind;

    impl ProviderKind for FixedKind {
        const KIND: &'static str = "fixed";
        type Settings = FixedSettings;
        type Provider = Fixed;

        fn build(
            common: &ProviderCommon<'_>,
            settings: FixedSettings,
        ) -> Result<Fixed, Report<ProviderConfigError>> {
            let max_eids = NonZeroUsize::new(settings.max_eids)
                .ok_or_else(|| Report::new(ProviderConfigError::Invalid))?;
            Ok(Fixed(ProviderCapabilities {
                sources: common
                    .sources
                    .iter()
                    .map(|source| SourceCapability {
                        source: source.clone(),
                        input: SourceInput::Anonymous,
                    })
                    .collect(),
                shape: EidShape {
                    max_eids,
                    max_uids_per_eid: max_eids,
                    eid_level_fields: EidLevelFields::Preserved,
                },
            }))
        }
    }

    fn config(settings: &serde_json::Value) -> IdentityProviderConfig {
        serde_json::from_value(json!({
            "id": "example-provider",
            "kind": FixedKind::KIND,
            "endpoint": "https://ids.example.com/v1",
            "allowed_domains": ["ids.example.com"],
            "sources": ["ids.example.com"],
            "settings": settings,
        }))
        .expect("should parse provider config")
    }

    fn partners() -> PartnerRegistry {
        let partner = serde_json::from_value(json!({
            "name": "ids", "source_domain": "ids.example.com"
        }))
        .expect("should build partner");
        PartnerRegistry::from_config(&[partner]).expect("should build registry")
    }

    #[test]
    fn build_kind_applies_only_known_typed_settings() {
        for (case, settings, expected) in [
            ("typed shape", json!({"max_eids": 2}), Some(2)),
            ("unknown field", json!({"unexpected": true}), None),
        ] {
            let result = build_kind::<FixedKind>(&config(&settings), &ProviderSecrets::default());
            match (result, expected) {
                (Ok(provider), Some(max)) => {
                    assert_eq!(
                        provider.capabilities().sources.len(),
                        1,
                        "{case}: should claim configured source"
                    );
                    assert_eq!(
                        provider.capabilities().shape.max_eids.get(),
                        max,
                        "{case}: should apply typed setting"
                    );
                }
                (Err(error), None) => assert!(
                    matches!(error.current_context(), ProviderConfigError::Invalid),
                    "{case}: should report invalid config"
                ),
                _ => panic!("{case}: should return the expected outcome"),
            }
        }
    }

    #[test]
    fn config_parses_from_toml_with_a_settings_table() {
        let parsed: IdentityProviderConfig = toml::from_str(
            "id = \"p\"\nkind = \"fixed\"\nendpoint = \"https://ids.example.com/\"\n[settings]\nmax_eids = 3",
        )
        .expect("should parse TOML config");

        assert_eq!(parsed.kind(), "fixed", "should keep kind");
        assert!(parsed.enabled, "should default to enabled");
        assert_eq!(
            parsed.settings.get("max_eids"),
            Some(&json!(3)),
            "should keep provider settings"
        );
    }

    #[test]
    fn cookie_presence_includes_empty_optout_markers() {
        for header in ["marker=", "other=1; marker=", "marker=\"\"", "marker=yes"] {
            assert!(
                RequestCookies::new(header).contains("marker"),
                "should detect {header}"
            );
        }
        for header in ["", "other=1", "not_marker=1", "marker"] {
            assert!(
                !RequestCookies::new(header).contains("marker"),
                "should require exact cookie presence: {header}"
            );
        }
    }

    #[test]
    fn cookies_get_all_returns_every_non_empty_duplicate() {
        let cookies = RequestCookies::new("id=; other=x; id=first; id=second");

        assert_eq!(
            cookies.get_all("id").collect::<Vec<_>>(),
            vec!["first", "second"],
            "should return every non-empty value in order"
        );
        assert_eq!(
            cookies.get("id"),
            Some("first"),
            "should get the first value"
        );
    }

    #[test]
    fn cookies_debug_prints_names_but_not_values() {
        let cookies = RequestCookies::new("session=example-secret; vendor_id=v-1");

        let printed = format!("{cookies:?}");

        assert_eq!(
            printed, r#"["session", "vendor_id"]"#,
            "should print only cookie names"
        );
    }

    #[test]
    fn request_debug_hides_query_and_headers() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer example-secret"),
        );
        let request = ProviderRequest {
            method: http::Method::GET,
            url: Url::parse("https://ids.example.com/v1?token=example-secret")
                .expect("should parse"),
            host_authority: None,
            headers,
            body: bytes::Bytes::new(),
            context: None,
        };

        let printed = format!("{request:?}");

        assert!(
            !printed.contains("example-secret"),
            "should not print secrets"
        );
        assert!(printed.contains("ids.example.com"), "should print host");
    }

    #[test]
    fn response_debug_hides_body_and_context() {
        let headers = http::HeaderMap::new();
        let response = ProviderResponse {
            status: http::StatusCode::OK,
            headers: &headers,
            body: b"example-uid",
            context: Some("example-key"),
        };

        let printed = format!("{response:?}");

        assert!(
            !printed.contains("example-uid"),
            "should not print the body"
        );
        assert!(
            !printed.contains("example-key"),
            "should not print the context"
        );
        assert!(printed.contains("200"), "should print the status");
    }

    #[test]
    fn validates_endpoint_identity_and_owned_sources_of_enabled_providers() {
        let two_sources = PartnerRegistry::from_config(&[
            serde_json::from_value(json!({
                "name": "ids", "source_domain": "ids.example.com"
            }))
            .expect("should build partner"),
            serde_json::from_value(json!({
                "name": "other", "source_domain": "other.example.com"
            }))
            .expect("should build partner"),
        ])
        .expect("should build registry");

        let registry = partners();
        let make = || config(&json!({}));
        let changed = |change: fn(&mut IdentityProviderConfig)| {
            let mut config = make();
            change(&mut config);
            config
        };
        for (case, configs, registry, accepted) in [
            ("valid", vec![make()], &registry, true),
            (
                "outside allowlist",
                vec![changed(|config| {
                    config.endpoint = Some("https://other.example.com/".to_owned());
                })],
                &registry,
                false,
            ),
            (
                "plaintext endpoint",
                vec![changed(|config| {
                    config.endpoint = Some("http://ids.example.com/".to_owned());
                })],
                &registry,
                false,
            ),
            (
                "unknown source",
                vec![changed(|config| {
                    config.sources = vec!["unknown.example.com".to_owned()];
                })],
                &registry,
                false,
            ),
            (
                "duplicate source claim",
                vec![
                    make(),
                    changed(|config| {
                        config.id = "second-provider".to_owned();
                    }),
                ],
                &registry,
                false,
            ),
            (
                "missing sources",
                vec![changed(|config| {
                    config.sources = Vec::new();
                })],
                &registry,
                false,
            ),
            (
                "duplicate provider ID",
                vec![
                    make(),
                    changed(|config| {
                        config.sources = vec!["other.example.com".to_owned()];
                    }),
                ],
                &two_sources,
                false,
            ),
            (
                "blank provider ID",
                vec![changed(|config| {
                    config.id = "  ".to_owned();
                })],
                &two_sources,
                false,
            ),
            (
                "ignore invalid disabled provider",
                vec![
                    make(),
                    changed(|config| {
                        config.enabled = false;
                        config.endpoint = Some("https://other.example.com/".to_owned());
                    }),
                ],
                &registry,
                true,
            ),
            (
                "cookie-only without endpoint",
                vec![changed(|config| {
                    config.endpoint = None;
                })],
                &registry,
                true,
            ),
        ] {
            let result = validate_enabled_configs(&configs, registry);
            assert_eq!(
                result.is_ok(),
                accepted,
                "{case}: should validate configuration"
            );
            if let Err(error) = result {
                assert!(
                    matches!(error.current_context(), ProviderConfigError::Invalid),
                    "{case}: should report invalid config"
                );
            }
        }
    }

    #[test]
    fn reject_enabled_providers_fails_only_for_an_enabled_provider() {
        let mut ec = crate::test_support::tests::create_test_settings().ec;
        let mut disabled = config(&json!({}));
        disabled.enabled = false;
        ec.identity_providers = vec![disabled];
        reject_enabled_providers(&ec, "Axum").expect("should accept a disabled provider");

        ec.identity_providers.push(config(&json!({})));
        let error =
            reject_enabled_providers(&ec, "Axum").expect_err("should reject an enabled provider");

        assert!(
            matches!(
                error.current_context(),
                TrustedServerError::Configuration { .. }
            ),
            "should report a configuration error"
        );
    }

    #[test]
    fn request_cookies_finds_named_values() {
        let cookies = RequestCookies::new("a=1; vendor_id=\"v-1\" ;empty=; vendor_id=v-2");

        assert_eq!(
            cookies.get("vendor_id"),
            Some("v-1"),
            "should find first value"
        );
        assert_eq!(cookies.get("a"), Some("1"), "should find leading cookie");
        assert_eq!(cookies.get("empty"), None, "should ignore empty values");
        assert_eq!(
            RequestCookies::new("vendor_id=; vendor_id=v-2").get("vendor_id"),
            Some("v-2"),
            "should skip an empty duplicate before a later value"
        );
        assert_eq!(cookies.get("missing"), None, "should miss absent cookies");
    }

    #[test]
    fn owned_entries_requires_both_configured_source_and_matching_owner() {
        let sources = [SourceDomain::try_from("ids.example.com").expect("should parse source")];
        let owner = ProviderId::new("example-provider");
        for (case, entry, expected) in [
            (
                "configured and other source",
                Some(json!({
                    "v": 1,
                    "created": 1,
                    "consent": { "ok": true, "updated": 1 },
                    "geo": { "country": "US" },
                    "ids": {
                        "ids.example.com": { "uid": "u-1", "eids": [{ "uids": [{ "id": "u-1", "atype": 3, "owner": "example-provider" }] }] },
                        "other.example.com": { "uid": "u-2", "eids": [{ "uids": [{ "id": "u-2", "atype": 3, "owner": "example-provider" }] }] }
                    }
                })),
                &["ids.example.com"][..],
            ),
            (
                "former owner and unattributed ID",
                Some(json!({
                    "v": 1,
                    "created": 1,
                    "consent": { "ok": true, "updated": 1 },
                    "geo": { "country": "US" },
                    "ids": {
                        "ids.example.com": { "uid": "u-1", "eids": [
                            { "uids": [{ "id": "u-1", "atype": 3, "owner": "former-provider" }] },
                            { "uids": [{ "id": "u-2", "atype": 3 }] }
                        ] }
                    }
                })),
                &[],
            ),
            ("no entries", None, &[]),
        ] {
            let entry = entry
                .map(|entry| serde_json::from_value::<KvEntry>(entry).expect("should build entry"));
            let owned = entry.as_ref().map_or_else(OwnedEntries::empty, |entry| {
                OwnedEntries::new(Some(entry), &sources, &owner)
            });
            let actual: Vec<_> = owned.iter().map(|(source, _)| source).collect();
            assert_eq!(
                actual, expected,
                "{case}: should yield only owned, configured sources"
            );
        }
    }
}
