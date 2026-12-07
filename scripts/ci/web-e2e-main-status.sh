#!/usr/bin/env bash
# Report the web e2e lanes' state on `main`: open one tracking issue when they go
# red, comment while they stay red, and close it when they are green again.
#
# Why this exists: the iPhone-profile lane runs on `main` pushes, where nobody is
# watching a PR. A spec that broke it failed five pushes in a row before anyone
# looked. A red run on `main` needs a place to be seen, and one issue that stays
# open until it clears is that place (the same run, attempted five times, is one
# problem and not five).
#
# Inputs (the workflow passes the `needs.<job>.result` values):
#   WEB_E2E_RESULT, IPHONE_RESULT  success | failure | cancelled | skipped
#   GH_TOKEN                       needs `issues: write`, `actions: read` (the
#                                  run's jobs) and `checks: read` (their annotations)
#   NOTIFY_URL, NOTIFY_TOKEN       optional; the Matrix webhook, see
#                                  send-matrix-notification.sh
#   GITHUB_*                       from the default Actions environment
#
# Decision: any `failure` is red; both lanes `success` is green; anything else
# (a cancelled run superseded by a newer push, a skipped lane) says nothing, since
# it is evidence of neither.
#
# Red is narrowed again before it reaches the issue. A lane goes red for two
# reasons: a test failed every attempt, or a test failed and then passed on its
# retry (flaky-policy-reporter.ts fails the job on that unless it was a WebKit
# infrastructure crash). Only the first is a regression worth an issue; a flake
# is already a failed job and a line in the run summary. So when every failed job
# reports only flaky tests, this does nothing. It reads that from the Playwright
# run-summary annotation each failed job leaves. A job counts as flaky only when
# its summary names flaky tests and nothing worse. Anything else counts as a real
# failure: no annotation (the build broke, the browser would not install), an
# error outside any test (the mock server or global setup), a summary with no
# flaky line at all (the flaky-policy reporter failing the run itself), or any
# trouble reading it. Those are never flakes, and a missed alert is worse than a
# spurious one.
#
# A notification is sent only when the issue is first opened. The issue is the
# running record, and a message per red push is what teaches people to mute the
# room. An issue opened with GITHUB_TOKEN does not trigger notify-opened.yml (the
# platform suppresses events from that token), so the webhook is called directly.

set -euo pipefail

: "${WEB_E2E_RESULT:?WEB_E2E_RESULT is empty}"
: "${IPHONE_RESULT:?IPHONE_RESULT is empty}"
: "${GITHUB_SERVER_URL:?GITHUB_SERVER_URL is empty}"
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is empty}"
: "${GITHUB_RUN_ID:?GITHUB_RUN_ID is empty}"
: "${GITHUB_SHA:?GITHUB_SHA is empty}"

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
title="web-e2e is failing on main"
run_url="$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"
short_sha="${GITHUB_SHA:0:9}"

if [[ $WEB_E2E_RESULT == failure || $IPHONE_RESULT == failure ]]; then
  state=red
elif [[ $WEB_E2E_RESULT == success && $IPHONE_RESULT == success ]]; then
  state=green
else
  echo "web-e2e results ($WEB_E2E_RESULT, $IPHONE_RESULT) are not conclusive; nothing to report"
  exit 0
fi

# True unless every failed job in this run reports only flaky tests.
hard_failure() {
  local jobs ids id annotations summary
  jobs=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID/jobs" --paginate) || return 0
  ids=$(jq -r '.jobs[] | select(.conclusion == "failure") | .id' <<<"$jobs") || return 0
  [[ -n $ids ]] || return 0
  for id in $ids; do
    annotations=$(gh api "repos/$GITHUB_REPOSITORY/check-runs/$id/annotations" --paginate) || return 0
    # Runner annotations ("Process completed with exit code 1.") may have no title.
    summary=$(jq -r '.[] | select((.title // "") | test("Playwright Run Summary")) | .message' <<<"$annotations") || return 0
    [[ -n $summary ]] || return 0
    # A flaky job says "  1 flaky" (Playwright's own summary lines)...
    grep -Eq '^ *[0-9]+ flaky$' <<<"$summary" || return 0
    # ...and none of the lines for a test that never passed, a test that never
    # ran, or an error outside any test.
    if grep -Eq '^ *[0-9]+ (failed|interrupted|did not run)$|^ *[0-9]+ errors? (was|were) not a part of any test' <<<"$summary"; then
      return 0
    fi
  done
  return 1
}

