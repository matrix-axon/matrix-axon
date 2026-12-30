#!/usr/bin/env bash
# Re-run only the jobs that GitHub cancelled because a hosted runner never
# picked them up. A compile or test failure stays failed.
#
#   RUN_ID=... RUN_ATTEMPT=... GITHUB_REPOSITORY=owner/repo \
#     scripts/ci/retry-unacquired-jobs.sh
#
# Needs gh, jq, and a token that can read Actions and re-run jobs.
# Attempt 3 is the last automatic retry: v0.4.2's Intel job acquired a runner
# on that attempt after two acquisition cancels.
#
# Acquisition jobs are often `cancelled`, not `failure`, so this re-runs those
# jobs by id. Re-running a job also re-runs the jobs that need it.
set -euo pipefail

repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}
run_id=${RUN_ID:?RUN_ID is required}
attempt=${RUN_ATTEMPT:?RUN_ATTEMPT is required}
max_attempts=${MAX_ATTEMPTS:-3}
needle='The job was not acquired by Runner of type hosted even after multiple attempts'

if ! [[ "$attempt" =~ ^[0-9]+$ ]]; then
  echo "error: RUN_ATTEMPT must be a number, got '$attempt'" >&2
  exit 1
fi

jobs_json=$(gh api "repos/${repo}/actions/runs/${run_id}/attempts/${attempt}/jobs?per_page=100")

# Jobs that publish a release can fail because a build never produced its zip.
# Those failures are downstream of an acquisition cancel, so they do not block
# a retry. A job that acquired a runner and then failed does.
blocking=0
retry_ids=()
job_rows=$(printf '%s' "$jobs_json" | jq -r '.jobs[] | [.id, .name, .conclusion] | @tsv')
while IFS=$'\t' read -r job_id name conclusion; do
  [ -n "${job_id:-}" ] || continue
  annotations=$(gh api "repos/${repo}/check-runs/${job_id}/annotations")
  if printf '%s' "$annotations" | jq -e --arg needle "$needle" \
    'any(.[]; (.message // "") | contains($needle))' >/dev/null; then
    echo "acquisition failure: $name ($job_id)"
    retry_ids+=("$job_id")
    continue
  fi
  case "$name" in
    "Publish GitHub Release" | "Publish Homebrew formula" | "Open winget-pkgs pull requests" | "Attach desktop artifacts to the release")
      continue
      ;;
  esac
  if [ "$conclusion" = failure ]; then
    echo "real failure, not retrying: $name ($job_id)"
    blocking=1
  fi
done <<EOF
$job_rows
EOF

if [ "$blocking" -ne 0 ]; then
  echo "not retrying run $run_id: a job failed after it acquired a runner"
  exit 0
fi

if [ "${#retry_ids[@]}" -eq 0 ]; then
  echo "no hosted-runner acquisition failure in run $run_id attempt $attempt"
  exit 0
fi

if [ "$attempt" -ge "$max_attempts" ]; then
  echo "error: run $run_id still has an acquisition failure on attempt $attempt; not retrying past $max_attempts" >&2
  exit 1
fi

reran=0
for job_id in "${retry_ids[@]}"; do
  echo "re-running job $job_id and its dependents"
  if gh api --method POST "repos/${repo}/actions/jobs/${job_id}/rerun"; then
    reran=$((reran + 1))
  elif [ "$reran" -gt 0 ]; then
    echo "job $job_id was not re-run separately; a previous re-run is already in flight"
  else
    echo "error: could not re-run job $job_id" >&2
    exit 1
  fi
done
