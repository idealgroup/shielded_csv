#!/usr/bin/env bash
# Run on the external deploy runner, using only the public origins and reviewed sidecars.
set -euo pipefail
wallet="https://$MAINNET_WALLET_HOST"
faucet="https://$MAINNET_FAUCET_HOST"

code() { curl --noproxy '*' --silent --show-error --max-time 15 -o /dev/null -w '%{http_code}' "$1"; }
# Keep the body separate so that a redirect or partial response cannot pass.
response=$(mktemp)
trap 'rm -f -- "$response"' EXIT
check() {
  local status
  status=$(curl --noproxy '*' --fail --silent --show-error --max-time 15 --retry 2 --retry-all-errors --retry-max-time 15 -o "$response" -w '%{http_code}' "$1") || return 1
  [[ $status == 200 ]] || return 1
  cat "$response"
}

if [[ $1 == maintenance ]]; then
  [[ $(code "$wallet/") == 503 && $(code "$faucet/") == 503 ]] || exit 1
  exit
fi

case "$1" in
  cutover|activation) strict=true ;;
  routine) strict=false ;;
  *) exit 1 ;;
esac
check "$wallet/" > /dev/null
check "$wallet/network.json" | cmp - "$INPUTS/network.json"
check "$wallet/morps-keys.bin" | cmp - "$INPUTS/morps-keys.bin"
check "$wallet/sdk/manifest.json" | cmp - "$INPUTS/sdk-manifest.json"
check "$wallet/sdk/morps-keys.bin" | cmp - "$INPUTS/morps-keys.bin"
for path in publisher vrpc archive validator courier explorer-api; do
  check "$wallet/$path/health" > /dev/null
done
# The public runner is outside the monitor's source IP allowlist.
[[ $(code "$wallet/monitor/bitcoin") == 404 ]] || exit 1
check "$faucet/" > /dev/null
check "$faucet/faucet/status" | python3 -c 'import json,sys; sys.exit(set(json.load(sys.stdin)["providers"]) != {"github", "x"})'
check "$faucet/faucet/names/status" | python3 -c '
import json, sys
status = json.load(sys.stdin)
sys.exit((status["network"], status["courier"], status["login"]) != (sys.argv[1], sys.argv[2], "login/x"))
' "$(cat "$INPUTS/network-id")" "$wallet/courier"

discovery() {
  local bridge lightning_code
  bridge=$(check "$wallet/bridge/status") || return 1
  lightning_code=$(code "$wallet/lightning/status") || return 1
  python3 -I "$(dirname "$0")/check-discovery.py" "$bridge" "$lightning_code" "$strict" "$(date -u +%FT%T+00:00)" "$wallet/lightning"
}
# Refetch probes that straddle the withdrawal opening.
for attempt in 1 2 3; do
  discovery && exit 0
  (( attempt < 3 )) || exit 1
  sleep 5
done
