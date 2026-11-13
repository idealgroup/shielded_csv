"""Exercise the runner handshake with mocked SSH and curl, never a real host."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
CLIENT = ROOT / "deploy/caddy-transaction-client.py"

SSH = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
state = pathlib.Path(os.environ['CLIENT_STATE'])
mode = os.environ.get('SSH_MODE', 'normal')
if mode == 'exit':
    sys.exit(0)
if mode == 'eof':
    os.close(1)
    state.write_text(json.dumps({'decision': sys.stdin.read(), 'remote': sys.argv[-1]}))
    sys.exit(0)
if mode == 'broken-pipe':
    os.close(0)
print('GLASS_CADDY_READY', flush=True)
if mode == 'broken-pipe':
    sys.exit(0)
decision = sys.stdin.readline().strip()
state.write_text(json.dumps({'decision': decision, 'remote': sys.argv[-1]}))
# The real host rolls back on reject and returns failure. A separate test
# makes SSH misreport success so the client cannot rely on that alone.
sys.exit(0 if decision == 'accept' or os.environ.get('SSH_IGNORE_REJECT') else 1)
'''

CURL = r'''#!/usr/bin/env python3
import json, os, pathlib, signal, sys
if os.environ.get('INTERRUPT_CLIENT'):
    os.kill(os.getppid(), signal.SIGINT)
pathlib.Path(os.environ['CURL_STATE']).write_text(json.dumps(sys.argv[1:]))
sys.exit(1 if os.environ.get('FAIL_OUTSIDE') else 0)
'''


class CaddyClient(unittest.TestCase):
    def run_client(self, base, **env):
        executable_dir = base / 'bin'
        executable_dir.mkdir()
        for name, source in [('ssh', SSH), ('curl', CURL)]:
            executable = executable_dir / name
            executable.write_text(source)
            executable.chmod(0o755)
        state = base / 'state.json'
        curl_state = base / 'curl.json'
        result = subprocess.run(
            [sys.executable, str(CLIENT), str(base / 'ssh-config'), str(base / "stage with 'quote"),
             '2.11.1', 'fixture', 'https://example.test'],
            env={**os.environ, 'PATH': str(executable_dir) + ':' + os.environ['PATH'],
                 'CLIENT_STATE': str(state), 'CURL_STATE': str(curl_state), **env},
            capture_output=True, text=True, timeout=20,
        )
        return result, json.loads(state.read_text()) if state.exists() else {}, curl_state

    def test_outside_success_accepts_host_transaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, state, curl_state = self.run_client(Path(tmp))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(state['decision'], 'accept')
            self.assertIn('mv -f "$temporary_helper" /usr/local/sbin/glasscoins-caddy-transaction', state['remote'])
            self.assertEqual(json.loads(curl_state.read_text())[-1], 'https://example.test/network.json')
            self.assertNotIn('/vrpc/', curl_state.read_text())

    def test_outside_failure_rejects_and_waits_for_host(self):
        for host_ignores_reject in ['', '1']:
            with self.subTest(host_ignores_reject=host_ignores_reject), tempfile.TemporaryDirectory() as tmp:
                result, state, _ = self.run_client(Path(tmp), FAIL_OUTSIDE='1', SSH_IGNORE_REJECT=host_ignores_reject)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(state['decision'], 'reject')

    def test_missing_ready_cannot_be_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, _, curl_state = self.run_client(Path(tmp), SSH_MODE='exit')
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(curl_state.exists())

    def test_unexpected_stdout_eof_closes_host_stdin(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, state, _ = self.run_client(Path(tmp), SSH_MODE='eof')
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(state['decision'], '')

    def test_host_closing_stdin_before_acceptance_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, _, _ = self.run_client(Path(tmp), SSH_MODE='broken-pipe')
            self.assertNotEqual(result.returncode, 0)

    def test_interrupted_runner_closes_stdin_and_waits_for_host(self):
        with tempfile.TemporaryDirectory() as tmp:
            result, state, _ = self.run_client(Path(tmp), INTERRUPT_CLIENT='1')
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(state['decision'], '')

    def test_decision_hands_stdout_to_bounded_wait(self):
        spec = importlib.util.spec_from_file_location('caddy_transaction_client', CLIENT)
        client = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(client)

        class HostOutput:
            ready_sent = False

            def __iter__(self):
                return self

            def __next__(self):
                if self.ready_sent:
                    raise AssertionError('client kept reading stdout instead of entering bounded wait')
                self.ready_sent = True
                return 'GLASS_CADDY_READY\n'

        class HostInput:
            decision = ''
            closed = False

            def write(self, value):
                self.decision += value

            def flush(self):
                pass

            def close(self):
                self.closed = True

        class HostProcess:
            stdin = HostInput()
            stdout = HostOutput()
            returncode = 0
            wait_timeout = None

            def communicate(self, timeout):
                self.wait_timeout = timeout
                return '', None

        process = HostProcess()
        host_input = process.stdin
        with mock.patch.object(client.subprocess, 'Popen', return_value=process), \
             mock.patch.object(client.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0)):
            result = client.main(['ssh-config', 'stage', '2.11.1', 'fixture', 'https://example.test'])
        self.assertEqual(result, 0)
        self.assertEqual(host_input.decision, 'accept\n')
        self.assertTrue(host_input.closed)
        self.assertEqual(process.wait_timeout, 180)
