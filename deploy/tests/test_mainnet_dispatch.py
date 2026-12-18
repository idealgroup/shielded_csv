"""Run the deploy admission checks with a stub API and a locally built archive."""
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from deploy_test_support import ROOT, workflow_step

REPOSITORY_ID = 1179041667
ACTOR = 1042
SHA = 'a' * 40
REPO = {'id': REPOSITORY_ID, 'private': True}
RUN = {
    'id': 31, 'run_attempt': 1, 'event': 'workflow_dispatch', 'actor': {'id': ACTOR},
    'repository': REPO, 'head_repository': REPO, 'head_branch': 'main', 'head_sha': SHA,
    'workflow_id': 19, 'path': '.github/workflows/build-mainnet.yml@main', 'status': 'completed', 'conclusion': 'success',
}
ARTIFACT_RUN = {'id': 31, 'repository_id': REPOSITORY_ID, 'head_repository_id': REPOSITORY_ID,
                'head_sha': SHA, 'head_branch': 'main'}
ARTIFACT = {'id': 45, 'name': 'mainnet-31-1', 'expired': False, 'workflow_run': ARTIFACT_RUN}
API = r"""
gh() {
  case "$*" in
    "api repos/example/project/actions/workflows/build-mainnet.yml --jq .id") echo "19" ;;
    "api repos/example/project/actions/runs/31") echo "$RUN_JSON" ;;
    "api repos/example/project/actions/artifacts/45") echo "$ARTIFACT_JSON" ;;
    "api repos/example/project/git/ref/heads/main --jq .object.sha") echo "$TIP" ;;
    *) return 1 ;;
  esac
}
export -f gh
"""


def member(tar, name, data):
    info = tarfile.TarInfo(name)
    info.size = len(data)
    tar.addfile(info, io.BytesIO(data))


