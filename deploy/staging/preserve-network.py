#!/usr/bin/env python3
"""Prepare a staging upgrade from the installed config and the new release template."""
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import node_config


RESET = "For an intentional new network, dispatch Deploy staging with reset_staging_network=true."
# A missing permit makes the node's own checkpoint check mandatory.
PERMIT = "/run/shielded-csv-faucet-test-node/first-start"


def prepare(installed_path, candidate_path):
    installed = node_config.read_file(installed_path)
    candidate = node_config.read_file(candidate_path)
    old = node_config.read(installed)
    new = node_config.read(candidate)

    def value(settings, key):
        return settings.get(key, (None, None))[1]

    def keep(key):
        line, staged = new[key]
        current = value(old, key)
        lines[line - 1] = "" if current is None else lines[line - 1].replace(staged, current, 1)

    for section, key in sorted(old.keys() | new.keys()):
        if key == "data_dir" or (section, key) == ("", "da"):
            if value(old, (section, key)) != value(new, (section, key)):
                raise SystemExit(f"The upgrade changes staging's [{section}] {key}. {RESET}")
    # Block 1 paid the running network's genesis deposit: an upgrade keeps
    # it, and the template's amount waits for the next reset.
    amount = ("genesis_deposit", "amount")
    if value(old, amount) is None or value(new, amount) is None:
        raise SystemExit(f"The installed config and the template must both set [genesis_deposit] amount. {RESET}")
    if value(old, amount) != value(new, amount):
        print(f"::notice::Staging keeps its genesis deposit of {value(old, amount)}; "
              f"the template's {value(new, amount)} takes effect on the next reset.")

    recipient = node_config.setting(installed, "genesis_deposit", "recipient") or ""
    if not re.fullmatch(r"[0-9a-f]{64}", recipient):
        raise SystemExit("The installed staging config has no genesis recipient.")
    if node_config.setting(candidate, "genesis_deposit", "recipient") != "FAUCET_ADDRESS":
        raise SystemExit("The staging template must leave the genesis recipient for the installer.")
    if node_config.setting(candidate, "", "ledger_start_permit") is not None:
        raise SystemExit("The staging upgrade supplies the ledger_start_permit setting.")

    lines = candidate.split("\n")
    for key in [("", "marker"), ("", "nonce"), ("", "scan_start_height"),
                ("genesis_deposit", "recipient"), amount]:
        keep(key)
    lines.insert(0, f'ledger_start_permit = "{PERMIT}"')
    Path(candidate_path).write_text("\n".join(lines), encoding="utf-8")


if __name__ == "__main__":
    prepare(*sys.argv[1:])
