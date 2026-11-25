#!/usr/bin/env bash
# Called only by the staging deploy, after installation: restart the node and
# wait until it serves. Never discard signed state, with one exception the
# node itself names.
#
# Status 65: the node cannot resume its ledger. The ledger files move to a
# dated backup and the node replays the retained signed-block log.
# Status 66: the log is of another consensus version, so no replay of it can
# succeed and its network ends here. The log and the queue move to a dated
# backup with the ledger, and the node starts a new network from the same
# scan start height, where it skips the old network's batches.
# Status 75: the data directory is an older build's, without DA publication
# records, and what that build published has not settled. Nothing in it was
# changed, and only the older build can carry those publications on: the
# binary installed before this deploy is put back and started, and the
# deploy fails. Deploy again once it has published everything, with
# submissions paused, and its newest landing is 6 blocks deep.
# A version change shows as 65 and then 66, so each is handled at most once.
# Any other failure, a damaged log among them, fails here with the data
# untouched. That includes status 78: a bridge claim log holding a record
# the node's verifier cannot decode or does not decide, whether written under
# another verifier or corrupted (the node unit does not restart on it). No
# ledger rebuild changes that, and the log records payouts, so it is left to
# an operator. The courier's data and the
# bridge's claim log are never moved.
set -euo pipefail
stage=$1
data_dir=${2:-/var/lib/glass-faucet-test}
binary=${3:-/opt/glass-faucet-test/glass}
unit=glass-faucet-test-node
# Ready when the vRPC, the validator and the bridge answer. A rebuilt ledger
# replays the network first, hence the long wait; a unit that has stopped for
# good ends it early.
ready() {
  deadline=$(( $(date +%s) + 1800 ))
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
# Put the binary installed before this deploy back (status 75).
restore_previous() {
  if [ ! -f "$binary.previous" ]; then
    echo "no previous binary to put back at $binary.previous" >&2
    return
  fi
  systemctl stop "$unit"
  install -m 755 "$binary.previous" "$binary"
  systemctl reset-failed "$unit" 2>/dev/null || true
  systemctl start "$unit"
  ready || true
  echo "::error title=The staging node needs draining first::The data directory was written by a build without DA publication records, and what it published has not settled. The previous binary is running again: pause submissions until it has published everything and its newest landing is 6 blocks deep, then deploy again."
}
handled=
systemctl restart "$unit"
until ready; do
  status=$(systemctl show -p ExecMainStatus --value "$unit")
  case "$status:$handled" in
    65:) mode= ;;
    66:|66:65) mode=new-network ;;
    75:*) restore_previous; exit 1 ;;
    *) exit 1 ;;
  esac
  handled=$status
  systemctl stop "$unit"
  if systemctl is-active --quiet "$unit"; then
    echo "refusing to rebuild a running staging node" >&2
    exit 1
  fi
  backup=$data_dir/node-ledger.bak-$(date -u +%Y%m%dT%H%M%SZ)-$status
  if [ -z "$mode" ]; then
    echo "the node cannot resume its data; rebuilding the ledger, old files in $backup"
  else
    # A line of its own on the job page: every coin of the old network is gone.
    echo "::warning title=Staging started a new network::The signed-block log was of another consensus version, so the old network could not continue. Its ledger, log and queue are in $backup."
  fi
  bash "$stage/rebuild-l2-ledger.sh" "$data_dir/node-v12/archive" "$backup" $mode
  systemctl reset-failed "$unit" 2>/dev/null || true
  systemctl start "$unit"
done
