#!/usr/bin/env bash
# Public host only. Offline address generation, no network dispatch.
set -euo pipefail
[[ $# == 2 && $EUID == 0 ]] || exit 2
prepared=/var/lib/scsv-prepared
[[ ! -e /var/lib/glass-mainnet-faucet && ! -e /etc/glasscoins/network-mainnet ]]
umask 077
mkdir -m 0711 "$prepared"
install -d -o glass-mainnet-faucet -g glass-mainnet-faucet -m 0700 "$prepared/faucet"
sed 's|^data_dir = "/var/lib/glass-mainnet-faucet/faucet"$|data_dir = "/var/lib/scsv-prepared/faucet"|' "$2" > "$prepared/offline.toml"
grep -qxF 'data_dir = "/var/lib/scsv-prepared/faucet"' "$prepared/offline.toml"
chmod 0644 "$prepared/offline.toml"
install -m 0755 "$1" "$prepared/glass"
network=$(runuser -u glass-mainnet-faucet -- "$prepared/glass" faucet --config "$prepared/offline.toml" network)
recipient=$(runuser -u glass-mainnet-faucet -- "$prepared/glass" faucet --config "$prepared/offline.toml" address)
[[ $network =~ ^[0-9a-f]{64}$ && $recipient =~ ^[0-9a-f]{64}$ && -s $prepared/faucet/wallet/wallet.bin ]]
printf '%s\n%s\n' "$network" "$recipient" > "$prepared/pins"
sync "$prepared/pins" "$prepared/faucet/wallet/wallet.bin" "$prepared"
echo 'Offline faucet prepared. Compare the two public identifiers in the pins file.'
