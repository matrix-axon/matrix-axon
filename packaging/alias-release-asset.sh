#!/bin/bash
# Copy exactly one packaged file to a version-less release name.
# package.yml and package-tui.yml both call this so releases/latest/download
# can use a stable URL. Zero matches or two matches is an error: a glob that
# quietly picks one would publish the wrong file.
# Usage: packaging/alias-release-asset.sh <dir> <pattern> <target>
set -euo pipefail

if [ "$#" -ne 3 ]; then
	echo "usage: $0 <dir> <pattern> <target>" >&2
	exit 1
fi

dir=$1
pattern=$2
target=$3

# The glob is the point: the version is whatever this tag built.
# shellcheck disable=SC2086
set -- "$dir"/$pattern
if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
	echo "::error::expected exactly one package matching $pattern, found: $*" >&2
	exit 1
fi
cp "$1" "$dir/$target"
