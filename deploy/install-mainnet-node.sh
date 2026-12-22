#!/usr/bin/env bash
# Install one matched mainnet release. The second argument permits an empty
# host's first start only (true), or replaces the static web files alone
# (web). With `rollback`, run by glass-mainnet-rollback from the copy an
# install left in $lib, it restores what the last install replaced. There
# is no reset, rescan or wallet rotation path.
set -euo pipefail
stage=$1
first=$2
[[ $first == true || $first == false || $first == web || $first == rollback ]] || exit 2
etc=/etc/glasscoins
config=glass_coins_mainnet.toml
node=glasscoins-node-mainnet
faucet=glass-mainnet-faucet
app=glass-mainnet-app
payouts=glass-mainnet-payouts
timer=glass-mainnet-ip-intel.timer
metrics=glass-mainnet-metrics
node_dir=/var/lib/glasscoins/node-mainnet
faucet_dir=/var/lib/glass-mainnet-faucet
root=/opt/glass-mainnet
site=/etc/caddy/conf.d/glass-mainnet.caddy
units=/etc/systemd/system
records=$faucet_dir/faucet/wallet
campaign_marker=$etc/faucet-mainnet-campaign
lib=/usr/local/lib/glass-mainnet
binary=/usr/local/bin/glass-mainnet
sdk_list=$etc/sdk-mainnet-builds
mode_record=$etc/payouts-mainnet-mode
# The installed release's commit and mode, and the formats it reads and writes.
release_record=$etc/release-mainnet
formats=$lib/formats
# What the last install replaced, for one rollback.
slot=$root/previous
rollback_command=/usr/local/sbin/glass-mainnet-rollback
# Installed in $lib, where the units and the rollback timer run them, and
# from where the rollback command runs this installer.
lib_files=(check-publisher-key.py check-faucet-records.py check-validator-key.py node_config.py
  bitcoin-metrics.py ingress-state.py install-mainnet-node.sh ingress.sh check-discovery.py)
