#!/usr/bin/env bash
# Called only by the main demo deploy (.github/workflows/deploy.yml), with
# the directory the job staged its files in: install the node's binary,
# config, environment and units, and restart the node, without ever
# changing the network a node has started.
#
# Under L1 sequencing block 1 is the first DA block a node with no data
# scans, and it pays the genesis deposit (`[genesis_deposit] recipient,
# amount`) to the faucet's wallet. Neither the deposit nor block 1's height
# is part of the network identity wallets check (the consensus version and
# settings, the marker, the pinned keys and the config's `nonce`, as `shielded_csv
# faucet network` prints it): a node that started over under the same
# identity, or paid another recipient, would build a ledger the network's
# wallets accept and that holds none of their coins. So a network, once
# started, is never started over, and a new network is started only under a
# new, never-used identity: a new nonce, or a CONSENSUS_VERSION bump.
#
# Two parties hold that line.
#
# The node holds it on every start (a boot, a manual start or restart, the
# unit's automatic restarts, a deploy's): it starts a ledger from nothing
# only under a start permit. The config's top-level `ledger_start_permit`
# names the permit's file, /var/lib/shieldedcsv/permit/first-start
# (<permit>). A node whose ledger has no checkpoint goes on only if
# <permit> holds exactly the config's nonce; otherwise it writes nothing and
# exits 77, which the unit does not restart. A node that does start a
# ledger removes <permit> (and syncs its directory) once the ledger's first
# checkpoint is durable and before it serves anything; a node that finds a
# checkpoint removes any <permit> it finds. So a permit is consumed by the
# ledger's initialisation, and a ledger directory lost at any later time is
# refused by every start, with no copy of the node's config parsing or of
# its choice of ledger directory anywhere else. <permit> is in a directory
# of its own (<permit dir>), owned by the services' user so that the node
# can remove it, outside the node's and the faucet's directories so that
# no move of a data directory takes it along, and on disk, not under /run,
# so that a reboot during a first start does not lose it: only the node's
# initialisation ends a permit.
#
# This script holds it on every deploy, with two files in a directory of
# root's (/var/lib/shieldedcsv-deploy, <record dir>) that no service writes
# and no move of a data directory takes along.
#
# <record dir>/network records the network the host runs, four lines:
#
#   network=<its identity, as `shielded_csv faucet network` prints it>
#   nonce=<the config's nonce>
#   recipient=<the faucet address the genesis deposit pays>
#   amount=<the genesis deposit's amount>
#
# Anything else (another line, a missing one, a value of another shape) is
# not a record: the deploy fails and changes nothing. It is replaced whole
# (written to a temporary file, synced, renamed, the directory synced), never
# edited in place. The checked-in config carries FAUCET_ADDRESS in place of
# the recipient; this fills it.
#
# <record dir>/retired-networks lists, one per line, the identities of
# networks this host ran and has replaced. An identity on it never names a
# network again: a rollback to an earlier revision would otherwise start a
# new network under an identity wallets of the old one hold, with another
# ledger. A list with a line that is not an identity, or one twice, fails
# the deploy before anything changes.
#
# Everything below is checked before anything else on the host stops, moves
# or is installed, and a failed check changes nothing:
#
# - The staged config names a nonce, leaves FAUCET_ADDRESS for the deposit's
#   recipient, sets a whole-number amount, a faucet directory of its own
#   outside the node's, the courier's directory inside it, and
#   `ledger_start_permit` to <permit>; every `data_dir` of `[publisher]`,
#   `[vrpc]` and `[archive]` it sets is inside the node's directory and not
#   the courier's, so that a new network sets the ledger aside wherever the
#   node keeps it. `[validator] service_key_file` and `data_dir` (the key's
#   leaf stores) are outside the node's, the faucet's and the permit's
#   directories: a new network keeps them, since a key file beside fresh
#   leaf stores would sign its used leaves again.
# - The staged network's identity (the staged binary's `shielded_csv faucet
#   network` over the staged config) is on the retired list: refused.
# - It is the record's (the recorded network): the amount must be the
#   record's.
# - SHIELDED_CSV_REQUIRE_EXISTING_NETWORK=1 requires a matching record. The
#   workflow sets it unless the operator requests reset_network=true.
#
# Until every check has passed, the staged binary is installed only as
# <bin>/shielded_csv.new, which no unit runs, and a refused deploy removes it: the
# faucet and the node, if a reboot starts them, run the binary and config
# they ran before, so the faucet's own start never sets aside a wallet the
# record names because a new binary cannot read it.
#
# The recorded network. The recipient is filled in from the record, never
# from the wallet, and before the node restarts the faucet's wallet must
# still be the one it pays: `shielded_csv faucet address` prints the recorded
# recipient. The faucet stops for this check to release its wallet lock.
# If the check fails, the previously running faucet is started again only
# if the installed binary and config still verify the recorded wallet.
# This writes no permit and removes none. The node then resumes
# its ledger on its checkpoint, initialises it under a permit an earlier
# deploy of this network wrote and no start has consumed yet, or, with
# neither, refuses with 77: the ledger is lost. Whatever fails (another
# wallet or none, a node that exits 65, 66 or 77, anything else) fails the
# deploy without setting aside any data, wallet or record. If the previous
# node was healthy, restore its installed release after a failed update
# and resume its checkpoint. Restart a previously active faucet after
# verifying its wallet with the restored binary and config.
#
# No record, or another identity: a new network, which a deploy starts only
# because the identity changed, by a new nonce in deploy/shielded_csv.toml or
# a CONSENSUS_VERSION bump. In this order:
#
# 1. The record's identity, if there is a record, is added to the retired list
#    and the list synced, before anything of that network moves.
# 2. The faucet and the node stop.
# 3. The installed config is removed, so that no start runs the old
#    network's config on what follows (the node would refuse it in any
#    case: once its data has moved it has no checkpoint, and no permit
#    names its nonce).
# 4. The node's data, all but the courier's directory (mailboxes and account
#    backups are not ledger data, and the courier opens its directory
#    whatever the ledger holds), moves to <node dir>.bak-<UTC stamp>, and the
#    faucet's directory to <faucet dir>.bak-<the same stamp>; shieldedcsv-prune
#    removes both after 7 days. <permit dir> is neither, and is not one of
#    the backups shieldedcsv-prune matches.
# 5. A new faucet wallet is made.
# 6. <permit> is written with the config's nonce (a temporary file owned by the
#    services' user, synced, renamed, the directory synced).
# 7. The record is written and synced.
# 8. The config paying the new wallet is installed, and the node started.
#
# The permit precedes the record so that a recorded network whose node has
# not initialised its ledger always has its permit, and follows the data
# move so that no data of the network before is left for it to start on.
#
# Interrupted at any point (a reboot included), the next deploy converges or
# refuses, and no start of the unit meanwhile starts a network over:
#
# - Before the outgoing identity is retired, nothing of the old network has
#   changed: the same deploy runs again from the start, and the unit, if it
#   starts, resumes the old network on its own data.
# - After it is retired and before the new record is written (steps 1 to
#   6), it is a new network again: whatever the last attempt made (a faucet
#   wallet no record names, a permit) is set aside or rewritten, and the
#   retired identity, already on the list, is not added twice. A rollback
#   to the retired identity is refused. Until step 3 the old network's data is in
#   place and a start resumes it; from step 3 there is no config to start,
#   so a start after a reboot fails on the missing config and starts
#   nothing.
# - After the record (steps 7 and 8), the next deploy of that identity is
#   the recorded network, with the wallet the record names. The node has
#   not initialised the ledger, so <permit> is still there, and the node
#   initialises it on its first start, whether a deploy's or a boot's.
# - A first start that cannot reach the DA chain for a long time (or that
#   the deploy's health check gives up on) keeps its permit: the unit
#   restarts the node (Restart=always) until it initialises the ledger, a
#   reboot meanwhile changes nothing, and a later deploy of the same
#   identity restarts it under the same permit. The identity is not spent
#   until the ledger exists. A deploy that times out while the node later becomes
#   healthy leaves nothing behind: the node consumed the permit itself.
# - Once the ledger is initialised, its directory lost at any time is
#   refused by the node's next start (77, the unit stays stopped) and so by
#   the next deploy, which fails with the data in place. Neither this script
#   nor the unit writes a permit for the recorded network, so such a
#   network ends there; it is replaced only under a new identity.
# - A network A, then B, then A again: B's deploy retired A's identity
#   (step 1), so the return to A is refused before anything changes, and
#   no config of A is installed for a permit left from B to start.
#
# One window remains, in the node: between its first checkpoint becoming
# durable and its removal of the permit. A crash at that instant, followed
# by the ledger directory's loss before the next start, would let that start
# initialise a ledger again. The node closes the window itself at its next
# start, when it sees the checkpoint and removes the permit; until then it
# has served nothing, so no wallet holds coins of the ledger it would lose.
#
# Paths, the services' user and the record's and permit's directories are
# environment settings, the production ones by default, so that the tests
# can run this against a temporary directory.
set -euo pipefail
stage=$1
hex='^[0-9a-f]{64}$'
etc=${SHIELDED_CSV_ETC:-/etc/shieldedcsv}
config=$etc/shielded_csv.toml
record_dir=${SHIELDED_CSV_RECORD_DIR:-/var/lib/shieldedcsv-deploy}
record=$record_dir/network
retired=$record_dir/retired-networks
permit_dir=${SHIELDED_CSV_PERMIT_DIR:-/var/lib/shieldedcsv/permit}
permit=$permit_dir/first-start
node_dir=${SHIELDED_CSV_NODE_DIR:-/var/lib/shieldedcsv/node}
bin_dir=${SHIELDED_CSV_BIN_DIR:-/usr/local/bin}
unit_dir=${SHIELDED_CSV_UNIT_DIR:-/etc/systemd/system}
user=${SHIELDED_CSV_USER:-shieldedcsv}
group=${SHIELDED_CSV_GROUP:-shieldedcsv}
node=shieldedcsv-node
faucet=shieldedcsv-faucet
staged=$stage/shielded_csv.toml
candidate=$config.new

