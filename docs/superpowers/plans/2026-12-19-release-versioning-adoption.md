# Release Versioning Adoption Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make every Trusted Server release tag equal the workspace version in `Cargo.toml`, keep `main` on the next `-dev` version, and cut releases with EdgeZero's release actions.

**Architecture:** Phase A moves `main` to its next development version, `1.2.1-dev` after `v1.2.0`, labels what `v1.2.0` shipped as `[1.2.0]` in the changelog, and builds `window.tsjs.version` from the workspace version. Phase B is repository settings. Phase C adds two thin workflows that call EdgeZero's `open-release-pr` and `finish-release`, adds `verify-release-tag` to the release build, and adds a preview build for integration branches. The EdgeZero actions are pinned by the full SHA of the EdgeZero tag the crates use.

**Tech Stack:** Cargo, GitHub Actions, EdgeZero's composite release actions, Node's test runner for `scripts/release`, Vite and vitest for `trusted-server-js`, VitePress for the docs.

**Spec:** `docs/superpowers/specs/2026-12-19-release-versioning-adoption-design.md`. It cites [IABTechLab/edgezero#585](https://github.com/IABTechLab/edgezero/pull/585) at `40713240` as "the EdgeZero spec", and #585 at `a6a3dadc` for the rollout baseline.

**Delivery:**

- **PR A, now:** Tasks 1 to 3.
- **Settings:** Task 4, done by an org admin. Steps 1 to 4 can happen any time after PR A. Step 5 happens right before PR C merges.
- **PR B:** Task 5, after EdgeZero's first release through its process, called `vA.B.C` below.
- **PR C:** Tasks 6 to 9, after PR B.
- **The first release:** Task 10, after PR C.

Each PR says "Part of #1903", and none uses a closing keyword. The last step of Task 10 closes #1903.

## Global Constraints

- **Versions and tags:**
  - a release version is `X.Y.Z`, a candidate is `X.Y.Z-rc.N` with `N` from 1 and no leading zeros, and a development version is `X.Y.Z-dev`.
  - a tag is `v` plus a release or candidate version. Tags are lightweight.
- **The first development version follows spec decision 6:** `X.Y.(Z+1)-dev` after the newest release tag, which is `1.2.1-dev` after `v1.2.0` on 2026-12-23. Task 1 step 0 prints the newest release tag with `git ls-remote --tags --refs --sort=-v:refname origin | sed 's#.*refs/tags/##' | grep -Ex 'v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)' | head -1`. If it prints a newer tag, Task 1 uses the version, changelog section and date that tag gives.
- **Realignment:** after PR A, releases follow the interim procedure until Task 4 step 5. A release published any other way leaves `main` below its tag and its entries under `[Unreleased]`. Task 4 step 5 checks for that, and a PR that repeats Task 1 for that tag realigns `main` before the tag rulesets go on.
- **`release-finish.yml` passes exactly `create-release: ${{ vars.RELEASE_PUBLICATION_ENABLED != 'true' }}`.**
- **Action pins:**
  - `actions/*` references are pinned by major tag, `@v<N>`.
  - EdgeZero action references are `IABTechLab/edgezero/.github/actions/<name>@<40 hex characters> # vA.B.C`, where `vA.B.C` equals the `tag` of every `edgezero-*` dependency in `Cargo.toml`.
- **Workflows:** checkouts use `persist-credentials: false`, and inputs reach scripts through `env:`, never interpolated into `run:`.
- **These version strings stay as they are:** `crates/trusted-server-js/lib/package.json`, the `[app] version` in `axum.toml` and `cloudflare.toml`, the `[application] version` in `spin.toml`, and test fixtures.
- **Docs and examples** use only example values, such as `example.com` hosts and `example/project` repositories. Docs pass Prettier with `docs/.prettierrc`.
- **Writing rules:** no em dashes in code comments or test titles. Commits use sentence case and imperative mood, with no `Co-Authored-By` trailer and no AI byline. The same goes for PR bodies.

## Review Focus

1. **A tsjs build with no readable workspace `Cargo.toml`,** for example a bundle built from a copied `lib` directory. It must fail and name the path, never ship `undefined` or an empty version. Owner: Task 2.
2. **A publication whose changelog has no section for the tag.** It must fail before it creates anything, not publish empty notes. Owner: Task 6.
3. **Tags the release actions never make,** such as `v1.2.3-beta.1`, `v1.2.3-rc.0` and `v01.2.3`. The build checks must refuse them before signing. Owner: Task 6.
4. **A preview build that drifts from the release build,** with a missing asset or an asset the release doesn't ship. Its matrix must stay equal to the release build's. Owner: Task 8.
5. **A release PR rebuilt across a `main` commit that changes `.github/workflows/`.** The App's push may be refused (see the spec's Gotchas). Owner: Task 10 records what happens.

---

### Task 1: Move `main` to `1.2.1-dev` and label `[1.2.0]`

**Files:**

- Modify: `Cargo.toml:37`
- Modify: `Cargo.lock`, written by Cargo
- Modify: `CHANGELOG.md`, the `[1.2.0]` section and the link definitions

- [ ] **Step 0: Check the baseline.** Run the newest-release-tag command from Global Constraints.
      Expected: `v1.2.0`. If it prints a newer tag, use its `X.Y.(Z+1)-dev` in steps 1 and 4, and give it its own section in step 5.