fail() { echo "$*" >&2; exit 1; }
# The config as installed: the faucet's recipient in place of its placeholder.
fill_recipient() { sed "s/^recipient = \"FAUCET_ADDRESS\"$/recipient = \"$1\"/" "$2"; }
http() { curl --noproxy '*' -fsS --max-time 6 "http://127.0.0.3:$1"; }
app_ready() { http 9550/network.json | cmp -s - "$root/app/dist/network.json"; }
# Replace a root file whole.
put() {
  install -m "$1" "$2" "$3.new"
  mv -f "$3.new" "$3"
}
# One `NAME value` line per format (deploy/mainnet/release-formats.py).
valid_formats() { [[ -s $1 ]] && ! grep -Evq '^[A-Za-z0-9_./:-]+ [A-Za-z0-9]+$' "$1"; }
# Written before the release's binary is in place, so the formats on record
# are never older than those of data the installed build may have written.
record_release() {
  put 644 "$stage/formats" "$formats"
  printf '%s %s\n' "$commit" "$first" > "$release_record.new"
  mv -f "$release_record.new" "$release_record"
  sync "$formats" "$release_record" "$lib" "$etc"
}
installed_commit() {
  local installed
  installed=$(sed -n 's/^\([0-9a-f]\{40\}\) .*$/\1/p' "$release_record" 2>/dev/null) || installed=
  echo "${installed:-unknown}"
}
# Unpack the release's app beside the installed one, with the earlier SDK
# builds the installed app serves. `record` follows once it is in service.
unpack_app() {
  install -d -m 755 "$root"
  release=$(mktemp -d "$root/.release.XXXXXXXXXX")
  trap 'rm -rf -- "$release"' EXIT
  install -d -m 755 "$release/app"
  tar xzf "$stage/app.tar.gz" --no-same-owner -C "$release/app"
  sdk_build=$(sh "$stage/keep-sdk-builds.sh" release "$stage/app.tar.gz")
  sh "$stage/keep-sdk-builds.sh" save "$root/app" "$release/kept" "$sdk_list"
  sh "$stage/keep-sdk-builds.sh" restore "$release/app" "$release/kept" "$sdk_list" "$sdk_build"
}
# Put the kept installation, built in $release/previous with its manifest
# last, in the slot whole, replacing any older one.
keep_slot() {
  printf 'kind %s\nreplaced %s\nby %s\n' "$1" "$(installed_commit)" "$commit" > "$release/previous/manifest"
  if [[ -e $slot ]]; then mv "$slot" "$release/stale-previous"; fi
  mv "$release/previous" "$slot"
  sync "$slot" "$root"
}
# The records a web install replaces besides dist.
keep_records() {
  local file
  for file in "$formats" "$sdk_list" "$release_record"; do
    if [[ -f $file ]]; then cp -p "$file" "$release/previous/"; fi
  done
}
# Exchange the two directories in one step (renameat2 RENAME_EXCHANGE).
# Without it (macOS) three renames leave dist missing for a moment.
exchange() {
  python3 -I -c '
import ctypes, errno, os, sys
new, old = map(os.fsencode, sys.argv[1:])
renameat2 = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
if renameat2 is not None:
    if renameat2(-100, new, -100, old, 2) == 0:
        sys.exit()
    if ctypes.get_errno() not in (errno.ENOSYS, errno.EINVAL):
        raise OSError(ctypes.get_errno(), "renameat2", new)
os.rename(old, new + b".exchange")
os.rename(new, old)
os.rename(new + b".exchange", new)
' "$1" "$2"
  sync "${1%/*}" "${2%/*}"
}
served() {
  for ((attempt=0; attempt<10; attempt++)); do
    if app_ready 2>/dev/null; then return 0; fi
    sleep 1
  done
  return 1
}
# Web releases and rollbacks act on a launched network only.
require_public() {
  if [[ -f $ingress_record ]]; then
    [[ $(cat "$ingress_record") =~ ^public\ [0-9a-f]{40}(\ [0-9a-f]{64}){3}$ ]] ||
      fail "$1 needs the public site. Finish the launch first."
  elif [[ ! -f $site ]] || ! grep -qF 'reverse_proxy 127.0.0.3:9480' "$site"; then
    fail "Missing the installed ingress record or legacy public site."
  fi
}
# The faucet's recipient as a candidate binary derives it. The faucet holds
# an exclusive wallet lock, so it is stopped first.
faucet_recipient() {
  local recipient
  recipient=$(runuser -u "$faucet" -- "$1/glass" faucet --config "$1/$config" address) || return 1
  [[ $recipient =~ ^[0-9a-f]{64}$ ]] || return 1
  echo "$recipient"
}
ready() {
  local unit=$1 check=$2
  for ((attempt=0; attempt<120; attempt++)); do
    if systemctl is-active --quiet "$unit" && "$check" 2>/dev/null; then return 0; fi
    systemctl is-failed --quiet "$unit" && break
    sleep 1
  done
  fail "Check $unit on the host. No state was reset."
}
node_ready() {
  [[ -s $node_dir/archive/state.bin && ! -e $node_dir/first-start ]] || return 1
  for port in 9480 9490 9500 9510 9520 9530; do http "$port/health" > /dev/null || return 1; done
}
# The chain alone: the DA wallet may be slow, or not loaded yet.
metrics_ready() { http 9580/health | python3 -c 'import json,sys; sys.exit(json.load(sys.stdin)["chain"] != "main")'; }
faucet_ready() { http 9540/status | python3 -c 'import json,sys; sys.exit(set(json.load(sys.stdin)["providers"]) != {"github","x"})'; }
# Healthy providers advertise the schedule before opening and full terms after.
payouts_ready() {
  local bridge code
  bridge=$(http 9561/bridge/status) || return 1
  code=$(curl --noproxy '*' -sS --max-time 6 -o /dev/null -w '%{http_code}' "http://127.0.0.3:9561/lightning/status") || return 1
  MAINNET_WITHDRAWALS="$withdrawals" python3 -I "$stage/check-discovery.py" "$bridge" "$code" "$strict" "$(date -u +%FT%T+00:00)"
}
# Every service but the faucet, which is stopped first. A release before
# the metrics has no metrics unit to stop, and stopping an unknown unit
# fails (and with it this script, the faucet left stopped).
stop_services() {
  local running=("$timer" glass-mainnet-ip-intel "$app" "$payouts" "$node")
  [[ ! -e $units/$metrics.service ]] || running+=("$metrics")
  systemctl stop "${running[@]}"
}
load_units() {
  systemctl daemon-reload
  systemctl reset-failed "$node" "$faucet" "$app" "$payouts" "$metrics" 2>/dev/null || true
  systemctl enable "$node" "$faucet" "$app" "$payouts" "$metrics" "$timer" glass-mainnet-ingress-rollback
}
start_services() {
  systemctl start "$node"
  ready "$node" node_ready
  systemctl start "$faucet" "$app" "$timer" "$payouts" "$metrics"
  ready "$app" app_ready
  ready "$metrics" metrics_ready
  ready "$faucet" faucet_ready
  ready "$payouts" payouts_ready
}
# Replace the site whole: a partial file would hide its mode line. The
# import matches *.caddy only, so Caddy never reads the .new file.
replace_site() {
  cp -p "$1" "$site.new"
  sync "$site.new"
  mv -f "$site.new" "$site"
  sync "${site%/*}"
}
# Have Caddy load a new site, keeping the existing one if Caddy's reload
# fails. The directory is imported by the dedicated host's Caddyfile.
load_site() {
  if [[ -e $site ]]; then cp -p "$site" "$release/previous.caddy"; fi
  replace_site "$1"
  if ! systemctl reload caddy; then
    if [[ -f $release/previous.caddy ]]; then
      replace_site "$release/previous.caddy"
    else
      rm -f "$site"
      sync "${site%/*}"
    fi
    systemctl reload caddy || true
    fail "Caddy refused the mainnet site."
  fi
}

