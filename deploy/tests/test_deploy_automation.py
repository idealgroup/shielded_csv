"""One main revision deploys main before the independent dev-wallet host.

These checks read workflow control fields; they never dispatch a run or use
the deployment credentials. The pipeline runs only when dispatched by hand.
"""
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

    def test_main_runs_only_by_hand_and_calls_dev_only_after_successful_main_deploy(self):
        events = block(self.main, 'on')
        # wallet.shieldedcsv.com serves real users from the mainnet launch:
        # no merge may redeploy anything.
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
            for marker in ['etc/shieldedcsv/shielded_csv_mainnet.toml', 'etc/shieldedcsv/network-mainnet',
                           'etc/systemd/system/shieldedcsv-node-mainnet.service']:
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
        host_sed = re.search(r"(?ms)^sed -i 's#https://DEPLOY_HOST.*?shielded_csv\.toml$", step).group()
        identity = re.search(r'(?m)^python3 ../deploy/network-identity\.py .*$', step).group()
        self.assertEqual(identity, 'python3 ../deploy/network-identity.py ../deploy/shielded_csv.toml client/network.json')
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
            config = root / 'deploy/shielded_csv.toml'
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
                    (root / 'deploy/Caddyfile').read_text(), (root / 'deploy/shielded_csv.toml').read_text())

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
                top = (ROOT / 'deploy/shielded_csv.toml').read_text().split('\n[', 1)[0]
                self.assertEqual(network['marker'],
                                 re.search(r'(?m)^marker = "([0-9a-f]*)"$', top).group(1))
                # So is the publisher it pins, which the identity covers too.
                publisher = (ROOT / 'deploy/shielded_csv.toml').read_text().split('\n[publisher]\n', 1)[1].split('\n[', 1)[0]
                self.assertEqual(network['publisher_key'],
                                 re.search(r'(?m)^pubkey = "([0-9a-f]{64})"$', publisher).group(1))

    def test_main_build_pins_the_publisher_key_the_node_config_sets(self):
        # A custom publisher key (SHIELDED_CSV_PUBLISHER_SECRET) needs `pubkey` in
        # deploy/shielded_csv.toml changed to match, or the node refuses to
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
        # The validator's service key (`shielded_csv node keygen`) and other consensus
        # windows in deploy/shielded_csv.toml are the node's network: the app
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
        # stops the app build, naming the setting and `shielded_csv node keygen`,
        # instead of building an app that pins no key its node signs with.
        stderr = self.build_main('false', service_key=None, fails=True)
        self.assertIn('[validator] service_key', stderr)
        self.assertIn('shielded_csv node keygen', stderr)
        self.assertNotIn('Traceback', stderr)

    def test_no_workflow_carries_a_validator_secret_or_seed(self):
        # The validator signs with a key file made offline and kept on its
        # host: no env file a workflow writes names a validator secret or
        # the service seed.
        for name in ['deploy.yml', 'deploy-staging.yml', 'deploy-mainnet.yml']:
            text = (ROOT / '.github/workflows' / name).read_text().split('\njobs:', 1)[1]
            for secret in ['VALIDATOR_SECRET', 'SHIELDED_CSV_SERVICE_SEED', 'service_key_file']:
                with self.subTest(workflow=name, secret=secret):
                    self.assertNotIn(secret, text)
        copy = workflow_step('Copy binary, config, units, app and DA key')
        node_env = copy.split(') > node.env', 1)[0].rsplit('(', 1)[1]
        self.assertEqual(re.findall(r"printf '([A-Z_]+)=", node_env), ['SHIELDED_CSV_DA_SECRET', 'SHIELDED_CSV_PUBLISHER_SECRET'])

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
        for name in ['deploy/Caddyfile', 'deploy/faucet.caddy', 'deploy/shielded_csv.toml', 'deploy/staging/site.caddy',
                     'deploy/staging/shielded_csv.toml', 'deploy/staging/network-json.py']:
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
        env = {'PATH': '/usr/bin:/bin', 'DEPLOY_HOST': 'dev-wallet.shieldedcsv.com',
               'FAUCET_HOST': faucet_host(self.dev), 'GITHUB_SHA': '65d314904aa1b2c3d4e5f60718293a4b5c6d7e8f'}
        import sys
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'deploy/staging').mkdir(parents=True)
            (root / 'web/client').mkdir(parents=True)
            for name in ['shielded_csv.toml', 'site.caddy', 'network-json.py']:
                (root / 'deploy/staging' / name).write_text((STAGING_DIR / name).read_text())
            (root / 'deploy/node_config.py').write_text((ROOT / 'deploy/node_config.py').read_text())
            (root / 'web/client/network.json').write_text((ROOT / 'web/client/network.json').read_text())
            config = root / 'deploy/staging/shielded_csv.toml'
            config.write_text(config.read_text().replace(
                'service_key = "STAGING_VALIDATOR_SERVICE_KEY"', f'service_key = "{SERVICE_KEY}"'))
            script = bsd(sed) + '\n' + build.replace('python3 ', f'{sys.executable} ', 1)
            result = subprocess.run(['bash', '-e', '-c', script], cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            network = json.loads((root / 'web/client/network.json').read_text())
            caddy = (root / 'deploy/staging/site.caddy').read_text()
            config = (root / 'deploy/staging/shielded_csv.toml').read_text()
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


if __name__ == '__main__':
    unittest.main()
