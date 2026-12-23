"""deploy/mainnet/bitcoin-metrics.py against a fake bitcoind JSON-RPC."""
import base64
import fnmatch
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from deploy_test_support import ROOT

SCRIPT = ROOT / 'deploy/mainnet/bitcoin-metrics.py'
COOKIE = b'__cookie__:not-a-real-secret'
ADDRESS = 'bc1p' + 'q' * 58      # the publisher's address now
OLD = 'bc1p' + 'z' * 58          # an earlier DA key's, still in the wallet
# A stand-in for systemctl: it records its arguments, prints the listing and
# the error output, and exits with the status the test leaves beside it.
SYSTEMCTL = """#!/bin/sh
here=$(dirname "$0")
printf '%s\\n' "$@" > "$here/arguments"
cat "$here/listing"
cat "$here/stderr" >&2
exit "$(cat "$here/status")"
"""


class Bitcoind:
    def __init__(self):
        self.calls = []             # (path, method, params)
        self.chain_down = False     # getblockchaininfo answers an error
        self.no_wallet = False      # the wallet is not loaded
        self.cut = False            # the listunspent answer stops short of its length
        self.slow = 0               # seconds listunspent takes
        self.outputs = [{'address': ADDRESS, 'amount': 0.015, 'confirmations': 3},
                        {'address': ADDRESS, 'amount': 0.00000001, 'confirmations': 0},
                        {'address': OLD, 'amount': 5, 'confirmations': 100}]


def rpc(fake):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.headers.get('Authorization') != 'Basic ' + base64.b64encode(COOKIE).decode():
                self.send_response(401)
                self.end_headers()
                return
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            method, params = request['method'], request['params']
            fake.calls.append((self.path, method, params))
            status, result, error = 200, None, None
            if method == 'getblockchaininfo':
                if fake.chain_down:
                    status, error = 500, {'code': -28, 'message': 'Loading block index...'}
                else:
                    result = {'chain': 'main', 'blocks': 880000, 'headers': 880001,
                              'bestblockhash': 'ab' * 32, 'initialblockdownload': False}
            elif method == 'getblockheader':
                result = {'time': 1765900000, 'height': 880000}
            elif method == 'listunspent':
                time.sleep(fake.slow)
                if fake.no_wallet:
                    status, error = 500, {'code': -18, 'message': 'Requested wallet does not exist or is not loaded'}
                else:
                    # listunspent minconf maxconf addresses include_unsafe
                    wanted = params[2] if len(params) > 2 else None
                    result = [o for o in fake.outputs if wanted is None or o['address'] in wanted]
            body = json.dumps({'result': result, 'error': error, 'id': request['id']}).encode()
            self.send_response(status)
            cut = fake.cut and method == 'listunspent'
            self.send_header('Content-Length', str(len(body) + (100 if cut else 0)))
            self.end_headers()
            self.wfile.write(body)
            if cut:
                self.close_connection = True

    return Handler


def free_port():
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


