#!/bin/sh
# Starts the web server, and with STATS_PASSWORD also the page about the relay.
set -eu
if [ -n "${STATS_PASSWORD:-}" ]; then
  STATS_HASH=$(caddy hash-password --plaintext "$STATS_PASSWORD")
  export STATS=on STATS_HASH
  record-stats.sh &
fi
unset STATS_PASSWORD
exec "$@"
