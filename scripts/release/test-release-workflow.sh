#!/usr/bin/env bash
set -euo pipefail

workflow=.github/workflows/release-build.yml
caller=.github/workflows/release.yml
source_commit=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
fastly=trusted-server-fastly.wasm
package=trusted-server-fastly.tar.gz
zero_hash=$(printf '%064d' 0)
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

fail() { printf '%s\n' "$1" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
size() { wc -c < "$1" | tr -d '[:space:]'; }

# Exercise the exact inline code that runs with signing permissions.
run_block() {
  awk -v name="$1" '
    $0 == "      - name: " name { step = 1; next }
    /^      - / { step = 0 }
    step && /^        run: \|$/ { run = 1; next }
    run && /^          / { print substr($0, 11); next }
    run { exit }
  ' "${2:-$workflow}"
}

job_section() {
  awk -v name="$2" '
    $0 == "  " name ":" { job = 1; next }
    job && /^  [[:alnum:]_-]+:$/ { exit }
    job
  ' "$1"
}

job_permissions() {
  awk '
    /^    permissions:$/ { permissions = 1; next }
    permissions && /^      [a-z-]+: / { print substr($0, 7); next }
    permissions { exit }
  ' | sort
}

checkout_paths() {
  awk '
    /^          sparse-checkout: \|$/ { paths = 1; next }
    paths && /^            / { print substr($0, 13); next }
    paths { exit }
  '
}

validate=$(run_block 'Validate signing inputs and retain their digests')
retain=$(run_block "Retain only this run's real bundles and signed-input digests")
[[ -n "$validate" && -n "$retain" ]] || fail 'Missing inline signer'
sign=$(job_section "$workflow" sign)
release=$(job_section "$caller" release)
packages=$(job_section "$caller" packages)
image_build=$(job_section "$caller" axum-image-build)
image=$(job_section "$caller" axum-image)
if grep -Eq '(checkout@|setup-node@|cargo |npm |contents: write)' <<< "$sign"; then
  fail 'The signing job must use fixed code and signing permissions only'
fi
if grep -Eq '(setup-node@|node |cargo |npm |phase1-build)' <<< "$release"$'\n'"$packages"; then
  fail 'Publication must run without build tools'
fi
grep -Fxq '    needs: [checks, build, fastly-comparison]' <<< "$sign"
grep -Fxq '    needs: build' <<< "$release"
for job in "$sign" "$release"; do
  grep -Fq "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && vars.RELEASE_PUBLICATION_ENABLED == 'true'" <<< "$job"
done
for job in "$packages" "$image_build"; do
  grep -Fxq '    needs: release' <<< "$job"
done
grep -Fxq '    needs: axum-image-build' <<< "$image"
for job in "$packages" "$image_build" "$image"; do
  grep -Fq "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && vars.PACKAGE_PUBLICATION_ENABLED == 'true'" <<< "$job"
done
for job in "$release" "$packages" "$image_build"; do
  [[ $(grep -c 'uses: actions/checkout@' <<< "$job") == 1 ]]
  grep -Fxq '          persist-credentials: false' <<< "$job"
done
# The signing image job runs no source; it reads only the two digests.
if grep -Fq 'uses: actions/checkout@' <<< "$image"; then
  fail 'The image attestation job must not check out source'
fi
# Each platform builds on a native runner, never under emulation.
# shellcheck disable=SC2016 # A literal GitHub expression, not a shell one.
grep -Fq 'runs-on: ${{ matrix.runner }}' <<< "$image_build"
grep -Fxq '          - platform: linux/amd64' <<< "$image_build"
grep -Fxq '            runner: ubuntu-24.04' <<< "$image_build"
grep -Fxq '          - platform: linux/arm64' <<< "$image_build"
grep -Fxq '            runner: ubuntu-24.04-arm' <<< "$image_build"
if grep -Eq 'qemu|binfmt' <<< "$image_build"; then
  fail 'The image must not be built under emulation'
fi
# The package jobs can push packages and the image job can sign attestations,
# so every action they run must be pinned to a full commit, not a movable tag.
for job in "$packages" "$image_build" "$image"; do
  uses=$(grep -E '^ +(- )?uses: ' <<< "$job")
  [[ -n "$uses" ]] || fail 'Package jobs must use actions'
  if grep -Evq '^ +(- )?uses: [A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40} # v[0-9]+\.[0-9]+\.[0-9]+$' <<< "$uses"; then
    fail 'Package jobs must pin every action to a full commit SHA with its version'
  fi
done
for job in "$release" "$packages"; do
  grep -Fxq '          sparse-checkout-cone-mode: false' <<< "$job"
  grep -Eq 'GH_SHA256: [a-f0-9]{64}$' <<< "$job"
  grep -Fq 'sha256sum --check' <<< "$job"
done
[[ $(job_permissions <<< "$release") == 'contents: write' ]]
[[ $(job_permissions <<< "$packages") == $'contents: read\npackages: write' ]]
[[ $(job_permissions <<< "$image_build") == $'contents: read\npackages: write' ]]
[[ $(job_permissions <<< "$image") == $'attestations: write\ncontents: read\nid-token: write\npackages: write' ]]
[[ $(checkout_paths <<< "$release") == $'scripts/release/publish.sh\nscripts/release/release-tag.sh\nscripts/release/release-notes.md' ]]
[[ $(checkout_paths <<< "$packages") == $'scripts/release/packages.sh\nscripts/release/release-tag.sh' ]]
grep -Fxq '          bash publisher/scripts/release/publish.sh' <<< "$release"
grep -Fxq '          bash publisher/scripts/release/packages.sh' <<< "$packages"
grep -Eq 'ORAS_SHA256: [a-f0-9]{64}$' <<< "$packages"
[[ $(grep -c '| sha256sum --check$' <<< "$packages") == 2 ]]
grep -Fq -- '--file Dockerfile' <<< "$image_build"
grep -Fq -- "--build-arg \"TRUSTED_SERVER__GIT_VERSION=\$SOURCE_COMMIT\"" <<< "$image_build"
[[ $(grep -c 'uses: actions/attest@' <<< "$sign") == 2 ]]
# Artifact names join the jobs, and nothing else checks them before a tag run.
# Derive what build and signing upload, then require signing to cover every
# built asset and the release job to download exactly those uploads.
build_job=$(job_section "$workflow" build)
# shellcheck disable=SC2016 # Literal GitHub expressions, not shell ones.
grep -Fxq '          name: release-${{ matrix.asset }}' <<< "$build_job"
# shellcheck disable=SC2016
grep -Fxq '          name: signed-${{ matrix.asset }}' <<< "$sign"
built_assets=$(
  {
    sed -n 's/^          name: release-\(trusted-server-fastly\.wasm\)$/\1/p' <<< "$(job_section "$workflow" fastly-canonical)"
    sed -n 's/^            asset: //p' <<< "$build_job"
  } | sort
)
signed_assets=$(awk '
  /^        asset:$/ { list = 1; next }
  list && /^          \[$/ { next }
  list && /^          \]$/ { exit }
  list { gsub(/[ ,]/, ""); print }
' <<< "$sign" | sort)
[[ $(grep -c . <<< "$built_assets") == 4 ]] || fail "Expected four built release assets: $built_assets"
[[ "$built_assets" == "$signed_assets" ]] || fail "Signing must cover exactly the built assets: $signed_assets"
expected_downloads=$(sed -e 's/^/release-/p' -e 's/^release-/signed-/' <<< "$built_assets" | sort)
release_downloads=$(sed -n 's/^          name: //p' <<< "$release" | sort)
[[ "$release_downloads" == "$expected_downloads" ]] ||
  fail "The release job must download exactly the build and signing uploads: $release_downloads"
grep -Fq 'actions: read' "$workflow"

# Pull requests never run release-build.yml, so run its build-root step here for
# a macOS and a Linux target. Only the Apple tools, rustup and the fixed path are
# replaced. The build and upload must then use the step's outputs.
macos_root=/private/tmp/ts-release
build_root=$(run_block 'Choose the build root')
[[ "$build_root" == *"root=$macos_root"$'\n'* ]] || fail "macOS builds must use $macos_root"
mkdir "$root/root-bin" "$root/workspace"
cat > "$root/root-bin/rustup" <<'MOCK'
#!/usr/bin/env bash
printf '%s %s\n' "$RUSTUP_HOME" "$*" >> "$RUNNER_TEMP/rustup.log"
MOCK
for tool in xcodebuild ld xcrun; do
  printf '#!/usr/bin/env bash\necho mock\n' > "$root/root-bin/$tool"
done
chmod +x "$root/root-bin/"*
commit() {
  git -C "$root/workspace" -c user.name=example -c user.email=user@example.com -c commit.gpgSign=false \
    commit --quiet --allow-empty -m "$1"
}
git -C "$root/workspace" init --quiet
commit release
release_commit=$(git -C "$root/workspace" rev-parse HEAD)
commit later
run_build_root() {
  : > "$root/$1.output"
  env -i PATH="$root/root-bin:$PATH" HOME=/home/example RUNNER_TEMP="$root" \
    GITHUB_WORKSPACE="$root/workspace" GITHUB_OUTPUT="$root/$1.output" \
    BUILD_TARGET="$1" RUST_VERSION=1.2.3 SOURCE_COMMIT="$release_commit" \
    bash -c "${build_root//"$macos_root"/$root/ts-release}" > "$root/build-root.log" 2>&1
}
expect_build_root() {
  printf 'dir=%s\ncargo-home=%s\nrustup-home=%s\ntemp=%s\n' "${@:2}" | cmp - "$root/$1.output" ||
    fail "Wrong build paths for $1"
}
run_build_root x86_64-unknown-linux-gnu || fail "Linux build root failed: $(cat "$root/build-root.log")"
expect_build_root x86_64-unknown-linux-gnu \
  "$root/workspace" /home/example/.cargo /home/example/.rustup "$root"
[[ ! -e "$root/rustup.log" ]] || fail 'Linux builds must keep the existing toolchain'
# Another user may have created the root in the shared /private/tmp.
mkdir "$root/ts-release"
if run_build_root aarch64-apple-darwin; then fail 'Reused an existing macOS build root'; fi
rmdir "$root/ts-release"
run_build_root aarch64-apple-darwin || fail "macOS build root failed: $(cat "$root/build-root.log")"
expect_build_root aarch64-apple-darwin \
  "$root/ts-release/source" "$root/ts-release/cargo-home" "$root/ts-release/rustup" "$root/ts-release/temp"
[[ $(git -C "$root/ts-release/source" rev-parse HEAD) == "$release_commit" ]] ||
  fail 'macOS builds must use the release commit'
[[ $(ls -ld "$root/ts-release") == drwx------* ]] || fail 'The macOS build root must be private'
[[ $(cat "$root/rustup.log") == "$root/ts-release/rustup toolchain install 1.2.3 --profile minimal --target aarch64-apple-darwin" ]] ||
  fail 'Install Rust in the fixed toolchain home'

build_job=$(job_section "$workflow" build)
build=$(run_block 'Build and generate the build inventory in a clean environment')
# These match workflow text literally, so their $ must not expand.
# shellcheck disable=SC2016
{
  for line in \
    '        working-directory: ${{ steps.root.outputs.dir }}' \
    '          BUILD_CARGO_HOME: ${{ steps.root.outputs.cargo-home }}' \
    '          BUILD_RUSTUP_HOME: ${{ steps.root.outputs.rustup-home }}' \
    '          BUILD_TEMP: ${{ steps.root.outputs.temp }}' \
    '          path: ${{ steps.root.outputs.dir }}/release-assets/*'; do
    grep -Fxq "$line" <<< "$build_job" || fail "Missing build path binding: $line"
  done
  for line in 'CARGO_HOME="$BUILD_CARGO_HOME"' 'RUSTUP_HOME="$BUILD_RUSTUP_HOME"' 'RUNNER_TEMP="$BUILD_TEMP"'; do
    grep -Fq "$line" <<< "$build" || fail "Missing clean build setting: $line"
  done
}

fixture() {
  mkdir release-assets comparison
  printf 'fixture %s' "$ASSET" > "release-assets/$ASSET"
  printf '{}' > "release-assets/$ASSET.spdx.json"
  [[ "$ASSET" == "$fastly" ]] || return 0
  printf 'fixture deployable package' > "release-assets/$package"
  jq -ncS --arg asset "$ASSET" --arg package "$package" --arg source "$SOURCE_COMMIT" \
    --arg wasm "$(sha "release-assets/$ASSET")" --argjson wasm_size "$(size "release-assets/$ASSET")" \
    --arg spdx "$(sha "release-assets/$ASSET.spdx.json")" --arg manifest "$(sha scripts-release-manifest)" \
    --arg pkg "$(sha "release-assets/$package")" --argjson pkg_size "$(size "release-assets/$package")" '
    def observed($job): {run_id:17,run_attempt:2,job_id:$job,size:$wasm_size,sha256:$wasm,
      package:{size:$pkg_size,sha256:$pkg}};
    {version:1,profile:"ordinary-release-fastly-byte-equality-v1",release_qualification:false,
      source_commit:$source,asset:$asset,target:"wasm32-wasip1",variant:"default",outcome:"matched",
      canonical_sha256:$wasm,reproduction_sha256:$wasm,canonical:(observed(101) + {spdx_sha256:$spdx}),
      reproduction:observed(102),package:{asset:$package,size:$pkg_size,
        canonical_sha256:$pkg,reproduction_sha256:$pkg,manifest_sha256:$manifest}}
  ' > "comparison/$ASSET.rebuild-check.json"
}

edit_receipt() {
  jq -cS "$1" "$receipt" > mutated
  mv mutated "$receipt"
}

edit_digest() {
  jq -cS --arg property "$1" --arg zero "$zero_hash" '
    setpath($property | split("."); $zero)
  ' "$receipt" > mutated
  mv mutated "$receipt"
}

check_case() (
  local asset=$1 mode=$2 receipt binary spdx expected=1 reason='' received
  local package_path="release-assets/$package"
  mkdir "$root/$asset-$mode"
  cd "$root/$asset-$mode"
  export ASSET="$asset" SOURCE_COMMIT="$source_commit" GITHUB_RUN_ID=17 GITHUB_RUN_ATTEMPT=2 GITHUB_OUTPUT=outputs
  receipt="comparison/$asset.rebuild-check.json"
  binary="release-assets/$asset"
  spdx="$binary.spdx.json"
  printf 'manifest_version = 3\nname = "trusted-server-fastly"\n' > scripts-release-manifest
  fixture
  case "$mode" in
    success|changed|empty-bundle|empty-provenance) expected=0 ;;
    earlier-attempt) expected=0; edit_receipt '.canonical.run_attempt = 1 | .reproduction.run_attempt = 1' ;;
    missing) rm "$receipt" ;;
    extra-comparison) touch comparison/unexpected ;;
    extra) touch release-assets/unexpected ;;
    missing-spdx) rm "$spdx" ;;
    symlink-binary|symlink-spdx)
      received=$binary
      [[ "$mode" == symlink-binary ]] || received=$spdx
      mv "$received" outside
      ln -s ../outside "$received" ;;
    directory-binary) rm "$binary"; mkdir "$binary" ;;
    empty) : > "$binary" ;;
    missing-package) rm "$package_path" ;;
    changed-package) printf changed > "$package_path" ;;
    package-size) edit_receipt '.package.size += 1' ;;
    package-digest) edit_digest 'package.canonical_sha256' ;;
    package-reproduction) edit_digest 'package.reproduction_sha256' ;;
    package-manifest) edit_digest 'package.manifest_sha256' ;;
    build-package) edit_digest 'reproduction.package.sha256' ;;
    source) edit_receipt '.source_commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"' ;;
    run) edit_receipt '.canonical.run_id = 18' ;;
    attempt) edit_receipt '.reproduction.run_attempt = 3' ;;
    zero-attempt) edit_receipt '.canonical.run_attempt = 0' ;;
    fractional-attempt) edit_receipt '.canonical.run_attempt = 1.5' ;;
    failed) edit_receipt '.outcome = "mismatched"' ;;
    profile) edit_receipt '.profile = "controlled-recipe"' ;;
    qualified) edit_receipt '.release_qualification = true' ;;
    binary) edit_digest 'canonical_sha256' ;;
    spdx) edit_digest 'canonical.spdx_sha256' ;;
    version) edit_receipt '.version = 2' ;;
    asset) edit_receipt '.asset = "trusted-server-cli-x86_64-unknown-linux-gnu"' ;;
    target) edit_receipt '.target = "wasm32-unknown-unknown"' ;;
    variant) edit_receipt '.variant = "example"' ;;
    reproduction-binary) edit_digest 'reproduction_sha256' ;;
    same-job) edit_receipt '.reproduction.job_id = .canonical.job_id' ;;
    job-id) edit_receipt '.canonical.job_id = 0' ;;
    fractional-job-id) edit_receipt '.reproduction.job_id = 102.5' ;;
    size) edit_receipt '.reproduction.size += 1' ;;
    build-binary) edit_digest 'reproduction.sha256' ;;
    unsorted) jq -c '{version} + del(.version)' "$receipt" > mutated; mv mutated "$receipt" ;;
    duplicate-key) sed 's/^{/{"version":0,/' "$receipt" > mutated; mv mutated "$receipt" ;;
    multiple-documents) cp "$receipt" duplicate; cat duplicate >> "$receipt" ;;
    decimal-version) sed 's/"version":1/"version":1.0/' "$receipt" > mutated; mv mutated "$receipt" ;;
    unknown-asset) ASSET=ts-example-unknown; reason='Invalid signing identity' ;;
    bad-source) SOURCE_COMMIT=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA; reason='Invalid signing identity' ;;
    bad-run) GITHUB_RUN_ID=017; reason='Invalid signing identity' ;;
    bad-attempt) GITHUB_RUN_ATTEMPT=2x; reason='Invalid signing identity' ;;
    oversized-binary) truncate -s $((512 * 1024 * 1024 + 1)) "$binary"; reason='Invalid signing input' ;;
    oversized-companion) truncate -s $((32 * 1024 * 1024 + 1)) "$receipt"; reason='Invalid signing input' ;;
    oversized-spdx) truncate -s $((32 * 1024 * 1024 + 1)) "$spdx"; reason='Invalid signing input' ;;
    *) fail "Unknown signer fixture $mode" ;;
  esac
  received=0
  env -i PATH="$PATH" ASSET="$ASSET" SOURCE_COMMIT="$SOURCE_COMMIT" GITHUB_RUN_ID="$GITHUB_RUN_ID" \
    GITHUB_RUN_ATTEMPT="$GITHUB_RUN_ATTEMPT" GITHUB_OUTPUT="$GITHUB_OUTPUT" \
    bash -c "$validate" > validation.log 2>&1 || received=$?
  [[ "$received" == "$expected" ]] || fail "$asset $mode expected signer exit $expected, got $received: $(cat validation.log)"
  if (( received != 0 )); then
    [[ ! -e inputs.sha256 ]] || fail "$asset $mode created a signing receipt"
    [[ -z "$reason" ]] || grep -Fxq "$reason" validation.log || fail "$asset $mode missed its own guard"
    exit 0
  fi

  local subjects=("$asset" "$asset.spdx.json") deployables=("$asset")
  if [[ "$asset" == "$fastly" ]]; then
    subjects+=("$package" "$asset.rebuild-check.json")
    deployables+=("$package")
  fi
  (cd release-assets && sha256sum -- "${subjects[@]}") > expected-inputs
  cmp inputs.sha256 expected-inputs
  {
    printf 'subjects<<PROVENANCE_SUBJECTS\n'
    printf 'release-assets/%s\n' "${subjects[@]}"
    printf 'PROVENANCE_SUBJECTS\nsbom_subjects<<SBOM_SUBJECTS\n'
    printf 'release-assets/%s\n' "${deployables[@]}"
    printf 'SBOM_SUBJECTS\n'
  } > expected-outputs
  cmp outputs expected-outputs

  printf 'fixture provenance' > provenance
  printf 'fixture SBOM' > sbom
  case "$mode" in
    changed) printf changed > "$binary" ;;
    empty-bundle) : > sbom ;;
    empty-provenance) : > provenance ;;
  esac
  received=0
  env -i PATH="$PATH" ASSET="$ASSET" PROVENANCE=provenance SBOM=sbom \
    bash -c "$retain" > retention.log 2>&1 || received=$?
  case "$mode" in
    changed|empty-bundle|empty-provenance)
      [[ "$received" != 0 && ! -e signed-assets ]] || fail "$asset $mode retained an invalid bundle"
      ;;
    *)
      [[ "$received" == 0 ]] || fail "$asset $mode failed to retain bundles: $(cat retention.log)"
      local bundles=("$asset.provenance.sigstore.json" "$asset.sbom.sigstore.json")
      (cd signed-assets && sha256sum -- "${bundles[@]}") >> expected-inputs
      cmp signed-assets/SHA256SUMS expected-inputs
      cmp provenance "signed-assets/${bundles[0]}"
      cmp sbom "signed-assets/${bundles[1]}"
      if [[ "$asset" == "$fastly" ]]; then
        cmp "$receipt" "signed-assets/$asset.rebuild-check.json"
      fi
      ;;
  esac
)

