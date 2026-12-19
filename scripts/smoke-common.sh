#!/usr/bin/env bash
# shellcheck disable=SC2034

# Shared, source-only helpers for the adapter first-success smokes.

smoke_die() {
    echo "smoke: $*" >&2
    exit 1
}

smoke_require_command() {
    command -v "$1" >/dev/null 2>&1 || smoke_die "required command not found: $1"
}

# Node fixtures for the stub origin, envelopes and wire probes.
SMOKE_FIXTURES="$(cd "${BASH_SOURCE[0]%/*}" && pwd)/smoke-fixtures.mjs"

smoke_require_spin_version() {
    # `.tool-versions` is the single source of truth for the pinned version, so
    # the floor is read from there rather than restated here. spin-sdk 8 imports
    # WASI HTTP 0.3, which Spin 4.0.x cannot link.
    local versions="${BASH_SOURCE[0]%/*}/../.tool-versions"
    local minimum
    minimum=$(awk '$1 == "spin" { print $2; exit }' "$versions" 2>/dev/null)
    [ -n "$minimum" ] || smoke_die "no spin version pinned in .tool-versions"
    local raw
    raw=$(spin --version 2>/dev/null) || smoke_die "could not run: spin --version"
    local found
    found=$(printf '%s\n' "$raw" | sed -n '1s/^spin \([0-9][0-9.]*\).*/\1/p')
    [ -n "$found" ] || smoke_die "could not parse a version from: $raw"
    # The component still builds and its tests still pass, so only `spin up`
    # surfaces the mismatch; check the runtime before starting the app.
    local lowest
    lowest=$(printf '%s\n%s\n' "$minimum" "$found" | sort -V | head -1)
    if [ "$lowest" != "$minimum" ]; then
        smoke_die "spin $minimum or newer is required (found $found); spin-sdk 8 imports WASI HTTP 0.3, which earlier runtimes cannot link. Install from https://spinframework.dev/install"
    fi
}

smoke_make_workspace() {
    local adapter="$1"
    local base="${TMPDIR:-/tmp}"
    mktemp -d "$base/trusted-server-smoke-$adapter.XXXXXX"
}

smoke_remove_workspace() {
    local workspace="$1"
    case "$workspace" in
        "${TMPDIR:-/tmp}"/trusted-server-smoke-*) rm -rf -- "$workspace" ;;
        *) echo "smoke: refusing to remove unexpected workspace: $workspace" >&2; return 1 ;;
    esac
}

smoke_stop_process() {
    local pid="${1:-}"
    [ -n "$pid" ] || return 0
    # Capture child PIDs while the parent is alive; after the parent dies they
    # are reparented and can no longer be found through it.
    local children=""
    children=$(pgrep -P "$pid" 2>/dev/null || true)
    local child
    for child in $children; do
        kill -TERM "$child" 2>/dev/null || true
    done
    if kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    # Only the direct parent is a shell job, so signaled children must be
    # polled until they release their sockets.
    local remaining
    for child in $children; do
        remaining=50
        while kill -0 "$child" 2>/dev/null && [ "$remaining" -gt 0 ]; do
            sleep 0.1
            remaining=$((remaining - 1))
        done
        kill -KILL "$child" 2>/dev/null || true
    done
}

smoke_assert_process_alive() {
    local pid="$1"
    local label="$2"
    local log_path="${3:-}"
    if ! kill -0 "$pid" 2>/dev/null; then
        [ -z "$log_path" ] || sed -n '1,120p' "$log_path" >&2
        smoke_die "$label exited before its assertion completed"
    fi
}

