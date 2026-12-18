#!/usr/bin/env bash
# Tests for store-credentials.sh.
#
#   scripts/ci/test-store-credentials.sh
#   TEST_BASH=/bin/bash scripts/ci/test-store-credentials.sh   # macOS's bash 3.2
#
# macOS only: it needs `security`. Everything runs against a throwaway,
# self-signed identity and throwaway keychains that are created here and deleted
# at the end. The `keychain` subcommand puts its keychain first in the user's
# search list, which is its job on a runner and not something a test should leave
# behind, so the search list is saved first and restored by a trap.
# `A && B || fail` is meant: fail when the conjunction does not hold. SC2015 warns that
# `fail` could also run if B itself fails, which for these `contains` checks is the same event.
# shellcheck disable=SC2015
set -euo pipefail

if ! command -v security >/dev/null 2>&1; then
  echo "skipped: no \`security\` here (this is a macOS tool)"
  exit 0
fi

here=$(CDPATH="" cd -- "$(dirname "$0")" && pwd)
sc="$here/store-credentials.sh"
test_bash=${TEST_BASH:-bash}
work=$(mktemp -d)
# macOS's openssl, not Homebrew's: a .p12 made by OpenSSL 3 uses a MAC that
# `security import` rejects.
ossl=/usr/bin/openssl
failures=0
# Passwords and canary values are made up when the test runs, never written into the source:
# a password-shaped literal assigned to a *_PASSWORD variable is what secret scanners flag,
# even in a test whose "secrets" protect nothing.
testpw=$(openssl rand -hex 12)
wrongpw=$(openssl rand -hex 12)
canary_cert=$(openssl rand -hex 12)
canary_pw=$(openssl rand -hex 12)
canary_team=$(openssl rand -hex 12)

saved_list=()
while IFS= read -r l; do
  [ -n "$l" ] && saved_list+=("$l")
done <<EOF
$(security list-keychains -d user | sed -e 's/^ *"//' -e 's/"$//')
EOF
restore_list() {
  security list-keychains -d user -s "${saved_list[@]}" >/dev/null 2>&1 || true
}
cleanup() {
  restore_list
  for k in "$work"/*.keychain-db "$work"/*/*.keychain-db; do
    [ -f "$k" ] && security delete-keychain "$k" >/dev/null 2>&1 || true
  done
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  shift
  for line in "$@"; do echo "      $line" >&2; done
  failures=$((failures + 1))
}
contains() { case $1 in *"$2"*) return 0 ;; *) return 1 ;; esac; }

# run <env assignments...> -- <args...>: the script in a clean environment.
# Prints OUT<>, ERR<>, rc=.
run() {
  local envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done
  shift
  local out rc=0
  out=$(env -i PATH="$PATH" HOME="${TEST_HOME:-$work/home}" ${envs[@]+"${envs[@]}"} "$test_bash" "$sc" "$@" 2>"$work/err") || rc=$?
  printf 'OUT<%s>\nERR<%s>\nrc=%s\n' "$out" "$(cat "$work/err")" "$rc"
}
mkdir -p "$work/home"
# The real HOME for anything that goes through `security`: it finds the user's
# keychain search list from HOME, and `security cms -D` needs it too. Only the
# profile folder and the App Store Connect key folder are redirected, and those
# by their own settings or by a HOME that `security` never sees.
run_real() { TEST_HOME="$HOME" run "$@"; }
profiles="$work/pd1:$work/pd2"

# --- the throwaway identity --------------------------------------------------

(cd "$work" && $ossl req -x509 -newkey rsa:2048 -nodes -keyout k.pem -out c.pem \
  -subj "/CN=Test Store Identity: Primary (TEAM1)" -days 2 -addext "extendedKeyUsage=codeSigning" 2>/dev/null \
  && $ossl pkcs12 -export -inkey k.pem -in c.pem -out t.p12 -passout pass:$testpw)
p12_b64=$(base64 -i "$work/t.p12")
# The same identity plus a certificate whose private key is not in the file: what a
# .p12 made from certificates alone, or from the wrong keychain, looks like.
(cd "$work" && $ossl req -x509 -newkey rsa:2048 -nodes -keyout /dev/null -out orphan.pem \
  -subj "/CN=Test Orphan: Certificate (TEAM1)" -days 2 -addext "extendedKeyUsage=codeSigning" 2>/dev/null \
  && $ossl pkcs12 -export -inkey k.pem -in c.pem -certfile orphan.pem -out t-orphan.p12 -passout pass:$testpw)
p12_orphan_b64=$(base64 -i "$work/t-orphan.p12")
# Two certificates for one private key, exported the way `security export` does it. The
# export writes the key once per identity, and `security import` of the result keeps only
# one of the two identities, certificate and all, without an error. That is what dropped
# `3rd Party Mac Developer Application` (it shares a key with `Apple Development`) on a
# runner. Building the .p12 with openssl would not reproduce it: it stores the second
# certificate as a plain certificate, which imports fine.
(cd "$work" && $ossl genrsa -out shared.key 2048 2>/dev/null \
  && $ossl req -x509 -new -key shared.key -subj "/CN=Shared Dev: One (TEAM1)" -days 2 -addext "extendedKeyUsage=codeSigning" -out shared-dev.pem 2>/dev/null \
  && $ossl req -x509 -new -key shared.key -subj "/CN=Shared App: Two (TEAM1)" -days 2 -addext "extendedKeyUsage=codeSigning" -out shared-app.pem 2>/dev/null \
  && $ossl pkcs12 -export -inkey shared.key -in shared-dev.pem -out shared-dev.p12 -passout pass:$testpw)
security create-keychain -p "" "$work/shared-src.keychain-db"
security unlock-keychain -p "" "$work/shared-src.keychain-db"
security import "$work/shared-dev.p12" -f pkcs12 -k "$work/shared-src.keychain-db" -P "$testpw" -T /usr/bin/security >/dev/null 2>&1
security import "$work/shared-app.pem" -k "$work/shared-src.keychain-db" >/dev/null 2>&1
security export -k "$work/shared-src.keychain-db" -t identities -f pkcs12 -P "$testpw" -o "$work/shared.p12" >/dev/null 2>&1
p12_shared_b64=$(base64 -i "$work/shared.p12")

