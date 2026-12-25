"""Check deployment workflow routing and exercise installers on a mock host.

The tests never dispatch a run or use deployment credentials.
"""
import fcntl
import json
import os
import re
import tempfile
from pathlib import Path
import subprocess
import sys
import unittest

from deploy_test_support import ROOT, workflow_step

STAGING_DIR = ROOT / 'deploy/staging'
# A validator service key (49 bytes of hex) the tests put in place of a
# shipped config's placeholder: no key exists for any network yet.
SERVICE_KEY = 'b0' * 49


def block(source, key, indent=0):
    """Read the workflow mappings below without parsing embedded shell/YAML."""
    lines = source.splitlines()
    header = re.compile(r'^' + ' ' * indent + re.escape(key) + r':\s*(?:#.*)?$')
    for start, line in enumerate(lines):
        if header.fullmatch(line):
            break
    else:
        raise AssertionError(f'missing mapping {key!r} at indentation {indent}')
    end = start + 1
    while end < len(lines):
        line = lines[end]
        if line.strip() and not line.lstrip().startswith('#'):
            indentation = len(line) - len(line.lstrip())
            if indentation <= indent:
                break
        end += 1
    return '\n'.join(lines[start + 1:end])


def value(source, key, indent):
    match = re.search(r'^' + ' ' * indent + re.escape(key) + r':[ \t]*([^\n]*?)[ \t]*$', source, re.MULTILINE)
    return match[1] if match else None


def faucet_host(source):
    """The one FAUCET_HOST a workflow sets in its env."""
    found = re.findall(r'(?m)^ +FAUCET_HOST: ([A-Za-z0-9.-]+)[ \t]*$', source)
    assert len(found) == 1, found
    return found[0]


def bsd(command):
    """BSD sed on macOS needs an explicit empty backup suffix."""
    import sys
    return command.replace('sed -i ', "sed -i '' ", 1) if sys.platform == 'darwin' else command


def expression(text):
    text = (text or '').strip()
    if text.startswith('${{') and text.endswith('}}'):
        text = text[3:-2].strip()
    return text


