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
is described under
[Follow-up](#follow-up-run-end-to-end-workflows-only-on-the-path-to-main)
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
  group: ${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.run_attempt == 1 && format('pr-{0}', github.event.pull_request.number) || format('run-{0}', github.run_id) }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' && github.run_attempt == 1 }}
```

PR runs share one group per PR, so a new push cancels the older run. Every
other run gets its own group (`github.run_id`). Within one concurrency group
GitHub replaces a waiting run with a newer one even when
`cancel-in-progress` is false, so a group shared by pushes to `main` would
drop runs for some commits. With a group per run, every `main` commit keeps
its result and keeps saving caches.

Only a run's first attempt joins the PR group. A re-run keeps the commit and
`pull_request` event of the run it repeats, so in the PR group a re-run of an
older push would cancel the current head's required checks. Re-runs
(`github.run_attempt` above 1) therefore get a group per run and do not cancel
anything. A re-run that a later push supersedes runs to completion.

### 2. Remove repeated work inside jobs

- Move the Linux browser-fixture run (`scripts/test-cli.sh`) from the Axum job
  into the Linux `test-cli` job, which already compiles the CLI. The Axum job
  currently recompiles the CLI for it. That run is the only Linux coverage of
  the browser fixtures, so it moves rather than being removed. On Linux the
  plain CLI tests stay a separate step, and the browser fixtures run right
  after it as `scripts/test-cli.sh --browser-only`, reusing its build before
  the release-env steps make core's build script rebuild. The later Linux
  checks run under `!cancelled()`, so a Chrome-only failure cannot skip them.
  The macOS job is unchanged.
- Run the HTML processor benchmark smoke test in the test profile
  (`cargo test --bench html_processor_bench`). Today it builds an optimised
  profile for 1 minute 14 seconds just to run each benchmark once. The same
  step also runs core's `consent_decode` bench, which no job ran before.
- Keep the four separate Axum feature runs. Combining `geo-cloudfront`,
  `geo-kv`, `aws-dynamodb-ec` and `celld-ec` in one run was checked and
  rejected: `compiled_out_geo_selection_fails_before_store_preparation_and_listen`
  in `tests/startup.rs` is compiled only when `geo-cloudfront` is off, so a
  combined run would drop it.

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

### 5. Stop cache eviction

The repository's Actions cache is 10.66 GB against GitHub's 10 GB limit, so
least-recently-used eviction runs constantly. Of 50 entries, 43 are per-PR
npm caches (`node-cache-Linux-x64-npm-<hash>`, 76 to 138 MB each, scoped to
`refs/pull/N/merge`). `actions/setup-node` with `cache: npm` saves on any
cache miss regardless of branch; main's npm cache keeps being evicted, so
every PR misses and saves its own copy. The Rust caches (0.8 to 2.8 GB each,
about 17 distinct `cache-key` prefixes) cannot all fit, so only 4 main Rust
caches survive and most jobs compile 250 to 900 third-party crates cold on
every push.

- **npm: restore everywhere, save only on main.** The composite action
  `.github/actions/npm-cache` restores `~/.npm` with `actions/cache/restore`,
  keyed on the lockfile hash with no prefix fallback, as `setup-node` did,
  so the two saved lockfiles never restore each other. It replaces every
  `cache: npm` on `actions/setup-node`. `actions/cache/save` runs only on
  pushes to `main`, and only on an exact-key miss: `test-typescript` saves the
  TSJS lockfile and `format-docs` saves the `docs/` lockfile. The browser
  lockfile is never saved because `integration-tests.yml` is PR-only, so
  those jobs restore the TSJS key once, through the shared integration setup
  action, and download browser packages.
- **Rust: fewer caches.** Dev and test builds keep no debuginfo:
  `setup-rust-toolchain` exports `CARGO_PROFILE_DEV_DEBUG=0` when the
  variable is unset, and the workspace defines no dev or test profile.
  `line-tables-only` was tried and dropped because it grew the debug-profile
  cache archives by 14 to 23%. The per-job `cache-key` values collapse to one per compilation
  group, keyed by target directory (`target/debug` or `target/<triple>/...`),
  profile (debug or release) and mode (build and test, or check and clippy).
  Each key has one saver; restore-only jobs reuse whatever compiled units
  overlap with it, which for several of them is only partial. rust-cache saves a
  key only if it does
  not exist, so each group has exactly one saver per runner OS and every other
  member restores only: `setup-rust` defaults to `save-cache: "false"` and
  each saver passes `"true"`. Saving stays main-only, and
  `setup-rust` passes `cache-on-failure: false` because rust-cache never
  overwrites an exact key, so a failed saver run on `main` would otherwise
  leave a partial cache for the whole group. The groups:

  | Key                         | Saver                                    | Restore-only users                                                                                                                                  |
  | --------------------------- | ---------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
  | `rust-native`               | `test-axum`                              | `test-parity` (partial), health-startup Axum leg (partial), integration setup action (partial)                                                      |
  | `rust-cli`                  | `test-cli` (each OS leg saves its entry) | `lint-domains` (partial; built without dev-dependencies), `stock-celld-records` (partial; `--all-features`, explicit `--target` host-triple builds) |
  | `rust-wasip1`               | `test-rust`                              | `worker-auction-deadlines` Spin leg (partial)                                                                                                       |
  | `rust-release-wasip1`       | health-startup Fastly leg                | `test-fastly-eof` (partial), health-startup Spin leg (partial)                                                                                      |
  | `rust-wasm-unknown`         | `test-cloudflare` (debug check)          | `worker-auction-deadlines` Cloudflare leg (partial)                                                                                                 |
  | `rust-release-wasm-unknown` | health-startup Cloudflare leg            | none                                                                                                                                                |
  | `cargo-spin`                | `test-spin`                              | none                                                                                                                                                |
  | `cargo-clippy`              | `format-rust`                            | none                                                                                                                                                |

- **Tool installs.** The health-startup workflow's Fastly leg no longer runs
  an uncached `cargo install viceroy` (about 5 minutes) and its Cloudflare leg
  no longer runs an uncached `cargo install worker-build` (about 1.5
  minutes). Both binaries are restored by version key and saved only on
  `main`. `test.yml` and the integration setup action now restore Viceroy the
  same way: `test.yml` saves it only on pushes to `main`, and the integration
  setup action, which runs only on PRs, restores without saving. The Viceroy key
  is the one `test.yml` and the integration setup
  action already use.

PR runs cannot save Rust caches, so the Rust-cache effect is measurable only
after merge, once `main` has saved the new keys. The npm restore and
tool-install caches are visible on the PR itself.

## Alternatives considered

| Alternative                                                                   | Why not                                                                                                                                                                                                                                                                                                                                   |
| ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Per-adapter path filters (Fastly-only changes skip Axum, Cloudflare and Spin) | In a sample of 147 PRs, none changed only one adapter: 128 changed shared Rust (core, `Cargo.lock`, manifests). The parity and integration crates build every adapter, so a Fastly change still needs them. The only skippable work is a few minutes of per-adapter unit jobs, and a missed reverse dependency would hide a real failure. |
| A change-detection job feeding required jobs                                  | Needed to path-filter required checks without leaving them pending. It adds a job that every push must queue for before the real jobs start. Only 2 of 147 PRs were documentation-only, so it saves less than it costs under saturation.                                                                                                  |
| Put the end-to-end tier behind `needs:` on the fast tier                      | Saves almost nothing: only 6 of 400 PR runs failed, so the end-to-end tier would still run on nearly every push. It also queues the tier twice, so the full result arrives later.                                                                                                                                                         |
| Merge queue for the end-to-end tier                                           | Only two merges reached `main` in a week; most integration happens on stacked branches, so a queue on `main` would not reduce the load.                                                                                                                                                                                                   |
| `dorny/paths-filter`                                                          | Not needed for workflow-level filters, and adds a third-party action.                                                                                                                                                                                                                                                                     |

## Preservation obligations

| Scenario                     | Current behaviour         | Intended change                           | Obligation                                                                        | Evidence                                                       |
| ---------------------------- | ------------------------- | ----------------------------------------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| Any code PR                  | Full suite                | Full suite                                | Same tests executed; required names unchanged                                     | Test-name inventory of the draft vs a `main` run               |
| Push to `main`               | Full suite                | Full suite, one group per run             | No `main` run is cancelled or replaced                                            | Group expression uses `run_id` outside PRs                     |
| Two pushes to one PR         | Both runs finish          | Older run cancelled                       | Only same-PR, same-workflow runs cancel each other                                | Two quick pushes to the draft                                  |
| Re-run of an older PR run    | Runs alongside the head   | Runs alongside the head                   | A re-run never cancels the current head's run                                     | Group expression uses `run_id` when `run_attempt` is above 1   |
| Documentation-only PR        | Full suite                | Required checks run, end-to-end skipped   | `integration-guide.md` still triggers the integration workflow                    | Filter guard test; guide-only and docs-only pushes             |
| Linux browser-fixture tests  | Run in the Axum job       | Run in the Linux `test-cli` job           | Same filters, same zero-match guard                                               | Test names in the new job's log                                |
| Benchmark smoke test         | `cargo bench -- --test`   | `cargo test --bench`                      | Every benchmark still runs once                                                   | Same two benchmarks reported by both commands                  |
| Axum feature selection tests | Four runs                 | Four runs (unchanged)                     | A test compiled only without `geo-cloudfront` keeps running                       | `--list` comparison showed the combined run drops it           |
| Repository script checks     | Seven jobs                | One job, seven steps                      | Every check runs and reports even after another fails                             | Step list in the draft run                                     |
| npm dependency cache         | `cache: npm` saves per PR | Restore on every run, save on `main` only | Same `npm ci` steps, run after the restore                                        | Restore step precedes every `npm ci`; no PR cache saved        |
| Rust cache keys              | About 17 per-job keys     | One key per target dir, profile and mode  | Same builds and tests; `cache-save-if` stays main-only; `cache-on-failure: false` | `grep cache-key` over workflows and actions; one saver per key |
| Viceroy and `worker-build`   | Built on every run        | Restored by version key                   | Same pinned versions installed on a miss                                          | Install steps run only on cache miss                           |

## Expected effect

This change is modest. Measured or estimated per PR push, against the
14-day baseline (60 sampled pushes since 2026-11-24: mean 164 runner minutes
and 36 jobs, median 159 and 33):

- Cancellation: about 4% of runs were superseded while running.
- Repeated work: about 2 runner minutes (CLI recompile about 40 s, optimised
  benchmark build about 74 s).
- Merged script jobs: 6 fewer jobs per push, so about 30 instead of about 36.
  Every job waits for a runner slot, so fewer jobs matters even where
  minutes barely change.
- Documentation filter: about 1% of PRs.
- Cache eviction: the Rust-cache effect is measurable only after merge. Once
  `main` has saved the shared keys, PR jobs should stop compiling hundreds of
  third-party crates cold, and total cache storage should fall under the 10
  GB limit. The Viceroy install (about 5 minutes) and `worker-build` install
  (about 1.5 minutes) leave the health-startup critical path once cached.

Measured on this PR (one run of each workflow before and after, so noisy):
31 jobs instead of 37 across the workflows that ran on both commits, and 159
runner minutes instead of 168, with the same 6,196 distinct test results.
This is a whole-PR before/after comparison of one run pair at commit e3b6819
(moved steps plus merged jobs), not the effect of repeated work alone; the
repeated-work estimate above is about 2 minutes.

The cache fix is an estimate, not a measurement. It counts only jobs whose build
matches a saver's; per-job compile minutes are from the `e3b6819` run, where
these jobs compiled third-party crates cold.

- Same build as a saver (about 35 compile minutes): `cargo test`, both
  `test-cli` legs, `test-cloudflare`, and the Fastly and Cloudflare health legs.
- Partial overlap (about 26 compile minutes): `lint-domains` (its `cargo run`
  builds without dev-dependencies, so many crates' features differ from the
  saver's test build), `test-fastly-eof`, `test-parity`, the Axum and Spin
  health legs, integration artifact preparation, `stock-celld-records` and both
  worker-deadline legs.

The same native check of the Cloudflare adapter took about 50 s warm and 118 s
cold, so third-party crates are roughly 55 to 60% of a cold job's compile time.
That gives about 19 to 21 minutes from full matches and a few more from partial
ones: roughly 20 to 25 runner minutes per push, about 12 to 15% of the baseline.
This is checked after merge.

Even with the estimate, this change will not fix the queue alone. The
follow-up below is where most of the reduction is.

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