# A provisioning profile is a CMS-signed plist. `security cms -S` refuses an
# untrusted identity, so these are signed with openssl, which `security cms -D`
# decodes just as well.
make_profile() { # name file-to-write [key=value ...]  (python literal overrides)
  local out=$1; shift
  python3 - "$work/p.plist" "$@" <<'PY'
import plistlib, sys, datetime
path, *over = sys.argv[1:]
d = {"UUID": "11111111-2222-3333-4444-555555555555", "Name": "Test Profile",
     "ExpirationDate": datetime.datetime(2099, 1, 1),
     "Entitlements": {"application-identifier": "TEAM123456.org.example.app", "get-task-allow": False}}
for o in over:
    k, v = o.split("=", 1)
    v = eval(v)
    if k.startswith("Entitlements."):
        d["Entitlements"][k.split(".", 1)[1]] = v
    elif v is None:
        d.pop(k, None)
    else:
        d[k] = v
if "com.apple.application-identifier" in d["Entitlements"]:
    d["Entitlements"].pop("application-identifier", None)
plistlib.dump(d, open(path, "wb"))
PY
  $ossl smime -sign -signer "$work/c.pem" -inkey "$work/k.pem" -in "$work/p.plist" \
    -out "$work/$out" -outform DER -nodetach -binary
  base64 -i "$work/$out"
}

# --- check-secrets -----------------------------------------------------------

all_ios="APPLE_STORE_CERTIFICATES=x APPLE_STORE_CERTIFICATES_PASSWORD=set IOS_APPSTORE_PROFILE=x APPLE_TEAM_ID=x IOS_DEVELOPMENT_PROFILE=x IOS_SHARE_DEVELOPMENT_PROFILE=x IOS_SHARE_APPSTORE_PROFILE=x"
all_macos="APPLE_STORE_CERTIFICATES=x APPLE_STORE_CERTIFICATES_PASSWORD=set MAC_APPSTORE_PROFILE=x"
all_asc="ASC_KEY_ID=x ASC_ISSUER_ID=x ASC_PRIVATE_KEY=x"
# shellcheck disable=SC2086
out=$(run $all_ios -- check-secrets ios)
contains "$out" "rc=0" && contains "$out" "all required secrets for the ios build are set" || fail "ios: everything set passes" "$out"

for missing in APPLE_STORE_CERTIFICATES APPLE_STORE_CERTIFICATES_PASSWORD IOS_APPSTORE_PROFILE IOS_DEVELOPMENT_PROFILE IOS_SHARE_DEVELOPMENT_PROFILE IOS_SHARE_APPSTORE_PROFILE APPLE_TEAM_ID; do
  set_vars=$(printf '%s' "$all_ios" | tr ' ' '\n' | grep -v "^$missing=" | tr '\n' ' ')
  # shellcheck disable=SC2086
  out=$(run $set_vars -- check-secrets ios)
  contains "$out" "rc=1" && contains "$out" "$missing" || fail "ios: $missing missing is an error naming it" "$out"
  for other in APPLE_STORE_CERTIFICATES_PASSWORD IOS_APPSTORE_PROFILE IOS_DEVELOPMENT_PROFILE IOS_SHARE_DEVELOPMENT_PROFILE IOS_SHARE_APPSTORE_PROFILE APPLE_TEAM_ID; do
    [ "$other" = "$missing" ] && continue
    contains "$out" "secrets for the ios build: $other" && fail "ios: only the missing secret is named" "$out"
  done
done

# GitHub gives a secret that does not exist as an empty string, not as an unset variable.
# shellcheck disable=SC2086
out=$(run $all_ios IOS_APPSTORE_PROFILE= -- check-secrets ios)
contains "$out" "rc=1" && contains "$out" "IOS_APPSTORE_PROFILE" || fail "an empty secret counts as missing" "$out"

out=$(run APPLE_STORE_CERTIFICATES=x APPLE_STORE_CERTIFICATES_PASSWORD=set IOS_APPSTORE_PROFILE=x APPLE_TEAM_ID=x -- check-secrets ios)
contains "$out" "rc=1" && contains "$out" "IOS_DEVELOPMENT_PROFILE" || fail "ios: the development profile is required, since the archive step looks for one" "$out"

# shellcheck disable=SC2086
out=$(run $all_macos -- check-secrets macos)
contains "$out" "rc=0" || fail "macos: everything set passes" "$out"
out=$(run APPLE_STORE_CERTIFICATES=x APPLE_STORE_CERTIFICATES_PASSWORD=set -- check-secrets macos)
contains "$out" "rc=1" && contains "$out" "MAC_APPSTORE_PROFILE" || fail "macos: the profile is required" "$out"

# shellcheck disable=SC2086
out=$(run $all_ios -- check-secrets ios --asc)
contains "$out" "rc=1" && contains "$out" "ASC_KEY_ID" && contains "$out" "ASC_ISSUER_ID" && contains "$out" "ASC_PRIVATE_KEY" || fail "--asc requires the App Store Connect secrets" "$out"
# shellcheck disable=SC2086
out=$(run $all_ios $all_asc -- check-secrets ios --asc)
contains "$out" "rc=0" || fail "--asc passes when they are set" "$out"

out=$(run -- check-secrets android)
contains "$out" "rc=1" && contains "$out" "lane must be ios or macos" || fail "an unknown lane is refused" "$out"
out=$(run -- check-secrets)
contains "$out" "rc=1" || fail "a missing lane is refused" "$out"

# A secret's value must never reach the output, even on the path that is about secrets.
# shellcheck disable=SC2086
out=$(run APPLE_STORE_CERTIFICATES="$canary_cert" APPLE_STORE_CERTIFICATES_PASSWORD="$canary_pw" APPLE_TEAM_ID="$canary_team" -- check-secrets ios)
for canary in "$canary_cert" "$canary_pw" "$canary_team"; do
  contains "$out" "$canary" && fail "check-secrets does not print secret values" "$out"
done

# --- xcode -------------------------------------------------------------------

