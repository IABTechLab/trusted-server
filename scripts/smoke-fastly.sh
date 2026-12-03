#!/usr/bin/env bash

# Exercise Fastly local config push, secret provisioning, and publisher proxying.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/smoke-common.sh
. "$REPO_ROOT/scripts/smoke-common.sh"

smoke_require_command cargo
smoke_require_command curl
smoke_require_command fastly
VICEROY_BINARY=${VICEROY_BINARY_PATH:-$(command -v viceroy || true)}
[ -x "$VICEROY_BINARY" ] || smoke_die "Viceroy executable not found: $VICEROY_BINARY"
smoke_require_python
smoke_require_command pgrep

WORKSPACE=$(smoke_make_workspace fastly)
FASTLY_PROJECT="$WORKSPACE/project"
FASTLY_MANIFEST="$FASTLY_PROJECT/fastly.toml"
EDGEZERO_MANIFEST="$FASTLY_PROJECT/edgezero.toml"
ORIGIN_PORT=${FASTLY_SMOKE_ORIGIN_PORT:-18989}
BASE_PORT=${FASTLY_SMOKE_PORT:-18980}
POSITIVE_PORT=$((BASE_PORT + 4))
ORIGIN_PID=""
APP_PID=""

cleanup() {
    local status=$?
    trap - EXIT INT TERM
    smoke_stop_process "$APP_PID"
    smoke_stop_process "$ORIGIN_PID"
    smoke_finish_workspace "$WORKSPACE" "$status" || status=$?
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$FASTLY_PROJECT"
cp "$REPO_ROOT/edgezero.toml" "$EDGEZERO_MANIFEST"
# The base manifest defines the same secret keys this smoke appends. Drop its
# entries on copy, or removing an appended block would still leave a resolvable
# value and the missing-secret cases could not fail.
# The base manifest indents its table headers; the blocks this smoke appends
# are unindented. Match either form.
awk '
    /^[[:space:]]*\[\[local_server\.secret_stores\.trusted_server_secrets\]\][[:space:]]*$/ {
        if ((getline key_line) <= 0 || (getline data_line) <= 0) {
            exit 2
        }
        removed++
        next
    }
    { print }
    END {
        if (removed < 1) {
            print "expected at least one base secret block to strip; found 0" > "/dev/stderr"
            exit 1
        }
    }
' "$REPO_ROOT/fastly.toml" >"$FASTLY_MANIFEST"
ln -s "$REPO_ROOT/crates" "$FASTLY_PROJECT/crates"

smoke_resolve_ts_binary "$REPO_ROOT"
WASM_BINARY=${WASM_BINARY_PATH:-$REPO_ROOT/target/wasm32-wasip1/release/trusted-server-adapter-fastly.wasm}
if [ -z "${WASM_BINARY_PATH:-}" ]; then
    cargo build --locked \
        --manifest-path "$REPO_ROOT/Cargo.toml" \
        --package trusted-server-adapter-fastly \
        --release \
        --target wasm32-wasip1
fi
[ -f "$WASM_BINARY" ] || smoke_die "Fastly Wasm artifact not found: $WASM_BINARY"

smoke_start_origin "$WORKSPACE" "$ORIGIN_PORT"
ORIGIN_PID=$SMOKE_ORIGIN_PID
# The positive case uses the final listener in the case sequence.
smoke_initialize_config "$FASTLY_PROJECT" "$WORKSPACE" "$ORIGIN_PORT" "$POSITIVE_PORT" "fastly"

run_case() {
    local case_name="$1"
    local port="$2"
    local expected_status="$3"
    local expected_diagnostic="${4:-}"
    local log_path="$WORKSPACE/$case_name.log"

    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"

    python3 - "$FASTLY_MANIFEST" "${SMOKE_LOGGING_LEVEL:-info}" <<'PYLOG'
import pathlib, re, sys
path = pathlib.Path(sys.argv[1])
source = path.read_text()
line = 'EDGEZERO__LOGGING__LEVEL = "' + sys.argv[2] + '"'
if re.search(r'(?m)^EDGEZERO__LOGGING__LEVEL =', source):
    source = re.sub(r'(?m)^EDGEZERO__LOGGING__LEVEL =.*$', line, source)
else:
    source += '\n[local_server.config_stores.edgezero_logging]\nformat = "inline-toml"\n[local_server.config_stores.edgezero_logging.contents]\n' + line + '\n'
path.write_text(source)
PYLOG
    fastly compute serve \
        --dir "$FASTLY_PROJECT" \
        --file "$WASM_BINARY" \
        --viceroy-path "$VICEROY_BINARY" \
        --addr "127.0.0.1:$port" >"$log_path" 2>&1 &
    APP_PID=$!

    smoke_assert_http_case "$WORKSPACE" "$case_name" "$port" "$expected_status" "$ORIGIN_PORT"
    smoke_assert_process_alive "$APP_PID" "Fastly CLI" "$log_path"
    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"
    smoke_stop_process "$APP_PID"
    APP_PID=""

    if [ -n "$expected_diagnostic" ]; then
        smoke_assert_failure "$expected_status" "$expected_diagnostic" "$log_path"
    fi
    smoke_assert_log_filter "$case_name" "$log_path"
    echo "fastly startup case passed: $case_name"
}

write_without_secret() {
    local source="$1"
    local destination="$2"
    local missing_key="$3"
    awk -v missing_key="$missing_key" '
        /^[[:space:]]*\[\[local_server\.secret_stores\.trusted_server_secrets\]\][[:space:]]*$/ {
            header = $0
            if ((getline key_line) <= 0 || (getline data_line) <= 0) {
                exit 2
            }
            if (key_line == "key = \"" missing_key "\"" &&
                data_line ~ /^data = "[^"]*"$/) {
                removed++
                next
            }
            print header
            print key_line
            print data_line
            next
        }
        { print }
        END {
            if (removed != 1) {
                print "expected one Fastly secret block for " missing_key \
                    "; found " (removed + 0) > "/dev/stderr"
                exit 1
            }
        }
    ' "$source" >"$destination"
}