- [ ] **Step 1: Set the version.** In `[workspace.package]`, change `version = "0.1.0"` to `version = "1.2.1-dev"`. Change no other line.
- [ ] **Step 2: Refresh the lockfile.**
      Run: `cargo metadata --format-version 1 >/dev/null`
- [ ] **Step 3: Check the diff.**
      Run: `git diff --stat` and `git diff -U0 Cargo.lock | grep -E '^[-+][^-+]' | grep -v -E '^[-+]version = '`
      Expected: two files changed. The second command prints nothing, and `crates/trusted-server-openrtb-codegen/Cargo.lock` is unchanged.
- [ ] **Step 4: Check the CLI.**
      Run: `cargo run --package trusted-server-cli --target <host-triple> -- --version`
      Expected: a line that starts with `ts package=1.2.1-dev source=`.
- [ ] **Step 5: Label what `v1.2.0` shipped.** Under `## [Unreleased]`, keep only the entries that are not under `[Unreleased]` in `git show v1.2.0:CHANGELOG.md`. On 2026-12-23 those are four entries `main` added since, in `### Added` and `### Changed`. Move the rest, with their `###` headings, to a new `## [1.2.0] - 2026-12-23` section below it. Change the `[Unreleased]:` definition to `https://github.com/IABTechLab/trusted-server/compare/v1.2.0...HEAD`, and add `[1.2.0]: https://github.com/IABTechLab/trusted-server/compare/v1.1.0...v1.2.0` above `[1.1.0]:`.
      Run: `diff <(git show v1.2.0:CHANGELOG.md | awk '/^## \[Unreleased\]/{f=1; next} /^## \[/{f=0} f') <(awk '/^## \[1\.2\.0\]/{f=1; next} /^## \[/{f=0} f' CHANGELOG.md)`
      Then run: `diff <(git show HEAD:CHANGELOG.md | grep -v -e '^#' -e '^\[' -e '^$' | LC_ALL=C sort) <(grep -v -e '^#' -e '^\[' -e '^$' CHANGELOG.md | LC_ALL=C sort)`
      Then run: `grep -E '^\[(Unreleased|1\.2\.0)\]:' CHANGELOG.md`
      Expected: the first two print nothing, so `[1.2.0]` holds exactly what `v1.2.0` shipped and no entry was dropped or added. The third prints the two new definitions.
- [ ] **Step 6: Commit.**
      `git add Cargo.toml Cargo.lock CHANGELOG.md && git commit -m "Move main to 1.2.1-dev and label the 1.2.0 changelog"`

### Task 2: Build `window.tsjs.version` from the workspace version

**Files:**

- Create: `crates/trusted-server-js/lib/workspace-version.mjs`
- Create: `crates/trusted-server-js/lib/test/workspace-version.test.mjs`
- Modify: `crates/trusted-server-js/lib/build-module-options.mjs`, `crates/trusted-server-js/lib/vitest.config.ts`, `crates/trusted-server-js/lib/src/core/index.ts:19`, `crates/trusted-server-js/build.rs` (its `rerun-if-changed` list and the `TSJS_PREBUILT_DIR` branch at lines 66-79), `crates/trusted-server-js/build/bundle_set.rs` (a new check and its tests), `crates/trusted-server-js/lib/test/core/index.test.ts:25`, `crates/trusted-server-js/src/bundle.rs` (its test module) and `docs/guide/error-reference.md` (lines 703-704 and the build script error table)

**Interfaces:**

- Produces:
  - `parseWorkspaceVersion(cargoToml: string): string` returns the `version` under `[workspace.package]`. It tracks section headers line by line, so a `version` key in any other section never counts. Without one it throws `Error('no [workspace.package] version in Cargo.toml')`.
  - `workspaceVersion(cargoTomlPath = <repository root>/Cargo.toml): string` reads that file and parses it. The default path resolves from the module's own directory as `../../../Cargo.toml`. When the file is missing it throws an error that names the path.
  - The build-time constant `__TSJS_VERSION__`, a string, is set through Vite's and vitest's `define` to `JSON.stringify(workspaceVersion())`.
  - `check_core_bundle_version(core_bundle: &str, version: &str) -> Result<(), String>` in `build/bundle_set.rs`, which stays `std`-only. It returns `Ok(())` when `core_bundle` contains `version` in double quotes, the marker the `bundle.rs` test checks. Otherwise it returns `Err` with a message that names the expected version, such as `core bundle does not report the workspace version "1.2.1-dev"`.
  - In `build.rs`, the `TSJS_PREBUILT_DIR` branch reads `tsjs-core.js` from the prebuilt directory after `validate_bundle_dir`, and calls `check_core_bundle_version` with `env::var("CARGO_PKG_VERSION")`. An `Err` panics with `tsjs: TSJS_PREBUILT_DIR <directory>: <message>. Rebuild the bundles from this tree with npm run build.`

