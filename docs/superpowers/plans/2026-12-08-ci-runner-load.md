# Reduce pull-request CI runner load: implementation plan

**Goal:** Remove repeated work, unnecessary runner slots and superseded runs
from PR CI without changing which tests run. Design:
[2026-12-08-ci-runner-load-design.md](../specs/2026-12-08-ci-runner-load-design.md).

**Architecture:** Workflow concurrency cancels superseded PR runs. Repeated
work inside jobs is removed, small script jobs share one runner, and
end-to-end workflows skip documentation-only changes. No ruleset change;
required check names are unchanged. End-to-end gating by base branch is a
documented follow-up, not part of this plan.

**Files:**
`.github/workflows/{test,format,integration-tests,health-startup-contract,worker-auction-deadlines,stock-celld-records,codeql,native-aws-workload,native-container,pbs-example}.yml`,
`.github/actions/{npm-cache,setup-rust,setup-integration-test-env}/action.yml`,
`scripts/tests/ci-doc-paths.test.mjs` (new),
`deploy/runtime/native-aws/README.md`,
`AGENTS.md` (CI Gates section; `CLAUDE.md` is a symlink to it),
`docs/superpowers/specs/2026-12-08-ci-runner-load-design.md` and
`docs/superpowers/plans/2026-12-08-ci-runner-load.md`.

## Shared definition

Concurrency block for every workflow that runs on `pull_request`. Non-PR runs
get their own group, because GitHub replaces a waiting run in a shared group
even without `cancel-in-progress`. Re-runs also get their own group and do not
cancel: a re-run keeps its original commit and event, so in the PR group it
would cancel the current head's run:

```yaml
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name == 'pull_request' && github.run_attempt == 1 && format('pr-{0}', github.event.pull_request.number) || format('run-{0}', github.run_id) }}
  cancel-in-progress: ${{ github.event_name == 'pull_request' && github.run_attempt == 1 }}
```

## Tasks

### Task 0: Baseline

- [x] Using the private measurement script (kept outside the repository),
      record 14 days of PR pushes before merge: jobs, runner minutes and
      queue minutes per push. Record the result for the PR description.
- [x] Record the test-name inventory of a recent full `main` PR run: every
      `test <name> ... ok` line and every harness step outcome, per job.

### Task 1: Concurrency

- [x] Add the concurrency block to `test.yml`, `format.yml`,
      `integration-tests.yml`, `health-startup-contract.yml`,
      `worker-auction-deadlines.yml`, `stock-celld-records.yml`, `codeql.yml`,
      `native-aws-workload.yml`, `native-container.yml` and
      `pbs-example.yml`. Skip `deploy-docs.yml`, `docs-proposal.yml` and
      `release.yml`, which already define their own.

### Task 2: Move the Linux browser-fixture run into the Linux CLI job

- [x] In `test-cli`, add a Linux step `cargo test (browser fixtures)` right
      after the plain `cargo test` step, so it reuses that build, that runs
      `./scripts/test-cli.sh --browser-only` under `!cancelled()`: the four
      ignored browser filters with their zero-match guard, without repeating
      the plain CLI tests. Run the later Linux steps under `!cancelled()` too,
      so a Chrome-only failure cannot skip the release facts, branch-source
      refusal and real NSS checks.
- [x] Remove `Run host-target CLI tests` from `test-axum`.
- [x] Confirm Chrome is available to the Linux job as it is today in
      `test-axum`, which installs nothing. If the run shows otherwise, add
      `browser-actions/setup-chrome@v1` for Linux too.

### Task 3: Run the benchmark smoke test in the test profile

- [x] Locally: `cargo test -p trusted-server-core --bench html_processor_bench`
      on the host target. Confirm Criterion reports each benchmark as tested,
      and that the set matches
      `cargo bench -p trusted-server-core --bench html_processor_bench -- --test`.
- [x] Replace the `cargo bench ... -- --test` step in `test-axum` with the
      `cargo test --bench` form only if the sets match.

### Task 4: Combine the Axum feature runs, only if verified

- [x] Locally, for each of the four features, save
      `cargo test --locked -p trusted-server-adapter-axum --features <f> -- --list`.
      Then save the same list with all four features enabled together.
- [x] Adopt the combined run only if every test in the four lists is in the
      combined list and passes in the combined run. Otherwise keep the four
      steps and record which test needs its feature on its own. Result: not
      adopted, because
      `compiled_out_geo_selection_fails_before_store_preparation_and_listen`
      compiles only without `geo-cloudfront`, so the combined list lacks it.
- [x] If adopted, replace the four steps with one step named
      `Run Axum feature-gated tests (geo-cloudfront, geo-kv, aws-dynamodb-ec, celld-ec)`.
      Result: not applicable, because the combined run was not adopted.

### Task 5: Merge the small `format.yml` jobs

- [x] Create job `repository-scripts`, named `repository scripts`, that runs
      the steps of `check-claude-md-symlink`, `check-ci-node-pin`,
      `fastly-response-diff`, `native-providers-script`,
      `docs-proposal-scripts`, `release-scripts` and `native-aws-wrapper`
      in sequence. Set up Node and shellcheck once.
- [x] Keep each original check as its own step with its original name, and
      give each `if: ${{ !cancelled() }}` so a failure in one does not hide
      the others.
- [x] Do not touch `format-rust` (`cargo fmt`), `format-typescript` or
      `format-docs`.
