# Release packages on GHCR

- **Issues:** part of [#1235](https://github.com/IABTechLab/trusted-server/issues/1235)
  (attested releases); publishes the native Axum image described in
  [#1236](https://github.com/IABTechLab/trusted-server/issues/1236)
- **Date:** 2026-11-11
- **Status:** proposed, in review with its implementation PR
- **Builds on:** #1449 (Phase 2 attested releases), merged

## Problem

A rehearsal release publishes 19 assets, and each run also lists 12 internal
workflow artifacts. Operators could not tell which files to use. The workspace
has a native Axum container recipe, and release tags need a published image
built from that same recipe.

## Goals

- Mirror each published release into GHCR as `trusted-server-cli` (tag
  `<tag>-<target>`) and `trusted-server-fastly` (tag `<tag>`). Each package
  holds one binary with its SPDX SBOM and Sigstore bundles. The Fastly package
  also holds `trusted-server-fastly.tar.gz`, the package operators deploy, which
  the wasm's bundles cover, and the rebuild check. Every release file except
  `SHA256SUMS` is in exactly one package, and every file is one OCI layer whose
  digest is its `SHA256SUMS` entry.
- Publish the Axum server as `trusted-server-axum:<tag>`, a container image with
  GitHub build provenance, using the existing native container runtime contract.
- Link each package to the source repository.
- Keep the release itself unchanged: packages add no trust, and verification
  stays the release verification procedure.

## Non-goals

- Changing the internal workflow artifacts.
- Making Axum a supported production target. Axum stays development status, and
  the image says so.
- Changes to the native container’s configuration, storage, listener or
  lifecycle behavior.
- A `linux/arm64` image.
- Adding the image to the reproducible release cohort: no rebuild check or SBOM
  covers it.

## Scope note

#1236 lists image publishing as a non-goal owned by #897 (`ts up`, using the
stackpop/edgezero#399 recipe). Publishing the Axum image here takes on that part
of #897 early, so release tags ship a matching image. If #897 or #1236's spec
chooses another recipe, the `axum-image` job is the one place to change.

## Approaches

1. **A publisher job after the release (chosen).** A `packages` job downloads
   the published release by tag, authenticates `SHA256SUMS`, checks every file
   against it, and pushes with a pinned, checksum-verified `oras`. It reuses the
   release's attestations; the files keep their digests.
2. **Push from the signing jobs.** Earlier, but gives signing jobs registry
   authority and can publish packages for a release that later fails.
3. **Per-platform archives in the release.** Shortens the asset list, but changes
   the attested release format and every verification command.

## Design

### Binary packages

- `PACKAGE_PUBLICATION_ENABLED=true` gates both new jobs, separately from
  `RELEASE_PUBLICATION_ENABLED`. Both need the `release` job to succeed.
- The `packages` job has only `contents: read` and `packages: write`. It
  sparse-checks out the Bash package publisher and shared release tag validator.
- `packages.sh`:
  - requires a published immutable release;
  - authenticates `SHA256SUMS` with `gh release verify-asset`;
  - requires the download to equal `SHA256SUMS` exactly;
  - refuses a release file that no package carries, so a new release asset
    stops the job instead of being left out.
- **Existing tags.**
  - Only a registry error that ends in `<reference>: not found` means a tag is
    absent. ORAS puts its own context before that ending. Any other lookup
    error stops the job.
  - A tag already holding exactly the planned files (the same layers and
    annotations, an empty config, and no `subject`) is kept. This makes a
    re-run finish a partial publish.
  - A tag holding anything else stops the job before it pushes.
  - Each pushed manifest is checked layer by layer: media type, digest, title,
    order and annotations.
- GHCR tags are mutable. The refusal applies only at publish time, so the docs
  tell users to verify pulled files, or an image by its digest.

### Axum image

- **Build.** The job builds the tagged source with the workspace-root
  Dockerfile and `--locked`. The pinned Rust and Node build stages produce the
  native binary and fresh JS bundles. The base images and the Dockerfile
  frontend are pinned by digest. The `TRUSTED_SERVER__GIT_VERSION` build
  argument embeds the release source commit. The job sets no
  `NATIVE_FEATURES`, so the image has the local providers only.
- **Runtime.** The Debian slim image runs as UID and GID `10001`, listens on
  container port `8787`, and uses `/config` and `/data` for prepared runtime
  inputs and data. A read-only root uses writable `/data` and `/tmp`. The
  entrypoint handles SIGTERM through EdgeZero’s graceful shutdown.
- **Configuration.** Supply operator configuration and secrets at runtime as
  described in the [native container guide](../../guide/native-container.md).
- **Publishing job.** `axum-image` refuses an existing tag at publish time. It
  checks the pushed digest, then attaches build provenance to it with
  `actions/attest`.
  - The job holds `packages`, `id-token` and `attestations` write while
    BuildKit runs the build. BuildKit does not expose those credentials to
    build steps.
  - Splitting the build from the push is a possible hardening.
- **Shared recipe.** The native-container CI workflow runs the same image
  recipe used by the package job.

## Test plan

- **`test-packages.sh`:** exact package mapping, authenticated checksums,
  manifest verification, first publish, partial-publish completion and
  rejection of conflicting tags, registry errors and unpublished releases.
- **`test-release-workflow.sh`:** verify the publisher checkout, the package
  publisher’s sparse inputs and pinned ORAS, the package job’s permissions,
  and the publication gates. It also runs the inline image step against a mock
  registry: a first publish, an existing tag, another lookup error, and a tag
  that moved after the push.
- **Native-container CI:** build and smoke the shared Axum image with prepared
  configuration, a read-only root, non-root execution and SIGTERM draining.
- **A fork rehearsal of a release tag.**
  - It publishes all packages and the image.
  - Each layer digest matches `SHA256SUMS`, and the packages are pullable
    anonymously.
  - `gh attestation verify` passes for a pulled CLI binary and for the image
    digest.

## Rollout

1. **Rehearse.** Before enabling publication, a fork rehearsal of the exact
   commit must pass, including a first publish to packages that did not exist.
2. **Merge.** Both jobs stay skipped until a maintainer sets
   `PACKAGE_PUBLICATION_ENABLED`.
3. **After the first publish.** A maintainer checks each package's visibility
   and repository link under the organization's Packages settings.

## Failure and recovery

- **`packages` fails partway.** Re-run the failed job. Matching tags are kept
  and the rest are pushed.
- **A tag holds other content.** The job stops before pushing. A maintainer
  investigates, deletes the wrong version, then re-runs.
- **`axum-image` fails after pushing** (for example during attestation). Delete
  that package version, then re-run. The job refuses an existing tag rather
  than attesting an image it cannot prove it built.
- **`release` fails after publishing.** Both package jobs stay skipped, and the
  release job cannot be re-run for an existing release. That release gets no
  packages.

## Review log

### Round 1 (agent review, 2026-11-11)

Nothing blocking. These findings were applied:

- **TLS roots.** The "system CA store" claim was wrong; it is now corrected.
- **Bridge-network smoke case.** Added. It proves the image listens
  off-loopback with its own defaults, and the smoke checks the image user.
- **Shutdown.** `STOPSIGNAL SIGINT`, because PID 1 ignored SIGTERM.
- **Existing tags.** "Absent" now means only not-found, and a re-run completes a
  partial publish. The "write-once" wording now states that tags are mutable.
- **Recovery.** Steps for partial publishes and failed attestations, in the
  spec and in the maintainer checklist.
- **Image verification.** The docs now verify an image by its digest, then run
  that digest.
- **Scope.** The overlap with #897 and #1236 is stated, and the image is marked
  development status.
- **Spec gaps filled.** Header, test plan, rollout, failure, and the
  differences from #1236's proposed contract.
- **Smaller fixes.**
  - A test pins the Dockerfile's Node and Rust tags to the repository pins.
  - The image embeds the source commit.
  - `SHA256SUMS` is authenticated before mirroring.
  - The docs say `PORT` is ignored inside the image.
  - `RUSTUP_TOOLCHAIN` stops rustup from downloading targets.

Not changed:

- Splitting the image build from its push. Recorded above as a possible
  hardening.
- GHCR repository linking on the organization. Rollout checks it.

### Round 2 (agent review, 2026-11-11)

Nothing blocking. Round 2 confirmed every round 1 change in the code. These
findings were applied:

- **Stale comment.** The workflow comment still said "write-once"; it is now
  corrected.
- **`PORT` precedence.** `PORT` is now read only as the fallback, so a
  malformed `PORT` no longer stops the image. `PORT=0` gets an error named for
  `PORT`.
- **Not-found detection.** It now matches only `<reference>: not found`, in
  both the script and the workflow. A test feeds it an unrelated
  "credentials not found" message.
- **Exact match on re-run.** A kept tag must also have the empty config and no
  `subject`. The `.37` manifest confirms what oras pushes.
- **ORAS prerequisite.** The guide now names ORAS and Docker Buildx.
- **First-publish rehearsal.** Rollout and the maintainer checklist now require
  one before enabling publication. In rehearsal `.37`, GHCR answered
  `<reference>: not found` for packages that did not exist yet, so the
  anchored check accepts a first publish.

Not changed: when a wait times out, the smoke does not print the container log.
The existing native cases behave the same way.

### Base update (2026-11-12)

Phase 2 added `trusted-server-fastly.tar.gz` to the release and made it the
documented Fastly deploy path. The Fastly package now carries it, and
`checkDownload` refuses any release file that no package carries. Before this,
the plan omitted the archive and the tests could not notice, because their
fixture release was built from the plan itself.

### Maintainer review (2026-12-25)

- **Not-found detection.** The Bash port of the publisher accepted three exact
  messages, and ORAS 1.3.4 prints none of them, so every first publish stopped.
  The mock printed one of the three, so the tests passed. The publisher now
  matches the end of the registry error, as the Node version did, and the mock
  prints the real text.
- **Rehearsal still needed.** Rehearsals `.37`, `.38` and `.41` ran the Node
  publisher and an earlier Dockerfile. No rehearsal has run the Bash publisher
  or the shared Dockerfile through these jobs, so rollout step 1 is still open.
- **SBOM check in the guide.** The snippet now sets the variables the shared
  loop reads. Without them the loop checked nothing and succeeded.
- **Image job.** It no longer asks for a storage record it has no permission to
  create, and a test now runs its build step.
