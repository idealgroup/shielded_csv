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
from test_main_faucet import copy_main_fixture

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
        self.main = (ROOT / '.github/workflows/deploy.yml').read_text()
        self.dev = (ROOT / '.github/workflows/deploy-staging.yml').read_text()

    def test_main_runs_only_by_hand_and_calls_dev_only_after_a_successful_in_place_deploy(self):
        events = block(self.main, 'on')
        # wallet.shieldedcsv.com serves real users from the mainnet launch,
        # so a merge must never deploy either network.
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        self.assertNotRegex(events, r'(?m)^  (?!workflow_dispatch:)\S',
                            'Deploy must have no trigger but a manual dispatch')
        jobs = block(self.main, 'jobs')
        main_job = block(jobs, 'deploy', 2)
        dev_job = block(jobs, 'deploy-dev', 2)
        self.assertIn('runs-on:', main_job)
        self.assertEqual(expression(value(main_job, 'if', 4)),
                         "github.ref == 'refs/heads/main' && !inputs.recover_faucet",
                         'main deploy must run from main and skip wallet recovery runs')
        recovery_job = block(jobs, 'recover-faucet', 2)
        self.assertEqual(expression(value(recovery_job, 'if', 4)),
                         "github.ref == 'refs/heads/main' && github.event_name == 'workflow_dispatch' && inputs.recover_faucet")
        self.assertIn(value(dev_job, 'needs', 4), ['deploy', '[deploy]'])
        self.assertEqual(expression(value(dev_job, 'if', 4)), 'success() && !inputs.reset_network')
        self.assertEqual(value(dev_job, 'uses', 4), './.github/workflows/deploy-staging.yml',
                         'dev-wallet uses the actual staging host')
        self.assertEqual(value(dev_job, 'secrets', 4), 'inherit')
        self.assertNotRegex(value(dev_job, 'if', 4) or '', r'\b(?:always|failure|cancelled)\s*\(',
                            'dev must not bypass a failed/cancelled main deployment')
        self.assertIn(value(dev_job, 'continue-on-error', 4), [None, 'false'])

    def test_main_refuses_the_mainnet_host_before_copying_anything(self):
        job = block(block(self.main, 'jobs'), 'deploy', 2)
        names = re.findall(r'(?m)^      - name: (.+)$', job)
        refuse = names.index('Refuse the Bitcoin mainnet host')
        self.assertEqual(names[refuse - 1], 'Set up ssh')
        self.assertEqual(names[refuse + 1], 'Copy binary, config, units, app and DA key')
        remote = re.search(r"deploy \\\n\s+'([^']+)'", workflow_step('Refuse the Bitcoin mainnet host'))[1]
        with tempfile.TemporaryDirectory() as root:
            local = remote.replace(' /etc/', f' {root}/etc/')
            run = lambda: subprocess.run(['sh', '-c', local], capture_output=True, text=True)
            self.assertEqual(run().returncode, 0, 'a host without the mainnet network is deployed to')
            for marker in ['etc/glasscoins/glass_coins_mainnet.toml', 'etc/glasscoins/network-mainnet',
                           'etc/systemd/system/glasscoins-node-mainnet.service']:
                with self.subTest(marker=marker):
                    path = Path(root) / marker
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text('')
                    self.assertNotEqual(run().returncode, 0)
                    path.unlink()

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
        main_jobs = block(self.main, 'jobs')
        for name, job in [
            ('main', block(main_jobs, 'deploy', 2)),
            ('recovery', block(main_jobs, 'recover-faucet', 2)),
            ('staging', block(block(self.dev, 'jobs'), 'deploy', 2)),
        ]:
            with self.subTest(job=name):
                actions = re.findall(r'(?ms)^      - uses: actions/checkout@[^\n]+\n(.*?)(?=^      - |\Z)', job)
                self.assertEqual(len(actions), 1)
                self.assertIn(value(actions[0], 'ref', 10), [None, '${{ github.sha }}'],
                              'checkout must use the caller event SHA, not a floating deployment branch')

    def test_dev_keeps_its_host_environment_and_a_distinct_non_cancelling_lock(self):
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertEqual(value(job, 'environment', 4), 'staging')
        self.assertEqual(value(job, 'runs-on', 4), '[self-hosted, chat-demo]')
        self.assertIn('${{ vars.DEPLOY_HOST }}', job)
        self.assertIn('${{ secrets.DEPLOY_SSH_KEY }}', job)
        main_lock = block(self.main, 'concurrency')
        dev_lock = block(self.dev, 'concurrency')
        self.assertEqual(value(dev_lock, 'group', 2), 'deploy-staging')
        self.assertNotEqual(value(main_lock, 'group', 2), value(dev_lock, 'group', 2),
                            'the child must not wait on or cancel its caller concurrency group')
        self.assertEqual(value(main_lock, 'cancel-in-progress', 2), 'false')
        self.assertEqual(value(dev_lock, 'cancel-in-progress', 2), 'false')

    def build_main(self, enabled, edit_config=None, fails=False, service_key=SERVICE_KEY):
        step = workflow_step('Build the web app')
        network_sed = re.search(r"(?ms)^sed -i .*?client/network.json$", step).group()
        configure = re.search(r'(?m)^python3 ../deploy/configure-main-faucet\.py .*$', step).group()
        host_sed = re.search(r"(?ms)^sed -i 's#https://DEPLOY_HOST.*?glass_coins\.toml$", step).group()
        identity = re.search(r'(?m)^python3 ../deploy/network-identity\.py .*$', step).group()
        self.assertEqual(identity, 'python3 ../deploy/network-identity.py ../deploy/glass_coins.toml client/network.json')
        commands = [bsd(network_sed), configure.replace('python3 ', sys.executable + ' ', 1),
                    identity.replace('python3 ', sys.executable + ' ', 1), bsd(host_sed)]
        script = '\n'.join(commands).replace('${{ vars.DEPLOY_HOST }}', 'wallet.shieldedcsv.com')
        script = script.replace('${{ env.FAUCET_HOST }}', faucet_host(self.main))
        self.assertNotIn('${{', script)
        env = {**os.environ, 'HOST': 'wallet.shieldedcsv.com', 'FAUCET_HOST': faucet_host(self.main),
               'FAUCET_SOCIAL_ENABLED': enabled, 'GITHUB_SHA': '65d314904aa1b2c3d4e5f60718293a4b5c6d7e8f'}
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            copy_main_fixture(root)
            config = root / 'deploy/glass_coins.toml'
            if service_key is not None:
                config.write_text(config.read_text().replace(
                    'service_key = "VALIDATOR_SERVICE_KEY"', f'service_key = "{service_key}"'))
            if edit_config:
                config.write_text(edit_config(config.read_text()))
            result = subprocess.run(['bash', '-ec', script], cwd=root / 'web', env=env,
                                    capture_output=True, text=True)
            if fails:
                self.assertNotEqual(result.returncode, 0, result.stdout)
                return result.stderr
            self.assertEqual(result.returncode, 0, result.stderr)
            return (json.loads((root / 'web/client/network.json').read_text()),
                    (root / 'deploy/Caddyfile').read_text(), (root / 'deploy/glass_coins.toml').read_text())

    def test_main_build_configures_the_faucet_trusted_wallet_origin(self):
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled):
                network, _, _ = self.build_main(enabled)
                origin = 'https://faucet.shieldedcsv.com' if enabled == 'true' else 'https://wallet.shieldedcsv.com'
                self.assertEqual(network['faucet_wallet_origin'], 'https://wallet.shieldedcsv.com')
                self.assertEqual(network['faucet'], origin + '/faucet')
                self.assertEqual(network['faucet_page'], origin + ('/' if enabled == 'true' else '/faucet-page'))
                self.assertEqual(network['captcha'], 'https://wallet.shieldedcsv.com/create')
                self.assertEqual(network['metrics'], 'https://wallet.shieldedcsv.com/metrics')
                self.assertEqual(network['chain'], 'test')
                # Report an issue: the app server's route, and the context
                # reports attach.
                self.assertEqual(network['report'], 'https://wallet.shieldedcsv.com/report')
                self.assertEqual(network['network'], 'main')
                self.assertEqual(network['build'], '65d3149')
                # The wallet's network identity is the node's: same marker
                # as the config deployed beside it.
                top = (ROOT / 'deploy/glass_coins.toml').read_text().split('\n[', 1)[0]
                self.assertEqual(network['marker'],
                                 re.search(r'(?m)^marker = "([0-9a-f]*)"$', top).group(1))
                # So is the publisher it pins, which the identity covers too.
                publisher = (ROOT / 'deploy/glass_coins.toml').read_text().split('\n[publisher]\n', 1)[1].split('\n[', 1)[0]
                self.assertEqual(network['publisher_key'],
                                 re.search(r'(?m)^pubkey = "([0-9a-f]{64})"$', publisher).group(1))

    def test_main_build_pins_the_publisher_key_the_node_config_sets(self):
        # A custom publisher key (GLASS_PUBLISHER_SECRET) needs `pubkey` in
        # deploy/glass_coins.toml changed to match, or the node refuses to
        # start; the app must then pin that key, not the checked-in one.
        demo = json.loads((ROOT / 'web/client/network.json').read_text())['publisher_key']
        custom = 'c0ffee' + '1' * 58
        replace = lambda value: lambda config: re.sub(
            r'(?m)^(pubkey = )"466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27"$',
            lambda match: match.group(1) + value, config, count=1)
        for written in [f'"{custom}"', f'"{custom.upper()}"  # the custom publisher']:
            with self.subTest(pubkey=written):
                network, _, _ = self.build_main('false', replace(written))
                self.assertNotEqual(demo, custom)
                self.assertEqual(network['publisher_key'], custom)
        # The validator section's key is not the publisher's.
        network, _, _ = self.build_main('false', service_key='dd' * 49)
        self.assertEqual(network['publisher_key'], demo)
        # A key the build cannot determine fails it instead of keeping the
        # checked-in one: unset (the node derives it from a secret the build
        # does not have), a placeholder, not a key, or set twice.
        for broken in ['', '"L2_PUBLISHER_PUBKEY"', '"466d"', f"'{custom}'",
                       f'"{custom}"\npubkey = "{custom}"']:
            with self.subTest(pubkey=broken):
                edit = replace(broken) if broken else (lambda config: re.sub(
                    r'(?m)^pubkey = "466d[0-9a-f]*"\n', '', config, count=1))
                stderr = self.build_main('false', edit, fails=True)
                self.assertIn('pubkey', stderr)

    def test_main_build_takes_the_validator_key_windows_and_sequencing_from_the_node_config(self):
        # The validator's service key (`glass node keygen`) and other consensus
        # windows in deploy/glass_coins.toml are the node's network: the app
        # must pin that key and derive its identity under those windows, not
        # keep the checked-in local ones.
        local = json.loads((ROOT / 'web/client/network.json').read_text())
        custom = 'DD' * 49
        def edit(config):
            config = re.sub(r'(?m)^max_anchor_age = 100$', 'max_anchor_age = 90', config)
            return re.sub(r'(?m)^uniqueness_window = 200$', 'uniqueness_window = 300  # B', config)
        network, _, _ = self.build_main('false', edit, service_key=custom)
        custom = custom.lower()
        self.assertNotEqual(local['validator'], custom)
        self.assertEqual(network['validator'], custom)
        self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), (300, 90))
        self.assertNotIn('sequencing', network)
        self.assertEqual(network['publisher_key'], local['publisher_key'])
        # Unset windows are the node's defaults; validator sequencing is
        # written. There the validator is the publisher, so the config names
        # no publisher key of its own, and the app pins none.
        network, _, _ = self.build_main('false', lambda config: re.sub(
            r'(?m)^(uniqueness_window|max_anchor_age|pubkey = "466d[0-9a-f]*") *.*\n', '', config).replace(
            'marker = "5c07"', 'marker = "5c07"\nsequencing = "validator"'))
        self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), (10000, 100))
        self.assertEqual(network['sequencing'], 'validator')
        self.assertNotIn('publisher_key', network)
        # One that names a separate publisher key stops the build, as the
        # node refuses to start with it.
        stderr = self.build_main('false', lambda config: config.replace(
            'marker = "5c07"', 'marker = "5c07"\nsequencing = "validator"'), fails=True)
        self.assertIn('[publisher] pubkey', stderr)
        # So is a validator key or a window the build cannot read: it fails.
        # A wrong-length key (a BIP340 key's 32 bytes among them) names the
        # setting and what to put there.
        for broken in ['b0' * 48, 'b0' * 32, 'zz' * 49, 'b0' * 50]:
            with self.subTest(service_key=broken):
                stderr = self.build_main('false', service_key=broken, fails=True)
                self.assertIn('[validator] service_key', stderr)
                self.assertIn('98 hex digits', stderr)
        for broken in [lambda c: re.sub(r'(?m)^max_anchor_age = 100$', 'max_anchor_age = 1_00', c),
                       lambda c: re.sub(r'(?m)^max_anchor_age = 100$', 'max_anchor_age = 201', c),
                       lambda c: re.sub(r'(?m)^max_anchor_age = 100$', '"max_anchor_age" = 90', c),
                       lambda c: re.sub(r'(?m)^marker = "5c07"$', r'"\\u006darker" = "5c07"', c)]:
            with self.subTest(broken=broken):
                self.build_main('false', broken, fails=True)

    def test_a_placeholder_service_key_stops_the_build(self):
        # No service key exists for main yet: the shipped config's placeholder
        # stops the app build, naming the setting and `glass node keygen`,
        # instead of building an app that pins no key its node signs with.
        stderr = self.build_main('false', service_key=None, fails=True)
        self.assertIn('[validator] service_key', stderr)
        self.assertIn('glass node keygen', stderr)
        self.assertNotIn('Traceback', stderr)

    def test_no_workflow_carries_a_validator_secret_or_seed(self):
        # The validator signs with a key file made offline and kept on its
        # host: no env file a workflow writes names a validator secret or
        # the service seed.
        for name in ['deploy.yml', 'deploy-staging.yml', 'build-mainnet.yml', 'deploy-mainnet.yml',
                     'mainnet-build-fit.yml']:
            text = (ROOT / '.github/workflows' / name).read_text().split('\njobs:', 1)[1]
            for secret in ['VALIDATOR_SECRET', 'GLASS_SERVICE_SEED', 'service_key_file']:
                with self.subTest(workflow=name, secret=secret):
                    self.assertNotIn(secret, text)
        copy = workflow_step('Copy binary, config, units, app and DA key')
        node_env = copy.split(') > node.env', 1)[0].rsplit('(', 1)[1]
        self.assertEqual(re.findall(r"printf '([A-Z_]+)=", node_env), ['GLASS_DA_SECRET', 'GLASS_PUBLISHER_SECRET'])

    def test_each_workflow_names_its_faucet_host_once(self):
        main_host = re.compile(r'(?<![\w-])faucet\.shieldedcsv\.com')
        dev_host = re.compile(r'dev-faucet\.shieldedcsv\.com')
        self.assertEqual(faucet_host(self.main), 'faucet.shieldedcsv.com')
        self.assertEqual(faucet_host(self.dev), 'dev-faucet.shieldedcsv.com')
        self.assertEqual(len(main_host.findall(self.main)), 1)
        self.assertEqual(len(dev_host.findall(self.main)), 0)
        self.assertEqual(len(dev_host.findall(self.dev)), 1)
        self.assertEqual(len(main_host.findall(self.dev)), 0)
        # Main sets it for the whole workflow; staging in its own job, so
        # that it never depends on what a caller's env does or does not pass.
        self.assertRegex(block(self.main, 'env'), r'(?m)^  FAUCET_HOST: faucet\.shieldedcsv\.com$')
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

    def test_main_deploy_substitutes_both_hosts_into_caddy_and_config(self):
        for enabled in ['false', 'true']:
            with self.subTest(social_enabled=enabled):
                _, caddy, config = self.build_main(enabled)
                origin = 'https://faucet.shieldedcsv.com' if enabled == 'true' else 'https://wallet.shieldedcsv.com'
                self.assertEqual(bool(re.search(r'(?m)^https://faucet\.shieldedcsv\.com \{$', caddy)), enabled == 'true')
                self.assertRegex(caddy, r'(?m)^https://wallet\.shieldedcsv\.com \{$')
                faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
                self.assertIn(f'url = "{origin}/faucet"', faucet)
                self.assertIn(f'app = "{origin + ("/" if enabled == "true" else "/faucet-page")}"', faucet)
                self.assertIn('issuer = "https://wallet.shieldedcsv.com/faucet"', faucet,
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
        script = workflow_step('Check HTTPS').replace('${{ vars.DEPLOY_HOST }}', 'wallet.shieldedcsv.com')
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
                self.assertIn('https://wallet.shieldedcsv.com/faucet/status', urls)
                for health in ['vrpc', 'validator', 'courier']:
                    self.assertIn(f'https://wallet.shieldedcsv.com/{health}/health', urls)
                for url in ['https://faucet.shieldedcsv.com/', 'https://faucet.shieldedcsv.com/faucet/status']:
                    self.assertEqual(url in urls, enabled == 'true')

    def test_staging_deploy_substitutes_both_hosts_into_caddy_config_and_app(self):
        step = workflow_step('Build the web app', 'deploy-staging.yml')
        build = re.search(r'(?m)^python3 deploy/staging/network-json\.py .*$', step).group()
        sed = re.search(r'(?ms)^sed -i -e "s#DEPLOY_HOST.*?site\.caddy$', step).group()
        env = {'PATH': '/usr/bin:/bin', 'STAGING_VALIDATOR_SERVICE_KEY': SERVICE_KEY,
               'DEPLOY_HOST': 'dev-wallet.shieldedcsv.com',
               'FAUCET_HOST': faucet_host(self.dev), 'GITHUB_SHA': '65d314904aa1b2c3d4e5f60718293a4b5c6d7e8f'}
        import sys
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'deploy/staging').mkdir(parents=True)
            (root / 'web/client').mkdir(parents=True)
            for name in ['glass_coins.toml', 'site.caddy', 'network-json.py']:
                (root / 'deploy/staging' / name).write_text((STAGING_DIR / name).read_text())
            (root / 'deploy/node_config.py').write_text((ROOT / 'deploy/node_config.py').read_text())
            (root / 'web/client/network.json').write_text((ROOT / 'web/client/network.json').read_text())
            config = root / 'deploy/staging/glass_coins.toml'
            script = bsd(sed) + '\n' + build.replace('python3 ', f'{sys.executable} ', 1)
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
