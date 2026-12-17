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

HERE = Path(__file__).resolve().parents[1] / "payout-host"
sys.path.insert(0, str(HERE))
import render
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