rm -f "$work/env"
out=$(run GITHUB_ENV="$work/env" -- xcode --min-sdk 1)
contains "$out" "rc=0" && contains "$out" "using " && contains "$out" "iOS SDK" || fail "xcode: a low minimum selects an installed Xcode" "$out"
grep -q '^DEVELOPER_DIR=/Applications/Xcode.*\.app/Contents/Developer$' "$work/env" 2>/dev/null || fail "xcode: DEVELOPER_DIR is exported for later steps" "$(cat "$work/env" 2>/dev/null)"
out=$(run -- xcode --min-sdk 99)
contains "$out" "rc=1" && contains "$out" "no installed Xcode has an iOS SDK of at least 99" || fail "xcode: too old an SDK is refused with the reason" "$out"

# xcode-select -s changes the whole machine and needs sudo, so it is for a runner only.
# These stubs stand in for `sudo` and `xcode-select`, so a test never touches the real
# selection. Stub `sudo` records what it was asked and, unless told to fail, remembers
# the directory as the selection; stub `xcode-select -p` reports the selection, or a
# different one when told to lie.
stubs="$work/xcode-stubs"
mkdir -p "$stubs"
cat >"$stubs/sudo" <<'STUB'
#!/bin/sh
echo "$*" >>"$STUB_STATE/sudo.log"
[ -z "${STUB_SUDO_FAILS:-}" ] || exit 1
for last; do :; done
echo "$last" >"$STUB_STATE/selected"
STUB
cat >"$stubs/xcode-select" <<'STUB'
#!/bin/sh
[ -z "${STUB_SELECT_LIES:-}" ] || { echo /Applications/Xcode_elsewhere.app/Contents/Developer; exit 0; }
cat "$STUB_STATE/selected" 2>/dev/null || echo "/Applications/Xcode_default.app/Contents/Developer"
STUB
chmod +x "$stubs/sudo" "$stubs/xcode-select"
stub_path="$stubs:$PATH"

rm -rf "$work/xs" && mkdir -p "$work/xs"
out=$(run PATH="$stub_path" STUB_STATE="$work/xs" -- xcode --min-sdk 1)
contains "$out" "rc=0" && [ ! -e "$work/xs/sudo.log" ] || fail "xcode: off a runner, the system-wide selection is left alone" "$out" "$(cat "$work/xs/sudo.log" 2>/dev/null)"

rm -rf "$work/xs" && mkdir -p "$work/xs"
out=$(run PATH="$stub_path" STUB_STATE="$work/xs" GITHUB_ACTIONS=true GITHUB_ENV="$work/env" -- xcode --min-sdk 1)
contains "$out" "rc=0" && grep -q '^xcode-select -s /Applications/Xcode.*\.app/Contents/Developer$' "$work/xs/sudo.log" 2>/dev/null \
  || fail "xcode: on a runner, the Xcode it chose is selected system-wide" "$out" "$(cat "$work/xs/sudo.log" 2>/dev/null)"
contains "$out" "xcode-select reports: /Applications/Xcode" || fail "xcode: it says which Xcode the system now selects" "$out"

rm -rf "$work/xs" && mkdir -p "$work/xs"
out=$(run PATH="$stub_path" STUB_STATE="$work/xs" STUB_SUDO_FAILS=1 GITHUB_ACTIONS=true GITHUB_ENV="$work/env" -- xcode --min-sdk 1)
contains "$out" "rc=1" && contains "$out" "could not select" || fail "xcode: a refused xcode-select fails the step" "$out"

rm -rf "$work/xs" && mkdir -p "$work/xs"
out=$(run PATH="$stub_path" STUB_STATE="$work/xs" STUB_SELECT_LIES=1 GITHUB_ACTIONS=true GITHUB_ENV="$work/env" -- xcode --min-sdk 1)
contains "$out" "rc=1" && contains "$out" "but it reports" || fail "xcode: a selection that did not take fails the step" "$out"

# --release-only judges an Xcode by every name that leads to the app. Each Xcode here
# is a directory of its own whose Contents is the one installed release Xcode's, so
# they all report the same SDK, and without the option one late in glob order, all
# of them prereleases, wins the tie. The layouts are the runner image's (Xcode_27.3.app was a link to
# Xcode_27.3_Release_Candidate.app), the reverse of it (a plain-named app that only a
# link calls a beta), and a numbered RC. The release Xcode is found with the script
# itself, so the test and the script judge names by the same list.
out=$(run -- xcode --min-sdk 1 --release-only)
real_xcode=$(printf '%s\n' "$out" | sed -n 's|^.*using \(/.*\)/Contents/Developer (iOS SDK .*$|\1|p' | head -1)
if [ -z "$real_xcode" ]; then
  echo "skipped: --release-only needs an installed release Xcode with an iOS SDK"
else
  apps="$work/apps"
  mkdir -p "$apps"
  fake_xcode() { mkdir "$apps/$1" && ln -s "$real_xcode/Contents" "$apps/$1/Contents"; }
  fake_xcode Xcode_Release.app
  fake_xcode Xcode_Y_RC2.app
  fake_xcode Xcode_Z_Release_Candidate.app
  ln -s "$apps/Xcode_Z_Release_Candidate.app" "$apps/Xcode_Zz.app"
  fake_xcode Xcode_Zzz.app
  ln -s Xcode_Zzz.app "$apps/Xcode_Zzz_beta_3.app"
  rm -f "$work/env"
  out=$(run XCODE_APPLICATIONS_DIR="$apps" GITHUB_ENV="$work/env" -- xcode --min-sdk 1)
  contains "$out" "using $apps/Xcode_Z" || fail "xcode: without --release-only a prerelease can be chosen" "$out"
  rm -f "$work/env"
  out=$(run XCODE_APPLICATIONS_DIR="$apps" GITHUB_ENV="$work/env" -- xcode --min-sdk 1 --release-only)
  contains "$out" "rc=0" && contains "$out" "using $apps/Xcode_Release.app/" || fail "xcode: --release-only chooses the release Xcode" "$out"
  contains "$out" "Xcode_Z_Release_Candidate.app" && contains "$out" "Xcode_Zz.app" || fail "xcode: --release-only skips a Release Candidate and its plain alias" "$out"
  contains "$out" "Xcode_Zzz.app" && contains "$out" "Xcode_Zzz_beta_3.app" || fail "xcode: --release-only skips a plain-named app that a beta link leads to" "$out"
  contains "$out" "Xcode_Y_RC2.app" || fail "xcode: --release-only skips a numbered RC" "$out"
  grep -q "^DEVELOPER_DIR=$apps/Xcode_Release.app/Contents/Developer$" "$work/env" 2>/dev/null || fail "xcode: --release-only exports the release Xcode" "$(cat "$work/env" 2>/dev/null)"
  rm -rf "${apps:?}/Xcode_Release.app"
  out=$(run XCODE_APPLICATIONS_DIR="$apps" -- xcode --min-sdk 1 --release-only)
  contains "$out" "rc=1" && contains "$out" "skipped prerelease Xcodes" && contains "$out" "Xcode_Zzz_beta_3.app" \
    || fail "xcode: with only prereleases installed, --release-only fails and says what it skipped" "$out"