smoke_wait_http() {
    local url="$1"
    local expected_status="$2"
    local body_path="$3"
    local headers_path="$4"
    local attempt=0
    local credentials=()
    if [ "${SMOKE_AUTHENTICATE:-false}" = true ]; then
        credentials=(--user "admin:$SMOKE_HANDLER_VALUE")
    fi
    SMOKE_HTTP_STATUS="000"
    while [ "$attempt" -lt 60 ]; do
        # Bash 3.2 treats an empty array expansion as unbound under `set -u`,
        # so expand the credentials only when there are any.
        SMOKE_HTTP_STATUS=$(curl --silent --show-error --max-time 5 ${credentials[@]+"${credentials[@]}"} \
            --output "$body_path" \
            --dump-header "$headers_path" \
            --write-out '%{http_code}' \
            "$url" 2>/dev/null || true)
        if [ "$SMOKE_HTTP_STATUS" = "$expected_status" ]; then
            return 0
        fi
        attempt=$((attempt + 1))
        sleep 0.25
    done
    smoke_die "expected HTTP $expected_status from $url; received $SMOKE_HTTP_STATUS"
}

smoke_wait_log() {
    local log_path="$1"
    local expected="$2"
    local attempt=0
    while [ "$attempt" -lt 40 ]; do
        if grep --fixed-strings --quiet -- "$expected" "$log_path"; then
            return 0
        fi
        attempt=$((attempt + 1))
        sleep 0.1
    done
    echo "smoke: expected diagnostic not found: $expected" >&2
    sed -n '1,120p' "$log_path" >&2
    exit 1
}

smoke_assert_failure() {
    local expected_status="$1"
    local expected_diagnostic="$2"
    local log_path="$3"
    [ "$SMOKE_HTTP_STATUS" = "$expected_status" ] ||
        smoke_die "negative case returned HTTP $SMOKE_HTTP_STATUS, expected $expected_status"
    smoke_wait_log "$log_path" "$expected_diagnostic"
}

smoke_assert_success() {
    local body_path="$1"
    local origin_port="$2"
    local adapter_port="$3"
    [ "$SMOKE_HTTP_STATUS" = "200" ] ||
        smoke_die "publisher request returned HTTP $SMOKE_HTTP_STATUS, expected 200"
    grep --fixed-strings --quiet 'SMOKE_ORIGIN_SENTINEL' "$body_path" ||
        smoke_die "publisher response omitted the stub-origin sentinel"
    grep --fixed-strings --quiet \
        "href=\"http://127.0.0.1:$adapter_port/asset\"" "$body_path" ||
        smoke_die "publisher response omitted the Trusted Server URL rewrite"
    if grep --fixed-strings --quiet \
        "href=\"http://127.0.0.1:$origin_port/asset\"" "$body_path"; then
        smoke_die "publisher response retained the origin URL"
    fi
}

smoke_start_origin() {
    local workspace="$1"
    local origin_port="$2"
    local origin_dir="$workspace/origin"
    mkdir -p "$origin_dir"
    printf '%s\n' \
        "<!doctype html><html><body>SMOKE_ORIGIN_SENTINEL<a href=\"http://127.0.0.1:$origin_port/asset\">asset</a></body></html>" \
        >"$origin_dir/index.html"
    node "$SMOKE_FIXTURES" origin "$origin_port" "$origin_dir" \
        >"$workspace/origin.log" 2>&1 &
    SMOKE_ORIGIN_PID=$!
    smoke_wait_http "http://127.0.0.1:$origin_port/" "200" \
        "$workspace/origin-ready.body" "$workspace/origin-ready.headers"
    smoke_assert_process_alive "$SMOKE_ORIGIN_PID" "stub origin" "$workspace/origin.log"
    grep --fixed-strings --quiet 'SMOKE_ORIGIN_SENTINEL' "$workspace/origin-ready.body" ||
        smoke_die "stub origin did not return its sentinel"
}

smoke_resolve_ts_binary() {
    local repository="$1"
    local candidate="${TS_BIN:-$repository/target/debug/ts}"
    if [ -z "${TS_BIN:-}" ]; then
        cargo build --locked --manifest-path "$repository/Cargo.toml" -p trusted-server-cli --bin ts
    fi
    [ -x "$candidate" ] || smoke_die "Trusted Server CLI not executable: $candidate"
    SMOKE_TS_BIN="$candidate"
}