cat >>"$FASTLY_MANIFEST" <<EOF

[[local_server.secret_stores.trusted_server_secrets]]
key = "handler_password"
data = "$SMOKE_HANDLER_VALUE"

[[local_server.secret_stores.trusted_server_secrets]]
key = "publisher_proxy_secret"
data = "$SMOKE_PROXY_VALUE"

[[local_server.secret_stores.trusted_server_secrets]]
key = "ec_passphrase"
data = "$SMOKE_EC_VALUE"
EOF

run_case missing-config "$BASE_PORT" 503 \
    "key 'trusted_server_config' not found in config store 'trusted_server_config'"

(
    cd "$FASTLY_PROJECT"
    "$SMOKE_TS_BIN" config push \
        --adapter fastly \
        --local \
        --manifest "$EDGEZERO_MANIFEST" \
        --app-config "$SMOKE_APP_CONFIG" \
        --yes \
        --no-diff
)

CONFIGURED_FASTLY="$WORKSPACE/fastly.toml.configured"
cp "$FASTLY_MANIFEST" "$CONFIGURED_FASTLY"

write_without_secret "$CONFIGURED_FASTLY" "$FASTLY_MANIFEST" handler_password
run_case missing-handler "$((BASE_PORT + 1))" 503 \
    "failed to resolve secret reference at \`handlers[0].password\`"
write_without_secret "$CONFIGURED_FASTLY" "$FASTLY_MANIFEST" publisher_proxy_secret
run_case missing-proxy "$((BASE_PORT + 2))" 503 \
    "failed to resolve secret reference at \`publisher.proxy_secret\`"
write_without_secret "$CONFIGURED_FASTLY" "$FASTLY_MANIFEST" ec_passphrase
run_case missing-ec "$((BASE_PORT + 3))" 503 \
    "failed to resolve secret reference at \`ec.passphrase\`"

# Mutate the config store only after the strict CLI push has succeeded.
ENVELOPE=$(python3 - "$CONFIGURED_FASTLY" <<'PYREAD'
import sys, tomllib
with open(sys.argv[1], 'rb') as source:
    print(tomllib.load(source)['local_server']['config_stores']['trusted_server_config']['contents']['trusted_server_config'])
PYREAD
)
write_runtime_envelope() {
    SMOKE_ENVELOPE="$1" python3 - "$CONFIGURED_FASTLY" "$FASTLY_MANIFEST" <<'PYWRITE'
import json, os, pathlib, re, sys
source = pathlib.Path(sys.argv[1]).read_text()
source, count = re.subn(r'(?m)^(\s*trusted_server_config\s*=).*$', lambda match: match[1] + ' ' + json.dumps(os.environ['SMOKE_ENVELOPE']), source)
assert count == 1, f'expected exactly one config-store value, found {count}'
pathlib.Path(sys.argv[2]).write_text(source)
PYWRITE
}
INVALID_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" invalid)
HOSTILE_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" hostile)
write_runtime_envelope '{'
run_case malformed-envelope "$((BASE_PORT + 5))" 503 \
    'failed to parse Trusted Server app-config blob envelope'
SMOKE_LOGGING_LEVEL=off run_case malformed-envelope-off "$((BASE_PORT + 7))" 503 \
    'failed to parse Trusted Server app-config blob envelope'
write_runtime_envelope "$INVALID_ENVELOPE"
run_case invalid-settings "$((BASE_PORT + 6))" 503 'invalid_publisher_domain'
write_runtime_envelope "$HOSTILE_ENVELOPE"
run_case hostile "$POSITIVE_PORT" 200

cp "$CONFIGURED_FASTLY" "$FASTLY_MANIFEST"
run_case positive "$POSITIVE_PORT" 200

LEGACY_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" legacy-tls)
write_runtime_envelope "$LEGACY_ENVELOPE"
run_case logging-info "$POSITIVE_PORT" 200
SMOKE_LOGGING_LEVEL=off run_case logging-off "$POSITIVE_PORT" 200

echo "Fastly first-success smoke passed"
