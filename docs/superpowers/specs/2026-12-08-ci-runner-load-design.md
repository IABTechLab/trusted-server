# Reduce pull-request CI runner load

## Problem

Pull-request feedback is slow because CI jobs wait for a runner, not because
tests are slow. All figures below were measured from GitHub Actions data for
this repository between 2026-12-01 and 2026-12-08.

| Measurement                                       | Value                                               |
| ------------------------------------------------- | --------------------------------------------------- |
| Jobs started by one PR push                       | 31–68                                               |
| Runner minutes per PR push                        | 115–316 (sample mean ≈ 159)                         |
| Queue minutes on one sampled push                 | 1,220, for 177 minutes of actual job time           |
| Longest single-job queue wait (three pushes)      | 56, 116 and 160 minutes                             |
| Peak concurrent Linux jobs from this repository   | 55 (sample of 150 runs, 2026-12-07 20:00–03:00 UTC) |
| `Run Tests` PR runs per day                       | 89–229                                              |
| Merges to `main` in the same week                 | 2                                                   |
| PR head commits that are merge commits            | 103 of 120 sampled                                  |
| Sampled PR pushes whose base is not `main`/`rc/*` | 47 of 50                                            |
| End-to-end share of those pushes' runner minutes  | 56%                                                 |
| PR runs superseded by a newer push while running  | 15 of 400                                           |
| Native core unit tests (4,134 tests)              | 7.7 s, compared with 81 s under Viceroy             |

GitHub creates a job that depends on another job only when that dependency
finishes, so the queue figures are real waiting, not dependency time.

Most pull requests are stacked: they target a feature branch, and most of
their pushes are merges that carry changes up the stack. Every such push
runs the complete suite, including end-to-end workflows that build and start
real servers. Only `main` is protected by a ruleset, and its required checks
are the job names `cargo test`, `cargo fmt`, `format-docs` and
`format-typescript`.

Unit tests are not the cost. The core suite runs in seconds natively; the
time goes into end-to-end harnesses, repeated compilation and queueing.

## Scope

This change removes waste that needs no policy decision. It does not change
which tests run on which pull requests, except that end-to-end workflows skip
documentation-only changes.

