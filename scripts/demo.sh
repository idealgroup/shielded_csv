#!/usr/bin/env bash
# A self-contained Shielded CSV demo, laid out as three panes:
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
# window over a key directory `shielded_csv morps keygen` writes (cached in target/),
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
SESSION=shielded-csv-demo-$$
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
  # also what lets `--config` go: shielded_csv.toml is picked up from the
  # working directory.
  cd "$dir"
  export PATH="$REPO/target/release:$PATH"
  local w="shielded_csv wallet --keyfile alice.bin"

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
  local w="shielded_csv wallet --keyfile bob.bin"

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
  printf '%s$%s %sshielded_csv node%s\n' "$GREEN" "$OFF" "$BOLD" "$OFF"
  exec shielded_csv node
}

# Publish a few unrelated payments before the demo starts, so Alice pays into a
# ledger that already has history. Without this her sigil lands in block zero
# and the coin proof's exclusion half has nothing to range over.
warm_ledger() {
  local dir=$1 blocks=$2 wallet addr i
  wallet="./target/release/shielded_csv wallet --config $dir/shielded_csv.toml \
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

# The validator's service key into $1: its key file and leaf stores, and the
# `service_key = "..."` line keygen prints in $1/validator.pub. A network has
# no demo service key, so each run makes its own, over one bottom subtree.
service_key() {
  echo "generating the validator's service key (about a minute)" >&2
  SHIELDED_CSV_SERVICE_SEED=$(openssl rand -hex 32) ./target/release/shielded_csv node keygen \
    --out "$1/validator.key" --leaves 0 65536 --data-dir "$1/validator" \
    > "$1/validator.pub" 2>/dev/null
}

# The MORPS key directory into $1, and its family key into $1/morps.key.
# Keygen draws nothing, so the directory in target/ is reused while the shielded_csv
# binary that wrote it is the current one.
morps_keys() {
  local cache=target/morps-keys.bin shielded_csv=./target/release/shielded_csv
  if [ ! -e "$cache" ] || [ "$shielded_csv" -nt "$cache" ]; then
    echo "generating the MORPS key directory (about 20 s)" >&2
    $shielded_csv morps keygen "$cache" >/dev/null
  fi
  cp "$cache" "$1/morps-keys.bin"
  $shielded_csv morps key "$1/morps-keys.bin" > "$1/morps.key"
}

write_config() {
  if [ "$PROVER" = morps ]; then
    # MORPS proves at its own window, and under validator sequencing block 1,
    # with the genesis deposit, is built as the ledger starts.
    cat > "$1/shielded_csv.toml" <<EOF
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
$(cat "$1/validator.pub")
service_key_file = "$1/validator.key"
service_leaves = [0, 65536]
data_dir = "$1/validator"
EOF
  else
    cat > "$1/shielded_csv.toml" <<EOF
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
$(cat "$1/validator.pub")
service_key_file = "$1/validator.key"
service_leaves = [0, 65536]
data_dir = "$1/validator"
EOF
  fi
  cat >> "$1/shielded_csv.toml" <<EOF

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
  service_key "$dir"
  if [ "$PROVER" = morps ]; then
    morps_keys "$dir"
    write_config "$dir"
    # Alice first, offline, then the deposit that pays her address.
    local address
    address=$(./target/release/shielded_csv wallet --config "$dir/shielded_csv.toml" \
      --keyfile "$dir/alice.bin" init 2>/dev/null | awk '/address:/ { print $2 }')
    printf '\n[genesis_deposit]\nrecipient = "%s"\namount = 10\n' "$address" >> "$dir/shielded_csv.toml"
  else
    write_config "$dir"
  fi

  tmux new-session -d -s "$SESSION" -x "$(tput cols)" -y "$(tput lines)" \
    "'$0' --pane sender '$dir'; touch '$dir/sender.done'; sleep 86400"
  local node_pane recv_pane
  # Fixed rather than proportional: the node log is a known length — eleven
  # lines of start-up plus two per block, with room for the one warning that
  # wraps at the recording's width — and the wallets should keep the rest.
  node_pane=$(tmux split-window -t "$SESSION" -v -l 22 -P -F '#{pane_id}' \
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
