#!/usr/bin/env bash
# Tests for web-e2e-main-status.sh, against a fake `gh` and a fake `curl`.
#
#   scripts/ci/test-web-e2e-main-status.sh
#
# Needs bash 4+ and jq.
set -uo pipefail

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
script="$here/web-e2e-main-status.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

# The fake gh logs every call and answers `issue list` from $LIST (default: no
# open issues) and `issue create` with a fixed URL.
mkdir -p "$work/bin"
cat >"$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
echo "gh $*" >>"$CALLS"
case "$1 $2" in
  "issue list") printf '%s\n' "${LIST:-[]}" ;;
  "issue create") echo "https://github.com/o/r/issues/77" ;;
  "issue comment" | "issue close") ;;
  "api repos/o/r/actions/runs/42/jobs")
    [[ -f $FX/jobs-fail ]] && { echo "gh: HTTP 500" >&2; exit 1; }
    cat "$FX/jobs.json" ;;
  "api repos/o/r/check-runs/"*)
    id=${2#repos/o/r/check-runs/}; id=${id%/annotations}
    if [[ -f $FX/ann-$id.json ]]; then cat "$FX/ann-$id.json"; else echo '[]'; fi ;;
  *) echo "unexpected gh call: $*" >&2; exit 99 ;;
esac
EOF
cat >"$work/bin/curl" <<'EOF'
#!/usr/bin/env bash
echo "curl $*" >>"$CALLS"
printf 200
EOF
chmod +x "$work/bin/gh" "$work/bin/curl"

# What the run's jobs reported. Each failed job gets an annotation fixture whose
# summary is the text Playwright's github reporter writes for it.
fx="$work/fx"
jobs() { # job-id:conclusion ...
  rm -rf "$fx"
  mkdir -p "$fx"
  local entry items=()
  for entry in "$@"; do
    items+=("{\"id\":${entry%%:*},\"conclusion\":\"${entry##*:}\"}")
  done
  printf '{"jobs":[%s]}\n' "$(IFS=,; echo "${items[*]}")" >"$fx/jobs.json"
}
summary() { # job-id text
  jq -n --arg m "$2" '[{"title":"Playwright Run Summary","message":$m}]' >"$fx/ann-$1.json"
}
FAILED='  1 failed\n    [webkit-iphone] › e2e/x.spec.ts:1:1 › a test\n  21 skipped\n  328 passed (9.8m)'
FLAKY='  1 flaky\n    [webkit-desktop] › e2e/y.spec.ts:1:1 › a test\n  27 skipped\n  321 passed (8.4m)'
reset_jobs() { jobs 1:failure; summary 1 "$(printf '%b' "$FAILED")"; }

# Runs the script with a clean environment plus the given VAR=value pairs. The
# calls are left in $work/calls, the output in $work/log, the status in $rc.
run() {
  : >"$work/calls"
  env -i PATH="$work/bin:$PATH" HOME="$HOME" CALLS="$work/calls" FX="$fx" \
    GITHUB_SERVER_URL=https://github.com GITHUB_REPOSITORY=o/r \
    GITHUB_RUN_ID=42 GITHUB_SHA=0123456789abcdef GH_TOKEN=x "$@" \
    bash "$script" >"$work/log" 2>&1
  rc=$?
}

# A whole-word prefix: "gh issue comment 5" must not count "gh issue comment 56".
calls() { grep -cE "^$1( |$)" "$work/calls" || true; }

expect_calls() { # name pattern count
  local got
  got=$(calls "$2")
  [[ $got == "$3" ]] || fail "$1: '$2' called $got times, expected $3 ($(tr '\n' ';' <"$work/calls"))"
}

expect_ok() { # name
  [[ $rc -eq 0 ]] || fail "$1: exit $rc ($(tr '\n' ' ' <"$work/log"))"
}

