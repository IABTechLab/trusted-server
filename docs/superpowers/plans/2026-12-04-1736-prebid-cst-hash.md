# Prebid consent hash implementation plan

**Goal:** Match Prebid.js 11.x consent hashing without changing legacy defaults.

**Architecture:** A typed Prebid setting selects the TCF field list, COPPA hash and
contribution of a consent handler without data. The
identity application resolves it at startup and passes it to request-local
SharedID write-back; consent enforcement and GPP normalization stay unchanged.

**Technology:** Rust 2024, Serde, existing cyrb53 implementation, Node.js for
independent upstream vectors and runtime probes.

## Tasks

- [x] Resolve the reproduced COPPA difference: three formats approved.
- [x] Reproduce the issue's vectors from exact tagged upstream sources in a
      temporary script, including combined TCF/GPP sentinel controls.
- [x] Add tests in `integrations/prebid.rs` for omitted, explicit and invalid
      `consent_hash_format`; run them before implementing the enum/config field.
- [x] Add tests in `ec/sharedid.rs` for modern null-AC and combined GPP;
      preserve legacy vectors. Observe failing expectations before changing the
      hash function to accept the selected format.
- [x] Resolve the format with typed parsing in `ec/app.rs` at construction,
      propagate through `ec/app/lifecycle.rs` into `SharedIdRequest`, and cover
      real write-back plus unchanged-cookie behavior. Keep existing constructors
      defaulting to legacy and reject bad configuration at startup.
- [x] Update `trusted-server.example.toml`,
      `docs/guide/integrations/prebid.md`, and `docs/guide/edge-cookies.md` with
      the setting, compatibility boundary, and deferred AC/GCM cases.
- [x] Run native core targeted tests and clippy, `cargo test-axum`,
      `cargo clippy-axum`, Rust formatting and changed-document formatting using
      the repository's tool pins. Do not run the full CI suite.
- [x] Independently review the complete change against base `80d1ee52f` and
      #1736's acceptance criteria; fix substantive findings and reverify.
- [x] Run Axum with temporary fictional config and a local origin; compare
      the original three formats with tagged Prebid calculations and replay cookies for a
      second navigation. Retain exact evidence outside the repository.
- [x] Round 3: add `with-null-hash` for 11.54 onward and make
      `with-coppa` and `with-addtl-consent` contribute an empty string for a
      handler without data, matching tagged 11.14 through 11.53 handler
      caching. Recompute unit, GPP and application write-back vectors.
- [ ] Present verified changes and a proposed signed commit for approval.
      Do not commit, push, create a PR, or post comments before explicit approval.

## Review log

- Round 1: application wiring and targeted checks are sufficient; include
  startup rejection and disabled integration behavior.
- Round 2: revised three-format plan has no blocking findings. Include
  intermediate and absent-TCF vectors as well as GPP controls.

## Verification results

- Rust 1.98.1 and Node.js 24.20.0 used for builds and upstream vectors.
- Native core EC tests: 794 passed. Prebid tests: 187 passed. Configuration,
  tagged hashes, GPP sentinels and full EC POST cookie replay are covered.
- Axum tests: 147 passed, 4 ignored. Local socket tests required permission
  to bind loopback ports. Expanded Axum clippy command passed:
  `cargo clippy --locked -p trusted-server-adapter-axum --all-targets --all-features -- -D warnings`.
- Core production-library clippy passed. Core native all-targets clippy
  initially failed on existing `test_support.rs:208` (`result_large_err`).
  The same failure was reproduced on base `80d1ee52f`. A scoped allowance
  now documents the test helper's intentional full-response error contract;
  its signature and behavior are unchanged. Final native lint was rerun.
- Rust formatting, changed-document formatting, whitespace and changed-line
  URL-host checks passed. Core documentation built with 31 warnings.
- Local Axum with the supported `geo-cloudfront` feature and synthetic
  protected GB ingress matched tagged Prebid on all three settings. Every
  second navigation preserved both SharedID cookies. Omitting the setting
  produced legacy hashes that differed from each newer Prebid control.
  Actual prepared local record storage was populated; consent enforcement
  and age checking remained enabled. No browser was used.
- The complete CI suite, other adapter runtimes and deployed pages were not
  exercised. Nonempty AC, enabled GCM and publisher COPPA=true remain outside
  the supported parity cases.
- Round 3 recomputed vectors with a port of each regime's tagged handler
  caching. Its legacy and 11.54 results reproduce the earlier vectors. Native
  core consent-hash, startup and application write-back tests pass; disabling
  the empty contribution fails the unit, GPP and application vectors. The
  earlier Axum runtime comparison used the original formula and is not
  repeated for the corrected intermediate formats.
