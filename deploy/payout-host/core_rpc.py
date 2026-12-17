"""Loopback-only Core access for a capped rehearsal on the payout host."""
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

PORT = 18334
CREDENTIAL = "/etc/scsv-payout/bridge.rpc"


def backend(shared):
    if shared:
        return f"http://127.0.0.1:{PORT}", CREDENTIAL
    return "http://127.0.0.1:8332", "/var/lib/bitcoind/.cookie"


def check_pair(bridge, lightning):
    """Select unit dependencies from both reviewed policies, never an install flag."""
    def target(config, section):
        return node_config.setting(config, section + ".provider", "rehearsal_target")

    shared = target(bridge, "bridge") is not None
    if shared != (target(lightning, "lightning") is not None):
        raise ValueError("mixed provider modes")
    if shared:
        # Adding target fields to a public launch candidate must not opt it in.
        origin = node_config.setting(bridge, "wallet", "courier") or ""
        if (not re.fullmatch(r"https://[a-z0-9-]+\.test/courier", origin)
                or node_config.setting(lightning, "wallet", "courier") != origin):
            raise ValueError("expected an isolated rehearsal origin")
    for name, expected in zip(("url", "cookie"), backend(shared)):
        if node_config.setting(bridge, "bitcoind", name) != expected:
            raise ValueError("unexpected Core backend")
    return shared


def rpc(*args):
    # No implicit local node, home directory config, or password on argv.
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
        if sys.argv[1] == "mode":
            folder = Path(sys.argv[2])
            shared = check_pair(*(node_config.read_file(folder / (role + ".toml"))
                                  for role in ("bridge", "lightning")))
            print("shared" if shared else "local")
        elif sys.argv[1:] == ["monitor"]:
            config = node_config.read_file(Path("/etc/scsv-payout/bridge.toml"))
            monitor(node_config.integer(config, "", "scan_start_height"))
        else:
            raise ValueError("invalid arguments")
    except (KeyError, IndexError, OSError, ValueError, TypeError, subprocess.SubprocessError):
        raise SystemExit("Core preflight failed. Keep payouts stopped and reconcile.") from None
