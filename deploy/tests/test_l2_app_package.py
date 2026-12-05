"""Start the actual server from the workflow's extracted L2 app archive."""
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import unittest

from deploy_test_support import ROOT, workflow_step


class L2AppPackage(unittest.TestCase):
    def test_extracted_app_starts_with_its_required_local_modules(self):
        node = shutil.which('node')
        self.assertIsNotNone(node, 'Node.js is required for the L2 app package smoke test')
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = base / 'web'; source.mkdir()
            # Real runtime source and metadata; the browser bundle is irrelevant
            # to server module loading, so use a small static network document.
            (source / 'client/src').mkdir(parents=True)
            for name in ['server.js', 'create-handler.js', 'report-handler.js', 'derive-pool.js', 'derive-worker.js', 'ip-intel.js', 'ip-intel-update.mjs',
                         'client/src/argon2-key.js', 'client/src/report-format.js', 'package.json', 'package-lock.json']:
                shutil.copy2(ROOT / 'web' / name, source / name)
            (source / 'dist').mkdir()
            network = {'sequencing': 'validator', 'publisher': 'fixture-only'}
            (source / 'dist/network.json').write_text(json.dumps(network))
            # No npm install or network is needed. Only bare npm imports are
            # stand-ins; every repository-local module is resolved from the real
            # archive. These tests do not exercise ALTCHA's cryptography.
            modules = source / 'node_modules'; modules.mkdir()
            dotenv = modules / 'dotenv'; dotenv.mkdir()
            (dotenv / 'package.json').write_text(json.dumps({'type': 'module', 'exports': './index.js'}))
            (dotenv / 'index.js').write_text('export default { config() {} };\n')
            altcha = modules / 'altcha-lib'; altcha.mkdir()
            (altcha / 'package.json').write_text(json.dumps({'type': 'module', 'exports': {'.': './index.js'}}))
            (altcha / 'index.js').write_text('''export const createChallenge = () => { throw new Error('unexpected crypto operation'); };
export const randomInt = createChallenge;
export const verifySolution = createChallenge;
''')
            hashwasm = modules / 'hash-wasm'; hashwasm.mkdir()
            (hashwasm / 'package.json').write_text(json.dumps({'type': 'module', 'exports': './index.js'}))
            (hashwasm / 'index.js').write_text("export const argon2id = () => { throw new Error('unexpected crypto operation'); };\n")
            step = workflow_step('Build the web app for the validator-sequenced network', 'deploy-l2.yml')
            recipes = [line.strip() for line in step.splitlines()
                       if line.strip().startswith('tar ') and 'app-l2.tar.gz' in line]
            self.assertEqual(len(recipes), 1, 'expected one L2 runtime archive recipe')
            subprocess.run(['bash', '-e', '-c', recipes[0]], cwd=source, check=True,
                           capture_output=True, text=True)
            extracted = base / 'extracted'; extracted.mkdir()
            subprocess.run(['tar', 'xzf', str(base / 'app-l2.tar.gz'), '-C', str(extracted)],
                           check=True, capture_output=True, text=True)
            stdout_path, stderr_path = base / 'stdout', base / 'stderr'
            with stdout_path.open('w') as stdout, stderr_path.open('w') as stderr:
                env = {**os.environ, 'HOST': '127.0.0.1', 'PORT': '0',
                       'METRICS_FILE': str(base / 'metrics.json')}
                for name in ['FAUCET_WELCOME_URL', 'NODE_OPTIONS', 'NODE_PATH']:
                    env.pop(name, None)
                process = subprocess.Popen([node, 'server.js'], cwd=extracted, env=env,
                                           stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr)
                try:
                    deadline = time.monotonic() + 10
                    listening = None
                    while time.monotonic() < deadline:
                        listening = re.search(r'Listening on http://localhost:(\d+)', stdout_path.read_text())
                        if listening or process.poll() is not None:
                            break
                        time.sleep(0.02)
                    self.assertIsNotNone(listening, 'packaged server did not start:\n' + stderr_path.read_text())
                    for path, expected in [('/network.json', network), ('/welcome-retry', {'enabled': False}),
                                           ('/report', {'enabled': False, 'contact': False})]:
                        connection = http.client.HTTPConnection('127.0.0.1', int(listening[1]), timeout=5)
                        try:
                            connection.request('GET', path)
                            response = connection.getresponse()
                            self.assertEqual(response.status, 200, path)
                            self.assertEqual(json.loads(response.read()), expected, path)
                        finally:
                            connection.close()
                finally:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill(); process.wait(timeout=5)
