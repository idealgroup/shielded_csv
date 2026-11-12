#!/usr/bin/env bash
# Reload only. Keep the previous main config and L2 site on every failure.
set -euo pipefail
stage=$1
config_dir=${2:-/etc/caddy}
caddy=${CADDY_BIN:-/usr/local/bin/caddy}
exec 9>"${CADDY_LOCK_FILE:-/run/lock/glasscoins-caddy.lock}"
flock 9
# Main installation and activation happen in separate SSH phases. Its saved
# generation must stay coherent until activation or rollback finishes.
if [ -e "${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}" ] || [ -e "${CADDY_RESTART_MARKER:-/etc/caddy/restart-required}" ]; then
  echo "main Caddy deployment is pending; finish or recover it before deploying L2" >&2
  exit 1
fi
systemctl is-active --quiet caddy || { echo "Caddy must already be running" >&2; exit 1; }
[ -f "$config_dir/Caddyfile" ] || exit 1
if [ "$(systemctl show -p CanReload --value caddy)" != yes ] || [ ! -S "${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}" ]; then
  echo "Caddy needs its private admin socket and reload-capable unit; upgrade the main deployment before deploying L2" >&2
  exit 1
fi
saved=$(mktemp -d)
cp -p "$config_dir/Caddyfile" "$saved/Caddyfile"
mkdir -p "$config_dir/sites"
if [ -f "$config_dir/sites/l2.caddy" ]; then cp -p "$config_dir/sites/l2.caddy" "$saved/l2.caddy"; fi
rollback() {
  cp -p "$saved/Caddyfile" "$config_dir/Caddyfile"
  if [ -f "$saved/l2.caddy" ]; then cp -p "$saved/l2.caddy" "$config_dir/sites/l2.caddy"; else rm -f "$config_dir/sites/l2.caddy"; fi
  "$caddy" validate --config "$config_dir/Caddyfile" && systemctl reload caddy || true
}
trap 'rm -rf "$saved"' EXIT
trap rollback ERR
install -m 644 "$stage/l2.caddy" "$config_dir/sites/l2.caddy"
import="import $config_dir/sites/*.caddy"
if ! grep -qxF "$import" "$config_dir/Caddyfile"; then printf '\n%s\n' "$import" >> "$config_dir/Caddyfile"; fi
if ! "$caddy" validate --config "$config_dir/Caddyfile" || ! systemctl reload caddy || ! systemctl is-active --quiet caddy; then
  rollback
  exit 1
fi
