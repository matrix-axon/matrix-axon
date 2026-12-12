#!/bin/bash
# Build axon-tui .deb and .rpm via nFPM.
# Usage: ARCH=amd64|arm64 packaging/package-tui.sh [deb|rpm|all]
set -euo pipefail

root=$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)
cd "$root"

format=${1:-all}
export ARCH="${ARCH:-amd64}"
export AXON_TUI_BIN="${AXON_TUI_BIN:-"$root/target/release/axon-tui"}"

if [ ! -x "$AXON_TUI_BIN" ]; then
	echo "missing binary: $AXON_TUI_BIN (cargo build --release -p axon-tui)" >&2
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
	nfpm package --config "$root/packaging/nfpm-tui.yaml" --packager "$1" --target "$out"
}

case $format in
	deb) pack deb ;;
	rpm) pack rpm ;;
	all)
		pack deb
		pack rpm
		;;
	*)
		echo "usage: $0 [deb|rpm|all]" >&2
		exit 1
		;;
esac

echo "wrote packages under $out"
