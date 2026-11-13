#!/usr/bin/env bash
# Source only while holding the shared Caddy lock. Keep the snapshot on failure.
recover_l2_caddy() {
  local config_dir=$1 caddy=$2 saved="$1/.l2-rollback"
  [ -d "$saved" ] || return 0
  cp -p "$saved/Caddyfile" "$config_dir/Caddyfile" || return 1
  if [ -f "$saved/l2.caddy" ]; then
    cp -p "$saved/l2.caddy" "$config_dir/sites/l2.caddy" || return 1
  else
    rm -f "$config_dir/sites/l2.caddy" || return 1
  fi
  "$caddy" validate --config "$config_dir/Caddyfile" || return 1
  # Restoring files also works while Caddy is stopped. Main deployment/recovery
  # owns activation; a reload here must not prevent it from starting the service.
  local state
  if ! state=$(systemctl show -p ActiveState --value caddy); then
    echo 'could not query Caddy activity; retained L2 recovery snapshot' >&2
    return 1
  fi
  case "$state" in
    active|reloading|refreshing) systemctl reload caddy || return 1 ;;
    inactive|failed) ;;
    *) echo "cannot determine stable Caddy activity: ${state:-empty response}; retained L2 recovery snapshot" >&2; return 1 ;;
  esac
  local retired
  retired=$(mktemp -d "$config_dir/.l2-complete.XXXXXXXX") || return 1
  rmdir "$retired" && mv "$saved" "$retired" || return 1
  rm -rf "$retired"
}
