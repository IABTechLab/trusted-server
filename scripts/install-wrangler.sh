#!/usr/bin/env bash
# Install the checkout's pinned Wrangler, independent of the caller's directory.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
wrangler_version=$(awk '$1 == "wrangler" { print $2; exit }' "$REPO_ROOT/.tool-versions")
if [[ -z "$wrangler_version" ]]; then
  echo "error: missing Wrangler pin in $REPO_ROOT/.tool-versions" >&2
  exit 1
fi

exec npm install --global "wrangler@$wrangler_version"
