#!/usr/bin/env bash
set -euo pipefail
mkdir "$INPUTS/release"
cp web/client/network.json web/dist/morps-keys.bin "$INPUTS/"
cp "$INPUTS"/{glass,app.tar.gz,glass_coins_mainnet.toml,site.caddy,network-id} \
  deploy/{install-mainnet-node.sh,glasscoins-node-mainnet.service,keep-sdk-builds.sh,morps-release.py,node_config.py,check-validator-key.py} \
  deploy/mainnet/{*.service,*.timer,payouts.mjs,identity.py,check-publisher-key.py,check-faucet-records.py,check-discovery.py,bitcoin-metrics.py,ingress.sh,ingress-state.py} "$INPUTS/release/"
if [[ "$ACCELERATED_X86" == true ]]; then
  cat deploy/mainnet/require-pclmulqdq.sh deploy/install-mainnet-node.sh > "$INPUTS/release/install-mainnet-node.sh"
fi
printf '%s %s\n' "$GITHUB_SHA" "$FIRST_START" > "$INPUTS/release/release.id"
(cd "$INPUTS/release" && tar -cf ../release.tar -- *)
digest=$(sha256sum "$INPUTS/release.tar")
echo "release_sha256=${digest%% *}" >> "$GITHUB_OUTPUT"
