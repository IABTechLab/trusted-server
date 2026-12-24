# Measure Fastly request costs before optimizing them

[Issue #855](https://github.com/IABTechLab/trusted-server/issues/855) asks which fixed
costs still matter on main. Use ee27150e7f2b3fcfd7e608511cac36e833e23785 as the baseline.
The closing comments on #418 and #1192 already consolidate both here. PR #1193
closed unmerged. Static ETag rehashing belongs to #426.

## Release comparison

Measure the default Fastly artifact, separately from the feature-on experiment.
Use the locked Cargo step from `scripts/release/phase1-build.sh`. Pin the source,
Rust, Node and npm lockfile install, set `TRUSTED_SERVER__RELEASE_BUILD=1` and
`TRUSTED_SERVER__GIT_VERSION` to the full commit, and record OS, architecture,
target directory, cache state and effective compiler flags. The release workflow
uses `env -i`. Pass each trial variable **inside** that environment, starting
from an unmodified profile each time. Compare these settings individually.

| Trial                       | Cargo release variable                  |
| --------------------------- | --------------------------------------- |
| Debug information           | `CARGO_PROFILE_RELEASE_STRIP=debuginfo` |
| Thin link-time optimization | `CARGO_PROFILE_RELEASE_LTO=thin`        |
| Single code generation unit | `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1` |
| Size optimization           | `CARGO_PROFILE_RELEASE_OPT_LEVEL=s`     |

Save each Wasm before the next build. Report commands, hashes, total bytes,
each section payload and framing overhead even for rejected trials. Time the
Cargo step separately. Compare build times only with equivalent clean targets,
paths, cache conditions and host load. Local builds do not certify hosted CI.

A smaller file establishes a packaging gain only. The local baseline has
92,830,082 debug payload bytes out of 109,041,634. Rebuilding with Cargo strip
changed code bytes too. Removing debug sections after linking with the pinned
toolchain's `rust-objcopy --strip-debug` instead left 16,211,524 bytes,
identical to the original with only the six debug sections omitted. Check
this equivalence by section on every retained stripping pair, including the name table.
Verify a code address resolves to the expected source using the original.
If adopted, retain that same-link original for diagnostics outside
`release-assets/`, with both digests recorded. Keep native CLI behavior
and workspace defaults intact. Check the native-only Cargo strip rule in
`scripts/release/test-producer.sh`, inventory, canaries and final asset checksum.

The release format smoke checks only the Wasm header. Run
`scripts/smoke-fastly.sh` with `WASM_BINARY_PATH` set to the absolute measured
path for baseline and retained candidates. Verify artifact hashes before and
after each run to guard against silent default rebuilds or file replacement.

## Request comparison

Use pinned Viceroy and a loopback origin returning fixed HTML with a head.
Exercise ordinary publisher requests with a minimal and a populated config.
Verify injected script URLs and fetch their bodies separately from timing.
Compare default fresh guests, first use with `reusable-sandbox`, and subsequent
requests. Set `debug.sandbox_metrics_enabled = true` in the app config.
Supply the following four keys in the application config store.

| Key                            | Fixture value |
| ------------------------------ | ------------: |
| `TS__SANDBOX__MAX_REQUESTS`    |             5 |
| `TS__SANDBOX__MAX_LIFETIME_MS` |         30000 |
| `TS__SANDBOX__TIMEOUT_MS`      |          1000 |
| `TS__SANDBOX__MAX_MEMORY_MIB`  |           128 |

Check that the final response is private and no-store before relying on
counter headers. Confirm a complete 200 HTML body and reconcile delivery
errors with logs. Start each sample sequence on a new guest with a publisher
GET at `x-ts-sandbox-ordinal: 1` and `x-ts-sandbox-builds: 1` (attempts).
Require a distinct nonempty, available `x-ts-sandbox-instance` per new guest
within one server run. Expect only first requests in default mode. For reuse,
pair ordinals 2 through 5 with that first request on the same instance, each
with one build. Keep probes, script verification and server startup outside
these sequences. Report broken sequences and failures, resample incomplete
groups and withhold reuse claims if attribution fails. Never relax cache policy
to expose counters. For responses without counters correlate sandbox logs or
record that the mode is unverified.

Measure request to first byte and complete body separately using the same
client connection policy. Use scoped monotonic timings and invocation counts
in separate measurement builds. Calibrate timer resolution and probe overhead,
record stages below resolution as such and distinguish skips from zero cost.
The cumulative whole-millisecond guest CPU header cannot time short stages.
Keep probes out of shipped artifacts. Use synthetic secrets and local endpoints
only. Do not log secrets, payloads or client data.

| Workload                | Evidence required                                                                                                                                                                                                                                                                                                                                |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Cold and reused startup | Count store reads, envelope verification, secret resolution, parse, validation, proxy policy, auction plan and registry builds. Separate sandbox bound reads from app settings. Successful reuse must retain the same app.                                                                                                                       |
| Geo                     | Count adapter calls to `fastly::geo::geo_lookup`, excluding reads of the captured result. Expect one for a resolved client IP even on a geo miss, zero without an IP. Use adapter tests for inputs the simulator cannot supply.                                                                                                                  |
| Signed auction          | Use a positive budget, an enabled signing path and a local bidder that verifies a signature for the fixture key. Count current key ID reads, secret reads and decoding. Contrast disabled signing. HTML success alone proves none of these. Preserve key rotation across warm requests and failure behavior.                                     |
| Inline HTML             | Use a closing head and body, check origin and injection, count immediate hash misses and hits without a template lookup.                                                                                                                                                                                                                         |
| Shared template         | Use ESI, no asynchronous finish, a navigation GET with Host, identity encoding, no credentials, cookies, range or revalidation, and cacheable HTML. Force misses with fresh keys. Separately prime and revisit keys. Verify `x-ts-template-cache` reports `miss-stored` or `hit` and check origin counts. Report unsupported storage separately. |
| Template bypass         | Compare request bypass with response bypass. Only the latter can already have paid for the fingerprint. Count fingerprint calls, settings serialization, full bundle hash and immediate HTML hash separately. A template hit can skip rewriting while still computing the key.                                                                   |

Runtime validation and Fastly state assembly both compile the auction plan.
Check whether the result can safely travel with the same validated settings.
Retain independent validation for callers with mutable or directly constructed
settings. The sandbox already retains successful assembly. Do not cache errors,
extend state lifetime, or skip config integrity, secret, partner or backend
checks. Record SDK host retries separately. Fastly 0.13.3 can retry the
underlying host call when the result exceeds its 1,024-byte buffer.

The ordered bundle hash cache starts empty in a fresh guest. Separate immediate
hash misses from hits and from the full bundle hash for template keys. Only
precompute measured common sequences if justified. Keep the existing streaming
path for every other order. Avoid generating an exponential table.

## Acceptance and rollout

Record commands, fixtures, versions, revisions, artifact hashes, sample counts
and before/after results for each change in isolation and together. Alternate
baseline and candidate order in at least three paired batches per fixture.
For latency use at least 30 fresh default guests and 30 reusable sequences per
batch and variant. Compare first requests separately. Pair each reusable first
request with ordinal 2, reporting later ordinals separately. Do not pool
template outcomes, guest lifetimes or different configs. Report median and
p95 per group, spread and exclusions. Recheck with uninstrumented artifacts.

Require a targeted gain in every paired batch larger than baseline batch
variation, or a deterministic byte reduction for packaging with unchanged
executable sections. Investigate regressions in latency, memory or build cost
before adoption. Do not attribute a latency gain to reduced debug bytes.
Report simulator limits and leave inconclusive changes out.

### Correctness checks

- Derive immediate subsets in registration order, including always-on creative.
  For every supported set use the real injection and static serving paths with
  the same registry. Require a versioned URL. Independently hash the returned
  identity-encoded JS body and compare with its version and the expected
  concatenation (core first, exact separators). Check repeated and reordered
  IDs, unknown IDs, explicit core and the all-module fingerprint input in
  library tests. Exercise deferred Prebid and standalone GPT diagnostics
  separately, including disabled routes. Check matching one-year immutable
  caching and absence of immutable for stale or missing versions.
- Start with a valid CLI-produced envelope. Mutate the payload while retaining
  the old digest, then test malformed input, missing secrets and correctly
  enveloped invalid settings separately. Require startup rejection with the
  expected cause, recovery after correction, and no reuse of failed state.
  Use the lifecycle harness for retry within one sandbox when the local store
  cannot change in place. Verify successful reuse and request-local isolation.
- Run `cargo test-fastly`, `cargo test-fastly-reuse`, matching Clippy commands,
  release producer tests, shell lint and Fastly smoke. Run shared library
  subset checks natively too. For shared changes run all adapter suites and
  verify config CLI behavior. Apply repository CI gates before handoff.
  Distinguish local checks from hosted main and tag release qualification.

No new configuration, consent, identity, cache lifetime or public API behavior
is intended. Axum, Spin and Cloudflare share core and JS code but keep their
build profiles and startup contracts. Deploy through the existing release path
and roll back by restoring the previous artifact without a data migration.

## Review log

- Round 1 found no blocking issue. Clarified that the sandbox build counter
  counts attempts and paired it with a successful publisher response.
- Round 2 checked the revised reuse criteria, served bytes and release
  comparison against the source and issue. No blocking findings.
- Round 3 found that clean release environments discard external overrides,
  smoke tests can rebuild defaults, and a new link need not preserve code.
  Added artifact identity, exact section comparisons and diagnostic checks.
  Also separated template outcomes from sandbox reuse, required uninterrupted
  publisher sequences and added signing and standalone script controls.
- Round 4 distinguished a single adapter geo lookup from a possible second
  host call inside the SDK. Count buffer retries separately.
- Round 5 checked the revised acceptance gates against the issue, source,
  pinned SDK and measured Wasm sections. No outstanding findings.