for mode in success earlier-attempt missing extra-comparison missing-package changed-package package-size \
  package-digest package-reproduction package-manifest build-package source run attempt zero-attempt fractional-attempt \
  failed profile qualified binary spdx version asset target variant reproduction-binary same-job job-id fractional-job-id \
  size build-binary unsorted duplicate-key multiple-documents decimal-version unknown-asset bad-source bad-run \
  bad-attempt oversized-binary oversized-companion oversized-spdx; do
  check_case "$fastly" "$mode"
done
for asset in trusted-server-cli-aarch64-apple-darwin trusted-server-cli-x86_64-apple-darwin trusted-server-cli-x86_64-unknown-linux-gnu; do
  check_case "$asset" success
  check_case "$asset" extra
done
asset=trusted-server-cli-x86_64-unknown-linux-gnu
for mode in symlink-binary symlink-spdx directory-binary missing-spdx empty changed empty-bundle empty-provenance; do
  check_case "$asset" "$mode"
done

# Test the actual early tag gates with local fixtures and no authenticated calls.
ref_guard=$(run_block 'Refuse annotated release tags')
branch_guard=$(run_block 'Refuse tags on commits outside every branch')
[[ -n "$ref_guard" && -n "$branch_guard" ]] || fail 'Missing release tag preflight'
mkdir "$root/bin"
cat > "$root/bin/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1" == api && "$2" == repos/example/project/git/ref/tags/v1.2.3 ]]
printf '%s\n' "$FIXTURE_REF"
MOCK
cat > "$root/bin/git" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1 $2 $3 $4" == "branch -r --contains $GITHUB_SHA" ]]
printf '%s\n' "$FIXTURE_BRANCH"
MOCK
chmod +x "$root/bin/gh" "$root/bin/git"
check_tag_gate() {
  env -i PATH="$root/bin:$PATH" GITHUB_SHA="$source_commit" GITHUB_REPOSITORY=example/project \
    RELEASE_TAG=v1.2.3 FIXTURE_REF="$2" FIXTURE_BRANCH="$3" bash -c "$1"
}
check_tag_gate "$ref_guard" "commit $source_commit" '' > "$root/tag.log"
for ref in "tag $source_commit" 'commit bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'; do
  if check_tag_gate "$ref_guard" "$ref" '' > "$root/tag.log"; then
    fail "Accepted invalid tag binding: $ref"
  fi
  grep -Fq 'Release tags must be lightweight tags' "$root/tag.log"
