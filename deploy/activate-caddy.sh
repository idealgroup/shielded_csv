#!/usr/bin/env bash
# Main deployment only; caller holds glasscoins-caddy.lock. Keep the marker
# until activation succeeds, including across failed/interrupted deployments.
set -euo pipefail
restart_marker=${1:-/etc/caddy/restart-required}
admin_socket=${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}
systemctl enable caddy
if ! systemctl is-active --quiet caddy; then
  systemctl start caddy
elif [ -f "$restart_marker" ] || [ ! -S "$admin_socket" ]; then
  systemctl restart caddy
else
  systemctl reload caddy
fi
rm -f "$restart_marker"
