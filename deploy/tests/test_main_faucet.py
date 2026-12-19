"""Main's optional social login must not disable its automatic welcomes."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from deploy_test_support import ROOT

MAIN_INPUTS = ['web/client/network.json', 'deploy/Caddyfile', 'deploy/faucet.caddy',
               'deploy/glass_coins.toml', 'deploy/configure-main-faucet.py',
               'deploy/network-identity.py', 'deploy/node_config.py']


def copy_main_fixture(root):
    for name in MAIN_INPUTS:
        target = root / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / name, target)


def render_main(root, enabled, wallet_host='wallet.shieldedcsv.com', faucet_host='faucet.shieldedcsv.com'):
    return subprocess.run([sys.executable, str(root / 'deploy/configure-main-faucet.py'),
                           wallet_host, faucet_host, enabled], capture_output=True, text=True)


class MainFaucet(unittest.TestCase):
    def test_both_modes_keep_welcome_funding_and_the_stable_issuer(self):
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                copy_main_fixture(root)
                original = json.loads((root / 'web/client/network.json').read_text())
                result = render_main(root, enabled)
                self.assertEqual(result.returncode, 0, result.stderr)
                network_path = root / 'web/client/network.json'
                network = json.loads(network_path.read_text())
                origin = 'https://faucet.shieldedcsv.com' if enabled == 'true' else 'https://wallet.shieldedcsv.com'
                page = origin + ('/' if enabled == 'true' else '/faucet-page')
                self.assertEqual(network['faucet'], origin + '/faucet')
                self.assertEqual(network['faucet_page'], page)
                self.assertEqual(network['faucet_wallet_origin'], 'https://wallet.shieldedcsv.com')
                # The faucet page takes direct claims where its origin is not the wallet's.
                self.assertEqual(network['faucet'].startswith(network['faucet_wallet_origin'] + '/'), enabled == 'false')
                for key, value in original.items():
                    self.assertEqual(network[key], value, 'unrelated network settings must be retained')
                config = (root / 'deploy/glass_coins.toml').read_text()
                self.assertIn(f'url = "{origin}/faucet"', config)
                self.assertIn(f'app = "{page}"', config)
                self.assertIn('issuer = "https://DEPLOY_HOST/faucet"', config)
                self.assertIn('welcome_addr = "127.0.0.1:8141"', config)
                self.assertIn('data_dir = "/var/lib/glasscoins/faucet"', config)
                self.assertNotRegex(config, r'(?m)^\[faucet\.github\]$', 'only the gated workflow step appends providers')
                self.assertNotRegex(config, r'(?m)^\[faucet\.x\]$')
                caddy = (root / 'deploy/Caddyfile').read_text()
                self.assertIn('handle_path /faucet/*', caddy, 'wallet-origin welcome API remains available')
                self.assertIn('reverse_proxy 127.0.0.1:8140', caddy)
                self.assertNotIn('127.0.0.1:8141', caddy, 'the unchallenged welcome listener stays private')
                # Sign-in passes stay off on the main demo; its faucet host
                # routes the page's pass requests should they be turned on.
                self.assertNotRegex(config, r'(?m)^sign_in_pass = true$')
                if enabled == 'true':
                    self.assertRegex(caddy, r'@pass \{\s*method POST\s*path /sign-in-pass\s*\}\s*handle @pass \{\s*reverse_proxy 127\.0\.0\.1:3000\s*\}')
                self.assertEqual('https://faucet.shieldedcsv.com {' in caddy, enabled == 'true')
                self.assertNotIn('https://FAUCET_HOST', caddy)
                self.assertNotIn('FAUCET_APP_URL', config)
                # Exercise the real browser bootstrap decision: removing social
                # login must not switch new main wallets to browser demo minting.
                script = ('import {readFileSync} from "node:fs"; import {startingBalance} from '
                          + json.dumps((ROOT / 'web/client/src/demo.js').as_uri())
                          + '; console.log(startingBalance(JSON.parse(readFileSync(process.argv[1], "utf8"))));')
                browser = subprocess.run(['node', '--input-type=module', '-e', script, str(network_path)],
                                         capture_output=True, text=True)
                self.assertEqual(browser.returncode, 0, browser.stderr)
                self.assertEqual(browser.stdout.strip(), '0')
        app_unit = (ROOT / 'deploy/glasscoins-app.service').read_text()
        self.assertIn('Environment=FAUCET_WELCOME_URL=http://127.0.0.1:8141/welcome', app_unit)
        faucet_unit = (ROOT / 'deploy/glasscoins-faucet.service').read_text()
        self.assertIn('ExecStart=/usr/local/bin/glass faucet --config /etc/glasscoins/glass_coins.toml', faucet_unit)

    def test_invalid_modes_and_hosts_are_rejected_before_any_output_changes(self):
        cases = [('wallet.shieldedcsv.com', 'faucet.shieldedcsv.com', mode)
                 for mode in ['', 'False', '1', 'yes']]
        for bad in ['', 'https://wallet.shieldedcsv.com', 'wallet.shieldedcsv.com/path', 'wallet host']:
            cases.extend([(bad, 'faucet.shieldedcsv.com', 'false'), ('wallet.shieldedcsv.com', bad, 'true')])
        for wallet_host, faucet_host, mode in cases:
            with self.subTest(wallet_host=wallet_host, faucet_host=faucet_host, mode=mode), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                copy_main_fixture(root)
                before = {name: (root / name).read_bytes() for name in MAIN_INPUTS}
                result = render_main(root, mode, wallet_host, faucet_host)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual({name: (root / name).read_bytes() for name in MAIN_INPUTS}, before)


if __name__ == '__main__':
    unittest.main()
