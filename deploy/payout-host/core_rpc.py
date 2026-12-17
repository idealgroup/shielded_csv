"""Use the mainnet host’s local Core for both rehearsal and launch."""
from decimal import Decimal
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import node_config

PORT = 8332
CREDENTIAL = "/var/lib/bitcoind/.cookie"
PUBLIC = "https://wallet.shieldedcsv.com"


def profile(smoke, network):
    if not re.fullmatch("[0-9a-f]{64}", network):
        raise ValueError("invalid network")
    # Short unit/user suffix only. The installer checks the full ID on upgrades.
    return ("smoke-" + network[:10], "127.0.0.4") if smoke else ("launch", "127.0.0.3")


def check_pair(bridge, lightning):
    """Validate both identities, listeners, storage and credentials before copying."""
    def expect(config, section, key, value):
        if node_config.setting(config, section, key) != value:
            raise ValueError("unexpected provider configuration")

    network = node_config.setting(bridge, "bridge.provider", "network_id")
    expect(lightning, "lightning.provider", "network_id", network)
    smoke = node_config.setting(bridge, "bridge.provider", "rehearsal_target") is not None
    if smoke != (node_config.setting(lightning, "lightning.provider", "rehearsal_target") is not None):
        raise ValueError("mixed provider modes")
    instance, host = profile(smoke, network)
    courier = node_config.setting(bridge, "wallet", "courier") or ""
    if smoke:
        if not re.fullmatch(r"https://[a-z0-9-]+\.test/courier", courier):
            raise ValueError("expected an isolated rehearsal origin")
    elif courier != PUBLIC + "/courier":
        raise ValueError("expected launch origin")
    expect(lightning, "wallet", "courier", courier)
    expect(bridge, "bitcoind", "url", f"http://127.0.0.1:{PORT}")
    expect(bridge, "bitcoind", "cookie", CREDENTIAL)
    expect(bridge, "bridge", "addr", f"{host}:9560")
    expect(bridge, "vrpc", "addr", f"{host}:9491")
    expect(lightning, "lightning", "addr", f"{host}:9575")
    expect(bridge, "bridge", "data_dir", f"/var/lib/scsv-bridge-{instance}/claims")
    expect(bridge, "vrpc", "data_dir", f"/var/lib/scsv-bridge-{instance}/ledger")
    expect(lightning, "lightning", "data_dir", f"/var/lib/scsv-lightning-{instance}/payouts")
    expect(lightning, "lightning.lnd", "endpoint", "https://127.0.0.1:8080")
    expect(lightning, "lightning.lnd", "macaroon_file", f"/etc/scsv-payout/{instance}/lightning.macaroon")
    expect(lightning, "lightning.lnd", "tls_cert", f"/etc/scsv-payout/{instance}/lnd.cert")
    return instance


def rpc(*args):
    # Pin the local socket and cookie. Ignore the operator’s personal CLI config.
    result = subprocess.run([
        "bitcoin-cli", "-conf=/dev/null", "-datadir=/etc/scsv-payout",
        "-rpcconnect=127.0.0.1", f"-rpcport={PORT}", f"-rpccookiefile={CREDENTIAL}",
        "-rpcclienttimeout=5", *map(str, args)
    ], capture_output=True, check=True, timeout=8).stdout.decode().strip()
    return result if args[0] == "getblockhash" else json.loads(result, parse_float=Decimal)


def check_chain(info, height, now):
    if (info["chain"] != "main" or info["initialblockdownload"] is not False
            or not 0 < height <= info["blocks"] == info["headers"]
            or not -7200 <= now - info["time"] <= 7200
            or (info["pruned"] and info["pruneheight"] > height)):
        raise ValueError("Core unavailable, stale or missing scan history")


def monitor(height):
    # Notify systemd only after authenticated RPC succeeds. Any later failure
    # stops both bound providers. An operator must reconcile before a restart.
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.connect(os.environ["NOTIFY_SOCKET"].replace("@", "\0", 1))
        while True:
            check_chain(rpc("getblockchaininfo"), height, time.time())
            notify.sendall(b"READY=1\nWATCHDOG=1")
            time.sleep(5)


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "instance":
            folder = Path(sys.argv[2])
            instance = check_pair(*(node_config.read_file(folder / (role + ".toml"))
                                  for role in ("bridge", "lightning")))
            print(instance)
        elif len(sys.argv) == 3 and sys.argv[1] == "monitor":
            config = node_config.read_file(Path(sys.argv[2]))
            monitor(node_config.integer(config, "", "scan_start_height"))
        else:
            raise ValueError("invalid arguments")
    except (KeyError, IndexError, OSError, ValueError, TypeError, subprocess.SubprocessError):
        raise SystemExit("Core preflight failed. Keep payouts stopped and reconcile.") from None
