#!/usr/bin/env python3
"""Write the staging app's network.json:
`network-json.py <host> <faucet-host> <config> <file>`.

Rewrites <file> (web/client/network.json) to name the node services under
https://<host> and the faucet URLs `url` and `app` of <config>'s [faucet],
with <faucet-host> in place of FAUCET_HOST, and, where <config> enables
[names], the names service at `<faucet url>/names`. The sequencing
mode, validator key and bridge key also come from <config>
(deploy/staging/glass_coins.toml), so the app pins the node it deploys with.
"""
import json
import re
import sys

try:
    import tomllib
except ModuleNotFoundError:  # Python before 3.11
    try:
        import tomli as tomllib  # the same parser, packaged on its own
    except ModuleNotFoundError:
        tomllib = None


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


def enabled(config, section):
    """Whether `[section]` sets `enable = true`, read by a TOML parser, as
    the faucet reads the same file. Without one (Python before 3.11 and no
    `tomli`) the build stops rather than guess, and so does anything but
    true or false."""
    if tomllib is None:
        raise SystemExit(
            f"reading [{section}] needs a TOML parser: Python 3.11 or later, or the tomli package"
        )
    try:
        table = tomllib.loads(config).get(section, {})
    except tomllib.TOMLDecodeError as error:
        raise SystemExit(f"the config is not TOML: {error}")
    value = table.get("enable", False) if isinstance(table, dict) else None
    if not isinstance(value, bool):
        raise SystemExit(f"enable in [{section}] is not true or false")
    return value


def main(host, faucet_host, config_path, network_path):
    for name in (host, faucet_host):
        if not re.fullmatch(r"[A-Za-z0-9.-]+", name):
            raise SystemExit("each host must be a bare host name")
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
        ("bridge", "bridge"),
    ]:
        network[key] = f"{origin}/{path}"
    # Faucet UI and OAuth have their own origin; keep this tied to the
    # deployed faucet configuration rather than the wallet's origin.
    network["faucet"] = setting(config, "faucet", "url").replace("FAUCET_HOST", faucet_host)
    network["faucet_page"] = setting(config, "faucet", "app").replace("FAUCET_HOST", faucet_host)
    network["faucet_wallet_origin"] = origin
    # Tips to X handles: the names service the faucet serves under /names.
    if enabled(config, "names"):
        network["names"] = network["faucet"].rstrip("/") + "/names"
    else:
        network.pop("names", None)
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
    if len(sys.argv) != 5:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
