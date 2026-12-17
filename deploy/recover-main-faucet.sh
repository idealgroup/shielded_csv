#!/usr/bin/env bash
# Verify the installed faucet under its wallet lock and serve the recorded
# network. The deployment workflow runs this on the main demo host.
set -euo pipefail

binary=${SHIELDED_CSV_BIN_DIR:-/usr/local/bin}/shielded_csv
config=${SHIELDED_CSV_ETC:-/etc/shieldedcsv}/shielded_csv.toml
record=${SHIELDED_CSV_RECORD_DIR:-/var/lib/shieldedcsv-deploy}/network
faucet_dir=${SHIELDED_CSV_FAUCET_DIR:-/var/lib/shieldedcsv/faucet}
user=${SHIELDED_CSV_USER:-shieldedcsv}
wallet=$faucet_dir/wallet/wallet.bin
faucet=shieldedcsv-faucet

fail() {
  echo "$*" >&2
  exit 1
}

systemctl is-active --quiet shieldedcsv-node || fail "The existing node must be running."
configured_dir=$(sed -n '/^\[faucet\]$/,/^\[/s/^data_dir = "\([^"]*\)"$/\1/p' "$config")
[ "$configured_dir" = "$faucet_dir" ] || fail "The installed config uses an unexpected faucet directory."
[ -s "$wallet" ] || fail "The existing faucet keyfile is missing or empty."
network=$(sed -n 's/^network=//p' "$record")
recipient=$(sed -n 's/^recipient=//p' "$record")
configured=$(sed -n '/^\[genesis_deposit\]$/,/^\[/s/^recipient = "\([0-9a-f]*\)"$/\1/p' "$config")
[[ $network =~ ^[0-9a-f]{64}$ && $recipient =~ ^[0-9a-f]{64}$ ]] || fail "The network record is invalid."
[ "$configured" = "$recipient" ] || fail "The installed config names a different genesis recipient."
[ "$("$binary" faucet --config "$config" network)" = "$network" ] || fail "The installed binary reports a different network."

# The service holds the wallet lock for its lifetime. Stop it even if it is
# between restarts so that the address check can take the service's lock.
systemctl stop "$faucet" || fail "Could not stop the installed faucet to verify its wallet."
[ -s "$wallet" ] || fail "The existing faucet keyfile disappeared before verification."
address=$(runuser -u "$user" -- "$binary" faucet --config "$config" address) \
  || fail "Could not verify the existing faucet wallet. The faucet remains stopped."
[ "$address" = "$recipient" ] || fail "The existing wallet does not match the genesis recipient. The faucet remains stopped."
systemctl reset-failed "$faucet" 2>/dev/null || true
systemctl start "$faucet"

for _ in $(seq 15); do
  if systemctl is-active --quiet "$faucet" \
    && curl --max-time 2 -fsS -o /dev/null http://127.0.0.1:8140/status; then
    echo "Verified the recorded genesis recipient. The installed faucet is serving on the existing network."
    exit 0
  fi
  sleep 1
done
fail "The installed faucet did not become healthy."
