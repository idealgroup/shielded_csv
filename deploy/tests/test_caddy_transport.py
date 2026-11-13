"""Recovery must finish even when the SSH stdout/stderr readers disappear."""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import unittest

import test_caddy
from deploy_test_support import ROOT


VALIDATOR = '''#!/usr/bin/env python3
import os, pathlib, signal, sys
# Caddy validate is a Go CLI: unlike caddy run, it does not install the
# SIGPIPE-ignore handler. Model that default for both SSH output channels.
signal.signal(signal.SIGPIPE, signal.SIG_DFL)
if sys.argv[1] == 'version':
    print('vVERSION fixture', flush=True)
elif sys.argv[1] == 'validate':
    config = pathlib.Path(sys.argv[3]).read_text()
    if config == 'old config' and os.environ.get('FAIL_OLD_VALIDATE'):
        print('invalid restored fixture', file=sys.stderr, flush=True)
        sys.exit(1)
    print('Valid configuration', flush=True)
    print('validator output for ' + config, file=sys.stderr, flush=True)
'''


class CaddyTransport(unittest.TestCase):
    def fixture(self, base):
        fixture = test_caddy.Caddy()
        self.addCleanup(fixture.doCleanups)
        host, _, snapshot, step, originals = fixture.fixture(base, admin=False)
        for name, version in [('CADDY_BIN', '2.11.0'), ('CADDY_NEXT_BINARY', '2.11.1')]:
            Path(host.env[name]).write_text(VALIDATOR.replace('VERSION', version))
        originals['binary'] = Path(host.env['CADDY_BIN']).read_bytes()
        log = base / 'recovery.log'
        host.env['CADDY_RECOVERY_LOG'] = str(log)

        # Persist the failed candidate state before notifying the parent. The
        # parent can then close the simulated SSH channels before allowing that
        # systemctl command to return and trigger the actual rollback helper.
        systemctl = host.bin / 'systemctl'
        source = systemctl.read_text()
        # Hook the final state flush, not the inactive-reload guard's inline
        # flush-and-exit. The barrier belongs only to failed start/restart.
        saved_state = 'p.write_text(json.dumps(s))\n'
        self.assertEqual(source.count(saved_state), 1)
        systemctl.write_text(source.replace(saved_state, '''p.write_text(json.dumps(s))
if name == 'systemctl' and args[0] in ['start', 'restart'] and code != 0:
    import time
    pathlib.Path(os.environ['TRANSPORT_FAILED_MARKER']).touch()
    while not pathlib.Path(os.environ['TRANSPORT_CLOSED_ACK']).exists():
        time.sleep(0.01)
'''))
        return fixture, host, snapshot, step, originals, log

    def disconnected_failure(self, host, snapshot, step, channels, *, invalid_old=False):
        marker = step.parent / 'candidate-failed'
        acknowledgement = step.parent / 'transport-closed'
        process = subprocess.Popen(
            ['bash', str(step)], env={
                **host.env, 'FAIL_NEW_ACTIVATION': '1',
                'FAIL_OLD_VALIDATE': '1' if invalid_old else '',
                'TRANSPORT_FAILED_MARKER': str(marker),
                'TRANSPORT_CLOSED_ACK': str(acknowledgement),
            }, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 20
            while not marker.exists() and time.monotonic() < deadline and process.poll() is None:
                time.sleep(0.01)
            self.assertTrue(marker.exists(), 'candidate activation did not reach the failure barrier')
            self.assertEqual((snapshot / 'manifest').read_text().splitlines()[2], 'restart')
            self.assertFalse(host.read()['caddy_active'])
            for channel in channels:
                getattr(process, channel).close()
                setattr(process, channel, None)
            process.stdin.close()
            process.stdin = None
            acknowledgement.touch()
            stdout, stderr = process.communicate(timeout=40)
            return subprocess.CompletedProcess(process.args, process.returncode, stdout or '', stderr or '')
        finally:
            acknowledgement.touch()
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.communicate(timeout=5)

    def test_closed_ssh_output_does_not_prevent_valid_restoration(self):
        for channels in [('stdout',), ('stderr',), ('stdout', 'stderr')]:
            with self.subTest(channels=channels), tempfile.TemporaryDirectory() as tmp:
                fixture, host, snapshot, step, originals, log = self.fixture(Path(tmp))
                result = self.disconnected_failure(host, snapshot, step, channels)
                self.assertNotEqual(result.returncode, 0)
                fixture.originals(host, originals)
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'], 'old config')
                self.assertFalse(snapshot.exists())
                self.assertEqual([action for action in fixture.actions(host) if action in ['start', 'restart']], ['restart', 'start'])
                self.assertIn('Valid configuration', log.read_text())
                self.assertIn('validator output for old config', log.read_text())
                self.assertEqual(log.stat().st_mode & 0o777, 0o600)

    def test_invalid_old_config_still_retains_record_after_disconnect(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, host, snapshot, step, originals, log = self.fixture(Path(tmp))
            result = self.disconnected_failure(host, snapshot, step, ('stdout', 'stderr'), invalid_old=True)
            self.assertNotEqual(result.returncode, 0)
            fixture.originals(host, originals)
            self.assertFalse(host.read()['caddy_active'])
            self.assertEqual((snapshot / 'manifest').read_text().splitlines()[2], 'rollback')
            self.assertEqual([action for action in fixture.actions(host) if action in ['start', 'restart']], ['restart'])
            self.assertIn('invalid restored fixture', log.read_text())

            # A live connection still receives the retained local diagnostics;
            # disconnect safety must not silently discard manual-recovery errors.
            failed = host.run(ROOT / 'deploy/caddy-transaction.sh', 'recover', FAIL_OLD_VALIDATE='1')
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn('invalid restored fixture', failed.stderr)
            self.assertIn('retained recovery snapshot', failed.stderr)
            self.assertIn(log.read_text(), failed.stderr)
            self.assertTrue(snapshot.exists())
            self.assertFalse(host.read()['caddy_active'])

            # A new connection can recover the retained generation after its
            # validation problem has been resolved; transport safety does not
            # allow an invalid configuration to bypass validation.
            recovered = host.run(ROOT / 'deploy/caddy-transaction.sh', 'recover')
            self.assertEqual(recovered.returncode, 0, recovered.stderr)
            fixture.originals(host, originals)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'], 'old config')
            self.assertFalse(snapshot.exists())
            self.assertIn('validator output for old config', log.read_text())

    def test_unopenable_log_does_not_prevent_restoration_after_disconnect(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            fixture, host, snapshot, step, originals, _ = self.fixture(base)
            not_a_directory = base / 'not-a-directory'
            not_a_directory.write_text('fixture')
            host.env['CADDY_RECOVERY_LOG'] = str(not_a_directory / 'recovery.log')
            result = self.disconnected_failure(host, snapshot, step, ('stdout', 'stderr'))
            self.assertNotEqual(result.returncode, 0)
            fixture.originals(host, originals)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'], 'old config')
            self.assertFalse(snapshot.exists())
            self.assertEqual(not_a_directory.read_text(), 'fixture')
