#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
unformatted="$("$(go env GOROOT)/bin/gofmt" -l .)"
if [[ -n "$unformatted" ]]; then
    printf 'Run gofmt -w in gateway/ for:\n%s\n' "$unformatted" >&2
    exit 1
fi
go vet -mod=readonly ./...
go test -mod=readonly -race -count=1 -timeout 60s ./...
