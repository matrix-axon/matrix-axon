#!/usr/bin/env bash
# Tests for retry-unacquired-jobs.sh, against a fake gh.
#
#   scripts/ci/test-retry-unacquired-jobs.sh
set -uo pipefail

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
script="$here/retry-unacquired-jobs.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

mkdir -p "$work/bin" "$work/fx"
cat >"$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
echo "gh $*" >>"$CALLS"
if [ "$1" = api ] && [ "${2:-}" = --method ]; then
  echo "$*" >>"$POSTS"
  if [ -f "$FX/rerun-fail" ]; then
    echo "gh: rerun refused" >&2
    exit 1
  fi
  exit 0
fi
path=$2
case "$path" in
  repos/o/r/actions/runs/42/attempts/*/jobs\?per_page=100)
    cat "$FX/jobs.json"
    ;;
  repos/o/r/check-runs/*/annotations)
    id=${path#repos/o/r/check-runs/}
    id=${id%/annotations}
    if [ -f "$FX/ann-$id.json" ]; then
      cat "$FX/ann-$id.json"
    else
      echo '[]'
    fi
    ;;
  *)
    echo "unexpected gh call: $*" >&2
    exit 99
    ;;
esac
EOF
chmod +x "$work/bin/gh"

run() {
  : >"$work/calls"
  : >"$work/posts"
  env -i PATH="$work/bin:$PATH" HOME="$HOME" FX="$work/fx" CALLS="$work/calls" POSTS="$work/posts" \
    GITHUB_REPOSITORY=o/r RUN_ID=42 RUN_ATTEMPT="${ATTEMPT:-1}" \
    bash "$script" >"$work/log" 2>&1
  rc=$?
}

acq='[{"message":"The job was not acquired by Runner of type hosted even after multiple attempts"}]'

# Acquisition cancel plus a downstream Homebrew failure retries the build job.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"},
  {"id":12,"name":"Publish Homebrew formula","conclusion":"failure"},
  {"id":13,"name":"Build for Linux","conclusion":"success"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
echo '[]' >"$work/fx/ann-12.json"
echo '[]' >"$work/fx/ann-13.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ]; then
  fail "acquisition retry exited $rc: $(tr '\n' ' ' <"$work/log")"
fi
if ! grep -q 'actions/runs/42/rerun-failed-jobs' "$work/posts"; then
  fail "acquisition retry did not re-run the failed jobs: $(tr '\n' ' ' <"$work/posts")"
fi
if grep -q 'actions/jobs/' "$work/posts"; then
  fail "acquisition retry re-ran a single job: $(tr '\n' ' ' <"$work/posts")"
fi

# A compile failure stays failed even if another job lost the runner race.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"},
  {"id":14,"name":"Build for Linux","conclusion":"failure"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
echo '[]' >"$work/fx/ann-14.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ]; then
  fail "compile failure path exited $rc: $(tr '\n' ' ' <"$work/log")"
fi
if [ -s "$work/posts" ]; then
  fail "compile failure was retried: $(tr '\n' ' ' <"$work/posts")"
fi
if ! grep -q 'real failure' "$work/log"; then
  fail "compile failure was not reported: $(tr '\n' ' ' <"$work/log")"
fi

# No acquisition annotation means nothing to do.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[{"id":13,"name":"Build for Linux","conclusion":"success"}]}
EOF
echo '[]' >"$work/fx/ann-13.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ] || [ -s "$work/posts" ]; then
  fail "clean run retried or failed: rc=$rc $(tr '\n' ' ' <"$work/log")"
fi

# The attempt cap stops another automatic retry.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[{"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"}]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
ATTEMPT=3 run
if [ "$rc" -eq 0 ]; then
  fail "attempt cap succeeded"
fi
if [ -s "$work/posts" ]; then
  fail "attempt cap still re-ran a job"
fi
if ! grep -q 'not retrying past 3' "$work/log"; then
  fail "attempt cap message missing: $(tr '\n' ' ' <"$work/log")"
fi

# Two unacquired jobs are one re-run of the failed and cancelled jobs.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":21,"name":"Build for iOS (App Store)","conclusion":"cancelled"},
  {"id":22,"name":"Build for macOS (App Store)","conclusion":"cancelled"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-21.json"
printf '%s\n' "$acq" >"$work/fx/ann-22.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ]; then
  fail "two acquisition cancels exited $rc: $(tr '\n' ' ' <"$work/log")"
fi
if [ "$(grep -c 'actions/runs/42/rerun-failed-jobs' "$work/posts")" -ne 1 ]; then
  fail "two acquisition cancels did not make one failed-job re-run: $(tr '\n' ' ' <"$work/posts")"
fi
if ! grep -q 'Build for iOS' "$work/log" || ! grep -q 'Build for macOS' "$work/log"; then
  fail "two acquisition cancels were not both reported: $(tr '\n' ' ' <"$work/log")"
fi

# A refused re-run fails the script instead of reporting success.
touch "$work/fx/rerun-fail"
ATTEMPT=1 run
rm -f "$work/fx/rerun-fail"
if [ "$rc" -eq 0 ]; then
  fail "a refused re-run succeeded"
fi

# A job cancelled for another reason stays cancelled, even beside an
# acquisition failure. rerun-failed-jobs would otherwise start it again.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"},
  {"id":15,"name":"Build for Linux","conclusion":"cancelled"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
echo '[]' >"$work/fx/ann-15.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ]; then
  fail "manual cancel path exited $rc: $(tr '\n' ' ' <"$work/log")"
fi
if [ -s "$work/posts" ]; then
  fail "a job cancelled by hand was retried: $(tr '\n' ' ' <"$work/posts")"
fi
if ! grep -q 'cancelled without an acquisition annotation' "$work/log"; then
  fail "manual cancel was not reported: $(tr '\n' ' ' <"$work/log")"
fi

# A timeout reported as timed_out is not an acquisition failure.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"},
  {"id":16,"name":"Build for Windows","conclusion":"timed_out"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
echo '[]' >"$work/fx/ann-16.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ] || [ -s "$work/posts" ]; then
  fail "timed-out job was retried: rc=$rc $(tr '\n' ' ' <"$work/log")"
fi

# A cancelled publish job means the run was stopped. Do not start it again.
cat >"$work/fx/jobs.json" <<'EOF'
{"jobs":[
  {"id":11,"name":"Build for MacOS (Intel and Silicon)","conclusion":"cancelled"},
  {"id":12,"name":"Publish Homebrew formula","conclusion":"cancelled"}
]}
EOF
printf '%s\n' "$acq" >"$work/fx/ann-11.json"
echo '[]' >"$work/fx/ann-12.json"
ATTEMPT=1 run
if [ "$rc" -ne 0 ] || [ -s "$work/posts" ]; then
  fail "cancelled publish job was retried: rc=$rc $(tr '\n' ' ' <"$work/log")"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures failure(s)" >&2
  exit 1
fi
echo "retry-unacquired-jobs tests passed"
