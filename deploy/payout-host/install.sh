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
mode=$(python3 "$here/core_rpc.py" mode "$config")
if [[ -e /etc/scsv-payout/bridge.toml || -e /etc/scsv-payout/lightning.toml ]]; then
    installed=$(python3 "$here/core_rpc.py" mode /etc/scsv-payout)
    [[ $installed == "$mode" ]] || { echo "Use separate rehearsal and launch installations." >&2; exit 1; }
fi
case $mode in
    shared)
        id scsv-core >/dev/null
        command -v bitcoin-cli >/dev/null
        state=$(systemctl show -p ActiveState --value scsv-core-ready.service)
        [[ $state == inactive || $state == failed ]]
        ;;
    local)
        [[ ! -e /etc/systemd/system/scsv-core-tunnel.service ]]
        ;;
    *) exit 1 ;;
esac
for role in bridge lightning; do
    state=$(systemctl show -p ActiveState --value "scsv-$role.service")
    [[ $state == inactive || $state == failed ]]
    id "scsv-$role" >/dev/null
    [[ $("$bin" faucet --config "$config/$role.toml" network) == "$network" ]]
    grep -qxF "network_id = \"$network\"" "$config/$role.toml"
done
if [[ $mode == shared ]]; then
    install -d -m 0755 /usr/local/lib/scsv-payout
    install -m 0644 "$here/core_rpc.py" "$here/../node_config.py" /usr/local/lib/scsv-payout/
    install -m 0644 "$here"/scsv-core-{ready,tunnel}.service /etc/systemd/system/
fi
install -d -m 0755 /etc/scsv-payout
install -o root -g root -m 0755 "$bin" /usr/local/bin/scsv-payout
unit=$(mktemp)
trap 'rm -f "$unit"' EXIT
for role in bridge lightning; do
    cat "$here/scsv-$role.service" > "$unit"
    if [[ $mode == shared ]]; then
        cat "$here/shared.conf" >> "$unit"
    elif [[ $role == bridge ]]; then
        cat "$here/local-bridge.conf" >> "$unit"
    fi
    install -o root -g "scsv-$role" -m 0640 "$config/$role.toml" /etc/scsv-payout/
    install -o root -g root -m 0644 "$unit" "/etc/systemd/system/scsv-$role.service"
done