if [[ $first == web ]]; then
  # Only dist changes: no service stops, restarts or reloads, Caddy
  # included. The app reads dist from disk on each request, under its
  # unchanged working directory. The release still ships every file, and
  # all but the static files and the formats must match what is installed.
  commit=$(sed -n 's/^\([0-9a-f]\{40\}\) web$/\1/p' "$stage/release.id" 2>/dev/null) || commit=
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "Missing the release commit and mode."
  valid_formats "$stage/formats" || fail "Missing the release formats."
  [[ -d $root/app/dist && ! -L $root/app/dist && -f $etc/network-mainnet ]] ||
    fail "A web release needs an installed network. Install a routine release."
  source "$stage/ingress.sh"
  require_public "A web release"
  network=$(cat "$stage/network-id")
  [[ $network == "$(sed -n 1p "$etc/network-mainnet")" &&
     $("$binary" faucet --config "$etc/$config" network) == "$network" ]] || fail "Installed network mismatch."
  # The installed binary checks the app's MORPS key file against the
  # installed one, which it never replaces.
  python3 -I "$stage/morps-release.py" install "$binary" "$etc/$config" "$stage/app.tar.gz"
  recipient=$(tail -1 "$etc/network-mainnet")
  [[ $recipient =~ ^[0-9a-f]{64}$ ]] || fail "Restore the installed network record."
  unpack_app
  # Each entry of an app directory beside the files a release adds.
  entries() { (cd "$1" && find . -mindepth 1 -maxdepth 1 ! -name dist "${@:2}" | LC_ALL=C sort); }
  unchanged_outside_dist() {
    local file entry
    cmp -s "$stage/site.caddy" "$site" &&
      fill_recipient "$recipient" "$stage/$config" | cmp -s - "$etc/$config" &&
      cmp -s "$stage/payouts.mjs" "$root/app/payouts.mjs" &&
      [[ $(sed -n '1s/^# withdrawals=//p' "$stage/site.caddy") == "$(cat "$root/app/withdrawals")" ]] &&
      [[ $(entries "$release/app") == "$(entries "$root/app" ! -name payouts.mjs ! -name withdrawals)" ]] ||
      return 1
    for file in "$stage/"*.service "$stage/$timer"; do
      cmp -s "$file" "$units/${file##*/}" || return 1
    done
    for file in "${lib_files[@]}"; do
      cmp -s "$stage/$file" "$lib/$file" || return 1
    done
    while IFS= read -r entry; do
      diff -r -- "$release/app/$entry" "$root/app/$entry" > /dev/null || return 1
    done < <(entries "$release/app")
  }
  unchanged_outside_dist || fail "This release changes more than web files. Install it as a routine release."
  # The native build need not be bit-reproducible, so it does not gate a
  # web release. The reviewer vouches that its Rust side is unchanged.
  if cmp -s "$stage/glass" "$binary"; then
    echo "The release's native binary matches the installed one, which stays in service."
  else
    echo "The release's native binary differs from the installed one, which stays in service."
  fi
  # The replaced dist is kept for a rollback. The wasm may change a
  # keyfile or storage format, which then refuses that rollback: the new
  # formats are on record before a browser can be served the new files.
  install -d -m 700 "$release/previous"
  keep_records
  put 644 "$stage/formats" "$formats"
  sync "$formats" "$lib"
  exchange "$release/app/dist" "$root/app/dist"
  if ! served; then
    # The previous files are served again. Nothing else changed.
    exchange "$release/app/dist" "$root/app/dist"
    if [[ -f $release/previous/formats ]]; then put 644 "$release/previous/formats" "$formats"; else rm -f "$formats"; fi
    sync "$lib"
    fail "The app did not serve the new web files. The previous files are restored."
  fi
  mv "$release/app/dist" "$release/previous/dist"
  keep_slot web
  sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
  record_release
  printf 'web\n' > "$stage/install-result"
  exit 0
