#!/usr/bin/env bash

# Exercise the Cloudflare startup handoff, publisher, and SQLite identity lifecycle.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
# A relative bundle override names a path from the caller's directory.
case "${CLOUDFLARE_BUILD_PATH:-}" in
    "" | /*) ;;
    *) CLOUDFLARE_BUILD_PATH="$PWD/$CLOUDFLARE_BUILD_PATH" ;;
esac
# Tool-manager shims resolve the declared versions from the working directory.
cd "$REPO_ROOT"
# shellcheck source=scripts/smoke-common.sh
. "$REPO_ROOT/scripts/smoke-common.sh"

smoke_require_command bash
smoke_require_command cargo
smoke_require_command curl
smoke_require_command jq
smoke_require_command node
smoke_require_command wrangler
smoke_require_command pgrep

EXPECTED_WRANGLER=$(awk '$1 == "wrangler" { print $2 }' "$REPO_ROOT/.tool-versions")
[ -n "$EXPECTED_WRANGLER" ] || smoke_die "missing Wrangler pin in .tool-versions"
ACTUAL_WRANGLER=$(wrangler --version | sed -nE 's/^([0-9]+\.[0-9]+\.[0-9]+)$/\1/p') ||
    smoke_die "could not run: wrangler --version"
[ "$ACTUAL_WRANGLER" = "$EXPECTED_WRANGLER" ] ||
    smoke_die "Wrangler $EXPECTED_WRANGLER is required; found ${ACTUAL_WRANGLER:-unknown}"

WORKSPACE=$(smoke_make_workspace cloudflare)
ORIGIN_PORT=${CLOUDFLARE_SMOKE_ORIGIN_PORT:-19089}
BASE_PORT=${CLOUDFLARE_SMOKE_PORT:-19080}
POSITIVE_PORT=$((BASE_PORT + 4))
ORIGIN_PID=""
APP_PID=""
PROVIDER_PID=""
PROVIDER_URL=""
SMOKE_PULL_VALUE=smoke-pull-sync-token-32-bytes-ok

cleanup() {
    local status=$?
    trap - EXIT INT TERM
    smoke_stop_process "$APP_PID"
    smoke_stop_process "$PROVIDER_PID"
    smoke_stop_process "$ORIGIN_PID"
    smoke_finish_workspace "$WORKSPACE" "$status" || status=$?
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Keep Node and Wrangler shims pinned for CLI subprocesses and the copied Worker.
cp "$REPO_ROOT/.tool-versions" "$WORKSPACE/.tool-versions"

smoke_resolve_ts_binary "$REPO_ROOT"
CLOUDFLARE_ROOT="$REPO_ROOT/crates/trusted-server-adapter-cloudflare"
if [ -z "${CLOUDFLARE_BUILD_PATH:-}" ]; then
    (cd "$CLOUDFLARE_ROOT" && bash build.sh)
fi
CLOUDFLARE_BUILD_PATH=${CLOUDFLARE_BUILD_PATH:-$CLOUDFLARE_ROOT/build}
[ -f "$CLOUDFLARE_BUILD_PATH/index.js" ] ||
    smoke_die "Cloudflare Worker bundle not found: $CLOUDFLARE_BUILD_PATH/index.js"
CLOUDFLARE_BUILD_PATH=$(cd -- "$CLOUDFLARE_BUILD_PATH" && pwd -P)

smoke_start_origin "$WORKSPACE" "$ORIGIN_PORT"
ORIGIN_PID=$SMOKE_ORIGIN_PID
# The positive case uses the final listener in the case sequence.
smoke_initialize_config "$REPO_ROOT" "$WORKSPACE" "$ORIGIN_PORT" "$POSITIVE_PORT" "cloudflare"

# EdgeZero `config push --local` needs project-relative adapter paths with the
# manifest inside its crate, so mirror the repository layout in the workspace.
CLOUDFLARE_WORK="$WORKSPACE/crates/trusted-server-adapter-cloudflare"
mkdir -p "$CLOUDFLARE_WORK"
cp "$CLOUDFLARE_ROOT/wrangler.toml" "$CLOUDFLARE_WORK/wrangler.toml"
cp "$CLOUDFLARE_ROOT/wrangler.ci.toml" "$CLOUDFLARE_WORK/wrangler.ci.toml"
ln -s "$CLOUDFLARE_BUILD_PATH" "$CLOUDFLARE_WORK/build"
cp "$REPO_ROOT/edgezero.toml" "$WORKSPACE/edgezero.toml"
smoke_mirror_manifest "$REPO_ROOT" "$WORKSPACE" crates/trusted-server-adapter-spin/spin.toml

push_config() {
    local app_config="$1"
    (
        cd "$WORKSPACE"
        EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=TRUSTED_SERVER_KV \
            "$SMOKE_TS_BIN" config push \
            --adapter cloudflare \
            --local \
            --manifest "$WORKSPACE/edgezero.toml" \
            --app-config "$app_config" \
            --yes \
            --no-diff
    )
    ENVELOPE=$(
        cd "$CLOUDFLARE_WORK"
        wrangler kv key get trusted_server_config \
            --binding TRUSTED_SERVER_KV \
            --local \
            --config wrangler.toml
    )
    [ -n "$ENVELOPE" ] || smoke_die "Wrangler KV read-back returned an empty envelope"
    CONFIG_JSON=$(jq -cn --arg app_config "$ENVELOPE" '{app_config: $app_config}')
}
push_config "$SMOKE_APP_CONFIG"

write_runtime_config() {
    local destination="$1"
    local config_json="$2"
    local missing_key="$3"
    local template="$4"
    local records="$5"
    local config_line=""
    if [ -n "$config_json" ]; then
        config_line="TRUSTED_SERVER_CONFIG = '''$config_json'''"
    fi
    CLOUDFLARE_SMOKE_CONFIG_LINE="$config_line" awk \
        -v logging_level="${SMOKE_LOGGING_LEVEL:-info}" \
        -v records="$records" \
        -v missing_key="$missing_key" \
        -v handler="$SMOKE_HANDLER_VALUE" \
        -v proxy="$SMOKE_PROXY_VALUE" \
        -v ec="$SMOKE_EC_VALUE" \
        -v pull="${PROVIDER_URL:+$SMOKE_PULL_VALUE}" '
        BEGIN {
            config_line = ENVIRON["CLOUDFLARE_SMOKE_CONFIG_LINE"]
        }
        /^\[/ {
            omit = records == "omit" && ($0 == "[[durable_objects.bindings]]" || $0 == "[[migrations]]")
        }
        omit { next }
        /^TRUSTED_SERVER_CONFIG = / {
            placeholders++
            if (config_line != "") {
                print config_line
            }
            next
        }
        # Keep the ordinary manifest build hook, but reuse the exact bundle tested by CI.
        $0 == "command = \"bash build.sh\"" {
            print "command = \"test -r build/index.js\""
            next
        }
        $0 == "[vars]" {
            print
            print "EDGEZERO__LOGGING__LEVEL = \"" logging_level "\""
            if (missing_key != "handler_password") {
                print "handler_password = \"" handler "\""
            }
            if (missing_key != "publisher_proxy_secret") {
                print "publisher_proxy_secret = \"" proxy "\""
            }
            if (missing_key != "ec_passphrase") {
                print "ec_passphrase = \"" ec "\""
            }
            if (pull != "") {
                print "smoke_pull_token = \"" pull "\""
            }
            next
        }
        { print }
        END {
            if (placeholders != 1) {
                print "Cloudflare smoke template must contain one config placeholder" > "/dev/stderr"
                exit 1
            }
        }
    ' "$template" >"$destination"
}

start_worker() {
    local case_name="$1"
    local port="$2"
    local config_json="$3"
    local missing_key="$4"
    local template="$5"
    local records="$6"
    local config_path="$CLOUDFLARE_WORK/wrangler.$case_name.toml"

    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"
    write_runtime_config "$config_path" "$config_json" "$missing_key" "$template" "$records"
    (
        cd "$CLOUDFLARE_WORK"
        exec wrangler dev \
            --local \
            --config "$config_path" \
            --port "$port" \
            --ip 127.0.0.1 \
            --persist-to "$WORKSPACE/$case_name-state"
    ) >"$WORKSPACE/$case_name.log" 2>&1 &
    APP_PID=$!
}

stop_worker() {
    smoke_assert_process_alive "$APP_PID" "Wrangler" "$WORKSPACE/$1.log"
    smoke_assert_process_alive "$ORIGIN_PID" "stub origin" "$WORKSPACE/origin.log"
    smoke_stop_process "$APP_PID"
    APP_PID=""
}

assert_identity() {
    SMOKE_PROVIDER_URL="$PROVIDER_URL" SMOKE_PULL_TOKEN="$SMOKE_PULL_VALUE" \
        SMOKE_ADMIN_PASSWORD="$SMOKE_HANDLER_VALUE" node "$REPO_ROOT/scripts/smoke-cloudflare-identity.mjs" \
        "http://127.0.0.1:$POSITIVE_PORT" "$WORKSPACE/$1" "$2"
}

start_provider() {
    # The production pull-sync route requires HTTPS. Trust only the local fixture
    # certificate rather than disabling certificate validation for the smoke.
    smoke_require_command openssl
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
        -subj '/CN=127.0.0.1' \
        -config <(printf '%s\n' '[req]' 'distinguished_name = dn' 'x509_extensions = tls' \
            '[dn]' '[tls]' 'subjectAltName = IP:127.0.0.1' 'basicConstraints = critical,CA:TRUE') \
        -out "$WORKSPACE/provider-cert.pem" -keyout "$WORKSPACE/provider-key.pem" \
        >"$WORKSPACE/provider-certificate.log" 2>&1 || smoke_die "could not create the local provider certificate"
    SMOKE_PULL_TOKEN="$SMOKE_PULL_VALUE" node "$REPO_ROOT/scripts/smoke-cloudflare-provider.mjs" \
        "$WORKSPACE/provider-cert.pem" "$WORKSPACE/provider-key.pem" >"$WORKSPACE/provider.log" 2>&1 &
    PROVIDER_PID=$!
    smoke_wait_log "$WORKSPACE/provider.log" 'https://127.0.0.1:'
    smoke_assert_process_alive "$PROVIDER_PID" "stub pull-sync provider" "$WORKSPACE/provider.log"
    PROVIDER_URL=$(awk '/^https:\/\/127\.0\.0\.1:/ { print; exit }' "$WORKSPACE/provider.log")
}

run_case() {
    local case_name="$1"
    local port="$2"
    local config_json="$3"
    local missing_key="$4"
    local expected_status="$5"
    local missing_binding="${6:-}"
    local expected_diagnostic="${7:-}"
    local log_path="$WORKSPACE/$case_name.log"

    start_worker "$case_name" "$port" "$config_json" "$missing_key" "$CLOUDFLARE_WORK/wrangler.ci.toml" omit
    smoke_assert_http_case "$WORKSPACE" "$case_name" "$port" "$expected_status" "$ORIGIN_PORT"
    if [ "$case_name" = positive ]; then
        assert_identity "$case_name" no-store
    fi
    stop_worker "$case_name"

    if [ -n "$expected_diagnostic" ]; then
        grep --fixed-strings --quiet 'Your Worker has access to the following bindings:' "$log_path" ||
            smoke_die "Wrangler did not report the runtime binding inventory"
        if [ -n "$missing_binding" ] && grep --fixed-strings --quiet "$missing_binding" "$log_path"; then
            smoke_die "negative case unexpectedly exposed $missing_binding"
        fi
        if [ "$missing_binding" = "env.TRUSTED_SERVER_CONFIG" ]; then
            grep --fixed-strings --quiet 'env.handler_password' "$log_path" ||
                smoke_die "missing-config case did not retain the secret control binding"
        else
            grep --fixed-strings --quiet 'env.TRUSTED_SERVER_CONFIG' "$log_path" ||
                smoke_die "missing-secret case did not retain the config control binding"
        fi
        smoke_assert_failure \
            "$expected_status" \
            "$expected_diagnostic" \
            "$log_path"
    fi
    smoke_assert_log_filter "$case_name" "$log_path"
    echo "cloudflare startup case passed: $case_name"
}

run_case missing-config "$BASE_PORT" "" "" 503 \
    'env.TRUSTED_SERVER_CONFIG' \
    'Cloudflare TRUSTED_SERVER_CONFIG is required'
run_case missing-handler "$((BASE_PORT + 1))" "$CONFIG_JSON" handler_password 503 \
    'env.handler_password' \
    "failed to resolve secret reference at \`handlers[0].password\` from secret store \`trusted_server_secrets\`"
run_case missing-proxy "$((BASE_PORT + 2))" "$CONFIG_JSON" publisher_proxy_secret 503 \
    'env.publisher_proxy_secret' \
    "failed to resolve secret reference at \`publisher.proxy_secret\` from secret store \`trusted_server_secrets\`"
run_case missing-ec "$((BASE_PORT + 3))" "$CONFIG_JSON" ec_passphrase 503 \
    'env.ec_passphrase' \
    "failed to resolve secret reference at \`ec.passphrase\` from secret store \`trusted_server_secrets\`"
INVALID_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" invalid)
HOSTILE_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" hostile)
MALFORMED_JSON=$(jq -cn --arg app_config '{' '{app_config: $app_config}')
INVALID_JSON=$(jq -cn --arg app_config "$INVALID_ENVELOPE" '{app_config: $app_config}')
HOSTILE_JSON=$(jq -cn --arg app_config "$HOSTILE_ENVELOPE" '{app_config: $app_config}')
run_case malformed-envelope "$((BASE_PORT + 5))" "$MALFORMED_JSON" "" 503 "" \
    'failed to parse Trusted Server app-config blob envelope'
SMOKE_LOGGING_LEVEL=off run_case malformed-envelope-off "$((BASE_PORT + 7))" "$MALFORMED_JSON" "" 503 "" \
    'failed to parse Trusted Server app-config blob envelope'
run_case invalid-settings "$((BASE_PORT + 6))" "$INVALID_JSON" "" 503 "" \
    'invalid_publisher_domain'
run_case hostile "$POSITIVE_PORT" "$HOSTILE_JSON" "" 200 "" ""
run_case positive "$POSITIVE_PORT" "$CONFIG_JSON" "" 200 "" ""

LEGACY_ENVELOPE=$(smoke_mutate_envelope "$ENVELOPE" legacy-tls)
LEGACY_JSON=$(jq -cn --arg app_config "$LEGACY_ENVELOPE" '{app_config: $app_config}')
run_case logging-info "$POSITIVE_PORT" "$LEGACY_JSON" "" 200 "" ""
SMOKE_LOGGING_LEVEL=off run_case logging-off "$POSITIVE_PORT" "$LEGACY_JSON" "" 200 "" ""

start_provider
# Miniflare passes this certificate to workerd's outbound TLS trust store.
export NODE_EXTRA_CA_CERTS="$WORKSPACE/provider-cert.pem"

# Select the same application KV ID explicitly rather than using the Fastly shorthand.
RECORDS_CONFIG="$WORKSPACE/trusted-server-records.toml"
awk '
    { print }
    $0 == "[ec]" { print "sliding_refresh = true"; print "identity_after_response_budget_ms = 5000" }
    $0 == "[ec.storage]" { print "provider = \"records\"" }
' "$SMOKE_APP_CONFIG" >"$RECORDS_CONFIG"
{
    printf '\n%s\n' '[[ec.partners]]'
    printf '%s\n' 'name = "Cloudflare smoke pull-sync"' 'source_domain = "sync.example.com"' \
        'bidstream_enabled = true' 'tcf_vendor_id = 1234' 'pull_sync_enabled = true' \
        'pull_sync_allowed_domains = ["127.0.0.1"]' 'ts_pull_token = "smoke_pull_token"'
    printf 'pull_sync_url = "%s/lookup"\n' "$PROVIDER_URL"
} >>"$RECORDS_CONFIG"
push_config "$RECORDS_CONFIG"

case_name="records-missing-binding"
start_worker "$case_name" "$POSITIVE_PORT" "$CONFIG_JSON" "" "$CLOUDFLARE_WORK/wrangler.ci.toml" omit
origin_before=$(smoke_origin_count "$WORKSPACE")
assert_identity "$case_name" missing-binding
[ "$(smoke_origin_count "$WORKSPACE")" = "$origin_before" ] ||
    smoke_die "missing record binding forwarded a request to the publisher"
stop_worker "$case_name"
echo "cloudflare identity case passed: $case_name"

for template in wrangler.ci.toml wrangler.toml; do
    case_name="records-${template%.toml}"
    start_worker "$case_name" "$POSITIVE_PORT" "$CONFIG_JSON" "" "$CLOUDFLARE_WORK/$template" keep
    smoke_assert_http_case "$WORKSPACE" "$case_name" "$POSITIVE_PORT" 200 "$ORIGIN_PORT"
    assert_identity "$case_name" records
    stop_worker "$case_name"
    echo "cloudflare identity case passed: $case_name"
done

echo "Cloudflare first-success and identity smoke passed"
