# Omit browser EIDs from `/auction` after a GPP US opt-out (#1788)

## Problem and scope

Issue #1788 reports that Chrome sent a Prebid User ID EID in the body of a
same-origin `POST /auction` after the user saved a US National GPP opt-out for
sale, sharing and targeted advertising. The request also carried the opted-out
GPP signal and no EC cookie.

The evidence shows browser-to-server transmission only. The `/auction` handler
uses body EIDs only when the request has an eligible existing EC
(`crates/trusted-server-core/src/auction/endpoints.rs`, the `ec_id.is_some()`
gate before `resolve_client_auction_eids`). Nothing here shows that EIDs reached
a bidder, and this change makes no such claim.

The shipped build `9553e828d` and the PR base `a3a48f909` have the same browser code;
`git diff 9553e828d a3a48f909 -- crates/trusted-server-js/` is empty.

This change covers the Trusted Server Prebid adapter in the browser: what it
puts in the `/auction` body, and the `ts-eids` cookie it writes. It does not
change client-side bidders, Prebid activity controls, or server code.

## Root cause

`buildRequests` in `crates/trusted-server-js/lib/src/integrations/prebid/index.ts`
decides whether to collect EIDs with `prebidIdsOptedOut()`, which only checks
Prebid's `_pbjs_id_optout` marker. `syncPrebidEidsCookie` makes the same check
before writing `ts-eids`. Neither looks at GPP.

Prebid does not cover the gap either:

- TSJS turns on Prebid's `consentManagement.gdpr` for managed IDs, but never
  `consentManagement.gpp`.
- The external bundle imports `consentManagementGpp` and `tcfControl`, but no
  `gppControl_*` module. Without one, a GPP opt-out never denies the
  `enrichEids` activity, so `pbjs.getUserIdsAsEids()` still returns IDs.

TCF works because `tcfControl` denies `enrichEids`, and Prebid's User ID getter
skips modules that the activity denies.

The server falls back to the `ts-eids` cookie when the body has no `eids`
(`resolve_client_auction_eids`). That cookie has `Path=/`, so the browser sends
it with every same-origin request. Dropping the body field alone does not stop
the identifiers from reaching Trusted Server.

## Policy owner

The server owns the GPP US decision. `decode_us_opt_out` in
`crates/trusted-server-core/src/consent/gpp.rs` treats a governing US section
(IDs 7 to 23, limited to applicable sections when supplied) as a refusal when it
has:

- a sale, sharing or targeted-advertising opt-out (`OptOut::OptedOut`),
- a known-child consent field set to `NoConsent`, or
- an asserted GPC subsection.

A refusal in any governing section wins, even if another US section fails to
decode.

The browser cannot decode GPP strings. It can read the CMP's own decoded
sections, `parsedSections`, from the GPP CMP API. The browser rule mirrors the
server rule on that data. It only decides whether the browser withholds
identifiers it would otherwise send. The server still makes every downstream
decision.

## Alternatives considered

- **Prebid's `bidderRequest.gppConsent`.** Rejected. Prebid fills it only when
  the publisher configures `consentManagement.gpp`, which TSJS does not.
- **Bundle `gppControl_usnat` and `gppControl_usstates`.** Rejected for this
  issue. Both modules also activate only with `consentManagement.gpp`. They
  change user syncs, first-party data and precise geo for every client-side
  bidder, and Prebid's MSPA rules deny more cases than the server does, such as
  missing notices. That is a separate decision about client-side bidders.
- **Ask the server through the EC route.** Rejected. The EC route is optional
  config and answers asynchronously with mirror EIDs, not a consent decision.

## Design

### Flow

```mermaid
flowchart TB
  CMP["Publisher GPP CMP (__gpp)"] --> Cap["One GppConsentCapture per page<br/>keeps parsedSections"]
  Cap --> Reader["GPP reader in the Prebid integration<br/>latest ready reading"]
  Reader --> ECR["EC route client<br/>reports gppString and sections as today"]
  Reader --> Rule["usGppRefusal(latest reading)"]
  Rule -->|refusal arrives| Clear["clear ts-eids cookie"]
  BR["buildRequests"] --> Gate{"_pbjs_id_optout or GPP refusal?"}
  Sync["syncPrebidEidsCookie"] --> Gate
  Rule --> Gate
  Gate -->|yes| Without["POST /auction without eids<br/>ts-eids cleared, not rewritten"]
  Gate -->|no| With["POST /auction with eids, as today"]
```

### GPP capture keeps `parsedSections`

`GppConsent` in `crates/trusted-server-js/lib/src/shared/gpp_capture.ts` gains
an optional `parsedSections?: Record<string, unknown>`. `consume()` copies it
when the CMP data holds a plain object, on both the 1.1 ping path and the 1.0
`getGPPData` path. When the CMP sends none, the field is absent.

