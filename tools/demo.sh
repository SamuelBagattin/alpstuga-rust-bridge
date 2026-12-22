#!/bin/sh
# Read-only tour of a running bridge: /health, /api/v1/measurements, /metrics.
#
#   tools/demo.sh <bridge address>          e.g. tools/demo.sh 192.0.2.10
#
# Only GET requests: nothing is changed on the bridge or on the device. Needs curl;
# python3, if present, pretty-prints the JSON (otherwise it is shown on one line).
set -eu

if [ $# -ne 1 ]; then
    echo "usage: $0 <bridge address or host name>" >&2
    exit 2
fi
BRIDGE=$1

pretty() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -m json.tool
    else
        cat
        echo
    fi
}

step() {
    printf '\n$ %s\n' "$1"
}

step "curl -s http://$BRIDGE/health"
curl -s -m 5 "http://$BRIDGE/health" | pretty

step "curl -s http://$BRIDGE/api/v1/measurements"
curl -s -m 5 "http://$BRIDGE/api/v1/measurements" | pretty

step "curl -s http://$BRIDGE/metrics | grep -v '^#'"
curl -s -m 5 "http://$BRIDGE/metrics" | grep -v '^#'
