# Release Versioning Adoption Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Release Trusted Server from GitHub's Releases page, with EdgeZero's `finish-release` moving `main` to the next `-dev` version and cutting the changelog after each tag, and with every tag checked against the previous one.

**Architecture:**

- **Phase A** moves `main` to `1.2.1-dev` after `v1.2.0`, labels what `v1.2.0` shipped as `[1.2.0]`, and builds `window.tsjs.version` from the workspace version.
- **Phase B** is repository settings.
- **Phase C** does three things:
  - adds `release-finish.yml`, whose tag-push job starts a `finish` job on `main` that calls EdgeZero's `finish-release`.
  - adds `verify-release-tag` to the release build.
  - narrows the tag pattern and adds a preview build for integration branches.

The EdgeZero actions are pinned by the full SHA of the EdgeZero tag the crates use. A build of a tag reports the development version its tree says. Nothing rewrites the version in a build.

**Tech Stack:** Cargo, GitHub Actions, EdgeZero's composite release actions, Bash release scripts and their shell tests, Vite and vitest for `trusted-server-js`, VitePress for the docs.

**Spec:** `docs/superpowers/specs/2026-12-19-release-versioning-adoption-design.md`. It cites [IABTechLab/edgezero#585](https://github.com/IABTechLab/edgezero/pull/585) at `01b8996c` as "the EdgeZero spec".

**Delivery:**

- **PR A, now:** Tasks 1 to 3.
- **Settings:** Task 4, done by an org admin, any time.
- **PR B:** Task 5, after EdgeZero's first release after #585 merges, called `vA.B.C` below.
- **PR C:** Tasks 6 to 9, after PR B and Task 4.
- **The first release:** Task 10, after PR C.

Each PR says "Part of #1903", and none uses a closing keyword. The last step of Task 10 closes #1903.

## Global Constraints

- **Versions and tags:**
  - a release version is `X.Y.Z`, a candidate is `X.Y.Z-rc.N` with `N` from 1 and no leading zeros, and a development version is `X.Y.Z-dev`.
  - a tag is `v` plus a release or candidate version, lightweight, on a commit on `main`.
  - a tag must be one of the next versions after the newest tag, as the EdgeZero spec defines them (lines 122-126).
- **The first development version follows spec decision 8:** `X.Y.(Z+1)-dev` after the newest release tag, which is `1.2.1-dev` after `v1.2.0`. Task 1 step 0 prints the newest release tag with `git ls-remote --tags --refs --sort=-v:refname origin | sed 's#.*refs/tags/##' | grep -Ex 'v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)' | head -1`. If it prints a newer tag, Task 1 uses the version, changelog section and date that tag gives.
- **No build rewrites the version.** `Cargo.toml`, `Cargo.lock` and `edgezero.toml` reach every build as committed (spec decision 2).
- **Action pins:**
  - `actions/*` references are pinned by major tag, `@v<N>`, except in `release-finish.yml`'s `finish` job. That job holds the App's key, so every action in it is pinned by full SHA with its tag in a comment, as EdgeZero pins its own.
  - EdgeZero action references are `IABTechLab/edgezero/.github/actions/<name>@<40 hex characters> # vA.B.C`, where `vA.B.C` equals the `tag` of every `edgezero-*` dependency in `Cargo.toml`.
- **Workflows:**
  - checkouts use `persist-credentials: false`.
  - inputs and tag names reach scripts through `env:`, never interpolated into `run:`.
  - every job sets `timeout-minutes`. `scripts/check-ci-concurrency.sh` checks only PR-triggered workflows, so the workflow tests in Tasks 7 and 8 check it for the new ones.
- **These version strings stay as they are:** `crates/trusted-server-js/lib/package.json`, the `[app] version` in `edgezero.toml`, `axum.toml` and `cloudflare.toml`, the `[application] version` in `spin.toml`, and test fixtures.
- **Docs and examples** use only example values, such as `example.com` hosts and `example/project` repositories. Docs pass Prettier with `docs/.prettierrc`.
- **Writing rules:**
  - no em dashes in code comments or test titles.
  - commits use sentence case and imperative mood, with no `Co-Authored-By` trailer and no AI byline. The same goes for PR bodies.

## Review Focus

1. **A tsjs build with no readable workspace `Cargo.toml`,** for example a bundle built from a copied `lib` directory. It must fail and name the path, never ship `undefined` or an empty version. Owner: Task 2.
2. **A publication whose changelog has no `[Unreleased]` section, or an empty one.** It must fail before it lists or creates anything, not publish empty notes. Owner: Task 6.
3. **Tags this flow never accepts,** such as `v1.3.0-beta.1`, `v1.3.0-rc.0` and `v01.3.0`. The build checks must refuse them before signing. Owner: Task 6.
4. **A tag name that reaches a shell.** Git allows `$`, `(` and `;` in tag names. The `start` job must pass the tag to `gh workflow run` through `env:`, never through `${{ }}` in `run:`. Owner: Task 7.
5. **A preview build that drifts from the release build,** with a missing asset or one the release doesn't save. Its assets must stay equal to the release build's. Owner: Task 8.

---

### Task 1: Move `main` to `1.2.1-dev` and label `[1.2.0]`

**Files:**

- Modify: `Cargo.toml:38`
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
- [ ] **Step 5: Label what `v1.2.0` shipped.**
  - Under `## [Unreleased]`, keep only the entries that are not under `[Unreleased]` in `git show v1.2.0:CHANGELOG.md`.
  - Move the rest, with their `###` headings, to a new `## [1.2.0] - 2026-12-23` section below it.
  - Change the `[Unreleased]:` definition to `https://github.com/IABTechLab/trusted-server/compare/v1.2.0...HEAD`, and add `[1.2.0]: https://github.com/IABTechLab/trusted-server/compare/v1.1.0...v1.2.0` above `[1.1.0]:`.

  Run: `diff <(git show v1.2.0:CHANGELOG.md | awk '/^## \[Unreleased\]/{f=1; next} /^## \[/{f=0} f') <(awk '/^## \[1\.2\.0\]/{f=1; next} /^## \[/{f=0} f' CHANGELOG.md)`
  Then run: `diff <(git show HEAD:CHANGELOG.md | grep -v -e '^#' -e '^\[' -e '^$' | LC_ALL=C sort) <(grep -v -e '^#' -e '^\[' -e '^$' CHANGELOG.md | LC_ALL=C sort)`
  Then run: `grep -E '^\[(Unreleased|1\.2\.0)\]:' CHANGELOG.md`
  Expected: the first two print nothing, so `[1.2.0]` holds exactly what `v1.2.0` shipped and no entry was dropped or added. The third prints the two new definitions.

- [ ] **Step 6: Commit.**
      `git add Cargo.toml Cargo.lock CHANGELOG.md && git commit -m "Move main to 1.2.1-dev and label the 1.2.0 changelog"`

### Task 2: Build `window.tsjs.version` from the workspace version

**Files:**

- Create:
  - `crates/trusted-server-js/lib/workspace-version.mjs`
  - `crates/trusted-server-js/lib/test/workspace-version.test.mjs`
- Modify:
  - `crates/trusted-server-js/lib/build-module-options.mjs`
  - `crates/trusted-server-js/lib/vitest.config.ts`
  - `crates/trusted-server-js/lib/src/core/index.ts:19`
  - `crates/trusted-server-js/build.rs`: its `rerun-if-changed` list and its `TSJS_PREBUILT_DIR` branch.
  - `crates/trusted-server-js/build/bundle_set.rs`: a new check and its tests.
  - `crates/trusted-server-js/lib/test/core/index.test.ts:25`
  - `crates/trusted-server-js/tests/release_prebuilt.rs`, the build-script tests that CI runs with `--test release_prebuilt` (`test.yml:273`).
  - `crates/trusted-server-js/src/bundle.rs`: its test module.
  - `docs/guide/error-reference.md`: its `TSJS_PREBUILT_DIR` paragraph and the build script error table.

**Interfaces:**

- Produces:
  - `parseWorkspaceVersion(cargoToml: string): string` returns the `version` under `[workspace.package]`. It tracks section headers line by line, so a `version` key in any other section never counts. Without one it throws `Error('no [workspace.package] version in Cargo.toml')`.
  - `workspaceVersion(cargoTomlPath = <repository root>/Cargo.toml): string` reads that file and parses it. The default path resolves from the module's own directory as `../../../Cargo.toml`. When the file is missing it throws an error that names the path.
  - The build-time constant `__TSJS_VERSION__`, a string, is set through Vite's and vitest's `define` to `JSON.stringify(workspaceVersion())`.
  - `check_core_bundle_version(core_bundle: &str, version: &str) -> Result<(), String>` in `build/bundle_set.rs`, which stays `std`-only. It returns `Ok(())` when `core_bundle` contains `version` in double quotes, the marker the `bundle.rs` test checks. Otherwise it returns `Err` with a message that names the expected version, such as `core bundle does not report the workspace version "1.2.1-dev"`.
  - In `build.rs`, when a `TSJS_PREBUILT_DIR` was used, the check runs after `validate_bundle_dir` (`build.rs:115`), which runs after the prebuilt branch (`:97-113`) has copied the bundles. It reads `tsjs-core.js` from that private copy and calls `check_core_bundle_version` with `env::var("CARGO_PKG_VERSION")`, before `write_module_table` (`:122`), so a rejected directory writes no `tsjs_modules.rs`. An `Err` panics with `tsjs: TSJS_PREBUILT_DIR <directory>: <message>. Rebuild the bundles from this tree with npm run build.`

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
  - `release_prebuilt.rs`, whose `Fixture::command()` runs the real build script with a cleared environment:
    - `command()` sets `CARGO_PKG_VERSION` to `env!("CARGO_PKG_VERSION")`, as Cargo does for a real build script.
    - the fixture's prebuilt core bundle becomes `console.log("<that version>");`, so `development_prebuilt_ignores_unrelated_entries` still succeeds.
    - add `development_prebuilt_from_another_version_is_rejected`: the core bundle says `"0.0.0-stale"`, and `rejected()` sees a diagnostic containing `does not report the workspace version`. Like `development_prebuilt_ignores_unrelated_entries`, it calls `.env_remove("TRUSTED_SERVER__RELEASE_BUILD")`, because `command()` sets it and the release branch refuses `TSJS_PREBUILT_DIR` (`build.rs:74-78`) before the version check could run.
- [ ] **Step 2: Run the tests and confirm they fail.**
      Run: `cd crates/trusted-server-js/lib && npx vitest run test/workspace-version.test.mjs test/core/index.test.ts`
      Expected: failures, because the module is missing and `api.version` is `0.1.0`.
- [ ] **Step 3: Implement.**
  - Write `workspace-version.mjs` with the two functions above.
  - Add `define: { __TSJS_VERSION__: JSON.stringify(workspaceVersion()) }` to the options `moduleBuildOptions` returns, and to the top level of `vitest.config.ts`.
  - In `index.ts`, add `declare const __TSJS_VERSION__: string;` and replace line 19 with `const VERSION = __TSJS_VERSION__;`.
  - Add `"lib/workspace-version.mjs"` to the `rerun-if-changed` path list in `build.rs`, so a change to the reader rebuilds the bundle. A version change already reruns the build script, because Cargo's build directory hash includes the package version. Watching the root `Cargo.toml` would rerun the npm build on every edit to it, Dependabot's included.
  - Add the `TSJS_PREBUILT_DIR` check above.
  - `vite.config.ts` stays unchanged, because `build-all.mjs` passes `configFile: false`.
- [ ] **Step 4: Run the tests and confirm they pass.**
      Run: `cd crates/trusted-server-js/lib && npx vitest run && npm run lint && npm run format`
      Then run: `cargo test --package trusted-server-js --target <host-triple> core_bundle`
      Then run: `cargo test --package trusted-server-js --target <host-triple> --locked --test release_prebuilt`, as `test.yml:273` does.
      Expected: all pass. The filter runs `core_bundle_reports_the_workspace_version` and the four `bundle_set.rs` cases, and the second command runs every `release_prebuilt.rs` case, the new one included.
      Then check a prebuilt directory of the right version and a stale one, from the repository root. Each command builds its own directory.
      Run: `bundle_dir="$(mktemp -d)" && node crates/trusted-server-js/lib/build-all.mjs --out-dir "$bundle_dir" && TSJS_PREBUILT_DIR="$bundle_dir" cargo check-axum --locked`
      Expected: exit 0, as in the `test.yml` step that builds its bundles from the tree.
      Then run: `stale_dir="$(mktemp -d)" && node crates/trusted-server-js/lib/build-all.mjs --out-dir "$stale_dir" && version="$(node -e "import('./crates/trusted-server-js/lib/workspace-version.mjs').then((m) => console.log(m.workspaceVersion()))")" && sed "s/\"$version\"/\"0.0.0-stale\"/g" "$stale_dir/tsjs-core.js" > "$stale_dir/core.tmp" && mv "$stale_dir/core.tmp" "$stale_dir/tsjs-core.js" && TSJS_PREBUILT_DIR="$stale_dir" cargo check-axum --locked`
      Expected: the build fails, and the panic names `TSJS_PREBUILT_DIR`, the stale directory and the workspace version.
- [ ] **Step 5: Document the check.** In `docs/guide/error-reference.md`, the `TSJS_PREBUILT_DIR` paragraph adds that the core bundle must also report the workspace version, so a prebuilt directory is rebuilt after every version change. The build script error table gets a row for `tsjs: TSJS_PREBUILT_DIR ... does not report the workspace version`: the bundles were built from another version, for example before a `Finish` commit, and `npm run build` from this tree rebuilds them.
      Run: `(cd docs && npm run format)`
      Expected: exit 0.
- [ ] **Step 6: Commit.**
      `git add crates/trusted-server-js docs/guide/error-reference.md && git commit -m "Build tsjs.version from the workspace version"`

### Task 3: Document the version policy and the interim release steps

**Files:**

- Create: `docs/guide/versioning.md`, `docs/guide/releasing.md`
- Modify: `docs/.vitepress/config.mts`, `CHANGELOG.md`

- [ ] **Step 1: Write `docs/guide/versioning.md`** for operators, with the topics the spec's Documentation section lists for Phase A:
  - the four semver surfaces, and that the Rust crates are not among them.
  - the toolchain-minimum rule and the support rule.
  - the three kinds of version, with the order `1.2.0` < `1.2.1-dev` < `1.2.1` < `1.3.0-rc.1` < `1.3.0`.
  - that a tag's code says the development version before it. So a build of `v1.3.0` reports `1.2.1-dev` in `ts --version`, `window.tsjs.version` and the vendor fields, a local build shows `source=v1.3.0` and the same value in `x-ts-version`, and a release build shows its source commit there.
  - how to deploy a release tag, a candidate or a commit SHA.
  - where to read what a version holds: `CHANGELOG.md` and the GitHub releases.
  - that `v1.0.0`, `v1.1.0` and `v1.2.0` say `0.1.0`, and that `v1.1.0` and `v1.2.0` shipped breaking changes in minor releases.
- [ ] **Step 2: Write `docs/guide/releasing.md`** for maintainers. It holds the spec's "Releases before Phase C", in substance:
  - choose `patch`, `minor` or `major` from `[Unreleased]`, and compute the next tag from the newest one.
  - publish it from the Releases page, targeting `main`'s current tip, so the tag's `[Unreleased]` matches the tip's.
  - open and merge the `Finish v<V>` PR: the next `-dev` version when it is higher, `Cargo.lock`, and for a release the cut `[V]` section and link definitions.
  - the candidate variant, with "Set as a pre-release" and a version-only PR.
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
- [ ] **Step 9: Check the vendor fields on a test service.** Deploy the PR's build to a Fastly test service with ID5 and DataDome configured against their test endpoints. Load a page twice with the same Edge Cookie. The ID5 lookup runs after the response and is skipped for a new EC (`after_response_lookups_allowed` in `crates/trusted-server-core/src/ec/after_response.rs`), so only the second load calls ID5. DataDome fails open, so a page that loads proves nothing.
      Expected, in the service log at info level:
  - `[datadome] protection decision=allowed api_status=200`, not `decision=failed_open` and no 4xx `api_status`.
  - `Identity lookup: provider=id5 outcome=found kept=1` after the second load, not `outcome=http_error status=4xx`. Both come from `log_outcome` in `crates/trusted-server-core/src/ec/coordinator/mod.rs`.
- [ ] **Step 10: If a vendor rejects the suffix,** send only the `X.Y.Z` part of `CARGO_PKG_VERSION` in that one field.
  - The field is `MODULE_VERSION` in `crates/trusted-server-core/src/integrations/datadome/protection.rs` or `INTEGRATION_VERSION` in `crates/trusted-server-identity-providers/src/id5.rs`.
  - Add a unit test that `1.2.1-dev` and `1.3.1-dev` give `1.2.1` and `1.3.1`.
  - Record the vendor's answer in the PR.
  - Commit with `git commit -am "Send only the release part of the version to <vendor>"`, then rerun step 8 and step 9.

  Skip this step when step 9 passes.

### Task 4: Repository settings

An org admin does this task, and it produces no code. Step 1 comes before step 2. The rest can happen in any order, any time before PR C merges.

- [ ] **Step 1: Create the release App.** Give it the repository permission Contents, read and write, and no other, and install it on `IABTechLab/trusted-server` only. Note its App ID and client ID.
- [ ] **Step 2: Make the App the `main` ruleset's only bypass actor.** The ruleset API replaces the whole ruleset, so save it first and check afterwards that only the bypass list changed.
      Run: `gh api repos/IABTechLab/trusted-server/rulesets/4270201 > main-ruleset-before.json`
      Then run: `jq --argjson app <App ID> '{name, target, enforcement, conditions, rules, bypass_actors: [{actor_type: "Integration", actor_id: $app, bypass_mode: "always"}]}' main-ruleset-before.json | gh api -X PUT repos/IABTechLab/trusted-server/rulesets/4270201 --input -`
      Then run: `diff <(jq -S '{name, target, enforcement, conditions, rules}' main-ruleset-before.json) <(gh api repos/IABTechLab/trusted-server/rulesets/4270201 | jq -S '{name, target, enforcement, conditions, rules}') && gh api repos/IABTechLab/trusted-server/rulesets/4270201 --jq '[.bypass_actors[] | .actor_type + ":" + (.actor_id | tostring) + ":" + .bypass_mode]'`
      Expected: no diff output, then `["Integration:<App ID>:always"]`. The `code_quality` rule and the `dismissal_restriction` setting are unchanged.
- [ ] **Step 3: Create the `release` environment.**
  - Create it with a custom branch policy: `printf '%s' '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}' | gh api -X PUT repos/IABTechLab/trusted-server/environments/release --input -`
  - Admit only `main`: `gh api -X POST repos/IABTechLab/trusted-server/environments/release/deployment-branch-policies -f name=main -f type=branch`
  - Add the environment variable: `gh variable set RELEASE_APP_CLIENT_ID --env release --body <App client ID>`.
  - Add the environment secret: `gh secret set RELEASE_APP_PRIVATE_KEY --env release < <key file>`.

  Verify: `gh api repos/IABTechLab/trusted-server/environments/release/deployment-branch-policies --jq '.branch_policies[].name'` prints only `main`.

- [ ] **Step 4: Add the tag ruleset.**
      Run: `printf '%s' '{"name":"Release tags are permanent","target":"tag","enforcement":"active","conditions":{"ref_name":{"include":["refs/tags/v*"],"exclude":[]}},"rules":[{"type":"update"},{"type":"deletion"}],"bypass_actors":[{"actor_type":"RepositoryRole","actor_id":5,"bypass_mode":"always"}]}' | gh api -X POST repos/IABTechLab/trusted-server/rulesets --input -`
      Verify: `gh api repos/IABTechLab/trusted-server/rulesets --jq '.[] | select(.target == "tag") | .id' | xargs -I{} gh api repos/IABTechLab/trusted-server/rulesets/{} --jq '{name, enforcement, include: .conditions.ref_name.include, rules: [.rules[].type], bypass: [.bypass_actors[] | .actor_type + ":" + (.actor_id | tostring)]}'`
      Expected: one ruleset, `enforcement: "active"`, include `["refs/tags/v*"]`, rules `["update","deletion"]`, bypass `["RepositoryRole:5"]`. Role 5 is the repository admin role, as on the `main` ruleset today.

### Task 5: Move the EdgeZero pins to `vA.B.C`

This is PR B. It starts once EdgeZero has tagged `vA.B.C`, its first release after #585 merges, which is the first tag that contains the actions.

**Files:**

- Modify:
  - `Cargo.toml:64-71`, all eight `edgezero-*` dependencies.
  - the exact `bytes`, `fastly` and `worker` pins that the comment at `Cargo.toml:50-51` names.
  - `Cargo.lock`.
  - `docs/guide/edgezero.md:11-15`:
    - "all six EdgeZero crates" becomes "all eight".
    - the tag and SHA (`v1.0.0`, `cfcbfd2f…`, already stale against the `v1.1.0` pins) become `vA.B.C` and its commit.
    - the sentence that calls the pinned tag the squash merge of EdgeZero's `rc/identity` branch goes, or becomes a plain description of `vA.B.C`.
  - any code the upgrade needs.

- [ ] **Step 1: Change the `tag` of every `edgezero-*` dependency to `"vA.B.C"`.** On 2026-12-25 they say `v1.1.0`. Set `bytes`, `fastly` and `worker` to the `=` requirements EdgeZero's `Cargo.toml` declares at `vA.B.C`. Then run `cargo update --workspace`.
- [ ] **Step 2: Fix `docs/guide/edgezero.md:11-15`,** and fix whatever the upgrade breaks, following the `vA.B.C` changelog in EdgeZero.
- [ ] **Step 3: Commit,** adding new files the upgrade created as well as changed ones.
      `git add -A Cargo.toml Cargo.lock crates docs && git commit -m "Move the EdgeZero pins to vA.B.C"`
- [ ] **Step 4: Run the full CI gate list** in `CLAUDE.md`, after the commit, so the domain lint sees the changed lines. Expected: every gate passes.

### Task 6: Tag pattern and publisher notes

**Files:**

- Create: `scripts/release/changelog-section.sh`
- Modify:
  - `scripts/release/release-tag.sh`
  - `scripts/release/publish.sh`
  - `.github/workflows/release.yml`: the publisher's sparse checkout.
  - `.github/workflows/release-build.yml`: a new `checks` step.
  - `scripts/release/test-publish.sh`
  - `scripts/release/test-release-workflow.sh`

**Interfaces:**

- Produces:
  - `is_release_tag` in `release-tag.sh` accepts only `^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-rc\.[1-9][0-9]*)?$`. Run directly, it prints `Release tags must be vMAJOR.MINOR.PATCH or vMAJOR.MINOR.PATCH-rc.N` on refusal. `publish.sh` still marks a `-rc.N` tag as a prerelease.
  - `changelog-section.sh` follows `release-tag.sh`'s shape:
    - it defines `unreleased_section <file>`, which prints the `## [Unreleased]` section up to the next `## [`, trimmed of surrounding blank lines, and returns 1 when the heading is missing or the section is empty.
    - run directly as `bash changelog-section.sh <file>`, it prints `CHANGELOG.md has no [Unreleased] entries` to stderr and exits 1 when that function fails.
  - `publish.sh` sources `changelog-section.sh` and reads the changelog from `${RELEASE_CHANGELOG:-$script_dir/../../CHANGELOG.md}`, the file at the root of the publisher's sparse checkout, so tests can pass a fixture.
    - It fails with `CHANGELOG.md has no [Unreleased] entries` when `unreleased_section` fails.
    - It does this right after its tag check and before its first API call, so a missing section creates nothing.
    - The release body is that section, a blank line, then the filled template.
  - In `release-build.yml`'s `checks` job, a step named `Refuse a tag whose changelog has no unreleased entries` runs `bash scripts/release/changelog-section.sh CHANGELOG.md > /dev/null`, with `if: startsWith(github.ref, 'refs/tags/v') && vars.RELEASE_PUBLICATION_ENABLED == 'true'`. So with publication on, an empty section fails before `sign`.

- [ ] **Step 1: Write the failing tests.**
  - In `test-publish.sh`:
    - Move `v1.2.3-01a.-.2` from the accepted tags to the refused ones, and add `v1.3.0-beta.1`, `v1.3.0-rc.0` and `v1.3.0-rc.01` to the refused ones. `v0.0.0` and `v1.12.3-rc.1` stay accepted.
    - Assert that `bash release-tag.sh v1.3.0-beta.1` prints the new message.
    - Give every `run_case` a changelog fixture through `RELEASE_CHANGELOG`: `## [Unreleased]\n\n### Added\n\n- Unreleased entry\n\n## [1.2.0] - 2026-12-23\n\n- Old entry\n`.
    - Extend the body check (the `jq` at lines 54-57) so the body starts with `### Added`, contains `- Unreleased entry`, and does not contain `Old entry`.
    - Add the case `missing-changelog`, whose fixture is `# Changelog\n`, and `empty-changelog`, whose fixture is `## [Unreleased]\n\n## [1.2.0] - 2026-12-23\n\n- Old entry\n`. Each fails naming `CHANGELOG.md has no [Unreleased] entries`, and `check_count` shows no listing or create request.
    - Run `bash changelog-section.sh` directly on both bad fixtures and on the good one, and expect exit 1, 1 and 0.
  - In `test-release-workflow.sh`:
    - assert that the publisher's sparse checkout lists exactly `scripts/release/publish.sh`, `scripts/release/release-tag.sh`, `scripts/release/changelog-section.sh`, `scripts/release/release-notes.md` and `/CHANGELOG.md`. The leading `/` keeps the non-cone pattern to the root file.
    - assert that the `checks` job has the changelog step with that exact `if:`.
- [ ] **Step 2: Run the tests and confirm they fail.**
      Run: `bash scripts/release/test-publish.sh; bash scripts/release/test-release-workflow.sh`
      Expected: failures for the new cases.
- [ ] **Step 3: Implement** the narrowed pattern and message, `changelog-section.sh`, the changelog read and section in `publish.sh`, the `checks` step, and the sparse checkout in `release.yml`.
- [ ] **Step 4: Run the release script gate,** as `format.yml` runs it, adding the new script to the `shellcheck` list.
      Run: `shellcheck scripts/release/phase1-build.sh scripts/release/validate-fastly-package.sh scripts/release/publish.sh scripts/release/release-tag.sh scripts/release/changelog-section.sh scripts/release/test-*.sh && bash scripts/release/test-companion-workflow.sh && bash scripts/release/test-release-workflow.sh && bash scripts/release/test-publish.sh && bash scripts/release/test-producer.sh`
      Expected: exit 0. Add `scripts/release/changelog-section.sh` to the `shellcheck` step in `format.yml` too.
- [ ] **Step 5: Commit.**
      `git add scripts/release .github/workflows/release.yml .github/workflows/release-build.yml .github/workflows/format.yml && git commit -m "Accept only release and candidate tags and start release notes with the changelog"`

### Task 7: The finish workflow and the tag check

**Files:**

- Create: `.github/workflows/release-finish.yml`
- Modify: `.github/workflows/release-build.yml` (the `checks` job) and `scripts/release/test-release-workflow.sh`

**Interfaces:**

- Consumes, from the EdgeZero spec's actions table (line 143-144), at the SHA of `vA.B.C`:
  - `finish-release`, with inputs `tag` (required), `github-token`, `base-branch` (default `main`), `changelog` (default `CHANGELOG.md`) and `release-date`.
  - `verify-release-tag`, with inputs `tag` (default `github.ref_name`), `github-token` (default `github.token`) and `base-branch` (default `main`).

- [ ] **Step 1: Write the failing tests** in `test-release-workflow.sh`.
  - **`release-finish.yml` triggers and permissions.** Its triggers are `push` of `tags: ['v*']`, and `workflow_dispatch` with a required `tag` input and an optional `release-date` input. Its workflow-level `permissions` is `{}`.
  - **The `start` job:**
    - has `if: github.event_name == 'push'`, `permissions: actions: write`, no `actions/checkout` and no `secrets.`.
    - runs `gh workflow run release-finish.yml --ref main` with the tag and date as `-f` inputs. Its `env:` has `GH_TOKEN: ${{ github.token }}`, `GH_REPO: ${{ github.repository }}` and `TAG: ${{ github.ref_name }}`. `GH_REPO` is needed because the job checks nothing out.
    - none of its `run:` lines contains `${{`.
  - **The `finish` job:**
    - has `if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'`, `environment: release`, `permissions: contents: read`, and `concurrency` group `release-finish` with `cancel-in-progress: false`.
    - checks out with `persist-credentials: false`.
    - has `client-id: ${{ vars.RELEASE_APP_CLIENT_ID }}`, `private-key: ${{ secrets.RELEASE_APP_PRIVATE_KEY }}` and `permission-contents: write`, and no other `permission-` line.
    - has one `uses:` of `IABTechLab/edgezero/.github/actions/finish-release@<40 hex> # v<X.Y.Z>`.
    - pins every one of its `uses:` lines, `actions/checkout` and `actions/create-github-app-token` included, by a 40-hex SHA followed by `# v<tag>`.
  - **Every job** has `timeout-minutes`.
  - **Pins.** Every EdgeZero `uses:` line in `release-finish.yml` and `release-build.yml` has the same SHA, and its `# v<X.Y.Z>` comment equals the `tag` of `edgezero-core` in `Cargo.toml`.
  - **`release-build.yml`, `checks` job.** A `verify-release-tag` step has `if: startsWith(github.ref, 'refs/tags/v')`, and it is the first step whose `if:` names `refs/tags/`, so it runs before Task 6's changelog step and `Refuse non-SemVer release tags`.
- [ ] **Step 2: Run them and confirm they fail.**
      Run: `bash scripts/release/test-release-workflow.sh`
- [ ] **Step 3: Write `release-finish.yml` and the `checks` step,** as the spec's Phase C describes:
  - in the `finish` job, `actions/checkout` and `actions/create-github-app-token` at the full SHA of their current release tags, with the tag in a comment. `start` uses no action.
  - the comment above `release-build.yml`'s branch check (lines 39-41) says that releases come only from `main`, instead of leaving it to a maintainer.
  - Rust installed from `rust-toolchain.toml`, the way `release-build.yml` installs it.
  - no Node.
  - a header comment that says why the key never runs on the tag event, and that the `release` environment must exist first.
- [ ] **Step 4: Run the checks.**
      Run: `bash scripts/release/test-release-workflow.sh && node scripts/check-ci-node-pin.mjs && scripts/check-ci-concurrency.sh`
      If `actionlint` is installed, also run `actionlint .github/workflows/release-finish.yml .github/workflows/release-build.yml`.
      Expected: all exit 0.
- [ ] **Step 5: Commit.**
      `git add .github/workflows scripts/release && git commit -m "Finish each release on main with EdgeZero's release actions"`

### Task 8: Preview build

**Files:**

- Create: `.github/workflows/preview-build.yml`
- Modify: `scripts/release/test-release-workflow.sh`

The preview build repeats the release build's `fastly-canonical` and `build` jobs rather than calling `release-build.yml`, so nothing new runs on tags.

- [ ] **Step 1: Write the failing test** `preview build matches the release assets and never signs or publishes`:
  - `preview-build.yml` has `workflow_dispatch` and no other trigger.
  - The release assets it uploads equal the `release-*` assets that `release-build.yml`'s `fastly-canonical` and `build` jobs upload, with `preview-` in place of `release-`. The canonical observation artifact is not a release asset and is left out.
  - It contains none of `id-token`, `attestations`, `attest`, `gh release`, `secrets.`, `environment:` or `needs:`.
  - It runs `scripts/release/phase1-build.sh` with the same `env -i` wrappers as those two jobs, and every job has `timeout-minutes`.
- [ ] **Step 2: Run it and confirm it fails.**
      Run: `bash scripts/release/test-release-workflow.sh`
- [ ] **Step 3: Write `preview-build.yml`.** Copy the two jobs with their steps and matrix, drop `needs: checks`, set `permissions: contents: read`, and upload each asset as `preview-<asset>` unconditionally, with `retention-days: 7`.
- [ ] **Step 4: Run the release script gate and the CI guards.**
      Run: the Task 6 step 4 command, then `node scripts/check-ci-node-pin.mjs && scripts/check-ci-concurrency.sh`
      Expected: all exit 0.
- [ ] **Step 5: Commit.**
      `git add .github/workflows/preview-build.yml scripts/release && git commit -m "Add a manual preview build for any branch"`

### Task 9: Release documentation for the workflow

**Files:**

- Modify: `docs/guide/release-verification.md`, `docs/guide/releasing.md`, `docs/guide/versioning.md`, `CHANGELOG.md`

- [ ] **Step 1: Update `release-verification.md`.** Line numbers are as of `534d2f2d`.
  - **Line 62:** the tag rule names a release tag `vX.Y.Z` or a candidate tag `vX.Y.Z-rc.N` that passes the tag check, instead of "a strict SemVer `v` tag".
  - **Lines 70-71 and 528-531:** a rehearsal pushes the commit to the sandbox repository's `main`, not "a branch", and uses a fresh candidate tag, such as `v0.1.0-rc.N` with `N` one higher each attempt, never `v0.0.0-rehearsal.N`. Its outputs go in the PR that turns publication on, not in a "release PR". The sandbox's copy of `release-finish.yml` dispatches `finish` too, so the rehearser either creates a `release` environment with an App there first or expects that job to fail when it mints the token.
  - **Lines 438-441 and 555-558:** the sentences that leave rc-branch tags to a maintainer's decision, and that rehearse an rc-branch commit, go. Tags go only on commits on `main`.
  - **Line 561:** "a branch, normally `main`" becomes `main`, because the tag check refuses a commit that isn't on it.
  - **The ruleset bullet (lines 542-547) and its check (lines 594-595):** they name two rulesets:
    - "Release tags are permanent" from Task 4 step 4, whose update and deletion rules only a repository admin may bypass.
    - a creation ruleset for `refs/tags/v*` that only the release maintainers' team may bypass. It goes on before publication is turned on.
  - **Unchanged:** the immutable-release precondition, the `main` build check before tagging, restricted tag creation, and every other publication precondition.
- [ ] **Step 2: Add the "what vouches for a tag" topic to `versioning.md`:**
  - write access to create one.
  - the tag ruleset.
  - the tag check, run by the finish workflow and the release build.
  - once publication is on, the immutable release and the signed binaries described in `release-verification.md`.
- [ ] **Step 3: Rewrite `releasing.md`** for the workflow. Replace the interim procedure with these topics from the spec's Documentation section:
  - publish the next tag from the Releases page targeting `main`'s tip, and check that the finish run moved `main`.
  - cut a candidate.
  - publish one release at a time.
  - while publication is on, create only the tag with `gh api`, and change the publication switch only between releases.
  - pin integration branches by commit SHA, and get their binaries from `preview-build.yml`. A branch cut before PR C merges `main` before it can run it.
  - for recovery, `[Unreleased]` changed after the tag, and removing a wrong tag, link to EdgeZero's `release-actions.md` at `vA.B.C`.
- [ ] **Step 4: Add an `[Unreleased]` entry** for the finish workflow and the preview build.
- [ ] **Step 5: Run the gates.**
      Run, from the repository root: `bash scripts/release/test-release-workflow.sh && (cd docs && npm run format && npm run build)`. `test-release-workflow.sh` is the test that parses `release-verification.md`.
      Expected: exit 0.
- [ ] **Step 6: Commit.**
      `git add docs CHANGELOG.md && git commit -m "Document releases through the finish workflow"`
- [ ] **Step 7: Run the domain lint on the committed lines,** as in Task 3 step 7. Expected: exit 0.
- [ ] **Step 8: Run the full CI gate list** in `CLAUDE.md`. Expected: every gate passes.

### Task 10: The first release through the workflow

This task runs on `IABTechLab/trusted-server` after PR C merges and Task 4 is done, with publication off. It produces no code. Record each result in a comment on PR C.

- [ ] **Step 1: Publish a candidate.** Read `[Unreleased]`, choose the size against the four surfaces, and publish the next candidate from the Releases page with "Set as a pre-release", targeting `main`'s tip, such as `v1.3.0-rc.1` after `v1.2.0`.
      Expected:
  - The tag run of `release.yml` passes every step of `checks`, `verify-release-tag` included, and its publisher job is skipped.
  - `release-finish.yml`'s `start` job starts a `finish` run on `main`.
  - That run pushes `Finish v1.3.0-rc.1` to `main` as the App. `git show origin/main:Cargo.toml | grep -m1 '^version'` prints `version = "1.3.1-dev"`, and the changelog is unchanged.
  - `main`'s CI runs on that commit, and the code quality rule's result on it is recorded.
- [ ] **Step 2: Re-run the finish run.** Expected: it succeeds and pushes nothing.
- [ ] **Step 3: Publish the release,** `v1.3.0`, the same way without "Set as a pre-release". Expected: `Finish v1.3.0` cuts `## [1.3.0] - <date>` from `[Unreleased]` and leaves the version at `1.3.1-dev`.
- [ ] **Step 4: Check the tag ruleset.** As a maintainer without the admin role, try to delete `v1.3.0-rc.1` with `git push origin --delete v1.3.0-rc.1`. Expected: rejected.
- [ ] **Step 5: Run a preview build.** Push a throwaway branch from `main`, then run `gh workflow run preview-build.yml --ref <branch>`.
      Expected:
  - `gh run view <run id> --json jobs` shows every job successful.
  - `gh api repos/IABTechLab/trusted-server/actions/runs/<run id>/artifacts --jq '[.artifacts[].name]'` lists exactly the `preview-<asset>` names.
  - `gh run download <run id> -n preview-trusted-server-fastly.wasm -D preview`, then `gh api "repos/IABTechLab/trusted-server/attestations/sha256:$(sha256sum preview/trusted-server-fastly.wasm | cut -d' ' -f1)"` finds no attestation. Use the digest of the downloaded wasm, not the artifact zip's `digest`, which nothing ever attests.

  Delete the branch afterwards.

- [ ] **Step 6: Close the issue** with a comment that names the tags and their commits.
