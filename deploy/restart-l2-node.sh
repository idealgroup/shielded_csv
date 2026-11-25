#!/usr/bin/env bash
# Called only by the L2 deploy, after installation. Never discard signed
# state, with one exception the node itself names.
#
# Status 65: the node cannot resume its ledger. The ledger files move to a
# dated backup and the node replays the retained signed-block log.
# Status 66: the log is of another consensus version, so no replay of it can
# succeed and its network ends here. The log and the queue move to the dated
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
# untouched.
set -euo pipefail
stage=$1
node_dir=${2:-/var/lib/glasscoins/node-l2}
binary=${3:-/usr/local/bin/glass-l2}
unit=glasscoins-node-l2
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
  bash "$stage/wait-l2-ready.sh" || true
  echo "::error title=The L2 node needs draining first::The data directory was written by a build without DA publication records, and what it published has not settled. The previous binary is running again: pause submissions until it has published everything and its newest landing is 6 blocks deep, then deploy again."
}
handled=
systemctl restart "$unit"
until bash "$stage/wait-l2-ready.sh"; do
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
    echo "refusing to rebuild a running L2 node" >&2
    exit 1
  fi
  backup=$(mktemp -d "${node_dir}.bak-$(date -u +%Y%m%dT%H%M%SZ).XXXXXXXX")
  if [ -z "$mode" ]; then
    echo "rebuilding the L2 ledger; retaining signed state; old ledger: $backup"
  else
    # A line of its own on the job page: every coin of the old network is gone.
    echo "::warning title=The L2 demo started a new network::The signed-block log was of another consensus version, so the old network could not continue. Its ledger, log and queue are in $backup."
  fi
  bash "$stage/rebuild-l2-ledger.sh" "$node_dir/archive" "$backup" $mode
  systemctl reset-failed "$unit"
  systemctl start "$unit"
done