done
check_tag_gate "$branch_guard" '' origin/main > "$root/tag.log"
if check_tag_gate "$branch_guard" '' '' > "$root/tag.log"; then
  fail 'Accepted a tag whose commit has no branch'
fi
grep -Fq 'to a branch before tagging it' "$root/tag.log"

# The version gate reads only [workspace.package] and compares MAJOR.MINOR.PATCH.
version_guard=$(run_block 'Refuse tags that differ from the Cargo.toml version')
[[ -n "$version_guard" ]] || fail 'Missing release version gate'
check_version() {
  local directory="$root/version-$1"
  mkdir "$directory"
  printf '%s' "$3" > "$directory/Cargo.toml"
  (cd "$directory" && env -i PATH="$PATH" RELEASE_TAG="$2" bash -c "$version_guard") > "$root/version.log" 2>&1
}
workspace=$'[package]\nversion = "9.9.9"\n\n[workspace.package]\nedition = "2024"\nversion = "1.3.0"\n\n[workspace.dependencies]\nexample = { version = "4.5.6" }\n'
for tag in v1.3.0 v1.3.0-rc.1 v1.3.0-rehearsal.4; do
  check_version "match-$tag" "$tag" "$workspace" || fail "Refused $tag for version 1.3.0: $(cat "$root/version.log")"
