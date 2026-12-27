# trusted-server-integration-tests

Native test package for cross-adapter parity, documentation compilation, and
end-to-end publisher behavior. It is not linked into an adapter artifact.

## Test surfaces

- `tests/parity.rs` serves the Axum, Cloudflare, and Spin apps on EdgeZero's
  `AxumTestServer`, a loopback listener that applies each app's production
  policies, and compares their shared route behavior. A scripted outbound
  client in router state answers their upstream calls. Cases that inject
  runtime services, such as the trace cases, dispatch on each adapter's router
  instead, so they skip ingress admission and the app policies.
- `tests/documentation_snippets.rs` extracts the checked integration-guide
  fixture and compiles it in an isolated offline crate.
- `tests/integration.rs` exercises the Fastly (Viceroy), Axum, Cloudflare
  (workerd), and Spin runtimes against local origins, loopback bidders, and the
  WordPress and Next.js fixture containers.
- `browser/` uses Playwright and Chromium to verify script loading, navigation,
  rewriting, APS rendering, and GPT diagnostics in real pages.

The package uses the native host target. Fastly application artifacts are
compiled separately for `wasm32-wasip1`; Docker, Viceroy, Node, and Chromium
are required only by the end-to-end surfaces that invoke them.

## Run

From the repository root:

```bash
cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test parity
cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test documentation_snippets
./scripts/integration-tests.sh
./scripts/integration-tests-browser.sh
```

The orchestration scripts build artifacts and Docker images and write generated
Viceroy configuration under `target/integration-test-artifacts`. The browser
script stops its matching test containers on exit; build products, images, npm
dependencies, and generated configuration remain for reuse. Tests use an
isolated readable app-config fixture and do not consume an operator's
gitignored `trusted-server.toml`.

## Cloudflare auction mTLS

`tests/cloudflare_auction_mtls/` runs the Worker bundle under the workerd that
the pinned Wrangler bundles, because `wrangler dev` does not present
`[[mtls_certificates]]` bindings. Each slot's certificate binding is a workerd
network service with a generated client keypair, and the bidders are loopback
HTTPS origins that trust only the generated CA:

```bash
bash crates/trusted-server-adapter-cloudflare/build.sh
cargo test --manifest-path crates/trusted-server-integration-tests/Cargo.toml \
  --test integration cloudflare_auction_mtls -- --ignored
```

The cases check that the blue and green slots each present their own
certificate and win the auction, and that a missing certificate binding or an
origin outside the slot's hosts list makes no TCP connection to the protected
bidder while the plain bidder's bid is still returned. A wrapper around the production
Worker changes the configuration between auctions in one isolate, then
removes a required secret and the configuration separately to check that
the Worker discards both previous bindings. It also sends requests with and
without the configuration at the same time, to check that each one uses its own
bindings.

If a version manager puts a shim on `PATH`, set `WORKERD` to the absolute path
of the workerd executable bundled with the pinned Wrangler. The tests read the compatibility settings and
fictitious secrets from `wrangler.ci.toml`, and stop workerd and remove its
generated keys on `SIGINT` or `SIGTERM`. The integration workflow's
`integration tests` job runs these cases through `--include-ignored`. Hosted
managed certificate bindings require separate verification.

## Creative proxy policy qualification

The Fastly network fixture is separate from native route parity:

```bash
node crates/trusted-server-adapter-fastly/tests/proxy-policy-origin.mjs "$(command -v viceroy)"
```

Use the Node and Viceroy versions pinned in `.tool-versions`. This fixture observes actual HTTP
origin URLs through the signed core handler and real Fastly transport. It checks
two-reader static URL equivalence, removal of carried EC on redirects, and
rejection of exhausted redirects. These HTTP destinations cannot match HTTPS
identity rules. Positive identity delivery and terminal adapter privacy are
covered by separate route fixtures; this command does not qualify them or measure
HTTP readthrough-cache hits. Historical Viceroy 0.21.0 observations are not current
pin qualification. HTTPS delivery and real Fastly
cache reuse need separately authorized staging with a controlled cacheable
origin and origin counter; record the exact binary/config revision and results.
Native parity or target builds alone also do not establish real Cloudflare or
Spin runtime qualification.