class MainnetDispatch(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.stage = Path(temp.name)
        helpers = self.stage / 'deploy/mainnet'
        helpers.mkdir(parents=True)
        shutil.copy(ROOT / 'deploy/mainnet/check-build.sh', helpers)

    def step(self, name, *, ok=False, **inputs):
        env = {
            'PATH': os.environ['PATH'], 'GITHUB_REPOSITORY': 'example/project', 'GITHUB_SHA': SHA,
            'RUNNER_TEMP': str(self.stage), 'GITHUB_ENV': str(self.stage / 'env'),
            'GITHUB_REPOSITORY_ID': str(REPOSITORY_ID), 'GITHUB_ACTOR_ID': str(ACTOR),
            'BUILD_RUN_ID': '31', 'ARTIFACT_ID': '45', 'FIRST_START': 'false',
            'INPUTS': str(self.stage), 'RELEASE_SHA256': '0' * 64, 'TIP': SHA,
            'RUN_JSON': json.dumps(RUN), 'ARTIFACT_JSON': json.dumps(ARTIFACT),
            'MAINNET_WALLET_HOST': 'wallet.example', 'MAINNET_FAUCET_HOST': 'faucet.example',
            'MAINNET_WITHDRAWALS': 'deferred', **inputs,
        }
        result = subprocess.run(['bash', '-c', API + workflow_step(name, 'deploy-mainnet.yml')],
                                cwd=self.stage, env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, ok, result.stderr)

    @unittest.skipUnless(shutil.which('jq'), 'metadata step requires jq')
    def test_only_successful_operator_build_and_bound_artifact(self):
        name = 'Verify the build and artifact provenance'
        self.step(name, ok=True)
        for change in [{'id': 77}, {'actor': {'id': 9}}, {'repository': {**REPO, 'id': 7}},
                       {'head_repository': {'id': 24}}, {'head_repository': {**REPO, 'private': False}},
                       {'repository': {**REPO, 'private': False}}, {'event': 'push'},
                       {'workflow_id': 20}, {'head_branch': 'dev'},
                       {'head_sha': 'b' * 40}, {'status': 'in_progress'}, {'conclusion': 'failure'},
                       {'run_attempt': 2}]:
            with self.subTest(run=change):
                self.step(name, RUN_JSON=json.dumps({**RUN, **change}))
        for change in [{'expired': True}, {'name': 'mainnet-31-2'}, {'id': 46},
                       *[{'workflow_run': {**ARTIFACT_RUN, key: value}}
                         for key, value in [('id', 42), ('head_sha', 'b' * 40), ('head_branch', 'dev'),
                                            ('repository_id', 15), ('head_repository_id', 16)]]]:
            with self.subTest(artifact=change):
                self.step(name, ARTIFACT_JSON=json.dumps({**ARTIFACT, **change}))
        for change in [{'BUILD_RUN_ID': '31/'}, {'ARTIFACT_ID': '45,46'},
                       {'RELEASE_SHA256': 'bad'}, {'FIRST_START': ''}]:
            with self.subTest(input=change):
                self.step(name, **change)

    def release(self, mode, withdrawals):
        stage = self.stage
        network = {'faucet': 'https://faucet.example/faucet', 'faucet_wallet_origin': 'https://wallet.example'}
        sidecars = {'network.json': json.dumps(network).encode(), 'morps-keys.bin': b'morps', 'network-id': b'network\n'}
        for filename, content in sidecars.items():
            (stage / filename).write_bytes(content)
        app = io.BytesIO()
        with tarfile.open(fileobj=app, mode='w:gz') as tar:
            for name in ('network.json', 'morps-keys.bin'):
                member(tar, 'dist/' + name, sidecars[name])
            member(tar, 'dist/sdk/manifest.json', b'{}')
        with tarfile.open(stage / 'release.tar', 'w') as tar:
            member(tar, 'release.id', f'{SHA} {mode}\n'.encode())
            member(tar, 'app.tar.gz', app.getvalue())
            member(tar, 'network-id', sidecars['network-id'])
            member(tar, 'site.caddy', f'# withdrawals={withdrawals}\n'.encode())
        return hashlib.sha256((stage / 'release.tar').read_bytes()).hexdigest()

    @unittest.skipUnless(shutil.which('sha256sum'), 'archive step requires sha256sum')
    def test_only_reviewed_archive_mode_and_origins(self):
        name = 'Match the reviewed archive and release identity'
        for mode, withdrawals in [('true', 'deferred'), ('false', 'deferred'), ('false', 'providers')]:
            inputs = {'RELEASE_SHA256': self.release(mode, withdrawals), 'FIRST_START': mode,
                      'MAINNET_WITHDRAWALS': withdrawals}
            self.step(name, ok=True, **inputs)
            for change in [{'RELEASE_SHA256': '0' * 64}, {'GITHUB_SHA': 'b' * 40},
                           {'FIRST_START': 'true' if mode == 'false' else 'false'},
                           {'MAINNET_WITHDRAWALS': 'providers' if withdrawals == 'deferred' else 'deferred'},
                           {'MAINNET_WITHDRAWALS': ''}, {'MAINNET_WITHDRAWALS': 'typo'},
                           {'MAINNET_WALLET_HOST': 'other.example'}, {'MAINNET_FAUCET_HOST': 'other.example'}]:
                with self.subTest(change=change, mode=mode, withdrawals=withdrawals):
                    self.step(name, **{**inputs, **change})
            for filename in ['network.json', 'network-id', 'morps-keys.bin']:
                file = self.stage / filename
                old = file.read_bytes()
                file.write_bytes(b'changed')
                self.step(name, **inputs)
                file.write_bytes(old)
        self.step(name, FIRST_START='true', MAINNET_WITHDRAWALS='providers',
                  RELEASE_SHA256=self.release('true', 'providers'))

    def test_stale_tip_refused_before_sender(self):
        name = 'Install one approved release and verify the public origins'
        # Any attempt to invoke the sender leaves a marker.
        sender = self.stage / 'deploy/mainnet/send-release.py'
        sender.write_text('open("sent", "w").close()')
        self.step('Verify the build and artifact provenance', ok=True)
        for change in [{'TIP': 'b' * 40}, {'RUN_JSON': json.dumps({**RUN, 'run_attempt': 2})},
                       {'ARTIFACT_JSON': json.dumps({**ARTIFACT, 'expired': True})}]:
            with self.subTest(change=change):
                self.step(name, **change)
                self.assertFalse((self.stage / 'sent').exists())
        self.step(name, ok=True)
        self.assertTrue((self.stage / 'sent').exists())


class CutoverChannel(unittest.TestCase):
    """Exercise the real sender against a local process standing in for SSH."""
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.stage = Path(temp.name)
        (self.stage / 'release.tar').write_bytes(b'\x00reviewed\xff')
        fake = self.stage / 'ssh'
        fake.write_text("""#!/usr/bin/env python3
import os, sys
from pathlib import Path
s = sys.stdin.buffer
root = Path(os.environ['INPUTS'])
assert sys.argv[1:] == ['-T', '-F', str(root / 'ssh/config'), 'deploy', 'install']
assert s.read(int(s.readline())) == (root / 'release.tar').read_bytes()
for line in os.environ['REPLIES'].split():
    print(line, flush=True)
    if line in ('cutover=pending', 'first=pending'):
        ack = s.readline()
        (root / 'ack').write_bytes(ack)
        if ack != b'accept\\n':
            sys.exit(1)
""")
        fake.chmod(0o755)
        spec = importlib.util.spec_from_file_location('sender', ROOT / 'deploy/mainnet/send-release.py')
        self.sender = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.sender)
        self.sender.PUBLIC_CHECK = self.stage / 'check.sh'
        self.sender.PUBLIC_CHECK.write_text('echo "$1" >> "$INPUTS/checks"\n'
                                            '[[ "$1" != "$FAIL" ]]\n')

    def invoke(self, first, withdrawals, replies, fail=''):
        with patch.dict(os.environ, {'PATH': str(self.stage) + ':' + os.environ['PATH'],
                                     'INPUTS': str(self.stage), 'REPLIES': replies, 'FAIL': fail}):
            return self.sender.install(self.stage, first, withdrawals)

    def test_each_install_runs_its_public_check(self):
        for first, withdrawals, phase, check in [(False, 'providers', 'activation', 'activation'),
                                                 (False, 'deferred', 'routine', 'routine')]:
            self.assertEqual(self.invoke(first, withdrawals, 'install=' + phase), phase)
            self.assertEqual((self.stage / 'checks').read_text().splitlines()[-1], check)
        for first, phase, check in [(True, 'first', 'maintenance'), (False, 'cutover', 'cutover')]:
            self.assertEqual(self.invoke(first, 'deferred', f'{phase}=pending install={phase}'), phase)
            self.assertEqual((self.stage / 'ack').read_bytes(), b'accept\n')
            self.assertEqual((self.stage / 'checks').read_text().splitlines()[-1], check)

    def test_failed_acceptance_closes_the_channel_without_approving(self):
        for first, phase, check in [(True, 'first', 'maintenance'), (False, 'cutover', 'cutover')]:
            with self.assertRaises(subprocess.CalledProcessError):
                self.invoke(first, 'deferred', f'{phase}=pending install={phase}', fail=check)
            self.assertEqual((self.stage / 'ack').read_bytes(), b'')

    def test_refuses_mismatched_results(self):
        for first, mode, replies in [
            (True, 'deferred', 'install=first'), (False, 'deferred', 'first=pending'),
            (False, 'deferred', 'install=cutover'), (True, 'deferred', 'cutover=pending'),
            (False, 'providers', 'cutover=pending'), (False, 'deferred', 'install=activation'),
            (True, 'deferred', 'install=routine'), (False, 'providers', 'install=first'),
            (False, 'deferred', 'cutover=pending install=routine'),
            (True, 'deferred', 'install=first unexpected'),
        ]:
            with self.subTest(replies=replies), self.assertRaises(ValueError):
                self.invoke(first, mode, replies)