fi

if [[ $first == rollback ]]; then
  # Restores executables, configuration and static files only. The node's
  # and faucet's state, the validator's key and leaf stores and the
  # publisher credential are never read, moved or replaced: a signed log is
  # never rolled back. A failure after services stop is reported, not
  # recovered from again.
  [[ $(id -u) == 0 ]] || fail "Run glass-mainnet-rollback as root."
  # The receiver's install lock: a rollback and an install never overlap.
  exec 9< "$etc"
  python3 -I -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)' 2>/dev/null ||
    fail "An install or rollback is running. Nothing was rolled back."
  echo "Rollback started at $(date -u +%FT%T+00:00)."
  [[ -f $slot/manifest ]] || fail "No kept installation to roll back to."
  { read -r _ kind; read -r _ replaced; read -r _ by; } < "$slot/manifest" || kind=
  [[ ($kind == web || $kind == routine) && $replaced =~ ^([0-9a-f]{40}|unknown)$ && $by =~ ^[0-9a-f]{40}$ ]] ||
    fail "The kept installation is incomplete. Inspect $slot."
  if [[ $kind == web ]]; then
    [[ -d $slot/dist && -d $root/app/dist ]] || fail "The kept installation is incomplete. Inspect $slot."
  else
    for file in glass "$config" payouts-mainnet-mode site.caddy; do
      [[ -f $slot/$file ]] || fail "The kept installation is incomplete. Inspect $slot."
    done
    for file in units lib app; do
      [[ -d $slot/$file ]] || fail "The kept installation is incomplete. Inspect $slot."
    done
  fi
  source "$stage/ingress.sh"
  require_public "A rollback"
  [[ ! -e $node_dir/first-start && ! -L $node_dir/first-start ]] ||
    fail "A first-start permit is in place. Nothing was rolled back."
  # Data the installed build wrote in a newer format cannot be read by the
  # kept build: only a release that changed no format is rolled back.
  [[ -f $slot/formats ]] ||
    fail "The kept installation predates format records, so its formats are unknown. Nothing was rolled back: fix forward with a new release."
  if ! cmp -s "$slot/formats" "$formats"; then
    echo "The release being rolled back ($by) changed a storage, keyfile or consensus format:" >&2
    awk 'FNR == NR { kept[$1] = $2; names[$1]; next } { installed[$1] = $2; names[$1] }
      END {
        for (name in names) {
          k = (name in kept) ? kept[name] : "none"
          i = (name in installed) ? installed[name] : "none"
          if (k != i) printf "  %s: installed %s, kept %s\n", name, i, k
        }
      }' "$slot/formats" "$formats" 2>/dev/null | LC_ALL=C sort >&2 || true
    fail "Nothing was rolled back. A signed log is never rolled back: fix forward with a new release."
  fi
  if [[ $replaced == unknown ]]; then replaced="the release before $by"; fi
  # Restored once the kept release is in service.
  restore_record() { if [[ -f $slot/$1 ]]; then put 644 "$slot/$1" "$2"; else rm -f "$2"; fi; }
  restore_records() {
    restore_record formats "$formats"
    restore_record sdk-mainnet-builds "$sdk_list"
    restore_record release-mainnet "$release_record"
    sync "$lib" "$etc"
  }
  finish_rollback() {
    rm -rf -- "$slot"
    sync "$root"
    echo "Rolled back: $replaced is installed again."
    exit 0
  }

  if [[ $kind == web ]]; then
    exchange "$slot/dist" "$root/app/dist"
    if ! served; then
      exchange "$slot/dist" "$root/app/dist"
      fail "The app did not serve the kept web files. The installed files are served again and $slot is kept."
    fi
    restore_records
    finish_rollback
  fi

  # An installed unit the kept release has no copy of was added by the
  # release being rolled back. The kept installer would not run it.
  for unit in "$node.service" "$faucet.service" "$app.service" "$payouts.service" "$metrics.service" \
              glass-mainnet-ip-intel.service "$timer" glass-mainnet-ingress-rollback.service; do
    [[ ! -e $units/$unit || -f $slot/units/$unit ]] ||
      fail "The release being rolled back added $unit. Nothing was rolled back: fix forward with a new release."
  done
  [[ -f $mode_record ]] || fail "Restore the installed payout mode record."
  installed_mode=$(sed -n 1p "$mode_record")
  withdrawals=$(sed -n 1p "$slot/payouts-mainnet-mode")
  [[ $withdrawals == deferred || $withdrawals == providers ]] || fail "Unknown kept payout mode."
  [[ ! ($installed_mode == providers && $withdrawals == deferred) ]] ||
    fail "Cannot remove payout recovery routes after activation. Nothing was rolled back."
  # A failed activation may have loaded its site before the record was written.
  [[ ! ($withdrawals == deferred && -f $site && $(sed -n 1p "$site") == '# withdrawals=providers') ]] ||
    fail "The installed site may have exposed payout routes. Nothing was rolled back: inspect Caddy and the providers."
  strict=false
  release=$(mktemp -d "$root/.rollback.XXXXXXXXXX")
  steps=(binary scripts config units app services site payout-mode formats release-record sdk-list)
  stopped=false restored=0
  rollback_exit() {
    local status=$?
    if [[ $status != 0 && $stopped == true ]]; then
      echo "The rollback to $replaced failed after services stopped. Restored: ${steps[*]:0:$restored}." \
        "Not restored: ${steps[*]:$restored}. No further recovery was attempted: inspect the host." \
        "The kept installation is in $slot and the replaced one in $release." >&2
    else
      rm -rf -- "$release"
    fi
    exit "$status"
  }
  trap rollback_exit EXIT
  install -m 755 "$slot/glass" "$release/glass"
  install -m 644 "$slot/$config" "$release/$config"
  chmod 755 "$release"
  [[ $("$release/glass" faucet --config "$release/$config" network) == "$(sed -n 1p "$etc/network-mainnet")" ]] ||
    fail "The kept release's network differs from the installed record. Nothing was rolled back."
  systemctl stop "$faucet"
  if [[ $(faucet_recipient "$release") != "$(tail -1 "$etc/network-mainnet")" ]]; then
    systemctl start "$faucet"
    fail "Unable to verify the original faucet recipient with the kept release. Nothing was rolled back."
  fi
  stopped=true
  stop_services
  install -m 755 "$release/glass" "$binary.new"
  mv -f "$binary.new" "$binary"
  ((++restored))
  for file in "$slot/lib/"*; do put 644 "$file" "$lib/${file##*/}"; done
  ((++restored))
  put 644 "$release/$config" "$etc/$config"
  ((++restored))
  for file in "$slot/units/"*; do put 644 "$file" "$units/${file##*/}"; done
  ((++restored))
  # The replaced app moves aside, not away, until the kept one serves.
  mv "$root/app" "$release/app"
  mv "$slot/app" "$root/app"
  ((++restored))
  load_units
  start_services
  ((++restored))
  if ! cmp -s "$slot/site.caddy" "$site"; then load_site "$slot/site.caddy"; fi
  ((++restored))
  put 644 "$slot/payouts-mainnet-mode" "$mode_record"
  sync "$mode_record" "$etc"
  ((++restored))
  restore_records
  restored=${#steps[@]}
  finish_rollback
fi

# The faucet's campaign records must be ones it could have left, and once
# the root marker records that the window opened, all of them. The faucet's
# unit runs the same check, installed in $lib, before every start.
check_records() {
  python3 -I "$1/check-faucet-records.py" "$etc/$config" "$records" "$campaign_marker" "$etc/network-mainnet" "$(date -u +%FT%T+00:00)"
}

# Check the candidate, policy and existing custody before changing service.
[[ ! -e $stage/node-mainnet.env && ! -L $stage/node-mainnet.env ]] ||
  fail "Refusing staged publisher credentials."
valid_formats "$stage/formats" || fail "Missing the release formats."
python3 -I "$stage/check-publisher-key.py" "$etc"
getent group bitcoin >/dev/null || fail "Set up Bitcoin Core first."
systemctl is-active --quiet bitcoind
systemctl is-active --quiet caddy
[[ $(grep -Fxc 'import /etc/caddy/conf.d/*.caddy' /etc/caddy/Caddyfile) == 1 ]] ||
  fail "Caddy must import the site's directory exactly once."
for user in glass-mainnet-node "$faucet" "$app" glass-mainnet-status; do
  id "$user" >/dev/null || fail "Provision the mainnet service accounts first."
done
for provider in GITHUB X; do
  grep -Eq "^GLASS_FAUCET_${provider}_SECRET=.+" "$etc/faucet-mainnet.env" || fail "Missing faucet OAuth credential."
done
[[ -x /usr/bin/node && -s "$etc/payouts-mainnet.json" ]] || fail "Missing Node.js or the operator payout policy."
# The reviewed site fixes the mode. A change to the host policy alone
# cannot activate providers on restart or remove existing recovery routes.
withdrawals=$(sed -n '1s/^# withdrawals=//p' "$stage/site.caddy")
case "$withdrawals" in
  deferred)
    grep -q '@deferred path' "$stage/site.caddy" || fail "Missing deferred payout block."
    if grep -Eq ':(9560|9561|9575)' "$stage/site.caddy"; then fail "Deferred site exposes a payout service."; fi ;;
  providers)
    for port in 9560 9575; do
      grep -qF "reverse_proxy 127.0.0.3:$port" "$stage/site.caddy" || fail "Missing payout route."
    done ;;
  *) fail "Unknown payout mode." ;;
