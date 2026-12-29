#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/../.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

export GH_REPO=Example-Org/trusted-server
export RELEASE_TAG=v1.2.3
export SOURCE_COMMIT=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
export PACKAGE_PUBLICATION_ENABLED=true

fastly=trusted-server-fastly.wasm
assets=(trusted-server-cli-aarch64-apple-darwin trusted-server-cli-x86_64-apple-darwin trusted-server-cli-x86_64-unknown-linux-gnu)
# Release files that are never packaged.
release_only=("$fastly" "$fastly.spdx.json" trusted-server-fastly.tar.gz
  "$fastly.provenance.sigstore.json" "$fastly.sbom.sigstore.json" "$fastly.rebuild-check.json")
owner=example-org
first_reference="ghcr.io/$owner/trusted-server-cli:$RELEASE_TAG-aarch64-apple-darwin"
signature_type=application/vnd.dev.sigstore.bundle.v0.3+json
mkdir "$scratch/bin" "$scratch/release" "$scratch/planned"

fail() { printf '%s\n' "$*" >&2; exit 1; }

# The expected OCI plans come from an independent, fixed fixture. The mock
# computes manifest digests from the files actually passed to ORAS.
for asset in "${assets[@]}"; do
  reference="ghcr.io/$owner/trusted-server-cli:$RELEASE_TAG-${asset#trusted-server-cli-}"
  artifact_type=application/vnd.trusted-server.cli.v1
  files=("$asset:application/octet-stream" "$asset.spdx.json:application/spdx+json"
    "$asset.provenance.sigstore.json:$signature_type"
    "$asset.sbom.sigstore.json:$signature_type")
  printf '%s\n' "$reference" >> "$scratch/references"
  layers="$scratch/layers.jsonl"
  : > "$layers"
  for layer in "${files[@]}"; do
    name=${layer%%:*}
    mime=${layer#*:}
    printf 'fictional %s\n' "$name" > "$scratch/release/$name"
    hash=$(sha256sum "$scratch/release/$name" | cut -d' ' -f1)
    printf '%s  %s\n' "$hash" "$name" >> "$scratch/release/SHA256SUMS"
    jq -nc --arg name "$name" --arg mime "$mime" --arg hash "$hash" '
      {mediaType:$mime,digest:("sha256:" + $hash),
        annotations:{"org.opencontainers.image.title":$name}}
    ' >> "$layers"
  done
  jq -n --arg artifact_type "$artifact_type" --arg repo "$GH_REPO" \
    --arg commit "$SOURCE_COMMIT" --arg tag "$RELEASE_TAG" --arg title "$asset" \
    --slurpfile layers "$layers" '
    {artifactType:$artifact_type,config:{mediaType:"application/vnd.oci.empty.v1+json"},
      layers:$layers,annotations:{"org.opencontainers.image.source":("https://github.com/" + $repo),
        "org.opencontainers.image.revision":$commit,"org.opencontainers.image.version":$tag,
        "org.opencontainers.image.title":$title,
        "org.opencontainers.image.description":($title + " from Trusted Server " + $tag
          + ", with its SPDX SBOM and Sigstore attestation bundles")}}
  ' > "$scratch/planned/${reference##*:}"
done
for name in "${release_only[@]}"; do
  printf 'fictional %s\n' "$name" > "$scratch/release/$name"
  (cd "$scratch/release" && sha256sum "$name") >> "$scratch/release/SHA256SUMS"
done
test "$(wc -l < "$scratch/release/SHA256SUMS")" -eq 18
test "$(wc -l < "$scratch/references")" -eq 3
test "$(head -n 1 "$scratch/references")" = "$first_reference"

cat > "$scratch/bin/mock" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
fail() {
  printf 'invalid-mock %s %s\n' "${0##*/}" "$*" >> "$CASE_ROOT/calls"
  printf 'Invalid %s invocation: %s\n' "${0##*/}" "$*" >&2
  exit 97
}

case "${0##*/}:$1" in
  gh:release)
    [[ $3 == "$RELEASE_TAG" ]] || fail 'unexpected tag'
    case $2 in
      view)
        printf '%s\n' 'release-view' >> "$CASE_ROOT/calls"
        [[ $4 == --repo && $5 == "$GH_REPO" && $6 == --json &&
          $7 == tagName,isDraft,isImmutable ]] || fail 'unexpected view arguments'
        jq -nc --arg tag "$RELEASE_TAG" --arg mode "$MODE" '
          {tagName:(if $mode == "wrong-tag" then "v9.9.9" else $tag end),
            isDraft:($mode == "draft"),isImmutable:($mode != "mutable")}
        '
        ;;
      download)
        printf '%s\n' 'release-download' >> "$CASE_ROOT/calls"
        [[ $4 == --repo && $5 == "$GH_REPO" && $6 == --dir && -d $7 ]] || fail 'unexpected download arguments'
        cp -RP "$CASE_ROOT/input/." "$7"
        printf '%s\n' "$7" > "$CASE_ROOT/download"
        ;;
      verify-asset)
        printf '%s\n' 'release-verify' >> "$CASE_ROOT/calls"
        [[ $4 == "$(cat "$CASE_ROOT/download")/SHA256SUMS" && $5 == --repo &&
          $6 == "$GH_REPO" ]] || fail 'must authenticate the downloaded checksums'
        [[ $MODE != unauthenticated ]] || exit 3
        touch "$CASE_ROOT/authenticated"
        ;;
      *) fail 'unexpected GitHub release operation' ;;
    esac
    ;;
  oras:manifest)
    [[ $2 == fetch ]] || fail 'unexpected manifest operation'
    [[ -f "$CASE_ROOT/authenticated" ]] || fail 'registry contacted before SHA256SUMS verification'
    reference=$3
    printf 'fetch %s\n' "$reference" >> "$CASE_ROOT/calls"
    [[ -f "$PLANNED/${reference##*:}" ]] || fail 'unexpected package reference'
    case $MODE in
      missing-credentials) printf '%s\n' 'Error: credentials not found in native keychain' >&2; exit 4 ;;
      unavailable)
        if [[ "$reference" == *-x86_64-apple-darwin ]]; then
          printf '%s\n' 'Error: 503 Service Unavailable' >&2
          exit 5
        fi ;;
      other-not-found)
        printf 'Error response from registry: failed to fetch the content of "%s": %s-other: not found\n' \
          "$reference" "$reference" >&2
        exit 1 ;;
    esac
    # The exact text the pinned ORAS 1.3.4 prints when GHCR has no such tag.
    if [[ ! -f "$CASE_ROOT/registry/${reference##*:}" ]]; then
      printf 'Error response from registry: failed to fetch the content of "%s": %s: not found\n' \
        "$reference" "$reference" >&2
      exit 1
    fi
    if [[ "$MODE" == corrupt-readback && "$reference" == *-aarch64-apple-darwin ]]; then
      jq '.layers[0].digest = "sha256:wrong"' "$CASE_ROOT/registry/${reference##*:}"
    else
      cat "$CASE_ROOT/registry/${reference##*:}"
    fi
    ;;
  oras:push)
    [[ -f "$CASE_ROOT/authenticated" ]] || fail 'pushed before SHA256SUMS verification'
    [[ $PWD == "$(cat "$CASE_ROOT/download")" ]] || fail 'must push the verified download'
    reference=$2
    printf 'push %s\n' "$reference" >> "$CASE_ROOT/calls"
    [[ -f "$PLANNED/${reference##*:}" && $3 == --artifact-type ]] || fail 'unexpected package reference or type'
    artifact_type=$4
    shift 4
    : > "$CASE_ROOT/annotations.jsonl"
    while [[ ${1:-} == --annotation ]]; do
      annotation=$2
      jq -nc --arg key "${annotation%%=*}" --arg value "${annotation#*=}" '{($key):$value}' >> "$CASE_ROOT/annotations.jsonl"
      shift 2
    done
    : > "$CASE_ROOT/layers.jsonl"
    for layer in "$@"; do
      name=${layer%%:*}
      mime=${layer#*:}
      [[ -f "$name" && -n "$mime" ]] || fail 'missing OCI layer'
      hash=$(sha256sum "$name" | cut -d' ' -f1)
      jq -nc --arg name "$name" --arg mime "$mime" --arg hash "$hash" '
        {mediaType:$mime,digest:("sha256:" + $hash),
          annotations:{"org.opencontainers.image.title":$name}}
      ' >> "$CASE_ROOT/layers.jsonl"
    done
    jq -n --arg artifact_type "$artifact_type" --slurpfile layers "$CASE_ROOT/layers.jsonl" \
      --slurpfile annotations "$CASE_ROOT/annotations.jsonl" '
      {artifactType:$artifact_type,config:{mediaType:"application/vnd.oci.empty.v1+json"},
        layers:$layers,annotations:($annotations|add)}
    ' > "$CASE_ROOT/manifest.json"
    jq -e --slurpfile plan "$PLANNED/${reference##*:}" '. == $plan[0]' "$CASE_ROOT/manifest.json" >/dev/null ||
      fail 'wrong OCI layers, annotations, or artifact type'
    jq '.annotations["org.opencontainers.image.created"] = "2026-01-01T00:00:00Z"' \
      "$CASE_ROOT/manifest.json" > "$CASE_ROOT/registry/${reference##*:}"
    ;;
  *) fail 'only read-only GitHub release operations and the scoped ORAS calls are allowed' ;;
