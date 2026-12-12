#!/bin/bash
# Build one nFPM config as a .deb and a .rpm.
# package.sh and package-tui.sh are the entry points. They export the
# variables the config expands, then call this.
# Usage: packaging/nfpm-pack.sh <config> <binary> <build-hint> [deb|rpm|all]
set -euo pipefail

if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
	echo "usage: $0 <config> <binary> <build-hint> [deb|rpm|all]" >&2
	exit 1
fi

config=$1
bin=$2
hint=$3
format=${4:-all}

root=$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)
cd "$root"

# The binary check comes before the version lookup. A missing binary must
# fail even when cargo or jq is absent, and a version-script failure must
# abort the script (a ${VERSION:-$(...)} expansion would not).
if [ ! -x "$bin" ]; then
	echo "missing binary: $bin ($hint)" >&2
	exit 1
fi

if ! command -v nfpm >/dev/null 2>&1; then
	echo "nfpm is not on PATH. Install https://github.com/goreleaser/nfpm/releases" >&2
	exit 1
fi

if [ -z "${VERSION:-}" ]; then
	VERSION=$("$root/scripts/release-version.sh" print)
fi
export VERSION

out=${PACKAGING_OUT:-"$root/target/nfpm"}
mkdir -p "$out"

pack() {
	nfpm package --config "$config" --packager "$1" --target "$out"
}

case $format in
	deb) pack deb ;;
	rpm) pack rpm ;;
	all)
		pack deb
		pack rpm
		;;
	*)
		echo "usage: $0 <config> <binary> <build-hint> [deb|rpm|all]" >&2
		exit 1
		;;
esac

echo "wrote packages under $out"