- [x] Check the CI Node pin guard after the merge: it requires every job that
      compiles Rust to set up the `.tool-versions` Node first. Run
      `node scripts/check-ci-node-pin.mjs` locally.

### Task 6: Documentation-only path filters and their guard

- [x] Add to the `pull_request` trigger of `integration-tests.yml`,
      `health-startup-contract.yml`, `worker-auction-deadlines.yml` and
      `stock-celld-records.yml`:

      ```yaml
      paths:
        - "**"
        - "!docs/**"
        - "!*.md"
        - "docs/guide/integration-guide.md"
      ```

      `*.md` matches only repository-root files, because `*` does not match
      `/`, so Markdown inside `crates/` still triggers the workflow. Later
      patterns override earlier ones, so the guide is included again. `push`
      and `workflow_dispatch` stay unfiltered.

- [x] Write `scripts/tests/ci-doc-paths.test.mjs` (`node:test`, run by the
      existing `node --test scripts/tests/*.test.mjs` step). It scans
      `crates/**/*.rs` for `include_str!`/`include_bytes!` literals, resolves
      each path against its file's directory, and for every resolved path the
      filter would skip (under `docs/` or a root-level `.md`) asserts it
      appears as a re-include in each of the four workflows' `paths`.
- [x] Run it as a negative control: delete the guide re-include from one
      workflow, confirm the test fails and names that workflow and the
      guide, then restore it.

### Task 7: Project documentation

- [x] Update the `CLAUDE.md` CI Gates section: superseded PR runs are
      cancelled; the end-to-end workflows skip documentation-only PRs; and
      the moved steps (Linux browser fixtures, benchmark smoke, Axum feature
      runs, repository script checks).
- [x] Run the Markdown format gate.

### Task 8: Stop cache eviction

- [x] Add `.github/actions/npm-cache/action.yml` (restore-only, keyed on the
      lockfile hash) and replace every `cache: npm` on `actions/setup-node`
      with it, restoring before each `npm ci`. Save with
      `actions/cache/save` only on pushes to `main` after an exact-key miss,
      in `test-typescript` (TSJS lockfile) and `format-docs` (docs lockfile).
- [x] Keep dev and test debuginfo off. `setup-rust-toolchain` already exports
      `CARGO_PROFILE_DEV_DEBUG=0` when it is unset; a `line-tables-only`
      override grew the debug-profile cache archives and was removed.
- [x] Collapse the per-job `cache-key` values to one per compilation group
      with a single saver each, which passes `save-cache: "true"`; the
      action restores only by default. Keys are grouped
      by target directory (`target/debug` or `target/<triple>/...`), profile
      (debug or release) and mode (build and test, or check and clippy). Each
      key has one saver; restore-only jobs reuse what overlaps, which for
      several of them is only partial (marked below).
      Keep `cache-save-if` main-only and pass `cache-on-failure: false`, so a
      failed saver run on `main` cannot pin a partial cache for the group.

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

- [x] Restore Viceroy in `test.yml` and the integration setup action with
      `actions/cache/restore`, saving only on pushes to `main` (the integration
      action, PR-only, never saves).
- [x] Cache the Viceroy and `worker-build` installs in
      `health-startup-contract.yml` by version key, restore on every run and
      save on `main` only.

## Verification

- [x] `actionlint` on every changed workflow, and `shellcheck` on any changed
      inline shell.
- [x] Local: Tasks 3 and 4 comparisons, `node --test scripts/tests/*.test.mjs`,
      `node scripts/check-ci-node-pin.mjs`, docs and Markdown format checks.
- [x] Draft PR into `main`: the same required check names appear and pass;
      the test-name inventory equals the Task 0 baseline apart from reported
      moves between jobs; record job count and runner minutes.
- [x] Two quick pushes to the draft: the first run of each workflow is
      cancelled.
- [x] Documentation-only push on a scratch PR: end-to-end workflows do not
      start, and required checks run. Then a push touching only
      `docs/guide/integration-guide.md`: the integration workflow starts.
- [ ] After merge: `gh cache list` totals under 10 GB and no `refs/pull/*`
      npm entries are created by new runs.
- [ ] After `main` has saved the new keys: third-party `Compiling` counts per
      job drop on PRs.
- [ ] After `main` has saved the new keys: `gh cache list` shows each key
      saved by its saver. Jobs whose build matches a saver (`cargo test`, both
      `test-cli` legs, `test-cloudflare`, and the Fastly and Cloudflare health
      legs) show few third-party `Compiling` lines; partial restorers
      (`lint-domains`, `test-fastly-eof`, `test-parity`, the Axum and Spin health
      legs, integration artifact preparation, `stock-celld-records` and both
      worker-deadline legs) show fewer than on the `e3b6819` run.
- [ ] After open branches have merged `main`, and if storage stays above
      10 GB: with the user's approval, delete `main`'s old Rust cache entries
      (`v0-rust-...` keys from the previous per-job scheme).
- [ ] After merge: 7-day comparison with the Task 0 baseline.

## Risks to watch

- Open branches keep running the old workflow files until they merge `main`,
  so the effect ramps up after merge.
- PRs into `main` pick up the new workflows on their next push; stacked PRs
  only after their base merges `main`. Until then old-workflow PRs keep
  saving their own npm caches, so cache storage may stay above 10 GB for a
  while. Check `gh cache list` about a week after merge before considering
  deleting old per-PR `node-cache-*` entries.
- The first run of each restore-only job after merge is cold until its
  group's saver has run on `main`.