- [ ] **Step 1: Write the failing tests.**
  - `workspace-version.test.mjs`:
    - `reads only the [workspace.package] version`. The input is `[package]\nversion = "9.9.9"\n[workspace.package]\nauthors = []\nversion = "1.2.3-dev"\n[workspace.metadata.example]\nversion = "0.0.1"\n`, and the result must be `'1.2.3-dev'`.
    - `throws without a [workspace.package] version`. The input is `[package]\nversion = "9.9.9"\n`, and the error must match `/\[workspace\.package\]/`.
    - `names the path when Cargo.toml is missing`. Calling `workspaceVersion('/nonexistent/Cargo.toml')` must throw an error matching `/\/nonexistent\/Cargo\.toml/`.
    - `the repository version is a release, candidate or development version`. `workspaceVersion()` must match `/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-dev|-rc\.[1-9]\d*)?$/`.
  - `bundle_set.rs`, in its test module:
    - `core_bundle_with_the_workspace_version_passes`: `check_core_bundle_version("var t={version:\"1.2.1-dev\"};", "1.2.1-dev")` is `Ok(())`.
    - `core_bundle_from_another_version_fails`: the same bundle with `\"1.2.0-dev\"` gives an `Err` containing `"1.2.1-dev"`.
    - `core_bundle_from_before_the_workspace_version_fails`: a bundle with the old hard-coded `\"0.1.0\"` gives an `Err`, and so does one with no version string, `"var t={};"`.
    - `core_bundle_from_a_dev_build_fails_for_its_release`: a bundle with `\"1.2.1-dev\"` and the version `1.2.1` gives an `Err`.
  - `index.test.ts`: replace `expect(api.version).toEqual(expect.any(String))` with `expect(api.version).toBe(workspaceVersion())`.
  - `bundle.rs`: add `core_bundle_reports_the_workspace_version`. Get the bundle with `let core = module_bundle("core").expect("should embed the core bundle");`, then `assert!(core.contains(&format!("\"{}\"", env!("CARGO_PKG_VERSION"))), "should embed the workspace version as tsjs.version");`.
- [ ] **Step 2: Run the tests and confirm they fail.**
      Run: `cd crates/trusted-server-js/lib && npx vitest run test/workspace-version.test.mjs test/core/index.test.ts`
      Expected: failures, because the module is missing and `api.version` is `0.1.0`.
- [ ] **Step 3: Implement.**
  - Write `workspace-version.mjs` with the two functions above.
  - Add `define: { __TSJS_VERSION__: JSON.stringify(workspaceVersion()) }` to the options `moduleBuildOptions` returns, and to the top level of `vitest.config.ts`.
  - In `index.ts`, add `declare const __TSJS_VERSION__: string;` and replace line 19 with `const VERSION = __TSJS_VERSION__;`.
  - Add `"../../Cargo.toml"` and `"lib/workspace-version.mjs"` to the `rerun-if-changed` path list in `build.rs`, so a version change or a change to the reader rebuilds the bundle.
  - `vite.config.ts` stays unchanged, because `build-all.mjs` passes `configFile: false`.
- [ ] **Step 4: Run the tests and confirm they pass.**
      Run: `cd crates/trusted-server-js/lib && npx vitest run && npm run lint && npm run format`
      Then run: `cargo test --package trusted-server-js --target <host-triple> core_bundle`
      Expected: all pass. The filter runs `core_bundle_reports_the_workspace_version` and the four `bundle_set.rs` cases.
      Then check a prebuilt directory of the right version and a stale one, from the repository root. Each command builds its own directory.
      Run: `bundle_dir="$(mktemp -d)" && node crates/trusted-server-js/lib/build-all.mjs --out-dir "$bundle_dir" && TSJS_PREBUILT_DIR="$bundle_dir" cargo check-axum --locked`
      Expected: exit 0, as in the `test.yml` step at line 207.
      Then run: `stale_dir="$(mktemp -d)" && node crates/trusted-server-js/lib/build-all.mjs --out-dir "$stale_dir" && version="$(node -e "import('./crates/trusted-server-js/lib/workspace-version.mjs').then((m) => console.log(m.workspaceVersion()))")" && sed "s/\"$version\"/\"0.0.0-stale\"/g" "$stale_dir/tsjs-core.js" > "$stale_dir/core.tmp" && mv "$stale_dir/core.tmp" "$stale_dir/tsjs-core.js" && TSJS_PREBUILT_DIR="$stale_dir" cargo check-axum --locked`
      Expected: the build fails, and the panic names `TSJS_PREBUILT_DIR`, the stale directory and the workspace version.
- [ ] **Step 5: Document the check.** In `docs/guide/error-reference.md`, lines 703-704 add that the core bundle must also report the workspace version, so a prebuilt directory is rebuilt after every version change. The build script error table gets a row for `tsjs: TSJS_PREBUILT_DIR ... does not report the workspace version`: the bundles were built from another version, for example before a version bump, and `npm run build` from this tree rebuilds them.
      Run: `(cd docs && npm run format)`
      Expected: exit 0.
- [ ] **Step 6: Commit.**
      `git add crates/trusted-server-js docs/guide/error-reference.md && git commit -m "Build tsjs.version from the workspace version"`

### Task 3: Document the version policy and the interim release steps

**Files:**

- Create: `docs/guide/versioning.md`, `docs/guide/releasing.md`
- Modify: `docs/.vitepress/config.mts`, `CHANGELOG.md`