OPEN='[{"number":5,"title":"web-e2e is failing on main"},{"number":6,"title":"web-e2e is failing on main, again"}]'
NEAR='[{"number":6,"title":"web-e2e is failing on main, again"}]'
HOOK=(NOTIFY_URL=https://hook.invalid/send NOTIFY_TOKEN=user:pass)

reset_jobs

# Red with no open issue: opens one, and notifies once.
run WEB_E2E_RESULT=success IPHONE_RESULT=failure "${HOOK[@]}"
expect_ok "red, none open"
expect_calls "red, none open" "gh issue create" 1
expect_calls "red, none open" "gh issue comment" 0
expect_calls "red, none open" "curl" 1
grep -q 'webkit-iphone' "$work/calls" || fail "red, none open: the failing lane is not named"

# Red with an issue already open: comments, does not open another, no notice.
run WEB_E2E_RESULT=failure IPHONE_RESULT=success LIST="$OPEN" "${HOOK[@]}"
expect_ok "red, one open"
expect_calls "red, one open" "gh issue create" 0
expect_calls "red, one open" "gh issue comment 5" 1
expect_calls "red, one open" "curl" 0

# The issue number is matched whole: a comment on #56 is not one on #5.
run WEB_E2E_RESULT=failure IPHONE_RESULT=success LIST='[{"number":56,"title":"web-e2e is failing on main"}]'
expect_ok "red, #56 open"
expect_calls "red, #56 open" "gh issue comment 56" 1
expect_calls "red, #56 open" "gh issue comment 5" 0

# A near-match title is a different issue: it does not count as open.
run WEB_E2E_RESULT=failure IPHONE_RESULT=failure LIST="$NEAR"
expect_ok "red, near-match"
expect_calls "red, near-match" "gh issue create" 1
expect_calls "red, near-match" "gh issue comment" 0

# No webhook configured: still opens the issue, quietly.
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "red, no webhook"
expect_calls "red, no webhook" "gh issue create" 1
expect_calls "red, no webhook" "curl" 0

# A webhook that fails does not fail the run: the issue is already open.
mv "$work/bin/curl" "$work/bin/curl.ok"
cat >"$work/bin/curl" <<'EOF'
#!/usr/bin/env bash
echo "curl $*" >>"$CALLS"
printf 500
exit 22
EOF
chmod +x "$work/bin/curl"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success "${HOOK[@]}"
expect_ok "red, webhook down"
grep -q '^::warning' "$work/log" || fail "red, webhook down: no warning"
mv "$work/bin/curl.ok" "$work/bin/curl"

# Green with an open issue: says so, and closes it.
run WEB_E2E_RESULT=success IPHONE_RESULT=success LIST="$OPEN"
expect_ok "green, one open"
expect_calls "green, one open" "gh issue comment 5" 1
expect_calls "green, one open" "gh issue close 5" 1

# Green with nothing open: nothing to do.
run WEB_E2E_RESULT=success IPHONE_RESULT=success
expect_ok "green, none open"
expect_calls "green, none open" "gh issue close" 0
expect_calls "green, none open" "gh issue create" 0

# Inconclusive results (cancelled by a newer push, a skipped lane) change nothing,
# even with an issue open and even when the other lane is green.
for pair in "cancelled success" "success cancelled" "skipped success" "cancelled cancelled"; do
  read -r desktop iphone <<<"$pair"
  run WEB_E2E_RESULT="$desktop" IPHONE_RESULT="$iphone" LIST="$OPEN" "${HOOK[@]}"
  expect_ok "inconclusive ($pair)"
  expect_calls "inconclusive ($pair)" "gh issue" 0
  expect_calls "inconclusive ($pair)" "curl" 0
done

# A failure outranks a cancellation in the other lane.
run WEB_E2E_RESULT=cancelled IPHONE_RESULT=failure LIST="$OPEN"
expect_ok "failure beside cancelled"
expect_calls "failure beside cancelled" "gh issue comment 5" 1

# --- Flaky or not: what the failed jobs' summaries say --------------------------

# Only flaky tests (each passed on retry): a flake, not a regression. Nothing is
# opened, and an issue that is already open is left as it is.
jobs 1:failure
summary 1 "$(printf '%b' "$FLAKY")"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success "${HOOK[@]}"
expect_ok "flaky only"
expect_calls "flaky only" "gh issue" 0
expect_calls "flaky only" "curl" 0
run WEB_E2E_RESULT=failure IPHONE_RESULT=success LIST="$OPEN" "${HOOK[@]}"
expect_ok "flaky only, issue open"
expect_calls "flaky only, issue open" "gh issue" 0

# A flake beside a real failure in another job is still a failure.
jobs 1:failure 2:failure
summary 1 "$(printf '%b' "$FLAKY")"
summary 2 "$(printf '%b' "$FAILED")"
run WEB_E2E_RESULT=failure IPHONE_RESULT=failure
expect_ok "flaky job beside failed job"
expect_calls "flaky job beside failed job" "gh issue create" 1

# One job with both a failed and a flaky test is a failure.
jobs 1:failure
summary 1 "$(printf '  1 failed\n    [a] › b\n  1 flaky\n    [a] › c\n  300 passed (9m)')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "failed and flaky in one job"
expect_calls "failed and flaky in one job" "gh issue create" 1

# An interrupted run never finished its tests: a failure.
jobs 1:failure
summary 1 "$(printf '  1 interrupted\n    [a] › b\n  300 passed (9m)')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "interrupted"
expect_calls "interrupted" "gh issue create" 1

# No summary at all (the build broke, the browser would not install): never a flake.
jobs 1:failure
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "no summary"
expect_calls "no summary" "gh issue create" 1

# An error outside any test (the mock server would not start, global setup threw)
# is a failure, even when a test was also flaky.
jobs 1:failure
summary 1 "$(printf '  1 error was not a part of any test, see above for details\n  1 flaky\n    [a] › c\n  300 passed (9m)')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "error outside a test"
expect_calls "error outside a test" "gh issue create" 1
summary 1 "$(printf '  2 errors were not a part of any test, see above for details\n  1 flaky\n    [a] › c\n  12 did not run')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "errors outside a test"
expect_calls "errors outside a test" "gh issue create" 1

# Tests that did not run are a failure.
summary 1 "$(printf '  1 flaky\n    [a] › c\n  12 did not run\n  300 passed (9m)')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "did not run"
expect_calls "did not run" "gh issue create" 1

# A red job whose summary names no flaky test failed for some other reason (the
# flaky-policy reporter failing the run itself): a failure.
summary 1 "$(printf '  21 skipped\n  328 passed (9.8m)')"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "passed only"
expect_calls "passed only" "gh issue create" 1

# An untitled annotation beside the summary (a runner message) is skipped over,
# so a flake is still a flake.
jq -n --arg m "$(printf '%b' "$FLAKY")" \
  '[{"title":null,"message":"Process completed with exit code 1."},
    {"title":"Playwright Run Summary","message":$m}]' >"$fx/ann-1.json"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "untitled annotation"
expect_calls "untitled annotation" "gh issue" 0

# Jobs that passed or were skipped are not read, whatever they say.
jobs 1:success 2:failure 3:skipped
summary 1 "$(printf '%b' "$FAILED")"
summary 2 "$(printf '%b' "$FLAKY")"
summary 3 "$(printf '%b' "$FAILED")"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "only the failed job counts"
expect_calls "only the failed job counts" "gh issue" 0

# Can't read the run's jobs, or it lists no failed job: fail toward reporting.
reset_jobs
touch "$fx/jobs-fail"
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "jobs unreadable"
expect_calls "jobs unreadable" "gh issue create" 1
jobs 1:success
run WEB_E2E_RESULT=failure IPHONE_RESULT=success
expect_ok "no failed job listed"
expect_calls "no failed job listed" "gh issue create" 1

# Green never looks at the jobs, and still closes an open issue.
jobs 1:success
run WEB_E2E_RESULT=success IPHONE_RESULT=success LIST="$OPEN"
expect_ok "green after flaky"
expect_calls "green after flaky" "gh issue close 5" 1

if [[ $failures -ne 0 ]]; then
  echo "test-web-e2e-main-status: $failures failure(s)" >&2
  exit 1
fi
echo "test-web-e2e-main-status: all passed"
