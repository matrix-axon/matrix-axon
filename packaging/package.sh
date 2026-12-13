#!/bin/bash
# Build axon-server .deb and .rpm via nFPM.
# Usage: ARCH=amd64|arm64 packaging/package.sh [deb|rpm|all]
set -euo pipefail

root=$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)
export ARCH="${ARCH:-amd64}"
export AXON_SERVER_BIN="${AXON_SERVER_BIN:-"$root/target/release/axon-server"}"
exec "$root/packaging/nfpm-pack.sh" \
	"$root/packaging/nfpm.yaml" \
	"$AXON_SERVER_BIN" \
	"cargo build --release -p axon-server" \
	"$@"
