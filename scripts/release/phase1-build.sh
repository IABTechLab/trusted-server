#!/usr/bin/env bash
# Ordinary hosted release build; controlled-recipe qualification remains closed.
set -euo pipefail
build_package=${1:?package required}
build_target=${2:?target required}
release_asset=${3:?asset required}
case "$build_package/$build_target/$release_asset" in
  trusted-server-adapter-fastly/wasm32-wasip1/trusted-server-fastly.wasm) executable=trusted-server-adapter-fastly.wasm ;;
  trusted-server-cli/x86_64-unknown-linux-gnu/ts-x86_64-unknown-linux-gnu|trusted-server-cli/aarch64-apple-darwin/ts-aarch64-apple-darwin|trusted-server-cli/x86_64-apple-darwin/ts-x86_64-apple-darwin) executable=ts ;;
  *) echo 'Unsupported release build selection' >&2; exit 1 ;;
esac
: "${RUNNER_TEMP:?}"
: "${SOURCE_COMMIT:?}"
[[ "$SOURCE_COMMIT" =~ ^[a-f0-9]{40}$ ]] || { echo 'Invalid source commit' >&2; exit 1; }
[[ "$(git rev-parse HEAD)" == "$SOURCE_COMMIT" ]] || { echo 'Source commit mismatch' >&2; exit 1; }
for variable in TSJS_SKIP_BUILD TSJS_PREBUILT_DIR TSJS_TEST; do
  if printenv "$variable" >/dev/null; then
    echo "Refusing $variable in the release build" >&2
    exit 1
  fi
done
: "${ORDINARY_RELEASE_PRODUCER:?}"
[[ -x "$ORDINARY_RELEASE_PRODUCER" ]] || { echo "Release producer is not executable" >&2; exit 1; }
ordinary_role=${4:-}
if [[ "$build_target" == wasm32-wasip1 ]]; then
  case "$ordinary_role" in
    canonical) ordinary_jobs=4; umask 022 ;;
    reproduction) ordinary_jobs=2; umask 027 ;;
    *) echo 'Fastly requires its fixed ordinary build role' >&2; exit 1 ;;
  esac
  [[ "$(pwd -P)" == "$PWD" ]] || { echo "Checkout path must not contain symlinks" >&2; exit 1; }
  export LC_ALL=C TZ=UTC CARGO_BUILD_JOBS="$ordinary_jobs"
  # Each role fetches its dependency sources into its own fresh Cargo home,
  # which the compiler remaps to /cargo-home.
  export CARGO_HOME="$RUNNER_TEMP/ordinary-$ordinary_role-cargo-home"
  [[ ! -e "$CARGO_HOME" ]] || { echo "Refusing existing $CARGO_HOME" >&2; exit 1; }
  mkdir "$CARGO_HOME"
  ordinary_started_at=$(date +%s)
  ordinary_umask=$(umask)
  ordinary_rustc=$(rustup which rustc)
  ordinary_node=$(realpath "$(command -v node)")
  ordinary_messages="$RUNNER_TEMP/ordinary-cargo.jsonl"
  [[ ! -e "$ordinary_messages" ]] || { echo "Refusing existing $ordinary_messages" >&2; exit 1; }
elif [[ -n "$ordinary_role" ]]; then
  echo 'Ordinary equality roles are Fastly-only' >&2
  exit 1
fi
# No operator values enter through inherited environment; these fictional canaries
# additionally catch known config embedding regressions in the final executable.
export TRUSTED_SERVER__RELEASE_BUILD=1
export TRUSTED_SERVER__GIT_VERSION="$SOURCE_COMMIT"
export TRUSTED_SERVER__PUBLISHER__ORIGIN_URL=https://phase1-origin-canary.example.com
export TRUSTED_SERVER__PUBLISHER__PROXY_SECRET=phase1-secret-canary-32-characters
export EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=phase1-physical-store-canary
export FASTLY_SERVICE_ID=phase1-service-account-canary
export MACOSX_DEPLOYMENT_TARGET=13.0
# The workspace release profile keeps line-level debug info, which stays inside
# Linux executables. Strip it from native release binaries; the symbol table
# remains for backtraces. Fastly keeps the linked module for diagnostics.
if [[ "$build_target" != wasm32-wasip1 ]]; then
  export CARGO_PROFILE_RELEASE_STRIP=debuginfo
