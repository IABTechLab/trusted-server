# Record-write shutdown verification implementation plan

**Goal:** Reference #1579 with repeatable production-binary CI proof for request-time
and after-response record-write shutdown, plus missing-secret failure-router
verification under the accepted global #1142 contract.

**Architecture:** Extend the existing image scripts and their retained JSON
proof. Use the current drained scheduler and DynamoDB Local; change no production
Rust code, Dockerfile or dependency. Base the change on #1646.

**Tools:** Pinned Node 24.20.0, Rust 1.98.1, production Docker image, Docker,
DynamoDB Local and the existing prepared-store fixtures.

## Tasks

- [x] Confirm the unchanged current-head startup and record image scripts pass.
      Demonstrate abrupt pending-write termination and secret-check bypass fail.
- [x] Review the spec and this plan independently, resolving all findings before
      implementation. Preserve failure-router probes and ordering between the
      initialization failure and any runner lifecycle-ready event;
      require the complete same-line missing-secret diagnostic.
- [x] In `scripts/test-native-ec-image.mjs`, centralize the three-second grace and
      500 ms Docker observation allowance. Bound signal, drain observation,
      response completion and process exit from one monotonic signal-time deadline;
      pass remaining time into Docker commands and response waits, assert total
      elapsed time immediately at exit observation and retain it in JSON evidence.
      Preserve a separate longer cleanup watchdog.
- [x] Retain cloned exact acknowledged native rows, keyed to each scenario and
      complete native key. After shutdown, read the matching
      key directly from DynamoDB and compare the full row and generation.
      Demonstrate that delayed exit and post-exit row corruption fail.
- [x] Add optional fixture configuration for a cookie-only after-response
      SharedID provider: generation off, dedicated cookie, registered fictional
      source and five-second task budget. In the shutdown scenario, mint a record
      without the provider cookie and assert its source is absent before the
      returning navigation supplies a distinctive UID for the follow-up write.
- [x] Add a separate returning-navigation shutdown case. Pause only that UID's
      conditional write, await the entire response while still paused, verify
      the seed has no UID, send SIGTERM, observe draining while the selected write is still pending and the process is
      alive after another 250 ms hold, record full response-body completion plus
      signal/drain/hold/release/exit ordering
      and the held key/condition/UID/expected generation, release, require
      normal bounded exit and verify UID/generation in DynamoDB after exit.
      Demonstrate that disabling scheduling/draining makes the case fail. If
      #1636 proves necessary, stop before merging it.
- [x] In `scripts/test-native-container.mjs`, preserve the accepted failure router:
      health 200, readiness and application routes 503. Require the initialization
      diagnostic before any runner lifecycle-ready event, and make the full
      missing-secret cause part of fixture data rather than a label branch.
- [x] Centralize post-exit verification for both actual record callers. Compare
      the held, proxy-verified and post-exit native payloads, including generation.
      For the after-response write, require the existing application INFO written
      completion between genuine draining and stopped lifecycle records. Retain
      selected log lines; finish binary capture within the existing deadline.
- [x] Demonstrate that normal exit and a matching durable row without application
      completion pass the old verifier but fail the corrected actual verifier.
      Preserve the distinction from lost acknowledgements rejected by the
      pre-existing abnormal-exit guard.
- [x] Keep `.github/workflows/native-container.yml` path filtering and existing
      production-image steps. Update descriptive step text only if needed.
- [x] Run both targeted scripts on the unchanged production image with the new
      harnesses. Run meaningful disposable controls, restore exact sources and
      fixtures, and re-run affected positive cases. Check changed JS syntax and
      format the changed Markdown documents.

The initial implementation was published in #1654. This review correction
references #1579 rather than closing it: its fatal missing-secret criterion
conflicts with the accepted global #1142 policy and remains unreconciled.
The existing failure-router contract is preserved. Follow-up qualification must
run all applicable local gates and both normal canonical-image jobs, then wait
for the published revision's hosted results. Cleanup removes only owned resources.

## Targeted commands

Build the unchanged production image using the repository Dockerfile:

```sh
docker build --build-arg NATIVE_FEATURES=aws-dynamodb-ec,geo-cloudfront \
  --build-arg TRUSTED_SERVER__GIT_VERSION="$(git rev-parse HEAD)" \
  -t ts-record-stop:test .
node scripts/test-native-container.mjs ts-record-stop:test
node scripts/test-native-ec-image.mjs --image ts-record-stop:test \
  --dynamodb http://127.0.0.1:8000 --output /tmp/record-stop-proof.json
node --check scripts/test-native-container.mjs
node --check scripts/test-native-ec-image.mjs
```

Start the pinned DynamoDB Local image exactly as the workflow does, and stop its
owned container afterwards. Linux image mode uses host networking. On Docker
Desktop, a disposable Linux Node/Docker controller can use host networking with
shared absolute bind paths for the app and store; report that topology and
architecture separately
from hosted Ubuntu evidence. Tests must never contact AWS or read operator
configuration. Negative controls must fail at the intended assertion, rather
than during setup or unrelated checks.

Grace enforcement with a write held past the configured grace is not tested;
retain it as a possible follow-up in the PR description.
