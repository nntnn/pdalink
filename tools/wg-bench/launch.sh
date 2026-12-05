#!/bin/sh
# Run on gs43vr with the registration controller connected to stdin and stdout.
set -eu
ulimit -c 0
[ "$#" -eq 1 ] || { echo "usage: $0 /path/to/pdalink-wg-bench" >&2; exit 2; }
route=$(ip -o -4 route get 192.168.49.1)
case "$route" in
    *' via '*) echo "WireGuard endpoint is not on-link" >&2; exit 1 ;;
    *' dev p2p-'*' src 192.168.49.'*) ;;
    *) echo "No Wi-Fi Direct pilot route to the WireGuard endpoint" >&2; exit 1 ;;
esac
exec timeout --signal=TERM --kill-after=3s 2h "$1"
