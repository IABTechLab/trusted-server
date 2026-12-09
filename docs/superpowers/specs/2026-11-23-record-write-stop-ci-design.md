# Record-write shutdown verification

This change references #1579 (A8) and stacks on #1646. It verifies that an
ECS-style stop completes an admitted request and its pending identity record
write, without changing production code.

The missing-secret criterion in #1579 still asks for nonzero startup exit before
the listener opens. The accepted global #1142 contract takes precedence for
failures caught by Trusted Server's initializer: the process keeps serving
`/health` 200, with `/ready` and application routes returning the fixed 503.
Failures before that initializer, including EdgeZero provider preparation, still
exit nonzero. This PR verifies the accepted contract and references #1579;
it does not claim to close its unreconciled fatal-secret criterion.

## Existing coverage and gaps

The Native RC container workflow builds the production release executable and
runs it with prepared local configuration and synthetic secrets. Its record job
uses the real DynamoDB record provider against disposable DynamoDB Local. The
request-time test pauses a `PutItem`, sends SIGTERM, observes draining, releases
the write and checks a successful response and normal process exit.

A durable row alone cannot prove the application's awaited commit succeeded:
the proxy verifies the row before replying to the SDK. After-response proof must
also observe the application's existing INFO `write outcome=written` completion
between that isolated process's draining and stopped lifecycle events.

The startup cases require the failure router and an initialization diagnostic.
The missing-secret diagnostic must identify the required app-config secret and
`trusted_server_secrets` on the same line, regardless of the fixture label.
A runner lifecycle-ready event describes its listener, not application readiness;
if present, it must follow the initialization failure.

## Design

Keep the production Dockerfile, adapters, dependency pins and provider behavior
unchanged. Keep the existing path-filtered PR workflow: runtime, dependency,
fixture and workflow changes trigger the jobs; unrelated PRs do not.

For request-time shutdown, measure with a monotonic timer from immediately before sending SIGTERM. Capture
elapsed time immediately after exit observation, before storage reads, and retain
a separate longer cleanup watchdog.
Require process exit within the configured three-second grace plus a documented
500 ms allowance for Docker command and observation latency. Preserve the
before-response acknowledgement proof, then directly read the matching record
from DynamoDB after process exit and compare its complete value and generation
with both the selected held write and the proxy-verified write.

Add a separate after-response scenario on the same production binary. Configure
a supported SharedID provider with `collect = "after_response"`, generation off,
a dedicated cookie name, a fictional registered source and a five-second task
budget. Mint a record without that cookie and verify the source is absent. On a
returning navigation, supply a distinctive UID. Pause only the conditional
`PutItem` containing that UID; consume the entire response while the write is
still paused. Send SIGTERM, observe draining, and hold the selected write for
another 250 ms. Then assert the process is still running and that exact write
is still pending before release. Retain the exact acknowledged native
payload and response-complete, signal, drain, release and exit events. Require
successful normal exit within the same stop bound and
read and compare its full native row, UID and generation from DynamoDB afterwards.
Require the existing INFO application `After-response lookups: write
outcome=written` record between genuine INFO `edgezero::native` draining and
stopped records. Retain all three selected raw log lines and their positions in
the JSON proof. Binary-mode capture must finish within the same signal-time
observation deadline before this assertion reads the logs.

The current shared application already schedules follow-up work through
EdgeZero's drained task handle. No merge of #1636 is planned. If runtime evidence
shows that dependency is necessary, stop for approval before any merge.

## Failure evidence and preservation

Use disposable local controls, never pushed: terminate immediately on the
pending-write SIGTERM; delay exit beyond the stop bound; corrupt a post-exit row;
disable after-response scheduling; and remove or reorder the application
completion record while preserving normal exit and the matching durable row.
The last control must fail the new application-completion assertion. A lost
storage acknowledgement that already causes abnormal exit instead qualifies
only the existing exit guard, not that new assertion.

Each protection must reject its corresponding supported violation at the
intended assertion; unrelated setup failures do not qualify. Restore mutations
before clean verification. Preserve existing consent, withdrawal,
conditional-write race, acknowledgement-loss, restart, health and route checks.
Cleanup must remove only owned resources.

Run the full applicable local CI gate list and both canonical production-image
jobs. Image mode must use the normal application as Linux PID 1; a binary run
cannot replace that proof. On Docker Desktop, use a Linux Node/Docker controller
with host networking and shared absolute bind paths, and report the actual
architecture. Hosted CI must separately finish on the published revision. No AWS
account, browser or changes to operator files are required.

Grace enforcement for a write deliberately held past the configured grace is
not tested here. That timeout/cancellation case remains a possible follow-up.