fi

# --- keychain ----------------------------------------------------------------

mkdir -p "$work/kc1"
rm -f "$work/env"
out=$(run_real RUNNER_TEMP="$work/kc1" GITHUB_ENV="$work/env" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 \
  APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Test Store Identity")
kc="$work/kc1/axon-signing.keychain-db"
contains "$out" "rc=0" && contains "$out" "signing keychain ready" || fail "keychain: imports and reports ready" "$out"
[ -f "$kc" ] || fail "keychain: the keychain file exists"
# Read a value out of the GITHUB_ENV file by variable name. The names are held in variables, and the
# value is only measured or compared, so no line here reads like an assignment to a password.
env_value() { awk -F= -v n="$1" '$1 == n { sub(/^[^=]*=/, ""); print; exit }' "$2"; }
kc_var=AXON_SIGNING_KEYCHAIN
pw_var=${kc_var}_PASSWORD
generated=$(env_value "$pw_var" "$work/env")
[ -n "$(env_value "$kc_var" "$work/env")" ] && [ "${#generated}" -ge 20 ] \
  || fail "keychain: both variables are exported, with a real password" "$(cut -d= -f1 "$work/env" 2>/dev/null)"
[ -n "$generated" ] && contains "$out" "$generated" && fail "keychain: the generated password is never printed" "$out"
contains "$out" "$testpw" && fail "keychain: the .p12 password is never printed" "$out"

# First in the search list, with every entry that was there kept, in order.
now=()
while IFS= read -r l; do [ -n "$l" ] && now+=("$l"); done <<EOF
$(security list-keychains -d user | sed -e 's/^ *"//' -e 's/"$//')
EOF
[ "$(cd "$(dirname "${now[0]}")" && pwd -P)/$(basename "${now[0]}")" = "$(cd "$work/kc1" && pwd -P)/axon-signing.keychain-db" ] || fail "keychain: it is first in the search list" "first: ${now[0]}"
for i in "${!saved_list[@]}"; do
  [ "${now[$((i + 1))]:-}" = "${saved_list[$i]}" ] || fail "keychain: existing search-list entry $i is kept, in order" "want: ${saved_list[$i]}" "got:  ${now[$((i + 1))]:-}"
done

# What the keychain holds is reported in a way that explains a missing identity: a
# self-signed test identity is not trusted, and the log says so, with the reason.
contains "$out" "identities in the signing keychain (certificate with its private key):" && contains "$out" '"Test Store Identity: Primary (TEAM1)"  NOT VALID (CSSMERR_TP_NOT_TRUSTED)' || fail "keychain: each identity is listed with whether it is valid, and why not" "$out"
contains "$out" "with no private key" && fail "keychain: no 'no private key' section when every certificate has its key" "$out"

# The trusted-application list of the imported key: every tool that signs.
trusted=$(security dump-keychain -a "$kc" 2>/dev/null | grep -o '/usr/bin/[a-z]*' | sort -u | tr '\n' ' ')
for tool in codesign productsign productbuild security; do
  contains "$trusted" "/usr/bin/$tool" || fail "keychain: the key trusts $tool" "trusted: $trusted"
done
restore_list

# An identity that shares its private key with another is not lost on import. First, that a
# plain import of this .p12 really does lose one, so the check below means something; if a
# future macOS stops doing that, say so and carry on.
security create-keychain -p "" "$work/plain.keychain-db" && security unlock-keychain -p "" "$work/plain.keychain-db"
security import "$work/shared.p12" -f pkcs12 -k "$work/plain.keychain-db" -P "$testpw" -T /usr/bin/security >/dev/null 2>&1
plain_count=$(security find-identity "$work/plain.keychain-db" 2>/dev/null | grep -o '"[^"]*"' | sort -u | wc -l | tr -d ' ')
if [ "$plain_count" -ge 2 ]; then
  echo "note: this macOS keeps both identities on a plain import, so the second import pass is not exercised here" >&2
fi
out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_shared_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Shared Dev" --require "Shared App")
contains "$out" "rc=0" && contains "$out" '"Shared Dev: One (TEAM1)"' && contains "$out" '"Shared App: Two (TEAM1)"' || fail "keychain: two identities that share a private key both survive the import (a plain import keeps $plain_count of 2)" "$out"
restore_list

# A certificate that arrived without its private key is called out apart from the
# identities, because "present but cannot sign" has a different fix from "absent".
out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_orphan_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Test Store Identity")
contains "$out" "certificates in the signing keychain with no private key (they cannot sign):" && contains "$out" '"Test Orphan: Certificate (TEAM1)"' || fail "keychain: a certificate with no private key is listed as one" "$out"
orphan_section=${out#*"with no private key"}
contains "${out%%"with no private key"*}" "Test Orphan" && fail "keychain: the certificate without a key is not listed among the identities" "$out"
contains "$orphan_section" "Test Store Identity" && fail "keychain: an identity that has its key is not listed as lacking one" "$out"
restore_list

# The listing is printed before the check that can fail, so a missing identity is
# explained in the same log.
out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_orphan_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Test Orphan: Certificate")
contains "$out" "rc=1" && contains "$out" "OUT<identities in the signing keychain" && contains "$out" '"Test Orphan: Certificate (TEAM1)"' && contains "$out" "no valid identity named 'Test Orphan: Certificate" || fail "keychain: when a required identity is a certificate with no key, the same log shows that" "$out"
restore_list

out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "No Such Identity|Test Store Identity")
contains "$out" "rc=0" || fail "keychain: --require accepts the alternative that is present" "$out"
restore_list
out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "No Such Identity|Nor This One")
contains "$out" "rc=1" && contains "$out" "no valid identity named 'No Such Identity|Nor This One" || fail "keychain: --require with no alternative present is an error naming them all" "$out"
restore_list
out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Test Store Identity" --require "Also Missing")
contains "$out" "rc=1" && contains "$out" "'Also Missing" || fail "keychain: every --require must be met, not just the first" "$out"
restore_list