fi
inventory="crates/$build_package/phase1.json"
# The generator writes phase1.json beside every workspace member manifest.
# Refuse existing paths, including dangling symlinks, before claiming cleanup ownership.
for owned_path in trusted-server.toml crates/*/phase1.json; do
  if [[ -e "$owned_path" || -L "$owned_path" ]]; then
    echo "Refusing existing release temporary path: $owned_path" >&2
    exit 1
  fi
done
trap 'rm -f trusted-server.toml crates/*/phase1.json; if [[ -n "${build_container:-}" ]]; then docker rm -f "$build_container" >/dev/null 2>&1 || true; fi' EXIT
cat > trusted-server.toml <<'CONFIG'
# Fictional config must never become a build input.
[publisher]
origin_url = "https://phase1-origin-canary.example.com"
proxy_secret = "phase1-secret-canary-32-characters"
[permissions]
policy = "phase1-permission-policy-canary"
CONFIG
export CARGO_TARGET_DIR="$RUNNER_TEMP/phase1-target"
if [[ "$build_target" == wasm32-wasip1 ]]; then
  export CARGO_TARGET_DIR="$RUNNER_TEMP/ordinary-fastly-$ordinary_role-target"
fi
# Exit explicitly: under bash 3.2 (macOS /bin/bash) a failing standalone [[ ]]
# does not stop set -e.
[[ ! -e "$CARGO_TARGET_DIR" ]] || { echo "Refusing existing target directory: $CARGO_TARGET_DIR" >&2; exit 1; }
if [[ "$build_target" == wasm32-wasip1 ]]; then
  mkdir "$CARGO_TARGET_DIR"
  ordinary_rustflags=$("$ORDINARY_RELEASE_PRODUCER" ordinary-rustflags \
    --checkout "$PWD" --target "$CARGO_TARGET_DIR" --role "$ordinary_role" \
    --output "$RUNNER_TEMP/ordinary-rustflags")
fi
mkdir -p release-assets
[[ -z "$(ls -A release-assets)" ]] || { echo "Refusing non-empty release-assets" >&2; exit 1; }
# The pinned Node distribution includes npm. npm verifies lockfile integrity for
# fetched packages; no generator dependencies are installed with unpinned npx.
npm --prefix crates/trusted-server-js/lib ci
if [[ "$build_target" == *-linux-gnu ]]; then
  builder_base=registry.access.redhat.com/ubi9/ubi:9.6@sha256:dec374e05cc13ebbc0975c9f521f3db6942d27f8ccdf06b180160490eef8bdbc
  docker build --build-arg "BASE_IMAGE=$builder_base" --iidfile "$RUNNER_TEMP/phase1-builder-id" - <<'DOCKERFILE'
ARG BASE_IMAGE
FROM ${BASE_IMAGE}
# The mounted Node 26 runtime links libatomic.so.1, which UBI does not ship by default.
RUN dnf install -y gcc gcc-c++ glibc-devel git-core cmake make perl libatomic && dnf clean all
DOCKERFILE
  builder=$(cat "$RUNNER_TEMP/phase1-builder-id")
  echo "GNU builder: $builder_base $builder"
  build_container=phase1-build-$RANDOM-$$
  mkdir "$CARGO_TARGET_DIR"
  docker run --rm --name "$build_container" --workdir /source \
    --mount "type=bind,src=$PWD,dst=/source" \
    --mount "type=bind,src=$CARGO_TARGET_DIR,dst=/target" \
    --mount "type=bind,src=$(dirname "$(dirname "$(realpath "$(command -v node)")")"),dst=/opt/node,readonly" \
    --mount "type=bind,src=$(readlink -f "$(command -v rustup)"),dst=/usr/local/bin/rustup,readonly" \
    --env TRUSTED_SERVER__RELEASE_BUILD --env TRUSTED_SERVER__GIT_VERSION --env TRUSTED_SERVER__PUBLISHER__ORIGIN_URL \
    --env TRUSTED_SERVER__PUBLISHER__PROXY_SECRET --env EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME \
    --env FASTLY_SERVICE_ID --env CARGO_PROFILE_RELEASE_STRIP --env CARGO_TARGET_DIR=/target \
    "$builder" bash -euc '
      export PATH=/usr/local/bin:/opt/node/bin:/usr/bin:/bin CARGO_HOME=/tmp/cargo RUSTUP_HOME=/tmp/rustup
      git config --global --add safe.directory /source
      ldd --version | head -1 | grep -F "2.34"
      rust_version=$(sed -n '\''s/^channel = "\([^"]*\)"/\1/p'\'' rust-toolchain.toml)
      rustup toolchain install "$rust_version" --profile minimal --no-self-update
      rustup target add --toolchain "$rust_version" "$2"
      export PATH="$(dirname "$(rustup which --toolchain "$rust_version" rustc)"):$PATH"
      rustup run "$rust_version" cargo build --package "$1" --release --target "$2" --locked
    ' phase1 "$build_package" "$build_target"
