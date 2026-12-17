"""Bind runner acceptance to the origin stored by the real host transaction."""
import json
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest

import test_caddy
from deploy_test_support import MOCK, ROOT


class CaddyOrigin(unittest.TestCase):
    def pending(self, base, requested_origin):
        fixture = test_caddy.Caddy()
        self.addCleanup(fixture.doCleanups)
        host, stage, snapshot, step, _ = fixture.fixture(base, admin=False)
        # Leave complete candidate files behind, then model a successful runtime
        # attempt whose outside decision was lost with the original connection.
        interrupted = host.run(step, KILL_AFTER_VALIDATE='1')
        self.assertNotEqual(interrupted.returncode, 0)
        manifest = (snapshot / 'manifest').read_text().splitlines()
        manifest[2] = 'pending'
        manifest[7] = '2' * 32
        (snapshot / 'manifest').write_text('\n'.join(manifest) + '\n')
        state = host.read()
        state.update(calls=[], caddy_runtime_config='new config', caddy_invocation='2' * 32)
        host.state.write_text(json.dumps(state))
        step.write_text(step.read_text().replace('https://example.test', requested_origin))

        # SSH is only a transport stub. It runs the checked-in host helper with
        # the fixture paths, retaining the real READY/accept/reject exchange.
        (host.bin / 'ssh').write_text('''#!/usr/bin/env python3
import os
os.environ['INSIDE_HOST'] = '1'
os.execvp('bash', ['bash', os.environ['CADDY_ORIGIN_HOST_STEP']])
''')
        (host.bin / 'ssh').chmod(0o755)
        observation = base / 'outside.json'
        outside = '''#!/usr/bin/env python3
import json, os, pathlib, sys
if not os.environ.get('INSIDE_HOST'):
    manifest = pathlib.Path(os.environ['CADDY_ROLLBACK_DIR']) / 'manifest'
    pathlib.Path(os.environ['CADDY_ORIGIN_OUTSIDE']).write_text(json.dumps({
        'url': sys.argv[-1], 'phase': manifest.read_text().splitlines()[2],
    }))
    old_origin_failed = os.environ.get('FAIL_OLD_OUTSIDE') == '1' and sys.argv[-1] == 'https://example.test/network.json'
    sys.exit(1 if old_origin_failed else 0)
'''
        (host.bin / 'curl').write_text(outside + MOCK.split('\n', 1)[1])
        return host, stage, snapshot, step, observation

    def run_client(self, host, stage, step, observation, origin, *, fail_old_outside=False):
        return subprocess.run([
            sys.executable, str(ROOT / 'deploy/caddy-transaction-client.py'),
            str(stage.parent / 'ssh-config'), str(stage), '2.11.1', 'fixture', origin,
        ], env={
            **host.env, 'CADDY_ORIGIN_HOST_STEP': str(step),
            'CADDY_ORIGIN_OUTSIDE': str(observation),
            'FAIL_OLD_OUTSIDE': '1' if fail_old_outside else '0',
        }, capture_output=True, text=True, timeout=60)

    def test_different_origin_is_refused_before_any_outside_acceptance(self):
        # In particular, a working new origin must not hide an unreachable old
        # origin. The old record is kept without probing or accepting either.
        for fail_old_outside in [False, True]:
            with self.subTest(fail_old_outside=fail_old_outside), tempfile.TemporaryDirectory() as tmp:
                host, stage, snapshot, step, observation = self.pending(Path(tmp), 'https://new-origin.test')
                saved = {path.name: path.read_bytes() for path in snapshot.iterdir()}
                installed = {name: Path(host.env[name]).read_bytes() for name in ['CADDY_BIN', 'CADDY_UNIT', 'CADDY_CONFIG']}
                before = host.read()
                result = self.run_client(host, stage, step, observation, 'https://new-origin.test', fail_old_outside=fail_old_outside)
                self.assertEqual(result.returncode, 75, result.stderr)
                self.assertNotIn('SHIELDED_CSV_CADDY_READY', result.stdout)
                self.assertFalse(observation.exists(), 'the runner must not accept the new origin for the old record')
                self.assertTrue(snapshot.exists())
                self.assertEqual({path.name: path.read_bytes() for path in snapshot.iterdir()}, saved)
                self.assertEqual({name: Path(host.env[name]).read_bytes() for name in installed}, installed)
                after = host.read()
                self.assertEqual(after['caddy_runtime_config'], before['caddy_runtime_config'])
                self.assertEqual(after['caddy_invocation'], before['caddy_invocation'])
                self.assertEqual(after['caddy_active'], before['caddy_active'])
                self.assertFalse(any(call[0] in ['curl', 'systemctl'] for call in after['calls']))

    def test_matching_origin_still_requires_outside_acceptance(self):
        with tempfile.TemporaryDirectory() as tmp:
            host, stage, snapshot, step, observation = self.pending(Path(tmp), 'https://example.test')
            result = self.run_client(host, stage, step, observation, 'https://example.test')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('SHIELDED_CSV_CADDY_READY', result.stdout)
            self.assertEqual(json.loads(observation.read_text()), {
                'url': 'https://example.test/network.json', 'phase': 'pending',
            })
            self.assertEqual([call[-1] for call in host.read()['calls'] if call[0] == 'curl'], ['https://example.test/network.json'])
            self.assertFalse(snapshot.exists())
            self.assertEqual(host.read()['caddy_runtime_config'], 'new config')
            self.assertFalse(any(call[0] == 'systemctl' and call[1] in ['start', 'stop', 'restart', 'reload'] for call in host.read()['calls']))
