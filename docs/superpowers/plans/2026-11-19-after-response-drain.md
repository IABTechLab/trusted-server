# Drain after-response tasks implementation plan

**Goal:** Prove bounded Axum after-response execution and one shared SIGTERM
shutdown grace through the real SDK callback path.

**Architecture:** Keep the shared `IdentityApp::run_after_response_lookups`
runner and production record/permit path supplied by #1646. Axum retains the
request scheduler and transfers the original finalized context into eligible
work. Real record-provider shutdown CI remains #1579 / #1654.

**Stack:** #1646 (`feat/1574-axum-shared-identity`). Use the
[workspace EdgeZero pin](../../guide/edgezero.md#pinned-version); the existing
SDK owns body release, callback scope and shutdown tracking.

## Task 1: Preserve the shared execution path

- Keep core `ec/app/lookups.rs`, its `AfterResponseLookups` and
  `IdentityApp::run_after_response_lookups`; keep removed adapter-local runners
  removed.
- Preserve identity, consent, live-row, due-work and conditional-write guards,
  plus Fastly's existing committed-delivery decision.
- Register through `IdentityApp::schedule_after_response` only with work and a
  finalized permit. Retain its synchronous outcome and unpolled rejection.

## Task 2: Exercise returned-body lifetime

- Return a fixed-length stream with a visible prefix and separately held final
  frame/EOF. Observe the first frame and pending body after handler return.
- While pending, require no task entry, SDK probe, lookup or write. After body
  release require the real callback, fresh SDK request and guarded fixture
  update; keep disabled registration and client-disconnect controls.
- Reject premature SDK release at handler return through the actual runtime.
  Keep production dependencies unchanged after isolated controls.
- Read the probe's complete bounded headers and cover a fragmented request on a
  nonblocking accepted socket.

## Task 3: Separate cancellation causes

- Observe the exact configured `100ms` SDK budget warning while the child is
  alive, then obtain health `200`, before the first SIGTERM. A wrong `500ms`
  configuration must fail before shutdown.
- Use held-write gates and named durations. Consume a deliberate part of the
  shutdown grace with the response pending, then enter the held write.
- Return and check `ExitStatus`; require `grace_exhausted` and exclude
  `forced_stop`. Keep the observation bound anchored to the original signal,
  below the broken second-grace deadline. Test both incorrect outcomes.
- Preserve the known port reservation/release limitation with bounded startup
  diagnostics; avoid retries that could hide an unrelated startup failure.

## Task 4: Isolate registration guards

- Reuse `registration_case(true)` for no-work with the original permit intact
  and a counting rejecting scheduler. Assert zero calls and zero effects.
- Removing only the work guard must cause a scheduler-count failure, even
  though the rejecting scheduler still returns a false registration outcome.
- Preserve separate missing-permit, missing-scheduler, rejected-future and
  clone-does-not-duplicate-permit controls.

## Task 5: Documentation and qualification

- Describe lookup dispatch time separately from the Axum whole-task clock,
  which starts at SDK body release before the live-row read and includes write.
- Keep fixture proof distinct from actual application/provider qualification.
  Use the current base and canonical dependency pin in the PR description.
- Run target tests after changes, then the complete applicable
  [repository gates](https://github.com/IABTechLab/trusted-server/blob/main/AGENTS.md#ci-gates), including documentation and
  changed-line domain checks against the actual base.
- Preserve original runtime failures and identify control failures by their
  intended assertion. Hosted checks on an older head remain historical.
- Keep temporary controls out of published source and clean only owned
  processes and disposable test data.

## Historical stack transition

The original plan shared a Fastly-local runner and targeted #1635. #1646 later
supplied the production record store, permits and shared identity runner first,
so those earlier module moves and activation limits were superseded. The steps
above use that current implementation. The following entries record the
original design reviews.

## Review log

- Round 1 (independent agent): clarified runtime input reach, permit ownership
  and independent cancellation paths; no blocking findings.

- Round 2 (fresh independent agent): no blocking findings. Added settings
  documentation for the Axum whole-task budget; all optional feedback resolved.
