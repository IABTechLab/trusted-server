#!/usr/bin/env bash

# Exercise the complete Axum local config and secret handoff.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/smoke-common.sh
. "$REPO_ROOT/scripts/smoke-common.sh"

smoke_require_command cargo
smoke_require_command curl
smoke_require_command jq
smoke_require_python
smoke_require_command pgrep
smoke_require_command ps

WORKSPACE=$(smoke_make_workspace axum)
ORIGIN_PORT=${AXUM_SMOKE_ORIGIN_PORT:-18889}
BASE_PORT=${AXUM_SMOKE_PORT:-18890}
ORIGIN_PID=""
APP_PID=""
APP_PROCESS_GROUP=""
APP_GROUP_FILE=""

app_is_running() {
    kill -0 "$APP_PID" 2>/dev/null || {
        [ -n "$APP_PROCESS_GROUP" ] && kill -0 -- "$APP_PROCESS_GROUP" 2>/dev/null
    }
}

stop_app() {
    [ -n "$APP_PID" ] || return 0
    local children=""
    local owned_group=""
    local attempt=0
    if [ -n "$APP_PROCESS_GROUP" ] && kill -0 "$APP_PID" 2>/dev/null; then
        # Freeze our launcher before observing its children: an empty snapshot
        # alone would let a partially launched CLI spawn after that observation.
        kill -STOP "$APP_PID" 2>/dev/null || true
        local state=""
        while [ "$attempt" -lt 10 ]; do
            state=$(ps -o stat= -p "$APP_PID" 2>/dev/null || true)
            case "$state" in
                *T*) break ;;
                ""|*Z*) break ;;
            esac
            sleep 0.01
            attempt=$((attempt + 1))
        done
        case "$state" in
            *T*)
                children=$(pgrep -P "$APP_PID" 2>/dev/null || true)
                if [ -n "$children" ]; then
                    local child
                    for child in $children; do
                        kill -TERM "$child" 2>/dev/null || true
                    done
                else
                    # Our Python/CLI launcher leaves TERM at its default and
                    # unblocked. Queue it before CONT so it cannot spawn next.
                    kill -TERM "$APP_PID" 2>/dev/null || true
                fi
                kill -CONT "$APP_PID" 2>/dev/null || true
                ;;
            ""|*Z*)
                # An exited shell job still belongs to us; reap it below.
                kill -CONT "$APP_PID" 2>/dev/null || true
                ;;
            *)
                # Never leave our launcher stopped if confirmation fails.
                kill -CONT "$APP_PID" 2>/dev/null || true
                echo "smoke: could not confirm the owned Axum launcher stopped" >&2
                return 1
                ;;
        esac
    else
        # Direct-binary negative cases have no waiting CLI parent.
        kill -TERM "$APP_PID" 2>/dev/null || true
    fi
    attempt=0
    while app_is_running && [ "$attempt" -lt 30 ]; do
        if [ "$attempt" -eq 20 ]; then
            # Leave the CLI alive to reap a server that ignores TERM, too.
            local child
            for child in $children; do
                local parent
                parent=$(ps -o ppid= -p "$child" 2>/dev/null | tr -d '[:space:]' || true)
                if [ "$parent" = "$APP_PID" ]; then
                    kill -KILL "$child" 2>/dev/null || true
                fi
            done
        fi
        sleep 0.1
        attempt=$((attempt + 1))
    done
    # The owned launcher records this only after setsid, before exec. Retain
    # group ownership even if the CLI exits before cleanup can inspect it.
    if [ -n "$APP_GROUP_FILE" ] && [ -f "$APP_GROUP_FILE" ]; then
        local recorded
        recorded=$(cat "$APP_GROUP_FILE" 2>/dev/null || true)
        if [ "$recorded" = "$APP_PID" ] && [ "$APP_PROCESS_GROUP" = "-$APP_PID" ]; then
            owned_group="$APP_PROCESS_GROUP"
        fi
    fi
    # Only signal a group whose leader was verified as our own launcher.
    [ -z "$owned_group" ] || kill -KILL -- "$owned_group" 2>/dev/null || true
    kill -KILL "$APP_PID" 2>/dev/null || true
    # Do not enter an unbounded wait if even SIGKILL has not completed.
    attempt=0
    while app_is_running && [ "$attempt" -lt 20 ]; do
        sleep 0.1
        attempt=$((attempt + 1))
    done
    if ! app_is_running; then
        wait "$APP_PID" 2>/dev/null || true
    else
        echo "smoke: Axum did not exit within the teardown deadline" >&2
        return 1
    fi
    APP_PID=""
    APP_PROCESS_GROUP=""
    APP_GROUP_FILE=""
}

