#!/bin/bash
# Build axon-tui .deb and .rpm via nFPM.
# Usage: ARCH=amd64|arm64 packaging/package-tui.sh [deb|rpm|all]
set -euo pipefail

root=$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)
export ARCH="${ARCH:-amd64}"
export AXON_TUI_BIN="${AXON_TUI_BIN:-"$root/target/release/axon-tui"}"
exec "$root/packaging/nfpm-pack.sh" \
	"$root/packaging/nfpm-tui.yaml" \
	"$AXON_TUI_BIN" \
	"cargo build --release -p axon-tui" \
	"$@"
