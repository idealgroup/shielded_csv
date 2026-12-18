"""Check the installed network before stopping a service. Never print config values."""
import json
from pathlib import Path
import re
import sys

import node_config

CAMPAIGN = ("campaign_start", "campaign_start_hour_utc", "campaign_days", "campaign_repeat")


def check(stage, etc, first, strict):
    name = "glass_coins_mainnet.toml"
    text = node_config.read_file(stage / name)
    settings = node_config.read(text)
    network = (stage / "network-id").read_text().strip()
    policy = json.loads((etc / "payouts-mainnet.json").read_text())
    if not re.fullmatch("[0-9a-f]{64}", network) or network != policy.get("network_id"):
        raise SystemExit("the operator payout policy does not pin the candidate network")
    amount = node_config.integer(text, "genesis_deposit", "amount")
    if (not amount or node_config.setting(text, "genesis_deposit", "recipient") != "FAUCET_ADDRESS"
            or node_config.setting(text, "", "ledger_start_permit") !=
            "/var/lib/glasscoins/node-mainnet/first-start"
            or node_config.setting(text, "", "da") != "bitcoin"
            or node_config.setting(text, "", "da_publish") != "witness"
            or node_config.boolean(text, "bridge", "enable") is not False
            or ("", "secret") in settings or ("bridge", "payout_secret") in settings
            or not re.fullmatch("[a-f0-9]{64}", node_config.setting(text, "", "nonce") or "")):
        raise SystemExit("the release is missing the mainnet launch safeguards")
    record = etc / "network-mainnet"
    if first:
        if any((etc / item).exists() for item in (name, record.name)):
            raise SystemExit("first start requires a new mainnet installation")
        return amount
    old = node_config.read_file(etc / name)
    recipient = node_config.setting(old, "genesis_deposit", "recipient") or ""
    installed_amount = node_config.integer(old, "genesis_deposit", "amount")
    if (not installed_amount or not re.fullmatch("[a-f0-9]{64}", recipient)
            or record.read_text().splitlines() != [network, str(installed_amount), recipient]):
        raise SystemExit("the installed network or genesis deposit does not match the record")
    # A later provider launch joins a running network. The network ID alone
    # cannot prove that its follower starts with the original allocation.
    if (strict or "genesis_recipient" in policy) and policy.get("genesis_recipient") != recipient:
        raise SystemExit("the payout policy must pin the installed genesis recipient")
    # The network ID alone does not commit to scan origin, allocation, paths,
    # or public URLs. No redeploy may change them, even with the same binary.
    # Nor the faucet's campaign schedule: the faucet keys its token secret and
    # records to the window the schedule gives, and deletes them at start when
    # they are not for today's window (crates/cli/src/faucet.rs), so a changed
    # start, length or repeat would void issued tokens and enrol every account
    # again. Its issuer, which spent tokens are recorded under, is pinned with
    # the URLs.
    installed = node_config.read(old)
    for section, key in settings.keys() | installed.keys():
        schedule = section == "faucet" and key in CAMPAIGN
        if (section == "" or key in ("pubkey", "service_key", "service_key_file", "data_dir", "url", "issuer",
                                     "courier", "app")
                or (section, key) == ("genesis_deposit", "amount") or schedule):
            if settings.get((section, key), (0, None))[1] != installed.get((section, key), (0, None))[1]:
                if schedule:
                    raise SystemExit(f"refusing to change installed [faucet] {key}: the campaign "
                                     "schedule is fixed once installed, since the faucet would "
                                     "delete its campaign records as another window's")
                raise SystemExit(f"refusing to change installed [{section}] {key}")
    return amount


if __name__ == "__main__":
    print(check(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3] == "true", sys.argv[4] == "true"))