esac
MOCK
chmod +x "$scratch/bin/mock"
ln -s mock "$scratch/bin/gh"
ln -s mock "$scratch/bin/oras"
export PATH="$scratch/bin:$PATH" PLANNED="$scratch/planned"

fixture() {
  export MODE=$1 CASE_ROOT="$scratch/$1"
  export RUNNER_TEMP="$CASE_ROOT/tmp"
  mkdir -p "$CASE_ROOT/input" "$CASE_ROOT/registry" "$RUNNER_TEMP"
  cp -RP "$scratch/release/." "$CASE_ROOT/input"
  : > "$CASE_ROOT/calls"
}

run_packages() {
  bash "$script_dir/packages.sh" > "$CASE_ROOT/output" 2>&1
}

expect_failure() {
  if run_packages; then
    cat "$CASE_ROOT/output" >&2
    fail "Expected ${MODE} to fail."
  fi
  if grep -q '^invalid-mock ' "$CASE_ROOT/calls"; then
    cat "$CASE_ROOT/output" >&2
    fail "Unexpected mock invocation in ${MODE}."
  fi
}

expect_success() {
  if ! run_packages; then
    cat "$CASE_ROOT/output" >&2
    fail "Expected ${MODE} to succeed."
  fi
}

no_pushes() {
  if grep -q '^push ' "$CASE_ROOT/calls"; then
    fail "Unexpected registry write in ${MODE}."
  fi
}

