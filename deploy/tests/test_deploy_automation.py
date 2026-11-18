"""One main revision deploys main before the independent dev-wallet host.

These checks read workflow control fields; they never dispatch a run or use
the deployment credentials. The legacy validator-demo network is separate
from dev-wallet and is deliberately outside this automatic pipeline.
"""
import importlib.util
import json
import os
import re
import tempfile
from pathlib import Path
import subprocess
import sys
import unittest

from deploy_test_support import ROOT, workflow_step
from test_main_faucet import copy_main_fixture

STAGING_DIR = ROOT / 'deploy/staging'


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
        self.main = (ROOT / '.github/workflows/deploy.yml').read_text()
        self.dev = (ROOT / '.github/workflows/deploy-staging.yml').read_text()

    def test_main_automatically_calls_dev_only_after_successful_main_deploy(self):
        events = block(self.main, 'on')
        self.assertIn('main', value(block(events, 'push', 2), 'branches', 4))
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        jobs = block(self.main, 'jobs')
        main_job = block(jobs, 'deploy', 2)
        dev_job = block(jobs, 'deploy-dev', 2)
        self.assertIn('runs-on:', main_job)
        self.assertEqual(expression(value(main_job, 'if', 4)), "github.ref == 'refs/heads/main'",
                      'manual runs must not deploy an arbitrary branch with production credentials')
        self.assertIn(value(dev_job, 'needs', 4), ['deploy', '[deploy]'])
        self.assertEqual(value(dev_job, 'uses', 4), './.github/workflows/deploy-staging.yml',
                         'dev-wallet uses the actual staging host, not the legacy validator-demo network')
        self.assertEqual(value(dev_job, 'secrets', 4), 'inherit')
        self.assertNotRegex(value(dev_job, 'if', 4) or '', r'\b(?:always|failure|cancelled)\s*\(',
                            'dev must not bypass a failed/cancelled main deployment')
        self.assertIn(value(dev_job, 'continue-on-error', 4), [None, 'false'])

    def test_dev_is_reusable_or_manually_dispatched_without_a_competing_push(self):
        events = block(self.dev, 'on')
        self.assertRegex(events, r'(?m)^  workflow_call:')
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        self.assertNotRegex(events, r'(?m)^  (?:push|pull_request|workflow_run):',
                            'an independent event must not race the parent deployment chain')
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        # Called from deploy.yml it runs for main only; a manual dispatch
        # deploys whichever ref was dispatched, for a try before merging.
        self.assertEqual(expression(value(job, 'if', 4)),
                         "github.ref == 'refs/heads/main' || github.event_name == 'workflow_dispatch'")

    def test_checkout_cannot_float_to_a_different_revision_from_the_caller(self):
        for name, source in [('main', self.main), ('dev', self.dev)]:
            with self.subTest(workflow=name):
                actions = re.findall(r'(?ms)^      - uses: actions/checkout@[^\n]+\n(.*?)(?=^      - |\Z)', source)
                self.assertEqual(len(actions), 1)
                self.assertIn(value(actions[0], 'ref', 10), [None, '${{ github.sha }}'],
                              'checkout must use the caller event SHA, not a floating deployment branch')
        call = block(block(self.main, 'jobs'), 'deploy-dev', 2)
        self.assertNotIn('deploy-l2.yml', call)
        self.assertNotIn('validator-demo', block(self.dev, 'on'))

    def test_dev_keeps_its_host_environment_and_a_distinct_non_cancelling_lock(self):
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertEqual(value(job, 'environment', 4), 'staging')
        self.assertEqual(value(job, 'runs-on', 4), '[self-hosted, chat-demo]')
        self.assertIn('${{ vars.DEPLOY_HOST }}', job)
        self.assertIn('${{ secrets.DEPLOY_SSH_KEY }}', job)
        self.assertNotIn('environment: l2-demo', job)
        self.assertNotIn('secrets.GLASS_L2_DA_SECRET', job)
        main_lock = block(self.main, 'concurrency')
        dev_lock = block(self.dev, 'concurrency')
        self.assertEqual(value(dev_lock, 'group', 2), 'deploy-staging')
        self.assertNotEqual(value(main_lock, 'group', 2), value(dev_lock, 'group', 2),
                            'the child must not wait on or cancel its caller concurrency group')
        self.assertEqual(value(main_lock, 'cancel-in-progress', 2), 'false')
        self.assertEqual(value(dev_lock, 'cancel-in-progress', 2), 'false')

    def build_main(self, enabled):
        step = workflow_step('Build the web app')
        network_sed = re.search(r"(?ms)^sed -i .*?client/network.json$", step).group()
        configure = re.search(r'(?m)^python3 ../deploy/configure-main-faucet\.py .*$', step).group()
        host_sed = re.search(r"(?ms)^sed -i 's#https://DEPLOY_HOST.*?glass_coins\.toml$", step).group()
        commands = [bsd(network_sed), configure.replace('python3 ', sys.executable + ' ', 1), bsd(host_sed)]
        script = '\n'.join(commands).replace('${{ vars.DEPLOY_HOST }}', 'wallet.ideal.group')
        script = script.replace('${{ env.FAUCET_HOST }}', faucet_host(self.main))
        self.assertNotIn('${{', script)
        env = {**os.environ, 'HOST': 'wallet.ideal.group', 'FAUCET_HOST': faucet_host(self.main),
               'FAUCET_SOCIAL_ENABLED': enabled}
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            copy_main_fixture(root)
            result = subprocess.run(['bash', '-ec', script], cwd=root / 'web', env=env,
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            return (json.loads((root / 'web/client/network.json').read_text()),
                    (root / 'deploy/Caddyfile').read_text(), (root / 'deploy/glass_coins.toml').read_text())

    def test_main_build_configures_the_faucet_trusted_wallet_origin(self):
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled):
                network, _, _ = self.build_main(enabled)
                origin = 'https://faucet.ideal.group' if enabled == 'true' else 'https://wallet.ideal.group'
                self.assertEqual(network['faucet_wallet_origin'], 'https://wallet.ideal.group')
                self.assertEqual(network['faucet'], origin + '/faucet')
                self.assertEqual(network['faucet_page'], origin + ('/' if enabled == 'true' else '/faucet-page'))
                self.assertEqual(network['captcha'], 'https://wallet.ideal.group/create')
                self.assertEqual(network['metrics'], 'https://wallet.ideal.group/metrics')
                self.assertEqual(network['chain'], 'test')

    def test_each_workflow_names_its_faucet_host_once(self):
        main_host = re.compile(r'(?<![\w-])faucet\.ideal\.group')
        dev_host = re.compile(r'dev-faucet\.ideal\.group')
        self.assertEqual(faucet_host(self.main), 'faucet.ideal.group')
        self.assertEqual(faucet_host(self.dev), 'dev-faucet.ideal.group')
        self.assertEqual(len(main_host.findall(self.main)), 1)
        self.assertEqual(len(dev_host.findall(self.main)), 0)
        self.assertEqual(len(dev_host.findall(self.dev)), 1)
        self.assertEqual(len(main_host.findall(self.dev)), 0)
        # Main sets it for the whole workflow; staging in its own job, so
        # that it never depends on what a caller's env does or does not pass.
        self.assertRegex(block(self.main, 'env'), r'(?m)^  FAUCET_HOST: faucet\.ideal\.group$')
        dev_job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertRegex(block(dev_job, 'env', 4), r'(?m)^      FAUCET_HOST: dev-faucet\.ideal\.group$')
        for name in ['deploy/Caddyfile', 'deploy/faucet.caddy', 'deploy/glass_coins.toml', 'deploy/staging/site.caddy',
                     'deploy/staging/glass_coins.toml', 'deploy/staging/network-json.py']:
            with self.subTest(file=name):
                self.assertNotRegex((ROOT / name).read_text(), r'faucet\.ideal\.group',
                                    'the host comes from the workflow, in place of FAUCET_HOST')
        # Neither placeholder is part of the other or of a host, so the
        # substitutions do not depend on their order.
        for placeholder, other in [('FAUCET_HOST', 'DEPLOY_HOST'), ('DEPLOY_HOST', 'FAUCET_HOST')]:
            self.assertNotIn(placeholder, other)
            for host in ['faucet.ideal.group', 'dev-faucet.ideal.group', 'wallet.ideal.group']:
                self.assertNotIn(placeholder, host)

    def test_main_deploy_substitutes_both_hosts_into_caddy_and_config(self):
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled):
                _, caddy, config = self.build_main(enabled)
                origin = 'https://faucet.ideal.group' if enabled == 'true' else 'https://wallet.ideal.group'
                self.assertEqual(bool(re.search(r'(?m)^https://faucet\.ideal\.group \{$', caddy)), enabled == 'true')
                self.assertRegex(caddy, r'(?m)^https://wallet\.ideal\.group \{$')
                faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
                self.assertIn(f'url = "{origin}/faucet"', faucet)
                self.assertIn(f'app = "{origin + ("/" if enabled == "true" else "/faucet-page")}"', faucet)
                self.assertIn('issuer = "https://wallet.ideal.group/faucet"', faucet,
                              'the token issuer keeps the wallet host name in both modes')
                for text in [caddy, config]:
                    self.assertNotIn('https://FAUCET_HOST', text)
                    self.assertNotIn('https://DEPLOY_HOST', text)
                    self.assertNotIn('FAUCET_APP_URL', text)

    def test_main_social_login_is_off_by_default_and_only_one_setting_enables_it(self):
        default = value(block(self.main, 'env'), 'FAUCET_SOCIAL_ENABLED', 2)
        self.assertIn(default, ["'false'", '"false"'], 'quote the default so workflow env receives a string')
        section = self.main.split("      - name: Configure the faucet's campaign and sign-ins\n", 1)[1].split('      - name:', 1)[0]
        self.assertEqual(expression(value(section, 'if', 8)), "env.FAUCET_SOCIAL_ENABLED == 'true'",
                         'repository campaign settings alone must not activate main social login')
        build = workflow_step('Build the web app')
        self.assertLess(build.index('configure-main-faucet.py'), build.index('npm run build'))
        self.assertIn('"$FAUCET_SOCIAL_ENABLED"', build)
        # Welcome-only main still runs its existing faucet and app services.
        self.assertNotIn('FAUCET_SOCIAL_ENABLED', workflow_step('Install and restart the faucet'))
        self.assertNotIn('FAUCET_SOCIAL_ENABLED', workflow_step('Install and restart the app'))
        self.assertNotIn('FAUCET_SOCIAL_ENABLED', self.dev, 'main switch must not control staging')

    def test_main_https_checks_follow_social_mode_without_requiring_its_domain_when_off(self):
        script = workflow_step('Check HTTPS').replace('${{ vars.DEPLOY_HOST }}', 'wallet.ideal.group')
        script = script.replace('${{ env.FAUCET_HOST }}', faucet_host(self.main))
        self.assertNotIn('${{', script)
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                log = root / 'curl.jsonl'
                curl = root / 'curl'
                curl.write_text('#!' + sys.executable + '\nimport json, os, sys\nwith open(os.environ["CURL_LOG"], "a") as log: log.write(json.dumps(sys.argv[1:]) + "\\n")\n')
                curl.chmod(0o755)
                env = {**os.environ, 'PATH': str(root) + os.pathsep + os.environ['PATH'],
                       'CURL_LOG': str(log), 'FAUCET_SOCIAL_ENABLED': enabled, 'FAUCET_HOST': faucet_host(self.main)}
                result = subprocess.run(['bash', '-ec', script], env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                urls = [arg for args in calls for arg in args if arg.startswith('https://')]
                self.assertIn('https://wallet.ideal.group/faucet/status', urls)
                for health in ['vrpc', 'validator', 'courier']:
                    self.assertIn(f'https://wallet.ideal.group/{health}/health', urls)
                for url in ['https://faucet.ideal.group/', 'https://faucet.ideal.group/faucet/status']:
                    self.assertEqual(url in urls, enabled == 'true')

    # network-json.py reads [names] with a TOML parser: Python 3.11's, or
    # tomli (found on PYTHONPATH, which is passed through) on an older one.
    @unittest.skipUnless(importlib.util.find_spec('tomllib') or importlib.util.find_spec('tomli'),
                         'needs Python 3.11 or tomli, as the staging build does')
    def test_staging_deploy_substitutes_both_hosts_into_caddy_config_and_app(self):
        step = workflow_step('Build the web app', 'deploy-staging.yml')
        build = re.search(r'(?m)^python3 deploy/staging/network-json\.py .*$', step).group()
        sed = re.search(r'(?ms)^sed -i -e "s#DEPLOY_HOST.*?site\.caddy$', step).group()
        env = {'PATH': '/usr/bin:/bin', 'DEPLOY_HOST': 'dev-wallet.ideal.group',
               'FAUCET_HOST': faucet_host(self.dev)}
        if 'PYTHONPATH' in os.environ:
            env['PYTHONPATH'] = os.environ['PYTHONPATH']
        import sys
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'deploy/staging').mkdir(parents=True)
            (root / 'web/client').mkdir(parents=True)
            for name in ['glass_coins.toml', 'site.caddy', 'network-json.py']:
                (root / 'deploy/staging' / name).write_text((STAGING_DIR / name).read_text())
            (root / 'web/client/network.json').write_text((ROOT / 'web/client/network.json').read_text())
            result = subprocess.run(['bash', '-c', build.replace('python3 ', f'{sys.executable} ', 1)],
                                    cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            result = subprocess.run(['bash', '-c', bsd(sed)], cwd=root / 'web', env=env,
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            network = json.loads((root / 'web/client/network.json').read_text())
            caddy = (root / 'deploy/staging/site.caddy').read_text()
            config = (root / 'deploy/staging/glass_coins.toml').read_text()
        self.assertEqual(network['faucet'], 'https://dev-faucet.ideal.group/faucet')
        self.assertEqual(network['faucet_page'], 'https://dev-faucet.ideal.group/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://dev-wallet.ideal.group')
        self.assertRegex(caddy, r'(?m)^dev-faucet\.ideal\.group \{$')
        self.assertRegex(caddy, r'(?m)^dev-wallet\.ideal\.group \{$')
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('url = "https://dev-faucet.ideal.group/faucet"', faucet)
        self.assertIn('app = "https://dev-faucet.ideal.group/"', faucet)
        self.assertIn('issuer = "https://dev-wallet.ideal.group/faucet"', faucet,
                      'the token issuer keeps the wallet host name')
        # Tips: the names service on the faucet's host, its sign-in back on
        # the wallet's.
        self.assertEqual(network['names'], 'https://dev-faucet.ideal.group/faucet/names')
        names = config.split('\n[names]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('app = "https://dev-wallet.ideal.group/"', names)
        for text in [caddy, config]:
            self.assertNotIn('FAUCET_HOST', text)
            self.assertNotIn('DEPLOY_HOST', text)

    def test_last_step_extraction_stops_before_the_reusable_job(self):
        cleanup = workflow_step('Remove the ssh key and config')
        self.assertEqual(cleanup, 'rm -rf "$RUNNER_TEMP/deploy-ssh"\n',
                         'the next job mapping must never become shell source')
        checked = subprocess.run(['bash', '-n'], input=cleanup, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_staging_heredoc_extraction_preserves_the_remote_payload(self):
        script = workflow_step('Install and restart the node', 'deploy-staging.yml')
        self.assertIn("<<'REMOTE'", script)
        self.assertIn('stage=$1', script)
        self.assertRegex(script, r'(?m)^\s*REMOTE\s*$')
        self.assertNotIn('      - name:', script)
        checked = subprocess.run(['bash', '-n'], input=script, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)


if __name__ == '__main__':
    unittest.main()