cleanup() {
    # The status the script was already exiting with when the trap fired.
    local exit_status=$?
    local teardown_status=0
    stop_app || teardown_status=$?
    smoke_stop_process "$ORIGIN_PID"
    smoke_preserve_artifacts "$WORKSPACE"
    smoke_remove_workspace "$WORKSPACE"
    # Fail an otherwise passing run explicitly rather than relying on errexit
    # to act on the trap's return status, and let an earlier failure keep its
    # own status instead of replacing it with the teardown status.
    if [ "$exit_status" -eq 0 ] && [ "$teardown_status" -ne 0 ]; then
        exit "$teardown_status"
    fi
}
trap cleanup EXIT INT TERM

smoke_resolve_ts_binary "$REPO_ROOT"
AXUM_BINARY=${AXUM_BINARY_PATH:-$REPO_ROOT/target/debug/trusted-server-axum}
if [ -z "${AXUM_BINARY_PATH:-}" ]; then
    cargo build --locked --manifest-path "$REPO_ROOT/Cargo.toml" -p trusted-server-adapter-axum
fi
[ -x "$AXUM_BINARY" ] || smoke_die "Axum binary not executable: $AXUM_BINARY"
AXUM_BINARY=$(python3 -c 'from pathlib import Path; import sys; print(Path(sys.argv[1]).resolve())' "$AXUM_BINARY")

smoke_start_origin "$WORKSPACE" "$ORIGIN_PORT"
ORIGIN_PID=$SMOKE_ORIGIN_PID
smoke_initialize_config "$REPO_ROOT" "$WORKSPACE" "$ORIGIN_PORT" "$((BASE_PORT + 4))" "axum"
# Rewrite only the fixture's path fields and Axum launcher. Keep its real
# declarations, and reject syntax this bounded source editor cannot identify.
python3 - "$REPO_ROOT/edgezero.toml" "$WORKSPACE/edgezero.toml" "$REPO_ROOT" <<'PY'
import copy
import json
from pathlib import Path
import re
import sys
import tomllib

source = Path(sys.argv[1]).read_text()
original = tomllib.loads(source)
expected = copy.deepcopy(original)
replacements = {}


def replace(table, key, value):
    target = expected
    for part in table:
        target = target[part]
    if key not in target or not isinstance(target[key], str):
        raise SystemExit('Expected an Axum serve command and string fixture paths')
    target[key] = value
    replacements[(*table, key)] = value


replace(('adapters', 'axum', 'commands'), 'serve', 'exec "$AXUM_SMOKE_BINARY"')
repository = Path(sys.argv[3]).resolve()
replace(('app',), 'entry', str(repository / original['app']['entry']))
for adapter, settings in original['adapters'].items():
    for key in ('crate', 'manifest'):
        value = settings['adapter'][key]
        replace(('adapters', adapter, 'adapter'), key, str(repository / value))

# This editor supports ordinary, one-line table/key assignments in the tracked
# fixture. Semantic comparison below prevents a partial or unrelated rewrite.
table = ()
seen = set()
lines = []
for line in source.splitlines(keepends=True):
    header = re.fullmatch(r'\s*\[([A-Za-z0-9_.-]+)\]\s*(?:#.*)?', line.rstrip('\n'))
    if header:
        table = tuple(header[1].split('.'))
    assignment = re.match(r'^(\s*)([A-Za-z0-9_-]+)\s*=', line)
    path = (*table, assignment[2]) if assignment else None
    if path in replacements:
        if path in seen:
            raise SystemExit('Ambiguous Axum serve command or fixture path')
        seen.add(path)
        # JSON with raw Unicode supplies TOML-compatible string escapes here;
        # the parsed whole-document equality remains the authority.
        line = assignment[1] + assignment[2] + ' = ' + json.dumps(
            replacements[path], ensure_ascii=False
        ) + '\n'
    lines.append(line)
if seen != replacements.keys():
    raise SystemExit('Unsupported Axum serve command or fixture path syntax')
result = ''.join(lines)
if tomllib.loads(result) != expected:
    raise SystemExit('Fixture rewrite changes unrelated manifest values')
