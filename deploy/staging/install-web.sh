#!/usr/bin/env bash
# Publish a web build against the installed staging network. The candidate,
# previous app and live app use the same filesystem for directory renames.
set -euo pipefail

stage=$1
install_root=${2:-/opt/glass-faucet-test}
app=$install_root/app
unit=glass-faucet-test-app
transaction=$(mktemp -d "$install_root/.app-deploy.XXXXXXXXXX")

finish() {
    local status=$?
    if [ "$status" -ne 0 ] && [ -d "$transaction/previous" ]; then
        echo 'The staging web app failed to start. Restoring the previous app.' >&2
        if { [ ! -e "$app" ] || mv -T -- "$app" "$transaction/failed"; } \
            && mv -T -- "$transaction/previous" "$app"; then
            systemctl reset-failed "$unit" 2>/dev/null || true
            systemctl restart "$unit" || echo 'Could not restart the restored staging app.' >&2
        else
            echo "Could not restore the staging app. The previous app is in $transaction/previous." >&2
            exit "$status"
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
tar xzf "$stage/app-staging.tar.gz" --no-same-owner -C "$transaction/new"
if [ ! -s "$app/dist/network.json" ] || ! cmp -s "$app/dist/network.json" "$transaction/new/dist/network.json"; then
    echo 'The staged app does not use the installed network.json. The installed app is unchanged.' >&2
    exit 1
fi
network=$("$install_root/glass" faucet --config "$install_root/glass_coins.toml" network)
if [ "$network" != "$(cat "$stage/staging-network-id")" ]; then
    echo 'The staging network identity changed during the build. The installed app is unchanged.' >&2
    exit 1
fi

mv -T -- "$app" "$transaction/previous"
mv -T -- "$transaction/new" "$app"
systemctl restart "$unit"
for ((attempt=0; attempt<30; attempt++)); do
    if systemctl is-active --quiet "$unit" \
        && curl --max-time 2 -fsS -o "$transaction/served-network.json" http://127.0.0.1:9550/network.json \
        && cmp -s "$transaction/served-network.json" "$app/dist/network.json"; then
        exit 0
    fi
    systemctl is-failed --quiet "$unit" && break
    sleep 1
done
echo 'The staging app did not serve the installed network.json after restart.' >&2
exit 1
