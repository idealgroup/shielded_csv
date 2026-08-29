#!/usr/bin/env bash
# A self-contained Glass Coins demo: one node (publisher + proof server +
# archive) over the in-memory data layer, two wallets, one payment.
#
# Everything runs locally in a scratch directory that is removed on exit; no
# Bitcoin backend and no funded key are needed. Ports 8080, 8090 and 8100 have
# to be free. This is the script recorded in docs/demo.gif (see docs/demo.tape).
set -euo pipefail

cd "$(dirname "$0")/.."

BOLD=$'\033[1m'; CYAN=$'\033[36m'; GREEN=$'\033[32m'; OFF=$'\033[0m'

# Seconds to pause between steps. Zero by default so a real run is as fast as
# the node is; the screen recording sets it so the output can be read.
PACE=${DEMO_PACE:-0}

DIR=$(mktemp -d)
NODE_PID=""
cleanup() {
  [ -n "$NODE_PID" ] && kill "$NODE_PID" 2>/dev/null && wait "$NODE_PID" 2>/dev/null || true
  rm -rf "$DIR"
}
trap cleanup EXIT

# Echo a command the way a reader would type it, then run it for real.
run() {
  printf '%s$%s %s%s%s\n' "$GREEN" "$OFF" "$BOLD" "$*" "$OFF"
  "$@"
  echo
  sleep "$PACE"
}

# A narration line (or several) above the command it explains.
say() {
  printf '\n'
  for line in "$@"; do printf '%s# %s%s\n' "$CYAN" "$line" "$OFF"; done
  sleep "$PACE"
}

# Echo a command without running it — for the calls whose output has to be
# captured into a variable rather than streamed straight to the terminal.
echo_cmd() { printf '%s$%s %s%s%s\n' "$GREEN" "$OFF" "$BOLD" "$*" "$OFF"; }

cargo build --release --quiet --bins
NODE=./target/release/node
WALLET=./target/release/wallet

cat > "$DIR/glass_coins.toml" <<EOF
da = "memory"
window = 8
marker = "5c03"
validator = "4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa"

[publisher]
enable = true
addr = "127.0.0.1:8080"
bundle = 4
interval = 1

[vrpc]
enable = true
addr = "127.0.0.1:8090"
retention = 16

[archive]
enable = true
addr = "127.0.0.1:8100"
EOF

CFG="--config $DIR/glass_coins.toml"
alice() { $WALLET $CFG --keyfile "$DIR/alice.bin" "$@"; }
bob()   { $WALLET $CFG --keyfile "$DIR/bob.bin"   "$@"; }

say "start a node: it accepts payments, publishes them, and serves proofs"
printf '%s$%s %snode --config glass_coins.toml%s\n' "$GREEN" "$OFF" "$BOLD" "$OFF"
$NODE $CFG &
NODE_PID=$!
sleep 2
echo

say "two accounts. Creating one is offline — no key is registered anywhere"
run alice init
run bob init

say "give Alice a balance (bootstrap: there is no bridge yet)"
run alice mint --amount 10

say "Bob issues a fresh receiving address. Addresses are unlinkable," \
    "so every payer can be handed its own"
echo_cmd bob address --new
BOB_ADDR=$(bob address --new)
printf '%s\n\n' "$BOB_ADDR"
sleep "$PACE"

say "Alice pays 3. Before publishing, she proves her nullifier is unspent —" \
    "over the consensus window, and over the whole lifetime of her key"
echo_cmd "alice send --to ${BOB_ADDR:0:16}… --amount 3"
SEND_OUT=$(alice send --to "$BOB_ADDR" --amount 3)
echo "$SEND_OUT"
echo
sleep "$PACE"
CODE=$(echo "$SEND_OUT" | tail -n1 | tr -d ' ')

say "only that nullifier reached the chain. The amount and Bob's address" \
    "travelled off-chain, in the coin code Alice hands him"

say "the publisher batches sigils and publishes on an interval, so give it" \
    "a moment to flush the bundle and scan the block back in"
sleep 4

say "Alice checks her transition landed: a verified inclusion proof"
run alice confirm

say "Bob credits the coin, after verifying Alice's spend is on the ledger"
echo_cmd "bob receive --coin ${CODE:0:16}…"
bob receive --coin "$CODE"
echo
sleep "$PACE"

say "10 - 3 = 7 and 0 + 3 = 3"
echo_cmd "alice balance; bob balance"
printf 'alice %s\nbob   %s\n' "$(alice balance)" "$(bob balance)"
