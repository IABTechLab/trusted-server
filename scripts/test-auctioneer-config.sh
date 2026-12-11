#!/usr/bin/env bash
# Run policy-staging controls without crediting empty or ignored-only selections.
set -euo pipefail
if [ "$#" -ne 1 ]; then
  echo 'Usage: test-auctioneer-config.sh <profile>' >&2
  exit 64
fi
profile=$1
case "$profile" in
  core-off|core-on|fastly-on|reuse-on|cli-off|cli-on|cli-unified|cli-facts-on|cli-facts-unified|parity-on) ;;
  *) echo "Unknown policy test profile: $profile" >&2; exit 64 ;;
esac
host=$(rustc -vV | awk '$1 == "host:" { print $2 }')
[ -n "$host" ] || { echo 'Failed to detect the host target' >&2; exit 1; }
minimum=1
case "$profile" in
  core-off)
    command=(cargo test --locked -p trusted-server-core --target "$host" --lib settings::auctioneer_feature_off_tests::auctioneer_config_absence_preserves_default_blobs) ;;
  core-on)
    minimum=7
    command=(cargo test --locked -p trusted-server-core --target "$host" --features auctioneer --lib auctioneer_config_) ;;
  fastly-on)
    minimum=7
    command=(cargo test-fastly --locked --features trusted-server-adapter-fastly/auctioneer auctioneer_config_) ;;
  reuse-on)
    command=(cargo test-fastly-reuse --locked --features auctioneer sandbox::tests::) ;;
  cli-off)
    command=(cargo test --locked -p trusted-server-cli --target "$host" --test config_env_overlay auctioneer_config_) ;;
  cli-on)
    minimum=5
    command=(cargo test --locked -p trusted-server-cli --target "$host" --features auctioneer --test config_env_overlay auctioneer_config_) ;;
  cli-unified)
    command=(cargo test --locked -p trusted-server-cli --target "$host" --features trusted-server-core/auctioneer --test config_env_overlay auctioneer_config_) ;;
  cli-facts-on)
    minimum=3
    command=(cargo test --locked -p trusted-server-cli --target "$host" --features auctioneer --test release_build_facts) ;;
  cli-facts-unified)
    minimum=3
    command=(cargo test --locked -p trusted-server-cli --target "$host" --features trusted-server-core/auctioneer --test release_build_facts) ;;
  parity-on)
    command=(cargo test --locked --manifest-path crates/trusted-server-integration-tests/Cargo.toml --target "$host" --features auctioneer --test parity) ;;
esac
scratch=$(mktemp -d "${TMPDIR:-/tmp}/ts-policy-tests.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
CARGO_TERM_COLOR=never "${command[@]}" -- --list > "$scratch/discovered"
cat "$scratch/discovered"
discovered=$(awk '/: test$/ { count += 1 } END { print count + 0 }' "$scratch/discovered")
if [ "$discovered" -lt "$minimum" ]; then
  echo "Insufficient discovery for $profile: $discovered tests, expected at least $minimum" >&2
  exit 1
fi
CARGO_TERM_COLOR=never "${command[@]}" | tee "$scratch/executed"
passed=$(awk '/^test result: ok\. [0-9]+ passed;/ { count += $4 } END { print count + 0 }' "$scratch/executed")
if [ "$passed" -lt "$minimum" ]; then
  echo "Insufficient execution for $profile: $passed passed tests, expected at least $minimum" >&2
  exit 1
fi
printf 'PASS policy profile %s: %s discovered, %s passed\n' "$profile" "$discovered" "$passed"
