#!/usr/bin/env bash
#
# Builds the iOS app for the simulator, installs it, launches it, and checks that
# it is still running some seconds later and left no crash report.
#
#   scripts/ci/ios-launch-check.sh
#
# Why this exists: iOS 27 stops an app that does not adopt the scene lifecycle at
# launch (a SIGTRAP in UIKit), and the first Xcode 27 build of the real app had no
# scene manifest. Nothing launches the real app in CI, and the Mac that builds it
# here cannot run Xcode 27, so a build that cannot start would only be found on a
# device. This runs the built app on whatever iOS the runner's Xcode ships.
#
# It builds the same app the store build does (a regenerated project, the sharing
# configuration, the real Rust and web builds) for the simulator SDK and unsigned, so
# it needs no certificate, profile or App Store Connect key.
#
# How it builds, because the obvious routes do not work. `tauri ios build` always
# archives for a device, and an archive of the simulator's architecture is rejected
# ("none of the architectures in ARCHS are valid"). Running xcodebuild alone fails in
# the project's "Build Rust Code" phase, which reads the options of a running Tauri
# CLI ("the `tauri ios dev` or `tauri ios build` command must be running while Xcode
# builds the app"). `tauri ios build --open` is the mode for exactly that: it serves
# the options, asks the `open` command to open Xcode, and sleeps. A no-op `open` first
# on its PATH leaves it serving while this runs xcodebuild itself, for the simulator.
#
# Environment:
#   AXON_LAUNCH_DIAGNOSTICS   a folder to copy the app's Info.plist facts, any crash
#                             reports, a screenshot and a short log into, for a CI
#                             artifact. Unset, nothing is copied.
#   LAUNCH_CHECK_SETTLE_SECONDS   how long to let the app run before judging it
#                             (default 20).
#   LAUNCH_CHECK_IOS          the iOS to launch on, such as 26.0; the SDK's by default.
#                             It is how an app built with a newer SDK is tried on the
#                             oldest iOS it claims to support
#                             (bundle.iOS.minimumSystemVersion). A runtime that is not
#                             installed is downloaded.
#   LAUNCH_CHECK_READY_SECONDS    how long to wait, after bootstatus, for a downloaded
#                             runtime to answer `simctl spawn … launchctl list`
#                             (default 300). Only used when LAUNCH_CHECK_IOS is set.
#                             If that wait fails after a reboot, the runtime is
#                             downloaded again and a new device is made when iOS
#                             is no longer installed; otherwise the device is
#                             rebooted once more. The same restore runs if install,
#                             launch, or the post-launch pid probe fails because
#                             the runtime or device has gone. After launch on that
#                             runtime, the pid probe waits until launchd answers.
#                             The SDK lanes keep an unbounded pid probe: a 10s
#                             spawn timeout failed a successful xcode-27 launch.
#
# Exit status: 0 if the app was running after it settled and no crash report was
# written; 1 if it was not, or crashed; 2 for a problem with the setup.
set -euo pipefail

# die <message> [status]: status 2, a problem with the setup, unless told otherwise.
die() {
  if [ "${GITHUB_ACTIONS:-}" = "true" ]; then echo "::error::$1" >&2; else echo "error: $1" >&2; fi
  exit "${2:-2}"
}
note() { echo "==> $*"; }

# with_timeout <seconds> <command...>: runs it, and kills it and returns 124 if it
# outlives the limit. macOS has no timeout(1). A simulator that never finishes booting
# held a job for its whole 80 minutes with nothing in the log to say what it was doing.
with_timeout() {
  python3 - "$@" <<'PY'
import subprocess, sys
seconds, command = int(sys.argv[1]), sys.argv[2:]
try:
    sys.exit(subprocess.run(command, timeout=seconds).returncode)
except subprocess.TimeoutExpired:
    print("timed out after %ds: %s" % (seconds, " ".join(command)), file=sys.stderr)
    sys.exit(124)
PY
}