done
for tag in v1.3.1 v1.4.0 v9.9.9 v0.0.0-rehearsal.1 v1.3.0.1 v1.30.0; do
  if check_version "mismatch-$tag" "$tag" "$workspace"; then fail "Accepted $tag for version 1.3.0"; fi
  grep -Fq 'does not match the Cargo.toml version 1.3.0' "$root/version.log"
done
invalid=0
for manifest in $'[workspace.package]\nedition = "2024"\n' $'[workspace.package]\nversion = "1.3.0-rc.1"\n' $'[workspace.package]\nversion = "01.3.0"\n'; do
  invalid=$((invalid + 1))
  if check_version "invalid-$invalid" v1.3.0 "$manifest"; then fail "Accepted an invalid workspace version: $manifest"; fi
  grep -Fq 'no plain [workspace.package] version' "$root/version.log"
done
repository_version=$(sed -n '/^\[workspace.package\]$/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
check_version repository "v$repository_version" "$(cat Cargo.toml)" ||
  fail "The repository's own version fails its gate: $(cat "$root/version.log")"

# Run the real image steps against a mock registry that prints buildx's text.
build_image=$(run_block 'Build and push the platform image by digest' "$caller")
combine_image=$(run_block 'Combine the platform images under the release tag' "$caller")
[[ -n "$build_image" && -n "$combine_image" ]] || fail 'Missing image steps'
amd64_digest=sha256:$(printf '%064d' 1)
arm64_digest=sha256:$(printf '%064d' 2)
index_digest=sha256:$(printf '%064d' 3)
cat > "$root/bin/uname" <<'MOCK'
#!/usr/bin/env bash
[[ "$1" == -m ]] || exit 97
printf '%s\n' "$MACHINE"
MOCK
cat > "$root/bin/docker" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
image=ghcr.io/example/trusted-server-axum-image
tag=v1.2.3
amd64=sha256:$(printf '%064d' 1)
arm64=sha256:$(printf '%064d' 2)
index=sha256:$(printf '%064d' 3)
case "$*" in
  'login ghcr.io --username example-actor --password-stdin') cat > /dev/null ;;
  'buildx create --name release-image --driver docker-container --driver-opt image=moby/buildkit:v'*'@sha256:'*' --use')
    touch "$RUNNER_TEMP/builder" ;;
  "buildx build "*" --platform ${PLATFORM:-} "*" --output type=image,name=$image,push-by-digest=true,name-canonical=true,push=true,oci-mediatypes=true --metadata-file $RUNNER_TEMP/image.json .")
    [[ -e "$RUNNER_TEMP/builder" ]] || { echo 'Built without the container builder' >&2; exit 97; }
    digest=$amd64
    [[ "$PLATFORM" != linux/arm64 ]] || digest=$arm64
    [[ "$MODE" != bad-digest ]] || digest=sha256:short
    printf '{"containerimage.digest":"%s"}\n' "$digest" > "$RUNNER_TEMP/image.json" ;;
  "buildx imagetools inspect $image:$tag")
    case "$MODE" in
      existing) echo "Name: $image:$tag" ;;
      denied) echo 'ERROR: failed to authorize: 403 Forbidden' >&2; exit 1 ;;
      *) echo "ERROR: $image:$tag: not found" >&2; exit 1 ;;
    esac ;;
  "buildx imagetools create "*" --tag $image:$tag $image@$amd64 $image@$arm64")
    touch "$RUNNER_TEMP/created" ;;
  "buildx imagetools inspect $image:$tag --format {{json .Manifest.Digest}}")
    printf '"%s"\n' "$index" ;;
  "buildx imagetools inspect $image@$index --raw")
    first=$amd64 second=$arm64 second_platform=arm64
    media=application/vnd.oci.image.index.v1+json
    source=https://github.com/Example/project revision=$SOURCE_COMMIT
    case "$MODE" in
      swapped) first=$arm64 second=$amd64 ;;
      one-platform) second_platform=amd64 ;;
      docker-list) media=application/vnd.docker.distribution.manifest.list.v2+json ;;
      no-source) source= ;;
      other-revision) revision=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb ;;
    esac
    jq -n --arg first "$first" --arg second "$second" --arg arch "$second_platform" \
      --arg media "$media" --arg source "$source" --arg revision "$revision" '
      {mediaType: $media,
        annotations: ({"org.opencontainers.image.revision": $revision}
          + if $source == "" then {} else {"org.opencontainers.image.source": $source} end),
        manifests: [{digest: $first, platform: {os: "linux", architecture: "amd64"}},
        {digest: $second, platform: {os: "linux", architecture: $arch}}]}' ;;
  *) echo "Unexpected docker call: $*" >&2; exit 97 ;;
