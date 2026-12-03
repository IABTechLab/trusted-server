# Issue 1678 GPP not-ready unavailable fix implementation plan

**Goal:** Stop `GppConsentCapture` from firing `onUnavailable()` on CMP stub,
loading, error, registration-pending, and not-ready states so Sourcepoint keeps
mirrored GPP cookies and sends no spurious `null` snapshot to `/_ts/consent`.

**Spec:** `docs/superpowers/specs/2026-12-01-1678-gpp-not-ready-unavailable-design.md`

**Architecture:** Keep the fix at the GPP protocol boundary in
`crates/trusted-server-js/lib/src/integrations/sourcepoint/gpp_capture.ts`.
Leave `crates/trusted-server-js/lib/src/integrations/sourcepoint/index.ts`
unchanged. Update and expand
`crates/trusted-server-js/lib/test/integrations/sourcepoint/gpp_capture.test.ts`
to cover both PR #1535's blocking review and issue #1678's Vitest criteria.

**Tech stack:** TypeScript, Vitest, jsdom, ESLint, Prettier, esbuild.

## Test rules

- Cookie-bridge tests assert `__gpp`, `__gpp_sid`, and `_ts_gpp_src` at the
  not-ready step, before the ready CMP appears. The ready snapshot rewrites
  the same cookies, so a final-state check alone passes with the bug.
- Cookie-bridge tests assert the exact list of POST bodies with `toEqual`.
- Where a test expects one POST across a `localStorage` mirror and a ready CMP,
  both use the same `gppString` and `applicableSections`. `ConsentSync`
  deduplicates whole request bodies.
- Use synthetic GPP strings such as `synthetic-gpp-opt-out` and no real hosts.

## Tasks

- [x] Update existing tests in
      `crates/trusted-server-js/lib/test/integrations/sourcepoint/gpp_capture.test.ts`
      that assert `onUnavailable` on not-ready states:
  - `waits for real readiness rather than accepting an unready snapshot`:
    assert `expect(onUnavailable).not.toHaveBeenCalled()` while
    `signalStatus === 'not ready'` and after the ready transition.
  - `reports unavailable state instead of keeping an earlier permissive snapshot`:
    trigger unavailable with `vendor.change(ready('', []))` instead of
    `signalStatus: 'not ready'`. Add a sibling test where a ready CMP changes
    to `signalStatus: 'not ready'` and neither `onConsent` nor `onUnavailable`
    fires after `mockClear()`.
  - `handles the synchronous acknowledgment in the published 1.1 stub without granting from it`:
    assert `expect(onUnavailable).not.toHaveBeenCalled()` during the
    synchronous 1.1 stub phase and after the swap. Keep the non-grant and
    post-swap capture assertions.
  - `does not fall back to a stale grant while the GPP API is not ready`:
    after the ready allow snapshot, change to `signalStatus: 'not ready'` and
    dispatch `focus`. Assert `__gpp` is still `synthetic-gpp-allow`, never
    `synthetic-stale-gpp`, and the POST bodies equal `['synthetic-gpp-allow']`.
    Add a variant that starts unready with a stale `localStorage` record and
    asserts no cookie and no POST after `focus`.
  - Add a sibling cookie-bridge test: after a ready allow snapshot, the CMP
    changes to `ready('', [])`. Assert Sourcepoint cookies are cleared, the
    POST bodies equal `[allow, {"gppString":null,"applicableSections":[]}]`,
    and `focus` with a stale `localStorage` record writes no cookie and sends
    no further POST.
  - `preserves another writer’s cookies on ready and unavailable events`:
    switch the unavailable trigger from `signalStatus: 'not ready'` to
    `ready('', [])`. A not-ready trigger no longer reaches
    `clearSourcepointCookies()`, so the old trigger would make the test
    vacuous.
- [x] Add unit tests to the `Sourcepoint GPP API capture` block:
  - Async registration: `addEventListener` stores its callback and returns
    nothing, while `ping` answers through its callback. Assert neither
    `onConsent` nor `onUnavailable` fires. Then invoke the stored callback with
    `listenerRegistered` while the CMP is ready. Assert `onConsent` fires once
    and `onUnavailable` never fires.
  - Stub handoff: a stub answers `ping` through its callback with
    `cmpStatus: 'stub'`, `signalStatus: 'not ready'` and queues every other
    command. Replace `target.__gpp` with `cmp().api`, then drain the queue into
    it. Assert `onUnavailable` never fires, `vendor.listeners.size` is 1, and
    `onConsent` fires once. At `bee443b26` this path calls `onUnavailable`
    twice.
  - GPP 1.0 not loaded: `it.each` over `cmpStatus` values `'stub'`,
    `'loading'`, and `'error'`. `ping` returns
    `{ gppVersion: '1.0', cmpStatus }`, `addEventListener` stores its callback
    and returns `listenerRegistered`. Assert neither callback fires and
    `getGPPData` is not called. Then set `cmpStatus: 'loaded'`, invoke the
    stored listener with a `cmpStatus` event, and assert `onConsent` receives
    the `getGPPData` result.
