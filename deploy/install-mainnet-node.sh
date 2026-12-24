#!/usr/bin/env bash
# Install one matched mainnet release. The second argument permits an empty
# host's first start only (true), or replaces the static web files alone
# (web). There is no reset, rescan or wallet rotation path.
set -euo pipefail
stage=$1
first=$2
[[ $first == true || $first == false || $first == web ]] || exit 2
etc=/etc/glasscoins
config=glass_coins_mainnet.toml
node=glasscoins-node-mainnet
faucet=glass-mainnet-faucet
app=glass-mainnet-app
payouts=glass-mainnet-payouts
timer=glass-mainnet-ip-intel.timer
metrics=glass-mainnet-metrics
metrics_user=glass-mainnet-host-metrics
node_dir=/var/lib/glasscoins/node-mainnet
faucet_dir=/var/lib/glass-mainnet-faucet
root=/opt/glass-mainnet
site=/etc/caddy/conf.d/glass-mainnet.caddy
units=/etc/systemd/system
# Caddy's flood protection: its global options, named to sort before every
# site in the imported directory, and a drop-in for its packaged unit.
global=/etc/caddy/conf.d/00-glass-mainnet-global.caddy
caddy_dropin=$units/caddy.service.d/10-flood-guard.conf
records=$faucet_dir/faucet/wallet
campaign_marker=$etc/faucet-mainnet-campaign
lib=/usr/local/lib/glass-mainnet
binary=/usr/local/bin/glass-mainnet
sdk_list=$etc/sdk-mainnet-builds
# Installed in $lib, where the units and the rollback timer run them.
lib_files=(check-publisher-key.py check-faucet-records.py check-validator-key.py node_config.py
  bitcoin-metrics.py ingress-state.py)
fail() { echo "$*" >&2; exit 1; }
# The config as installed: the faucet's recipient in place of its placeholder.
fill_recipient() { sed "s/^recipient = \"FAUCET_ADDRESS\"$/recipient = \"$1\"/" "$2"; }
http() { curl --noproxy '*' -fsS --max-time 6 "http://127.0.0.3:$1"; }
app_ready() { http 9550/network.json | cmp -s - "$root/app/dist/network.json"; }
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

if [[ $first == web ]]; then
  # Only dist changes: no service stops, restarts or reloads, Caddy
  # included. The app reads dist from disk on each request, under its
  # unchanged working directory. The release still ships every file, and
  # all but the static files must match what is installed.
  commit=$(sed -n 's/^\([0-9a-f]\{40\}\) web$/\1/p' "$stage/release.id" 2>/dev/null) || commit=
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "Missing the release commit and mode."
  [[ -d $root/app/dist && ! -L $root/app/dist && -f $etc/network-mainnet ]] ||
    fail "A web release needs an installed network. Install a routine release."
  source "$stage/ingress.sh"
  if [[ -f $ingress_record ]]; then
    [[ $(cat "$ingress_record") =~ ^public\ [0-9a-f]{40}(\ [0-9a-f]{64}){3}$ ]] ||
      fail "A web release needs the public site. Finish the launch first."
  elif [[ ! -f $site ]] || ! grep -qF 'reverse_proxy 127.0.0.3:9480' "$site"; then
    fail "Missing the installed ingress record or legacy public site."
  fi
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
      cmp -s "$stage/global.caddy" "$global" &&
      cmp -s "$stage/caddy-guard.conf" "$caddy_dropin" &&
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
  # The payout check loads the SDK module dist names when it next starts,
  # which may be long after this release. Check the new module now, as a
  # routine release does, beside the installed check and its mode.
  install -m 644 "$root/app/payouts.mjs" "$root/app/withdrawals" "$release/app/"
  chmod 755 "$release"
  (cd "$release/app" && runuser -u glass-mainnet-status -- /usr/bin/node ./payouts.mjs --check upgrade) ||
    fail "The payout check refused the new SDK module. Nothing was changed."
  # The new files reach the disk before the exchange that names them does.
  sync -f "$release/app/dist"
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
  exchange "$release/app/dist" "$root/app/dist"
  for ((attempt=0; attempt<10; attempt++)); do
    if app_ready 2>/dev/null; then
      sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
      printf 'web\n' > "$stage/install-result"
      exit 0
    fi
    sleep 1
  done
  # The previous files are served again. Nothing else changed.
  exchange "$release/app/dist" "$root/app/dist"
  fail "The app did not serve the new web files. The previous files are restored."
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
python3 -I "$stage/check-publisher-key.py" "$etc"
getent group bitcoin >/dev/null || fail "Set up Bitcoin Core first."
systemctl is-active --quiet bitcoind
systemctl is-active --quiet caddy
[[ $(grep -Fxc 'import /etc/caddy/conf.d/*.caddy' /etc/caddy/Caddyfile) == 1 ]] ||
  fail "Caddy must import the site's directory exactly once."
