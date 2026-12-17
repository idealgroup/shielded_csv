#!/usr/bin/env bash
# Main deployment only. Keep the host lock through outside HTTPS acceptance.
set -euo pipefail
snapshot=${CADDY_ROLLBACK_DIR:-/var/lib/caddy-deploy/rollback}
binary=${CADDY_BIN:-/usr/local/bin/caddy}
unit=${CADDY_UNIT:-/etc/systemd/system/caddy.service}
config=${CADDY_CONFIG:-/etc/caddy/Caddyfile}
admin_socket=${CADDY_ADMIN_SOCK:-/run/caddy/admin.sock}
script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")

activity() {
  local state
  if ! state=$(systemctl show -p ActiveState --value caddy); then
    echo 'could not query Caddy activity' >&2
    return 1
  fi
  # A query error or transition is not an inactive baseline. Properties mode
  # reports inactive for a missing unit, so first installation still works.
  case "$state" in
    active|reloading|refreshing) printf 'yes\n' ;;
    inactive|failed) printf 'no\n' ;;
    *) echo "cannot determine stable Caddy activity: ${state:-empty response}" >&2; return 1 ;;
  esac
}
invocation() {
  local current
  if ! current=$(systemctl show -p InvocationID --value caddy); then
    echo 'could not query Caddy invocation' >&2
    return 1
  fi
  # A successful empty/zero property is genuinely unavailable (for example,
  # an inactive unit). A failed query must never look like a changed daemon.
  if [ -z "$current" ] || [ "$current" = 00000000000000000000000000000000 ]; then
    printf 'unknown\n'
    return 0
  fi
  [[ "$current" =~ ^[[:xdigit:]]{32}$ ]] || { echo 'invalid Caddy invocation response' >&2; return 1; }
  printf '%s\n' "$current"
}
read_manifest() {
  [ -f "$snapshot/manifest" ] || { echo "incomplete Caddy recovery snapshot: $snapshot" >&2; return 1; }
  { read -r format; read -r was_active; read -r phase; read -r assets; read -r was_enabled; read -r health_origin; read -r old_invocation; read -r candidate_invocation; read -r enable_attempted; } < "$snapshot/manifest"
  [ "$format" = 3 ] && [[ "$was_active" = yes || "$was_active" = no ]] || return 1
  case "$phase" in prepared|start|restart|reload|pending|healthy|rollback|rollback-prepared) ;; *) return 1 ;; esac
  [[ "$was_enabled" =~ ^[a-z-]*$ ]] || return 1
  [[ "$health_origin" = https://* ]] || return 1
  [[ "$old_invocation" = unknown || "$old_invocation" =~ ^[[:xdigit:]]{32}$ ]] || return 1
  [[ "$candidate_invocation" = unknown || "$candidate_invocation" =~ ^[[:xdigit:]]{32}$ ]] || return 1
  [[ "$enable_attempted" = yes || "$enable_attempted" = no ]] || return 1
  [[ "$assets" =~ ^[012]{3}$ ]] || return 1
  local offset=0 name
  for name in binary unit config; do
    case "${assets:$offset:1}" in
      2) [ -L "$snapshot/$name" ] || return 1 ;;
      1) [ -f "$snapshot/$name" ] && [ ! -L "$snapshot/$name" ] || { echo "incomplete Caddy recovery snapshot: missing $name" >&2; return 1; } ;;
      0) [ ! -e "$snapshot/$name" ] && [ ! -L "$snapshot/$name" ] || return 1 ;;
    esac
    offset=$((offset + 1))
  done
}
manifest() {
  printf '3\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n%s\n' "$was_active" "$1" "$assets" "$was_enabled" "$health_origin" "$old_invocation" "$candidate_invocation" "$enable_attempted"
}
write_manifest() {
  local tmp
  tmp=$(mktemp "$snapshot/manifest.XXXXXXXX")
  manifest "$1" > "$tmp"
  mv -f "$tmp" "$snapshot/manifest"
  sync
}
prepare() {
  [ ! -e "$snapshot" ] || return 1
  umask 077
  local parent saved name path
  parent=$(dirname "$snapshot")
  install -d -m 700 "$parent"
  saved=$(mktemp -d "$parent/.caddy-rollback.XXXXXXXX")
  assets=""
  for name in binary unit config; do
    path=${!name}
    if [ -L "$path" ]; then
      cp -Pp "$path" "$saved/$name"
      # Relative links stop resolving when relocated into the snapshot. Save
      # regular target bytes for comparison, but keep the link for restoration.
      case "$name" in
        binary|unit) if [ -f "$path" ]; then cp -Lp "$path" "$saved/$name.contents"; fi ;;
      esac
      assets="${assets}2"
    elif [ -f "$path" ]; then
      cp -p "$path" "$saved/$name"
      assets="${assets}1"
    else
      assets="${assets}0"
    fi
  done
  was_active=$(activity)
  old_invocation=$(invocation)
  candidate_invocation=unknown
  enable_attempted=no
  was_enabled=$(systemctl is-enabled caddy || true)
  # is-enabled can be silent on an error. Preserve unfamiliar existing-unit
  # enablement instead of treating it as disabled or aborting installation.
  case "$was_enabled" in
    enabled|enabled-runtime|disabled|not-found|masked|masked-runtime|static|indirect|alias|generated|transient|linked|linked-runtime) ;;
    "") if [ ! -e "$unit" ] && [ ! -L "$unit" ]; then was_enabled=not-found; fi ;;
    *) echo 'preserving unrecognised Caddy enablement' >&2; was_enabled=unmanaged ;;
  esac
  manifest prepared > "$saved/manifest"
  mv "$saved" "$snapshot"
  sync
}
finish() {
  # Retire atomically before deletion: interrupted cleanup is never recovery.
  local retired
  retired=$(mktemp -d "$(dirname "$snapshot")/.caddy-complete.XXXXXXXX")
  rmdir "$retired"
  mv "$snapshot" "$retired"
  sync
  rm -rf "$retired" || { echo "Caddy recovery record retired; could not remove completed snapshot at $retired" >&2; return 1; }
}
complete_accepted() {
  # HTTPS acceptance is already durable. Enablement failures keep that
  # generation and its healthy record; recover retries only enablement/cleanup.
  if [ "$enable_attempted" = yes ]; then
    local status=0
    if [ "$was_enabled" = enabled-runtime ]; then
      systemctl enable --runtime caddy || status=$?
    else
      systemctl enable caddy || status=$?
    fi
    if [ "$status" -ne 0 ]; then
      echo "Caddy accepted; enablement failed; retained healthy record at $snapshot; run recover to retry" >&2
      return "$status"
    fi
  fi
  finish
}
restore() {
  read_manifest
  recovery_valid=yes
  recovery_ready=no
  if [ "$phase" = healthy ]; then complete_accepted; return; fi
  local keep_runtime=no active current name path tmp
  # Only preparation can preserve the original daemon without activation.
  # Actual rollback does not use its identity and must not depend on reading it.
  if { [ "$phase" = prepared ] || [ "$phase" = rollback-prepared ]; } && [ "$was_active" = yes ] && [ "$old_invocation" != unknown ]; then
    active=$(activity)
    if [ "$active" = yes ]; then
      current=$(invocation)
      if [ "$current" = "$old_invocation" ]; then keep_runtime=yes; fi
    fi
  fi
  if [ "$keep_runtime" = yes ]; then write_manifest rollback-prepared; else write_manifest rollback; fi
  # A candidate must not survive a failed restore of an inactive baseline.
  # Stop before changing its files or unit; missing/inactive units need no stop.
  if [ "$was_active" = no ]; then
    active=$(activity)
    if [ "$active" = yes ]; then systemctl stop caddy; fi
  fi
  # Undo only enablement that this transaction attempted. Remove links while
  # the candidate unit still exists, before restoring an absent/masked unit.
  if [ "$enable_attempted" = yes ]; then
    case "$was_enabled" in
      enabled|enabled-runtime) ;;
      *) systemctl disable caddy ;;
    esac
  fi
  for name in binary unit config; do
    path=${!name}
    if [ -e "$snapshot/$name" ] || [ -L "$snapshot/$name" ]; then
      install -d "$(dirname "$path")"
      tmp=$(mktemp "${path}.rollback.XXXXXXXX")
      cp -Pp "$snapshot/$name" "$tmp"
      mv -f "$tmp" "$path"
    else
      rm -f "$path"
    fi
  done
  # Validate only when activating the restored files. A preserved old daemon
  # needs no validation of shared site files that it has not loaded. Keep
  # recovery_ready=no on that path: a later failure cannot start it unvalidated.
  if [ "$was_active" = yes ] && [ "$keep_runtime" != yes ]; then
    "$binary" validate --config "$config"
    recovery_ready=yes
  fi
  # Keep any serving daemon alive until its restored files AND unit are ready.
  # If this fails, recovery_failed can start the validated old generation.
  systemctl daemon-reload
  if [ "$enable_attempted" = yes ]; then
    case "$was_enabled" in
      enabled) systemctl enable caddy ;;
      enabled-runtime) systemctl enable --runtime caddy ;;
    esac
  fi
  if [ "$was_active" = yes ]; then
    if [ "$keep_runtime" != yes ]; then
      systemctl reset-failed caddy || true
      active=$(activity)
      if [ "$active" = yes ]; then
        systemctl restart caddy
      else
        systemctl start caddy
      fi
    fi
    systemctl is-active --quiet caddy
    if [ "$keep_runtime" = yes ]; then
      current=$(invocation)
      [ "$current" = "$old_invocation" ] || { echo 'Caddy invocation changed during recovery; retained recovery snapshot' >&2; return 1; }
    fi
  else
    active=$(activity)
    if [ "$active" = yes ]; then systemctl stop caddy; fi
  fi
  sync
  finish
}
recovery_output() {
  recovery_log=${CADDY_RECOVERY_LOG:-$(dirname "$snapshot")/recovery.log}
  # Preserve a channel for best-effort diagnostics only AFTER recovery ends.
  if ! exec 7>&2; then exec 7>/dev/null; fi
  umask 077
  recovery_log_ready=no
  if { install -d -m 700 "$(dirname "$snapshot")" && exec 8>"$recovery_log" && chmod 600 "$recovery_log"; } 2>/dev/null; then
    recovery_log_ready=yes
  else
    # Log failures must not make service restoration depend on SSH again.
    exec 8>/dev/null
  fi
  exec 1>&8 2>&8
}
relay_recovery_log() {
  if [ "${recovery_log_ready:-no}" = yes ]; then
    local bytes
    # Bound the read even if a caller also redirected stderr into this log.
    if bytes=$(wc -c < "$recovery_log"); then
      head -c "$((bytes))" "$recovery_log" >&7 2>/dev/null || true
    fi
  fi
}
recovery_failed() {
  local status=$?
  trap - EXIT
  if [ "$status" -ne 0 ] && [ -e "$snapshot" ]; then
    if [ "${recovery_valid:-no}" = yes ] && [ "$phase" != healthy ]; then
      local active
      if [ "$was_active" = no ]; then
        # Stopping needs no restored/validated files. A failed activity query
        # cannot excuse leaving a candidate running against an inactive baseline.
        if ! active=$(activity) || [ "$active" = yes ]; then
          systemctl stop caddy || echo 'could not stop Caddy during failed recovery' >&2
        fi
      elif [ "${recovery_ready:-no}" = yes ]; then
        # Starting is safe only after the entire old generation was restored
        # and validated. Never start a partially restored mixture of generations.
        if active=$(activity); then
          if [ "$active" = no ]; then
            systemctl reset-failed caddy || true
            systemctl start caddy || echo 'could not restart Caddy during failed recovery' >&2
          fi
        fi
      fi
    fi
    echo "Caddy recovery failed; retained recovery snapshot at $snapshot" >&2
  fi
  relay_recovery_log
  exit "$status"
}
health() {
  sleep "${CADDY_HEALTH_DELAY:-2}"
  systemctl is-active --quiet caddy || return
  # Node endpoints are checked separately after acceptance; node outages must
  # not trigger Caddy rollback. The runner repeats this check from outside.
  curl -fsS --connect-timeout 5 --max-time 10 --retry 20 --retry-delay 3 --retry-all-errors --retry-max-time 90 -o /dev/null "$health_origin/network.json"
}
accept() {
  local decision
  printf 'SHIELDED_CSV_CADDY_READY\n'
  if ! IFS= read -r -t "${CADDY_ACCEPT_TIMEOUT:-120}" decision || [ "$decision" != accept ]; then
    echo 'Caddy outside HTTPS acceptance failed or disconnected' >&2
    return 1
  fi
  # Acceptance is the commit boundary. Any later enablement failure reports
  # an error without undoing the generation that passed both HTTPS checks.
  case "$was_enabled" in
    enabled|disabled|not-found|masked|masked-runtime|enabled-runtime) enable_attempted=yes ;;
  esac
  write_manifest healthy
  complete_accepted
}
sweep() {
  local parent
  parent=$(dirname "$snapshot")
  [ -d "$parent" ] || return 0
  find "$parent" -maxdepth 1 -type d \( -name '.caddy-complete.*' -o -name '.caddy-rollback.*' \) -exec rm -rf {} +
}
# A separate shell keeps failed recovery fatal even when its caller handles it.
if [ "${1:-}" = recover ] || [ "${1:-}" = _recover ]; then
  if [ "$1" = recover ]; then
    exec 9>"${CADDY_LOCK_FILE:-/run/lock/shieldedcsv-caddy.lock}"
    flock 9
    source "$(dirname "$script")/recover-l2-caddy.sh"
    recover_l2_caddy "$(dirname "$config")" "$binary"
  fi
  recovery_valid=no
  recovery_ready=no
  recovery_log_ready=no
  if [ -e "$snapshot" ]; then recovery_output; fi
  trap recovery_failed EXIT
  if [ -e "$snapshot" ]; then restore; fi
  sweep
  exit 0