out=$(run_real RUNNER_TEMP="$work/kc1" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "No Such Identity")
contains "$out" "rc=1" && contains "$out" "no valid identity named 'No Such Identity" || fail "keychain: a required identity that is absent is an error naming it" "$out"
restore_list

out=$(run_real RUNNER_TEMP="$work/kc1" APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$wrongpw" -- keychain)
contains "$out" "rc=1" && contains "$out" "APPLE_STORE_CERTIFICATES_PASSWORD" || fail "keychain: a wrong password names the secret to check" "$out"
contains "$out" "$wrongpw" && fail "keychain: the wrong password is not echoed" "$out"
restore_list

garbage=$(printf 'this is not a p12' | base64)
out=$(run_real RUNNER_TEMP="$work/kc1" APPLE_STORE_CERTIFICATES="$garbage" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain)
contains "$out" "rc=1" && contains "$out" "could not import" || fail "keychain: something that is not a .p12 is refused" "$out"
restore_list

out=$(run_real RUNNER_TEMP="$work/kc1" APPLE_STORE_CERTIFICATES="$(printf '\n')" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain)
contains "$out" "rc=1" || fail "keychain: an empty secret is refused" "$out"
restore_list

# A secret pasted from a base64 that wraps lines must work the same.
wrapped=$(base64 -i "$work/t.p12" | fold -w 64)
rm -f "$work/env"
out=$(run_real RUNNER_TEMP="$work/kc1" GITHUB_ENV="$work/env" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 APPLE_STORE_CERTIFICATES="$wrapped" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain --require "Test Store Identity")
contains "$out" "rc=0" || fail "keychain: wrapped base64 works" "$out"
restore_list

# --- profile -----------------------------------------------------------------

mkdir -p "$work/pr"
appstore=$(make_profile appstore.mobileprovision 'IsXcodeManaged=True')
out=$(run_real RUNNER_TEMP="$work/pr" GITHUB_ENV="$work/penv" IOS_APPSTORE_PROFILE="$appstore" PROVISIONING_PROFILES_DIRS="$profiles" -- \
  profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --bundle-id org.example.app --install --export-path SOME_PATH --export-uuid SOME_UUID)
contains "$out" "rc=0" && contains "$out" "(app-store)" && contains "$out" "installed as 11111111-2222-3333-4444-555555555555.mobileprovision" || fail "profile: a good App Store profile is accepted and installed" "$out"
contains "$out" "warning:" && fail "profile: an Xcode-managed App Store profile gets no warning" "$out"

for d in pd1 pd2; do
  [ -f "$work/$d/11111111-2222-3333-4444-555555555555.mobileprovision" ] || fail "profile: it is installed in every folder Xcode might read ($d), named by UUID"
done
grep -q '^SOME_PATH=.*IOS_APPSTORE_PROFILE\.mobileprovision$' "$work/penv" || fail "profile: the decoded path is exported when asked" "$(cat "$work/penv" 2>/dev/null)"
grep -q '^SOME_UUID=11111111-2222-3333-4444-555555555555$' "$work/penv" || fail "profile: validated UUID is exported for explicit signing" "$(cat "$work/penv" 2>/dev/null)"

manual_store=$(make_profile manual-store.mobileprovision 'IsXcodeManaged=False')
out=$(run_real RUNNER_TEMP="$work/manual" IOS_APPSTORE_PROFILE="$manual_store" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --manual-signing)
contains "$out" "rc=0" || fail "manual signing: accepts the manually managed profile" "$out"
out=$(run_real RUNNER_TEMP="$work/manual" IOS_APPSTORE_PROFILE="$appstore" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --manual-signing)
contains "$out" "rc=1" && contains "$out" "manually managed" && contains "$out" "Replace IOS_APPSTORE_PROFILE" || fail "manual signing: rejects a managed profile before export" "$out"

adhoc=$(make_profile adhoc.mobileprovision 'ProvisionedDevices=["A","B"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$adhoc" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store)
contains "$out" "rc=1" && contains "$out" "is a ad-hoc profile" && contains "$out" "not swapped" || fail "profile: an Ad Hoc profile in the App Store slot is refused as a likely swap, even when hand-made" "$out"
contains "$out" "iOS Team Provisioning Profile" && fail "profile: the swap is not reported as a missing development profile" "$out"
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$adhoc" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --bundle-id org.example.app)
contains "$out" "rc=1" && contains "$out" "an Xcode-managed profile" && ! contains "$out" "iOS Team Store Provisioning Profile" || fail "profile: with no --expect an Ad Hoc profile is not told to use the development or Store name" "$out"

dev=$(make_profile dev.mobileprovision 'Entitlements.get-task-allow=True' 'ProvisionedDevices=["A"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_DEVELOPMENT_PROFILE="$dev" -- profile IOS_DEVELOPMENT_PROFILE --ext mobileprovision --expect development)
contains "$out" "rc=1" && contains "$out" "not Xcode-managed" && contains "$out" "Test Profile" || fail "profile: a development profile made by hand is refused, and named" "$out"
contains "$out" 'iOS Team Provisioning Profile: <bundle id>' || fail "profile: with no --bundle-id the refusal says <bundle id>, not an empty name" "$out"
out=$(run_real RUNNER_TEMP="$work/pr" IOS_DEVELOPMENT_PROFILE="$dev" -- profile IOS_DEVELOPMENT_PROFILE --ext mobileprovision --expect development --bundle-id org.example.app)
contains "$out" "iOS Team Provisioning Profile: org.example.app" || fail "profile: with --bundle-id the refusal says which profile name to use" "$out"
handmade_store=$(make_profile handstore.mobileprovision)
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$handmade_store" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --bundle-id org.example.app)
contains "$out" "rc=1" && contains "$out" "not Xcode-managed" && contains "$out" "iOS Team Store Provisioning Profile: org.example.app" || fail "profile: a hand-made App Store profile is refused, naming the Store profile Xcode expects" "$out"
dev_managed=$(make_profile devmanaged.mobileprovision 'Entitlements.get-task-allow=True' 'ProvisionedDevices=["A"]' 'IsXcodeManaged=True')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_DEVELOPMENT_PROFILE="$dev_managed" -- profile IOS_DEVELOPMENT_PROFILE --ext mobileprovision --expect development --bundle-id org.example.app)
contains "$out" "rc=0" && contains "$out" "(development)" && ! contains "$out" "warning:" || fail "profile: an Xcode-managed development profile gets no warning" "$out"

out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$dev" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store)
contains "$out" "rc=1" && contains "$out" "is a development profile" || fail "profile: a hand-made development profile in the App Store slot is refused as a swap, not as a missing Store profile" "$out"
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$dev_managed" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store)
contains "$out" "rc=1" && contains "$out" "is a development profile" || fail "profile: a managed development profile in the App Store slot is refused" "$out"

out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$appstore" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --bundle-id org.other.app)
contains "$out" "rc=1" && contains "$out" "not for org.other.app" || fail "profile: a profile for another app is refused" "$out"

expired=$(make_profile expired.mobileprovision 'ExpirationDate=__import__("datetime").datetime(2020,1,1)' 'IsXcodeManaged=True')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$expired" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision)
contains "$out" "rc=1" && contains "$out" "expired on 2020-01-01" || fail "profile: an expired profile is refused" "$out"

out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$garbage" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision)
contains "$out" "rc=1" && contains "$out" "is not a provisioning profile" || fail "profile: something that is not a profile is refused" "$out"

mac=$(make_profile mac.provisionprofile 'Entitlements.com.apple.application-identifier="TEAM123456.org.example.app"' 'Platform=["OSX"]')
out=$(run_real RUNNER_TEMP="$work/pr" MAC_APPSTORE_PROFILE="$mac" -- profile MAC_APPSTORE_PROFILE --ext provisionprofile --expect app-store --bundle-id org.example.app)
contains "$out" "rc=0" && contains "$out" "(app-store)" || fail "profile: a macOS profile (com.apple.application-identifier) is read too" "$out"
contains "$out" "warning:" && fail "profile: a macOS profile is not warned about" "$out"


out=$(run_real RUNNER_TEMP="$work/pr" -- profile NOT_SET_AT_ALL --ext mobileprovision)
contains "$out" "rc=1" && contains "$out" "NOT_SET_AT_ALL is not set" || fail "profile: an unset variable is refused by name" "$out"
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$appstore" -- profile IOS_APPSTORE_PROFILE --ext zip)
contains "$out" "rc=1" && contains "$out" "--ext must be" || fail "profile: an unknown extension is refused" "$out"

# --- profile --entitlements --------------------------------------------------

# What the app asks for, in the shape of Entitlements.ios.plist: a group, Sign in with
# Apple, push, and keychain groups that use a variable and so must be ignored.
cat >"$work/app.entitlements" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.application-groups</key><array><string>group.org.example.app.sharing</string></array>
<key>keychain-access-groups</key><array><string>$(AppIdentifierPrefix)org.example.app</string></array>
<key>com.apple.developer.applesignin</key><array><string>Default</string></array>
<key>aps-environment</key><string>development</string>
</dict></plist>
PLIST
covered=$(make_profile covered.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.app.sharing"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' \
  'Entitlements.aps-environment="production"' \
  'Entitlements.keychain-access-groups=["TEAM123456.*"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$covered" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=0" || fail "profile --entitlements: a profile that carries everything the app asks for is accepted (push differs in value, keychain groups are ignored)" "$out"

nogroup=$(make_profile nogroup.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$nogroup" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "com.apple.security.application-groups" && contains "$out" "does not have what the target asks for" && contains "$out" "README.md" || fail "profile --entitlements: a profile with no App Groups is refused, naming the capability and the runbook" "$out"

wronggroup=$(make_profile wronggroup.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.other"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$wronggroup" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "group.org.example.app.sharing" || fail "profile --entitlements: a profile with a different group is refused, naming the missing one" "$out"

nokeychain=$(make_profile nokeychain.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.app.sharing"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$nokeychain" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "keychain-access-groups" || fail "profile --entitlements: a profile with no keychain-access-groups is refused" "$out"
otherteam=$(make_profile otherteam.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.app.sharing"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"' \
  'Entitlements.keychain-access-groups=["OTHERTEAM1.*"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$otherteam" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "TEAM123456.org.example.app" || fail "profile --entitlements: a keychain wildcard for another team does not cover the app's group, and the message shows it expanded" "$out"
prefixgroup=$(make_profile prefixgroup.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.*"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"' \
  'Entitlements.keychain-access-groups=["TEAM123456.org.example.app"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$prefixgroup" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=0" || fail "profile --entitlements: a 'prefix*' entry covers an item it is a prefix of, and an exact keychain entry covers its group" "$out"
lonestar=$(make_profile lonestar.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["*"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]' 'Entitlements.aps-environment="production"' \
  'Entitlements.keychain-access-groups=["TEAM123456.*"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$lonestar" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "group.org.example.app.sharing" || fail "profile --entitlements: a lone '*' covers nothing" "$out"

nopush=$(make_profile nopush.mobileprovision 'IsXcodeManaged=True' \
  'Entitlements.com.apple.security.application-groups=["group.org.example.app.sharing"]' \
  'Entitlements.com.apple.developer.applesignin=["Default"]')
out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$nopush" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --expect app-store --entitlements "$work/app.entitlements")
contains "$out" "rc=1" && contains "$out" "aps-environment" || fail "profile --entitlements: a scalar capability only has to be present, and its absence is refused" "$out"

out=$(run_real RUNNER_TEMP="$work/pr" IOS_APPSTORE_PROFILE="$covered" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --entitlements "$work/nothing.plist")
contains "$out" "rc=1" && contains "$out" "is not a file" || fail "profile --entitlements: a missing plist is an error, not a pass" "$out"

# --- explain -----------------------------------------------------------------

# The two logs are the real ones from the failures this was written for.
cat >"$work/cap.log" <<'LOG'
error: exportArchive No Accounts
error: exportArchive Provisioning profile "iOS Team Store Provisioning Profile: org.example.app" doesn't include the App Groups capability.
error: exportArchive Provisioning profile "iOS Team Store Provisioning Profile: org.example.app" doesn't support the group.org.example.app.sharing App Group.
** EXPORT FAILED **
LOG
out=$(run -- explain "$work/cap.log")
contains "$out" "rc=0" && contains "$out" "doesn't include the App Groups capability" && contains "$out" "made before that capability was enabled" && contains "$out" "IOS_APPSTORE_PROFILE" && contains "$out" "README.md" || fail "explain: a missing capability is explained, with the secrets to replace and the runbook" "$out"
contains "$out" "is not the cause" || fail "explain: it says No Accounts is not the cause when another error is listed" "$out"

cat >"$work/nf.log" <<'LOG'
error: exportArchive No Accounts
error: exportArchive No profiles for 'org.example.app' were found
LOG
out=$(run -- explain "$work/nf.log")
contains "$out" "rc=0" && contains "$out" "No profiles for 'org.example.app' were found" && contains "$out" "hand in the portal" || fail "explain: 'No profiles for' is explained as a lookup by Xcode's name" "$out"

printf 'error: exportArchive No Accounts\n' >"$work/acc.log"
out=$(run -- explain "$work/acc.log")
contains "$out" "rc=0" && contains "$out" "APPLE_API_KEY" || fail "explain: a lone No Accounts points at the missing Apple ID or API key" "$out"

cat >"$work/cert.log" <<'LOG'
error: exportArchive Provisioning profile "iOS Team Store Provisioning Profile: org.example.app" doesn't include signing certificate "Apple Distribution: Someone (TEAM123456)".
LOG
out=$(run -- explain "$work/cert.log")
contains "$out" "rc=0" && contains "$out" "does not list the distribution certificate" || fail "explain: a missing certificate is explained as a certificate problem" "$out"
contains "$out" "enabled on the App ID" && fail "explain: a missing certificate is not explained as a missing capability" "$out"

cat >"$work/mm.log" <<'LOG'
error: Provisioning profile "x" doesn't match the entitlements file's value for the aps-environment entitlement. (in target 'axon_iOS' from project 'axon')
LOG
out=$(run -- explain "$work/mm.log")
contains "$out" "rc=0" && contains "$out" "different value than the profile grants" || fail "explain: an entitlement value mismatch is explained" "$out"

printf "error: Xcode couldn't find any iOS App Development provisioning profiles matching 'org.example.app'\nerror: exportArchive No Accounts\n" >"$work/nodev.log"
out=$(run -- explain "$work/nodev.log")
contains "$out" "rc=0" && contains "$out" "IOS_DEVELOPMENT_PROFILE" && contains "$out" "The errors above are the cause" && ! contains "$out" "APPLE_API_KEY" || fail "explain: a missing development profile is explained, and No Accounts is not blamed on the API key" "$out"

out=$(run GITHUB_ACTIONS=true -- explain "$work/acc.log")
contains "$out" "rc=0" && contains "$out" "Install the signing credentials" && ! contains "$out" "APPLE_API_KEY, APPLE_API_ISSUER" || fail "explain: on a runner a lone No Accounts points at the installed profile names, not at an API key" "$out"

printf 'error: something unrelated\n' >"$work/other.log"
out=$(run -- explain "$work/other.log")
contains "$out" "rc=1" && ! contains "$out" "signing failed" || fail "explain: a log it does not recognise gets no made-up advice and a nonzero exit" "$out"
out=$(run -- explain "$work/does-not-exist.log")
contains "$out" "rc=1" && contains "$out" "needs the path of a build log" || fail "explain: a missing log is an error" "$out"

# --- list-profiles -----------------------------------------------------------

mkdir -p "$work/lp1" "$work/lp2" "$work/lp-empty" "$work/extra"
printf '%s' "$appstore" | $ossl base64 -d -A >"$work/lp1/store.mobileprovision"
printf '%s' "$dev" | $ossl base64 -d -A >"$work/lp1/dev.mobileprovision"
devm=$(make_profile devm.mobileprovision 'Entitlements.get-task-allow=True' 'ProvisionedDevices=["A"]' 'IsXcodeManaged=True')
printf '%s' "$devm" | $ossl base64 -d -A >"$work/lp1/devm.mobileprovision"
printf '%s' "$mac" | $ossl base64 -d -A >"$work/lp2/mac.provisionprofile"
other=$(make_profile other.mobileprovision 'Entitlements.application-identifier="TEAM123456.org.other.app"')
printf '%s' "$other" | $ossl base64 -d -A >"$work/lp2/other.mobileprovision"
printf '%s' "$adhoc" | $ossl base64 -d -A >"$work/extra/adhoc.mobileprovision"

out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp1:$work/lp2" -- list-profiles --bundle-id org.example.app)
contains "$out" "rc=0" && contains "$out" "$work/lp1/store.mobileprovision" && contains "$out" "$work/lp2/mac.provisionprofile" || fail "list-profiles: finds profiles in every folder" "$out"
contains "$out" "| app-store | iOS |" && contains "$out" "| development | iOS |" && contains "$out" "| app-store | OSX |" || fail "list-profiles: says the kind and the platform of each" "$out"
contains "$out" "| development | iOS | manual |" || fail "list-profiles: a profile made by hand is marked manual" "$out"
contains "$out" "| development | iOS | Xcode-managed |" || fail "list-profiles: an Xcode-managed profile is marked as such" "$out"

contains "$out" "other.mobileprovision" && fail "list-profiles: --bundle-id leaves out a profile for another app" "$out"
contains "$out" "no macOS profile" && fail "list-profiles: no hint about a missing macOS profile when one was listed" "$out"

# A Mac App Store profile is a downloaded file, not one Xcode installs, so when the
# folders searched hold only iOS profiles the output says where to look.
out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp1" -- list-profiles --bundle-id org.example.app)
contains "$out" "rc=0" && contains "$out" "note: no macOS profile (.provisionprofile) found" && contains "$out" "name the folder or file you saved it in" || fail "list-profiles: with only iOS profiles it says no macOS profile was found, and where to look" "$out"
contains "$out" "$work/lp1/store.mobileprovision" || fail "list-profiles: ...and still lists the iOS ones" "$out"

out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp1:$work/lp2" -- list-profiles)
contains "$out" "other.mobileprovision" || fail "list-profiles: without --bundle-id, every profile is listed" "$out"

out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp-empty" -- list-profiles "$work/extra" --bundle-id org.example.app)
contains "$out" "rc=0" && contains "$out" "$work/extra/adhoc.mobileprovision" && contains "$out" "| ad-hoc | iOS |" || fail "list-profiles: a folder named on the command line is searched too, and an Ad Hoc profile is called one" "$out"
out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp-empty" -- list-profiles "$work/lp1/store.mobileprovision")
contains "$out" "rc=0" && contains "$out" "$work/lp1/store.mobileprovision" || fail "list-profiles: a single file named on the command line is described" "$out"

out=$(run_real PROVISIONING_PROFILES_DIRS="$work/lp-empty" -- list-profiles --bundle-id org.example.app)
contains "$out" "rc=1" && contains "$out" "no provisioning profiles found for org.example.app" || fail "list-profiles: nothing found is an error that says so" "$out"
contains "$out" "note: no macOS profile" || fail "list-profiles: nothing found also carries the hint about a downloaded Mac profile" "$out"

# --- asc-key -----------------------------------------------------------------

$ossl ecparam -name prime256v1 -genkey -noout -out "$work/ec.pem" 2>/dev/null
$ossl pkcs8 -topk8 -nocrypt -in "$work/ec.pem" -out "$work/ec.p8" 2>/dev/null
key_text=$(cat "$work/ec.p8")
out=$(run RUNNER_TEMP="$work/pr" ASC_KEY_ID=ABCDE12345 ASC_PRIVATE_KEY="$key_text" -- asc-key)
kf="$work/home/.appstoreconnect/private_keys/AuthKey_ABCDE12345.p8"
contains "$out" "rc=0" && [ -f "$kf" ] || fail "asc-key: the key is written where altool looks" "$out"
[ "$(stat -f %Lp "$kf")" = "600" ] || fail "asc-key: the key file is readable by its owner only" "mode: $(stat -f %Lp "$kf")"
[ "$(cat "$kf")" = "$key_text" ] || fail "asc-key: the key is written unchanged"
contains "$out" "BEGIN" && fail "asc-key: the key is never printed" "$out"

out=$(run RUNNER_TEMP="$work/pr" ASC_KEY_ID=BADKEY0000 ASC_PRIVATE_KEY="not a key" -- asc-key)
contains "$out" "rc=1" && contains "$out" "is not a private key" && [ ! -f "$work/home/.appstoreconnect/private_keys/AuthKey_BADKEY0000.p8" ] || fail "asc-key: something that is not a key is refused and not left behind" "$out"
for badid in "abcde12345" "../../x" "AB CD" ""; do
  out=$(run RUNNER_TEMP="$work/pr" ASC_KEY_ID="$badid" ASC_PRIVATE_KEY="$key_text" -- asc-key)
  contains "$out" "rc=1" || fail "asc-key: key id '$badid' is refused (it becomes part of a path)" "$out"
done

# --- cleanup -----------------------------------------------------------------

rm -rf "$work/kc2"; mkdir -p "$work/kc2"
run_real RUNNER_TEMP="$work/kc2" SIGNING_KEYCHAIN_ACCEPT_UNTRUSTED=1 GITHUB_ENV="$work/env2" APPLE_STORE_CERTIFICATES="$p12_b64" APPLE_STORE_CERTIFICATES_PASSWORD="$testpw" -- keychain >/dev/null
restore_list
run_real RUNNER_TEMP="$work/kc2" IOS_APPSTORE_PROFILE="$appstore" PROVISIONING_PROFILES_DIRS="$profiles" -- profile IOS_APPSTORE_PROFILE --ext mobileprovision --install >/dev/null
run RUNNER_TEMP="$work/kc2" ASC_KEY_ID=CLEAN12345 ASC_PRIVATE_KEY="$key_text" -- asc-key >/dev/null
[ -f "$work/kc2/axon-signing.keychain-db" ] || fail "cleanup: precondition, the keychain exists"
out=$(run_real RUNNER_TEMP="$work/kc2" AXON_SIGNING_KEYCHAIN="$work/kc2/axon-signing.keychain-db" -- cleanup)
contains "$out" "rc=0" || fail "cleanup: succeeds" "$out"
[ ! -f "$work/kc2/axon-signing.keychain-db" ] || fail "cleanup: deletes the keychain"
for d in pd1 pd2; do
  [ ! -f "$work/$d/11111111-2222-3333-4444-555555555555.mobileprovision" ] || fail "cleanup: removes the profile it installed in $d"
done
[ ! -f "$work/home/.appstoreconnect/private_keys/AuthKey_CLEAN12345.p8" ] || fail "cleanup: removes the key it wrote"
out=$(run_real RUNNER_TEMP="$work/kc2" -- cleanup)
contains "$out" "rc=0" || fail "cleanup: running it again, with nothing to clean, still succeeds" "$out"

if [ "$failures" -ne 0 ]; then
  echo "$failures failed" >&2
  exit 1
fi
echo "all passed"