Existing consumers keep their behavior:

- `consent_queue.ts` builds the EC route body from `gppString` and
  `applicableSections` only, so request bodies and deduplication do not change.
- Sourcepoint's `writeMirroredConsent` reads `gppString` and
  `applicableSections` only.

### One capture shared by the EC route and the auction check

A new module, `crates/trusted-server-js/lib/src/integrations/prebid/gpp_reader.ts`,
owns the page's single `GppConsentCapture` for the Prebid integration.
`createGppReader(target)` returns an unstarted reader with:

- `onConsent(listener)`, which delivers new ready readings inside the CMP
  callback. Listeners registered before `start` see every startup reading.
  The reader does not replay CMP-owned data because it can change after
  the callback returns,
- `start()`, which starts the capture once,
- `discover(retryInactive?)`, passed through to the capture.

`installPrebidNpm` creates the reader and registers the refusal listener
first. `installEcRouteClient` subscribes and then calls `start()` at the point
where it used to start its own capture, before its TCF refresh, so EC route
reports keep the original order and see every startup reading. `installPrebidNpm`
then calls `start()` again, which starts the reader on pages without an EC
route.

Two small guards in `GppConsentCapture` keep the shared capture from changing
what other consumers see. A `__gpp` accessor that throws on read is treated
as no change in `start`, `discover` and `refresh`, including from the capture's
own lifecycle handlers. An inherited accessor that cannot be read is left in
place. A `parsedSections` value that throws on read or on validation
is treated as absent, so the string is still reported. A reading superseded
while its `parsedSections` is read is dropped, and `start` reads an existing
accessor only when it will wrap it.

`installPrebidNpm` creates the reader once in both auction and identity modes.
`installEcRouteClient` takes the reader instead of creating its own capture.
Its TCF handling, queueing and lifecycle triggers stay the same.

Sharing matters because `GppConsentCapture.start()` installs a getter and setter
on `window.__gpp` only when the property is absent or a plain value. A second
capture on the same page would skip that step and find a late CMP only through
`load` and `DOMContentLoaded`. With one capture, the EC route report and the
auction check read the same choice.

On pages without an EC route, this adds one GPP listener that does not exist
today.

### The refusal rule

`crates/trusted-server-js/lib/src/integrations/prebid/gpp_opt_out.ts` exports a
pure `usGppRefusal(reading: GppConsent | undefined): boolean`.

Governing US sections:

| `applicableSections`      | Sections checked                                        |
| ------------------------- | ------------------------------------------------------- |
| Contains positive IDs     | Positive IDs in 7 to 23. Sentinels mixed in are ignored |
| `[-1]` only               | None                                                    |
| Empty, `[0]` or `[-1, 0]` | Every US key present in `parsedSections`                |

This follows the server's `classify_applicable_sections`, including its header
fallback.

Section IDs map to the GPP API prefixes used as `parsedSections` keys: 7 `usnat`,
8 `usca`, 9 `usva`, 10 `usco`, 11 `usut`, 12 `usct`, 13 `usfl`, 14 `usmt`,
15 `usor`, 16 `ustx`, 17 `usde`, 18 `usia`, 19 `usne`, 20 `usnh`, 21 `usnj`,
22 `ustn`, 23 `usmn`.

A section's value may be an object or an array of subsections, such as a core
subsection followed by a GPC subsection. The rule checks each subsection rather
than merging them as Prebid's `flatSection` does, so a later subsection cannot
hide a refusal in an earlier one. A section is a refusal when any subsection
has one of these:

- `SaleOptOut`, `SharingOptOut` or `TargetedAdvertisingOptOut` is `1`
  (opted out),
- `KnownChildSensitiveDataConsents` is `1`, or is an array with any entry `1`
  (no consent). Tennessee's specification spells its field
  `KnownChildSensitiveDataConsent`, so the rule accepts both spellings,
- `Gpc` is `true` or `1`.

These match the server's per-section fields. For every section the server
checks all known-child entries, so "any entry is `1`" is the same rule. Sections
without a GPC subsection never set `Gpc`.

`usGppRefusal` returns `true` when any governing section is a refusal, even if
another governing section is missing or malformed. An unreadable field or
array entry does not hide a readable refusal in the same section.

### Behavior

