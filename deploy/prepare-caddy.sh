#!/usr/bin/env bash
# Main deployment only; the caller holds glasscoins-caddy.lock. Snapshot the
# last coherent installation once, before replacing any Caddy asset. An
# interrupted deployment must not replace that snapshot with its partial files.
set -euo pipefail
snapshot=${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
config=${CADDY_CONFIG:-/etc/caddy/Caddyfile}
if [ -e "$snapshot" ]; then
  [ -f "$snapshot/ready" ] || { echo "incomplete Caddy rollback snapshot: $snapshot" >&2; exit 1; }
  exit 0
fi
umask 077
parent=$(dirname "$snapshot")
install -d -m 700 "$parent"
saved=$(mktemp -d "$parent/.caddy-rollback.XXXXXXXX")
trap 'rm -rf "$saved"' EXIT
for name in binary unit config; do
  path=${!name}
  if [ -f "$path" ]; then
    cp -p "$path" "$saved/$name"
    touch "$saved/$name.present"
  fi
done
if systemctl is-active --quiet caddy; then printf 'yes\n' > "$saved/was-active"; else printf 'no\n' > "$saved/was-active"; fi
printf '1\n' > "$saved/ready"
mv "$saved" "$snapshot"
# The snapshot and its directory entry must survive before installation starts.
sync