no_registry_calls() {
  if grep -Eq '^(fetch|push) ' "$CASE_ROOT/calls"; then
    fail "Unexpected registry operation in ${MODE}."
  fi
}

fixture fresh
expect_success
sed -n '1,3p' "$CASE_ROOT/calls" > "$scratch/preflight"
printf '%s\n' release-view release-download release-verify > "$scratch/expected-preflight"
diff -u "$scratch/expected-preflight" "$scratch/preflight"
sed -n '4,6s/^fetch //p' "$CASE_ROOT/calls" > "$scratch/probes"
diff -u "$scratch/references" "$scratch/probes"
sed -n 's/^push //p' "$CASE_ROOT/calls" > "$scratch/pushes"
diff -u "$scratch/references" "$scratch/pushes"

# The Fastly files stay release-only: no Fastly reference is checked or pushed.
if grep -Fq trusted-server-fastly "$CASE_ROOT/calls"; then
  fail 'The Fastly wasm must not be published as a package.'
fi

# Match all package references on a re-run, then reuse just the first tag in a
# separate partial publish. Do not write the already-correct OCI manifests.
: > "$CASE_ROOT/calls"
rm "$CASE_ROOT/authenticated"
expect_success
no_pushes

fixture partial
cp "$scratch/planned/${first_reference##*:}" "$CASE_ROOT/registry/"
expect_success
sed '1d' "$scratch/references" > "$scratch/remaining"
sed -n 's/^push //p' "$CASE_ROOT/calls" > "$scratch/pushes"
diff -u "$scratch/remaining" "$scratch/pushes"

for mode in draft mutable wrong-tag unauthenticated; do
  fixture "$mode"
  expect_failure
  no_registry_calls
  if [[ $mode == unauthenticated ]]; then
    grep -Fxq release-verify "$CASE_ROOT/calls" || fail 'Expected checksum authentication.'
  else
    printf '%s\n' release-view > "$scratch/expected-calls"
    diff -u "$scratch/expected-calls" "$CASE_ROOT/calls"
  fi
done

fixture disabled
PACKAGE_PUBLICATION_ENABLED=false expect_failure
test ! -s "$CASE_ROOT/calls"

for invalid_tag in latest v01.2.3 v1.2.3-01 v1.2.3+build; do
  fixture "invalid-tag-$invalid_tag"
  RELEASE_TAG="$invalid_tag" expect_failure
  test ! -s "$CASE_ROOT/calls"
done

fixture draft-prerelease
RELEASE_TAG=v1.2.3-rc.1 MODE=draft expect_failure
grep -Fxq release-view "$CASE_ROOT/calls" || fail 'Expected a valid prerelease tag to reach the release check.'

fixture invalid-commit
SOURCE_COMMIT=HEAD expect_failure
test ! -s "$CASE_ROOT/calls"