See [Testing](../../TESTING.md) for the complete gate matrix and
[`scripts/README.md`](../../scripts/README.md) for inputs and cleanup behavior.

## Identity conformance

The reusable EC contract lives in core test support. Fastly and Axum execute
identical navigation and HTTP scenarios through their actual application
routers. Run from the repository root with pinned Rust, Node and Viceroy:

```bash
node --test scripts/test-identity-conformance.test.mjs
node scripts/test-identity-conformance.mjs fastly
node scripts/test-identity-conformance.mjs axum
cargo test -p trusted-server-core --lib identity_conformance
```

The launcher lists the adapter's exact test before executing it and rejects
zero-test success. Cloudflare and Spin fail explicitly until their runners are
available; their production startup rejects unsupported identity storage.

The navigation scenarios cover record-before-cookie creation, rejected writes,
missing/failed geography, denied/absent GDPR consent, subresources, returning
readers and creation without trusted JA4. Platform client and location facts,
record storage and the publisher origin are controlled fixtures; consent goes
through real parsing and the finalized body is consumed before response release.

The shared HTTP suite adds local identify/batch APIs with and without storage,
auction body EIDs with bidding enabled or disabled, EC POST/GET, failed
withdrawal reporting, SharedID restoration, mirror privacy, origin/payload
validation, and cookie scope. A capturing publisher observes fallback controls
and never receives partner requests. Core negative fixtures check that the
assertions reject early-cookie issuance and broken returning-record behavior.

The suite ends at response delivery. It does not qualify native enabled-provider
scheduling, after-response task drain, live vendor APIs, CMP client ordering or
Safari cookie lifetime; these remain broader feature/runtime qualification.
The production DynamoDB image fixture separately exercises a pending record
write during SIGTERM. Later adapter integration remains separate from this
Fastly/Axum application conformance.

## Geo and consent conformance

The shared location table is
`trusted-server-core/src/test_support/fixtures/geo-consent.json`; its Cartesian
product with eight consent signals, six entry points and new/returning readers
runs through the application. It covers DE, GB, US-CA, US-WY, country-only US,
JP, missing/invalid/partial geography, lowercase input, untrusted ingress,
provider failure and native provider selection being off. Country-only US, with
a missing or unreadable subdivision, uses the strict US rules. Fastly admits only countries in the pinned EdgeZero ISO-assigned
catalogue: unsupported codes become Unknown and fail closed, matching Axum,
instead of reaching NonRegulated.

```bash
cargo test-axum --features geo-cloudfront geo_consent
node scripts/test-geo-consent.mjs /path/to/isolated/viceroy
node --test --test-timeout=60000 scripts/test-geo-consent.test.mjs
```

The Fastly launcher requires the Viceroy version pinned in `.tool-versions`. It
resolves the repository from its own file location, so it can be invoked from
another working directory. Timed-out commands and handled interruptions kill the
child process group on POSIX systems, including descendants; launcher tests
cover both living and exited parents. An optional second argument supplies an
already-built test WASM binary. Otherwise it discovers the adapter test WASM
artifact from Cargo JSON. In both modes it generates a temporary geolocation
mapping from the shared table, disables default loopback geo, runs the real
Fastly lookup and requires both exact test names to pass. These two runtime
tests have an explicit `ignore` reason because an ordinary Cargo invocation has
no mapping; the launcher runs them with `--ignored`, and the Fastly CI job runs
the launcher. These synthetic Fastly requests have no peer IP; rejected
forwarding therefore leaves no client IP and no location. This distinguishes
rejection from an authenticated reader IP. Separate controls cover duplicate
IP/auth headers, a malformed IP list, missing authentication and authenticated
IPv6 with a forged forwarding header. Production falls back to the actual peer,
which can have its own valid geography.