for user in glass-mainnet-node "$faucet" "$app" glass-mainnet-status; do
  id "$user" >/dev/null || fail "Provision the mainnet service accounts first."
done
# The one account made here: it owns no file and holds no secret, so a release
# that needs it stays a routine one. Its name is not the metrics unit's: while
# an installed unit with DynamicUser runs, systemd lends it a user of the
# unit's own name, which would pass this check and make useradd refuse.
id "$metrics_user" >/dev/null 2>&1 ||
  useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$metrics_user" ||
  fail "Could not create the metrics service account."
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
mode_record=$etc/payouts-mainnet-mode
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
if [[ $cutover == true ]]; then
  # Open only the release that actually started this ledger. Do not swap a
  # binary, acquire the faucet wallet lock, rewrite a unit or restart a service.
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
# And as the host will load it, after the global options.
printf 'import %s\n' "$stage/global.caddy" "$stage/site.caddy" > "$release/Caddyfile"
caddy validate --adapter caddyfile --config "$release/Caddyfile"
# The first provider activation is as strict as a provider-backed launch.
# Only the ledger's first start may issue a permit.
# A routine upgrade proceeds while a provider is down or paused: discovery
# then closes new withdrawals and keeps claim recovery where it can.
if [[ $strict == true ]]; then mode=first; else mode=upgrade; fi
(cd "$release/app" && runuser -u glass-mainnet-status -- /usr/bin/node ./payouts.mjs --check "$mode")

if [[ $first == true ]]; then
  # The maintenance check above reloaded Caddy from disk before any listener
  # or signing process starts; the later check observes both roots again.
  # Names checks for overlapping directories by resolving each service's
  # path. Give the faucet traversal only. Node children stay private (0077).
  install -d -m 710 -o glass-mainnet-node -g "$faucet" "$node_dir"
  install -d -m 700 -o "$faucet" -g "$faucet" "$faucet_dir/faucet" "$faucet_dir/names"
fi
runuser -u "$faucet" -- test -x "$node_dir" || fail "The names service cannot resolve the node's state paths."
if [[ $first == false ]]; then
  # The faucet owns an exclusive wallet lock. Verify its release with the
  # candidate offline, before replacing any installed executable.
  systemctl stop "$faucet"
