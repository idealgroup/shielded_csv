"""Hand a Caddy site's upstreams the visitor's address behind Cloudflare
(deploy/mainnet/README.md, "Behind Cloudflare").

deploy/mainnet/render.py fills the mainnet site with it, and the staging
workflow the staging site: `cloudflare_site.py SITE` rewrites that file in
place, once.
"""
from pathlib import Path
import base64
import ipaddress
import re
import ssl
import sys
import time

DEPLOY = Path(__file__).resolve().parent


def cloudflare_ranges():
    """Cloudflare's published proxy ranges (cloudflare-ips.txt): public
    networks only, so no local or private peer is ever taken for Cloudflare."""
    lines = (DEPLOY / "mainnet/cloudflare-ips.txt").read_text(encoding="utf-8").splitlines()
    try:
        networks = [ipaddress.ip_network(line.strip()) for line in lines
                    if line.strip() and not line.lstrip().startswith("#")]
    except ValueError:
        raise SystemExit("invalid network in cloudflare-ips.txt")
    if ({network.version for network in networks} != {4, 6}
            or any(network.prefixlen < 8 or not network.is_global for network in networks)):
        raise SystemExit("cloudflare-ips.txt must list Cloudflare's public IPv4 and IPv6 ranges")
    return networks


def origin_ca():
    """The CA certificates that sign this zone's origin-pull client
    certificate (cloudflare-origin-ca.pem), each as base64 DER. The file holds
    certificates and nothing else, so a private key pasted beside one is
    refused; each must be a CA's and unexpired."""
    name = "cloudflare-origin-ca.pem"
    try:
        text = (DEPLOY / "mainnet" / name).read_text(encoding="ascii")
    except (OSError, ValueError):
        raise SystemExit(f"cannot read {name}")
    found = re.findall(r"-----BEGIN CERTIFICATE-----[A-Za-z0-9+/=\s]+-----END CERTIFICATE-----", text)
    if not found or re.sub(r"\s", "", text) != re.sub(r"\s", "", "".join(found)):
        raise SystemExit(f"{name} must hold certificates and nothing else")
    ders = []
    for pem in found:
        store = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        try:
            der = ssl.PEM_cert_to_DER_cert(pem)
            store.load_verify_locations(cadata=der)
        except (ssl.SSLError, ValueError):
            raise SystemExit(f"{name} holds an invalid certificate")
        authorities = store.get_ca_certs()  # CA certificates only
        if len(authorities) != 1:
            raise SystemExit(f"{name} holds a certificate that is not a CA's")
        if ssl.cert_time_to_seconds(authorities[0]["notAfter"]) <= time.time():
            raise SystemExit(f"{name} holds an expired certificate")
        ders.append(base64.b64encode(der).decode())
    return ders


def peer_pattern(networks):
    """One anchored regular expression matching exactly the textual forms of
    the addresses in `networks`, as Go formats a peer (dotted IPv4; RFC 5952
    IPv6, lowercase, leading zeros dropped, longest zero run compressed).
    It holds no backslash, brace or '#', which the Caddyfile would read."""
    def choice(values):
        return values[0] if len(values) == 1 else "(?:" + "|".join(values) + ")"

    alternatives = []
    for network in networks:
        if network.version == 4:
            width, count, sep, show, rest = 8, 4, "[.]", str, "[0-9]+"
        else:
            width, count, sep, show, rest = 16, 8, ":", lambda value: format(value, "x"), "[0-9a-f:]+"
        units = list(network.network_address.packed)
        if network.version == 6:
            units = [units[i] << 8 | units[i + 1] for i in range(0, 16, 2)]
        full, partial = divmod(network.prefixlen, width)
        parts = [show(unit) for unit in units[:full]]
        if partial:
            values = range(units[full], units[full] + (1 << (width - partial)))
            if len(values) > 256:
                raise SystemExit(f"cloudflare-ips.txt: {network} is too wide to match")
            parts.append(choice([show(value) for value in values]))
        fixed = units[:full + (1 if partial else 0)]
        if network.version == 6 and 0 in fixed:
            # A zero group could be compressed away; no published range has one.
            raise SystemExit(f"cloudflare-ips.txt: {network} has a zero group")
        shown = len(parts)
        if network.version == 4:
            parts += [rest] * (count - shown)
            alternatives.append(sep.join(parts))
        else:
            alternatives.append(sep.join(parts) + (sep + rest if shown < count else ""))
    return "^" + choice(alternatives) + "$"


# The address handed to every upstream as the last X-Forwarded-For element.
# Each loopback proxy of a site, a plain line or one with a block of
# one-line options, becomes a pair: a first proxy, for a connection that
# presented this zone's client certificate from inside Cloudflare's ranges,
# with a plausible CF-Connecting-IP (the site's own @glass_cloudflare
# matcher), that has the same options and sets
# X-Forwarded-For to that header (header_up applies after reverse_proxy has
# written its own X-Forwarded-For); and the proxy itself, unchanged, for every
# other request. Caddy counts requests in flight by upstream address, so an
# unhealthy_request_count on both is one cap.
PROXY = re.compile(r"^(?P<indent>\t*)reverse_proxy (?P<upstream>127(?:\.[0-9]{1,3}){3}:[0-9]+)"
                   r"(?: \{\n(?P<options>(?:(?P=indent)\t[^\s{}][^\n]*(?<!\{)\n)*)(?P=indent)\})?\n", re.M)


def pair(proxy):
    indent, options = proxy["indent"], proxy["options"] or ""
    return (f"{indent}reverse_proxy @glass_cloudflare {proxy['upstream']} {{\n{options}"
            f"{indent}\theader_up X-Forwarded-For {{http.request.header.CF-Connecting-IP}}\n"
            f"{indent}}}\n{proxy[0]}")


def behind_cloudflare(site, networks, authorities):
    """The site's text with the pattern for `networks` in place of
    CLOUDFLARE_PEERS, the CA certificates `authorities` in place of
    CLOUDFLARE_ORIGIN_CA and every proxy paired. A site already filled in, or
    with a proxy that PROXY does not match, is refused."""
    for name, value in (("CLOUDFLARE_PEERS", peer_pattern(networks)),
                        ("CLOUDFLARE_ORIGIN_CA", " ".join(authorities))):
        if name not in site:
            raise SystemExit(f"the site has no {name} to fill in")
        site = site.replace(name, value)
    site, proxies = PROXY.subn(pair, site)
    if not proxies or len(re.findall(r"^\s*reverse_proxy\b", site, re.M)) != 2 * proxies:
        raise SystemExit("every proxy in the site must be a loopback reverse_proxy with no matcher or nested block")
    return site


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: cloudflare_site.py SITE")
    path = Path(sys.argv[1])
    path.write_text(behind_cloudflare(path.read_text(encoding="utf-8"), cloudflare_ranges(), origin_ca()),
                    encoding="utf-8")
