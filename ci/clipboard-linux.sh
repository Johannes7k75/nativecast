#!/usr/bin/env bash
# Pastes a code into the real window and copies it back out, using the keyboard
# on an invisible Wayland desktop.
set -uo pipefail
cd "$(dirname "$0")/.."
bin=$PWD/target/release/nativecast
out=$PWD/dist/e2e
mkdir -p "$out"
export XDG_RUNTIME_DIR=$(mktemp -d)
chmod 700 "$XDG_RUNTIME_DIR"
export HOME=$XDG_RUNTIME_DIR LIBGL_ALWAYS_SOFTWARE=1 WAYLAND_DISPLAY=wayland-1
trap 'kill $(jobs -p) 2>/dev/null' EXIT

# A copy has no file capabilities, which containers refuse to run.
cp "$(command -v sway)" "$HOME/sway"
echo 'output HEADLESS-1 resolution 1280x800' > "$HOME/config"
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
  "$HOME/sway" -c "$HOME/config" > "$out/sway.txt" 2>&1 &
for _ in $(seq 50); do
  [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && break
  sleep 0.2
done

# Keeps a keyboard attached, so the window stays focused between key presses.
wtype -s 100000 &
NATIVECAST_CONFIG=$HOME/viewer "$bin" > "$out/clipboard.txt" 2>&1 &
sleep 4

code=nc1$(printf 'a%.0s' $(seq 77))
# Tab walks through the controls until a text field has the focus.
for _ in $(seq 20); do
  wl-copy "$code"
  wtype -k Tab
  sleep 0.3
  wtype -M ctrl v -m ctrl
  sleep 0.5
  wl-copy leer
  # Two texts in a row would be joined by a space, which clicks a focused button.
  wtype -M ctrl -k a -k c -m ctrl
  sleep 0.5
  if [ "$(timeout 3 wl-paste -n)" = "$code" ]; then
    grim "$out/clipboard.png"
    echo "OK: Code eingefügt und wieder kopiert"
    exit 0
  fi
done
grim "$out/clipboard.png"
echo "FEHLER: Einfügen oder Kopieren geht nicht"
tail -n 40 "$out/clipboard.txt" "$out/sway.txt"
exit 1