esac
MOCK
chmod +x "$root/bin/uname" "$root/bin/docker"
check_build() {
  mkdir "$root/build-$1"
  env -i PATH="$root/bin:$PATH" MODE="$1" PLATFORM="$2" MACHINE="$3" RUNNER_TEMP="$root/build-$1" \
    GH_TOKEN=fixture GITHUB_ACTOR=example-actor GITHUB_REPOSITORY=Example/project GITHUB_REPOSITORY_OWNER=Example \
    RELEASE_TAG=v1.2.3 SOURCE_COMMIT="$source_commit" bash -c "$build_image" > "$root/image.log" 2>&1
}
check_build amd64 linux/amd64 x86_64 || fail "Refused an amd64 build: $(cat "$root/image.log")"
[[ $(cat "$root/build-amd64/digest/linux-amd64") == "$amd64_digest" ]]
check_build arm64 linux/arm64 aarch64 || fail "Refused an arm64 build: $(cat "$root/image.log")"
[[ $(cat "$root/build-arm64/digest/linux-arm64") == "$arm64_digest" ]]
for case in 'emulated linux/arm64 x86_64' 'unknown linux/riscv64 riscv64' 'bad-digest linux/amd64 x86_64'; do
  read -r mode platform machine <<< "$case"
  if check_build "$mode" "$platform" "$machine"; then fail "Recorded a bad platform image: $mode"; fi
  if grep -Fq 'Unexpected docker call' "$root/image.log"; then fail "Refused $mode only through the mock: $(cat "$root/image.log")"; fi
  [[ ! -e "$root/build-$mode/digest" || -z "$(ls -A "$root/build-$mode/digest")" ]] ||
    fail "Exposed a platform digest: $mode"
