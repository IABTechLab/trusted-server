#!/usr/bin/env bash
set -euo pipefail
umask 077

# These flags need OpenSSL 3. macOS ships LibreSSL as openssl, which rejects
# them, so check first and write nothing on a mismatch.
openssl_version=$(openssl version 2>/dev/null || true)
if [[ ! $openssl_version =~ ^OpenSSL\ ([3-9]|[1-9][0-9]+)\. ]]; then
  printf 'make-dev-mtls-certs.sh needs OpenSSL 3 or newer; found: %s\n' "${openssl_version:-no openssl}" >&2
  printf 'On macOS, put Homebrew openssl@3 first in PATH.\n' >&2
  exit 1
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
output_dir=${1:-"$script_dir/../.dev-mtls"}

mkdir -p -- "$output_dir"
CDPATH= cd -- "$output_dir"
shopt -s nullglob dotglob
files=(*)
if (( ${#files[@]} != 0 )); then
  printf 'Refusing to write to a non-empty directory: %s\n' "$PWD" >&2
  exit 1
fi

printf 'Development only. Do not use these certificates or keys in production.\n'

# Remove partial output when a later step fails, so a rerun is not refused.
complete=false
trap 'if [[ $complete != true ]]; then rm -f -- ca.key ca.pem client.key client.pem ca-bundle.pem; fi' EXIT

openssl genrsa -out ca.key 2048
openssl req -new -x509 -config /dev/null -key ca.key -out ca.pem -days 730 \
  -subj '/CN=PBS example development CA' \
  -addext 'basicConstraints = critical,CA:TRUE' \
  -addext 'keyUsage = critical,keyCertSign,cRLSign'

openssl genrsa -out client.key 2048
openssl req -new -config /dev/null -key client.key \
  -subj '/CN=PBS example development client' |
  openssl x509 -req -CA ca.pem -CAkey ca.key -out client.pem -days 365 \
    -extfile /dev/fd/3 3<<'EXTENSIONS'
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = clientAuth
EXTENSIONS

cp -- ca.pem ca-bundle.pem
complete=true
printf 'Wrote development certificates to %s\n' "$PWD"
