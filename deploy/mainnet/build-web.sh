#!/usr/bin/env bash
set -euo pipefail
export GLASS_BUILD_CLI="$INPUTS/glass"
python3 ../deploy/morps-release.py build "$GLASS_BUILD_CLI" "$INPUTS/glass_coins_mainnet.toml" client > "$INPUTS/network-id"
node ../deploy/mainnet/verify-wallet.mjs "$INPUTS/network-id"
npm ci
WALLET_TEST_GUIDE=0 npm run build
cmp client/network.json dist/network.json
npm prune --omit=dev
tar czf "$INPUTS/app.tar.gz" dist server.js create-handler.js report-handler.js derive-pool.js derive-worker.js ip-intel.js ip-intel-update.mjs client/src/argon2-key.js client/src/report-format.js package.json package-lock.json node_modules
