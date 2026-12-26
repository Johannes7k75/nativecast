#!/usr/bin/env bash
# Streams a test picture and test tones between two instances on this machine.
# Checks picture, frame rate, sound, and that Discord's sound is left out.
set -uo pipefail
cd "$(dirname "$0")/.."
bin=$PWD/target/release/nativecast
out=$PWD/dist/e2e
mkdir -p "$out"
export XDG_RUNTIME_DIR=$(mktemp -d)
chmod 700 "$XDG_RUNTIME_DIR"
export HOME=$XDG_RUNTIME_DIR LIBGL_ALWAYS_SOFTWARE=1

fail() {
  echo "FEHLER: $1"
  tail -n 40 "$out"/*.txt
  exit 1
}

# Plays a tone as the given application until killed.
tone() {
  pw-play -P "{ application.name = \"$1\" application.process.binary = \"$1\" node.name = \"$1\" }" "$XDG_RUNTIME_DIR/tone.wav" &
  tone_pid=$!
}

peaks() { grep -o 'Pegel [0-9.]*' "$out/$1" | tail -n 4 | cut -d' ' -f2; }

run() {
  gst-launch-1.0 -q audiotestsrc num-buffers=3000 volume=0.5 ! audio/x-raw,rate=48000,channels=2 ! wavenc ! filesink location="$XDG_RUNTIME_DIR/tone.wav"
  pipewire > "$out/pipewire.txt" 2>&1 &
  sleep 1
  wireplumber > "$out/wireplumber.txt" 2>&1 &
  sleep 2
  pw-cli create-node adapter '{ factory.name=support.null-audio-sink node.name=speaker media.class=Audio/Sink object.linger=true audio.position=[FL FR] }' || true
  sleep 1

  NATIVECAST_CONFIG=$HOME/host "$bin" share --test-pattern --seconds 60 > "$out/share.txt" 2>&1 &
  for _ in $(seq 50); do
    code=$(sed -n 's/^Code: //p' "$out/share.txt")
    [ -n "$code" ] && break
    sleep 0.2
  done
  [ -n "$code" ] || fail "kein Code"

  tone Firefox
  NATIVECAST_CONFIG=$HOME/viewer "$bin" watch "$code" --mute --seconds 14 --snapshot "$out/music.ppm" > "$out/watch-music.txt" 2>&1
  kill $tone_pid
  tone Discord
  (sleep 6; pw-link -l; pw-dump | grep -E '"(node.name|media.class|application.name|application.process.binary)"') > "$out/graph.txt" 2>&1 &
  NATIVECAST_CONFIG=$HOME/viewer "$bin" watch "$code" --mute --seconds 10 > "$out/watch-discord.txt" 2>&1

  # The real window, rendered in software.
  NATIVECAST_CONFIG=$HOME/viewer xvfb-run -a -s "-screen 0 1280x800x24" bash -c "
    '$bin' '$code' > '$out/window.txt' 2>&1 & sleep 9
    import -window root '$out/window.png'; kill %1"
  kill $tone_pid
}
export -f run tone fail peaks
export bin out
dbus-run-session -- bash -c run || exit 1

magick "$out/music.ppm" "$out/picture.png" && rm "$out/music.ppm"
cat "$out/share.txt" "$out/watch-music.txt" "$out/watch-discord.txt" "$out/window.txt"

fps=$(grep -o '[0-9.]* fps' "$out/watch-music.txt" | tail -n 1 | cut -d. -f1)
[ "${fps:-0}" -ge 50 ] || fail "nur ${fps:-0} fps"
[ "$(magick "$out/picture.png" -unique-colors -format %w info:)" -ge 7 ] || fail "Testbild fehlt"
awk 'BEGIN { m = 0 } { if ($1 > m) m = $1 } END { exit !(m > 0.2) }' <(peaks watch-music.txt) || fail "Musik fehlt im Stream"
awk 'BEGIN { m = 0 } { if ($1 > m) m = $1 } END { exit !(m < 0.01) }' <(peaks watch-discord.txt) || fail "Discord ist im Stream zu hören"
echo "OK: ${fps} fps, Musik übertragen, Discord ausgelassen"
