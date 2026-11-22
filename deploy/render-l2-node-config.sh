#!/usr/bin/env bash
# render-l2-node-config.sh <template> <output>: the L2 node config the deploy
# installs, from deploy/glass_coins_l2.toml and the l2-demo Environment's
# L2_VALIDATOR_PUBKEY, L2_PUBLISHER_PUBKEY, L2_SCAN_START_HEIGHT and
# DEPLOY_HOST (the host in the courier's public URL, which its mailbox
# signatures cover).
#
# .github/workflows/deploy-l2.yml renders the config once, before it builds
# the web app, and both the app's network.json (network-identity.py) and the
# node (the staged glass_coins_l2.toml) read that one file: whatever the
# substitution does, the app and its node are built from the same text.
# The output holds public values only; it is still written private (umask
# 077), and a partial file is never left at <output>.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: render-l2-node-config.sh <template> <output>" >&2; exit 2; }
template=$1
output=$2
for name in L2_VALIDATOR_PUBKEY L2_PUBLISHER_PUBKEY; do
  [[ "${!name:-}" =~ ^[0-9a-fA-F]{64}$ ]] || { echo "invalid $name"; exit 1; }
done
[[ "${DEPLOY_HOST:-}" =~ ^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$ ]] || { echo "invalid DEPLOY_HOST"; exit 1; }
height=${L2_SCAN_START_HEIGHT:-}
[[ "$height" =~ ^(0|[1-9][0-9]*)$ ]] && [ "${#height}" -le 10 ] && [ "$height" -le 4294967295 ] || { echo "invalid L2_SCAN_START_HEIGHT"; exit 1; }
umask 077
tmp=$(mktemp "$output.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
sed -e "s#L2_VALIDATOR_PUBKEY#$L2_VALIDATOR_PUBKEY#" \
    -e "s#L2_PUBLISHER_PUBKEY#$L2_PUBLISHER_PUBKEY#" \
    -e "s#scan_start_height = 0#scan_start_height = $height#" \
    -e "s#https://DEPLOY_HOST#https://$DEPLOY_HOST#" \
    "$template" > "$tmp"
# The template pins the origin as `scan_start_height = 0`; without that line
# the substitution above would silently leave the node without one.
grep -Eq "^scan_start_height = ${height}([[:space:]]|#|\$)" "$tmp" || { echo "the template has no scan_start_height = 0 line to set" >&2; exit 1; }
mv -f "$tmp" "$output"
