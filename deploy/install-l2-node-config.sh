#!/usr/bin/env bash
# Readiness failure retains the candidate and running node. Only a corrected,
# uncommitted first identity may reset derived startup state, into a backup.
set -euo pipefail
stage=$1
config_dir=${2:-/etc/glasscoins}
node_dir=${3:-/var/lib/glasscoins/node-l2}
pending="$config_dir/l2-config-pending"
config=glass_coins_l2.toml
pin=candidate.toml

if [ -d "$pending" ]; then
  # The saved baseline and intended candidate are durable identity witnesses;
  # the installed file may be missing or torn after an interrupted older install.
  python3 "$stage/verify-l2-network.py" "$pending/$config" "$stage/$config"
  if [ -f "$pending/$config" ]; then
    if [ -f "$pending/$pin" ]; then
      python3 "$stage/verify-l2-network.py" --require-origin "$pending/$pin" "$stage/$config"
    elif ! python3 "$stage/verify-l2-network.py" --require-origin "$pending/$config" "$stage/$config" >/dev/null 2>&1; then
      # Older snapshots did not save their candidate. A legacy baseline with
      # no origin cannot authorize changing an origin already adopted in flight.
      python3 "$stage/verify-l2-network.py" --require-origin "$config_dir/$config" "$stage/$config"
    fi
  else
    witness="$pending/$pin"
    if [ ! -f "$witness" ]; then witness="$config_dir/$config"; fi
    needs_reset=yes
    if [ -f "$config_dir/$config" ] && python3 "$stage/verify-l2-network.py" --require-complete "$config_dir/$config" "$config_dir/$config" >/dev/null 2>&1; then
      # Older helpers could leave pin B with complete installed config A. A
      # reboot may have run A: its actual identity takes precedence over intent.
      if python3 "$stage/verify-l2-network.py" --require-complete "$config_dir/$config" "$stage/$config" >/dev/null 2>&1; then needs_reset=no; fi
    elif [ -f "$witness" ] && python3 "$stage/verify-l2-network.py" --require-origin "$witness" "$stage/$config" >/dev/null 2>&1; then
      # Missing/incomplete installed files remain repairable from the pin.
      needs_reset=no
    fi
    if [ "$needs_reset" = yes ]; then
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
      # The enabled unit must not boot A against reset data while pin/config B
      # are being installed. Keep A intact until the authoritative check passes.
      rm -f "$config_dir/$config"
      sync
      if [ -d "$node_dir" ]; then
        backup=$(mktemp -d "${node_dir}.bak-$(date -u +%Y%m%dT%H%M%SZ).XXXXXXXX")
        rmdir "$backup"
        mv "$node_dir" "$backup"
        echo "backed up uncommitted L2 startup state: $backup"
      fi
      install -d -o glasscoins -g glasscoins "$node_dir"
    fi
  fi
  # Publish the pin before any installed config/env replacement, including
  # after correcting a first identity. Its directory remains private.
  pin_tmp=$(mktemp "$pending/.candidate.XXXXXXXX")
  cp -p "$stage/$config" "$pin_tmp"
  mv -f "$pin_tmp" "$pending/$pin"
else
  if [ ! -f "$config_dir/$config" ]; then
    python3 "$stage/check-l2-uncommitted.py" "$config_dir" "$node_dir"
  fi
  python3 "$stage/verify-l2-network.py" "$config_dir/$config" "$stage/$config"
  saved=$(mktemp -d "$config_dir/.l2-config.XXXXXXXX")
  for name in "$config" node-l2.env; do
    if [ -f "$config_dir/$name" ]; then cp -p "$config_dir/$name" "$saved/$name"; fi
  done
  cp -p "$stage/$config" "$saved/$pin"
  mv "$saved" "$pending"
fi
install_tmp=""
trap 'if [ -n "$install_tmp" ]; then rm -f "$install_tmp"; fi' EXIT
trap 'exit 1' HUP INT TERM
for name in "$config" node-l2.env; do
  # Never expose a truncated TOML or environment file to a restarting service.
  install_tmp=$(mktemp "$config_dir/.${name}.XXXXXXXX")
  install -m 640 -o root -g glasscoins "$stage/$name" "$install_tmp"
  mv -f "$install_tmp" "$config_dir/$name"
  install_tmp=""
done
# No error trap stops the service: a readiness deadline is not a node failure.
bash "$stage/restart-l2-node.sh" "$stage" "$node_dir"
retired=$(mktemp -d "$config_dir/.l2-complete.XXXXXXXX")
rmdir "$retired"
mv "$pending" "$retired"
rm -rf "$retired"
