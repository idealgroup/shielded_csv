"""Provider rendering and read-only verification with synthetic data."""
import hashlib
import importlib.util
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parents[1] / "payout-host"
sys.path.insert(0, str(HERE))
import render
import core_rpc
spec = importlib.util.spec_from_file_location("smoke", HERE / "check-smoke.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)


class Providers(unittest.TestCase):
    def setUp(self):
        text = (HERE.parent / "glass_coins_mainnet.toml").read_text()
        self.source = re.sub('^nonce = ".*"$', 'nonce = "' + "a1"*32 + '"', text, flags=re.M)
        self.source = self.source.replace("L2_VALIDATOR_PUBKEY", "5b"*32).replace("DEPLOY_HOST", "smoke.test")
        self.source = self.source.replace("scan_start_height = 0", "scan_start_height = 990000")
        self.plan = dict(mode="rehearsal", network_id="ab"*32, genesis_recipient="cd"*32,
                         opens="2026-12-17", opens_at="2026-12-17T08:00:00Z", closes="2026-12-17",
                         bitcoin_budget_sats=2000, lightning_budget_sats=110, script="0014"+"11"*20,
                         payment_hash=hashlib.sha256(bytes(32)).hexdigest())

    def test_render_and_isolation(self):
        configs = render.render(self.source, self.plan)
        self.assertIn('addr = "127.0.0.4:9560"', configs["bridge.toml"])
        self.assertIn('addr = "127.0.0.4:9575"', configs["lightning.toml"])
        for config in configs.values():
            self.assertNotIn("secret", config)
            self.assertNotIn("FAUCET_ADDRESS", config)
            self.assertIn('enable = false', config)
        for change in (dict(bitcoin_budget_sats=2001), dict(lightning_budget_sats=111),
                       dict(opens_at="2026-12-17T00:00:00Z"), dict(script=""), dict(closes=None)):
            with self.assertRaises(ValueError):
                render.render(self.source, {**self.plan, **change})
        with self.assertRaises(ValueError):
            render.render(self.source.replace("smoke.test", "wallet.shieldedcsv.com"), self.plan)

    def launch(self):
        plan = dict(self.plan, mode="launch", opens="2026-12-25", opens_at="2026-12-25T08:00:00Z")
        for name in ("script", "payment_hash", "closes"):
            del plan[name]
        return render.render(self.source.replace("smoke.test", "wallet.shieldedcsv.com"), plan)

    def test_one_core_separate_routes_and_state(self):
        rehearsal = render.render(self.source, self.plan)
        launch = self.launch()
        bridge = rehearsal["bridge.toml"]
        for configs, instance, host in [(rehearsal, "smoke-ababababab", "127.0.0.4"),
                                         (launch, "launch", "127.0.0.3")]:
            btc, ln = configs["bridge.toml"], configs["lightning.toml"]
            self.assertEqual(core_rpc.check_pair(btc, ln), instance)
            self.assertIn('url = "http://127.0.0.1:8332"', btc)
            self.assertIn('cookie = "/var/lib/bitcoind/.cookie"', btc)
            self.assertIn(f'addr = "{host}:9560"', btc)
            self.assertIn(f'addr = "{host}:9491"', btc)
            self.assertIn(f'addr = "{host}:9575"', ln)
            self.assertIn(f'/var/lib/scsv-bridge-{instance}/claims', btc)
            self.assertIn(f'/var/lib/scsv-lightning-{instance}/payouts', ln)
            self.assertIn(f'/etc/scsv-payout/{instance}/lightning.macaroon', ln)
        site = (HERE.parent / "mainnet/site.caddy").read_text()
        for port in (9560, 9561, 9575):
            self.assertIn(f"reverse_proxy 127.0.0.3:{port}", site)
        self.assertNotIn("127.0.0.4", site)
        self.assertNotIn(":9491", site)
        with self.assertRaises(ValueError):
            core_rpc.check_pair(bridge, launch["lightning.toml"])
        for before, after in (("8332", "18334"), ("127.0.0.1", "mainnet-private"),
                              ("127.0.0.4", "127.0.0.3"), (".cookie", "other.rpc"),
                              ("smoke-ababababab", "launch"), ("9491", "9490")):
            with self.assertRaises(ValueError):
                core_rpc.check_pair(bridge.replace(before, after), rehearsal["lightning.toml"])
        with self.assertRaises(ValueError):
            core_rpc.check_pair(launch["bridge.toml"], launch["lightning.toml"].replace(
                "/launch/lightning.macaroon", "/smoke/lightning.macaroon"))

    def test_installer_selects_units_without_starting_services(self):
        # Exercise the installer with file copies confined to a disposable tree.
        for instance, configs in [("launch", self.launch()), ("smoke-ababababab", render.render(self.source, self.plan))]:
            with self.subTest(instance=instance), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                units = root / "etc/systemd/system"
                units.mkdir(parents=True)
                for name, text in configs.items():
                    (root / name).write_text(text)
                script = (HERE / "install.sh").read_text()
                script = script.replace('$EUID', '0').replace('/etc/', f'{root}/etc/')
                script = script.replace('/usr/local/', f'{root}/usr/local/')
                script = re.sub(r'-o root -g (?:root|"scsv-\$role-\$instance") ', '', script)
                stubs = """
id() { return 0; }
systemctl() { [[ $1 == show ]] || exit 1; echo inactive; }
bitcoin-cli() { exit 1; }
"""
                binary = root / "binary"
                binary.write_text("#!/bin/sh\necho " + self.plan["network_id"] + "\n")
                binary.chmod(0o700)
                subprocess.run(["bash", "-c", stubs + script, HERE / "install.sh", binary, root,
                                self.plan["network_id"]], check=True)
                etc = root / "etc/scsv-payout" / instance
                for role in ("bridge", "lightning"):
                    unit = (units / f"scsv-{role}@.service").read_text()
                    self.assertIn("BindsTo=scsv-core-ready@%i.service", unit)
                    self.assertIn("After=scsv-core-ready@%i.service", unit)
                    self.assertIn(f"StateDirectory=scsv-{role}-%i", unit)
                    self.assertIn(f"User=scsv-{role}-%i", unit)
                    self.assertIn("Restart=no", unit)
                    self.assertEqual("SupplementaryGroups=bitcoin" in unit, role == "bridge")
                    self.assertEqual((etc / f"{role}.toml").read_text(), configs[f"{role}.toml"])
                self.assertTrue((root / "usr/local/lib/scsv-payout" / instance / "core_rpc.py").is_file())
                self.assertTrue((units / "scsv-core-ready@.service").is_file())
                self.assertFalse((units / "scsv-core-tunnel.service").exists())
                self.assertFalse((units / "scsv-forward.service").exists())
                # Never overwrite an existing network, even with the same short suffix.
                config = etc / "bridge.toml"
                other = config.read_text().replace(self.plan["network_id"], "ab"*31 + "ef")
                config.write_text(other)
                result = subprocess.run(["bash", "-c", stubs + script, HERE / "install.sh", binary,
                                         root, self.plan["network_id"]], capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(config.read_text(), other)

    def test_core_ready_only_while_synced_and_retained(self):
        info = dict(chain="main", initialblockdownload=False, pruned=True, pruneheight=990000,
                    blocks=990001, headers=990001, time=100000)
        core_rpc.check_chain(info, 990000, 100000)
        for change in (dict(chain="signet"), dict(initialblockdownload=True), dict(time=92000),
                       dict(headers=990002), dict(pruneheight=990001), dict(blocks=989999, headers=989999)):
            with self.assertRaises(ValueError):
                core_rpc.check_chain(dict(info, **change), 990000, 100000)
        with patch.dict(os.environ, NOTIFY_SOCKET="/unused"), patch("core_rpc.socket.socket") as sock, \
                patch("core_rpc.time.time", return_value=100000), patch("core_rpc.time.sleep"), \
                patch("core_rpc.rpc", side_effect=[info, OSError("local RPC unavailable")]):
            with self.assertRaises(OSError):
                core_rpc.monitor(990000)
            sock.return_value.__enter__.return_value.sendall.assert_called_once_with(b"READY=1\nWATCHDOG=1")

    def test_local_core_dependencies(self):
        ready = (HERE / "scsv-core-ready@.service").read_text()
        self.assertIn("BindsTo=bitcoind.service", ready)
        self.assertIn("After=bitcoind.service", ready)
        self.assertIn("Type=notify", ready)
        self.assertIn("SupplementaryGroups=bitcoin", ready)
        lnd = (HERE / "lnd.conf.example").read_text()
        self.assertIn("bitcoind.rpchost=127.0.0.1:8332", lnd)
        self.assertIn("bitcoind.rpcpolling=true", lnd)
        with patch("core_rpc.subprocess.run") as run:
            run.return_value.stdout = b"{}"
            smoke.core("getblockchaininfo")
            cmd = run.call_args.args[0]
            self.assertIn("-rpcport=8332", cmd)
            self.assertIn("-rpccookiefile=/var/lib/bitcoind/.cookie", cmd)
            self.assertNotIn("-datadir=/var/lib/bitcoind", cmd)

    @unittest.skipUnless(os.getenv("PROVIDER_TEST_BINARY"), "set PROVIDER_TEST_BINARY for native config checks")
    def test_native_config_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            def network(text):
                path = Path(directory) / "candidate.toml"
                path.write_text(text)
                cmd = [os.environ["PROVIDER_TEST_BINARY"], "faucet", "--config", path, "network"]
                result = subprocess.run(cmd, capture_output=True, timeout=10)
                self.assertEqual(result.returncode, 0, "candidate rejected")
                return result.stdout.decode().strip()
            # Fixture-only public validator point.
            source = self.source.replace("5b"*32, "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            plan = dict(self.plan, network_id=network(source))
            for config in render.render(source, plan).values():
                self.assertEqual(network(config), plan["network_id"])

    def test_reorg_amount_and_settlement_checks(self):
        evidence = dict(release_sha="ab"*20, network_id=self.plan["network_id"], reveal=dict(height=10, txid="11"*32), payout=dict(height=11, txid="22"*32),
                        commit="33"*32, withdrawal="44"*32, received_sats=1800)
        payment = dict(status="SUCCEEDED", payment_hash=self.plan["payment_hash"],
                       payment_preimage="00"*32, fee_msat="5000", value_msat="100000")
        answers = {"11"*32: dict(vin=[dict(txid=evidence["commit"], txinwitness=["a", "b"])]),
                   "22"*32: dict(vout=[dict(value="0.00001800", scriptPubKey=dict(hex=self.plan["script"])),
                                        dict(scriptPubKey=dict(hex="6a20"+evidence["withdrawal"]))])}
        def rpc(method, *args):
            if method == "getblockchaininfo":
                return dict(chain="main", initialblockdownload=False)
            if method == "getblockhash":
                return "55"*32
            self.assertEqual(method, "getrawtransaction")
            return dict(dict(txid=args[0], blockhash=args[2], confirmations=1, in_active_chain=True),
                        **answers[args[0]])
        smoke.verify(self.plan, evidence, payment, rpc)
        for change in (dict(status="IN_FLIGHT"), dict(payment_preimage="01"*32), dict(fee_msat="10001")):
            with self.assertRaises(ValueError):
                smoke.verify(self.plan, evidence, {**payment, **change}, rpc)
        with self.assertRaises(ValueError):
            smoke.verify(self.plan, dict(evidence, received_sats=1900), payment, rpc)
        answers["11"*32]["in_active_chain"] = False
        with self.assertRaises(ValueError):
            smoke.verify(self.plan, evidence, payment, rpc)
