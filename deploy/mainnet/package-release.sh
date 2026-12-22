#!/usr/bin/env bash
set -euo pipefail
mkdir "$INPUTS/release"
cp web/client/network.json web/dist/morps-keys.bin "$INPUTS/"
cp "$INPUTS"/{glass,app.tar.gz,glass_coins_mainnet.toml,site.caddy,network-id} \
  deploy/{install-mainnet-node.sh,glasscoins-node-mainnet.service,keep-sdk-builds.sh,morps-release.py,node_config.py,check-validator-key.py} \
  deploy/mainnet/{*.service,*.timer,payouts.mjs,identity.py,check-publisher-key.py,check-faucet-records.py,check-discovery.py,bitcoin-metrics.py,ingress.sh,ingress-state.py} "$INPUTS/release/"
# The persisted formats this build reads and writes, which gate a rollback.
python3 -I deploy/mainnet/release-formats.py > "$INPUTS/release/formats"
if [[ "$ACCELERATED_X86" == true ]]; then
  cat deploy/mainnet/require-pclmulqdq.sh deploy/install-mainnet-node.sh > "$INPUTS/release/install-mainnet-node.sh"
fi
# The mode the host approval names: a first start, a full upgrade or the web files alone.
case "$FIRST_START $WEB_ONLY" in
  "true false"|"false false") mode=$FIRST_START ;;
  "false true") mode=web ;;
  *) exit 1 ;;
esac
printf '%s %s\n' "$GITHUB_SHA" "$mode" > "$INPUTS/release/release.id"
(cd "$INPUTS/release" && tar -cf ../release.tar -- *)
digest=$(sha256sum "$INPUTS/release.tar")
echo "release_sha256=${digest%% *}" >> "$GITHUB_OUTPUT"
echo "release_mode=$mode" >> "$GITHUB_OUTPUT"
