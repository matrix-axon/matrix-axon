#!/usr/bin/env bash
#
# Tests for the parts of ios-launch-check.sh that can be tried without building the app:
# that evidence-gathering cannot end the script, that it cleans up only the
# simulator it made, and that a downloaded runtime is treated as ready only when
# launchd answers. They run the script's own functions, cut out of it, under its own
# strict mode, with `xcrun` and `log` stubbed so that nothing touches a real simulator.
#
#   scripts/ci/test-ios-launch-check.sh
#   TEST_BASH=/bin/bash scripts/ci/test-ios-launch-check.sh     # macOS's bash 3.2
set -euo pipefail

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
script="$here/ios-launch-check.sh"
test_bash=${TEST_BASH:-bash}
work=$(mktemp -d "${TMPDIR:-/tmp}/test-ios-launch-check.XXXXXX")
failures=0
trap 'chmod -R u+rwx "$work" 2>/dev/null || true; rm -rf "$work"' EXIT

fail() {
  echo "FAIL: $1" >&2
  shift
  for line in "$@"; do echo "      $line" >&2; done
  failures=$((failures + 1))
}
pass() { echo "ok:   $1"; }

# The functions under test, as they are in the script.
functions="$work/functions.sh"
printf 'note() { :; }\n' >"$functions"
for name in with_timeout remove_created_sim keep_simulator_diagnostics \
  retryable_simulator_error retryable_simulator_status simulator_failure_retryable \
  simulator_is_ready wait_until_simulator_ready read_app_pid; do
  sed -n "/^$name() {/,/^}/p" "$script" >>"$functions"
done
grep -q '^keep_simulator_diagnostics() {' "$functions" || { echo "could not cut the functions out of $script" >&2; exit 2; }
grep -q '^wait_until_simulator_ready() {' "$functions" || { echo "could not cut the ready-wait functions out of $script" >&2; exit 2; }
grep -q '^read_app_pid() {' "$functions" || { echo "could not cut read_app_pid out of $script" >&2; exit 2; }

# Stubs: xcrun records what it was asked and, when told to, fails; log always fails.
# Ready-wait tests set STUB_DEVICE_STATE and the spawn controls; the older cases
# leave those unset and still get a generic success line.
stubs="$work/stubs"
mkdir -p "$stubs"
cat >"$stubs/xcrun" <<'STUB'
#!/bin/sh
echo "$*" >>"$STUB_CALLS"
[ -z "${STUB_XCRUN_FAILS:-}" ] || exit 1
if [ "$1" = simctl ] && [ "$2" = list ] && [ "$3" = devices ] && [ -n "${STUB_DEVICE_STATE:-}" ]; then
  echo "    Test Phone (${STUB_UDID:-U}) (${STUB_DEVICE_STATE})"
  exit 0
fi
if [ "$1" = simctl ] && [ "$2" = spawn ]; then
  if [ -n "${STUB_SPAWN_STATUS:-}" ]; then
    echo "Invalid device: ${STUB_UDID:-U}" >&2
    exit "$STUB_SPAWN_STATUS"
  fi
  if [ -n "${STUB_SPAWN_ALWAYS_FAIL:-}" ]; then exit 1; fi
  if [ -n "${STUB_SPAWN_FAILS_UNTIL:-}" ]; then
    n=0
    [ -f "${STUB_SPAWN_COUNT:-}" ] && n=$(cat "$STUB_SPAWN_COUNT")
    n=$((n + 1))
    echo "$n" >"$STUB_SPAWN_COUNT"
    [ "$n" -ge "$STUB_SPAWN_FAILS_UNTIL" ] || exit 1
  fi
  echo "PID Status Label"
  echo "${STUB_APP_PID:-99} 0 UIKitApplication:${STUB_BUNDLE_ID:-org.matrixaxon.axon}[0x0]"
  exit 0
fi
echo "simctl output for: $*"
STUB
printf '#!/bin/sh\nexit 1\n' >"$stubs/log"
chmod +x "$stubs/xcrun" "$stubs/log"

# run_case <name> <env assignments...> -- <shell code>: the functions, then the code, under
# set -euo pipefail; prints "survived" if the shell got to the end of it.
run_case() {
  local out
  out=$(env -i PATH="$stubs:$PATH" HOME="$case_home" STUB_CALLS="$work/calls" "${@:2}" \
    "$test_bash" -c "set -euo pipefail; . '$functions'; $CASE_CODE; echo survived" 2>/dev/null) || true
  printf '%s' "$out"
}

