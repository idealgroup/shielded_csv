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
# 8090 and 8100 have to be free.
#
# This is the script recorded in docs/demo.gif (see docs/demo.tape).
set -euo pipefail

cd "$(dirname "$0")/.."
REPO=$PWD

BOLD=$'\033[1m'; CYAN=$'\033[36m'; GREEN=$'\033[32m'; DIM=$'\033[2m'; OFF=$'\033[0m'

# Playback speed multiplier. Zero (the default) runs the demo as fast as the
# node is: no typing animation, no pauses. The screen recording sets it to 1 so
# commands type out and there is time to read the output between steps.
PACE=${DEMO_PACE:-0}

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
# 4 Bob issues an address, 5 Alice pays, waits for the block, and assembles the
# coin proof, 6 Bob verifies that proof and credits the coin, 7 and 8 both read
# their balance.

sender_pane() {
  local dir=$1
  # Run where the config and the handoff files are, with this build first on
  # PATH, so every command reads on screen exactly as it runs.
  cd "$dir"
  export PATH="$REPO/target/release:$PATH"
  local w="glass wallet --config glass_coins.toml --keyfile alice.bin"

  await_turn 1
  run $w init
  pass_turn 2

  await_turn 3
  run $w mint --amount 10
  pass_turn 4

  await_turn 5
  local addr out code i
  addr=$(cat bob.addr)
  type_cmd "$w send --to $addr --amount 3"
  out=$($w send --to "$addr" --amount 3)
  echo "$out"
  echo
  pause "$READ_OUTPUT"
  code=$(echo "$out" | tail -n1 | tr -d ' ')
  # A coin proof can only be assembled once the sigil is in a block, so wait
  # for the one the node pane is about to report rather than guessing at the
  # publish interval.
  for i in $(seq 1 60); do $w confirm >/dev/null 2>&1 && break; sleep 0.5; done
  pause "$READ_OUTPUT"
  # The sender does the proving: the coin plus the exclusion and publication
  # proofs, in one string the recipient checks without asking any service. It
  # goes to a file — it is a couple of kilobytes of Merkle paths, and the file
  # is the handoff — leaving only its header on screen.
  type_cmd "$w coin-proof --coin ${code:0:12}… > coin.proof"
  $w coin-proof --coin "$code" > coin.proof
  echo
  pause "$READ_LINE"
  type_cmd "head -2 coin.proof"
  head -2 coin.proof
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
  local w="glass wallet --config glass_coins.toml --keyfile bob.bin"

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
  # Unquoted on purpose: word splitting strips the line's leading indent.
  type_cmd "$w receive \$(tail -n1 coin.proof)"
  $w receive $(tail -n1 coin.proof)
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
  printf '%s$%s %sglass node --config glass_coins.toml%s\n' "$GREEN" "$OFF" "$BOLD" "$OFF"
  exec glass node --config glass_coins.toml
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
    $wallet send --to "$addr" --amount 1 >/dev/null 2>&1
    # One sigil per bundle, so each payment becomes its own block once the
    # publisher flushes and the node scans it back in.
    until $wallet confirm >/dev/null 2>&1; do sleep 0.2; done
  done
}

# --- orchestration -----------------------------------------------------------

write_config() {
  cat > "$1/glass_coins.toml" <<EOF
da = "memory"
window = 8
marker = "5c03"
validator = "4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa"

[publisher]
enable = true
addr = "127.0.0.1:8080"
bundle = 1
interval = 1

[vrpc]
enable = true
addr = "127.0.0.1:8090"
retention = 16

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
  write_config "$dir"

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
    warm_ledger "$dir" 3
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
