#!/usr/bin/env bash
# Runs every check there is for Linux and sums up what works, see ci/README.md.
# Usage: ci/all-linux.sh [--list] [--quick] [--no-gpu] [--only NAME,NAME]
set -uo pipefail
cd "$(dirname "$0")/.."
# The scripts use the program in here. A shared folder could hold one of another branch.
export CARGO_TARGET_DIR=$PWD/target
for v in $(compgen -e NATIVECAST_); do unset "$v"; done
logs=$PWD/dist/test-logs
steps=() names=() needs=() limits=() groups=()
# step NAME GROUP SECONDS "PROGRAMS IT NEEDS" COMMAND
step() { names+=("$1"); groups+=("$2"); limits+=("$3"); needs+=("$4"); steps+=("$5"); }
step format  quick 60   ""                 "cargo fmt --check && cargo fmt --check --manifest-path web/client/Cargo.toml"
step lint    quick 900  ""                 "cargo clippy --release --locked --all-targets -- -D warnings"
step build   quick 900  ""                 "cargo build --release --locked"
step unit    quick 900  ""                 "cargo test --release --locked"
step web     quick 900  "wasm-bindgen clang npm" "web/build.sh && CC_wasm32_unknown_unknown=clang cargo clippy --release --locked --manifest-path web/client/Cargo.toml --target wasm32-unknown-unknown -- -D warnings"
step windows full  900  "x86_64-w64-mingw32-gcc" "cargo check --locked --tests --target x86_64-pc-windows-gnu"
step licenses full 120  ""                 "bash ci/licenses.sh"
step stream  full  400  "pipewire wireplumber xvfb-run magick" "bash ci/e2e-linux.sh"
step portal  full  180  "pipewire wireplumber python3" "bash ci/portal-linux.sh --release"
step links   full  180  "xvfb-run gio import update-desktop-database" "bash ci/links-linux.sh"
step relay   full  400  "docker node pipewire-pulse dbus-launch magick" "bash ci/web-linux.sh"
step gpu     full  90   "magick"           "bash ci/gpu-linux.sh"
step clipboard full 120 "sway wtype wl-copy grim" "bash ci/clipboard-linux.sh"
step remote  full  240  "sway wtype wl-copy wev" "bash ci/remote-linux.sh"

only= quick= no_gpu=
while [ $# -gt 0 ]; do
  case $1 in
    --list) printf '%s\n' "${names[@]}"; exit ;;
    --quick) quick=1 ;;
    --no-gpu) no_gpu=1 ;;
    --only) only=${2:?--only braucht Namen}; shift ;;
    *) sed -n '2,3s/^# //p' "$0"; exit 2 ;;
  esac
  shift
done
for n in ${only//,/ }; do
  [[ " ${names[*]} " == *" $n "* ]] || { echo "Unbekannt: $n. Es gibt: ${names[*]}" >&2; exit 2; }
done

mkdir -p "$logs"
# The app takes the encoders and decoders that are there, so it only gets those
# that work without the graphics card.
if [ -n "$no_gpu" ]; then
  plugins=$(mktemp -d)
  trap 'rm -rf "$plugins"' EXIT
  for f in "$(gst-inspect-1.0 coreelements | sed -n 's/^ *Filename *//p' | xargs dirname)"/*.so; do
    case ${f##*/} in
      libgstnvcodec.so|libgstva.so|libgstvaapi.so|libgstvulkan.so|libgstqsv.so|libgstamfcodec.so|libgstcuda*.so|libgstopengl.so) ;;
      *) ln -s "$f" "$plugins/" ;;
    esac
  done
  export GST_PLUGIN_SYSTEM_PATH=$plugins GST_REGISTRY=$plugins/registry.bin LIBGL_ALWAYS_SOFTWARE=1 BROWSER_NO_GPU=1
  for e in nvh264enc nvh264dec vah264enc vah264dec vulkanh264enc; do
    gst-inspect-1.0 --exists "$e" && { echo "FEHLER: $e benutzt noch die Grafikkarte"; exit 1; }
  done
  gst-inspect-1.0 --exists x264enc || gst-inspect-1.0 --exists openh264enc || { echo "FEHLER: kein Encoder ohne Grafikkarte"; exit 1; }
fi
echo "Stand: $(git log -1 --format='%h %s')$([ -z "$(git status --porcelain)" ] || echo ' und Änderungen, die nicht committet sind')"
failed=0
for i in "${!names[@]}"; do
  name=${names[$i]}
  [ -z "$only" ] || [[ ",$only," == *",$name,"* ]] || continue
  [ -z "$quick" ] || [ "${groups[$i]}" = quick ] || continue
  log=$logs/$name.txt
  if [ -n "$no_gpu" ] && [ "$name" = gpu ]; then
    printf '%-10s ÜBERSPRUNGEN  braucht die Grafikkarte\n' "$name"
    continue
  fi
  rm -f "$log"
  missing=
  for p in ${needs[$i]}; do command -v "$p" > /dev/null || missing+=" $p"; done
  if [ -n "$missing" ]; then
    printf '%-10s ÜBERSPRUNGEN  es fehlt:%s\n' "$name" "$missing"
    continue
  fi
  start=$SECONDS
  timeout --kill-after=20 "${limits[$i]}" bash -c "${steps[$i]}" > "$log" 2>&1 < /dev/null
  code=$?
  took=$((SECONDS - start))
  case $code in
    0) printf '%-10s OK            %4d s  %s\n' "$name" $took "$(grep -h '^OK' "$log" | tail -n 1)" ;;
    3) printf '%-10s BEKANNT       %4d s  %s\n' "$name" $took "$(grep -h '^BEKANNT' "$log" | tail -n 1)" ;;
    *) printf '%-10s FEHLER        %4d s  %s\n' "$name" $took "${log#"$PWD/"}"
       [ $code = 124 ] && echo "    abgebrochen nach ${limits[$i]} s"
       grep -hE '^FEHLER|^error|FAILED|panicked' "$log" | head -n 8 | sed 's/^/    /'
       failed=1 ;;
  esac
done
exit $failed
