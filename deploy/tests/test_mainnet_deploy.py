"""The Bitcoin mainnet network's deploy: manual only, its own identity, and a
rendered config with the validator's service key and the required scan start
height."""
import os
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

from deploy_test_support import ROOT

BUILD = ROOT / '.github/workflows/build-mainnet.yml'
WORKFLOW = ROOT / '.github/workflows/deploy-mainnet.yml'
TEMPLATE = ROOT / 'deploy/glass_coins_mainnet.toml'
SERVICE_KEY = 'ab' * 49


def top_level(text, key):
    """The value of a top-level `key = "..."` line, before any section."""
    head = text.split('\n[', 1)[0]
    match = re.search(rf'(?m)^{key} = "([^"]*)"', head)
    return match and match.group(1)


def render(height, template=TEMPLATE):
    with tempfile.TemporaryDirectory() as d:
        output = Path(d) / 'out.toml'
        env = dict(os.environ, L2_VALIDATOR_SERVICE_KEY=SERVICE_KEY, L2_SCAN_START_HEIGHT=height,
                   DEPLOY_HOST='node.example')
        result = subprocess.run(['bash', str(ROOT / 'deploy/render-l2-node-config.sh'),
                                 str(template), str(output)],
                                env=env, capture_output=True, text=True)
        return result, output.read_text() if output.exists() else None


