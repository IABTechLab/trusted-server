#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
mkdir "$root/bin"

# Only the publisher's transport and verifier commands are replaced. Each mock
# checks its arguments and records requests independently of the publisher.
cat > "$root/bin/mock" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail

fail() { echo "Invalid ${0##*/} invocation: $*" >&2; exit 97; }
prerelease=true
latest=false
if [[ $MODE == stable ]]; then
  prerelease=false
  latest=legacy
fi
case "${0##*/}" in
  curl)
    [[ $1 == --disable && $2 == --proto && $3 == '=https' &&
      $4 == --retry && $5 == 0 && $6 == --max-redirs && $7 == 0 ]] ||
      fail 'missing single-shot HTTPS options'
    shift 7
    while (($#)); do
      case $1 in
        --request) method=$2; shift 2 ;;
        --header)
          if [[ $2 == @- ]]; then
            IFS= read -r authorization
          fi
          shift 2 ;;
        --data-binary) request=${2#@}; shift 2 ;;
        --output) output=$2; shift 2 ;;
        --url) url=$2; shift 2 ;;
        --max-filesize|--write-out) shift 2 ;;
        --silent|--show-error) shift ;;
        *) fail 'unexpected curl argument' ;;
      esac
    done
    [[ ${authorization:-} == 'Authorization: Bearer fictional-token' ]] ||
      fail 'missing explicit credential'
    case "$method $url" in
      "POST https://api.github.com/repos/example/project/releases") # allow-domain: api.github.com
        echo create >> calls
        jq -e --arg tag "$RELEASE_TAG" --arg commit "$SOURCE_COMMIT" \
          --argjson prerelease "$prerelease" --arg latest "$latest" '
          .tag_name == $tag and .name == $tag and .target_commitish == $commit
          and .draft == true and .prerelease == $prerelease and .make_latest == $latest
          and (.body | contains("docs/guide/release-verification.md"))
          and (.body | contains("/blob/" + $tag + "/"))
          and (.body | contains("stay editable after publication"))
          and (.body | contains("{{") or contains("```") | not)
        ' "$request" > /dev/null || fail 'invalid draft request'
        if [[ $MODE == create-error ]]; then
          printf 502
          exit
        fi
        created_tag=$RELEASE_TAG
        draft=true
        case $MODE in
          created-wrong-tag) created_tag=v9.9.9 ;;
          created-not-draft) draft=false ;;
          created-prerelease-flipped) prerelease=false ;;
        esac
        jq -n --arg tag "$created_tag" --argjson draft "$draft" --argjson prerelease "$prerelease" \
          '{id: 42, tag_name: $tag, draft: $draft, prerelease: $prerelease}' > "$output"
        printf 201
        ;;
      "POST https://uploads.github.com/repos/example/project/releases/42/assets?name="*) # allow-domain: uploads.github.com
        echo upload >> calls
        name=${url##*=}
        [[ "$request" == "release-assets/$name" ]] || fail 'unexpected upload path'
        if [[ $MODE == upload-error ]]; then
          printf 502
          exit
        fi
        hash=$(sha256sum -- "$request" | cut -d' ' -f1)
        size=$(( $(wc -c < "$request") ))
        case $MODE in
          upload-digest) hash=wrong ;;
          upload-size) ((size += 1)) ;;
        esac
        jq -n --arg name "$name" --arg hash "$hash" --argjson size "$size" \
          '{name: $name, state: "uploaded", size: $size, digest: ("sha256:" + $hash)}' > "$output"
        jq -c --arg hash "$hash" '{name, digest: {sha256: $hash}}' "$output" >> uploaded
        printf 201
        ;;
      "PATCH https://api.github.com/repos/example/project/releases/42") # allow-domain: api.github.com
        echo publish >> calls
        jq -e --argjson prerelease "$prerelease" --arg latest "$latest" '
          . == {draft: false, prerelease: $prerelease, make_latest: $latest}
        ' "$request" > /dev/null || fail 'invalid publish request'
        if [[ $MODE == publish-error ]]; then
          printf 502
          exit
        fi
        if [[ $MODE == published-response-wrong-id ]]; then
          echo '{"id":43}' > "$output"
        else
          echo '{"id":42}' > "$output"
        fi
        printf 200
        ;;
      *) fail 'unexpected mutation endpoint' ;;
    esac
    ;;
  gh)
    [[ $GH_TOKEN == fictional-token ]] || fail 'missing GitHub credential'
    case "$1 $2" in
      'attestation verify')
        echo bundle >> calls
        [[ $# == 20 && $4 == --repo && $5 == example/project &&
          $6 == --bundle && $8 == --source-ref && $9 == "refs/tags/$RELEASE_TAG" &&
          ${10} == --source-digest && ${11} == "$SOURCE_COMMIT" &&
          ${12} == --signer-digest && ${13} == "$SOURCE_COMMIT" &&
          ${14} == --deny-self-hosted-runners && ${15} == --predicate-type &&
          ${17} == --signer-workflow && ${18} == example/project/.github/workflows/release-build.yml &&
          ${19} == --format && ${20} == json ]] ||
          fail 'unexpected verifier options'
        [[ -s $3 && -s $7 ]] || fail 'missing subject or bundle'
        if [[ $MODE == bundle-verification-failure ||
          ($MODE == package-provenance-failure && $3 == */trusted-server-fastly.tar.gz && $7 == *.provenance.sigstore.json) ||
          ($MODE == package-sbom-failure && $3 == */trusted-server-fastly.tar.gz && $7 == *.sbom.sigstore.json) ]]; then
          exit 2
        fi
        case $7 in
          *.sbom.sigstore.json)
            [[ ${16} == 'https://spdx.dev/Document/v2.3' ]] || fail 'unexpected SPDX predicate'
            spdx=${7%.sbom.sigstore.json}.spdx.json
            case $MODE in
              bundle-sbom-mismatch)
                echo '[{"verificationResult":{"statement":{"predicate":{"wrong":true}}}}]'
                ;;
              bundle-sbom-duplicate)
                jq -nc --slurpfile spdx "$spdx" '
                  {verificationResult: {statement: {predicate: $spdx[0]}}} | [., .]
                '
                ;;
              *)
                jq -nc --slurpfile spdx "$spdx" '
                  [{verificationResult: {statement: {predicate: $spdx[0]}}}]
                '
                ;;
            esac
            ;;
          *.provenance.sigstore.json)
            [[ ${16} == 'https://slsa.dev/provenance/v1' ]] || fail 'unexpected provenance predicate'
            echo '[]'
            ;;
          *) fail 'unexpected bundle' ;;
        esac
        ;;
      'release verify')
        [[ $# == 8 && $3 == --repo && $4 == example/project && $5 == --format &&
          $6 == json && $7 == -- && $8 == "$RELEASE_TAG" ]] || fail 'unexpected release verifier options'
        echo proof >> calls
        case $MODE in
          attestation-never) exit 2 ;;
          attestation-late) [[ $(grep -c '^proof$' calls) != 1 ]] || exit 2 ;;
          attestation-malformed) echo wrong; exit ;;
        esac
        jq -n --arg tag "$RELEASE_TAG" --arg source "$SOURCE_COMMIT" \
          --arg mode "$MODE" --slurpfile assets uploaded '
          {verificationResult: {statement: {
            _type: "https://in-toto.io/Statement/v1",
            predicateType: "https://in-toto.io/attestation/release/v0.2",
            predicate: {databaseId: "42", repository: "example/project", tag: $tag},
            subject: ([{uri: ("pkg:github/example/project@" + $tag), digest: {sha1: $source}}] + $assets)
          }}}
          | .verificationResult.statement |= (
            if $mode == "attestation-wrong-tag" then .predicate.tag = "v9.9.9"
            elif $mode == "attestation-wrong-id" then .predicate.databaseId = "43"
            elif $mode == "attestation-wrong-repository" then .predicate.repository = "example/other"
            elif $mode == "attestation-wrong-source" then .subject[0].digest.sha1 = "wrong"
            elif $mode == "attestation-wrong-assets" then .subject[1].digest.sha256 = "wrong"
            elif $mode == "attestation-missing-asset" then .subject |= .[:-1]
            elif $mode == "attestation-extra-asset" then .subject += [{name: "foreign", digest: {sha256: "bad"}}]
            elif $mode == "attestation-duplicate-subject" then .subject[-1] = .subject[1]
            else . end
          )
        '
        ;;
      *)
        [[ $# == 8 && $1 == api && $3 == --hostname && $4 == github.com &&
          $5 == --method && $6 == GET && $7 == --header &&
          $8 == 'Accept: application/vnd.github+json' ]] || fail 'unexpected read options'
        case $2 in
          "https://api.github.com/repos/example/project/git/ref/tags/$RELEASE_TAG") # allow-domain: api.github.com
            echo tag >> calls
            object_type=commit
            tag_commit=$SOURCE_COMMIT
            case $MODE in
              annotated-tag) object_type=tag ;;
              wrong-tag-commit) tag_commit=wrong ;;
              missing-tag) exit 2 ;;
              malformed-tag) echo wrong; exit ;;
            esac
            jq -n --arg type "$object_type" --arg sha "$tag_commit" '{object: {type: $type, sha: $sha}}'
            ;;
          "https://api.github.com/repos/example/project/releases?per_page=100&page="*) # allow-domain: api.github.com
            echo listing >> calls
            case "$MODE:${2##*=}" in
              draft:1|draft-page-2:2) jq -n --arg tag "$RELEASE_TAG" '[{tag_name: $tag, draft: true}]' ;;
              draft-page-2:1) jq -n '[range(100) | {tag_name: "v1.0.0-\(.)"}]' ;;
              api-error:*) exit 2 ;;
              *) echo '[]' ;;
            esac
            ;;
          'https://api.github.com/repos/example/project/releases/42') # allow-domain: api.github.com
            echo identity >> calls
            id=42
            tag=$RELEASE_TAG
            draft=false
            immutable=true
            case $MODE in
              identity-never) exit 2 ;;
              identity-late) [[ $(grep -c '^identity$' calls) != 1 ]] || exit 2 ;;
              mutable) immutable=false ;;
              wrong-id) id=43 ;;
              published-wrong-tag) tag=v9.9.9 ;;
              published-draft) draft=true ;;
              published-prerelease-flipped) prerelease=false ;;
            esac
            jq -n --arg tag "$tag" --argjson id "$id" --argjson draft "$draft" \
              --argjson immutable "$immutable" --argjson prerelease "$prerelease" \
              '{id: $id, tag_name: $tag, draft: $draft, immutable: $immutable, prerelease: $prerelease}'
            ;;
          *) fail 'unexpected read endpoint' ;;
        esac
        ;;
    esac
    ;;
  sleep)
    [[ $# == 1 && $1 =~ ^(2|5|10|20)$ ]] || fail 'retry outside policy'
    echo "wait $1" >> calls
    ;;
  *) fail 'unexpected mock program' ;;
esac
MOCK
chmod +x "$root/bin/mock"
for program in curl gh sleep; do
  ln -s mock "$root/bin/$program"
done

fastly=trusted-server-fastly.wasm
package=trusted-server-fastly.tar.gz
companion=$fastly.rebuild-check.json
assets=("$fastly" trusted-server-cli-aarch64-apple-darwin trusted-server-cli-x86_64-apple-darwin trusted-server-cli-x86_64-unknown-linux-gnu)
printf -v commit '%040d' 1
mkdir "$root/fixture"
for asset in "${assets[@]}"; do
  build=$root/fixture/build/$asset
  signed=$root/fixture/signed/$asset
  mkdir -p "$build" "$signed"
  printf 'fixture %s' "$asset" > "$build/$asset"
  jq -n --arg name "$asset" '{fixture: $name}' > "$build/$asset.spdx.json"
  printf 'fixture provenance' > "$signed/$asset.provenance.sigstore.json"
  printf 'fixture SBOM' > "$signed/$asset.sbom.sigstore.json"
  receipt_paths=("$build/$asset" "$build/$asset.spdx.json")
  if [[ $asset == "$fastly" ]]; then
    printf 'fixture package' > "$build/$package"
    printf 'fixture comparison' > "$signed/$companion"
    receipt_paths+=("$build/$package" "$signed/$companion")
  fi
  receipt_paths+=("$signed/$asset.provenance.sigstore.json" "$signed/$asset.sbom.sigstore.json")
  for path in "${receipt_paths[@]}"; do
    hash=$(sha256sum -- "$path" | cut -d' ' -f1)
    printf '%s  %s\n' "$hash" "${path##*/}" >> "$signed/SHA256SUMS"
  done
done

check_count() {
  local kind=$1 expected=$2
  local actual
  actual=$(grep -c "^$kind$" calls || true)
  if [[ $actual != "$expected" ]]; then
    cat calls >&2
    echo "$MODE: expected $expected $kind calls, got $actual" >&2
    exit 1
  fi
}

run_case() (
  export MODE=$1
  local message=$2 creates=$3 uploads=$4 publishes=$5
  mkdir "$root/$MODE"
  cd "$root/$MODE"
  cp -R "$root/fixture/." .
  : > calls
  path=$root/bin:$PATH
  tag=v1.0.0-rc.1 repo=example/project source=$commit enabled=true
  case $MODE in
    stable) tag=v1.0.0 ;;
    publication-disabled) enabled=false ;;
    invalid-repository) repo=../project ;;
    invalid-source) source=bad ;;
    build-metadata-tag) tag=v1.0.0+build ;;
    leading-zero-tag) tag=v1.0.0-01 ;;
    missing) rm "build/$fastly/$fastly" ;;
    extra) touch "build/$fastly/.hidden" ;;
    changed) echo changed > "build/$fastly/$fastly" ;;
    empty-bundle) : > "signed/$fastly/$fastly.sbom.sigstore.json" ;;
    missing-companion) rm "signed/$fastly/$companion" ;;
    changed-companion) echo changed > "signed/$fastly/$companion" ;;
    unsigned-companion)
      grep -vF "$companion" "signed/$fastly/SHA256SUMS" > receipt
      mv receipt "signed/$fastly/SHA256SUMS"
      ;;
    missing-package) rm "build/$fastly/$package" ;;
    changed-package) echo changed > "build/$fastly/$package" ;;
    unsigned-package)
      grep -vF "$package" "signed/$fastly/SHA256SUMS" > receipt
      mv receipt "signed/$fastly/SHA256SUMS"
      ;;
    signed-extra) touch "signed/$fastly/foreign" ;;
    symlink-input)
      mv "build/$fastly/$fastly" retained
      ln -s "$PWD/retained" "build/$fastly/$fastly"
      ;;
    large-sbom-output)
      output=build/$fastly/$fastly.spdx.json
      head -c "$((2 * 1024 * 1024))" /dev/zero | tr '\0' x | jq -Rs '{large: .}' > "$output"
      hash=$(sha256sum -- "$output" | cut -d' ' -f1)
      sed "2s/^[a-f0-9]\{64\}/$hash/" "signed/$fastly/SHA256SUMS" > receipt
      mv receipt "signed/$fastly/SHA256SUMS"
      ;;
  esac
  if PATH="$path" GH_TOKEN=fictional-token GH_REPO="$repo" RELEASE_TAG="$tag" SOURCE_COMMIT="$source" \
    RELEASE_PUBLICATION_ENABLED="$enabled" bash "$script_dir/publish.sh" > stdout 2> stderr; then
    [[ -z $message ]] || { echo "$MODE: publication unexpectedly succeeded" >&2; exit 1; }
    grep -Fq "Verified release: $tag signature and attestation statement match" stdout
    test "$(wc -l < release-assets/SHA256SUMS)" -eq 18
    (cd release-assets && sha256sum --check --status SHA256SUMS)
  else
    if [[ -z $message ]] || ! grep -Fq -- "$message" stderr; then
      cat stderr >&2
      echo "$MODE: expected ${message:-success}" >&2
      exit 1
    fi
  fi
  check_count create "$creates"
  check_count upload "$uploads"
  check_count publish "$publishes"
  case $MODE in
    success|stable|large-sbom-output)
      check_count bundle 11
      check_count identity 1
      check_count proof 1
      ;;
    identity-late)
      check_count identity 2
      check_count 'wait 2' 1
      ;;
    identity-never)
      check_count identity 5
      check_count proof 0
      ;;
    attestation-late)
      check_count proof 2
      check_count 'wait 2' 1
      ;;
    attestation-never|attestation-malformed)
      check_count proof 5
      check_count 'wait 20' 1
      ;;
    attestation-wrong-*|attestation-missing-asset|attestation-extra-asset|attestation-duplicate-subject)
      check_count proof 1
      ;;
    draft-page-2) check_count listing 2 ;;
  esac
)