if [[ $state == red ]] && ! hard_failure; then
  echo "every failed job passed its flaky tests on retry; not a regression, nothing to report"
  exit 0
fi

failing=()
[[ $WEB_E2E_RESULT == failure ]] && failing+=("one or more desktop lanes (chromium, firefox, webkit-desktop, chromium-prefixed)")
[[ $IPHONE_RESULT == failure ]] && failing+=("webkit-iphone")
failing_list=$(printf '%s, ' "${failing[@]:-}")
failing_list=${failing_list%, }

# The open issue with exactly this title, if any. `gh issue list --search` is a
# substring match, so the exact comparison is done here.
existing=$(gh issue list --repo "$GITHUB_REPOSITORY" --state open \
  --search "\"$title\" in:title" --json number,title --limit 20 |
  jq -r --arg t "$title" 'map(select(.title == $t)) | first | .number // empty')

if [[ $state == green ]]; then
  if [[ -n $existing ]]; then
    gh issue comment "$existing" --repo "$GITHUB_REPOSITORY" \
      --body "Green again at \`$short_sha\`: $run_url"
    gh issue close "$existing" --repo "$GITHUB_REPOSITORY"
    echo "closed #$existing"
  else
    echo "green, and no open issue"
  fi
  exit 0
fi

body="Failing: **$failing_list**

- Commit: \`$short_sha\`
- Run: $run_url

Each lane retries once. A job that stays red across consecutive \`main\` pushes is a regression, not a flake: look at the run's failing-test annotations and \`playwright-traces-*\` artifacts (kept 7 days), and reproduce with \`pnpm exec playwright test --project=<lane>\` in \`clients/web\` (\`MOBILE_E2E=1\` for \`webkit-iphone\`).

This issue is opened by \`.github/workflows/web-e2e.yml\` and closes itself when the lanes pass on \`main\`."

if [[ -n $existing ]]; then
  gh issue comment "$existing" --repo "$GITHUB_REPOSITORY" \
    --body "Still failing at \`$short_sha\` ($failing_list): $run_url"
  echo "commented on #$existing"
  exit 0
fi

issue_url=$(gh issue create --repo "$GITHUB_REPOSITORY" --title "$title" --body "$body")
echo "opened $issue_url"

if [[ -z ${NOTIFY_URL:-} || -z ${NOTIFY_TOKEN:-} ]]; then
  echo "no webhook configured; not notifying"
  exit 0
fi

# Everything interpolated is GitHub-generated or a fixed string, but a lane name
# list is built here, so it goes through the same inline escape as the smoke
# notices. The URLs go in link targets unescaped.
NOTIFY_MESSAGE="$(jq -rn -L "$here/../lib" \
  --arg lanes "$failing_list" \
  --arg sha "$short_sha" \
  --arg issue "$issue_url" \
  --arg run "$run_url" \
  '
  include "markdown-escape";
  "# web-e2e is failing on main\n"
  + "**Failing:** " + ($lanes | escape_md)
  + "  \n**Commit:** " + ($sha | escape_md)
  + "  \n**Issue:** [" + $issue + "](" + $issue + ")"
  + "  \n**Run:** [" + $run + "](" + $run + ")"
  ')"
export NOTIFY_MESSAGE
# A webhook outage must not fail the report that the issue already made.
"$here/../send-matrix-notification.sh" || echo "::warning::web-e2e main-red notification failed"