else
  if [[ "$build_target" == wasm32-wasip1 ]]; then
    cargo --config "$ordinary_rustflags" build --package "$build_package" --release --target "$build_target" --locked \
      --message-format=json-render-diagnostics > "$ordinary_messages"
  else
    cargo build --package "$build_package" --release --target "$build_target" --locked
  fi
fi
linked="$CARGO_TARGET_DIR/$build_target/release/$executable"
if [[ "$build_target" == wasm32-wasip1 ]]; then
  # Publish the linked module without DWARF and keep the original for diagnostics.
  diagnostics="$RUNNER_TEMP/fastly-diagnostics"
  mkdir "$diagnostics"
  original="$diagnostics/trusted-server-fastly.unstripped.wasm"
  cp "$linked" "$original"
  shasum -a 256 "$original" > "$RUNNER_TEMP/linked.sha256"
  "$ORDINARY_RELEASE_PRODUCER" strip-fastly-wasm --linked "$original" --output "release-assets/$release_asset"
  "$ORDINARY_RELEASE_PRODUCER" pack-fastly-package --wasm "release-assets/$release_asset" \
    --output release-assets/trusted-server-fastly.tar.gz
else
  cp "$linked" "release-assets/$release_asset"
fi
shasum -a 256 "release-assets/$release_asset" > "$RUNNER_TEMP/binary.sha256"
"$ORDINARY_RELEASE_PRODUCER" check "release-assets/$release_asset"
"$ORDINARY_RELEASE_PRODUCER" smoke "release-assets/$release_asset" "$build_target" \
  --source "$SOURCE_COMMIT" --manifest Cargo.toml
# Pin and checksum the generator source before extraction or execution. Cargo's
# --locked installation authenticates its transitive crates via its shipped lock.
tool_root="$RUNNER_TEMP/phase1-cyclonedx"
mkdir "$tool_root"
curl --fail --silent --show-error --location --retry 3 \
  https://crates.io/api/v1/crates/cargo-cyclonedx/0.5.9/download \
  --output "$tool_root/generator.crate"
printf '%s  %s\n' 5d162f67705f0f5038759d73bf546a083bf30e8677c2e944b416bca48d9d69a8 "$tool_root/generator.crate" | shasum -a 256 --check
tar -xf "$tool_root/generator.crate" -C "$tool_root"
CARGO_TARGET_DIR="$tool_root/target" cargo install \
  --path "$tool_root/cargo-cyclonedx-0.5.9" --locked --root "$tool_root/install"
# The generator resolves the whole workspace, including unbuilt members. Acquire
# their selected sources under the lock before denying network resolution.
cargo metadata --locked --format-version 1 --filter-platform "$build_target" > "$tool_root/cargo-metadata.json"
# Pinned generator has no --locked flag. Resolve offline after the locked build
# with identical target/default features, then require the lock to be unchanged.
CARGO_NET_OFFLINE=true "$tool_root/install/bin/cargo-cyclonedx" cyclonedx \
  --manifest-path "crates/$build_package/Cargo.toml" --target "$build_target" \
  --format json --spec-version 1.5 --override-filename phase1
