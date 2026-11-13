#!/usr/bin/env bash
# Reload only. Keep the previous main config and L2 site on every failure.
set -euo pipefail
stage=$1
config_dir=${2:-/etc/caddy}
caddy=${CADDY_BIN:-/usr/local/bin/caddy}
exec 9>"${CADDY_LOCK_FILE:-/run/lock/glasscoins-caddy.lock}"
flock 9
source "$(dirname "$0")/recover-l2-caddy.sh"
recover_l2_caddy "$config_dir" "$caddy"
# A failed or interrupted main transaction retains its recovery snapshot.
# Leave that saved generation coherent until main recovery finishes.
if [ -e "${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}" ]; then
  echo "main Caddy deployment is pending; finish or recover it before deploying L2" >&2
  exit 1
fi
systemctl is-active --quiet caddy || { echo "Caddy must already be running" >&2; exit 1; }
[ -f "$config_dir/Caddyfile" ] || exit 1
if [ "$(systemctl show -p CanReload --value caddy)" != yes ] || [ ! -S "${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}" ]; then
  echo "Caddy needs its private admin socket and reload-capable unit; upgrade the main deployment before deploying L2" >&2
  exit 1
fi
saved=$(mktemp -d "$config_dir/.l2-prepare.XXXXXXXX")
cp -p "$config_dir/Caddyfile" "$saved/Caddyfile"
mkdir -p "$config_dir/sites"
if [ -f "$config_dir/sites/l2.caddy" ]; then cp -p "$config_dir/sites/l2.caddy" "$saved/l2.caddy"; fi
mv "$saved" "$config_dir/.l2-rollback"
saved="$config_dir/.l2-rollback"
sync
rollback() {
  recover_l2_caddy "$config_dir" "$caddy"
}
trap rollback ERR
trap 'exit 1' HUP INT TERM
trap 'status=$?; if [ "$status" -ne 0 ]; then rollback || true; fi' EXIT
install -m 644 "$stage/l2.caddy" "$config_dir/sites/l2.caddy"
import="import $config_dir/sites/*.caddy"
if ! grep -qxF "$import" "$config_dir/Caddyfile"; then printf '\n%s\n' "$import" >> "$config_dir/Caddyfile"; fi
if ! "$caddy" validate --config "$config_dir/Caddyfile" || ! systemctl reload caddy || ! systemctl is-active --quiet caddy; then
  rollback
  exit 1
fi

retired=$(mktemp -d "$config_dir/.l2-complete.XXXXXXXX")
rmdir "$retired"
mv "$saved" "$retired"
rm -rf "$retired"
