"""Build the node, Caddy site and browser settings from one public configuration."""
from pathlib import Path
import ipaddress
import os
import re
import subprocess
import sys
from textwrap import indent

DEPLOY = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(DEPLOY))
import cloudflare_site  # noqa: E402
import node_config  # noqa: E402

LABEL = r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?"
HOST = rf"(?:{LABEL}\.)+[a-z]{{2,63}}"


def required(name, pattern):
    value = os.environ.get("MAINNET_" + name, "")
    if not re.fullmatch(pattern, value):
        raise SystemExit(f"invalid or missing MAINNET_{name}")
    return value


def monitor_sources():
    """The addresses the external monitor reads the Bitcoin metrics from:
    MAINNET_MONITOR_SOURCE_IPS, one or more IPv4 or IPv6 addresses or
    networks, space-separated, none of them everyone."""
    sources = os.environ.get("MAINNET_MONITOR_SOURCE_IPS", "").split()
    try:
        networks = [ipaddress.ip_network(source) for source in sources]
    except ValueError:
        networks = []
    if not networks or any(network.prefixlen == 0 for network in networks):
        raise SystemExit("invalid or missing MAINNET_MONITOR_SOURCE_IPS")
    return " ".join(str(network) for network in networks)


def monitor_header_addresses(sources, cloudflare):
    """The monitor's addresses as Cloudflare names a visitor in
    CF-Connecting-IP: each listed address, and every address of a listed
    network of at most 256. A wider network is matched on direct
    connections only."""
    networks = [ipaddress.ip_network(source) for source in sources.split()]
    if any(network.overlaps(range_) for network in networks for range_ in cloudflare
           if network.version == range_.version):
        raise SystemExit("MAINNET_MONITOR_SOURCE_IPS must not overlap Cloudflare's ranges")
    addresses = [str(address) for network in networks if network.num_addresses <= 256
                 for address in (network if network.num_addresses == 1 else
                                 [network.network_address + i for i in range(network.num_addresses)])]
    if not addresses:
        raise SystemExit("MAINNET_MONITOR_SOURCE_IPS needs an address or a network of at most 256")
    return addresses


def render(out, network, build):
    host = required("WALLET_HOST", HOST)
    faucet = required("FAUCET_HOST", HOST)
    withdrawals = required("WITHDRAWALS", r"providers|deferred")
    validator = required("VALIDATOR_SERVICE_KEY", r"[a-fA-F0-9]{98}").lower()
    sources = monitor_sources()
    cloudflare = cloudflare_site.cloudflare_ranges()
    origin_ca = cloudflare_site.origin_ca()
    monitor_headers = "".join(f"\t\t\theader CF-Connecting-IP {address}\n"
                              for address in monitor_header_addresses(sources, cloudflare))
    height = required("SCAN_START_HEIGHT", r"[1-9][0-9]{0,9}")
    clients = {name: required(name, r"[A-Za-z0-9._~-]{1,256}") for name in
               ("GITHUB_CLIENT_ID", "X_CLIENT_ID")}
    # A copy of a staging credential or a staging origin is a configuration error.
    staging = node_config.read_file(DEPLOY / "staging/glass_coins.toml")
    if (host == faucet or {host, faucet} & {"dev-wallet.shieldedcsv.com", "dev-faucet.shieldedcsv.com"}
            or any(len(name) > 253 for name in (host, faucet))):
        raise SystemExit("use two separate mainnet domains")
    if (validator == node_config.setting(staging, "validator", "service_key")
            or any(clients[provider.upper() + "_CLIENT_ID"] ==
                   node_config.setting(staging, "faucet." + provider, "client_id")
                   for provider in ("github", "x"))):
        raise SystemExit("mainnet must use its own validator and OAuth apps")

    config = out / "glass_coins_mainnet.toml"
    subprocess.run(["bash", DEPLOY / "render-l2-node-config.sh", DEPLOY / config.name, config],
                   check=True, env=dict(os.environ, DEPLOY_HOST=host,
                                        L2_SCAN_START_HEIGHT=height,
                                        L2_VALIDATOR_SERVICE_KEY=validator))
    text = node_config.read_file(config).replace("https://FAUCET_HOST", "https://" + faucet)
    text = re.sub(r'"(GITHUB_CLIENT_ID|X_CLIENT_ID)"', lambda m: '"' + clients[m[1]] + '"', text)
    config.write_text(text, encoding="utf-8")
    site = (DEPLOY / "mainnet/site.caddy").read_text(encoding="utf-8")
    site = site.replace("remote_ip MONITOR_SOURCE_IPS", "remote_ip " + sources)
    site = site.replace("\t\t\tMONITOR_CLOUDFLARE_HEADERS\n", monitor_headers)
    # Bind the choice to the approved archive while keeping the very same
    # wallet, SDK, discovery endpoints and network in either release.
    snippet = "deferred-routes.caddy" if withdrawals == "deferred" else "payout-routes.caddy"
    routes = (DEPLOY / "mainnet" / snippet).read_text(encoding="utf-8")
    site = f"# withdrawals={withdrawals}\n" + site.replace("\tPAYOUT_ROUTES\n", indent(routes, "\t"))
    site = cloudflare_site.behind_cloudflare(site, cloudflare, origin_ca)
    (out / "site.caddy").write_text(site.replace("WALLET_HOST", host).replace("FAUCET_HOST", faucet),
                                    encoding="utf-8")
    subprocess.run([sys.executable, DEPLOY / "staging/network-json.py", "--mainnet", host, faucet,
                    config, network, build], check=True)


if __name__ == "__main__":
    render(Path(sys.argv[1]), *sys.argv[2:])
