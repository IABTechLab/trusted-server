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
  ' "$workflow"
}

validate=$(run_block 'Validate signing inputs and retain their digests')
retain=$(run_block "Retain only this run's real bundles and signed-input digests")
[[ -n "$validate" && -n "$retain" ]] || fail 'Missing inline signer'
sign=$(sed -n '/^  sign:$/,$p' "$workflow")
release=$(sed -n '/^  release:$/,$p' "$caller")
if grep -Eq '(checkout@|setup-node@|cargo |npm |contents: write)' <<< "$sign"; then
  fail 'The signing job must use fixed code and signing permissions only'
fi
if grep -Eq '(setup-node@|node |cargo |npm |phase1-build)' <<< "$release"; then
  fail 'Publication must run without build tools'
fi
grep -Fxq '    needs: [checks, build, fastly-comparison]' <<< "$sign"
grep -Fxq '    needs: build' <<< "$release"
for job in "$sign" "$release"; do
  grep -Fq "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && vars.RELEASE_PUBLICATION_ENABLED == 'true'" <<< "$job"
done
[[ $(grep -c 'uses: actions/attest@' <<< "$sign") == 2 ]]
grep -Fq 'actions: read' "$workflow"

# macOS builds run from fixed paths so a verifier can reproduce the bytes, and
# the build and upload must use that same root. The patterns match workflow
# text literally, so their $ must not expand.
# shellcheck disable=SC2016
check_macos_build_root() {
  local build_root build_job path
  build_root=$(run_block 'Choose the build root')
  grep -Fxq 'if [[ "$BUILD_TARGET" == *-apple-darwin ]]; then' <<< "$build_root" ||
    fail 'macOS targets must choose the fixed build root'
  grep -Fxq '  root=/private/tmp/ts-release' <<< "$build_root" ||
    fail 'macOS builds must use /private/tmp/ts-release'
  for path in source cargo-home rustup temp; do
    grep -Fq "\"\$root/$path\"" <<< "$build_root" ||
      fail "macOS builds must use /private/tmp/ts-release/$path"
  done
  build_job=$(sed -n '/^  build:$/,/^  [a-z-]*:$/p' "$workflow")
  grep -Fxq '        working-directory: ${{ steps.root.outputs.dir }}' <<< "$build_job" ||
    fail 'The build must run in the chosen root'
  grep -Fxq '          path: ${{ steps.root.outputs.dir }}/release-assets/*' <<< "$build_job" ||
    fail 'The upload must read the assets from the chosen root'
  grep -Fq 'RUSTUP_HOME="$BUILD_RUSTUP_HOME"' <<< "$build_job" ||
    fail 'The build must use the chosen toolchain home'
}
check_macos_build_root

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
    asset) edit_receipt '.asset = "ts-x86_64-unknown-linux-gnu"' ;;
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
for asset in ts-aarch64-apple-darwin ts-x86_64-apple-darwin ts-x86_64-unknown-linux-gnu; do
  check_case "$asset" success
  check_case "$asset" extra
done
asset=ts-x86_64-unknown-linux-gnu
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