# --- remove_created_sim -------------------------------------------------------------
: >"$work/calls"
case_home="$work/home"; mkdir -p "$case_home"
CASE_CODE='created_sim=""; remove_created_sim'
out=$(run_case x)
if [ "$out" = survived ] && [ ! -s "$work/calls" ]; then
  pass "remove_created_sim does nothing when no simulator was made"
else
  fail "remove_created_sim touched a simulator when none was made" "calls: $(cat "$work/calls")"
fi

: >"$work/calls"
CASE_CODE='created_sim="MADE-BY-US"; remove_created_sim'
out=$(run_case x)
expected=$(printf 'simctl shutdown MADE-BY-US\nsimctl delete MADE-BY-US')
if [ "$out" = survived ] && [ "$(cat "$work/calls")" = "$expected" ]; then
  pass "remove_created_sim shuts down and deletes exactly the simulator it made"
else
  fail "remove_created_sim did the wrong thing" "calls: $(cat "$work/calls")"
fi

# --- keep_simulator_diagnostics -----------------------------------------------------
# The variables the function reads, as the script has them by then.
setup='facts="some facts"; udid="U"; bootstatus_log="'$work'/no-such-bootstatus.log"; started_marker="'$work'/marker"; touch "$started_marker"'

# 1. No DiagnosticReports folder at all (the review's case: find fails under pipefail).
: >"$work/calls"; case_home="$work/empty-home"; mkdir -p "$case_home"
CASE_CODE="$setup; diagnostics='$work/out1'; keep_simulator_diagnostics"
out=$(run_case x)
if [ "$out" = survived ] && [ -f "$work/out1/app-facts.txt" ]; then
  pass "a missing DiagnosticReports folder does not end the script, and the facts are still kept"
else
  fail "a missing DiagnosticReports folder ended the script or lost the facts" "output: [$out]"
fi

# 2. A destination that cannot be written.
: >"$work/calls"; mkdir -p "$work/locked"; chmod 555 "$work/locked"
CASE_CODE="$setup; diagnostics='$work/locked/inside'; keep_simulator_diagnostics"
out=$(run_case x)
chmod 755 "$work/locked"
if [ "$out" = survived ]; then
  pass "an unwritable destination does not end the script"
else
  fail "an unwritable destination ended the script" "output: [$out]"
fi

# 3. Every command failing at once.
: >"$work/calls"
CASE_CODE="$setup; diagnostics='$work/out3'; keep_simulator_diagnostics"
out=$(run_case x STUB_XCRUN_FAILS=1)
if [ "$out" = survived ]; then
  pass "failing simctl and log calls do not end the script"
else
  fail "failing simctl or log calls ended the script" "output: [$out]"
fi

# 4. Nothing to do without a destination.
CASE_CODE="$setup; diagnostics=''; keep_simulator_diagnostics"
out=$(run_case x)
if [ "$out" = survived ] && [ ! -e "$work/out4" ]; then
  pass "with no destination it does nothing"
else
  fail "with no destination it did something" "output: [$out]"
fi

# 5. The working case still keeps what it should.
: >"$work/calls"
CASE_CODE="$setup; diagnostics='$work/out5'; keep_simulator_diagnostics"
out=$(run_case x)
if [ "$out" = survived ] && [ -s "$work/out5/app-facts.txt" ] && [ -s "$work/out5/simulators.txt" ]; then
  pass "the device and runtime lists and the facts are kept"
else
  fail "the working case kept too little" "output: [$out]" "files: $(ls "$work/out5" 2>&1 | tr '\n' ' ')"
fi

# --- downloaded-runtime readiness ---------------------------------------------------
case_home="$work/home"; mkdir -p "$case_home"
ready_setup='udid="U"; ready_seconds=5; ready_poll_seconds=1; ready_probe_seconds=1'

CASE_CODE='retryable_simulator_error "Error returned in reply from CoreSimulatorService: Connection interrupted"'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "Connection interrupted is a retryable simulator error"
else
  fail "Connection interrupted was not treated as retryable" "output: [$out]"
fi