fail() {
  echo "$*" >&2
  exit 1
}
# A setting before the first table, unquoted.
top() {
  sed -n '/^\[/q;s/^'"$2"' = "\(.*\)"$/\1/p' "$1"
}
# A setting of `[section]`, as written.
setting() {
  sed -n "/^\[$2\]\$/,/^\[/s/^$3 = \(.*\)\$/\1/p" "$1"
}
# Read the record into r_network, r_nonce, r_recipient and r_amount; fails
# unless it is exactly those four lines, each of its shape.
read_record() {
  r_network=$(sed -n 's/^network=//p' "$record")
  r_nonce=$(sed -n 's/^nonce=//p' "$record")
  r_recipient=$(sed -n 's/^recipient=//p' "$record")
  r_amount=$(sed -n 's/^amount=//p' "$record")
  [[ $r_network =~ $hex && $r_nonce =~ $hex && $r_recipient =~ $hex && $r_amount =~ ^[0-9]+$ ]] \
    && [ "$(grep -c '' "$record")" = 4 ]
}
# Run a command as the services' user.
as_service() {
  if [ "$(id -un)" = "$user" ]; then "$@"; else runuser -u "$user" -- "$@"; fi
}
node_ready() {
  systemctl is-active --quiet "$node" \
    && curl --max-time 2 -fsS http://127.0.0.1:8090/health >/dev/null \
    && curl --max-time 2 -fsS http://127.0.0.1:8120/health >/dev/null
}
# `systemctl $1` the node, and wait until the vRPC and the validator answer.
# A unit that has stopped for good (an exit status it is not restarted on)
# ends the wait early. On failure the journal's tail, the node's reason
# included, is printed.
run_node() {
  if systemctl "$1" "$node"; then
    for _ in $(seq 30); do
      node_ready && return 0
      systemctl is-failed --quiet "$node" && break
      sleep 1
    done
  fi
  journalctl -u "$node" -n 20 --no-pager
  return 1
}
node_status() {
  systemctl show -p ExecMainStatus --value "$node"
}
# Replace file $1 with the content on stdin, durably: a temporary file in
# its directory, given to owner $2 if one is named, synced, renamed into
# place, and the directory synced.
replace() {
  local dir partial
  dir=$(dirname "$1")
  partial=$(mktemp "$1.XXXXXX")
  cat > "$partial"
  [ -z "${2:-}" ] || chown "$2" "$partial"
  sync "$partial"
  mv "$partial" "$1"
  sync "$1" "$dir" "$(dirname "$dir")"
}
# Write the record: network, nonce, recipient, amount.
write_record() {
  install -d -m 700 "$record_dir"
  printf 'network=%s\nnonce=%s\nrecipient=%s\namount=%s\n' "$@" | replace "$record"
}
new_network="A new network is started only under a new network identity: a CONSENSUS_VERSION bump, or a new nonce in deploy/shielded_csv.toml (openssl rand -hex 32)."
require_existing=${SHIELDED_CSV_REQUIRE_EXISTING_NETWORK-0}
case "$require_existing" in
  0|1) ;;
  *) fail "SHIELDED_CSV_REQUIRE_EXISTING_NETWORK must be 0 or 1. Nothing was changed." ;;
