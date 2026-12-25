"""The public build and its wallet-facing policy, without keys or live services."""
from datetime import date, timedelta
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from urllib.parse import urlsplit

from deploy_test_support import ROOT

DEPLOY = ROOT / "deploy"
sys.path.insert(0, str(DEPLOY))
import node_config  # noqa: E402

PUBLIC = DEPLOY / "mainnet"
MONITOR = DEPLOY / "mainnet-monitor"
BUILD = (ROOT / ".github/workflows/build-mainnet.yml").read_text()
WORKFLOW = (ROOT / ".github/workflows/deploy-mainnet.yml").read_text()
STAGING = (DEPLOY / "staging/glass_coins.toml").read_text()
ENV = {
    "MAINNET_WALLET_HOST": "wallet.example",
    "MAINNET_FAUCET_HOST": "claims.example",
    "MAINNET_GITHUB_CLIENT_ID": "public-github",
    "MAINNET_MONITOR_SOURCE_IPS": "192.0.2.7 2001:db8::7",
    "MAINNET_WITHDRAWALS": "providers",
    "MAINNET_X_CLIENT_ID": "public-x",
    "MAINNET_SCAN_START_HEIGHT": "880000",
    "MAINNET_VALIDATOR_SERVICE_KEY": "b0" * 49,
}


