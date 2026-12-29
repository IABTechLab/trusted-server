#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
export GH_PROMPT_DISABLED=1

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=scripts/release/release-tag.sh
source "$script_dir/release-tag.sh"

fail() {
  echo "$*" >&2
  exit 1
}

repo=${GH_REPO:-}
tag=${RELEASE_TAG:-}
source_commit=${SOURCE_COMMIT:-}
if [[ ! $repo =~ ^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.-]+$ || $repo == */. || $repo == */.. ]] ||
  ! is_release_tag "$tag"; then
  fail 'Invalid repository or tag'
fi
[[ $source_commit =~ ^[0-9a-f]{40}$ ]] || fail 'Invalid source commit'
[[ ${RELEASE_PUBLICATION_ENABLED:-} == true ]] || fail 'Release publication is not enabled by maintainers'
[[ -n ${GH_TOKEN:-} && $GH_TOKEN != *$'\r'* && $GH_TOKEN != *$'\n'* ]] || fail 'Missing or invalid GitHub API token'

fastly=trusted-server-fastly.wasm
package=trusted-server-fastly.tar.gz
release_assets=("$fastly" trusted-server-cli-aarch64-apple-darwin trusted-server-cli-x86_64-apple-darwin trusted-server-cli-x86_64-unknown-linux-gnu)
prerelease=false
make_latest=legacy
if [[ $tag == *-* ]]; then
  prerelease=true
  make_latest=false
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
umask 077
mkdir -- release-assets

regular() {
  [[ -f $1 && ! -L $1 && -s $1 ]] || fail "Invalid file: $1"
}

