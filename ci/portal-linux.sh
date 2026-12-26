#!/usr/bin/env bash
# Starts and stops screen sharing repeatedly against a mock of the desktop portal.
set -uo pipefail
cd "$(dirname "$0")/.."
export MOCK_PORTAL_HOLD=$(mktemp -u) NATIVECAST_DEBUG=1
run() {
  python3 ci/mock-portal.py &
  mock=$!
  sleep 0.7
  timeout 40 cargo test "$@" picker_opens_again -- --ignored --nocapture
  result=$?
  kill $mock
  return $result
}
export -f run
dbus-run-session -- bash -c 'run "$@"' _ "$@"