repo_root=$(CDPATH="" cd -- "$(dirname "$0")/../.." && pwd)
web_dir="$repo_root/clients/web"
tauri_dir="$web_dir/src-tauri"
settle=${LAUNCH_CHECK_SETTLE_SECONDS:-20}
diagnostics=${AXON_LAUNCH_DIAGNOSTICS:-}
bundle_id=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["identifier"])' "$tauri_dir/tauri.conf.json")

# The simulator's architecture is the host's: arm64 on Apple silicon, x86_64 on Intel.
arch=$(uname -m)
case "$arch" in
  arm64|x86_64) ;;
  *) die "no simulator architecture for a $arch host" ;;
esac

export PATH="$HOME/.cargo/bin:$PATH"
unset FORCE_COLOR
started_marker=$(mktemp "${TMPDIR:-/var/tmp}/ios-launch-check.XXXXXX")
created_sim=""
# The simulator this made, and only that one, is shut down and deleted on the way out.
remove_created_sim() {
  if [ -n "$created_sim" ]; then
    xcrun simctl shutdown "$created_sim" >/dev/null 2>&1 || true
    xcrun simctl delete "$created_sim" >/dev/null 2>&1 || true
  fi
}
trap 'rm -f "$started_marker"; remove_created_sim' EXIT

# Same regeneration as package-ios.sh and for the same reason: the generated project
# is written once and then left alone, so a stale one would be built instead of the
# one the configuration describes. `gen/` is generated and gitignored.
note "regenerating the iOS project"
rm -rf "$tauri_dir/gen/apple"
(cd "$web_dir" && pnpm tauri ios init --ci)

note "installing the sharing configuration"
AXON_APS_ENVIRONMENT=development AXON_IOS_EXPORT_METHOD=debugging \
  node "$web_dir/scripts/configure-ios-sharing.mjs"

note "building the web client"
(cd "$web_dir" && pnpm build)

