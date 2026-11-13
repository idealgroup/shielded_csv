"""Exercise readiness failure and identity correction with real startup SQLite."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

from test_l2_uncommitted import initialize_startup

ROOT = Path(__file__).resolve().parents[2]
CONFIG = (ROOT / 'deploy/glass_coins_l2.toml').read_text()
# Use the node's actual empty index schema, rather than an arbitrary sentinel file.
INDEX_SOURCE = (ROOT / 'crates/node/src/publisher/index.rs').read_text()
INDEX_SCHEMA = INDEX_SOURCE.split('io(tx.execute_batch("', 1)[1].split('"))?;', 1)[0]

COMMAND = '''#!/usr/bin/env python3
import json, os, pathlib, shutil, sys
name=pathlib.Path(sys.argv[0]).name
args=sys.argv[1:]
state_path=pathlib.Path(os.environ['TEST_STATE'])
state=json.loads(state_path.read_text())
state['calls'].append([name,*args])
code=0
if name=='install':
    if '-d' in args:
        pathlib.Path(args[-1]).mkdir(parents=True,exist_ok=True)
    else:
        shutil.copy2(args[-2],args[-1])
elif name=='systemctl':
    if args[0]=='is-active': code=0 if state['running'] else 3
    elif args[0]=='show': print('0')
    elif args[0]=='stop':
        state['running']=False
        if os.environ.get('SIGN_ON_STOP'):
            (pathlib.Path(os.environ['TEST_NODE'])/'archive/bundles.jsonl').write_text('signed block')
    elif args[0] in ['start','restart']: state['running']=True
state_path.write_text(json.dumps(state))
sys.exit(code)
'''


class ConfigTransaction(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.stage = self.base / 'stage'; self.stage.mkdir()
        self.config = self.base / 'config'; self.config.mkdir()
        self.node = self.base / 'node'; self.node.mkdir()
        self.commands = self.base / 'bin'; self.commands.mkdir()
        self.state = self.base / 'state.json'
        self.state.write_text(json.dumps({'calls': [], 'running': False}))
        for name in ['install', 'systemctl']:
            path = self.commands / name
            path.write_text(COMMAND); path.chmod(0o755)
        for name in ['verify-l2-network.py', 'check-l2-uncommitted.py', 'restart-l2-node.sh']:
            shutil.copy2(ROOT / 'deploy' / name, self.stage / name)
        (self.stage / 'wait-l2-ready.sh').write_text('''python3 - <<'PYINIT'
import os,pathlib,sqlite3
archive=pathlib.Path(os.environ['TEST_NODE'])/'archive'
archive.mkdir(parents=True,exist_ok=True)
path=archive/'publisher-index.sqlite'
if not path.exists():
    with sqlite3.connect(path) as db:
        db.executescript(SCHEMA)
        db.execute('PRAGMA user_version=3')
PYINIT
[ "$READY" = 1 ]
'''.replace('SCHEMA', repr(INDEX_SCHEMA)))
        (self.stage / 'glass_coins_l2.toml').write_text(CONFIG)
        (self.stage / 'node-l2.env').write_text('fixture-only-key')
        self.env = {**os.environ, 'PATH': f'{self.commands}:{os.environ["PATH"]}',
                    'TEST_STATE': str(self.state), 'TEST_NODE': str(self.node), 'READY': '0'}

    def run_install(self, **env):
        return subprocess.run(['bash', str(ROOT / 'deploy/install-l2-node-config.sh'),
                               str(self.stage), str(self.config), str(self.node)],
                              env={**self.env, **env}, capture_output=True, text=True, timeout=20)

    def calls(self):
        return json.loads(self.state.read_text())['calls']

    def assert_running(self):
        self.assertTrue(json.loads(self.state.read_text())['running'])

    def test_failed_readiness_keeps_established_network_running(self):
        (self.config / 'glass_coins_l2.toml').write_text(CONFIG)
        (self.config / 'node-l2.env').write_text('original fixture-only-key')
        archive = self.node / 'archive'; archive.mkdir()
        (archive / 'bundles.jsonl').write_bytes(b'signed block')
        failed = self.run_install()
        self.assertNotEqual(failed.returncode, 0)
        self.assert_running()
        self.assertNotIn(['systemctl', 'stop', 'glasscoins-node-l2'], self.calls())
        self.assertEqual((archive / 'bundles.jsonl').read_bytes(), b'signed block')
        self.assertTrue((self.config / 'l2-config-pending').exists())
        # A matching retry remains possible, including nonidentity corrections.
        updated = CONFIG.replace('interval = 5', 'interval = 6')
        (self.stage / 'glass_coins_l2.toml').write_text(updated)
        retry = self.run_install(READY='1')
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), updated)
        self.assertFalse((self.config / 'l2-config-pending').exists())

    def test_failed_first_origin_can_be_corrected_with_initialized_index(self):
        failed = self.run_install()
        self.assertNotEqual(failed.returncode, 0)
        self.assert_running()
        index = self.node / 'archive/publisher-index.sqlite'
        self.assertGreater(index.stat().st_size, 0)
        original_index = index.read_bytes()
        updated = CONFIG.replace('scan_start_height = 0', 'scan_start_height = 123')
        (self.stage / 'glass_coins_l2.toml').write_text(updated)
        retry = self.run_install(READY='1')
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assert_running()
        self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), updated)
        self.assertFalse((self.config / 'l2-config-pending').exists())
        backups = list(self.base.glob('node.bak-*'))
        self.assertEqual(len(backups), 1)
        self.assertEqual((backups[0] / 'archive/publisher-index.sqlite').read_bytes(), original_index)
        self.assertIn(['systemctl', 'stop', 'glasscoins-node-l2'], self.calls())

    def test_failed_first_public_key_can_be_corrected(self):
        (self.stage / 'glass_coins_l2.toml').write_text(CONFIG.replace('L2_PUBLISHER_PUBKEY', 'mistyped public key'))
        self.assertNotEqual(self.run_install().returncode, 0)
        (self.stage / 'glass_coins_l2.toml').write_text(CONFIG)
        retry = self.run_install(READY='1')
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), CONFIG)
        self.assert_running()

    def test_first_origin_can_be_corrected_after_genesis_scan_checkpoint(self):
        self.assertNotEqual(self.run_install().returncode, 0)
        (self.node / 'archive/publisher-index.sqlite').unlink()
        initialize_startup(self.node)
        (self.stage / 'glass_coins_l2.toml').write_text(CONFIG.replace('scan_start_height = 0', 'scan_start_height = 123'))
        retry = self.run_install(READY='1')
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assert_running()
        backups = list(self.base.glob('node.bak-*'))
        self.assertEqual(len(backups), 1)
        self.assertTrue((backups[0] / 'archive/state.bin').exists())

    def test_first_attempt_with_signed_or_queued_state_cannot_change_identity(self):
        for name in ['bundles.jsonl', 'queue.bin', 'queue.bin.tmp']:
            with self.subTest(name=name):
                failed = self.run_install()
                self.assertNotEqual(failed.returncode, 0)
                signed = self.node / 'archive' / name
                signed.write_bytes(b'signed state')
                (self.stage / 'glass_coins_l2.toml').write_text(CONFIG.replace('scan_start_height = 0', 'scan_start_height = 123'))
                before = len(self.calls())
                refused = self.run_install(READY='1')
                self.assertNotEqual(refused.returncode, 0)
                self.assert_running()
                self.assertNotIn(['systemctl', 'stop', 'glasscoins-node-l2'], self.calls()[before:])
                self.assertEqual(signed.read_bytes(), b'signed state')
                self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), CONFIG)
                signed.unlink()
                (self.stage / 'glass_coins_l2.toml').write_text(CONFIG)

    def test_signed_state_race_restarts_original_process_and_retains_data(self):
        self.assertNotEqual(self.run_install().returncode, 0)
        (self.stage / 'glass_coins_l2.toml').write_text(CONFIG.replace('scan_start_height = 0', 'scan_start_height = 123'))
        refused = self.run_install(READY='1', SIGN_ON_STOP='1')
        self.assertNotEqual(refused.returncode, 0)
        self.assert_running()
        self.assertIn(['systemctl', 'start', 'glasscoins-node-l2'], self.calls())
        self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), CONFIG)
        self.assertEqual((self.node / 'archive/bundles.jsonl').read_text(), 'signed block')
        self.assertEqual(list(self.base.glob('node.bak-*')), [])

    def test_interrupted_first_attempt_without_installed_config_can_retry(self):
        (self.config / 'l2-config-pending').mkdir()
        retry = self.run_install(READY='1')
        self.assertEqual(retry.returncode, 0, retry.stderr)
        self.assertEqual((self.config / 'glass_coins_l2.toml').read_text(), CONFIG)
        self.assert_running()
