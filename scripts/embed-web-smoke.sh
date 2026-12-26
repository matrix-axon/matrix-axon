#!/usr/bin/env bash
# Boot an axon-server built with `--features embed-web` and check, over real
# HTTP, that it serves the bundle it was built from under the ADR 0116 rules.
#
# Usage: DATABASE_URL=postgres://... scripts/embed-web-smoke.sh <binary> <dist>
#
# The server listens on 127.0.0.1:18473; set AXON_SMOKE_PORT for another port.
#
# With AXON_SERVER__BASE_PATH set (/axon/, say), the server gets that value too,
# and every check runs under the path (ADR 0144): the index must be the bundle's
# own relocated by clients/web/scripts/relocate-web.sh, which is how a static
# host would relocate it, and every other file must be the bundle's byte for
# byte. The prefix must be matched by whole segments, /healthz must still answer
# at the root, and the API must answer with and without the prefix.
#
# DATABASE_URL must name an empty throwaway database the role can create
# pgcrypto in. Sync state, search index and media go to a temp directory, and
# the server gets an explicit --config, so no platform or system config file
# and no real data directory is read or written.
#
# What unit tests cannot say and this can: that the binary carries *this*
# bundle, byte for byte, and that every kind of file Vite emitted gets a real
# content type. Responses carry `nosniff`, so a new extension that fell through
# to application/octet-stream would not load in a browser.
set -euo pipefail

if [ "$#" -ne 2 ] || [ -z "${DATABASE_URL:-}" ]; then
	echo "usage: DATABASE_URL=postgres://... $0 <axon-server binary> <dist directory>" >&2
	exit 2
fi
bin=$1
# No trailing slash: URL paths below are file paths with this prefix removed.
dist=${2%/}
# Not PORT, which dev shells and hosting wrappers set for their own reasons.
port=${AXON_SMOKE_PORT:-18473}
base="http://127.0.0.1:$port"

# Something already listening would pass the readiness check below in the
# server's place, and every later check would be against the wrong process.
if curl -sS -o /dev/null --max-time 2 "$base/healthz" 2>/dev/null; then
	echo "something already answers on $base; set AXON_SMOKE_PORT to a free port" >&2
	exit 1
fi

work=$(mktemp -d)
server_pid=
cleanup() {
	if [ -n "$server_pid" ]; then
		kill "$server_pid" 2>/dev/null || true
		wait "$server_pid" 2>/dev/null || true
	fi
	rm -rf "$work"
}
trap cleanup EXIT

# What each file must be. At the root that is dist itself: relocate-web.sh
# changes nothing there, but still checks the marker.
base_path=${AXON_SERVER__BASE_PATH:-/}
expected=$work/expected
cp -R "$dist" "$expected"
"$(dirname "$0")/../clients/web/scripts/relocate-web.sh" "$expected" "$base_path" >/dev/null
href=$(sed -n 's|.*<base href="\([^"]*\)">.*|\1|p' "$expected/index.html")
# The prefix every URL below carries: empty at the root, /axon under /axon/.
prefix=${href%/}

cat >"$work/config.toml" <<TOML
[server]
host = "127.0.0.1"
port = $port

[database]
url = "$DATABASE_URL"

[sync]
store_key = "embed-web-smoke-throwaway-key"
data_dir = "$work/sync"

[search]
index_path = "$work/search"

[media]
cache_dir = "$work/media"
uploads_dir = "$work/uploads"
TOML

# Config comes from the file alone: an AXON_* or DATABASE_URL in the caller's
# environment would outrank it.
# The base path is the one exception, passed on as the variable it came in as,
# so that its trailing slash is the server's to normalise.
server_env=(PATH="$PATH" HOME="$work")
if [ -n "${AXON_SERVER__BASE_PATH:-}" ]; then
	server_env+=(AXON_SERVER__BASE_PATH="$AXON_SERVER__BASE_PATH")
fi
env -i "${server_env[@]}" "$bin" --config "$work/config.toml" >"$work/server.log" 2>&1 &
server_pid=$!

fail() {
	echo "FAIL: $*" >&2
	echo "--- server log ---" >&2
	tail -n 40 "$work/server.log" >&2 || true
	exit 1
}

ready=0
for _ in $(seq 1 60); do
	if curl -fsS "$base/healthz" >/dev/null 2>&1; then
		ready=1
		break
	fi
	kill -0 "$server_pid" 2>/dev/null || fail "the server exited before it was ready"
	sleep 1
