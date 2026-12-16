#!/usr/bin/env bash
# Verify the actual committed consumer and publish only a bounded receipt.
set -euo pipefail
if [[ $# -ne 2 ]]; then
  echo 'Usage: test-auctioneer-consumer.sh <expected-commit> <fresh-output-directory>' >&2
  exit 64
fi
expected=$1
output=$2
helper=scripts/auctioneer_consumer.py
receipt() {
  local action=$1
  shift
  python3 "$helper" "$action" --expected-head "$expected" --output "$output" "$@"
}
control() {
  local name=$1
  shift
  receipt run --name "$name" --command "$@"
}
receipt init
control core-default cargo test --locked -p trusted-server-core --lib
control core-policy cargo test --locked -p trusted-server-core --lib --features auctioneer
control cli-default cargo test --locked -p trusted-server-cli --all-targets
control cli-policy cargo test --locked -p trusted-server-cli --all-targets --features auctioneer
control documentation cargo test --locked --manifest-path crates/trusted-server-integration-tests/Cargo.toml --test documentation_snippets
control fastly-check cargo check --locked -p trusted-server-adapter-fastly --features auctioneer --target wasm32-wasip1
control shared-types cargo test --locked -p trusted-server-core --lib openrtb_shared_types_
receipt release --command cargo build --locked -p trusted-server-adapter-fastly --release --target wasm32-wasip1 --message-format=json
receipt graphs
receipt finish
