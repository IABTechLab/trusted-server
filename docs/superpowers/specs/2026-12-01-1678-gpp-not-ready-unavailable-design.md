# Preserve mirrored GPP consent during transient CMP not-ready states

## Problem and scope

Issue #1678 and the follow-up review on PR #1535 (`bee443b26`) identify the same
defect in the Sourcepoint GPP consent bridge: `GppConsentCapture` invokes
`onUnavailable()` during transient CMP stub and loading phases, causing
`sourcepoint/index.ts` to delete Sourcepoint-owned consent cookies (`__gpp`,
`__gpp_sid`, `_ts_gpp_src`) and post `{"gppString":null,"applicableSections":[]}`
to `POST /_ts/consent`.

On returning page views, that transient null POST has two consequences:

1. **Opt-out loss:** Between stub installation and CMP readiness, requests to
   Trusted Server carry no `__gpp` cookie. If the CMP SDK script fails to load
   after the stub, that lasts for the whole session. Server-side and client-side
   auctions lose the user's prior opt-out.
2. **EID mirror expiration:** `/_ts/consent` treats a null GPP snapshot as a
   missing signal (not a withdrawal). Finalization fails the mirror consent
   check and expires `__Host-ts-eids-mirror` before Prebid's first auctions run.

Although #1678 noted `shared/gpp_capture.ts` from PR #1622, both halves of the
defect live in PR #1535 (`baseline/sourcepoint-20261110`):
`crates/trusted-server-js/lib/src/integrations/sourcepoint/gpp_capture.ts` and
`crates/trusted-server-js/lib/src/integrations/sourcepoint/index.ts`. PR #1622
only relocates `gpp_capture.ts` to `shared/gpp_capture.ts` (its Prebid consumer
passes a no-op `onUnavailable`).

This change is scoped to `GppConsentCapture` and its Vitest suite in PR #1535.
Server-side `/_ts/consent` handling, `ConsentSync`, `tcf_mirror.ts`, and
`sourcepoint/index.ts` runtime behavior stay unchanged.

## Design

### Decision: fix the protocol boundary in `GppConsentCapture`

Two options were compared:

1. **Fix `GppConsentCapture` (chosen):** Stop calling `onUnavailable()` for
   not-ready protocol states. Only call `onUnavailable()` when a ready or
   loaded CMP holds no valid GPP data, when a GPP command fails or throws, or
   when the API is removed.
2. **Add an `apiSnapshotSeen` guard in `sourcepoint/index.ts` (rejected):**
   Ignore `onUnavailable()` until at least one valid `onConsent()` snapshot has
   been seen on the current page.

Option 1 is strictly better for three reasons:

