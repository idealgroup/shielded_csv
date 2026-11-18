"""The staging deploy's inputs: the network.json it builds and the files it copies."""
import importlib.util
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

from deploy_test_support import ROOT, workflow_step
from l2_deploy_test_support import Host

STAGING = ROOT / 'deploy/staging'
WORKFLOW = 'deploy-staging.yml'
# What network-json.py reads [names] with: Python 3.11's own TOML parser,
# or the same parser packaged as tomli. Without either it refuses to build.
TOML = importlib.util.find_spec('tomllib') or importlib.util.find_spec('tomli')
needs_toml = unittest.skipUnless(TOML, 'needs Python 3.11 or tomli, as the staging build does')


class StagingSite(unittest.TestCase):
    def build(self, host='staging.example.org', faucet_host='faucet.staging.example.org'):
        with tempfile.TemporaryDirectory() as temporary:
            network = Path(temporary) / 'network.json'
            shutil.copy2(ROOT / 'web/client/network.json', network)
            result = subprocess.run(
                [sys.executable, str(STAGING / 'network-json.py'), host, faucet_host,
                 str(STAGING / 'glass_coins.toml'), str(network)],
                capture_output=True, text=True)
            return result, json.loads(network.read_text())

    @needs_toml
    def test_network_json_names_the_staging_origin_and_pins_the_config_keys(self):
        result, network = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        config = (STAGING / 'glass_coins.toml').read_text()
        for key, path in [('publisher', 'publisher'), ('vrpc', 'vrpc'), ('archive', 'archive'),
                          ('courier', 'courier'), ('validator_url', 'validator'),
                          ('explorer_api', 'explorer-api'),
                          ('bridge', 'bridge'), ('captcha', 'create'), ('metrics', 'metrics')]:
            self.assertEqual(network[key], f'https://staging.example.org/{path}')
        self.assertEqual(network['faucet'], 'https://faucet.staging.example.org/faucet')
        self.assertEqual(network['faucet_page'], 'https://faucet.staging.example.org/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://staging.example.org')
        # The names service the faucet serves under /names, on its own host.
        self.assertEqual(network['names'], 'https://faucet.staging.example.org/faucet/names')
        self.assertEqual(network['chain'], 'test')
        self.assertEqual(network['sequencing'], 'validator')
        # Each pinned key is the one its section of the config sets.
        for key, section in [('validator', 'validator'), ('publisher_key', 'publisher'), ('bridge_key', 'bridge')]:
            body = config.split(f'\n[{section}]\n', 1)[1].split('\n[', 1)[0]
            self.assertIn(f'pubkey = "{network[key]}"', body)
        self.assertEqual(len({network['validator'], network['publisher_key'], network['bridge_key']}), 3)
        # No address of the checked-in local file survives.
        self.assertNotIn('127.0.0.1', json.dumps(network))

    @needs_toml
    def test_dev_faucet_page_and_api_keep_the_staging_wallet_and_courier(self):
        result, network = self.build('dev-wallet.ideal.group', 'dev-faucet.ideal.group')
        self.assertEqual(result.returncode, 0, result.stderr)
        config = (STAGING / 'glass_coins.toml').read_text()
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('url = "https://FAUCET_HOST/faucet"', faucet)
        self.assertIn('app = "https://FAUCET_HOST/"', faucet)
        self.assertIn('issuer = "https://DEPLOY_HOST/faucet"', faucet,
                      'moving the HTTP host must not change seed-derived requests or token challenges')
        self.assertIn('courier = "https://DEPLOY_HOST/courier"', faucet)
        self.assertEqual(network['courier'], 'https://dev-wallet.ideal.group/courier')
        self.assertEqual(network['validator_url'], 'https://dev-wallet.ideal.group/validator')
        self.assertEqual(network['faucet'], 'https://dev-faucet.ideal.group/faucet')
        self.assertEqual(network['faucet_page'], 'https://dev-faucet.ideal.group/')
        self.assertEqual(network['faucet_wallet_origin'], 'https://dev-wallet.ideal.group')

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

    @needs_toml
    def test_network_json_names_no_names_service_unless_the_config_enables_it(self):
        config = (STAGING / 'glass_coins.toml').read_text()
        with tempfile.TemporaryDirectory() as temporary:
            # Read as TOML, as the faucet reads it: a comment after the
            # value, or after the table's header, and quotes around either
            # name, change nothing.
            for header, body, expected in [
                ('[names]', 'enable = false', None),
                ('[names]', '#enable = true', None),
                ('[names]', 'enable = true', True),
                ('[names]', 'enable = true # tips to X handles', True),
                ('[names]', 'enable=true#on', True),
                ('[names]', 'enable = false # off', None),
                ('[names] # tips to X handles', 'enable = true', True),
                ('[ names ]', 'enable = true', True),
                ('["names"]', 'enable = true', True),
                ('[names]', '"enable" = true', True),
                ("['names']", "'enable' = true", True),
                ('["names"]', '"enable" = false', None),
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

    @needs_toml
    def test_network_json_refuses_an_enable_that_is_not_a_boolean(self):
        config = (STAGING / 'glass_coins.toml').read_text()
        with tempfile.TemporaryDirectory() as temporary:
            for body in ['enable = "true"', 'enable = 1', 'enable = yes']:
                edited = Path(temporary) / 'glass_coins.toml'
                edited.write_text(config.replace('[names]\nenable = true', f'[names]\n{body}'))
                network = Path(temporary) / 'network.json'
                shutil.copy2(ROOT / 'web/client/network.json', network)
                result = subprocess.run(
                    [sys.executable, str(STAGING / 'network-json.py'), 'staging.example.org',
                     'faucet.staging.example.org', str(edited), str(network)],
                    capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0, body)

    def test_network_json_refuses_to_build_without_a_toml_parser(self):
        # Neither tomllib nor tomli importable, as on a Python before 3.11
        # without tomli: the build stops, naming what it needs, and leaves
        # network.json as it was, rather than guess whether [names] is on.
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
            result = subprocess.run(
                [sys.executable, '-c', blocked, str(STAGING / 'network-json.py'),
                 'staging.example.org', 'faucet.staging.example.org',
                 str(STAGING / 'glass_coins.toml'), str(network)],
                capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn('needs a TOML parser', result.stderr)
            self.assertEqual(network.read_text(), (ROOT / 'web/client/network.json').read_text())

    def test_the_names_service_keeps_its_tips_across_deploys_and_is_proxied(self):
        config = (STAGING / 'glass_coins.toml').read_text()
        names = config.split('\n[names]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('enable = true', names)
        self.assertIn('app = "https://DEPLOY_HOST/"', names, 'the sign-in comes back to the wallet')
        data_dir = re.search(r'data_dir = "([^"]+)"', names).group(1)
        # Durable, apart from the faucet's records, which go with each restart.
        self.assertTrue(data_dir.startswith('/var/lib/glass-faucet-test/'), data_dir)
        self.assertNotIn('/run/', data_dir)
        unit = (STAGING / 'glass-faucet-test-faucet.service').read_text()
        state = re.search(r'(?m)^StateDirectory=(\S+)$', unit).group(1)
        self.assertEqual('/var/lib/' + state, data_dir, 'the unit makes the directory writable')
        self.assertIn('ProtectSystem=strict', unit)
        # The faucet's own wallet and records stay volatile.
        self.assertIn('RuntimeDirectory=glass-faucet-test-faucet\n', unit)
        faucet = config.split('\n[faucet]\n', 1)[1].split('\n[', 1)[0]
        self.assertIn('data_dir = "/run/glass-faucet-test-faucet"', faucet)
        # The faucet host proxies every /faucet/ path, /faucet/names/ among them,
        # to the faucet, whose routes allow any origin (glass_node::rpc::cors).
        site = (STAGING / 'site.caddy').read_text()
        addr = re.search(r'\n\[faucet\]\naddr = "127\.0\.0\.1:(\d+)"', config).group(1)
        self.assertRegex(site, r'FAUCET_HOST \{[^}]*handle_path /faucet/\* \{\s*reverse_proxy 127\.0\.0\.1:' + addr)

    def test_network_json_refuses_a_host_that_is_not_a_bare_name(self):
        for host in ['staging.example.org/x', 'https://staging.example.org', 'a b', '']:
            for hosts in [(host, 'faucet.staging.example.org'), ('staging.example.org', host)]:
                result, network = self.build(*hosts)
                self.assertNotEqual(result.returncode, 0, hosts)
                self.assertEqual(network['chain'], 'local', 'the file is left as it was')

    def test_every_route_of_the_site_reaches_a_port_the_config_or_a_unit_binds(self):
        config = (STAGING / 'glass_coins.toml').read_text()
        units = ''.join(path.read_text() for path in STAGING.glob('*.service'))
        bound = set(re.findall(r'addr = "127\.0\.0\.1:(\d+)"', config)) | set(re.findall(r'PORT=(\d+)', units))
        proxied = set(re.findall(r'reverse_proxy 127\.0\.0\.1:(\d+)', (STAGING / 'site.caddy').read_text()))
        self.assertTrue(proxied)
        self.assertLessEqual(proxied, bound)
        # The welcome listener is loopback only.
        welcome = re.search(r'welcome_addr = "127\.0\.0\.1:(\d+)"', config).group(1)
        self.assertNotIn(welcome, proxied)
        self.assertIn(f'FAUCET_WELCOME_URL=http://127.0.0.1:{welcome}/welcome', units)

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

    def test_units_run_as_the_staging_user_and_read_the_installed_config(self):
        for path in STAGING.glob('*.service'):
            unit = path.read_text()
            self.assertIn('User=glass-faucet-test\n', unit, path.name)
        for name in ['node', 'faucet']:
            unit = (STAGING / f'glass-faucet-test-{name}.service').read_text()
            self.assertIn(f'glass {name} --config /opt/glass-faucet-test/glass_coins.toml', unit)
        self.assertIn('RestartPreventExitStatus=65 66\n', (STAGING / 'glass-faucet-test-node.service').read_text())

    def restart(self, base, statuses):
        """Run the node restart against the stand-in host, the node exiting
        with each of `statuses` in turn before it serves."""
        host = Host(base)
        stage = base / 'stage'
        stage.mkdir()
        shutil.copy2(ROOT / 'deploy/rebuild-l2-ledger.sh', stage)
        data = base / 'data'
        archive = data / 'node-v12/archive'
        archive.mkdir(parents=True)
        (archive / 'state.bin').write_text('old ledger')
        (archive / 'bundles.jsonl').write_text('signed blocks')
        (archive / 'queue.bin').write_text('pending sigil')
        for kept in ['node/courier/mailbox', 'bridge/withdrawals.jsonl']:
            (data / kept).parent.mkdir(parents=True)
            (data / kept).write_text('kept')
        # The clock jumps so that a node that never serves reaches the
        # deadline in a few rounds.
        result = host.run(STAGING / 'restart-node.sh', stage, data, EXIT_STATUS=statuses, CLOCK_STEP='600')
        return host, data, result

    def test_the_restart_step_runs_the_script_and_nothing_else_rebuilds(self):
        step = workflow_step('Install and restart the node', WORKFLOW)
        self.assertIn('bash "$stage/restart-node.sh" "$stage"\n', step)
        self.assertNotIn('rebuild-l2-ledger.sh', step)
        self.assertNotIn('ExecMainStatus', step)

    def test_status_65_rebuilds_the_ledger_and_keeps_the_signed_log(self):
        with tempfile.TemporaryDirectory() as temporary:
            host, data, result = self.restart(Path(temporary), '65')
            self.assertEqual(result.returncode, 0, result.stderr)
            archive = data / 'node-v12/archive'
            self.assertEqual(sorted(p.name for p in archive.iterdir()), ['bundles.jsonl', 'queue.bin'])
            self.assertEqual((data / 'node-ledger.bak-20261112T000000Z-65/state.bin').read_text(), 'old ledger')
            self.assertNotIn('::warning', result.stdout)

    def test_only_status_66_starts_a_new_network(self):
        # A consensus version change: the ledger is refused, then the log.
        for statuses in ['66', '65,66']:
            with self.subTest(statuses=statuses), tempfile.TemporaryDirectory() as temporary:
                host, data, result = self.restart(Path(temporary), statuses)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(list((data / 'node-v12/archive').iterdir()), [])
                old = data / 'node-ledger.bak-20261112T000000Z-66'
                self.assertEqual((old / 'bundles.jsonl').read_text(), 'signed blocks')
                self.assertEqual((old / 'queue.bin').read_text(), 'pending sigil')
                self.assertIn('::warning title=Staging started a new network::', result.stdout)
                for kept in ['node/courier/mailbox', 'bridge/withdrawals.jsonl']:
                    self.assertEqual((data / kept).read_text(), 'kept')
                actions = [call[1] for call in host.read()['calls'] if call[0] == 'systemctl']
                self.assertEqual(actions.count('stop'), actions.count('start'))
                self.assertEqual(actions.count('start'), len(statuses.split(',')))

    def test_no_status_is_handled_twice_and_any_other_failure_keeps_the_log(self):
        for statuses, log_kept in [('1', True), ('65,65', True), ('65,1', True),
                                   ('66,66', False), ('66,65', False), ('65,66,65', False)]:
            with self.subTest(statuses=statuses), tempfile.TemporaryDirectory() as temporary:
                host, data, result = self.restart(Path(temporary), statuses)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual((data / 'node-v12/archive/bundles.jsonl').exists(), log_kept)
                self.assertEqual((data / 'node-v12/archive/queue.bin').exists(), log_kept)

    def test_every_node_unit_leaves_statuses_65_and_66_to_its_deploy(self):
        for unit in [STAGING / 'glass-faucet-test-node.service', ROOT / 'deploy/glasscoins-node-l2.service',
                     ROOT / 'deploy/glasscoins-node.service']:
            self.assertIn('RestartPreventExitStatus=65 66\n', unit.read_text(), unit.name)
        # The L1 demo starts its whole directory over for either status.
        restart = workflow_step('Install and restart the node', 'deploy.yml')
        self.assertIn('[ "$status" = 65 ] || [ "$status" = 66 ] || exit 1\n', restart)


if __name__ == '__main__':
    unittest.main()
