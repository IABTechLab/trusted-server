# Release Versioning: Trusted Server Adopts EdgeZero's Release Actions

## Goal and scope

A Trusted Server maintainer releases from GitHub's Releases page. They type the next tag, such as `v1.3.0`, and publish it. A workflow then pushes one commit to `main`. That commit moves `main` to the next development version, `1.3.1-dev`, and moves the changelog entries the release shipped under their own heading. The workflow refuses a tag that isn't the next patch, minor or major release, or the next candidate, after the previous tag.

Trusted Server gets there by adopting the release actions that EdgeZero designs in [IABTechLab/edgezero#585](https://github.com/IABTechLab/edgezero/pull/585), read at `01b8996c`. This spec calls that document "the EdgeZero spec" and cites it by section and line.

- **The EdgeZero spec owns how the actions behave:** the version rules, the tag check, the finish commit, the App token and the tag ruleset.
- **This spec owns what Trusted Server decides and changes to use them.** Where the two disagree, the Alignment section names the change one of them needs.

Today `v1.2.0` and `main` both say `0.1.0`, the browser script hard-codes its own `0.1.0`, and nothing checks or protects a tag.

In scope:

- Moving `main` to its next development version now, `1.2.1-dev` after `v1.2.0`, and labelling what `v1.2.0` shipped as `[1.2.0]` in the changelog. Releases before the workflow lands follow a manual procedure with the same result.
- Setting `window.tsjs.version` from the workspace version.
- Repository settings:
  - make a release App the `main` ruleset's only bypass actor.
  - add a `release` environment.
  - add a tag ruleset.
- A finish workflow that calls EdgeZero's `finish-release`, and `verify-release-tag` in the release build.
- A preview build that a maintainer starts by hand on any branch, in place of tags on integration branches.
- Changes to the release scripts: the tag pattern and the publisher's release notes.
- Documentation:
  - a versioning page for operators.
  - a release guide for maintainers.
  - the parts of the release verification guide that describe tags.
  - changelog entries.

Out of scope:

- How the actions work. That is the EdgeZero spec's.
- Turning on signed-binary publication. This spec only decides how releases are made with publication off and with it on. The publication preconditions in `docs/guide/release-verification.md` stay, immutable releases included (decision 4).
- These EdgeZero decisions, which apply to Trusted Server unchanged:
  - no maintenance branches.
  - no tags on integration branches.
  - no signed tags (decision 10).
- Publishing to crates.io.
- Moving, deleting or recreating `v1.0.0`, `v1.1.0` and `v1.2.0`.
- Automating EdgeZero pin updates (see Follow-ups).

## Decisions

The owner settled decisions 1 to 3 on 2026-12-24 and 2026-12-25, and decisions 5 and 6 on 2026-12-19. Each quotes the answer they picked. For decision 9, the owner asked for "what is recommended with least friction", and the choice is mine. Decisions 4, 7, 8, 10 and 11 are my calls. Each one says which EdgeZero decision by the same owner it follows.

1. **Release from the Releases page, and a workflow moves `main` afterwards.** The owner chose this for EdgeZero on 2026-12-24, replacing the release PRs (EdgeZero spec decision 1, line 41). On 2026-12-25 they asked to realign Trusted Server with it. A maintainer publishes the tag on the Releases page. EdgeZero's `finish-release` then checks the tag and pushes one `Finish v<V>` commit to `main`, with the next development version and, for a release, the cut changelog. This replaces this spec's earlier release PR, `Start <N> development` PR and tagging run.
2. **A build of a tag reports the development version its tree says, as EdgeZero's own builds do.** The owner said "do same as edgezero" on 2026-12-25, when asked what a build of `v1.3.0` should report.
   - The tag goes on a commit that already exists, so `v1.3.0`'s `Cargo.toml` says the development version `main` had then, such as `1.2.1-dev` (EdgeZero spec decision 2, lines 42-48). `ts --version`, `window.tsjs.version` and the DataDome and ID5 version fields report that version.
   - The tag still shows. A local build at a tag reports it as `source=v1.3.0` in `ts --version` and in `x-ts-version`, because `build.rs:99` reads `git describe --tags --exact-match`. A release build reports its full source commit there instead.
   - The other choices were taking the version from the tag at build time, or rewriting `Cargo.toml` in the release build. The EdgeZero spec suggests rewriting with `set-workspace-version` (line 46). Trusted Server's attested release build can't do that as it stands. It refuses a `Cargo.lock` that differs from the tagged commit (`scripts/release/phase1-build.sh:194`), and a reproduction of a release (#1449) would have to replay the edit.
   - So Trusted Server doesn't follow the EdgeZero spec's line 46, line 157 or its Trusted Server item 6 (line 254) (see Alignment).
3. **The release App is the `main` ruleset's only bypass actor.** The owner chose "Release App only" on 2026-12-25. Today org admins, the repository admin role and one maintainer account can bypass every rule on `main`, each with `bypass_mode: always`. The App replaces all three. It needs the bypass to push its `Finish` commit past the PR, review and status-check rules, as EdgeZero's does (EdgeZero spec decision 7, line 59). Every human change then goes through a PR, as on EdgeZero's `main`. An admin can still edit the ruleset in an emergency, and the change shows in the ruleset history. This replaces the owner's 2026-12-19 answer, which removed the bypass actors for a reason the new design no longer has.
4. **Publication decides how a release is made.** My call: the EdgeZero spec leaves "how" to this spec (Trusted Server item 5, line 253). The repository variable `RELEASE_PUBLICATION_ENABLED` already gates the signed-binary publisher (`release.yml:22`).
   - **While it is not `'true'`:** a maintainer publishes from the Releases page, which creates the tag and the GitHub release. The release notes are whatever the maintainer writes there, for example GitHub's generated notes.
   - **When it is `'true'`:** the publisher creates the release with the signed binaries, and it refuses to run when a release or draft already exists (`scripts/release/publish.sh:183`). So a maintainer creates only the tag: `gh api repos/IABTechLab/trusted-server/git/refs -f ref=refs/tags/v<V> -f sha=<commit on main>`. That makes a lightweight tag as the maintainer, so it starts the tag workflows as the Releases page does. The publisher's notes start with the `[Unreleased]` section of the tagged commit's changelog, above its verification template. `finish-release` cuts that section only after the tag.
   - **Immutable releases.** Publication keeps its own preconditions. `release-verification.md` requires immutable releases before the variable is set (lines 426-431), and the publisher fails a release that isn't immutable (`publish.sh:264`). So EdgeZero's choice of no immutable releases doesn't carry over to Trusted Server. They stay off until publication is turned on, and turning publication on turns them on.
   - The variable changes only between releases, never between a tag and its finish run.
5. **`window.tsjs.version` comes from the workspace version at build time.** The owner chose "Take it from Cargo at build" on 2026-12-19.
   - Today `crates/trusted-server-js/lib/src/core/index.ts:19` hard-codes `'0.1.0'`, and line 31 exposes it as `api.version`.
   - The `Finish` commit changes only the Cargo files and the changelog (EdgeZero spec line 157). A value derived at build time keeps every version string on that one source.
6. **Semver covers four surfaces.** The owner selected all four on 2026-12-19. A breaking change to any of them means a major release:
   - **Operator configuration and CLI:** `trusted-server.toml`, the stores in `edgezero.toml`, the `TRUSTED_SERVER__` environment variables, and the `ts` CLI's commands and flags.
   - **HTTP and outbound data:** routes under `/_ts/` and the integration proxies, the cookies and headers Trusted Server sets (the Edge Cookie format included), and the fields it sends to bidders and vendors.
   - **The browser script API:** `window.tsjs`, and the script tags and attributes that publisher pages rely on.
   - **Stored data formats:** KV and record formats that survive an upgrade. A change that needs a data migration is breaking.

   The Rust crates are not covered. Every one has `publish = false`, and nothing outside the workspace depends on them. A new feature on any surface makes at least a minor release, and fixes alone make a patch.

7. **Toolchain minimums and support follow EdgeZero.** My call, matching the owner's EdgeZero choices of 2026-12-18 (EdgeZero spec lines 282 and 286).
   - Raising the minimum version of a tool an operator needs (Rust, Fastly CLI, Viceroy, Spin, Wrangler or Node) makes at least a minor release and gets a changelog entry.
   - Only the newest release gets fixes. A fix, a security fix included, ships in the next release from `main`.
   - No `SECURITY.md` or deprecation policy is added (see Follow-ups).
8. **First development version: `1.2.1-dev`, with `[1.2.0]` labelled first.** My call, and the EdgeZero spec's Trusted Server items 1 and 2 (lines 249-250). EdgeZero decision 3's rule applied to the newest release, `v1.2.0`, gives `1.2.1-dev`. PR A checks the newest release tag first and applies the rule to whatever it finds.
   - `v1.2.0` added no `[1.2.0]` heading, so what it shipped still sits under `[Unreleased]`. PR A moves those entries under `## [1.2.0] - 2026-12-23`. Otherwise the first `Finish` commit would move them into the next release's section.
   - `v1.0.0`, `v1.1.0` and `v1.2.0` keep `0.1.0` in their manifests.
9. **Candidates follow EdgeZero, and integration branches get a preview build instead of tags.** The owner asked for the option with the least friction on 2026-12-19.
   - Candidates are `vX.Y.Z-rc.N`, published from the Releases page as pre-releases (EdgeZero decision 6). A candidate moves `main` and leaves the changelog alone.
   - Integration branches such as `rc/identity` get no tags, and unreleased work is pinned by commit SHA.
   - Hand-made tags on integration branches were how a maintainer got CI-built binaries, because the release build runs only on pushes to `main` and on `v*` tags, and saves the `ts` binaries only on tags (`release.yml:6-7`; `release-build.yml:275-276`). Nothing in the repository read those tags. A new `preview-build.yml`, started by hand on any branch that contains it, saves the same binaries without signing, attesting or publishing them. That keeps the old flow at one step.
   - Pinning by commit with no build would make testers build each target themselves. Allowing tags on branches would split from EdgeZero and break the tag check.
10. **The App, environment and tag ruleset copy EdgeZero's.** My call.
    - Trusted Server gets its own App rather than sharing EdgeZero's. An App's private key can mint tokens for every installation of that App, so a shared App would let a leaked key in either repository write to both. The App has the Contents permission, read and write, and no other.
    - The `release` environment admits only `main` and holds the App's key, so a job on another ref can't mint the token (EdgeZero decision 7).
    - The tag ruleset "Release tags are permanent" lets nobody but a repository admin move or delete a `v*` tag. Anyone who can publish a release can create one (EdgeZero decision 8). Tags are lightweight and unsigned. Creating one takes write access, the ruleset keeps it in place, and the tag check refuses a bad one before `main` moves.
    - One maintainer may release alone, and publishing needs no approval (EdgeZero decision 6).
11. **Pin the actions to the SHA of the EdgeZero tag the crates use.** My call, and what the EdgeZero spec now recommends (line 261).
    - Trusted Server pins its eight EdgeZero crates by tag: `tag = "v1.1.0"` at `Cargo.toml:63-70`.
    - The actions get the full SHA of the same tag, with the tag in a comment, because they receive write tokens. A move to a new EdgeZero release changes both pins in one PR.
    - No EdgeZero tag contains the actions until EdgeZero's first release after #585 merges (line 297). Trusted Server's workflow waits for that tag rather than pinning an untagged merge commit.

## Where things stand

Read on Trusted Server `main` at `534d2f2d` and through the GitHub API on 2026-12-25:

| Fact                                                                                                                                                                                                                                                               | Evidence                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The workspace version is `0.1.0` at `v1.2.0` and on `main`. All eleven members inherit it                                                                                                                                                                          | `Cargo.toml:37`; `version = { workspace = true }` in each `crates/*/Cargo.toml`                                                                                                                                                                                                                                                                                 |
| The tags are `v1.0.0` (`9553e828`), `v1.1.0` (`6f70620b`) and `v1.2.0` (`76d7c927`), all lightweight. A maintainer published each release from the Releases page, and none has assets                                                                              | `gh api repos/IABTechLab/trusted-server/git/matching-refs/tags/`; `gh release view <tag> --json author,assets`                                                                                                                                                                                                                                                  |
| Publication is off, and so are immutable releases. The publication preconditions require immutable releases before publication is turned on                                                                                                                        | `release.yml:22` runs the `release` job only when `vars.RELEASE_PUBLICATION_ENABLED == 'true'`; `gh api repos/IABTechLab/trusted-server/actions/variables` returns `total_count: 0`; `gh api repos/IABTechLab/trusted-server/immutable-releases` returns `enabled: false`; `docs/guide/release-verification.md` lines 426-431; `scripts/release/publish.sh:264` |
| The `main` ruleset requires one approval, an extra approval for unattributed changes, resolved threads, squash merges, linear history, strict required checks and a code quality rule. Three bypass actors may skip all of it                                      | ruleset 4270201; `bypass_actors` lists `OrganizationAdmin`, `RepositoryRole` 5 and one `User`, each with `bypass_mode: always`                                                                                                                                                                                                                                  |
| Nothing protects tags. The only environment is `github-pages`                                                                                                                                                                                                      | `gh api repos/IABTechLab/trusted-server/rulesets` lists two rulesets, both `target: branch`; `gh api repos/IABTechLab/trusted-server/environments`                                                                                                                                                                                                              |
| `release.yml` builds on pushes to `main` and on `v*` tags. The `checks` job of `release-build.yml` runs the release workflow tests, then refuses tags that aren't SemVer, annotated tags, and tags on commits outside every branch                                 | `release.yml:6-7`; `release-build.yml:17-19`, `:21-26`, `:28` and `:42`                                                                                                                                                                                                                                                                                         |
| `release-tag.sh` accepts any SemVer prerelease without build metadata, so a `v1.3.0-beta.1` tag passes today. The tag check rejects it                                                                                                                             | `scripts/release/release-tag.sh:5-16`; `scripts/release/test-publish.sh:378-386`                                                                                                                                                                                                                                                                                |
| The publisher's notes come only from a verification template. Its sparse checkout lists `publish.sh`, `release-tag.sh` and `release-notes.md`                                                                                                                      | `publish.sh:189`; `scripts/release/release-notes.md`; `release.yml:67-70`                                                                                                                                                                                                                                                                                       |
| The release build refuses a `Cargo.lock`, `package-lock.json` or `edgezero.toml` that differs from the tagged commit, and refuses `TSJS_PREBUILT_DIR`                                                                                                              | `scripts/release/phase1-build.sh:194` and `:16`                                                                                                                                                                                                                                                                                                                 |
| The release build runs only on pushes to `main` and on `v*` tags. It saves the Fastly wasm and package from `fastly-canonical` on every run, and the three `ts` binaries from `build` only on tags                                                                 | `release-build.yml:51-127` and `:207-282`                                                                                                                                                                                                                                                                                                                       |
| No release test restricts `uses:` lines. #1449 replaced `phase1.test.mjs` with shell tests                                                                                                                                                                         | `scripts/release/test-*.sh`; `.github/workflows/format.yml:90-106`                                                                                                                                                                                                                                                                                              |
| Four places read `CARGO_PKG_VERSION`: `ts --version`, which prints `package=<version> source=<git>`, DataDome's `ModuleVersion`, and ID5's `v`, which the ID5 fetch endpoint requires                                                                              | `crates/trusted-server-cli/src/run.rs:22-34`; `crates/trusted-server-core/src/integrations/datadome/protection.rs:28` and `:327`; `crates/trusted-server-identity-providers/src/id5.rs:94-96` and `:453`                                                                                                                                                        |
| A local build reports the exact tag at `HEAD` as its source, and a release build reports its full source commit                                                                                                                                                    | `crates/trusted-server-core/build.rs:99`; `crates/trusted-server-core/build_support/git_version.rs`                                                                                                                                                                                                                                                             |
| Some version strings live outside Cargo: the browser script's `VERSION`; `package.json`, which is private; the `[app] version` of two EdgeZero manifests; Spin's `[application] version`; and test fixtures                                                        | `crates/trusted-server-js/lib/src/core/index.ts:19` and `:31`; `crates/trusted-server-js/lib/package.json:3`; `crates/trusted-server-adapter-axum/axum.toml:3`; `crates/trusted-server-adapter-cloudflare/cloudflare.toml:10`; `crates/trusted-server-adapter-spin/spin.toml:5`                                                                                 |
| The repository has two lockfiles. The codegen lockfile sits inside a member, so `set-workspace-version` skips it                                                                                                                                                   | `Cargo.lock`; `crates/trusted-server-openrtb-codegen/Cargo.lock`                                                                                                                                                                                                                                                                                                |
| The changelog uses Keep a Changelog headings. `v1.2.0` added no `[1.2.0]` heading, so its entries are still under `[Unreleased]`, and the `[Unreleased]:` definition still compares from `v1.1.0`. `main` has added entries since, inside the existing `###` lists | `CHANGELOG.md`; `git show v1.2.0:CHANGELOG.md`; `git diff v1.2.0 origin/main -- CHANGELOG.md`                                                                                                                                                                                                                                                                   |
| The release verification guide prescribes things this design replaces: any strict SemVer tag, `v0.0.0-rehearsal.N` rehearsal tags, rc-branch tags as a maintainer decision, and one tag ruleset that a maintainers' team may bypass                                | `docs/guide/release-verification.md` lines 62, 70-71, 438-441, 528-531 and 542-547                                                                                                                                                                                                                                                                              |
| The EdgeZero guide page says the workspace pins "all six EdgeZero crates" to `v1.0.0`. There are eight, at `v1.1.0`                                                                                                                                                | `docs/guide/edgezero.md:11-12`; `Cargo.toml:63-70`                                                                                                                                                                                                                                                                                                              |
| Dependabot updates Cargo dependencies weekly, so bot PRs change `Cargo.toml` on `main`                                                                                                                                                                             | `.github/dependabot.yml`                                                                                                                                                                                                                                                                                                                                        |

## Alignment with the EdgeZero spec

| What Trusted Server needs                                           | EdgeZero spec at `01b8996c`                                                                 | Status                                                                                                                                                                                 |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Releases from the Releases page, then a `Finish` commit on `main`   | decision 1 (line 41); `finish-release` (lines 205-219); EdgeZero's workflow (lines 225-234) | Met: decision 1, Phase C                                                                                                                                                               |
| A build of a tag that reports the development version its tree says | decision 2 (lines 42-48)                                                                    | Met: decision 2                                                                                                                                                                        |
| A project that ships artifacts sets the tag's version in its build  | decision 2 (line 46); caller requirements (line 157); Trusted Server item 6 (line 254)      | **#585 change:** make it optional. Trusted Server reports the development version, as EdgeZero's own builds do (decision 2), because its attested build refuses a changed `Cargo.lock` |
| The App as the `main` ruleset's bypass actor                        | decision 7 (line 59); repository settings (line 240); Trusted Server item 3 (line 251)      | Met: decisions 3 and 10, Phase B                                                                                                                                                       |
| `[Unreleased]` holding only unreleased entries                      | Trusted Server item 1 (line 249)                                                            | Met: Phase A                                                                                                                                                                           |
| `main` at `1.2.1-dev`                                               | Trusted Server item 2 (line 250)                                                            | Met: Phase A                                                                                                                                                                           |
| Its own App and `release` environment                               | Trusted Server item 3 (line 251)                                                            | Met: Phase B                                                                                                                                                                           |
| A finish workflow shaped like EdgeZero's                            | Trusted Server item 4 (line 252)                                                            | Met: Phase C                                                                                                                                                                           |
| How tags and releases are made, with publication off and on         | Trusted Server item 5 (line 253)                                                            | Met: decision 4                                                                                                                                                                        |
| `verify-release-tag` in the `checks` job                            | Trusted Server item 7 (line 255)                                                            | Met: Phase C                                                                                                                                                                           |
| A pin test that accepts the action pins                             | Trusted Server item 8 (line 256); facts row (line 95)                                       | **#585 change (nit):** no longer applies. #1449 removed `phase1.test.mjs`, and no remaining release test restricts `uses:` lines                                                       |
| The same tag ruleset                                                | Trusted Server item 9 (line 257); repository settings (line 243)                            | Met: Phase B                                                                                                                                                                           |
| Crate tag and action SHA pinned together                            | Versioning the actions (line 261)                                                           | Met: decision 11                                                                                                                                                                       |
| A link to this spec                                                 | scope (line 32); Trusted Server section (line 247); link definition (line 347)              | **#585 change (nit):** link to this revision, which no longer needs revising                                                                                                           |
| Immutable releases                                                  | out of scope (line 28)                                                                      | Trusted Server keeps them as a publication precondition (decision 4). No change to #585                                                                                                |

## Design

### Phase A: align `main` (the first Trusted Server PR, now)

1. **The version.** Set `[workspace.package] version` to the version decision 8 gives, `1.2.1-dev`, then run `cargo metadata --format-version 1` at the root to refresh `Cargo.lock`. These are the two steps `set-workspace-version` runs. The codegen lockfile is left alone.
2. **The browser script version.** `index.ts` stops hard-coding `VERSION` and reads a constant set at build time. Requirements:
   - the root `[workspace.package] version` is the only source.
   - `build.rs`, a plain `npm run build` and vitest all get the same value.
   - a test fails when the built bundle's `api.version` differs from the workspace version.
   - the bundle rebuilds when the version changes.

   How the value reaches esbuild and vitest is left to the plan.

   A bundle from `TSJS_PREBUILT_DIR` must carry the same version. An operator without Node can embed bundles built elsewhere (`docs/guide/error-reference.md`, the `TSJS_PREBUILT_DIR` errors). `build.rs` copies them after checking only which bundles exist and that none is empty, so a directory kept from before a version change would ship the old `window.tsjs.version` next to the new `ts --version`. So the build fails when the prebuilt core bundle doesn't contain the workspace version as a quoted string, and the error names the expected version and the directory and says to rebuild the bundles from this tree. Checking only the core bundle is my call: only that bundle carries `window.tsjs.version`. The release build refuses `TSJS_PREBUILT_DIR` (`phase1-build.sh:16`), so this guards source builds, including the CI step in `test.yml` that builds its bundles from the same tree.

3. **Leave alone these version strings, which are not the product version:**
   - `crates/trusted-server-js/lib/package.json`, which is private.
   - the `[app] version` in `axum.toml` and `cloudflare.toml`.
   - the `[application] version` in `spin.toml`.
   - the test fixtures that write `version = "0.1.0"`.
4. **The changelog.** Move the entries `v1.2.0` shipped from `[Unreleased]` to a new `## [1.2.0] - 2026-12-23` section below it. An entry belongs there when it sits under `[Unreleased]` in `git show v1.2.0:CHANGELOG.md`, so the entries `main` added since stay under `[Unreleased]`. The `[Unreleased]:` definition then compares from `v1.2.0`, and `[1.2.0]: https://github.com/IABTechLab/trusted-server/compare/v1.1.0...v1.2.0` goes above `[1.1.0]:`. The date is the release's UTC publication date, as for `[1.1.0]` and `[1.0.0]`.
5. **Documentation.** Add the versioning page, the interim section of the release guide (see Documentation) and an `[Unreleased]` changelog entry.

Every build now sends a `-dev` or `-rc.N` version to DataDome and ID5, release builds included (decision 2). Nothing in the repository shows whether either vendor accepts a version with a suffix, and the ID5 fetch endpoint rejects a request without `v` (`id5.rs:94-95`). So before PR A merges, a test service running its build has to complete an ID5 fetch and a DataDome validation. If a vendor rejects the suffix, that one field sends only the `X.Y.Z` part of the version. That fallback is my call, and it keeps every other reader on the full version.

#### Releases before Phase C

Until the finish workflow lands, a release is made the same way, and an ordinary PR does what the `Finish` commit will do:

1. Choose `patch`, `minor` or `major` from `[Unreleased]` against decision 6. The tag is the next version after the newest tag, as the EdgeZero spec computes it (lines 122-126), for example `v1.2.1`, `v1.3.0` or `v2.0.0` after `v1.2.0`.
2. Publish it from the Releases page, targeting a commit on `main` whose `main` push build passed, as decision 4 says for publication off.
3. Open a PR titled `Finish v<V>`. It sets `main` to `X.Y.(Z+1)-dev` when that is above what `main` says, refreshes `Cargo.lock`, and, for a release, moves the `[Unreleased]` entries the tag shipped under `## [V] - <date>` and updates the link definitions the way the cut does (EdgeZero spec line 212). Merge it before anything else.

A candidate follows the same steps with `-rc.N` and "Set as a pre-release", and its PR changes only the version.

### Phase B: repository settings (an org admin)

These can happen in any order and at any time, except that the App must exist before the `main` ruleset can name it.

1. **Create the Trusted Server release App,** with the repository permission Contents, read and write, and no other, installed on `IABTechLab/trusted-server` only.
2. **Make the App the `main` ruleset's only bypass actor.** Replace ruleset 4270201's three bypass actors with the App, with bypass mode "always". Its rules don't change.
3. **Create the `release` environment,** whose deployment-branch policy admits only `main`. It holds the variable `RELEASE_APP_CLIENT_ID` and the secret `RELEASE_APP_PRIVATE_KEY`. It must exist before the workflow runs. When a job names an environment that doesn't exist, GitHub creates it with no branch policy and no key.
4. **Add the tag ruleset "Release tags are permanent":** target `tag`, include `refs/tags/v*`, rules `update` and `deletion`, with the role "Repository admin" as its only bypass actor.

### Phase C: the finish workflow (the second Trusted Server PR)

It comes after EdgeZero's first release after #585 merges, called `vA.B.C` here. Before it, a separate PR moves the eight crate pins to `tag = "vA.B.C"`, because an EdgeZero upgrade can need code changes. The same PR moves the exact `bytes`, `fastly` and `worker` pins to EdgeZero's `=` requirements at that tag, as the comment at `Cargo.toml:49-50` asks. It also corrects `docs/guide/edgezero.md:11-15`, which counts six crates, names `v1.0.0` though the pins say `v1.1.0`, and calls the pinned tag the squash merge of EdgeZero's `rc/identity` branch.

- **`release-finish.yml`,** in the shape of EdgeZero's `release.yml` (EdgeZero spec lines 225-234). The existing `release.yml` keeps its name and its jobs, so this one gets another name.
  - Triggers: pushed `v*` tags, and `workflow_dispatch` with the inputs `tag` (required) and `release-date` (optional). Workflow-level `permissions: {}`.
  - **`start`** runs on the tag push, with `permissions: actions: write`, no checkout and no secrets. It runs `gh workflow run release-finish.yml --ref main` with the tag and its UTC date, using `GITHUB_TOKEN`. The tag reaches the command through an environment variable, never inside `run:`.
  - **`finish`** runs on `workflow_dispatch` only when `github.ref` is `refs/heads/main`. It declares `environment: release`, `permissions: contents: read`, and job-level `concurrency: { group: release-finish, cancel-in-progress: false }`. It checks out with `persist-credentials: false`, mints the App token with `actions/create-github-app-token` and `permission-contents: write`, installs Rust from `rust-toolchain.toml` as `release-build.yml` does, and calls `IABTechLab/edgezero/.github/actions/finish-release@<full SHA of vA.B.C> # vA.B.C` with `tag`, `release-date` and the token. It needs no Node, because `cargo metadata` runs no build scripts.
  - Every job sets `timeout-minutes`, as the CI concurrency guard requires. `actions/*` references keep the repository's major-tag convention, and the EdgeZero action is pinned by SHA (decision 11).
- **`release-build.yml`, `checks` job.** Its first tag step is `verify-release-tag` at the same SHA, with `if: startsWith(github.ref, 'refs/tags/v')`, as the EdgeZero spec gives it (line 255). Its `github-token` defaults to `github.token`, and the job already has `contents: read` and a checkout with `persist-credentials: false`. The existing tag checks stay. The tag check runs in both workflows, so a tag that fails it moves nothing and builds nothing.
- **`scripts/release/release-tag.sh`** narrows to a release or candidate tag: `^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-rc\.[1-9][0-9]*)?$`. Its error names `vMAJOR.MINOR.PATCH or vMAJOR.MINOR.PATCH-rc.N`. A candidate is still published as a prerelease (`publish.sh:29-33`).
- **`scripts/release/publish.sh`.** Its notes start with the `[Unreleased]` section of the tagged commit's `CHANGELOG.md`, followed by the verification template. A changelog without an `[Unreleased]` heading, or with an empty one, fails before the publisher lists or creates anything. Its sparse checkout in `release.yml` adds `CHANGELOG.md`.
- **The release tests** (`scripts/release/test-publish.sh` and `test-release-workflow.sh`) cover the narrowed tag pattern, the notes, the sparse checkout, the `verify-release-tag` step and the finish workflow's shape.
- **`preview-build.yml`** (decision 9). It runs on `workflow_dispatch` from any branch that contains it. It builds the release assets, with the same build script: the Fastly wasm and package of `fastly-canonical`, and the three `ts` binaries of `build`. It saves them as workflow artifacts named `preview-<asset>`. It has no signing job, no `attestations: write` or `id-token: write` permission, no App token and no environment. `ts --version` on a preview binary shows the branch's `-dev` version and its source commit. It repeats those two jobs without their `needs: checks` rather than calling `release-build.yml`, so nothing new runs on tags, and a test keeps its assets equal to the release build's.
- **`docs/guide/release-verification.md`.** The parts that describe tags change to match. The publication preconditions, immutable releases included, stay:
  - the tag rule (line 62) names a release or candidate tag that passes the tag check, instead of any strict SemVer tag.
  - the text that leaves rc-branch tags to a maintainer's decision (lines 438-441) goes. Tags go only on commits on `main`.
  - a rehearsal in a separate repository uses a fresh candidate tag, such as `v0.1.0-rc.N` with `N` one higher each attempt, instead of `v0.0.0-rehearsal.N` (lines 70-71 and 528-531).
  - the settings checklist names the tag ruleset of Phase B instead of one ruleset that a maintainers' team may bypass (lines 542-547).
- **The release guide** gets its workflow section, and the interim section goes.

### Phase D: the first release through the workflow

A maintainer reads `[Unreleased]`, chooses the size, and publishes a candidate from the Releases page first, such as `v1.3.0-rc.1` after `v1.2.0`. The results go in a comment on the Phase C PR:

- The tag run of `release.yml` passes every tag check in `checks`, `verify-release-tag` included, and the publisher job is skipped while publication is off.
- `release-finish.yml`'s `start` job starts its `finish` job on `main`, which pushes `Finish v1.3.0-rc.1` with `1.3.1-dev` and an unchanged changelog, as the App. `main`'s CI runs on that commit.
- The release, `v1.3.0`, then gets a `Finish v1.3.0` commit that only cuts `[1.3.0]`.
- Re-running a finish run after it succeeded pushes nothing.
- A dispatched `preview-build.yml` run on a branch other than `main` saves the `preview-<asset>` artifacts and writes no attestation.

### Documentation

- **`docs/guide/versioning.md`, for operators.** Phase A adds it, and the guide sidebar lists it next to Release Verification. It covers:
  - decision 6's four surfaces.
  - the toolchain-minimum rule and the support rule.
  - what `X.Y.Z`, `X.Y.Z-rc.N` and `X.Y.Z-dev` mean, and their order.
  - that a tag's code says the development version before it (decision 2), so `ts --version`, `window.tsjs.version` and the vendor fields of a `v1.3.0` build say `1.2.1-dev`. A local build shows the tag as `source=v1.3.0` and in `x-ts-version`, and a release build shows its source commit there.
  - how to deploy: from a release tag, from a candidate to try a release early, and from a commit SHA for unreleased work.
  - where to read what a version holds: `CHANGELOG.md` and the GitHub releases.
  - that `v1.0.0`, `v1.1.0` and `v1.2.0` say `0.1.0`, and that `v1.1.0` and `v1.2.0` shipped breaking changes in minor releases.
  - what vouches for a tag. Phase C adds this topic, because none of these exists before Phases B and C: write access to create one, the tag ruleset, the tag check, and, once publication is on, the immutable release and the signed binaries described in `release-verification.md`.
- **`docs/guide/releasing.md`, for maintainers.** Phase A adds it with the interim procedure, and Phase C replaces that with the workflow:
  - choose `patch`, `minor` or `major` from `[Unreleased]` against the four surfaces, publish the next tag from the Releases page, and check that the finish run moved `main`.
  - cut a candidate.
  - publish one release at a time, and wait for its finish run.
  - while publication is on, create only the tag (decision 4), and change the publication switch only between releases.
  - pin integration branches by SHA, and get their binaries from `preview-build.yml`. A branch cut before Phase C merges `main` first.
  - recover a failed finish run, fix `[Unreleased]` when it changed after the tag, and have an admin remove a wrong tag. This part links to EdgeZero's `release-actions.md` rather than repeating it.
- **`CHANGELOG.md`** gets an `[Unreleased]` entry in Phase A for the version policy and `window.tsjs.version`, and another in Phase C for the finish workflow and the preview build.

### Effects outside the release process

- **Adapters.** Fastly, Cloudflare, Spin and Axum all embed the same `tsjs` bundle and build the same crates, so each one changes only in the version it reports. No request handling, routing or store access changes, and no adapter needs its own work.
- **Configuration.** Nothing in `trusted-server.toml`, `edgezero.toml` or the `TRUSTED_SERVER__` variables changes. The only new settings are repository settings (Phase B) and the existing `RELEASE_PUBLICATION_ENABLED` variable, which now also decides how a release is made.
- **Consent and privacy.** The DataDome `ModuleVersion` and ID5 `v` fields carry the product version, which isn't personal data. Every request that carries them today carries `0.1.0`. Only the value changes, not when they are sent. Nothing else that reaches a browser or a vendor changes, apart from `window.tsjs.version`.
- **Failure handling.** A tsjs build that can't read the workspace version fails rather than shipping a bundle without one. A prebuilt core bundle built for another version fails the build too. A tag that fails the tag check builds nothing and moves nothing. A publication whose changelog has no `[Unreleased]` section creates nothing.
- **The release build stays reproducible.** Nothing in this design edits the tagged tree before a release build, so `phase1-build.sh` and a reproduction of a release build the commit as tagged.
- **Existing deployments.** An operator who deploys from `v1.0.0`, `v1.1.0` or `v1.2.0` sees no change. The first build that reports a new version is the first one built after Phase A. Deployments pinned by commit SHA keep working, and none was pinned to a tag on an integration branch, because Trusted Server deleted those tags on 2026-12-18.

## Gotchas

- **A tag's code says the version before it.** See decision 2. Read the tag and the changelog, not `Cargo.toml`, to see what a tag is.
- **Dependabot.** A Dependabot PR that changes `Cargo.toml` starts nothing new: the finish workflow runs only on tags.
- **One release at a time.** The finish job's concurrency group keeps one pending run and cancels an older pending one, so two tags published within a minute can lose the first tag's finish run (EdgeZero spec line 315). Wait for a finish run before publishing the next tag.
- **`[Unreleased]` changed after the tag.** `finish-release` then makes no cut and fails after its version push. A PR moves the tag's entries by hand (EdgeZero spec line 316).
- **A wrong tag stays until an admin deletes it.** While it is the newest tag, every later tag fails the check (EdgeZero spec line 317).
- **No direct pushes to `main`.** With the App as the only bypass actor, no maintainer account can push straight to `main`. Release fixes go through PRs.
- **Version fields sent to vendors.** DataDome and ID5 see `-dev` and `-rc.N` versions from every build, releases included. Phase A checks that both accept them.
- **Preview builds on older branches.** A manual run uses the workflow file at the chosen branch, so a branch cut before Phase C has no `preview-build.yml` until it merges `main`.
- **The browser bundle changes with every version change.** The `tsjs` bundle and its hash change with each `Finish` commit, so browsers fetch it again.

## Follow-ups

- **Turn publication on.** That is its own decision. It covers the preconditions in `release-verification.md`, immutable releases included, and the switch to creating only the tag (decision 4).
- **Automate pin updates.** Something opens one PR that moves the crate tag and the action SHA together.
- **A security policy and a deprecation rule.** Neither was chosen for Trusted Server or for EdgeZero.
- **A check for the public surfaces,** for example a diff of the configuration schema that warns when a tag's size doesn't fit a breaking change.

## Verification

- **Phase A.**
  - `git diff --stat origin/main` lists `Cargo.toml`, `Cargo.lock`, the browser script's source, build files and tests, the two new guide pages, `docs/guide/error-reference.md`, the sidebar and `CHANGELOG.md`.
  - The full CI gate list in `CLAUDE.md` passes.
  - `ts --version` prints `package=1.2.1-dev`.
  - The `[1.2.0]` section holds exactly what `[Unreleased]` held at `v1.2.0`, and no changelog entry was dropped.
  - A `TSJS_PREBUILT_DIR` build passes with bundles built from the tree and fails with a core bundle that carries another version.
  - The new tests show that the built `api.version` equals the workspace version.
  - A test service running the PR's build logs `[datadome] protection decision=allowed api_status=200`. On a second page load with the same Edge Cookie, it logs `Identity lookup: provider=id5 outcome=found kept=1`. ID5 lookups are skipped for a new EC, and a loaded page proves nothing because DataDome fails open.
- **Phase B.** `gh api` reads show:
  - ruleset 4270201 with the App as its only bypass actor.
  - a `release` environment whose only branch policy is `main`.
  - the tag ruleset, with the repository admin role as its only bypass actor.
- **Phase C.**
  - `shellcheck` and every `scripts/release/test-*.sh` pass, with the new cases.
  - The Node pin guard, the CI concurrency guard, the domain lint on changed lines and the docs format check pass.
- **Phase D.** The results listed under Phase D are recorded.

## Review log

- **Rounds 1 to 4 (Claude Code, Opus, before the PR opened).** Checked the first design against the source and #585 at `40713240`. Round 4 found nothing blocking. Their findings are in this file's history at `82a61463`.
- **Round 5 (GitHub review on #1904, 2026-12-21 and 2026-12-23).** Three should-fix findings: the interim procedure read a tag made only on GitHub, `v1.2.0` made the first version stale, and a `TSJS_PREBUILT_DIR` build could embed a core bundle from another version. All three were fixed in `3a868187`.
- **Revision for #585 at `01b8996c` (2026-12-25).** EdgeZero's owner replaced the release PRs with releases from the Releases page and a `Finish` commit on `main` (2026-12-24). This revision follows it. The owner decided that a build of a tag reports the development version its tree says, and that the release App is the `main` ruleset's only bypass actor. #1449 had also replaced the release Node scripts with shell scripts, so Phase C now changes `release-tag.sh`, `publish.sh` and their shell tests. The interim procedure no longer reads a tag's manifest, so round 5's first fix is superseded. The other two stand.
