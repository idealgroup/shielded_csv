#!/usr/bin/env bash
# Restore the previous binary, unit and main configuration as one deployment
# generation. Never discard the snapshot or marker when recovery itself fails.
set -euo pipefail
restart_marker=${1:-/etc/caddy/restart-required}
action=${2:-restart}
snapshot=${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
config=${CADDY_CONFIG:-/etc/caddy/Caddyfile}
[ -f "$snapshot/ready" ] || { echo "Caddy rollback snapshot unavailable: $snapshot" >&2; exit 1; }
touch "$restart_marker"
active=no
if systemctl is-active --quiet caddy; then active=yes; fi
was_active=$(cat "$snapshot/was-active")
keep_runtime=no
# A failed validation did not activate its new files, and a failed reload
# leaves the old daemon serving. Preserve that daemon when its state is known.
if [ "$active" = yes ] && [ "$was_active" = yes ] && { [ "$action" = unactivated ] || [ "$action" = reload ] || { [ "$action" = install ] && [ ! -f "$snapshot/activation-attempted" ]; }; }; then
  keep_runtime=yes
elif [ "$active" = yes ]; then
  systemctl stop caddy
fi
for name in binary unit config; do
  path=${!name}
  if [ -f "$snapshot/$name.present" ]; then
    install -d "$(dirname "$path")"
    tmp=$(mktemp "${path}.rollback.XXXXXXXX")
    cp -p "$snapshot/$name" "$tmp"
    mv -f "$tmp" "$path"
  else
    rm -f "$path"
  fi
done
systemctl daemon-reload
if [ "$was_active" = yes ]; then
  if [ "$keep_runtime" = yes ]; then
    if [ "$action" = reload ]; then systemctl reload caddy; fi
  else
    systemctl reset-failed caddy || true
    systemctl start caddy
  fi
  sleep "${CADDY_HEALTH_DELAY:-2}"
  systemctl is-active --quiet caddy
fi
sync
rm -rf "$snapshot"
rm -f "$restart_marker"
echo "Caddy activation failed; restored the previous installation" >&2
