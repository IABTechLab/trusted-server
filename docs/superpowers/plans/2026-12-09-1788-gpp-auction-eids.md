# GPP US opt-out for browser auction EIDs implementation plan

**Goal:** After an applicable GPP US refusal, the Trusted Server Prebid adapter
still sends `POST /auction` but omits `eids`, and does not keep or rewrite the
`ts-eids` cookie. Allowed and unresolved consent keep today's behavior.

**Spec:** [`specs/2026-12-09-1788-gpp-auction-eids-design.md`](../specs/2026-12-09-1788-gpp-auction-eids-design.md)

**Architecture:** One `GppConsentCapture` per page, owned by a new Prebid GPP
reader, feeds both the EC route client and a pure refusal rule. A shared
predicate in `index.ts` gates EID collection in `buildRequests` and cookie
writes in `syncPrebidEidsCookie`.

**Technology:** TypeScript, Vitest with jsdom, Prebid.js 10.26.0, Node.js
24.20.0 from `.tool-versions`.

All paths below are under `crates/trusted-server-js/lib/` unless stated.

## Setup

```sh
cd crates/trusted-server-js/lib
mise exec -- node --version   # expect v24.20.0
mise exec -- npm ci
```

Record a baseline run of the suites listed under "Focused checks" before
editing, so later failures can be compared against it.

## Tasks

- [x] **Rule, tests first.** Add `test/integrations/prebid/gpp_opt_out.test.ts`
      as a table over `usGppRefusal`. Run it and see it fail, then add
      `src/integrations/prebid/gpp_opt_out.ts`. Cases:
  - usnat subsection array with `SaleOptOut: 1`, `SharingOptOut: 1` and
    `TargetedAdvertisingOptOut: 1`, sections `[7]`: refusal.
  - Each of the three opt-out fields set to `1` on its own: refusal.
  - All opt-out fields `2` or `0`, children all `0`, `Gpc: false`: no refusal.
  - `KnownChildSensitiveDataConsents` array with one entry `1`, and the scalar
    form `1`: refusal.
  - A GPC subsection with `Gpc: true`: refusal.
  - usca (`8`) with `SharingOptOut: 1`: refusal. A second state section such
    as usco (`10`) with `TargetedAdvertisingOptOut: 1`: refusal.
  - usnat refusal present but `applicableSections: [2]`: no refusal.
  - `[-1]`: no refusal even when `parsedSections.usnat` shows one.
  - `[]` and `[0]`: every US key in `parsedSections` counts.
  - Mixed `[-1, 7]` and `[0, 7]`: section 7 counts.
  - `[7, 8]` where `usnat` is missing or malformed and `usca` refuses:
    refusal.
  - Missing `parsedSections`, a non-object value, an unknown key such as
    `usnatv1`, or an undefined reading: no refusal.
- [x] **Capture keeps `parsedSections`.** In `test/shared/gpp_capture.test.ts`,
      add cases for the 1.1 ready ping and the 1.0 `getGPPData` path: a
      plain-object `parsedSections` is passed through, and a missing or
      non-object value leaves the field absent. Then change `GppConsent` and
      `consume()` in `src/shared/gpp_capture.ts`. If existing exact-match
      expectations break because their fixtures already carry
      `parsedSections`, update those expectations. Do not change the
      fixtures.
- [x] **Reader.** Add `src/integrations/prebid/gpp_reader.ts`.
      `createGppReader(target)` returns an unstarted reader with
      `onConsent(listener)` (new readings only), an idempotent
      `start()`, and `discover(retryInactive?)`. Consumers retain their last
      decision when the capture reports unavailable. Test the reader in
      `test/integrations/prebid/gpp_reader.test.ts` with a synthetic CMP:
      no replay of mutable data, updates on CMP events, every startup reading reaching
      a listener added before `start`, retention through `onUnavailable`, a CMP
      that loads after the reader starts, and a throwing `__gpp` accessor.
      Revised during review; see the spec's Review log.
- [x] **EC route uses the shared reader.** Change `installEcRouteClient` in
      `src/integrations/prebid/ec_route.ts` to take the reader instead of
      constructing a capture. It subscribes, then calls `start()` where it used
      to start its own capture, before the TCF refresh. Keep the TCF reader,
      queue and lifecycle triggers unchanged.
      `test/integrations/prebid/ec_route.test.ts` and
      `ec_route_integration.test.ts` must pass without changed expectations.
      Add integration cases for a CMP that loads after install on a page with
      an EC route, two synchronous startup readings, and TCF-first reporting
      when both CMPs are replaced.
- [x] **Shared predicate in `index.ts`.** Create the reader in
      `installPrebidNpm`, register the refusal listener first, then install the
      EC route client and call `start()`. The listener stores
      `gppRefused = usGppRefusal(consent)` and clears `ts-eids` on a refusal.
      `prebidIdsWithheld()` returns `prebidIdsOptedOut() || gppRefused`
      without rediscovering consent APIs. Use it at the `buildRequests` call
      site and in `syncPrebidEidsCookie`.
