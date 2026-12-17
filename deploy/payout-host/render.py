"""Derive two private configurations from the reviewed public release."""
import argparse
from datetime import date
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import node_config
from core_rpc import CREDENTIAL, PORT, PUBLIC, profile

ROOT = "/var/lib/scsv"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def render(source, plan):
    def setting(section, name):
        return node_config.setting(source, section, name)

    def integer(section, name):
        result = node_config.integer(source, section, name)
        require(result is not None and result > 0, f"missing positive {name}")
        return result

    require(setting("", "da") == "bitcoin" and setting("", "da_publish") == "witness"
            and setting("", "sequencing") == "validator", "wrong carrier or sequencing")
    courier = setting("wallet", "courier") or ""
    origin = courier.removesuffix("/courier")
    require(courier == origin + "/courier" and setting("wallet", "withdraw") == origin + "/bridge",
            "wallet origin mismatch")
    smoke = plan["mode"] == "rehearsal"
    require(plan["mode"] in {"rehearsal", "launch"}, "unknown mode")
    day = date.fromisoformat(plan["opens"]).isoformat()
    close = plan.get("closes")
    require(plan["opens_at"] == day + "T08:00:00Z", "opening mismatch")
    if close is not None:
        require(date.fromisoformat(close).isoformat() == close and close >= day, "closing date")
    if smoke:
        require(re.fullmatch(r"https://[a-z0-9-]+\.test", origin) and close == day,
                "use a private .test origin and one UTC day")
        require(re.fullmatch(r"(0014[0-9a-f]{40}|(0020|5120)[0-9a-f]{64})", plan["script"]),
                "expected a native witness recipient")
        require(re.fullmatch("[0-9a-f]{64}", plan["payment_hash"]), "invalid payment hash")
        launch = node_config.read_file(Path(__file__).resolve().parents[1] / "glass_coins_mainnet.toml")
        require(setting("", "nonce") != node_config.setting(launch, "", "nonce"),
                "never rehearse with the launch nonce")
    else:
        require(origin == PUBLIC and day == "2026-12-25" and "payment_hash" not in plan
                and "script" not in plan, "invalid public launch policy")
    validator = setting("validator", "pubkey")
    for pin in (plan["network_id"], plan["genesis_recipient"], validator, setting("", "nonce")):
        require(re.fullmatch("[0-9a-f]{64}", pin) and int(pin, 16), "invalid release pin")
    require(setting("genesis_deposit", "recipient") in ("FAUCET_ADDRESS", plan["genesis_recipient"]),
            "genesis recipient mismatch")
    common = ""
    for key in ("da", "da_publish", "sequencing", "nonce", "marker"):
        common += f'{key} = {json.dumps(setting("", key))}\n'
    for key in ("scan_start_height", "uniqueness_window", "max_anchor_age"):
        common += f'{key} = {integer("", key)}\n'
    common += f"""
[genesis_deposit]
amount = {integer("genesis_deposit", "amount")}
recipient = "{plan["genesis_recipient"]}"
[validator]
enable = false
pubkey = "{validator}"
[publisher]
enable = false
[wallet]
publisher = "{origin}/publisher"
vrpc = "{origin}/vrpc"
archive = "{origin}/archive"
validator = "{origin}/validator"
courier = "{courier}"
withdraw = "{origin}/bridge"
[bridge]
opens = "{day}"
"""
    if close:
        common += f'closes = "{close}"\n'

    def provider(name, target, cap):
        budget = plan[name + "_budget_sats"]
        require(type(budget) is int and 0 < budget <= (cap if smoke else 2_100_000_000_000_000),
                "unapproved budget")
        section = "bridge" if name == "bitcoin" else name
        text = f"""
[{section}.provider]
network_id = "{plan["network_id"]}"
opens_at = "{plan["opens_at"]}"
budget_sats = {budget}
"""
        if smoke:
            text += f'rehearsal_target = "{plan[target]}"\n'
        return text

    instance, host = profile(smoke, plan["network_id"])
    bridge = common + f"""enable = true
addr = "{host}:9560"
lightning = "{origin}/lightning"
data_dir = "{ROOT}-bridge-{instance}/claims"
min_value = 800
max_value = 20000
depth = 1
[bridge.gate]
issuer = "{origin}/bridge"
epoch = "mainnet-1"
tokens = 8
require = ["@ShieldedCSV"]
oembed = "https://publish.x.com/oembed"
[bitcoind]
url = "http://127.0.0.1:{PORT}"
cookie = "{CREDENTIAL}"
[vrpc]
enable = true
addr = "{host}:9491"
retention = {integer("vrpc", "retention")}
data_dir = "{ROOT}-bridge-{instance}/ledger"
""" + provider("bitcoin", "script", 2000)
    lightning = common + f"""enable = false
[lightning]
network = "bitcoin"
addr = "{host}:9575"
data_dir = "{ROOT}-lightning-{instance}/payouts"
min_sats = 100
max_sats = 20000
retry_secs = 600
daily_sats = 500000
[lightning.lnd]
endpoint = "https://127.0.0.1:8080"
macaroon_file = "/etc/scsv-payout/{instance}/lightning.macaroon"
tls_cert = "/etc/scsv-payout/{instance}/lnd.cert"
fee_limit_sats = 10
""" + provider("lightning", "payment_hash", 110)
    return {"bridge.toml": bridge, "lightning.toml": lightning}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("plan", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    try:
        files = render(node_config.read_file(args.config), json.loads(args.plan.read_text()))
    except (KeyError, TypeError, ValueError) as err:
        raise SystemExit(f"Invalid provider input ({type(err).__name__})") from None
    args.out.mkdir(mode=0o700)
    for name, body in files.items():
        (args.out / name).write_text(body)
