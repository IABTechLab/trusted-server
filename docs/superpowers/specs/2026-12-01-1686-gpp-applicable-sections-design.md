# Governing GPP Sections From CMP Applicable Sections (#1686)

## Problem and scope

Issue #1686 tracks how Trusted Server resolves which sections of a GPP string
govern consent enforcement and OpenRTB forwarding.

Today, `build_context_from_signals` (`crates/trusted-server-core/src/consent/mod.rs`)
takes section IDs from the decoded GPP string header and falls back to the
`__gpp_sid` cookie only when the string fails to decode. Meanwhile:

- `decode_gpp_string` (`crates/trusted-server-core/src/consent/gpp.rs`) decodes
  EU TCF (section 2) whenever present in the header and aggregates every US
  section (`7..=23`) in the header.
- Any section 2 in the header sets `gdpr_applies = true`, causing US requests
  carrying a multi-section GPP string (for example `[2, 7]`) with `__gpp_sid=7`
  to hit GDPR gates and emit `regs.gdpr = 1`.
- `regs.gpp_sid` and `regs.ext.gpp_sid` forward the header section list instead
  of the applicable sections.
- `parse_gpp_sid_cookie` parses into `Vec<u16>`, dropping `-1` so `__gpp_sid=-1`
  silently degrades into header fallback — the opposite of "no section applies".
- `prebid_cookie_value` / `valid_prebid_cookie_value` reject `-1` when trimmed
  or comma-separated.
- The Osano browser mirror (`crates/trusted-server-js/lib/src/integrations/osano/index.ts`)
  strips `__gpp_sid` when `applicableSections` contains `-1`, forcing the server
  into header fallback.
- The Sourcepoint browser mirror (`crates/trusted-server-js/lib/src/integrations/sourcepoint/index.ts`)
  falls back to `sectionIdsFromConsentStrings(section.consentStrings)` when
  `applicableSections` is missing, which writes header section IDs into
  `__gpp_sid` as if they were CMP-declared applicable sections.

### Applicable standards

- IAB GPP Implementation Guide 3.3: `applicableSections` is separate from the
  range-encoded header section list.
- IAB GPP CMP API: `[-1]` means no section is applicable; `[0]` means
  undetermined.
- OpenRTB 2.6 `regs.gpp_sid`: section(s) of the string that apply to this
  transaction (`repeated int32`).

### Scope boundary (`main` PR vs `rc/identity` follow-up)

This spec covers the PR targeting `main`:

- Consent decoding, governing-section resolution, `ConsentContext`, OpenRTB
  forwarding (`prebid`, `auction/openrtb`, `aps`, `adserver_mock`, `openrtb`),
  and consent-cookie forwarding normalization.
- Browser GPP mirrors on `main`: `osano` and `sourcepoint`, plus their
  integration guides (`docs/guide/integrations/osano.md`,
  `docs/guide/integrations/sourcepoint.md`).

Four `rc/identity`-only touchpoints cited in #1686 do not exist on `main` and
are scoped to a small follow-up once this PR merges into `rc/identity`:

- `crates/trusted-server-js/lib/src/shared/gpp_capture.ts` (accept `-1` and `0`
  in `applicableSections`)
- `crates/trusted-server-core/src/ec/consent_update.rs` (accept `-1..=65535` in
  POST body)
- `crates/trusted-server-core/src/ec/app/route.rs` (accept `-1..=65535` in POST
  body)
- `crates/trusted-server-core/src/ec/sharedid.rs` (compute Prebid `_cst` hash
  from `ConsentContext.applicable_sections`)

## Design

### Data model

In `crates/trusted-server-core/src/consent/types.rs`:

- Add `pub applicable_sections: Option<Vec<i32>>` to `ConsentContext`: the raw
  parsed `__gpp_sid` list, preserving CMP sentinel values (`[-1]`, `[0]`)
  verbatim so downstream consumers (including `rc/identity` SharedID `_cst`
  hashing) can distinguish an explicit CMP list from header fallback.
- Change `ConsentContext.gpp_section_ids` from `Option<Vec<u16>>` to
  `Option<Vec<i32>>`: the effective section IDs forwarded in `regs.gpp_sid` and
  `regs.ext.gpp_sid`. Update doc comments in `types.rs`, `gpp.rs`, and `mod.rs`
  that currently describe `__gpp_sid` as a "transport hint" to state that
  `__gpp_sid` is authoritative for governing-section selection.
