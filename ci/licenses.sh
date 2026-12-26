#!/usr/bin/env bash
# Collects the licence texts of all linked libraries for the release.
set -euo pipefail
cd "$(dirname "$0")/.."
out=$PWD/dist/THIRD-PARTY-LICENSES.txt
registry=$(echo "${CARGO_HOME:-$HOME/.cargo}"/registry/src/index.crates.io-*)
mkdir -p dist
declare -A file users
missing=
cargo fetch --locked --manifest-path web/client/Cargo.toml

while IFS='|' read -r crate spdx; do
  dir=$registry/${crate/ v/-}
  [ -d "$dir" ] || { echo "Quelltext fehlt: $crate"; exit 1; }
  found=
  while IFS= read -r -d '' f; do
    hash=$(tr -d '\r' < "$f" | sha256sum | cut -d' ' -f1)
    file[$hash]=$f
    [[ "${users[$hash]:-}" == *"$crate ($spdx)"* ]] || users[$hash]+="  $crate ($spdx)"$'\n'
    found=1
  done < <(find "$dir" -maxdepth 3 -type f \
    \( -iname 'licen[sc]e*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'ofl*' -o -iname 'ufl*' \) \
    ! -name '*.rs' -print0)
  [ -n "$found" ] || missing+="  $crate ($spdx)"$'\n'
done < <(
  {
    for target in x86_64-pc-windows-msvc x86_64-unknown-linux-gnu; do
      cargo tree --locked -e normal --target "$target" --prefix none --no-dedupe -f '{p}|{l}'
    done
    cargo tree --locked -e normal --manifest-path web/client/Cargo.toml --target wasm32-unknown-unknown --prefix none --no-dedupe -f '{p}|{l}'
  } | sed 's/ (proc-macro)//' | grep -vE '^nativecast(-web)? ' | sort -u
)

{
  echo "nativecast contains the following libraries."
  for hash in $(for h in "${!file[@]}"; do echo "${users[$h]%%$'\n'*}|$h"; done | sort | sed 's/.*|//'); do
    printf '\n%s\n%s%s\n\n' "$(printf '=%.0s' {1..78})" "${users[$hash]}" "$(printf -- '-%.0s' {1..78})"
    tr -d '\r' < "${file[$hash]}"
  done
  printf '\n%s\nThese packages state their licence but include no text:\n%s' "$(printf '=%.0s' {1..78})" "$missing"
} > "$out"
echo "OK: ${#file[@]} Lizenztexte, $(wc -c < "$out") Bytes"
