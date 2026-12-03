#!/usr/bin/env bash
# Enforce serving process-environment policy using compiler name resolution.
# Like lint-wasm-clock.sh, use a dedicated config instead of a source parser.
# Select shared serving packages explicitly. Cargo Clippy also checks their
# workspace dependencies when compiling these production targets.
# Production targets let Rust exclude #[cfg(test)] helpers and poison fixtures.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
export CLIPPY_CONF_DIR="$root/scripts/clippy-runtime-env"
shared=(-p trusted-server-core -p trusted-server-js -p trusted-server-openrtb)
lints=(-A clippy::all -D clippy::disallowed_methods -D clippy::disallowed_types)

cargo clippy --locked "${shared[@]}" -p trusted-server-adapter-axum \
    --lib --bins --features trusted-server-adapter-axum/aws-appconfig-agent,trusted-server-adapter-axum/aws-secrets-manager,trusted-server-adapter-axum/geo-cloudfront,trusted-server-adapter-axum/geo-kv -- "${lints[@]}"
# Production defaults and reusable sandbox have mutually exclusive branches.
cargo clippy --locked "${shared[@]}" -p trusted-server-identity-providers -p trusted-server-adapter-fastly \
    --target wasm32-wasip1 --lib --bins -- "${lints[@]}"
cargo clippy --locked "${shared[@]}" -p trusted-server-identity-providers -p trusted-server-adapter-fastly \
    --target wasm32-wasip1 --lib --bins --features trusted-server-adapter-fastly/reusable-sandbox -- "${lints[@]}"
cargo clippy --locked "${shared[@]}" -p trusted-server-adapter-cloudflare \
    --target wasm32-unknown-unknown --lib --bins --features cloudflare -- "${lints[@]}"
cargo clippy --locked "${shared[@]}" -p trusted-server-adapter-spin \
    --target wasm32-wasip1 --lib --bins --features spin -- "${lints[@]}"