- Update `ConsentContext::is_empty()` to check
  `self.applicable_sections.is_none()`.
- Keep `GppConsent`'s existing field layout (`version`, `section_ids: Vec<u16>`,
  `eu_tcf: Option<TcfConsent>`, `us_sale_opt_out: Option<bool>`) unchanged.

In `crates/trusted-server-core/src/openrtb.rs`:

- Change `RegsExt.gpp_sid` from `Option<Vec<u16>>` to `Option<Vec<i32>>` so
  `regs.ext.gpp_sid` mirrors `regs.gpp_sid` (including `[-1]`).

### Parsing and classifying `__gpp_sid`

`parse_gpp_sid_cookie(raw: &str) -> Option<Vec<i32>>`:

- Splits on `,`, trims each token, accepts `i32` in `-1..=65535`, skips invalid
  or out-of-range tokens with a debug log, and returns `None` if no valid
  entries remain.

Classification via `pub(crate) enum GppApplicability` and
`pub(crate) fn classify_applicable_sections(sections: Option<&[i32]>) -> GppApplicability`:

- **`NoneApplicable`**: every parsed entry is `-1` (for example `[-1]`).
- **`FallbackToHeader`**: parsed list is `None`, or every entry is `0` (for
  example `[0]`), or the list contains only contradictory sentinels with no
  positive IDs (for example `[-1, 0]`).
- **`Explicit(Vec<u16>)`**: contains one or more positive section IDs
  (`1..=65535`). If mixed with stray sentinels (for example `[-1, 7]` or
  `[0, 7]`), only the positive IDs are kept so a stray sentinel cannot suppress
  an explicit section or leak into `regs.gpp_sid`.

### Governing-section flow

```mermaid
flowchart TD
    A["RawConsentSignals\n(__gpp, __gpp_sid, euconsent-v2)"] --> B["parse_gpp_sid_cookie(__gpp_sid)\n-> applicable_sections: Option<Vec<i32>>"]
    B --> C{"classify_applicable_sections"}
    C -- "[-1]" --> D["NoneApplicable\n• eu_tcf = None\n• us_sale_opt_out = None\n• gpp_section_ids = Some([-1])\n• gdpr_applies = raw_tc_string.is_some()"]
    C -- "Positive IDs\n(1..=65535)" --> E["Explicit(ids)\n• decode eu_tcf iff 2 in ids\n• evaluate US sections in (7..=23 ∩ ids)\n• gpp_section_ids = Some(ids)\n• gdpr_applies = raw_tc || (2 in ids)"]
    C -- "Absent / [0] /\n[-1, 0]" --> F["FallbackToHeader\n• decode eu_tcf if 2 in header\n• evaluate header US sections (7..=23)\n• gpp_section_ids = header (or Some([0]) if [0] & undecoded, else None)\n• gdpr_applies = raw_tc || (2 in gpp_section_ids)"]
    D --> G["ConsentContext"]
    E --> G
    F --> G
    G --> H["OpenRTB build_regs\nregs.gpp_sid + regs.ext.gpp_sid = gpp_section_ids\nregs.gdpr from gdpr_applies + geo"]
```

### Resolution matrix

Note: `gdpr_applies` is always `raw_tc_string.is_some() || gpp_section_ids.contains(&2)`
(the table shows the `euconsent-v2` absent case unless noted).

