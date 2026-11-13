#!/usr/bin/env bash
# Readiness failure retains the candidate and running node. Only a corrected,
# uncommitted first identity may reset derived startup state, into a backup.
set -euo pipefail
stage=$1
config_dir=${2:-/etc/glasscoins}
node_dir=${3:-/var/lib/glasscoins/node-l2}
pending="$config_dir/l2-config-pending"
config=glass_coins_l2.toml

if [ -d "$pending" ]; then
  # An earlier installed identity is never reset by a failed deployment.
  python3 "$stage/verify-l2-network.py" "$pending/$config" "$stage/$config"
  if [ ! -f "$config_dir/$config" ] || ! python3 "$stage/verify-l2-network.py" "$config_dir/$config" "$stage/$config" >/dev/null 2>&1; then
    python3 "$stage/check-l2-uncommitted.py" "$config_dir" "$node_dir" || {
      echo 'refusing to replace an established or signed L2 network identity' >&2
      exit 1
    }
    was_running=no
    if systemctl is-active --quiet glasscoins-node-l2; then was_running=yes; fi
    systemctl stop glasscoins-node-l2
    if systemctl is-active --quiet glasscoins-node-l2; then
      echo 'refusing to reset a running L2 node' >&2
      exit 1
    fi
    # Close the race with the still-running first attempt. Restore its process
    # if it accepted activity between the initial check and systemctl stop.
    if ! python3 "$stage/check-l2-uncommitted.py" "$config_dir" "$node_dir"; then
      if [ "$was_running" = yes ]; then systemctl start glasscoins-node-l2; fi
      echo 'L2 state changed before reset; retained its identity and data' >&2
      exit 1
    fi
    if [ -d "$node_dir" ]; then
      backup=$(mktemp -d "${node_dir}.bak-$(date -u +%Y%m%dT%H%M%SZ).XXXXXXXX")
      rmdir "$backup"
      mv "$node_dir" "$backup"
      echo "backed up uncommitted L2 startup state: $backup"
    fi
    install -d -o glasscoins -g glasscoins "$node_dir"
  fi
else
  if [ ! -f "$config_dir/$config" ]; then
    python3 "$stage/check-l2-uncommitted.py" "$config_dir" "$node_dir"
  fi
  python3 "$stage/verify-l2-network.py" "$config_dir/$config" "$stage/$config"
  saved=$(mktemp -d "$config_dir/.l2-config.XXXXXXXX")
  for name in "$config" node-l2.env; do
    if [ -f "$config_dir/$name" ]; then cp -p "$config_dir/$name" "$saved/$name"; fi
  done
  mv "$saved" "$pending"
fi
trap 'exit 1' HUP INT TERM
for name in "$config" node-l2.env; do
  install -m 640 -o root -g glasscoins "$stage/$name" "$config_dir/$name"
done
# No error trap stops the service: a readiness deadline is not a node failure.
bash "$stage/restart-l2-node.sh" "$stage" "$node_dir"
retired=$(mktemp -d "$config_dir/.l2-complete.XXXXXXXX")
rmdir "$retired"
mv "$pending" "$retired"
rm -rf "$retired"
