# Configurable Prebid consent hash format

## Upstream format evidence

Tagged-source reproduction found an additional difference that invalidates
the original two-format proposal. Prebid.js 10.26 contributes the literal `0`
for disabled COPPA; both 11.40 and 11.41 instead contribute the cyrb53 hash
of JSON `false`. The issue's modern vectors isolate the TCF field change
while retaining legacy COPPA, so they do not equal a stock 11.41 hash.

For the existing TCF fixture, with no other consent signals:

| Calculation                                    | Companion cookie |
| ---------------------------------------------- | ---------------- |
| Actual 10.26                                   | `FpjVEA==`       |
| Actual 11.40                                   | `vatWaA==`       |
| Actual 11.41, no AC                            | `rW19lA==`       |
| Actual 11.41, AC reference                     | `efIszA==`       |
| New TCF fields with legacy COPPA, no AC        | `IuPFqQ==`       |
| New TCF fields with legacy COPPA, AC reference | `2Bt6SA==`       |

The design uses three explicitly selected formats: `legacy`,
`with-coppa` (updated COPPA, two TCF fields), and `with-addtl-consent`
(updated COPPA, three TCF fields). Preserve legacy as the default. Tagged
11.13.0 retains legacy COPPA, and 11.14.0 introduces the new hash.
Use `legacy` for 10.26 through 11.13, `with-coppa` for 11.14 through
11.40, and `with-addtl-consent` for 11.41 onward without enabled GCM. Publisher
`coppa = true` requires a separate input and remains a documented mismatch.

## Problem and scope

SharedID write-back hashes TCF data using the two-field Prebid.js 10.26
format. Prebid.js 11.41 adds `addtlConsent`, including a JSON null when the
CMP reports none. The resulting mismatch makes Prebid rewrite the companion
cookie after each server navigation. This change addresses #1736 and stacks
on #1722, preserving #1735's raw GPP applicable-section hashing.

## Configuration and behavior

Add `consent_hash_format` to `[integrations.prebid]`, represented by a typed
enum with `legacy`, `with-coppa`, and `with-addtl-consent` values.
Omission selects `legacy`; unknown values fail typed configuration parsing. The default preserves the
existing vectors and matches the repository's locked Prebid.js 10.26.0.
The package range `^10.26.0` excludes 11.x. A format enum avoids parsing
versions and pretending to support every optional module in a release.

Resolve the format once when building the identity application and carry it
into request-local SharedID write-back. Invalid configuration must fail
startup rather than silently select legacy. Existing public request
constructors retain legacy behavior unless the application selects a format.
No adapter-specific policy or EdgeZero changes are needed: Fastly, Axum,
Cloudflare and Spin use the shared application.

Legacy and `with-coppa` hash `[gdprApplies, consentString]`. The newest
format hashes `[gdprApplies, consentString, addtlConsent]`, using null for
unavailable AC. An absent TCF handler remains null. Legacy contributes
literal `0` for COPPA; both newer formats contribute the hash of JSON
`false`. US Privacy, GPP, handler order, cyrb53 and final encoding remain
unchanged. GPP uses the CMP's original applicable sections, including sentinels, with the existing header fallback.
Consent enforcement, identity eligibility and record writes do not change.

## Deliberate limits

AC request transport is deferred. No current request source fills
`ConsentContext::raw_ac_string`. Adding AC only to the EC POST would lose it
on the next navigation. Complete support needs a durable source bound to its
TC string, explicit clearing, size validation and AC-only change detection;
it would also activate existing downstream AC forwarding. Pages whose CMP
reports a nonempty AC string remain a documented mismatch.

GCM is deferred. Prebid.js 11.54 includes its additional handler only when
the publisher enables GCM. That case remains a documented mismatch; pages
without the enabled handler retain the selected TCF format.

The format describes the page's effective Prebid configuration. Operators
must select it when deploying a different external bundle. Existing configs
need no migration; rollback restores legacy behavior. Deployments needing
nonempty AC or enabled GCM parity are outside this change's guarantee.

## Verification

Reproduce vectors using the exact tagged Prebid cyrb53 implementation and
field lists in an isolated script: legacy `FpjVEA==`, modern without AC
`rW19lA==`, intermediate `vatWaA==`, and AC reference `efIszA==`. Also
reproduce the issue's isolated TCF vectors `IuPFqQ==` and `2Bt6SA==` to
explain their difference. The AC reference does not certify request
transport. Preserve existing vectors and test combined TCF/GPP sentinels
under all formats, omitted/invalid config, and application wiring.

Run targeted native core tests, core clippy, affected Axum tests/clippy and
format checks. Run the application with isolated fictional configuration and
a local origin and the supported protected Geo fixture, compare `_cst`
with tagged Prebid, then replay cookies on a
second navigation to prove no rewrite. No browser is necessary. Perform a
local independent self-review against #1722 and the issue's acceptance
criteria. Targeted checks cover this change; the full CI suite is separate.

Document the setting and limitations in the example configuration, Prebid
guide and SharedID guide. Keep #1722's existing unresolved US-geolocation
review concern outside this fix.

## Review log

- Round 1: no blocking flaws found in application wiring, failure handling,
  or the planned tests. Required an application-startup rejection assertion
  and preservation of disabled-integration semantics. Subsequent upstream
  vector reproduction uncovered the COPPA difference above; the format
  proposal was revised to three formats with explicit approval.

- Round 2: independently confirmed the 11.14 COPPA transition, all three
  formats, tagged hash encoding, GPP inputs and shared application wiring.
  No blocking findings. Explicitly cover no-TCF modern hashes, disabled
  integration semantics and startup rejection in implementation tests.