- [ ] **Step 1: Write `docs/guide/versioning.md`** for operators, with the topics the spec's Documentation section lists:
  - the four semver surfaces, and that the Rust crates are not among them.
  - the toolchain-minimum rule and the support rule.
  - the three kinds of version, with the order `1.2.0` < `1.2.1-dev` < `1.2.1` < `1.3.0-rc.1` < `1.3.0`.
  - how to deploy a release tag, a candidate or a commit SHA.
  - where to read the version: `ts --version`, `window.tsjs.version`, `CHANGELOG.md` and the GitHub releases.
  - that `v1.0.0`, `v1.1.0` and `v1.2.0` say `0.1.0`, and that `v1.1.0` and `v1.2.0` shipped breaking changes in minor releases.
- [ ] **Step 2: Write `docs/guide/releasing.md`** for maintainers. It holds the interim procedure from the spec's "Releases before Phase C", word for word in substance:
  - the `gh release create vV --target <squash SHA>` step, which creates the tag on GitHub only.
  - `git fetch origin tag vV`, then the `git show vV:Cargo.toml` check.
  - the candidate variant.
  - that the procedure ends when the tag rulesets go on.
- [ ] **Step 3: Add both pages to the sidebar.** In the `Operator` group of `docs/.vitepress/config.mts`, add `{ text: 'Versioning', link: '/guide/versioning' }` and `{ text: 'Releasing', link: '/guide/releasing' }` after the Release Verification entry.
- [ ] **Step 4: Add the changelog entry.** Under `## [Unreleased]`, add a `### Changed` item. It says that `main` now carries the next development version, that `ts --version` and `window.tsjs.version` report the workspace version, and that the version policy is in `docs/guide/versioning.md`.
- [ ] **Step 5: Run the docs format checks.**
      Run, from the repository root: `(cd docs && npm run format && npm run build) && docs/node_modules/.bin/prettier --config docs/.prettierrc --check CHANGELOG.md`
      Expected: exit 0.
- [ ] **Step 6: Commit.**
      `git add docs CHANGELOG.md && git commit -m "Document the version policy and interim release steps"`
- [ ] **Step 7: Run the domain lint on the committed lines.** It compares the merge base with `HEAD`, so it sees only committed lines.
      Run: `cargo run --manifest-path crates/trusted-server-cli/Cargo.toml --target <host-triple> --bin ts -- dev lint domains --changed-vs origin/main`
      Expected: exit 0. Fix any finding in a follow-up commit.
- [ ] **Step 8: Run the full CI gate list** in `CLAUDE.md`. This is the first `-dev` version through every gate.
      Expected: every gate passes.
- [ ] **Step 9: Check the vendor fields on a test service.** Deploy the PR's build to a Fastly test service with ID5 and DataDome configured against their test endpoints. Load a page twice with the same Edge Cookie. The ID5 lookup runs after the response and is skipped for a new EC (`crates/trusted-server-core/src/ec/app/lookups.rs:387`), so only the second load calls ID5. DataDome fails open, so a page that loads proves nothing.
      Expected, in the service log at info level:
  - `[datadome] protection decision=allowed api_status=200` (`protection.rs:560`), not `decision=failed_open` and no 4xx `api_status`.
  - `Identity lookup: provider=id5 outcome=found kept=1` after the second load (`crates/trusted-server-core/src/ec/coordinator/mod.rs:1791` on `ef67b65b`), not `outcome=http_error status=4xx` (`:1784`).
- [ ] **Step 10: If a vendor rejects the suffix,** send only the `X.Y.Z` part of `CARGO_PKG_VERSION` in that one field.
  - The field is `MODULE_VERSION` in `crates/trusted-server-core/src/integrations/datadome/protection.rs` or `INTEGRATION_VERSION` in `crates/trusted-server-identity-providers/src/id5.rs`.
  - Add a unit test that `1.2.1-dev` and `1.3.0-rc.1` give `1.2.1` and `1.3.0`.
  - Record the vendor's answer in the PR.
  - Commit with `git commit -am "Send only the release part of the version to <vendor>"`, then rerun step 8 and step 9.

  Skip this step when step 9 passes.

### Task 4: Repository settings

An org admin does this task, and it produces no code. Steps 1 to 4 can happen any time after PR A. Step 5 happens right before PR C merges, because the creation ruleset ends hand-made releases.

- [ ] **Step 1: Remove the `main` bypass actors.** The ruleset API replaces the whole ruleset, so save it first and check afterwards that only the bypass list changed.
      Run: `gh api repos/IABTechLab/trusted-server/rulesets/4270201 > main-ruleset-before.json`
      Then run: `jq '{name, target, enforcement, conditions, rules, bypass_actors: []}' main-ruleset-before.json | gh api -X PUT repos/IABTechLab/trusted-server/rulesets/4270201 --input -`
      Then run: `diff <(jq -S '{name, target, enforcement, conditions, rules}' main-ruleset-before.json) <(gh api repos/IABTechLab/trusted-server/rulesets/4270201 | jq -S '{name, target, enforcement, conditions, rules}') && gh api repos/IABTechLab/trusted-server/rulesets/4270201 --jq .bypass_actors`
      Expected: no diff output, then `[]`. The `code_quality` rule and the `dismissal_restriction` setting are unchanged.
