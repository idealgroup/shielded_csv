#!/usr/bin/env bash
# Manual only. Install no secrets and never reload, enable or start services.
set -euo pipefail
[[ $# == 3 && $EUID == 0 ]] || exit 2
bin=$1
config=$2
network=$3
[[ $network =~ ^[0-9a-f]{64}$ && -x $bin ]]
here=$(cd "$(dirname "$0")" && pwd)
instance=$(python3 "$here/core_rpc.py" instance "$config")
[[ $instance == launch || $instance == "smoke-${network:0:10}" ]]
etc=/etc/scsv-payout/$instance
lib=/usr/local/lib/scsv-payout/$instance
command -v bitcoin-cli >/dev/null
for role in core-ready bridge lightning; do
    state=$(systemctl show -p ActiveState --value "scsv-$role@$instance.service")
    [[ $state == inactive || $state == failed ]]
done
for role in bridge lightning; do
    id "scsv-$role-$instance" >/dev/null
    [[ $("$bin" faucet --config "$config/$role.toml" network) == "$network" ]]
    pin="network_id = \"$network\""
    grep -qxF "$pin" "$config/$role.toml"
    if [[ -e $etc/$role.toml ]]; then
        grep -qxF "$pin" "$etc/$role.toml" || { echo "Refusing to replace a different network." >&2; exit 1; }
    fi
done
install -d -m 0755 "$etc" "$lib"
install -m 0755 "$bin" "$lib/scsv-payout"
install -m 0644 "$here/core_rpc.py" "$here/../node_config.py" "$lib/"
install -m 0644 "$here"/scsv-{core-ready,bridge,lightning}@.service /etc/systemd/system/
for role in bridge lightning; do
    install -o root -g "scsv-$role-$instance" -m 0640 "$config/$role.toml" "$etc/"
done
printf 'Installed payout instance %s. Services remain stopped.\n' "$instance"
