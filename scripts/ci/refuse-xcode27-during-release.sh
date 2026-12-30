#!/usr/bin/env bash
# Refuse an xcode-27 store build while a release tag is building.
#
#   GITHUB_REPOSITORY=owner/repo scripts/ci/refuse-xcode27-during-release.sh
#
# Shipping Mac jobs stay on xcode-27. A store build dispatched onto that same
# label competes for the scarce pool; macos-26 is the default and does not.
# Needs gh and jq.
set -euo pipefail

repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}

is_release_tag() {
  case "$1" in
    v[0-9]* | beta-* | alpha-*) return 0 ;;
    *) return 1 ;;
  esac
}

busy=""
for workflow in cross-build.yml desktop-build.yml; do
  for status in queued in_progress waiting pending requested; do
    runs=$(gh api "repos/${repo}/actions/workflows/${workflow}/runs?status=${status}&per_page=50")
    while IFS=$'\t' read -r branch url; do
      [ -n "$branch" ] || continue
      if is_release_tag "$branch"; then
        busy="${busy}${workflow} ${branch} ${status} ${url}"$'\n'
      fi
    done <<EOF
$(printf '%s' "$runs" | jq -r '.workflow_runs[] | select((.event // "") != "pull_request") | [.head_branch, .html_url] | @tsv')
EOF
  done
done

if [ -n "$busy" ]; then
  echo "error: refusing xcode-27 while a release tag is building. Dispatch the store build on macos-26, or wait for:" >&2
  printf '%s' "$busy" >&2
  exit 1
fi

echo "no release-tag cross-build or desktop-build is queued or running"
