"""The staging deploy's inputs: the network.json it builds and the files it copies."""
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
        self.assertEqual(network['chain'], 'test')
        self.assertEqual(network['sequencing'], 'validator')
        # The app copies the marker from the deployed node configuration.
        top = config.split('\n[', 1)[0]
        marker = re.search(r'(?m)^marker = "([0-9a-f]*)"$', top).group(1)
        self.assertEqual(network['marker'], marker)
        self.assertNotEqual(marker, json.loads((ROOT / 'web/client/network.json').read_text())['marker'])
        # Each pinned key is the one its section of the config sets. Under
        # validator sequencing the validator is the publisher, so there is
        # no publisher key of its own.
        for key, section in [('validator', 'validator'), ('bridge_key', 'bridge')]:
            body = config.split(f'\n[{section}]\n', 1)[1].split('\n[', 1)[0]
            self.assertIn(f'pubkey = "{network[key]}"', body)
        self.assertNotIn('publisher_key', network)
        self.assertEqual(len({network['validator'], network['bridge_key']}), 2)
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
        config = (STAGING / 'glass_coins.toml').read_text()
        marker = "d3b7"
        commented = re.sub(r'(?m)^marker = .*$', f'marker = "{marker}"  # new prefix', config, count=1)
        for key in ['sequencing', 'pubkey', 'url']:
            commented = re.sub(rf'(?m)^({key} = "[^"]*")$', r'\1  # comment', commented)
        result, network = self.build_with(commented)
        self.assertEqual(result.returncode, 0, result.stderr)
        _, plain = self.build()
        self.assertEqual(network['marker'], marker)
        for key in ['sequencing', 'validator', 'bridge_key', 'faucet', 'faucet_page']:
            self.assertEqual(network[key], plain[key], key)
        # A setting that is there but cannot be read stops the build, for
        # the defaulted identity settings and the required ones alike.
        for pattern, broken in [
            (r'(?m)^marker = .*$', "marker = 'd3b6'"),
            (r'(?m)^marker = .*$', 'marker = d3b6'),
            (r'(?m)^marker = .*$', 'marker = "d3b6"\nmarker = "d3b7"'),
            (r'(?m)^sequencing = .*$', 'sequencing = "validator" trailing'),
            (r'(?m)^pubkey = .*$', "pubkey = '466d'"),
        ]:
            with self.subTest(broken=broken):
                result, _ = self.build_with(re.sub(pattern, lambda _: broken, config, count=1))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('cannot read', result.stderr)

    def test_network_json_takes_the_validator_key_and_windows_from_the_config(self):
        config = (STAGING / 'glass_coins.toml').read_text()
        validator = config.split('\n[validator]\n', 1)[1].split('\n[', 1)[0]
        old = re.search(r'(?m)^pubkey = "([0-9a-f]{64})"$', validator).group(1)
        custom = 'dd' * 32
        edited = config.replace(f'pubkey = "{old}"', f'pubkey = "{custom}"')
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

    def test_the_bridge_uses_a_directory_of_its_current_store_format(self):
        # The bridge refuses a store of another format even when it holds no
        # claims, and the restart job rebuilds only the ledger, so a store
        # format change needs a fresh directory.
        config = (STAGING / 'glass_coins.toml').read_text()
        bridge = re.search(r'(?ms)^\[bridge\]\n.*?^data_dir = "([^"]+)"', config).group(1)
        source = (ROOT / 'crates/node/src/bridge.rs').read_text()
        store_format = re.search(r'const STORE_FORMAT: u32 = (\d+);', source).group(1)
        self.assertEqual(bridge, f'/var/lib/glass-faucet-test/bridge-v{store_format}')

    def test_units_run_as_the_staging_user_and_read_the_installed_config(self):
        for path in STAGING.glob('*.service'):
            unit = path.read_text()
            self.assertIn('User=glass-faucet-test\n', unit, path.name)
        for name in ['node', 'faucet']:
            unit = (STAGING / f'glass-faucet-test-{name}.service').read_text()
            self.assertIn(f'glass {name} --config /opt/glass-faucet-test/glass_coins.toml', unit)
        self.assertIn('RestartPreventExitStatus=65 66 75 78\n', (STAGING / 'glass-faucet-test-node.service').read_text())

    def restart(self, base, statuses, *binary):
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
        result = host.run(STAGING / 'restart-node.sh', stage, data, *binary, EXIT_STATUS=statuses, CLOCK_STEP='600')
        return host, data, result

    def test_status_75_puts_the_previous_binary_back_and_fails(self):
        # An older build's directory whose publications have not settled:
        # nothing in it changes, and only that build may carry them on.
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / 'glass'
            binary.write_text('new build')
            Path(f'{binary}.previous').write_text('old build')
            host, data, result = self.restart(Path(temporary), '75', str(binary))
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(binary.read_text(), 'old build')
            archive = data / 'node-v12/archive'
            self.assertEqual(sorted(p.name for p in archive.iterdir()), ['bundles.jsonl', 'queue.bin', 'state.bin'])
            self.assertIn('::error title=The staging node needs draining first::', result.stdout)
            actions = [call[1] for call in host.read()['calls'] if call[0] == 'systemctl']
            self.assertLess(actions.index('stop'), actions.index('start'))
            step = workflow_step('Install and restart the node', WORKFLOW)
            self.assertLess(step.index('glass.previous'), step.index('install -m 755 "$stage/glass"'))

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
        for statuses, log_kept in [('1', True), ('78', True), ('65,78', True), ('65,65', True), ('65,1', True),
                                   ('66,66', False), ('66,65', False), ('65,66,65', False)]:
            with self.subTest(statuses=statuses), tempfile.TemporaryDirectory() as temporary:
                host, data, result = self.restart(Path(temporary), statuses)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual((data / 'node-v12/archive/bundles.jsonl').exists(), log_kept)
                self.assertEqual((data / 'node-v12/archive/queue.bin').exists(), log_kept)
                self.assertEqual((data / 'bridge/withdrawals.jsonl').read_text(), 'kept')

    def test_every_node_unit_leaves_statuses_65_and_66_to_its_deploy(self):
        for unit in [STAGING / 'glass-faucet-test-node.service', ROOT / 'deploy/glasscoins-node-l2.service',
                     ROOT / 'deploy/glasscoins-node.service']:
            self.assertIn('RestartPreventExitStatus=65 66 75 78\n', unit.read_text(), unit.name)
        # The L1 demo starts its whole directory over for either status.
        restart = workflow_step('Install and restart the node', 'deploy.yml')
        self.assertIn('[ "$status" = 65 ] || [ "$status" = 66 ] || exit 1\n', restart)
        # 75 puts back the binary saved before this deploy installed its own.
        self.assertLess(restart.index('cp -p /usr/local/bin/glass /usr/local/bin/glass.previous'),
                        restart.index('install -m 755 "$stage/glass" /usr/local/bin/glass'))
        self.assertLess(restart.index('[ "$status" = 75 ]'), restart.index('[ "$status" = 65 ]'))
        self.assertIn('install -m 755 /usr/local/bin/glass.previous /usr/local/bin/glass\n', restart)


if __name__ == '__main__':
    unittest.main()