- [ ] **Step 2: Create the release App.** Give it repository permissions contents (write) and pull requests (write), and install it on `IABTechLab/trusted-server` only. If EdgeZero's trial found that rebuilding a release branch needs the `workflows` permission, apply the fix the EdgeZero spec chose.
- [ ] **Step 3: Create the `release` environment.**
  - Create it with a custom branch policy: `printf '%s' '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}' | gh api -X PUT repos/IABTechLab/trusted-server/environments/release --input -`
  - Admit only `main`: `gh api -X POST repos/IABTechLab/trusted-server/environments/release/deployment-branch-policies -f name=main -f type=branch`
  - Add the environment variable: `gh variable set RELEASE_APP_CLIENT_ID --env release --body <App client ID>`.
  - Add the environment secret: `gh secret set RELEASE_APP_PRIVATE_KEY --env release < <key file>`.

  Verify: `gh api repos/IABTechLab/trusted-server/environments/release/deployment-branch-policies --jq '.branch_policies[].name'` prints only `main`.

- [ ] **Step 4: Apply the unattributed-changes result.** Change nothing if EdgeZero's fork trial found that the App's PRs need one approval. If they need two, turn the setting off from a fresh copy of the ruleset, so step 1's empty bypass list is kept:
      Run: `gh api repos/IABTechLab/trusted-server/rulesets/4270201 > main-ruleset-step4.json`
      Then run: `jq '{name, target, enforcement, conditions, bypass_actors, rules: [.rules[] | if .type == "pull_request" then .parameters.require_extra_approval_for_unattributed_changes = false else . end]}' main-ruleset-step4.json | gh api -X PUT repos/IABTechLab/trusted-server/rulesets/4270201 --input -`
      Then run: `gh api repos/IABTechLab/trusted-server/rulesets/4270201 --jq '[.bypass_actors, (.rules[] | select(.type == "pull_request") | .parameters.require_extra_approval_for_unattributed_changes)]'`
      Expected: `[[],false]`.
- [ ] **Step 5: Add the two tag rulesets,** right before PR C merges. First check that `main` follows the newest release, because hand-made tags end here.
      Run: the newest-release-tag command from Global Constraints, then `git fetch origin main && git show origin/main:Cargo.toml | grep -m1 '^version'`.
      Expected: `main`'s version sorts above that tag, such as `1.2.1-dev` after `v1.2.0`. If it doesn't, realign `main` first (Global Constraints).
      Run: `printf '%s' '{"name":"Release tag creation","target":"tag","enforcement":"active","conditions":{"ref_name":{"include":["refs/tags/v*"],"exclude":[]}},"rules":[{"type":"creation"}],"bypass_actors":[{"actor_type":"Integration","actor_id":<App ID>,"bypass_mode":"always"}]}' | gh api -X POST repos/IABTechLab/trusted-server/rulesets --input -`
      Then run: `printf '%s' '{"name":"Release tags are permanent","target":"tag","enforcement":"active","conditions":{"ref_name":{"include":["refs/tags/v*"],"exclude":[]}},"rules":[{"type":"update"},{"type":"deletion"}],"bypass_actors":[]}' | gh api -X POST repos/IABTechLab/trusted-server/rulesets --input -`
      Verify: `gh api repos/IABTechLab/trusted-server/rulesets --jq '.[] | select(.target == "tag") | .id' | xargs -I{} gh api repos/IABTechLab/trusted-server/rulesets/{} --jq '{name, enforcement, include: .conditions.ref_name.include, rules: [.rules[].type], bypass: [.bypass_actors[] | .actor_type + ":" + (.actor_id | tostring)]}'`
      Expected: both rulesets, `enforcement: "active"`, include `["refs/tags/v*"]`. Creation has `["creation"]` with one `Integration:<App ID>` bypass, and the other has `["update","deletion"]` with no bypass.

### Task 5: Move the EdgeZero pins to `vA.B.C`

This is PR B. It starts once EdgeZero has tagged `vA.B.C`, its first release through its process.

**Files:**

- Modify:
  - `Cargo.toml:63-70`, all eight `edgezero-*` dependencies.
  - the exact `bytes`, `fastly` and `worker` pins, at `Cargo.toml:51`, `:75` and `:137` on `ef67b65b`.
  - `Cargo.lock`.
  - `docs/guide/edgezero.md:11-15`. "all six EdgeZero crates" becomes "all eight". The tag and SHA (`v1.0.0`, `cfcbfd2f…`, already stale against the `v1.1.0` pins) become `vA.B.C` and its commit. The sentence that calls the pinned tag the squash merge of EdgeZero's `rc/identity` branch (pull request 495) goes, or becomes a plain description of `vA.B.C`.
  - any code the upgrade needs.

- [ ] **Step 1: Change the `tag` of every `edgezero-*` dependency to `"vA.B.C"`.** On 2026-12-23 they say `v1.1.0`. Set `bytes`, `fastly` and `worker` to the `=` requirements EdgeZero's `Cargo.toml` declares at `vA.B.C`, as the comment at `Cargo.toml:49-50` asks. Then run `cargo update --workspace`.
- [ ] **Step 2: Fix `docs/guide/edgezero.md:11-15`,** and fix whatever the upgrade breaks, following the `vA.B.C` changelog in EdgeZero.
- [ ] **Step 3: Commit,** adding new files the upgrade created as well as changed ones.
      `git add -A Cargo.toml Cargo.lock crates docs && git commit -m "Move the EdgeZero pins to vA.B.C"`
