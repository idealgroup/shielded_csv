#!/usr/bin/env bash
# Main deployment only; caller holds glasscoins-caddy.lock. Preserve a previous
# coherent generation across the install/app SSH phases and activation failures.
set -euo pipefail
restart_marker=${1:-${CADDY_RESTART_MARKER:-/etc/caddy/restart-required}}
admin_socket=${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}
snapshot=${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
helpers=$(cd "$(dirname "$0")" && pwd)
[ -f "$snapshot/ready" ] || { echo "Caddy rollback snapshot unavailable: $snapshot" >&2; exit 1; }
action=install
prior_attempt=no
if [ -f "$snapshot/activation-attempted" ]; then prior_attempt=yes; fi
on_error() {
  status=$?
  trap - ERR
  rollback_action=$action
  if [ "$action" = install ] && [ "$prior_attempt" = no ]; then rollback_action=unactivated; fi
  if ! bash "$helpers/rollback-caddy.sh" "$restart_marker" "$rollback_action"; then
    echo "Caddy rollback failed; retained recovery snapshot at $snapshot" >&2
  fi
  exit "$status"
}
trap on_error ERR
# Derive restart necessity from the durable assets too: even an interrupted
# installation with a lost marker must activate the new binary and unit.
restart=no
for name in binary unit; do
  path=${!name}
  if [ ! -f "$snapshot/$name.present" ] || ! cmp -s "$snapshot/$name" "$path"; then restart=yes; fi
done
systemctl daemon-reload
systemctl enable caddy
if ! systemctl is-active --quiet caddy; then
  next_action=start
elif [ "$restart" = yes ] || [ -f "$restart_marker" ] || [ ! -S "$admin_socket" ]; then
  next_action=restart
else
  next_action=reload
fi
touch "$snapshot/activation-attempted"
sync
action=$next_action
systemctl "$action" caddy
# A successful ExecStart/ExecReload alone is not proof that the service stayed up.
sleep "${CADDY_HEALTH_DELAY:-2}"
systemctl is-active --quiet caddy
trap - ERR
rm -rf "$snapshot"
rm -f "$restart_marker"
