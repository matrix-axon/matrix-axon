#!/bin/bash
# Pack a stub axon-tui and check the .deb/.rpm layout the release job publishes.
# nfpm and rpm must be on PATH. The stub is not a real binary; the workflow
# that builds the release binary is .github/workflows/package-tui.yml.
set -euo pipefail

root=$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)
cd "$root"

if ! command -v nfpm >/dev/null 2>&1; then
	echo "nfpm is not on PATH. Install https://github.com/goreleaser/nfpm/releases" >&2
	exit 1
fi
if ! command -v dpkg-deb >/dev/null 2>&1; then
	echo "dpkg-deb is not on PATH" >&2
	exit 1
fi
if ! command -v rpm >/dev/null 2>&1; then
	echo "rpm is not on PATH" >&2
	exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

printf '#!/bin/sh\nexit 0\n' >"$work/axon-tui"
chmod 0755 "$work/axon-tui"

if AXON_TUI_BIN="$work/missing" PACKAGING_OUT="$work/nope" packaging/package-tui.sh deb; then
	echo "package-tui.sh accepted a missing binary" >&2
	exit 1
fi

pack_arch() {
	arch=$1
	VERSION=9.9.9 ARCH="$arch" AXON_TUI_BIN="$work/axon-tui" PACKAGING_OUT="$work/out-$arch" \
		packaging/package-tui.sh all
}

pack_arch amd64
pack_arch arm64

deb=$work/out-amd64/axon-tui_9.9.9-1_amd64.deb
rpm=$work/out-amd64/axon-tui-9.9.9-1.x86_64.rpm
test -f "$deb"
test -f "$rpm"
test -f "$work/out-arm64/axon-tui_9.9.9-1_arm64.deb"
test -f "$work/out-arm64/axon-tui-9.9.9-1.aarch64.rpm"

test "$(dpkg-deb --field "$deb" Package)" = axon-tui
test "$(dpkg-deb --field "$deb" Version)" = 9.9.9-1
test "$(dpkg-deb --field "$deb" Architecture)" = amd64
test "$(dpkg-deb --field "$work/out-arm64/axon-tui_9.9.9-1_arm64.deb" Architecture)" = arm64

ctrl=$(dpkg-deb --ctrl-tarfile "$deb" | tar -t)
if printf '%s\n' "$ctrl" | grep -Eq '(^|/)(preinst|postinst|prerm|postrm)$'; then
	echo "axon-tui deb has maintainer scripts" >&2
	printf '%s\n' "$ctrl" >&2
	exit 1
fi

list=$(dpkg-deb --contents "$deb")
for path in \
	./usr/bin/axon-tui \
	./usr/share/man/man1/axon-tui.1 \
	./usr/share/doc/axon-tui/README.md \
	./usr/share/doc/axon-tui/LICENSE.md \
	./usr/share/doc/axon-tui/THIRDPARTY; do
	if ! printf '%s\n' "$list" | grep -Fq "$path"; then
		echo "missing $path" >&2
		printf '%s\n' "$list" >&2
		exit 1
	fi
done

depends=$(dpkg-deb --field "$deb" Depends 2>/dev/null || true)
case $depends in
*axon-server* | *postgresql*)
	echo "unexpected Depends: $depends" >&2
	exit 1
	;;
esac

# nFPM does not derive library dependencies; the glibc 2.35 floor is declared.
# Match the entry, not the whole field, so a later runtime dependency does not
# read as a wrong floor.
case $depends in
*'libc6 (>= 2.35)'*) ;;
*)
	echo "deb Depends lacks libc6 (>= 2.35): $depends" >&2
	exit 1
	;;
esac
rpm -qp --requires "$rpm" 2>/dev/null | grep -qx 'glibc >= 2.35'

rpm -qp --queryformat '%{NAME} %{VERSION} %{RELEASE} %{ARCH}\n' "$rpm" | grep -qx 'axon-tui 9.9.9 1 x86_64'
rpm -qp --list "$rpm" | grep -Fq /usr/bin/axon-tui
rpm -qp --queryformat '%{ARCH}\n' "$work/out-arm64/axon-tui-9.9.9-1.aarch64.rpm" | grep -qx aarch64

# The version-less names are what docs/install.md downloads from releases/latest.
for name in \
	"packaging/alias-release-asset.sh packages 'axon-tui_*_amd64.deb' axon-tui_amd64.deb" \
	"packaging/alias-release-asset.sh packages 'axon-tui_*_arm64.deb' axon-tui_arm64.deb" \
	"packaging/alias-release-asset.sh packages 'axon-tui-*.x86_64.rpm' axon-tui.x86_64.rpm" \
	"packaging/alias-release-asset.sh packages 'axon-tui-*.aarch64.rpm' axon-tui.aarch64.rpm"; do
	if ! grep -Fq "$name" .github/workflows/package-tui.yml; then
		echo "package-tui.yml is missing: $name" >&2
		exit 1
	fi
done
# These patterns are literal. The command substitutions belong to the docs.
# shellcheck disable=SC2016
grep -Fq 'axon-tui_$(dpkg --print-architecture).deb' docs/install.md
# shellcheck disable=SC2016
grep -Fq 'axon-tui.$(uname -m).rpm' docs/install.md

alias_dir=$work/alias
mkdir -p "$alias_dir"
echo one >"$alias_dir/axon-tui_9.9.9-1_amd64.deb"
packaging/alias-release-asset.sh "$alias_dir" 'axon-tui_*_amd64.deb' axon-tui_amd64.deb
cmp -s "$alias_dir/axon-tui_9.9.9-1_amd64.deb" "$alias_dir/axon-tui_amd64.deb"
echo two >"$alias_dir/axon-tui_9.9.8-1_amd64.deb"
if packaging/alias-release-asset.sh "$alias_dir" 'axon-tui_*_amd64.deb' axon-tui_amd64.deb; then
	echo "alias script accepted two matches" >&2
	exit 1
fi
if packaging/alias-release-asset.sh "$alias_dir" 'nope-*.deb' nope.deb; then
	echo "alias script accepted no match" >&2
	exit 1
fi

echo "package-tui-test: ok"