# The Tauri CLI, left running in its own session (so the whole tree can be stopped)
# with an `open` that does nothing in front of the real one.
note "starting the Tauri CLI in --open mode"
noop_bin=$(mktemp -d "${TMPDIR:-/var/tmp}/ios-launch-check-bin.XXXXXX")
printf '#!/bin/sh\nexit 0\n' >"$noop_bin/open"
chmod +x "$noop_bin/open"
cli_log="$noop_bin/tauri-cli.log"
options_file="$tauri_dir/gen/apple/.tauri/cli-options-server.json"
# `setsid` makes it a session leader, so its pid is the id of a group that holds
# everything it starts; it records the pid itself because `$!` is only the subshell's.
cli_pidfile="$noop_bin/cli.pid"
(cd "$web_dir" && PATH="$noop_bin:$PATH" python3 -c '
import os, sys
os.setsid()
open(sys.argv[1], "w").write(str(os.getpid()))
os.execvp(sys.argv[2], sys.argv[2:])
' "$cli_pidfile" pnpm tauri ios build --open --ci >"$cli_log" 2>&1) &
cli_subshell=$!
stop_cli() {
  if [ -s "$cli_pidfile" ]; then
    kill -TERM -- "-$(cat "$cli_pidfile")" 2>/dev/null || true
  fi
  kill -TERM "$cli_subshell" 2>/dev/null || true
}
trap 'stop_cli; rm -rf "$noop_bin"; rm -f "$started_marker"; remove_created_sim' EXIT

waited=0
until [ -f "$options_file" ]; do
  if ! kill -0 "$cli_subshell" 2>/dev/null; then
    tail -n 40 "$cli_log" >&2 || true
    die "the Tauri CLI exited before serving its options"
  fi
  [ "$waited" -lt 300 ] || { tail -n 40 "$cli_log" >&2 || true; die "the Tauri CLI did not serve its options within 300s"; }
  sleep 2
  waited=$((waited + 2))
done
note "the Tauri CLI is serving its options"

note "building for the simulator ($arch)"
derived="$tauri_dir/gen/apple/launch-check-build"
rm -rf "$derived"
xcodebuild build \
  -project "$tauri_dir/gen/apple/axon.xcodeproj" \
  -scheme axon_iOS \
  -configuration release \
  -sdk iphonesimulator \
  -destination "generic/platform=iOS Simulator" \
  -derivedDataPath "$derived" \
  ARCHS="$arch" ONLY_ACTIVE_ARCH=NO \
  CODE_SIGNING_ALLOWED=NO
stop_cli

app=$(find "$derived/Build/Products" -maxdepth 2 -type d -name '*.app' -path '*iphonesimulator*' | head -1)
[ -n "$app" ] || die "the build reported success but left no .app under $derived/Build/Products"
plist="$app/Info.plist"
note "built $app"

plist_value() { plutil -extract "$1" raw -o - "$plist" 2>/dev/null || echo "(none)"; }
facts=$(
  echo "bundle id:             $(plist_value CFBundleIdentifier)"
  echo "MinimumOSVersion:      $(plist_value MinimumOSVersion)"
  echo "DTSDKName:             $(plist_value DTSDKName)"
  echo "DTXcode:               $(plist_value DTXcode)"
  if plutil -extract UIApplicationSceneManifest raw -o - "$plist" >/dev/null 2>&1; then
    echo "scene manifest:        declared"
  else
    echo "scene manifest:        NONE"
  fi
  echo "configured minimum:    $(node "$web_dir/scripts/ios-minimum-version.mjs")"
  echo "executable minos/sdk:  $(xcrun vtool -show-build "$app/$(plist_value CFBundleExecutable)" 2>/dev/null | awk '/minos|sdk/ { printf "%s ", $0 }' | tr -s ' ')"
)
echo "$facts" | sed 's/^/    /'

# The simulator to launch on: one on the iOS the SDK ships, or on LAUNCH_CHECK_IOS.
# A standard phone model is preferred (as in test-sharing-simulator.mjs: the first
# Xcode 27 runtime offered only "iPhone Duo", whose short screen the tests were not
# written for), and one is made from the runtime's device types when it has none.
sdk=$(xcrun --sdk iphonesimulator --show-sdk-version)
target_ios=${LAUNCH_CHECK_IOS:-$sdk}
note "installed simulator runtimes"
xcrun simctl list runtimes | sed 's/^/    /'

# Prints "device <udid> <name>", "create <type> <runtime> <name>" or "none". The choice,
# and the tests of it, are in sharing-simulator-device.mjs, which the share-sheet UI tests
# use too: a standard phone model on any runtime of the version, not the first runtime's.
#
# It is always asked for a new device (--new): this installs the app on the simulator,
# removes it, and may shut the simulator down and boot it again, which must never
# happen to one somebody already uses, an installed Axon and its data included. The
# new one is deleted when the script ends.
pick_simulator() { node "$web_dir/scripts/sharing-simulator-device.mjs" pick "$target_ios" --new; }

# Apple's download is a network call to its catalog and then 8 GB; it has failed once
# with "a general networking error" and succeeded on the next run, so try it again
# before giving up rather than losing the whole build to one bad request.
download_ios_runtime() {
  local attempt
  for attempt in 1 2 3; do
    if xcodebuild -downloadPlatform iOS -buildVersion "$target_ios"; then return 0; fi
    echo "    download attempt $attempt of 3 failed" >&2
    if [ "$attempt" -lt 3 ]; then sleep $((attempt * 30)); fi
  done
  return 1
}

create_launch_simulator() {
  local choice kind first second rest
  choice=$(pick_simulator)
  if [ "${choice%% *}" = none ] && [ -n "${LAUNCH_CHECK_IOS:-}" ]; then
    note "no iOS $target_ios simulator runtime is installed; downloading it"
    download_ios_runtime || true
    choice=$(pick_simulator)
  fi
  read -r kind first second rest <<EOF
$choice
EOF
  case "$kind" in
    create)
      sim_name=$rest
      udid=$(xcrun simctl create "Axon launch check" "$first" "$second") || die "could not create a $sim_name simulator on $second"
      created_sim=$udid
      ;;
    *) die "no iPhone simulator can be made for iOS $target_ios (the SDK is $sdk)" ;;
  esac
}