class PublicWallet(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.stage = Path(temp.name)
        self.network = self.stage / "network.json"
        self.local = ROOT / "web/client/network.json"

    def build(self, *, valid=True, **changes):
        shutil.copyfile(self.local, self.network)
        env = {**os.environ, **ENV, **changes}
        env = {name: value for name, value in env.items() if value is not None}
        result = subprocess.run([sys.executable, PUBLIC / "render.py", self.stage, self.network, "ae03bf1"],
                                env=env, capture_output=True, text=True)
        if not valid:
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(self.network.read_bytes(), self.local.read_bytes())
            return
        self.assertEqual(result.returncode, 0, result.stderr)
        self.config = (self.stage / "glass_coins_mainnet.toml").read_text()
        self.site = (self.stage / "site.caddy").read_text()
        self.wallet = json.loads(self.network.read_text())

    def test_one_source_for_identity_courier_and_browser_routes(self):
        self.build()
        config, wallet = self.config, self.wallet
        self.assertEqual(wallet["chain"], "main")
        self.assertEqual(wallet["network"], "main")
        self.assertEqual(wallet["build"], "ae03bf1")
        self.assertEqual(wallet["morps_key"], node_config.setting(config, "", "morps_key"))
        self.assertEqual(wallet["morps_key"], node_config.setting(STAGING, "", "morps_key"))
        self.assertRegex(wallet["morps_key"], "^[0-9a-f]{64}$")
        self.assertNotIn("morps_keys", wallet)
        self.assertEqual(wallet["validator"], ENV["MAINNET_VALIDATOR_SERVICE_KEY"])
        self.assertEqual(wallet["sequencing"], "validator")
        self.assertNotIn("publisher_key", wallet)
        self.assertTrue(wallet["nonce"] == node_config.setting(config, "", "nonce"))
        for key in ["max_anchor_age", "uniqueness_window"]:
            self.assertEqual(wallet[key], node_config.integer(config, "", key))
        self.assertEqual(wallet["marker"], "5c08")
        self.assertEqual(wallet["explorer"], "https://mempool.space")
        for key, path in [("publisher", "publisher"), ("vrpc", "vrpc"), ("archive", "archive"),
                          ("courier", "courier"), ("validator_url", "validator"),
                          ("explorer_api", "explorer-api"), ("withdraw", "bridge"),
                          ("captcha", "create"), ("report", "report"), ("metrics", "metrics")]:
            self.assertEqual(wallet[key], f"https://wallet.example/{path}")
        self.assertEqual(wallet["faucet"], "https://claims.example/faucet")
        self.assertEqual(wallet["faucet_page"], "https://claims.example/")
        self.assertEqual(wallet["names"], "https://claims.example/faucet/names")
        self.assertEqual(wallet["faucet_wallet_origin"], "https://wallet.example")
        for template in (config, STAGING):
            self.assertTrue(node_config.boolean(template, "faucet", "local_delivery"))
            self.assertTrue(node_config.boolean(template, "courier", "enable"))
            self.assertEqual(node_config.setting(template, "faucet", "courier"),
                             node_config.setting(template, "courier", "url"))
        for section, key in [("courier", "url"), ("wallet", "courier"), ("faucet", "courier")]:
            self.assertEqual(node_config.setting(config, section, key), wallet["courier"])
        for key in ["mailbox_cap", "store_cap_mb", "ttl_hours", "backup_cap_mb", "backup_ttl_days"]:
            self.assertEqual(node_config.integer(config, "courier", key), node_config.integer(STAGING, "courier", key))
        for section in ["publisher", "vrpc", "archive", "courier", "validator", "explorer", "faucet"]:
            self.assertIn("reverse_proxy " + node_config.setting(config, section, "addr"), self.site)
        for bad in ["glass-faucet-test", "x-standin", "mutinynet.com", "DEPLOY_HOST", "FAUCET_HOST"]:
            self.assertTrue(bad not in self.site + self.config + self.network.read_text(), bad)
        self.assertNotIn("127.0.0.", self.network.read_text())

    def test_monitor_example_uses_public_wallet_routes(self):
        if not MONITOR.exists():
            self.skipTest("mainnet monitor has not landed")
        self.build()
        host = ENV["MAINNET_WALLET_HOST"]
        example = (MONITOR / "monitor.env.example").read_text().replace("MAINNET_HOST", host)
        settings = dict(item.split("=", 1) for item in shlex.split(example, comments=True))
        self.assertEqual(settings["MONITOR_EXPLORER_URL"], self.wallet["explorer_api"])
        services = ["publisher", "vrpc", "archive", "validator_url", "explorer_api"]
        self.assertCountEqual(settings["MONITOR_HEALTH_URLS"].split(),
                              [self.wallet[key] + "/health" for key in services])
        # Check the wallet host's proxy routes independently of network.json.
        wallet_site = self.site.split(host + " {", 1)[1].split("\n}", 1)[0]
        for key in services:
            self.assertIn(f'handle_path {urlsplit(self.wallet[key]).path}/* {{', wallet_site)
        self.assertEqual(settings["MONITOR_METRICS_URL"], f"https://{ENV['MAINNET_WALLET_HOST']}"
                                                          "/monitor/bitcoin")

    def test_bitcoin_metrics_are_served_to_the_monitor_only(self):
        # From the monitor's addresses only, the rest of /monitor/ not
        # found, and bitcoind's RPC never proxied.
        self.build()
        host = ENV["MAINNET_WALLET_HOST"]
        wallet_site = self.site.split(host + " {", 1)[1].split("\n}", 1)[0]
        monitor = wallet_site.split("handle /monitor/* {", 1)[1].split("\n\t}", 1)[0]
        self.assertIn("path /monitor/bitcoin\n", monitor)
        self.assertIn("remote_ip 192.0.2.7/32 2001:db8::7/128\n", monitor)
        self.assertIn("reverse_proxy 127.0.0.3:9580 {\n", monitor)
        self.assertIn('respond "Not found" 404', monitor)
        self.assertNotIn("8332", self.site)

    def site_blocks(self):
        """The wallet and faucet site blocks, without comments."""
        site = re.sub(r"(?m)^\s*#.*\n", "", self.site)
        return {host: site.split(host + " {\n", 1)[1].split("\n}\n", 1)[0]
                for host in (ENV["MAINNET_WALLET_HOST"], ENV["MAINNET_FAUCET_HOST"])}

    def test_cloudflare_names_the_client_to_every_upstream_and_nothing_else_does(self):
        # A peer in Cloudflare's ranges with this zone's client certificate
        # and a plausible CF-Connecting-IP gets that address as the last
        # X-Forwarded-For element; any other
        # request takes the plain proxy, which sets it to the TCP peer.
        # Both have the same options, so the cap on requests in flight.
        # No global option and no other forwarding header is trusted.
        matcher = ("\timport glass-mainnet-restarting\n"
                   "\timport glass-mainnet-origin-pull\n"
                   "\t@glass_cloudflare {\n"
                   "\t\tvars_regexp {http.request.remote.host} ^(?:")
        for mode in ("providers", "deferred"):
            with self.subTest(mode=mode):
                self.build(MAINNET_WITHDRAWALS=mode)
                for host, block in self.site_blocks().items():
                    self.assertTrue(block.startswith(matcher), host)
                    self.assertEqual(block.count("@glass_cloudflare {"), 1, host)
                    self.assertIn('\t\tnot vars {http.request.tls.client.certificate_der_base64} ""\n'
                                  "\t\theader_regexp CF-Connecting-IP ^[0-9A-Fa-f:.]+$\n\t}\n", block)
                    lines = block.splitlines()
                    proxies = [i for i, line in enumerate(lines) if line.strip().startswith("reverse_proxy")]
                    self.assertTrue(proxies, host)
                    for first, plain in zip(proxies[::2], proxies[1::2]):
                        upstream = lines[plain].strip().removeprefix("reverse_proxy ").removesuffix(" {")
                        self.assertRegex(upstream, r"^127\.0\.0\.3:[0-9]+$")
                        indent = lines[plain][:len(lines[plain]) - len(lines[plain].lstrip())]
                        self.assertEqual(lines[first:plain], [
                            f"{indent}reverse_proxy @glass_cloudflare {upstream} {{",
                            f"{indent}\tunhealthy_request_count 300",
                            f"{indent}\theader_up X-Forwarded-For {{http.request.header.CF-Connecting-IP}}",
                            f"{indent}}}"])
                        self.assertEqual(lines[plain + 1:plain + 3],
                                         [f"{indent}\tunhealthy_request_count 300", f"{indent}}}"])
                    self.assertEqual(len(proxies) % 2, 0)
                    self.assertEqual(block.count("header_up"), len(proxies) // 2)
                    for word in ("trusted_proxies", "client_ip", "X-Real-IP", "Forwarded ",
                                 "{http.request.header.X-Forwarded-For}", "servers"):
                        self.assertNotIn(word, block, host)
                wallet = self.site_blocks()[ENV["MAINNET_WALLET_HOST"]]
                routes = "payout-routes.caddy" if mode == "providers" else "deferred-routes.caddy"
                ports = re.findall(r"reverse_proxy (127\.0\.0\.3:[0-9]+)", (PUBLIC / routes).read_text())
                for port in ports:
                    self.assertIn(f"reverse_proxy @glass_cloudflare {port} {{", wallet)

    def test_cloudflare_pattern_matches_exactly_the_published_ranges(self):
        self.build()
        source = (PUBLIC / "cloudflare-ips.txt").read_text()
        for url in ("https://www.cloudflare.com/ips-v4", "https://www.cloudflare.com/ips-v6"):
            self.assertIn(url, source)
        self.assertRegex(source, r"Fetched \d{4}-\d{2}-\d{2}")
        ranges = [ipaddress.ip_network(line) for line in source.splitlines()
                  if line and not line.startswith("#")]
        self.assertEqual({network.version for network in ranges}, {4, 6})
        patterns = set(re.findall(r"vars_regexp \{http\.request\.remote\.host\} (\S+)\n", self.site))
        self.assertEqual(len(patterns), 1)
        (pattern,) = patterns
        # The Caddyfile reads a backslash, a brace or a '#' in a token.
        self.assertFalse(set(pattern) & set("\\{}#\"`"), pattern)
        self.assertEqual(self.site.count(pattern), 3)  # both sites and the monitor's rule
        peer = re.compile(pattern)
        for network in ranges:
            first, last = network.network_address, network.broadcast_address
            for address in (first, first + 1, last - 1, last, first + network.num_addresses // 2):
                self.assertTrue(peer.match(str(address)), address)
            for address in (first - 1, last + 1):
                if not any(address in other for other in ranges):
                    self.assertFalse(peer.match(str(address)), address)
        for address in ("127.0.0.1", "127.0.0.3", "::1", "10.0.0.1", "192.168.1.1", "172.16.0.1",
                        "fe80::1", "192.0.2.7", "2001:db8::7", "::ffff:104.16.0.1", "", "104.16.0.1, 1.2.3.4",
                        "x104.16.0.1", "104.16.0.1x", "2606:4700:", "2606:47001::1"):
            self.assertFalse(peer.match(address), address)

    def test_cloudflare_ranges_are_public_and_well_formed(self):
        original = (PUBLIC / "cloudflare-ips.txt").read_text()
        for bad in ["127.0.0.0/8\n2606:4700::/32\n", "10.0.0.0/8\n2606:4700::/32\n",
                    "104.16.0.0/13\n", "104.16.0.0/13\n::/0\n", "104.16.0.0/13\nnot-a-range\n",
                    "0.0.0.0/0\n2606:4700::/32\n", "104.16.0.0/13\n2606:0::/32\n"]:
            with self.subTest(ranges=bad):
                temp = tempfile.TemporaryDirectory()
                self.addCleanup(temp.cleanup)
                deploy = Path(temp.name) / "deploy"
                shutil.copytree(DEPLOY, deploy, ignore=shutil.ignore_patterns("tests"))
                (deploy / "mainnet/cloudflare-ips.txt").write_text(bad)
                shutil.copyfile(self.local, self.network)
                result = subprocess.run([sys.executable, deploy / "mainnet/render.py", self.stage,
                                         self.network, "ae03bf1"], env={**os.environ, **ENV},
                                        capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0, bad)
                self.assertIn("cloudflare-ips.txt", result.stderr)
        self.assertEqual((PUBLIC / "cloudflare-ips.txt").read_text(), original)

    def test_monitor_through_cloudflare_is_matched_by_its_own_address(self):
        self.build()
        wallet = self.site_blocks()[ENV["MAINNET_WALLET_HOST"]]
        monitor = wallet.split("@monitor_cloudflare {\n", 1)[1].split("\n\t\t}", 1)[0]
        self.assertEqual([line.strip() for line in monitor.splitlines() if "vars_regexp" not in line],
                         ["path /monitor/bitcoin",
                          'not vars {http.request.tls.client.certificate_der_base64} ""', "header CF-Connecting-IP 192.0.2.7",
                          "header CF-Connecting-IP 2001:db8::7"])
        self.assertIn("vars_regexp {http.request.remote.host} ^(?:", monitor)
        self.assertIn("\t\thandle @monitor_cloudflare {\n\t\t\trewrite * /metrics\n", wallet)
        # Small networks are listed address by address; a wider one is
        # matched on direct connections only.
        self.build(MAINNET_MONITOR_SOURCE_IPS="192.0.2.0/30 2001:db8::/64")
        monitor = self.site.split("@monitor_cloudflare {\n", 1)[1].split("\n\t\t}", 1)[0]
        self.assertEqual(re.findall(r"header CF-Connecting-IP (\S+)", monitor),
                         ["192.0.2.0", "192.0.2.1", "192.0.2.2", "192.0.2.3"])
        self.assertIn("remote_ip 192.0.2.0/30 2001:db8::/64\n", self.site)
        # A monitor inside Cloudflare's ranges would be a Cloudflare peer.
        for sources in ["104.16.0.1", "192.0.2.7 2606:4700::1", "2001:db8::/64", "104.0.0.0/8"]:
            with self.subTest(sources=sources):
                self.build(valid=False, MAINNET_MONITOR_SOURCE_IPS=sources)

    def test_metrics_sources_are_required_and_never_everyone(self):
        for sources in ["", "staging.example", "0.0.0.0/0", "192.0.2.7 ::/0", "192.0.2.7/33"]:
            with self.subTest(sources=sources):
                self.build(valid=False, MAINNET_MONITOR_SOURCE_IPS=sources)

    def test_one_week_at_staging_rates_with_separate_sign_ins(self):
        self.build()
        config = self.config
        def amount(key):
            return node_config.integer(config, "faucet", key)
        start = date.fromisoformat(node_config.setting(config, "faucet", "campaign_start"))
        self.assertEqual(start, date(2026, 12, 18))
        self.assertEqual(amount("campaign_start_hour_utc"), 8)
        self.assertEqual(start + timedelta(days=amount("campaign_days")), date(2026, 12, 25))
        self.assertIs(node_config.boolean(config, "faucet", "campaign_repeat"), False)
        for key in ["amount", "first_amount", "enrolment_cap", "enrolments_first_day",
                    "enrolments_per_day", "welcome_amount"]:
            self.assertEqual(amount(key), node_config.integer(STAGING, "faucet", key))
        # Welcomes ended with the campaign; the genesis deposit was sized for
        # the budget they had, which staging still has.
        self.assertEqual(amount("welcome_budget"), 0)
        allocation = amount("enrolment_cap") * (amount("first_amount") + 6 * amount("amount"))
        self.assertEqual(node_config.integer(config, "genesis_deposit", "amount"),
                         allocation + node_config.integer(STAGING, "faucet", "welcome_budget"))
        for name in ["github", "x"]:
            self.assertEqual(node_config.setting(config, "faucet." + name, "client_id"), "public-" + name)
        # Campaign sign-ins need some activity: followers and posts with X,
        # and with GitHub contributions before created_before, some of them
        # in the year before it.
        self.assertEqual(node_config.integer(config, "faucet.x", "min_followers"), 10)
        self.assertEqual(node_config.integer(config, "faucet.x", "min_posts"), 5)
        for key in ["min_followers", "min_posts"]:
            self.assertIsNone(node_config.setting(config, "faucet.github", key))
        self.assertEqual(node_config.integer(config, "faucet.github", "min_prior_contributions"), 10)
        self.assertEqual(node_config.integer(config, "faucet.github", "min_recent_contributions"), 1)
        for key in ["min_prior_contributions", "min_recent_contributions"]:
            self.assertIsNone(node_config.setting(config, "faucet.x", key))
        self.assertIsNotNone(node_config.setting(config, "faucet", "created_before"))
        # Staging counts GitHub contributions the same way before mainnet does.
        self.assertEqual(node_config.integer(STAGING, "faucet.github", "min_prior_contributions"), 1)
        self.assertIsNotNone(node_config.setting(STAGING, "faucet", "created_before"))
        self.assertEqual(node_config.setting(config, "names", "profiles"), "https://x.com")
        self.assertEqual(node_config.setting(config, "names", "app"), "https://wallet.example/")
        self.assertEqual(node_config.setting(config, "faucet", "issuer"), "https://wallet.example/faucet")

    def test_rejects_bad_origins_and_shared_staging_inputs(self):
        for key, value in [
            ("WALLET_HOST", "dev-wallet.shieldedcsv.com"), ("WALLET_HOST", "bad host"),
            ("FAUCET_HOST", "wallet.example"), ("FAUCET_HOST", "127.0.0.1"),
            ("FAUCET_HOST", "claims.example/path"), ("X_CLIENT_ID", 'x"\nsecret = "value'),
            ("GITHUB_CLIENT_ID", ""), ("VALIDATOR_SERVICE_KEY", "b0" * 32),
            ("VALIDATOR_SERVICE_KEY", node_config.setting(STAGING, "validator", "service_key")),
            ("GITHUB_CLIENT_ID", node_config.setting(STAGING, "faucet.github", "client_id")),
            ("SCAN_START_HEIGHT", "0"), ("SCAN_START_HEIGHT", "4294967296"),
        ]:
            with self.subTest(key=key):
                self.build(valid=False, **{"MAINNET_" + key: value})

    def test_deferral_changes_only_provider_routes(self):
        self.build()
        original = self.config, self.network.read_bytes()
        self.build(MAINNET_WITHDRAWALS="deferred")
        self.assertEqual((self.config, self.network.read_bytes()), original)
        self.assertNotRegex(self.site, r":(9560|9561|9575)")
        self.assertIn("@deferred path /bridge /bridge/* /lightning /lightning/*", self.site)
        self.assertIn("respond 503", self.site)
        self.assertIn("handle /bridge/status {", self.site)
        self.assertIn('respond `{"withdrawals":"deferred"}` 200', self.site)
        self.assertTrue(self.site.startswith("# withdrawals=deferred\n"))
        self.assertIn("path /monitor/bitcoin", self.site)

    def test_every_proxy_caps_its_requests_in_flight(self):
        for mode, proxies in [("deferred", 26), ("providers", 34)]:
            with self.subTest(mode=mode):
                self.build(MAINNET_WITHDRAWALS=mode)
                capped = re.findall(r"(?m)^(\t+)reverse_proxy (?:@glass_cloudflare )?127\.0\.0\.3:\d+ \{\n"
                                    r"\1\tunhealthy_request_count 300\n(?:\1\theader_up .*\n)?\1\}$", self.site)
                self.assertEqual(len(capped), proxies)
                self.assertEqual(self.site.count("reverse_proxy "), proxies)
        # Staging shares the answer, not the cap.
        self.assertNotIn("unhealthy_request_count", (DEPLOY / "staging/site.caddy").read_text())

    def test_the_bridges_internal_spend_route_is_not_public(self):
        routes = (PUBLIC / "payout-routes.caddy").read_text()
        self.assertIn("/bridge/tokens/check", routes)
        self.assertNotIn("/bridge/tokens/spend", routes)
        # Nor does a wildcard take it in.
        self.assertNotRegex(routes, r"/bridge/\*|/bridge/tokens/?\*")

    def test_requires_explicit_withdrawal_mode(self):
        for mode in [None, "", "unknown"]:
            with self.subTest(mode=mode):
                self.build(valid=False, MAINNET_WITHDRAWALS=mode)

    def test_only_the_checked_status_advertises_payouts(self):
        self.build()
        self.assertIs(node_config.boolean(self.config, "bridge", "enable"), False)
        self.assertNotIn(("bridge", "addr"), node_config.read(self.config))
        self.assertNotIn("GLASS_BRIDGE_PAYOUT_SECRET", BUILD + WORKFLOW)
        self.assertNotIn("9541", self.site)
        self.assertNotIn("9570", self.site)
        self.assertNotIn("8332", self.site)
        for path in ["bridge", "lightning"]:
            self.assertRegex(self.site, rf"handle /{path}/status \{{\n\t\treverse_proxy @glass_cloudflare "
                                        rf"127\.0\.0\.3:9561 \{{\n.*\n.*\n\t\t\}}\n\t\treverse_proxy 127\.0\.0\.3:9561 \{{\n")
        for route in ["bridge/gated-claims", "bridge/tokens/check", "lightning/payouts/*", "lightning/fee-quote"]:
            self.assertIn("/" + route, self.site)
        self.assertNotIn("node-mainnet.env", (PUBLIC / "glass-mainnet-faucet.service").read_text())
        self.assertIn("FAUCET_WELCOME_URL=http://127.0.0.3:9541/welcome",
                      (PUBLIC / "glass-mainnet-app.service").read_text())

    def test_every_unit_that_holds_connections_raises_its_descriptor_limit(self):
        units = [DEPLOY / "glasscoins-node-mainnet.service"] + [
            PUBLIC / f"glass-mainnet-{name}.service" for name in ["app", "faucet", "payouts"]]
        for unit in units:
            with self.subTest(unit=unit.name):
                self.assertRegex(unit.read_text(), r"(?m)^LimitNOFILE=65536$")

    def test_only_a_version_one_main_release_may_start(self):
        for workflow in [BUILD, WORKFLOW]:
            self.assertIn("github.ref == 'refs/heads/main'", workflow)
            self.assertNotRegex(workflow, r"deploy-staging|reset_network|reset_staging_network|WALLET_TEST_GUIDE=1")
            self.assertRegex(workflow, r"first_start:\s+description: [^\n]+\s+type: boolean\s+default: false")
        self.assertLess(WORKFLOW.index("check-baseline.py"), WORKFLOW.index("Set up ssh"))
        self.assertLess(BUILD.index("check-baseline.py"), BUILD.index("deploy/mainnet/build-web.sh"))
        self.assertLess(BUILD.index("deploy/mainnet/build-web.sh"), BUILD.index("actions/upload-artifact@"))
        self.assertIn("node ../deploy/mainnet/verify-wallet.mjs", (PUBLIC / "build-web.sh").read_text())
        files = {"core/src/parameters.rs": "CONSENSUS_VERSION", "wallet/src/wallet.rs": "KEYFILE_FORMAT",
                 "core/src/ledger/mod.rs": "SIDECAR_FORMAT", "node/src/publisher/index.rs": "INDEX_FORMAT",
                 "node/src/bridge.rs": "STORE_FORMAT", "cli/src/lightning/mod.rs": "LOG_FORMAT"}
        check = [sys.executable, PUBLIC / "check-baseline.py", self.stage]
        for path, name in files.items():
            src = self.stage / "crates" / path
            src.parent.mkdir(parents=True, exist_ok=True)
            src.write_text(f"const {name}: u32 = 1;\n")
        subprocess.run(check, check=True)
        for path, name in files.items():
            src = self.stage / "crates" / path
            src.write_text(f"const {name}: u32 = 2;\n")
            result = subprocess.run(check, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(name, result.stderr)
            src.write_text(f"const {name}: u32 = 1;\n")
