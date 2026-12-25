"""The staging deploy's inputs: the network.json it builds and the files it copies."""
import getpass
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

from deploy_test_support import ROOT, workflow_step
from l2_deploy_test_support import Host

sys.path.insert(0, str(ROOT / 'deploy'))
import node_config  # noqa: E402

STAGING = ROOT / 'deploy/staging'
WORKFLOW = 'deploy-staging.yml'
# A validator service key (49 bytes of hex) in place of the staging config's
# placeholder: no key exists for staging yet, and the placeholder stops the
# app build (test_a_placeholder_service_key_stops_the_build).
SERVICE_KEY = 'c3' * 49
PLACEHOLDER = 'service_key = "STAGING_VALIDATOR_SERVICE_KEY"'
SHIPPED = (STAGING / 'glass_coins.toml').read_text()
assert PLACEHOLDER in SHIPPED
CONFIG = SHIPPED.replace(PLACEHOLDER, f'service_key = "{SERVICE_KEY}"')


# A names directory holding an earlier network's registry: what the
# faucet keeps across deploys and network resets alike.
NAMES_KEPT = [f'names/{"ab" * 32}/{name}' for name in ['names.json', 'used.bin', 'escrow/0f.bin']]


class StagingSite(unittest.TestCase):
    def build(self, host='staging.example.org', faucet_host='faucet.staging.example.org', config=CONFIG):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'glass_coins.toml'
            path.write_text(config)
            network = Path(temporary) / 'network.json'
            shutil.copy2(ROOT / 'web/client/network.json', network)
            result = subprocess.run(
                [sys.executable, str(STAGING / 'network-json.py'), host, faucet_host,
                 str(path), str(network)],
                capture_output=True, text=True)
            return result, json.loads(network.read_text())

    def test_a_placeholder_service_key_stops_the_build(self):
        result, network = self.build(config=SHIPPED)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('[validator] service_key', result.stderr)
        self.assertIn('glass node keygen', result.stderr)
        self.assertEqual(network['chain'], 'local')

    def test_network_json_names_the_staging_origin_and_pins_the_config_keys(self):
        result, network = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        config = CONFIG
        for key, path in [('publisher', 'publisher'), ('vrpc', 'vrpc'), ('archive', 'archive'),
                          ('courier', 'courier'), ('validator_url', 'validator'),
                          ('explorer_api', 'explorer-api'),
                          ('withdraw', 'bridge'), ('captcha', 'create'), ('metrics', 'metrics')]:
            self.assertEqual(network[key], f'https://staging.example.org/{path}')
        self.assertEqual(network['faucet'], 'https://faucet.staging.example.org/faucet')
        self.assertEqual(network['faucet_page'], 'https://faucet.staging.example.org/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://staging.example.org')
        # The names service the faucet serves under /names, on its own host.
        self.assertEqual(network['names'], 'https://faucet.staging.example.org/faucet/names')
        self.assertEqual(network['chain'], 'test')
        self.assertRegex(network['morps_key'], '^[a-f0-9]{64}$')
        self.assertIn(f'morps_key = "{network["morps_key"]}"', config)
        self.assertNotIn('morps_keys', network)
        self.assertEqual(network['sequencing'], 'validator')
        # The app copies the marker from the deployed node configuration.
        top = config.split('\n[', 1)[0]
        marker = re.search(r'(?m)^marker = "([0-9a-f]*)"$', top).group(1)
        self.assertEqual(network['marker'], marker)
        self.assertNotEqual(marker, json.loads((ROOT / 'web/client/network.json').read_text())['marker'])
        # Each pinned key is the one its section of the config sets. Under
        # validator sequencing the validator is the publisher, so there is
        # no publisher key of its own.
        for key, section in [('validator', 'validator')]:
            body = config.split(f'\n[{section}]\n', 1)[1].split('\n[', 1)[0]
            self.assertIn(f'service_key = "{network[key]}"', body)
        self.assertNotIn('publisher_key', network)
        # The app names the bridge alone: the bridge's status names its key
        # and the Lightning payout service, which the config gives it.
        for key in ['bridge', 'bridge_key', 'lightning']:
            self.assertNotIn(key, network)
        bridge = config.split('\n[bridge]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('lightning = "https://DEPLOY_HOST/lightning"', bridge)
        # No address of the checked-in local file survives.
        self.assertNotIn('127.0.0.1', json.dumps(network))

    def build_with(self, config):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'glass_coins.toml'
            path.write_text(config)
            network = Path(temporary) / 'network.json'
            shutil.copy2(ROOT / 'web/client/network.json', network)
            result = subprocess.run(
                [sys.executable, str(STAGING / 'network-json.py'), 'staging.example.org',
                 'faucet.staging.example.org', str(path), str(network)],
                capture_output=True, text=True)
            return result, json.loads(network.read_text())

    def test_settings_with_inline_comments_are_read_and_unreadable_ones_fail(self):
        # A new marker reaches the app, including when it has a trailing comment.
        config = CONFIG
        marker = "d3b7"
        commented = re.sub(r'(?m)^marker = .*$', f'marker = "{marker}"  # new prefix', config, count=1)
        for key in ['sequencing', 'service_key', 'url']:
            commented = re.sub(rf'(?m)^({key} = "[^"]*")$', r'\1  # comment', commented)
        result, network = self.build_with(commented)
        self.assertEqual(result.returncode, 0, result.stderr)
        _, plain = self.build()
        self.assertEqual(network['marker'], marker)
        for key in ['sequencing', 'validator', 'withdraw', 'faucet', 'faucet_page']:
            self.assertEqual(network[key], plain[key], key)
        # A setting that is there but cannot be read stops the build, for
        # the defaulted identity settings and the required ones alike.
        for pattern, broken in [
            (r'(?m)^marker = .*$', "marker = 'd3b6'"),
            (r'(?m)^marker = .*$', 'marker = d3b6'),
            (r'(?m)^marker = .*$', 'marker = "d3b6"\nmarker = "d3b7"'),
            (r'(?m)^sequencing = .*$', 'sequencing = "validator" trailing'),
            (r'(?m)^service_key = .*$', f"service_key = '{SERVICE_KEY}'"),
        ]:
            with self.subTest(broken=broken):
                result, _ = self.build_with(re.sub(pattern, lambda _: broken, config, count=1))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('cannot read', result.stderr)

    def test_network_json_takes_the_validator_key_and_windows_from_the_config(self):
        config = CONFIG
        validator = config.split('\n[validator]\n', 1)[1].split('\n[', 1)[0]
        old = re.search(r'(?m)^service_key = "([0-9a-f]{98})"$', validator).group(1)
        custom = 'dd' * 49
        edited = config.replace(f'service_key = "{old}"', f'service_key = "{custom}"')
        edited = re.sub(r'(?m)^max_anchor_age = .*$', 'max_anchor_age = 90', edited, count=1)
        edited = re.sub(r'(?m)^uniqueness_window = .*$', 'uniqueness_window = 300', edited, count=1)
        result, network = self.build_with(edited)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(network['validator'], custom)
        self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), (300, 90))
        _, plain = self.build()
        self.assertEqual(plain['validator'], old)
        self.assertEqual((plain['uniqueness_window'], plain['max_anchor_age']), (200, 100))
        # Unset windows are the node's defaults, not the local file's.
        result, network = self.build_with(re.sub(r'(?m)^(uniqueness_window|max_anchor_age) = .*\n', '', config))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((network['uniqueness_window'], network['max_anchor_age']), (10000, 100))
        # An escaped key is the node's setting, which the build cannot read.
        result, network = self.build_with(re.sub(r'(?m)^marker = .*$', r'"\\u006darker" = "d3b6"', config, count=1))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(network['chain'], 'local')

    def test_dev_faucet_page_and_api_keep_the_staging_wallet_and_courier(self):
        result, network = self.build('dev-wallet.shieldedcsv.com', 'dev-faucet.shieldedcsv.com')
        self.assertEqual(result.returncode, 0, result.stderr)
        config = CONFIG
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('url = "https://FAUCET_HOST/faucet"', faucet)
        self.assertIn('app = "https://FAUCET_HOST/"', faucet)
        self.assertIn('issuer = "https://DEPLOY_HOST/faucet"', faucet,
                      'moving the HTTP host must not change seed-derived requests or token challenges')
        self.assertIn('courier = "https://DEPLOY_HOST/courier"', faucet)
        self.assertEqual(network['courier'], 'https://dev-wallet.shieldedcsv.com/courier')
        self.assertEqual(network['validator_url'], 'https://dev-wallet.shieldedcsv.com/validator')
        self.assertEqual(network['faucet'], 'https://dev-faucet.shieldedcsv.com/faucet')
        self.assertEqual(network['faucet_page'], 'https://dev-faucet.shieldedcsv.com/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://dev-wallet.shieldedcsv.com')

    def test_dev_faucet_origin_serves_only_its_page_assets_and_faucet_api(self):
        site = (STAGING / 'site.caddy').read_text()
        found = re.search(r'(?m)^(?:https://)?FAUCET_HOST\s*\{', site)
        self.assertIsNotNone(found, 'the dev faucet needs its own HTTPS host on the staging server')
        body = site[found.end():]
        depth, end = 1, 0
        for end, character in enumerate(body):
            depth += (character == '{') - (character == '}')
            if depth == 0:
                break
        self.assertEqual(depth, 0, 'the faucet host block must be closed')
        body = body[:end]
        self.assertRegex(body, r'handle_path /faucet/\*\s*\{\s*reverse_proxy 127\.0\.0\.1:9540')
        self.assertIn('rewrite * /faucet-page', body)
        self.assertIn('reverse_proxy 127.0.0.1:9550', body)
        for prefix in ['/assets/*', '/fonts/*', '/images/*']:
            self.assertIn(prefix, body)
        self.assertRegex(body, r'respond "Not found" 404')
        self.assertNotIn(':9541', body, 'the unchallenged welcome listener must stay private')
        for service in ['publisher', 'vrpc', 'archive', 'validator', 'courier', 'bridge']:
            self.assertNotIn('handle_path /' + service + '/', body)

    def test_network_json_names_no_names_service_unless_the_config_enables_it(self):
        config = CONFIG
        with tempfile.TemporaryDirectory() as temporary:
            # Read as node_config.py reads every setting: a comment after the
            # value, or after the table's header, changes nothing.
            for header, body, expected in [
                ('[names]', 'enable = false', None),
                ('[names]', '#enable = true', None),
                ('[names]', 'enable = true', True),
                ('[names]', 'enable = true # tips to X handles', True),
                ('[names]', 'enable=true#on', True),
                ('[names]', 'enable = false # off', None),
                ('[names] # tips to X handles', 'enable = true', True),
                ('[ names ]', 'enable = true', True),
            ]:
                edited = Path(temporary) / 'glass_coins.toml'
                edited.write_text(config.replace('[names]\nenable = true', f'{header}\n{body}'))
                network = Path(temporary) / 'network.json'
                local = json.loads((ROOT / 'web/client/network.json').read_text())
                # A names key left in the file goes when the config has none.
                network.write_text(json.dumps({**local, 'names': 'https://stale.example/names'}))
                result = subprocess.run(
                    [sys.executable, str(STAGING / 'network-json.py'), 'staging.example.org',
                     'faucet.staging.example.org', str(edited), str(network)],
                    capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                names = json.loads(network.read_text()).get('names')
                self.assertEqual(names is not None, bool(expected), (header, body))

    def test_network_json_refuses_an_enable_it_cannot_read(self):
        # Not a bare boolean, or a quoted name a TOML parser would take but
        # this reader does not: the build stops rather than guess, and leaves
        # network.json as it was.
        config = CONFIG
        with tempfile.TemporaryDirectory() as temporary:
            for header, body in [
                ('[names]', 'enable = "true"'), ('[names]', 'enable = 1'), ('[names]', 'enable = yes'),
                ('[names]', 'enable = True'), ('["names"]', 'enable = true'), ('[names]', '"enable" = true'),
                ("['names']", "'enable' = true"),
            ]:
                edited = Path(temporary) / 'glass_coins.toml'
                edited.write_text(config.replace('[names]\nenable = true', f'{header}\n{body}'))
                network = Path(temporary) / 'network.json'
                shutil.copy2(ROOT / 'web/client/network.json', network)
                result = subprocess.run(
                    [sys.executable, str(STAGING / 'network-json.py'), 'staging.example.org',
                     'faucet.staging.example.org', str(edited), str(network)],
                    capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0, (header, body))
                self.assertIn('cannot read', result.stderr)
                self.assertEqual(network.read_text(), (ROOT / 'web/client/network.json').read_text())

    def test_network_json_needs_no_toml_package(self):
        # Neither tomllib nor tomli importable, as on a Python before 3.11
        # without tomli: the build reads [names] all the same.
        blocked = (
            'import runpy, sys\n'
            'class Block:\n'
            '    def find_spec(self, name, path=None, target=None):\n'
            '        if name in ("tomllib", "tomli"):\n'
            '            raise ModuleNotFoundError(name)\n'
            'sys.meta_path.insert(0, Block())\n'
            'sys.argv = sys.argv[1:]\n'
            'runpy.run_path(sys.argv[0], run_name="__main__")\n'
        )
        with tempfile.TemporaryDirectory() as temporary:
            network = Path(temporary) / 'network.json'
            shutil.copy2(ROOT / 'web/client/network.json', network)
            config = Path(temporary) / 'glass_coins.toml'
            config.write_text(CONFIG)
            result = subprocess.run(
                [sys.executable, '-c', blocked, str(STAGING / 'network-json.py'),
                 'staging.example.org', 'faucet.staging.example.org',
                 str(config), str(network)],
                capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(network.read_text())['names'], 'https://faucet.staging.example.org/faucet/names')

    def test_the_names_service_keeps_its_tips_across_deploys_and_is_proxied(self):
        config = CONFIG
        names = config.split('\n[names]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('enable = true', names)
        self.assertIn('app = "https://DEPLOY_HOST/"', names, 'the sign-in comes back to the wallet')
        data_dir = re.search(r'data_dir = "([^"]+)"', names).group(1)
        # Durable, apart from the faucet's own directory.
        self.assertTrue(data_dir.startswith('/var/lib/glass-faucet-test/'), data_dir)
        self.assertNotIn('/run/', data_dir)
        unit = (STAGING / 'glass-faucet-test-faucet.service').read_text()
        states = re.search(r'(?m)^StateDirectory=(.+)$', unit).group(1).split()
        self.assertIn(data_dir, ['/var/lib/' + state for state in states], 'the unit makes the directory writable')
        self.assertIn('ProtectSystem=strict', unit)
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertNotEqual(re.search(r'(?m)^data_dir = "([^"]+)"', faucet).group(1), data_dir)
        # The faucet host proxies every /faucet/ path, /faucet/names/ among them,
        # to the faucet, whose routes allow any origin (glass_node::rpc::cors).
        site = (STAGING / 'site.caddy').read_text()
        addr = re.search(r'\n\[faucet\]\naddr = "127\.0\.0\.1:(\d+)"', config).group(1)
        self.assertRegex(site, r'(?s)\nFAUCET_HOST \{\n.*handle_path /faucet/\* \{\s*reverse_proxy 127\.0\.0\.1:' + addr)

    def test_network_json_refuses_a_host_that_is_not_a_bare_name(self):
        for host in ['staging.example.org/x', 'https://staging.example.org', 'a b', '']:
            for hosts in [(host, 'faucet.staging.example.org'), ('staging.example.org', host)]:
                result, network = self.build(*hosts)
                self.assertNotEqual(result.returncode, 0, hosts)
                self.assertEqual(network['chain'], 'local', 'the file is left as it was')

    def test_every_route_of_the_site_reaches_a_port_the_config_or_a_unit_binds(self):
        config = CONFIG
        units = ''.join(path.read_text() for path in STAGING.glob('*.service'))
        bound = set(re.findall(r'addr = "127\.0\.0\.1:(\d+)"', config)) | set(re.findall(r'PORT=(\d+)', units))
        proxied = set(re.findall(r'reverse_proxy 127\.0\.0\.1:(\d+)', (STAGING / 'site.caddy').read_text()))
        self.assertTrue(proxied)
        self.assertLessEqual(proxied, bound)
        # The welcome listener is loopback only.
        welcome = re.search(r'welcome_addr = "127\.0\.0\.1:(\d+)"', config).group(1)
        self.assertNotIn(welcome, proxied)
        self.assertIn(f'FAUCET_WELCOME_URL=http://127.0.0.1:{welcome}/welcome', units)

    def test_withdrawals_take_a_sign_in_and_one_token_on_either_rail(self):
        def get(section, key):
            return node_config.setting(CONFIG, section, key)

        def number(section, key):
            return node_config.integer(CONFIG, section, key)

        self.assertEqual(get('bridge.gate', 'epoch'), 'staging-5')
        self.assertEqual(number('bridge.gate', 'tokens'), 1)
        self.assertIs(node_config.boolean(CONFIG, 'bridge.gate', 'post'), True)
        self.assertEqual((number('bridge.gate', 'max_per_10_minutes'), number('bridge.gate', 'max_per_hour')), (20, 100))
        # What the pass names is what the gate asks for, exactly.
        self.assertEqual(get('bridge.gate.signin', 'issuer'), get('faucet', 'url'))
        self.assertEqual(get('bridge.gate.signin', 'key'), 'STAGING_WITHDRAWAL_PASS_KEY')
        self.assertEqual(get('faucet.withdrawals', 'audience'), get('bridge.gate', 'issuer'))
        self.assertEqual(get('faucet.withdrawals', 'epoch'), get('bridge.gate', 'epoch'))
        self.assertEqual(number('faucet.withdrawals', 'wait_days'), 1)
        self.assertIsNone(get('faucet.withdrawals', 'prior_records'))
        # The pass key stays in faucet.env.
        self.assertIsNone(get('faucet.withdrawals', 'key'))
        app = (STAGING / 'glass-faucet-test-app.service').read_text()
        self.assertIn(f"IP_INTEL_FILE={get('faucet.withdrawals', 'ip_intel')}\n", app)
        # Lightning spends the same tokens, at the bridge's own listener.
        self.assertEqual(get('lightning', 'bridge'), 'http://' + get('bridge', 'addr'))
        self.assertEqual(get('lightning', 'spend_key_file'), get('bridge.gate', 'spend_key_file'))
        self.assertEqual((number('bridge', 'min_value'), number('bridge', 'max_value')), (600, 1050))
        self.assertEqual(number('lightning', 'max_sats'), number('bridge', 'max_value'))

    def test_the_bridges_internal_spend_route_is_not_proxied(self):
        site = (STAGING / 'site.caddy').read_text()
        self.assertEqual(site.count('\thandle /bridge/tokens/spend* {\n\t\trespond "Not found" 404\n\t}\n'
                                    '\thandle_path /bridge/* {\n'), 1)
        self.assertEqual(site.count('127.0.0.1:9560'), 1)

    def test_a_reset_refuses_missing_withdrawal_secrets_before_it_installs(self):
        step = workflow_step('Install and restart the node', WORKFLOW)
        script = step.split("<<'REMOTE'\n", 1)[1].split('\nREMOTE', 1)[0]
        checks = script[:script.index('# The marker goes on the record')]
        self.assertNotIn('install ', checks)
        spend, passes = 'ab' * 32, 'cd' * 32
        good = {'spend.key': f'{spend}\n', 'faucet.env': f'A=b\nGLASS_FAUCET_WITHDRAWALS_KEY={passes}\n'}
        for changed, says in [({}, None), ({'spend.key': None}, 'spend.key'), ({'spend.key': 'short\n'}, 'spend.key'),
                              ({'faucet.env': None}, 'faucet.env'), ({'faucet.env': 'A=b\n'}, 'faucet.env'),
                              ({'faucet.env': f'#GLASS_FAUCET_WITHDRAWALS_KEY={passes}\n'}, 'faucet.env'),
                              ({'faucet.env': 'GLASS_FAUCET_WITHDRAWALS_KEY=\n'}, 'faucet.env')]:
            with self.subTest(changed=changed), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                (base / 'etc/lightning').mkdir(parents=True)
                (base / 'bin').mkdir()
                (base / 'Caddyfile').write_text('import /etc/caddy/conf.d/*.caddy\n')
                for name, text in {'node.env': 'x', 'bridge.macaroon': 'x', 'ca.cert': 'x', **good, **changed}.items():
                    if text is not None:
                        (base / 'etc' / ('' if name.endswith('.env') else 'lightning') / name).write_text(text)
                for name, body in {'id': 'exit 0', 'runuser': 'shift 3; exec "$@"'}.items():
                    (base / 'bin' / name).write_text(f'#!/bin/sh\n{body}\n')
                    (base / 'bin' / name).chmod(stat.S_IRWXU)
                hosted = (checks.replace('/etc/glass-faucet-test/', f'{base}/etc/')
                          .replace('/etc/caddy/Caddyfile', f'{base}/Caddyfile'))
                result = subprocess.run(['bash', '-s', '--', 'stage'], input=hosted, text=True, capture_output=True,
                                        env={**os.environ, 'PATH': f'{base}/bin{os.pathsep}{os.environ["PATH"]}'})
                self.assertEqual(result.returncode, 1 if says else 0, result.stdout + result.stderr)
                if says:
                    self.assertIn(says, result.stdout)
                for secret in [spend, passes]:
                    self.assertNotIn(secret, result.stdout + result.stderr)

    def test_the_workflow_copies_only_files_that_exist_and_no_environment_file(self):
        copy = workflow_step('Copy the binary, config, units, app and Caddy site', WORKFLOW)
        copied = re.findall(r'deploy/[\w./-]+', copy)
        self.assertGreaterEqual(len(copied), 8)
        for name in copied:
            self.assertTrue((ROOT / name).is_file(), name)
        workflow = (ROOT / '.github/workflows' / WORKFLOW).read_text()
        # The keys stay on the host: the job has the deploy key and no other secret.
        self.assertEqual(set(re.findall(r'secrets\.(\w+)', workflow)), {'DEPLOY_SSH_KEY'})
        self.assertNotIn('.env', copy)

    def test_remote_scripts_travel_over_quoted_stdin(self):
        workflow = (ROOT / '.github/workflows' / WORKFLOW).read_text()
        self.assertEqual(workflow.count("bash -s -- \"$STAGE\" <<'REMOTE'"), 4)
        for body in re.findall(r"<<'REMOTE'\n(.*?)\n\s*REMOTE\n", workflow, re.S):
            self.assertNotIn('${{', body)

    def test_the_bridge_reads_no_earlier_development_store(self):
        # bridge-v1 to bridge-v11 on the host hold development stores, and
        # bridge-v1's format number matches the current one: the bridge
        # would accept that store as its own.
        config = CONFIG
        bridge = re.search(r'(?ms)^\[bridge\]\n.*?^data_dir = "([^"]+)"', config).group(1)
        bridge = os.path.normpath(bridge)
        self.assertTrue(bridge.startswith('/var/lib/glass-faucet-test/'), bridge)
        earlier = {f'/var/lib/glass-faucet-test/bridge-v{n}' for n in range(1, 12)}
        self.assertNotIn(bridge, earlier)

    def test_units_run_as_the_staging_user_and_read_the_installed_config(self):
        for path in STAGING.glob('*.service'):
            unit = path.read_text()
            self.assertIn('User=glass-faucet-test\n', unit, path.name)
        for name in ['node', 'faucet', 'lightning']:
            unit = (STAGING / f'glass-faucet-test-{name}.service').read_text()
            self.assertIn(f'glass {name} --config /opt/glass-faucet-test/glass_coins.toml', unit)
        self.assertIn('RestartPreventExitStatus=65 66 77 78\n', (STAGING / 'glass-faucet-test-node.service').read_text())

    # What a network leaves on the host, by the section of the config whose
    # data_dir holds it.
    OLD = {
        'node-v12/archive/state.bin': 'old ledger',
        'node-v12/archive/bundles.jsonl': 'signed blocks',
        'node-v12/archive/queue.bin': 'pending sigil',
        'node-v12/archive/.hidden': 'old ledger',
        'node-v12/courier/mailbox/1': 'old proof',
        'node-v12/courier/backup/2': 'old backup',
        'bridge-v12/withdrawals.jsonl': 'old claims',
        'bridge-v12/gate.key': 'old gate',
        f'names/{"ab" * 32}/names.json': 'old names',
        f'names/{"ab" * 32}/escrow/0f.bin': 'old tip',
        'faucet/wallet/wallet.bin': 'old faucet wallet',
        'faucet/faucet.lock': '',
    }
    # What the reset leaves where it is: the validator's leaf stores among
    # them, which the key's next network signs on from. The key file and the
    # *.leaves files are never removed, rewound or restored from a backup;
    # the subtree-* cache may be deleted safely (the node rebuilds it), and
    # the reset leaves it too.
    KEPT = {
        'validator/subtree-0': 'bottom subtree cache',
        'lightning/lightning.lock': '',
        'bridge-v7/withdrawals.jsonl': 'an earlier store',
        'validator/roots.leaves': 'used root leaves',
        'validator/blocks.leaves': 'used block leaves',
        'validator/receipts.leaves': 'used receipt leaves',
    }
    # The payout service's wallet and log, and one it set aside before.
    PAYOUT = {
        'lightning/wallet/wallet.bin': 'payout wallet',
        'lightning/wallet/payouts.jsonl': 'payout log',
        'lightning/wallet.bak-7/wallet.bin': 'an earlier payout wallet',
    }

    def host_config(self, base, data, change=lambda config: config):
        """The staging config as installed on a host whose data is in `data`."""
        config = CONFIG.replace('/var/lib/glass-faucet-test', str(data))
        path = base / 'glass_coins.toml'
        path.write_text(change(config))
        # The stand-in for the build's binary beside it, whose `faucet
        # address` prints FAUCET.
        glass = base / 'glass'
        glass.write_text(f'#!/bin/sh\n[ "$1 $4" = "faucet address" ] || exit 2\necho {self.FAUCET}\n')
        glass.chmod(0o755)
        return path

    FAUCET = 'fa' * 32

    def restart(self, base, statuses='0', change=lambda config: config, files=None):
        """Run the node restart against the stand-in host, holding `files`
        of the network before; the node exits with each of `statuses` in
        turn, the first before the restart starts it."""
        base.mkdir(exist_ok=True)
        host = Host(base)
        stage = base / 'stage'
        stage.mkdir()
        data = base.parent / 'data'
        held = {**self.OLD, **self.PAYOUT} if files is None else files
        for path, text in {**held, **self.KEPT}.items():
            (data / path).parent.mkdir(parents=True, exist_ok=True)
            (data / path).write_text(text)
        # The clock jumps so that a node that never serves reaches the
        # deadline in a few rounds.
        # The stand-in for the services' user is whoever runs the tests.
        result = host.run(STAGING / 'restart-node.sh', stage, data, self.host_config(base, data, change),
                          getpass.getuser(), EXIT_STATUS=statuses, CLOCK_STEP='100')
        return host, data, result

    # What previous-network holds after a reset of OLD and PAYOUT:
    # everything but the payout wallet just set aside.
    PREVIOUS = {**OLD, 'lightning/wallet.bak-7/wallet.bin': 'an earlier payout wallet'}

    def files(self, root):
        return {str(p.relative_to(root)): p.read_text() for p in root.rglob('*') if p.is_file()}

    def test_the_restart_step_runs_the_script_and_nothing_else_resets(self):
        step = workflow_step('Install and restart the node', WORKFLOW)
        self.assertIn('bash "$stage/restart-node.sh" "$stage"\n', step)
        self.assertNotIn('ExecMainStatus', step)
        self.assertNotIn('rm -rf /var/lib', step)

    def test_explicit_reset_sets_the_network_before_aside_and_starts_empty(self):
        with tempfile.TemporaryDirectory() as temporary:
            host, data, result = self.restart(Path(temporary) / 'first')
            self.assertEqual(result.returncode, 0, result.stderr)
            # Nothing of the old network is where a service would read it,
            # and each directory is still there for its service.
            self.assertEqual(self.files(data / 'previous-network'), self.PREVIOUS)
            for directory in ['node-v12/archive', 'node-v12/courier', 'bridge-v12', 'names', 'faucet']:
                self.assertEqual(list((data / directory).iterdir()), [], directory)
            # The new network's genesis deposit pays the faucet's new wallet.
            config = (Path(temporary) / 'first/glass_coins.toml').read_text()
            self.assertIn(f'\nrecipient = "{self.FAUCET}"\n', config)
            self.assertNotIn('recipient = "FAUCET_ADDRESS"', config)
            for path, text in self.KEPT.items():
                self.assertEqual((data / path).read_text(), text)
            # The node is stopped before anything moves and started once.
            actions = [call[1] for call in host.read()['calls'] if call[0] == 'systemctl']
            self.assertLess(actions.index('stop'), actions.index('start'))
            self.assertEqual((actions.count('stop'), actions.count('start'), actions.count('restart')), (1, 1, 0))

    def test_a_clean_host_has_nothing_to_set_aside(self):
        # Before the node has ever started there, systemd has not made the
        # state directory.
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary) / 'first'
            base.mkdir()
            host = Host(base)
            data = Path(temporary) / 'data'
            result = host.run(STAGING / 'restart-node.sh', base, data, self.host_config(base, data),
                              getpass.getuser(), CLOCK_STEP='100')
            self.assertEqual(result.returncode, 0, result.stderr)
            # Only the faucet's directory, for the new network's wallet.
            self.assertEqual([p.name for p in data.iterdir()], ['faucet'])
            self.assertEqual(list((data / 'faucet').iterdir()), [])
            self.assertIn(['systemctl', 'start', 'glass-faucet-test-node'], host.read()['calls'])

    def reserve(self, base, marker='c924', record=None, change=None):
        """Run the marker reservation against the stand-in host for a staged
        config that sets `marker`; `record` is what the host holds already,
        or None on a host that has never had the directory."""
        host = Host(base)
        config = CONFIG
        config = change(config) if change else config.replace('marker = "d3b6"', f'marker = "{marker}"')
        staged = base / 'glass_coins.toml'
        staged.write_text(config)
        directory = base / 'deploy-state'
        if record is not None:
            directory.mkdir()
            (directory / 'network-markers').write_text(record)
        result = host.run(STAGING / 'reserve-marker.sh', staged, directory)
        kept = directory / 'network-markers'
        return host, result, kept.read_text() if kept.exists() else None

    def test_the_host_keeps_every_marker_and_refuses_one_again(self):
        # Two bytes are few enough for two deploys to share, and a wallet
        # of the earlier one would open on the later one's ledger.
        with tempfile.TemporaryDirectory() as temporary:
            host, result, record = self.reserve(Path(temporary), record='1029\n0a0b\n')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(record, '1029\n0a0b\nc924\n')
            # The record, its directory and the directory above, which
            # holds a newly made directory's entry, are synced before the
            # deploy goes on.
            calls = host.read()['calls']
            self.assertEqual([call[0] for call in calls], ['sync'])
            synced = [Path(argument) for argument in calls[0][1:]]
            self.assertEqual([path.name for path in synced[:2]], ['network-markers', 'deploy-state'])
            self.assertEqual(synced[2], synced[1].parent)
        refused = [
            dict(record='1029\nc924\n'),
            # Staging's markers from before the record was kept.
            dict(marker='d3b6'), dict(marker='d3a7'), dict(marker='d3b6', record='1029\n'),
            # Not a marker fresh-network.py writes.
            dict(marker='C924'), dict(marker='c924aa'), dict(marker=''),
            dict(change=lambda config: config.replace('marker = "d3b6"\n', '')),
            dict(change=lambda config: config.replace('marker = "d3b6"\n', '') + 'marker = "c924"\n'),
        ]
        for case, arguments in enumerate(refused):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temporary:
                host, result, record = self.reserve(Path(temporary), **arguments)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn('marker', result.stderr)
                self.assertEqual(record, arguments.get('record'))
                self.assertEqual(host.read()['calls'], [])

    def test_a_clean_host_gets_a_record_of_roots_own(self):
        # The services' state directory is not there before the node first
        # starts, and no service may write the record.
        with tempfile.TemporaryDirectory() as temporary:
            host, result, record = self.reserve(Path(temporary))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(record, 'c924\n')
            self.assertEqual((Path(temporary) / 'deploy-state').stat().st_mode & 0o777, 0o700)
            # The new directory's entry is synced with the record.
            self.assertEqual(host.read()['calls'][0][-1], temporary)
        script = (STAGING / 'reserve-marker.sh').read_text()
        self.assertIn('dir=${2:-/var/lib/glass-faucet-test-deploy}\n', script)
        for unit in STAGING.glob('*.service'):
            self.assertNotIn('glass-faucet-test-deploy', unit.read_text(), unit.name)

    def test_the_marker_is_on_the_record_before_its_config_is_installed(self):
        # The node unit is enabled: once the config is on the host, a reboot
        # starts the network it names.
        step = workflow_step('Install and restart the node', WORKFLOW)
        order = [step.index(line) for line in [
            'bash "$stage/reserve-marker.sh" "$stage/glass_coins.toml"\n',
            'install -d /opt/glass-faucet-test\n',
            'install -m 644 "$stage/glass_coins.toml" /opt/glass-faucet-test/glass_coins.toml\n',
            'bash "$stage/restart-node.sh" "$stage"\n']]
        self.assertEqual(order, sorted(order))
        self.assertEqual(step.count('glass_coins.toml'), 3)
        self.assertNotIn('marker', (STAGING / 'restart-node.sh').read_text().split('set -euo pipefail', 1)[1])

    def test_the_faucet_keeps_its_wallet_for_its_network_and_nothing_else(self):
        # The genesis deposit pays the faucet's wallet once, so it lasts as
        # long as its network: kept across the faucet's restarts, and set
        # aside with the network on each deploy (restart-node.sh). The CLI
        # keyfile under /run, which a build may refuse, goes at every start.
        unit = (STAGING / 'glass-faucet-test-faucet.service').read_text()
        config = CONFIG
        kept = re.search(r'(?ms)^\[faucet\]\n.*?^data_dir = "([^"]+)"', config).group(1)
        self.assertEqual(kept, '/var/lib/glass-faucet-test/faucet')
        states = re.search(r'(?m)^StateDirectory=(.+)$', unit).group(1).split()
        self.assertIn('glass-faucet-test/faucet', states)
        self.assertIn('\nrecipient = "FAUCET_ADDRESS"\n', config)
        directory = '/run/glass-faucet-test-faucet'
        keyfile = re.search(r'(?ms)^\[wallet\]\n.*?^keyfile = "([^"]+)"', config).group(1)
        self.assertEqual(str(Path(keyfile).parent), directory)
        self.assertIn(f'RuntimeDirectory={Path(directory).name}\n', unit)
        self.assertIn(f'ExecStartPre=/usr/bin/find {directory} -mindepth 1 -delete\n', unit)
        self.assertIn('User=glass-faucet-test\n', unit)
        # The faucet's wallet and the names registries are the unit's
        # directories kept.
        emptied = unit.split('ExecStartPre=')[1].split('\n')[0]
        self.assertNotIn('names', emptied)
        self.assertNotIn(kept, emptied)
        # What the command does, on a directory like the host's.
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary) / 'glass-faucet-test-faucet'
            for path in ['faucet.lock', 'wallet/wallet.bin', 'wallet/tokens.key', 'wallet.bak-3/wallet.bin', '.hidden']:
                (base / path).parent.mkdir(parents=True, exist_ok=True)
                (base / path).write_text('old')
            subprocess.run(['find', str(base), '-mindepth', '1', '-delete'], check=True)
            self.assertEqual(list(base.iterdir()), [])

    def test_the_payout_wallet_is_set_aside_as_the_service_sets_one_aside(self):
        # A keyfile another build wrote may be one this build cannot read,
        # and the service refuses that rather than set it aside; an empty
        # directory would hold payouts back over LND's history. So the
        # deploy leaves what the service leaves when a stop cuts its own
        # setting aside short.
        with tempfile.TemporaryDirectory() as temporary:
            host, data, result = self.restart(Path(temporary) / 'first')
            self.assertEqual(result.returncode, 0, result.stderr)
            lightning = data / 'lightning'
            name = (lightning / 'lightning.set-aside').read_text()
            self.assertRegex(name, r'^wallet\.bak-[0-9]+$')
            self.assertEqual(sorted(p.name for p in lightning.iterdir()), ['lightning.lock', 'lightning.set-aside', name])
            self.assertEqual(self.files(lightning / name), {'wallet.bin': 'payout wallet', 'payouts.jsonl': 'payout log'})
            # The names the service itself gives and reads.
            source = (ROOT / 'crates/cli/src/own_wallet.rs').read_text()
            self.assertIn('let dir = data_dir.join("wallet");', source)
            self.assertIn('data_dir.join(format!("{service}.set-aside"))', source)
            self.assertIn('let name = format!("wallet.bak-{secs}");', source)
            self.assertIn('name.starts_with("wallet.bak-")', source)
            self.assertIn('crate::own_wallet::open_recording_set_aside(network, prover, data_dir, "lightning")',
                          (ROOT / 'crates/cli/src/lightning/mod.rs').read_text())
            # The record is in place and durable before the wallet moves: a
            # crash never leaves a wallet moved with no record naming it.
            script = (STAGING / 'restart-node.sh').read_text()
            steps = ['partial=$(mktemp "$lightning/lightning.set-aside.XXXXXX")\n', 'sync "$partial"\n',
                     'mv "$partial" "$record"\n      sync "$lightning"\n', 'mv "$lightning/wallet" "$lightning/$aside"\n      sync "$lightning"\n']
            order = [script.index(step) for step in steps]
            self.assertEqual(order, sorted(order))
            synced = [call[1:] for call in host.read()['calls'] if call[0] == 'sync']
            self.assertEqual([Path(arguments[0]).name for arguments in synced[1:]], ['lightning', 'lightning'])
            self.assertRegex(Path(synced[0][0]).name, r'^lightning\.set-aside\.\w{6}$')
            self.assertEqual([p.name for p in lightning.glob('lightning.set-aside.*')], [])
            # The payout service can write that directory, so root writes
            # nothing in it: the setting aside runs as the service's user.
            self.assertIn('user=${4:-glass-faucet-test}\n', script)
            self.assertIn('runuser -u "$user" -- "$@"', script)
            self.assertIn('aside=$(as_service bash -s -- "$lightning" <<\'ROTATE\'\n', script)
            rotation = script.split("<<'ROTATE'\n", 1)[1].split('\nROTATE\n', 1)
            for written in ['mktemp', 'printf %s "$aside" >', 'mv "$partial" "$record"', 'mv "$lightning/wallet"']:
                self.assertIn(written, rotation[0])
                self.assertNotIn(written, rotation[1])
            self.assertNotIn('.partial', script)

    def test_a_setting_aside_not_yet_taken_up_keeps_its_directory(self):
        # With no wallet to set aside, a record the service has not settled
        # still names the directory it starts the new log from.
        with tempfile.TemporaryDirectory() as temporary:
            pending = {'lightning/lightning.set-aside': 'wallet.bak-9', 'lightning/wallet.bak-9/wallet.bin': 'pending',
                       'lightning/wallet.bak-7/wallet.bin': 'an earlier payout wallet'}
            host, data, result = self.restart(Path(temporary) / 'first', files=pending)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.files(data / 'lightning'),
                             {'lightning.lock': '', 'lightning.set-aside': 'wallet.bak-9', 'wallet.bak-9/wallet.bin': 'pending'})
            self.assertEqual(self.files(data / 'previous-network'), {'lightning/wallet.bak-7/wallet.bin': 'an earlier payout wallet'})

    def test_only_the_last_network_is_kept(self):
        with tempfile.TemporaryDirectory() as temporary:
            self.restart(Path(temporary) / 'first')
            later = {'node-v12/archive/state.bin': 'later ledger', 'bridge-v12/gate.key': 'later gate'}
            host, data, result = self.restart(Path(temporary) / 'second', files=later)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.files(data / 'previous-network'), later)

    def test_a_first_install_has_nothing_to_set_aside(self):
        with tempfile.TemporaryDirectory() as temporary:
            host, data, result = self.restart(Path(temporary) / 'first', files={})
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.files(data / 'previous-network'), {})

    def test_a_node_that_does_not_serve_fails_the_deploy_without_another_reset(self):
        # On empty directories no status is one the deploy can repair.
        for statuses in ['0,65', '0,66', '0,78', '0,1']:
            with self.subTest(statuses=statuses), tempfile.TemporaryDirectory() as temporary:
                host, data, result = self.restart(Path(temporary) / 'first', statuses)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(self.files(data / 'previous-network'), self.PREVIOUS)
                actions = [call[1] for call in host.read()['calls'] if call[0] == 'systemctl']
                self.assertEqual((actions.count('stop'), actions.count('start')), (1, 1))

    def test_a_genesis_deposit_already_paid_stops_the_reset_before_it_starts(self):
        # A recipient filled in would not be the new faucet wallet's.
        with tempfile.TemporaryDirectory() as temporary:
            data = Path(temporary) / 'data'
            filled = lambda config: config.replace('recipient = "FAUCET_ADDRESS"', f'recipient = "{"ab" * 32}"')
            host, data, result = self.restart(Path(temporary) / 'first', change=filled)
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn('FAUCET_ADDRESS', result.stderr)
            self.assertEqual(self.files(data), {**self.OLD, **self.PAYOUT, **self.KEPT})
            self.assertEqual([call for call in host.read()['calls'] if call[0] == 'systemctl'], [])

    def test_a_data_directory_outside_the_staging_one_stops_the_reset_before_it_starts(self):
        outside = [
            lambda config, data: config.replace(f'{data}/bridge-v12', '/var/lib/another-site/bridge'),
            lambda config, data: config.replace(f'{data}/bridge-v12', f'{data}/../another-site'),
            lambda config, data: config.replace(f'data_dir = "{data}/names"', f'data_dir = "{data}"'),
            lambda config, data: config.replace(f'data_dir = "{data}/names"\n', ''),
            lambda config, data: config.replace(f'{data}/lightning"', '/var/lib/another-site/lightning"'),
            lambda config, data: config.replace(f'{data}/faucet"', '/var/lib/another-site/faucet"'),
            # The validator's leaf stores where the reset would empty them.
            lambda config, data: config.replace(f'data_dir = "{data}/validator"', f'data_dir = "{data}/node-v12/archive/validator"'),
            lambda config, data: config.replace(f'data_dir = "{data}/validator"', f'data_dir = "{data}/faucet"'),
            lambda config, data: config.replace(f'data_dir = "{data}/validator"', f'data_dir = "{data}/previous-network/validator"'),
        ]
        for case, change in enumerate(outside):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temporary:
                data = Path(temporary) / 'data'
                host, data, result = self.restart(Path(temporary) / 'first', change=lambda config: change(config, data))
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn('data_dir', result.stderr)
                self.assertEqual(self.files(data), {**self.OLD, **self.PAYOUT, **self.KEPT})
                self.assertEqual([call for call in host.read()['calls'] if call[0] == 'systemctl'], [])

    def fresh(self, base, deploy='46369852291-1', tip='3633613', others=('deploy/glass_coins.toml',),
              change=lambda config: config, markers=''):
        config = base / 'glass_coins.toml'
        config.write_text(change(CONFIG))
        record = base / 'staging-markers'
        if markers is not None:
            record.write_text(markers)
        result = subprocess.run(
            [sys.executable, str(STAGING / 'fresh-network.py'), str(config), deploy, tip, str(record),
             *(str(ROOT / other) for other in others)],
            capture_output=True, text=True)
        return result, config

    def network_of(self, config):
        top = config.read_text().split('\n[', 1)[0]
        return (re.search(r'(?m)^marker = "([0-9a-f]{4})"$', top).group(1),
                int(re.search(r'(?m)^scan_start_height = ([0-9]+)$', top).group(1)))

    def test_each_deploy_takes_a_marker_and_a_scan_start_of_its_own(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            before = CONFIG
            result, config = self.fresh(base)
            self.assertEqual(result.returncode, 0, result.stderr)
            marker, height = self.network_of(config)
            # Just below the tip, so the node has nothing to replay.
            self.assertEqual(height, 3633613 - 6)
            self.assertEqual(result.stdout, f'marker {marker}, scan_start_height {height}\n')
            # Nothing else in the config changes.
            changed = [(old, new) for old, new in zip(before.splitlines(), config.read_text().splitlines()) if old != new]
            self.assertEqual([old.split(' = ')[0] for old, new in changed], ['scan_start_height', 'marker'])
            self.assertEqual(len(before.splitlines()), len(config.read_text().splitlines()))
            # The same run chooses the same network; another run or attempt
            # another one.
            self.assertEqual(self.network_of(self.fresh(base)[1])[0], marker)
            others = {self.network_of(self.fresh(base, deploy)[1])[0] for deploy in ['46369852291-2', '46369852292-1']}
            self.assertEqual(len(others | {marker}), 3)
            # The app is built for the network chosen.
            result, config = self.fresh(base)
            network = base / 'network.json'
            shutil.copy2(ROOT / 'web/client/network.json', network)
            built = subprocess.run(
                [sys.executable, str(STAGING / 'network-json.py'), 'staging.example.org', 'faucet.staging.example.org',
                 str(config), str(network)], capture_output=True, text=True)
            self.assertEqual(built.returncode, 0, built.stderr)
            self.assertEqual(json.loads(network.read_text())['marker'], marker)

    def test_no_staging_network_takes_a_marker_another_had(self):
        import hashlib
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            # Two runs whose hashes begin with the same two bytes.
            first, second = '20000000056-1', '20000000572-1'
            marker = self.network_of(self.fresh(base, first)[1])[0]
            self.assertEqual(marker, '1029')
            self.assertEqual(self.network_of(self.fresh(base, second)[1])[0], marker)
            # With the first on the host's record, the second takes the
            # next two bytes of its hash, and so on down the record.
            digest = hashlib.sha256(second.encode()).hexdigest()
            result, config = self.fresh(base, second, markers='0a0b\n1029\n')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.network_of(config)[0], digest[4:8])
            result, config = self.fresh(base, second, markers=f'1029\n{digest[4:8]}\n')
            self.assertEqual(self.network_of(config)[0], digest[8:12])
            # Past the first hash, the hash of the hash.
            windows = [digest[start:start + 4] for start in range(0, 64, 4)]
            result, config = self.fresh(base, second, markers=''.join(f'{window}\n' for window in windows))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.network_of(config)[0], hashlib.sha256(digest.encode()).hexdigest()[:4])
            # Staging's markers from before the record was kept are taken.
            source = (STAGING / 'fresh-network.py').read_text()
            self.assertIn('LEGACY = {"d3a7", "d3b6"}\n', source)
            # With every marker taken there is none to give.
            result, config = self.fresh(base, second, markers=''.join(f'{n:04x}\n' for n in range(16**4)))
            self.assertNotEqual(result.returncode, 0)

    def test_a_marker_of_a_demo_network_is_passed_over(self):
        import hashlib
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            digest = hashlib.sha256(b'46369852291-1').hexdigest()
            taken = base / 'taken.toml'
            taken.write_text(f'marker = "{digest[:4].upper()}"\n')
            result, config = self.fresh(base, others=(taken,))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.network_of(config)[0], digest[4:8])
            demo = re.search(r'(?m)^marker = "([0-9a-f]+)"$', (ROOT / 'deploy/glass_coins.toml').read_text()).group(1)
            self.assertEqual(demo, '5c07')
            # So is the retired validator-sequenced demo's, which no config
            # sets any more: a run whose hash begins with it takes the next
            # two bytes.
            retired = '46369900124-1'
            self.assertEqual(hashlib.sha256(retired.encode()).hexdigest()[:8], '5c06e340')
            result, config = self.fresh(base, retired)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.network_of(config)[0], 'e340')

    def test_a_network_is_not_started_on_a_value_nobody_chose(self):
        cases = [
            dict(tip=''), dict(tip='0'), dict(tip='6'), dict(tip='<html>'), dict(tip='3633613\n1'), dict(deploy=''),
            dict(change=lambda config: config.replace('marker = "d3b6"\n', '')),
            dict(change=lambda config: config.replace('marker = "d3b6"\n', 'marker = "d3b6"\nmarker = "d3b7"\n')),
            dict(change=lambda config: config.replace('marker = "d3b6"', "marker = 'd3b6'")),
            dict(change=lambda config: config.replace('scan_start_height = 3599933\n', '')),
            dict(change=lambda config: config.replace('scan_start_height = 3599933', 'scan_start_height = 3_599_933')),
            dict(others=('deploy/staging/site.caddy',)),
            # A record that cannot be read is no record of what is free.
            dict(markers=None), dict(markers='1029\nC924\n'), dict(markers='1029\n\n'), dict(markers='10290a0b\n'),
            dict(markers='<html>'),
        ]
        for case, arguments in enumerate(cases):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as temporary:
                result, config = self.fresh(Path(temporary), **arguments)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(config.read_text(), arguments.get('change', lambda c: c)(CONFIG))

    def test_services_that_do_not_start_say_why_whichever_way_they_fail(self):
        step = workflow_step('Restart the faucet, the stand-in for X and the Lightning payout service', WORKFLOW)
        # Under `set -e` a failed restart would end the script before the
        # journal is read.
        self.assertIn('systemctl restart glass-faucet-test-faucet glass-faucet-test-xstandin '
                      '|| { said faucet xstandin; exit 1; }\n', step)
        self.assertIn('if ! systemctl restart glass-faucet-test-lightning; then', step)
        self.assertIn('::warning::Could not restart the staging Lightning payout service.', step)
        self.assertNotIn('127.0.0.1:9575/status', step)
        self.assertTrue(step.rstrip().endswith('  done\n  said faucet xstandin\n  exit 1\nREMOTE'), step[-100:])
        # From this restart on, and what was said first.
        self.assertLess(step.index('since=$(date'), step.index('systemctl restart'))
        self.assertIn('--since "$since"', step)
        self.assertIn('| awk "!seen[\\$0]++" | head -n 20\n', step)
        # Run on what a unit whose process never launched leaves in the
        # journal, the filter keeps what systemd says of the failure.
        said = step.split('--no-pager -o cat | ', 1)[1].split('\n', 1)[0]
        journal = '\n'.join([
            'Started glass-faucet-test-faucet.service - Glass Coins staging faucet.',
            'glass-faucet-test-faucet.service: Failed to locate executable /opt/glass-faucet-test/glass: No such file or directory',
            'glass-faucet-test-faucet.service: Main process exited, code=exited, status=203/EXEC',
            "glass-faucet-test-faucet.service: Failed with result 'exit-code'.",
            'glass-faucet-test-faucet.service: Scheduled restart job, restart counter is at 1.',
            'Stopped glass-faucet-test-faucet.service - Glass Coins staging faucet.',
            'Started glass-faucet-test-faucet.service - Glass Coins staging faucet.',
            'Error: keyfile is not a valid wallet',
            'glass-faucet-test-faucet.service: Main process exited, code=exited, status=203/EXEC',
            'glass-faucet-test-faucet.service: Scheduled restart job, restart counter is at 2.',
            'Error: keyfile is not a valid wallet',
        ]) + '\n'
        shown = subprocess.run(['bash', '-c', said], input=journal, capture_output=True, text=True)
        self.assertEqual(shown.stdout.splitlines(), [
            'glass-faucet-test-faucet.service: Failed to locate executable /opt/glass-faucet-test/glass: No such file or directory',
            'glass-faucet-test-faucet.service: Main process exited, code=exited, status=203/EXEC',
            "glass-faucet-test-faucet.service: Failed with result 'exit-code'.",
            'Error: keyfile is not a valid wallet',
        ])

    def test_the_network_is_chosen_before_the_app_is_built_and_the_config_copied(self):
        source = (ROOT / '.github/workflows' / WORKFLOW).read_text()
        choose = workflow_step("Choose this deploy's network", WORKFLOW)
        self.assertIn('https://mutinynet.com/api/blocks/tip/height', choose)
        # The record is read from the host, where reserve-marker.sh keeps it.
        record = '/var/lib/glass-faucet-test-deploy/network-markers'
        self.assertIn(f"deploy \\\n  '[ ! -e {record} ] || cat {record}' \\\n  > \"$RUNNER_TEMP/staging-markers\"\n", choose)
        self.assertIn('markers=$dir/network-markers\n', (STAGING / 'reserve-marker.sh').read_text())
        self.assertIn('python3 deploy/staging/fresh-network.py deploy/staging/glass_coins.toml \\\n'
                      '  "$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT" "$tip" "$RUNNER_TEMP/staging-markers" \\\n'
                      '  deploy/glass_coins.toml\n', choose)
        order = [source.index(f'      - name: {name}\n') for name in
                 ['Set up ssh', "Choose this deploy's network", 'Build the web app',
                  'Copy the binary, config, units, app and Caddy site']]
        self.assertEqual(order, sorted(order))

    def test_every_node_unit_leaves_statuses_65_and_66_to_its_deploy(self):
        for unit in [STAGING / 'glass-faucet-test-node.service', ROOT / 'deploy/glasscoins-node.service']:
            self.assertIn('RestartPreventExitStatus=65 66 77 78\n', unit.read_text(), unit.name)


if __name__ == '__main__':
    unittest.main()
