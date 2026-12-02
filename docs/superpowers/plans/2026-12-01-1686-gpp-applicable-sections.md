# Governing GPP Sections Implementation Plan (#1686)

**Spec:** `docs/superpowers/specs/2026-12-01-1686-gpp-applicable-sections-design.md`

**Goal:** Resolve the `main`-scoped portion of #1686 so Trusted Server derives
governing GPP sections (TCF applicability, US opt-out evaluation, and
`regs.gpp_sid`) from `__gpp_sid` (`applicableSections`) with `-1` and `0`
sentinel handling, while keeping conflict surface with PRs #1714 and #1717
small.

**Architecture:** Parse `__gpp_sid` into `Option<Vec<i32>>` (`-1..=65535`),
classify once into `GppApplicability` (`NoneApplicable` / `Explicit` /
`FallbackToHeader`), and pass `&GppApplicability` into a `pub(crate)` GPP decode
helper. Store both `applicable_sections` (raw parsed CMP list) and
`gpp_section_ids` (resolved `Option<Vec<i32>>` for `regs.gpp_sid`) on
`ConsentContext`, keeping `GppConsent`'s `Option<bool>` US opt-out shape and
`decode_gpp_string(&str)` intact.

**Tech stack:** Rust (`trusted-server-core`), TypeScript (`trusted-server-js`),
Markdown (`docs/guide/integrations/`).

## Tasks 1–4 (single Rust compile unit)

Tasks 1–4 switch `ConsentContext.gpp_section_ids`, `parse_gpp_sid_cookie`,
`has_eu_tcf_signal`, and `RegsExt.gpp_sid` from `u16` to `i32` together. Apply
all four before running the focused `trusted-server-core` test loop.

### Task 1: Consent types and OpenRTB `RegsExt` (`i32` section IDs)

Files:

- `crates/trusted-server-core/src/consent/types.rs`
- `crates/trusted-server-core/src/openrtb.rs`

Steps:

- [x] Add `pub applicable_sections: Option<Vec<i32>>` to `ConsentContext` with
      doc comments explaining CMP sentinel preservation (`[-1]`, `[0]`).