create_launch_simulator
note "simulator $sim_name $udid (iOS $target_ios, SDK $sdk)"

# Keeps what is known when the simulator itself fails (it never finishes booting, or
# will not take the app), before the script gives up: the device list and the
# simulator's own log say what a bare "timed out" cannot.
#
# It must never change the outcome it is gathering evidence of: it runs in a subshell
# with errors switched off, so that an unwritable destination, a missing
# DiagnosticReports folder or a log that will not read cannot end the script before the
# boot is tried again, or replace the failure that is about to be reported.
keep_simulator_diagnostics() {
  [ -n "$diagnostics" ] || return 0
  (
    set +e
    mkdir -p "$diagnostics" || exit 0
    echo "$facts" >"$diagnostics/app-facts.txt"
    xcrun simctl list devices >"$diagnostics/simulators.txt" 2>&1
    xcrun simctl list runtimes >>"$diagnostics/simulators.txt" 2>&1
    # What bootstatus said while it waited names the stage that never finished.
    cp "$bootstatus_log" "$diagnostics/bootstatus.log" 2>/dev/null
    tail -n 4000 "$HOME/Library/Logs/CoreSimulator/$udid/system.log" >"$diagnostics/simulator-boot.log" 2>/dev/null
    # The host's own log of CoreSimulator and the simulator's launchd, which is where a
    # simulator that came up as a device but never started its services shows why.
    with_timeout 180 log show --last 45m --style compact \
      --predicate 'subsystem BEGINSWITH "com.apple.CoreSimulator" OR process == "launchd_sim" OR process == "CoreSimulatorService"' \
      2>/dev/null | tail -n 500 >"$diagnostics/coresimulator-host.log"
    find "$HOME/Library/Logs/DiagnosticReports" -maxdepth 1 -type f \( -name '*.ips' -o -name '*.crash' \) -newer "$started_marker" 2>/dev/null \
      | while IFS= read -r report; do mkdir -p "$diagnostics/crash-reports"; cp "$report" "$diagnostics/crash-reports/"; done
    exit 0
  ) 2>/dev/null || true
  return 0
}

