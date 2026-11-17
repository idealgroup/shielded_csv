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
# A version change shows as 65 and then 66, so each is handled at most once.
# Any other failure, a damaged log among them, fails here with the data
# untouched.
set -euo pipefail
stage=$1
node_dir=${2:-/var/lib/glasscoins/node-l2}
unit=glasscoins-node-l2
handled=
systemctl restart "$unit"
until bash "$stage/wait-l2-ready.sh"; do
  status=$(systemctl show -p ExecMainStatus --value "$unit")
  case "$status:$handled" in
    65:) mode= ;;
    66:|66:65) mode=new-network ;;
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
