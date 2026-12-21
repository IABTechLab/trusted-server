#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/.." && pwd)
root=$repo_root
yq_bin=${YQ_BIN:-yq}

usage() {
  printf 'usage: check-ci-concurrency.sh [--root ROOT] [--yq PATH]\n' >&2
}

while (($#)); do
  case "$1" in
    --root)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      root=$2
      shift 2
      ;;
    --yq)
      [[ $# -ge 2 ]] || { usage; exit 2; }
      yq_bin=$2
      shift 2
      ;;
    *)
      usage
      exit 2
      ;;
  esac
done

workflow_dir=$root/.github/workflows
if [[ ! -d "$workflow_dir" ]]; then
  printf 'error: expected a workflow directory under %s\n' "$root" >&2
  exit 1
fi
if ! command -v "$yq_bin" >/dev/null 2>&1; then
  printf 'error: yq v4 is required to check workflow policies\n' >&2
  exit 1
fi

# Only a run's first attempt joins the PR's group and cancels. A re-run of an
# older push gets its own group, so it cannot cancel the current head's checks.
first_attempt="github.event_name == 'pull_request' && github.run_attempt == 1"
expected_group="\${{ github.workflow }}-\${{ ${first_attempt} && format('pr-{0}', github.event.pull_request.number) || format('run-{0}', github.run_id) }}"
expected_cancel="\${{ ${first_attempt} }}"

status=0

report_error() {
  printf '::error file=%s::%s\n' "$1" "$2"
  status=1
}

has_pull_request_trigger() {
  "$yq_bin" -r '
    .on
    | ((tag == "!!map" and has("pull_request"))
       or (tag == "!!str" and . == "pull_request")
       or (tag == "!!seq" and ([.[] | select(. == "pull_request")] | length > 0)))
  ' "$1"
}

check_workflow() {
  local file=$1
  local group
  local cancel
  local job
  local timeout
  local is_pr
  local jobs

  if ! is_pr=$(has_pull_request_trigger "$file"); then
    report_error "$file" "yq could not read this workflow."
    return 0
  fi
  [[ "$is_pr" == true ]] || return 0

  group=$("$yq_bin" -r '.concurrency.group // ""' "$file")
  cancel=$("$yq_bin" -r '.concurrency."cancel-in-progress" // ""' "$file")
  if [[ "$group" != "$expected_group" || "$cancel" != "$expected_cancel" ]]; then
    report_error "$file" "PR workflow concurrency must be the first-attempt per-PR cancellation block from test.yml."
  fi

  if ! jobs=$("$yq_bin" -r '.jobs | to_entries[] | select(.value.uses == null) | .key' "$file"); then
    report_error "$file" "yq could not list the jobs in this workflow."
    return 0
  fi
  while IFS= read -r job; do
    [[ -n "$job" ]] || continue
    timeout=$(YQ_JOB=$job "$yq_bin" -r '.jobs[strenv(YQ_JOB)]."timeout-minutes" // 0' "$file")
    if [[ ! "$timeout" =~ ^[1-9][0-9]*$ && "$timeout" != "\${{ "*" }}" ]]; then
      report_error "$file" "Job '$job' must set a positive timeout-minutes value."
    fi
  done <<< "$jobs"
}

while IFS= read -r -d '' workflow_file; do
  check_workflow "$workflow_file"
done < <(find "$workflow_dir" -type f \( -name '*.yml' -o -name '*.yaml' \) -print0)

exit "$status"
