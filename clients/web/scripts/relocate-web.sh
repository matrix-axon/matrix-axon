#!/bin/sh
# Relocate a built web client to serve under a base path (ADR 0144 § 7).
#
#   relocate-web.sh <dist> <base>
#
# <dist> is a `pnpm build` output; <base> is the path it will be served at,
# such as /axon or /axon/ (the same thing). The bundle is relative, and its
# `index.html` carries one `<base href="/">`, which this replaces with the
# base's `<base href>` form (`<base href="/axon/">`). Nothing else changes.
#
# For a static host or the deploy/web container. The axon server does the same
# for the bundle it embeds, at startup, and needs no script.
#
# <base> is normalised by the rules of the server's `[server] base_path`:
# it must begin with /, one trailing slash is removed, and its segments must be
# non-empty, not . or .., and use only letters, digits and - . _ ~. Its first
# segment must not be a top-level name in <dist>, which a request for the real
# file would then be taken as prefixed. (The server checks its own routes too;
# this script sees only the bundle.)
#
# It refuses an `index.html` with no marker or more than one, so a bundle
# relocated once, or built without the marker, is never relocated wrongly.
# At / it changes nothing, but still checks the marker.
#
# Every rule is tested against tests/fixtures/base-path.json
# (src/relocate-web.test.ts).

set -eu

MARKER='<base href="/">'

fail() {
	echo "relocate-web.sh: $*" >&2
	exit 1
}

refuse_base() {
	echo "relocate-web.sh: base path \"$1\" $2" >&2
	exit 2
}

[ $# -eq 2 ] || {
	echo "usage: relocate-web.sh <dist> <base>" >&2
	exit 64
}
dist=$1
input=$2

# Normalise. The canonical form is / or segments with no trailing slash.
if [ "$input" = / ]; then
	canonical=/
else
	case $input in
	/*) ;;
	*) refuse_base "$input" "does not begin with /" ;;
	esac
	rest=${input#/}
	rest=${rest%/}
	canonical=/$rest
	remaining=$rest
	while :; do
		case $remaining in
		*/*)
			segment=${remaining%%/*}
			remaining=${remaining#*/}
			more=1
			;;
		*)
			segment=$remaining
			more=0
			;;
		esac
		case $segment in
		'') refuse_base "$input" "has an empty segment" ;;
		. | ..) refuse_base "$input" "has a dot segment (. or ..)" ;;
		esac
		if printf '%s' "$segment" | LC_ALL=C grep -q '[^A-Za-z0-9._~-]'; then
			refuse_base "$input" "contains a character other than letters, digits, and - . _ ~"
		fi
		[ "$more" -eq 1 ] || break
	done
fi

if [ "$canonical" = / ]; then
	href=/
else
	href=$canonical/
fi

index=$dist/index.html
[ -f "$index" ] || fail "$index not found: not a built web client"

markers=$(grep -o "$MARKER" "$index" | wc -l | tr -d ' ')
[ "$markers" -eq 1 ] ||
	fail "$index has $markers <base href=\"/\"> markers, not 1: not a fresh build, or already relocated"

if [ "$canonical" != / ]; then
	first=${canonical#/}
	first=${first%%/*}
	if [ -e "$dist/$first" ]; then
		refuse_base "$input" "starts with \"$first\", a name the bundle serves at its root"
	fi
	tmp=$index.relocate.$$
	trap 'rm -f "$tmp"' EXIT
	sed "s|$MARKER|<base href=\"$href\">|" "$index" >"$tmp"
	mv "$tmp" "$index"
	trap - EXIT
fi

# Exactly one <base href>, with exactly this value: `<base href="/axon">`
# (no slash) would resolve ./assets/ to /assets/, a blank page.
tags=$(grep -o '<base href="[^"]*">' "$index" | wc -l | tr -d ' ')
[ "$tags" -eq 1 ] || fail "$index has $tags <base href> tags after relocation, not 1"
grep -qF "<base href=\"$href\">" "$index" ||
	fail "$index does not carry <base href=\"$href\"> after relocation"

echo "relocate-web.sh: $dist serves at $href"
