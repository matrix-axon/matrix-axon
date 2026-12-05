#!/bin/sh
# Start the web front door at the path in AXON_WEB_BASE_PATH (ADR 0144 § 7).
#
# The image keeps the built bundle untouched in /usr/share/axon-web. Each start
# copies it to /srv, relocates the copy to the base path with relocate-web.sh,
# and writes the Caddy snippet that deploy/web/Caddyfile imports ahead of its
# handlers. A restart with another value therefore moves the container, and no
# start ever finds a bundle relocated by the one before.
#
# Unset, empty or / serves at the root exactly as before: the bundle is not
# changed and the snippet is empty. /axon and /axon/ are the same base. A
# malformed value (axon, /a//b) is refused by relocate-web.sh, by the rules the
# server applies to [server] base_path, and the container exits.
set -eu

base=${AXON_WEB_BASE_PATH:-/}
bundle=/usr/share/axon-web
snippet=/etc/caddy/base-path.caddy

rm -rf /srv
cp -R "$bundle" /srv
relocate-web.sh /srv "$base"

# The relocated <base href> is the normalised base with a trailing slash:
# / at the root, /axon/ under /axon.
href=$(sed -n 's|.*<base href="\([^"]*\)">.*|\1|p' /srv/index.html)
prefix=${href%/}

if [ -z "$prefix" ]; then
	: >"$snippet"
else
	# Segment-aware, as the server is: /axon and /axon/x lose the prefix,
	# /axonx/y matches neither matcher and is left alone. Caddy runs `rewrite`
	# and `uri` before any `handle`, so every handler below sees the path as it
	# would be at the root.
	cat >"$snippet" <<CADDY
@axon_base_bare path $prefix
rewrite @axon_base_bare /
@axon_base_sub path $prefix/*
uri @axon_base_sub strip_prefix $prefix
CADDY
fi

exec "$@"
