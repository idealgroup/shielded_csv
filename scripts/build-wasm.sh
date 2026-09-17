#!/usr/bin/env bash
# Build the browser wallet (crates/wallet-wasm) into a wasm-bindgen package.
#
#   scripts/build-wasm.sh [out-dir]      # default: target/pkg
#
# Needs: the wasm32-unknown-unknown target, wasm-bindgen-cli matching the
# crate's pinned wasm-bindgen version, and a clang that targets wasm32 plus
# libc headers for the C dependencies (secp256k1-sys, blake2b). With Nix all
# of that is provided below; elsewhere set CC_wasm32_unknown_unknown and
# CFLAGS_wasm32_unknown_unknown yourself and run the two commands directly.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:-target/pkg}

if command -v nix >/dev/null && [ -z "${IN_NIX_SHELL:-}" ] && [ -z "${GLASS_WASM_ENV:-}" ]; then
  WASI=$(nix build --no-link --print-out-paths 'nixpkgs#pkgsCross.wasi32.wasilibc.dev')
  exec nix shell nixpkgs#rustup nixpkgs#llvmPackages.clang-unwrapped nixpkgs#wasm-bindgen-cli nixpkgs#binaryen \
    -c env GLASS_WASM_ENV=1 \
      CC_wasm32_unknown_unknown="$(nix build --no-link --print-out-paths 'nixpkgs#llvmPackages.clang-unwrapped')/bin/clang" \
      CFLAGS_wasm32_unknown_unknown="-isystem $WASI/include/wasm32-wasip1" \
      "$0" "$OUT"
fi

cargo build -p glass-wallet-wasm --release --target wasm32-unknown-unknown --target-dir target/wasm
mkdir -p "$OUT"
wasm-bindgen target/wasm/wasm32-unknown-unknown/release/glass_wallet_wasm.wasm \
  --out-dir "$OUT" --out-name glass_wallet --target web --no-typescript
if command -v wasm-opt >/dev/null; then
  wasm-opt -Oz -o "$OUT/glass_wallet_bg.wasm" "$OUT/glass_wallet_bg.wasm"
fi
ls -la "$OUT"