esac
# The root record holds the mode of the last site Caddy loaded. The app's
# own file runs ahead of it when an activation stops before cutover, so
# activation stays strict, and a deferred repair allowed, until it is written.
# A completed activation adds its release's commit as a second line: a retry
# of that release, whose public check may have failed, stays strict.
strict=$first
legacy=false
source "$stage/ingress.sh"
inspect_ingress
if [[ $first == false ]]; then
  activated_by=
  if [[ -f $mode_record ]]; then
    record=$(cat "$mode_record") || fail "Restore the installed payout mode record."
    previous=${record%%$'\n'*}
    if [[ $record == *$'\n'* ]]; then
      activated_by=${record#*$'\n'}
      [[ $previous == providers && $activated_by =~ ^[0-9a-f]{40}$ ]] || fail "Unknown installed payout mode."
    fi
  elif [[ -f $site && $(sed -n 1p "$site") != '# withdrawals='* ]] &&
       grep -qF 'reverse_proxy 127.0.0.3:9560' "$site" && grep -qF 'reverse_proxy 127.0.0.3:9575' "$site"; then
    # Installers before the record served providers only.
    previous=providers
    legacy=true
  else
    fail "Restore the installed payout mode record."
  fi
  case "$previous:$withdrawals" in
    deferred:providers) strict=true ;;
    providers:deferred) fail "Cannot remove payout recovery routes after activation." ;;
    providers:providers) if [[ $activated_by == "$commit" ]]; then strict=true; fi ;;
    deferred:deferred) ;;
    *) fail "Unknown installed payout mode." ;;
  esac
  # A reload may have exposed provider routes before the record was written.
  if [[ $withdrawals == deferred && -f $site && $(sed -n 1p "$site") == '# withdrawals=providers' ]]; then
    fail "The installed site may have exposed payout routes. Inspect Caddy and the providers before any deferred release."
  fi