- [x] Change `ConsentContext.gpp_section_ids` from `Option<Vec<u16>>` to
      `Option<Vec<i32>>` and update its doc comment (removing stale "transport
      hint" wording to state `__gpp_sid` is authoritative).
- [x] Include `self.applicable_sections.is_none()` in `ConsentContext::is_empty()`.
- [x] Change `RegsExt.gpp_sid` from `Option<Vec<u16>>` to `Option<Vec<i32>>`
      and update its unit test in `openrtb.rs` (add a `[-1]` serialization check).

### Task 2: `__gpp_sid` parsing and scoped GPP decoding

File: `crates/trusted-server-core/src/consent/gpp.rs`

Steps:

- [x] Update `parse_gpp_sid_cookie(raw: &str)` to return `Option<Vec<i32>>`,
      accepting `-1..=65535` and skipping invalid or out-of-range entries.
      Update its doc comment (removing "transport hint" wording).
- [x] Add `pub(crate) enum GppApplicability { NoneApplicable, FallbackToHeader, Explicit(Vec<u16>) }`
      and `pub(crate) fn classify_applicable_sections(sections: Option<&[i32]>) -> GppApplicability`.
- [x] Add `pub(crate) fn decode_gpp_string_with_applicability(gpp_string: &str, applicability: &GppApplicability) -> Result<GppConsent, Report<ConsentDecodeError>>`:
  - `NoneApplicable`: `eu_tcf = None`, `us_sale_opt_out = None`.
  - `Explicit(ids)`: decode `eu_tcf` only if `ids.contains(&2)`; filter
    `decode_us_sale_opt_out` loop to US sections in `ids`.
  - `FallbackToHeader`: decode `eu_tcf` and all header US sections as today.
- [x] Keep `pub fn decode_gpp_string(gpp_string: &str)` delegating to
      `decode_gpp_string_with_applicability(gpp_string, &GppApplicability::FallbackToHeader)`
      and leave `us_sale_opt_out_from_section` untouched.
- [x] Add unit tests covering:
  - `parse_gpp_sid_cookie`: `"-1"`, `"0"`, `" -1 "`, `"7, 8"`, out-of-range
    `"-2"` and `"65536"`, mixed valid/invalid tokens.
  - `classify_applicable_sections` and `decode_gpp_string_with_applicability`:
    `[2, 7]` with `[7]`, `[2]`, `[-1]`, `[0]`, `None`; `[7, 9]` (non-opt-out +
    opt-out) with `[7]`, `[9]`, `[7, 9]`; mixed sentinels `[-1, 7]`, `[0, 7]`,
    `[-1, 0]`; applicable US section missing from header.

### Task 3: Consent pipeline governing-section resolution

File: `crates/trusted-server-core/src/consent/mod.rs`

Steps:

- [x] Update `has_eu_tcf_signal` to accept `Option<&[i32]>` and compare against
      `i32::from(GPP_SECTION_ID_TCF_EU_V2)`.
- [x] Update `build_consent_context` (proxy mode) to populate both
      `applicable_sections` and `gpp_section_ids` from `parse_gpp_sid_cookie`.
- [x] Review follow-up: share `gpp::resolve_gpp_section_ids` between proxy and
      decode mode (proxy drops stray sentinels such as `[-1, 7]` → `[7]`),
      log at `info` when an explicit `__gpp_sid` shares no section with the
      decoded header, and keep a single `GPP_SECTION_ID_TCF_EU_V2` constant in
      `gpp.rs`.
- [x] Update `build_context_from_signals`:
  - Parse `applicable_sections` first from `signals.raw_gpp_sid` and classify
    once with `gpp::classify_applicable_sections(applicable_sections.as_deref())`.
  - Decode `__gpp` via `gpp::decode_gpp_string_with_applicability` with
    warn-on-error behavior matching `decode_or_warn`.
  - Resolve `gpp_section_ids` from the classification + decoded header fallback:
    - `NoneApplicable` → `Some(vec![-1])`
    - `Explicit(ids)` → `Some(ids mapped to i32)`
    - `FallbackToHeader` → decoded header IDs if present, else `Some(vec![0])`
      when `applicable_sections` is all `0`, else `None` (including `[-1, 0]`
      with undecodable/absent `__gpp`).
  - Compute `gdpr_applies` from `raw_tc_string.is_some()` and `gpp_section_ids`.
- [x] Leave `effective_tcf`, `apply_tcf_conflict_resolution`, `allows_ec_creation`,
      and `has_explicit_ec_withdrawal` untouched (decoding already omits `eu_tcf`
      when section 2 does not apply).
- [x] Add unit tests covering:
  - US request (`UsState("CA")`) with GPP `[2, 7]` and `__gpp_sid=7`:
    `gdpr_applies == false`, `gpp.eu_tcf.is_none()`, `gpp_section_ids == Some(vec![7])`,
    `consent_allows_server_side_auction == true`, `allows_eid_persistence == true`,
    EC creation/withdrawal governed solely by section 7.
  - Multi-US GPP `[7, 9]` (7 allows, 9 opts out) with `__gpp_sid=7` vs `__gpp_sid=9`.
  - GPP `[2, 7]` with `__gpp_sid=-1` across `NonRegulated`, `UsState`, and
    `Gdpr` jurisdictions (geo decides with no GPP signal).
  - GPP `[2, 7]` with `__gpp_sid=0` and absent `__gpp_sid` (falls back to `[2, 7]`).
  - Undecodable/absent `__gpp` with `__gpp_sid="-1,0"` (`gpp_section_ids == None`,
    `gdpr_applies == false`) and `__gpp_sid="0"` (`gpp_section_ids == Some(vec![0])`).
  - Proxy mode with `__gpp_sid=-1`, `__gpp_sid=0`, `__gpp_sid=7`,
    `__gpp_sid=2,6`, and standalone `euconsent-v2` + `__gpp_sid=7`.
  - Standalone `euconsent-v2` + GPP `[2, 7]` + `__gpp_sid=7` (no spurious TCF
    conflict resolution against inapplicable GPP section 2).
  - Applicable section `2` absent from header `[7]` (`gdpr_applies == true`,
    `eu_tcf.is_none()`, fails closed).

### Task 4: OpenRTB `regs.gpp_sid` and cookie forwarding

Files:

- `crates/trusted-server-core/src/integrations/prebid.rs`
- `crates/trusted-server-core/src/auction/openrtb.rs`
- `crates/trusted-server-core/src/integrations/aps.rs`
- `crates/trusted-server-core/src/integrations/adserver_mock.rs` (verify)

Steps:

- [x] Update `build_regs` in `prebid.rs`, `auction/openrtb.rs` (Prebid,
      Standard, APS profiles), and `aps.rs` (test parity) to pass
      `Option<Vec<i32>>` directly to `Regs.gpp_sid` and `RegsExt.gpp_sid`.
- [x] Review follow-up: adopt Option B for the Prebid Server and Standard
      profiles via `consent::regs_gpp_fields`, omitting `regs.gpp` and
      `regs.gpp_sid` when `regs.gdpr = 1` outside `UsState` and the governing
      sections exclude `2`; APS and `UsState` requests keep GPP.
- [x] Leave `ConsentCookieForwarding::body_consent` untouched for
      `applicable_sections` (its output only feeds `build_regs`).
- [x] Update `prebid_cookie_value` and `valid_prebid_cookie_value` in
      `prebid.rs` so comma/whitespace-normalized `__gpp_sid` entries accept
      `"-1"` alongside ASCII decimal digits, keeping single-value framing checks
      unchanged (no semantic interpretation).
- [x] Add unit tests in `prebid.rs` and `auction/openrtb/tests.rs` verifying:
  - End-to-end US context (`[2, 7]` header, `__gpp_sid=7`) emits
    `regs.gdpr == Some(false)` (`0`, not `1`), `regs.gpp_sid == [7]`, and
    `regs.ext.gpp_sid == [7]`.
  - `gpp_section_ids = Some(vec![-1])` emits `regs.gpp_sid == [-1]` and
    `regs.ext.gpp_sid == [-1]`.
  - Cookie forwarding accepts `__gpp_sid=-1`, `__gpp_sid=" -1 "`,
    `__gpp_sid=0`, and `__gpp_sid="-1, 7"` while rejecting malformed
    comma-separated values such as `__gpp_sid="-2, 7"` or trailing commas.

## Task 5: Browser JS mirrors (`osano` and `sourcepoint`) and integration docs

Files:

- `crates/trusted-server-js/lib/src/integrations/osano/index.ts`
- `crates/trusted-server-js/lib/test/integrations/osano/index.test.ts`
- `crates/trusted-server-js/lib/src/integrations/sourcepoint/index.ts`
- `crates/trusted-server-js/lib/test/integrations/sourcepoint/index.test.ts`
- `docs/guide/integrations/osano.md`
- `docs/guide/integrations/sourcepoint.md`

Steps:

- [x] In `osano/index.ts`, update `shouldWriteGppSid` to accept non-empty arrays
      of integers in `-1..=65535` (writing `__gpp_sid=-1` for `[-1]` and
      `__gpp_sid=0` for `[0]`; clearing `__gpp_sid` only for empty `[]` or
      `undefined`).
- [x] Update `osano/index.test.ts` (`[-1]` and `[0]` write `__gpp_sid`; `[]`
      and `undefined` clear it).
- [x] In `sourcepoint/index.ts`:
  - Validate `applicableSections` entries as integers in `-1..=65535` on both
    `gppData` and section-object shapes.
  - Remove the `sectionIdsFromConsentStrings(section.consentStrings)` fallback
    so missing `applicableSections` clears `__gpp_sid` instead of writing header
    section IDs.
- [x] Add unit tests in `sourcepoint/index.test.ts` for `[-1]` and `[0]`
      mirroring across both payload shapes and for clearing `__gpp_sid` when
      only `consentStrings` is present without `applicableSections`.
- [x] Update `docs/guide/integrations/osano.md` and
      `docs/guide/integrations/sourcepoint.md` to document `__gpp_sid` mirroring
      for `-1` and `0` (and Sourcepoint clearing `__gpp_sid` when
      `applicableSections` is absent).

## Task 6: Verification and CI gates

- [x] Focused Rust iteration loop (native `trusted-server-core` unit tests):
  - `cargo test -p trusted-server-core --target x86_64-unknown-linux-gnu --lib consent::` (133 passed)
  - `cargo test -p trusted-server-core --target x86_64-unknown-linux-gnu --lib openrtb::` (passed)
  - `cargo test -p trusted-server-core --target x86_64-unknown-linux-gnu --lib integrations::prebid` (183 passed)
  - `cargo test -p trusted-server-core --target x86_64-unknown-linux-gnu --lib auction::openrtb` (31 passed)
- [x] Focused JS iteration loop:
  - `cd crates/trusted-server-js/lib && npx vitest run test/integrations/osano test/integrations/sourcepoint` (3 files, 55 passed, 0 type errors)
- [x] Full repository CI gates:
  - `cargo fmt --all -- --check`: passed
  - All 8 clippy aliases (`clippy-fastly`, `clippy-axum`, `clippy-cloudflare`, `clippy-cloudflare-wasm`, `clippy-spin-native`, `clippy-spin-wasm`, `clippy-cli`, `clippy-codegen`) + `template_build_digest` clippy: passed
  - Native `trusted-server-core` (`3416 passed, 2 ignored`), `template_build_digest`, `trusted-server-openrtb`, `cargo test-axum`, `cargo test-cloudflare`, `cargo test-spin`, and `parity` (`29 passed`): passed
  - Fastly WASM test binaries (`test-fastly` and `test-fastly-reuse`): compiled cleanly for `wasm32-wasip1`; local runtime execution skipped because host `viceroy` is `0.17.0` instead of `.tool-versions` `0.22.0` (`fastly_compute_runtime::has_domain_inspector` import missing in `0.17.0`)
  - `cd crates/trusted-server-js/lib && npm run build && npx vitest run && npm run format`: 13 modules built, 80 files / 3,303 tests passed, 0 type errors, Prettier passed
  - `cd docs && npm run format` and root/crate Markdown Prettier check: passed
  - `scripts/lint-wasm-clock.sh`: passed
  - `cargo run --manifest-path crates/trusted-server-cli/Cargo.toml --target x86_64-unknown-linux-gnu --bin ts -- dev lint domains --changed-vs origin/main`: passed

## Follow-up tracked for `rc/identity` (separate PR after merge to `rc/identity`)

- [ ] `crates/trusted-server-js/lib/src/shared/gpp_capture.ts:206`: accept
      `id >= -1 && id <= 65535`.
- [ ] `crates/trusted-server-core/src/ec/consent_update.rs:135`: accept
      `(-1..=65535).contains(id)`.
- [ ] `crates/trusted-server-core/src/ec/app/route.rs:255`: accept
      `(-1..=65535).contains(id)`.
- [ ] `crates/trusted-server-core/src/ec/sharedid.rs:605`: compute
      `prebid_consent_hash` from `consent.applicable_sections` (defaulting to
      `[]`), matching Prebid.js `src/consentHandler.ts`, with parity vectors.