fi
[ "${1:-}" = deploy ] || { echo "usage: $0 deploy STAGE VERSION SHA512 HTTPS_ORIGIN | recover" >&2; exit 64; }
stage=$2
version=$3
checksum=$4
health_origin=$5
[[ "$health_origin" = https://* ]] || exit 64
exec 9>"${CADDY_LOCK_FILE:-/run/lock/shieldedcsv-caddy.lock}"
flock 9
source "$(dirname "$script")/recover-l2-caddy.sh"
recover_l2_caddy "$(dirname "$config")" "$binary"
sweep
on_error() {
  local status=$?
  trap - EXIT
  if [ "$status" -ne 0 ] && [ -e "$snapshot" ]; then
    read_manifest
    [ "$phase" != healthy ] || exit "$status"
    if ! bash "$script" _recover; then
      echo "Caddy rollback failed; retained recovery snapshot at $snapshot" >&2
    fi
  fi
  exit "$status"
}
if [ -e "$snapshot" ]; then
  read_manifest
  case "$phase" in
    healthy) complete_accepted ;;
    prepared|rollback|rollback-prepared) bash "$script" _recover ;;
    *)
      # The runner probes the requested origin. Never accept an older pending
      # generation using a successful outside check of a different origin.
      if [ "$health_origin" != "$5" ]; then
        echo 'Pending Caddy deployment uses a different HTTPS origin; resume with its original origin or run recover first' >&2
        exit 75
      fi
      # Retry the installed generation, never downgrade a possibly successful
      # activation first. A known post-activation invocation need not restart.
      current=$(invocation)
      # An unreadable preflight is not a failed activation attempt.
      active=$(activity)
      trap on_error EXIT
      if [ "$phase" != pending ] || [ "$candidate_invocation" = unknown ] || [ "$current" != "$candidate_invocation" ] || [ "$active" = no ]; then
        systemctl restart caddy
      fi
      health
      # A metadata read failure after healthy runtime work is not evidence
      # that the candidate failed. Preserve its durable intent for a retry.
      trap - EXIT
      candidate_invocation=$(invocation)
      trap on_error EXIT
      write_manifest pending
      accept
      # This invocation already retried the pending deployment. Do not install
      # the requested version again (especially not after a failed retry).
      if ! "$binary" version | grep -q "^v$version " || ! cmp -s "$stage/Caddyfile" "$config" || ! cmp -s "$stage/caddy.service" "$unit"; then
        echo 'Recovered previous deployment; rerun to install the requested generation' >&2
        exit 75
      fi
      exit 0 ;;
  esac
  health_origin=$5