class MainnetDeploy(unittest.TestCase):
    def test_only_a_manual_dispatch_runs_it(self):
        for workflow in [BUILD, WORKFLOW]:
            source = workflow.read_text()
            events = re.search(r'(?ms)^on:\n(.*?)^\S', source).group(1)
            self.assertEqual(re.findall(r'(?m)^  (\w+):', events), ['workflow_dispatch'])

    def test_the_deploy_reuses_a_reviewed_build_and_verifies_before_ssh(self):
        build, deploy = BUILD.read_text(), WORKFLOW.read_text()
        for forbidden in ['environment:', 'MAINNET_DEPLOY_', 'ssh ', 'actions: write']:
            self.assertNotIn(forbidden, build)
        self.assertIn('name: mainnet-${{ github.run_id }}-${{ github.run_attempt }}', build)
        self.assertIn('retention-days: 1', build)
        self.assertIn('ACCELERATED_X86: ${{ inputs.accelerated_x86 }}', build)
        self.assertIn('bash deploy/mainnet/package-release.sh', build)
        package = (ROOT / 'deploy/mainnet/package-release.sh').read_text()
        self.assertIn('cat deploy/mainnet/require-pclmulqdq.sh deploy/install-mainnet-node.sh', package)
        self.assertNotIn('accelerated_x86', deploy)
        self.assertIn('runs-on: ubuntu-latest', deploy)
        self.assertIn('actions: read', deploy)
        for forbidden in ['cargo build', 'actions/upload-artifact', 'self-hosted']:
            self.assertNotIn(forbidden, deploy)
        self.assertIn('github-token: ${{ github.token }}', deploy)
        self.assertIn('run-id: ${{ inputs.build_run_id }}', deploy)
        self.assertIn('artifact-ids: ${{ inputs.artifact_id }}', deploy)
        self.assertIn('RELEASE_SHA256: ${{ inputs.release_sha256 }}', deploy)
        steps = ['Verify the build and artifact provenance', 'actions/download-artifact@',
                 'Match the reviewed archive and release identity', 'secrets.MAINNET_DEPLOY_SSH_KEY',
                 'Install one approved release', 'python3 -I deploy/mainnet/send-release.py']
        indexes = [deploy.index(step) for step in steps]
        self.assertEqual(indexes, sorted(indexes))

    def test_accelerated_installer_checks_every_cpu_before_running(self):
        guard = (ROOT / 'deploy/mainnet/require-pclmulqdq.sh').read_text()
        with tempfile.TemporaryDirectory() as d:
            path = Path(d)
            cpuinfo = path / 'cpuinfo'
            uname = path / 'uname'
            uname.write_text('#!/bin/sh\necho "$TEST_ARCH"\n')
            uname.chmod(0o755)
            # Execute the same guard + installer composition as the package step.
            script = path / 'install'
            script.write_text(guard.replace('/proc/cpuinfo', str(cpuinfo))
                              + '#!/usr/bin/env bash\necho installer-started\n')
            base = 'pni ssse3 sse4_1'
            for arch, flags, ok in (
                ('x86_64', [f'{base} pclmulqdq', f'pclmulqdq {base}'], True),
                ('x86_64', [f'{base} pclmulqdq', base], False),
                ('x86_64', [f'{base} pclmulqdq', 'pni ssse3 pclmulqdq'], False),
                ('x86_64', ['pni sse4_1 pclmulqdq'], False),
                ('x86_64', ['ssse3 sse4_1 pclmulqdq'], False),
                ('x86_64', [f'{base} vpclmulqdq'], False),
                ('x86_64', ['pni ssse3 sse4_11 pclmulqdq'], False),
                ('x86_64', [], False),
                ('aarch64', [f'{base} pclmulqdq'], False),
            ):
                with self.subTest(arch=arch, flags=flags):
                    cpuinfo.write_text(''.join(f'processor : {n}\nflags : {f}\n\n'
                                               for n, f in enumerate(flags)))
                    env = dict(os.environ, TEST_ARCH=arch, PATH=f"{path}:{os.environ['PATH']}")
                    result = subprocess.run(['bash', script], env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, ok)
                    self.assertEqual('installer-started' in result.stdout, ok)

    def test_the_native_build_ignores_the_runners_compiler_flags(self):
        self.assertIn('bash deploy/mainnet/build-native.sh', BUILD.read_text())
        step = (ROOT / 'deploy/mainnet/build-native.sh').read_text()
        commands = [line.strip() for line in step.splitlines() if not line.strip().startswith('#')]
        build = commands.index('cargo build --locked --release -p glass-cli')
        self.assertLess(commands.index('unset CARGO_ENCODED_RUSTFLAGS'), build)
        self.assertLess(commands.index('export RUSTFLAGS='), build)
        flags = [line for line in commands if 'RUSTFLAGS' in line]
        self.assertEqual(flags[2:], ['RUSTFLAGS="-C target-feature=+pclmulqdq,+sse4.1"'])

    def test_packaging_keeps_the_selected_prover_after_cargos_target_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            inputs = root / 'stage'
            inputs.mkdir()
            (root / 'deploy').symlink_to(ROOT / 'deploy', target_is_directory=True)
            tools = root / 'bin'
            tools.mkdir()
            # The CPU guard has its own per-CPU fixtures. Here only the chosen
            # flags distinguish the accelerated binary produced by fake Cargo.
            stubs = {
                'bash': 'test "$1" = deploy/mainnet/require-pclmulqdq.sh',
                'rustc': 'echo "host: x86_64-unknown-linux-gnu"',
                'cargo': 'mkdir -p target/release; printf "%s" "$RUSTFLAGS" > target/release/glass',
            }
            for name, script in stubs.items():
                path = tools / name
                path.write_text('#!/bin/sh\n' + script + '\n')
                path.chmod(0o755)
            env = {**os.environ, 'PATH': str(tools) + ':' + os.environ['PATH'], 'INPUTS': str(inputs),
                   'ACCELERATED_X86': 'true', 'GITHUB_SHA': 'a' * 40, 'FIRST_START': 'true', 'WEB_ONLY': 'false',
                   'GITHUB_OUTPUT': str(root / 'output')}
            subprocess.run(['/bin/bash', ROOT / 'deploy/mainnet/build-native.sh'], cwd=root, env=env,
                           check=True)
            selected = b'-C target-feature=+pclmulqdq,+sse4.1'
            self.assertEqual((inputs / 'glass').read_bytes(), selected)
            (root / 'target/release/glass').write_bytes(b'later portable build')
            for name in ['app.tar.gz', 'glass_coins_mainnet.toml', 'network-id', 'site.caddy']:
                (inputs / name).write_text('fixture')
            for name in ['web/client/network.json', 'web/dist/morps-keys.bin']:
                path = root / name
                path.parent.mkdir(parents=True)
                path.write_text('fixture')
            subprocess.run(['/bin/bash', ROOT / 'deploy/mainnet/package-release.sh'], cwd=root, env=env,
                           check=True)
            with tarfile.open(inputs / 'release.tar') as release:
                self.assertEqual(release.extractfile('glass').read(), selected)
                self.assertEqual(release.extractfile('release.id').read(), b'a' * 40 + b' true\n')
                formats = release.extractfile('formats').read().decode()
            # Every format constant, read from the source, one line each.
            table = runpy.run_path(str(ROOT / 'deploy/mainnet/release-formats.py'))['FORMATS']
            self.assertEqual([line.split(' ')[0] for line in formats.splitlines()],
                             [f'{path}:{name}' for path, name, _ in table])
            self.assertEqual(len(table), 18)
            for line in formats.splitlines():
                self.assertRegex(line, r'^[A-Za-z0-9_./:-]+ [A-Za-z0-9]+$')
            self.assertIn('crates/wallet/src/wallet.rs:KEYFILE_FORMAT 1', formats.splitlines())
            # The mode the host approval names; a web-only first start is refused.
            for first, web, mode in [('false', 'true', 'web'), ('false', 'false', 'false'), ('true', 'true', None)]:
                with self.subTest(first=first, web=web):
                    shutil.rmtree(inputs / 'release')
                    (inputs / 'release.tar').unlink(missing_ok=True)
                    (root / 'output').write_text('')
                    result = subprocess.run(['/bin/bash', ROOT / 'deploy/mainnet/package-release.sh'], cwd=root,
                                            env={**env, 'FIRST_START': first, 'WEB_ONLY': web})
                    self.assertEqual(result.returncode == 0, mode is not None)
                    if mode is None:
                        self.assertFalse((inputs / 'release.tar').exists())
                        continue
                    with tarfile.open(inputs / 'release.tar') as release:
                        self.assertEqual(release.extractfile('release.id').read(), f'{"a" * 40} {mode}\n'.encode())
                    self.assertIn(f'release_mode={mode}\n', (root / 'output').read_text())

    def test_a_missing_format_constant_fails_the_build(self):
        formats = runpy.run_path(str(ROOT / 'deploy/mainnet/release-formats.py'))
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for path, _, _ in formats['FORMATS']:
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(ROOT / path, root / path)
            self.assertEqual(formats['formats'](root), formats['formats'](ROOT))
            wallet = root / 'crates/wallet/src/wallet.rs'
            wallet.write_text(wallet.read_text().replace('const KEYFILE_FORMAT: u32', 'const KEYFILE_FMT: u32'))
            with self.assertRaisesRegex(SystemExit, 'KEYFILE_FORMAT not found'):
                formats['formats'](root)
            result = subprocess.run([sys.executable, '-I', ROOT / 'deploy/mainnet/release-formats.py', root],
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, '')

    def test_no_host_is_named_in_the_repository(self):
        source = WORKFLOW.read_text()
        self.assertIn('HostName $DEPLOY_HOST', source)
        self.assertIn('DEPLOY_HOST: ${{ vars.MAINNET_DEPLOY_HOST }}', source)
        self.assertNotRegex(source, r'\b\d{1,3}(?:\.\d{1,3}){3}\b')

    def test_quoted_remote_commands_hold_no_apostrophe(self):
        # A script passed to ssh as one single-quoted argument ends at its
        # first apostrophe; the rest would run on the runner.
        for line in WORKFLOW.read_text().splitlines():
            for argument in re.findall(r"\bdeploy '([^\n]*)", line):
                self.assertEqual(argument.count("'"), 1, line)

    def test_its_identity_is_its_own(self):
        mainnet = TEMPLATE.read_text()
        self.assertEqual(top_level(mainnet, 'da'), 'bitcoin')
        self.assertEqual(top_level(mainnet, 'da_publish'), 'witness')
        self.assertEqual(top_level(mainnet, 'sequencing'), 'validator')
        nonce = top_level(mainnet, 'nonce')
        self.assertRegex(nonce, r'^[0-9a-f]{64}$')
        for other in ['deploy/glass_coins.toml', 'deploy/staging/glass_coins.toml']:
            text = (ROOT / other).read_text()
            self.assertNotEqual(top_level(text, 'nonce'), nonce, other)
            self.assertNotEqual(top_level(text, 'marker'), top_level(mainnet, 'marker'), other)
        self.assertNotIn(top_level(mainnet, 'marker'), ['5c06', '5c07'])

    def test_it_holds_no_secret(self):
        mainnet = TEMPLATE.read_text()
        self.assertNotRegex(mainnet, r'(?m)^\s*(?:secret|payout_secret|password)\s*=')
        self.assertEqual(len(re.findall(r'[0-9a-fA-F]{64}', mainnet)), 2, 'the nonce and public proof family')

    def test_rendering_sets_the_key_and_the_required_height(self):
        result, rendered = render('880000')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('scan_start_height = 880000\n', rendered)
        self.assertIn(f'service_key = "{SERVICE_KEY}"', rendered)
        self.assertNotIn('L2_VALIDATOR_SERVICE_KEY', rendered)
        self.assertEqual(top_level(rendered, 'nonce'), top_level(TEMPLATE.read_text(), 'nonce'))

    def test_the_validator_key_stays_on_the_host(self):
        build, deploy = BUILD.read_text(), WORKFLOW.read_text()
        self.assertNotIn('secrets.', build)
        self.assertIn('environment: bitcoin-mainnet', deploy)
        for forbidden in ('GLASS_DA_SECRET', 'GLASS_MAINNET_DA_SECRET', 'node-mainnet.env',
                          'User root', 'scp ', 'MAINNET_STAGE'):
            self.assertNotIn(forbidden, build + deploy)
        self.assertIn('User scsv-deploy', deploy)
        sender = (ROOT / 'deploy/mainnet/send-release.py').read_text()
        self.assertIn('["ssh", "-T", "-F", str(inputs / "ssh/config"), "deploy", "install"]', sender)
        package = (ROOT / 'deploy/mainnet/package-release.sh').read_text()
        self.assertIn('check-publisher-key.py', package)
        self.assertIn('check-validator-key.py', package)
        install = (ROOT / 'deploy/install-mainnet-node.sh').read_text()
        self.assertLess(install.index('check-validator-key.py'), install.index('systemctl stop'))
        mainnet = TEMPLATE.read_text()
        data_dir = re.search(r'(?m)^\[validator\]\n(?:.*\n)*?data_dir = "([^"]+)"', mainnet)[1]
        self.assertFalse(data_dir.startswith('/var/lib/glasscoins/node-mainnet/'))
        key_file = re.search(r'(?m)^service_key_file = "([^"]+)"', mainnet)[1]
        unit = (ROOT / 'deploy/glasscoins-node-mainnet.service').read_text()
        writable = re.search(r'(?m)^ReadWritePaths=(.*)$', unit)[1].split()
        self.assertIn(data_dir, writable)
        self.assertIn(str(Path(key_file).parent), writable)
        # The check runs before every start of the node, a restart included.
        self.assertRegex(unit, r'(?m)^ExecStartPre=\+/usr/bin/python3 -I /usr/local/lib/glass-mainnet/'
                               r'check-validator-key\.py /etc/glasscoins/glass_coins_mainnet\.toml '
                               r'glass-mainnet-node ')

    def test_rendering_refuses_a_missing_height(self):
        for height in ['', 'tip', '-1']:
            result, rendered = render(height)
            self.assertNotEqual(result.returncode, 0, height)
            self.assertIsNone(rendered)

    def test_the_unit_reads_the_cookie_group_and_the_rendered_config(self):
        unit = (ROOT / 'deploy/glasscoins-node-mainnet.service').read_text()
        self.assertIn('SupplementaryGroups=bitcoin', unit)
        self.assertIn('--config /etc/glasscoins/glass_coins_mainnet.toml', unit)
        self.assertIn('EnvironmentFile=/etc/glasscoins/node-mainnet.env', unit)
        conf = (ROOT / 'deploy/mainnet-bitcoin.conf').read_text()
        for line in ['rpcbind=127.0.0.1', 'rpccookieperms=group', 'server=1']:
            self.assertIn(f'\n{line}\n', conf)
        self.assertRegex(conf, r'(?m)^prune=\d{3,}$')
        mainnet = TEMPLATE.read_text()
        self.assertIn('cookie = "/var/lib/bitcoind/.cookie"', mainnet)
        self.assertIn('url = "http://127.0.0.1:8332"', mainnet)


if __name__ == '__main__':
    unittest.main()