Path(sys.argv[2]).write_text(result)
PY
(
    cd "$WORKSPACE"
    "$SMOKE_TS_BIN" config push \
        --adapter axum \
        --local \
        --manifest "$WORKSPACE/edgezero.toml" \
        --app-config "$SMOKE_APP_CONFIG" \
        --yes \
        --no-diff
)
ENVELOPE=$(jq --exit-status --raw-output \
    '.trusted_server_config' \
    "$WORKSPACE/.edgezero/local-config-trusted_server_config.json")

run_case() {
    local case_name="$1"
    local launch_mode="$2"
    shift
    case "$launch_mode" in
        serve|binary) ;;
        *) smoke_die "unknown Axum launch mode: $launch_mode" ;;
    esac
    local port="$2"
    local config_value="$3"
    local handler_value="$4"
    local proxy_value="$5"
    local ec_value="$6"
    local expected_status="$7"
    local expected_diagnostic="${8:-}"
    local log_path="$WORKSPACE/$case_name.log"
    local body_path="$WORKSPACE/$case_name.body"
    local headers_path="$WORKSPACE/$case_name.headers"
    local config_dir="$WORKSPACE/$case_name-config"
    if [ "$launch_mode" = serve ]; then
        # Read the publication output unchanged, without a conversion step.
        config_dir="$WORKSPACE/.edgezero"
    fi
    # The declared local record provider needs a root even without ec.storage.
    local data_dir="$WORKSPACE/$case_name-data"
    mkdir -p "$config_dir" "$data_dir"
    config_dir=$(cd "$config_dir" && pwd -P)
    data_dir=$(cd "$data_dir" && pwd -P)
    if [ "$launch_mode" = binary ]; then
        # Negative cases change the entry in an otherwise valid outer map.
        jq --null-input --arg envelope "$config_value" \
            'if $envelope == "" then {} else {trusted_server_config: $envelope} end' \
            >"$config_dir/local-config-trusted_server_config.json"
    fi
    local env_args=(
        env -i
        "PATH=$PATH"
        "EDGEZERO__LOGGING__LEVEL=info"
        "EDGEZERO__ADAPTER__HOST=127.0.0.1"
        "EDGEZERO__ADAPTER__PORT=$port"
        "EDGEZERO__ADAPTER__CONFIG_DIR=$config_dir"
        "EDGEZERO__ADAPTER__DATA_DIR=$data_dir"
        "EDGEZERO__ADAPTER__SHUTDOWN_GRACE_SECONDS=1"
        # Valid legacy values must never rescue a missing prepared input.
        "$SMOKE_CONFIG_ENV=$ENVELOPE"
        "$SMOKE_HANDLER_ENV=$SMOKE_HANDLER_VALUE"
        "$SMOKE_PROXY_ENV=$SMOKE_PROXY_VALUE"
        "$SMOKE_EC_ENV=$SMOKE_EC_VALUE"
        "TRUSTED_SERVER__PUBLISHER__ORIGIN_URL=http://poison.example.com"
    )
    if [ "${HOME+x}" = x ]; then
        env_args+=("HOME=$HOME")
    fi
    [ -z "$handler_value" ] || env_args+=("EDGEZERO__SECRETS__HANDLER_PASSWORD=$handler_value")
    [ -z "$proxy_value" ] || env_args+=("EDGEZERO__SECRETS__PUBLISHER_PROXY_SECRET=$proxy_value")
    [ -z "$ec_value" ] || env_args+=("EDGEZERO__SECRETS__EC_PASSPHRASE=$ec_value")

    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"

    APP_GROUP_FILE=""
    if [ "$launch_mode" = serve ]; then
        APP_GROUP_FILE="$WORKSPACE/$case_name.process-group"
        local serve_binary
        serve_binary=$(cd "$(dirname "$SMOKE_TS_BIN")" && pwd -P)/$(basename "$SMOKE_TS_BIN")
        (
            cd "$WORKSPACE"
            # Own the launcher and its server descendants as one process group.
            exec "${env_args[@]}" "AXUM_SMOKE_BINARY=$AXUM_BINARY" python3 -c \
                'import os, sys
os.setsid()
with open(sys.argv[1], "w") as receipt:
    receipt.write(str(os.getpgrp()))
os.execv(sys.argv[2], sys.argv[2:])' \
                "$APP_GROUP_FILE" "$serve_binary" serve --adapter axum
        ) >"$log_path" 2>&1 &
        APP_PID=$!
        APP_PROCESS_GROUP="-$APP_PID"
    else
        "${env_args[@]}" "$AXUM_BINARY" >"$log_path" 2>&1 &
        APP_PID=$!
    fi
    local startup_state=ready
    [ "$expected_status" != 503 ] || startup_state=unavailable
    smoke_wait_http "http://127.0.0.1:$port/health" 200 \
        "$WORKSPACE/$case_name-live.body" "$WORKSPACE/$case_name-live.headers"
    if [ "$startup_state" = ready ]; then
        smoke_wait_http "http://127.0.0.1:$port/ready" 200 \
            "$WORKSPACE/$case_name-ready-wait.body" "$WORKSPACE/$case_name-ready-wait.headers"
    fi
    smoke_assert_operational "http://127.0.0.1:$port" "$startup_state" "$WORKSPACE/$case_name"
    local origin_before
    origin_before=$(smoke_origin_count "$WORKSPACE")
    local SMOKE_AUTHENTICATE=false
    if [ "$case_name" = hostile ]; then
        smoke_wait_http "http://127.0.0.1:$port/private" 401 \
            "$WORKSPACE/$case_name-auth.body" "$WORKSPACE/$case_name-auth.headers"
        SMOKE_AUTHENTICATE=true
    fi
    smoke_wait_http "http://127.0.0.1:$port/" "$expected_status" \
        "$body_path" "$headers_path"
    smoke_assert_process_alive "$APP_PID" "Axum" "$log_path"
    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"
    stop_app

    if [ -n "$expected_diagnostic" ]; then
        smoke_assert_unavailable_body "$body_path"
        smoke_assert_failure "$expected_status" "$expected_diagnostic" "$log_path"
        # Diagnostics name config paths, never reference keys: a key is an
        # operator-supplied string that could hold a misplaced secret.
        local reference
        for reference in handler_password publisher_proxy_secret ec_passphrase; do
            if grep -qF "$reference" "$log_path"; then
                smoke_die "$case_name printed the reference key $reference"
            fi
        done
        # A diagnostic that lists every path would hide which secret is absent.
        local path
        for path in 'handlers[0].password' publisher.proxy_secret ec.passphrase; do
            case "$expected_diagnostic" in
                *"\`$path\`"*) ;;
                *)
                    if grep -qF "\`$path\`" "$log_path"; then
                        smoke_die "$case_name named the present secret path $path"
                    fi
                    ;;
            esac
        done
    else
        smoke_assert_success "$body_path" "$ORIGIN_PORT" "$port"
        [ "$(smoke_origin_count "$WORKSPACE")" -gt "$origin_before" ] || smoke_die "publisher control never reached origin"
    fi
    echo "axum startup case passed: $case_name"
}