fi
trap on_error EXIT
prepare
install -d -m 755 "$(dirname "$config")" "$(dirname "$config")/sites"
if ! "$binary" version 2>/dev/null | grep -q "^v$version "; then
  curl -fsSL -o "$stage/caddy.tar.gz" "https://github.com/caddyserver/caddy/releases/download/v$version/caddy_${version}_linux_amd64.tar.gz"
  echo "$checksum  $stage/caddy.tar.gz" | sha512sum --check --strict -
  tar xzf "$stage/caddy.tar.gz" -C "$stage" caddy
  tmp=$(mktemp "${binary}.install.XXXXXXXX")
  install -m 755 "$stage/caddy" "$tmp"
  mv -f "$tmp" "$binary"
fi
id caddy >/dev/null 2>&1 || useradd --system --home-dir /var/lib/caddy --create-home --shell /usr/sbin/nologin caddy
# Replace symlinks atomically as well, so a masked/linked old unit is saved
# and restored as a symlink rather than written through during installation.
for name in config unit; do
  path=${!name}
  source=Caddyfile
  if [ "$name" = unit ]; then source=caddy.service; fi
  tmp=$(mktemp "${path}.install.XXXXXXXX")
  install -m 644 "$stage/$source" "$tmp"
  mv -f "$tmp" "$path"
done
"$binary" validate --config "$config"
restart=no
for name in binary unit; do
  path=${!name}
  previous="$snapshot/$name"
  if [ -L "$previous" ]; then previous="$snapshot/$name.contents"; fi
  if [ ! -f "$previous" ] || ! cmp -s "$previous" "$path"; then restart=yes; fi
done
systemctl daemon-reload
active=$(activity)
if [ "$active" = no ]; then
  action=start
elif [ "$restart" = yes ] || [ ! -S "$admin_socket" ]; then
  action=restart
else
  action=reload
fi
write_manifest "$action"
systemctl "$action" caddy
health
trap - EXIT
candidate_invocation=$(invocation)
trap on_error EXIT
write_manifest pending
accept
