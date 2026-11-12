#!/usr/bin/env bash
# Called only by the L2 deploy, after installation. Never discard signed state.
set -euo pipefail
stage=$1
node_dir=${2:-/var/lib/glasscoins/node-l2}
unit=glasscoins-node-l2
systemctl restart "$unit"
if ! bash "$stage/wait-l2-ready.sh"; then
  [ "$(systemctl show -p ExecMainStatus --value "$unit")" = 65 ] || exit 1
  systemctl stop "$unit"
  if systemctl is-active --quiet "$unit"; then
    echo "refusing to rebuild a running L2 node" >&2
    exit 1
  fi
  backup=$(mktemp -d "${node_dir}.bak-$(date -u +%Y%m%dT%H%M%SZ).XXXXXXXX")
  echo "rebuilding the L2 ledger; retaining signed state; old ledger: $backup"
  bash "$stage/rebuild-l2-ledger.sh" "$node_dir/archive" "$backup"
  systemctl reset-failed "$unit"
  systemctl start "$unit"
  bash "$stage/wait-l2-ready.sh"
fi