done
check_image() {
  local case_root="$root/image-$1"
  mkdir -p "$case_root/digests"
  printf '%s\n' "$amd64_digest" > "$case_root/digests/linux-amd64"
  printf '%s\n' "$arm64_digest" > "$case_root/digests/linux-arm64"
  case "$1" in
    missing-digest) rm "$case_root/digests/linux-arm64" ;;
    extra-digest) printf '%s\n' "$amd64_digest" > "$case_root/digests/linux-riscv64" ;;
    same-digest) printf '%s\n' "$amd64_digest" > "$case_root/digests/linux-arm64" ;;
    malformed-digest) printf 'sha256:short\n' > "$case_root/digests/linux-amd64" ;;
  esac
  : > "$case_root/output"
  env -i PATH="$root/bin:$PATH" MODE="$1" RUNNER_TEMP="$case_root" GITHUB_OUTPUT="$case_root/output" \
    GH_TOKEN=fixture GITHUB_ACTOR=example-actor GITHUB_REPOSITORY=Example/project GITHUB_REPOSITORY_OWNER=Example \
    RELEASE_TAG=v1.2.3 SOURCE_COMMIT="$source_commit" bash -c "$combine_image" > "$root/image.log" 2>&1
}
check_image absent || fail "Refused a first image publish: $(cat "$root/image.log")"
printf 'name=ghcr.io/example/trusted-server-axum-image\ndigest=%s\n' "$index_digest" > "$root/image-output"
cmp "$root/image-output" "$root/image-absent/output"
for mode in existing denied missing-digest extra-digest same-digest malformed-digest swapped one-platform \
  docker-list no-source other-revision; do
  if check_image "$mode"; then fail "Published an image with a bad state: $mode"; fi
  if grep -Fq 'Unexpected docker call' "$root/image.log"; then fail "Refused $mode only through the mock: $(cat "$root/image.log")"; fi
  [[ ! -s "$root/image-$mode/output" ]] || fail "Exposed an image digest for attestation: $mode"
