#!/usr/bin/env bash
set -euo pipefail
# Flags the runner carries (its environment or Cargo config) could
# select CPU features the installer check does not cover. RUSTFLAGS,
# even empty, replaces configured flags, and the encoded form would
# replace RUSTFLAGS.
unset CARGO_ENCODED_RUSTFLAGS
export RUSTFLAGS=
if [[ "$ACCELERATED_X86" == true ]]; then
  bash deploy/mainnet/require-pclmulqdq.sh
  # Read all of rustc's output before matching: grep -q leaves at its
  # first match, and under pipefail rustc dying on the closed pipe (141)
  # would fail the build.
  rustc_version=$(rustc -vV)
  grep -qx 'host: x86_64-unknown-linux-gnu' <<<"$rustc_version"
  RUSTFLAGS="-C target-feature=+pclmulqdq,+sse4.1"
fi
cargo build --locked --release -p glass-cli
# Keep the selected executable independent of any later use of Cargo's target directory.
cp target/release/glass "$INPUTS/glass"