class BitcoinMetrics(unittest.TestCase):
    def setUp(self):
        self.fake = Bitcoind()
        server = ThreadingHTTPServer(('127.0.0.1', 0), rpc(self.fake))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        cookie = Path(temporary.name) / '.cookie'
        cookie.write_bytes(COOKIE + b'\n')
        self.address = Path(temporary.name) / 'publisher-address'
        self.address.write_text(ADDRESS + '\n')
        self.systemctl = Path(temporary.name) / 'systemctl'
        self.systemctl.write_text(SYSTEMCTL)
        self.systemctl.chmod(0o755)
        self.listing(b'', 0)
        self.args = ['--wallet', 'glass-coins-watch', '--rpc', f'http://127.0.0.1:{server.server_address[1]}',
                     '--cookie', str(cookie), '--address-file', str(self.address),
                     '--systemctl', str(self.systemctl), '--disk', temporary.name]
        self.start()
        self.addCleanup(self.stop)

    def listing(self, text, status, stderr=b''):
        """What the stand-in systemctl prints, its exit status and its error output."""
        self.systemctl.with_name('listing').write_bytes(text)
        self.systemctl.with_name('stderr').write_bytes(stderr)
        self.systemctl.with_name('status').write_text(str(status))

    def start(self):
        port = free_port()
        self.url = f'http://127.0.0.1:{port}'
        self.process = subprocess.Popen(
            [sys.executable, str(SCRIPT), '--listen', f'127.0.0.1:{port}', *self.args],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        for _ in range(100):
            try:
                socket.create_connection(('127.0.0.1', port), timeout=1).close()
                break
            except OSError:
                time.sleep(0.1)

    def stop(self):
        self.process.terminate()
        _, stderr = self.process.communicate(timeout=10)
        self.assertNotIn('not-a-real-secret', stderr)

    def restart(self):
        """A fresh process, with nothing cached."""
        self.stop()
        self.start()

    def get(self, path='/metrics'):
        try:
            with urllib.request.urlopen(self.url + path, timeout=10) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.loads(error.read())

    def test_metrics_report_the_tip_and_the_da_balance_in_sats(self):
        status, metrics = self.get()
        self.assertEqual(status, 200)
        disk = metrics.pop('disk')
        self.assertEqual(metrics, {
            'chain': 'main', 'blocks': 880000, 'headers': 880001, 'initial_block_download': False,
            'tip_time': 1765900000, 'da_balance': {'confirmed': 1_500_000, 'pending': 1},
            'failed_units': []})
        self.assertEqual(sorted(disk), ['free', 'total'])
        self.assertTrue(all(isinstance(value, int) for value in disk.values()))
        self.assertTrue(0 < disk['free'] <= disk['total'])
        self.assertEqual([(path, method) for path, method, _ in self.fake.calls], [
            ('/', 'getblockchaininfo'), ('/', 'getblockheader'),
            ('/wallet/glass-coins-watch', 'listunspent')])
        # The publisher's own query: its address only, unconfirmed included.
        self.assertEqual(self.fake.calls[2][2], [0, 9_999_999, [ADDRESS], True])

    def test_the_node_writes_the_address_where_the_metrics_read_it(self):
        # The mainnet config's [publisher] address_file, in the runtime
        # directory the node's unit makes and keeps, readable by the metrics.
        metrics = SCRIPT.read_text()
        config = (ROOT / 'deploy/glass_coins_mainnet.toml').read_text()
        unit = (ROOT / 'deploy/glasscoins-node-mainnet.service').read_text()
        path = re.search(r'^ADDRESS_FILE = "(.+)"$', metrics, re.M)[1]
        self.assertIn(f'\naddress_file = "{path}"\n', config.split('[publisher]', 1)[1].split('\n[', 1)[0])
        directory = Path(path).parent
        self.assertEqual(directory.parent, Path('/run'))
        self.assertIn(f'\nRuntimeDirectory={directory.name}\n', unit)
        self.assertIn('\nRuntimeDirectoryMode=0755\n', unit)
        self.assertIn('\nRuntimeDirectoryPreserve=yes\n', unit)

    def test_without_the_publisher_address_there_is_no_balance(self):
        old = self.address.with_name('old-address')
        old.write_text(OLD + '\n')
        for text in [None, 'not-an-address\n', ADDRESS.upper(), b'\xff' + ADDRESS.encode(),
                     'link', 'pipe']:
            if self.address.exists() or self.address.is_symlink():
                self.address.unlink()
            if text == 'link':
                self.address.symlink_to(old)   # a valid address, but not through a link
            elif text == 'pipe':
                os.mkfifo(self.address)        # would block a reader forever
            elif text is None:
                pass
            elif isinstance(text, bytes):
                self.address.write_bytes(text)
            else:
                self.address.write_text(text)
            self.restart()
            started = time.monotonic()
            status, metrics = self.get()
            self.assertLess(time.monotonic() - started, 5, text)
            self.assertEqual(status, 200, text)
            self.assertIsNone(metrics['da_balance'], text)
            self.assertIn('publisher address', metrics['da_error'], text)
            self.assertEqual(metrics['blocks'], 880000)

    def test_a_wallet_answer_cut_short_still_reports_the_chain(self):
        self.fake.cut = True
        status, metrics = self.get()
        self.assertEqual(status, 200)
        self.assertIsNone(metrics['da_balance'])
        self.assertIn('IncompleteRead', metrics['da_error'])
        self.assertEqual(metrics['blocks'], 880000)

    def test_answers_are_cached_and_requests_choose_nothing(self):
        self.get()
        self.get()
        self.assertEqual(len(self.fake.calls), 3, 'the second answer comes from the cache')
        for path in ['/', '/metrics/', '/metrics?method=stop', '/wallet/glass-coins-watch', '/health/']:
            self.assertEqual(self.get(path)[0], 404, path)
        self.assertEqual(len(self.fake.calls), 3)

    def test_health_asks_the_chain_alone(self):
        self.fake.slow = 30
        started = time.monotonic()
        self.assertEqual(self.get('/health'), (200, {'chain': 'main'}))
        self.assertLess(time.monotonic() - started, 5)
        self.assertEqual([method for _, method, _ in self.fake.calls], ['getblockchaininfo'])
        self.fake.chain_down = True
        self.assertEqual(self.get('/health')[0], 503)

    def test_health_answers_while_a_wallet_query_is_slow(self):
        self.fake.slow = 8
        errors = []

        def slow_metrics():
            try:
                self.get()
            except Exception as error:  # surfaced below, not lost in the thread
                errors.append(error)
        slow = threading.Thread(target=slow_metrics, daemon=True)
        slow.start()
        self.addCleanup(slow.join, 30)
        deadline = time.monotonic() + 10
        while not any(method == 'listunspent' for _, method, _ in self.fake.calls):
            self.assertFalse(errors, 'the slow /metrics request failed')
            self.assertTrue(slow.is_alive(), 'the slow /metrics request ended before the wallet query')
            self.assertLess(time.monotonic(), deadline, 'the wallet query never started')
            time.sleep(0.05)
        started = time.monotonic()
        self.assertEqual(self.get('/health'), (200, {'chain': 'main'}))
        self.assertLess(time.monotonic() - started, 5)
        # A second /metrics waits for the first and takes its answer: the
        # wallet is asked once.
        self.assertEqual(self.get()[0], 200)
        self.assertEqual(sum(method == 'listunspent' for _, method, _ in self.fake.calls), 1)
        slow.join(30)
        self.assertFalse(errors)

    def test_a_wallet_not_loaded_still_reports_the_chain(self):
        self.fake.no_wallet = True
        status, metrics = self.get()
        self.assertEqual(status, 200)
        self.assertIsNone(metrics['da_balance'])
        self.assertIn('not loaded', metrics['da_error'])
        self.assertEqual(metrics['blocks'], 880000)

    def test_failed_units_are_listed_by_name_alone(self):
        self.listing(('glass-mainnet-payouts.service loaded failed failed Shielded CSV mainnet: payouts\n'
                      '\u25cf glass-mainnet-ip-intel.service loaded failed failed Refresh the lists\n'
                      'glasscoins-node-mainnet.service loaded failed failed Node\n').encode(), 0)
        status, metrics = self.get()
        self.assertEqual(status, 200)
        self.assertEqual(metrics['failed_units'], ['glass-mainnet-ip-intel.service', 'glass-mainnet-payouts.service',
                                                   'glasscoins-node-mainnet.service'])
        self.assertNotIn('units_error', metrics)
        # Failed units alone, of the network's: what the unit patterns match.
        arguments = self.systemctl.with_name('arguments').read_text().split('\n')
        self.assertEqual(arguments[:6], ['list-units', '--state=failed', '--plain', '--no-legend',
                                         '--no-pager', '--full'])
        self.assertEqual(arguments[6:-1], ['glass-mainnet-*', 'glasscoins-node-mainnet.service'])

    def test_a_listing_that_cannot_be_read_is_unknown_and_the_chain_stays(self):
        for text, status, error in [
                (b'', 1, 'exited with 1'),
                (b'sshd.service loaded failed failed OpenSSH\n', 0, 'unexpected form'),
                (b'glass-mainnet-app.service; rm -rf / loaded failed failed\n', 0, 'unexpected form'),
                (None, 0, 'could not be run')]:
            if text is None:
                self.args[self.args.index('--systemctl') + 1] = str(self.systemctl.with_name('missing'))
            else:
                self.listing(text, status)
            self.restart()
            code, metrics = self.get()
            self.assertEqual(code, 200, text)
            self.assertIsNone(metrics['failed_units'], text)
            self.assertIn(error, metrics['units_error'], text)
            self.assertNotIn('sshd', json.dumps(metrics))
            self.assertNotIn('rm -rf', json.dumps(metrics))
            self.assertEqual(metrics['blocks'], 880000)
            self.assertEqual(metrics['da_balance'], {'confirmed': 1_500_000, 'pending': 1})

    def test_a_failed_listing_carries_systemctls_own_message_bounded_and_clean(self):
        prefix = 'systemctl list-units exited with 1'
        for stderr, expected in [
                (b'', prefix),
                (b' \n\t\n', prefix),
                (b'Failed to list units: Transport endpoint is not connected\n',
                 prefix + ': Failed to list units: Transport endpoint is not connected'),
                ('Failed\r\n\n to\tlist \x1b[31munits\x00 \u25cf caf\u00e9'.encode() + b' \xff\n',
                 prefix + ': Failed to list ?[31munits? ? caf? ?'),
                (b'long line\n' * 1000, prefix + ': ' + ('long line ' * 16))]:
            with self.subTest(stderr=stderr[:80]):
                self.listing(b'', 1, stderr)
                self.restart()
                code, metrics = self.get()
                self.assertEqual(code, 200)
                self.assertIsNone(metrics['failed_units'])
                self.assertEqual(metrics['units_error'], expected)
                self.assertLessEqual(len(metrics['units_error']), len(prefix + ': ') + 160)
                self.assertEqual(metrics['blocks'], 880000)
        # What systemctl warns of on a listing it could make is not passed on.
        self.listing(b'', 0, b'a warning\n')
        self.restart()
        _, metrics = self.get()
        self.assertEqual(metrics['failed_units'], [])
        self.assertNotIn('warning', json.dumps(metrics))

    def test_a_disk_that_cannot_be_measured_is_unknown_and_the_chain_stays(self):
        self.args[self.args.index('--disk') + 1] = str(self.address.with_name('gone'))
        self.restart()
        status, metrics = self.get()
        self.assertEqual(status, 200)
        self.assertIsNone(metrics['disk'])
        self.assertEqual(metrics['disk_error'], 'statvfs failed (FileNotFoundError)')
        self.assertEqual(metrics['failed_units'], [])
        self.assertEqual(metrics['blocks'], 880000)

    def test_the_unit_patterns_cover_every_unit_of_the_network(self):
        # Every unit the mainnet install puts in place, the node's included,
        # is one the listing asks for and one whose name is passed on; the
        # monitor accepts the same names.
        metrics = SCRIPT.read_text()
        patterns = eval(re.search(r'^UNIT_PATTERNS = (\(.+\))$', metrics, re.M)[1])
        unit = re.search(r'^UNIT = re\.compile\((r".+")\)$', metrics, re.M)[1]
        monitor = (ROOT / 'deploy/mainnet-monitor/mainnet-monitor.py').read_text()
        self.assertEqual(re.search(r'^HOST_UNIT = re\.compile\((r".+")\)$', monitor, re.M)[1], unit)
        names = [path.name for path in [*(ROOT / 'deploy/mainnet').glob('*.service'),
                                        *(ROOT / 'deploy/mainnet').glob('*.timer'),
                                        ROOT / 'deploy/glasscoins-node-mainnet.service']]
        install = (ROOT / 'deploy/install-mainnet-node.sh').read_text()
        for name in ['glass-mainnet-ip-intel.timer', 'glass-mainnet-ingress-rollback.service',
                     'glass-mainnet-payouts.service', 'glasscoins-node-mainnet.service']:
            self.assertIn(name, names)
        for name in names:
            self.assertIn(name.rsplit('.', 1)[0], install, name)
            self.assertTrue(any(fnmatch.fnmatchcase(name, pattern) for pattern in patterns), name)
            self.assertTrue(re.fullmatch(eval(unit), name), name)

    def test_the_metrics_unit_may_reach_systemd_but_no_network(self):
        unit = (ROOT / 'deploy/mainnet/glass-mainnet-metrics.service').read_text()
        for lines in ['RestrictAddressFamilies=AF_INET AF_UNIX', 'IPAddressDeny=any\nIPAddressAllow=localhost',
                      'NoNewPrivileges=yes', 'CapabilityBoundingSet=', 'ProtectSystem=strict', 'ProtectHome=yes',
                      'PrivateTmp=yes', 'PrivateDevices=yes', 'ProtectProc=invisible', 'RestrictSUIDSGID=yes',
                      'SystemCallFilter=@system-service\nSystemCallFilter=~@privileged @resources']:
            self.assertIn(f'\n{lines}\n', unit)

    def test_the_metrics_unit_runs_under_the_account_the_installer_creates(self):
        # dbus-daemon refuses a dynamic user, so systemctl could list nothing.
        path = ROOT / 'deploy/mainnet/glass-mainnet-metrics.service'
        unit = path.read_text()
        self.assertNotRegex(unit, r'(?m)^\s*DynamicUser')
        self.assertIn('\nUser=glass-mainnet-host-metrics\n', unit)
        self.assertIn('\nGroup=glass-mainnet-host-metrics\n', unit)
        self.assertIn('\nSupplementaryGroups=bitcoin\n', unit)
        user = re.search(r'^User=(.+)$', unit, re.M)[1]
        install = (ROOT / 'deploy/install-mainnet-node.sh').read_text()
        self.assertEqual(re.search(r'^metrics_user=(.+)$', install, re.M)[1], user)
        # The unit's own name is what systemd lends a running unit with
        # DynamicUser: the installer would take that user for the account.
        self.assertNotEqual(user, path.stem)

    def test_an_unreadable_chain_answers_503(self):
        self.fake.chain_down = True
        status, answer = self.get()
        self.assertEqual(status, 503)
        self.assertIn('Loading block index', answer['error'])
        self.assertTrue(answer['error'].startswith('bitcoind unreadable: '), answer)

    def test_an_unreadable_chain_still_reports_the_host(self):
        # A full disk or a failed unit is still reported while bitcoind is down.
        self.fake.chain_down = True
        self.listing(b'glass-mainnet-payouts.service loaded failed failed Shielded CSV mainnet: payouts\n', 0)
        status, answer = self.get()
        self.assertEqual(status, 503)
        self.assertEqual(sorted(answer), ['disk', 'error', 'failed_units'])
        self.assertIn('Loading block index', answer['error'])
        self.assertEqual(answer['failed_units'], ['glass-mainnet-payouts.service'])
        disk = answer['disk']
        self.assertEqual(sorted(disk), ['free', 'total'])
        self.assertTrue(all(isinstance(value, int) for value in disk.values()))
        self.assertTrue(0 < disk['free'] <= disk['total'])
        # Neither fact readable: null with why, and still a 503.
        self.listing(b'', 1)
        self.args[self.args.index('--disk') + 1] = str(self.systemctl.with_name('missing'))
        self.restart()
        status, answer = self.get()
        self.assertEqual(status, 503)
        self.assertIsNone(answer['disk'])
        self.assertEqual(answer['disk_error'], 'statvfs failed (FileNotFoundError)')
        self.assertIsNone(answer['failed_units'])
        self.assertEqual(answer['units_error'], 'systemctl list-units exited with 1')


if __name__ == '__main__':
    unittest.main()
