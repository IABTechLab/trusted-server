#!/usr/bin/env bash
# Build a fictional publisher artifact, then package it with the real CLI.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/crates/trusted-server-js/dist/prebid}
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT

node "$root/crates/trusted-server-js/lib/test/fixtures/publisher-prebid.mjs" "$fixture/publisher.js"
(cd "$root" && cargo run --locked -p trusted-server-cli --bin ts -- \
    prebid client --from-bundle "$fixture/publisher.js" --out "$out")
