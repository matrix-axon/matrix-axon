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
  runtime_gone_error \
  simulator_is_ready downloaded_runtime_installed simulator_device_usable \
  log_simulator_probe wait_until_simulator_ready wait_for_downloaded_runtime \
  ensure_downloaded_runtime_ready restore_downloaded_runtime \
  recover_downloaded_simulator read_app_pid settle_and_read_pid; do
  sed -n "/^$name() {/,/^}/p" "$script" >>"$functions"
done
grep -q '^keep_simulator_diagnostics() {' "$functions" || { echo "could not cut the functions out of $script" >&2; exit 2; }
grep -q '^wait_until_simulator_ready() {' "$functions" || { echo "could not cut the ready-wait functions out of $script" >&2; exit 2; }
grep -q '^ensure_downloaded_runtime_ready() {' "$functions" || { echo "could not cut the ready-recovery functions out of $script" >&2; exit 2; }
grep -q '^read_app_pid() {' "$functions" || { echo "could not cut read_app_pid out of $script" >&2; exit 2; }
grep -q '^recover_downloaded_simulator() {' "$functions" || { echo "could not cut recover_downloaded_simulator out of $script" >&2; exit 2; }
grep -q '^runtime_gone_error() {' "$functions" || { echo "could not cut runtime_gone_error out of $script" >&2; exit 2; }
grep -q '^settle_and_read_pid() {' "$functions" || { echo "could not cut settle_and_read_pid out of $script" >&2; exit 2; }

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
  if [ -n "${STUB_DEVICE_UNAVAILABLE:-}" ]; then
    echo "    Test Phone (${STUB_UDID:-U}) (${STUB_DEVICE_STATE}) (unavailable, runtime profile not found)"
  else
    echo "    Test Phone (${STUB_UDID:-U}) (${STUB_DEVICE_STATE})"
  fi
  exit 0
fi
if [ "$1" = simctl ] && [ "$2" = list ] && [ "$3" = runtimes ]; then
  echo "== Runtimes =="
  if [ -n "${STUB_RUNTIME_INSTALLED:-}" ]; then
    echo "iOS 26.0 (26.0 - 23A343) - com.apple.CoreSimulator.SimRuntime.iOS-26-0"
  fi
  echo "iOS 27.2 (27.2 - 24B8117) - com.apple.CoreSimulator.SimRuntime.iOS-27-2"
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
  if [ -n "${STUB_SPAWN_SLEEP:-}" ]; then
    sleep "$STUB_SPAWN_SLEEP"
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
ready_setup='udid="U"; target_ios="26.0"; ready_seconds=5; ready_poll_seconds=1; ready_probe_seconds=1'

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

: >"$work/calls"
CASE_CODE="$ready_setup; downloaded_runtime_installed"
out=$(run_case x STUB_RUNTIME_INSTALLED=1)
if [ "$out" = survived ]; then
  pass "iOS 26.0 is treated as installed when simctl lists it"
else
  fail "a listed iOS 26.0 runtime was treated as missing" "output: [$out]"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; if downloaded_runtime_installed; then exit 1; fi"
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "iOS 26.0 is treated as missing when simctl does not list it"
else
  fail "a missing iOS 26.0 runtime was treated as installed" "output: [$out]"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; simulator_device_usable"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown)
if [ "$out" = survived ]; then
  pass "a listed Shutdown simulator is still usable"
else
  fail "a listed Shutdown simulator was treated as gone" "output: [$out]"
fi

: >"$work/calls"
CASE_CODE="$ready_setup; if simulator_device_usable; then exit 1; fi"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown STUB_DEVICE_UNAVAILABLE=1)
if [ "$out" = survived ]; then
  pass "an Unavailable simulator is not usable"
else
  fail "an Unavailable simulator was treated as usable" "output: [$out]"
fi