# A runtime downloaded a moment ago has never booted here, and its first boot migrates
# its data. An iOS 26.0 simulator on the Xcode 27.2 image has taken 12 minutes to finish,
# and twice has not finished in 15 and in 40 with the device already reported Booted and
# its display service failing. A boot that has stalled that long is not going to finish,
# but a shutdown and a second boot of the same device can, so each attempt gets 15
# minutes and there are three.
# bootstatus reports a record a second. The job log gets one line per change of stage
# (BackBoard, each data migrator, the system app, finished) and the artifact all of it.
boot_stage_changes() {
  awk 'BEGIN { RS = ""; FS = "\n" }
    {
      s = ""
      for (i = 1; i <= NF; i++) {
        if ($i ~ /^\[/ || $i ~ /Elapsed:/) continue
        gsub(/^[ \t]+/, "", $i)
        s = s (s == "" ? "" : " | ") $i
      }
      if (s != "" && s != last) { print s; last = s; fflush() }
    }'
}
boot_seconds=${LAUNCH_CHECK_BOOT_SECONDS:-900}
boot_attempts=3
bootstatus_log="$noop_bin/bootstatus.log"
touch "$started_marker"

# Boots the created device, retrying a stalled first boot. Used for the first boot
# and again after a shutdown when a downloaded runtime is not ready to install.
boot_simulator() {
  local booted="" attempt=1
  while [ "$attempt" -le "$boot_attempts" ]; do
    # `bootstatus -b` boots the device if it is not booted, so there is no separate
    # `simctl boot`: that call blocks until the device is up, and on the iOS 26.0 runtime
    # it took 12 and a half minutes with no limit on it and nothing in the log.
    # bootstatus says which stage it is waiting for, but it buffers its output unless it
    # has a terminal, and a killed process loses the buffer: so it runs under script(1),
    # which gives it one, and what it says is logged and kept.
    if with_timeout "$boot_seconds" script -q /dev/null xcrun simctl bootstatus "$udid" -b 2>&1 | tr -d '\004\r' | tee -a "$bootstatus_log" | boot_stage_changes; then
      booted=yes
      break
    fi
    echo "    boot attempt $attempt of $boot_attempts did not finish in ${boot_seconds}s" >&2
    # The first stall is the evidence; later ones add nothing but time.
    if [ "$attempt" -eq 1 ]; then keep_simulator_diagnostics; fi
    xcrun simctl shutdown "$udid" 2>/dev/null || true
    attempt=$((attempt + 1))
  done
  if [ -z "$booted" ]; then
    keep_simulator_diagnostics
    die "the $sim_name simulator on iOS $target_ios did not finish booting in $boot_attempts attempts of ${boot_seconds}s" 1
  fi
  note "the simulator has booted"
}

# True when simctl's reply is CoreSimulator dropping the device, which a downloaded
# runtime has done in the seconds after bootstatus reported it finished (#1541).
# simctl also exits 148 for "Invalid device" and "No devices are booted."
retryable_simulator_error() {
  printf '%s\n' "$1" | grep -Eq \
    'Connection interrupted|Invalid device|Mach error -308|\(ipc/mig\) server died|No devices are booted|device is not booted'
}

# 148 is simctl's invalid-or-unbooted device status; 124 is with_timeout giving up.
retryable_simulator_status() {
  [ "$1" -eq 148 ] || [ "$1" -eq 124 ]
}

simulator_failure_retryable() {
  retryable_simulator_status "$1" && return 0
  retryable_simulator_error "$2"
}

# bootstatus finishing is not enough on a runtime that has just been downloaded: on
# the 20261216 xcode-27 image the iOS 26.0 simulator then refused simctl install,
# and the device was already Shutdown. Ready means the device is Booted and
# launchd inside it answers.
ready_seconds=${LAUNCH_CHECK_READY_SECONDS:-300}
ready_poll_seconds=${LAUNCH_CHECK_READY_POLL_SECONDS:-5}
ready_probe_seconds=${LAUNCH_CHECK_READY_PROBE_SECONDS:-10}
simulator_is_ready() {
  local listed=""
  listed=$(xcrun simctl list devices 2>/dev/null) || return 1
  printf '%s\n' "$listed" | grep -F -- "$udid" | grep -q '(Booted)' || return 1
  with_timeout "$ready_probe_seconds" xcrun simctl spawn "$udid" launchctl list >/dev/null 2>&1
}

# True when simctl still lists the downloaded iOS. A floor-lane run has finished
# bootstatus and then lost the runtime: the device was Unavailable and iOS 26.0
# was gone from the Runtimes list.
downloaded_runtime_installed() {
  local listed=""
  listed=$(xcrun simctl list runtimes 2>/dev/null) || return 1
  printf '%s\n' "$listed" | grep -F -- "iOS $target_ios " >/dev/null
}

# True when this device is still listed and CoreSimulator has not marked it
# Unavailable. An Unavailable device cannot be rebooted usefully.
simulator_device_usable() {
  local listed="" line=""
  listed=$(xcrun simctl list devices 2>/dev/null) || return 1
  line=$(printf '%s\n' "$listed" | grep -F -- "$udid" || true)
  [ -n "$line" ] || return 1
  printf '%s\n' "$line" | grep -q 'unavailable' && return 1
  return 0
}

# One line for a failed ready probe: the device's simctl state, and whether the
# downloaded runtime is still installed. Logging must not end the wait.
log_simulator_probe() {
  local devices="" runtimes="" device_line="" runtime_state="missing"
  devices=$(xcrun simctl list devices 2>/dev/null) || devices=""
  device_line=$(printf '%s\n' "$devices" | grep -F -- "$udid" | head -n 1 || true)
  if [ -z "$device_line" ]; then
    device_line="device $udid is not listed"
  else
    device_line=$(printf '%s' "$device_line" | sed 's/^[[:space:]]*//')
  fi
  runtimes=$(xcrun simctl list runtimes 2>/dev/null) || runtimes=""
  if printf '%s\n' "$runtimes" | grep -F -- "iOS $target_ios " >/dev/null; then
    runtime_state="installed"
  fi
  echo "    $device_line; iOS $target_ios runtime $runtime_state" >&2
}

wait_until_simulator_ready() {
  local deadline remaining
  deadline=$(( $(date +%s) + ready_seconds ))
  while :; do
    if simulator_is_ready; then
      note "the simulator answers launchctl"
      return 0
    fi
    remaining=$(( deadline - $(date +%s) ))
    if [ "$remaining" -le 0 ]; then
      log_simulator_probe
      return 1
    fi
    echo "    simulator is not ready yet (${remaining}s left)" >&2
    log_simulator_probe
    sleep "$ready_poll_seconds"
  done
}

reboot_simulator() {
  note "rebooting the simulator"
  xcrun simctl shutdown "$udid" >/dev/null 2>&1 || true
  boot_simulator
}

# The downloaded runtime or this device is gone. Download the runtime if needed,
# make a new device, and boot it. The previous device is deleted when simctl
# still allows that; an Unavailable leftover is ignored.
restore_downloaded_runtime() {
  note "restoring the iOS $target_ios simulator"
  if [ -n "${created_sim:-}" ]; then
    xcrun simctl shutdown "$created_sim" >/dev/null 2>&1 || true
    xcrun simctl delete "$created_sim" >/dev/null 2>&1 || true
    created_sim=""
  fi
  create_launch_simulator
  note "simulator $sim_name $udid (iOS $target_ios, SDK $sdk)"
  boot_simulator
}

# Wait until launchd answers, then reboot once if the first boot never does.
# Used for a newly booted downloaded runtime, including one just restored.
wait_for_downloaded_runtime() {
  if wait_until_simulator_ready; then
    return 0
  fi
  echo "    the simulator did not answer launchctl in ${ready_seconds}s; rebooting it" >&2
  reboot_simulator
  wait_until_simulator_ready
}

# After bootstatus, a downloaded runtime can still be too busy to install. Wait
# until launchd answers; if it never does, reboot once (the first boot has already
# migrated the runtime) and wait again. If that second wait fails, restore the
# runtime and a new device when iOS is gone or the device is Unavailable;
# otherwise reboot once more.
ensure_downloaded_runtime_ready() {
  [ -n "${LAUNCH_CHECK_IOS:-}" ] || return 0
  if wait_for_downloaded_runtime; then
    return 0
  fi
  if ! downloaded_runtime_installed || ! simulator_device_usable; then
    echo "    the iOS $target_ios runtime or its simulator is gone; restoring it" >&2
    restore_downloaded_runtime
    if wait_for_downloaded_runtime; then
      return 0
    fi
  else
    echo "    the simulator still did not answer launchctl; rebooting it once more" >&2
    reboot_simulator
    if wait_until_simulator_ready; then
      return 0
    fi
  fi
  keep_simulator_diagnostics
  die "the $sim_name simulator on iOS $target_ios did not answer launchctl after booting" 1
}

# True when simctl's reply says the downloaded runtime itself is gone, even if
# `simctl list runtimes` has not caught up yet.
runtime_gone_error() {
  printf '%s\n' "$1" | grep -Eq \
    'runtime is not available|runtime profile not found|cannot determine the runtime bundle'
}

# Bring a downloaded simulator back after install, launch, or the pid probe
# failed because CoreSimulator dropped the device. A reboot cannot help when
# the runtime bundle is gone: restore downloads it again and makes a new
# device. Otherwise reboot the same device, then wait until launchd answers.
# $1 is the failed simctl output, when there is one.
recover_downloaded_simulator() {
  local failure=${1:-}
  [ -n "${LAUNCH_CHECK_IOS:-}" ] || return 0
  log_simulator_probe
  if ! downloaded_runtime_installed || ! simulator_device_usable || runtime_gone_error "$failure"; then
    echo "    the iOS $target_ios runtime or its simulator is gone; restoring it" >&2
    restore_downloaded_runtime
  else
    reboot_simulator
  fi
  ensure_downloaded_runtime_ready
}

boot_simulator
ensure_downloaded_runtime_ready

# A runtime that has only just been downloaded is slow at everything once it is up: on
# iOS 26.0 the install took 4 minutes 43 seconds and the launch 1 minute 54 against
# limits of 5 and 3, one slow run from failing. Allow it three times as long.
op_scale=1
if [ -n "${LAUNCH_CHECK_IOS:-}" ]; then op_scale=3; fi

install_app() {
  local status=0
  install_out=$(with_timeout $((300 * op_scale)) xcrun simctl install "$udid" "$app" 2>&1) || status=$?
  install_status=$status
  if [ -n "$install_out" ]; then printf '%s\n' "$install_out"; fi
  return "$status"
}

if ! install_app; then
  if [ -n "${LAUNCH_CHECK_IOS:-}" ] && simulator_failure_retryable "$install_status" "$install_out"; then
    echo "    install failed because the simulator was not ready; recovering it and trying once more" >&2
    recover_downloaded_simulator "$install_out"
    if ! install_app; then
      keep_simulator_diagnostics
      die "the simulator would not install the app" 1
    fi
  else
    keep_simulator_diagnostics
    die "the simulator would not install the app" 1
  fi
fi

# Crash reports newer than this marker are this launch's.
touch "$started_marker"
note "launching $bundle_id"
launch_app() {
  local status=0
  launch=$(with_timeout $((180 * op_scale)) xcrun simctl launch "$udid" "$bundle_id" 2>&1) || status=$?
  launch_status=$status
  return "$status"
}
if ! launch_app; then
  if [ -n "${LAUNCH_CHECK_IOS:-}" ] && simulator_failure_retryable "$launch_status" "$launch"; then
    echo "    launch failed because the simulator was not ready; recovering it and trying once more" >&2
    recover_downloaded_simulator "$launch"
    if ! install_app; then
      keep_simulator_diagnostics
      die "the simulator would not install the app" 1
    fi
    note "launching $bundle_id"
    if ! launch_app; then
      keep_simulator_diagnostics
      die "simctl could not launch it: $launch" 1
    fi
  else
    keep_simulator_diagnostics
    die "simctl could not launch it: $launch" 1
  fi
fi
echo "    $launch"

# The app's process id from the simulator's launchd: a number while it runs, "-" once
# it has exited. The spawn is the same probe as the ready wait: after launch on a
# downloaded runtime it has returned simctl 148 with the device already gone, and
# discarding that status under pipefail ended the script with no diagnostics.
read_app_pid() {
  local listed="" status=0 parsed=""
  # The 10s spawn bound belongs to the downloaded-runtime ready wait. On the SDK
  # lanes that same bound ended a successful launch: xcode-27 spawned launchctl
  # for more than 10s after the app was already running.
  if [ -n "${LAUNCH_CHECK_IOS:-}" ]; then
    listed=$(with_timeout "$ready_probe_seconds" xcrun simctl spawn "$udid" launchctl list 2>&1) || status=$?
  else
    listed=$(xcrun simctl spawn "$udid" launchctl list 2>&1) || status=$?
  fi
  app_pid_listed=$listed
  app_pid_status=$status
  if [ "$status" -ne 0 ]; then
    printf '%s\n' "$listed" >&2
    return "$status"
  fi
  parsed=$(
    printf '%s\n' "$listed" \
      | awk -v id="UIKitApplication:$bundle_id" 'index($3, id) == 1 { print $1; exit }'
  )
  pid=$parsed
}

settle_and_read_pid() {
  local status=0
  sleep "$settle"
  pid=""
  # A single 10s spawn is not enough on a downloaded runtime that has just
  # launched the app: the same spawn can hang, or the runtime can vanish.
  # Wait until launchd answers, then read the pid from that list.
  if [ -n "${LAUNCH_CHECK_IOS:-}" ]; then
    if ! wait_until_simulator_ready; then
      app_pid_listed="the simulator did not answer launchctl after launch"
      app_pid_status=124
      echo "    $app_pid_listed" >&2
      return 124
    fi
  fi
  read_app_pid || status=$?
  return "$status"
}

if ! settle_and_read_pid; then
  if [ -n "${LAUNCH_CHECK_IOS:-}" ] && simulator_failure_retryable "$app_pid_status" "$app_pid_listed"; then
    echo "    could not ask the simulator whether the app was still running; recovering it and trying once more" >&2
    keep_simulator_diagnostics
    recover_downloaded_simulator "$app_pid_listed"
    if ! install_app; then
      keep_simulator_diagnostics
      die "the simulator would not install the app" 1
    fi
    # Crash reports newer than this marker are this second launch's.
    touch "$started_marker"
    note "launching $bundle_id"
    if ! launch_app; then
      keep_simulator_diagnostics
      die "simctl could not launch it: $launch" 1
    fi
    echo "    $launch"
    if ! settle_and_read_pid; then
      keep_simulator_diagnostics
      die "could not ask the simulator whether the app was still running: $app_pid_listed" 1
    fi
  else
    keep_simulator_diagnostics
    die "could not ask the simulator whether the app was still running: $app_pid_listed" 1
  fi
fi
reports_dir="$HOME/Library/Logs/DiagnosticReports"
crashes=$(find "$reports_dir" -maxdepth 1 -type f \( -name '*.ips' -o -name '*.crash' \) -newer "$started_marker" 2>/dev/null \
  | grep -i -e "/axon" -e "$bundle_id" || true)

# As in keep_simulator_diagnostics: gathering the artifact cannot be allowed to decide
# whether the app launched, so an unwritable folder ends the gathering, not the check.
if [ -n "$diagnostics" ]; then
  (
    set +e
    mkdir -p "$diagnostics" || exit 0
    echo "$facts" >"$diagnostics/app-facts.txt"
    cp "$plist" "$diagnostics/Info.plist" 2>/dev/null
    xcrun simctl io "$udid" screenshot "$diagnostics/after-launch.png" >/dev/null 2>&1
    xcrun simctl spawn "$udid" log show --last 3m --style compact \
      --predicate "process == \"$(plist_value CFBundleExecutable)\" OR eventMessage CONTAINS \"$bundle_id\"" \
      2>/dev/null | head -n 600 >"$diagnostics/simulator.log"
    if [ -n "$crashes" ]; then
      mkdir -p "$diagnostics/crash-reports"
      echo "$crashes" | while IFS= read -r report; do cp "$report" "$diagnostics/crash-reports/"; done
    fi
    exit 0
  ) 2>/dev/null || true
fi

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### iOS launch check"
    echo
    echo '```'
    echo "$facts"
    echo "simulator:             $sim_name, iOS $target_ios (SDK $sdk)"
    echo "running after ${settle}s:    ${pid:--}"
    echo '```'
  } >>"$GITHUB_STEP_SUMMARY"
fi

# Whatever SDK built it, the app declares the minimum iOS the configuration asks for.
expected_min=$(node "$web_dir/scripts/ios-minimum-version.mjs")
actual_min=$(plist_value MinimumOSVersion)
if [ "$actual_min" != "$expected_min" ]; then
  echo "error: the app declares a minimum iOS of $actual_min, not the $expected_min that bundle.iOS.minimumSystemVersion asks for" >&2
  exit 1
fi
if [ -n "$crashes" ]; then
  echo "error: the app crashed; crash report(s):" >&2
  echo "$crashes" | sed 's/^/    /' >&2
  exit 1
fi
case "$pid" in
  ''|-) die "the app was not running ${settle}s after launch, and wrote no crash report" 1 ;;
esac
note "the app was still running after ${settle}s (pid $pid) and left no crash report"
