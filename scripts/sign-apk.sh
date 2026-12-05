#!/usr/bin/env bash
# Aligns and signs an APK that was built unsigned.
#
#   scripts/sign-apk.sh <unsigned.apk> <signed.apk>
#
# Separate from the build so that whoever holds the key need not run the build:
# `android-release.yml` signs in a job that executes none of the dependencies the
# APK was built with (ADR 0146). `package-android.sh --sign` calls it too.
#
# Environment:
#   ANDROID_HOME                the Android SDK, for zipalign and apksigner
#   ANDROID_KEYSTORE            path to the keystore (never in the repo)
#   ANDROID_KEY_ALIAS           the key's alias in it
#   ANDROID_KEYSTORE_PASSWORD   its password (the key must share it, which a
#                               PKCS12 keystore, keytool's default, does). Read
#                               from the environment, never an argument, which
#                               lands in `ps` and in shell history.
set -euo pipefail

if [ $# -ne 2 ]; then
	sed -n '2,17p' "$0" >&2
	exit 2
fi
unsigned=$1
signed=$2

: "${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}"
: "${ANDROID_KEYSTORE:?set ANDROID_KEYSTORE to the signing keystore path (keep it outside the repo)}"
: "${ANDROID_KEY_ALIAS:?set ANDROID_KEY_ALIAS to the key alias}"
: "${ANDROID_KEYSTORE_PASSWORD:?set ANDROID_KEYSTORE_PASSWORD}"
for file in "$unsigned" "$ANDROID_KEYSTORE"; do
	if [ ! -f "$file" ]; then
		echo "error: '$file' does not exist" >&2
		exit 2
	fi
done

build_tools=$(find "$ANDROID_HOME/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -1)
if [ -z "$build_tools" ] || [ ! -x "$build_tools/apksigner" ]; then
	echo "error: no build-tools with apksigner under $ANDROID_HOME/build-tools" >&2
	exit 1
fi

# Aligned before signing: apksigner's v2+ signature covers the whole file, so
# aligning afterwards would break it.
aligned="$signed.aligned"
trap 'rm -f "$aligned" "$signed.idsig"' EXIT
rm -f "$signed" "$aligned"
"$build_tools/zipalign" -p 4 "$unsigned" "$aligned"
"$build_tools/apksigner" sign --ks "$ANDROID_KEYSTORE" \
	--ks-key-alias "$ANDROID_KEY_ALIAS" --ks-pass env:ANDROID_KEYSTORE_PASSWORD \
	--out "$signed" "$aligned"
"$build_tools/apksigner" verify "$signed"