esac
id -u "$user" >/dev/null 2>&1 \
  || fail "The host has no user $user for the services: set the host up first. Nothing was changed."

# Everything that can be checked is checked before anything on the host
# stops, moves or is installed.
nonce=$(top "$staged" nonce)
[[ $nonce =~ $hex ]] \
  || fail "deploy/shielded_csv.toml sets no nonce of 32 bytes in lower-case hex: the main network must name its nonce. Nothing was changed."
[ "$(top "$staged" ledger_start_permit)" = "$permit" ] \
  || fail "deploy/shielded_csv.toml does not set ledger_start_permit = \"$permit\" before its first table: the node starts a ledger from nothing only under the permit this deploy writes there. Nothing was changed."
[ "$(setting "$staged" genesis_deposit recipient)" = '"FAUCET_ADDRESS"' ] \
  || fail "[genesis_deposit] recipient is not FAUCET_ADDRESS, which the deploy fills. Nothing was changed."
amount=$(setting "$staged" genesis_deposit amount)
[[ $amount =~ ^[0-9]+$ ]] || fail "[genesis_deposit] amount is not a whole number. Nothing was changed."
faucet_dir=$(setting "$staged" faucet data_dir)
faucet_dir=${faucet_dir#\"}
faucet_dir=${faucet_dir%\"}
case "$faucet_dir" in
  /*/*) ;;
  *) fail "[faucet] data_dir is not an absolute path of a directory of its own. Nothing was changed." ;;
esac
case "$faucet_dir/" in
  "$node_dir"/*) fail "[faucet] data_dir is inside the node's directory $node_dir. Nothing was changed." ;;
  "$permit_dir"/*) fail "[faucet] data_dir is inside the start permit's directory $permit_dir. Nothing was changed." ;;
esac
case "$permit_dir/" in
  "$faucet_dir"/*) fail "The start permit's directory $permit_dir is inside [faucet] data_dir, which a new network moves aside. Nothing was changed." ;;
esac
[ "$(setting "$staged" courier data_dir)" = "\"$node_dir/courier\"" ] \
  || fail "[courier] data_dir is not $node_dir/courier, the directory a new network keeps. Nothing was changed."
# Wherever the node keeps the ledger (one of these), a new network sets it
# aside with the rest of the node's directory.
for section in publisher vrpc archive; do
  dir=$(setting "$staged" "$section" data_dir)
  [ -n "$dir" ] || continue
  case "$dir" in
    "\"$node_dir/courier\""|"\"$node_dir/courier/"*) ok= ;;
    "\"$node_dir/"?*\") ok=1 ;;
    *) ok= ;;
  esac
  [ -n "$ok" ] \
    || fail "[$section] data_dir is not a directory inside $node_dir other than its courier's, which a new network sets aside. Nothing was changed."
done
# The validator's key file and leaf stores stay where they are whatever a new
# network moves (docs/consensus.md, The validator key).
for key in service_key_file data_dir; do
  dir=$(setting "$staged" validator "$key")
  case "$dir" in
    \"/*\") ;;
    *) fail "[validator] $key is not an absolute path. Nothing was changed." ;;
  esac
  for away in "$node_dir" "$faucet_dir" "$permit_dir"; do
    case "${dir%\"}/" in
      "\"$away"/*) fail "[validator] $key is inside $away, which a new network moves aside or rewrites; the key's leaf stores must outlive every network. Nothing was changed." ;;
    esac
  done
done
# The identity the staged binary gives the staged config, the one its
# wallets will check. Run as root, who alone can read the stage; it opens no
# wallet and writes nothing.
network=$("$stage/shielded_csv" faucet --config "$staged" network) \
  || fail "shielded_csv faucet network refused the staged config. Nothing was changed."
[[ $network =~ $hex ]] || fail "shielded_csv faucet network printed no network identity. Nothing was changed."
if [ -e "$retired" ]; then
  if grep -qvE "$hex" "$retired" || [ -n "$(sort "$retired" | uniq -d)" ]; then
    fail "$retired is not a list of network identities, one per line, each once, so which networks this host has run is unknown. Nothing was changed."
  fi
  if grep -qxF "$network" "$retired"; then
    fail "The network $network (nonce $nonce) named a network this host ran before (it is in $retired). Starting it again would give that network's wallets a different ledger under the identity they hold. Nothing was changed. A new network needs an identity never used before: a nonce never used before, drawn for deploy/shielded_csv.toml with openssl rand -hex 32."
  fi
fi
recorded=
if [ -e "$record" ]; then
  if ! read_record; then
    fail "$record is not a record of a network (network, nonce, recipient, amount), so which network this host runs is unknown. Nothing was changed."
  fi
  [ "$r_network" != "$network" ] || recorded=1
fi
if [ "$require_existing" = 1 ] && { [ -z "$recorded" ] || [ "$nonce" != "$r_nonce" ]; }; then
  fail "SHIELDED_CSV_REQUIRE_EXISTING_NETWORK=1 requires a recorded network matching the staged identity and nonce. Nothing was changed. For an intentional new network, dispatch Deploy from main with reset_network=true. $new_network"
fi
if [ -n "$recorded" ] && [ "$amount" != "$r_amount" ]; then
  fail "[genesis_deposit] amount is $amount, but the network this host runs ($network) was started with $r_amount: a started network keeps its genesis deposit. Nothing was changed. $new_network"
fi

# The staged binary and config, which the services' user can run and read
# for the faucet's wallet, until they are moved into place: until then no
# unit runs either (see above).
new_shielded_csv=$bin_dir/shielded_csv.new
previous=
restore_on_failure=
release_restored=
finish() {
  local result=$?
  if [ "$result" -ne 0 ] && [ -n "$restore_on_failure" ]; then
    echo "The update failed. Restoring the previous main node and faucet release." >&2
    if ! restore_release; then
      if [ -z "$release_restored" ]; then
        echo "Could not restore the installed main release files. Their snapshot is in $previous." >&2
        rm -f "$candidate" "$new_shielded_csv"
        exit "$result"
      fi
      echo "Restored the previous main release files, but could not resume all previously running services." >&2
    fi
  fi
  [ -z "$previous" ] || rm -rf -- "$previous"
  rm -f "$candidate" "$new_shielded_csv"
  exit "$result"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
install -m 755 "$stage/shielded_csv" "$new_shielded_csv"
install -d -m 755 "$etc"
install -m 644 "$staged" "$candidate"

if [ -n "$recorded" ]; then
  faucet_was_active=
  verify_installed_network() {
    local installed_network
    [ -r "$config" ] && [ -x "$bin_dir/shielded_csv" ] \
      && [ "$(top "$config" nonce)" = "$r_nonce" ] \
      && [ "$(setting "$config" genesis_deposit recipient)" = "\"$r_recipient\"" ] \
      && [ "$(setting "$config" genesis_deposit amount)" = "$r_amount" ] \
      && installed_network=$("$bin_dir/shielded_csv" faucet --config "$config" network) \
      && [ "$installed_network" = "$r_network" ]
  }
  restore_faucet() {
    local dir installed_address
    if ! verify_installed_network || ! node_ready; then
      echo "The installed binary and config could not verify the recorded network and running node. The faucet remains stopped." >&2
      return 1
    fi
    dir=$(setting "$config" faucet data_dir)
    dir=${dir#\"}
    dir=${dir%\"}
    if [[ $dir != /* ]] || [ ! -s "$dir/wallet/wallet.bin" ] \
      || ! installed_address=$(as_service "$bin_dir/shielded_csv" faucet --config "$config" address) \
      || [ "$installed_address" != "$r_recipient" ]; then
      echo "The installed binary and config could not verify the recorded faucet wallet. The faucet remains stopped." >&2
      return 1
    fi
    systemctl reset-failed "$faucet" 2>/dev/null || true
    if systemctl start "$faucet"; then
      for _ in $(seq 15); do
        if systemctl is-active --quiet "$faucet" \
          && curl --max-time 2 -fsS http://127.0.0.1:8140/status >/dev/null; then
          echo "Started the previously running faucet with its installed binary and config." >&2
          return 0
        fi
        sleep 1
      done
    fi
    echo "Could not start the previously running faucet with its installed binary and config." >&2
    return 1
  }
  restore_release() {
    # Use the prior binary, config, units and environment as a set. The
    # previous node must resume its own checkpoint without a start permit.
    systemctl stop "$node" \
      && cp -p "$previous/shielded_csv" "$new_shielded_csv" \
      && mv -f "$new_shielded_csv" "$bin_dir/shielded_csv" \
      && cp -p "$previous/shielded_csv.toml" "$candidate" \
      && mv -f "$candidate" "$config" \
      && sync "$config" "$etc" \
      && cp -p "$previous/node.env" "$etc/node.env" \
      && cp -p "$previous/$node.service" "$unit_dir/" \
      && restore_faucet_unit \
      && systemctl daemon-reload || return 1
    release_restored=1
    verify_installed_network \
      && [ "$(top "$config" ledger_start_permit)" = "$permit" ] \
      && [ ! -e "$permit" ] && [ ! -L "$permit" ] \
      && { systemctl reset-failed "$node" 2>/dev/null || true; } \
      && run_node start || return 1
    echo "Restored the previous main node on the recorded network." >&2
    if [ -n "$faucet_was_active" ]; then
      restore_faucet
    fi
  }
  restore_faucet_unit() {
    if [ -e "$previous/$faucet.service" ]; then
      cp -p "$previous/$faucet.service" "$unit_dir/"
    else
      rm -f "$unit_dir/$faucet.service"
    fi
  }
  refuse() {
    if [ -n "$faucet_was_active" ]; then
      restore_faucet || true
    fi
    fail "Could not verify the faucet wallet in $faucet_dir against this network's genesis deposit ($r_recipient): $1. Nothing was reset: the node, its data, the faucet's directory, the installed binary and config, and $record were kept."
  }
  # A wallet the record does not name is never made here.
  [ -f "$faucet_dir/wallet/wallet.bin" ] || refuse "it has no wallet"
  if systemctl is-active --quiet "$faucet"; then
    faucet_was_active=1
  fi
  # The faucet holds its wallet's lock. A first install interrupted before
  # installing the unit can already have a network record.
  if ! systemctl stop "$faucet" 2>/dev/null \
    && [ "$(systemctl show -p LoadState --value "$faucet")" != not-found ]; then
    fail "Could not stop $faucet to check the wallet. Nothing was changed."
  fi
  address=$(as_service "$new_shielded_csv" faucet --config "$candidate" address) \
    || refuse "shielded_csv faucet address failed"
  [ "$address" = "$r_recipient" ] || refuse "shielded_csv faucet address printed ${address:-nothing}"
  if node_ready && verify_installed_network \
    && [ "$(top "$config" ledger_start_permit)" = "$permit" ] \
    && [ ! -e "$permit" ] && [ ! -L "$permit" ]; then
    previous=$(mktemp -d "$record_dir/.previous-release.XXXXXXXXXX") \
      || refuse "could not make space for rollback files"
    cp -p "$bin_dir/shielded_csv" "$config" "$etc/node.env" "$unit_dir/$node.service" "$previous/" \
      || refuse "could not save the installed node release for rollback"
    if [ -e "$unit_dir/$faucet.service" ]; then
      cp -p "$unit_dir/$faucet.service" "$previous/" \
        || refuse "could not save the installed faucet unit for rollback"
    fi
    restore_on_failure=1
  fi
else
  systemctl stop "$faucet" 2>/dev/null || true
  echo "starting a new network ($network, nonce $nonce): no network of this identity has started on this host"
  # The outgoing identity never names a network again: retired, durably,
  # before anything of its network moves or its record is replaced.
  if [ -e "$record" ] && ! { [ -e "$retired" ] && grep -qxF "$r_network" "$retired"; }; then
    install -d -m 700 "$record_dir"
    { [ ! -e "$retired" ] || cat "$retired"; printf '%s\n' "$r_network"; } | replace "$retired"
    echo "retired the network before ($r_network)"
  fi
  systemctl stop "$node" 2>/dev/null || true
  if systemctl is-active --quiet "$node"; then
    fail "refusing to start a new network over a running node"
  fi
  # No config of the network before stays for a start to find.
  rm -f "$config"
  sync "$etc"
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  if [ -d "$node_dir" ]; then
    backup=$node_dir.bak-$stamp
    mkdir "$backup" || fail "$backup exists already: deploy again"
    shopt -s dotglob nullglob
    for entry in "$node_dir"/*; do
      [ "${entry##*/}" = courier ] || mv "$entry" "$backup/"
    done
    shopt -u dotglob nullglob
    if rmdir "$backup" 2>/dev/null; then :; else
      echo "the node data of the network before is in $backup"
    fi
  fi
  if [ -e "$faucet_dir" ]; then
    [ ! -e "$faucet_dir.bak-$stamp" ] || fail "$faucet_dir.bak-$stamp exists already: deploy again"
    mv "$faucet_dir" "$faucet_dir.bak-$stamp"
    echo "the faucet of the network before is in $faucet_dir.bak-$stamp"
  fi
  install -d -o "$user" -g "$group" "$node_dir" "$faucet_dir"
  address=$(as_service "$new_shielded_csv" faucet --config "$candidate" address) \
    || fail "shielded_csv faucet address could not make the new network's faucet wallet"
  [[ $address =~ $hex ]] || fail "shielded_csv faucet address printed no address"
  # The permit for the node to initialise the new network's ledger, before
  # the record: a recorded network whose ledger the node has not
  # initialised always has its permit. The node removes it once the ledger's
  # first checkpoint is durable.
  install -d -o "$user" -g "$group" -m 700 "$permit_dir"
  printf '%s\n' "$nonce" | replace "$permit" "$user:$group"
  # The record, whole and durable before any config names its recipient: a
  # crash that lost it would leave a config no record vouches for.
  write_record "$network" "$nonce" "$address" "$amount"
  echo "recorded the new network: $network, nonce $nonce, genesis deposit to $address; the node initialises its ledger under $permit"
fi

mv "$new_shielded_csv" "$bin_dir/shielded_csv"

filled=$(sed "/^\[genesis_deposit\]\$/,/^\[/s/^recipient = \"FAUCET_ADDRESS\"\$/recipient = \"$address\"/" "$candidate")
printf '%s\n' "$filled" > "$candidate"
[ "$(setting "$candidate" genesis_deposit recipient)" = "\"$address\"" ] || fail "the genesis deposit recipient was not filled in"
mv "$candidate" "$config"
sync "$config" "$etc"
install -m 640 -g "$group" "$stage/node.env" "$etc/node.env"
install -m 644 "$stage/shieldedcsv-node.service" "$stage/shieldedcsv-faucet.service" "$unit_dir/"
rm "$stage/node.env"
systemctl daemon-reload
systemctl enable "$node"
if [ -n "$recorded" ]; then
  if ! run_node restart; then
    status=$(node_status)
    if [ "$status" = 77 ]; then
      why="exit status 77: the candidate found no ledger checkpoint and no start permit in its configuration"
    elif [ "$status" = 65 ]; then
      why="exit status 65: the node refused its data"
    else
      why="exit status ${status:-unknown}"
    fi
    fail "shieldedcsv-node is not healthy ($why). Nothing was reset: a deploy never starts a started network over. Its data in $node_dir, the faucet's wallet and $record are left in place, and no new wallet or start permit was made. $new_network"
  fi
else
  run_node start || fail "the new network's node is not healthy (exit status $(node_status)). Its record and its start permit ($permit) are in place: unless it has stopped for good, the unit restarts it until it initialises the ledger and consumes the permit, and the next deploy of $network resumes it, or initialises it under the same permit. $new_network"
fi
