#!/usr/bin/env bash
# Controls an invisible desktop with two monitors through a real connection.
# wev shows what the programs there receive.
set -uo pipefail
cd "$(dirname "$0")/.."
out=$PWD/dist/e2e
mkdir -p "$out"
tests=$PWD/$(cargo test --release --no-run 2>&1 | sed -n 's/.*Executable.*(\(.*\))$/\1/p')
export XDG_RUNTIME_DIR=$(mktemp -d)
chmod 700 "$XDG_RUNTIME_DIR"
export HOME=$XDG_RUNTIME_DIR LIBGL_ALWAYS_SOFTWARE=1 WAYLAND_DISPLAY=wayland-1
trap 'kill $(jobs -p) 2>/dev/null' EXIT

fail() {
  echo "FEHLER: $1"
  tail -n 60 "$out"/remote-*.txt
  exit 1
}

test_of() {
  timeout 60 "$tests" "$1" --ignored --nocapture > "$out/remote-$1.txt" 2>&1 && grep -q "1 passed" "$out/remote-$1.txt" || fail "$1"
}

# A copy has no file capabilities, which containers refuse to run.
cp "$(command -v sway)" "$HOME/sway"
cat > "$HOME/config" <<END
output HEADLESS-1 resolution 1280x800 position 0 0
output HEADLESS-2 resolution 1280x800 position 1280 0
default_border none
focus_follows_mouse no
END
WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=2 WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
  "$HOME/sway" -c "$HOME/config" > "$out/remote-sway.txt" 2>&1 &
for _ in $(seq 50); do
  [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && break
  sleep 0.2
done
export SWAYSOCK=$(ls "$XDG_RUNTIME_DIR"/sway-ipc.*.sock)

# The others have to take over the German layout from this one.
XKB_DEFAULT_LAYOUT=de "$tests" hold_a_keyboard --ignored > "$out/remote-keyboard.txt" 2>&1 &
sleep 1
for monitor in 2 1; do
  swaymsg -q focus output "HEADLESS-$monitor"
  stdbuf -oL wev > "$out/remote-wev-$monitor.txt" 2>&1 &
  sleep 1
done

test_of a_viewer_controls_the_desktop
cp "$out/remote-wev-1.txt" "$out/remote-first.txt"
test_of virtual_devices_reach_the_second_monitor
tail -n +$(($(wc -l < "$out/remote-first.txt") + 1)) "$out/remote-wev-1.txt" > "$out/remote-back.txt"
test_of the_clipboard_is_watched_and_written

# Without a compositor the portal is asked.
portal() {
  python3 ci/mock-portal.py > "$out/remote-portal.txt" 2>&1 &
  sleep 0.7
  WAYLAND_DISPLAY= test_of portal_devices_reach_the_second_monitor
  kill %1
}
export -f portal test_of fail
export out tests
dbus-run-session -- bash -c portal || exit 1

has() { grep -Eq "$2" "$out/remote-$1.txt" || fail "$1: $2 fehlt"; }
has first 'x, y: 32[01]\.[0-9]+, 400\.'
for button in 272 276 273; do
  for state in 1 0; do has first "button: $button .*state: $state"; done
done
has first 'axis: 0 \(vertical\), value: 15\.'
has first 'axis: 1 \(horizontal\), value: 15\.'
has first 'axis: 0 \(vertical\), value: -5\.'
has first "sym: z "
has first "utf8: '\?'"
has first "utf8: '€'"
[ "$(grep -c 'sym: Control_L' "$out/remote-first.txt")" -ge 2 ] || fail "Strg nicht losgelassen"
has wev-2 'x, y: 640\.[0-9]+, 400\.'
has wev-2 'button: 272 '
# Back to the first monitor. The button is released although its picture is gone.
has back 'x, y: 320\.[0-9]+, 200\.'
for state in 1 0; do has back "button: 273 .*state: $state"; done
grep -q 'button: 274' "$out/remote-back.txt" && fail "Klick ohne Bild"
has portal 'NotifyPointerMotionAbsolute 51 1280\.0 360\.0'
has portal 'NotifyPointerMotionAbsolute 50 960\.0 540\.0'
has portal 'NotifyPointerButton 273 1'
has portal 'NotifyPointerAxis 0\.0 15\.0'
has portal 'NotifyKeyboardKeycode 30 1'
[ "$(grep -c 'session closed' "$out/remote-portal.txt")" -eq 2 ] || fail "Portal-Sitzung bleibt offen"
echo "OK: Maus, Tastatur und Zwischenablage kommen an"
