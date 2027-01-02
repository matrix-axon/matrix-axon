#!/usr/bin/env bash
#
# End-to-end test for ADR 0156 step 2: creating, editing and enabling image
# packs, against a real Synapse (the `integration` compose profile).
#
# Two users of one axon share a room where both may change packs. The scenarios,
# in scripts/lib/image-pack-test.py, are the ones the ADR names: edits at once by
# both of them, a retried create, a second pack of the user's own before its
# room has synced, that room shared or left from another client, a lost
# `createRoom` response for the room that replaces it, a pack at the image
# limit, and a read straight after enabling. A small proxy between axon and
# Synapse loses the response. It also holds the last create between writing the
# pack and enabling it, when axon is killed; a retry after the restart has to
# finish the job.
#
# Configuration via env vars (all have defaults):
#
#   POSTGRES_PORT   host port for the compose Postgres        (default 5432)
#   SYNAPSE_PORT    host port for Synapse                     (default 8008)
#   PROXY_PORT      port for the fault-injecting proxy        (default 18090)
#   AXON_PORT       axon's own port                           (default 18080)
#   TIMEOUT         seconds to wait for each condition        (default 90)
#   KEEP_UP=1       leave containers and the database up at the end
#   AXON_BIN        test this prebuilt axon-server instead of building one
#
set -euo pipefail

POSTGRES_PORT=${POSTGRES_PORT:-5432}
SYNAPSE_PORT=${SYNAPSE_PORT:-8008}
PROXY_PORT=${PROXY_PORT:-18090}
TIMEOUT=${TIMEOUT:-90}
KEEP_UP=${KEEP_UP:-0}

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# shellcheck source=lib/synapse-itest.sh
. "${REPO_ROOT}/scripts/lib/synapse-itest.sh"
DRIVER="${REPO_ROOT}/scripts/lib/image-pack-test.py"

itest_up

if [ -z "${AXON_BIN:-}" ]; then
    log "Building axon-server"
    cargo build -p axon-server
    AXON_BIN="${REPO_ROOT}/target/debug/axon-server"
fi
[ -x "$AXON_BIN" ] || die "axon binary not found at $AXON_BIN"
info "testing $("$AXON_BIN" --version)"

RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/axon-imagepacks.XXXXXX")"
ITEST_DB="axon_imagepacks_$$"
export DATABASE_URL="postgres://axon:axon@127.0.0.1:${POSTGRES_PORT}/${ITEST_DB}"
PROXY_PID=""

cleanup() {
    local code=$?
    stop_axon
    [ -z "$PROXY_PID" ] || kill "$PROXY_PID" 2>/dev/null || true
    if [ "$KEEP_UP" != "1" ]; then
        rm -rf "$RUN_DIR" 2>/dev/null || true
        drop_db "$ITEST_DB"
        log "Tearing down containers (KEEP_UP=1 to keep them)"
        dc down >/dev/null 2>&1 || true
    else
        info "kept run state under ${RUN_DIR}"
    fi
    exit "$code"
}
trap cleanup EXIT

recreate_db "$ITEST_DB"

log "Starting the proxy"
# axon logs in through the proxy, so everything it asks of Synapse crosses it.
export HS_DIRECT_URL="$HS_URL"
export PROXY_URL="http://127.0.0.1:${PROXY_PORT}"
HS_URL="$PROXY_URL"
python3 "$DRIVER" proxy "$PROXY_PORT" "$SYNAPSE_PORT" &
PROXY_PID=$!
proxy_up() { curl -fsS "${PROXY_URL}/_matrix/client/versions" >/dev/null 2>&1 && echo 1 || echo 0; }
wait_until "the proxy answers" -eq 1 proxy_up

log "Starting axon with two users"
run_axon
wait_for_axon_http
AXON_TOKEN="$(issue_bearer_token)"
export AXON_TOKEN AXON_BASE_URL TIMEOUT
export ITEST_PASSWORD="image-pack-password"
STATE="${RUN_DIR}/state.json"
declare -A ACCOUNT
for person in alice bob; do
    register_user "${person}-$$" "$ITEST_PASSWORD" || die "could not register ${person}"
    ACCOUNT[$person]="$(login_axon "$AXON_TOKEN" "@${person}-$$:localhost" "$ITEST_PASSWORD")"
done
printf '{"alice":"%s","bob":"%s","alice_user":"alice-%s","bob_user":"bob-%s"}' \
    "${ACCOUNT[alice]}" "${ACCOUNT[bob]}" "$$" "$$" >"$STATE"

fail() {
    info "----- warnings in axon.log -----"
    grep -E ' (WARN|ERROR) ' "${RUN_DIR}/axon.log" | tail -30 >&2 || true
    die "$1"
}

log "Creating, editing and enabling packs"
python3 "$DRIVER" before "$STATE" || fail "a scenario failed"

log "Killing axon between creating a pack and enabling it"
kill -9 "$AXON_PID"
stop_axon
run_axon
wait_for_axon_http
python3 "$DRIVER" after "$STATE" || fail "the retry after the restart failed"

log "PASS"
