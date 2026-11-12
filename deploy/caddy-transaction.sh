#!/usr/bin/env bash
# Main deployment only. One host lock covers installation and activation; the
# durable snapshot is the sole recovery record after an interrupted process.
set -eEuo pipefail
snapshot=${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
config=${CADDY_CONFIG:-/etc/caddy/Caddyfile}
admin_socket=${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}
script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")

read_manifest() {
  [ -f "$snapshot/manifest" ] || { echo "incomplete Caddy recovery snapshot: $snapshot" >&2; return 1; }
  { read -r format; read -r was_active; read -r phase; read -r assets; } < "$snapshot/manifest"
  [ "$format" = 1 ] && [[ "$was_active" = yes || "$was_active" = no ]] || return 1
  case "$phase" in prepared|start|restart|reload) ;; *) return 1 ;; esac
  [[ "$assets" =~ ^[01]{3}$ ]] || return 1
  local offset=0 name
  for name in binary unit config; do
    if [ "${assets:$offset:1}" = 1 ]; then
      [ -f "$snapshot/$name" ] || { echo "incomplete Caddy recovery snapshot: missing $name" >&2; return 1; }
    else
      [ ! -e "$snapshot/$name" ] || return 1
    fi
    offset=$((offset + 1))
  done
}
write_manifest() {
  local next=$1 tmp
  tmp=$(mktemp "$snapshot/manifest.XXXXXXXX")
  printf '1\n%s\n%s\n%s\n' "$was_active" "$next" "$assets" > "$tmp"
  mv -f "$tmp" "$snapshot/manifest"
  sync
}
prepare() {
  # Only a successful recovery may remove an earlier generation. Never make
  # the partially installed files the new rollback baseline.
  [ ! -e "$snapshot" ] || return 1
  umask 077
  local parent saved name path
  parent=$(dirname "$snapshot")
  install -d -m 700 "$parent"
  saved=$(mktemp -d "$parent/.caddy-rollback.XXXXXXXX")
  assets=""
  for name in binary unit config; do
    path=${!name}
    if [ -f "$path" ]; then
      cp -p "$path" "$saved/$name"
      assets="${assets}1"
    else
      assets="${assets}0"
    fi
  done
  was_active=no
  if systemctl is-active --quiet caddy; then was_active=yes; fi
  printf '1\n%s\nprepared\n%s\n' "$was_active" "$assets" > "$saved/manifest"
  mv "$saved" "$snapshot"
  sync
}
finish() {
  # Commit removal of the active recovery record before deleting its files.
  # A killed cleanup must never resurrect a partly deleted rollback baseline.
  local retired
  retired=$(mktemp -d "$(dirname "$snapshot")/.caddy-complete.XXXXXXXX")
  rmdir "$retired"
  mv "$snapshot" "$retired"
  sync
  rm -rf "$retired" || { echo "Caddy recovery record retired; could not remove completed snapshot at $retired" >&2; return 1; }
}
restore() {
  read_manifest
  # An in-process preparation failure knows no runtime command ran. A later
  # process instead obeys the durable phase, which may represent an attempt
  # whose successful result was lost before the process died.
  local action=${1:-$phase} active=no keep_runtime=no name path tmp
  if systemctl is-active --quiet caddy; then active=yes; fi
  if [ "$active" = yes ] && [ "$was_active" = yes ] && { [ "$action" = prepared ] || [ "$action" = reload ]; }; then
    keep_runtime=yes
  elif [ "$active" = yes ]; then
    systemctl stop caddy
  fi
  for name in binary unit config; do
    path=${!name}
    if [ -f "$snapshot/$name" ]; then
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
  finish
}

# Recovery is a separate shell so its failures remain fatal even when the
# caller handles its exit status. The unchanged snapshot permits another try.
if [ "${1:-}" = recover ] || [ "${1:-}" = _recover ]; then
  if [ "$1" = recover ]; then
    exec 9>"${CADDY_LOCK_FILE:-/run/lock/glasscoins-caddy.lock}"
    flock 9
  fi
  trap 'status=$?; if [ "$status" -ne 0 ] && [ -e "$snapshot" ]; then echo "Caddy recovery failed; retained recovery snapshot at $snapshot" >&2; fi' EXIT
  if [ "$#" -ge 2 ]; then restore "$2"; else restore; fi
  exit 0
fi
[ "${1:-}" = deploy ] || { echo "usage: $0 deploy STAGE VERSION SHA512 | recover" >&2; exit 64; }
stage=$2
version=$3
checksum=$4
exec 9>"${CADDY_LOCK_FILE:-/run/lock/glasscoins-caddy.lock}"
flock 9
if [ -e "$snapshot" ]; then bash "$script" _recover; fi
prepare
runtime_action=prepared
on_error() {
  status=$?
  trap - ERR
  if ! bash "$script" _recover "$runtime_action" && [ -e "$snapshot" ]; then
    echo "Caddy rollback failed; retained recovery snapshot at $snapshot" >&2
  fi
  exit "$status"
}
trap on_error ERR
install -d -m 755 "$(dirname "$config")" "$(dirname "$config")/sites"
if ! "$binary" version 2>/dev/null | grep -q "^v$version "; then
  curl -fsSL -o "$stage/caddy.tar.gz" "https://github.com/caddyserver/caddy/releases/download/v$version/caddy_${version}_linux_amd64.tar.gz"
  echo "$checksum  $stage/caddy.tar.gz" | sha512sum --check --strict -
  tar xzf "$stage/caddy.tar.gz" -C "$stage" caddy
  install -m 755 "$stage/caddy" "$binary"
fi
id caddy >/dev/null 2>&1 || useradd --system --home-dir /var/lib/caddy --create-home --shell /usr/sbin/nologin caddy
install -m 644 "$stage/Caddyfile" "$config"
install -m 644 "$stage/caddy.service" "$unit"
"$binary" validate --config "$config"
restart=no
for name in binary unit; do
  path=${!name}
  if [ ! -f "$snapshot/$name" ] || ! cmp -s "$snapshot/$name" "$path"; then restart=yes; fi
done
systemctl daemon-reload
systemctl enable caddy
if ! systemctl is-active --quiet caddy; then
  action=start
elif [ "$restart" = yes ] || [ ! -S "$admin_socket" ]; then
  action=restart
else
  action=reload
fi
write_manifest "$action"
runtime_action=$action
systemctl "$action" caddy
sleep "${CADDY_HEALTH_DELAY:-2}"
systemctl is-active --quiet caddy
trap - ERR
finish