class DeployAutomation(unittest.TestCase):
    def setUp(self):
        self.dev = (ROOT / '.github/workflows/deploy-staging.yml').read_text()

    def test_dev_runs_only_by_manual_dispatch(self):
        events = block(self.dev, 'on')
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        self.assertNotRegex(events, r'(?m)^  (?!workflow_dispatch:)\S',
                            'Deploy staging must have no trigger but a manual dispatch')
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        # A manual dispatch deploys whichever ref was dispatched, for a try
        # before merging.
        self.assertEqual(expression(value(job, 'if', 4)),
                         "github.ref == 'refs/heads/main' || github.event_name == 'workflow_dispatch'")

    def test_checkout_cannot_float_to_a_different_revision_from_the_event(self):
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        actions = re.findall(r'(?ms)^      - uses: actions/checkout@[^\n]+\n(.*?)(?=^      - |\Z)', job)
        self.assertEqual(len(actions), 1)
        self.assertIn(value(actions[0], 'ref', 10), [None, '${{ github.sha }}'],
                      'checkout must use the event SHA, not a floating deployment branch')

    def test_dev_keeps_its_host_environment_and_a_non_cancelling_lock(self):
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertEqual(value(job, 'environment', 4), 'staging')
        self.assertEqual(value(job, 'runs-on', 4), '[self-hosted, chat-demo]')
        self.assertIn('${{ vars.DEPLOY_HOST }}', job)
        self.assertIn('${{ secrets.DEPLOY_SSH_KEY }}', job)
        dev_lock = block(self.dev, 'concurrency')
        self.assertEqual(value(dev_lock, 'group', 2), 'deploy-staging')
        self.assertEqual(value(dev_lock, 'cancel-in-progress', 2), 'false')

    def test_no_workflow_carries_a_validator_secret_or_seed(self):
        # The validator signs with a key file made offline and kept on its
        # host: no env file a workflow writes names a validator secret or
        # the service seed.
        for name in ['deploy-staging.yml', 'build-mainnet.yml', 'deploy-mainnet.yml',
                     'mainnet-build-fit.yml']:
            text = (ROOT / '.github/workflows' / name).read_text().split('\njobs:', 1)[1]
            for secret in ['VALIDATOR_SECRET', 'GLASS_SERVICE_SEED', 'service_key_file']:
                with self.subTest(workflow=name, secret=secret):
                    self.assertNotIn(secret, text)

    def test_each_workflow_names_its_faucet_host_once(self):
        main_host = re.compile(r'(?<![\w-])faucet\.shieldedcsv\.com')
        dev_host = re.compile(r'dev-faucet\.shieldedcsv\.com')
        self.assertEqual(faucet_host(self.dev), 'dev-faucet.shieldedcsv.com')
        self.assertEqual(len(dev_host.findall(self.dev)), 1)
        self.assertEqual(len(main_host.findall(self.dev)), 0)
        # Staging sets it in its own job.
        dev_job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertRegex(block(dev_job, 'env', 4), r'(?m)^      FAUCET_HOST: dev-faucet\.shieldedcsv\.com$')
        for name in ['deploy/Caddyfile', 'deploy/faucet.caddy', 'deploy/glass_coins.toml', 'deploy/staging/site.caddy',
                     'deploy/staging/glass_coins.toml', 'deploy/staging/network-json.py']:
            with self.subTest(file=name):
                self.assertNotRegex((ROOT / name).read_text(), r'faucet\.shieldedcsv\.com',
                                    'the host comes from the workflow, in place of FAUCET_HOST')
        # Neither placeholder is part of the other or of a host, so the
        # substitutions do not depend on their order.
        for placeholder, other in [('FAUCET_HOST', 'DEPLOY_HOST'), ('DEPLOY_HOST', 'FAUCET_HOST')]:
            self.assertNotIn(placeholder, other)
            for host in ['faucet.shieldedcsv.com', 'dev-faucet.shieldedcsv.com', 'wallet.shieldedcsv.com']:
                self.assertNotIn(placeholder, host)

    def test_staging_deploy_substitutes_both_hosts_into_caddy_config_and_app(self):
        step = workflow_step('Build the web app', 'deploy-staging.yml')
        build = re.search(r'(?m)^python3 deploy/staging/network-json\.py .*$', step).group()
        sed = re.search(r'(?ms)^sed -i -e "s#DEPLOY_HOST.*?site\.caddy$', step).group()
        cloudflare = re.search(r'(?m)^python3 deploy/cloudflare_site\.py .*$', step).group()
        self.assertLess(step.index(sed), step.index(cloudflare))
        env = {'PATH': '/usr/bin:/bin', 'STAGING_VALIDATOR_SERVICE_KEY': SERVICE_KEY,
               'STAGING_WITHDRAWAL_PASS_KEY': 'a7' * 32, 'DEPLOY_HOST': 'dev-wallet.shieldedcsv.com',
               'FAUCET_HOST': faucet_host(self.dev), 'GITHUB_SHA': '65d314904aa1b2c3d4e5f60718293a4b5c6d7e8f'}
        import sys
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'deploy/staging').mkdir(parents=True)
            (root / 'web/client').mkdir(parents=True)
            for name in ['glass_coins.toml', 'site.caddy', 'network-json.py']:
                (root / 'deploy/staging' / name).write_text((STAGING_DIR / name).read_text())
            (root / 'deploy/mainnet').mkdir()
            for name in ['deploy/node_config.py', 'deploy/cloudflare_site.py', 'deploy/mainnet/cloudflare-ips.txt',
                         'deploy/mainnet/cloudflare-origin-ca.pem',
                         'web/client/network.json']:
                (root / name).write_text((ROOT / name).read_text())
            config = root / 'deploy/staging/glass_coins.toml'
            script = '\n'.join([bsd(sed)] + [line.replace('python3 ', f'{sys.executable} ', 1)
                                            for line in (cloudflare, build)])
            result = subprocess.run(['bash', '-e', '-c', script], cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            network = json.loads((root / 'web/client/network.json').read_text())
            caddy = (root / 'deploy/staging/site.caddy').read_text()
            config = (root / 'deploy/staging/glass_coins.toml').read_text()
        self.assertEqual(network['faucet'], 'https://dev-faucet.shieldedcsv.com/faucet')
        self.assertEqual(network['faucet_page'], 'https://dev-faucet.shieldedcsv.com/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://dev-wallet.shieldedcsv.com')
        self.assertEqual(network['report'], 'https://dev-wallet.shieldedcsv.com/report')
        self.assertEqual(network['network'], 'staging')
        self.assertEqual(network['build'], '65d3149')
        self.assertRegex(caddy, r'(?m)^dev-faucet\.shieldedcsv\.com \{$')
        self.assertRegex(caddy, r'(?m)^dev-wallet\.shieldedcsv\.com \{$')
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('url = "https://dev-faucet.shieldedcsv.com/faucet"', faucet)
        self.assertIn('app = "https://dev-faucet.shieldedcsv.com/"', faucet)
        self.assertIn('issuer = "https://dev-wallet.shieldedcsv.com/faucet"', faucet,
                      'the token issuer keeps the wallet host name')
        # Tips: the names service on the faucet's host, its sign-in back on
        # the wallet's.
        self.assertEqual(network['names'], 'https://dev-faucet.shieldedcsv.com/faucet/names')
        names = config.split('\n[names]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('app = "https://dev-wallet.shieldedcsv.com/"', names)
        # The bridge takes the passes the faucet signs, by its name and key.
        signin = config.split('\n[bridge.gate.signin]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('issuer = "https://dev-faucet.shieldedcsv.com/faucet"\n', signin)
        self.assertIn(f'key = "{"a7" * 32}"\n', signin)
        self.assertNotIn('STAGING_WITHDRAWAL_PASS_KEY', config)
        withdrawals = config.split('\n[faucet.withdrawals]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('audience = "https://dev-wallet.shieldedcsv.com/bridge"\n', withdrawals)
        # Cloudflare's ranges and CA are filled in and the proxies paired.
        self.assertNotRegex(caddy, 'CLOUDFLARE_(PEERS|ORIGIN_CA)')
        self.assertEqual(caddy.count('vars_regexp {http.request.remote.host} ^(?:173[.]245[.]'), 2)
        self.assertIn('\t\treverse_proxy @glass_cloudflare 127.0.0.1:9550 {\n', caddy)
        for text in [caddy, config]:
            self.assertNotIn('FAUCET_HOST', text)
            self.assertNotIn('DEPLOY_HOST', text)

    def test_staging_refuses_a_missing_or_malformed_pass_key(self):
        step = workflow_step('Build the web app', 'deploy-staging.yml')
        checks = step[:step.index('sed -i ')]
        for key, accepted in [('a7' * 32, True), ('', False), ('a7' * 31, False), ('a7' * 33, False),
                              ('STAGING_WITHDRAWAL_PASS_KEY', False)]:
            with self.subTest(key=key):
                result = subprocess.run(['bash', '-e', '-c', checks], capture_output=True, text=True, env={
                    'PATH': '/usr/bin:/bin', 'STAGING_VALIDATOR_SERVICE_KEY': SERVICE_KEY,
                    'STAGING_WITHDRAWAL_PASS_KEY': key})
                self.assertEqual(result.returncode == 0, accepted, result.stdout)
                self.assertEqual('STAGING_WITHDRAWAL_PASS_KEY must be' in result.stdout, not accepted)

    def test_staging_heredoc_extraction_preserves_the_remote_payload(self):
        script = workflow_step('Install and restart the node', 'deploy-staging.yml')
        self.assertIn("<<'REMOTE'", script)
        self.assertIn('stage=$1', script)
        self.assertRegex(script, r'(?m)^\s*REMOTE\s*$')
        self.assertNotIn('      - name:', script)
        checked = subprocess.run(['bash', '-n'], input=script, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)


class MonitorDeployment(unittest.TestCase):
    workflow = '.github/workflows/deploy-mainnet-monitor.yml'
    monitor = ROOT / 'deploy/mainnet-monitor'
    timer = 'glass-mainnet-monitor.timer'
    units = ('glass-mainnet-monitor.service', timer)

    def test_main_monitor_changes_deploy_only_to_staging(self):
        workflow = (ROOT / self.workflow).read_text()
        events = block(workflow, 'on')
        self.assertCountEqual(re.findall(r'(?m)^  (\w+):', events), ['push', 'workflow_dispatch'])
        push = block(events, 'push', 2)
        self.assertEqual(value(push, 'branches', 4), '[main]')
        paths = re.findall(r'''(?m)^      - ['"]?([^\n'"]+)['"]?$''', block(push, 'paths', 4))
        self.assertCountEqual(paths, [self.workflow, 'deploy/mainnet-monitor/**'])

        job = block(block(workflow, 'jobs'), 'deploy', 2)
        self.assertEqual(expression(value(job, 'if', 4)), "github.ref == 'refs/heads/main'")
        self.assertEqual(value(job, 'environment', 4), 'staging')
        self.assertEqual(value(job, 'runs-on', 4), '[self-hosted, chat-demo]')
        for setting in ('vars.DEPLOY_HOST', 'vars.DEPLOY_HOST_KEY', 'secrets.DEPLOY_SSH_KEY',
                        'vars.MAINNET_WALLET_HOST', 'secrets.MAINNET_MONITOR_TELEGRAM_BOT_TOKEN',
                        'vars.MAINNET_MONITOR_TELEGRAM_CHAT_ID', 'vars.MAINNET_MONITOR_TELEGRAM_TOPIC_ID'):
            self.assertIn(setting, job)
        self.assertNotRegex(workflow, r'\b(?:bitcoin-mainnet|MAINNET_DEPLOY_[A-Z_]+|GLASS_MAINNET_DA_SECRET)\b')
        self.assertNotRegex(workflow, r'deploy-(?:staging|mainnet)\.ya?ml|\b(?:cargo|npm)\b')
        script = workflow_step('Install the monitor on staging', Path(self.workflow).name)
        package = re.search(r'(?m)^scp .* deploy/mainnet-monitor/\{([^}]+)\}', script)
        self.assertIsNotNone(package, script)
        self.assertCountEqual(package[1].split(','), ['install.sh', 'mainnet-monitor.py', 'publish-page.py', *self.units])

    def prepare_installer(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.host = Path(temporary.name)
        self.stage = self.host / 'stage'
        self.bin = self.host / 'bin'
        self.config = self.host / 'etc/glass-mainnet-monitor'
        self.installed_monitor = self.host / 'opt/glass-mainnet-monitor/mainnet-monitor.py'
        self.installed_units = self.host / 'etc/systemd/system'
        self.calls = self.host / 'calls'
        self.lock = self.host / 'run/lock/glass-mainnet-monitor-install.lock'
        for path in (self.stage, self.bin, self.config, self.installed_monitor.parent, self.installed_units,
                     self.lock.parent):
            path.mkdir(parents=True)
        self.config.chmod(0o700)
        self.config_contents = {
            'monitor.env': 'MONITOR_EXPLORER_URL=https://wallet.example/explorer-api\n',
            'webhook.env': 'MONITOR_WEBHOOK_URL=https://sink.invalid/private-fixture-token\n',
        }
        for name, content in self.config_contents.items():
            path = self.config / name
            path.write_text(content)
            path.chmod(0o600)

        self.installed_monitor.write_text('previous monitor')
        for name in self.units:
            (self.installed_units / name).write_text(f'previous {name}')
        for name in (self.installed_monitor.name, 'publish-page.py', *self.units):
            (self.stage / name).write_bytes((self.monitor / name).read_bytes())

        self.installer = self.stage / 'install.sh'
        local = re.sub(r'/(?:etc|opt|var/lib|run/lock)/', lambda match: str(self.host) + match[0],
                       (self.monitor / self.installer.name).read_text())
        self.installer.write_text(local)
        for command in ('stat', 'mv', 'flock', 'systemctl', 'systemd-run', 'curl', 'ssh', 'scp'):
            path = self.bin / command
            path.write_text(f'#!{sys.executable}\n' + '''import json, os, signal, sys
from pathlib import Path


def once(name):
    """True the first time `name` is asked for in this test, False after."""
    marker = Path(os.environ['MOCK_CALLS'] + '.' + name)
    count = int(marker.read_text()) if marker.exists() else 0
    marker.write_text(str(count + 1))
    return count

command = Path(sys.argv[0]).name
args = sys.argv[1:]
if command == 'stat':
    assert args[:3] == ['-c', '%u:%a', '--']
    # Production requires root ownership; the temp host runs as the test user.
    print(f'0:{Path(args[3]).stat().st_mode & 0o777:o}')
elif command == 'flock':
    # util-linux flock on an inherited descriptor: the lock is on the open
    # file the installer holds, so it outlives this process. Never waits.
    import fcntl
    assert args[:2] == ['-w', '300'], args
    try:
        fcntl.flock(int(args[2]), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(1)
elif command == 'mv':
    assert args[:2] == ['-fT', '--']
    name = Path(args[3]).name
    # MV_FAIL: 'name=1,2 other=2' fails those moves to each name, counted
    # from 1 (the swap's, then the restore's); MV_KILL signals the installer
    # after the first move to that name, as an operator's ^C would.
    fails = dict(entry.split('=') for entry in os.environ.get('MV_FAIL', '').split())
    if name in fails and str(once('mv-' + name) + 1) in fails[name].split(','):
        sys.exit(1)
    os.replace(args[2], args[3])
    if os.environ.get('MV_KILL') == name and not once('mv-kill'):
        os.kill(os.getppid(), signal.SIGTERM)
else:
    with open(os.environ['MOCK_CALLS'], 'a') as file:
        print(json.dumps([command, *args]), file=file)
    # SYSTEMCTL_FAIL: verbs that always fail (is-enabled, is-active: the
    # timer is disabled and stopped); SYSTEMCTL_FAIL_ONCE: verbs that fail
    # the first time only; SYSTEMCTL_FAIL_CALLS: 'stop=2' fails that call of
    # the verb, counted from 1. show -p prints LOAD_STATE (LoadState),
    # UNIT_FILE_STATE (UnitFileState), and for ActiveState ACTIVE_STATE for
    # the timer and SERVICE_ACTIVE_STATE for the service.
    if command == 'systemctl' and args:
        nth = dict(entry.split('=') for entry in os.environ.get('SYSTEMCTL_FAIL_CALLS', '').split())
        if (args[0] in os.environ.get('SYSTEMCTL_FAIL', '').split()
                or args[0] in os.environ.get('SYSTEMCTL_FAIL_ONCE', '').split()
                and not once('systemctl-' + args[0])
                or args[0] in nth and str(once('systemctl-n-' + args[0]) + 1) in nth[args[0]].split(',')):
            sys.exit(1)
        if args[0] == 'show':
            prop, unit = args[args.index('-p') + 1], args[-1]
            print({'LoadState': os.environ.get('LOAD_STATE', 'loaded'),
                   'UnitFileState': os.environ.get('UNIT_FILE_STATE', 'enabled'),
                   'ActiveState': os.environ.get('SERVICE_ACTIVE_STATE', 'inactive')
                   if unit.endswith('.service') else os.environ.get('ACTIVE_STATE', 'active')}[prop])
        # SYSTEMCTL_KILL: the installer is signalled once that verb has
        # done its work, before it returns, as a cancelled run would be.
        if args[0] == os.environ.get('SYSTEMCTL_KILL') and not once('systemctl-kill'):
            os.kill(os.getppid(), signal.SIGTERM)
    if command == 'systemd-run':
        installed = Path(os.environ['INSTALLED_MONITOR'])
        assert not installed.exists() or installed.read_text() == 'previous monitor'
        assert sys.stdin.buffer.read() == Path(os.environ['CANDIDATE_MONITOR']).read_bytes()
        # FOUND_CHAT and FIND_EXIT: the bot's group, as --find-telegram-chat
        # prints it; TEST_ALERT_EXIT: whether the test message went out.
        if '--find-telegram-chat' in args:
            print(os.environ.get('FOUND_CHAT', ''))
            sys.exit(int(os.environ.get('FIND_EXIT', '0')))
        if '--test-alert' in args:
            sys.exit(int(os.environ.get('TEST_ALERT_EXIT', '0')))
        sys.exit(int(os.environ['CHECK_CONFIG_EXIT']))
    if command != 'systemctl':
        sys.exit(98)
''')
            path.chmod(0o755)

    def run_installer(self, **settings):
        return subprocess.run(['bash', str(self.installer), str(self.stage)], capture_output=True,
                              text=True, timeout=60, env={
                                  **os.environ, 'CHECK_CONFIG_EXIT': '0', **settings,
                                  'PATH': f"{self.bin}:{os.environ['PATH']}",
                                  'MOCK_CALLS': str(self.calls),
                                  'INSTALLED_MONITOR': str(self.installed_monitor),
                                  'CANDIDATE_MONITOR': str(self.stage / self.installed_monitor.name),
                              })

    def commands_run(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def assert_config_preserved(self, result):
        for name, content in self.config_contents.items():
            self.assertEqual((self.config / name).read_text(), content)
        self.assertNotIn('private-fixture-token', result.stdout + result.stderr)

    def test_install_checks_candidate_then_enables_only_monitor_timer(self):
        self.prepare_installer()
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        validation, *changes = self.commands_run()
        self.assertEqual(validation[0], 'systemd-run')
        self.assertIn('--wait', validation)
        self.assertIn('--pipe', validation)
        self.assertIn('--property=DynamicUser=yes', validation)
        for name in self.config_contents:
            self.assertIn(f'--property=EnvironmentFile={self.config / name}', validation)
        self.assertIn('load_config', validation[-1])
        self.assertIn('need_sink=True', validation[-1])
        self.assertEqual(changes, [['systemctl', 'show', '-p', 'UnitFileState', '--value', self.timer],
                                   ['systemctl', 'show', '-p', 'ActiveState', '--value', self.timer],
                                   ['systemctl', 'stop', self.timer],
                                   ['systemctl', 'daemon-reload'], ['systemctl', 'enable', '--now', self.timer],
                                   ['systemctl', 'is-active', '--quiet', self.timer]])
        self.assert_no_leftovers()
        self.assertEqual(self.installed_monitor.read_bytes(),
                         (self.stage / self.installed_monitor.name).read_bytes())
        self.assertEqual((self.installed_monitor.parent / 'publish-page.py').read_bytes(),
                         (self.monitor / 'publish-page.py').read_bytes())
        for name in self.units:
            self.assertEqual((self.installed_units / name).read_bytes(), (self.stage / name).read_bytes())
        self.assert_config_preserved(result)

    def assert_previous_release(self):
        self.assertEqual(self.installed_monitor.read_text(), 'previous monitor')
        for name in self.units:
            self.assertEqual((self.installed_units / name).read_text(), f'previous {name}')
        self.assert_no_leftovers()

    def assert_no_leftovers(self):
        for directory in (self.installed_monitor.parent, self.installed_units, self.config):
            self.assertEqual(sorted(path.name for path in directory.iterdir()
                                    if '.new.' in path.name or '.old.' in path.name), [])

    # The previous release was enabled and running: a rollback puts its
    # files back and leaves the timer enabled and running.
    restored_running = [['systemctl', 'stop', 'glass-mainnet-monitor.timer'],
                        ['systemctl', 'daemon-reload'],
                        ['systemctl', 'enable', 'glass-mainnet-monitor.timer'],
                        ['systemctl', 'start', 'glass-mainnet-monitor.timer']]

    def test_failed_file_swap_restores_the_previous_release(self):
        self.prepare_installer()
        result = self.run_installer(MV_FAIL=f'{self.timer}=1')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('restoring the previous release', result.stderr)
        self.assertEqual(self.commands_run()[3:], [['systemctl', 'stop', self.timer],
                                                   *self.restored_running])
        self.assert_previous_release()
        self.assert_config_preserved(result)

    def test_failed_activation_restores_the_previous_release(self):
        self.prepare_installer()
        result = self.run_installer(SYSTEMCTL_FAIL_ONCE='enable')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.commands_run()[-5:], [['systemctl', 'enable', '--now', self.timer],
                                                    *self.restored_running])
        self.assert_previous_release()

    def test_rollback_leaves_a_disabled_timer_disabled(self):
        # The timer was disabled and stopped; enable --now works, but the
        # timer does not come up: it ends disabled and stopped again.
        self.prepare_installer()
        result = self.run_installer(SYSTEMCTL_FAIL='is-active', UNIT_FILE_STATE='disabled',
                                    ACTIVE_STATE='inactive')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.commands_run()[1:], [
            ['systemctl', 'show', '-p', 'UnitFileState', '--value', self.timer],
            ['systemctl', 'show', '-p', 'ActiveState', '--value', self.timer],
            ['systemctl', 'daemon-reload'], ['systemctl', 'enable', '--now', self.timer],
            ['systemctl', 'is-active', '--quiet', self.timer],
            ['systemctl', 'stop', self.timer], ['systemctl', 'disable', self.timer],
            ['systemctl', 'daemon-reload']])
        self.assert_previous_release()

    def test_interrupted_install_restores_the_previous_release(self):
        # A SIGTERM just after the first file is replaced: the backups are
        # still there for the restore, and are gone only after it.
        self.prepare_installer()
        result = self.run_installer(MV_KILL=self.installed_monitor.name)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('restoring the previous release', result.stderr)
        self.assertEqual(self.commands_run()[-5:], [['systemctl', 'stop', self.timer],
                                                    *self.restored_running])
        self.assert_previous_release()

    def test_failed_restore_keeps_the_backups_and_the_timer_stopped(self):
        # The swap fails at the timer, and the script's restore fails too:
        # the candidate script stays beside the previous units. Its backup
        # is kept and named, and the timer is left stopped and disabled: a
        # mixed release must not run.
        self.prepare_installer()
        script = self.installed_monitor.name
        result = self.run_installer(MV_FAIL=f'{self.timer}=1 {script}=2')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Restoring the previous release failed', result.stderr)
        self.assertEqual(self.installed_monitor.read_bytes(), (self.stage / script).read_bytes())
        for name in self.units:
            self.assertEqual((self.installed_units / name).read_text(), f'previous {name}')
        kept = [path for path in self.installed_monitor.parent.iterdir() if '.old.' in path.name]
        self.assertEqual(len(kept), 1)
        self.assertEqual(kept[0].read_text(), 'previous monitor')
        self.assertIn(str(kept[0]), result.stderr)
        self.assertFalse([path for directory in (self.installed_monitor.parent, self.installed_units)
                          for path in directory.iterdir() if '.new.' in path.name or (
                              directory == self.installed_units and '.old.' in path.name)])
        self.assertEqual(self.commands_run()[3:], [
            ['systemctl', 'stop', self.timer], ['systemctl', 'stop', self.timer],
            ['systemctl', 'daemon-reload'], ['systemctl', 'disable', self.timer]])

    def test_a_timer_that_will_not_stop_changes_nothing(self):
        # Before the swap: no file has changed, and the timer is started
        # again, as it was running.
        self.prepare_installer()
        result = self.run_installer(SYSTEMCTL_FAIL_ONCE='stop')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('restoring', result.stderr)
        self.assertEqual(self.commands_run()[3:], [['systemctl', 'stop', self.timer],
                                                   ['systemctl', 'start', self.timer]])
        self.assert_previous_release()

    def test_cancelled_while_stopping_starts_the_timer_again(self):
        # Signalled once the timer has stopped, before systemctl returns.
        self.prepare_installer()
        result = self.run_installer(SYSTEMCTL_KILL='stop')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.commands_run()[3:], [['systemctl', 'stop', self.timer],
                                                   ['systemctl', 'start', self.timer]])
        self.assert_previous_release()

    def test_restore_leaves_the_files_under_a_timer_that_will_not_stop(self):
        # The swap fails at the timer; the restore cannot stop the timer it
        # knows, so it replaces no file under it: the backups are kept.
        self.prepare_installer()
        script = self.installed_monitor.name
        result = self.run_installer(MV_FAIL=f'{self.timer}=1', SYSTEMCTL_FAIL_CALLS='stop=2')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('could not be stopped', result.stderr)
        self.assertIn('Restoring the previous release failed', result.stderr)
        self.assertEqual(self.installed_monitor.read_bytes(), (self.stage / script).read_bytes())
        self.assertEqual(self.commands_run()[3:], [
            ['systemctl', 'stop', self.timer], ['systemctl', 'stop', self.timer],
            ['systemctl', 'show', '-p', 'LoadState', '--value', self.timer],
            ['systemctl', 'disable', self.timer]])
        kept = [path.name for path in self.installed_monitor.parent.iterdir() if '.old.' in path.name]
        self.assertEqual(len(kept), 1)

    def test_a_first_install_restores_with_no_timer_loaded(self):
        # Nothing installed before; the swap fails at the timer, before
        # systemd loaded it: stopping it fails as a unit systemd does not
        # know, and the restore removes what was put in place.
        self.prepare_installer()
        for path in [self.installed_monitor, *(self.installed_units / name for name in self.units)]:
            path.unlink()
        result = self.run_installer(SYSTEMCTL_FAIL='is-active stop', LOAD_STATE='not-found',
                                    UNIT_FILE_STATE='', ACTIVE_STATE='inactive',
                                    MV_FAIL=f'{self.timer}=1')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('restoring the previous release', result.stderr)
        self.assertNotIn('failed. Its files', result.stderr)
        self.assertFalse(self.installed_monitor.exists())
        for name in self.units:
            self.assertFalse((self.installed_units / name).exists(), name)
        self.assert_no_leftovers()

    def test_installs_do_not_overlap(self):
        # Another install holds the lock: this one changes nothing.
        self.prepare_installer()
        with self.lock.open('w') as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            result = self.run_installer()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Another monitor install', result.stderr)
        self.assertFalse(self.calls.exists(), 'no preflight, no systemctl')
        self.assert_previous_release()
        # Once it is released, an install runs; its lock ends with it.
        self.assertEqual(self.run_installer().returncode, 0)
        with self.lock.open('w') as free:
            fcntl.flock(free, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_preflight_requires_each_check_or_an_explicit_opt_out(self):
        self.prepare_installer()
        self.assertEqual(self.run_installer().returncode, 0)
        # The version gate is the host's; the rest runs on this Python too.
        gate = 'if sys.version_info < (3, 10):'
        self.assertIn(gate, self.commands_run()[0][-1])
        preflight = self.commands_run()[0][-1].replace(gate, 'if False:')
        base = {'MONITOR_EXPLORER_URL': 'https://wallet.example/explorer-api',
                'MONITOR_WEBHOOK_URL': 'https://sink.invalid/private-fixture-token',
                'PATH': os.environ['PATH']}
        full = {**base, 'MONITOR_HEALTH_URLS': 'https://wallet.example/health',
                'MONITOR_METRICS_URL': 'https://wallet.example/monitor/bitcoin'}

        def check(env):
            return subprocess.run([sys.executable, '-c', preflight], capture_output=True, text=True,
                                  timeout=60, env=env,
                                  stdin=(self.stage / self.installed_monitor.name).open('rb'))
        self.assertEqual(check(full).returncode, 0, check(full).stderr)
        missing = check(base)
        self.assertNotEqual(missing.returncode, 0)
        for setting in ('MONITOR_HEALTH_URLS', 'MONITOR_METRICS_URL'):
            self.assertIn(setting, missing.stderr)
        opted = check({**base, 'MONITOR_OPTIONAL_CHECKS': 'endpoints metrics'})
        self.assertEqual(opted.returncode, 0, opted.stderr)
        self.assertNotEqual(check({**full, 'MONITOR_OPTIONAL_CHECKS': 'typo'}).returncode, 0)
        port = check({**full, 'MONITOR_WEBHOOK_URL': 'https://sink.invalid:port/private-fixture-token'})
        self.assertNotEqual(port.returncode, 0)
        self.assertNotIn('private-fixture-token', port.stdout + port.stderr)

    # --- Settings the deploy sends ----------------------------------------

    TOKEN = '123456789:private-fixture-bot'

    def stage_settings(self, chat=None):
        self.staged_monitor_env = 'MONITOR_EXPLORER_URL=https://wallet.example/explorer-api\nMONITOR_NAME=new\n'
        (self.stage / 'monitor.env').write_text(self.staged_monitor_env)
        sink = f'MONITOR_TELEGRAM_BOT_TOKEN={self.TOKEN}\n'
        if chat:
            sink += f'MONITOR_TELEGRAM_CHAT_ID={chat}\n'
        (self.stage / 'webhook.env').write_text(sink)
        return sink

    def systemd_runs(self):
        return [call for call in self.commands_run() if call[0] == 'systemd-run']

    def test_deploy_settings_find_the_group_test_it_and_replace_the_old(self):
        self.prepare_installer()
        sink = self.stage_settings()
        result = self.run_installer(FOUND_CHAT='-1004011', SERVICE_ACTIVE_STATE='activating')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('private-fixture', result.stdout + result.stderr)
        find, check, test, *changes = self.commands_run()
        self.assertEqual(find[-2:], ['-', '--find-telegram-chat'])
        self.assertEqual(test[-2:], ['-', '--test-alert'])
        self.assertIn('load_config', check[-1])
        for call in (check, test):
            # The candidates, not the installed settings.
            files = [arg.split('=', 1)[1] for arg in call if arg.startswith('--property=EnvironmentFile=')]
            self.assertEqual(len(files), 2, call)
            self.assertTrue(all('.new.' in name for name in files), files)
        self.assertEqual(changes[0], ['systemctl', 'show', '-p', 'UnitFileState', '--value', self.timer])
        # A run still going is stopped once the timer is, before the swap:
        # it must not deliver to the old destination.
        service = self.units[0]
        stops = [call for call in changes if call[:2] == ['systemctl', 'stop']]
        self.assertEqual(stops, [['systemctl', 'stop', self.timer], ['systemctl', 'stop', service]])
        self.assertLess(changes.index(['systemctl', 'stop', service]),
                        changes.index(['systemctl', 'daemon-reload']))
        self.assertEqual((self.config / 'monitor.env').read_text(), self.staged_monitor_env)
        self.assertEqual((self.config / 'webhook.env').read_text(), sink + 'MONITOR_TELEGRAM_CHAT_ID=-1004011\n')
        for name in ('monitor.env', 'webhook.env'):
            self.assertEqual((self.config / name).stat().st_mode & 0o777, 0o600)
        self.assert_no_leftovers()

        # The next deploy keeps the group and, its settings unchanged, sends
        # no test message.
        self.calls.unlink()
        self.installed_monitor.write_text('previous monitor')
        self.stage_settings()
        result = self.run_installer(FIND_EXIT='1', SERVICE_ACTIVE_STATE='activating')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.systemd_runs()), 1, 'the config check alone')
        self.assertNotIn(['systemctl', 'stop', self.units[0]], self.commands_run(), 'no run is stopped')
        self.assertEqual((self.config / 'webhook.env').read_text(), sink + 'MONITOR_TELEGRAM_CHAT_ID=-1004011\n')

    def test_a_group_id_from_the_deploy_is_used_as_given(self):
        self.prepare_installer()
        sink = self.stage_settings(chat='-1009')
        result = self.run_installer(FIND_EXIT='1')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual([call[-1] for call in self.systemd_runs()][1:], ['--test-alert'])
        self.assertEqual((self.config / 'webhook.env').read_text(), sink)

    def test_no_group_found_or_no_test_message_changes_nothing(self):
        for settings in ({'FIND_EXIT': '1'}, {'FOUND_CHAT': 'abc'}, {'FOUND_CHAT': '-1', 'TEST_ALERT_EXIT': '1'}):
            with self.subTest(settings):
                self.prepare_installer()
                self.stage_settings()
                result = self.run_installer(**settings)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('nothing was changed', result.stderr)
                self.assertNotIn(['systemctl', 'stop', self.timer], self.commands_run())
                self.assert_previous_release()
                self.assert_config_preserved(result)

    def test_a_destination_that_is_not_a_regular_file_changes_nothing(self):
        for name, make in (('webhook.env', lambda path: path.symlink_to(self.host / 'elsewhere')),
                           ('monitor.env', lambda path: os.mkfifo(path))):
            with self.subTest(name):
                self.prepare_installer()
                (self.host / 'elsewhere').write_text('kept')
                self.stage_settings(chat='-1009')
                target = self.config / name
                target.unlink()
                make(target)
                result = self.run_installer()
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f'{target} is not a regular file; nothing was changed', result.stderr)
                self.assertFalse(self.calls.exists(), 'nothing ran')
                self.assertTrue(target.is_symlink() or target.is_fifo())
                self.assertEqual((self.host / 'elsewhere').read_text(), 'kept')
                self.assert_previous_release()

    def test_a_failed_systemd_query_stops_the_install(self):
        # The timer's state (first query), then, with new alert settings,
        # the running service's (third): neither may read as stopped.
        for nth, settings in (('1', False), ('2', False), ('3', True)):
            with self.subTest(nth):
                self.prepare_installer()
                if settings:
                    self.stage_settings(chat='-1009')
                result = self.run_installer(SYSTEMCTL_FAIL_CALLS=f'show={nth}',
                                            SERVICE_ACTIVE_STATE='activating')
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                calls = self.commands_run()
                self.assertNotIn(['systemctl', 'daemon-reload'], calls)
                if nth == '3':
                    # The timer was stopped already: it starts again.
                    self.assertEqual(calls[-1], ['systemctl', 'start', self.timer])
                self.assert_previous_release()
                self.assert_config_preserved(result)

    def test_rollback_restores_the_previous_settings(self):
        self.prepare_installer()
        self.stage_settings(chat='-1009')
        result = self.run_installer(MV_FAIL=f'{self.timer}=1')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('restoring the previous release', result.stderr)
        self.assert_previous_release()
        self.assert_config_preserved(result)

    def test_without_a_token_or_settings_on_the_host_the_install_says_how(self):
        self.prepare_installer()
        (self.config / 'webhook.env').unlink()
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('MAINNET_MONITOR_TELEGRAM_BOT_TOKEN', result.stderr)
        self.assertFalse(self.calls.exists(), 'nothing ran')

    def test_the_deploy_step_sends_the_settings(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        work = Path(temporary.name)
        received, bin_dir = work / 'received', work / 'bin'
        received.mkdir()
        bin_dir.mkdir()
        for command, body in {
            'ssh': "import sys\nif 'mktemp' in sys.argv[-1]:\n    print('/tmp/glass-mainnet-monitor.AbCdEf1234')\n",
            'scp': ('import os, shutil, sys\n'
                    'for source in sys.argv[3:-1]:\n'
                    '    shutil.copy(source, os.environ["RECEIVED"])\n'),
        }.items():
            (bin_dir / command).write_text(f'#!{sys.executable}\n{body}')
            (bin_dir / command).chmod(0o755)
        step = workflow_step('Install the monitor on staging', Path(self.workflow).name)
        env = {**os.environ, 'PATH': f"{bin_dir}:{os.environ['PATH']}", 'RUNNER_TEMP': str(work),
               'RECEIVED': str(received), 'DEPLOY_HOST': 'staging.example', 'DEPLOY_HOST_KEY': 'key',
               'DEPLOY_SSH_KEY': 'key', 'MAINNET_WALLET_HOST': 'wallet.example',
               'TELEGRAM_BOT_TOKEN': self.TOKEN, 'TELEGRAM_CHAT_ID': '', 'TELEGRAM_TOPIC_ID': ''}

        def deploy(**settings):
            for path in received.iterdir():
                path.unlink()
            return subprocess.run(['bash', '-c', step], cwd=ROOT, capture_output=True, text=True,
                                  timeout=60, env={**env, **settings})
        result = deploy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        monitor_env = (received / 'monitor.env').read_text()
        self.assertIn('MONITOR_EXPLORER_URL="https://wallet.example/explorer-api"', monitor_env)
        self.assertNotIn('MAINNET_HOST', monitor_env)
        self.assertEqual((received / 'webhook.env').read_text(), f'MONITOR_TELEGRAM_BOT_TOKEN={self.TOKEN}\n')
        self.assertNotIn('private-fixture', result.stdout + result.stderr)

        given = deploy(TELEGRAM_CHAT_ID='-1009', TELEGRAM_TOPIC_ID='7')
        self.assertEqual(given.returncode, 0, given.stderr)
        self.assertEqual((received / 'webhook.env').read_text(),
                         f'MONITOR_TELEGRAM_BOT_TOKEN={self.TOKEN}\nMONITOR_TELEGRAM_CHAT_ID=-1009\n'
                         'MONITOR_TELEGRAM_TOPIC_ID=7\n')
        kept = deploy(TELEGRAM_BOT_TOKEN='')
        self.assertEqual(kept.returncode, 0, kept.stderr)
        self.assertFalse((received / 'webhook.env').exists(), 'the host keeps its own')
        for bad in ({'TELEGRAM_BOT_TOKEN': 'x\nMONITOR_WEBHOOK_URL=y'}, {'TELEGRAM_CHAT_ID': '1; x'},
                    {'TELEGRAM_TOPIC_ID': 'Monitor'}, {'TELEGRAM_TOPIC_ID': '0'},
                    {'MAINNET_WALLET_HOST': 'a/b'}):
            refused = deploy(**bad)
            self.assertNotEqual(refused.returncode, 0, bad)
            self.assertFalse((received / 'webhook.env').exists(), bad)

    def test_failed_config_check_leaves_previous_install_in_place(self):
        self.prepare_installer()
        result = self.run_installer(CHECK_CONFIG_EXIT='2')
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.commands_run()
        self.assertEqual(len(calls), 1, calls)
        self.assertEqual(calls[0][0], 'systemd-run')
        self.assertEqual(self.installed_monitor.read_text(), 'previous monitor')
        for name in self.units:
            self.assertEqual((self.installed_units / name).read_text(), f'previous {name}')
        self.assert_config_preserved(result)


if __name__ == '__main__':
    unittest.main()