The Axum matrix uses managed native ingress with protected CloudFront selected,
the actual TS router/middleware/finalizer and request-derived runtime services.
The test-only initializer binds a recording store and capturing HTTP transport;
it never supplies jurisdiction, decoded consent or a fixed geo service. A
supplied provider returning failure exercises the managed error projection;
untrusted and unselected sources exercise their actual ingress outcomes. The
separate `startup::managed_geo_consumers::geo_consent_runtime_axum` integration
test starts the production Axum binary with disposable profiles and observes
real HTTP bidder requests. CloudFront admission relies on the declared protected
peer network; credential verification belongs to that protected ALB, not
header-value matching inside Trusted Server.

The assertions observe Set-Cookie, response geo headers and actual bidder JSON
(country, subdivision, GDPR, GPP sections and US Privacy), after consuming the
response body. New EC creation is limited to document/EC POST responses. Unknown
geo never creates an EC, even with TCF Purpose 1, while that consent permits the
auction. Withdrawal follows the jurisdiction-specific policy: GDPR TCF denial
expires the cookie and tombstones its record, and elsewhere an explicit refusal
(TCF denial, GPC or a GPP US opt-out) does the same, including in Unknown and
NonRegulated jurisdictions, where it also blocks a new EC. Without a refusal,
returning ECs remain live with unknown geography. EC GET is read-only and does not finalize withdrawal. Record liveness
is the one internal observation: response cookie retention cannot prove whether
a backend row was silently tombstoned.

Axum normalizes valid lowercase country/subdivision input before consumers see
it. Fastly preserves the SDK's representation for valid values, as
`geo_from_fastly` does; both select the same jurisdiction for lowercase US/CA.
Fastly rejects every country outside the pinned EdgeZero ISO-assigned catalogue
at that conversion boundary, including XK, EU, AP, A1, A2 and O1.
Fastly's unknown-subdivision sentinels (`?`, `NO REGION`, and empty) are treated
as an absent region. Other malformed subdivisions also fail the pinned EdgeZero
`SubdivisionCode` syntax check and are dropped while the valid country survives.
The producer does not read consent configuration or choose a jurisdiction.
Country-only US therefore uses the strict US rules, including when the SDK
supplied a sentinel or malformed subdivision; TCF denial withdraws a returning
EC there. A retained GDPR country such as DE
still applies GDPR withdrawal. Absent subdivisions, syntax-valid `US/ZZ`, and
valid SDK representations retain their existing behavior.

This country-only projection matches EdgeZero's `GeoOutcome::platform`. Axum's
protected CloudFront provider instead rejects the whole malformed assertion, so
these DE and US cases remain Unknown on that path. The shared table records
this producer difference explicitly. Fastly continues to use its local lookup.

The mapped Fastly test exercises a document whose origin supplies stale
`x-geo-country: US` and `x-geo-region: WY` headers. When Fastly has no
trusted location, the response clears both headers and reports
`x-geo-info-available: false`. The no-signal request must produce no bidder
dispatch. With Purpose 1, the bidder receives no device geography. Neither
request may create an EC. US/WY would admit the no-signal auction, so the
bidder count also detects use of the stale origin geography.

To add an adapter, implement
`trusted_server_core::test_support::geo_consent::Adapter`: send the raw request
through real routing, ingress trust and finalization; consume the body; return
the finalized status/headers and bidder bodies actually dispatched; expose an
authoritative fixture-record liveness check. Support the table's producer states
without injecting expected policy. Select the producer's expected projection,
including casing and invalid-subdivision handling, and document genuinely
unavailable states rather than silently skipping them. Producer expectation
overrides apply only after the real exchange. Keep separate runtime acceptance
for the shipping adapter/provider path.

Evidence categories remain separate: upstream EdgeZero contract tests do not
qualify this application; the shared matrix qualifies the TS request paths; the
Viceroy mapping and production Axum process qualify local runtime integration.
No live cloud deployment, vendor service or browser/CMP qualification is
implied.

API/KV timeouts are N/A for these tested producers: CloudFront resolves local
request headers and Fastly uses a synchronous local host lookup. Axum `geo-kv`
is untested; its API/KV failure and timeout behavior still needs coverage.
Cloudflare and Spin adoption after EdgeZero #480/#486 and R3, running this suite
there, API/KV failure/timeout cases, operator documentation and the decision on
migrating Fastly to `ctx.geo()` remain #1518 follow-ups.
