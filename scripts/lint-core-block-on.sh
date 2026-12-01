#!/usr/bin/env bash
# Fail if trusted-server-core production code calls `futures::executor::block_on`.
#
# Core async code runs inside each adapter's request executor. Fastly drives
# EdgeZero dispatch, its finalize hook and post-delivery work with
# `futures::executor::block_on`, which panics with `EnterError` when nested.
# Shared code must await instead and leave bridging to the adapter entry points.
#
# `--lib` without `--tests` compiles out `#[cfg(test)]` code, so tests may keep
# using `block_on` as a local executor. The dedicated config dir holds only the
# disallowed-methods rule, as in scripts/lint-wasm-clock.sh.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

CLIPPY_CONF_DIR="$root/scripts/clippy-core-block-on" \
    cargo clippy -p trusted-server-core --target wasm32-wasip1 --lib \
    -- -A clippy::all -D clippy::disallowed_methods