npm --prefix crates/trusted-server-js/lib sbom --sbom-format cyclonedx > "$tool_root/npm.cdx.json"
"$ORDINARY_RELEASE_PRODUCER" merge \
  "$inventory" "$tool_root/npm.cdx.json" \
  "release-assets/$release_asset" "$tool_root/combined.cdx.json"
# Convert the internal dependency graph into real SPDX 2.3 before publication.
case "$build_target" in
  wasm32-wasip1|x86_64-unknown-linux-gnu)
    converter_asset=cyclonedx-linux-x64
    converter_sha=bfc8b2538da86fe239bc53658bbb63c1c8c510a293c1e6891aa5bea5d3c58746 ;;
  aarch64-apple-darwin)
    converter_asset=cyclonedx-osx-arm64
    converter_sha=750c148780154833f6401f9067d08c5a4c31567b6ee3c26c062c3a95c62d741c ;;
  x86_64-apple-darwin)
    converter_asset=cyclonedx-osx-x64
    converter_sha=0ea92306fc7d7c30ed112a7463781a200585a3bf1cdaf77229181c5aabd1d4b6 ;;
esac
curl --fail --silent --show-error --location --retry 3 \
  "https://github.com/CycloneDX/cyclonedx-cli/releases/download/v0.33.1/$converter_asset" \
  --output "$tool_root/converter"
printf '%s  %s\n' "$converter_sha" "$tool_root/converter" | shasum -a 256 --check
chmod +x "$tool_root/converter"
"$tool_root/converter" convert --input-file "$tool_root/combined.cdx.json" \
  --input-format json --output-format spdxjson \
  --output-file "release-assets/$release_asset.spdx.json"
npm_version=$(npm --version)
"$ORDINARY_RELEASE_PRODUCER" validate-spdx \
  "release-assets/$release_asset.spdx.json" "release-assets/$release_asset" \
  "$tool_root/combined.cdx.json" --npm-version "$npm_version"
shasum -a 256 --check "$RUNNER_TEMP/binary.sha256"
git diff --exit-code -- Cargo.lock crates/trusted-server-js/lib/package-lock.json edgezero.toml
if [[ "$build_target" == wasm32-wasip1 ]]; then
  [[ "$(realpath "$CARGO_TARGET_DIR")" == "$CARGO_TARGET_DIR" && "$(realpath "$CARGO_HOME")" == "$CARGO_HOME" ]] || { echo 'Compiler-visible ordinary roots must be canonical' >&2; exit 1; }
  (set -o noclobber; umask 077; jq -nc \
    --arg role "$ordinary_role" --arg source "$SOURCE_COMMIT" --arg checkout "$(pwd -P)" \
    --arg target "$CARGO_TARGET_DIR" --arg home "$CARGO_HOME" \
    --argjson started "$ordinary_started_at" --argjson umask "$((8#$ordinary_umask))" \
    --argjson jobs "$CARGO_BUILD_JOBS" --arg locale "$LC_ALL" --arg timezone "$TZ" --argjson uid "$(id -u)" \
    --arg rustc "$ordinary_rustc" --arg node "$ordinary_node" --arg messages "$ordinary_messages" \
    --arg metadata "$tool_root/cargo-metadata.json" --arg rustflags "$RUNNER_TEMP/ordinary-rustflags/rustflags.json" --arg linked "$original" \
    '{role: $role, source_commit: $source,
      environment: {checkout_root: $checkout, target_root: $target, cargo_home: $home,
        started_at_seconds: $started, umask: $umask, jobs: $jobs, locale: $locale, timezone: $timezone, uid: $uid},
      rustc: $rustc, node: $node, cargo_messages: $messages, cargo_metadata: $metadata, rustflags: $rustflags, linked: $linked}' \
    > "$RUNNER_TEMP/ordinary-capture.json")
  "$ORDINARY_RELEASE_PRODUCER" ordinary-measure \
    --request "$RUNNER_TEMP/ordinary-capture.json" \
    --output "$RUNNER_TEMP/fastly-observation"
  shasum -a 256 --check "$RUNNER_TEMP/binary.sha256"
  shasum -a 256 --check "$RUNNER_TEMP/linked.sha256"
  shasum -a 256 "$original" "release-assets/$release_asset" | sed 's|  .*/|  |' > "$diagnostics/SHA256SUMS"
fi