run_case missing-config binary "$BASE_PORT" "" \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 503 \
    "Trusted Server config envelope is missing"
run_case missing-handler binary "$((BASE_PORT + 1))" "$ENVELOPE" \
    "" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 503 \
    "required app-config secret at \`handlers[0].password\` is missing"
run_case missing-proxy binary "$((BASE_PORT + 2))" "$ENVELOPE" \
    "$SMOKE_HANDLER_VALUE" "" "$SMOKE_EC_VALUE" 503 \
    "required app-config secret at \`publisher.proxy_secret\` is missing"
run_case missing-ec binary "$((BASE_PORT + 3))" "$ENVELOPE" \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "" 503 \
    "required app-config secret at \`ec.passphrase\` is missing"
INVALID_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" invalid)
HOSTILE_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" hostile)
run_case malformed-envelope binary "$((BASE_PORT + 5))" '{' \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 503 \
    'failed to parse Trusted Server app-config blob envelope'
run_case invalid-settings binary "$((BASE_PORT + 6))" "$INVALID_ENVELOPE" \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 503 \
    'invalid_publisher_domain'
run_case hostile binary "$((BASE_PORT + 4))" "$HOSTILE_ENVELOPE" \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 200
run_case positive serve "$((BASE_PORT + 4))" "$ENVELOPE" \
    "$SMOKE_HANDLER_VALUE" "$SMOKE_PROXY_VALUE" "$SMOKE_EC_VALUE" 200

echo "Axum first-success smoke passed"
