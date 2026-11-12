#!/usr/bin/env bash
# Main installation phase. Its durable snapshot is finalized only by a later
# successful activation, so the separate app-install SSH phase may safely fail.
set -euo pipefail
stage=$1
version=$2
checksum=$3
helpers=$(cd "$(dirname "$0")" && pwd)
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
config=${CADDY_CONFIG:-/etc/caddy/Caddyfile}
restart_marker=${CADDY_RESTART_MARKER:-/etc/caddy/restart-required}
install -d -m 755 "$(dirname "$config")" "$(dirname "$config")/sites"
bash "$helpers/prepare-caddy.sh"
on_error() {
  status=$?
  trap - ERR
  if ! bash "$helpers/rollback-caddy.sh" "$restart_marker" install; then
    echo "Caddy rollback failed; retained recovery snapshot at ${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}" >&2
  fi
  exit "$status"
}
trap on_error ERR
if ! "$binary" version 2>/dev/null | grep -q "^v$version "; then
  curl -fsSL -o "$stage/caddy.tar.gz" "https://github.com/caddyserver/caddy/releases/download/v$version/caddy_${version}_linux_amd64.tar.gz"
  echo "$checksum  $stage/caddy.tar.gz" | sha512sum --check --strict -
  tar xzf "$stage/caddy.tar.gz" -C "$stage" caddy
  touch "$restart_marker"
  sync
  install -m 755 "$stage/caddy" "$binary"
fi
id caddy >/dev/null 2>&1 || useradd --system --home-dir /var/lib/caddy --create-home --shell /usr/sbin/nologin caddy
if ! cmp -s "$stage/caddy.service" "$unit"; then
  touch "$restart_marker"
  sync
fi
install -m 644 "$stage/Caddyfile" "$config"
install -m 644 "$stage/caddy.service" "$unit"
"$binary" validate --config "$config"
trap - ERR