fi
write_record() {
  printf '%s\n' "$@" > "$mode_record.new"
  mv -f "$mode_record.new" "$mode_record"
  sync "$mode_record" "$etc"
}
record_mode() {
  if [[ $first == false && $strict == true ]]; then
    write_record "$withdrawals" "$commit"
  else
    write_record "$withdrawals"
  fi
}
deposit=$(python3 "$stage/identity.py" "$stage" "$etc" "$first" "$strict")
# The validator's key file and leaf stores, made on this host by `glass node
# keygen` and never by a deploy, are in place for the staged config's
# service key, and outside what the installer replaces. The node's unit
# runs the same check, installed in $lib, before every start.
python3 -I "$stage/check-validator-key.py" "$stage/$config" glass-mainnet-node "$node_dir" "$faucet_dir" "$root"
if [[ $cutover == false ]]; then
  python3 -I "$stage/morps-release.py" install "$stage/glass" "$stage/$config" "$stage/app.tar.gz"
fi
network=$(cat "$stage/network-id")
[[ $("$stage/glass" faucet --config "$stage/$config" network) == "$network" ]] || fail "Release identity mismatch."
if [[ $first == true ]]; then
  for path in "$node_dir" "$faucet_dir" "$root/app" "$mode_record" "$binary" "$units/$node.service"; do
    [[ ! -e $path && ! -L $path ]] || fail "A mainnet installation already exists. No first-start permit issued."
  done
