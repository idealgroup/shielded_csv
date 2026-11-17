#!/usr/bin/env python3
"""Write the staging app's network.json: `network-json.py <host> <config> <file>`.

Rewrites <file> (web/client/network.json) to name the services under
https://<host>, with the sequencing mode, the validator key and the bridge
key read from <config> (deploy/staging/glass_coins.toml), so the app pins
exactly what the node it is deployed with runs.
"""
import json
import re
import sys


def setting(config, section, key):
    """The quoted value of `key` in `[section]` ("" for the top of the file)."""
    current = ""
    for line in config.splitlines():
        header = re.fullmatch(r"\[([^\]]+)\]", line.strip())
        if header:
            current = header.group(1)
            continue
        found = re.fullmatch(rf'{re.escape(key)}\s*=\s*"([^"]*)"', line.strip())
        if found and current == section:
            return found.group(1)
    raise SystemExit(f"{key} is not set in [{section}]" if section else f"{key} is not set")


def main(host, config_path, network_path):
    if not re.fullmatch(r"[A-Za-z0-9.-]+", host):
        raise SystemExit("the host must be a bare host name")
    with open(config_path, encoding="utf-8") as file:
        config = file.read()
    with open(network_path, encoding="utf-8") as file:
        network = json.load(file)
    origin = f"https://{host}"
    for key, path in [
        ("publisher", "publisher"),
        ("vrpc", "vrpc"),
        ("archive", "archive"),
        ("courier", "courier"),
        ("validator_url", "validator"),
        ("explorer_api", "explorer-api"),
        ("metrics", "metrics"),
        ("captcha", "create"),
        ("faucet", "faucet"),
        ("bridge", "bridge"),
    ]:
        network[key] = f"{origin}/{path}"
    network["chain"] = "test"
    network["sequencing"] = setting(config, "", "sequencing")
    network["validator"] = setting(config, "validator", "pubkey")
    network["publisher_key"] = setting(config, "publisher", "pubkey")
    network["bridge_key"] = setting(config, "bridge", "pubkey")
    for key in ("validator", "publisher_key", "bridge_key"):
        if not re.fullmatch(r"[0-9a-f]{64}", network[key]):
            raise SystemExit(f"{key} is not a public key")
    with open(network_path, "w", encoding="utf-8") as file:
        json.dump(network, file, indent=2)
        file.write("\n")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