- [ ] **Step 4: Run the full CI gate list** in `CLAUDE.md`, after the commit, so the domain lint sees the changed lines. Expected: every gate passes.

### Task 6: Publisher tag pattern and changelog notes

**Files:**

- Modify: `scripts/release/publish.mjs`, `.github/workflows/release.yml` (the publisher's sparse checkout), `.github/workflows/release-build.yml:32` (the tag error text) and `scripts/release/phase1.test.mjs`

**Interfaces:**

- Produces:
  - `semverTag` becomes `/^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-rc\.([1-9]\d*))?$/`. `isReleaseTag` keeps its name. A prerelease is still `version[4] !== undefined`.
  - `changelogSection(changelog: string, tag: string): string`:
    - for `vX.Y.Z` it returns the trimmed body under `## [X.Y.Z]`, up to the next `## [`.
    - for a candidate it returns the body under `## [Unreleased]`.
    - when the heading is missing it throws `Error('CHANGELOG.md has no [<heading>] section')`.
  - `releaseNotes(repo: string, tag: string, changelog: string): string` returns `changelogSection(...)`, a blank line, then the filled template.
  - `publish()` gains a `changelog` option, the changelog text, next to its other injected dependencies (`publish.mjs:54-63`). Tests pass a fixture.
    - The entry point (`publish({ env: process.env })`) passes `changelog: fs.readFileSync(new URL('../../CHANGELOG.md', import.meta.url), 'utf8')`, the file in the publisher checkout.
    - `publish()` computes the notes right after its tag check (`publish.mjs:70-72`) and before it lists releases. A malformed tag still fails on the tag, and a missing section creates nothing.

- [ ] **Step 1: Write the failing tests** in `phase1.test.mjs`.
  - Add `release notes start with the tag's changelog section`. The fixture is `## [Unreleased]\n\n- Unreleased entry\n\n## [1.2.3] - 2026-12-19\n\n- Released entry\n\n## [1.2.2] - 2026-12-01\n\n- Old entry\n`.
    - For `v1.2.3`, the body starts with `- Released entry`, and contains neither `Unreleased entry` nor `Old entry`.
    - For `v1.2.4-rc.1`, the body starts with `- Unreleased entry`.
    - For `v9.9.9`, `releaseNotes` throws `/no \[9\.9\.9\] section/`.
  - In `release notes link to the guide at the tag and carry no commands`, pass the fixture as the third argument.
  - In `build checks refuse a tag the publisher would reject`, add `['v1.2.3-beta.1', 1]`, `['v1.2.3-rc.0', 1]` and `['v01.2.3', 1]`.
  - In the publication test, define `publicationChangelog = '## [Unreleased]\n\n- Unreleased entry\n\n## [1.0.0] - 2026-12-19\n\n- Released entry\n'`. It covers both valid tags the modes use: the candidate `v0.0.1-rc.1` reads `[Unreleased]`, and `stable`'s `v1.0.0` reads `[1.0.0]`. The modes with malformed tags (`v1.0.0+build-1`, `v01.0.0`, `v1.0`) fail at the tag check before any notes are built.
    - Every `publish()` call passes it as `changelog`, the failure modes included, so no mode fails on a missing changelog before reaching the failure it tests. The expected body comes from `releaseNotes('example/project', tag, publicationChangelog)`.
    - add `missing-changelog-section`, the one mode that passes `changelog: '# Changelog\n'` instead. It expects rejection matching `/no \[/`, with no release-list or create request.
    - change the `v0.0.0-example` fixture tag to `v0.0.1-rc.1`.
  - In `build checks refuse a tag the publisher would reject`, also assert that the step's error text names `vMAJOR.MINOR.PATCH or vMAJOR.MINOR.PATCH-rc.N`.
  - In the sparse-checkout assertion (lines 140-148), add `'CHANGELOG.md'` to the expected list.
- [ ] **Step 2: Run the tests and confirm they fail.**
      Run: `node --test scripts/release/phase1.test.mjs`
      Expected: the new and changed cases fail.
- [ ] **Step 3: Implement** the pattern, `changelogSection`, the new `releaseNotes` signature, the `changelog` option and the notes order in `publish()`, and `CHANGELOG.md` in the `release.yml` sparse checkout. Change the error text at `release-build.yml:32` to `Release tags must be vMAJOR.MINOR.PATCH or vMAJOR.MINOR.PATCH-rc.N`.
- [ ] **Step 4: Run the release producer gate.**
      Run: `node --test scripts/release/phase1.test.mjs && shellcheck scripts/release/phase1-build.sh`
      Expected: both exit 0.
- [ ] **Step 5: Commit.**
      `git add scripts/release .github/workflows/release.yml .github/workflows/release-build.yml && git commit -m "Narrow release tags and start release notes with the changelog"`

### Task 7: Release workflows and the tag check

**Files:**

- Create: `.github/workflows/release-prepare.yml`, `.github/workflows/release-finish.yml`
- Modify: `.github/workflows/release-build.yml` (the `checks` job) and `scripts/release/phase1.test.mjs`

**Interfaces:**

- Consumes:
  - EdgeZero's `open-release-pr` (inputs `bump`, `prerelease`, `github-token`).
  - EdgeZero's `finish-release` (inputs `github-token`, `create-release`).
  - EdgeZero's `verify-release-tag` (input `tag`, default `github.ref_name`).

  All three come from the EdgeZero spec's actions table, at the SHA of `vA.B.C`.

- [ ] **Step 1: Write the failing tests** in `phase1.test.mjs`.
  - Extend the pin rule at lines 153-159 to `release-build.yml`, `release.yml`, `release-prepare.yml` and `release-finish.yml`. Each `uses:` line must match `/uses: actions\/[\w-]+@v\d+$/` or `/uses: IABTechLab\/edgezero\/\.github\/actions\/[\w-]+@[0-9a-f]{40} # (v\d+\.\d+\.\d+)$/`. The captured tag must equal the `tag` of `edgezero-core` in `Cargo.toml`, and all EdgeZero references must share one SHA.
  - Add `release workflows mint the App token only on main in the release environment`. Both new workflows must contain:
    - `environment: release`
    - `if: github.ref == 'refs/heads/main'`
    - `persist-credentials: false`
    - `client-id: ${{ vars.RELEASE_APP_CLIENT_ID }}`
    - `private-key: ${{ secrets.RELEASE_APP_PRIVATE_KEY }}`
    - `permission-contents: write`
    - `permission-pull-requests: write`
    - `cancel-in-progress: false`
    - top-level `permissions` of `contents: read`

    Each workflow has its own requirements:
    - `release-prepare.yml` has `workflow_dispatch`, a `bump` input of `type: choice` with options `patch`, `minor` and `major`, and a `prerelease` input of `type: boolean` with `default: false`.
    - `release-finish.yml` runs on `push` to `main` with `paths` containing `Cargo.toml`, and has exactly `create-release: ${{ vars.RELEASE_PUBLICATION_ENABLED != 'true' }}`.

  - Add `the checks job verifies the tag against Cargo.toml before the other tag checks`. In `release-build.yml`, the `verify-release-tag` step has `if: startsWith(github.ref, 'refs/tags/v')` and comes before `Refuse non-SemVer release tags`.

- [ ] **Step 2: Run them and confirm they fail.**
      Run: `node --test scripts/release/phase1.test.mjs`
- [ ] **Step 3: Write the two workflows and the `checks` step** as the spec's Phase C describes:
  - concurrency groups `release-prepare` and `release-finish`.
  - `actions/create-github-app-token` at its current major tag.
  - Rust installed from `rust-toolchain.toml` the way `release-build.yml` installs it.
  - no Node.
- [ ] **Step 4: Run the checks.**
      Run: `node --test scripts/release/phase1.test.mjs && node scripts/check-ci-node-pin.mjs`
      If `actionlint` is installed, also run `actionlint .github/workflows/release-prepare.yml .github/workflows/release-finish.yml .github/workflows/release-build.yml`.
      Expected: all exit 0.
- [ ] **Step 5: Commit.**
      `git add .github/workflows scripts/release && git commit -m "Cut releases with EdgeZero's release actions"`

### Task 8: Preview build

**Files:**

- Create: `.github/workflows/preview-build.yml`
- Modify: `scripts/release/phase1.test.mjs`

The preview build repeats the release build's `build` job rather than calling it. That leaves the release workflows and their tests untouched.

- [ ] **Step 1: Write the failing test** `preview build matches the release assets and never signs or publishes`:
  - `preview-build.yml` has `workflow_dispatch` and no other trigger.
  - Its `matrix` `asset` values equal the `asset` values in `release-build.yml`, in the same order.
  - It uploads each with `name: preview-${{ matrix.asset }}`.
  - It contains none of `id-token`, `attestations`, `attest`, `gh release`, `secrets.`, `environment:` or `needs:`.
  - Its `uses:` lines follow the `actions/<name>@v<N>` rule, and it runs `scripts/release/phase1-build.sh` with the same `env -i` wrapper as the release build.
- [ ] **Step 2: Run it and confirm it fails.**
      Run: `node --test scripts/release/phase1.test.mjs`
- [ ] **Step 3: Write `preview-build.yml`.** Copy the release build's `build` job with its matrix, and drop its `needs: checks`, since this workflow has no `checks` job. Set `permissions: contents: read`, and upload `release-assets/*` as `preview-${{ matrix.asset }}`, unconditionally, with `retention-days: 7`.
- [ ] **Step 4: Run the release producer gate and the Node pin guard.**
      Run: `node --test scripts/release/phase1.test.mjs && node scripts/check-ci-node-pin.mjs`
      Expected: both exit 0.
- [ ] **Step 5: Commit.**
      `git add .github/workflows/preview-build.yml scripts/release && git commit -m "Add a manual preview build for any branch"`

### Task 9: Release documentation for the action flow

**Files:**

- Modify: `docs/guide/release-verification.md`, `docs/guide/releasing.md`, `docs/guide/versioning.md`, `CHANGELOG.md`

- [ ] **Step 1: Update `release-verification.md`.** Line numbers are as of `f6dbce7`.
  - **Lines 61-62:** the tag rule names a release tag `vX.Y.Z` or a candidate tag `vX.Y.Z-rc.N`, instead of "a strict SemVer `v` tag".
  - **Lines 69-70 and 379-382:** a rehearsal uses a fresh candidate tag on a commit whose `Cargo.toml` says that version, never `v0.0.0-rehearsal.N`.
  - **Lines 288-293:** tags come only from `finish-release` on `main`. The sentence that leaves rc-branch tags to a maintainer's decision goes.
  - **The ruleset bullet (lines 393-398):** it names the two tag rulesets of Task 4 step 5 instead of one ruleset with a maintainers' team bypass.
  - **The `main` build bullet (lines 399-409):** it says that `finish-release` tags at merge, while that build is still running, and that turning publication on has to settle it (the spec's Follow-ups). The rc-branch rehearsal sentence goes.
  - **The branch bullet (lines 410-412):** it no longer tells a maintainer to push a commit before pushing its tag. It keeps that the `checks` job refuses a tagged commit that is on no branch.
  - **Unchanged:** the immutable-release precondition and every other publication precondition.
- [ ] **Step 2: Add the "what vouches for a tag" topic to `versioning.md`:**
  - the App-only creation ruleset.
  - the permanent-tags ruleset.
  - `verify-release-tag`.
  - once publication is on, the immutable release and the signed binaries described in `release-verification.md`.
- [ ] **Step 3: Rewrite `releasing.md`** for the action flow. Replace the interim procedure with these topics from the spec's Documentation section:
  - run `release-prepare.yml` with the size chosen from `[Unreleased]`.
  - cut a candidate.
  - rerun rather than pressing **Update branch**.
  - merge the bump PR first.
  - change the publication switch only between releases.
  - pin integration branches by commit SHA, and get their binaries from `preview-build.yml`. A branch cut before PR C merges `main` before it can run it.
  - for recovery, link to EdgeZero's `release-actions.md` at `vA.B.C`.
- [ ] **Step 4: Add an `[Unreleased]` entry** for the release workflows and the preview build.
- [ ] **Step 5: Run the gates.**
      Run, from the repository root: `node --test scripts/release/phase1.test.mjs && (cd docs && npm run format && npm run build)`. The Node suite syntax-checks the guide's verification block with `bash -n`.
      Expected: exit 0.
- [ ] **Step 6: Commit.**
      `git add docs CHANGELOG.md && git commit -m "Document releases through the release actions"`
- [ ] **Step 7: Run the domain lint on the committed lines,** as in Task 3 step 7. Expected: exit 0.
- [ ] **Step 8: Run the full CI gate list** in `CLAUDE.md`. Expected: every gate passes.

### Task 10: The first release through the process

This task runs on `IABTechLab/trusted-server` after PR C merges and Task 4 step 5 is done. It produces no code. Record each result in a comment on PR C.

- [ ] **Step 1: Cut a candidate.** Read `[Unreleased]`, choose the size against the four surfaces, and dispatch `release-prepare.yml` with that choice and `prerelease` set.
      Expected:
  - `Release vX.Y.Z-rc.1` opens, and its required checks start without an approval.
  - The number of approvals it needs is recorded, and so is whether the `main` ruleset's code quality rule reports on it.
- [ ] **Step 2: Merge it.**
      Expected:
  - `git ls-remote --tags origin vX.Y.Z-rc.1` points at the squash commit, and `gh api repos/IABTechLab/trusted-server/git/ref/tags/vX.Y.Z-rc.1 --jq .object.type` prints `commit`.
  - The tag run of `release.yml` passes all four tag checks in `checks`.
  - `gh release view vX.Y.Z-rc.1 --json isPrerelease,body` shows a prerelease whose body is the `[Unreleased]` section, and the publisher job is skipped.
  - `Start <X.Y.(Z+1)>-dev development` opens, and the approvals it needs are recorded.
- [ ] **Step 3: Merge the bump PR,** then cut the release the same way without `prerelease`. If `main` changes a file under `.github/workflows/` while the release PR waits, dispatch `release-prepare.yml` again and record whether the App's push of the rebuilt branch succeeds.
- [ ] **Step 4: Merge the release and its bump PR.** `gh release view vX.Y.Z` shows a release, not a prerelease, whose body starts with the `[X.Y.Z]` section.
- [ ] **Step 5: Run a preview build.** `preview-build.yml` is now on the default branch. Push a throwaway branch from `main`, then dispatch the workflow on it: `gh workflow run preview-build.yml --ref <branch>`.
      Expected:
  - `gh run view <run id> --json jobs` shows four successful build jobs.
  - `gh api repos/IABTechLab/trusted-server/actions/runs/<run id>/artifacts --jq '[.artifacts[].name]'` lists exactly the four `preview-<asset>` names.
  - `gh run download <run id> -n preview-trusted-server-fastly.wasm -D preview`, then `gh api "repos/IABTechLab/trusted-server/attestations/sha256:$(sha256sum preview/trusted-server-fastly.wasm | cut -d' ' -f1)"` finds no attestation. Use the digest of the downloaded wasm, not the artifact zip's `digest`, which nothing ever attests.

  Delete the branch afterwards.

- [ ] **Step 6: Close the issue** with a comment that names the tag and its commit.
