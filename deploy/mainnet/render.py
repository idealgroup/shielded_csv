"""Build the node, Caddy site and browser settings from one public configuration."""
from pathlib import Path
import os
import re
import subprocess
import sys

DEPLOY = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(DEPLOY))
import node_config  # noqa: E402

LABEL = r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?"
HOST = rf"(?:{LABEL}\.)+[a-z]{{2,63}}"


def required(name, pattern):
    value = os.environ.get("MAINNET_" + name, "")
    if not re.fullmatch(pattern, value):
        raise SystemExit(f"invalid or missing MAINNET_{name}")
    return value


def render(out, network, build):
    host = required("WALLET_HOST", HOST)
    faucet = required("FAUCET_HOST", HOST)
    validator = required("VALIDATOR_SERVICE_KEY", r"[a-fA-F0-9]{98}").lower()
    height = required("SCAN_START_HEIGHT", r"[1-9][0-9]{0,9}")
    clients = {name: required(name, r"[A-Za-z0-9._~-]{1,256}") for name in
               ("GITHUB_CLIENT_ID", "X_CLIENT_ID")}
    # A copy of a staging credential or a staging origin is a configuration error.
    staging = node_config.read_file(DEPLOY / "staging/shielded_csv.toml")
    if (host == faucet or {host, faucet} & {"dev-wallet.shieldedcsv.com", "dev-faucet.shieldedcsv.com"}
            or any(len(name) > 253 for name in (host, faucet))):
        raise SystemExit("use two separate mainnet domains")
    if (validator == node_config.setting(staging, "validator", "service_key")
            or any(clients[provider.upper() + "_CLIENT_ID"] ==
                   node_config.setting(staging, "faucet." + provider, "client_id")
                   for provider in ("github", "x"))):
        raise SystemExit("mainnet must use its own validator and OAuth apps")

    config = out / "shielded_csv_mainnet.toml"
    subprocess.run(["bash", DEPLOY / "render-l2-node-config.sh", DEPLOY / config.name, config],
                   check=True, env=dict(os.environ, DEPLOY_HOST=host,
                                        L2_SCAN_START_HEIGHT=height,
                                        L2_VALIDATOR_SERVICE_KEY=validator))
    text = node_config.read_file(config).replace("https://FAUCET_HOST", "https://" + faucet)
    text = re.sub(r'"(GITHUB_CLIENT_ID|X_CLIENT_ID)"', lambda m: '"' + clients[m[1]] + '"', text)
    config.write_text(text, encoding="utf-8")
    site = (DEPLOY / "mainnet/site.caddy").read_text(encoding="utf-8")
    (out / "site.caddy").write_text(site.replace("WALLET_HOST", host).replace("FAUCET_HOST", faucet),
                                    encoding="utf-8")
    subprocess.run([sys.executable, DEPLOY / "staging/network-json.py", "--mainnet", host, faucet,
                    config, network, build], check=True)


if __name__ == "__main__":
    render(Path(sys.argv[1]), *sys.argv[2:])
