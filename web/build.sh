#!/usr/bin/env bash
# Builds the web viewer into web/dist: plain files for any web server.
# Needs the Rust target wasm32-unknown-unknown, clang and wasm-bindgen.
set -euo pipefail
cd "$(dirname "$0")"
need=$(sed -n 's/^wasm-bindgen = "=\(.*\)"/\1/p' client/Cargo.toml)
have=$(wasm-bindgen --version 2>/dev/null | cut -d' ' -f2 || true)
if [ "$have" != "$need" ]; then
  echo "wasm-bindgen $need nötig, installiert ist: ${have:-keins}" >&2
  echo "cargo install wasm-bindgen-cli --version $need" >&2
  exit 1
fi
CC_wasm32_unknown_unknown=clang cargo build --release --locked --manifest-path client/Cargo.toml --target wasm32-unknown-unknown
rm -rf dist
mkdir dist
cp site/* dist/
target=${CARGO_TARGET_DIR:-client/target}
wasm-bindgen --target web --no-typescript --remove-name-section --remove-producers-section --out-dir dist/wasm "$target/wasm32-unknown-unknown/release/nativecast_web.wasm"
# Files that servers can deliver as they are.
find dist -type f \( -name '*.wasm' -o -name '*.js' -o -name '*.css' -o -name '*.html' \) -exec gzip -9 -k {} +
du -ch dist/wasm/*.wasm* | sed '$d'