- [x] **Adapter tests** in `test/integrations/prebid/index.test.ts`, written
      before the previous task and seen failing:
  - With a synthetic EID and a CMP reporting a usnat refusal for `[7]`,
    `buildRequests` returns `POST` to `/auction` with the ad units, the parsed
    body has no `eids`, and a pre-set `ts-eids` cookie is gone.
  - Same CMP with no refusal: the body `eids` equal the synthetic EID.
  - Same-page change: start allowed and build with `eids`. Fire a CMP event
    with a refusal and check that `ts-eids` is cleared before any auction. The
    next build has no `eids`, and running `bidsBackHandler` does not rewrite
    the cookie.
  - Refusal in a non-applicable section, `[-1]`, no `__gpp` API, and a CMP
    with no ready reading: `eids` present as today.
  - The `_pbjs_id_optout` tests pass without changed expectations.
  - Identity mode: with a refusal, `syncPrebidEidsCookie(true)` clears an
    existing `ts-eids` and writes none.
- [x] **Request-body proof** in `test/prebid-artifact-integration.test.mjs`.
      Use the production artifacts, a User ID module that resolves a synthetic
      ID, and a synthetic GPP 1.1 CMP on the JSDOM page. Call `requestBids` and
      capture the `/auction` request through the existing XHR and fetch stubs.
  - Refusal: the request is sent, its JSON body has ad units and no `eids`, and
    `document.cookie` has no `ts-eids` after `bidsBackHandler`.
  - No refusal: the captured body carries the synthetic EID.
- [x] **Docs.** Add the GPP rule to the "Prebid EID Flow" section of
      `docs/guide/edge-cookies.md` and near "SharedID opt-out" in
      `docs/guide/integrations/prebid.md`. Describe what the browser withholds,
      and note that the server still makes every downstream decision.
- [x] **Focused checks** (see below), then lint and format.
- [x] **Independent review** of the complete diff against the spec and #1788's
      expected behavior. Fix substantive findings and rerun the affected checks.
- [x] **Hand off.** Report changes, check results, and anything not verified.
      The user approved committing and opening a draft PR. Do not comment on
      #1788 without explicit approval.

## Focused checks

```sh
cd crates/trusted-server-js/lib
mise exec -- npx vitest run \
  test/integrations/prebid/gpp_opt_out.test.ts \
  test/integrations/prebid/gpp_reader.test.ts \
  test/shared/gpp_capture.test.ts \
  test/integrations/prebid/ec_route.test.ts \
  test/integrations/prebid/ec_route_integration.test.ts \
  test/integrations/prebid/index.test.ts \
  test/integrations/sourcepoint \
  test/prebid-artifact-integration.test.mjs \
  test/prebid-consent-enforcement.test.mjs
mise exec -- npm run lint
mise exec -- npm run format
```

`prebid-consent-enforcement.test.mjs` confirms that TCF enforcement in the
bundle is unchanged. The Sourcepoint suites confirm that the extra
`parsedSections` field does not change cookie mirroring.

Run Prettier on the changed guide pages with the docs package's own tooling.

## Not covered

- A real browser against a deployed or local Trusted Server. The artifact test
  runs the production bundle in JSDOM only.
- How real CMPs shape `parsedSections`. The tests use the GPP CMP API shape.
  A CMP that omits it falls under unresolved, which keeps today's behavior.
- The open question on unresolved consent in the spec.

## Review log

Eight rounds with `openai-codex/gpt-6.2-sol`, recorded in the spec's Review
log. Round 8 found nothing blocking.

## Verification results

- Baseline at `a3a48f909` on Node.js 24.20.0: 17 focused files, 714 tests
  passed. The shim was 71,886 characters against a 72,000 budget.
- Before PR review: full Vitest suite, 93 files and 3,702 tests passed. JS lint,
  JS format, `npm run build`, guide and superpowers Prettier checks, and
  `git diff --check` passed. `tsc --noEmit` reports 328 errors, the same count
  as the clean baseline `a3a48f909`, none in changed source files.
- After PR review: all 3,703 tests passed with `vitest run --maxWorkers=2`
  on Node.js 24.20.0. The four-worker run missed the gzip PBS request in
  the identity-only artifact test, also seen before these review changes.
  The shim is 73,617 characters against the raised 74,000-character budget.
- Each refusal test and each review fix was checked by disabling the fix and
  seeing the test fail. Without the fix, the production-artifact test
  captures a `/auction` body that carries the EID.
- The URL-host linter passed against `origin/main`.
- Not run: a live browser with a real CMP, the docs VitePress build, and Rust
  checks (no Rust changed).
