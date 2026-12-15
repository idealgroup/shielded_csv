#!/usr/bin/env bash
# install-mainnet-node.sh <stage>: install the Bitcoin mainnet network node
# from a staging directory .github/workflows/deploy-mainnet.yml filled: the
# binary (glass), the rendered glass_coins_mainnet.toml, the unit, the
# secrets file node-mainnet.env and node_config.py.
#
# It never replaces a network: an installed config whose identity (scan
# origin, marker, windows, sequencing, keys, nonce) differs from the new
# one is refused, and nothing is reset. A network that has started must be
# changed by an operator, if at all.
set -euo pipefail
stage=$1
config_dir=/etc/glasscoins
config=glass_coins_mainnet.toml
unit=glasscoins-node-mainnet

getent group bitcoin >/dev/null || { echo "no bitcoin group: set up bitcoind first (deploy/mainnet-bitcoin.conf)" >&2; exit 1; }
if ! id glasscoins >/dev/null 2>&1; then
  useradd --system --home-dir /var/lib/glasscoins --shell /usr/sbin/nologin glasscoins
fi

# Refuse to install while a port of this node is held by anything else.
for port in 9480 9490 9500 9520 9530; do
  pid=$(ss -Hltnp "sport = :$port" | grep -oE "pid=[0-9]+" | head -n 1 | cut -d= -f2)
  [ -z "$pid" ] && continue
  [ "$(ps -o unit= -p "$pid")" = "$unit.service" ] && continue
  echo "port $port is held by pid $pid; choose other ports in deploy/$config" >&2
  exit 1
done

nonce() { grep -E '^nonce = "[0-9a-f]{64}"' "$1" || true; }
if [ -f "$config_dir/$config" ]; then
  # The identity the wallet derives (marker, nonce, consensus windows,
  # sequencing, validator and publisher keys) and the scan origin, as the
  # node reads them.
  python3 - "$stage" "$config_dir/$config" "$stage/$config" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
import node_config


def identity(path):
    config = node_config.read_file(path)
    return node_config.app_settings(config), node_config.integer(config, "", "scan_start_height")


if identity(sys.argv[2]) != identity(sys.argv[3]):
    raise SystemExit("refusing to change the identity of the installed network")
PY
  if [ "$(nonce "$config_dir/$config")" != "$(nonce "$stage/$config")" ]; then
    echo "refusing to change the nonce of the installed network" >&2
    exit 1
  fi
fi
[ -n "$(nonce "$stage/$config")" ] || { echo "the new config has no nonce" >&2; exit 1; }

install -m 755 "$stage/glass" /usr/local/bin/glass-mainnet
install -d -o glasscoins -g glasscoins -m 750 /var/lib/glasscoins
install -d -o glasscoins -g glasscoins -m 750 /var/lib/glasscoins/node-mainnet
install -d -m 755 "$config_dir"
install -m 640 -o root -g glasscoins "$stage/node-mainnet.env" "$config_dir/node-mainnet.env"
install -m 644 "$stage/$config" "$config_dir/$config"
install -m 644 "$stage/$unit.service" "/etc/systemd/system/$unit.service"
rm -f "$stage/node-mainnet.env"
systemctl daemon-reload
systemctl reset-failed "$unit" 2>/dev/null || true
systemctl enable "$unit"
systemctl restart "$unit"
sleep 10
systemctl is-active "$unit"
# The DA funding address: fund it only after this line first appears (see
# docs/architecture.md); the watch-only wallet does not rescan earlier blocks.
journalctl -u "$unit" --no-pager -n 500 | grep -m 1 "publisher address" || echo "the node has not printed its publisher address yet: journalctl -u $unit"
