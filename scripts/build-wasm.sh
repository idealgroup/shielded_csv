#!/usr/bin/env bash
# Build the browser wallet and the stand-alone faucet wasm-bindgen packages.
#
#   scripts/build-wasm.sh [out-dir] [--test]      # default: target/pkg, production modules
#
# Needs: the wasm32-unknown-unknown target and a clang that targets wasm32
# plus libc headers for the C dependencies (secp256k1-sys, blake2b). The Rust
# toolchain, target included, is the one rust-toolchain.toml pins: rustup
# installs it, and the flake builds the same one. With Nix the repository's
# flake provides all of this (`nix develop`), and the script enters it by
# itself; elsewhere set CC_wasm32_unknown_unknown and
# CFLAGS_wasm32_unknown_unknown yourself. wasm-bindgen-cli must match the
# wasm-bindgen version in Cargo.lock exactly, so the script installs that
# version with `cargo install` when neither the one on PATH nor the one in
# Cargo's bin directory is it.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:-target/pkg}

if command -v nix >/dev/null && [ -z "${GLASS_WASM_ENV:-}" ]; then
  exec nix develop --extra-experimental-features 'nix-command flakes' . --command "$0" "$@"
fi

WASM_BINDGEN_VERSION=$(cargo pkgid -p wasm-bindgen | sed 's/.*@//')
WASM_BINDGEN=$(command -v wasm-bindgen || true)
if [ -z "$WASM_BINDGEN" ] || [ "$("$WASM_BINDGEN" --version 2>/dev/null)" != "wasm-bindgen $WASM_BINDGEN_VERSION" ]; then
  WASM_BINDGEN=${CARGO_HOME:-$HOME/.cargo}/bin/wasm-bindgen
  if [ "$("$WASM_BINDGEN" --version 2>/dev/null)" != "wasm-bindgen $WASM_BINDGEN_VERSION" ]; then
    cargo install wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" --locked
  fi
fi

case "${2:-}" in
  "") set -- ;;
  --test) set -- --features glass-wallet-wasm/testing,glass-faucet-wasm/testing ;;
  *) echo "usage: $0 [out-dir] [--test]" >&2; exit 1 ;;
esac
cargo build "$@" --locked -p glass-wallet-wasm -p glass-faucet-wasm --profile wasm-release --target wasm32-unknown-unknown --target-dir target/wasm
mkdir -p "$OUT"
"$WASM_BINDGEN" target/wasm/wasm32-unknown-unknown/wasm-release/glass_wallet_wasm.wasm \
  --out-dir "$OUT" --out-name glass_wallet --target web --no-typescript
"$WASM_BINDGEN" target/wasm/wasm32-unknown-unknown/wasm-release/glass_faucet_wasm.wasm \
  --out-dir "$OUT" --out-name glass_faucet --target web --no-typescript
if command -v wasm-opt >/dev/null; then
  for module in glass_wallet glass_faucet; do
    wasm-opt -Oz -o "$OUT/${module}_bg.wasm" "$OUT/${module}_bg.wasm"
  done
fi
ls -la "$OUT"
