#!/usr/bin/env bash
# Called by the explicit staging reset after installation: start the node
# on a new network and wait until it serves.
#
# The config carries a fresh DA marker and scan start height
# (deploy/staging/fresh-network.py). The previous network's state goes to
# previous-network. This includes the ledger with its
# signed-block log, queue and publication records, the courier's mailboxes
# and backups, the bridge's claim log and gate, the faucet's wallet and
# records, and the names registries. The validator's key file and leaf
# stores stay: a reset refuses a [validator] data_dir inside what it moves.
# They are moved to one directory, previous-network, which holds the last
# network only: the one before that is deleted here.
#
# The faucet and the Lightning payout service each set a wallet of another
# network aside by themselves, but only one they can read. Staging also
# runs branches before they merge, and a keyfile one build wrote is not
# always one the next reads; such a keyfile is refused, not set aside, and
# the service does not start. So neither wallet is left for its service to
# judge. The faucet's goes with the rest of the network, and its new one is
# made here, by this build, before the node starts: the new network's
# genesis deposit pays it, so the config's FAUCET_ADDRESS is filled with its
# address first. The payout service's cannot be
# emptied: started on an empty directory it would hold payouts back over
# the payments LND still lists, until an operator settled them.
# Its wallet and payout log are set aside here as the service itself sets
# them aside (crates/cli/src/own_wallet.rs), and as its user: moved to
# wallet.bak-<seconds> beside them, with that name written to
# lightning.set-aside, and synced, first. The
# service takes such a record for a setting aside of its own that a stop
# cut short: it makes a new wallet, starts the new log at LND's latest
# payment and removes the record. The wallets set aside before go to
# previous-network; the one just made stays until the next reset.
#
# The node finds no data and so has nothing to refuse: any exit, the
# statuses 65, 66 and 78 among them, fails the deploy with what is there
# left alone.
set -euo pipefail
stage=$1
data_dir=${2:-/var/lib/shielded-csv-faucet-test}
config=${3:-/opt/shielded-csv-faucet-test/shielded_csv.toml}
# The user the services run as.
user=${4:-shielded-csv-faucet-test}
unit=shielded-csv-faucet-test-node
# The data directory `[section]` of the config sets.
dir_of() {
  sed -n "/^\[$1\]\$/,/^\[/s/^data_dir = \"\(.*\)\"\$/\1/p" "$config"
}
# Ready when the vRPC, the validator and the bridge answer. A node with
# nothing to replay has five minutes for it; a unit that has stopped for
# good ends the wait early.
ready() {
  deadline=$(( $(date +%s) + 300 ))
  restarts=$(systemctl show -p NRestarts --value "$unit")
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if curl --max-time 2 -fs -o /dev/null http://127.0.0.1:9490/health \
      && curl --max-time 2 -fs -o /dev/null http://127.0.0.1:9520/health \
      && curl --max-time 2 -fs -o /dev/null http://127.0.0.1:9560/status; then
      return 0
    fi
    systemctl is-failed --quiet "$unit" && break
    [ "$(systemctl show -p ActiveState --value "$unit")" = inactive ] && break
    # Restart=always would keep a node that cannot start in a loop.
    [ "$(systemctl show -p NRestarts --value "$unit")" -gt "$((restarts + 2))" ] && break
    sleep 1
  done
  journalctl -u "$unit" -n 20 --no-pager
  return 1
}
# Run a command as the services' user.
as_service() {
  if [ "$(id -un)" = "$user" ]; then "$@"; else runuser -u "$user" -- "$@"; fi
}
# Whether $2 is a directory of its own inside $1.
inside() {
  case "$2" in
    "$1"/*/..|"$1"/*/../*|"$1"/..|"$1"/../*) return 1 ;;
    "$1"/?*) return 0 ;;
    *) return 1 ;;
  esac
}
# Everything to move is named before anything moves, and each must be a
# directory of its own inside the data directory.
old=()
for section in archive vrpc publisher courier bridge names faucet; do
  dir=$(dir_of "$section")
  inside "$data_dir" "$dir" || { echo "[$section] data_dir is not a directory inside $data_dir" >&2; exit 1; }
  old+=("$dir")
done
lightning=$(dir_of lightning)
inside "$data_dir" "$lightning" || { echo "[lightning] data_dir is not a directory inside $data_dir" >&2; exit 1; }
# The validator's leaf stores outlive every network: the key signs on from
# them, and fresh ones beside its key file would sign used leaves again.
validator=$(dir_of validator)
for dir in "${old[@]}" "$lightning" "$data_dir/previous-network"; do
  case "$validator/" in
    "$dir"/*) echo "[validator] data_dir is inside $dir, which a reset empties" >&2; exit 1 ;;
  esac
done
faucet=$(dir_of faucet)
# The genesis deposit's recipient is filled here, so it must be unfilled.
grep -qx 'recipient = "FAUCET_ADDRESS"' "$config" \
  || { echo "[genesis_deposit] recipient is not FAUCET_ADDRESS to fill" >&2; exit 1; }
# The faucet, which serves the names registries, and the payout service
# stop with the node; the deploy starts them again once the app is in.
systemctl stop shielded-csv-faucet-test-faucet shielded-csv-faucet-test-lightning "$unit"
if systemctl is-active --quiet "$unit"; then
  echo "refusing to reset a running staging node" >&2
  exit 1
fi
previous=$data_dir/previous-network
rm -rf "$previous"
# Each directory is emptied, not moved: it stays its service's own.
shopt -s dotglob nullglob
for dir in "${old[@]}"; do
  [ -d "$dir" ] || continue
  kept=$previous/${dir#"$data_dir"/}
  mkdir -p "$kept"
  for entry in "$dir"/*; do
    mv "$entry" "$kept/"
  done
done
if [ -d "$lightning" ]; then
  # The payout service can write its own directory, so nothing is written
  # there as root, where a link it left could send the write elsewhere: the
  # setting aside runs as the service's user, as the service's own does. It
  # prints the name of the directory the record names, if any.
  aside=$(as_service bash -s -- "$lightning" <<'ROTATE'
    set -euo pipefail
    lightning=$1
    record=$lightning/lightning.set-aside
    # A setting aside the service has not taken up yet keeps its directory.
    aside=
    [ ! -f "$record" ] || aside=$(cat "$record")
    if [ -d "$lightning/wallet" ]; then
      aside=wallet.bak-$(date +%s)
      # The record first, whole, and durable before the wallet moves, as
      # the service writes it: a crash between the two leaves a record
      # naming no directory, which the service drops, and never a wallet
      # moved with no record of it, over which a new wallet would start
      # its log at LND's first payment and hold payouts back.
      partial=$(mktemp "$lightning/lightning.set-aside.XXXXXX")
      printf %s "$aside" > "$partial"
      sync "$partial"
      mv "$partial" "$record"
      sync "$lightning"
      mv "$lightning/wallet" "$lightning/$aside"
      sync "$lightning"
    fi
    printf %s "$aside"
ROTATE
  )
  for entry in "$lightning"/wallet.bak-*; do
    [ "${entry##*/}" != "$aside" ] || continue
    mkdir -p "$previous/lightning"
    mv "$entry" "$previous/lightning/"
  done
fi
echo "the network before this reset is in $previous until the next reset"
# The new network's faucet wallet, made by this build in the faucet's
# emptied directory, and the genesis deposit paid to its address.
[ -d "$faucet" ] || install -d -o "$user" -m 700 "$faucet"
address=$(as_service "$(dirname "$config")/shielded_csv" faucet --config "$config" address)
[[ "$address" =~ ^[0-9a-f]{64}$ ]] || { echo "shielded_csv faucet address printed no address" >&2; exit 1; }
filled=$(sed "s/^recipient = \"FAUCET_ADDRESS\"\$/recipient = \"$address\"/" "$config")
printf '%s\n' "$filled" > "$config"
systemctl reset-failed "$unit" 2>/dev/null || true
systemctl start "$unit"
ready