else
  registry=$faucet_dir/names/$network
  [[ -s $registry/names.json && -s $registry/used.bin && -d $registry/escrow ]] ||
    fail "Missing the installed names registry. Restore its escrow and address records together."
  [[ -s $node_dir/archive/state.bin && ! -e $node_dir/first-start && ! -L $node_dir/first-start &&
     -s $faucet_dir/faucet/wallet/wallet.bin && -d $faucet_dir/names && -d $node_dir/courier ]] ||
    fail "Missing mainnet checkpoint, courier or wallet, or an unfinished first start. Restore the original state."
  # An empty spent or issuance record would let redeemed tokens pay again
  # or accounts enrol again. The faucet writes its welcome record at its
  # first start and a window's records when it opens. The root marker
  # outlives a restore of the faucet's directory.
  [[ -s $records/welcomed.json ]] ||
    fail "Missing the faucet's welcome record. Restore the faucet wallet directory whole."
  check_records "$stage"
  [[ $("$binary" faucet --config "$etc/$config" network) == "$network" ]] || fail "Installed network mismatch."
fi

# A free port is normal. A listener may belong only to the service being
# replaced. The external bridge and Lightning listeners are never stopped.
for entry in 9480:$node 9490:$node 9500:$node 9510:$node 9520:$node 9530:$node 9540:$faucet 9541:$faucet 9550:$app 9561:$payouts 9580:$metrics; do
  port=${entry%:*}
  listeners=$(ss -Hltnp "sport = :$port")
  [[ -n $listeners ]] || continue
  while IFS= read -r listener; do
    [[ $first == false && $listener =~ pid=([0-9]+) ]] || fail "Unexpected listener on port $port."
    [[ $(ps -o unit= -p "${BASH_REMATCH[1]}" | tr -d '[:space:]') == "${entry#*:}.service" ]] ||
      fail "Port $port belongs to another unit."
  done <<< "$listeners"
done

if [[ $cutover == true ]]; then
  # Open only the release that actually started this ledger. Do not swap a
  # binary, acquire the faucet wallet lock, rewrite a unit or restart a service.
  # Nothing before the launch is kept for a rollback.
  rm -rf -- "$slot"
  ready "$node" node_ready
  ready "$app" app_ready
  ready "$metrics" metrics_ready
  ready "$faucet" faucet_ready
  ready "$payouts" payouts_ready
  open_ingress
  printf 'cutover\n' > "$stage/install-result"
  exit 0
fi

# Unpack and validate before a service is stopped. Only the public candidate
# is readable by the faucet user. The SSH stage and secrets remain private.
unpack_app
install -m 644 "$stage/payouts.mjs" "$release/app/payouts.mjs"
printf '%s\n' "$withdrawals" > "$release/app/withdrawals"
install -m 755 "$stage/glass" "$release/glass"
install -m 644 "$stage/$config" "$release/$config"
chmod 755 "$release"
caddy validate --adapter caddyfile --config "$stage/site.caddy"
# The first provider activation is as strict as a provider-backed launch.
# Only the ledger's first start may issue a permit.
# A routine upgrade proceeds while a provider is down or paused: discovery
# then closes new withdrawals and keeps claim recovery where it can.
if [[ $strict == true ]]; then mode=first; else mode=upgrade; fi
(cd "$release/app" && runuser -u glass-mainnet-status -- /usr/bin/node ./payouts.mjs --check "$mode")

if [[ $first == true ]]; then
  rm -rf -- "$slot"
  # The maintenance check above reloaded Caddy from disk before any listener
  # or signing process starts; the later check observes both roots again.
  # Names checks for overlapping directories by resolving each service's
  # path. Give the faucet traversal only. Node children stay private (0077).
  install -d -m 710 -o glass-mainnet-node -g "$faucet" "$node_dir"
  install -d -m 700 -o "$faucet" -g "$faucet" "$faucet_dir/faucet" "$faucet_dir/names"