fi
verify_wallet() {
  local recipient
  recipient=$(runuser -u "$faucet" -- "$release/glass" faucet --config "$release/$config" address) || return 1
  [[ $recipient =~ ^[0-9a-f]{64}$ ]] || return 1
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
  # A release before the metrics has no metrics unit to stop, and stopping
  # an unknown unit fails (and with it this script, the faucet left stopped).
  running=("$timer" glass-mainnet-ip-intel "$app" "$payouts" "$node")
  [[ ! -e $units/$metrics.service ]] || running+=("$metrics")
  systemctl stop "${running[@]}"
fi

install -m 755 "$release/glass" "$binary.new"
mv -f "$binary.new" "$binary"
install -d -m 755 "$lib"
install -m 644 "${lib_files[@]/#/$stage/}" "$lib/"
install -m 644 "$release/filled.toml" "$etc/$config.new"
mv -f "$etc/$config.new" "$etc/$config"
install -m 644 "$stage/"*.service "$stage/$timer" "$units/"
# Caddy is not restarted for its drop-in. The reload below applies the restart
# policy and memory limit; its environment and OOM score wait for its next start.
install -d -m 755 "${caddy_dropin%/*}"
install -m 644 "$stage/caddy-guard.conf" "$caddy_dropin"
if [[ -d $root/app ]]; then mv "$root/app" "$release/old-app"; fi
mv "$release/app" "$root/app"
systemctl daemon-reload
systemctl reset-failed "$node" "$faucet" "$app" "$payouts" "$metrics" 2>/dev/null || true
systemctl enable "$node" "$faucet" "$app" "$payouts" "$metrics" "$timer" glass-mainnet-ingress-rollback

systemctl start "$node"
ready "$node" node_ready
systemctl start "$faucet" "$app" "$timer" "$payouts" "$metrics"
ready "$app" app_ready
ready "$metrics" metrics_ready
ready "$faucet" faucet_ready
ready "$payouts" payouts_ready
# Records the window's opening in the root marker once all three exist.
check_records "$lib"

# Replace a file Caddy imports whole: a partial site would hide its mode
# line. The import matches *.caddy only, so Caddy never reads the .new file.
replace_include() {
  cp -p "$1" "$2.new"
  sync "$2.new"
  mv -f "$2.new" "$2"
  sync "${2%/*}"
}
# Put back the copy of a replaced include, or none if there was none.
restore_include() {
  if [[ -f $1 ]]; then
    replace_include "$1" "$2"
  else
    rm -f "$2"
    sync "${2%/*}"
  fi
}
# The global options go in just before a reload this script makes anyway, once
# every service is ready, so a refusal is known and undone at once. They hold
# with the maintenance include and the public site alike, so a first start
# installs them in maintenance and the cutover, which changes the site alone,
# opens behind them.
install_global() {
  if [[ -e $global ]]; then cp -p "$global" "$release/previous-global.caddy"; fi
  install -m 644 "$stage/global.caddy" "$release/global.caddy"
  replace_include "$release/global.caddy" "$global"
}

if [[ $first == true ]]; then
  install_global
  if ! (require_maintenance); then
    restore_include "$release/previous-global.caddy" "$global"
    systemctl reload caddy || true
    fail "Caddy did not confirm maintenance with the global options. The previous ones are restored."
  fi
  outside_acceptance first
  sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
  write_ingress private
  printf 'first\n' > "$stage/install-result"
  exit 0
fi

# Keep an existing site if Caddy's reload fails. The directory is
# imported by the dedicated host's Caddyfile.
if [[ -e $site ]]; then cp -p "$site" "$release/previous.caddy"; fi
# The legacy site is the only evidence of its mode: record it first.
if [[ $legacy == true ]]; then write_record providers; fi
install -m 644 "$stage/site.caddy" "$release/site.caddy"
# Caddy may load the site before the record is written. A durable provider
# site keeps a retry strict and refuses a deferred release after power loss.
replace_include "$release/site.caddy" "$site"
install_global
if ! systemctl reload caddy; then
  restore_include "$release/previous.caddy" "$site"
  restore_include "$release/previous-global.caddy" "$global"
  systemctl reload caddy || true
  fail "Caddy refused the mainnet site or its global options."
fi
record_mode
if [[ $first == false && $strict == true ]]; then echo "Payout providers activated."; fi
sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"
# The receiver reports this result, which sets the strictness of the public check.
if [[ $strict == true ]]; then result=activation; else result=routine; fi
printf '%s\n' "$result" > "$stage/install-result"
echo "Public services checked. Confirm the current publisher address in the node journal on the host."
