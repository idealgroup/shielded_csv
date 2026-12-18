#!/usr/bin/env python3
"""Write the staging or mainnet wallet network.json:
`network-json.py [--mainnet] <host> <faucet-host> <config> <file> [<build>]`.

With --mainnet, use the public Bitcoin network, its explorer and its
independent withdrawal service. Default to the staging configuration below.

Rewrites <file> (web/client/network.json) to name the node services, and
the app server's metrics, captcha and Report an issue routes, under
https://<host>; `network` "staging" and `build`, the short commit <build>
(hex, at most 40 digits; left out when absent or empty), which reports
attach as context; the faucet URLs `url` and `app` of <config>'s [faucet],
with <faucet-host> in place of FAUCET_HOST; and, where <config> enables
[names] (`enable = true`), the names service at `<faucet url>/names`.
`withdraw` is the bridge's address: its status names the bridge's key and
the Lightning payout service ([bridge] lightning in <config>), so neither is
written here. Every network setting also comes from <config>
(deploy/staging/shielded_csv.toml), so the app pins the node it deploys
with: the DA marker, the nonce, consensus windows, sequencing mode and validator key
(and under L1 sequencing the publisher key; under validator sequencing the
validator is the publisher), as node_config.app_settings reads them for the
main deploy too. They are the network identity the wallet checks
every signed root under: built with another value of any of them, it takes
none of the node's roots. The whole config must be in the subset
node_config.py reads (a trailing comment is allowed); a setting in another
form stops the build rather than being defaulted.
"""
import json
from pathlib import Path
import re
import sys

# The reader the main deploy uses too, in deploy/.
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import node_config  # noqa: E402


def setting(config, section, key):
    """The quoted value of `key` in `[section]`, which the app needs. A key
    that is unset or cannot be read (node_config.py) stops the build."""
    value = node_config.setting(config, section, key)
    if value is None:
        raise SystemExit(f"{key} is not set in [{section}]")
    return value


def enabled(config, section):
    """Whether `[section]` sets `enable = true`, read as node_config.py reads
    every setting the app takes: unset is false, and anything but a bare
    `true` or `false` stops the build rather than guess."""
    return node_config.boolean(config, section, "enable") is True


def main(host, faucet_host, config_path, network_path, build=None, *, mainnet=False):
    for name in (host, faucet_host):
        if not re.fullmatch(r"[A-Za-z0-9.-]+", name):
            raise SystemExit("each host must be a bare host name")
    build = build or None
    if build is not None and not re.fullmatch(r"[0-9a-f]{1,40}", build):
        raise SystemExit("the build must be a commit's hex digits")
    config = node_config.read_file(config_path)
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
        ("report", "report"),
        ("withdraw", "bridge"),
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
    if mainnet:
        if (setting(config, "", "da") != "bitcoin" or enabled(config, "bridge")
                or setting(config, "wallet", "withdraw") != network["withdraw"]
                or setting(config, "wallet", "names") != network.get("names")
                or any(setting(config, s, k) != network["courier"] for s, k in
                       [("courier", "url"), ("wallet", "courier"), ("faucet", "courier")])):
            raise SystemExit("mainnet wallet service URLs disagree with the launch config")
        network["explorer"] = setting(config, "wallet", "explorer")
    network["chain"] = "main" if mainnet else "test"
    network["network"] = "main" if mainnet else "staging"
    if build is not None:
        network["build"] = build
    else:
        network.pop("build", None)
    node_config.apply(network, node_config.app_settings(config))
    with open(network_path, "w", encoding="utf-8") as file:
        json.dump(network, file, indent=2)
        file.write("\n")


if __name__ == "__main__":
    mainnet = sys.argv[1:2] == ["--mainnet"]
    args = sys.argv[2:] if mainnet else sys.argv[1:]
    if len(args) not in (4, 5):
        raise SystemExit(__doc__)
    main(*args, mainnet=mainnet)
