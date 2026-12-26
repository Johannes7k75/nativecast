#!/usr/bin/env bash
# Starts and stops screen sharing repeatedly against a mock of the desktop portal,
# and changes the transmitted size of a moving picture from PipeWire.
set -uo pipefail
cd "$(dirname "$0")/.."
export MOCK_PORTAL_HOLD=$(mktemp -u) NATIVECAST_DEBUG=1
# Built before the directories change.
tests=$PWD/$(cargo test "$@" --no-run 2>&1 | sed -n 's/.*Executable.*(\(.*\))$/\1/p')
run() {
  python3 ci/mock-portal.py &
  mock=$!
  sleep 0.7
  timeout 40 "$tests" "$1" --ignored --nocapture
  result=$?
  kill $mock
  return $result
}
picture() {
  pipewire &
  sleep 1
  wireplumber > /dev/null 2>&1 &
  sleep 2
  gst-launch-1.0 -q videotestsrc is-live=true pattern=ball ! video/x-raw,format=BGRx,width=1280,height=720,framerate=20/1 \
    ! pipewiresink mode=provide stream-properties="p,node.name=screen,media.class=Video/Source" &
  sleep 2
  export MOCK_PORTAL_NODE=$(pw-cli info screen | sed -n 's/^\s*id: //p')
  GST_DEBUG_NO_COLOR=1 GST_DEBUG=pipewiresrc:4 GST_DEBUG_FILE=$XDG_RUNTIME_DIR/log.txt run size_changes_without
  result=$?
  # Every further one would be a reconnection, which can freeze the picture for seconds.
  formats=$(grep -c "set format" "$XDG_RUNTIME_DIR/log.txt")
  [ "$formats" = 1 ] || { echo "FEHLER: Aufnahme $formats-mal ausgehandelt"; result=1; }
  kill $(jobs -p)
  return $result
}
export -f run picture
export tests
dbus-run-session -- bash -c 'run picker_opens_again' || exit 1
export XDG_RUNTIME_DIR=$(mktemp -d)
chmod 700 "$XDG_RUNTIME_DIR"
dbus-run-session -- bash -c picture
