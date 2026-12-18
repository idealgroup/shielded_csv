#!/usr/bin/env bash
# render-l2-node-config.sh <template> <output>: render a validator-sequenced
# node config from <template> into <output>, filling in its placeholders
# L2_VALIDATOR_SERVICE_KEY, L2_SCAN_START_HEIGHT and DEPLOY_HOST from the
# environment variables of those names (DEPLOY_HOST is the host in the
# courier's public URL, which its mailbox signatures cover). Under validator
# sequencing the validator is the publisher, so there is no publisher key to
# put in.
#
# A deploy renders its config once and builds both the app's network.json
# (network-identity.py) and the node's installed config from <output>:
# whatever the substitution does, the app and its node are built from the
# same text. .github/workflows/deploy-mainnet.yml renders
# deploy/shielded_csv_mainnet.toml with it, from that Environment's MAINNET_*
# settings under these names; DEPLOY_HOST there names the public wallet,
# independent of the SSH target. The output holds public values only; it is
# still written private (umask 077), and a partial file is never left at
# <output>.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: render-l2-node-config.sh <template> <output>" >&2; exit 2; }
template=$1
output=$2
[[ "${L2_VALIDATOR_SERVICE_KEY:-}" =~ ^[0-9a-fA-F]{98}$ ]] || { echo "invalid L2_VALIDATOR_SERVICE_KEY"; exit 1; }
[[ "${DEPLOY_HOST:-}" =~ ^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$ ]] || { echo "invalid DEPLOY_HOST"; exit 1; }
height=${L2_SCAN_START_HEIGHT:-}
[[ "$height" =~ ^(0|[1-9][0-9]*)$ ]] && [ "${#height}" -le 10 ] && [ "$height" -le 4294967295 ] || { echo "invalid L2_SCAN_START_HEIGHT"; exit 1; }
umask 077
tmp=$(mktemp "$output.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
sed -e "s#L2_VALIDATOR_SERVICE_KEY#$L2_VALIDATOR_SERVICE_KEY#" \
    -e "s#scan_start_height = 0#scan_start_height = $height#" \
    -e "s#https://DEPLOY_HOST#https://$DEPLOY_HOST#" \
    "$template" > "$tmp"
# The template pins the origin as `scan_start_height = 0`; without that line
# the substitution above would silently leave the node without one.
grep -Eq "^scan_start_height = ${height}([[:space:]]|#|\$)" "$tmp" || { echo "the template has no scan_start_height = 0 line to set" >&2; exit 1; }
mv -f "$tmp" "$output"