# EdgeZero `config push` accepts only project-relative adapter paths and
# validates every declared adapter (Spin's check reads spin.toml), so a smoke
# project carries real copies of the manifests it needs at their
# repository-relative paths.
smoke_mirror_manifest() {
    local repository="$1"
    local project="$2"
    local relative="$3"
    mkdir -p "$project/$(dirname "$relative")"
    cp "$repository/$relative" "$project/$relative"
}

smoke_initialize_config() {
    local repository="$1"
    local workspace="$2"
    local origin_port="$3"
    local listener_port="$4"
    SMOKE_APP_CONFIG="$workspace/trusted-server.toml"
    # The starter's provider-less [ec.storage] starts every adapter as written.
    "$SMOKE_TS_BIN" config init --app-config "$SMOKE_APP_CONFIG"
    export TRUSTED_SERVER__PUBLISHER__DOMAIN="127.0.0.1"
    export TRUSTED_SERVER__PUBLISHER__COOKIE_DOMAIN="127.0.0.1"
    export TRUSTED_SERVER__PUBLISHER__ORIGIN_URL="http://127.0.0.1:$origin_port"
    export TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN="http://127.0.0.1:$listener_port"
    "$SMOKE_TS_BIN" config validate \
        --manifest "$repository/edgezero.toml" \
        --app-config "$SMOKE_APP_CONFIG" \
        --strict
}

SMOKE_CONFIG_ENV=TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG_TRUSTED_SERVER_CONFIG
SMOKE_HANDLER_ENV=TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_HANDLER_PASSWORD
SMOKE_PROXY_ENV=TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_PUBLISHER_PROXY_SECRET
SMOKE_EC_ENV=TRUSTED_SERVER_SECRET_TRUSTED_SERVER_SECRETS_EC_PASSPHRASE
SMOKE_HANDLER_VALUE=smoke-admin-password-32-bytes-ok
SMOKE_PROXY_VALUE=smoke-publisher-proxy-secret-32-bytes
SMOKE_EC_VALUE=smoke-edge-cookie-passphrase-32-bytes

# Preserve only synthetic logs and HTTP captures, never runtime config or secrets.
smoke_preserve_artifacts() {
    local workspace="$1"
    [ -n "${SMOKE_ARTIFACT_DIR:-}" ] || return 0
    mkdir -p "$SMOKE_ARTIFACT_DIR" || return 1
    node "$SMOKE_FIXTURES" copy-artifacts "$workspace" "$SMOKE_ARTIFACT_DIR"
}

# The generated fixture contains only ASCII and integer numeric values. Sorting
# keys and compact JSON therefore matches BlobEnvelope's canonical v1 encoding.
smoke_mutate_envelope() {
    local envelope="$1"
    local mode="$2"
    SMOKE_ENVELOPE="$envelope" node "$SMOKE_FIXTURES" mutate-envelope "$mode"
}

smoke_origin_count() {
    # The stub origin logs one quoted request line per request as it answers.
    grep -c '"[A-Z]* /' "$1/origin.log" || true
}

