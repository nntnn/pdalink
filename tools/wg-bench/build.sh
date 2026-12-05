#!/bin/sh
# Run on b450m from its HDD4 mirror.
set -eu
cd "$(dirname "$0")"
go test -mod=readonly ./...
go vet -mod=readonly ./...
go build -mod=readonly -trimpath -o pdalink-wg-bench .
