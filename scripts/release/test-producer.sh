#!/usr/bin/env bash
# Exercises the actual producer entry point with no builds or network I/O.
set -euo pipefail

build_script=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/phase1-build.sh
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
source_commit=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

stub() {
  {
    printf '%s\n' '#!/bin/bash' 'set -eu'
    cat
  } > "$bin/$1"
  chmod +x "$bin/$1"
}

build() {
  local status=0
  (
    cd "$fixture"
    env -i PATH="$bin:/usr/bin:/bin"       RUNNER_TEMP="$fixture" SOURCE_COMMIT="$source_commit"       FIXTURE_MODE="$mode" ORDINARY_RELEASE_PRODUCER="$bin/producer" "$@"       /bin/bash "$build_script" trusted-server-cli aarch64-apple-darwin trusted-server-cli-aarch64-apple-darwin
  ) > "$fixture/stdout" 2> "$fixture/stderr" || status=$?
  if [[ "$status" != "$expected" ]]; then
    cat "$fixture/stdout" "$fixture/stderr" >&2
    fail "$mode should exit with $expected, got $status"
  fi
}

for mode in success config-write-failure build-failure generator-failure converter-failure \
  existing-config existing-inventory inventory-symlink config-symlink member-inventory \
  existing-target nonempty-assets; do
  fixture=$root/$mode
  bin=$fixture/bin
  config=$fixture/trusted-server.toml
  inventory=$fixture/crates/trusted-server-cli/phase1.json
  member=$fixture/crates/trusted-server-core/phase1.json
  mkdir -p "$bin" "$(dirname "$inventory")" "$(dirname "$member")"
  stub git <<'SH'
case "$*" in
  'rev-parse HEAD') printf '%s\n' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ;;
  'diff --exit-code -- Cargo.lock crates/trusted-server-js/lib/package-lock.json edgezero.toml')
    printf '%s\n' locks >> "$RUNNER_TEMP/checked" ;;
  *) exit 96 ;;
esac
SH
  stub producer <<'SH'
printf '%s\n' "$1" >> "$RUNNER_TEMP/checked"
case "$1" in
  check) [[ "$(cat "$2")" == binary ]] ;;
  smoke) [[ "$(cat "$2")" == binary && "$3" == aarch64-apple-darwin && "$4" == --source &&
    "$5" == "$SOURCE_COMMIT" && "$6" == --manifest && "$7" == Cargo.toml ]] ;;
  merge) [[ -f "$2" && -f "$3" && "$(cat "$4")" == binary ]]; echo '{}' > "$5" ;;
  validate-spdx)
    [[ "$(cat "$2")" == '{}' && "$(cat "$3")" == binary && "$(cat "$4")" == '{}' &&
      "$5" == --npm-version && "$6" == 11.0.0 ]] ;;
  *) exit 96 ;;
esac
SH
  stub npm <<'SH'
case "$*" in
  '--prefix crates/trusted-server-js/lib ci') ;;
  '--prefix crates/trusted-server-js/lib sbom --sbom-format cyclonedx') echo '{}' ;;
  '--version') echo '11.0.0' ;;
  *) exit 96 ;;
esac
SH
  stub shasum <<'SH'
case "$*" in
  '-a 256 release-assets/trusted-server-cli-aarch64-apple-darwin')
    echo binary-hash >> "$RUNNER_TEMP/checked"
    echo 'hash release-assets/trusted-server-cli-aarch64-apple-darwin' ;;
  '-a 256 --check') cat >/dev/null ;;
  '-a 256 --check '*) echo binary-rehash >> "$RUNNER_TEMP/checked" ;;
  *) exit 96 ;;
esac
SH
  stub tar <<'SH'
test "$1" = -xf
SH
  stub cat <<'SH'
if [[ "$FIXTURE_MODE" == config-write-failure ]]; then printf partial; exit 97; fi
exec /bin/cat "$@"
SH
  stub cargo <<'SH'
case "$1" in
  build)
    [[ "$FIXTURE_MODE" != build-failure ]] || exit 97
    [[ "$*" == "build --package trusted-server-cli --release --target aarch64-apple-darwin --locked" ]]
    [[ "$CARGO_PROFILE_RELEASE_STRIP" == debuginfo && "$MACOSX_DEPLOYMENT_TARGET" == 13.0 ]]
    mkdir -p "$CARGO_TARGET_DIR/aarch64-apple-darwin/release"
    printf binary > "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/ts" ;;
  install)
    [[ "$*" == *' --locked --root '* ]]
    mkdir -p "$RUNNER_TEMP/phase1-cyclonedx/install/bin"
    cat > "$RUNNER_TEMP/phase1-cyclonedx/install/bin/cargo-cyclonedx" <<'GENERATOR'
