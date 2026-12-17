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
        self.assertIn('addr = "127.0.0.1:9560"', configs["bridge.toml"])
        self.assertIn('addr = "127.0.0.1:9575"', configs["lightning.toml"])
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

    def test_shared_core_only_for_rehearsals(self):
        rehearsal = render.render(self.source, self.plan)
        launch = self.launch()
        bridge = rehearsal["bridge.toml"]
        self.assertTrue(core_rpc.check_pair(bridge, rehearsal["lightning.toml"]))
        self.assertIn('url = "http://127.0.0.1:18334"', bridge)
        self.assertIn('cookie = "/etc/scsv-payout/bridge.rpc"', bridge)
        self.assertNotIn("/var/lib/bitcoind", bridge)
        self.assertFalse(core_rpc.check_pair(launch["bridge.toml"], launch["lightning.toml"]))
        self.assertIn('url = "http://127.0.0.1:8332"', launch["bridge.toml"])
        self.assertIn('cookie = "/var/lib/bitcoind/.cookie"', launch["bridge.toml"])
        with self.assertRaises(ValueError):
            core_rpc.check_pair(bridge, launch["lightning.toml"])
        for config in (bridge.replace("18334", "8332"), bridge.replace("127.0.0.1", "mainnet-private"),
                       bridge.replace("bridge.rpc", "other.rpc")):
            with self.assertRaises(ValueError):
                core_rpc.check_pair(config, rehearsal["lightning.toml"])
        with self.assertRaises(ValueError):
            core_rpc.check_pair(launch["bridge.toml"].replace("8332", "18334"), launch["lightning.toml"])

    def test_installer_selects_units_without_starting_services(self):
        # Exercise the installer with file copies confined to a disposable tree.
        for shared, configs in [(False, self.launch()), (True, render.render(self.source, self.plan))]:
            with self.subTest(shared=shared), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                units = root / "etc/systemd/system"
                units.mkdir(parents=True)
                (root / "usr/local/bin").mkdir(parents=True)
                for name, text in configs.items():
                    (root / name).write_text(text)
                script = (HERE / "install.sh").read_text()
                script = script.replace('$EUID', '0').replace('/etc/', f'{root}/etc/')
                script = script.replace('/usr/local/', f'{root}/usr/local/')
                script = re.sub(r'-o root -g (?:root|"scsv-\$role") ', '', script)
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
                bridge = (units / "scsv-bridge.service").read_text()
                lightning = (units / "scsv-lightning.service").read_text()
                for unit in (bridge, lightning):
                    self.assertEqual("BindsTo=scsv-core-ready.service" in unit, shared)
                self.assertEqual("Requires=bitcoind.service" in bridge, not shared)
                self.assertEqual("SupplementaryGroups=bitcoin" in bridge, not shared)
                self.assertEqual((units / "scsv-core-tunnel.service").exists(), shared)
                self.assertEqual((units / "scsv-core-ready.service").exists(), shared)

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
                patch("core_rpc.rpc", side_effect=[info, OSError("lost tunnel")]):
            with self.assertRaises(OSError):
                core_rpc.monitor(990000)
            sock.return_value.__enter__.return_value.sendall.assert_called_once_with(b"READY=1\nWATCHDOG=1")

    def test_tunnel_and_provider_dependencies(self):
        tunnel = (HERE / "scsv-core-tunnel.service").read_text()
        self.assertIn("-L 127.0.0.1:18334:127.0.0.1:8332", tunnel)
        self.assertIn("StrictHostKeyChecking=yes", tunnel)
        self.assertIn("ExitOnForwardFailure=yes", tunnel)
        ready = (HERE / "scsv-core-ready.service").read_text()
        self.assertIn("BindsTo=scsv-core-tunnel.service", ready)
        self.assertIn("Type=notify", ready)
        shared = (HERE / "shared.conf").read_text()
        self.assertIn("BindsTo=scsv-core-ready.service", shared)
        self.assertIn("After=scsv-core-ready.service", shared)
        self.assertIn("Restart=no", shared)
        lnd = (HERE / "lnd-rehearsal.conf.example").read_text()
        self.assertIn("bitcoind.rpchost=127.0.0.1:18334", lnd)
        self.assertIn("bitcoind.rpcpolling=true", lnd)
        with patch("core_rpc.subprocess.run") as run:
            run.return_value.stdout = b"{}"
            smoke.core("getblockchaininfo")
            cmd = run.call_args.args[0]
            self.assertIn("-rpcport=18334", cmd)
            self.assertIn("-rpccookiefile=/etc/scsv-payout/bridge.rpc", cmd)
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
