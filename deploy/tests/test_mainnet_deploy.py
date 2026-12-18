"""The Bitcoin mainnet network's deploy: manual only, its own identity, and a
rendered config with the validator's service key and the required scan start
height."""
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

from deploy_test_support import ROOT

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
        source = WORKFLOW.read_text()
        events = re.search(r'(?ms)^on:\n(.*?)^\S', source).group(1)
        self.assertEqual(re.findall(r'(?m)^  (\w+):', events), ['workflow_dispatch'])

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
        step = re.search(r'(?ms)^      - name: Build the selected native prover\n(.*?)^      - ',
                         WORKFLOW.read_text()).group(1)
        commands = [line.strip() for line in step.splitlines() if not line.strip().startswith('#')]
        build = commands.index('cargo build --locked --release -p glass-cli')
        self.assertLess(commands.index('unset CARGO_ENCODED_RUSTFLAGS'), build)
        self.assertLess(commands.index('export RUSTFLAGS='), build)
        flags = [line for line in commands if 'RUSTFLAGS' in line]
        self.assertEqual(flags[2:], ['RUSTFLAGS="-C target-feature=+pclmulqdq,+sse4.1"'])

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
        source = WORKFLOW.read_text()
        build, deploy = source.split('\n  deploy:\n')
        self.assertNotIn('secrets.', build)
        self.assertIn('environment: bitcoin-mainnet', deploy)
        for forbidden in ('GLASS_DA_SECRET', 'GLASS_MAINNET_DA_SECRET', 'node-mainnet.env',
                          'User root', 'scp ', 'MAINNET_STAGE'):
            self.assertNotIn(forbidden, source)
        self.assertIn('User scsv-deploy', deploy)
        self.assertEqual([line.strip() for line in deploy.splitlines() if line.strip().startswith('ssh ')],
                         ['ssh -T -F "$INPUTS/ssh/config" deploy install < "$INPUTS/release.tar"'
                          ' | tee "$INPUTS/install.out"'])
        self.assertIn('check-publisher-key.py', build)
        self.assertIn('check-validator-key.py', source)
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

    def test_public_payout_check_follows_the_installed_release(self):
        deploy = WORKFLOW.read_text().split('\n  deploy:\n')[1]
        step = deploy.split('Install one approved release', 1)[1]
        # The mode comes from the approved archive, read before installing.
        mode = ("withdrawals=$(tar -xOf \"$INPUTS/release.tar\" site.caddy"
                " | sed -n '1s/^# withdrawals=//p')")
        self.assertIn(mode, step)
        self.assertLess(step.index(mode), step.index('ssh '))
        self.assertIn('[[ $withdrawals == providers || $withdrawals == deferred ]] || exit 1', step)
        # The receiver reports the installer result. Without one, as from an
        # older receiver, the job fails. Only a routine upgrade is lenient.
        parse = "result=$(sed -n 's/^install=//p' \"$INPUTS/install.out\")"
        self.assertIn(parse, step)
        self.assertLess(step.index('| tee "$INPUTS/install.out"'), step.index(parse))
        self.assertIn('[[ $result == first || $result == activation || $result == routine ]] || exit 1\n', step)
        self.assertIn('[[ $result == first && $FIRST_START == true || $result != first && $FIRST_START == false ]]'
                      ' || exit 1\n', step)
        self.assertIn('strict=true\n          if [[ $result == routine ]]; then strict=false; fi\n', step)
        self.assertNotIn('strict=$FIRST_START', step)
        self.assertNotIn('Payout providers activated.', step)
        self.assertIn('MAINNET_WITHDRAWALS="$withdrawals" python3 -I deploy/mainnet/check-discovery.py '
                      '"$bridge" "$code" "$strict" ', step)
        self.assertNotIn('"$FIRST_START" "$(date', step)
        install = (ROOT / 'deploy/install-mainnet-node.sh').read_text()
        receiver = (ROOT / 'deploy/mainnet/receive-release.py').read_text()
        self.assertIn('printf \'%s\\n\' "$result" > "$stage/install-result"', install)
        self.assertIn('print(f"install={result}")', receiver)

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
