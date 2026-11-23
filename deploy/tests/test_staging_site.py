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
        self.assertEqual(workflow.count("bash -s -- \"$STAGE\" <<'REMOTE'"), 3)
        self.assertEqual(workflow.count("bash -s -- \"$STAGE\" \"$GITHUB_REF\" <<'REMOTE'"), 1)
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

    def rollover(self, base, records, staged='bridge-v2', chain=None, switches=False, rerun=False):
        """Run the bridge-store guard for an installed store holding
        `records`, against an esplora stand-in answering from `chain`
        (txid to confirmations, the tip at height 100)."""
        import http.server
        import threading
        old = base / 'bridge-v1'
        configs = []
        if not rerun:
            old.mkdir(exist_ok=True)
            (old / 'withdrawals.jsonl').write_text(''.join(json.dumps(r) + '\n' for r in records))
            for name, directory in [('installed', old), ('staged', base / staged)]:
                config = base / f'{name}.toml'
                config.write_text(f'[vrpc]\ndata_dir = "{base}/vrpc"\n[bridge]\nenable = true\n'
                                  f'data_dir = "{directory}"\n[bridge.gate]\nissuer = "x"\n')
                configs.append(str(config))
        chain = chain or {}

        def status(depth):
            return {'confirmed': depth > 0, 'block_height': 101 - depth}

        class Esplora(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                parts = self.path.split('/')
                if self.path == '/blocks/tip/height':
                    body = b'100'
                elif parts[3] == 'outspend':
                    # `chain['outspend']`: (spending txid, its confirmations).
                    spender = chain.get('outspend')
                    answer = {'spent': False}
                    if spender and parts[2] == '11' * 32 and parts[4] == '0':
                        answer = {'spent': True, 'txid': spender[0], 'status': status(spender[1])}
                    body = json.dumps(answer).encode()
                else:
                    depth = chain.get(parts[2])
                    if depth is None:
                        self.send_error(404)
                        return
                    body = json.dumps(status(depth)).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        server = http.server.HTTPServer(('127.0.0.1', 0), Esplora)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            arguments = ['--switches'] if switches else ['--esplora', f'http://127.0.0.1:{server.server_port}']
            if rerun:
                configs = [str(base / 'installed.toml'), str(base / 'staged.toml')]
            return subprocess.run(
                [sys.executable, str(STAGING / 'check-bridge-rollover.py'), *arguments, *configs],
                capture_output=True, text=True)
        finally:
            server.shutdown()
            server.server_close()

    # A one-input, one-output transaction, with and without a witness: the
    # same txid either way.
    LEGACY_TX = ('02000000' '01' + '11' * 32 + '00000000' '00' 'ffffffff'
                 '01' '1027000000000000' '00' '00000000')
    SEGWIT_TX = ('02000000' '0001' '01' + '11' * 32 + '00000000' '00' 'ffffffff'
                 '01' '1027000000000000' '00' '01' '01' 'aa' '00000000')

    def txid(self):
        import hashlib
        raw = bytes.fromhex(self.LEGACY_TX)
        return hashlib.sha256(hashlib.sha256(raw).digest()).digest()[::-1].hex()

    KEY = 'aa' * 32

    def records(self):
        key = self.KEY
        return {
            'claimed': {'event': 'claimed', 'key': key, 'claim': '00', 'acknowledgement': '00', 'received_at': 1},
            'paid': {'event': 'settled', 'key': key, 'state': 'paid', 'payout': {'key': key}},
            'signed': {'event': 'signed', 'key': key, 'transaction': self.SEGWIT_TX, 'fee': 1},
            'lightning': {'event': 'settled', 'key': key, 'state': 'paid',
                          'payout': {'key': key, 'lightning': {'preimage': '00'}}},
            'pending': {'event': 'settled', 'key': key, 'state': 'lightning_pending', 'payout': {'key': key},
                        'reason': 'Lightning payment is in flight; waiting for settlement'},
            'expired': {'event': 'settled', 'key': key, 'state': 'expired'},
            'rejected': {'event': 'settled', 'key': key, 'state': 'rejected', 'reason': 'x'},
            'attempt': {'event': 'lightning_attempt', 'key': key, 'node_id': 'n', 'fee_limit_sats': 1},
        }

    def test_the_bridge_store_is_left_only_with_every_claim_reconciled(self):
        r = self.records()
        claimed, paid, signed = r['claimed'], r['paid'], r['signed']
        cases = [
            # (records, chain, allowed, what the refusal names)
            ([], {}, True, ''),
            ([claimed, r['expired']], {}, True, ''),
            ([claimed, r['rejected']], {}, True, ''),
            ([claimed, r['pending'], r['attempt'], r['lightning']], {}, True, ''),
            # Acknowledged: the next settlement pass may pay it.
            ([claimed], {}, False, 'acknowledged, not yet settled'),
            # A replacement claim is acknowledged anew.
            ([claimed, r['expired'], claimed], {}, False, 'acknowledged, not yet settled'),
            ([claimed, paid], {}, False, 'no signed transaction'),
            ([claimed, r['pending']], {}, False, 'Lightning payment pending'),
            ([claimed, paid, signed], {}, False, 'unknown to the chain'),
            ([claimed, paid, signed], {self.txid(): 0}, False, '0 of 6 confirmations'),
            ([claimed, paid, signed], {self.txid(): 5}, False, '5 of 6 confirmations'),
            ([claimed, paid, signed], {self.txid(): 6}, True, ''),
            ([claimed, paid, {**signed, 'transaction': self.LEGACY_TX}], {self.txid(): 6}, True, ''),
            ([claimed, paid, {**signed, 'transaction': 'zz'}], {}, False, 'not hex'),
            # A log the bridge would not replay cannot be vouched for.
            ([paid], {}, False, 'unknown claim'),
            ([claimed, signed], {}, False, 'unpaid or already signed'),
            ([claimed, paid, claimed], {}, False, 'replacement of a paid claim'),
            ([claimed, {'event': 'settled', 'key': self.KEY, 'state': 'new'}], {}, False, 'unknown claim state'),
            ([claimed, {'event': 'other', 'key': self.KEY}], {}, False, 'unknown event'),
            ([{'key': self.KEY}], {}, False, 'not a bridge log record'),
        ]
        for records, chain, allowed, reason in cases:
            with tempfile.TemporaryDirectory() as tmp:
                result = self.rollover(Path(tmp), records, chain=chain)
                self.assertEqual(result.returncode, 0 if allowed else 1, (records, result.stderr))
                self.assertIn(reason, result.stderr)

    def test_the_bridge_store_guard_reads_the_log_as_the_bridge_replays_it(self):
        r = self.records()
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            log = base / 'bridge-v1/withdrawals.jsonl'
            self.assertEqual(self.rollover(base, [r['claimed'], r['expired']]).returncode, 0)
            whole = log.read_text()
            # A torn final record is what the bridge truncates at startup.
            log.write_text(whole + '{"event":"claimed","key":"' + self.KEY)
            self.assertEqual(self.guard(base).returncode, 0)
            # A terminated record that does not parse is not.
            log.write_text(whole + 'not json\n')
            result = self.guard(base)
            self.assertEqual(result.returncode, 1)
            self.assertIn('not a bridge log record', result.stderr)
            log.write_text(whole + '\n')
            self.assertEqual(self.guard(base).returncode, 1)
            # Nor is a log that cannot be read at all.
            log.unlink()
            log.mkdir()
            result = self.guard(base)
            self.assertEqual(result.returncode, 1)
            self.assertIn('cannot be read', result.stderr)

    def guard(self, base, *arguments):
        return subprocess.run(
            [sys.executable, str(STAGING / 'check-bridge-rollover.py'), '--esplora', 'http://127.0.0.1:1',
             *arguments, str(base / 'installed.toml'), str(base / 'staged.toml')],
            capture_output=True, text=True)

    EXPIRED = 'Lightning invoice expired unpaid; funds remain in this claim and need operator recovery'
    PAID_ELSEWHERE = 'invoice was already paid outside this withdrawal; manual recovery required'

    def test_the_terminal_lightning_reasons_are_the_ones_the_bridge_logs(self):
        bridge = (ROOT / 'crates/node/src/bridge.rs').read_text()
        guard = (STAGING / 'check-bridge-rollover.py').read_text()
        for reason in [self.EXPIRED, self.PAID_ELSEWHERE]:
            self.assertEqual(bridge.count(f'"{reason}"'), 1, reason)
            self.assertIn(f"'{reason}'", guard)

    def test_an_operator_can_record_a_lightning_payout_the_bridge_will_not_make(self):
        r = self.records()
        mark = f'# settled by hand\n{self.KEY} refunded by hand, see the ops log\n'
        for reason in [self.EXPIRED, self.PAID_ELSEWHERE]:
            with tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                terminal = {**r['pending'], 'reason': reason}
                self.assertEqual(self.rollover(base, [r['claimed'], r['pending'], terminal]).returncode, 1)
                (base / 'bridge-v1/rollover-reconciled').write_text(mark)
                result = self.guard(base)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn('taken as settled by the operator: refunded by hand', result.stdout)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self.rollover(base, [r['claimed']])
            reconciled = base / 'bridge-v1/rollover-reconciled'
            reconciled.write_text(mark)
            terminal = {**r['pending'], 'reason': self.EXPIRED}
            for records, reason in [
                # A payment the bridge may still make stays open: a refused
                # deploy starts the bridge again, and it would pay.
                ([r['claimed'], r['pending']], 'may still make this Lightning payment'),
                ([r['claimed'], {**r['pending'], 'reason': None}], 'may still make this Lightning payment'),
                # The last reason logged decides.
                ([r['claimed'], terminal, r['pending']], 'may still make this Lightning payment'),
                # The file settles nothing else.
                ([r['claimed']], 'acknowledged, not yet settled'),
                ([r['claimed'], r['paid']], 'no signed transaction'),
                ([r['claimed'], r['expired']], 'not a pending Lightning payment or an unconfirmed'),
            ]:
                result = self.rollover(base, records)
                self.assertEqual(result.returncode, 1, records)
                self.assertIn(reason, result.stderr)
            # A key of no claim, or a line with no note, is refused.
            self.rollover(base, [r['claimed'], terminal])
            reconciled.write_text(f'{self.KEY} refunded\n{"bb" * 32} refunded\n')
            self.assertIn('not a pending Lightning payment or an unconfirmed', self.guard(base).stderr)
            reconciled.write_text(f'{self.KEY}\n')
            result = self.guard(base)
            self.assertEqual(result.returncode, 1)
            self.assertIn('expected a withdrawal key in hex and a note', result.stderr)

    def test_an_operator_can_record_a_payout_the_chain_shows_conflicted(self):
        r = self.records()
        signed = [r['claimed'], r['paid'], r['signed']]
        other = 'cc' * 32
        cases = [
            # (chain, allowed, what the refusal names)
            # Unknown to the chain, an input spent by another final transaction.
            ({'outspend': (other, 6)}, True, ''),
            ({self.txid(): 0, 'outspend': (other, 9)}, True, ''),
            # The conflict is not final, there is none, or the spender is the payout.
            ({'outspend': (other, 5)}, False, 'does not show signed transaction'),
            ({}, False, 'does not show signed transaction'),
            ({self.txid(): 0, 'outspend': (self.txid(), 6)}, False, 'does not show signed transaction'),
            # A payout that is confirming is not conflicted, whatever the file says.
            ({self.txid(): 2, 'outspend': (other, 6)}, False, 'does not show signed transaction'),
        ]
        for chain, allowed, reason in cases:
            with tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                self.rollover(base, signed)
                (base / 'bridge-v1/rollover-reconciled').write_text(f'{self.KEY} paid again by hand\n')
                result = self.rollover(base, signed, chain=chain, rerun=True)
                self.assertEqual(result.returncode, 0 if allowed else 1, (chain, result.stderr))
                self.assertIn(reason, result.stderr)
                if allowed:
                    self.assertIn('conflicted on the chain, taken as settled by the operator', result.stdout)
        # Final on the chain needs no file, and without one a conflict is not assumed.
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self.assertEqual(self.rollover(base, signed, chain={self.txid(): 6}).returncode, 0)
            result = self.rollover(base, signed, chain={'outspend': (other, 6)})
            self.assertEqual(result.returncode, 1)
            self.assertIn('unknown to the chain', result.stderr)

    def test_a_config_the_deploy_cannot_read_is_never_taken_as_no_store(self):
        r = self.records()
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            self.rollover(base, [r['claimed'], r['paid']])
            installed = base / 'installed.toml'
            plain = installed.read_text()
            line = f'data_dir = "{base}/bridge-v1"'
            self.assertIn(line + '\n[bridge.gate]', plain)
            # A trailing comment is TOML the reader takes: still a switch.
            installed.write_text(plain.replace(line + '\n[bridge.gate]', line + '  # the claim log\n[bridge.gate]'))
            self.assertEqual(self.guard(base, '--switches').returncode, 0)
            self.assertEqual(self.guard(base).returncode, 1)
            # Forms the reader does not take stop the deploy: neither answer.
            for other in [f"data_dir = '{base}/bridge-v1'", f'"data_dir" = "{base}/bridge-v1"',
                          'data_dir = """\nx"""']:
                installed.write_text(plain.replace(line + '\n[bridge.gate]', other + '\n[bridge.gate]'))
                for arguments in [('--switches',), ()]:
                    result = self.guard(base, *arguments)
                    self.assertNotIn(result.returncode, (0, 3), other)

    def test_the_bridge_store_switch_is_read_from_the_configs_alone(self):
        r = self.records()
        open_claim = [r['claimed'], r['paid']]
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            # The same store: nothing is left behind, whatever it holds.
            self.assertEqual(self.rollover(base, open_claim, staged='bridge-v1').returncode, 0)
            self.assertEqual(self.rollover(base, open_claim, staged='bridge-v1', switches=True).returncode, 3)
            # Another store is a switch whatever the log holds: empty,
            # unreadable or absent, it is inspected only once the node stopped.
            self.assertEqual(self.rollover(base, open_claim, switches=True).returncode, 0)
            self.assertEqual(self.rollover(base, [], switches=True).returncode, 0)
            (base / 'bridge-v1/withdrawals.jsonl').write_text('not json\n')
            self.assertEqual(self.guard(base, '--switches').returncode, 0)
            shutil.rmtree(base / 'bridge-v1')
            self.assertEqual(self.guard(base, '--switches').returncode, 0)
            # A store with no log holds no claim.
            self.assertEqual(self.guard(base).returncode, 0)
            # An unreachable chain cannot vouch for a signed payout.
            signed = open_claim + [{**r['signed'], 'transaction': self.LEGACY_TX}]
            self.rollover(base, signed)
            result = self.guard(base)
            self.assertEqual(result.returncode, 1)
            self.assertIn('cannot check', result.stderr)
            # A first install has no installed config and so no store.
            for arguments, status in [((), 0), (('--switches',), 3)]:
                result = subprocess.run(
                    [sys.executable, str(STAGING / 'check-bridge-rollover.py'), *arguments,
                     str(base / 'absent.toml'), str(base / 'staged.toml')], capture_output=True, text=True)
                self.assertEqual(result.returncode, status)
            # A failure of the script itself is neither answer.
            result = subprocess.run([sys.executable, str(STAGING / 'check-bridge-rollover.py'), '--switches'],
                                    capture_output=True, text=True)
            self.assertNotIn(result.returncode, (0, 3))

    def test_the_deploy_stops_the_node_before_it_inspects_the_bridge_store(self):
        step = workflow_step('Install and restart the node', WORKFLOW)
        probe = step.index('check-bridge-rollover.py" --switches')
        stop = step.index('systemctl stop "$unit"')
        guard = step.index('check-bridge-rollover.py" "$installed"')
        self.assertLess(probe, stop)
        self.assertLess(stop, guard)
        self.assertLess(guard, step.index('install -m 755 "$stage/glass"'))
        self.assertLess(guard, step.index('restart-node.sh'))
        decision = step[probe:step.index('install -d /opt/glass-faucet-test')]
        # Only "no switch" skips the check; any other answer stops the deploy.
        self.assertIn('|| switch=$?', decision)
        self.assertRegex(decision, r'\n\s+3\) ;;\n\s+\*\)\n(.*\n)*?\s+exit 1 ;;')
        refusal = decision[decision.index('if ! python3'):decision.index('fi ;;')]
        self.assertIn('systemctl start "$unit"', refusal)
        self.assertIn('exit 1', refusal)
        # A preview never changes the store: refused before the node stops.
        preview = decision[decision.index('if [ "$ref" != refs/heads/main ]'):stop - probe]
        self.assertIn('exit 1', preview)
        self.assertIn('ref=$2\n', step)
        self.assertIn('"$STAGE" "$GITHUB_REF" <<', step)
        self.assertIn('deploy/node_config.py', workflow_step(
            'Copy the binary, config, units, app and Caddy site', WORKFLOW))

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
