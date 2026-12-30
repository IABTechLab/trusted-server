# Fastly fixed cost implementation plan

[Design and acceptance criteria](../specs/2026-12-22-855-fastly-fixed-cost-design.md)

Measure the locked Fastly release and publisher requests independently. Limit
changes to measured gains, retain all existing checks and keep diagnostics
out of the public release. Use the pinned Rust, Node, Viceroy and Fastly CLI.

## Release

- [x] Compare the four Cargo settings independently with the design baseline.
      Capture section sizes with `wasm-objdump -h`, total bytes, elapsed times
      and `shasum -a 256`. Keep the full linked module for symbolication.
- [x] In `crates/trusted-server-release/src/strip/tests.rs` test the actual packaging operation
      with a small module containing debug, name and code sections. Reject
      malformed input and changes to preserved bytes. Confirm the default
      release currently retains debug sections.
- [x] In `scripts/release/phase1-build.sh` remove only debug sections after
      linking for Fastly. Check original and final bytes for canaries before
      inventory generation. Keep the original and paired hashes in separate
      diagnostics storage in `.github/workflows/release-build.yml`. Verify
      neither signature inputs nor CLI packaging pick up the original.
- [x] Run `cargo test -p trusted-server-release`, shellcheck and
      `WASM_BINARY_PATH="$artifact" scripts/smoke-fastly.sh` on both artifacts.
      Require exact non-debug equality and successful startup controls.

## Publisher measurements

- [x] Follow the smoke scripts’ local CLI flow to create local manifests.
      In the Rust example `measure_fastly` accept paths to built artifacts, serve
      loopback HTML, run pinned Viceroy and reject partial, mixed-instance
      and failed sequences. Exercise those failures in Rust tests.
- [x] Collect three paired batches per design. Separate inline, template
      bypass, miss, hit and signed auction observations. Assert real delivery
      at the origin, JS route and local bidder. Keep unsupported cases visible.
- [x] Instrument temporary copies of Fastly startup, core config, publisher,
      signing and JS hashing for separate stage attribution. Compare invocation
      counts and elapsed time against a clock control. Only retain a change to
      production Rust when the paired measurements meet the design threshold.
- [x] Record the commands, results and caveats in this document. Repeat with
      release artifacts without probes. Do not change any cache lifetime.

## Preservation

- [x] Extend tests in `crates/trusted-server-core/src/publisher.rs` and
      `crates/trusted-server-js/src/bundle.rs` to compare actual version URLs
      with served bytes and independent ordered concatenation for the cases
      in the design. Prove a wrong hash fails, then restore the correct code.
- [x] Run `cargo test -p trusted-server-core --lib` and
      `cargo test -p trusted-server-js --lib`, including tampered envelope
      rejection. Run `cargo test-fastly`, `cargo test-fastly-reuse`,
      `cargo clippy-fastly` and the repository gates. Check the retry and
      successful reuse cases explicitly. Record any unexecuted checks.
- [x] Review the combined diff, reproduce the retained gain and reconcile the
      issue gates before handing off the signed local changes.

## Tool and integrity controls

- [x] Validate the module and preserve the encoded non-debug sections in the
      `strip-fastly-wasm` command of `trusted-server-release`. The first version
      used Node in `scripts/release/phase1.mjs`, which #1449 removed. Independently compare the bytes on macOS with the
      pinned Rust toolchain's `rust-objcopy --strip-debug`. Check a source
      address with `llvm-addr2line` on the matching linked file.
- [x] Add a tampered mode in `scripts/smoke-fixtures.mjs` with a test in
      `scripts/smoke-fixtures.test.mjs` that retains the old digest. In
      `scripts/smoke-fastly.sh` require 503 with the integrity cause before
      restoring the CLI envelope and requiring 200.

## Local measurements

