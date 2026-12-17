#!/usr/bin/env bash
# Called manually on the private payout server. Installs no secrets and
# deliberately does not reload, enable or start any service.
set -euo pipefail
[[ $# == 3 && $EUID == 0 ]] || exit 2
bin=$1
config=$2
network=$3
[[ $network =~ ^[0-9a-f]{64}$ && -x $bin ]]
here=$(cd "$(dirname "$0")" && pwd)
for role in bridge lightning; do
    state=$(systemctl show -p ActiveState --value "scsv-$role.service")
    [[ $state == inactive || $state == failed ]]
    id "scsv-$role" >/dev/null
    [[ $("$bin" faucet --config "$config/$role.toml" network) == "$network" ]]
    grep -qxF "network_id = \"$network\"" "$config/$role.toml"
done
install -d -m 0755 /etc/scsv-payout
install -o root -g root -m 0755 "$bin" /usr/local/bin/scsv-payout
for role in bridge lightning; do
    install -o root -g "scsv-$role" -m 0640 "$config/$role.toml" /etc/scsv-payout/
    install -o root -g root -m 0644 "$here/scsv-$role.service" /etc/systemd/system/
done