- [x] Add cookie-bridge tests to the `Sourcepoint GPP cookie bridge` block:
  - `@prk-Jr`'s probe: store a `localStorage` opt-out
    (`synthetic-gpp-opt-out`, sections `[7]`) and import the module. Assert
    the cookies and one POST. Publish a stub that answers `ping` through its
    callback with `cmpStatus: 'stub'`, `signalStatus: 'not ready'` and
    acknowledges `addEventListener` through its callback. Assert `__gpp`,
    `__gpp_sid`, and `_ts_gpp_src` still hold the opt-out and the POST list is
    unchanged. Replace the stub with `cmp(ready('synthetic-gpp-opt-out', [7]))`
    and assert the POST bodies still equal `['synthetic-gpp-opt-out']`.
  - Pending registration (#1678 Done When #1, #2): set `__gpp`, `__gpp_sid`,
    and `_ts_gpp_src=sp` cookies, then publish an API whose `ping` answers
    through its callback while `addEventListener` stays pending. Import the
    module. Assert the cookies keep their original values and `fetchMock` was
    not called. Complete registration with a ready snapshot and assert the
    POST bodies equal that one snapshot.
  - Synchronous 1.1 return (#1678 Done When #1, #2): set the same cookies and
    publish a stub whose `ping` and `addEventListener` return values without
    calling back. Import the module. Assert the cookies are unchanged and no
    POST was sent. Replace the stub with a ready CMP and assert the POST
    bodies equal that one snapshot.
  - Initial ready with empty GPP (#1678 Done When #3): set the same cookies
    and publish `cmp(ready('', []))`. Import the module. Assert all three
    cookies are cleared and the POST bodies equal
    `[{"gppString":null,"applicableSections":[]}]`.
- [x] Red check: run
      `cd crates/trusted-server-js/lib && npx vitest run test/integrations/sourcepoint/gpp_capture.test.ts`
      against the unmodified `gpp_capture.ts`. Record which tests fail. Every
      test of a not-ready path must fail: the updated readiness, sync stub,
      and stale-grant tests, the ready-to-not-ready sibling, the async
      registration, stub handoff, and GPP 1.0 unit tests, and the probe,
      pending registration, and sync 1.1 cookie-bridge tests. The ready-empty
      tests and the unready no-fallback variant pass on both sides. They guard
      Done When #3 and the `localStorage` skip.
- [x] Update `crates/trusted-server-js/lib/src/integrations/sourcepoint/gpp_capture.ts`:
  - In `ping()` -> `onPing`: when `this.listenerId === undefined`, call
    `this.subscribe(api, data.gppVersion)` if `!this.registrationPending` and
    return without calling `this.onUnavailable()`.
  - In `ping()` -> `onPing` (GPP 1.0): when `data.cmpStatus !== 'loaded'`,
    including `'error'`, return without calling `this.onUnavailable()`.
  - In `ping()` -> `onPing` (GPP 1.1): call `this.consume(data)` only when
    `data.signalStatus === 'ready'`. Remove the `else this.onUnavailable()`
    branch.
  - In the synchronous return handling of `ping()`: for `!callbackCalled`
    with `returned.gppVersion === '1.1'`, remove `this.onUnavailable()` and
    keep
    `if (this.listenerId === undefined && !this.registrationPending) this.subscribe(api, '1.1')`.
  - Keep all eight definitive `this.onUnavailable()` paths intact: API
    removal, `addEventListener` failure, rejection, or throw, `ping` failure,
    unsupported version, or throw, loaded 1.0 non-record `getGPPData`, and
    `consume()` with empty or malformed GPP data.
  - Document the `onUnavailable` constructor parameter: it fires only for a
    ready or loaded CMP without valid GPP data, a failed or throwing command,
    or a removed API. Add one short comment at the not-ready return sites
    stating that they keep the existing mirror.
- [x] Green check: rerun the focused file and confirm every test passes.
- [x] Run verification checks:
  - `cd crates/trusted-server-js/lib && npx vitest run test/integrations/sourcepoint/`
  - `cd crates/trusted-server-js/lib && npx vitest run`
  - `cd crates/trusted-server-js/lib && npm run lint`
  - `cd crates/trusted-server-js/lib && npm run format`
  - `cd crates/trusted-server-js/lib && node build-all.mjs`
  - `cd docs && npm run format`
  - `cargo run --manifest-path crates/trusted-server-cli/Cargo.toml --target x86_64-unknown-linux-gnu --bin ts -- dev lint domains --changed-vs origin/baseline/native-ec-20261110`
  - Confirm `git diff --stat` lists only `gpp_capture.ts`,
    `gpp_capture.test.ts`, and these two docs.

## Delivery

Commit on `baseline/sourcepoint-20261110` (PR #1535) with a concise,
imperative, sentence-case commit message. Draft a reply for the `@prk-Jr`
thread at `sourcepoint/index.ts:343` and post it only after the user approves.
Explain that the fix lives in `GppConsentCapture`
rather than an `apiSnapshotSeen` guard, name the probe test, and state that a
mid-session `not ready` now keeps the last decision, as #1678 expects.

Issue #1678's browser check, `__Host-ts-eids-mirror` plus ID5 in the first
Prebid `requestBids`, runs after PR #1535 merges forward into `rc/identity`
(PR #1622). That merge must carry the fix into
`crates/trusted-server-js/lib/src/shared/gpp_capture.ts` and move the tests.
Unit tests go to `test/shared/gpp_capture.test.ts` and cookie-bridge tests go
to `test/integrations/sourcepoint/gpp_cookie_bridge.test.ts`. The tests on
`rc/identity` that still assert `onUnavailable` on not-ready states need the
same updates.
