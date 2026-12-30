#!/usr/bin/env bash
# Streams the test picture with the real graphics card. The other checks draw in
# software, so they would not notice if the picture of this computer stays black.
# Ends with 3 if GStreamer already fails without nativecast.
set -uo pipefail
cd "$(dirname "$0")/.."
bin=$PWD/target/release/nativecast
out=$PWD/dist/e2e/gpu
rm -rf "$out"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$tmp"' EXIT
unset LIBGL_ALWAYS_SOFTWARE
colors() { magick "$1" -resize 25% -colors 32 -unique-colors -format %w info: 2>/dev/null; }

NATIVECAST_CONFIG=$tmp/host "$bin" share --test-pattern --no-audio --seconds 30 > "$out/host.txt" 2>&1 &
for _ in $(seq 60); do
  code=$(sed -n 's/^Code: //p' "$out/host.txt")
  [ -n "$code" ] && break
  sleep 0.25
done
NATIVECAST_CONFIG=$tmp/viewer timeout 25 "$bin" watch "$code" --mute --seconds 8 --snapshot "$tmp/picture.ppm" > "$out/viewer.txt" 2>&1
magick "$tmp/picture.ppm" "$out/picture.png"
encoder=$(grep -o '\[.*\]' "$out/host.txt" | tail -n 1)
n=$(colors "$out/picture.png")
if [ "${n:-0}" -ge 7 ]; then
  echo "OK: Bild mit der Grafikkarte stimmt $encoder"
  exit 0
fi
echo "Bild ohne Inhalt: ${n:-0} Farben $encoder"
timeout 20 gst-launch-1.0 -q videotestsrc num-buffers=30 pattern=smpte ! video/x-raw,format=BGRx,width=1280,height=720 \
  ! glupload ! glcolorconvert ! "video/x-raw(memory:GLMemory),format=RGBA" ! gldownload ! videoconvert ! pngenc snapshot=false \
  ! multifilesink location="$tmp/gst.png" > "$out/gstreamer.txt" 2>&1
g=$(colors "$tmp/gst.png")
if [ "${g:-0}" -lt 7 ]; then
  echo "BEKANNT: GStreamer liefert hier auch ohne nativecast ein schwarzes Bild (${g:-0} Farben)."
  echo "Betrifft Bilder aus normalem Speicher. Ob echtes Bildschirmteilen stimmt, zeigt die Vorschau in der App."
  exit 3
fi
echo "FEHLER: GStreamer allein liefert ein Bild, nativecast nicht"
exit 1
