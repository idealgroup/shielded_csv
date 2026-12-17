#!/usr/bin/env bash
# Install one release of the node, auxiliary services, site and browser app.
# The upgrade path has no permit to create a ledger and never rotates data.
set -euo pipefail

stage=$1
root=${2:-/opt/shielded-csv-faucet-test}
units=${3:-/etc/systemd/system}
caddy_dir=${4:-/etc/caddy}
user=${5:-shielded-csv-faucet-test}
permit=${6:-/run/shielded-csv-faucet-test-node/first-start}
caddy=${7:-/usr/local/bin/caddy}
# The wallet module builds published, which only root writes (keep-sdk-builds.sh).
sdk_list=${8:-/etc/shielded-csv-faucet-test/sdk-builds}
config=$root/shielded_csv.toml
site=$caddy_dir/conf.d/faucet-test.caddy
node=shielded-csv-faucet-test-node
faucet=shielded-csv-faucet-test-faucet
lightning=shielded-csv-faucet-test-lightning
app=shielded-csv-faucet-test-app
xstandin=shielded-csv-faucet-test-xstandin
timer=shielded-csv-faucet-test-ip-intel.timer
services=("$faucet" "$lightning" "$node" "$app" "$xstandin")
unit_files=("${services[@]/%/.service}" shielded-csv-faucet-test-ip-intel.service "$timer")

fail() { echo "$*" >&2; exit 1; }
setting() { sed -n "/^\[$2\]\$/,/^\[/s/^$3 = \"\([^\"]*\)\"\$/\1/p" "$1"; }
as_service() {
    if [ "$(id -un)" = "$user" ]; then "$@"; else runuser -u "$user" -- "$@"; fi
}
http() { curl --max-time 2 -fsS -o /dev/null "http://127.0.0.1:$1"; }
ready() {
    local unit=$1 attempts=$2
    shift 2
    local attempt
    for ((attempt=0; attempt<attempts; attempt++)); do
        if systemctl is-active --quiet "$unit" && "$@"; then return 0; fi
        systemctl is-failed --quiet "$unit" && break
        sleep 1
    done
    journalctl -u "$unit" -n 20 --no-pager
    return 1
}
node_ready() { http 9490/health && http 9520/health && http 9510/health && http 9560/status; }
app_ready() {
    curl --max-time 2 -fsS -o "$transaction/served-network.json" http://127.0.0.1:9550/network.json \
        && cmp -s "$transaction/served-network.json" "$root/app/dist/network.json"
}
start_core() {
    systemctl reset-failed "${services[@]}" 2>/dev/null || true
    systemctl start "$node" && ready "$node" 300 node_ready \
        && systemctl start "$app" "$xstandin" \
        && ready "$app" 30 app_ready && ready "$xstandin" 30 http 9570/
}
verify_faucet_wallet() {
    local binary=$1 settings=$2 address
    if [[ -s "$faucet_dir/wallet/wallet.bin" ]] \
        && address=$(as_service "$binary" faucet --config "$settings" address) \
        && [[ $address == "$recipient" ]]; then
        return 0
    fi
    echo "Could not verify staging's funded faucet wallet." >&2
    return 1
}
verify_lightning_wallet() {
    local binary=$1 settings=$2
    # The generic wallet open is read-only and refuses a keyfile the
    # Lightning service would rotate away. The service has released its lock.
    if [[ -s "$lightning_dir/wallet/wallet.bin" && ! -e "$lightning_dir/lightning.set-aside" ]] \
        && as_service "$binary" wallet --config "$settings" \
            --keyfile "$lightning_dir/wallet/wallet.bin" balance >/dev/null; then
        return 0
    fi
    echo "Could not open the existing staging Lightning wallet." >&2
    return 1
}
start_faucet() {
    systemctl start "$faucet" && ready "$faucet" 60 http 9540/status
}
start_lightning() {
    # The service can stay unready while LND is unreachable. Core staging
    # service and rollback must succeed independently of payout readiness.
    if ! systemctl start "$lightning" || ! ready "$lightning" 5 http 9575/status; then
        echo '::warning::The staging Lightning payout service is unavailable. Check staging Lightning and LND.' >&2
    elif ! http 9575/health; then
        echo '::warning::The staging Lightning service is holding payouts.' >&2
    fi
}
restore_payouts() {
    verify_faucet_wallet "$root/shielded_csv" "$config" && start_faucet || return 1
    if verify_lightning_wallet "$root/shielded_csv" "$config"; then
        start_lightning
    else
        echo '::warning::Lightning remains stopped. The previous binary must be able to open its existing wallet.' >&2
    fi
}

network=$(cat "$stage/staging-network-id")
[[ $network =~ ^[0-9a-f]{64}$ ]] || fail "Missing the staging network identity."
[[ $(sha256sum < "$config") == "$(cat "$stage/staging-config.sha256")" ]] \
    && [[ $("$root/shielded_csv" faucet --config "$config" network) == "$network" ]] \
    || fail "The staging network or config changed during the build. Retry the upgrade."
candidate=$stage/shielded_csv.toml
[[ $("$stage/shielded_csv" faucet --config "$candidate" network) == "$network" ]] \
    || fail "The candidate changes staging's network identity. For an intentional new network, dispatch Deploy staging with reset_staging_network=true."
[[ ! -e "$permit" && ! -L "$permit" ]] \
    && grep -qxF "ledger_start_permit = \"$permit\"" "$candidate" \
    || fail "The staging upgrade requires the node's checkpoint guard and no first-start permit."
