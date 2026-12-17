#!/usr/bin/env bash
# A self-contained Glass Coins demo, laid out as three panes:
#
#   +----------------------+----------------------+
#   |  sender (Alice)      |  recipient (Bob)     |
#   +----------------------+----------------------+
#   |  node                                       |
#   +---------------------------------------------+
#
# The two wallets run side by side against one node over the in-memory data
# layer, handing each other a receiving address and a coin proof through files
# in a scratch directory, so what each pane waits for is a real dependency
# rather than a scripted delay. They also take strict turns, one step at a
# time, so exactly one pane is ever working. Everything is local: no Bitcoin
# backend, no funded key. The scratch directory is removed on exit; ports 8080,
# 8090, 8100 and 8120 have to be free.
#
# This is the script recorded in docs/demo.gif (see docs/demo.tape).
#
# DEMO_PROVER=morps proves every transition with MORPS instead of Mock
# (docs/morps.md, The prover): the node runs validator sequencing at MORPS's
# window over a key directory `glass morps keygen` writes (cached in target/),
# and Alice, made before the node starts, is funded by the genesis deposit
# block 1 pays her, since MORPS proves no mint.
set -euo pipefail

cd "$(dirname "$0")/.."
REPO=$PWD

BOLD=$'\033[1m'; CYAN=$'\033[36m'; GREEN=$'\033[32m'; DIM=$'\033[2m'; OFF=$'\033[0m'

# Playback speed multiplier. Zero (the default) runs the demo as fast as the
# node is: no typing animation, no pauses. The screen recording sets it to 1 so
# commands type out and there is time to read the output between steps.
PACE=${DEMO_PACE:-0}
PROVER=${DEMO_PROVER:-mock}
case "$PROVER" in mock | morps) ;; *) echo "DEMO_PROVER must be mock or morps" >&2; exit 1 ;; esac

scaled() { awk -v p="$PACE" -v m="$1" 'BEGIN { printf "%.3f", p * m }'; }
if [ "$PACE" = 0 ]; then
  KEY_DELAY=0; READ_LINE=0; READ_OUTPUT=0
else
  KEY_DELAY=$(scaled 0.030)   # per keystroke
  READ_LINE=$(scaled 1.2)     # before a command, and while waiting
  READ_OUTPUT=$(scaled 3.4)   # after a command's output
fi

pause() { [ "$1" = 0 ] || sleep "$1"; }

# Set by the orchestrator; the EXIT trap runs after its frame is gone, so
# these cannot be function-locals.
# Unique per run: a fixed name lets a leftover watcher from an earlier demo
# tear down this one's session.
SESSION=glass-coins-demo-$$
DIR=
TURN=

