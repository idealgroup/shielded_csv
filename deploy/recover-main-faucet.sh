#!/usr/bin/env bash
# Start the installed faucet only when its funded wallet matches the running
# network. The deployment workflow runs this on the main demo host.
set -euo pipefail

binary=/usr/local/bin/glass
config=/etc/glasscoins/glass_coins.toml
record=/var/lib/glasscoins-deploy/network
faucet_dir=/var/lib/glasscoins/faucet
wallet=$faucet_dir/wallet/wallet.bin

fail() {
  echo "$*" >&2
  exit 1
}

systemctl is-active --quiet glasscoins-node || fail "The existing node must be running."
configured_dir=$(sed -n '/^\[faucet\]$/,/^\[/s/^data_dir = "\([^"]*\)"$/\1/p' "$config")
[ "$configured_dir" = "$faucet_dir" ] || fail "The installed config uses an unexpected faucet directory."
[ -s "$wallet" ] || fail "The existing faucet keyfile is missing or empty."
network=$(sed -n 's/^network=//p' "$record")
recipient=$(sed -n 's/^recipient=//p' "$record")
configured=$(sed -n '/^\[genesis_deposit\]$/,/^\[/s/^recipient = "\([0-9a-f]*\)"$/\1/p' "$config")
[[ $network =~ ^[0-9a-f]{64}$ && $recipient =~ ^[0-9a-f]{64}$ ]] || fail "The network record is invalid."
[ "$configured" = "$recipient" ] || fail "The installed config names a different genesis recipient."
[ "$("$binary" faucet --config "$config" network)" = "$network" ] || fail "The installed binary reports a different network."

if ! systemctl is-active --quiet glasscoins-faucet; then
  # The address command reads the wallet under its lock. The running service
  # already holds that lock when the unit is active.
  address=$(runuser -u glasscoins -- "$binary" faucet --config "$config" address)
  [ "$address" = "$recipient" ] || fail "The existing wallet does not match the genesis recipient."
  systemctl start glasscoins-faucet
fi

for _ in $(seq 15); do
  if curl -fsS -o /dev/null http://127.0.0.1:8140/status; then
    echo "The installed faucet is serving on the existing network."
    exit 0
  fi
  sleep 1
done
fail "The installed faucet did not become healthy."