# Failed probes write the device state to stderr, which run_case discards.
: >"$work/calls"
probe_log="$work/probe.log"
CASE_CODE="$ready_setup; ready_seconds=1; wait_until_simulator_ready || true"
env -i PATH="$stubs:$PATH" HOME="$case_home" STUB_CALLS="$work/calls" \
  STUB_UDID=U STUB_DEVICE_STATE=Shutdown STUB_DEVICE_UNAVAILABLE=1 \
  "$test_bash" -c "set -euo pipefail; . '$functions'; $CASE_CODE" >/dev/null 2>"$probe_log" || true
if grep -q 'unavailable, runtime profile not found' "$probe_log" && grep -q 'iOS 26.0 runtime missing' "$probe_log"; then
  pass "a failed ready probe logs the device state and whether the runtime is installed"
else
  fail "a failed ready probe did not log the device state" "log: $(cat "$probe_log")"
fi

# Recovery after the post-reboot wait: restore when the runtime is gone, otherwise
# reboot once more. The waits, reboot and restore are stubbed so this stays local.
ensure_setup="LAUNCH_CHECK_IOS=26.0; target_ios=26.0; sim_name=\"iPhone 17 Pro\"; ready_seconds=1; udid=\"U\"
keep_simulator_diagnostics() { :; }
die() { echo \"died: \$1\" >&2; exit \"\${2:-2}\"; }
reboot_simulator() { echo reboot >>\"$work/ensure-log\"; }
restore_downloaded_runtime() { echo restore >>\"$work/ensure-log\"; }
wait_until_simulator_ready() {
  n=0
  if [ -f \"$work/wait-count\" ]; then n=\$(cat \"$work/wait-count\"); fi
  n=\$((n + 1))
  echo \"\$n\" >\"$work/wait-count\"
  echo \"wait \$n\" >>\"$work/ensure-log\"
  [ \"\$n\" -ge \"\${STUB_WAIT_OK_ON:-99}\" ]
}"

: >"$work/ensure-log"; rm -f "$work/wait-count"
CASE_CODE="$ensure_setup; STUB_WAIT_OK_ON=1; ensure_downloaded_runtime_ready"
out=$(run_case x)
if [ "$out" = survived ] && [ "$(cat "$work/ensure-log")" = "wait 1" ]; then
  pass "the ready recovery does nothing more when the first wait succeeds"
else
  fail "the ready recovery rebooted after a successful first wait" "output: [$out]" "log: $(cat "$work/ensure-log")"
fi

: >"$work/ensure-log"; rm -f "$work/wait-count"
CASE_CODE="$ensure_setup; STUB_WAIT_OK_ON=2; ensure_downloaded_runtime_ready"
out=$(run_case x)
expected=$(printf 'wait 1\nreboot\nwait 2')
if [ "$out" = survived ] && [ "$(cat "$work/ensure-log")" = "$expected" ]; then
  pass "the ready recovery reboots once when the first wait fails"
else
  fail "the ready recovery did not reboot after the first failed wait" "output: [$out]" "log: $(cat "$work/ensure-log")"
fi

: >"$work/ensure-log"; rm -f "$work/wait-count"
CASE_CODE="$ensure_setup; STUB_WAIT_OK_ON=3; ensure_downloaded_runtime_ready"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown STUB_DEVICE_UNAVAILABLE=1)
expected=$(printf 'wait 1\nreboot\nwait 2\nrestore\nwait 3')
if [ "$out" = survived ] && [ "$(cat "$work/ensure-log")" = "$expected" ]; then
  pass "the ready recovery restores the runtime when the device is Unavailable"
else
  fail "the ready recovery did not restore an Unavailable simulator" "output: [$out]" "log: $(cat "$work/ensure-log")"
fi

: >"$work/ensure-log"; rm -f "$work/wait-count"
CASE_CODE="$ensure_setup; STUB_WAIT_OK_ON=3; ensure_downloaded_runtime_ready"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_RUNTIME_INSTALLED=1)
expected=$(printf 'wait 1\nreboot\nwait 2\nreboot\nwait 3')
if [ "$out" = survived ] && [ "$(cat "$work/ensure-log")" = "$expected" ]; then
  pass "the ready recovery reboots once more when the runtime is still installed"
else
  fail "the ready recovery did not reboot a still-installed runtime" "output: [$out]" "log: $(cat "$work/ensure-log")"
fi

: >"$work/ensure-log"; rm -f "$work/wait-count"
CASE_CODE="$ensure_setup; STUB_WAIT_OK_ON=4; ensure_downloaded_runtime_ready"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown)
expected=$(printf 'wait 1\nreboot\nwait 2\nrestore\nwait 3\nreboot\nwait 4')
if [ "$out" = survived ] && [ "$(cat "$work/ensure-log")" = "$expected" ]; then
  pass "after restoring, the new simulator still gets one reboot if launchd is silent"
else
  fail "a restored simulator was not given the first-boot reboot" "output: [$out]" "log: $(cat "$work/ensure-log")"
fi

# After install, launch, or the pid probe fails: restore when the runtime or
# device is gone, otherwise reboot, then wait until the simulator is ready.
recover_setup="LAUNCH_CHECK_IOS=26.0; target_ios=26.0; udid=\"U\"
log_simulator_probe() { :; }
reboot_simulator() { echo reboot >>\"$work/recover-log\"; }
restore_downloaded_runtime() { echo restore >>\"$work/recover-log\"; }
ensure_downloaded_runtime_ready() { echo ready >>\"$work/recover-log\"; }"

: >"$work/recover-log"
CASE_CODE="$recover_setup; recover_downloaded_simulator"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_RUNTIME_INSTALLED=1)
expected=$(printf 'reboot\nready')
if [ "$out" = survived ] && [ "$(cat "$work/recover-log")" = "$expected" ]; then
  pass "recovery reboots when the downloaded runtime and device are still usable"
else
  fail "recovery did not reboot a still-usable downloaded simulator" "output: [$out]" "log: $(cat "$work/recover-log")"
fi

: >"$work/recover-log"
CASE_CODE="$recover_setup; recover_downloaded_simulator"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted)
expected=$(printf 'restore\nready')
if [ "$out" = survived ] && [ "$(cat "$work/recover-log")" = "$expected" ]; then
  pass "recovery restores when the downloaded runtime is missing"
else
  fail "recovery did not restore a missing downloaded runtime" "output: [$out]" "log: $(cat "$work/recover-log")"
fi

: >"$work/recover-log"
CASE_CODE="$recover_setup; recover_downloaded_simulator"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Shutdown STUB_DEVICE_UNAVAILABLE=1 STUB_RUNTIME_INSTALLED=1)
expected=$(printf 'restore\nready')
if [ "$out" = survived ] && [ "$(cat "$work/recover-log")" = "$expected" ]; then
  pass "recovery restores when the simulator is Unavailable"
else
  fail "recovery did not restore an Unavailable simulator" "output: [$out]" "log: $(cat "$work/recover-log")"
fi

: >"$work/recover-log"
CASE_CODE="$recover_setup; recover_downloaded_simulator \"Invalid device: The specified device is not available for spawning processes.
The com.apple.CoreSimulator.SimRuntime.iOS-26-0 simulator runtime is not available.
runtime profile not found using System match policy\""
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_RUNTIME_INSTALLED=1)
expected=$(printf 'restore\nready')
if [ "$out" = survived ] && [ "$(cat "$work/recover-log")" = "$expected" ]; then
  pass "recovery restores when simctl says the runtime is not available"
else
  fail "recovery rebooted after simctl said the runtime was gone" "output: [$out]" "log: $(cat "$work/recover-log")"
fi

: >"$work/recover-log"
CASE_CODE="target_ios=26.0; udid=\"U\"
log_simulator_probe() { echo probe >>\"$work/recover-log\"; }
reboot_simulator() { echo reboot >>\"$work/recover-log\"; }
restore_downloaded_runtime() { echo restore >>\"$work/recover-log\"; }
ensure_downloaded_runtime_ready() { echo ready >>\"$work/recover-log\"; }
recover_downloaded_simulator"
out=$(run_case x)
if [ "$out" = survived ] && [ ! -s "$work/recover-log" ]; then
  pass "recovery does nothing on the SDK lane"
else
  fail "recovery ran without LAUNCH_CHECK_IOS" "output: [$out]" "log: $(cat "$work/recover-log")"
fi

CASE_CODE='runtime_gone_error "Invalid device: The com.apple.CoreSimulator.SimRuntime.iOS-26-0 simulator runtime is not available."'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "a missing simulator runtime is treated as gone"
else
  fail "a missing simulator runtime was not treated as gone" "output: [$out]"
fi

CASE_CODE='if runtime_gone_error "Connection interrupted"; then exit 1; fi'
out=$(run_case x)
if [ "$out" = survived ]; then
  pass "Connection interrupted is not treated as a missing runtime"
else
  fail "Connection interrupted was treated as a missing runtime" "output: [$out]"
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

settle_setup="$pid_setup; settle=0; ready_seconds=5; ready_poll_seconds=1; target_ios=26.0"

: >"$work/calls"
rm -f "$work/spawn-count"
CASE_CODE="$settle_setup; LAUNCH_CHECK_IOS=26.0; settle_and_read_pid; [ \"\$pid\" = 46684 ]"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_APP_PID=46684 STUB_BUNDLE_ID=org.matrixaxon.axon STUB_SPAWN_FAILS_UNTIL=3 STUB_SPAWN_COUNT="$work/spawn-count")
if [ "$out" = survived ] && [ "$(cat "$work/spawn-count")" -ge 3 ]; then
  pass "after launch the pid probe waits until launchd answers"
else
  fail "the post-launch pid probe did not wait for launchd" "output: [$out]" "count: $(cat "$work/spawn-count" 2>/dev/null || echo none)"
fi

CASE_CODE="$settle_setup; LAUNCH_CHECK_IOS=26.0; ready_seconds=1; if settle_and_read_pid; then exit 1; fi; [ \"\$app_pid_status\" -eq 124 ]"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_SPAWN_ALWAYS_FAIL=1)
if [ "$out" = survived ]; then
  pass "after launch the pid probe fails when launchd never answers"
else
  fail "the post-launch pid probe did not fail a silent launchd" "output: [$out]"
fi

CASE_CODE="$settle_setup; settle_and_read_pid; [ \"\$pid\" = 99 ]"
out=$(run_case x STUB_UDID=U STUB_APP_PID=99 STUB_BUNDLE_ID=org.matrixaxon.axon)
if [ "$out" = survived ]; then
  pass "the SDK lane still reads the pid without the downloaded-runtime wait"
else
  fail "the SDK lane pid probe changed" "output: [$out]"
fi

CASE_CODE="$settle_setup; ready_probe_seconds=1; settle_and_read_pid; [ \"\$pid\" = 99 ]"
out=$(run_case x STUB_UDID=U STUB_APP_PID=99 STUB_BUNDLE_ID=org.matrixaxon.axon STUB_SPAWN_SLEEP=2)
if [ "$out" = survived ]; then
  pass "the SDK lane waits for a pid probe slower than the ready-probe timeout"
else
  fail "the SDK lane pid probe used the downloaded-runtime timeout" "output: [$out]"
fi

CASE_CODE="$settle_setup; LAUNCH_CHECK_IOS=26.0; ready_probe_seconds=1; if settle_and_read_pid; then exit 1; fi; [ \"\$app_pid_status\" -eq 124 ]"
out=$(run_case x STUB_UDID=U STUB_DEVICE_STATE=Booted STUB_APP_PID=99 STUB_BUNDLE_ID=org.matrixaxon.axon STUB_SPAWN_SLEEP=2)
if [ "$out" = survived ]; then
  pass "the downloaded-runtime pid probe still times out a slow launchctl"
else
  fail "the downloaded-runtime pid probe did not time out a slow launchctl" "output: [$out]"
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
