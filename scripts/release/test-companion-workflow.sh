#!/usr/bin/env bash
set -euo pipefail

workflow=${1:-.github/workflows/release-build.yml}
comparison=$(awk '
  /^      - / { active = 0 }
  /^        id: comparison$/ { active = 1 }
  active
' "$workflow")
upload=$(awk '
  /^      - / { active = ($0 == "      - name: Upload the real Fastly rebuild check") }
  active
' "$workflow")

# Keep the failed comparison and missing companion terminal before signing.
if ! awk '
  /^          if ! env -i / { guard = 1 }
  guard && /ordinary-compare .*--input / { command_found = 1 }
  command_found && /; then$/ { failure = 1 }
  failure && /^            exit 1$/ { exits = 1 }
  /^          fi$/ { verified = exits; guard = command_found = failure = exits = 0 }
  END { exit !verified }
' <<< "$comparison"; then
  echo "The Fastly comparison step must exit when ordinary-compare fails" >&2
  exit 1
fi

# GitHub also requires success() when the step condition has no status function.
if ! grep -Fxq "        if: steps.comparison.outcome == 'success'" <<< "$upload" ||
  ! grep -Fxq '          name: fastly-rebuild-check' <<< "$upload" ||
  ! grep -Fxq '          if-no-files-found: error' <<< "$upload"; then
  echo "The Fastly companion upload must require comparison success and an existing file" >&2
  exit 1
fi
