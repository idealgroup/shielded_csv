# Sourced by the root installer with the verified flat release in stage.
ingress_record=$etc/ingress-mainnet
# Caddy loads its configuration one way only: the unit reading the files on
# disk (`systemctl reload caddy`, or Caddy starting). A cutover trial is the
# public site on disk, rolled back by $lib/ingress-state.py unless committed.
ingress_unit=glass-mainnet-ingress-rollback
ingress_timer=glass-mainnet-cutover

maintenance_ready() {
  local host status
  for host in "${origins[@]}"; do
    status=$(curl --noproxy '*' --silent --show-error --max-time 10 -o /dev/null \
      -w '%{http_code}' "https://$host/") || return 1
    [[ $status == 503 ]] || return 1
  done
}

public_ready() {
  local host status
  for host in "${origins[@]}"; do
    status=$(curl --noproxy '*' --silent --show-error --max-time 10 -o /dev/null \
      -w '%{http_code}' "https://$host/") || return 1
    [[ $status == 200 ]] || return 1
  done
}

require_maintenance() {
  # One operator-provisioned include owns both names. Replacing it must not
  # remove an unrelated site or leave another public route alive during launch.
  python3 -I -c '
import os, stat, sys
s = os.lstat(sys.argv[1])
sys.exit(not (stat.S_ISREG(s.st_mode) and s.st_uid == os.geteuid() and s.st_nlink == 1
              and not s.st_mode & 0o022))
' "$site" || fail "Provision the private maintenance include."
  cmp -s "$site" <(printf '%s, %s {\n\trespond "Maintenance" 503\n}\n' "${origins[@]}") ||
    fail "The two public sites must still serve the reviewed maintenance configuration."
  systemctl reload caddy || fail "Caddy did not load the installed configuration."
  maintenance_ready || fail "Both public HTTPS origins must answer 503 before proceeding."
}

# The record binds the first start's commit, Caddy site, rendered config
# (before its recipient is filled in) and installer, which differs between
# the portable and accelerated build profiles.
write_ingress() {
  printf '%s %s %s %s %s\n' "$1" "$commit" "$site_digest" "$config_digest" "$installer_digest" > "$ingress_record.new"
  chmod 600 "$ingress_record.new"
  mv -f "$ingress_record.new" "$ingress_record"
  sync "$ingress_record" "$etc"
}

inspect_ingress() {
  commit=$(sed -n "s/^\\([0-9a-f]\\{40\\}\\) $first\$/\\1/p" "$stage/release.id" 2>/dev/null) || commit=
  [[ $commit =~ ^[a-f0-9]{40}$ ]] || fail "Missing the release commit and mode."
  site_digest=$(sha256sum < "$stage/site.caddy")
  site_digest=${site_digest%% *}
  config_digest=$(sha256sum < "$stage/$config")
  config_digest=${config_digest%% *}
  installer_digest=$(sha256sum < "$stage/install-mainnet-node.sh")
  installer_digest=${installer_digest%% *}
  origins=()
  while IFS= read -r host; do origins+=("$host"); done < <(sed -n 's/^\([a-z0-9.-]*\) {$/\1/p' "$stage/site.caddy")
  [[ ${#origins[@]} == 2 && ${origins[0]} != "${origins[1]}" ]] || fail "Missing public origins."
  cutover=false
  if [[ $first == true ]]; then
    [[ ! -e $ingress_record && ! -L $ingress_record && $withdrawals == deferred ]] ||
      fail "A new private first start requires deferred withdrawals and no ingress record."
    require_maintenance
  elif [[ -f $ingress_record ]]; then
    local state
    state=$(cat "$ingress_record")
    [[ $state =~ ^(private|trial|public)\ [0-9a-f]{40}(\ [0-9a-f]{64}){3}$ ]] ||
      fail "Private launch did not complete. Inspect the host before recovery."
    if [[ $state == trial* ]]; then
      # An unfinished trial: no old timer may act on the next one.
      clear_ingress_timer
      python3 -I "$lib/ingress-state.py" rollback "$etc" "$site" ||
        fail "Restore maintenance on the host: the unfinished cutover trial did not roll back."
      state=$(cat "$ingress_record")
      [[ $state == private* ]] || fail "Private launch did not complete. Inspect the host before recovery."
    fi
    if [[ $state == private* ]]; then
      [[ ${state#* } == "$commit $site_digest $config_digest $installer_digest" && $withdrawals == deferred ]] ||
        fail "Cutover needs the private launch commit, its exact deferred site, config and build profile."
      require_maintenance
      cutover=true
    fi
  elif [[ ! -f $site ]] || ! grep -qF 'reverse_proxy 127.0.0.3:9480' "$site"; then
    fail "Missing the installed ingress record or legacy public site."
  fi
}

outside_acceptance() {
  local phase=$1 received
  printf '%s=pending\n' "$phase" >&"$CUTOVER_REPLY_FD"
  IFS= read -r -t 180 received <&"$CUTOVER_DECISION_FD" && [[ $received == accept ]] ||
    fail "Outside $phase acceptance failed."
}

clear_ingress_timer() {
  systemctl stop "$ingress_timer.timer" "$ingress_timer.service" 2>/dev/null || true
  systemctl reset-failed "$ingress_timer.timer" "$ingress_timer.service" 2>/dev/null || true
}

open_ingress() (
  # The trial is the public site on disk, loaded by Caddy's own reload. Until
  # the record is committed `public`, the same rollback restores maintenance
  # from this installer's failure path, from a transient timer if this
  # process is killed, and from the boot unit before Caddy starts.
  # Plain variables: the subshell scopes them, and the EXIT trap still sees them.
  copy=$etc/ingress-maintenance.caddy armed=false committed=false
  cmp -s "$stage/ingress-state.py" "$lib/ingress-state.py" &&
    cmp -s "$stage/$ingress_unit.service" "$units/$ingress_unit.service" &&
    systemctl is-enabled --quiet "$ingress_unit" ||
    fail "The installed ingress rollback tool and boot unit must match this release and be enabled."
  finish() {
    # Decide by the commit, not by the exit status: a shell error can exit 0.
    local result=$?
    if [[ $committed != true ]]; then
      result=1
      # The timer stays armed if this rollback cannot confirm maintenance.
      python3 -I "$lib/ingress-state.py" rollback "$etc" "$site" && maintenance_ready || {
        echo "Verify the running Caddy configuration and restore maintenance on the host." >&2
        exit 1
      }
    fi
    if [[ $armed == true ]]; then clear_ingress_timer; fi
    exit "$result"
  }
  trap finish EXIT
  trap 'exit 1' HUP INT TERM
  clear_ingress_timer
  install -m 600 "$site" "$copy.new"
  sync "$copy.new"
  mv -f "$copy.new" "$copy"
  sync "$copy" "$etc"
  write_ingress trial
  systemd-run --quiet --unit="$ingress_timer" --on-active=240s --timer-property=AccuracySec=1s \
    /usr/bin/python3 -I "$lib/ingress-state.py" rollback "$etc" "$site"
  armed=true
  install -m 644 "$stage/site.caddy" "$site.new"
  sync "$site.new"
  mv -f -- "$site.new" "$site"
  sync "${site%/*}"
  systemctl reload caddy || fail "Caddy refused the public site."
  outside_acceptance cutover
  public_ready || fail "Caddy did not serve the public site."
  # Nothing Caddy reads changes after acceptance: commit only the record.
  python3 -I "$lib/ingress-state.py" commit "$etc" "$site" "$stage/site.caddy" ||
    fail "The cutover trial ended before it was committed."
  committed=true
)
