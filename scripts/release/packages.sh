#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
export GH_PROMPT_DISABLED=1

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/release-tag.sh
source "$script_dir/release-tag.sh"

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

repo=${GH_REPO:-}
tag=${RELEASE_TAG:-}
source_commit=${SOURCE_COMMIT:-}
[[ ${PACKAGE_PUBLICATION_ENABLED:-} == true ]] || fail 'Package publication is not enabled'
[[ $repo =~ ^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.-]+$ && $repo != */. && $repo != */.. ]] ||
  fail 'Invalid GitHub repository'
is_release_tag "$tag" || fail "Not a release tag: $tag"
[[ $source_commit =~ ^[0-9a-f]{40}$ ]] || fail 'Invalid source commit'

# Only the CLI binaries become packages. The Fastly wasm and its deployable
# package stay release files, and the Axum image is published separately.
assets=(trusted-server-cli-aarch64-apple-darwin trusted-server-cli-x86_64-apple-darwin trusted-server-cli-x86_64-unknown-linux-gnu)
fastly=trusted-server-fastly.wasm
release_only=("$fastly" "$fastly.spdx.json" trusted-server-fastly.tar.gz
  "$fastly.provenance.sigstore.json" "$fastly.sbom.sigstore.json" "$fastly.rebuild-check.json")
owner=$(printf '%s' "${repo%%/*}" | tr '[:upper:]' '[:lower:]')
bundle_type=application/vnd.dev.sigstore.bundle.v0.3+json
umask 077
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/release-XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
directory=$work/assets
mkdir "$directory"

if ! gh release view "$tag" --repo "$repo" --json tagName,isDraft,isImmutable > "$work/release" ||
  ! jq -es --arg tag "$tag" '
    length == 1 and (.[0] | .tagName == $tag and .isDraft == false and .isImmutable == true)
  ' "$work/release" > /dev/null; then
  fail "Release $tag is not published and immutable"
fi
gh release download "$tag" --repo "$repo" --dir "$directory"
receipt=$directory/SHA256SUMS
[[ -f $receipt && ! -L $receipt && -s $receipt ]] || fail 'Invalid SHA256SUMS'
gh release verify-asset "$tag" "$receipt" --repo "$repo"

# The planned layers and the release-only files together define the exact
# release handoff; only the planned layers are pushed.
select_artifact() {
  local asset=$1
  reference=ghcr.io/$owner/trusted-server-cli:$tag-${asset#trusted-server-cli-}
  artifact_type=application/vnd.trusted-server.cli.v1
  files=("$asset:application/octet-stream" "$asset.spdx.json:application/spdx+json"
    "$asset.provenance.sigstore.json:$bundle_type" "$asset.sbom.sigstore.json:$bundle_type")
}

: > "$work/planned"
for asset in "${assets[@]}"; do
  select_artifact "$asset"
  for file in "${files[@]}"; do
    name=${file%%:*}
    [[ -f $directory/$name && ! -L $directory/$name ]] || fail "Missing or non-regular release file: $name"
    printf '%s\n' "$name" >> "$work/planned"
  done
done
for name in "${release_only[@]}"; do
  [[ -f $directory/$name && ! -L $directory/$name ]] || fail "Missing or non-regular release file: $name"
  printf '%s\n' "$name" >> "$work/planned"
done

: > "$work/listed"
checksum_line='^([0-9a-f]{64})  ([A-Za-z0-9._-]+)$'
while IFS= read -r line || [[ -n $line ]]; do
  [[ -n $line ]] || continue
  [[ $line =~ $checksum_line ]] || fail 'Malformed SHA256SUMS line'
  printf '%s\n' "${BASH_REMATCH[2]}" >> "$work/listed"
done < "$receipt"
if ! cmp -s <(sort "$work/listed") <(sort "$work/planned"); then
  fail 'SHA256SUMS differs from the package plan'
fi

# A hidden entry, directory, or broken symlink also changes the exact set.
shopt -s dotglob nullglob
entries=("$directory"/*)
expected_count=$(wc -l < "$work/planned")
(( ${#entries[@]} == expected_count + 1 )) ||
  fail 'Downloaded release files differ from SHA256SUMS'
if ! (cd "$directory" && sha256sum --check --strict SHA256SUMS); then
  fail 'Release checksum verification failed'
fi

prepare_manifest() {
  local asset=$1 file name hash
  select_artifact "$asset"
  annotations=(
    "org.opencontainers.image.source=https://github.com/$repo"
    "org.opencontainers.image.revision=$source_commit"
    "org.opencontainers.image.version=$tag"
    "org.opencontainers.image.title=$asset"
    "org.opencontainers.image.description=$asset from Trusted Server $tag, with its SPDX SBOM and Sigstore attestation bundles"
  )
  for file in "${files[@]}"; do
    name=${file%%:*}
    hash=$(awk -v name="$name" '$2 == name { print $1 }' "$receipt")
    printf '%s\t%s\tsha256:%s\n' "$name" "${file#*:}" "$hash"
  done | jq -Rn '[inputs | split("\t") | {title: .[0], mediaType: .[1], digest: .[2]}]' > "$work/layers"
  printf '%s\n' "${annotations[@]}" |
    jq -Rn 'reduce inputs as $line ({}; ($line | index("=")) as $at
      | .[$line[:$at]] = $line[$at + 1:])' > "$work/annotations"
}

check_manifest() {
  jq -es --arg type "$artifact_type" \
    --slurpfile expected_layers "$work/layers" --slurpfile expected_annotations "$work/annotations" '
      length == 1 and (.[0] |
        .artifactType == $type
        and .config.mediaType == "application/vnd.oci.empty.v1+json"
        and (has("subject") | not)
        and (.layers | type == "array")
        and ([.layers[] | {title: .annotations["org.opencontainers.image.title"], mediaType, digest}]
          == $expected_layers[0])
        and (.annotations as $actual | $expected_annotations[0] | to_entries
          | all(.[]; $actual[.key] == .value)))
    ' "$work/manifest" > /dev/null
}

# Check every reference before pushing any artifact. Only a registry error that
# ends by naming this exact reference as not found allows a new push. ORAS puts
# its own context, such as "failed to fetch the content of", before that ending.
: > "$work/pending"
for asset in "${assets[@]}"; do
  prepare_manifest "$asset"
  if oras manifest fetch "$reference" > "$work/manifest" 2> "$work/fetch-error"; then
    check_manifest || fail "Refusing to overwrite $reference"
    printf 'Package already published with the expected files: %s\n' "$reference"
  else
    case "$(cat "$work/fetch-error")" in
      'Error response from registry: '*": $reference: not found")
        printf '%s\n' "$asset" >> "$work/pending" ;;
      *) fail "Cannot check whether $reference exists: $(cat "$work/fetch-error")" ;;
    esac
  fi
done

while IFS= read -r asset; do
  prepare_manifest "$asset"
  args=(push "$reference" --artifact-type "$artifact_type")
  for annotation in "${annotations[@]}"; do args+=(--annotation "$annotation"); done
  (cd "$directory" && oras "${args[@]}" "${files[@]}")
  oras manifest fetch "$reference" > "$work/manifest"
  check_manifest || fail "Unexpected manifest for $reference"
  printf 'Published package: %s\n' "$reference"
done < "$work/pending"