The change that would reduce the load most is running the end-to-end tier
only on the path to `main`. That is a policy decision for maintainers, so it
is described under [Follow-up](#follow-up-run-end-to-end-workflows-only-on-the-path-to-main)
and is not part of this change.

## Goals

- Remove repeated work and unnecessary runner slots from every PR push.
- Stop superseded PR runs from occupying runners.
- Keep every required check name and its pass/fail meaning.
- Keep every test that runs today running on the same pull requests, except
  end-to-end workflows on documentation-only changes.
- Measure the effect before and after merge.

## Non-goals

- Deleting or rewriting tests. Test deduplication is separate work with little
  CI-time effect.
- Running core unit tests natively instead of under Viceroy. That needs a
  separate investigation of wasm-only behaviour.
- Changing runner capacity, the ruleset or required check names.

## Design

### 1. Cancel superseded PR runs

Every workflow that runs on `pull_request` gets:

```yaml
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.event.pull_request.number || github.run_id }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
```

PR runs share one group per PR, so a new push cancels the older run. Every
other run gets its own group (`github.run_id`). Within one concurrency group
GitHub replaces a waiting run with a newer one even when
`cancel-in-progress` is false, so a group shared by pushes to `main` would
drop runs for some commits. With a group per run, every `main` commit keeps
its result and keeps saving caches.

### 2. Remove repeated work inside jobs

- Move the Linux browser-fixture run (`scripts/test-cli.sh`) from the Axum job
  into the Linux `test-cli` job, which already compiles the CLI. The Axum job
  currently recompiles the CLI for it. That run is the only Linux coverage of
  the browser fixtures, so it moves rather than being removed. The macOS job
  is unchanged.
- Run the HTML processor benchmark smoke test in the test profile
  (`cargo test --bench html_processor_bench`). Today it builds an optimised
  profile for 1 minute 14 seconds just to run each benchmark once.
- Replace the four separate Axum feature runs with one run that enables
  `geo-cloudfront`, `geo-kv`, `aws-dynamodb-ec` and `celld-ec` together, but
  only if every currently selected test passes and is still selected. Some
  tests assert feature-specific selection, so this is verified before it is
  adopted; if it fails, the four runs stay.

### 3. Merge the small `format.yml` jobs

Seven non-required jobs in `format.yml` each run for under a minute but each
needs its own runner slot: the CLAUDE.md symlink guard, the CI Node pin
guard, the Fastly response diff script, the native provider acceptance
script, the docs-proposal scripts, the release scripts and the native AWS
runtime wrapper. They become steps of one job. Each check stays a separate
step that runs even if an earlier one failed, so one failure does not hide
the others. The required jobs `cargo fmt`, `format-docs` and
`format-typescript` are unchanged.

### 4. Skip end-to-end workflows for documentation-only changes

The end-to-end workflows (`integration-tests.yml`,
`health-startup-contract.yml`, `worker-auction-deadlines.yml`,
`stock-celld-records.yml`) use workflow-level `paths` filters that match
everything except `docs/**` and Markdown files at the repository root, with
explicit re-includes for documentation that Rust compiles. Markdown inside
`crates/` is not skipped. Today the one re-include is
`docs/guide/integration-guide.md`, which
`crates/trusted-server-integration-tests/tests/documentation_snippets.rs`
reads with `include_str!`.

A new check in the existing `node --test` script suite resolves every
`include_str!`/`include_bytes!` path inside `crates/`. It fails when one of
them points at a file the filter would skip, so a future documentation
dependency cannot be skipped silently.

`test.yml` and `format.yml` are not path-filtered. They contain required
checks, and a workflow skipped by `paths` leaves a required check pending
forever.

The filter looks at the files the PR's head changed since its merge base
with the base branch. A stacked PR whose head has merged `main` or another
branch that its base does not have yet includes those files too. Only 2 of
147 recent PRs were documentation-only, so this part saves little; it is
included because it costs no runner time.

## Alternatives considered

| Alternative                                                                   | Why not                                                                                                                                                                                                                                                                                                                                   |
| ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Per-adapter path filters (Fastly-only changes skip Axum, Cloudflare and Spin) | In a sample of 147 PRs, none changed only one adapter: 128 changed shared Rust (core, `Cargo.lock`, manifests). The parity and integration crates build every adapter, so a Fastly change still needs them. The only skippable work is a few minutes of per-adapter unit jobs, and a missed reverse dependency would hide a real failure. |
| A change-detection job feeding required jobs                                  | Needed to path-filter required checks without leaving them pending. It adds a job that every push must queue for before the real jobs start. Only 2 of 147 PRs were documentation-only, so it saves less than it costs under saturation.                                                                                                  |
| Put the end-to-end tier behind `needs:` on the fast tier                      | Saves almost nothing: only 6 of 400 PR runs failed, so the end-to-end tier would still run on nearly every push. It also queues the tier twice, so the full result arrives later.                                                                                                                                                         |
| Merge queue for the end-to-end tier                                           | Only two merges reached `main` in a week; most integration happens on stacked branches, so a queue on `main` would not reduce the load.                                                                                                                                                                                                   |
| `dorny/paths-filter`                                                          | Not needed for workflow-level filters, and adds a third-party action.                                                                                                                                                                                                                                                                     |

## Preservation obligations

| Scenario                     | Current behaviour       | Intended change                         | Obligation                                                     | Evidence                                           |
| ---------------------------- | ----------------------- | --------------------------------------- | -------------------------------------------------------------- | -------------------------------------------------- |
| Any code PR                  | Full suite              | Full suite                              | Same tests executed; required names unchanged                  | Test-name inventory of the draft vs a `main` run   |
| Push to `main`               | Full suite              | Full suite, one group per run           | No `main` run is cancelled or replaced                         | Group expression uses `run_id` outside PRs         |
| Two pushes to one PR         | Both runs finish        | Older run cancelled                     | Only same-PR, same-workflow runs cancel each other             | Two quick pushes to the draft                      |
| Documentation-only PR        | Full suite              | Required checks run, end-to-end skipped | `integration-guide.md` still triggers the integration workflow | Filter guard test; guide-only and docs-only pushes |
| Linux browser-fixture tests  | Run in the Axum job     | Run in the Linux `test-cli` job         | Same filters, same zero-match guard                            | Test names in the new job's log                    |
| Benchmark smoke test         | `cargo bench -- --test` | `cargo test --bench`, if equivalent     | Every benchmark still runs once                                | Benchmark list compared locally                    |
| Axum feature selection tests | Four runs               | One combined run, if verified           | Every previously selected test passes and is still selected    | `--list` comparison before/after                   |
| Repository script checks     | Seven jobs              | One job, seven steps                    | Every check runs and reports even after another fails          | Step list in the draft run                         |

## Expected effect

This change is modest. Measured or estimated per PR push, against a mean of
about 159 runner minutes and about 40 jobs:

- Cancellation: about 4% of runs were superseded while running.
- Repeated work: about 1–5 runner minutes, depending on whether the combined
  Axum feature run is adopted (CLI recompile about 40 s, optimised benchmark
  build about 74 s, three extra Axum feature builds and runs about 3
  minutes).
- Merged script jobs: 6 fewer jobs per push, so about 34 instead of about 40. Every job waits for a runner slot, so fewer jobs matters even where
  minutes barely change.
- Documentation filter: about 1% of PRs.

Together that is likely under 10% of runner load. It will not fix the queue
alone. The follow-up below is where most of the reduction is.

Queue time cannot be measured before merge: it depends on everyone's load,
and open branches keep running the old workflows until they merge `main`.

## Follow-up: run end-to-end workflows only on the path to `main`

Not part of this change; recorded here with its evidence so maintainers can
decide on it.

**Proposal.** Run the end-to-end tier (the four end-to-end workflows, the
`HTML EOF runtime (Fastly)` job and the Fastly harness steps inside
`cargo test`) only on pushes to `main`, on `workflow_dispatch`, on PRs into
`main` or `rc/*`, and on PRs labelled `ci:full`. Use `if:` expressions; keep
the harness steps inside `cargo test` with a step-level `if:`, so a harness
failure on a PR into `main` still fails the required check.

**Effect.** In a sample of 50 PR pushes since 2026-12-01, 47 were stacked.
End-to-end work was 56% of their runner minutes and 52% of the minutes of
all 50 pushes, so skipping it on stacked pushes would have removed about
52%. It would also skip 13 jobs per stacked push.

**Trade-off.** An end-to-end regression on a stacked branch would be found at
the PR into `main` instead of in the stacked PR that caused it.

**Constraints found while designing it:**

- Do not add `labeled` or `edited` triggers. A title edit or unrelated label
  would start a run with every job skipped, which can hide an earlier red
  result for the same commit and, with cancellation, cancel a real run.
- The label and base are read from the event that started the run; a re-run
  reuses it. `ci:full` therefore takes effect on the next push, not on a
  re-run.
- A stacked PR retargeted to `main` keeps its fast-tier results until its
  next push. The `main` ruleset requires up-to-date branches and allows only
  squash merges, so after a parent PR is squash-merged the child must merge
  `main` before it can merge, which starts a full run.
- No `ci:full` label exists yet; a maintainer would need to create it.

## Rollout and measurement

1. Record a baseline: jobs, runner minutes and queue minutes per PR push for
   the 14 days before merge.
2. On the draft PR, compare job count, runner minutes and the test-name
   inventory with a recent `main` PR run.
3. After merge, compare the same figures over the following 7 days.
4. To revert, revert the commit. No ruleset change is involved.