| State                                                                                               | `/auction` body         | `ts-eids` cookie                                                  |
| --------------------------------------------------------------------------------------------------- | ----------------------- | ----------------------------------------------------------------- |
| Governing US section shows a refusal                                                                | Request sent, no `eids` | Cleared when the reading arrives and at each build; not rewritten |
| Governing US sections show no refusal                                                               | `eids` as today         | As today                                                          |
| `[-1]`, or only non-US sections apply                                                               | `eids` as today         | As today                                                          |
| No `__gpp` API has appeared on the page                                                             | `eids` as today         | As today                                                          |
| Unresolved: CMP present with no ready reading, or a governing US section without usable parsed data | `eids` as today         | As today                                                          |

The auction still runs in every state. `injectedAuctionEnabled()` still decides
whether `/auction` is called.

The latest ready reading at `buildRequests` time decides each auction. When the
user changes their choice on the page, the CMP event makes the capture read
again. The next auction uses the new reading. An auction already in flight is
not recalled.

`GppConsentCapture` already keeps the last reading through not-ready states such
as an open preferences dialog (#1678). The reader sends no update when the
capture reports the CMP unavailable, so consumers retain their decisions. A
refusal stays in force until the CMP reports a new ready reading.

### Shared predicate

`index.ts` replaces the two `prebidIdsOptedOut()` call sites with one
predicate, `prebidIdsWithheld() = prebidIdsOptedOut() || gppRefused`:

- `buildRequests` uses it to skip `collectAuctionEids()` and clear `ts-eids`.
- `syncPrebidEidsCookie` uses it in both modes, so the post-auction
  `bidsBackHandler` and identity-mode native capture do not rewrite the cookie.

`gppRefused` is `usGppRefusal(reading)`, computed by the reader's first
listener inside the CMP callback. Deciding then matters because the reading
holds the CMP's own `parsedSections` object, and a CMP may keep editing it
while it reports not ready. The same listener clears `ts-eids` when the
decision is a refusal, rather than waiting for the next auction.

The predicate reads only stored state. It does not rediscover consent APIs:
rediscovery from inside an auction or identity tick would report to the EC
route outside its own TCF-then-GPP lifecycle order.

### Unchanged

- `_pbjs_id_optout` and `_pubcid_optout` handling.
- TCF enforcement through `tcfControl`.
- EC route request bodies, queueing and mirror handling.
- Identity-mode merging of the EID mirror into client Prebid `ortb2`.
- Server code.

## Open question for identity and consent owners

What should the browser do with EIDs while consent is unresolved? That means a
GPP CMP is present but has no ready reading, or an applicable US section has no
usable parsed data. This change keeps today's behavior: send them and let the
server decide.

Withholding instead would close the window at page load before a stored opt-out
is read. It would also drop EIDs from early auctions for users who have not
opted out. Choosing to withhold would mean the reader also reports unresolved
states and `prebidIdsWithheld` treats them like a refusal. The unresolved tests
in the plan already isolate that case, so only their expectations would flip.

A narrower option is to keep a previous refusal when the CMP reports the same
encoded string and governing sections but no usable parsed data. GPP CMP API
Specification § `PingReturn` says the parsed sections "should be consistent
with the GPP string, not placeholder values"; it supplies applicability
separately. This PR leaves that policy decision open as well. A new ready
reading without a detectable refusal follows the unresolved behavior above.

## Out of scope

- Client-side bidders: bundling `gppControl_*`, and the identity-mode mirror
  merge.
- `readConfiguredOrtb2Eids()` returns publisher `ortb2.user.ext.eids` without
  any activity check, so TCF denials do not filter those EIDs in the browser.
  Nobody has confirmed that this matters in practice. The server's
  `gate_eids_by_consent` still applies TCF before bidders.
- Browser `navigator.globalPrivacyControl` and the `Sec-GPC` header. The server
  handles GPC through its EC eligibility gate.
- `GppConsentCapture` carries a pending listener registration over to a
  replacement API. If the old API never acknowledges or forwards it, the
  replacement's ready readings are ignored. This predates the change and also
  affects the EC route and Sourcepoint. Such a page stays unresolved for the
  replacement and keeps the previous reading.
- A CMP replacement behind another script's `window.__gpp` accessor. When
  another capture, such as Sourcepoint's, installed the accessor first and the
  CMP replaces its API without a load event and without carrying over existing
  listeners, the reader keeps the previous reading until its next discovery: a
  resource `load` or `DOMContentLoaded` event, and with an EC route also
  visibility changes and the identity-mode tick. Rounds 1 to 3 tried
  rediscovering inside the predicate. Round 4 showed that it reorders EC route
  reports, so this change does not do it.

- Hostile consent accessors. The guards above cover a CMP API or decoded data
  that throws on read. Accessors built to defeat the browser rule, for example
  getters that return different APIs on successive reads or that re-enter the
  CMP to reorder readings, are not part of the threat model. The browser rule
  only withholds identifiers it would otherwise send, and the server makes
  every downstream decision from the request's own consent signals.

## Verification

The main proof runs the production artifacts in
`crates/trusted-server-js/lib/test/prebid-artifact-integration.test.mjs`. A real
Prebid 10.26 bundle with a User ID EID and a synthetic GPP 1.1 CMP sends a
`POST /auction` whose captured body has ad units and no `eids` after a US
refusal, and leaves no `ts-eids` cookie. The same setup without a refusal sends
the EID.

Unit tests cover the rule, the capture, the reader, the shared predicate,
same-page changes and the unchanged states. The implementation plan lists them.

All identifiers and GPP data in tests are local and synthetic. Tests use no
publisher names.

## Review log

- Round 1 (Pi, `openai-codex/gpt-6.2-sol`): reviewed the spec, guide and
  implementation against the server rule and the CMP API. Found that a CMP
  replaced behind another capture's `window.__gpp` accessor was not read before
  the body and cookie decision, that Tennessee spells its known-child field
  `KnownChildSensitiveDataConsent`, and that the guide overstated restoration.
  `prebidIdsWithheld` now rediscovers the API first, the rule accepts both
  spellings, and the guide was corrected. Regression tests cover each.
- Round 2 (Pi, `openai-codex/gpt-6.2-sol`): found that a throwing third-party
  `__gpp` getter could abort `buildRequests` through the new rediscovery. The
  predicate now keeps the last reading. Timing claims in the guide and the
  no-API row now match the code. The round also reported that a pending
  registration carried to a replacement API can hide its readings. That
  behavior predates this change and is listed under Out of scope.
- Round 3 (Pi, `openai-codex/gpt-6.2-sol`): found three defects in the new
  code. Rediscovering GPP inside the predicate could post a new GPP reading
  with a stale TCF reading, so rediscovery now goes through the EC route
  client when one exists. A throwing `__gpp` getter at startup stopped the
  shim from installing, so the reader now guards start and discovery. The
  refusal was recomputed from a CMP-owned object, so it is now decided when the
  ready reading arrives. The guide's wording on missing parsed data was
  corrected. Each defect has a regression test that fails without its fix.
- Round 4 (Pi, `openai-codex/gpt-6.2-sol`): found that rediscovery inside the
  predicate could still post consent snapshots that mixed a replaced API's
  reading with a current one, and that a throwing `__tcfapi` getter skipped the
  GPP check. Both came from the round 1 rediscovery. The predicate now reads
  stored state only, and the replacement case it targeted is listed under Out
  of scope. The round also found that the refusal listener ran after a CMP's
  synchronous first reading. The reader now registers it before the capture
  starts. It reported, as non-blocking, that the capture's own lifecycle
  handlers can raise page errors when the `__gpp` getter throws. That matches
  existing capture behavior on pages with an EC route or Sourcepoint.
- Round 5 (Pi, `openai-codex/gpt-6.2-sol`): compared EC route reporting with
  `HEAD`. Starting the shared capture before the EC route subscribed collapsed
  two synchronous startup readings into one report, and a `parsedSections`
  getter that threw dropped the whole report. The reader is now created
  unstarted, and the EC route starts it where it used to start its own
  capture. The capture treats unreadable parsed data as absent. The capture
  also treats an unreadable `__gpp` accessor as no change, which removes the
  lifecycle page errors noted in round 4. The guide and the fallback row were
  clarified. Each fix has a regression test that fails without it.
- Round 6 (Pi, `openai-codex/gpt-6.2-sol`): found two more unguarded reads in
  the capture. An inherited `__gpp` getter that throws was read before the
  guarded refresh, and `parsedSections` validation ran outside the `try`. The
  capture now leaves an unreadable inherited accessor alone and validates
  inside the `try`. Normal EC route reporting matched `HEAD` in the reviewer's
  direct comparison. The edge-cookie diagram and the plan were updated.
- Round 7 (Pi, `openai-codex/gpt-6.2-sol`): found that a `parsedSections`
  getter re-entering the CMP could report an older reading after a newer
  one, that an unreadable core subsection hid a readable GPC subsection, that
  `start` read an existing accessor twice, and that the guide omitted the
  back-forward cache restore. The capture now drops superseded readings and
  reads an unwrapped accessor once, the rule checks subsections separately,
  and the guide and diagram were updated. Hostile accessors are now listed
  under Out of scope, so later rounds focus on realistic CMP behavior.
- Round 8 (Pi, `openai-codex/gpt-6.2-sol`): no blocking findings. A direct
  JSDOM comparison with `HEAD` matched all EC route POST bodies and CMP calls
  across startup, visibility changes, back-forward cache restore, a failed
  report retry and `DOMContentLoaded`. Two later forwarding diagrams still
  showed EIDs as unconditional; they now note the GPP refusal.