#!/bin/bash
set -eu
[[ "$CARGO_NET_OFFLINE" == true && "$*" == *' --target aarch64-apple-darwin '* ]]
printf '%s\n' generator >> "$RUNNER_TEMP/checked"
printf '{}' > crates/trusted-server-cli/phase1.json
printf '{}' > crates/trusted-server-core/phase1.json
if [[ "$FIXTURE_MODE" == generator-failure ]]; then exit 98; fi
GENERATOR
    chmod +x "$RUNNER_TEMP/phase1-cyclonedx/install/bin/cargo-cyclonedx" ;;
  metadata)
    [[ "$*" == 'metadata --locked --format-version 1 --filter-platform aarch64-apple-darwin' ]]
    printf '%s\n' metadata >> "$RUNNER_TEMP/checked"
    echo '{}' ;;
  *) exit 96 ;;
esac
SH
  stub curl <<'SH'
while [[ "$1" != --output ]]; do shift; done
cat > "$2" <<'CONVERTER'
#!/bin/bash
set -eu
[[ "$*" == 'convert --input-file '* ]] || exit 96
printf '%s\n' converter >> "$RUNNER_TEMP/checked"
if [[ "$FIXTURE_MODE" == converter-failure ]]; then exit 99; fi
while [[ "$1" != --output-file ]]; do shift; done
echo '{}' > "$2"
CONVERTER
SH
  expected=1
  case "$mode" in
    success) expected=0 ;;
    config-write-failure|build-failure) expected=97 ;;
    generator-failure) expected=98 ;;
    converter-failure) expected=99 ;;
    existing-config) printf 'operator config' > "$config" ;;
    existing-inventory) printf 'operator inventory' > "$inventory" ;;
    config-symlink) ln -s missing-user-config "$config" ;;
    inventory-symlink) ln -s missing-user-file "$inventory" ;;
    member-inventory) ln -s missing-user-file "$member" ;;
    existing-target) mkdir "$fixture/phase1-target" ;;
    nonempty-assets)
      mkdir "$fixture/release-assets"
      printf stale > "$fixture/release-assets/stale" ;;
  esac
  build
  case "$mode" in
    success)
      [[ "$(cat "$fixture/checked")" == "$(printf '%s\n' binary-hash check smoke metadata generator merge converter validate-spdx binary-rehash locks)" ]] ||
        fail 'should check the copied binary first and keep inventory and integrity checks in order' ;;
    existing-config)
      [[ "$(cat "$config")" == 'operator config' ]] || fail 'should preserve existing config' ;;
    config-symlink)
      [[ "$(readlink "$config")" == missing-user-config ]] || fail 'should preserve existing config link' ;;
  esac
  case "$mode" in
    existing-config|config-symlink) ;;
    *) [[ ! -e "$config" && ! -L "$config" ]] || fail "$mode should clean owned config" ;;
  esac
  case "$mode" in
    existing-inventory)
      [[ "$(cat "$inventory")" == 'operator inventory' ]] || fail 'should preserve existing inventory' ;;
    inventory-symlink)
      [[ "$(readlink "$inventory")" == missing-user-file ]] || fail 'should preserve existing inventory link' ;;
    *) [[ ! -e "$inventory" && ! -L "$inventory" ]] || fail "$mode should clean owned inventory" ;;
  esac
  if [[ "$mode" == member-inventory ]]; then
    [[ "$(readlink "$member")" == missing-user-file ]] || fail 'should preserve existing workspace member inventory link'
  else
    [[ ! -e "$member" && ! -L "$member" ]] || fail "$mode should clean owned workspace member inventory"
  fi
done

mode=preflight
fixture=$root/$mode
bin=$fixture/bin
mkdir -p "$bin"
cp "$root/success/bin/git" "$root/success/bin/producer" "$bin"
for command in cat npm docker cargo rustup curl; do
  stub "$command" <<'SH'
echo "$0" >> "$RUNNER_TEMP/tools-ran"
exit 97
SH
done
expected=1
for variable in TSJS_SKIP_BUILD TSJS_PREBUILT_DIR TSJS_TEST; do
  build "$variable="
  grep -Fxq "Refusing $variable in the release build" "$fixture/stderr"
done
for invalid in 0000000000000000000000000000000000000000 AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA invalid; do
  build "SOURCE_COMMIT=$invalid"
done
[[ ! -e "$fixture/tools-ran" ]] || fail 'preflight should refuse inherited controls before running tools'
expected=97
build
[[ "$(cat "$fixture/tools-ran")" == "$bin/cat" && ! -e "$fixture/trusted-server.toml" ]] ||
  fail 'valid preflight should reach the first tool and clean its partial config'