See the [Rust runner verification](#rust-runner-verification-against-updated-main)
for the later comparison after merging main.

### Release builds

On macOS arm64 with Rust 1.100.1, Node 26.15.0, npm 11.21.3 and
WABT 1.0.36, the original default Fastly artifact was 109,041,634 bytes.
The post-link step alone removed 92,830,110 bytes including section framing.
The candidate with both changes measured 16,168,419 bytes. Only compare
preserved sections between artifacts from the **same link**. A separate
Cargo strip build changed the code section and could not serve as the
debug companion.

Run this from an isolated checkout at the baseline with the pinned tools.
Save each file outside the Cargo target before the next build. The measurements
used a local target directory, default features, cached dependencies and no
compiler overrides besides the one named per trial. The timed overrides
took 156, 126, 134 and 45 seconds respectively. The initial build was
untimed. Cache warmth and other builds varied, so these are not comparable
build speed results. The local run covers the Cargo portion of the release
job. It excludes hosted inventory, signing and upload.

```bash
set -eu
revision=ee27150e7f2b3fcfd7e608511cac36e833e23785
test "$(git rev-parse HEAD)" = "$revision"
npm --prefix crates/trusted-server-js/lib ci
out=$(mktemp -d)
for trial in base STRIP=debuginfo LTO=thin CODEGEN_UNITS=1 OPT_LEVEL=s; do
  override=()
  if [ "$trial" != base ]; then override=("CARGO_PROFILE_RELEASE_$trial"); fi
  time env -i HOME="$HOME" PATH="$PATH" TRUSTED_SERVER__RELEASE_BUILD=1 \
    TRUSTED_SERVER__GIT_VERSION="$revision" "${override[@]}" \
    cargo build --locked --release -p trusted-server-adapter-fastly --target wasm32-wasip1
  cp target/wasm32-wasip1/release/trusted-server-adapter-fastly.wasm "$out/$trial.wasm"
  wasm-objdump -h "$out/$trial.wasm"
  shasum -a 256 "$out/$trial.wasm"
done
```

Sizes below are bytes. The last two columns use the candidate's release
script on the baseline and updated linked files respectively. Framing
includes the module header, section IDs and encoded lengths.

| Section         |    Baseline | Cargo strip |   Thin LTO |   One unit |       Size |  Post-link |   Combined |
| --------------- | ----------: | ----------: | ---------: | ---------: | ---------: | ---------: | ---------: |
| Type            |       1,407 |       1,407 |      1,374 |      1,302 |      1,616 |      1,407 |      1,408 |
| Import          |       6,362 |       6,362 |      6,277 |      6,362 |      6,362 |      6,362 |      6,362 |
| Function        |      17,259 |      17,258 |     16,312 |     12,452 |     23,125 |     17,259 |     17,239 |
| Table           |           7 |           7 |          7 |          7 |          7 |          7 |          7 |
| Memory          |           3 |           3 |          3 |          3 |          3 |          3 |          3 |
| Global          |          14 |          14 |         14 |         14 |         14 |         14 |         14 |
| Export          |          35 |          35 |         35 |         35 |         35 |         35 |         35 |
| Elem            |      12,682 |      12,682 |     12,070 |      9,459 |     11,324 |     12,682 |     12,714 |
| Code            |  10,613,303 |  10,615,820 | 11,087,838 |  9,191,609 |  7,622,313 | 10,613,303 | 10,578,082 |
| Data            |   2,465,033 |   2,465,033 |  2,457,539 |  2,316,745 |  2,414,889 |  2,465,033 |  2,463,369 |
| .debug_loc      |      35,222 |           0 |     22,168 |     35,222 |     37,084 |          0 |          0 |
| .debug_abbrev   |     267,173 |           0 |    219,930 |     80,356 |    236,660 |          0 |          0 |
| .debug_info     |  28,336,534 |           0 | 25,922,241 | 20,980,847 | 15,732,835 |          0 |          0 |
| .debug_str      |  44,846,670 |           0 | 36,116,728 | 42,452,665 | 43,161,695 |          0 |          0 |
| .debug_line     |  13,410,997 |           0 | 11,488,295 |  9,575,972 |  9,658,319 |          0 |          0 |
| .debug_ranges   |   5,933,486 |           0 |  4,888,974 |  4,842,566 |  3,471,254 |          0 |          0 |
| name            |   3,095,020 |   3,096,596 |  2,988,743 |  2,046,914 |  4,469,877 |  3,095,020 |  3,088,787 |
| producers       |         185 |         185 |        185 |        185 |        185 |        185 |        185 |
| target_features |         164 |         164 |        164 |        164 |        164 |        164 |        164 |
| Framing         |          78 |          50 |         77 |         76 |         78 |         50 |         50 |
| Total           | 109,041,634 |  16,215,616 | 95,228,974 | 91,552,955 | 86,847,839 | 16,211,524 | 16,168,419 |

All packaged pairs compared byte for byte with an independent
`rust-objcopy --strip-debug` result. For example, offset `0x117195` relative
to the code section of the baseline resolves to the entry point at
`main.rs:113` via `llvm-addr2line` using the original.

### Reproduce the request runs

Use Viceroy 0.23.0. Keep a checkout of the change with its measurement
tools and CLI. From the repository root run the following.

```bash
cargo build --locked -p trusted-server-cli --bin ts
cargo build --locked -p trusted-server-integration-tests --example measure_fastly
rustc --edition 2024 scripts/instrument-fastly.rs -o target/instrument-fastly
```

Build each source tree in isolation, repeating the base command above
with no profile overrides and then with `--features reusable-sandbox`.
For local comparisons only, hold the embedded version at the baseline SHA
in both trees to exclude version string differences. Actual releases must
embed the real revision. The candidate used the JS code in this change.
The original tables below use the Node client and the
candidate sources from the implementation in `bf2ed2417`. Both measured
versions used the same lockfile. The Rust example uses reqwest and adds
test dependencies to the lockfile, which contributes to the template build
digest. Run both sides with the same client for fresh comparisons. Do not
combine client timings across implementations.

1. Keep the linked files. For the combined measurement run
   `cargo run -p trusted-server-release --target <host-triple> -- strip-fastly-wasm --linked "$linked" --output "$asset"`.
   Compare the original baseline with the packaged candidate.
2. For stage timings, use Git and tar to export each trusted commit with
   `target/instrument-fastly "$revision" "$out/probed-$revision"`. The destination
   must be new. Install JS dependencies and build inside each exported directory
   as above, supplying the version explicitly. Timers measure inclusive nanoseconds
   using the WASI monotonic clock. Never ship these builds. Use the linked
   versions to isolate JS changes. Set `EXPECT_STAGES=1` for these runs only.
3. From the checkout containing the Rust example run the following for
   each artifact, setting `kind=cold` for default and `kind=reuse` for feature-on.
   Alternate baseline/candidate, candidate/baseline, baseline/candidate for each
   mode in three batches. Keep JSON output per run.

```bash
for mode in inline esi signed unsigned private bypass; do
  target/debug/examples/measure_fastly "$artifact" "$kind" "$mode" 30
done
```

Each invocation starts a fresh local server. Both clients request
identity encoding and a 5 ms gap. The fixture measures time to response
headers and completion, including local transport. The first connection
can include socket setup. `timings` preserves pairs in request order.
Each reusable sequence contains five consecutive pages with one successful
build. The origin serves a private inline page or public ESI input. A new
ESI key per sequence separates the first stored miss from subsequent hits.
`private` bypasses storage at the response, `bypass` sends authorization to
bypass lookup. The two auction cases enable Didomi and the external Prebid bundle and
send a real request to a local 204 bidder with signing on or off. The bidder
checks signatures against a temporary Ed25519 key. Script body verification
runs separately after the last group.

`stages` preserves each call in completion order. A hit means the streaming
hash was avoided, including by a generated digest. Times overlap. Validation
includes an auction plan and policy compilation. The fingerprint includes
the full JS digest and canonical settings serialization. Count startup reads
as logical envelope loads. These fixtures fit one entry. Geo counts SDK calls,
excluding underlying buffer retries. Retain request-level key reads for rotation.
These results apply to local fixtures, without a hosted Fastly latency claim.

### Measured artifact identities

SHA-256 identifies these local files. Debug paths and build inputs can vary
across machines.

```text
a90bb05abf392b4bb0d19e0b450ebbe9161252289807ad1ea075b76f4d406cf0  base.wasm
336eb086a3974d0be5496402f5c4f28ef43fc81697df1f63fb9e2446c4fa4f11  STRIP=debuginfo.wasm
e41cf3b4a572c48cd7df4e15a3d8d0b4cf47c353b02ce52a5dcaf2e9e864ee4d  LTO=thin.wasm
92fc29c39a7ba285b94d26b1cbce3a40715a17e149ef78595a27a66170a3ecc5  CODEGEN_UNITS=1.wasm
9f25db2e8889f61b655f5141d0c78bb6f83e282d9298f952251a5e426a2b264b  OPT_LEVEL=s.wasm
2602801abfa6e2a267e1752865886d0c536b72e1b0a91a2ccf339a6c41b3be3c  post.wasm
7f10f6a55ce0092c4ea83506375a5048a389da8f3d17cfbda6f09e9408ddafbb  new-cold.wasm
3165213e7a3dc27cf634aa84cc9df1438b3990723e964168db2e3c2eed8a541f  linked-cold.wasm
68488b1c05be7c164193c1c856523c14aecca0478e4775cff472205ff2b61ae1  reuse.wasm
362fd4ddb9c7a58f604f414fc6fddb21d699410cdf2410483d7b56544218eab0  linked-reuse.wasm
8dab5c3e3018b5137e7dfbcaf32627bc5dc6b39b6586a0a188f787aac0933bd3  new-reuse.wasm
ee156c0b2be3c203345fc13056a2c9ee7928cbd76e3dd5992a757d38ec4cb2ff  profile-cold.wasm
bdadff02cf80c9a6cb6a9986d6eecb12bccd69ea6b5e951d10467c018b5ddc94  profile.wasm
22dc1306d8d5c3de4cf0c4c1cf64e7bd60e83d3fe3fb50b167376222904c5acc  after-cold.wasm
3357f1984eda7de003cf39efcab3219853c215620e6ebe3d09b51ca9a407bc93  after-reuse.wasm
```

### Observations and limits

The first matrix comprised 144 runs, with 30 groups each. That gives
12,960 timed page responses across both variants and both types of builds.
Every group completed. Each of the 6,480 instrumented requests had one
adapter geo lookup. The fixture provided a client IP. Buffer retries within
the SDK were unobservable here, so the count cannot establish how many
host calls occurred. The heap header read 4 MiB throughout, too coarse to
measure smaller allocation changes.

The probes saw the same startup call counts for all modes and both versions.
Every first page loaded one application envelope, checked it, resolved secrets,
parsed and validated settings and built the registry once. The four sandbox
bound reads occurred only on the first feature-on page. None of that startup
work repeated at ordinals 2 through 5. The numbered policy and auction rows
denote successive invocations on the **same** request. The second auction
compilation took a few microseconds. Passing a plan between validation and
assembly would require binding the result to the exact validated settings,
including for callers that can mutate settings. The cost did not justify
that change. Short policy calls near the empty timer cost are unresolved.
Signed pages read the key ID and secret, decoded and signed once per page
even on reuse. Unsigned pages did none of these. Retaining credentials would
change rotation behavior.

Every fresh guest streamed the immediate hash on the original inline page.
Both versions streamed the first populated (Didomi) selection, then reused
it. Every ESI miss and response bypass computed both digests. Each hit
computed the fingerprint, skipped injection and avoided the origin. Request
bypass skipped the fingerprint entirely. Only the exact default and all-module
sequences switched from first-use streaming to generated digests. No template,
configuration or secret cache was added.

The first matrix includes process startup effects and ran alongside builds.
Even unrelated controls moved substantially, including serialization and
unsigned hashing. Some first-page savings fell inside the spread of baseline
medians. Treat this matrix as descriptive. The confirmation below isolates
the two optimized inputs. Response headers approximate first byte. They
include client parsing. Body times start at the same request boundary.

### Startup and signing costs

Baseline timings in µs, shown as the median of three batch medians and the median of three batch p95s. A dash means no call. The first three columns use inline HTML. The last two use signed HTML. Reuse columns identify request ordinals.

| Stage         | Cold          | Reuse 1       | Reuse 2     | Signed cold   | Signed reuse 2 |
| ------------- | ------------- | ------------- | ----------- | ------------- | -------------- |
| clock         | 0.29/0.50     | 0.17/0.21     | 0.25/0.38   | 0.42/0.58     | 0.21/0.33      |
| bound         | —             | 8.21/11.92    | —           | —             | —              |
| bound2        | —             | 0.77/1.08     | —           | —             | —              |
| bound3        | —             | 0.58/0.62     | —           | —             | —              |
| bound4        | —             | 0.58/0.75     | —           | —             | —              |
| app_read      | 22.73/40.75   | 30.81/36.62   | —           | 29.73/44.29   | —              |
| envelope      | 81.60/146.00  | 134.15/156.50 | —           | 100.46/151.08 | —              |
| secret        | 40.60/64.62   | 64.67/79.71   | —           | 51.33/73.79   | —              |
| parse         | 74.02/116.33  | 116.50/179.83 | —           | 113.69/169.04 | —              |
| proxy_policy  | 0.96/1.92     | 1.44/2.75     | —           | 1.38/2.17     | —              |
| finalize      | 122.90/192.71 | 201.04/250.33 | —           | 169.44/258.75 | —              |
| proxy_policy2 | 0.21/0.42     | 0.29/0.54     | —           | 0.25/0.50     | —              |
| auction       | 12.44/21.92   | 20.08/25.50   | —           | 16.52/25.21   | —              |
| validation    | 56.25/92.33   | 83.52/111.88  | —           | 77.67/138.21  | —              |
| proxy_policy3 | 0.21/0.29     | 0.25/0.38     | —           | 0.25/0.33     | —              |
| auction2      | 2.92/5.58     | 4.27/5.71     | —           | 4.54/6.88     | —              |
| registry      | 20.65/32.75   | 35.52/60.38   | —           | 62.73/95.00   | —              |
| geo           | 26.23/62.96   | 35.52/47.33   | 43.33/46.96 | 31.38/47.54   | 30.96/44.88    |
| kid           | —             | —             | —           | 3.98/9.04     | 4.67/9.54      |
| key_read      | —             | —             | —           | 6.33/14.17    | 9.23/19.46     |
| decode        | —             | —             | —           | 52.06/93.71   | 49.06/92.12    |
| signer        | —             | —             | —           | 66.54/110.29  | 63.56/120.46   |
| sign          | —             | —             | —           | 46.35/79.88   | 44.92/81.42    |

### Initial matrix with uninstrumented artifacts

Timings in ms. Each cell gives median/p95 across batches as above. Ranges cover the three body medians. C denotes a fresh default guest. Numbers identify requests within a reusable guest.

| Mode     | Guest | Headers before | Headers after | Body before | Body after | Before range | After range |
| -------- | ----- | -------------- | ------------- | ----------- | ---------- | ------------ | ----------- |
| inline   | C     | 5.89/7.20      | 4.91/6.22     | 6.32/7.68   | 5.04/6.45  | 5.34–9.26    | 4.36–5.18   |
| inline   | 1     | 5.67/7.32      | 4.99/6.36     | 5.87/7.67   | 5.14/6.61  | 4.41–6.50    | 4.35–5.36   |
| inline   | 2     | 4.21/5.28      | 3.86/4.93     | 4.43/5.84   | 4.01/5.12  | 3.30–4.60    | 3.47–4.02   |
| inline   | 3     | 3.93/5.07      | 3.88/5.06     | 4.14/5.52   | 4.06/5.27  | 3.16–4.59    | 3.38–4.10   |
| inline   | 4     | 4.19/5.71      | 3.78/5.40     | 4.53/6.04   | 4.04/5.58  | 3.38–5.07    | 3.36–4.46   |
| inline   | 5     | 4.14/5.18      | 3.69/5.36     | 4.42/5.66   | 3.85/5.66  | 3.15–4.84    | 3.20–4.17   |
| esi      | C     | 7.75/11.03     | 6.19/10.92    | 7.86/11.24  | 6.37/11.07 | 5.69–10.83   | 4.43–7.36   |
| esi      | 1     | 7.83/9.73      | 5.77/8.04     | 7.94/9.88   | 5.84/8.15  | 6.43–8.81    | 4.91–6.25   |
| esi      | 2     | 2.01/2.59      | 1.58/2.48     | 2.17/2.79   | 1.72/2.69  | 1.33–2.23    | 0.99–1.82   |
| esi      | 3     | 2.02/2.53      | 1.54/2.30     | 2.25/2.66   | 1.62/2.52  | 1.33–2.26    | 0.95–1.73   |
| esi      | 4     | 2.08/2.46      | 1.42/2.29     | 2.24/2.80   | 1.54/2.45  | 1.25–2.25    | 0.96–1.70   |
| esi      | 5     | 2.00/2.51      | 1.51/2.63     | 2.19/2.88   | 1.61/2.76  | 1.32–2.32    | 0.96–1.78   |
| signed   | C     | 6.41/10.91     | 6.41/8.64     | 6.91/12.93  | 7.02/9.14  | 4.19–9.45    | 4.63–8.80   |
| signed   | 1     | 4.45/5.53      | 4.89/8.22     | 4.68/5.81   | 5.13/8.68  | 4.64–7.09    | 4.48–7.66   |
| signed   | 2     | 3.41/4.56      | 3.88/4.60     | 3.52/4.68   | 4.00/4.82  | 3.48–5.49    | 3.46–5.55   |
| signed   | 3     | 3.62/4.38      | 3.44/5.85     | 3.72/4.55   | 3.57/6.06  | 3.48–5.25    | 3.52–5.90   |
| signed   | 4     | 3.39/5.31      | 4.11/5.19     | 3.48/5.46   | 4.25/5.36  | 3.33–5.61    | 3.12–5.66   |
| signed   | 5     | 3.40/4.34      | 3.63/4.77     | 3.49/4.61   | 3.78/5.15  | 3.39–5.49    | 3.19–5.63   |
| unsigned | C     | 7.82/17.86     | 7.55/10.71    | 8.63/18.13  | 8.18/11.26 | 7.53–9.62    | 7.60–8.79   |
| unsigned | 1     | 7.76/14.75     | 7.61/10.96    | 8.17/14.97  | 8.23/11.43 | 6.23–8.50    | 8.00–8.44   |
| unsigned | 2     | 5.97/13.26     | 5.70/8.29     | 6.25/13.48  | 6.17/8.87  | 4.88–6.50    | 5.94–6.44   |
| unsigned | 3     | 5.97/9.57      | 5.59/7.61     | 6.26/9.87   | 6.02/8.68  | 4.73–6.39    | 5.62–6.08   |
| unsigned | 4     | 5.98/8.50      | 5.52/8.25     | 6.44/8.95   | 5.97/8.64  | 4.81–6.44    | 5.46–6.09   |
| unsigned | 5     | 5.79/9.04      | 5.63/8.17     | 6.30/9.26   | 6.04/10.59 | 4.81–6.98    | 5.67–6.30   |
| private  | C     | 5.88/8.57      | 4.65/5.99     | 6.04/8.74   | 4.78/6.17  | 5.37–9.92    | 4.58–8.06   |
| private  | 1     | 7.80/13.96     | 6.31/8.44     | 8.09/14.31  | 6.78/8.72  | 5.12–9.06    | 3.89–8.13   |
| private  | 2     | 5.20/7.40      | 4.91/7.06     | 5.54/7.60   | 5.21/7.37  | 3.10–5.56    | 3.11–5.78   |
| private  | 3     | 4.90/6.07      | 4.81/6.05     | 5.25/6.50   | 5.06/6.33  | 3.28–5.65    | 3.28–5.93   |
| private  | 4     | 4.54/6.19      | 4.94/6.25     | 4.83/6.38   | 5.31/6.75  | 3.06–5.58    | 2.98–5.50   |
| private  | 5     | 4.58/5.84      | 4.58/5.38     | 4.86/6.10   | 4.93/5.74  | 3.16–5.74    | 3.11–6.16   |
| bypass   | C     | 4.40/8.96      | 7.18/9.28     | 4.59/9.31   | 7.40/10.03 | 4.29–6.96    | 4.60–7.76   |
| bypass   | 1     | 4.94/9.89      | 4.84/23.89    | 5.13/10.28  | 5.00/26.24 | 4.67–6.74    | 4.36–6.31   |
| bypass   | 2     | 3.89/5.42      | 3.93/5.55     | 4.02/5.70   | 4.10/5.79  | 3.68–4.80    | 3.60–4.90   |
| bypass   | 3     | 3.77/5.46      | 3.46/5.58     | 4.15/5.72   | 3.56/6.03  | 3.53–4.84    | 3.42–4.72   |
| bypass   | 4     | 4.00/5.40      | 4.02/5.79     | 4.14/5.60   | 4.18/6.02  | 3.77–4.81    | 3.57–4.71   |
| bypass   | 5     | 3.56/4.93      | 3.80/5.72     | 3.75/5.04   | 3.91/6.11  | 3.73–4.97    | 3.57–5.05   |

### Hash and template stages

Times in µs. Reuse 2 is paired with reuse 1 in each guest. A template hit skips injection.

| Mode     | Call        | Cold before    | Cold after    | Reuse 1 before | Reuse 1 after | Reuse 2 before | Reuse 2 after |
| -------- | ----------- | -------------- | ------------- | -------------- | ------------- | -------------- | ------------- |
| inline   | immediate   | 244.60/310.38  | 7.65/19.12    | 289.35/361.42  | 9.08/20.12    | 3.83/11.79     | 2.92/15.71    |
| esi      | immediate   | 131.02/171.29  | 2.21/6.71     | 136.73/281.62  | 1.92/3.83     | —              | —             |
| esi      | full        | 801.21/882.62  | 9.15/12.38    | 825.81/1726.42 | 6.58/9.17     | 3.46/8.67      | 5.12/11.21    |
| esi      | serialize   | 68.12/79.62    | 133.81/150.88 | 62.83/133.96   | 84.85/135.46  | 69.00/132.75   | 134.83/155.25 |
| esi      | fingerprint | 873.75/965.46  | 149.58/171.42 | 887.54/1867.08 | 94.90/149.67  | 79.12/180.88   | 146.15/179.88 |
| signed   | immediate   | 286.77/334.67  | 278.12/305.46 | 247.94/305.71  | 196.27/314.17 | 3.04/5.08      | 2.08/6.54     |
| unsigned | immediate   | 165.23/309.42  | 291.04/310.50 | 290.79/375.04  | 290.85/342.79 | 3.27/11.92     | 3.12/6.46     |
| private  | immediate   | 163.08/286.67  | 2.54/3.75     | 141.12/158.38  | 2.33/3.46     | 0.75/1.38      | 2.71/9.42     |
| private  | full        | 902.90/1536.62 | 7.40/10.79    | 842.50/907.92  | 8.21/13.46    | 2.90/6.96      | 5.79/13.75    |
| private  | serialize   | 79.27/90.04    | 93.48/152.00  | 65.52/76.83    | 134.15/147.96 | 69.15/91.42    | 138.10/172.71 |
| private  | fingerprint | 982.54/1633.54 | 107.38/168.46 | 909.85/992.46  | 148.02/169.54 | 75.44/98.67    | 153.12/204.17 |
| bypass   | immediate   | 287.21/296.25  | 7.92/20.42    | 289.60/317.58  | 9.06/20.50    | 3.88/5.96      | 2.88/5.75     |

### Removing startup skew

After compilation finished, repeat the three paired batches with inline and
ESI fixtures, 31 groups per invocation. Discard exactly the first complete
group of each invocation before computing statistics. For default builds
slice one row from both `timings` and `stages`. For reusable builds slice
five. Group the remaining rows by ordinal. Do not use the startup-inclusive
`groups` summary for this comparison. Sort each 30-value group and average
ranks 15 and 16 for the median. Use rank 29 for p95. The two comparison
series each contain 48 runs with 4,320 retained page responses and 144
startup responses excluded. No failed sequences were excluded.

Use `base` and `reuse` for uninstrumented baselines. The first confirmation
uses the packaged `new-cold` and `new-reuse` candidates. The second uses
`linked-cold` and `linked-reuse` to isolate the JS change. Both series use
`profile-cold` and `profile` against `after-cold` and `after-reuse` for
instrumented measurements. The fingerprint row includes serialization.

### Confirmation of the targeted changes

Each timing cell lists the three batch medians in µs. The last two columns show the range of baseline medians and the smallest paired saving, also in µs.

| Page   | Guest   | Digest      | Original             | Candidate         | Range width | Minimum saving |
| ------ | ------- | ----------- | -------------------- | ----------------- | ----------- | -------------- |
| inline | cold 1  | immediate   | 139.8, 139.0, 137.7  | 2.7, 2.6, 2.7     | 2.1         | 134.9          |
| inline | reuse 1 | immediate   | 141.4, 140.7, 140.5  | 3.6, 3.3, 3.9     | 0.9         | 136.5          |
| esi    | cold 1  | full        | 821.9, 820.4, 822.9  | 4.6, 3.0, 4.5     | 2.5         | 817.3          |
| esi    | cold 1  | immediate   | 134.7, 135.0, 134.6  | 0.7, 0.5, 0.8     | 0.4         | 133.8          |
| esi    | cold 1  | fingerprint | 885.6, 881.6, 889.1  | 74.4, 62.8, 70.9  | 7.5         | 811.1          |
| esi    | reuse 1 | full        | 824.5, 822.6, 1256.1 | 3.7, 3.6, 11.1    | 433.5       | 819.0          |
| esi    | reuse 1 | immediate   | 137.6, 137.5, 301.6  | 0.5, 0.4, 3.0     | 164.1       | 137.1          |
| esi    | reuse 1 | fingerprint | 879.8, 875.6, 1363.0 | 58.1, 58.9, 172.6 | 487.5       | 816.7          |

### Confirmation with uninstrumented artifacts

Timings in ms. Each cell gives median/p95 across batches as above. Ranges cover the three body medians. C denotes a fresh default guest. Numbers identify requests within a reusable guest.

| Mode   | Guest | Headers before | Headers after | Body before | Body after | Before range | After range |
| ------ | ----- | -------------- | ------------- | ----------- | ---------- | ------------ | ----------- |
| inline | C     | 3.57/4.10      | 3.70/4.35     | 3.71/4.25   | 3.79/4.48  | 3.66–3.76    | 3.75–3.83   |
| inline | 1     | 3.81/4.23      | 3.73/4.27     | 3.94/4.41   | 3.78/4.36  | 3.85–4.04    | 3.74–3.84   |
| inline | 2     | 2.89/3.16      | 2.95/3.16     | 2.95/3.28   | 3.01/3.24  | 2.91–3.10    | 2.84–3.05   |
| inline | 3     | 2.77/3.42      | 2.84/3.12     | 2.81/3.53   | 2.89/3.21  | 2.80–2.97    | 2.88–2.98   |
| inline | 4     | 2.91/3.21      | 2.88/3.16     | 2.99/3.33   | 2.95/3.22  | 2.95–3.03    | 2.92–3.07   |
| inline | 5     | 2.95/3.24      | 2.87/3.18     | 3.03/3.33   | 2.95/3.25  | 2.96–3.08    | 2.84–3.05   |
| esi    | C     | 4.85/5.50      | 3.94/4.58     | 4.89/5.56   | 3.97/4.65  | 4.82–10.91   | 3.90–8.33   |
| esi    | 1     | 5.02/5.42      | 4.13/6.07     | 5.05/5.47   | 4.17/6.17  | 4.94–10.91   | 4.03–8.67   |
| esi    | 2     | 0.50/0.68      | 0.47/1.72     | 0.52/0.74   | 0.51/1.92  | 0.51–3.20    | 0.46–3.12   |
| esi    | 3     | 0.47/0.63      | 0.47/1.36     | 0.50/0.68   | 0.50/1.48  | 0.48–3.40    | 0.49–2.98   |
| esi    | 4     | 0.45/0.71      | 0.46/1.42     | 0.48/0.75   | 0.49/1.50  | 0.45–2.90    | 0.45–3.10   |
| esi    | 5     | 0.47/0.60      | 0.49/1.66     | 0.49/0.67   | 0.52/1.78  | 0.49–3.39    | 0.47–3.31   |

The inline first-use digest and the full template digest each saved more
than the baseline range in every pair. The additional immediate hash within
a reusable ESI miss had a wider baseline range than its smallest saving.
The third batch also shifted ESI request times sharply on both versions.
Cold inline body time rose by 0.08 ms across batch medians, within the
0.10 ms baseline spread. Check both effects again without stripping.

### Linked comparison

Each timing cell lists the three batch medians in µs. The last two columns show the range of baseline medians and the smallest paired saving, also in µs.

| Page   | Guest   | Digest      | Original              | Candidate          | Range width | Minimum saving |
| ------ | ------- | ----------- | --------------------- | ------------------ | ----------- | -------------- |
| inline | cold 1  | immediate   | 292.1, 290.5, 137.1   | 7.4, 11.0, 4.6     | 155.1       | 132.5          |
| inline | reuse 1 | immediate   | 305.3, 133.2, 139.3   | 9.0, 7.2, 4.1      | 172.1       | 126.0          |
| esi    | cold 1  | full        | 1776.4, 822.2, 1751.6 | 10.3, 4.1, 10.6    | 954.2       | 818.0          |
| esi    | cold 1  | immediate   | 284.3, 134.8, 285.3   | 2.9, 0.6, 3.1      | 150.5       | 134.2          |
| esi    | cold 1  | fingerprint | 1952.3, 891.8, 1961.7 | 166.6, 71.0, 168.7 | 1069.9      | 820.9          |
| esi    | reuse 1 | full        | 1718.5, 825.2, 813.0  | 10.4, 5.0, 10.6    | 905.5       | 802.4          |
| esi    | reuse 1 | immediate   | 289.3, 135.4, 129.5   | 3.1, 0.8, 2.9      | 159.8       | 126.6          |
| esi    | reuse 1 | fingerprint | 1893.6, 883.9, 891.1  | 168.6, 62.7, 173.2 | 1009.7      | 717.9          |

#### Linked response times

Timings in ms. Each cell gives median/p95 across batches as above. Ranges cover the three body medians. C denotes a fresh default guest. Numbers identify requests within a reusable guest.

| Mode   | Guest | Headers before | Headers after | Body before | Body after | Before range | After range |
| ------ | ----- | -------------- | ------------- | ----------- | ---------- | ------------ | ----------- |
| inline | C     | 5.24/11.51     | 4.31/5.72     | 5.41/11.93  | 4.45/5.89  | 4.55–8.21    | 4.23–8.53   |
| inline | 1     | 3.99/9.36      | 3.92/4.83     | 4.17/9.50   | 3.99/4.91  | 4.10–8.87    | 3.87–8.84   |
| inline | 2     | 3.13/3.73      | 2.90/3.56     | 3.19/4.28   | 2.98/3.63  | 3.07–6.50    | 2.89–6.13   |
| inline | 3     | 3.11/3.80      | 3.02/3.40     | 3.17/3.88   | 3.09/3.49  | 3.15–5.82    | 3.07–6.47   |
| inline | 4     | 3.13/3.64      | 2.94/3.47     | 3.20/3.77   | 3.02/3.52  | 2.97–6.33    | 2.90–6.43   |
| inline | 5     | 3.00/3.77      | 3.04/3.43     | 3.07/4.24   | 3.11/3.52  | 3.04–6.86    | 2.95–6.41   |
| esi    | C     | 9.07/11.53     | 4.97/8.29     | 9.29/11.68  | 5.02/8.41  | 5.56–12.87   | 4.24–9.95   |
| esi    | 1     | 8.70/13.06     | 4.55/5.44     | 8.86/13.20  | 4.63/5.49  | 5.07–12.00   | 4.34–8.42   |
| esi    | 2     | 2.36/7.72      | 0.94/1.60     | 2.68/7.88   | 0.99/1.71  | 0.77–4.07    | 0.75–2.91   |
| esi    | 3     | 2.45/5.73      | 0.92/1.43     | 2.66/5.89   | 0.97/1.49  | 0.74–3.75    | 0.73–2.94   |
| esi    | 4     | 2.36/3.74      | 0.94/1.40     | 2.51/3.84   | 0.99/1.47  | 0.71–3.57    | 0.67–2.87   |
| esi    | 5     | 2.55/3.70      | 0.93/1.70     | 2.71/4.80   | 0.98/1.80  | 0.65–3.72    | 0.67–2.80   |

### Tail checks

Each stage cell gives the median of three batch p95s in µs, before → after. First use and hits are separate.

| Mode   | Guest   | Stage       | Packaged series probes | Linked series probes |
| ------ | ------- | ----------- | ---------------------- | -------------------- |
| inline | cold 1  | immediate   | 146.54 → 4.96          | 327.96 → 23.21       |
| inline | reuse 1 | immediate   | 149.00 → 4.75          | 182.79 → 14.42       |
| inline | reuse 2 | immediate   | 1.17 → 1.17            | 2.17 → 5.00          |
| esi    | cold 1  | immediate   | 141.92 → 1.25          | 396.17 → 5.54        |
| esi    | cold 1  | full        | 838.17 → 5.58          | 1912.00 → 13.46      |
| esi    | cold 1  | serialize   | 71.29 → 72.83          | 185.92 → 222.21      |
| esi    | cold 1  | fingerprint | 909.33 → 80.17         | 2113.71 → 241.92     |
| esi    | reuse 1 | immediate   | 150.50 → 0.83          | 141.67 → 5.83        |
| esi    | reuse 1 | full        | 842.54 → 5.58          | 947.21 → 11.88       |
| esi    | reuse 1 | serialize   | 60.33 → 63.83          | 96.92 → 204.75       |
| esi    | reuse 1 | fingerprint | 905.67 → 70.92         | 1093.67 → 234.29     |
| esi    | reuse 2 | full        | 3.42 → 1.38            | 9.46 → 17.08         |
| esi    | reuse 2 | serialize   | 64.33 → 59.25          | 94.33 → 221.21       |
| esi    | reuse 2 | fingerprint | 68.38 → 62.83          | 103.50 → 240.25      |

Complete body p95 in ms by paired batch for uninstrumented ESI hits.

| Comparison | Request | Batch 1      | Batch 2     | Batch 3      |
| ---------- | ------- | ------------ | ----------- | ------------ |
| Packaged   | 2       | 0.70 → 1.92  | 0.74 → 0.76 | 6.09 → 7.67  |
| Packaged   | 3       | 0.61 → 1.48  | 0.68 → 0.71 | 6.15 → 8.39  |
| Packaged   | 4       | 0.62 → 1.50  | 0.75 → 0.66 | 5.89 → 6.55  |
| Packaged   | 5       | 0.63 → 1.78  | 0.67 → 0.58 | 10.49 → 9.69 |
| Linked     | 2       | 9.81 → 6.86  | 1.05 → 1.34 | 7.88 → 1.71  |
| Linked     | 3       | 7.17 → 4.97  | 1.06 → 1.04 | 5.89 → 1.49  |
| Linked     | 4       | 8.32 → 9.98  | 1.24 → 1.24 | 3.84 → 1.47  |
| Linked     | 5       | 11.81 → 8.30 | 1.13 → 1.17 | 4.80 → 1.80  |

The second series reversed the direction of the inline body change and
many ESI hit p95 differences. Some packaged hit tails were higher in all
three batches. This deserves monitoring. On these hits the full hash was
already memoized, the immediate hash was absent and serialization remained.
The original and changed probe builds were identical across the two series
respectively. Even so, the second series had roughly twofold shifts in
baseline medians and the smallest paired savings fell inside those ranges.
No request latency conclusion follows from these comparisons.

The minimum empty scope was 83 ns in both the initial and first confirmation
series, with observed steps of about 42 ns. This bounds useful precision
for short stages. It does not calibrate all logging or instrumentation
overhead. Compare the uninstrumented artifacts for request timings.

### Scheduling control

To check the shifting baseline, repeat the packaged comparison with the
same background scheduling policy on both versions. On macOS prefix each
measurement command with `taskpolicy -b`, including the instrumented runs.
Use 31 groups, the same startup exclusion and the same alternating order.
This changes the scheduling policy for the client and its children. It
does not pin a CPU or simulate hosted Fastly.

For the final uninstrumented reusable ESI pair the candidate, then a replacement
baseline, exhausted the startup polls before any origin request. Set aside both
attempts and the first baseline partner. Repeat the complete pair with the
initial connection refusal retry limit increased from 300 to 3,000 in a
temporary script copy. Host load was still elevated. The measured request
timeout, success criteria and exclusion of one startup group stayed unchanged.
The 48 retained runs again include 4,320 measured responses after exclusions.

Each timing cell lists the three batch medians in µs. The last two columns show the range of baseline medians and the smallest paired saving, also in µs.

| Page   | Guest   | Digest      | Original               | Candidate           | Range width | Minimum saving |
| ------ | ------- | ----------- | ---------------------- | ------------------- | ----------- | -------------- |
| inline | cold 1  | immediate   | 719.9, 561.6, 572.8    | 9.9, 15.9, 14.7     | 158.3       | 545.7          |
| inline | reuse 1 | immediate   | 721.2, 744.3, 729.4    | 15.8, 15.8, 15.6    | 23.1        | 705.4          |
| esi    | cold 1  | full        | 4458.9, 3828.9, 4424.6 | 18.8, 18.5, 13.5    | 630.0       | 3810.4         |
| esi    | cold 1  | immediate   | 701.3, 697.3, 699.5    | 4.1, 3.7, 3.4       | 4.0         | 693.7          |
| esi    | cold 1  | fingerprint | 4795.4, 4175.5, 4706.3 | 366.1, 351.6, 232.6 | 619.9       | 3823.9         |
| esi    | reuse 1 | full        | 3034.3, 4094.1, 3816.0 | 17.1, 18.1, 16.9    | 1059.8      | 3017.2         |
| esi    | reuse 1 | immediate   | 507.5, 687.4, 684.2    | 4.0, 3.6, 3.5       | 179.9       | 503.5          |
| esi    | reuse 1 | fingerprint | 3331.4, 4461.6, 4010.1 | 327.5, 348.3, 319.3 | 1130.2      | 3003.9         |

#### Background response times

Timings in ms. Each cell gives median/p95 across batches as above. Ranges cover the three body medians. C denotes a fresh default guest. Numbers identify requests within a reusable guest.

| Mode   | Guest | Headers before | Headers after | Body before | Body after  | Before range | After range |
| ------ | ----- | -------------- | ------------- | ----------- | ----------- | ------------ | ----------- |
| inline | C     | 10.91/15.02    | 10.32/15.74   | 12.30/18.00 | 11.34/16.97 | 11.41–13.10  | 9.52–14.69  |
| inline | 1     | 10.66/18.63    | 11.22/15.32   | 11.58/19.03 | 11.73/16.20 | 10.76–13.73  | 11.03–13.95 |
| inline | 2     | 6.21/9.63      | 6.42/8.87     | 6.95/10.43  | 7.05/9.78   | 6.77–9.10    | 6.93–9.48   |
| inline | 3     | 6.54/10.29     | 6.61/9.60     | 7.32/11.05  | 7.38/10.17  | 6.59–9.01    | 7.00–8.92   |
| inline | 4     | 7.23/10.36     | 7.00/11.01    | 7.87/11.28  | 7.72/11.46  | 6.32–9.16    | 7.65–8.94   |
| inline | 5     | 6.76/9.15      | 6.63/11.41    | 7.55/10.36  | 7.82/12.22  | 6.31–9.14    | 6.90–9.64   |
| esi    | C     | 15.92/33.62    | 12.51/16.15   | 16.19/35.06 | 12.82/16.39 | 15.51–21.23  | 10.20–13.15 |
| esi    | 1     | 17.34/22.82    | 11.84/14.35   | 17.49/23.00 | 12.16/14.61 | 16.25–18.45  | 9.02–13.20  |
| esi    | 2     | 3.65/6.78      | 3.57/5.74     | 3.96/7.18   | 3.80/6.06   | 3.49–4.17    | 2.98–4.04   |
| esi    | 3     | 3.41/5.17      | 3.46/4.41     | 3.91/5.61   | 3.65/4.74   | 3.38–4.07    | 2.65–3.73   |
| esi    | 4     | 3.30/6.26      | 3.39/6.50     | 3.49/6.67   | 3.65/6.72   | 3.38–3.93    | 2.91–3.66   |
| esi    | 5     | 4.10/5.91      | 3.82/5.33     | 4.32/6.22   | 4.08/5.72   | 3.57–4.41    | 3.08–4.14   |

#### Background tail checks

Each stage cell gives the median of three batch p95s in µs, before → after. First use and hits are separate.

| Mode   | Guest   | Stage       | Priority series probes |
| ------ | ------- | ----------- | ---------------------- |
| inline | cold 1  | immediate   | 832.67 → 16.12         |
| inline | reuse 1 | immediate   | 1000.17 → 17.67        |
| inline | reuse 2 | immediate   | 7.12 → 5.83            |
| esi    | cold 1  | immediate   | 849.88 → 5.29          |
| esi    | cold 1  | full        | 4785.67 → 21.79        |
| esi    | cold 1  | serialize   | 530.33 → 418.50        |
| esi    | cold 1  | fingerprint | 5247.25 → 457.00       |
| esi    | reuse 1 | immediate   | 763.50 → 4.96          |
| esi    | reuse 1 | full        | 4679.54 → 21.04        |
| esi    | reuse 1 | serialize   | 381.54 → 478.00        |
| esi    | reuse 1 | fingerprint | 5106.96 → 520.21       |
| esi    | reuse 2 | full        | 29.71 → 21.62          |
| esi    | reuse 2 | serialize   | 363.79 → 379.54        |
| esi    | reuse 2 | fingerprint | 398.04 → 692.42        |

Complete body p95 in ms by paired batch for uninstrumented ESI hits.

| Comparison | Request | Batch 1     | Batch 2     | Batch 3      |
| ---------- | ------- | ----------- | ----------- | ------------ |
| Background | 2       | 5.54 → 6.06 | 7.18 → 5.49 | 16.02 → 9.83 |
| Background | 3       | 5.61 → 4.74 | 4.59 → 5.01 | 53.56 → 4.67 |
| Background | 4       | 6.67 → 6.72 | 7.16 → 4.87 | 5.37 → 8.04  |
| Background | 5       | 5.61 → 5.80 | 6.22 → 5.72 | 7.52 → 3.82  |

### Decision and validation

Keep the two generated digests. In the scheduling control, the smallest paired
saving for cold inline hashing was 545.7 µs against 158.3 µs baseline variation.
For the full hash on a cold ESI miss those figures were 3,810.4 and 630.0 µs.
The same test passed on first use in a reusable guest. Neither the absolute
times under background priority nor a general end-to-end speedup should be
projected onto Fastly. The regular-priority runs consistently avoided streaming
these bytes but varied too much for a precise latency prediction.

Keep only post-link debug removal for packaging. Both the original and stripped
modules passed all 12 Fastly startup cases before and after the JS change.
File digests were unchanged by smoke testing. The native publisher test checked
all 512 immediate selections. The Wasm tests covered both extremes. Separate
tests covered deferred and standalone scripts, stale versions, invalid config,
failed initialization followed by retry, successful reuse and request isolation.

Local adapter tests, target Clippy, native core and CLI tests, JS checks,
release producer tests, runtime startup tests and the Axum and Fastly HTML
auction controls passed. A Cloudflare deadline control timed out under load
and passed unchanged after compilation. Three stock celld outage checks failed
on macOS at the same assertions on the baseline and candidate. Docker was
unavailable for container checks. All 34 hosted checks passed on `34572ba71`, including Linux stock celld
and the container jobs. Main-branch and tag publication remain unverified.

## Rust runner verification against updated main

Compared `7c7e13be3` with `34572ba71` using the pinned macOS arm64 tools
above and each revision's locked dependencies. The runner now records the
validated script URLs after timing. The application code is unchanged since
`34572ba71`. The earlier Node results above remain separate.

Use the release and request commands above, embedding the full baseline
revision on both sides. Keep separate Cargo targets for archived sources
to avoid stale build script output. This run reused cached dependencies and
forced local crates to rebuild after a stale baseline generator caused a
candidate compile failure. No timings include compilation. The linked
candidate measured 108,626,173 bytes. Removing only debug sections saved
92,457,542 bytes. Compared with the original 109,041,554-byte baseline the
packaged candidate saved **92,872,923 bytes (85.2%)**. All four stripped
files matched independent `rust-objcopy --strip-debug` output. Baseline,
linked and packaged default builds passed all 12 startup checks each,
including malformed, tampered and invalid configuration.

| Artifact                   |       Bytes | SHA-256                                                            |
| -------------------------- | ----------: | ------------------------------------------------------------------ |
| `base-plain-cold.wasm`     | 109,041,554 | `4fbd606168b306f9680e5f0c4c41fdfc14f47e24c251cc547fcd097aa17764b5` |
| `base-plain-reuse.wasm`    | 109,123,544 | `9d9d52f37b73e81af24068a8f56c5dad8647c54b0d1426627452f38ef9776d5f` |
| `base-probes-cold.wasm`    | 109,046,353 | `67b2519af5341a8e9b8d1319a019f893e4bbce75b7195b789124851ef651737f` |
| `base-probes-reuse.wasm`   | 109,141,130 | `711b958fa71a55db5fc733453fbb31d71ced2b2fe19e709f8198f13934c447b7` |
| `base-stripped-cold.wasm`  |  16,211,469 | `85ff288c59becc9b96656289934820af6f2999a98d9cb1619e983ac612f98293` |
| `base-stripped-reuse.wasm` |  16,225,870 | `99161faf073c6097342e90f1b2a74631408cc71d0f9fa09c91a0d7b4e9e106d3` |
| `head-plain-cold.wasm`     | 108,626,173 | `13aeb6b17ea21e2edeea1cb60421e8e8f65f0b56392127d74eaeffe574fdddf3` |
| `head-plain-reuse.wasm`    | 108,708,086 | `855ee2bb8b83e3a38463c1fef0a014b2babbcef21fbdb37939c3fb37142612e0` |
| `head-probes-cold.wasm`    | 109,051,405 | `1152ee13a4d054561e719eebcee330c98d00ccd621d885c0ff02bdd659d78938` |
| `head-probes-reuse.wasm`   | 109,146,460 | `19afe1a7e785ef954a79578bf7a39133cc2999033fdd7de25aa68fa76e89a4ff` |
| `head-stripped-cold.wasm`  |  16,168,631 | `7520decb4d60fc1384ca129ff662e5edb649e30f2d53d8f60907f53eb5825ac4` |
| `head-stripped-reuse.wasm` |  16,182,625 | `50a930b2739e83229b2c4d1de6dcb96b9a4673c6912d9bef77224c57f5bb9ce5` |

Run the six modes as above with **31** groups per invocation, alternating
order across three paired batches at normal priority. Drop the first complete
group from raw `timings` and `stages` before calculating statistics. The
runner's built-in summaries include that group. Each remaining batch has
30 observations per ordinal. Across 144 runs, 13,392 pages passed and
12,960 remained after warm-up. One extra baseline probe run failed the guest continuity
check for request bypass in batch one. Its exact cause is unknown. The pair
was restarted with identical settings and passed. Only complete verified
sequences contribute to reuse results.

All 6,696 instrumented pages had one geo lookup. Startup validation and
registry construction ran once per guest. Signed requests still read the key
each time. The first inline and full template hashes switched from streaming
to generated digests. The auction fixture still streamed its distinct
selection once per guest. Script URLs matched between revisions, and the
runner checked each version against the SHA-256 of the served bytes. ESI
misses reached origin and subsequent hits avoided it. Both bypass cases
reached origin.

### Targeted stage times in microseconds

Each triple lists batch medians. The p95 column compares the middle of three
nearest-rank p95 values. Compare the smallest paired median saving with the
range of baseline medians before attributing a gain.

| Mode   | Guest and ordinal | Stage       | Main                     | Candidate             | p95            | Baseline range | Minimum saving |
| ------ | ----------------- | ----------- | ------------------------ | --------------------- | -------------- | -------------: | -------------: |
| inline | cold 1            | immediate   | 135.96 / 132.00 / 144.98 | 4.02 / 4.83 / 4.98    | 259.88 → 5.67  |          12.98 |         127.17 |
| esi    | cold 1            | full        | 832.08 / 836.31 / 816.35 | 3.27 / 4.40 / 5.46    | 843.62 → 6.62  |          19.96 |         810.90 |
| esi    | cold 1            | fingerprint | 895.60 / 899.31 / 885.60 | 62.90 / 72.10 / 79.25 | 915.04 → 86.17 |          13.71 |         806.35 |
| inline | reuse 1           | immediate   | 136.75 / 138.40 / 139.46 | 4.67 / 3.54 / 3.50    | 172.67 → 10.25 |           2.71 |         132.08 |
| esi    | reuse 1           | full        | 837.88 / 833.35 / 822.88 | 4.90 / 4.92 / 5.77    | 853.54 → 6.88  |          15.00 |         817.10 |
| esi    | reuse 1           | fingerprint | 893.15 / 896.92 / 901.90 | 72.06 / 74.15 / 79.90 | 931.33 → 86.29 |           8.75 |         821.08 |
| inline | reuse 2           | immediate   | 1.69 / 0.54 / 1.44       | 1.42 / 0.56 / 0.69    | 1.62 → 1.38    |           1.15 |          -0.02 |
| esi    | reuse 2           | full        | 1.58 / 2.17 / 3.92       | 2.31 / 3.00 / 3.35    | 4.00 → 4.75    |           2.33 |          -0.83 |
| esi    | reuse 2           | fingerprint | 58.38 / 62.12 / 83.54    | 70.85 / 77.35 / 84.42 | 77.96 → 92.71  |          25.17 |         -15.23 |

### Uninstrumented response times in milliseconds

Each cell compares main → packaged candidate, with median/p95 taken
separately across the three batch statistics. Ranges show the lowest and
highest batch medians for complete bodies. Reuse ordinals 1 through 5
share one verified instance per sequence.

| Mode     | Guest and ordinal | Headers               | Complete body         | Body median ranges     |
| -------- | ----------------- | --------------------- | --------------------- | ---------------------- |
| inline   | cold 1            | 4.14/4.91 → 4.21/4.82 | 4.30/5.07 → 4.27/4.89 | 4.25–4.45 → 4.16–4.29  |
| inline   | reuse 1           | 3.75/4.59 → 3.81/4.56 | 3.91/4.72 → 3.85/4.62 | 3.75–4.31 → 3.78–4.22  |
| inline   | reuse 2           | 2.97/3.49 → 3.03/3.44 | 3.02/3.55 → 3.07/3.50 | 2.95–3.28 → 2.83–3.13  |
| inline   | reuse 3           | 2.94/3.40 → 2.92/3.44 | 2.98/3.45 → 2.97/3.49 | 2.95–3.12 → 2.91–3.25  |
| inline   | reuse 4           | 2.93/3.56 → 2.93/3.39 | 2.97/3.59 → 2.98/3.42 | 2.97–3.37 → 2.85–2.99  |
| inline   | reuse 5           | 3.03/3.45 → 2.92/3.37 | 3.08/3.50 → 2.95/3.43 | 3.00–3.26 → 2.90–3.15  |
| esi      | cold 1            | 4.92/5.93 → 4.87/5.25 | 4.93/5.95 → 4.88/5.26 | 4.74–5.33 → 4.11–5.35  |
| esi      | reuse 1           | 5.73/6.46 → 4.48/6.83 | 5.75/6.47 → 4.50/6.84 | 5.07–5.89 → 4.48–4.75  |
| esi      | reuse 2           | 0.89/1.11 → 0.81/1.61 | 0.97/1.22 → 0.87/1.66 | 0.53–1.26 → 0.76–1.01  |
| esi      | reuse 3           | 0.89/1.06 → 0.76/2.32 | 0.96/1.19 → 0.82/2.40 | 0.49–1.07 → 0.76–1.01  |
| esi      | reuse 4           | 0.88/1.04 → 0.74/1.52 | 0.95/1.11 → 0.80/1.65 | 0.48–1.18 → 0.77–0.97  |
| esi      | reuse 5           | 0.85/1.23 → 0.81/1.11 | 0.91/1.34 → 0.86/1.20 | 0.50–1.12 → 0.70–0.91  |
| signed   | cold 1            | 4.43/5.75 → 4.73/6.12 | 4.83/6.07 → 5.18/6.47 | 4.69–5.29 → 4.75–5.58  |
| signed   | reuse 1           | 4.50/5.76 → 4.68/5.99 | 4.87/6.11 → 5.13/6.38 | 4.76–5.07 → 4.72–5.14  |
| signed   | reuse 2           | 3.25/4.45 → 3.69/4.87 | 3.53/4.68 → 3.94/5.09 | 3.43–3.69 → 3.49–4.05  |
| signed   | reuse 3           | 3.52/4.64 → 3.31/4.80 | 3.73/4.88 → 3.51/4.98 | 3.60–4.20 → 3.41–3.79  |
| signed   | reuse 4           | 3.32/4.42 → 3.33/4.70 | 3.53/4.65 → 3.57/5.22 | 3.52–3.56 → 3.51–3.65  |
| signed   | reuse 5           | 3.37/4.88 → 3.35/4.54 | 3.59/5.06 → 3.70/4.96 | 3.42–4.03 → 3.45–4.18  |
| unsigned | cold 1            | 5.16/6.26 → 5.06/5.89 | 5.61/6.65 → 5.46/6.32 | 5.35–5.79 → 5.04–6.03  |
| unsigned | reuse 1           | 4.91/5.74 → 4.59/5.63 | 5.21/6.13 → 4.98/6.43 | 4.14–5.39 → 4.63–5.62  |
| unsigned | reuse 2           | 3.60/4.63 → 3.53/4.53 | 3.81/4.90 → 3.73/4.81 | 3.22–3.94 → 3.11–3.98  |
| unsigned | reuse 3           | 3.42/4.23 → 3.75/4.53 | 3.62/4.46 → 3.97/4.74 | 3.16–4.13 → 3.35–4.14  |
| unsigned | reuse 4           | 3.83/4.27 → 3.74/4.68 | 4.03/4.64 → 3.95/4.87 | 3.01–4.08 → 3.24–4.03  |
| unsigned | reuse 5           | 3.30/4.59 → 3.73/4.53 | 3.58/4.79 → 4.02/4.68 | 3.05–3.96 → 3.25–4.15  |
| private  | cold 1            | 4.99/6.32 → 5.06/5.84 | 5.17/6.48 → 5.14/5.92 | 4.91–5.98 → 3.98–5.38  |
| private  | reuse 1           | 5.39/6.79 → 4.17/5.61 | 5.57/6.89 → 4.25/5.70 | 5.50–5.94 → 4.20–4.75  |
| private  | reuse 2           | 3.64/4.75 → 3.13/4.44 | 3.70/4.85 → 3.18/4.51 | 3.69–3.83 → 2.96–3.37  |
| private  | reuse 3           | 3.63/4.40 → 3.29/4.06 | 3.70/4.45 → 3.40/4.15 | 3.22–3.75 → 3.00–3.59  |
| private  | reuse 4           | 3.54/4.48 → 3.44/4.36 | 3.62/4.54 → 3.50/4.43 | 3.53–3.65 → 3.15–3.55  |
| private  | reuse 5           | 3.53/4.38 → 3.31/4.14 | 3.62/4.47 → 3.39/4.22 | 3.21–3.66 → 3.12–3.85  |
| bypass   | cold 1            | 4.60/5.32 → 4.36/5.07 | 4.78/5.48 → 4.43/5.15 | 4.37–5.92 → 4.20–29.86 |
| bypass   | reuse 1           | 4.42/5.14 → 4.38/5.28 | 4.57/5.25 → 4.45/5.41 | 4.43–5.19 → 4.08–4.79  |
| bypass   | reuse 2           | 3.46/4.29 → 3.32/4.07 | 3.53/4.41 → 3.39/4.16 | 3.32–3.73 → 3.09–3.52  |
| bypass   | reuse 3           | 3.18/4.09 → 3.18/3.98 | 3.24/4.14 → 3.25/4.26 | 2.91–3.90 → 3.13–3.38  |
| bypass   | reuse 4           | 3.39/4.20 → 3.32/3.98 | 3.45/4.27 → 3.41/4.03 | 3.17–3.91 → 3.16–3.48  |
| bypass   | reuse 5           | 3.32/4.22 → 3.05/4.04 | 3.38/4.30 → 3.09/4.08 | 3.19–3.86 → 3.07–3.35  |

Both targeted first-use hash savings exceeded baseline variation in every
pair. Reused second requests already avoided streaming. All reported heap
counters were 4 MiB at the fixture's resolution. The signed cold body median
rose from 4.83 to 5.18 ms. Individual pairs were 4.69 → 5.58, 4.83 → 4.75
and 5.29 → 5.18 ms. The change in direction and unchanged signing and
fallback hash counts do not establish a cause. Cold request bypass also
spiked in the first pair (body median 5.92 → 29.86 ms, p95 11.10 → 43.24 ms).
We retained that batch. Later medians were 4.37 → 4.43 and 4.78 → 4.20 ms.
The cause of the spike remains unknown. No header or body median
or p95 regression exceeded its baseline range in all three pairs. These
local timings do not establish a general latency improvement on Fastly.

The parity job tests the runner and compiles the instrumentation tool.
A separate job exports and builds the probed Wasm guest on pushes to `main`. Measurements stay local. A local negative control injected a
compilation error into the exported guest and the build rejected it.
