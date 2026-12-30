#!/usr/bin/env bash
# Builds the web viewer into web/dist: plain files for any web server.
# Needs the Rust target wasm32-unknown-unknown, clang, wasm-bindgen and Node.
set -euo pipefail
cd "$(dirname "$0")"
need=$(sed -n 's/^wasm-bindgen = "=\(.*\)"/\1/p' client/Cargo.toml)
have=$(wasm-bindgen --version 2>/dev/null | cut -d' ' -f2 || true)
if [ "$have" != "$need" ]; then
  echo "wasm-bindgen $need nötig, installiert ist: ${have:-keins}" >&2
  echo "make setup-web" >&2
  exit 1
fi
CC_wasm32_unknown_unknown=clang cargo build --release --locked --manifest-path client/Cargo.toml --target wasm32-unknown-unknown
target=${CARGO_TARGET_DIR:-client/target}
# Also writes the types that the page is checked against.
wasm-bindgen --target web --remove-name-section --remove-producers-section --out-dir client/pkg "$target/wasm32-unknown-unknown/release/nativecast_web.wasm"

[ node_modules/.package-lock.json -nt package-lock.json ] || npm ci --ignore-scripts --no-audit --no-fund
npm run --silent check
rm -rf dist
mkdir dist
npm run --silent bundle
cp -r site/* client/pkg/nativecast_web_bg.wasm dist/
# Files that servers can deliver as they are.
find dist -type f \( -name '*.wasm' -o -name '*.js' -o -name '*.css' -o -name '*.html' \) -exec gzip -9 -k {} +
