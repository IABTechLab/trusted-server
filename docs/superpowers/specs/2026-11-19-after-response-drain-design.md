# Drain after-response tasks on SIGTERM

Issue: #1575 (A3 in #1558). Stack: #1646,
`feat/1574-axum-shared-identity`.

## Scope and acceptance

Connect eligible identity follow-up work to EdgeZero's bounded after-response
scheduler on Axum. The current base already supplies record storage, provider
coordinators, page-write finalization and production follow-up permits. This
change preserves that implementation and adds the registration guard and
runtime evidence for response release, independent task cancellation and a
single shared shutdown deadline.

The controlled subprocess fixture uses an in-memory conditional store and a
scripted provider response. It exercises the real shared runner, coordinator
and guarded write, plus a separate actual SDK HTTP request from the callback.
Real record-provider shutdown qualification remains #1579, implemented in
#1654. Operator startup is described in the
[native startup guide](../../guide/native-rc-demo.md).

## Dependency and rollout

Use the [workspace EdgeZero pin](../../guide/edgezero.md#pinned-version) and its
lockfile. The SDK provides body-owned after-response release, a fresh outbound
callback scope and the shared shutdown grace. This change keeps that runtime
and does not introduce another runner or scheduler.

The shared inputs and execution live in core's `ec/app/lookups.rs` as
`AfterResponseLookups` and `IdentityApp::run_after_response_lookups`.
`IdentityApp::schedule_after_response` registers them from Axum dispatch and
the shared EC route. Fastly keeps its committed-delivery gate and existing
post-send execution. Cloudflare and Spin keep their current scheduling.

## Design

### Registration and ownership

Retain the request's `AfterResponseHandle` before dispatch consumes the request.
Register only when there is work and finalized state holds the single-use
follow-up permit. Missing work or a missing permit is an ordinary no-op. A
missing scheduler or rejected registration is logged, preserves the response
and leaves the task unpolled. The synchronous boolean reports registration.

Move the permit-bearing `EcContext`; cloning drops its permit. The shared runner
consumes the permit, checks the captured identity, skips nothing-due and freshly
minted identities, reads the live row before disclosure and uses the existing
generation-guarded commit. Withdrawal and conflicting generations remain
protected. Cookies, identity values and credentials stay out of logs.

### Response release and budgets

The SDK attaches release ownership to the returned response body. Completion or
termination of that egress attempt drops the body and releases registered work.
This is an SDK body-lifetime boundary, rather than an acknowledgement that the
peer received every byte. Outbound futures are created inside the callback's
fresh scope.

`ec.identity_after_response_budget_ms` retains its existing lookup-dispatch
meaning. On Axum it also bounds the whole registered task, starting at body
release before the live-row read and including the guarded follow-up write.
The configured task deadline is independent of shutdown. Its cancellation can
therefore be observed while the process still serves health requests.

SIGTERM stops admission and starts one configured shutdown grace for both
in-flight responses and registered tasks. Time spent finishing the response
reduces the task's remaining shutdown allowance. Tasks receive no second grace;
their own budget or the remaining shared grace can cancel work. Cancellation
never grants an unconditional write retry.

## Verification

Run the complete applicable [repository gates](https://github.com/IABTechLab/trusted-server/blob/main/AGENTS.md#ci-gates),
including the full native Axum suite and target-matched lint. The SDK-backed
fixture is `crates/trusted-server-adapter-axum/src/after_response_drain_tests.rs`.

- Return a real stream with an observable first frame and a held final frame.
  Establish that the handler has returned and the body remains pending before
  checking that task entry, the SDK probe, provider lookup and write have not
  started. Release the body, then require the actual SDK request, coordinator
  result, guarded write and successful drain. Disabled registration must still
  deliver the exact body without those effects. An implementation releasing
  work at handler return must fail the pending-body assertion.
- Observe the literal SDK `100ms` cancellation diagnostic, the live process and
  successful health response before sending SIGTERM. A configured `500ms`
  budget must fail that oracle; shutdown cancellation cannot substitute for it.
- Hold the guarded write rather than race its eventual completion. Observe real
  drain start, deliberately consume part of the grace with the response still
  pending, and require unsuccessful exit with `reason=grace_exhausted`, excluding
  `reason=forced_stop`. Anchor the exit bound to the original signal and keep it
  below a fresh second-grace window. Early forced stop and a second task grace
  must fail distinct reason and timing assertions.
- Give the no-work case a genuine eligible context and counting scheduler.
  Require zero registrations and no work effects. Keep no-permit,
  missing-scheduler, rejected-registration and non-duplicable-clone cases
  separate so one guard cannot mask another.
- Make the loopback probe read complete bounded headers from accepted sockets,
  including inherited nonblocking sockets. Fragmented headers must not complete
  the helper before the terminating delimiter.

Named durations separate application grace from harness observation overhead.
The fixture reserves and releases a port before the child binds, so a port
handoff race remains; startup is bounded and includes captured diagnostics.
These tests do not claim inherited-listener ownership or eliminate that race.
Production health/startup smokes remain separate from controlled persistence
fixtures, as does actual record-provider qualification.

## Historical stack transition

The initial design targeted #1635 before Axum storage and permits arrived.
#1646 subsequently supplied the shared runner and production record path. Its
`ec/app/lookups.rs` implementation replaced the earlier proposed
`ec::after_response` and adapter-local scheduling modules. The scope and paths
above describe the current base; the original review entries below record the
earlier design discussions.

## Review log

- Round 1 (independent agent): source contracts confirmed; clarified owned
  permit transfer, real lookup/write fixture reach, disconnect release and
  separate task-budget coverage. No blocking findings.

- Round 2 (fresh independent agent): no blocking findings. Added settings
  documentation for the Axum whole-task budget; all optional feedback resolved.