done
for mode in existing denied missing-digest extra-digest same-digest malformed-digest; do
  [[ ! -e "$root/image-$mode/created" ]] || fail "Tagged the image before checking: $mode"
done

# Keep the operator verification snippet a usable Bash program.
awk '
  /^<!-- release-verification:end -->$/ { exit }
  /^<!-- release-verification:start -->$/ { marked = 1; next }
  marked && /^\x60\x60\x60bash$/ { script = 1; next }
  script && /^\x60\x60\x60$/ { exit }
  script { print }
' docs/guide/release-verification.md > "$root/verification.sh"
test -s "$root/verification.sh"
bash -n "$root/verification.sh"

awk '
  /^## Rebuild the macOS CLI$/ { section = 1; next }
  section && /^## / { exit }
  section && /^```bash$/ { script = 1; next }
  script && /^```$/ { exit }
  script { print }
' docs/guide/release-verification.md > "$root/rebuild.sh"
test -s "$root/rebuild.sh"
bash -n "$root/rebuild.sh"
grep -Fxq "ROOT=$macos_root" "$root/rebuild.sh" || fail "The macOS rebuild guide must use $macos_root"
# A version manager's rustup ignores RUSTUP_HOME. The guide must stop before it
# changes that installation.
cat > "$root/root-bin/rustup" <<'MOCK'
#!/usr/bin/env bash
[[ "$*" == 'show home' ]] || touch "$RUNNER_TEMP/rustup-changed"
echo /home/example/.asdf/installs/rust
MOCK
printf '#!/usr/bin/env bash\necho /example/Developer\n' > "$root/root-bin/xcode-select"
chmod +x "$root/root-bin/xcode-select"
rm -rf "$root/ts-release"
rebuild=$(< "$root/rebuild.sh")
run_rebuild() {
  env -i PATH="$root/root-bin:$PATH" HOME=/home/example RUNNER_TEMP="$root" \
    bash -c "${rebuild//\/private\/tmp/$root}" > "$root/rebuild.log" 2>&1
}
# Cargo merges configuration from every parent directory of the checkout.
mkdir "$root/.cargo"
if run_rebuild; then fail 'The rebuild guide accepted a Cargo configuration beside the build root'; fi
grep -Fq "Cargo would read $root/.cargo" "$root/rebuild.log" || fail "Rebuild guide failed early: $(cat "$root/rebuild.log")"
[[ ! -e "$root/ts-release" ]] || fail 'The rebuild guide continued with a Cargo configuration beside the build root'
rmdir "$root/.cargo"
if run_rebuild; then fail 'The rebuild guide accepted a rustup that ignores RUSTUP_HOME'; fi
grep -Fq 'This rustup ignores RUSTUP_HOME' "$root/rebuild.log" || fail "Rebuild guide failed early: $(cat "$root/rebuild.log")"
[[ ! -e "$root/rustup-changed" && ! -e "$root/ts-release/source" ]] ||
  fail 'The rebuild guide continued with a rustup that ignores RUSTUP_HOME'

# The package validator runs only in release builds, after merge. Compare its
# Fastly CLI pins with .tool-versions and with the archive that pull request CI
# downloads, so a version bump that misses the validator fails here first.
validator=scripts/release/validate-fastly-package.sh
cli_version=$(awk '$1 == "fastly" { print $2 }' .tool-versions)
cli_sha=$(sed -n 's/^ *echo "\([0-9a-f]\{64\}\)  [^ ]*fastly\.tar\.gz" | sha256sum --check$/\1/p' \
  .github/workflows/health-startup-contract.yml)
[[ -n "$cli_version" && ${#cli_sha} == 64 ]] || fail 'Missing the pinned Fastly CLI version or checksum'
for pin in "test \"\$fastly_version\" = $cli_version" "v${cli_version//./\\.}( |" "$cli_sha"; do
  grep -Fq -- "$pin" "$validator" || fail "$validator does not match the pinned Fastly CLI: $pin"
done