for tag in v0.0.0 v1.12.3-rc.1 v1.2.3-01a.-.2; do
  bash "$script_dir/release-tag.sh" "$tag"
done
for tag in v1.0 v01.0.0 v1.0.0-01 v1.0.0- v1.0.0-rc..1 v1.0.0+build $'v1.0.0\n'; do
  if bash "$script_dir/release-tag.sh" "$tag" > /dev/null 2>&1; then
    echo "Invalid tag accepted: $tag" >&2
    exit 1
  fi
done

while IFS='|' read -r mode message creates uploads publishes; do
  run_case "$mode" "$message" "$creates" "$uploads" "$publishes"
done <<'CASES'
success||1|19|1
stable||1|19|1
large-sbom-output||1|19|1
publication-disabled|Release publication is not enabled by maintainers|0|0|0
invalid-repository|Invalid repository or tag|0|0|0
invalid-source|Invalid source commit|0|0|0
build-metadata-tag|Invalid repository or tag|0|0|0
leading-zero-tag|Invalid repository or tag|0|0|0
annotated-tag|requires a lightweight tag|0|0|0
wrong-tag-commit|requires a lightweight tag|0|0|0
missing-tag|Cannot read the release tag|0|0|0
malformed-tag|Cannot read the release tag|0|0|0
bundle-verification-failure|Signing bundle verification failed|0|0|0
package-provenance-failure|trusted-server-fastly.tar.gz (provenance)|0|0|0
package-sbom-failure|trusted-server-fastly.tar.gz (sbom)|0|0|0
bundle-sbom-mismatch|Signed SBOM differs|0|0|0
bundle-sbom-duplicate|Signed SBOM differs|0|0|0
draft|Release or draft already exists|0|0|0
draft-page-2|Release or draft already exists|0|0|0
api-error|Cannot list releases|0|0|0
missing|Unexpected artifact contents|0|0|0
extra|Unexpected artifact contents|0|0|0
changed|Signing handoff digest mismatch|0|0|0
empty-bundle|Invalid file|0|0|0
missing-companion|Unexpected artifact contents|0|0|0
changed-companion|Signing handoff digest mismatch|0|0|0
unsigned-companion|Signing handoff digest mismatch|0|0|0
missing-package|Unexpected artifact contents|0|0|0
changed-package|Signing handoff digest mismatch|0|0|0
unsigned-package|Signing handoff digest mismatch|0|0|0
signed-extra|Unexpected artifact contents|0|0|0
symlink-input|Invalid file|0|0|0
create-error|Draft creation failed|1|0|0
created-wrong-tag|Invalid created release identity|1|0|0
created-not-draft|Invalid created release identity|1|0|0
created-prerelease-flipped|Invalid created release identity|1|0|0
upload-error|Asset upload failed|1|1|0
upload-digest|Upload mismatch|1|1|0
upload-size|Upload mismatch|1|1|0
publish-error|Release publication failed|1|19|1
identity-late||1|19|1
identity-never|Published release read failed; the release is already published|1|19|1
mutable|Published release identity or immutability mismatch|1|19|1
wrong-id|Published release identity or immutability mismatch|1|19|1
published-response-wrong-id|Published release identity or immutability mismatch|1|19|1
published-wrong-tag|Published release identity or immutability mismatch|1|19|1
published-draft|Published release identity or immutability mismatch|1|19|1
published-prerelease-flipped|Published release identity or immutability mismatch|1|19|1
attestation-late||1|19|1
attestation-never|Release attestation verification failed; the release is already published|1|19|1
attestation-malformed|Release attestation verification failed; the release is already published|1|19|1
attestation-wrong-tag|Release attestation statement mismatch|1|19|1
attestation-wrong-id|Release attestation statement mismatch|1|19|1
attestation-wrong-repository|Release attestation statement mismatch|1|19|1
attestation-wrong-source|Release attestation statement mismatch|1|19|1
attestation-wrong-assets|Release attestation statement mismatch|1|19|1
attestation-missing-asset|Release attestation statement mismatch|1|19|1
attestation-extra-asset|Release attestation statement mismatch|1|19|1
attestation-duplicate-subject|Release attestation statement mismatch|1|19|1
CASES

echo 'Release publisher tests passed'
