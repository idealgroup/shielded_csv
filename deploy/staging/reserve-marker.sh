#!/usr/bin/env bash
# Called only by the staging deploy, before it installs anything: put the DA
# marker of the config it is about to install on the host's record of
# staging's markers, or stop the deploy if that marker is there already.
#
# Every staging deploy is a new network under a marker of its own
# (deploy/staging/fresh-network.py). The marker is two bytes, few enough for
# two deploys to share one, and the scan start height is no part of the
# network identity: a wallet of an earlier network with this marker would
# open on this one, on a ledger its coins are not in, and never be told the
# network was reset. So every marker a staging network has had is kept here,
# one to a line, in network-markers, which the deploy chooses against; one
# in it, or one staging had before the record was kept, stops the deploy.
#
# The marker is recorded, and the record synced, before the config that
# carries it is on the host at all. The node unit is enabled, so from the
# moment that config is installed a reboot can start the network it names,
# and a marker recorded only afterwards could be given out again. A deploy
# that fails later has spent its marker, which costs nothing.
#
# The record has a directory of its own, root's, made here: the services'
# state directory does not exist before systemd first starts the node, and
# no service may write the record.
set -euo pipefail
config=$1
dir=${2:-/var/lib/shielded-csv-faucet-test-deploy}
markers=$dir/network-markers
# The marker is set before the first table.
marker=$(sed -n '/^\[/q;s/^marker = "\(.*\)"$/\1/p' "$config")
if ! [[ "$marker" =~ ^[0-9a-f]{4}$ ]]; then
  echo "the config does not set a marker of two bytes, in lower case" >&2
  exit 1
fi
case "$marker" in d3a7|d3b6) taken=1 ;; *) taken= ;; esac
if [ -e "$markers" ] && grep -qxF "$marker" "$markers"; then taken=1; fi
if [ -n "$taken" ]; then
  echo "marker $marker was a staging network's already: deploy again for another" >&2
  exit 1
fi
install -d -m 700 "$dir"
echo "$marker" >> "$markers"
# The line, the record's entry in its directory, and that directory's own
# entry in the one above, which the first deploy to a host creates: a crash
# that lost any of the three would lose the reservation and keep the config.
sync "$markers" "$dir" "$(dirname "$dir")"
