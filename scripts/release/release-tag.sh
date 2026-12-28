#!/usr/bin/env bash

# Accept SemVer 2.0.0 release tags without build metadata, which the
# release-attestation subject URI has not been rehearsed with.
is_release_tag() {
  local LC_ALL=C
  local number='(0|[1-9][0-9]*)'
  local identifier="($number|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)"
  local pattern="^v$number\.$number\.$number(-$identifier(\.$identifier)*)?$"
  [[ ${1:-} =~ $pattern ]]
}

if [[ ${BASH_SOURCE[0]} == "$0" ]] && ! is_release_tag "${1:-}"; then
  echo 'Release tags must be vMAJOR.MINOR.PATCH[-PRERELEASE]' >&2
  exit 1
fi
