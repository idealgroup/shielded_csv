#!/bin/sh
# Root-owned forced command for the deployment account. Never evaluate input.
set -eu
[ "${SSH_ORIGINAL_COMMAND:-}" = install ] || exit 1
exec /usr/bin/sudo -n /usr/local/sbin/scsv-mainnet-release
