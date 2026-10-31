#!/usr/bin/env bash
# Build the browser wallet (crates/wallet-wasm) into a wasm-bindgen package.
#
#   scripts/build-wasm.sh [out-dir]      # default: target/pkg
#
# Needs: the wasm32-unknown-unknown target and a clang that targets wasm32
# plus libc headers for the C dependencies (secp256k1-sys, blake2b). With Nix
# those are provided below; elsewhere set CC_wasm32_unknown_unknown and
# CFLAGS_wasm32_unknown_unknown yourself. wasm-bindgen-cli must match the
# wasm-bindgen version in Cargo.lock exactly, so the script installs that
# version with `cargo install` when the one in Cargo's bin directory differs.
#
# Without Nix, Homebrew's llvm and wasi-libc do: the wasip1 headers insist on
# `__wasi__`, which the unknown-unknown target does not define, so:
#   GLASS_WASM_ENV=1 CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang \
#   CFLAGS_wasm32_unknown_unknown="-isystem /opt/homebrew/opt/wasi-libc/share/wasi-sysroot/include/wasm32-wasip1 -D__wasi__=1" \
#   scripts/build-wasm.sh web/client/pkg
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:-target/pkg}

if command -v nix >/dev/null && [ -z "${IN_NIX_SHELL:-}" ] && [ -z "${GLASS_WASM_ENV:-}" ]; then
  WASI=$(nix build --no-link --print-out-paths 'nixpkgs#pkgsCross.wasi32.wasilibc.dev')
  exec nix shell nixpkgs#rustup nixpkgs#llvmPackages.clang-unwrapped nixpkgs#binaryen \
    -c env GLASS_WASM_ENV=1 \
      CC_wasm32_unknown_unknown="$(nix build --no-link --print-out-paths 'nixpkgs#llvmPackages.clang-unwrapped')/bin/clang" \
      CFLAGS_wasm32_unknown_unknown="-isystem $WASI/include/wasm32-wasip1" \
      "$0" "$OUT"
fi

WASM_BINDGEN_VERSION=$(cargo pkgid -p wasm-bindgen | sed 's/.*@//')
WASM_BINDGEN=${CARGO_HOME:-$HOME/.cargo}/bin/wasm-bindgen
if [ "$("$WASM_BINDGEN" --version 2>/dev/null)" != "wasm-bindgen $WASM_BINDGEN_VERSION" ]; then
  cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked
fi

cargo build -p glass-wallet-wasm --profile wasm-release --target wasm32-unknown-unknown --target-dir target/wasm
mkdir -p "$OUT"
"$WASM_BINDGEN" target/wasm/wasm32-unknown-unknown/wasm-release/glass_wallet_wasm.wasm \
  --out-dir "$OUT" --out-name glass_wallet --target web --no-typescript
if command -v wasm-opt >/dev/null; then
  wasm-opt -Oz -o "$OUT/glass_wallet_bg.wasm" "$OUT/glass_wallet_bg.wasm"
fi
ls -la "$OUT"
