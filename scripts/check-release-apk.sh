#!/usr/bin/env bash
# Checks that an APK is the one we mean to publish (ADR 0146, decision 3),
# before it is attached to a GitHub Release.
#
#   scripts/check-release-apk.sh <apk> <certificate-sha256> <version>
#
# Fails unless the APK is signed by exactly that certificate, is our package at
# that version, holds arm64 code only, is not debuggable, and carries the
# Firebase configuration the Google services plugin compiles in. Without the
# last, the app installs and runs and can never register for push. So it does if
# the Firebase API key does not list the signing certificate, which is checked
# by asking Firebase (`lib/firebase-cert-check.py`); FIREBASE_CHECK=no skips
# that, for a rehearsal whose key and configuration are made up.
#
# Needs ANDROID_HOME, for apksigner and aapt2.
set -euo pipefail

package=org.matrixaxon.axon
abi=arm64-v8a

if [ $# -ne 3 ]; then
	sed -n '2,12p' "$0" >&2
	exit 2
fi
apk=$1
want_cert=$2
want_version=$3

fail() {
	echo "::error::$apk: $*" >&2
	exit 1
}

[ -f "$apk" ] || fail "no such file"
[[ $want_cert =~ ^[0-9a-f]{64}$ ]] ||
	fail "the expected fingerprint must be 64 lowercase hex digits, got '$want_cert'"

: "${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}"
build_tools=$(find "$ANDROID_HOME/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -1)
[ -n "$build_tools" ] || fail "no build-tools under $ANDROID_HOME"

# Each query is captured whole and searched afterwards: piping into `grep -q`
# would let it close the pipe early, which `pipefail` reports as a failure.
certs=$("$build_tools/apksigner" verify --print-certs "$apk") ||
	fail "apksigner does not accept its signature"
# The line's label varies with the signature schemes present. A source stamp is
# not a signer of the app. Two different signers leave two lines, which cannot
# equal the one fingerprint wanted.
got_cert=$(sed -n '/^Source Stamp/!s/^.*certificate SHA-256 digest: \([0-9a-f]*\)$/\1/p' <<<"$certs" | sort -u)
[ "$got_cert" = "$want_cert" ] ||
	fail "signed by '${got_cert:-nothing readable}', expected $want_cert"

badging=$("$build_tools/aapt2" dump badging "$apk")
got_package=$(sed -n "s/^package: name='\([^']*\)'.*/\1/p" <<<"$badging")
got_version=$(sed -n "s/^package: .* versionName='\([^']*\)'.*/\1/p" <<<"$badging")
got_abis=$(sed -n "s/^native-code: //p" <<<"$badging")
[ "$got_package" = "$package" ] || fail "package is '$got_package', expected $package"
[ "$got_version" = "$want_version" ] || fail "versionName is '$got_version', expected $want_version"
[ "$got_abis" = "'$abi'" ] || fail "native code is $got_abis, expected '$abi' alone"
if grep -q '^application-debuggable' <<<"$badging"; then
	fail "it is debuggable"
fi

resources=$("$build_tools/aapt2" dump resources "$apk")
grep -q 'string/google_app_id' <<<"$resources" ||
	fail "no google_app_id resource: google-services.json did not reach the build"

if [ "${FIREBASE_CHECK:-yes}" != no ]; then
	python3 "$(dirname "${BASH_SOURCE[0]}")/lib/firebase-cert-check.py" "$apk" ||
		fail "the Firebase check did not pass"
fi

echo "$apk: $package $got_version ($abi), signed by $got_cert"