| `__gpp` header   | `__gpp_sid`                      | `applicable_sections` | `gpp_section_ids` (`regs.gpp_sid`) | `gdpr_applies` (with `raw_tc` absent)           | `gpp.eu_tcf`          | `gpp.us_sale_opt_out`      |
| ---------------- | -------------------------------- | --------------------- | ---------------------------------- | ----------------------------------------------- | --------------------- | -------------------------- |
| `[2, 7]`         | `"7"`                            | `Some([7])`           | `Some([7])`                        | `false`                                         | `None`                | Section 7 only             |
| `[7, 9]`         | `"7"`                            | `Some([7])`           | `Some([7])`                        | `false`                                         | `None`                | Section 7 only (9 ignored) |
| `[2, 7]`         | `"2"`                            | `Some([2])`           | `Some([2])`                        | `true`                                          | Section 2             | `None`                     |
| `[2, 7]`         | `"-1"`                           | `Some([-1])`          | `Some([-1])`                       | `false`                                         | `None`                | `None` (geo decides)       |
| `[2, 7]`         | `"0"`                            | `Some([0])`           | `Some([2, 7])`                     | `true`                                          | Section 2             | Section 7                  |
| `[2, 7]`         | absent / invalid                 | `None`                | `Some([2, 7])`                     | `true`                                          | Section 2             | Section 7                  |
| `[7]` (no 2)     | `"2"`                            | `Some([2])`           | `Some([2])`                        | `true`                                          | `None` (fails closed) | `None`                     |
| invalid / absent | `"2,6"`                          | `Some([2, 6])`        | `Some([2, 6])`                     | `true`                                          | `None`                | `None`                     |
| invalid / absent | `"-1"`                           | `Some([-1])`          | `Some([-1])`                       | `false`                                         | `None`                | `None`                     |
| invalid / absent | `"0"`                            | `Some([0])`           | `Some([0])`                        | `false`                                         | `None`                | `None`                     |
| invalid / absent | `"-1,0"`                         | `Some([-1, 0])`       | `None`                             | `false`                                         | `None`                | `None`                     |
| Proxy mode       | `"7"` / `"-1"` / `"0"` / `"2,6"` | `Some(...)`           | `Some(...)`                        | `raw_tc_string.is_some() \|\| ids.contains(&2)` | `None`                | `None`                     |
| Proxy mode       | `"-1,7"` / `"-1,0"`              | `Some(...)`           | `Some([7])` / `None`               | `raw_tc_string.is_some() \|\| ids.contains(&2)` | `None`                | `None`                     |

Proxy mode never decodes `__gpp`, so it resolves `gpp_section_ids` with the
same `gpp::resolve_gpp_section_ids` helper as decode mode, with no header to
fall back to (stray sentinels in mixed lists are dropped; `[0]` is kept as
received; other sentinel-only lists resolve to `None`).

### Scoped GPP decoding

Add `pub(crate) fn decode_gpp_string_with_applicability(gpp_string: &str, applicability: &GppApplicability) -> Result<GppConsent, Report<ConsentDecodeError>>`
in `crates/trusted-server-core/src/consent/gpp.rs`:

- Always parses the GPP header so `GppConsent.section_ids` records the sections
  encoded in the string.
- Filters `eu_tcf` decoding and US section evaluation according to
  `applicability` (classified once in `mod.rs`, avoiding double classification).
- Retains `pub fn decode_gpp_string(gpp_string: &str)` as a thin wrapper calling
  `decode_gpp_string_with_applicability(gpp_string, &GppApplicability::FallbackToHeader)`.

In `crates/trusted-server-core/src/consent/mod.rs`:

- `build_context_from_signals` parses `applicable_sections` first, calls
  `classify_applicable_sections` once, decodes `__gpp` with
  `decode_gpp_string_with_applicability`, resolves `gpp_section_ids`, and
  computes `gdpr_applies` from `raw_tc_string` and `gpp_section_ids`.
- `effective_tcf` and `apply_tcf_conflict_resolution` stay unchanged: because
  decoding skips `eu_tcf` whenever section 2 is not applicable, no second guard
  is needed.
- Standalone `euconsent-v2` continues to decode into `ctx.tcf` and set
  `gdpr_applies = true` independently of `__gpp_sid`, without conflicting
  against an inapplicable GPP section 2.

### OpenRTB and cookie forwarding

- `integrations/prebid.rs`, `auction/openrtb.rs`, `integrations/aps.rs`, and
  `integrations/adserver_mock.rs` forward `ctx.gpp_section_ids` (`Option<Vec<i32>>`)
  as `regs.gpp_sid` and `regs.ext.gpp_sid`.
- The Prebid Server and Standard profiles (`integrations/prebid.rs` and the
  non-APS branch of `auction/openrtb.rs`) obtain `regs.gpp` and `regs.gpp_sid`
  from `consent::regs_gpp_fields`, which omits both when `regs.gdpr = 1`
  outside a US-state jurisdiction and `gpp_section_ids` excludes section 2
  (see the PBS-Go section below). APS forwards GPP verbatim.
- `ConsentCookieForwarding::body_consent` in `prebid.rs` stays unchanged for
  `applicable_sections` because its output only feeds `build_regs`, which reads
  `gpp_section_ids`.
- `prebid_cookie_value` and `valid_prebid_cookie_value` in `prebid.rs` retain
  their framing-only contract (no semantic validation of single-token values),
  while updating the `__gpp_sid` comma/whitespace decimal check to accept `"-1"`
  alongside ASCII decimal digits so values like `" -1 "` and `"-1, 7"` normalize
  and forward cleanly.

