"""The default staging rollout keeps the installed network and backend."""
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import unittest

from deploy_test_support import ROOT, workflow_step

WORKFLOW = 'deploy-staging.yml'
APP_UNIT = 'glass-faucet-test-app'
NETWORK = '{"marker":"8bf6","sequencing":"validator"}\n'
NETWORK_ID = 'ab' * 32


class StagingWebDeploy(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.install = root / 'install'
        self.stage = root / 'stage'
        self.candidate = root / 'candidate'
        self.bin = root / 'bin'
        self.calls = root / 'systemctl-calls'
        for directory in [self.install / 'app/dist', self.install / 'faucet',
                          self.stage, self.candidate / 'dist', self.bin]:
            directory.mkdir(parents=True)
        (self.install / 'app/dist/network.json').write_text(NETWORK)
        (self.install / 'app/dist/index.html').write_text('previous app')
        (self.install / 'faucet/wallet').write_text('previous wallet')
        (self.install / 'glass_coins.toml').write_text('installed config')
        (self.stage / 'staging-network-id').write_text(NETWORK_ID + '\n')
        (self.candidate / 'dist/index.html').write_text('updated app')
        self.stub(self.install / 'glass', 'test "$1 $2 $3 $4" = "faucet --config $INSTALL/glass_coins.toml network"\n'
                                         f'echo {NETWORK_ID}\n')
        self.stub(self.bin / 'systemctl', 'echo "$*" >> "$CALLS"\n'
                                          'case "$1" in\n'
                                          '  restart|reset-failed) exit 0 ;;\n'
                                          '  is-active) test "$READY" = 1 ;;\n'
                                          '  is-failed) test "$READY" = 0 ;;\n'
                                          '  *) exit 2 ;;\n'
                                          'esac\n')
        self.stub(self.bin / 'curl', 'test "$1 $2 $3 $4" = "--max-time 2 -fsS -o"\n'
                                     'test "$6" = http://127.0.0.1:9550/network.json\n'
                                     'cp "$INSTALL/app/dist/network.json" "$5"\n')
        # The Linux host uses GNU mv's no-target-directory flag. The fixture
        # also runs with the macOS host tools in local development.
        self.stub(self.bin / 'mv', 'test "$1" = -T\nshift\n'
                                   'test ! -e "$3"\n'
                                   'exec /bin/mv "$@"\n')

    def stub(self, path, script):
        path.write_text('#!/bin/bash\nset -e\n' + script)
        path.chmod(0o755)

    def deploy(self, network=NETWORK, ready=True):
        if network is not None:
            (self.candidate / 'dist/network.json').write_text(network)
        with tarfile.open(self.stage / 'app-staging.tar.gz', 'w:gz') as archive:
            archive.add(self.candidate / 'dist', arcname='dist')
        env = {**os.environ, 'INSTALL': str(self.install), 'CALLS': str(self.calls),
               'READY': '1' if ready else '0', 'PATH': f'{self.bin}{os.pathsep}{os.environ["PATH"]}'}
        result = subprocess.run(['bash', str(ROOT / 'deploy/staging/install-web.sh'),
                                 str(self.stage), str(self.install)], text=True,
                                capture_output=True, env=env, timeout=10)
        self.assertEqual((self.install / 'faucet/wallet').read_text(), 'previous wallet')
        self.assertEqual((self.install / 'glass_coins.toml').read_text(), 'installed config')
        self.assertFalse(list(self.install.glob('.app-deploy.*')))
        return result

    def test_installs_app_against_the_same_network_and_restarts_only_the_app(self):
        result = self.deploy()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'updated app')
        self.assertEqual((self.install / 'app/dist/network.json').read_text(), NETWORK)
        self.assertEqual(self.calls.read_text().splitlines(), [f'restart {APP_UNIT}', f'is-active --quiet {APP_UNIT}'])

    def test_wrong_config_is_rejected_before_app_restart(self):
        result = self.deploy(network=NETWORK.replace('8bf6', '8bf7'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('installed network.json', result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'previous app')

    def test_changed_network_id_is_rejected_even_if_network_json_matches(self):
        (self.stage / 'staging-network-id').write_text('cd' * 32 + '\n')
        result = self.deploy()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('network identity changed', result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'previous app')

    def test_failed_app_health_check_restores_previous_app(self):
        result = self.deploy(ready=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Restoring the previous app', result.stderr)
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'previous app')
        self.assertEqual(self.calls.read_text().splitlines(), [
            f'restart {APP_UNIT}', f'is-active --quiet {APP_UNIT}',
            f'is-failed --quiet {APP_UNIT}', f'reset-failed {APP_UNIT}', f'restart {APP_UNIT}',
        ])

    def test_only_manual_opt_in_can_install_the_backend_or_reset_the_network(self):
        source = (ROOT / '.github/workflows' / WORKFLOW).read_text()
        self.assertIn('  workflow_call:\n  workflow_dispatch:\n', source)
        self.assertRegex(source, r'(?m)^      reset_staging_network:\n[\s\S]*?^        type: boolean\n        default: false$')
        conditions = dict(re.findall(r'(?m)^      - name: (.*)\n        if: (.*)$', source))
        for step in [
            'Build the staging binary for a new network', "Choose this deploy's network", 'Build the web app',
            'Copy the binary, config, units, app and Caddy site', 'Install and restart the node',
            'Install and restart the app', 'Install the Caddy site',
            'Restart the faucet, the stand-in for X and the Lightning payout service',
        ]:
            self.assertEqual(conditions[step], "github.event_name == 'workflow_dispatch' && inputs.reset_staging_network == true")
        for step in ['Read the installed staging network', 'Install the app on the existing network']:
            self.assertEqual(conditions[step], "github.event_name != 'workflow_dispatch' || inputs.reset_staging_network != true")
        read = workflow_step('Read the installed staging network', WORKFLOW)
        self.assertIn('cat /opt/glass-faucet-test/app/dist/network.json', read)
        self.assertIn('GlassWallet.network_id(network) !== installedNetwork', read)
        install = workflow_step('Install the app on the existing network', WORKFLOW)
        self.assertIn('app-staging.tar.gz deploy/staging/install-web.sh', install)
        self.assertNotIn('target/release/glass', install)


if __name__ == '__main__':
    unittest.main()