else
  # Everything this release replaces, copied while still in service, so a
  # failed or half-done upgrade can be rolled back too. It takes the slot
  # once the faucet's recipient is verified, before anything is replaced.
  kept=$release/previous
  install -d -m 700 "$kept" "$kept/units" "$kept/lib"
  cp -p "$binary" "$kept/glass"
  cp -p "$etc/$config" "$kept/$config"
  for file in "$stage/"*.service "$stage/$timer"; do
    if [[ -e $units/${file##*/} ]]; then cp -p "$units/${file##*/}" "$kept/units/"; fi
  done
  for file in "${lib_files[@]}"; do
    if [[ -e $lib/$file ]]; then cp -p "$lib/$file" "$kept/lib/"; fi
  done
  if [[ -e $site ]]; then cp -p "$site" "$kept/site.caddy"; fi
  if [[ -e $mode_record ]]; then cp -p "$mode_record" "$kept/"; fi
  if [[ -d $root/app ]]; then cp -a "$root/app" "$kept/app"; fi
  keep_records
fi
runuser -u "$faucet" -- test -x "$node_dir" || fail "The names service cannot resolve the node's state paths."
if [[ $first == false ]]; then
  # The faucet owns an exclusive wallet lock. Verify its release with the
  # candidate offline, before replacing any installed executable.
  systemctl stop "$faucet"
fi
verify_wallet() {
  local recipient
  recipient=$(faucet_recipient "$release") || return 1
  if [[ $first == false ]]; then
    [[ $recipient == "$(tail -1 "$etc/network-mainnet")" ]] || return 1
  fi
  fill_recipient "$recipient" "$release/$config" > "$release/filled.toml" || return 1
  grep -qxF "recipient = \"$recipient\"" "$release/filled.toml" || return 1
  printf '%s\n%s\n%s\n' "$network" "$deposit" "$recipient" > "$release/record"
}
if ! verify_wallet; then
  if [[ $first == false ]]; then systemctl start "$faucet"; fi
  fail "Unable to verify the original faucet recipient. No release installed."
fi
if [[ $first == true ]]; then
  # A first-start failure after this point requires operator inspection. No
  # retry can manufacture a second permit or replace this wallet.
  install -m 600 "$release/record" "$etc/network-mainnet"
  # Nothing is public yet. A retry of this ledger keeps its launch mode.
  record_mode
  write_ingress starting
  sed -n 's/^nonce = "\([0-9a-f]*\)"$/\1/p' "$release/$config" > "$release/permit"
  [[ $(wc -c < "$release/permit") -eq 65 ]] || fail "Invalid first-start permit."
  install -m 600 -o glass-mainnet-node "$release/permit" "$node_dir/first-start"
  sync "$etc/network-mainnet" "$etc" "$node_dir/first-start" "$node_dir"
else
  keep_slot routine
  stop_services
fi

install -d -m 755 "$lib"
record_release
install -m 755 "$release/glass" "$binary.new"
mv -f "$binary.new" "$binary"
install -m 644 "${lib_files[@]/#/$stage/}" "$lib/"
# The administrator's rollback, from a private copy of this installer in
# $lib, under the install lock and into the install log.
install -d -m 755 "${rollback_command%/*}"
cat > "$rollback_command.new" <<'EOF'
#!/bin/bash
# Roll back the last mainnet install (deploy/mainnet/README.md#rollback).
set -euo pipefail
[[ $# == 0 ]] || { echo "Usage: glass-mainnet-rollback" >&2; exit 2; }
umask 022
cd /
tools=$(mktemp -d)
trap 'rm -rf -- "$tools"' EXIT
cp /usr/local/lib/glass-mainnet/{install-mainnet-node.sh,ingress.sh,check-discovery.py} "$tools/"
/bin/bash "$tools/install-mainnet-node.sh" "$tools" rollback 2>&1 | tee -a /var/log/scsv-mainnet-install.log
EOF
chmod 700 "$rollback_command.new"
mv -f "$rollback_command.new" "$rollback_command"
install -m 644 "$release/filled.toml" "$etc/$config.new"
mv -f "$etc/$config.new" "$etc/$config"
install -m 644 "$stage/"*.service "$stage/$timer" "$units/"
if [[ -d $root/app ]]; then mv "$root/app" "$release/old-app"; fi
mv "$release/app" "$root/app"
load_units

start_services
# Records the window's opening in the root marker once all three exist.
check_records "$lib"

if [[ $first == true ]]; then
  require_maintenance
  outside_acceptance first
  sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
  write_ingress private
  printf 'first\n' > "$stage/install-result"
  exit 0
fi

# The legacy site is the only evidence of its mode: record it first.
if [[ $legacy == true ]]; then write_record providers; fi
install -m 644 "$stage/site.caddy" "$release/site.caddy"
# Caddy may load the site before the record is written. A durable provider
# site keeps a retry strict and refuses a deferred release after power loss.
load_site "$release/site.caddy"
record_mode
if [[ $first == false && $strict == true ]]; then echo "Payout providers activated."; fi
sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
# The receiver reports this result, which sets the strictness of the public check.
if [[ $strict == true ]]; then result=activation; else result=routine; fi
printf '%s\n' "$result" > "$stage/install-result"
echo "Public services checked. Confirm the current publisher address in the node journal on the host."