### Browser CMP mirrors (`trusted-server-js`)

- `integrations/osano/index.ts`: update `shouldWriteGppSid` so non-empty arrays
  of valid integer section IDs in `-1..=65535` (including `[-1]` and `[0]`) are
  written to `__gpp_sid`, while empty `[]` or `undefined` still clear
  `__gpp_sid`.
- `integrations/sourcepoint/index.ts`:
  - Validate `applicableSections` entries as integers in `-1..=65535` across
    both `gppData` and section-object shapes while preserving `[-1]` and `[0]`
    cookie mirroring.
  - Remove the `sectionIdsFromConsentStrings(section.consentStrings)` fallback.
    Because `__gpp_sid` is now authoritative, deriving `__gpp_sid` from the
    encoded consent strings would turn a missing `applicableSections` into an
    explicit header list (defeating US section scoping and feeding header IDs
    into `rc/identity`'s `_cst` hash instead of `[]`). When `applicableSections`
    is missing or empty, clear `__gpp_sid` and let the server fall back to the
    GPP header.
- Update `docs/guide/integrations/osano.md` and
  `docs/guide/integrations/sourcepoint.md` to document `__gpp_sid` mirroring
  (including `-1` and `0` sentinels, and Sourcepoint clearing `__gpp_sid` when
  `applicableSections` is absent).

## Tradeoffs and compatibility

### Departures from issue #1686

1. **US `regs.gdpr` (`Some(false)` vs omitted):** Issue #1686's "Done when"
   says a US `[2, 7]` + `__gpp_sid=7` request "sets no `regs.gdpr`". Existing
   `build_regs` on `main` emits `regs.gdpr = Some(false)` (`0`) for known
   non-GDPR jurisdictions (`UsState`, `NonRegulated`) and omits `regs.gdpr`
   (`None`) only for `Jurisdiction::Unknown`. This design keeps existing
   `build_regs` semantics (`gdpr = 0`, not `1`, in `UsState`) rather than
   changing how `build_regs` signals non-GDPR jurisdictions.
2. **`[0]` forwarding in `regs.gpp_sid`:** Issue #1686 says to forward the
   applicable list as `regs.gpp_sid`. When `__gpp_sid=0` and `__gpp` decodes a
   valid header (for example `[2, 7]`), `gpp_section_ids` (and thus
   `regs.gpp_sid`) falls back to the decoded header `[2, 7]` so downstream
   OpenRTB consumers receive valid section IDs, while `applicable_sections`
   retains `Some(vec![0])` for consumers that need the raw CMP list (such as
   SharedID `_cst` hashing on `rc/identity`). In proxy mode (or when `__gpp` is
   absent/undecodable), no decoded header exists, so `gpp_section_ids`
   preserves `Some(vec![0])` as received.

### Prebid Server (PBS-Go) `validateRegs` conflict on GDPR + non-TCF `gpp_sid`

PBS-Go treats `regs.gpp_sid` as authoritative for GDPR: `validateRegs` warns
`"regs.gdpr signal conflicts with GPP (regs.gpp_sid) and will be ignored"`, and
`gdpr.GetGDPR` enables GDPR only when a non-empty `regs.gpp_sid` contains `2`,
skipping per-vendor TCF enforcement otherwise.

- In decode mode, GDPR-jurisdiction requests **without** a standalone
  `euconsent-v2` cookie are already blocked pre-auction by
  `consent_allows_server_side_auction` (fail-closed on missing TCF Purpose 1),
  so they never reach Prebid Server.
- The conflict can occur when a request carries **both** `regs.gdpr = 1` (from
  a standalone `euconsent-v2` with Purpose 1 granted, or in proxy mode under
  GDPR geo) **and** a `regs.gpp_sid` without `2` (such as `[7]` or `[-1]`). This
  already occurs today on `main` when a GDPR user carries a US-only GPP header
  `[7]`, and becomes more common once `[-1]` and explicit `[7]` override a
  multi-section header.
- PBS-Go `gdpr.GetGDPR` returns "GDPR does not apply" whenever `regs.gpp_sid`
  is non-empty and lacks `2`, never reading `regs.gdpr`. Trusted Server's own
  pre-auction gate checks only Purpose 1 (and Purposes 1 + 4 for EIDs), so
  per-vendor TCF enforcement lives exclusively in PBS. The Osano mirror now
  writing `__gpp_sid=-1` (for example for EU visitors whose CMP serves TCF only
  via `__tcfapi`) makes this fail-open path reachable in practice.
- **Decision (Option B, scoped to non-US jurisdictions):** `build_regs` for
  the Prebid Server and Standard profiles omits **both** `regs.gpp` and
  `regs.gpp_sid` (top-level and `regs.ext`) when `regs.gdpr = 1`, the
  jurisdiction is not `UsState`, and `gpp_section_ids` is non-empty without
  `2` (for example `[7]`, `[-1]`, or `[0]`). `regs.gpp` is dropped too because
  PBS-Go `GetConsent` prefers a GPP-embedded TCF section over `user.consent`.
- **US-state exemption:** in decode mode a standalone `euconsent-v2` sets
  `gdpr_applies` even for US visitors whose CMP uses TCF in the US. For those
  requests the CMP-declared US section (for example `[7]`) is the governing
  signal, and PBS-Go correctly applies US rules; dropping GPP there would
  remove the US opt-out signal. `UsState` requests therefore keep GPP as-is.
- APS is not Prebid Server and keeps forwarding GPP verbatim.

### Trust boundary change for `__gpp_sid` and stale cookies

Previously, `__gpp_sid` was documented as a "transport hint" used only when
`__gpp` failed to decode. This change makes `__gpp_sid` authoritative for
choosing which sections in `__gpp` govern.

Consequence: a stale `__gpp_sid` cookie left behind by another writer governs
until refreshed or cleared (for example, Sourcepoint backs off when another CMP
owns `__gpp` and leaves any existing `__gpp_sid` untouched; a CMP migration that
replaces `__gpp` without clearing `__gpp_sid` will similarly retain the old
`__gpp_sid`). Both Osano and Sourcepoint mirrors clear `__gpp_sid` when they
own the marker cookie and their payload reports empty or missing
`applicableSections`. When an explicit `__gpp_sid` shares no section with the
decoded `__gpp` header, `resolve_gpp_section_ids` logs the mismatch at `info`
so stale cookies are diagnosable.

### Coexistence with open PRs #1714 and #1717

- PR #1714 modifies `consent/gpp.rs`, `consent/types.rs`, and `consent/mod.rs`,
  renaming `GppConsent.us_sale_opt_out` to `us_opt_out`.
- Keeping `GppConsent`'s `Option<bool>` US opt-out shape and scoping evaluation
  at decode time avoids touching `us_sale_opt_out_from_section`,
  `allows_ec_creation`, `has_explicit_ec_withdrawal`, `effective_tcf`, or
  #1717's `explicit_refusal`.
- Rebasing/merging with #1714 will still require renaming `us_sale_opt_out` →
  `us_opt_out` in `decode_gpp_string_with_applicability` (including the
  `NoneApplicable` branch), in `decode_us_sale_opt_out`'s loop header, and in
  any new tests asserting `us_sale_opt_out`.

### Backward compatibility

- Requests without `__gpp_sid` (or with `__gpp_sid=0`) behave identically to
  before, falling back to the GPP header.
- `decode_gpp_string(&str)` retains its existing signature and header-wide
  behavior for direct callers and benchmarks.

## Acceptance and verification

- A US request whose GPP header lists `[2, 7]` with `__gpp_sid=7` sets
  `gdpr_applies = false`, `gpp.eu_tcf = None`, `regs.gdpr = Some(false)`,
  `regs.gpp_sid = [7]`, and evaluates only US section 7 (ignoring other US
  sections such as section 9 when present in the header).
- `__gpp_sid=-1` disables GPP TCF and US evaluation so geolocation decides with
  no GPP signal, while forwarding `regs.gpp_sid = [-1]`.
- `__gpp_sid=0` and absent `__gpp_sid` fall back to the decoded GPP header.
- Prebid Server and Standard profiles omit `regs.gpp` and `regs.gpp_sid` when
  `regs.gdpr = 1` outside `UsState` and the governing sections exclude `2`;
  `UsState` requests and APS keep forwarding GPP.
- Osano and Sourcepoint JS mirrors write `__gpp_sid=-1` and `__gpp_sid=0` and
  clear `__gpp_sid` when `applicableSections` is absent or empty (Sourcepoint no
  longer synthesizes `__gpp_sid` from `consentStrings`).
- All target-matched Rust tests, clippy checks, OpenRTB parity tests, Vitest
  suites, formatting checks, and domain lint pass before PR handoff.