exact() {
  local directory=$1 entry name
  local count=0 expected
  shift
  [[ -d $directory && ! -L $directory ]] || fail "Unexpected artifact contents: $directory"
  for entry in "$directory"/* "$directory"/.[!.]* "$directory"/..?*; do
    [[ -e $entry || -L $entry ]] || continue
    expected=false
    for name in "$@"; do
      if [[ ${entry##*/} == "$name" ]]; then
        expected=true
        break
      fi
    done
    [[ $expected == true ]] || fail "Unexpected artifact contents: $directory"
    ((count += 1))
  done
  ((count == $#)) || fail "Unexpected artifact contents: $directory"
}

hash_file() {
  sha256sum -- "$1" | cut -d' ' -f1
}

size_file() {
  echo "$(( $(wc -c < "$1") ))"
}

files=()
stage() {
  local directory=$1 file=$2 digest
  regular "$directory/$file"
  cp -- "$directory/$file" "release-assets/$file"
  digest=$(hash_file "release-assets/$file")
  printf '%s  %s\n' "$digest" "$file" >> "$work/receipt"
  files+=("$file")
}

# Reconstruct each signer's exact handoff in the original receipt order.
for name in "${release_assets[@]}"; do
  build=build/$name
  signed=signed/$name
  inputs=("$name" "$name.spdx.json")
  signed_files=()
  if [[ $name == "$fastly" ]]; then
    inputs+=("$package")
    signed_files+=("$name.rebuild-check.json")
  fi
  signed_files+=("$name.provenance.sigstore.json" "$name.sbom.sigstore.json")
  exact "$build" "${inputs[@]}"
  exact "$signed" "${signed_files[@]}" SHA256SUMS
  : > "$work/receipt"
  for file in "${inputs[@]}"; do
    stage "$build" "$file"
  done
  for file in "${signed_files[@]}"; do
    stage "$signed" "$file"
  done
  regular "$signed/SHA256SUMS"
  cmp -s -- "$work/receipt" "$signed/SHA256SUMS" || fail 'Signing handoff digest mismatch'
  cat -- "$work/receipt" >> release-assets/SHA256SUMS
done
files+=(SHA256SUMS)

valid_json() {
  jq -es 'length == 1' "$1" > /dev/null
}

# Terminate the read and bound its response before parsing any verifier output.
bounded_read() {
  local seconds=$1 limit=$2 output=$3
  shift 3
  timeout --signal=KILL "${seconds}s" "$@" | head -c "$((limit + 1))" > "$output" &&
    (($(size_file "$output") <= limit)) &&
    valid_json "$output"
}

verify_subject() {
  local name=$1 subject=$2 kind=$3 predicate=$4
  bounded_read 60 "$((256 * 1024 * 1024))" "$work/verified" \
    gh attestation verify "release-assets/$subject" --repo "$repo" \
    --bundle "release-assets/$name.$kind.sigstore.json" \
    --source-ref "refs/tags/$tag" --source-digest "$source_commit" \
    --signer-digest "$source_commit" --deny-self-hosted-runners \
    --predicate-type "$predicate" --signer-workflow "$repo/.github/workflows/release-build.yml" \
    --format json || fail "Signing bundle verification failed: $subject ($kind)"
  if [[ $kind == sbom ]]; then
    jq -e --slurpfile spdx "release-assets/$name.spdx.json" '
      type == "array" and length == 1 and ($spdx | length) == 1
      and .[0].verificationResult.statement.predicate == $spdx[0]
    ' "$work/verified" > /dev/null || fail "Signed SBOM differs from the shipped SPDX: $name"
  fi
}

# Check every signing bundle before the first mutation.
for name in "${release_assets[@]}"; do
  verify_subject "$name" "$name" provenance 'https://slsa.dev/provenance/v1'
  verify_subject "$name" "$name" sbom 'https://spdx.dev/Document/v2.3'
  if [[ $name == "$fastly" ]]; then
    verify_subject "$name" "$name.rebuild-check.json" provenance 'https://slsa.dev/provenance/v1'
    verify_subject "$name" "$package" provenance 'https://slsa.dev/provenance/v1'
    verify_subject "$name" "$package" sbom 'https://spdx.dev/Document/v2.3'
  fi
done

api_origin=https://api.github.com # allow-domain: api.github.com
upload_origin=https://uploads.github.com # allow-domain: uploads.github.com
api_limit=$((32 * 1024 * 1024))

api_read() {
  local seconds=$1 output=$2 endpoint=$3
  bounded_read "$seconds" "$api_limit" "$output" gh api "$api_origin/repos/$repo/$endpoint" \
    --hostname github.com --method GET --header 'Accept: application/vnd.github+json'
}

# Mutations use fixed origins, one request each, and no client-side replay or
# redirect. The workflow's job timeout also bounds requests after a lost reply.
api_write() {
  local method=$1 url=$2 content_type=$3 input=$4 output=$5 status
  status=$(printf 'Authorization: Bearer %s\n' "$GH_TOKEN" |
    curl --disable --proto '=https' --retry 0 --max-redirs 0 --silent --show-error \
      --request "$method" --header @- --header 'Accept: application/vnd.github+json' \
      --header "Content-Type: $content_type" --data-binary "@$input" \
      --max-filesize "$api_limit" --output "$output" --write-out '%{http_code}' --url "$url") &&
    [[ $status =~ ^2[0-9]{2}$ ]] && valid_json "$output"
}

api_read 10 "$work/ref" "git/ref/tags/$tag" || fail 'Cannot read the release tag'
jq -e --arg source "$source_commit" '
  .object.type == "commit" and .object.sha == $source
' "$work/ref" > /dev/null || fail 'Phase 1 requires a lightweight tag at SOURCE_COMMIT'

# Drafts are visible in the authenticated list and must also stop publication.
for ((page = 1; ; page++)); do
  ((page <= 1000)) || fail 'Release listing exceeded bound'
  api_read 10 "$work/list" "releases?per_page=100&page=$page" || fail 'Cannot list releases'
  count=$(jq -er 'select(type == "array") | length' "$work/list") || fail 'Invalid release listing'
  jq -e --arg tag "$tag" 'all(.[]; .tag_name != $tag)' "$work/list" > /dev/null ||
    fail 'Release or draft already exists'
  if ((count < 100)); then
    break
  fi
done

body=$(sed -e "s|{{REPOSITORY}}|$repo|g" -e "s|{{TAG}}|$tag|g" -- "$script_dir/release-notes.md")
jq -n --arg tag "$tag" --arg source "$source_commit" --arg body "$body" \
  --argjson prerelease "$prerelease" --arg latest "$make_latest" '
  {tag_name: $tag, target_commitish: $source, name: $tag, draft: true,
   prerelease: $prerelease, make_latest: $latest, body: $body}
' > "$work/request"
api_write POST "$api_origin/repos/$repo/releases" application/json "$work/request" "$work/created" ||
  fail 'Draft creation failed'
id=$(jq -er '.id | select(type == "number" and . == floor and . > 0 and . <= 9007199254740991) | floor' "$work/created") ||
  fail 'Invalid created release identity'
# Log the ID before checking the remaining fields so the operator can recover.
echo "Created release ID: $id"
jq -e --arg tag "$tag" --argjson prerelease "$prerelease" '
  .tag_name == $tag and .draft == true and .prerelease == $prerelease
' "$work/created" > /dev/null || fail 'Invalid created release identity'

: > "$work/subjects"
for file in "${files[@]}"; do
  asset=release-assets/$file
  regular "$asset"
  hash=$(hash_file "$asset")
  size=$(size_file "$asset")
  api_write POST "$upload_origin/repos/$repo/releases/$id/assets?name=$file" \
    application/octet-stream "$asset" "$work/uploaded" || fail "Asset upload failed: $file"
  jq -e --arg file "$file" --arg digest "sha256:$hash" --argjson size "$size" '
    .name == $file and .state == "uploaded" and .size == $size and .digest == $digest
  ' "$work/uploaded" > /dev/null || fail "Upload mismatch: $file"
  jq -cn --arg file "$file" --arg hash "$hash" '{name: $file, digest: {sha256: $hash}}' >> "$work/subjects"
done

jq -n --argjson prerelease "$prerelease" --arg latest "$make_latest" \
  '{draft: false, prerelease: $prerelease, make_latest: $latest}' > "$work/request"
api_write PATCH "$api_origin/repos/$repo/releases/$id" application/json "$work/request" "$work/published" ||
  fail 'Release publication failed'

# Only read failures are retried. An invalid identity or a valid proof for
# different bytes fails immediately. Both reads share one three-minute window.
deadline=$((SECONDS + 180))
poll() {
  local label=$1 limit=$2 delay remaining
  shift 2
  for delay in 0 2 5 10 20; do
    if ((SECONDS + delay >= deadline)); then
      break
    fi
    if ((delay > 0)); then
      echo "$label failed; retry in ${delay}s" >&2
      sleep "$delay"
    fi
    remaining=$((deadline - SECONDS))
    if ((remaining <= 0)); then
      break
    fi
    if ((remaining > limit)); then
      remaining=$limit
    fi
    if "$@" "$remaining"; then
      return
    fi
  done
  fail "$label failed; the release is already published"
}

read_release() {
  api_read "$1" "$work/release" "releases/$id"
}

read_proof() {
  bounded_read "$1" "$api_limit" "$work/proof" gh release verify --repo "$repo" --format json -- "$tag"
}

poll 'Published release read' 10 read_release
jq -e --argjson id "$id" --arg tag "$tag" --argjson prerelease "$prerelease" \
  --slurpfile published "$work/published" '
  $published[0].id == $id and .id == $id and .tag_name == $tag
  and .draft == false and .immutable == true and .prerelease == $prerelease
' "$work/release" > /dev/null || fail 'Published release identity or immutability mismatch'

poll 'Release attestation verification' 30 read_proof
jq -e --arg repo "$repo" --arg tag "$tag" --arg id "$id" --arg commit "$source_commit" \
  --slurpfile expected "$work/subjects" '
  .verificationResult.statement as $statement
  | ("pkg:github/" + $repo + "@" + $tag) as $uri
  | $statement._type == "https://in-toto.io/Statement/v1"
    and $statement.predicateType == "https://in-toto.io/attestation/release/v0.2"
    and $statement.predicate.repository == $repo
    and $statement.predicate.tag == $tag
    and $statement.predicate.databaseId == $id
    and ($statement.subject | type) == "array"
    and ([$statement.subject[] | select(.uri == $uri) | .digest] == [{sha1: $commit}])
    and ([$statement.subject[] | select(.uri != $uri) | {name, digest}] | sort_by(.name))
      == ($expected | sort_by(.name))
' "$work/proof" > /dev/null || fail 'Release attestation statement mismatch'

echo "Verified release: $tag signature and attestation statement match"