class ExternalAcceptance(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.stage = Path(temp.name)
        for name in ['network.json', 'morps-keys.bin', 'network-id', 'sdk-manifest.json']:
            (self.stage / name).write_text(name)
        curl = self.stage / 'curl'
        curl.write_text("""#!/bin/bash
set -eu
url=${!#}
while [[ $1 != -o ]]; do shift; done
file=$2
status=200
case "$url" in
  https://wallet.example/|https://faucet.example/) status=$ROOT_CODE; echo homepage > "$file" ;;
  https://wallet.example/network.json) cat "$INPUTS/network.json" > "$file" ;;
  https://wallet.example/sdk/manifest.json) cat "$INPUTS/sdk-manifest.json" > "$file" ;;
  https://wallet.example/*morps-keys.bin) cat "$INPUTS/morps-keys.bin" > "$file" ;;
  https://wallet.example/monitor/bitcoin) status=404 ;;
  https://wallet.example/*/health) echo OK > "$file" ;;
  https://wallet.example/bridge/status) echo '{"withdrawals":"deferred"}' > "$file" ;;
  https://wallet.example/lightning/status) status=503 ;;
  https://faucet.example/faucet/status) echo '{"providers":["github","x"]}' > "$file" ;;
  https://faucet.example/faucet/names/status) echo '{"network":"network-id","courier":"https://wallet.example/courier","login":"login/x"}' > "$file" ;;
  *) exit 1 ;;
esac
if [[ $url == "$BAD_ORIGIN" ]]; then status=302; fi
echo -n "$status"
""")
        curl.chmod(0o755)
        sleep = self.stage / 'sleep'
        sleep.write_text('#!/bin/bash\nexit 0\n')
        sleep.chmod(0o755)

    def check(self, mode, root_code, bad='', *, ok):
        env = {**os.environ, 'PATH': str(self.stage) + ':' + os.environ['PATH'], 'INPUTS': str(self.stage),
               'MAINNET_WALLET_HOST': 'wallet.example', 'MAINNET_FAUCET_HOST': 'faucet.example',
               'MAINNET_WITHDRAWALS': 'deferred', 'ROOT_CODE': root_code, 'BAD_ORIGIN': bad}
        result = subprocess.run(['bash', ROOT / 'deploy/mainnet/check-public.sh', mode], env=env,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, ok, result.stderr)

    def test_requires_503_for_both_names_and_live_services_at_cutover(self):
        self.check('maintenance', '503', ok=True)
        self.check('maintenance', '200', ok=False)
        self.check('maintenance', '503', 'https://faucet.example/', ok=False)
        self.check('cutover', '200', ok=True)
        for bad in ['https://wallet.example/monitor/bitcoin', 'https://wallet.example/sdk/manifest.json',
                    'https://wallet.example/archive/health', 'https://faucet.example/faucet/names/status',
                    'https://wallet.example/lightning/status']:
            with self.subTest(bad=bad):
                self.check('cutover', '200', bad, ok=False)


    def test_sender_and_receiver_exchange_external_decision(self):
        # The transport shim substitutes temporary host paths for the production
        # root-only entry point. All framing, approval checks and FDs are real.
        public = ROOT / 'deploy/mainnet'
        spec = importlib.util.spec_from_file_location('receiver', public / 'receive-release.py')
        receiver = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(receiver)
        transport = self.stage / 'ssh'
        transport.write_text("""#!/usr/bin/env python3
import importlib.util, os, sys
from pathlib import Path
root = Path(os.environ['INPUTS'])
assert sys.argv[1:] == ['-T', '-F', str(root / 'ssh/config'), 'deploy', 'install']
spec = importlib.util.spec_from_file_location('receiver', os.environ['TEST_RECEIVER'])
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)
receiver.APPROVAL = root / 'release.allow'
directory = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
try:
    result = receiver.authorized_install(directory, sys.stdin.buffer, root, root / 'install.log')
finally:
    os.close(directory)
print(f'install={result}')
""")
        transport.chmod(0o755)
        installer = b"""set -eu
stage=$1
etc=$stage
source "$stage/ingress.sh"
fail() { echo rejected; exit 1; }
phase=cutover
if [[ "$2" == true ]]; then phase=first; fi
# Normal installer stdin must be isolated from the decision stream.
if IFS= read -r line; then fail; fi
outside_acceptance "$phase"
echo accepted
echo "$phase" > "$stage/install-result"
"""
        archive = self.stage / 'release.tar'
        approval = self.stage / 'release.allow'
        for mode, phase, code, ok in [('true', 'first', '503', True),
                                      ('false', 'cutover', '200', True),
                                      ('true', 'first', '200', False)]:
            with self.subTest(phase=phase, code=code):
                replacements = {'release.id': f'{SHA} {mode}\n'.encode(),
                                'ingress.sh': (public / 'ingress.sh').read_bytes(),
                                'install-mainnet-node.sh': installer}
                with tarfile.open(archive, 'w') as tar:
                    for name in sorted(receiver.FILES):
                        member(tar, name, replacements.get(name, b'fixture'))
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                approval.write_text(f'{SHA} {mode} {digest}\n')
                approval.chmod(0o600)
                env = {**os.environ, 'PATH': str(self.stage) + ':' + os.environ['PATH'],
                       'TEST_RECEIVER': str(public / 'receive-release.py'), 'INPUTS': str(self.stage),
                       'FIRST_START': mode, 'MAINNET_WITHDRAWALS': 'deferred', 'BAD_ORIGIN': '',
                       'MAINNET_WALLET_HOST': 'wallet.example', 'MAINNET_FAUCET_HOST': 'faucet.example',
                       'ROOT_CODE': code}
                result = subprocess.run([sys.executable, '-I', public / 'send-release.py'], env=env,
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode == 0, ok, result.stderr)
                records = [line for line in result.stdout.splitlines() if line.startswith('install=')]
                self.assertEqual(records, [f'install={phase}'] if ok else [])
                self.assertNotIn('=pending', result.stdout)
                self.assertNotIn('accepted', result.stdout)
                self.assertFalse(approval.exists())
                log = (self.stage / 'install.log').read_text().splitlines()
                self.assertEqual(log[-1], 'accepted' if ok else 'rejected')


if __name__ == '__main__':
    unittest.main()