for mode in changed extra hidden-extra missing missing-release-only changed-release-only unplanned duplicate malformed symlink; do
  fixture "$mode"
  directory="$CASE_ROOT/input"
  asset=trusted-server-cli-x86_64-apple-darwin.spdx.json
  [[ $mode != *-release-only ]] || asset=trusted-server-fastly.tar.gz
  sums="$directory/SHA256SUMS"
  case $mode in
    changed|changed-release-only) printf 'tampered\n' >> "$directory/$asset" ;;
    extra) touch "$directory/unlisted.txt" ;;
    hidden-extra) touch "$directory/.unlisted" ;;
    missing|missing-release-only)
      grep -vF "  $asset" "$sums" > "$CASE_ROOT/receipt"
      mv "$CASE_ROOT/receipt" "$sums"
      rm "$directory/$asset"
      ;;
    unplanned)
      printf 'fictional new asset\n' > "$directory/new-asset.bin"
      (cd "$directory" && sha256sum new-asset.bin) >> "$sums"
      ;;
    duplicate) head -n 1 "$sums" > "$CASE_ROOT/duplicate"; cat "$CASE_ROOT/duplicate" >> "$sums" ;;
    malformed) printf 'broken\n' >> "$sums" ;;
    symlink) mv "$directory/$asset" "$CASE_ROOT/source"; ln -s "$CASE_ROOT/source" "$directory/$asset" ;;
  esac
  expect_failure
  grep -Fxq release-verify "$CASE_ROOT/calls" || fail 'Expected checksum authentication.'
  no_registry_calls
done

fixture symlinked-checksums
mv "$CASE_ROOT/input/SHA256SUMS" "$CASE_ROOT/receipt"
ln -s "$CASE_ROOT/receipt" "$CASE_ROOT/input/SHA256SUMS"
expect_failure
printf '%s\n' release-view release-download > "$scratch/expected-calls"
diff -u "$scratch/expected-calls" "$CASE_ROOT/calls"

# Put a mismatching manifest at the second tag. The first tag is absent, so a
# zero-write result proves the publisher checks existing tags before any push.
second_tag=$(sed -n '2s/.*://p' "$scratch/references")
for mode in wrong-type wrong-digest wrong-media reordered subject wrong-config wrong-source wrong-title; do
  fixture "$mode"
  case $mode in
    wrong-type) mutation='.artifactType = "application/vnd.example.other.v1"' ;;
    wrong-digest) mutation='.layers[0].digest = "sha256:wrong"' ;;
    wrong-media) mutation='.layers[0].mediaType = "application/gzip"' ;;
    reordered) mutation='.layers |= reverse' ;;
    subject) mutation='.subject = {mediaType:"application/vnd.oci.image.manifest.v1+json"}' ;;
    wrong-config) mutation='.config.mediaType = "application/vnd.oci.image.config.v1+json"' ;;
    wrong-source) mutation='del(.annotations["org.opencontainers.image.source"])' ;;
    wrong-title) mutation='.layers[0].annotations["org.opencontainers.image.title"] = "unexpected.bin"' ;;
  esac
  jq "$mutation" "$scratch/planned/$second_tag" > "$CASE_ROOT/registry/$second_tag"
  expect_failure
  grep -q "^fetch .*:$second_tag$" "$CASE_ROOT/calls" || fail 'Expected the conflicting tag to be checked.'
  no_pushes
done

for mode in missing-credentials unavailable other-not-found; do
  fixture "$mode"
  expect_failure
  grep -q '^fetch ' "$CASE_ROOT/calls" || fail 'Expected a registry existence check.'
  no_pushes
done

fixture corrupt-readback
expect_failure
sed -n 's/^push //p' "$CASE_ROOT/calls" > "$scratch/pushes"
printf '%s\n' "$first_reference" > "$scratch/readback-push"
diff -u "$scratch/readback-push" "$scratch/pushes"
test "$(grep -Fxc "fetch $first_reference" "$CASE_ROOT/calls")" -eq 2

dockerfile="$repo_root/Dockerfile"
node=$(awk '$1 == "nodejs" {print $2}' "$repo_root/.tool-versions")
rust=$(sed -n 's/^channel = "\([^"]*\)"$/\1/p' "$repo_root/rust-toolchain.toml")
node_pattern=${node//./\\.}
rust_pattern=${rust//./\\.}
sed -n 1p "$dockerfile" | grep -Eq '^# syntax=docker/dockerfile:1@sha256:[0-9a-f]{64}$'
grep -Eq "^FROM node:$node_pattern-bookworm-slim@sha256:[0-9a-f]{64} AS node$" "$dockerfile"
grep -Eq "^FROM rust:$rust_pattern-bookworm@sha256:[0-9a-f]{64} AS builder$" "$dockerfile"
grep -Eq '^FROM debian:bookworm-slim@sha256:[0-9a-f]{64} AS runtime$' "$dockerfile"
grep -Fq 'ENV EDGEZERO__ADAPTER__HOST=0.0.0.0' "$dockerfile"
grep -Fq 'EDGEZERO__ADAPTER__CONFIG_DIR=/config' "$dockerfile"
grep -Fq 'EDGEZERO__ADAPTER__DATA_DIR=/data' "$dockerfile"
grep -Fxq 'EXPOSE 8787' "$dockerfile"
grep -Fxq 'USER 10001:10001' "$dockerfile"
grep -Fxq 'STOPSIGNAL SIGTERM' "$dockerfile"

printf '%s\n' 'Release package tests passed'