smoke_assert_operational() {
    local base_url="$1"
    local state="$2"
    local prefix="$3"
    local before after path status expected content_type
    local workspace
    workspace=$(dirname "$prefix")
    before=$(smoke_origin_count "$workspace")
    local paths=(health ready)
    [ "$state" != unavailable ] || paths+=(smoke/startup-unavailable)
    for path in "${paths[@]}"; do
        status=200
        expected=ok
        content_type=text/plain
        if [ "$path" != health ]; then
            expected=ready
            if [ "$state" = unavailable ]; then
                status=503
                expected=$'Service Unavailable\n'
                content_type='text/plain; charset=utf-8'
            fi
        fi
        # Capture arbitrary failure paths in the same flat response directory.
        local capture_path=${path//\//-}
        # Keep the publisher status in SMOKE_HTTP_STATUS untouched.
        local probe_status
        probe_status=$(curl --silent --show-error --max-time 10 \
            --output "$prefix-$capture_path.body" --dump-header "$prefix-$capture_path.headers" \
            --write-out '%{http_code}' "$base_url/$path?smoke=1")
        [ "$probe_status" = "$status" ] || smoke_die "$path returned $probe_status, expected $status"
        printf '%s' "$expected" | cmp -s - "$prefix-$capture_path.body" || smoke_die "$path body differs"
        node "$SMOKE_FIXTURES" head-probe "$base_url/$path?smoke=head" \
            "$prefix-$capture_path" "$status" "$content_type"
    done
    after=$(smoke_origin_count "$workspace")
    [ "$before" = "$after" ] || smoke_die "probe forwarded to publisher origin"
}

smoke_assert_unavailable_body() {
    local body_path="$1"
    printf 'Service Unavailable\n' | cmp -s - "$body_path" ||
        smoke_die "startup failure must have the fixed public body"
}

# Retention is best effort after a failed smoke, but never prevents workspace cleanup.
smoke_finish_workspace() {
    local workspace="$1"
    local status="$2"
    if ! smoke_preserve_artifacts "$workspace"; then
        echo "smoke: artifact retention failed: ${SMOKE_ARTIFACT_DIR:-unset}" >&2
        [ "$status" -ne 0 ] || status=1
    fi
    if ! smoke_remove_workspace "$workspace"; then
        echo "smoke: workspace cleanup failed: $workspace" >&2
        [ "$status" -ne 0 ] || status=1
    fi
    return "$status"
}

# Exercise the same wire, authentication, and publisher controls on every adapter.
smoke_assert_http_case() {
    local workspace="$1"
    local case_name="$2"
    local port="$3"
    local expected_status="$4"
    local origin_port="$5"
    local body_path="$workspace/$case_name.body"
    local headers_path="$workspace/$case_name.headers"
    local startup_state=ready
    [ "$expected_status" != 503 ] || startup_state=unavailable
    smoke_wait_http "http://127.0.0.1:$port/health" 200 \
        "$workspace/$case_name-live.body" "$workspace/$case_name-live.headers"
    if [ "$startup_state" = ready ]; then
        smoke_wait_http "http://127.0.0.1:$port/ready" 200 \
            "$workspace/$case_name-ready-wait.body" "$workspace/$case_name-ready-wait.headers"
    fi
    smoke_assert_operational "http://127.0.0.1:$port" "$startup_state" "$workspace/$case_name"
    local origin_before
    origin_before=$(smoke_origin_count "$workspace")
    local SMOKE_AUTHENTICATE=false
    if [ "$case_name" = hostile ]; then
        smoke_wait_http "http://127.0.0.1:$port/private" 401 \
            "$workspace/$case_name-auth.body" "$workspace/$case_name-auth.headers"
        SMOKE_AUTHENTICATE=true
    fi
    smoke_wait_http "http://127.0.0.1:$port/" "$expected_status" \
        "$body_path" "$headers_path"
    if [ "$expected_status" = 503 ]; then
        smoke_assert_unavailable_body "$body_path"
    else
        smoke_assert_success "$body_path" "$origin_port" "$port"
        [ "$(smoke_origin_count "$workspace")" -gt "$origin_before" ] ||
            smoke_die "publisher control never reached origin"
    fi
}

# An otherwise valid legacy envelope emits this ordinary warning during settings load.
# Its info/off pair proves the selected runtime logging input reaches the logger.
smoke_assert_log_filter() {
    local case_name="$1"
    local log_path="$2"
    local warning='proxy.certificate_check = false is ignored;'
    case "$case_name" in
        logging-info) smoke_wait_log "$log_path" "$warning" ;;
        logging-off)
            if grep --fixed-strings --quiet "$warning" "$log_path"; then
                smoke_die "ordinary warning remained visible with logging Off"
            fi
            ;;
    esac
}
