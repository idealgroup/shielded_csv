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

from deploy_test_support import ROOT

PREVIEW = ROOT / 'deploy/pr269-preview'

class Pr269PreviewPackage(unittest.TestCase):
    def test_packaged_preview_starts_with_its_required_local_modules(self):
        node = shutil.which('node')
        self.assertIsNotNone(node, 'Node.js is required for the preview package smoke test')
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            # Every server source file is there for the packager to take or
            # leave; the browser bundle is only the network document.
            source = base / 'web'
            shutil.copytree(ROOT / 'web', source, ignore=shutil.ignore_patterns(
                'node_modules', 'dist', 'tests', 'pkg', '.env*'))
            (source / 'dist').mkdir()
            shutil.copy2(PREVIEW / 'network.json', source / 'dist/network.json')
            package = base / 'package'
            subprocess.run([sys.executable, str(PREVIEW / 'prepare.py'), str(source), str(package),
                            '/opt/shielded-csv-gift-preview/release-test'], check=True, capture_output=True, text=True)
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
                finally:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill(); process.wait(timeout=5)


if __name__ == '__main__':
    unittest.main()
