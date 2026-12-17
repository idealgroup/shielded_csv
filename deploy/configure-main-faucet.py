#!/usr/bin/env python3
"""Render main's faucet mode before building and packaging the deployment.

configure-main-faucet.py <wallet-host> <faucet-host> <social-enabled>

Both modes keep automatic welcomes. Social mode additionally configures the
separate faucet origin, where the faucet page also takes claims from visitors
who paste an address; campaign/provider settings are appended by the workflow.
Run against a fresh checkout, like the other deployment template substitutions.
"""
import json
from pathlib import Path
import re
import sys


def configure(root, wallet_host, faucet_host, social_enabled):
    for host in (wallet_host, faucet_host):
        if not re.fullmatch(r"[A-Za-z0-9.-]+", host):
            raise SystemExit("each host must be a bare host name")
    if social_enabled not in ("true", "false"):
        raise SystemExit("social-enabled must be true or false")
    enabled = social_enabled == "true"
    origin = f"https://{faucet_host if enabled else wallet_host}"
    page = f"{origin}/" if enabled else f"{origin}/faucet-page"

    network_path = root / "web/client/network.json"
    config_path = root / "deploy/shielded_csv.toml"
    caddy_path = root / "deploy/Caddyfile"
    network = json.loads(network_path.read_text(encoding="utf-8"))
    config = config_path.read_text(encoding="utf-8")
    caddy = caddy_path.read_text(encoding="utf-8")
    if enabled:
        caddy += "\n" + (root / "deploy/faucet.caddy").read_text(encoding="utf-8").replace(
            "https://FAUCET_HOST", f"https://{faucet_host}")
    network.update(faucet=f"{origin}/faucet", faucet_page=page,
                   faucet_wallet_origin=f"https://{wallet_host}")
    # Only the URLs: the comments that name the placeholders stay readable.
    config = config.replace("https://FAUCET_HOST", origin)
    config = config.replace('"FAUCET_APP_URL"', f'"{page}"')

    network_path.write_text(json.dumps(network, indent=2) + "\n", encoding="utf-8")
    config_path.write_text(config, encoding="utf-8")
    caddy_path.write_text(caddy, encoding="utf-8")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    configure(Path(__file__).resolve().parents[1], *sys.argv[1:])