done
[ "$ready" = 1 ] || fail "the server did not answer /healthz within 60s"

# header <name> <url> [curl args]: one response header, lowercased name.
# awk reads to the end instead of stopping at the match: tr may still be
# writing, and under pipefail its broken pipe would end the script.
header() {
	name=$1
	shift
	curl -sS -o /dev/null -D - "$@" | tr -d '\r' |
		awk -v n="$name" 'BEGIN { FS = ": " } tolower($1) == n && !found { sub(/^[^:]*: /, ""); print; found = 1 }'
}
status() {
	curl -sS -o /dev/null -w '%{http_code}' "$@"
}

grep -q "web client served at http://[^ ]*$href\$" "$work/server.log" || fail "the startup log does not say the web client is served at $href"

# Every file in the bundle: served as itself, with a real type and the right
# cache rule for where it lives. Dotfiles and symlinks are not part of it: the
# build script leaves them out (crates/axon-api/build.rs).
files=0
while IFS= read -r file; do
	path=${file#"$dist"}
	files=$((files + 1))
	url=$base$prefix$path
	[ "$(status "$url")" = 200 ] || fail "$prefix$path is not 200"
	curl -sS "$url" | cmp -s - "$expected$path" || fail "$prefix$path does not match the file in dist${prefix:+, relocated to $href}"
	type=$(header content-type "$url")
	case $type in
	"" | application/octet-stream*) fail "$path has content type '$type'; add its extension to content_type() in crates/axon-api/src/web.rs" ;;
	esac
	cache=$(header cache-control "$url")
	case $path in
	/assets/*) [ "$cache" = "public, max-age=31536000, immutable" ] || fail "$path cache-control is '$cache'" ;;
	*) [ "$cache" = "no-cache" ] || fail "$path cache-control is '$cache'" ;;
	esac
done < <(find "$dist" -mindepth 1 -name '.*' -prune -o -type f -print | sort)
[ "$files" -gt 0 ] || fail "no files under $dist"

# Client-side routes fall back to index.html, under the base as at the root.
# The bare base, with no trailing slash, is the base.
routes="/ /rooms/anything /oauth/callback"
[ -z "$prefix" ] || routes="$routes $prefix $prefix/ $prefix/rooms/anything $prefix/oauth/callback"
for path in $routes; do
	curl -sS "$base$path" | cmp -s - "$expected/index.html" || fail "$path is not index.html${prefix:+ relocated to $href}"
done

# A chunk this build does not have is an uncacheable 404 (ADR 0087).
[ "$(status "$base$prefix/assets/index-00000000.js")" = 404 ] || fail "a missing asset is not 404"
[ "$(header cache-control "$base$prefix/assets/index-00000000.js")" = "no-store" ] || fail "a missing asset is cacheable"

# Revalidation.
etag=$(header etag "$base$prefix/version.json")
[ -n "$etag" ] || fail "version.json has no ETag"
[ "$(status -H "If-None-Match: $etag" "$base$prefix/version.json")" = 304 ] || fail "a matching If-None-Match is not 304"

# Compression is negotiated for the bundle as it is for JSON.
[ "$(header content-encoding -H 'Accept-Encoding: gzip' "$base$prefix/")" = gzip ] || fail "index.html is not gzip-encoded on request"

# The API keeps every path that is its own, with the prefix and without it.
# The word list is "/axon" then "" under a prefix, and only "" at the root:
# ${prefix:+""} is left unquoted so that it expands to one empty word when
# there is a prefix and to no word at all when there is none.
for p in "$prefix" ${prefix:+""}; do
	[ "$(status "$base$p/v1/accounts")" = 401 ] || fail "$p/v1/accounts without a token is not 401"
	[ "$(status "$base$p/v1/not-a-route")" = 401 ] || fail "an unknown $p/v1 path fell through to the web client"
	[ "$(status "$base$p/healthz")" = 200 ] || fail "$p/healthz is not 200"
	[ "$(status -X POST "$base$p/")" = 405 ] || fail "POST $p/ is not 405"
done

# The prefix is matched by whole segments: /axonx/v1/... is not the API.
if [ -n "$prefix" ]; then
	[ "$(status "$base${prefix}x/v1/accounts")" != 401 ] || fail "${prefix}x/ was taken as $prefix/"
fi

echo "ok: $files bundle files served correctly by $bin at $href"