- **Initial ready-but-empty CMP state (#1678 Done When #3):** If a visitor
  arrives with an existing `_ts_gpp_src=sp` cookie and the CMP loads directly in
  `signalStatus: 'ready'` with an empty `gppString` or `applicableSections: []`,
  `apiSnapshotSeen` would still be `false` and would fail to clear the stale
  cookies or post `null`. Fixing `GppConsentCapture` clears and posts `null` as
  expected.
- **Mid-session `not ready` transitions (#1678 Expected):** Opening a CMP
  preferences dialog temporarily flips `signalStatus` to `'not ready'`. Under
  `apiSnapshotSeen`, that clears cookies (dropping an opt-out and expiring
  `__Host-ts-eids-mirror`). Under Option 1, the last confirmed decision stays in
  place until the CMP reports a ready snapshot. TCF/GDPR is handled separately
  by `tcf_mirror.ts`, which already ignores non-loaded and unsettled states
  without clearing `__Host-ts-tcf`.
- **Clean shared module contract:** `GppConsentCapture` owns GPP 1.0/1.1
  protocol interpretation and is shared with Prebid in PR #1622. Keeping
  transient-vs-unavailable semantics inside `GppConsentCapture` avoids leaking
  protocol state into callers and requires no new module state in
  `sourcepoint/index.ts`.

### State handling in `GppConsentCapture`

```mermaid
flowchart TD
    A["ping(api)"] --> B{"Callback or sync return?"}
    B -->|"Sync return: gppVersion 1.1"| C["Transient: subscribe if not pending\n(no onConsent, no onUnavailable)"]
    B -->|"Sync return: gppVersion 1.0"| D["Delegate to onPing(returned, true)"]
    B -->|"Callback: onPing(data, success)"| E{"Valid success + record + version 1.0/1.1?"}
    D --> E
    E -->|"No"| F["onUnavailable()"]
    E -->|"Yes"| G{"listenerId registered?"}
    G -->|"No"| H["Transient: subscribe if not pending\n(return without onUnavailable;\nsync subscribe failure still calls onUnavailable)"]
    G -->|"Yes"| I{"gppVersion"}
    I -->|"1.0"| J{"cmpStatus === 'loaded'?"}
    J -->|"No (stub / loading / error)"| K["Not ready: return\n(no onConsent, no onUnavailable)"]
    J -->|"Yes"| L["getGPPData() -> consume(legacy)\nor onUnavailable if non-record"]
    I -->|"1.1"| M{"signalStatus === 'ready'?"}
    M -->|"No (not ready)"| K
    M -->|"Yes"| N["consume(data):\nvalid -> onConsent()\nempty/malformed -> onUnavailable()"]
```

#### Transient sites removed from `onUnavailable()`

Four calls in `gpp_capture.ts` represent transient not-ready states and must
return without invoking `onUnavailable()`:

1. **Pending listener registration (`ping` -> `onPing`, `this.listenerId === undefined`):**
   Call `this.subscribe(api, data.gppVersion)` if `!this.registrationPending`,
   then return. If `subscribe()` fails synchronously (`success === false`,
   `data !== true`, invalid `listenerId`, or thrown error), `subscribe()`
   already calls `this.onUnavailable()`. Removing the trailing
   `if (this.listenerId === undefined) this.onUnavailable()` prevents queued or
   async registration from wiping cookies and stops synchronous registration
   failures from firing `onUnavailable()` twice. This site also covers the
   stub handoff: a stub answers `ping` by callback and queues
   `addEventListener`, then the real CMP replaces `window.__gpp`. `refresh()`
   keeps the pending registration and pings the new API, which lands here.
   At `bee443b26` that handoff calls `onUnavailable()` twice, once on the stub
   ping and once on the replacement ping.
2. **GPP 1.0 non-loaded CMP (`data.gppVersion === '1.0' && data.cmpStatus !== 'loaded'`):**
   Return without calling `onUnavailable()`. This includes
   `cmpStatus: 'error'`. An erroring CMP carries no decision newer than the
   mirror, the same reasoning that keeps the mirror when the SDK fails to load.
   GPP 1.1 gets the same result through item 3 whenever an erroring CMP
   reports `signalStatus: 'not ready'`. `tcf_mirror.ts` also ignores any
   `cmpStatus` other than `'loaded'`.
3. **GPP 1.1 unready signal (`data.gppVersion === '1.1' && data.signalStatus !== 'ready'`):**
   Do not call `onUnavailable()`.
4. **Synchronous GPP 1.1 `ping` return (`!callbackCalled && returned.gppVersion === '1.1'`):**
   Still never grant consent from a synchronous 1.1 return, and still subscribe
   when `!this.registrationPending`, but do not call `onUnavailable()`.

#### Accepted consequence

A CMP that stays in stub, loading, error, or `not ready` for the whole page,
or that answers 1.1 `ping` only through its return value, leaves the last
mirrored decision in place. At `bee443b26` those states cleared the mirror.
The base branch reads only `localStorage` and keeps the mirror through the same
states. The next ready snapshot or real opt-out replaces it.

#### Definitive sites that continue calling `onUnavailable()`

All eight definitive unavailable or error paths remain unchanged:

- Previously observed `window.__gpp` removed or replaced with a non-function
  (`refresh`).
- `addEventListener` callback reports failure or non-record event (`subscribe`).
- `listenerRegistered` rejects registration (`data !== true` or non-integer
  `listenerId`) (`subscribe`).
- `addEventListener` throws synchronously (`subscribe`).
- `ping` callback reports `!success`, non-record data, or unsupported
  `gppVersion` (`ping`).
- Loaded GPP 1.0 `getGPPData` returns a non-record (`ping`).
- `ping` or `getGPPData` throws synchronously (`ping`).
- Ready CMP returns empty or malformed `gppString` or `applicableSections`
  (`consume`).

### Interaction with `sourcepoint/index.ts`

No code changes are required in `sourcepoint/index.ts`:

- `mirrorSourcepointConsent()` still skips `localStorage` whenever
  `gppCapture?.hasApi()` is true, so stale `localStorage` grants are never read
  while a `__gpp` stub or unready CMP is installed.
- `ConsentSync` deduplicates identical request bodies. When `localStorage`
  mirrors an opt-out before the stub installs and the ready CMP later reports
  the same `gppString` and `applicableSections`, the page sends one
  `POST /_ts/consent` request. Different section lists produce a second POST.
- During not-ready states `mirrorSourcepointConsent()` returns `false` because
  neither callback runs. Initialization skips `scheduleInitialRetry()` whenever
  `hasApi()` is true, and the `focus` and `visibilitychange` handlers ignore
  the return value, so the `false` triggers no fallback.
- With no API and no Sourcepoint `localStorage` record, the `localStorage`
  path still clears marked cookies and posts `null`. The base branch has the
  same behavior, and it is out of scope here.
- Genuine `onUnavailable()` events (ready CMP with empty GPP data, removed API,
  or subscription/ping error) still call `clearSourcepointCookies()`, deleting
  Sourcepoint-owned cookies and posting `{"gppString":null,"applicableSections":[]}`.

## Acceptance and preservation

| Scenario                                                                                                                                                                       | Expected result                                                                                                                | Evidence                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Returning user opt-out in `localStorage` -> inline `__gpp` stub (`cmpStatus: 'stub'`, `signalStatus: 'not ready'`, sync `addEventListener` ack) -> ready CMP with same opt-out | `__gpp`, `__gpp_sid`, `_ts_gpp_src` hold the opt-out at every step; exactly one POST (no `null` snapshot)                      | New cookie-bridge Vitest matching `@prk-Jr`'s probe                                                                                                                                           |
| Pre-existing `_ts_gpp_src=sp` cookies + `ping` callback before `addEventListener` registers -> CMP becomes ready                                                               | Cookies remain intact during registration; no `null` POST; ready consent posted once                                           | New unit + cookie-bridge Vitest (#1678 Done When #1, #2)                                                                                                                                      |
| Pre-existing `_ts_gpp_src=sp` cookies + synchronous GPP 1.1 `ping` return stub -> replaced by ready CMP                                                                        | No grant from sync stub; cookies remain intact; no `null` POST; ready consent posted once                                      | Updated unit + new cookie-bridge Vitest (#1678 Done When #1, #2)                                                                                                                              |
| Stub answers `ping` by callback and queues `addEventListener` -> real CMP replaces `window.__gpp` and drains the queue                                                         | No `onUnavailable` at either ping; one listener; `onConsent` once                                                              | New unit Vitest (#1678 Done When #2)                                                                                                                                                          |
| GPP 1.0 `cmpStatus` of `'stub'`, `'loading'`, or `'error'` -> transitions to `'loaded'`                                                                                        | No `onConsent` or `onUnavailable` while not loaded; `getGPPData` consumed once loaded                                          | New unit Vitest                                                                                                                                                                               |
| Ready CMP transitions to `signalStatus: 'not ready'` + `focus` with stale `localStorage`                                                                                       | Last mirrored decision stays in cookies; no `null` POST; no fallback to stale `localStorage`                                   | Updated unit + cookie-bridge Vitest                                                                                                                                                           |
| Pre-existing `_ts_gpp_src=sp` cookies + ready CMP with empty `gppString` / `applicableSections: []` (initial load or mid-session)                                              | Sourcepoint cookies cleared; `{"gppString":null,"applicableSections":[]}` posted; `focus` does not fall back to `localStorage` | Updated + new cookie-bridge Vitest (#1678 Done When #3)                                                                                                                                       |
| Real opt-out update in same tab                                                                                                                                                | Cookies updated and opt-out POST sent immediately; server withdraws EC                                                         | Existing `writes actual restrictive updates immediately in the same tab` + existing Rust `real_opt_out_snapshot_tombstones_the_existing_row_despite_later_grant_cookies` (#1678 Done When #3) |
| Another writer's `__gpp` cookie (no `_ts_gpp_src=sp`) when ready CMP reports empty GPP data                                                                                    | External cookies untouched; no POST                                                                                            | Updated `preserves another writer’s cookies on ready and unavailable events`                                                                                                                  |
| Subscription rejection (`success: false` or `data: false`)                                                                                                                     | `onConsent` not called; `onUnavailable` called                                                                                 | Existing unit Vitest cases                                                                                                                                                                    |

### Test design rules

- Cookie-bridge tests assert cookies at the not-ready step, before the ready
  CMP appears. The ready snapshot rewrites the same cookies, so a final-state
  check passes with or without the fix.
- Cookie-bridge tests assert the exact list of POST bodies, not only the
  absence of `null`.
- Every test of a not-ready path fails against `gpp_capture.ts` at
  `bee443b26`. Ready-empty clearing and the unready no-fallback case pass on
  both sides. They guard Done When #3 and the `localStorage` skip, and do not
  count as evidence for the fix.

### Out-of-branch verification note

Issue #1678's final checkbox (confirming `__Host-ts-eids-mirror` survives to
Prebid's first `requestBids` with the ID5 UID in `ortb2.user.ext.eids`) depends
on Prebid `identity` mode and EID mirror merging on `rc/identity` (PR #1622).
That browser check runs once PR #1535 is merged forward into `rc/identity`.

On `rc/identity` the files have moved. The source is
`crates/trusted-server-js/lib/src/shared/gpp_capture.ts`. Git detects the
rename, so the source fix should carry over. The unit tests live in
`crates/trusted-server-js/lib/test/shared/gpp_capture.test.ts` and the cookie
bridge tests in
`crates/trusted-server-js/lib/test/integrations/sourcepoint/gpp_cookie_bridge.test.ts`.
The merge must move the new and changed tests into those files. The Prebid
consumer in `integrations/prebid/ec_route.ts` passes a no-op `onUnavailable`,
so its behavior does not change.
