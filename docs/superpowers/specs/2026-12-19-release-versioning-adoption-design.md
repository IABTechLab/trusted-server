# Release Versioning: Trusted Server Adopts EdgeZero's Release Actions

## Goal and scope

At every Trusted Server release tag, the workspace version in `Cargo.toml` must equal the tag, and `main` must carry the next development version. Today the `v1.2.0` tag and `main` both say `0.1.0`. After this change, an operator who deploys `v1.3.0` sees `1.3.0` in three places: `ts --version`, `window.tsjs.version` on a publisher page, and the version fields Trusted Server sends to DataDome and ID5. A build of `main` after that release reports `1.3.1-dev`.

Trusted Server gets there by adopting the release actions that EdgeZero designs in [IABTechLab/edgezero#585](https://github.com/IABTechLab/edgezero/pull/585), read at `40713240`. This spec calls that document "the EdgeZero spec" and cites it by section and line. Decision 6 and the changelog split also cite #585 at `a6a3dadc`, which re-derived both projects' first development versions after each published a release by hand on 2026-12-23.

- **The EdgeZero spec owns how the actions behave:** the version rules, the release and candidate PRs, the tagging run, the App token and the tag rulesets.
- **This spec owns what Trusted Server decides and changes to use them.** Where the two disagree, the Alignment section names the change one of them needs.

In scope:

- Moving `main` to its next development version now, `1.2.1-dev` after `v1.2.0` (decision 6), and labelling what `v1.2.0` shipped as `[1.2.0]` in the changelog, plus a manual release procedure that follows the same rules until the actions exist.
- Setting `window.tsjs.version` from the Cargo version.
- Repository settings:
  - remove the bypass actors from the `main` ruleset.
  - add a release App and a `release` environment.
  - add two tag rulesets.
- Two workflows, one calling `open-release-pr` and one calling `finish-release`, plus `verify-release-tag` in the release build.
- A preview build that a maintainer starts by hand on any branch, replacing hand-made tags on integration branches.
- Changes to the release scripts:
  - the tag pattern the publisher accepts.
  - the publisher's release notes.
  - the pin rule in `phase1.test.mjs`.
- Documentation:
  - a versioning page for operators.
  - a release guide for maintainers.
  - the parts of the release verification guide that describe tags.
  - a changelog entry.

Out of scope:

- How the actions work. That is the EdgeZero spec's.
- Turning on signed-binary publication. This spec only decides who creates the GitHub release with publication off and with it on. The publication preconditions in `docs/guide/release-verification.md` stay as they are, immutable releases included (see Decision 2).
- These EdgeZero decisions, which apply to Trusted Server unchanged:
  - no maintenance branches (decision 3).
  - no tags on integration branches (decision 4).
  - no signed tags (decision 8).
- Publishing to crates.io.
- Moving, deleting or recreating `v1.0.0`, `v1.1.0` and `v1.2.0`.
- Automating EdgeZero pin updates (see Follow-ups).

## Decisions

The owner settled decisions 1 to 4 on 2026-12-19, and each quotes the answer they picked. For decision 7, the owner asked for "what is recommended with least friction", and the choice is mine. Decisions 5, 6, 8 and 9 are my calls. Each one says which EdgeZero decision by the same owner it follows.

1. **Remove the bypass actors from the `main` ruleset.** The owner chose "Remove them".
   - Today org admins, the repository admin role and one maintainer account can bypass every rule on `main`, each with `bypass_mode: always`.
   - Once `finish-release` runs on pushes to `main`, a direct push that changes the version gets tagged by the App with no PR, no review and no checks.
   - EdgeZero's `main` ruleset has no bypass actors, and EdgeZero decision 4 relies on that: "the App creates tags only from `finish-release` on `main`, after a reviewed PR merged" (EdgeZero spec line 48).
   - An admin can still edit the ruleset in an emergency, and the change shows in the ruleset history.
2. **One switch decides who creates the GitHub release.** The owner chose "One switch decides". The repository variable `RELEASE_PUBLICATION_ENABLED` already gates the signed-binary publisher (`release.yml:21`).
   - While it is not `'true'`, `finish-release` runs with `create-release: true`. It creates the release from the changelog at the tag, or a prerelease for a candidate, as it does for EdgeZero.
   - When it is `'true'`, `finish-release` runs with `create-release: false`, and the publisher creates the release with the signed binaries. The publisher's notes gain the same changelog text, above its verification template.
   - The workflow passes `create-release: ${{ vars.RELEASE_PUBLICATION_ENABLED != 'true' }}`, so exactly one of the two creates each release.
   - A double creation can't produce two releases: the publisher refuses to run when a release or draft exists (`publish.mjs:210`). The failure mode is a failed publication.
   - The variable changes only while no release is in progress, meaning not between a release PR merging and its tag run finishing.
   - Publication keeps its own preconditions:
     - `release-verification.md` requires immutable releases to be on before the variable is set.
     - the publisher fails a release that isn't immutable (`publish.mjs:291`).

     So EdgeZero's decision 6, no immutable releases, doesn't carry over to Trusted Server. Immutable releases stay off until publication is turned on, and turning publication on turns them on. A release that `finish-release` creates while publication is off is not immutable.

   - This replaces the EdgeZero spec's "Trusted Server passes `false`" (lines 290 and 341). With publication off, that would leave nobody creating the release.

3. **`window.tsjs.version` comes from the Cargo version at build time.** The owner chose "Take it from Cargo at build".
   - Today `crates/trusted-server-js/lib/src/core/index.ts:19` hard-codes `'0.1.0'`, and line 31 exposes it as `api.version`.
   - `set-workspace-version` writes only the Cargo files and the changelog. `open-release-pr` rebuilds its branch as one commit whenever `main` moves (EdgeZero spec lines 268-270), so a second commit on the release PR would be lost.
   - Deriving the value at build time keeps the release PR to version lines and the changelog.
4. **Semver covers four surfaces.** The owner selected all four. A breaking change to any of them means a major release:
   - **Operator configuration and CLI:** `trusted-server.toml`, the stores in `edgezero.toml`, the `TRUSTED_SERVER__` environment variables, and the `ts` CLI's commands and flags.
   - **HTTP and outbound data:** routes under `/_ts/` and the integration proxies, the cookies and headers Trusted Server sets (the Edge Cookie format included), and the fields it sends to bidders and vendors.
   - **The browser script API:** `window.tsjs`, and the script tags and attributes that publisher pages rely on.
   - **Stored data formats:** KV and record formats that survive an upgrade. A change that needs a data migration is breaking.

   The Rust crates are not covered. Every one has `publish = false`, and nothing outside the workspace depends on them. A new feature on any surface makes at least a minor release, and fixes alone make a patch.

5. **Toolchain minimums and support follow EdgeZero.** My call, matching the owner's EdgeZero choices of 2026-12-18 (EdgeZero spec lines 372 and 376).
   - Raising the minimum version of a tool an operator needs (Rust, Fastly CLI, Viceroy, Spin, Wrangler or Node) makes at least a minor release and gets a changelog entry.
   - Only the newest release gets fixes. A fix, a security fix included, ships in the next release from `main`.
   - No `SECURITY.md` or deprecation policy is added (see Follow-ups).
6. **First aligned version: EdgeZero decision 3's rule applied to the newest release when PR A is written.** My call. On 2026-12-23 the newest release is `v1.2.0`, published by hand that day, so the version is `1.2.1-dev`. EdgeZero #585 at `a6a3dadc` derives the same number (its Trusted Server section, item 2). This spec first said `1.1.1-dev`, before `v1.2.0` existed.
   - It lands in the first Trusted Server PR, before the actions exist, so `ts --version` and `window.tsjs.version` are right from then on. PR A checks the newest release tag first and applies the rule to whatever it finds.
   - `v1.2.0` added no `[1.2.0]` heading to the changelog, so what it shipped still sits under `[Unreleased]`. PR A moves those entries under `## [1.2.0] - 2026-12-23` and updates the link definitions. Otherwise the first release through the actions would put them in its notes again (EdgeZero #585 at `a6a3dadc`, Trusted Server section, item 1).
   - After PR A, a release follows the interim procedure, which sets the version and cuts the changelog itself. One published from the Releases page alone, as `v1.2.0` was, leaves `main` below the tag. A PR like PR A then realigns `main` and the changelog before the tag rulesets go on.
   - `v1.0.0`, `v1.1.0` and `v1.2.0` keep `0.1.0` in their manifests.
7. **Candidates follow EdgeZero, and integration branches get a preview build instead of tags.** The owner asked for the option with the least friction. Candidates are `vX.Y.Z-rc.N`, released through PRs on `main` (EdgeZero decision 4). Integration branches such as `rc/identity` get no tags.
   - Until now, pushing a hand-made tag on an integration branch was how a maintainer got CI-built binaries. The tag build saves the Fastly wasm and the three `ts` binaries as workflow artifacts, on `v*` tags only (`release-build.yml:122-123`). Nothing in the repository read those tags.
   - The replacement is a new workflow, `preview-build.yml`, that a maintainer starts by hand on any branch that contains it. It saves the same four builds as workflow artifacts, and it never signs, attests or publishes them. That keeps the old flow at one step, with no tags and no change to the tag rules. A branch cut before Phase C merges `main` first, because a manual run uses the workflow file at the chosen branch.
   - The other choices had more friction. Pinning by commit with no build makes testers build each target themselves. Allowing tags on branches would split from EdgeZero and need its own tag rule.
   - Unreleased work is still pinned by commit SHA, and the tag rulesets stop anyone from pushing hand-made tags.
8. **The App, environment and tag rulesets copy EdgeZero's.** My call.
   - Trusted Server gets its own App rather than sharing EdgeZero's. An App's private key can mint tokens for every installation of that App, so a shared App would let a leaked key in either repository write to both.
   - One maintainer may release alone. The owner decided this for EdgeZero on 2026-12-18 (EdgeZero spec line 49).
   - Like EdgeZero's, the Trusted Server `main` ruleset has `require_extra_approval_for_unattributed_changes: true`. The EdgeZero spec now settles it (lines 50-51): if its fork trial finds that the App's PRs need two approvals, the setting comes off the `main` ruleset. Trusted Server does the same to its own ruleset with the same result.
9. **Pin the actions to the SHA of the EdgeZero tag the crates use.** My call.
   - Trusted Server pins its eight EdgeZero crates by tag: `tag = "v1.1.0"` at `Cargo.toml:63-70`, at `v1.2.0` and on `main`.
   - The actions get the full SHA of the same tag, with the tag in a comment. The EdgeZero spec recommends a SHA because the actions receive write tokens (line 349).
   - A move to a new EdgeZero release changes both pins in one PR, so the actions and the crates always come from one EdgeZero version.
   - The actions first appear in a tag at EdgeZero's first release through its process (EdgeZero spec line 405). Trusted Server's workflows wait for that tag rather than pinning an untagged merge commit.

## Where things stand

Read at Trusted Server `f6dbce7` and through the GitHub API on 2026-12-19. The tags, releases, workspace version, EdgeZero pins and changelog were read again at `v1.2.0` (`76d7c927`) and on `main` (`ef67b65b`) on 2026-12-23:

| Fact                                                                                                                                                                                                                                                                                                                                                                                                                     | Evidence                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| The workspace version is `0.1.0` at `v1.2.0` and on `main`. All eleven members inherit it                                                                                                                                                                                                                                                                                                                                | `Cargo.toml:37`; `version = { workspace = true }` in each `crates/*/Cargo.toml`                                                                                                                                                                                                                                                                  |
| The tags are `v1.0.0` (`9553e828`), `v1.1.0` (`6f70620b`) and `v1.2.0` (`76d7c927`), all lightweight. A maintainer created each release by hand, and none has assets                                                                                                                                                                                                                                                     | `gh api repos/IABTechLab/trusted-server/git/matching-refs/tags/`; `gh release view <tag> --json author,assets`                                                                                                                                                                                                                                   |
| Publication is off, and so are immutable releases. The publication preconditions require immutable releases before publication is turned on                                                                                                                                                                                                                                                                              | `release.yml:21` runs the `release` job only when `vars.RELEASE_PUBLICATION_ENABLED == 'true'`; `gh api repos/IABTechLab/trusted-server/actions/variables` returns `total_count: 0`; `gh api repos/IABTechLab/trusted-server/immutable-releases` returns `enabled: false`; `docs/guide/release-verification.md` lines 278-283; `publish.mjs:291` |
| The `main` ruleset requires one approval, an extra approval for unattributed changes, resolved threads, squash merges, linear history, and strict required checks (`cargo test`, `cargo fmt`, `format-docs`, `format-typescript`), plus a code quality rule. Three bypass actors may skip all of it                                                                                                                      | ruleset 4270201: `require_extra_approval_for_unattributed_changes: true`; a `code_quality` rule with `severity: errors`; `bypass_actors` lists `OrganizationAdmin`, `RepositoryRole` 5 and one `User`, each with `bypass_mode: always`                                                                                                           |
| Nothing protects tags. The only environment is `github-pages`. Merged branches are deleted                                                                                                                                                                                                                                                                                                                               | `gh api repos/IABTechLab/trusted-server/rulesets` lists two rulesets, both `target: branch`; `gh api repos/IABTechLab/trusted-server/environments`; `delete_branch_on_merge: true`                                                                                                                                                               |
| The required checks run on every PR                                                                                                                                                                                                                                                                                                                                                                                      | `test.yml` and `format.yml` declare `pull_request:` with no path filter                                                                                                                                                                                                                                                                          |
| `release.yml` builds on pushes to `main` and on `v*` tags. The `checks` job of `release-build.yml` runs `phase1.test.mjs`, then refuses tags that aren't SemVer, annotated tags, and tags on commits outside every branch                                                                                                                                                                                                | `release.yml:6-7`; `release-build.yml:23`, `:25`, `:36` and `:50`                                                                                                                                                                                                                                                                                |
| The release build saves the four builds as workflow artifacts on `v*` tags only. Its test forbids `workflow_dispatch` in `release-build.yml`                                                                                                                                                                                                                                                                             | `release-build.yml:122-123`; `phase1.test.mjs:132`                                                                                                                                                                                                                                                                                               |
| `isReleaseTag` accepts any SemVer prerelease, so a `v1.2.0-beta.1` tag passes today. `verify-release-tag` rejects it                                                                                                                                                                                                                                                                                                     | `scripts/release/publish.mjs:19-25`                                                                                                                                                                                                                                                                                                              |
| The publisher's notes come only from a verification template. Its sparse checkout lists exactly `.tool-versions`, `publish.mjs` and `release-notes.md`, and a test asserts that list                                                                                                                                                                                                                                     | `publish.mjs:39`; `scripts/release/release-notes.md`; `phase1.test.mjs:140-148`                                                                                                                                                                                                                                                                  |
| Every `uses:` line in `release-build.yml` and `release.yml` must match `actions/<name>@v<N>`                                                                                                                                                                                                                                                                                                                             | `phase1.test.mjs:153-159`                                                                                                                                                                                                                                                                                                                        |
| The release verification guide prescribes things the EdgeZero design replaces: any strict SemVer tag, one tag ruleset that a maintainers' team may bypass, tags pushed by hand, tags on rc branches as a maintainer decision, and `v0.0.0-rehearsal.N` rehearsal tags. It also says to tag only after the `main` push build of that commit passed. The build's tag error message names `vMAJOR.MINOR.PATCH[-PRERELEASE]` | `docs/guide/release-verification.md` lines 61-62, 69-70, 288-293, 379-382 and 393-412; `release-build.yml:32`                                                                                                                                                                                                                                    |
| Five places read `CARGO_PKG_VERSION`: `ts --version`, which prints `package=<version> source=<git>`, DataDome's `ModuleVersion`, ID5's `v`, which the ID5 fetch endpoint requires, and two tests                                                                                                                                                                                                                         | `crates/trusted-server-cli/src/run.rs:22-34`; `crates/trusted-server-core/src/integrations/datadome/protection.rs:28` and `:327`; `crates/trusted-server-identity-providers/src/id5.rs:94-96`, `:453` and `:952`; `crates/trusted-server-cli/tests/release_build_facts.rs:98`                                                                    |
| Some version strings live outside Cargo: the browser script's `VERSION`; `package.json`, which is private; the `[app] version` of two EdgeZero manifests; Spin's `[application] version`; and test fixtures                                                                                                                                                                                                              | `crates/trusted-server-js/lib/src/core/index.ts:19` and `:31`; `crates/trusted-server-js/lib/package.json:3`; `crates/trusted-server-adapter-axum/axum.toml:3`; `crates/trusted-server-adapter-cloudflare/cloudflare.toml:10`; `crates/trusted-server-adapter-spin/spin.toml:5`                                                                  |
| The repository has two lockfiles. The codegen lockfile sits inside a member, so `set-workspace-version` skips it                                                                                                                                                                                                                                                                                                         | `Cargo.lock`; `crates/trusted-server-openrtb-codegen/Cargo.lock`; EdgeZero spec line 248                                                                                                                                                                                                                                                         |
| The changelog uses Keep a Changelog headings and ends with `[Unreleased]: https://github.com/IABTechLab/trusted-server/compare/v1.1.0...HEAD`, the form the actions require. `v1.2.0` added no `[1.2.0]` heading, so its 17 entries are still under `[Unreleased]` and that definition still starts at `v1.1.0`. `main` has added four entries since, inside the existing `### Added` and `### Changed` lists            | `CHANGELOG.md`; EdgeZero spec line 207; `git show v1.2.0:CHANGELOG.md`; `git diff v1.2.0 origin/main -- CHANGELOG.md`                                                                                                                                                                                                                            |
| Dependabot updates Cargo dependencies weekly, so bot PRs change `Cargo.toml` on `main`                                                                                                                                                                                                                                                                                                                                   | `.github/dependabot.yml`                                                                                                                                                                                                                                                                                                                         |
| The CI Node pin guard doesn't count `cargo metadata` as compiling Rust, and inlines only local composite actions                                                                                                                                                                                                                                                                                                         | `scripts/check-ci-node-pin.mjs:10-13` and `:248`                                                                                                                                                                                                                                                                                                 |
| The EdgeZero guide page says the workspace pins "all six EdgeZero crates". There are eight                                                                                                                                                                                                                                                                                                                               | `docs/guide/edgezero.md:11`; `Cargo.toml:63-70`                                                                                                                                                                                                                                                                                                  |

## Alignment with the EdgeZero spec

EdgeZero #585 made the six **#585 change** rows in `f5d9eda6`, and #585 at `a6a3dadc` still carries them: the no-bypass requirement (line 218), version strings from the workspace version (line 210), the `workflows` question for its fork trial (lines 57-58), citing this spec (line 335), Trusted Server's publication expression (line 344) and the paired pin follow-up (line 433), with the pin row fixed (line 98).

| What Trusted Server needs                                              | EdgeZero spec at `40713240`                                                           | Status                                                                                                                                                                                                                                                                    |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A tag only after a PR, which bypass actors on the base branch can skip | caller requirements (lines 201-213); decision 4 (line 48)                             | **#585 change:** require a base branch whose rules have no bypass actors. Trusted Server removes its own (decision 1)                                                                                                                                                     |
| A release creator while publication is off                             | `finish-release` step 4 (line 290); adoption step 4 (line 335); workflows (line 341)  | **#585 change:** Trusted Server passes the publication expression from decision 2, not `false`                                                                                                                                                                            |
| Version strings outside Cargo                                          | caller requirements (lines 201-213)                                                   | **#585 change:** state that the actions write only the workspace version, the lockfiles and the changelog, and that a refresh replaces any extra commit on the release PR, so a caller derives other version strings at build time. Trusted Server does that (decision 3) |
| A release branch rebuilt over workflow changes                         | `open-release-pr` steps 6 and 8 (lines 268-270); the App's permissions (line 319)     | **#585 change, conditional:** the fork trial refreshes a release PR across a `main` commit that changes `.github/workflows/`. If GitHub refuses the App's push for lack of the `workflows` permission, the spec picks a fix                                               |
| The App's PRs may need two approvals                                   | decision 4 (lines 49-51)                                                              | Settled at `40713240`: the setting comes off if the trial finds two. Trusted Server applies the same result (decision 8)                                                                                                                                                  |
| Trusted Server's choices stated once                                   | scope (line 31); the Trusted Server section (lines 326-345); follow-up (line 424)     | **#585 change:** cite this spec for Trusted Server's choices (previews, release creation, pins and timing), and keep only what the actions require of a caller                                                                                                            |
| Crate tag and action SHA pinned together                               | Versioning the actions (line 349); downstream pin follow-up (line 423)                | **#585 change (nit):** the pin follow-up moves both. The Trusted Server pin row (line 96) cites lines 63-65, but the eight pins are at lines 63-70                                                                                                                        |
| `main` on its next development version before `release-finish.yml`     | adoption step 2 (line 333); at `a6a3dadc`, line 340 derives `1.2.1-dev` from `v1.2.0` | Met: Phase A (decision 6)                                                                                                                                                                                                                                                 |
| `[Unreleased]` holding only unreleased entries                         | at `a6a3dadc`, the Trusted Server section's item 1 (line 339)                         | Met: Phase A moves `v1.2.0`'s entries under `[1.2.0]`                                                                                                                                                                                                                     |
| Its own App, `release` environment and tag rulesets                    | adoption step 3 (line 334)                                                            | Met: Phase B                                                                                                                                                                                                                                                              |
| `verify-release-tag` in the `checks` job, guarded by the tag `if`      | line 343                                                                              | Met: Phase C                                                                                                                                                                                                                                                              |
| The `phase1.test.mjs` pin rule relaxed                                 | line 344                                                                              | Met: Phase C defines the new rule                                                                                                                                                                                                                                         |
| Candidate commits pass the branch-containment check                    | line 342, which says "Trusted Server's own trial confirms that"                       | Met by design. Phase D's first candidate is that trial                                                                                                                                                                                                                    |
| `isReleaseTag` agrees with `verify-release-tag`                        | not covered                                                                           | Trusted Server only: Phase C                                                                                                                                                                                                                                              |
| Changelog link definitions kept                                        | line 345                                                                              | Met                                                                                                                                                                                                                                                                       |

## Design

### Phase A: align `main` (the first Trusted Server PR, now)

1. **The version.** Set `[workspace.package] version` to the version decision 6 gives, `1.2.1-dev` on 2026-12-23, then run `cargo metadata --format-version 1` at the root to refresh `Cargo.lock`. These are the two steps `set-workspace-version` runs. EdgeZero's trial on Trusted Server got one `Cargo.toml` line and 11 `Cargo.lock` lines (EdgeZero spec line 248). The codegen lockfile is left alone.
2. **The browser script version.** `index.ts` stops hard-coding `VERSION` and reads a constant set at build time. Requirements:
   - the root `[workspace.package] version` is the only source.
   - `build.rs`, a plain `npm run build` and vitest all get the same value.
   - a test fails when the built bundle's `api.version` differs from the Cargo version.
   - the bundle rebuilds when the version changes.

   How the value reaches esbuild and vitest is left to the plan.

   A bundle from `TSJS_PREBUILT_DIR` must carry the same version. An operator without Node can embed bundles built elsewhere (`docs/guide/error-reference.md` lines 696-704 and 717). `build.rs` copies them after checking only which bundles exist and that none is empty (`build.rs:66-79` and `:225-249`, `build/bundle_set.rs:90-120`). A directory kept from before a version bump would therefore ship the old `window.tsjs.version` next to the new `ts --version`. So the build fails when the prebuilt core bundle doesn't contain the workspace version as a quoted string, and the error names the expected version and the directory and says to rebuild the bundles from this tree. Checking only the core bundle, with the marker the plan's bundle test already uses, is my call: only that bundle carries `window.tsjs.version`. Bundles of the right version keep the Node-free path working. The release producer refuses `TSJS_PREBUILT_DIR` (`scripts/release/phase1-build.sh:16-19`), so this guards source builds, including the CI step at `.github/workflows/test.yml:207`, which builds its bundles from the same tree. `docs/guide/error-reference.md` documents the new error next to the other `TSJS_PREBUILT_DIR` errors. The trace source digest doesn't read `build-module-options.mjs` or core sources, so the version never reaches the committed trace assets.

3. **Leave alone these version strings, which are not the product version:**
   - `crates/trusted-server-js/lib/package.json`, which is private.
   - the `[app] version` in `axum.toml` and `cloudflare.toml`.
   - the `[application] version` in `spin.toml`.
   - the test fixtures that write `version = "0.1.0"`.
4. **The changelog.** Move the entries `v1.2.0` shipped from `[Unreleased]` to a new `## [1.2.0] - 2026-12-23` section below it. An entry belongs there when it sits under `[Unreleased]` in `git show v1.2.0:CHANGELOG.md`, so the four entries `main` added since stay under `[Unreleased]`, inside their `### Added` and `### Changed` lists. The `[Unreleased]:` definition then compares from `v1.2.0`, and `[1.2.0]: https://github.com/IABTechLab/trusted-server/compare/v1.1.0...v1.2.0` goes above `[1.1.0]:`. The date is the release's UTC publication date, as it is for `[1.1.0]` and `[1.0.0]`.
5. **Documentation.** Add the versioning page, the interim section of the release guide (see Documentation) and an `[Unreleased]` changelog entry.

DataDome and ID5 receive the `-dev` version, such as `1.2.1-dev`, from builds of `main`, and `X.Y.Z-rc.N` from candidates. Only release builds send a release version. That is the point of the change, so the spec accepts it. Nothing in the repository shows whether either vendor accepts a version with a suffix, and the ID5 fetch endpoint rejects a request without `v` (`id5.rs:94-95`). So before PR A merges, a test service running its build has to complete an ID5 fetch and a DataDome validation. If a vendor rejects the suffix, that one field sends only the `X.Y.Z` part of the version. That fallback is my call, and it keeps every other reader on the full version.

#### Releases before Phase C

Until the workflows land, a maintainer releases by hand under the same rules:

1. Choose `patch`, `minor` or `major` from `[Unreleased]` against decision 4, and compute `V` from the newest tag (EdgeZero spec lines 172-177).
2. Open a PR titled `Release vV`. It sets the version to `V`, refreshes `Cargo.lock`, moves the `[Unreleased]` entries under `## [V] - <date>`, and updates the link definitions the way the cut does (EdgeZero spec line 240). Squash-merge it.
3. Tag the squash commit, not whatever `main` points at by then: `gh release create vV --target <squash SHA> --notes-file <the section>`. GitHub creates a lightweight tag for it on GitHub only, as it did for `v1.0.0`, `v1.1.0` and `v1.2.0`. Before announcing the release, fetch it with `git fetch origin tag vV` and check that `git show vV:Cargo.toml` says `V`.
4. Open `Start V'-dev development`, where `V'` is `X.Y.(Z+1)`, and merge it before anything else.

A candidate follows the same steps with `-rc.N` in the version, no changelog cut, and `--prerelease`. This procedure ends when the tag rulesets go on in Phase B, because after that only the App can create tags.

### Phase B: repository settings (an org admin)

1. **Remove all three bypass actors from the `main` ruleset 4270201.** This can happen at any time.
2. **Create the Trusted Server release App,** with repository permissions contents (write) and pull requests (write), installed on `IABTechLab/trusted-server` only. If EdgeZero's trial shows that rebuilding a release branch needs the `workflows` permission, follow the fix the EdgeZero spec picks for it.
3. **Create the `release` environment,** whose deployment-branch policy admits only `main`. It holds the variable `RELEASE_APP_CLIENT_ID` and the secret `RELEASE_APP_PRIVATE_KEY`.
4. **Settle the unattributed-changes setting** with the result EdgeZero's trial finds (decision 8).
5. **Add the two tag rulesets,** as EdgeZero's Repository settings section defines them (lines 321-322):
   - "Release tag creation": the App is the only bypass actor.
   - "Release tags are permanent": no bypass actors.

   They go on last, right before the Phase C PR merges, because the creation ruleset ends hand-made releases.

### Phase C: workflows (the second Trusted Server PR)

It comes after EdgeZero's first release through its process, called `vA.B.C` here. Before it, a separate PR moves the eight crate pins to `tag = "vA.B.C"`, because an EdgeZero upgrade can need code changes. The same PR moves the exact `bytes`, `fastly` and `worker` pins to EdgeZero's `=` requirements at that tag, as the comment at `Cargo.toml:49-50` asks. It also corrects `docs/guide/edgezero.md:11-15`, which counts six crates, names `v1.0.0` though the pins say `v1.1.0`, and calls the pinned tag the squash merge of EdgeZero's `rc/identity` branch.

- **`release-prepare.yml`.** It runs on `workflow_dispatch`, with a required `bump` input of type `choice` (`patch`, `minor`, `major`) and a `prerelease` boolean that defaults to `false`. It runs under `concurrency: { group: release-prepare, cancel-in-progress: false }`, and calls `IABTechLab/edgezero/.github/actions/open-release-pr@<full SHA of vA.B.C> # vA.B.C`.
- **`release-finish.yml`.** It runs on pushes to `main` that change `Cargo.toml`, under `concurrency: { group: release-finish, cancel-in-progress: false }`. It calls `finish-release` at the same SHA, with `create-release: ${{ vars.RELEASE_PUBLICATION_ENABLED != 'true' }}`. The existing `release.yml` keeps its name and its job, so the finishing workflow uses the name the EdgeZero spec gives it.
- **Both jobs:**
  - declare `environment: release` and `if: github.ref == 'refs/heads/main'`.
  - set `permissions: contents: read`.
  - check out with `persist-credentials: false`.
  - mint the token with `actions/create-github-app-token`, using `client-id: ${{ vars.RELEASE_APP_CLIENT_ID }}`, `private-key: ${{ secrets.RELEASE_APP_PRIVATE_KEY }}`, `permission-contents: write` and `permission-pull-requests: write`.
  - install the Rust toolchain from `rust-toolchain.toml`, as `release-build.yml` does.

  They need no Node, because `cargo metadata` runs no build scripts. `actions/*` references keep the repository's major-tag convention, and the EdgeZero actions are pinned by SHA (decision 9).

- **`preview-build.yml`** (decision 7). It runs on `workflow_dispatch` from any branch that contains it, and builds the four assets the release build builds, with the same build script. It saves them as workflow artifacts named `preview-<asset>`. It has no signing job and no `attestations: write` or `id-token: write` permission, and needs no App token or environment. `ts --version` on a preview binary shows the branch's `-dev` version and its source commit. It repeats the release build's `build` job without that job's `needs: checks`, rather than calling `release-build.yml`. So `release-build.yml` keeps its `workflow_dispatch` ban and nothing new runs on tags, and a test keeps the two matrices equal.
- **`release-build.yml`, `checks` job.** Its first tag step is `verify-release-tag` at the same SHA, with `if: startsWith(github.ref, 'refs/tags/v')`, the EdgeZero spec's condition (line 343) without its `${{ }}` wrapper. The `checks` job also runs on `main` pushes, which is why it needs the `if`. The three existing tag checks stay. The error message of `Refuse non-SemVer release tags` (`release-build.yml:32`) names the new pattern.
- **`scripts/release/publish.mjs`.**
  - `semverTag` narrows to a release or candidate tag: `^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-rc\.([1-9]\d*))?$`. A candidate is published as a prerelease, as today.
  - The notes start with the changelog text for the tag, followed by the verification template. That text is the `## [X.Y.Z]` section for a release and the `[Unreleased]` section for a candidate, the same text `finish-release` uses (EdgeZero spec line 290).
  - The publisher's sparse checkout adds `CHANGELOG.md`.
- **`scripts/release/phase1.test.mjs`.**
  - The pin rule accepts `actions/<name>@v<N>`, or `IABTechLab/edgezero/.github/actions/<name>@<40 hex characters> # v<release version>`, and nothing else.
  - It covers the two new release workflows too.
  - The sparse-checkout assertion adds `CHANGELOG.md`.
  - New cases cover the narrowed tag pattern and the notes. Fixtures with tags the new pattern rejects, such as `v0.0.0-example`, become candidate tags.
- **`docs/guide/release-verification.md`.** The parts that describe tags change to match. The publication preconditions, immutable releases included, stay:
  - the tag rule (lines 61-62) names a release or candidate tag instead of any strict SemVer tag.
  - the maintainer settings checklist names the two tag rulesets of Phase B instead of one ruleset that a maintainers' team may bypass.
  - tags come only from `finish-release` on `main`. The text that leaves rc-branch tags to a maintainer's decision goes, and so does the instruction to push a commit to a branch before tagging it (lines 410-412).
  - a rehearsal in a separate repository uses a candidate tag on a commit whose manifest says that version, instead of `v0.0.0-rehearsal.N`, because `verify-release-tag` rejects any other tag.
- **The release guide** gets its action-based section, and the interim section is removed.

### Phase D: the first release through the process

A maintainer reads `[Unreleased]`, chooses the size, and dispatches `release-prepare.yml` with `prerelease` set, so the first run is a candidate. The results go in the Phase C PR or a follow-up comment on it:

- `Release vX.Y.Z-rc.1` opens, and its required checks start without an approval.
- The approvals it needs, and that `Start <N> development` needs, are recorded, along with whether the `main` ruleset's code quality rule reports on App-opened PRs.
- After the squash merge, `vX.Y.Z-rc.1` is a lightweight tag on the squash commit.
- The tag run of `release.yml` passes all four tag checks: `verify-release-tag`, SemVer, lightweight, and branch containment.
- With publication off, `finish-release` creates a prerelease whose notes are the `[Unreleased]` section, and the publisher job is skipped.
- `Start <X.Y.(Z+1)>-dev development` opens.

The release follows the same way, without `prerelease`. If `main` changes a workflow file while that release PR waits, the rerun of `release-prepare.yml` also shows whether the App can rebuild the branch.

### Documentation

- **`docs/guide/versioning.md`, for operators.** Phase A adds it, and the guide sidebar lists it next to Release Verification. It covers:
  - decision 4's four surfaces.
  - the toolchain-minimum rule and the support rule.
  - what `X.Y.Z`, `X.Y.Z-rc.N` and `X.Y.Z-dev` mean, and their order.
  - how to deploy: from a release tag, from a candidate to try a release early, and from a commit SHA for unreleased work.
  - where to read the version: `ts --version`, `window.tsjs.version`, `CHANGELOG.md` and the GitHub releases.
  - what vouches for a tag. Phase C adds this topic, because none of these exists before Phases B and C:
    - the App-only creation ruleset.
    - the permanent-tags ruleset.
    - `verify-release-tag`.
    - once publication is on, the immutable release and the signed binaries described in `release-verification.md`.
  - that `v1.0.0`, `v1.1.0` and `v1.2.0` say `0.1.0`, and that `v1.1.0` and `v1.2.0` shipped breaking changes in minor releases.
- **`docs/guide/releasing.md`, for maintainers.** Phase A adds it with the interim procedure, and Phase C replaces that with the action-based flow:
  - run `release-prepare.yml` with the size chosen from `[Unreleased]`, against the four surfaces.
  - cut a candidate.
  - when `main` moves past a release PR, run the workflow again rather than pressing **Update branch**.
  - merge the `Start <N> development` PR first.
  - change the publication switch only between releases.
  - pin integration branches by SHA, and get their binaries from `preview-build.yml`. A branch cut before Phase C merges `main` first.
  - recover a tagging run. This part links to EdgeZero's `release-actions.md` rather than repeating it.
- **`CHANGELOG.md`** gets an `[Unreleased]` entry in Phase A for the version policy and `window.tsjs.version`, and another in Phase C for the release workflows and the preview build.

### Effects outside the release process

- **Adapters.** Fastly, Cloudflare, Spin and Axum all embed the same `tsjs` bundle and build the same crates, so each one changes only in the version it reports. No request handling, routing or store access changes, and no adapter needs its own work.
- **Configuration.** Nothing in `trusted-server.toml`, `edgezero.toml` or the `TRUSTED_SERVER__` variables changes. The only new settings are repository settings (Phase B) and the existing `RELEASE_PUBLICATION_ENABLED` variable, which gains a second reader.
- **Consent and privacy.** The DataDome `ModuleVersion` and ID5 `v` fields carry the product version, which isn't personal data. Every request that carries them today carries `0.1.0`. Only the value changes, not when they are sent. Nothing else that reaches a browser or a vendor changes, apart from `window.tsjs.version`.
- **Failure handling.** A tsjs build that can't read the workspace version fails the build rather than shipping a bundle without one. A prebuilt core bundle built for another version fails the build too. A tag that disagrees with `Cargo.toml` fails the release build before signing. A publication whose changelog has no section for the tag creates nothing.
- **Existing deployments.** An operator who deploys from `v1.0.0`, `v1.1.0` or `v1.2.0` sees no change. The first build that reports a new version is the first one built after Phase A. Deployments pinned by commit SHA keep working, and none was pinned to a tag on an integration branch, because Trusted Server deleted those tags on 2026-12-18.

## Gotchas

- **Dependabot.** A Dependabot PR that changes `Cargo.toml` triggers `release-finish.yml` when it merges. On a `-dev` version the run stops without doing anything.
- **The unbumped window.** Until `Start <N> development` merges, `main` says the released version (EdgeZero spec line 411). Merge the bump PR first.
- **No hand-made tags after Phase B.** The interim procedure ends when the creation ruleset goes on, so a release that is due then waits for Phase C, or an admin turns the ruleset off for it.
- **No direct pushes to `main`.** With the bypass actors gone, the maintainer account can't push straight to `main` either. Release fixes go through PRs.
- **Version fields sent to vendors.** DataDome and ID5 see `-dev` and `-rc.N` versions from builds that aren't releases. Phase A checks that both accept them (see Phase A).
- **Preview builds on older branches.** A manual run uses the workflow file at the chosen branch, so a branch cut before Phase C has no `preview-build.yml` until it merges `main`.
- **The browser bundle changes with every version change.** The `tsjs` bundle and its hash change on each release and bump PR, so browsers fetch it again.
- **Required checks on release PRs.** The full CI suite runs on every App-opened PR. With strict status checks, a release PR goes stale whenever `main` moves; run `release-prepare.yml` again.
- **Workflow files and the App.** A rebuilt release branch moves onto a `main` that may have changed `.github/workflows/`. If GitHub refuses that push from an App without the `workflows` permission, the EdgeZero spec's fix applies (see Alignment). Until it is settled, closing the release PR and deleting its branch before the rerun gives a fresh branch.
- **Tagging no longer waits for the `main` build.** `release-verification.md` says to tag only after the `main` push build of that commit passed. `finish-release` tags as soon as the release PR merges, while that build is still running. With publication off nothing is signed, so it costs nothing. The publication follow-up has to settle it.

## Follow-ups

- **Turn publication on.** That is its own decision. It covers:
  - the preconditions in `release-verification.md`, immutable releases included.
  - how release creation switches over (decision 2).
  - whether signing may run on a tag whose `main` build hasn't finished.
- **Automate pin updates.** Something opens one PR that moves the crate tag and the action SHA together.
- **A security policy and a deprecation rule.** Neither was chosen for Trusted Server or for EdgeZero.
- **A check for the public surfaces,** for example a diff of the configuration schema that refuses a `patch` or `minor` choice when it finds a breaking change.

## Verification

- **Phase A.**
  - `git diff --stat origin/main` lists `Cargo.toml`, `Cargo.lock`, the browser script's source, build files and tests, the two new guide pages, `docs/guide/error-reference.md`, the sidebar and `CHANGELOG.md`.
  - The full CI gate list in `CLAUDE.md` passes.
  - `ts --version` prints `package=` and the version decision 6 gives, `1.2.1-dev` on 2026-12-23.
  - The `[1.2.0]` section holds exactly what `[Unreleased]` held at `v1.2.0`, and no changelog entry was dropped.
  - A `TSJS_PREBUILT_DIR` build passes with bundles built from the tree and fails with a core bundle that carries another version.
  - The new tests show that the built `api.version` equals the Cargo version.
  - A test service running the PR's build logs `[datadome] protection decision=allowed api_status=200`. On a second page load with the same Edge Cookie, it logs `Identity lookup: provider=id5 outcome=found kept=1`. ID5 lookups are skipped for a new EC, and a loaded page proves nothing because DataDome fails open.
- **Phase B.** `gh api` reads show:
  - an empty `bypass_actors` on ruleset 4270201.
  - a `release` environment whose only branch policy is `main`.
  - both tag rulesets, as specified.
- **Phase C.**
  - `node --test scripts/release/phase1.test.mjs` passes with the new cases.
  - The Node pin guard passes, and so do the domain lint on changed lines and the docs format check.
  - Once PR C has merged, so the workflow is on the default branch, a dispatched `preview-build.yml` run on a branch other than `main` saves four `preview-<asset>` artifacts and writes no attestation. Phase D runs it.
- **Phase D.** The results listed under Phase D are recorded.

## Review log

- **Round 1 (Claude Code, Opus, builder check).** Found:
  - Trusted Server's publication already requires immutable releases, so EdgeZero's "no immutable releases" can't carry over.
  - the release verification guide's tag rules and rehearsal tags conflict with the new checks.
  - eight EdgeZero pins, not six.
  - #585 had moved to `40713240`.
  - previews had no defined output.
  - a refresh may need the App's `workflows` permission.

  Decision 2 now keeps immutable releases as a publication precondition. Phase C rewrites the guide's tag sections, and the pin counts are fixed. Line references now point at `40713240`. The owner asked for the least-friction preview, which became `preview-build.yml` (decision 7). The `workflows` question became a Gotcha and a conditional #585 finding.

- **Round 2 (Claude Code, Opus, fresh session).** Every factual claim and EdgeZero line reference checked out.
  - **Blocking:** the plan's publisher tests couldn't supply a changelog fixture.
  - **Should-fix:**
    - a manual preview needs the workflow on the branch.
    - the copied build job carries `needs: checks`.
    - the JS lint step was missing.
    - the domain lint ran before the commit it checks.
    - the versioning page described protections that don't exist yet.
    - the guide edits missed three passages and the build's error message.
    - the `bytes`, `fastly` and `worker` pins weren't named.
    - Task 4 had incomplete commands.
    - there was no review log.
    - nothing showed that the vendors accept a version suffix.
    - the code quality rule was unrecorded.

  All of these are fixed in the spec and plan: `publish()` takes an injected changelog, and Phase A adds a check on a test service with a fallback for vendor fields. The nits are also fixed: the second `CARGO_PKG_VERSION` test, one `if` form, the scope of the `workflow_dispatch` ban, and the changelog write.

- **Round 3 (Claude Code, Opus, fresh session).** Every round 2 fix and every line reference checked out against `f6dbce7`, `40713240` and the live settings.
  - **Blocking:** the publication test's changelog fixture lacked `[1.0.0]`, which the `stable` mode reads.
  - **Should-fix:**
    - Task 4 step 4 could restore the bypass actors from a stale copy.
    - Task 6's commit left out `release-build.yml`.
    - the vendor check couldn't tell success, because DataDome fails open.
    - the preview build's verification had no task.
    - `docs/guide/edgezero.md:12` names a stale tag.

  All of these are fixed: the fixture covers both tags and every mode gets it, step 4 reads a fresh copy and checks both fields, the vendor check names DataDome's `decision=allowed api_status=200` log and ID5's 200 reply, and Plan Task 10 runs the preview build. The nits are also fixed: the `if` form's reason, complete tag-ruleset commands, gates after commits, and subshell `cd`.

- **Round 4 (Claude Code, Opus, fresh session).** Nothing blocking. Every round 3 fix checked out, and every step can be run as written.
  - **Should-fix:**
    - the ID5 evidence named a log that doesn't exist. It now names the identity coordinator's `outcome=found` and `outcome=http_error` lines, with a second page load, because ID5 is skipped for a new EC.
    - `docs/guide/edgezero.md:13-15` also misdescribes the pinned tag, so the Phase C fix covers lines 11-15.
    - the preview check hashed the artifact zip. It now hashes the downloaded wasm.
  - **Nits:** the publisher builds its notes after the tag check, the `if` wrapper wording, the duplicated round 2 nit line, and the pin commit adding new files. All fixed.

- **Round 5 (GitHub review on #1904, 2026-12-21 and 2026-12-23).** Three should-fix findings:
  - the interim procedure read a tag that `gh release create` had made only on GitHub.
  - `v1.2.0`, published by hand on 2026-12-23, made `1.1.1-dev` stale and left its entries under `[Unreleased]`. The EdgeZero pins had also moved to `v1.1.0` by then.
  - a `TSJS_PREBUILT_DIR` source build could embed a core bundle from another version.

  All three are fixed. The interim procedure fetches the tag. Decision 6 is a rule with today's value, `1.2.1-dev`, and PR A splits out `[1.2.0]`. The build checks the prebuilt core bundle's version.