CASE_CODE='retryable_simulator_error "Invalid device state
The operation could not be completed. (Mach error -308 - (ipc/mig) server died)"'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "Invalid device state and a dead simulator server are retryable"
else
  fail "Invalid device state was not treated as retryable" "output: [$out]"
fi

CASE_CODE='if retryable_simulator_error "the app is missing from the bundle"; then exit 1; fi'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "an ordinary install failure is not retryable"
else
  fail "an ordinary install failure was treated as retryable" "output: [$out]"
fi

CASE_CODE='retryable_simulator_error "Invalid device: U"'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "Invalid device is a retryable simulator error"
else
  fail "Invalid device was not treated as retryable" "output: [$out]"
fi

CASE_CODE='retryable_simulator_status 148'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "simctl status 148 is retryable"
else
  fail "simctl status 148 was not treated as retryable" "output: [$out]"
fi

CASE_CODE='if retryable_simulator_status 1; then exit 1; fi'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "an ordinary simctl status is not retryable"
else
  fail "an ordinary simctl status was treated as retryable" "output: [$out]"
fi

CASE_CODE='simulator_failure_retryable 148 ""'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "status 148 is retryable even when simctl printed nothing"
else
  fail "status 148 with empty output was not treated as retryable" "output: [$out]"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; simulator_is_ready"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted)
if [ "$out" = survived ]; then
  pass "a Booted simulator whose launchd answers is ready"
else
  fail "a Booted simulator whose launchd answers was not ready" "output: [$out]" "calls: $(cat "$work/calls")"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; if simulator_is_ready; then exit 1; fi"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown)
if [ "$out" = survived ]; then
  pass "a Shutdown simulator is not ready"
else
  fail "a Shutdown simulator was treated as ready" "output: [$out]"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; if simulator_is_ready; then exit 1; fi"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_SPAWN_ALWAYS_FAIL=1)
if [ "$out" = survived ]; then
  pass "a Booted simulator whose launchd does not answer is not ready"
else
  fail "a simulator whose launchd failed was treated as ready" "output: [$out]"
fi

: >"$work/calls"
rm -f "$work/spawn-count"
CASE_CODE="$ready_setup; wait_until_simulator_ready"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_SPAWN_FAILS_UNTIL=3 STUB_SPAWN_COUNT="$work/spawn-count")
if [ "$out" = survived ] && [ "$(cat "$work/spawn-count")" -ge 3 ]; then
  pass "the ready wait keeps probing until launchd answers"
else
  fail "the ready wait did not keep probing until launchd answered" "output: [$out]" "count: $(cat "$work/spawn-count" 2>/dev/null || echo none)"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; ready_seconds=1; if wait_until_simulator_ready; then exit 1; fi"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_SPAWN_ALWAYS_FAIL=1)
if [ "$out" = survived ]; then
  pass "the ready wait gives up when launchd never answers"
else
  fail "the ready wait did not give up" "output: [$out]"
fi

# --- post-launch pid probe ----------------------------------------------------------
pid_setup='udid="U"; bundle_id="org.matrixaxon.axon"; ready_probe_seconds=1'

CASE_CODE="$pid_setup; read_app_pid; [ \"\$pid\" = 43897 ]"
out=$(run_case x STUB_UDID=U STUB_APP_PID=43897 STUB_BUNDLE_ID=org.matrixaxon.axon)
if [ "$out" = survived ]; then
  pass "the pid probe reads the running app from launchctl"
else
  fail "the pid probe did not read the running app" "output: [$out]"
fi

CASE_CODE="$pid_setup; if read_app_pid; then exit 1; fi; [ \"\$app_pid_status\" -eq 148 ]"
out=$(run_case x STUB_UDID=U STUB_SPAWN_STATUS=148)
if [ "$out" = survived ]; then
  pass "the pid probe reports simctl 148 instead of ending the script"
else
  fail "the pid probe did not survive simctl 148" "output: [$out]"
fi

# --- what the script does not do ----------------------------------------------------
if grep -q 'simctl uninstall' "$script"; then
  fail "the script uninstalls the app from a simulator, which removes its data from a simulator somebody may be using"
else
  pass "the script never uninstalls anything"
fi
if grep -q 'sharing-simulator-device.mjs" pick "\$target_ios" --new' "$script"; then
  pass "the script asks for a new simulator, never an installed one"
else
  fail "the script does not ask the picker for a new simulator (--new)"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures failed" >&2
  exit 1
fi
echo "all passed"