# Draw a command at a prompt one keystroke at a time, the way a reader would
# type it. Instant when PACE is 0.
type_cmd() {
  local line="$*" i
  printf '%s$%s %s' "$GREEN" "$OFF" "$BOLD"
  if [ "$KEY_DELAY" = 0 ]; then
    printf '%s' "$line"
  else
    for ((i = 0; i < ${#line}; i++)); do
      printf '%s' "${line:i:1}"
      sleep "$KEY_DELAY"
    done
  fi
  printf '%s\n' "$OFF"
  pause "$READ_LINE"
}

# Type a command, run it for real, then hold on its output.
run() {
  type_cmd "$@"
  "$@"
  echo
  pause "$READ_OUTPUT"
}

# The two wallets take strict turns through a shared step counter, so only one
# of them is ever mid-command.
await_turn() {
  local want=$1 waited=0
  until [ "$(cat "$TURN" 2>/dev/null)" = "$want" ]; do
    sleep 0.15
    waited=$((waited + 1))
    if [ "$waited" -gt 4000 ]; then
      echo "timed out waiting for step $want" >&2
      return 1
    fi
  done
  # Take the tmux focus with the turn: the cursor is only drawn in the active
  # pane, so without this it sits in whichever pane was selected last while
  # the other one is the one typing.
  [ -n "${TMUX_PANE:-}" ] && tmux select-pane -t "$TMUX_PANE" 2>/dev/null
  pause "$READ_LINE"
}

pass_turn() { echo "$1" > "$TURN"; }

# --- the panes ---------------------------------------------------------------
#
# Steps alternate: 1 Alice creates an account, 2 Bob does, 3 Alice mints,
# 4 Bob issues an address, 5 Alice pays — one `pay` makes the coin, publishes,
# waits for the block, ratchets, and writes the coin proof for Bob — 6 Bob
# verifies that proof and credits the coin, 7 and 8 both read their balance.

sender_pane() {
  local dir=$1
  # Run where the config and the handoff files are, with this build first on
  # PATH, so every command reads on screen exactly as it runs. Working here is
  # also what lets `--config` go: glass_coins.toml is picked up from the
  # working directory.
  cd "$dir"
  export PATH="$REPO/target/release:$PATH"
  local w="glass wallet --keyfile alice.bin"

  await_turn 1
  if [ "$PROVER" = morps ]; then
    # Made before the node started, so that block 1's deposit pays it.
    run $w balance
  else
    run $w init
  fi
  pass_turn 2

  await_turn 3
  if [ "$PROVER" = morps ]; then
    run $w deposit
  else
    run $w mint --amount 10
  fi
  pass_turn 4

  await_turn 5
  local addr
  addr=$(cat bob.addr)
  # The sender does the proving: once the sigil is in the block the node pane
  # is about to report, `pay` ratchets on it. Bob opens the handoff sealed
  # to the address from his payment request.
  type_cmd "$w pay --to ${addr:0:16}… 3 coin.handoff"
  $w pay --to "$addr" 3 coin.handoff
  echo
  pause "$READ_OUTPUT"
  pass_turn 6

  await_turn 7
  run $w balance
  pass_turn 8
}

receiver_pane() {
  local dir=$1
  cd "$dir"
  export PATH="$REPO/target/release:$PATH"
  local w="glass wallet --keyfile bob.bin"

  await_turn 2
  run $w init
  pass_turn 3

  await_turn 4
  local addr
  type_cmd "$w address --new"
  addr=$($w address --new)
  echo "$addr"
  echo
  pause "$READ_OUTPUT"
  echo "$addr" > bob.addr
  pass_turn 5

  await_turn 6
  type_cmd "$w receive coin.handoff"
  $w receive coin.handoff
  echo
  pause "$READ_OUTPUT"
  pass_turn 7

  await_turn 8
  run $w balance
}

node_pane() {
  local dir=$1
  cd "$dir"
  export PATH="$REPO/target/release:$PATH"
  printf '%s$%s %sglass node%s\n' "$GREEN" "$OFF" "$BOLD" "$OFF"
  exec glass node
}

# Publish a few unrelated payments before the demo starts, so Alice pays into a
# ledger that already has history. Without this her sigil lands in block zero
# and the coin proof's exclusion half has nothing to range over.
warm_ledger() {
  local dir=$1 blocks=$2 wallet addr i
  wallet="./target/release/glass wallet --config $dir/glass_coins.toml \
          --keyfile $dir/warmup.bin"
  until $wallet status >/dev/null 2>&1; do sleep 0.2; done
  $wallet init >/dev/null 2>&1
  $wallet mint --amount 100 >/dev/null 2>&1
  addr=$($wallet address --new)
  for i in $(seq 1 "$blocks"); do
    # One sigil per bundle, so each payment becomes its own block once the
    # publisher flushes and the node scans it back in; `pay` waits for it.
    $wallet pay --to "$addr" 1 "$dir/warmup.handoff" >/dev/null 2>&1
  done
}

# --- orchestration -----------------------------------------------------------

# MORPS's window: the network's B, MORPS's one network parameter.
MORPS_WINDOW=10000

# The x-only public key of the secp256k1 secret $1 (hex). Under validator
# sequencing a node signs with a validator secret of its own, never the
# built-in demo key, and the wallets and the genesis deposit's recipient are
# bound to its public key before the node starts.
xonly_pubkey() {
  python3 - "$1" <<'PY'
import sys
P = 2**256 - 2**32 - 977
G = (0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,
     0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8)
def add(a, b):
    if a is None: return b
    if b is None: return a
    if a[0] == b[0] and (a[1] + b[1]) % P == 0: return None
    l = ((b[1] - a[1]) * pow(b[0] - a[0], -1, P) if a != b else 3 * a[0] * a[0] * pow(2 * a[1], -1, P)) % P
    x = (l * l - a[0] - b[0]) % P
    return (x, (l * (a[0] - x) - a[1]) % P)
k, point, result = int(sys.argv[1], 16), G, None
while k:
    if k & 1: result = add(result, point)
    point, k = add(point, point), k >> 1
print(format(result[0], '064x'))
PY
}

# The MORPS key directory into $1, and its family key into $1/morps.key.
# Keygen draws nothing, so the directory in target/ is reused while the glass
# binary that wrote it is the current one.
morps_keys() {
  local cache=target/morps-keys.bin glass=./target/release/glass
  if [ ! -e "$cache" ] || [ "$glass" -nt "$cache" ]; then
    echo "generating the MORPS key directory (about 20 s)" >&2
    $glass morps keygen "$cache" >/dev/null
  fi
  cp "$cache" "$1/morps-keys.bin"
  $glass morps key "$1/morps-keys.bin" > "$1/morps.key"
}

write_config() {
  if [ "$PROVER" = morps ]; then
    # MORPS proves at its own window, and under validator sequencing block 1,
    # with the genesis deposit, is built as the ledger starts.
    cat > "$1/glass_coins.toml" <<EOF
da = "memory"
uniqueness_window = $MORPS_WINDOW
max_anchor_age = 100
marker = "5c07"
sequencing = "validator"
morps_key = "$(cat "$1/morps.key")"
morps_keys = "$1/morps-keys.bin"

[publisher]
enable = true
addr = "127.0.0.1:8080"
bundle = 1
interval = 1

[vrpc]
enable = true
addr = "127.0.0.1:8090"

[validator]
enable = true
addr = "127.0.0.1:8120"
pubkey = "$(xonly_pubkey "$(cat "$1/validator.secret")")"
secret = "$(cat "$1/validator.secret")"
EOF
  else
    cat > "$1/glass_coins.toml" <<EOF
da = "memory"
uniqueness_window = 200
max_anchor_age = 100
marker = "5c07"

[publisher]
enable = true
addr = "127.0.0.1:8080"
pubkey = "466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27"
bundle = 1
interval = 1

[vrpc]
enable = true
addr = "127.0.0.1:8090"
retention = 400

[validator]
enable = true
addr = "127.0.0.1:8120"
pubkey = "4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa"
EOF
  fi
  cat >> "$1/glass_coins.toml" <<EOF

[archive]
enable = true
addr = "127.0.0.1:8100"
EOF
}

orchestrate() {
  command -v tmux >/dev/null || {
    echo "this demo lays the wallets and the node out in tmux panes; install tmux" >&2
    exit 1
  }
  DIR=$(mktemp -d)
  local dir=$DIR
  TURN=$dir/turn
  trap 'tmux kill-session -t "$SESSION" 2>/dev/null || true; rm -rf "$DIR"' EXIT

  cargo build --release --quiet --bins
  if [ "$PROVER" = morps ]; then
    morps_keys "$dir"
    openssl rand -hex 32 > "$dir/validator.secret"
    write_config "$dir"
    # Alice first, offline, then the deposit that pays her address.
    local address
    address=$(./target/release/glass wallet --config "$dir/glass_coins.toml" \
      --keyfile "$dir/alice.bin" init 2>/dev/null | awk '/address:/ { print $2 }')
    printf '\n[genesis_deposit]\nrecipient = "%s"\namount = 10\n' "$address" >> "$dir/glass_coins.toml"
  else
    write_config "$dir"
  fi

  tmux new-session -d -s "$SESSION" -x "$(tput cols)" -y "$(tput lines)" \
    "'$0' --pane sender '$dir'; touch '$dir/sender.done'; sleep 86400"
  local node_pane recv_pane
  # Fixed rather than proportional: the node log is a known length — start-up
  # plus two lines per block — and the wallets should keep the rest.
  node_pane=$(tmux split-window -t "$SESSION" -v -l 16 -P -F '#{pane_id}' \
    "'$0' --pane node '$dir'")
  recv_pane=$(tmux split-window -t "$SESSION".0 -h -l 50% -P -F '#{pane_id}' \
    "'$0' --pane receiver '$dir'; touch '$dir/receiver.done'; sleep 86400")

  tmux set-option -t "$SESSION" -g status off
  tmux set-option -t "$SESSION" -g pane-border-status top
  tmux set-option -t "$SESSION" -g pane-border-format ' #{pane_title} '
  tmux select-pane -t "$SESSION".0 -T 'sender · Alice'
  tmux select-pane -t "$recv_pane" -T 'recipient · Bob'
  tmux select-pane -t "$node_pane" -T 'node · publisher, vrpc, archive'

  # Let the panes paint before the first command, then start the sequence and
  # close the session once both wallets are finished, so the demo ends on its
  # own rather than waiting on a keypress.
  (
    sleep 1
    # MORPS proves no mint; block 1, the deposit's, is already history.
    [ "$PROVER" = morps ] || warm_ledger "$dir" 3
    pause "$(scaled 3)"
    echo 1 > "$dir/turn"
    waited=0
    while [ ! -e "$dir/sender.done" ] || [ ! -e "$dir/receiver.done" ]; do
      sleep 0.5
      waited=$((waited + 1))
      # Give up rather than hang if a wallet died with its pane still open.
      [ "$waited" -gt 600 ] && break
    done
    pause "$(scaled 4)"
    tmux kill-session -t "$SESSION" 2>/dev/null || true
  ) &

  tmux attach-session -t "$SESSION" || true
}

case "${1:-}" in
  --pane)
    TURN=$3/turn
    case "$2" in
      sender) sender_pane "$3" ;;
      receiver) receiver_pane "$3" ;;
      node) node_pane "$3" ;;
      *) echo "unknown pane: $2" >&2; exit 1 ;;
    esac
    ;;
  '') orchestrate ;;
  *) echo "usage: $0" >&2; exit 1 ;;
esac
