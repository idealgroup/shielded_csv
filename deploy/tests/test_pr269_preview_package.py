"""Start the actual server from the package prepare.py makes for the PR 269 preview."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from urllib.request import urlopen

from deploy_test_support import ROOT

PREVIEW = ROOT / 'deploy/pr269-preview'

class Pr269PreviewPackage(unittest.TestCase):
    def test_packaged_preview_starts_with_its_required_local_modules(self):
        node = shutil.which('node')
        self.assertIsNotNone(node, 'Node.js is required for the preview package smoke test')
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            # Every server source file is there for the packager to take or
            # leave. The browser assets here are the network and key directory.
            source = base / 'web'
            shutil.copytree(ROOT / 'web', source, ignore=shutil.ignore_patterns(
                'node_modules', 'dist', 'tests', 'pkg', '.env*'))
            (source / 'dist').mkdir()
            shutil.copy2(PREVIEW / 'network.json', source / 'dist/network.json')
            package = base / 'package'
            family = json.loads((source / 'dist/network.json').read_text())['morps_key']
            keys = source / 'dist/morps-keys.bin'
            # Stand in for the native CLI that reads a key directory's family.
            glass = base / 'glass'
            glass.write_text('#!/usr/bin/env python3\nimport os, pathlib, sys\n'
                             'if sys.argv[1:] == ["wallet", "mint", "--help"]:\n'
                             '    sys.exit(0 if os.getenv("PREVIEW_FIXTURE_HAS_MINT") else 2)\n'
                             'assert sys.argv[1:3] == ["morps", "key"]\n'
                             'print(pathlib.Path(sys.argv[3]).read_text())\n')
            glass.chmod(0o755)
            preview = base / 'preview-ln'
            preview.write_text('#!/bin/sh\necho preview-ln 0.1.0\n')
            preview.chmod(0o755)
            release = '/opt/glass-gift-preview/release-test'
            prepare = [sys.executable, str(PREVIEW / 'prepare.py'), '--glass', str(glass), '--preview-ln', str(preview),
                       str(source), str(package), release]
            self.assertIn("validator's 49-byte public service key", subprocess.run(prepare, capture_output=True, text=True).stderr)
            network_file = source / 'dist/network.json'
            network = json.loads(network_file.read_text())
            network['validator'] = 'b0' * 49
            network_file.write_text(json.dumps(network))
            self.assertIn('missing dist/morps-keys.bin',
                          subprocess.run(prepare, capture_output=True, text=True).stderr)
            keys.write_text('0' * 64)
            self.assertIn('must match the preview', subprocess.run(prepare, capture_output=True, text=True).stderr)
            keys.write_text(family)
            test_cli = subprocess.run(prepare, capture_output=True, text=True,
                                      env={**os.environ, 'PREVIEW_FIXTURE_HAS_MINT': '1'})
            self.assertNotEqual(test_cli.returncode, 0)
            self.assertIn('build the release glass binary separately', test_cli.stderr)
            wrong = [str(glass) if arg == str(preview) else arg for arg in prepare]
            self.assertIn('standalone preview-ln', subprocess.run(wrong, capture_output=True, text=True).stderr)
            subprocess.run(prepare, check=True, capture_output=True, text=True)
            self.assertEqual((package / 'preview-ln').read_bytes(), preview.read_bytes())
            self.assertTrue(os.access(package / 'preview-ln', os.X_OK))
            self.assertEqual((package / 'glass').read_bytes(), glass.read_bytes())
            self.assertTrue(os.access(package / 'glass', os.X_OK))
            for config in ['node.toml', 'courier.toml']:
                settings = (package / config).read_text().splitlines()
                self.assertIn(f'service_key = "{network["validator"]}"', settings)
                self.assertIn(f'morps_key = "{family}"', settings)
                self.assertIn(f'morps_keys = "{release}/dist/morps-keys.bin"', settings)
            # The host installs the dependencies; stand-ins that load suffice.
            modules = package / 'node_modules'
            for name, body in [
                ('dotenv', 'export default { config() {} };\n'),
                ('altcha-lib', 'export const createChallenge = () => { throw new Error("unexpected"); };\n'
                               'export const randomInt = createChallenge;\nexport const verifySolution = createChallenge;\n'),
                ('hash-wasm', 'export const argon2id = () => { throw new Error("unexpected"); };\n'),
            ]:
                (modules / name).mkdir(parents=True)
                (modules / name / 'package.json').write_text(json.dumps({'type': 'module', 'exports': './index.js'}))
                (modules / name / 'index.js').write_text(body)
            stdout_path, stderr_path = base / 'stdout', base / 'stderr'
            with stdout_path.open('w') as stdout, stderr_path.open('w') as stderr:
                env = {**os.environ, 'HOST': '127.0.0.1', 'PORT': '0', 'METRICS_FILE': str(base / 'metrics.json')}
                for name in ['FAUCET_WELCOME_URL', 'NODE_OPTIONS', 'NODE_PATH']:
                    env.pop(name, None)
                process = subprocess.Popen([node, 'server.js'], cwd=package, env=env,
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
                    with urlopen(f'http://127.0.0.1:{listening[1]}/morps-keys.bin', timeout=5) as response:
                        self.assertEqual(response.read(), keys.read_bytes())
                finally:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill(); process.wait(timeout=5)


if __name__ == '__main__':
    unittest.main()
