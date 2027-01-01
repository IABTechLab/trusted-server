# Binary attestations Phase 2: ordinary Fastly release equality

**Issue:** #1235. **Date:** 2026-10-28.

**Status:** Gate 1 design approved and implemented in #1449. This phase-specific spec records the design contract only; rehearsal transcripts, current verification and approval notes live in #1449 comments and #1235. It opens no later gates.

## Goal and scope

Before signing a release, build `trusted-server-fastly.wasm` twice in separate fresh hosted jobs and require equality of every final byte. Build and compare `trusted-server-fastly.tar.gz` as well, using the fixed service-neutral manifest and normalized archive metadata. Publish the real result as `trusted-server-fastly.wasm.rebuild-check.json`. The canonical build remains the released binary.

The [Phase 1 spec](2026-10-09-1235-release-attestation-design.md) remains the baseline. The Phase 3 Gate 2/3 proposals require separate approval. Gate 1 approval, implementation history and rehearsal evidence are recorded on #1449 and #1235.

## Release path and authority

Canonical and reproduction jobs execute the same ordinary release procedure from the exact source commit. They vary physical roots (including a private Cargo home per role), start time, job count and umask. Approved target-scoped compiler path remapping normalizes source identity before compilation; comparison excludes no final bytes (see the [debug information amendment](#debug-information-amendment)).

Read-only comparison checks current run/attempt, expected successful jobs, direct upload-action outputs, artifact API identities/digests and bounded archive contents. It joins retained build observations to both actual binaries, compares complete bytes and writes only a genuine matched companion. Failure cannot leave a publishable matched output. Observation, comparison and writer types confer no controlled-recipe qualification.

All signing waits for Fastly equality. The isolated reusable `release-build.yml` signer performs no source checkout or producer execution. Fastly provenance names the wasm, SPDX, package and companion. Its SPDX attestation names both wasm and package; both existing bundle names remain unchanged. Before creating a release, the publisher checks exact handoff sets and signed-input receipts. Mutations remain single-shot and use the release ID; published verification remains bounded and read-only.

## Rebuild-check fields

The publisher receives a single canonical JSON document with sorted keys and one trailing newline.

| Field                                                                                   | Meaning                                                                                                                                                                          |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `version`, `profile`, `release_qualification`                                           | `1`, `ordinary-release-fastly-byte-equality-v1`, and `false`.                                                                                                                    |
| `source_commit`, `asset`, `target`, `variant`                                           | Full source commit, `trusted-server-fastly.wasm`, `wasm32-wasip1`, and `default`.                                                                                                |
| `recipe_sha256`, `cargo_lock_sha256`, `npm_lock_sha256`, `js_inventory_sha256`, `tools` | Shared build procedure, lockfile digests, fresh JS bundle inventory digest, and measured tool identities.                                                                        |
| `canonical`, `reproduction`                                                             | Workflow run and attempt, producing job ID, both authenticated upload identities, observed environment, Wasm size and digest, SPDX digest, and observed package size and digest. |
| `canonical_sha256`, `reproduction_sha256`, `package`                                    | Equal Wasm digests and the package evidence described below.                                                                                                                     |
| `outcome`, `gaps`                                                                       | Only `matched` is published. The gaps record the limits of ordinary equality.                                                                                                    |

## Compatibility, adapters and configuration

The four binary names, SPDX 2.3 predicates/companions, reusable signer identity and existing binary verification commands remain stable. Publication adds the package and companion: 19 files, with `SHA256SUMS` covering the other 18. The companion has version 1, profile `ordinary-release-fastly-byte-equality-v1` and `release_qualification:false`. Consumers must check the profile. Later controlled evidence may use the same permanent filename only under its separately approved compatibility contract.

Fastly alone gains an equality gate. The CLI binaries retain their native build/smoke requirements; the macOS amendment below adds a manual rebuild procedure. The ordinary release matrix builds each native asset once. Cloudflare and Spin are outside the published cohort and gain no release gate. No runtime configuration, consent decision or request-data collection changes. Build observations use an explicit metadata allowlist, never the inherited environment or operator secrets. The public companion includes hosted checkout/target roots and Cargo homes, UID, start time, umask/job count and locale/timezone as build metadata.

Build-only configuration remains separate from runtime config. Ordinary releases build fresh private JS bundles and refuse prebuilt and skip-build overrides. Checked preparation and composition belong to the later phase that enables them.

The existing `RELEASE_PUBLICATION_ENABLED` variable still gates signing/publication only. Release CI runs the equality gate on every push to `main` and every `v*` tag; there is no separate equality switch. Maintainers accept the cost of a second Fastly build plus comparison on each of those runs. A mismatch fails the run: on `main` the commit lacks the passing release checks required before tagging, and on a tag it prevents release. Individual build and comparison ceilings remain 90 and 10 minutes; actual timing belongs to the exact rehearsal record.

## Limits and failure handling

The unused controlled producer graph, its tests, schemas, fixtures and `jsonschema` dependency are deferred to the phase that enables them. Phase 2 retains ordinary measurement/comparison, strict JSON and bounded I/O/process helpers, Cargo-message/path checks and Fastly package production/inspection. The release tools use the workspace lockfile and preserve the shipped version selections. Ordinary equality does not establish controlled material/tool/boundary qualification, complete composition, a release index or SLSA Level 3. GNU masking WIP is excluded. Each role builds with its own fresh Cargo home, remapped to `/cargo-home`, so dependency source paths do not depend on the runner's home directory; both jobs still share the runner user and hosted image.

Input, transfer, comparison or signing failure prevents release. A real mismatch requires a decision; exclusions and weaker equality are prohibited. Existing drafts/releases are refused rather than overwritten. A failure after publication leaves an immutable release and requires the guide's read-only recovery commands, never a replacement under the same tag.

## Reproducible deployment package amendment

The 2026-11-12 review response adds an operator-downloadable package while preserving every wasm name, verification command and the permanent rebuild-check filename. This changes the earlier wasm-only Gate 1 asset/subject sets; the amendment governs those sets. No later qualification, composition or index gate opens.

The package writer uses pinned Rust `tar` and `flate2`, ustar headers, gzip level 9 with timestamp zero and OS 255, numeric owner/group zero, modes 0755 for directories and 0644 for files, and fixed member order: `trusted-server-fastly/`, `trusted-server-fastly/bin/`, `trusted-server-fastly/bin/main.wasm`, `trusted-server-fastly/fastly.toml`. The last file is the exact tracked two-line `scripts/release/fastly.toml`; the module is the exact role's final wasm. No filesystem metadata enters the archive. Writes refuse an existing destination, persist through a private temporary file and verify input/output readback.

Private observations now require a package size/digest. Each authenticated build ZIP contains exactly wasm, SPDX and package. Comparison checks both observed package identities and compares complete archive bytes. The version-1 companion keeps all wasm fields and adds `package` with `asset`, `size`, `manifest_sha256`, `canonical_sha256` and `reproduction_sha256`; each build record also carries the observed package size/digest. Both package digests must match. The `manifest_sha256` value identifies the fixed source-owned manifest embedded by the package writer. This is additive ordinary evidence, never a reinterpretation as controlled qualification.

The isolated signer admits four Fastly inputs, rechecks the package against the comparison and fixed manifest identity, attests all four in provenance and both deployable files in SPDX, and retains the same two bundle names. Native inputs remain binary plus SPDX. The publisher checks package handoff hashes and verifies its provenance and SPDX before any release mutation. The fixed set is 19 release files and 18 checksum entries. The operator deploys the verified package unchanged; local repacking remains a fallback.

Phase 3 #1463 must restore its required deferred producer helpers in its own scope, reconcile the additive package evidence and update the index before landing. Packages PR #1543 must reconcile the extra release asset/subjects. Neither dependent branch is modified by this amendment. The optional GitHub custom-predicate redesign is deferred: it would change the reviewed transport/observation trust boundary and permanent companion contract.

Regression coverage must reject a package-only mismatch despite equal wasm, changed observed package bytes, omitted package inputs/subjects and post-signing corruption. Metadata variation must preserve complete package bytes. The pinned Fastly CLI must accept the new writer's output; hosted CI and exact-input signed publication rehearsal remain separate verification obligations. Earlier `.39` evidence applies only to its original head and wasm-only release contract.

## Proposed amendment for #1923 — rebuild the macOS CLI

A verifier can rebuild either macOS CLI binary from the reviewed commit and compare its SHA-256 with the authenticated release checksum. Match the build architecture, pinned Rust and Node versions, Xcode, linker and SDK. Record the Apple tool versions in the build log. A mismatch leaves reproduction unconfirmed. The comparison covers the executable alone. Fastly retains the only automated equality gate. The release asset set, signing, Linux build paths, adapters, configuration and consent behavior stay unchanged.

Both macOS jobs and the verifier must create a fresh private `/private/tmp/ts-release` directory in one exclusive operation and stop if it exists. Use `source` for the checkout at the exact commit, `cargo-home` for Cargo, `rustup` for the compiler and standard library, and `temp` for the release script's working files and target directory. Source remapping alone cannot normalize all linker inputs. Build the release producer separately. Upload the assets from the selected checkout. Only remove a directory created by the current verifier.

`ts prebid client` needs no release-specific behavior. Since #1744 it packages a publisher-built Prebid.js with the installer embedded in the CLI, and it neither looks for a Trusted Server checkout nor runs npm.

Check the workflow outputs, their use by the clean build and the upload path. Before claiming reproduction for a revision, rebuild both macOS targets and compare them with that revision's verified release assets. Earlier rehearsals cover only their recorded inputs.

## Debug information amendment

The 2026-12-24 amendment for #855 releases the Fastly module without DWARF. `strip-fastly-wasm` copies the linked module and omits only its `.debug_*` custom sections; code, the name section, other custom sections and their original encoding stay byte-identical. The package contains the stripped module.

Each role still scans the linked module for physical roots, DWARF and the normalized source identity. Measurement then derives the stripped module again and requires it to equal the released file. The private observation gains `linked` with the linked module's `size` and `sha256`, and comparison requires both roles to agree, so equality still covers debug information. After transfer, comparison scans the released bytes for physical roots, rejects any remaining debug section and requires the name section.

The published companion, its version and profile, the 19 release files and the verification commands are unchanged. The canonical build of a tag uploads the linked module and checksums as the unsigned `fastly-diagnostics` workflow artifact for 90 days. It is outside the signing inputs and the release. Rehearsals before this amendment do not cover it.

## Verification and readiness

Pure tests cover strict documents, source/tool/JS/environment joins, archive validation, atomic output and failure cleanup. Hosted process tests cover subprocess deadlines, output caps, descendant cleanup and negative comparator behavior, and contract tests require the real sign and publication jobs to skip after a failed comparison; local process tests are not substituted for hosted evidence. Release CI (every push to `main` and every `v*` tag) builds all four binaries and the additional Fastly reproduction; pull requests run the release script and producer tests and pack the production Fastly Wasm. The pinned Fastly packaging route runs read-only in CI without deployment or local configuration changes.

The release rehearsal must verify all 19 files, immutable/prerelease/not-Latest state, actual A/B joins, both predicates and identities online/offline for all four binaries, companion provenance, SPDX equality, sums, native smoke and pinned Fastly packaging. Exact-source rehearsal evidence is recorded in #1449 and #1235.

The user approved completing Gate 1’s structured failure diagnostics before the fresh rehearsal. Typed rejection checks classify a separate canonical diagnostic, capped at 4,096 bytes, with actual measured facts or explicit `unavailable` fields. It remains a CI-only failure artifact alongside bounded stderr, never a signed or published companion. Writer failure cannot change the failed result. The negative hosted fixture must observe `mismatched` at stage `bytes`.

The existing parent issue #1235 tracks this phase; no separate tracking issue is needed.

The [Phase 2 design review log](https://github.com/IABTechLab/trusted-server/pull/1449) is in the pull request description.

## Review log

- macOS amendment, round 1 (Codex). Confirmed the build paths and release flag on both native and container builds. Added the Prebid lookup cases to the PR verification plan and called out the change to published binaries.
- macOS amendment, round 2 (Codex). Confirmed exclusive directory creation, development-only fallback and the distinction between manual reproduction and Fastly's automated gate. No blocking findings.
- Merge with #1744. Removed the Prebid project lookup requirement and its verification cases, which rounds 1 and 2 reviewed, because the lookup no longer exists. The fixed build paths and rebuild procedure are unchanged. This edit has not had a review round.