recipient=$(setting "$candidate" genesis_deposit recipient)
[[ $recipient =~ ^[0-9a-f]{64}$ ]] \
    && [[ $recipient == "$(setting "$config" genesis_deposit recipient)" ]] \
    || fail "The staging upgrade must preserve the genesis recipient."
ledger=$(setting "$config" archive data_dir)
faucet_dir=$(setting "$config" faucet data_dir)
lightning_dir=$(setting "$config" lightning data_dir)
[[ $ledger == /* && $faucet_dir == /* && $lightning_dir == /* ]] \
    && [[ -s "$ledger/state.bin" && -s "$faucet_dir/wallet/wallet.bin" && -s "$lightning_dir/wallet/wallet.bin" ]] \
    || fail "The existing staging ledger checkpoint or a service wallet is missing."
[[ ! -e "$lightning_dir/lightning.set-aside" ]] \
    || fail "The existing Lightning wallet has an unfinished rotation."
grep -q '^import /etc/caddy/conf.d/' "$caddy_dir/Caddyfile" \
    || fail "The host Caddyfile must import /etc/caddy/conf.d."

transaction=$(mktemp -d "$root/.release.XXXXXXXXXX")
restore=
restart_previous=
finish() {
    local status=$?
    if [ "$status" -ne 0 ] && [ -n "$restore" ]; then
        echo 'The staging upgrade failed. Restoring the previous release.' >&2
        if systemctl stop "$timer" "${services[@]}" \
            && cp -p "$transaction/old/shielded_csv" "$transaction/restored-shielded-csv" \
            && mv -f "$transaction/restored-shielded-csv" "$root/shielded_csv" \
            && cp -p "$transaction/old/shielded_csv.toml" "$transaction/old/x-standin.mjs" "$root/" \
            && cp -p "$transaction/old/"*.service "$transaction/old/$timer" "$units/" \
            && cp -p "$transaction/old/site.caddy" "$site" \
            && { [ ! -d "$transaction/old/app" ] \
                || { rm -rf -- "$root/app" && mv "$transaction/old/app" "$root/app"; }; } \
            && systemctl daemon-reload \
            && systemctl reload caddy \
            && [[ -s "$ledger/state.bin" && ! -e "$permit" ]] \
            && start_core \
            && restore_payouts \
            && systemctl start "$timer"; then
            echo 'The previous staging node, web app and faucet are serving again.' >&2
        else
            echo "Could not restore staging service. The previous release files are in $transaction." >&2
            echo 'The previous binary may refuse a checkpoint or keyfile written in a newer format. Check the service journal before retrying.' >&2
            exit "$status"
        fi
    elif [ "$status" -ne 0 ] && [ -n "$restart_previous" ]; then
        if ! restore_payouts; then
            echo "Could not verify and restart the installed staging faucet." >&2
        fi
    fi
    rm -rf -- "$transaction"
    exit "$status"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

install -d -m 755 "$transaction/new"
install -d -m 700 "$transaction/old"
tar xzf "$stage/app-staging.tar.gz" --no-same-owner -C "$transaction/new"
test -s "$transaction/new/dist/network.json"
# Earlier builds of the wallet module stay beside the new one
# (dist/sdk/<hash>/), as on main. The installed app keeps its own, for
# the rollback. The new build is read from the release, and recorded in
# $sdk_list only once the upgrade has succeeded, below: a rollback leaves
# the list as it was.
sdk_build=$(sh "$stage/keep-sdk-builds.sh" release "$stage/app-staging.tar.gz")
sh "$stage/keep-sdk-builds.sh" save "$root/app" "$transaction/sdk-builds" "$sdk_list"
sh "$stage/keep-sdk-builds.sh" restore "$transaction/new" "$transaction/sdk-builds" "$sdk_list" "$sdk_build"
cp -p "$root/shielded_csv" "$config" "$root/x-standin.mjs" "$transaction/old/"
cp -p "$site" "$transaction/old/site.caddy"
for unit_file in "${unit_files[@]}"; do
    cp -p "$units/$unit_file" "$transaction/old/"
done
# The private SSH stage cannot be read by the service user.
chmod 755 "$transaction"
install -d -m 755 "$transaction/check"
install -m 755 "$stage/shielded_csv" "$transaction/check/shielded_csv"
install -m 644 "$candidate" "$transaction/check/shielded_csv.toml"
restart_previous=1
systemctl stop "$faucet" "$lightning"
verify_faucet_wallet "$transaction/check/shielded_csv" "$transaction/check/shielded_csv.toml"
verify_lightning_wallet "$transaction/check/shielded_csv" "$transaction/check/shielded_csv.toml"

restore=1
systemctl stop "$timer" "${services[@]}"
mv "$transaction/check/shielded_csv" "$root/shielded_csv"
mv "$transaction/check/shielded_csv.toml" "$config"
install -m 644 "$stage/x-standin.mjs" "$root/x-standin.mjs"
for unit_file in "${unit_files[@]}"; do
    install -m 644 "$stage/$unit_file" "$units/$unit_file"
done
mv "$root/app" "$transaction/old/app"
mv "$transaction/new" "$root/app"
install -m 644 "$stage/site.caddy" "$site"
"$caddy" validate --config "$caddy_dir/Caddyfile"
systemctl daemon-reload
start_core
systemctl reload caddy
systemctl enable --now "$timer"
systemctl enable "${services[@]}"
start_faucet
start_lightning
# The upgrade stands: nothing below rolls it back.
restore=
if ! sh "$stage/keep-sdk-builds.sh" record "$sdk_list" "$sdk_build"; then
    echo "::warning::Could not record the wallet module build $sdk_build in $sdk_list: the next upgrade keeps it only if it is recorded." >&2
fi
