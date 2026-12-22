"""Run the mainnet monitor against local fakes of the mainnet host's Bitcoin
metrics, the explorer, the health endpoints, the webhook and Telegram's Bot
API; nothing leaves this host."""
import calendar
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from urllib.parse import urlsplit

from deploy_test_support import ROOT

MONITOR = ROOT / 'deploy/mainnet-monitor'
SCRIPT = MONITOR / 'mainnet-monitor.py'
PUBLISH = MONITOR / 'publish-page.py'
UNITS = [MONITOR / 'glass-mainnet-monitor.service', MONITOR / 'glass-mainnet-monitor.timer']
SECRET = 'hook-s3cr3t-7f2c9a'
TOKEN = '123456789:tg-s3cr3t_7f2c9a'
GROUP = '-4012345678'
# JSON nested deeper than the decoder's recursion limit.
DEEP = b'[' * 100_000 + b']' * 100_000
MAX_SATS = 21_000_000 * 100_000_000


class Fake:
    """What the fake services answer; the tests change it between runs."""

    def __init__(self):
        self.down = set()           # paths and first path parts answering 500
        # The Bitcoin metrics (/m/bitcoin): what the host's bitcoind reports.
        self.tip = 100
        self.headers = None         # the headers it knows; None: the tip
        self.ibd = False
        self.tip_age = 60           # seconds since the tip's time
        self.chain = 'main'
        self.no_wallet = False      # the DA watch wallet is not loaded
        self.confirmed, self.pending = 2_000_000, 0
        # The host's own facts in the metrics: its root filesystem's free and
        # total bytes and its failed units; None with an error: unreadable.
        # host False: a host released before it reports them.
        self.host = True
        self.disk = {'free': 120 * 2 ** 30, 'total': 160 * 2 ** 30}
        self.disk_error = None
        self.failed_units = []
        self.units_error = None
        # bitcoind cannot be read: the metrics answer 503 with `error` and
        # the host's facts (only `error` with host False).
        self.bitcoind_down = False
        self.scanned = 100
        self.sequencing = 'validator'
        self.queued = 0
        self.blocks = []            # (ordinal, state), oldest first
        self.first = 1              # the first signed ordinal (2 with a genesis deposit)
        self.truncated = set()      # paths whose answer is cut mid-chunk
        self.short = set()          # paths whose answer stops short of its length
        self.drip = set()           # paths answering a byte every 0.1 s
        self.raw = {}               # '/x/status', '/x/pending' or '/m/bitcoin' -> answer
        self.raw_503 = {}           # path -> the body of a 503 it answers
        self.blocks_requests = 0    # /x/blocks requests, which the monitor never makes
        self.hook_status = 200
        self.hook_hang = None       # an Event: a POST arriving sets hook_reached, then waits on it
        self.hook_reached = threading.Event()
        self.posts = []
        # The Bot API: what each sendMessage took, as (chat_id, text).
        self.tg_sent = []
        self.tg_fail_after = None   # take this many sendMessage calls, refuse the rest
        self.tg_ok = True           # False: answer 200 with ok false
        self.tg_moved = {}          # chat id -> the supergroup Telegram says it became
        self.tg_updates = []        # getUpdates's result
        self.tg_usernames = {}      # getChat: '@name' (lower case) -> chat id
        self.tg_refusal = None      # (status, description) for every sendMessage
        self.tg_threads = []        # each sendMessage's message_thread_id (None: General)
        self.tg_closed = set()      # topics that refuse messages
        self.tg_close_once = set()  # topics that refuse the next message, then reopen
        self.tg_drip_refusal = False  # a 401 whose body comes a byte every 0.1 s
        # The faucet's /status (/f/status): what the digest counts.
        self.welcomed, self.welcome_amount, self.enrolled, self.campaign = 20, 2, 5, 100
        # Its sign_ins: provider -> (verified, failed, denied[, inactive]),
        # inactive left out as a faucet released before it leaves it out;
        # None: a faucet released before them, which gives none.
        self.sign_ins = None
        self.sign_ins_since = 1000
        # A `young` count each provider's entry also gives, as a faucet
        # that counts young sign-ins does; None: none given.
        self.sign_ins_young = None
        # The wallet server's /metrics/admission (/w/metrics/admission): the
        # last whole hour's counts, and how far into it the server started
        # (None: before it).
        self.admission = {'requests': 40, 'welcomed': 12, 'refused': 2, 'challenged': 20,
                          'top_network_share': 0.2}
        self.admission_started = None
        # The wallet server's onboarding counts (/w/metrics), and how often
        # they were asked for.
        self.wallet_metrics = {'2026-12-18': {'wallet_created': 4, 'first_coin_received': 3},
                               '2026-12-19': {'wallet_created': 9, 'first_coin_received': 8,
                                              'first_payment_sent': 2, 'backup_restored': 1}}
        self.wallet_metrics_requests = 0

    def admission_answer(self):
        def iso(seconds):
            return time.strftime('%Y-%m-%dT%H:%M:%S.000Z', time.gmtime(seconds))
        hour = int(time.time()) // 3600 * 3600
        since = hour - 3600 + (self.admission_started or 0)
        return {'hour': iso(hour),
                'current': {'since': iso(hour), 'requests': 1, 'welcomed': 1, 'refused': 0,
                            'challenged': 0, 'top_network_share': 1},
                'previous': {'since': iso(since), **self.admission}}

    def set_blocks(self, states):
        """states[i] is ledger block i + first's state."""
        self.blocks = [(n + self.first, state) for n, state in enumerate(states)]

    def publication(self):
        """/status's summary of the blocks, as the node computes it."""
        open_blocks = [(n, state) for n, state in self.blocks if state != 'l1_confirmed']
        return {'newest': self.blocks[-1][0] if self.blocks else 0,
                'open': len(open_blocks),
                'oldest_open': ({'ordinal': open_blocks[0][0], 'state': open_blocks[0][1]}
                                if open_blocks else None)}


def handler(fake):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def answer(self, status, body):
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
            self.send_response(status)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            parts = urlsplit(self.path).path.strip('/').split('/')
            if self.path in fake.short or parts[0] in fake.short:
                # Close before the declared length: the reader sees a short body.
                self.wfile.write(data[:len(data) - 2])
                self.close_connection = True
                return
            self.wfile.write(data)

        def do_GET(self):
            url = urlsplit(self.path)
            path = url.path
            parts = path.strip('/').split('/')
            if path in fake.down or parts[0] in fake.down:
                return self.answer(500, b'down')
            if path in fake.drip or parts[0] in fake.drip:
                self.send_response(200)
                self.send_header('Content-Length', '600')
                self.end_headers()
                try:
                    for _ in range(600):
                        self.wfile.write(b' ')
                        self.wfile.flush()
                        time.sleep(0.1)
                except OSError:
                    pass  # the monitor gave up
                return
            if path in fake.truncated or parts[0] in fake.truncated:
                self.send_response(200)
                self.send_header('Transfer-Encoding', 'chunked')
                self.end_headers()
                self.wfile.write(b'100\r\n{"cut": ')
                self.close_connection = True
                return
            if path == '/landing':
                return self.answer(200, b'sign in')
            if parts[0] == 'r1':
                self.send_response(302)
                self.send_header('Location', '/landing')
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            if parts[0] in ('h1', 'h2'):
                return self.answer(200, b'OK')
            if path == '/x/blocks':
                fake.blocks_requests += 1
            if path in fake.raw_503:
                return self.answer(503, fake.raw_503[path])
            if path in fake.raw:
                return self.answer(200, fake.raw[path])
            if path == '/m/bitcoin':
                balance = ({'da_balance': None, 'da_error': "the DA watch wallet 'glass-coins-watch': "
                            'listunspent: Requested wallet does not exist or is not loaded'}
                           if fake.no_wallet else
                           {'da_balance': {'confirmed': fake.confirmed, 'pending': fake.pending}})
                host = {}
                if fake.host:
                    host = {'disk': fake.disk, 'failed_units': fake.failed_units}
                    if fake.disk_error is not None:
                        host['disk_error'] = fake.disk_error
                    if fake.units_error is not None:
                        host['units_error'] = fake.units_error
                if fake.bitcoind_down:
                    return self.answer(503, {'error': 'bitcoind unreadable: getblockchaininfo: '
                                                      'Loading block index...', **host})
                return self.answer(200, {
                    'chain': fake.chain, 'blocks': fake.tip,
                    'headers': fake.tip if fake.headers is None else fake.headers,
                    'initial_block_download': fake.ibd,
                    'tip_time': int(time.time()) - fake.tip_age, **balance, **host})
            if path == '/x/status':
                return self.answer(200, {'marker': 'ab', 'scanned_height': fake.scanned,
                                         'shielded_blocks': len(fake.blocks), 'publisher': True,
                                         'sequencing': fake.sequencing,
                                         'publication': fake.publication()})
            if path == '/f/status':
                status = {'amount': 230, 'welcome_amount': fake.welcome_amount,
                          'welcomed': fake.welcomed, 'enrolled': fake.enrolled,
                          'campaign': {'start': fake.campaign, 'days': 7}}
                if fake.sign_ins is not None:
                    status['sign_ins'] = {'since': fake.sign_ins_since, 'providers': {
                        name: {'verified': counts[0], 'failed': counts[1], 'denied': counts[2],
                               **({'inactive': counts[3]} if len(counts) > 3 else {}),
                               **({'young': fake.sign_ins_young} if fake.sign_ins_young is not None else {}),
                               'last_verified': fake.sign_ins_since if counts[0] else None}
                        for name, counts in fake.sign_ins.items()}}
                return self.answer(200, status)
            if path == '/w/metrics/admission':
                return self.answer(200, fake.admission_answer())
            if path == '/w/metrics':
                fake.wallet_metrics_requests += 1
                return self.answer(200, fake.wallet_metrics)
            if path == '/x/pending':
                return self.answer(200, {'queued': [], 'queued_count': fake.queued, 'landed': {},
                                         'in_flight': None, 'additional_in_flight': [],
                                         'in_flight_count': 0})
            self.answer(404, b'not found')

        def do_POST(self):
            body = self.rfile.read(int(self.headers['Content-Length']))
            if self.path.startswith('/tg/'):
                if self.path == f'/tg/bot{TOKEN}/getUpdates':
                    return self.answer(200, {'ok': True, 'result': fake.tg_updates})
                if self.path == f'/tg/bot{TOKEN}/getChat':
                    name = str(json.loads(body)['chat_id']).lower()
                    if name not in fake.tg_usernames:
                        return self.answer(400, {'ok': False, 'error_code': 400,
                                                 'description': 'Bad Request: chat not found'})
                    return self.answer(200, {'ok': True, 'result': {
                        'id': fake.tg_usernames[name], 'type': 'supergroup'}})
                if self.path != f'/tg/bot{TOKEN}/sendMessage':
                    return self.answer(401, {'ok': False, 'error_code': 401,
                                             'description': 'Unauthorized'})
                if fake.tg_drip_refusal:
                    self.send_response(401)
                    self.send_header('Content-Length', '600')
                    self.end_headers()
                    try:
                        for _ in range(600):
                            self.wfile.write(b' ')
                            self.wfile.flush()
                            time.sleep(0.1)
                    except OSError:
                        pass
                    return
                if fake.tg_refusal:
                    status, description = fake.tg_refusal
                    return self.answer(status, {'ok': False, 'error_code': status,
                                                'description': description})
                message = json.loads(body)
                chat = str(message['chat_id'])
                if message.get('message_thread_id') in fake.tg_close_once:
                    fake.tg_close_once.discard(message['message_thread_id'])
                    return self.answer(400, {'ok': False, 'error_code': 400,
                                             'description': 'Bad Request: TOPIC_CLOSED'})
                if message.get('message_thread_id') in fake.tg_closed:
                    return self.answer(400, {'ok': False, 'error_code': 400,
                                             'description': 'Bad Request: TOPIC_CLOSED'})
                if chat in fake.tg_moved:
                    return self.answer(400, {
                        'ok': False, 'error_code': 400,
                        'description': 'Bad Request: group chat was upgraded to a supergroup chat',
                        'parameters': {'migrate_to_chat_id': fake.tg_moved[chat]}})
                if fake.tg_fail_after is not None and len(fake.tg_sent) >= fake.tg_fail_after:
                    return self.answer(429, {'ok': False, 'error_code': 429,
                                             'description': 'Too Many Requests: retry after 5',
                                             'parameters': {'retry_after': 5}})
                if not fake.tg_ok:
                    return self.answer(200, {'ok': False})
                fake.tg_sent.append((chat, message['text']))
                fake.tg_threads.append(message.get('message_thread_id'))
                return self.answer(200, {'ok': True, 'result': {'message_id': len(fake.tg_sent)}})
            if self.path == f'/redirect/{SECRET}':
                self.send_response(302)
                self.send_header('Location', '/landing')
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            if self.path == f'/hook/{SECRET}':
                if fake.hook_hang is not None:
                    fake.hook_reached.set()
                    fake.hook_hang.wait(30)
                    return
                if fake.hook_status == 200:
                    fake.posts.append(json.loads(body)['text'])
                return self.answer(fake.hook_status, b'ok')
            self.answer(404, b'not found')
    return Handler


def closed_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


class MainnetMonitor(unittest.TestCase):
    def setUp(self):
        self.fake = Fake()
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), handler(self.fake))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.state = Path(temporary.name) / 'state'
        base = f'http://127.0.0.1:{self.server.server_address[1]}'
        self.base = base
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith('MONITOR_') and key != 'STATE_DIRECTORY'}
        self.env.update({
            'MONITOR_NAME': 'test net',
            'MONITOR_HEALTH_URLS': f'{base}/h1/health {base}/h2/health',
            'MONITOR_EXPLORER_URL': f'{base}/x',
            'MONITOR_METRICS_URL': f'{base}/m/bitcoin',
            'MONITOR_FAUCET_URL': f'{base}/f',
            'MONITOR_ADMISSION_URL': f'{base}/w/metrics/admission',
            'MONITOR_TIMEOUT_SECONDS': '5',
            'MONITOR_WEBHOOK_URL': f'{base}/hook/{SECRET}',
            'STATE_DIRECTORY': str(self.state),
        })
        self.fake.set_blocks(['l1_confirmed'] * 3)
        self.results = []

    def run_monitor(self, *args, code=0, **env):
        result = subprocess.run([sys.executable, str(SCRIPT), *args], text=True, capture_output=True,
                                env={**self.env, **env}, timeout=60)
        self.assertNotIn(SECRET, result.stdout + result.stderr)
        self.assertNotIn(TOKEN.split(':')[1], result.stdout + result.stderr)
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        return result

    def sent(self, run=None, **env):
        """Run once and return what this run posted (one text or None)."""
        before = len(self.fake.posts)
        self.run_monitor(**env) if run is None else run()
        posts = self.fake.posts[before:]
        self.assertLessEqual(len(posts), 1, 'at most one POST a run')
        return posts[0] if posts else None

    def test_all_healthy_sends_nothing(self):
        self.fake.sign_ins = {'github': (0, 0, 0), 'x': (0, 0, 0)}
        result = self.run_monitor()
        self.assertEqual(self.fake.posts, [])
        self.assertNotIn('FAIL', result.stdout)
        for key in ['endpoint', 'bitcoind', 'balance', 'disk', 'units', 'explorer', 'scan lag', 'sequencing',
                    'validator', 'unconfirmed', 'admission', 'welcome caps', 'welcome network']:
            self.assertIn(f'ok   {key}', result.stdout)
        for provider in ['github', 'x']:
            self.assertIn(f'skip sign-in {provider}: not judged this run: no two readings of its '
                          'counters yet', result.stdout)
        self.assertIn("skip welcome rate: not judged this run: no reading of the faucet's welcomes "
                      'from an hour ago yet', result.stdout)
        result = self.run_monitor()
        self.assertEqual(self.fake.posts, [])
        for key in ['sign-in github', 'sign-in x']:
            self.assertIn(f'ok   {key}', result.stdout)
        self.assertTrue((self.state / 'state.json').exists())
        self.assertEqual(self.fake.blocks_requests, 0, '/blocks is never read')

    def test_endpoint_down_alerts_once_repeats_then_resolves(self):
        self.fake.down.add('/h2/health')
        text = self.sent()
        self.assertIn(f'[test net] ALERT endpoint {self.base}/h2/health', text)
        self.assertNotIn('/h1/', text)
        self.assertIsNone(self.sent(), 'no repeat within MONITOR_REPEAT_SECONDS')
        self.assertIn('STILL FAILING endpoint', self.sent(MONITOR_REPEAT_SECONDS='0'))
        self.fake.down.clear()
        self.assertIn(f'[test net] RESOLVED endpoint {self.base}/h2/health', self.sent())
        self.assertIsNone(self.sent())

    def test_low_balance_counts_unconfirmed_outputs(self):
        self.fake.confirmed, self.fake.pending = 400_000, 100_000
        text = self.sent()
        self.assertIn('ALERT balance: DA balance 0.00500000 BTC (500000 sats) is below '
                      '0.01000000 BTC (1000000 sats) (400000 sats confirmed, 100000 sats '
                      'unconfirmed)', text)
        self.fake.pending = 600_000
        self.assertIn('RESOLVED balance', self.sent())

    def test_unreachable_metrics_are_not_a_low_balance(self):
        self.fake.down.add('m')
        text = self.sent()
        self.assertIn(f'ALERT bitcoind: bitcoin metrics {self.base}/m/bitcoin unreachable: HTTP 500',
                      text)
        self.assertNotIn('ALERT balance', text)
        self.assertNotIn('scan lag', text)
        # The node's own height still ages blocks.
        self.assertIn('ok   unconfirmed', self.run_monitor('--dry-run').stdout)
        self.fake.down.clear()
        self.fake.confirmed = 10
        text = self.sent()
        self.assertIn('RESOLVED bitcoind', text)
        self.assertIn('ALERT balance:', text)

    def test_wallet_not_loaded_fails_the_balance_only(self):
        self.fake.no_wallet = True
        text = self.sent()
        self.assertIn("ALERT balance: bitcoind gives no DA balance: the DA watch wallet "
                      "'glass-coins-watch'", text)
        self.assertNotIn('ALERT bitcoind', text)
        self.assertIn('ok   scan lag', self.run_monitor('--dry-run').stdout)
        self.fake.no_wallet = False
        self.assertIn('RESOLVED balance', self.sent())

    def test_bitcoind_behind_or_syncing_or_off_mainnet(self):
        self.fake.tip_age = 7300
        self.assertIn('ALERT bitcoind: bitcoind has had no new block for 121 minutes (its tip, '
                      '100, is older than 7200 s)', self.sent())
        self.fake.tip_age = 60
        self.assertIn('RESOLVED bitcoind', self.sent())
        self.fake.ibd = True
        self.assertIn('ALERT bitcoind: bitcoind is still in its initial block download',
                      self.sent())
        self.fake.ibd = False
        self.assertIn('RESOLVED bitcoind', self.sent())
        self.fake.headers = 107
        self.assertIn('ALERT bitcoind: bitcoind has validated to height 100, 7 blocks behind the '
                      'headers it knows (more than 6)', self.sent())
        self.fake.headers = None
        self.assertIn('RESOLVED bitcoind', self.sent())
        self.fake.chain = 'test'
        self.assertIn("ALERT bitcoind: bitcoind reports chain 'test', not 'main'", self.sent())

    def test_another_chain_or_a_sync_judges_neither_balance_nor_scan_lag(self):
        # Both alerts active on mainnet's readings.
        self.fake.confirmed = 1
        self.fake.scanned = 90
        text = self.sent()
        self.assertIn('ALERT balance:', text)
        self.assertIn('ALERT scan lag:', text)
        # A testnet bitcoind answers well-formed metrics with a large
        # balance and a tip the node is close to: neither alert clears.
        self.fake.chain = 'test'
        self.fake.confirmed = 10 ** 8
        self.fake.tip = 91  # within the lag of the node's 90
        text = self.sent()
        self.assertIn("ALERT bitcoind: bitcoind reports chain 'test', not 'main'", text)
        self.assertNotIn('RESOLVED', text)
        # Nor does a mainnet bitcoind that is not current: still in its
        # initial sync, behind the headers it knows, or without new blocks.
        self.fake.chain = 'main'
        for setting, value, normal in [('ibd', True, False), ('headers', 100, None),
                                       ('tip_age', 7300, 60)]:
            setattr(self.fake, setting, value)
            self.assertNotIn('RESOLVED', self.sent() or '', setting)
            result = self.run_monitor('--dry-run')
            self.assertIn('skip balance: not judged this run: bitcoind is not current',
                          result.stdout, setting)
            setattr(self.fake, setting, normal)
        # Current, the same readings resolve both.
        text = self.sent()
        self.assertIn('RESOLVED balance', text)
        self.assertIn('RESOLVED scan lag', text)

    def test_a_nearly_full_disk_alerts_and_resolves(self):
        self.fake.disk = {'free': 20 * 2 ** 30, 'total': 160 * 2 ** 30}
        text = self.sent()
        self.assertIn("ALERT disk: the mainnet host's root filesystem has 20.0 GiB free of 160.0 GiB "
                      '(12%; alert at 15%)', text)
        self.assertNotIn('ALERT units', text)
        self.assertNotIn('ALERT bitcoind', text)
        # The public history keeps the reading, not the threshold.
        row = json.loads((self.state / 'history.jsonl').read_text().splitlines()[-1])
        self.assertIn('(12%)', row['checks']['disk'])
        self.assertNotIn('alert at', row['checks']['disk'])
        # Exactly the threshold's share free is enough.
        self.fake.disk = {'free': 24 * 2 ** 30, 'total': 160 * 2 ** 30}
        self.assertIn('RESOLVED disk', self.sent())
        self.assertIn('ALERT disk', self.sent(MONITOR_MIN_DISK_FREE_PERCENT='16'))

    def test_a_failed_unit_alerts_and_resolves(self):
        self.fake.failed_units = ['glass-mainnet-payouts.service', 'glass-mainnet-ip-intel.service']
        text = self.sent()
        self.assertIn('ALERT units: systemd on the mainnet host holds 2 units of the network as failed: '
                      'glass-mainnet-ip-intel.service, glass-mainnet-payouts.service.', text)
        self.assertNotIn('ALERT disk', text)
        self.fake.failed_units = ['glass-mainnet-ingress-rollback.service']
        self.assertIn('STILL FAILING units: systemd on the mainnet host holds 1 unit of the network as '
                      'failed: glass-mainnet-ingress-rollback.service.', self.sent(MONITOR_REPEAT_SECONDS='0'))
        self.fake.failed_units = []
        self.assertIn('RESOLVED units', self.sent())

    def test_host_facts_the_host_could_not_read_alert_as_unknown(self):
        self.fake.disk, self.fake.disk_error = None, 'statvfs failed (PermissionError)'
        self.fake.failed_units = None
        self.fake.units_error = 'systemctl could not be run (FileNotFoundError)'
        text = self.sent()
        self.assertIn("ALERT disk: the mainnet host's root filesystem space is unknown: the host could not "
                      'read it (statvfs failed (PermissionError))', text)
        self.assertIn('ALERT units: whether a unit of the mainnet network failed is unknown: the host could '
                      'not list them (systemctl could not be run (FileNotFoundError))', text)
        self.assertNotIn('ALERT bitcoind', text)
        self.assertNotIn('ALERT balance', text)

    def test_host_facts_in_the_wrong_shape_fail_their_check_only(self):
        good = {'chain': 'main', 'blocks': 100, 'headers': 100, 'initial_block_download': False,
                'tip_time': int(time.time()), 'da_balance': {'confirmed': 10 ** 7, 'pending': 0},
                'disk': {'free': 1, 'total': 2}, 'failed_units': []}
        for key, bad in [('disk', None), ('disk', {'free': 3, 'total': 2}), ('disk', {'free': 0, 'total': 0}),
                         ('disk', {'free': -1, 'total': 2}), ('disk', [1, 2]),
                         ('failed_units', None), ('failed_units', 'glass-mainnet-app.service'),
                         ('failed_units', ['sshd.service']), ('failed_units', ['glass-mainnet-app.service x']),
                         ('failed_units', ['glass-mainnet-app.service'] * 101)]:
            self.fake.raw['/m/bitcoin'] = {**good, key: bad}
            result = self.run_monitor('--dry-run')
            check = 'disk' if key == 'disk' else 'units'
            self.assertIn(f'FAIL {check}: bitcoin metrics {self.base}/m/bitcoin give the', result.stdout, bad)
            self.assertIn('ok   bitcoind', result.stdout, bad)
            self.assertIn('ok   ' + ('units' if key == 'disk' else 'disk'), result.stdout, bad)

    def test_a_host_released_before_the_host_checks_leaves_them_unjudged(self):
        self.fake.failed_units = ['glass-mainnet-payouts.service']
        self.assertIn('ALERT units', self.sent())
        # An older release on the host gives neither key: no recovery, no
        # alert, and the run says why.
        self.fake.host = False
        self.fake.disk = {'free': 0, 'total': 1}
        self.assertIsNone(self.sent(MONITOR_REPEAT_SECONDS='0'))
        result = self.run_monitor('--dry-run')
        self.assertIn('skip disk: not judged this run: the mainnet host does not report its disk yet',
                      result.stdout)
        self.assertIn('skip units: not judged this run: the mainnet host does not report its failed units '
                      'yet', result.stdout)
        self.assertIn('ok   bitcoind', result.stdout)
        self.fake.host = True
        self.fake.failed_units = []
        text = self.sent()
        self.assertIn('RESOLVED units', text)
        self.assertIn('ALERT disk', text)

    def test_unreadable_metrics_judge_no_host_check(self):
        self.fake.failed_units = ['glass-mainnet-payouts.service']
        self.assertIn('ALERT units', self.sent())
        self.fake.failed_units = []
        self.fake.down.add('m')
        text = self.sent()
        self.assertIn('ALERT bitcoind', text)
        self.assertNotIn('units', text)
        self.fake.down.clear()
        self.assertIn('RESOLVED units', self.sent())

    def test_a_503_from_the_metrics_still_judges_the_host_checks(self):
        # bitcoind is down, and the service's 503 still gives the host's facts.
        self.fake.bitcoind_down = True
        self.fake.failed_units = ['glass-mainnet-payouts.service']
        self.fake.disk = {'free': 20 * 2 ** 30, 'total': 160 * 2 ** 30}
        text = self.sent()
        self.assertIn(f'ALERT bitcoind: bitcoin metrics {self.base}/m/bitcoin unreachable: HTTP 503', text)
        self.assertIn('ALERT units: systemd on the mainnet host holds 1 unit of the network as failed: '
                      'glass-mainnet-payouts.service.', text)
        self.assertIn("ALERT disk: the mainnet host's root filesystem has 20.0 GiB free", text)
        self.assertNotIn('ALERT balance', text)
        self.assertNotIn('scan lag', text)
        # Facts the host could not read alert as unknown from a 503 too.
        self.fake.disk, self.fake.disk_error = None, 'statvfs failed (PermissionError)'
        result = self.run_monitor('--dry-run')
        self.assertIn("FAIL disk: the mainnet host's root filesystem space is unknown", result.stdout)
        # A 503 that lists no failed unit and enough space resolves both.
        self.fake.disk, self.fake.disk_error = {'free': 120 * 2 ** 30, 'total': 160 * 2 ** 30}, None
        self.fake.failed_units = []
        text = self.sent()
        self.assertIn('RESOLVED units', text)
        self.assertIn('RESOLVED disk', text)
        self.assertNotIn('bitcoind', text)
        self.fake.bitcoind_down = False
        self.assertIn('RESOLVED bitcoind', self.sent())

    def test_an_older_hosts_503_leaves_the_host_checks_unjudged(self):
        self.fake.failed_units = ['glass-mainnet-payouts.service']
        self.assertIn('ALERT units', self.sent())
        # A host released before the host checks answers its 503 with
        # `error` alone: neither alert nor recovery.
        self.fake.host = False
        self.fake.failed_units = []
        self.fake.bitcoind_down = True
        text = self.sent()
        self.assertIn(f'ALERT bitcoind: bitcoin metrics {self.base}/m/bitcoin unreachable: HTTP 503', text)
        self.assertNotIn('units', text)
        self.assertNotIn('disk', text)
        result = self.run_monitor('--dry-run')
        self.assertIn('skip disk: not judged this run: the mainnet host does not report its disk yet',
                      result.stdout)
        self.assertIn('skip units: not judged this run: the mainnet host does not report its failed units '
                      'yet', result.stdout)

    def test_a_503_body_that_is_not_an_object_judges_no_host_check(self):
        self.fake.failed_units = ['glass-mainnet-payouts.service']
        self.assertIn('ALERT units', self.sent())
        url = f'{self.base}/m/bitcoin'
        for body in [b'Service Unavailable', b'[]', b'"error"', b'null', b'[' * 30_000 + b']' * 30_000,
                     b'{"error": "x", "failed_units": []}' + b' ' * (64 * 1024)]:
            self.fake.raw_503['/m/bitcoin'] = body
            result = self.run_monitor('--dry-run')
            self.assertIn(f'FAIL bitcoind: bitcoin metrics {url} unreachable: HTTP 503', result.stdout, body[:40])
            self.assertNotIn(' units', result.stdout, body[:40])
            self.assertNotIn(' disk', result.stdout, body[:40])
        # A 503 cut short of its length gives no facts either.
        self.fake.raw_503.clear()
        self.fake.bitcoind_down = True
        self.fake.failed_units = []
        self.fake.short = {'/m/bitcoin'}
        text = self.sent()
        self.assertIn(f'ALERT bitcoind: bitcoin metrics {url} unreachable: HTTP 503', text)
        self.assertNotIn('units', text)
        # Read whole, the same answer resolves the unit.
        self.fake.short = set()
        self.assertIn('RESOLVED units', self.sent())

    def test_the_disk_threshold_0_turns_the_check_off(self):
        self.fake.disk = {'free': 1, 'total': 100}
        self.assertIn('ALERT disk', self.sent())
        result = self.run_monitor(MONITOR_MIN_DISK_FREE_PERCENT='0')
        self.assertNotIn(' disk', result.stdout)
        self.assertEqual(len(self.fake.posts), 1, 'turning it off drops its record without a message')
        self.assertNotIn('"disk"', (self.state / 'state.json').read_text())
        self.assertIn('ok   units', result.stdout)
        result = self.run_monitor(code=2, MONITOR_MIN_DISK_FREE_PERCENT='101')
        self.assertIn('MONITOR_MIN_DISK_FREE_PERCENT must be at most 100', result.stderr)

    def test_metrics_in_the_wrong_shape_fail_bitcoind_only(self):
        good = {'chain': 'main', 'blocks': 100, 'headers': 100, 'initial_block_download': False,
                'tip_time': int(time.time()), 'da_balance': {'confirmed': 10, 'pending': 0}}
        for bad in [[], {'chain': 'main'}, {**good, 'blocks': True}, {**good, 'tip_time': -1},
                    {**good, 'initial_block_download': 0}, {**good, 'da_balance': None},
                    {**good, 'da_balance': {'confirmed': -1, 'pending': 0}},
                    {**good, 'da_balance': {'confirmed': MAX_SATS + 1, 'pending': 0}}]:
            self.fake.raw['/m/bitcoin'] = bad
            result = self.run_monitor('--dry-run')
            self.assertIn(f'FAIL bitcoind: bitcoin metrics {self.base}/m/bitcoin answered in the '
                          'wrong shape', result.stdout, bad)
            self.assertNotIn('balance', result.stdout, bad)
            self.assertNotIn('scan lag', result.stdout, bad)

    def test_deeply_nested_json_is_a_failed_answer(self):
        # The metrics and the explorer's /status both nest past the
        # decoder's limit: both fail, and the run still delivers.
        self.fake.raw['/m/bitcoin'] = DEEP
        self.fake.raw['/x/status'] = DEEP
        text = self.sent()
        self.assertIn('ALERT bitcoind: bitcoin metrics', text)
        self.assertIn('ALERT explorer: explorer', text)
        self.assertIn('the answer is not JSON', text)

    def history(self):
        """The unconfirmed check's [tip height, newest ordinal] entries."""
        return json.loads((self.state / 'state.json').read_text())['history']

    def at(self, tip):
        self.fake.tip = self.fake.scanned = tip

    def test_unconfirmed_block_alerts_after_the_bound_in_bitcoin_blocks(self):
        # Blocks 1-3 landed; block 4 is first seen at tip 103, sequenced.
        self.assertIsNone(self.sent())
        self.at(103)
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['sequenced'])
        self.assertIsNone(self.sent())
        self.assertEqual(self.history(), [[100, 3], [103, 4]])
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['posted', 'sequenced'])
        self.at(109)
        self.assertIsNone(self.sent(), '6 blocks is not more than 6')
        self.at(110)
        text = self.sent()
        self.assertIn('ALERT unconfirmed: ledger block 4 (posted) has not been L1-confirmed for 7 '
                      'Bitcoin blocks since the monitor first saw it sequenced at height 103 '
                      '(height 110, more than 6); 2 blocks await L1 confirmation', text)
        self.assertNotIn('at least', text)
        # Block 4 lands; block 5, first seen at 109, has waited 1 block.
        self.fake.set_blocks(['l1_confirmed'] * 4 + ['posted'])
        self.assertIn('RESOLVED unconfirmed', self.sent())
        self.fake.set_blocks(['l1_confirmed'] * 5)
        self.at(120)
        self.assertIsNone(self.sent())
        self.assertEqual(self.history(), [[100, 3], [103, 4], [109, 5]],
                         'the record is kept with nothing open')

    def test_block_reopened_after_confirming_keeps_its_first_sighting(self):
        self.fake.set_blocks(['l1_confirmed'] * 2)
        self.assertIsNone(self.sent())
        self.at(101)
        self.fake.set_blocks(['l1_confirmed'] * 2 + ['posted'])
        self.assertIsNone(self.sent())
        # Block 3 lands at 110, with a new block 4; nothing is open.
        self.at(110)
        self.fake.set_blocks(['l1_confirmed'] * 4)
        self.assertIsNone(self.sent())
        # A reorg at 111 returns block 3 to posted: it was sequenced by 101.
        self.at(111)
        self.fake.set_blocks(['l1_confirmed'] * 2 + ['posted', 'l1_confirmed'])
        text = self.sent()
        self.assertIn('ALERT unconfirmed: ledger block 3 (posted) has not been L1-confirmed for 10 '
                      'Bitcoin blocks since the monitor first saw it sequenced at height 101', text)

    def test_blocks_are_aged_in_the_node_height(self):
        # bitcoind's tip far ahead of the node's scan, or behind it, changes
        # no age:
        # block 4, first seen with the node at 103, is not overdue at once.
        self.assertIsNone(self.sent())
        self.at(103)
        self.fake.tip = 120
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['posted'])
        self.assertNotIn('unconfirmed', self.sent() or '')
        self.assertEqual(self.history()[-1], [103, 4])
        self.fake.scanned, self.fake.tip = 109, 99
        self.assertNotIn('unconfirmed', self.sent() or '')
        self.fake.scanned = 110
        self.assertIn('ALERT unconfirmed: ledger block 4 (posted) has not been L1-confirmed for 7 '
                      'Bitcoin blocks since the monitor first saw it sequenced at height 103',
                      self.sent())

    def test_height_regression_does_not_resolve_unconfirmed(self):
        self.fake.set_blocks(['posted'])
        self.assertIsNone(self.sent())
        self.at(107)
        self.assertIn('ALERT unconfirmed', self.sent())
        # A reorg takes the node's height back, and it stays back for
        # several runs: no run of it can resolve the alert, since block 1
        # would still be overdue at the height the alert was raised at.
        for height in (106, 106, 105, 106):
            self.at(height)
            result = self.run_monitor('--dry-run')
            self.assertIn(f"skip unconfirmed: not judged this run: the node's height {height} is "
                          'below the height 107 the check failed at', result.stdout)
            self.assertIsNone(self.sent(), f'no RESOLVED at {height}')
        self.at(107)
        self.assertIsNone(self.sent(), 'no second ALERT')
        # Fresh evidence resolves it: block 1 lands.
        self.fake.set_blocks(['l1_confirmed'])
        self.assertIn('RESOLVED unconfirmed', self.sent())

    def test_failed_pending_still_judges_the_unconfirmed_check(self):
        self.fake.set_blocks(['posted'])
        self.assertIsNone(self.sent())
        self.fake.down.add('/x/pending')
        self.at(107)
        runs = []
        text = self.sent(lambda: runs.append(self.run_monitor()))
        self.assertIn('ALERT unconfirmed: ledger block 1 (posted)', text)
        self.assertIn('ALERT explorer', text)
        self.assertNotRegex(runs[0].stdout, r'(ok  |FAIL|skip) validator')

    def test_block_open_when_the_monitor_starts_is_aged_at_least(self):
        self.fake.set_blocks(['l1_confirmed'] * 2 + ['posted'])
        self.assertIsNone(self.sent())
        self.at(107)
        text = self.sent()
        self.assertIn('ALERT unconfirmed: ledger block 3 (posted) has not been L1-confirmed for at '
                      'least 7 Bitcoin blocks: it was already sequenced at height 100, where the '
                      "monitor's record of it begins", text)

    def test_newer_confirmation_does_not_hide_an_older_posted_block(self):
        # Batches land on their own: block 5 lands while block 4 is posted.
        self.at(103)
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['posted', 'posted'])
        self.assertIsNone(self.sent())
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['posted', 'l1_confirmed'])
        self.at(109)
        self.assertIsNone(self.sent())
        self.at(111)
        text = self.sent()
        self.assertIn('ALERT unconfirmed: ledger block 4 (posted)', text)
        self.assertIn('1 blocks await L1 confirmation', text)

    def test_block_reopened_by_a_reorg_is_aged_from_its_sequencing(self):
        self.fake.set_blocks(['l1_confirmed'] * 2)
        self.assertIsNone(self.sent())
        self.at(103)
        self.fake.set_blocks(['l1_confirmed'] * 2 + ['posted'])
        self.assertIsNone(self.sent())
        self.assertEqual(self.history(), [[100, 2], [103, 3]])
        # A reorg at 105 returns block 2's batch to posted: block 2 has been
        # sequenced since before height 100, not since 105.
        self.at(105)
        self.fake.set_blocks(['l1_confirmed', 'posted', 'posted'])
        self.assertIsNone(self.sent(), 'at least 5 blocks is within the bound')
        self.at(107)
        self.assertIn('ALERT unconfirmed: ledger block 2 (posted) has not been L1-confirmed for at '
                      'least 7 Bitcoin blocks', self.sent())

    def test_ledger_restart_clears_the_record(self):
        self.fake.set_blocks(['l1_confirmed'] * 9 + ['posted'])
        self.assertIsNone(self.sent())
        self.at(107)
        self.assertIn('ALERT unconfirmed: ledger block 10', self.sent())
        # A new network: its newest ordinal is below the old one's.
        self.fake.first = 2
        self.fake.set_blocks(['posted'])
        self.at(110)
        text = self.sent()
        self.assertIn('RESOLVED unconfirmed', text)
        self.assertEqual(self.history(), [[110, 2]])
        self.at(116)
        self.assertIsNone(self.sent())
        self.at(117)
        self.assertIn('ALERT unconfirmed: ledger block 2 (posted) has not been L1-confirmed for at '
                      'least 7 Bitcoin blocks: it was already sequenced at height 110', self.sent())

    def test_invalid_publication_fails_the_explorer_and_keeps_the_alert(self):
        self.fake.set_blocks(['posted'])
        self.assertIsNone(self.sent())
        self.at(107)
        self.assertIn('ALERT unconfirmed', self.sent())
        self.fake.set_blocks(['l1_confirmed'])
        status = {'scanned_height': 107, 'sequencing': 'validator', 'shielded_blocks': 1}
        for publication in [None, [], {'newest': 1, 'open': 0},
                            # With no block listed (below), none is newest.
                            ({'newest': 1, 'open': 1,
                              'oldest_open': {'ordinal': 1, 'state': 'posted'}}, 0),
                            # Contradicts shielded_blocks 1: no block listed.
                            {'newest': 0, 'open': 0, 'oldest_open': None},
                            # Contradicts it too: listed blocks from 2 or below.
                            {'newest': 4, 'open': 0, 'oldest_open': None},
                            # Listed from 2, so block 1 is no listed block.
                            {'newest': 2, 'open': 2, 'oldest_open': {'ordinal': 1, 'state': 'posted'}},
                            {'newest': True, 'open': 0, 'oldest_open': None},
                            {'newest': 1, 'open': -1, 'oldest_open': None},
                            {'newest': 1, 'open': 2, 'oldest_open': {'ordinal': 1, 'state': 'posted'}},
                            {'newest': 3, 'open': 3, 'oldest_open': {'ordinal': 2, 'state': 'posted'}},
                            {'newest': 1, 'open': 1, 'oldest_open': None},
                            {'newest': 1, 'open': 0, 'oldest_open': {'ordinal': 1, 'state': 'posted'}},
                            {'newest': 1, 'open': 1, 'oldest_open': {'ordinal': 0, 'state': 'posted'}},
                            {'newest': 1, 'open': 1, 'oldest_open': {'ordinal': 2, 'state': 'posted'}},
                            {'newest': 1, 'open': 1,
                             'oldest_open': {'ordinal': 1, 'state': 'l1_confirmed'}},
                            {'newest': 1, 'open': 1, 'oldest_open': {'ordinal': '1', 'state': 'posted'}}]:
            listed = 1
            if isinstance(publication, tuple):
                publication, listed = publication
            self.fake.raw['/x/status'] = {**status, 'shielded_blocks': listed,
                                          'publication': publication}
            runs = []
            text = self.sent(lambda: runs.append(self.run_monitor()))
            out = runs[0].stdout
            self.assertIn(f'FAIL explorer: explorer {self.base}/x answered in an unexpected shape',
                          out, publication)
            self.assertIn('skip unconfirmed: not judged this run', out, publication)
            self.assertNotRegex(text or '', r'RESOLVED (unconfirmed|validator)', publication)
            self.assertEqual(self.history(), [[100, 1]], publication)
        del self.fake.raw['/x/status']
        text = self.sent()
        self.assertIn('RESOLVED explorer', text)
        self.assertIn('RESOLVED unconfirmed', text)

    def test_without_metrics_the_node_height_still_ages_blocks(self):
        self.fake.set_blocks(['posted'])
        self.assertIsNone(self.sent())
        self.at(107)
        self.assertIn('ALERT unconfirmed', self.sent())
        self.fake.down.add('m')
        self.fake.set_blocks(['l1_confirmed', 'posted'])
        result = self.run_monitor()
        self.assertIn('ok   unconfirmed', result.stdout)
        self.assertIn('RESOLVED unconfirmed', self.fake.posts[-1])
        self.assertEqual(self.history(), [[100, 1], [107, 2]], 'block 2 at the node height')
        # A node that reports no height leaves the check unjudged, even with
        # bitcoind's tip: no other height ever enters the record.
        self.fake.down.clear()
        self.fake.raw['/x/status'] = {'sequencing': 'validator', 'shielded_blocks': 3,
                                      'publication': {'newest': 3, 'open': 1,
                                                      'oldest_open': {'ordinal': 2,
                                                                      'state': 'posted'}}}
        result = self.run_monitor()
        self.assertIn('skip unconfirmed: not judged this run: the node reports no scanned height',
                      result.stdout)
        self.assertEqual(self.history(), [[100, 1], [107, 2]], 'no entry at the metrics tip')

    def test_history_is_bounded(self):
        self.run_monitor()
        state = json.loads((self.state / 'state.json').read_text())
        # A long record: block n first seen at height n, blocks 1-2500.
        state['history'] = [[n, n] for n in range(1, 2501)]
        (self.state / 'state.json').write_text(json.dumps(state))
        self.fake.set_blocks(['l1_confirmed'] * 2299 + ['posted'] * 202)
        self.at(2505)
        result = self.run_monitor()
        history = self.history()
        self.assertEqual(len(history), 2000, 'the newest 2000 at most')
        self.assertEqual(history[0], [502, 502])
        self.assertEqual(history[-1], [2505, 2501])
        self.assertIn('FAIL unconfirmed: ledger block 2300 (posted) has not been L1-confirmed for '
                      '205 Bitcoin blocks since the monitor first saw it sequenced at height 2300',
                      result.stdout)
        # Block 300's entry is dropped, so its age is a lower bound.
        state = json.loads((self.state / 'state.json').read_text())
        state['history'] = [[n, n] for n in range(1, 2501)]
        (self.state / 'state.json').write_text(json.dumps(state))
        self.fake.set_blocks(['l1_confirmed'] * 299 + ['posted'] * 2202)
        result = self.run_monitor()
        self.assertEqual(len(self.history()), 2000)
        self.assertEqual(self.history()[0], [502, 502])
        self.assertIn('FAIL unconfirmed: ledger block 300 (posted) has not been L1-confirmed for '
                      'at least 2003 Bitcoin blocks: it was already sequenced at height 502',
                      result.stdout)
        # A malformed record is dropped when the state is loaded.
        state = json.loads((self.state / 'state.json').read_text())
        state['history'] = [[1, 'x']]
        (self.state / 'state.json').write_text(json.dumps(state))
        self.run_monitor()
        self.assertEqual(self.history(), [[2505, 2501]])

    def test_ledger_listing_from_ordinal_2(self):
        # With a genesis deposit block 1 is the ledger's own: the first
        # signed block is 2.
        self.fake.first = 2
        self.fake.set_blocks([])
        self.assertIsNone(self.sent())
        self.assertEqual(self.history(), [[100, 0]])
        self.at(101)
        self.fake.set_blocks(['sequenced'])
        self.assertIsNone(self.sent())
        self.at(108)
        self.assertIn('ALERT unconfirmed: ledger block 2 (sequenced) has not been L1-confirmed for 7 '
                      'Bitcoin blocks since the monitor first saw it sequenced at height 101',
                      self.sent())

    def test_malformed_explorer_answers_fail_the_explorer_only(self):
        self.fake.down.add('/h1/health')
        self.fake.raw['/x/status'] = ['row']
        text = self.sent()
        self.assertIn(f'ALERT endpoint {self.base}/h1/health', text, 'delivery still happens')
        self.assertIn('ALERT explorer: explorer', text)
        self.assertIn('answered in an unexpected shape', text)
        self.fake.raw = {'/x/status': {'scanned_height': True, 'sequencing': 'validator',
                                       'publication': self.fake.publication()}}
        result = self.run_monitor('--dry-run')
        self.assertIn('FAIL scan lag: the node reports no scanned height yet', result.stdout)

    def test_answer_shorter_than_its_length_is_a_failure(self):
        # The metrics arrive two bytes short: a failure, never a misread.
        self.fake.short = {'/m/bitcoin', '/h2/health'}
        result = self.run_monitor('--dry-run')
        self.assertIn('FAIL bitcoind: bitcoin metrics', result.stdout)
        self.assertIn('the answer was cut off', result.stdout)
        self.assertNotIn('balance', result.stdout)
        self.assertIn(f'ALERT endpoint {self.base}/h2/health', result.stdout)
        self.assertNotIn(f'endpoint {self.base}/h1/health:', result.stdout)

    def test_validator_stall_is_not_raised_while_idle(self):
        env = {'MONITOR_STALL_SECONDS': '0'}
        self.assertIsNone(self.sent(**env))
        time.sleep(1.1)
        self.assertIsNone(self.sent(**env), 'nothing queued: an idle validator is not stalled')
        self.fake.queued = 3
        self.assertIsNone(self.sent(**env), 'the clock starts when the queue fills')
        time.sleep(1.1)
        self.assertIn('ALERT validator: 3 sigils are queued but the newest ledger block is still 3',
                      self.sent(**env))
        self.fake.set_blocks(['l1_confirmed'] * 3 + ['sequenced'])
        self.assertIn('RESOLVED validator', self.sent(**env))

    def test_invalid_pending_answer_keeps_the_validator_alert(self):
        env = {'MONITOR_STALL_SECONDS': '0'}
        self.fake.queued = 3
        self.assertIsNone(self.sent(**env))
        time.sleep(1.1)
        self.assertIn('ALERT validator', self.sent(**env))
        since = json.loads((self.state / 'state.json').read_text())['queued_since']
        for pending in [{'queued': []}, {'queued_count': None}, {'queued_count': True},
                        {'queued_count': -1}, {'queued_count': '3'}]:
            self.fake.raw['/x/pending'] = pending
            runs = []
            text = self.sent(lambda: runs.append(self.run_monitor(**env)))
            self.assertIn(f'FAIL explorer: explorer {self.base}/x answered in an unexpected shape',
                          runs[0].stdout, pending)
            self.assertNotRegex(runs[0].stdout, r'(ok  |FAIL|skip) validator', pending)
            self.assertNotRegex(text or '', r'(ALERT|RESOLVED|STILL FAILING) validator', pending)
            self.assertIn('ok   unconfirmed', runs[0].stdout, 'the block checks still run')
            state = json.loads((self.state / 'state.json').read_text())
            self.assertEqual(state['queued_since'], since, 'the stall clock is kept')
            self.assertIn('validator', state['checks'])
        # /status without a sequencing mode does not clear it either.
        self.fake.raw = {'/x/status': {'scanned_height': 100}}
        text = self.sent(**env)
        self.assertIn('RESOLVED explorer', text)
        self.assertIn('ALERT sequencing', text)
        self.assertNotRegex(text, r'(ALERT|RESOLVED|STILL FAILING) validator')
        self.fake.raw = {}
        text = self.sent(**env)
        self.assertIn('RESOLVED sequencing', text)
        self.assertNotRegex(text, r'(ALERT|RESOLVED|STILL FAILING) validator',
                            'still stalled: no new alert, no recovery')

    def test_scan_lag(self):
        self.fake.scanned = 94
        self.assertIsNone(self.sent())
        self.fake.scanned = 93
        self.assertIn('ALERT scan lag: the node has scanned to height 93, 7 blocks behind', self.sent())
        # bitcoind's tip read below the node's scanned height (a block came
        # between the two answers) says nothing of the lag: the alert stands.
        self.fake.tip = 92
        result = self.run_monitor('--dry-run')
        self.assertIn("skip scan lag: not judged this run: bitcoind's tip 92 is below the node's "
                      'scanned height 93', result.stdout)
        self.assertIsNone(self.sent(), 'no RESOLVED')
        self.fake.tip = 100
        self.assertIsNone(self.sent(), 'no second ALERT')
        self.fake.scanned = 94
        self.assertIn('RESOLVED scan lag', self.sent())

    def test_other_sequencing_is_reported(self):
        # An L1 node gives no publication summary: the block checks do not
        # apply.
        self.fake.sequencing = 'l1'
        text = self.sent()
        self.assertIn("ALERT sequencing: the explorer reports sequencing 'l1'", text)
        self.assertNotIn('explorer:', text)
        self.assertNotIn('unconfirmed', text)

    def test_long_webhook_outage_keeps_every_alert(self):
        # h2 fails throughout and h1 flaps, with a reminder due every run: 56
        # runs queue far more than the outbox holds.
        self.fake.hook_status = 500
        self.fake.down.add('/h2/health')
        for run in range(56):
            if run % 2:
                self.fake.down.add('/h1/health')
            else:
                self.fake.down.discard('/h1/health')
            self.run_monitor(code=1, MONITOR_REPEAT_SECONDS='0')
            outbox = json.loads((self.state / 'state.json').read_text())['outbox']
            self.assertLessEqual(len(outbox), 50)
            self.assertLessEqual(sum(m['kind'] == 'STILL FAILING' for m in outbox), 2,
                                 'one reminder a check')
        self.fake.hook_status = 200
        self.fake.down.clear()
        text = self.sent()
        self.assertIn(f'ALERT endpoint {self.base}/h2/health', text, 'the first alert survives')
        self.assertIn(f'RESOLVED endpoint {self.base}/h2/health', text)
        self.assertLessEqual(text.count(f'STILL FAILING endpoint {self.base}/h2/health'), 1)
        self.assertLess(text.index(f'ALERT endpoint {self.base}/h2/health'),
                        text.index(f'RESOLVED endpoint {self.base}/h2/health'))
        self.assertIn(f'ALERT endpoint {self.base}/h1/health', text, 'newest episodes kept')

    def test_slow_answers_cannot_outlast_the_run(self):
        # Every source drips a byte every 0.1 s, each byte well within the
        # socket timeout. Each request is cut at its own 1 s; the checks'
        # share of the 9 s run (9 - 1 - 5 = 3 s) then runs out, the rest are
        # not judged, and the state is saved and the alerts sent.
        self.fake.drip = {'/h1/health', '/h2/health', '/m/bitcoin', '/x/status'}
        self.fake.down.add('/h1/health')  # down answers before it drips
        started = time.monotonic()
        result = self.sent(lambda: self.results.append(self.run_monitor(
            MONITOR_TIMEOUT_SECONDS='1', MONITOR_RUN_SECONDS='9')))
        elapsed = time.monotonic() - started
        self.assertLess(elapsed, 8, 'the run ends within its budget')
        out = self.results[-1].stdout
        self.assertIn(f'FAIL endpoint {self.base}/h2/health: {self.base}/h2/health did not answer '
                      '2xx within 1 s: no complete answer within 1 s', out)
        self.assertIn("not judged this run: the run's time budget ran out", out)
        self.assertIn('skip explorer', out)
        self.assertIn(f'ALERT endpoint {self.base}/h1/health', result)
        self.assertIn(f'ALERT endpoint {self.base}/h2/health', result)
        self.assertNotIn('explorer', result)
        self.assertTrue((self.state / 'state.json').exists())

    def test_failed_webhook_exits_nonzero_and_retries_next_run(self):
        self.fake.down.add('/h1/health')
        self.fake.hook_status = 500
        result = self.run_monitor(code=1)
        self.assertIn('not delivered', result.stderr)
        self.assertIn('HTTP 500', result.stderr)
        result = self.run_monitor(code=1, MONITOR_WEBHOOK_URL=f'http://127.0.0.1:{closed_port()}/hook/{SECRET}')
        self.assertIn('could not be reached', result.stderr)
        self.assertEqual(self.fake.posts, [])
        self.fake.hook_status = 200
        text = self.sent()
        self.assertEqual(text.count('ALERT endpoint'), 1, 'sent once, though first raised two runs ago')
        self.assertIsNone(self.sent())

    def test_run_stopped_during_the_post_still_delivers_next_run(self):
        self.fake.down.add('/h1/health')
        self.fake.hook_hang = threading.Event()
        self.addCleanup(self.fake.hook_hang.set)
        process = subprocess.Popen([sys.executable, str(SCRIPT)], env=self.env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            self.assertTrue(self.fake.hook_reached.wait(30), 'the run reached the webhook')
        finally:
            process.kill()
            process.wait(30)
        self.fake.hook_hang.set()
        self.fake.hook_hang = None
        # The endpoint recovered meanwhile: the queued ALERT still goes out.
        self.fake.down.clear()
        text = self.sent()
        self.assertIn(f'ALERT endpoint {self.base}/h1/health', text)
        self.assertIn(f'RESOLVED endpoint {self.base}/h1/health', text)
        self.assertIsNone(self.sent())

    def test_health_route_redirect_is_a_failure(self):
        health = f'{self.base}/h1/health {self.base}/r1/health'
        text = self.sent(MONITOR_HEALTH_URLS=health)
        self.assertIn(f'ALERT endpoint {self.base}/r1/health', text)
        self.assertIn('HTTP 302 (redirects are not followed)', text)
        self.assertNotIn('/h1/', text)

    def test_webhook_redirect_is_not_delivery(self):
        self.fake.down.add('/h1/health')
        result = self.run_monitor(code=1, MONITOR_WEBHOOK_URL=f'{self.base}/redirect/{SECRET}')
        self.assertIn('HTTP 302 (redirects are not followed)', result.stderr)
        self.assertNotIn('landing', result.stdout + result.stderr)
        state = json.loads((self.state / 'state.json').read_text())
        self.assertEqual(len(state['outbox']), 1)
        self.assertIn('ALERT endpoint', self.sent())

    def test_truncated_answer_fails_one_check_and_the_run_goes_on(self):
        self.fake.truncated = {'/x/status'}
        self.fake.down.add('/h1/health')
        result = self.run_monitor()
        self.assertIn('FAIL explorer: explorer', result.stdout)
        self.assertIn('unreachable: IncompleteRead', result.stdout)
        self.assertIn('ok   bitcoind', result.stdout)
        self.assertIn('ok   balance', result.stdout)
        self.assertEqual(len(self.fake.posts), 1)
        self.assertIn('ALERT endpoint', self.fake.posts[0])
        self.assertIn('ALERT explorer', self.fake.posts[0])

    def test_dry_run_sends_and_saves_nothing(self):
        self.fake.down.add('/h1/health')
        result = self.run_monitor('--dry-run', MONITOR_WEBHOOK_URL='')
        self.assertIn('would send:', result.stdout)
        self.assertIn('ALERT endpoint', result.stdout)
        self.assertEqual(self.fake.posts, [])
        self.assertFalse(self.state.exists())
        # A real run afterwards still sees the failure as new.
        self.assertIn('ALERT endpoint', self.sent())
        saved = (self.state / 'state.json').read_bytes()
        self.run_monitor('--dry-run')
        self.assertEqual((self.state / 'state.json').read_bytes(), saved)

    def test_test_alert_posts_one_message(self):
        result = self.run_monitor('--test-alert')
        self.assertIn('delivered', result.stdout)
        self.assertEqual(len(self.fake.posts), 1)
        self.assertIn('[test net] test alert', self.fake.posts[0])
        self.assertFalse(self.state.exists())

    def test_configuration_errors(self):
        result = self.run_monitor(code=2, MONITOR_WEBHOOK_URL='')
        self.assertIn('no alert sink', result.stderr)
        result = self.run_monitor(code=2, MONITOR_STALL_SECONDS='soon')
        self.assertIn('MONITOR_STALL_SECONDS', result.stderr)
        result = self.run_monitor(code=2, MONITOR_RUN_SECONDS='10')
        self.assertIn('MONITOR_RUN_SECONDS must be more than MONITOR_TIMEOUT_SECONDS + 5', result.stderr)
        # The budget fits inside the unit's TimeoutStartSec, which systemd enforces.
        unit = (MONITOR / 'glass-mainnet-monitor.service').read_text()
        self.assertIn('TimeoutStartSec=4min\n', unit)
        self.run_monitor('--dry-run', MONITOR_RUN_SECONDS='235')
        result = self.run_monitor(code=2, MONITOR_RUN_SECONDS='236')
        self.assertIn('MONITOR_RUN_SECONDS must be at most 235', result.stderr)
        # Every checked URL is one the HTTP client requests.
        for setting, bad in [('MONITOR_HEALTH_URLS', 'data:text/plain,ok'),
                             ('MONITOR_HEALTH_URLS', 'https://wallet.example:port/health'),
                             ('MONITOR_EXPLORER_URL', 'file:///srv/status'),
                             ('MONITOR_METRICS_URL', 'wallet.example/monitor/bitcoin'),
                             # A base's appended path would land in its query or fragment.
                             ('MONITOR_EXPLORER_URL', 'https://wallet.example/explorer-api?key=1'),
                             ('MONITOR_EXPLORER_URL', 'https://wallet.example/explorer-api#x')]:
            result = self.run_monitor(code=2, **{setting: bad})
            self.assertIn(f'{setting}: {bad!r} is not an http or https URL', result.stderr)
        # A health URL is requested as it is: a query there is the operator's.
        self.run_monitor('--dry-run', MONITOR_HEALTH_URLS=f'{self.base}/h1/health?full=1')
        # A malformed URL is refused without being echoed (run_monitor checks
        # SECRET is absent from the output).
        for bad in [f'hooks.example/{SECRET}', f'ftp://hooks.example/{SECRET}', f'http:///{SECRET}',
                    f'http://[{SECRET}/x', f'https://hooks.example:port/{SECRET}',
                    f'https://hooks.example:99999/{SECRET}']:
            for args in [(), ('--test-alert',)]:
                result = self.run_monitor(*args, code=2, MONITOR_WEBHOOK_URL=bad)
                self.assertIn('MONITOR_WEBHOOK_URL must be an http or https URL', result.stderr)
        self.assertEqual(self.fake.posts, [])

    # --- Telegram ---------------------------------------------------------

    def telegram(self, **env):
        return {'MONITOR_WEBHOOK_URL': '', 'MONITOR_TELEGRAM_BOT_TOKEN': TOKEN,
                'MONITOR_TELEGRAM_CHAT_ID': GROUP, 'MONITOR_TELEGRAM_API': f'{self.base}/tg', **env}

    def test_telegram_gets_the_alerts_in_the_group(self):
        self.fake.down.add('/h2/health')
        self.run_monitor(**self.telegram())
        self.assertEqual(len(self.fake.tg_sent), 1)
        chat, text = self.fake.tg_sent[0]
        self.assertEqual(chat, GROUP)
        self.assertIn(f'[test net] ALERT endpoint {self.base}/h2/health', text)
        self.assertEqual(self.fake.posts, [], 'no webhook POST')
        self.fake.down.clear()
        self.run_monitor(**self.telegram())
        self.assertIn('RESOLVED endpoint', self.fake.tg_sent[1][1])

    def test_a_long_batch_is_split_to_fit_and_none_is_sent_twice(self):
        # Long health URLs make each ALERT long; 12 of them pass 4096.
        path = 'h1/' + 'x' * 400
        self.fake.down.add('h1')
        urls = ' '.join(f'{self.base}/{path}/{n}' for n in range(12))
        self.fake.tg_fail_after = 1
        result = self.run_monitor(code=1, MONITOR_HEALTH_URLS=urls, **self.telegram())
        self.assertIn('Too Many Requests', result.stderr)
        self.assertEqual(len(self.fake.tg_sent), 1)
        first = self.fake.tg_sent[0][1]
        self.assertLessEqual(len(first.encode('utf-16-le')) // 2, 4096)
        self.fake.tg_fail_after = None
        self.run_monitor(MONITOR_HEALTH_URLS=urls, **self.telegram())
        texts = [text for _, text in self.fake.tg_sent]
        self.assertGreater(len(texts), 2)
        lines = [line for text in texts for line in text.split('\n')]
        alerts = [line for line in lines if 'ALERT endpoint' in line]
        self.assertEqual(len(alerts), 12, 'each alert once, none twice')
        for text in texts:
            self.assertLessEqual(len(text.encode('utf-16-le')) // 2, 4096)
        state = json.loads((self.state / 'state.json').read_text())
        self.assertEqual(state['outbox'], [])

    def test_a_refusal_with_ok_false_is_not_delivery(self):
        self.fake.down.add('/h2/health')
        self.fake.tg_ok = False
        result = self.run_monitor(code=1, **self.telegram())
        self.assertIn('did not accept', result.stderr)
        self.fake.tg_ok = True
        self.run_monitor(**self.telegram())
        self.assertIn('ALERT endpoint', self.fake.tg_sent[0][1])

    def test_a_group_that_became_a_supergroup_keeps_getting_alerts(self):
        self.fake.down.add('/h2/health')
        self.fake.tg_moved = {GROUP: -1009876543210}
        result = self.run_monitor(**self.telegram())
        self.assertIn('-1009876543210', result.stderr)
        self.assertEqual(self.fake.tg_sent[0][0], '-1009876543210')
        self.fake.down.clear()
        self.run_monitor(**self.telegram())
        self.assertEqual([chat for chat, _ in self.fake.tg_sent], ['-1009876543210'] * 2)

    def test_test_alert_reaches_telegram(self):
        result = self.run_monitor('--test-alert', **self.telegram())
        self.assertIn('test alert delivered', result.stdout)
        self.assertIn('test alert', self.fake.tg_sent[0][1])
        self.assertFalse((self.state / 'state.json').exists())
        wrong = self.run_monitor('--test-alert', code=1,
                                 **self.telegram(MONITOR_TELEGRAM_BOT_TOKEN='99:wrong'))
        self.assertIn('HTTP 401: Unauthorized', wrong.stderr)

    def test_find_telegram_chat_names_the_one_group(self):
        def update(kind, chat, **extra):
            return {'update_id': len(self.fake.tg_updates), kind: {'chat': chat, **extra}}
        group = {'id': -4011, 'type': 'group', 'title': 'alerts'}
        self.fake.tg_updates = [
            update('message', {'id': 42, 'type': 'private'}, text='/start'),
            update('my_chat_member', group, new_chat_member={'status': 'member'}),
            update('my_chat_member', {'id': -4022, 'type': 'group', 'title': 'old'},
                   new_chat_member={'status': 'member'}),
            update('my_chat_member', {'id': -4022, 'type': 'group', 'title': 'old'},
                   new_chat_member={'status': 'left'}),
            update('message', group, migrate_to_chat_id=-1004011),
        ]
        env = self.telegram(MONITOR_TELEGRAM_CHAT_ID='')
        found = self.run_monitor('--find-telegram-chat', **env)
        self.assertEqual(found.stdout.strip(), '-1004011', 'the supergroup the group became')
        self.fake.tg_updates.append(update('message', {'id': -4033, 'type': 'supergroup',
                                                       'title': 'other'}, text='hi'))
        several = self.run_monitor('--find-telegram-chat', code=1, **env)
        self.assertIn('several groups', several.stderr)
        self.assertIn('-4033  other', several.stderr)
        self.fake.tg_updates = []
        none = self.run_monitor('--find-telegram-chat', code=1, **env)
        self.assertIn('no group', none.stderr)

    def test_a_refusal_quoting_the_token_never_shows_any_of_it(self):
        # Cut at 300 characters, the quote would end inside the token.
        for quote in (TOKEN, TOKEN.split(':')[1]):
            self.fake.tg_refusal = (400, 'x' * (296 - len(quote) // 2) + quote)
            result = self.run_monitor('--test-alert', code=1, **self.telegram())
            self.assertIn('HTTP 400', result.stderr)
            self.assertNotIn('tg-s3', result.stderr)

    def test_a_slow_refusal_is_read_within_the_request_timeout(self):
        self.fake.tg_drip_refusal = True
        start = time.monotonic()
        result = self.run_monitor('--test-alert', code=1, MONITOR_TIMEOUT_SECONDS='2', **self.telegram())
        self.assertLess(time.monotonic() - start, 4.5)
        self.assertIn('HTTP 401', result.stderr)

    def test_find_telegram_chat_refuses_a_full_page_and_counts_leaving_a_supergroup(self):
        env = self.telegram(MONITOR_TELEGRAM_CHAT_ID='')
        group = {'id': -4011, 'type': 'group', 'title': 'alerts'}
        self.fake.tg_updates = [{'update_id': n, 'message': {'chat': group, 'text': '/x'}}
                                for n in range(100)]
        full = self.run_monitor('--find-telegram-chat', code=1, **env)
        self.assertIn('more recent updates than one answer holds', full.stderr)
        self.assertEqual(full.stdout, '')
        supergroup = {'id': -1004011, 'type': 'supergroup', 'title': 'alerts'}
        self.fake.tg_updates = [
            {'update_id': 1, 'my_chat_member': {'chat': group, 'new_chat_member': {'status': 'member'}}},
            {'update_id': 2, 'message': {'chat': group, 'migrate_to_chat_id': -1004011}},
            {'update_id': 3, 'my_chat_member': {'chat': supergroup, 'new_chat_member': {'status': 'left'}}},
        ]
        gone = self.run_monitor('--find-telegram-chat', code=1, **env)
        self.assertIn('no group', gone.stderr)

    def test_a_new_destination_hears_of_every_check_still_failing(self):
        self.fake.down.add('/h2/health')
        self.assertIn('ALERT endpoint', self.sent())
        self.run_monitor(**self.telegram())
        self.assertEqual(len(self.fake.tg_sent), 1)
        text = self.fake.tg_sent[0][1]
        self.assertIn(f'ALERT endpoint {self.base}/h2/health', text)
        self.assertIn('alerts now come here', text)
        self.run_monitor(**self.telegram())
        self.assertEqual(len(self.fake.tg_sent), 1, 'told once, not every run')
        self.fake.down.clear()
        self.run_monitor(**self.telegram())
        self.assertIn('RESOLVED endpoint', self.fake.tg_sent[1][1])
        self.assertEqual(len(self.fake.posts), 1, 'the old webhook hears nothing more')

    def test_the_handoff_alert_comes_before_a_recovery_or_a_reminder(self):
        # Recovered on the first run after the switch: ALERT, then RESOLVED.
        self.fake.down.add('/h2/health')
        self.assertIn('ALERT endpoint', self.sent())
        self.fake.down.clear()
        self.run_monitor(**self.telegram())
        lines = self.fake.tg_sent[0][1].split('\n')
        self.assertEqual(len(lines), 2, lines)
        self.assertIn('ALERT endpoint', lines[0])
        self.assertIn('alerts now come here', lines[0])
        self.assertIn('RESOLVED endpoint', lines[1])

    def test_a_queued_reminder_follows_the_handoff_alert(self):
        self.fake.down.add('/h2/health')
        self.assertIn('ALERT endpoint', self.sent(MONITOR_REPEAT_SECONDS='1'))
        time.sleep(1.2)
        self.fake.hook_status = 500
        self.run_monitor(code=1, MONITOR_REPEAT_SECONDS='1')
        self.run_monitor(MONITOR_REPEAT_SECONDS='1', **self.telegram())
        lines = self.fake.tg_sent[0][1].split('\n')
        self.assertEqual(len(lines), 2, lines)
        self.assertIn('ALERT endpoint', lines[0])
        self.assertIn('STILL FAILING endpoint', lines[1])

    def test_find_telegram_chat_reads_a_move_from_either_group(self):
        group = {'id': -4011, 'type': 'group', 'title': 'alerts'}
        supergroup = {'id': -1004011, 'type': 'supergroup', 'title': 'alerts'}
        self.fake.tg_updates = [
            {'update_id': 1, 'my_chat_member': {'chat': group, 'new_chat_member': {'status': 'member'}}},
            {'update_id': 2, 'message': {'chat': supergroup, 'migrate_from_chat_id': -4011}},
        ]
        found = self.run_monitor('--find-telegram-chat', **self.telegram(MONITOR_TELEGRAM_CHAT_ID=''))
        self.assertEqual(found.stdout.strip(), '-1004011')


    def test_a_queued_recovery_says_its_alert_went_elsewhere(self):
        # The old destination took the ALERT and refused the RESOLVED.
        self.fake.down.add('/h2/health')
        self.assertIn('ALERT endpoint', self.sent())
        self.fake.down.clear()
        self.fake.hook_status = 500
        self.run_monitor(code=1)
        self.run_monitor(**self.telegram())
        lines = self.fake.tg_sent[0][1].split('\n')
        self.assertEqual(len(lines), 1, lines)
        self.assertIn('RESOLVED endpoint', lines[0])
        self.assertIn('first reported before alerts came here', lines[0])

    def test_a_recovery_handed_over_twice_says_so_once(self):
        self.fake.down.add('/h2/health')
        self.assertIn('ALERT endpoint', self.sent())
        self.fake.down.clear()
        self.fake.hook_status = 500
        self.run_monitor(code=1)
        self.fake.tg_ok = False
        self.run_monitor(code=1, **self.telegram())
        self.fake.hook_status = 200
        text = self.sent()
        self.assertIn('RESOLVED endpoint', text)
        self.assertEqual(text.count('first reported before alerts came here'), 1, text)

    def test_alerts_go_to_the_topic_and_to_general_while_it_is_closed(self):
        self.fake.down.add('/h2/health')
        self.run_monitor(**self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42'))
        self.assertEqual(self.fake.tg_threads, [42])
        self.assertIn('ALERT endpoint', self.fake.tg_sent[0][1])
        self.fake.tg_closed = {42}
        self.fake.down.clear()
        result = self.run_monitor(**self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42'))
        self.assertIn('sending to the General topic', result.stderr)
        self.assertEqual(self.fake.tg_threads, [42, None])
        text = self.fake.tg_sent[1][1]
        self.assertIn('RESOLVED endpoint', text)
        self.assertIn('alert topic 42 is unavailable: Bad Request: TOPIC_CLOSED', text)
        # The next send tries the topic again.
        self.fake.tg_closed = set()
        self.fake.down.add('/h2/health')
        self.run_monitor(**self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42'))
        self.assertEqual(self.fake.tg_threads[-1], 42)

    def test_find_telegram_chat_names_the_topic_of_the_newest_message(self):
        forum = {'id': -1004498157449, 'type': 'supergroup', 'title': 'team', 'is_forum': True}
        self.fake.tg_updates = [
            {'update_id': 1, 'my_chat_member': {'chat': forum, 'new_chat_member': {'status': 'member'}}},
            {'update_id': 2, 'message': {'chat': forum, 'text': '/start@x_bot',
                                         'message_thread_id': 7, 'is_topic_message': True}},
        ]
        env = self.telegram(MONITOR_TELEGRAM_CHAT_ID='')
        found = self.run_monitor('--find-telegram-chat', **env)
        self.assertEqual(found.stdout.strip(), '-1004498157449')
        self.assertIn('MONITOR_TELEGRAM_TOPIC_ID=7', found.stderr)
        self.assertIn('MAINNET_MONITOR_TELEGRAM_TOPIC_ID', found.stderr)
        # A newer message in General: no topic to suggest.
        self.fake.tg_updates.append({'update_id': 3, 'message': {'chat': forum, 'text': 'hi'}})
        general = self.run_monitor('--find-telegram-chat', **env)
        self.assertEqual(general.stdout.strip(), '-1004498157449')
        self.assertNotIn('TOPIC_ID', general.stderr)

    def test_a_topic_needs_the_bot_and_a_number(self):
        for env in (self.telegram(MONITOR_TELEGRAM_TOPIC_ID='Monitor'),
                    self.telegram(MONITOR_TELEGRAM_TOPIC_ID='0'),
                    {'MONITOR_TELEGRAM_TOPIC_ID': '42'}):
            result = self.run_monitor('--test-alert', code=2, **env)
            self.assertIn('is not a topic id', result.stderr)

    def test_the_test_alert_must_reach_the_topic_itself(self):
        self.fake.tg_closed = {42}
        result = self.run_monitor('--test-alert', code=1, **self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42'))
        self.assertIn('test alert not delivered', result.stderr)
        self.assertIn('TOPIC_CLOSED', result.stderr)
        self.assertEqual(self.fake.tg_sent, [], 'General is no substitute for a deploy check')

    def test_an_outage_first_reported_in_general_says_so_in_the_topic(self):
        env = self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42')
        self.fake.tg_closed = {42}
        self.fake.down.add('/h2/health')
        self.run_monitor(**env)
        self.assertEqual(self.fake.tg_threads, [None])
        self.assertIn('ALERT endpoint', self.fake.tg_sent[0][1])
        # The topic reopens; the outage ends.
        self.fake.tg_closed = set()
        self.fake.down.clear()
        self.run_monitor(**env)
        self.assertEqual(self.fake.tg_threads[-1], 42)
        self.assertIn('RESOLVED endpoint', self.fake.tg_sent[-1][1])
        self.assertIn('first reported in General', self.fake.tg_sent[-1][1])
        # The next outage opens in the topic: no note.
        self.fake.down.add('/h2/health')
        self.run_monitor(**env)
        self.fake.down.clear()
        self.run_monitor(**env)
        self.assertEqual(self.fake.tg_threads[-2:], [42, 42])
        self.assertNotIn('first reported in General', self.fake.tg_sent[-1][1])

    def test_find_telegram_chat_shows_topics_and_honors_the_chosen_group(self):
        def message(ident, title, thread):
            return {'chat': {'id': ident, 'type': 'supergroup', 'title': title, 'is_forum': True},
                    'text': '/start@x_bot', 'message_thread_id': thread, 'is_topic_message': True}
        self.fake.tg_updates = [{'update_id': 1, 'message': message(-1001, 'team', 2006)},
                                {'update_id': 2, 'message': message(-1002, 'other', 9)}]
        several = self.run_monitor('--find-telegram-chat', code=1, **self.telegram(MONITOR_TELEGRAM_CHAT_ID=''))
        self.assertIn('-1001  team  (newest message in topic 2006)', several.stderr)
        self.assertIn('-1002  other  (newest message in topic 9)', several.stderr)
        chosen = self.run_monitor('--find-telegram-chat', **self.telegram(MONITOR_TELEGRAM_CHAT_ID='-1001'))
        self.assertEqual(chosen.stdout.strip(), '-1001')
        self.assertIn('MONITOR_TELEGRAM_TOPIC_ID=2006', chosen.stderr)

    def test_a_new_outage_queued_after_one_reported_in_general_has_no_note(self):
        env = self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42')
        self.fake.tg_closed = {42}
        self.fake.down.add('/h2/health')
        self.run_monitor(**env)
        self.assertEqual(self.fake.tg_threads, [None])
        # The topic reopens, but Telegram takes nothing for three runs: the
        # first outage ends, a second opens and ends.
        self.fake.tg_closed = set()
        self.fake.tg_ok = False
        for down in (False, True, False):
            if down:
                self.fake.down.add('/h2/health')
            else:
                self.fake.down.clear()
            self.run_monitor(code=1, **env)
        self.fake.tg_ok = True
        self.run_monitor(**env)
        lines = self.fake.tg_sent[-1][1].split('\n')
        self.assertEqual(len(lines), 3, lines)
        self.assertIn('RESOLVED endpoint', lines[0])
        self.assertIn('first reported in General', lines[0])
        self.assertIn('ALERT endpoint', lines[1])
        self.assertIn('RESOLVED endpoint', lines[2])
        self.assertNotIn('first reported in General', lines[2])

    def test_a_recovery_after_an_alert_sent_to_general_this_run_says_so(self):
        # One long URL: its ALERT and its RESOLVED cannot share a message.
        url = f'{self.base}/h1/{"x" * 2500}'
        env = self.telegram(MONITOR_TELEGRAM_TOPIC_ID='42', MONITOR_HEALTH_URLS=url)
        self.fake.down.add('h1')
        self.fake.tg_ok = False
        self.run_monitor(code=1, **env)
        self.fake.tg_ok = True
        self.fake.down.clear()
        self.fake.tg_close_once = {42}
        self.run_monitor(**env)
        self.assertEqual(self.fake.tg_threads, [None, 42])
        self.assertIn('ALERT endpoint', self.fake.tg_sent[0][1])
        self.assertIn('RESOLVED endpoint', self.fake.tg_sent[1][1])
        self.assertIn('first reported in General', self.fake.tg_sent[1][1])

    def test_find_telegram_chat_never_stands_in_for_the_chosen_group(self):
        def message(ident, thread):
            return {'chat': {'id': ident, 'type': 'supergroup', 'title': 't', 'is_forum': True},
                    'text': '/start@x_bot', 'message_thread_id': thread, 'is_topic_message': True}
        self.fake.tg_updates = [{'update_id': 1, 'message': message(-1002, 9)}]
        absent = self.run_monitor('--find-telegram-chat', code=1, **self.telegram(MONITOR_TELEGRAM_CHAT_ID='-1001'))
        self.assertIn('nothing from the chosen group -1001', absent.stderr)
        self.assertEqual(absent.stdout, '')
        # A full page: the chosen group is there, but its newest topic may not be.
        self.fake.tg_updates = [{'update_id': n, 'message': message(-1001, 7)} for n in range(100)]
        full = self.run_monitor('--find-telegram-chat', **self.telegram(MONITOR_TELEGRAM_CHAT_ID='-1001'))
        self.assertEqual(full.stdout.strip(), '-1001')
        self.assertIn('no topic can be named', full.stderr)
        self.assertNotIn('TOPIC_ID=7', full.stderr)

    def test_find_telegram_chat_follows_the_chosen_group_by_old_id_or_username(self):
        moved = {'update_id': 1, 'message': {
            'chat': {'id': -1001, 'type': 'supergroup', 'title': 't', 'username': 'Alerts_Group',
                     'is_forum': True},
            'migrate_from_chat_id': -42}}
        start = {'update_id': 2, 'message': {
            'chat': {'id': -1001, 'type': 'supergroup', 'title': 't', 'is_forum': True},
            'text': '/start@x_bot', 'message_thread_id': 2006, 'is_topic_message': True}}
        self.fake.tg_updates = [moved, start]
        self.fake.tg_usernames = {'@alerts_group': -1001}
        for chosen in ('-42', '@alerts_group'):
            result = self.run_monitor('--find-telegram-chat', **self.telegram(MONITOR_TELEGRAM_CHAT_ID=chosen))
            self.assertEqual(result.stdout.strip(), '-1001', chosen)
            self.assertIn('MONITOR_TELEGRAM_TOPIC_ID=2006', result.stderr)

    def test_find_telegram_chat_names_no_topic_from_a_full_page(self):
        def message(n, ident):
            return {'update_id': n, 'message': {
                'chat': {'id': ident, 'type': 'supergroup', 'title': 't', 'is_forum': True},
                'text': 'hi', 'message_thread_id': 7, 'is_topic_message': True}}
        self.fake.tg_updates = [message(n, -1001 - n % 2) for n in range(100)]
        result = self.run_monitor('--find-telegram-chat', code=1, **self.telegram(MONITOR_TELEGRAM_CHAT_ID=''))
        self.assertIn('-1001  t', result.stderr)
        self.assertIn('-1002  t', result.stderr)
        self.assertNotIn('topic 7', result.stderr)

    def test_find_telegram_chat_asks_telegram_who_holds_a_username(self):
        # The updates show the name on the group, but it has since dropped it.
        self.fake.tg_updates = [{'update_id': 1, 'message': {
            'chat': {'id': -1001, 'type': 'supergroup', 'title': 't', 'username': 'old_name',
                     'is_forum': True},
            'text': '/start@x_bot', 'message_thread_id': 2006, 'is_topic_message': True}}]
        result = self.run_monitor('--find-telegram-chat', code=1,
                                  **self.telegram(MONITOR_TELEGRAM_CHAT_ID='@old_name'))
        self.assertIn('could not find the chosen group @old_name', result.stderr)
        self.assertEqual(result.stdout, '')
        self.assertNotIn('TOPIC_ID', result.stderr)

    def digest_due(self, seconds=3600):
        """Move the digest's window back, and the readings of the faucet's
        sign-in counters with it, as if `seconds` had passed."""
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        state['digest']['since'] -= seconds
        for sample in state['sign_ins']:
            sample[0] -= seconds
        path.write_text(json.dumps(state))

    def test_digest_counts_wallets_sign_ins_blocks_and_spend(self):
        self.assertIsNone(self.sent(), 'the first run only starts counting')
        self.fake.confirmed = 1_990_000
        self.assertIsNone(self.sent())
        self.fake.confirmed = 2_490_000  # funded
        self.assertIsNone(self.sent())
        self.fake.pending, self.fake.confirmed = 485_000, 2_000_000  # 5,000 in fees
        self.fake.welcomed, self.fake.enrolled = 28, 8
        self.fake.set_blocks(['l1_confirmed'] * 5)
        self.digest_due()
        text = self.sent()
        self.assertIn('[test net] DIGEST past 60 min: 4 new wallets (14 in all); '
                      '3 enrolled by GitHub/X sign-in (8 this campaign); 2 ledger blocks (5 in all); '
                      'publisher spent 15,000 sats and received 500,000 (15,000 spent since ', text)
        self.assertIn('; balance 2,485,000 sats, about 6.9 days at the rate of the last 1 h', text)
        self.assertIsNone(self.sent(), 'the next window has just begun')
        # A new campaign window starts its sign-ins again; spend starts at 0.
        self.fake.enrolled, self.fake.campaign = 2, 107
        self.digest_due()
        text = self.sent()
        self.assertIn('0 new wallets (14 in all); enrolled by GitHub/X sign-in: 2 this campaign; '
                      '0 ledger blocks (5 in all); publisher spent 0 sats (15,000 spent since ', text)
        self.assertIn('about 13.8 days at the rate of the last 2 h', text)

    def test_digest_says_what_the_faucet_does_not_give(self):
        self.run_monitor()
        self.fake.raw['/f/status'] = {'amount': 230, 'welcome_amount': 2}
        self.digest_due()
        text = self.sent()
        self.assertIn('DIGEST past 60 min: the faucet does not report its welcomes; '
                      '0 ledger blocks (3 in all); publisher spent 0 sats', text)
        self.assertNotIn('days at the rate', text, 'no days left without spend')
        self.fake.down.add('f')
        self.digest_due()
        self.assertIn('DIGEST past 60 min: faucet counts unknown (HTTP 500); 0 ledger blocks',
                      self.sent())
        # Bitcoin metrics unread: the spend waits for the next reading.
        del self.fake.raw['/f/status']
        self.fake.down = {'m'}
        self.digest_due()
        self.assertIn('publisher spent 0 sats', self.sent())
        self.fake.down.clear()
        self.fake.confirmed = 1_999_000
        self.digest_due()
        self.assertIn('publisher spent 1,000 sats', self.sent())

    def test_a_small_rise_is_spend_given_back_not_funding(self):
        self.run_monitor()
        self.fake.confirmed = 1_990_000
        self.run_monitor()
        # A reveal's output a run after its commit, then dropped transactions.
        self.fake.pending = 330
        self.run_monitor()
        self.fake.pending = 49_999
        self.digest_due()
        text = self.sent()
        self.assertIn('publisher spent 0 sats (0 spent since ', text)
        self.assertNotIn('received', text)
        self.fake.pending = 99_999
        self.digest_due()
        self.assertIn('publisher spent 0 sats and received 50,000 (0 spent since ', self.sent())
        # Without an earlier count the total still shows.
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        state['digest']['blocks'] = None
        path.write_text(json.dumps(state))
        self.digest_due()
        self.assertIn('; ledger blocks: 3 in all; ', self.sent())

    def test_digest_off_and_alerts_go_with_it(self):
        self.run_monitor(MONITOR_DIGEST_SECONDS='0')
        self.assertIsNone(json.loads((self.state / 'state.json').read_text())['digest'])
        self.run_monitor()
        self.fake.down.add('/h2/health')
        self.digest_due()
        text = self.sent()
        self.assertIn('ALERT endpoint', text)
        self.assertIn('DIGEST past 60 min', text)

    def age_sign_ins(self, seconds):
        """Move the readings of the faucet's sign-in counters back, as if
        `seconds` had passed since each."""
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        for sample in state['sign_ins']:
            sample[0] -= seconds
        path.write_text(json.dumps(state))

    def test_failing_sign_ins_alert_stay_through_a_quiet_window_and_resolve(self):
        self.fake.sign_ins = {'github': (0, 0, 0), 'x': (0, 0, 0)}
        first = self.run_monitor()
        self.assertIn('skip sign-in x: not judged this run: no two readings', first.stdout)
        self.assertEqual(self.fake.posts, [])
        # Two failures are not enough, whoever else signed in.
        self.fake.sign_ins = {'github': (0, 0, 0), 'x': (0, 2, 0)}
        self.assertIsNone(self.sent())
        # Five failures against one verified, in the window.
        self.fake.sign_ins = {'github': (4, 0, 0), 'x': (1, 5, 0)}
        self.assertEqual(self.sent(), '[test net] ALERT sign-in x: X sign-in failing: '
                                      '5 failed, 1 verified in the last 60 min')
        # No sign-in at all for an hour (night): the alert stands.
        self.age_sign_ins(7200)
        self.run_monitor()
        quiet = self.run_monitor()
        self.assertIn('skip sign-in x: not judged this run: no X sign-in in the last 60 min', quiet.stdout)
        self.assertIn('ok   sign-in github', quiet.stdout)
        self.assertEqual(len(self.fake.posts), 1)
        # Failures with none verified keep it failing.
        self.fake.sign_ins = {'github': (4, 0, 0), 'x': (1, 6, 0)}
        self.assertIn('FAIL sign-in x: X sign-in failing: 1 failed, 0 verified', self.run_monitor().stdout)
        self.assertEqual(len(self.fake.posts), 1, 'no reminder before MONITOR_REPEAT_SECONDS')
        # A verified sign-in in a window the rule no longer holds in.
        self.age_sign_ins(7200)
        self.run_monitor()
        self.fake.sign_ins = {'github': (4, 0, 0), 'x': (3, 6, 0)}
        self.assertIn('[test net] RESOLVED sign-in x (failing since ', self.sent())

    def test_sign_ins_failing_less_than_the_rule_never_alert(self):
        self.fake.sign_ins = {'x': (0, 0, 0)}
        self.run_monitor()
        # As many verified as failed, and any number cancelled.
        self.fake.sign_ins = {'x': (3, 3, 40)}
        result = self.run_monitor()
        self.assertIn('ok   sign-in x', result.stdout)
        self.assertEqual(self.fake.posts, [])
        # Fewer failures than the minimum, none verified.
        self.fake.sign_ins = {'x': (3, 3, 40)}
        self.age_sign_ins(7200)
        self.run_monitor()
        self.fake.sign_ins = {'x': (3, 5, 40)}
        self.assertIn('ok   sign-in x', self.run_monitor().stdout)
        self.assertEqual(self.fake.posts, [])
        # The minimum is a setting.
        self.assertEqual(self.sent(MONITOR_SIGN_IN_MIN_FAILURES='2'),
                         '[test net] ALERT sign-in x: X sign-in failing: '
                         '2 failed, 0 verified in the last 60 min')

    def test_a_faucet_restart_counts_from_its_new_start(self):
        self.fake.sign_ins = {'x': (10, 40, 0)}
        self.run_monitor()
        # Restarted since the last reading: its counters start again, and
        # what it counted since is all new. No count goes negative.
        self.fake.sign_ins_since = int(time.time())
        self.fake.sign_ins = {'x': (0, 1, 0)}
        self.assertIn('ok   sign-in x', self.run_monitor().stdout)
        self.fake.sign_ins = {'x': (0, 3, 0)}
        self.assertEqual(self.sent(), '[test net] ALERT sign-in x: X sign-in failing: '
                                      '3 failed, 0 verified in the last 60 min')
        # A start before the last reading cannot be told apart from a
        # reading of another process: the interval is left out. So is one
        # whose counters went down within the same process.
        self.fake.sign_ins_since -= 1000
        self.fake.sign_ins = {'x': (5, 50, 0)}
        self.run_monitor()
        self.fake.sign_ins = {'x': (5, 10, 0)}
        result = self.run_monitor()
        self.assertIn('FAIL sign-in x: X sign-in failing: 3 failed, 0 verified', result.stdout)

    def test_a_faucet_without_sign_ins_or_with_them_malformed_is_not_judged(self):
        # An older faucet: no sign-in check, and no reading kept.
        result = self.run_monitor()
        self.assertNotIn('sign-in', result.stdout)
        self.assertEqual(json.loads((self.state / 'state.json').read_text())['sign_ins'], [])
        self.fake.sign_ins = {'x': (0, 0, 0)}
        self.run_monitor()
        self.fake.sign_ins = {'x': (0, 4, 0)}
        self.assertIn('ALERT sign-in x', self.sent())
        # Gone again, malformed, or the faucet down: the alert stands.
        self.fake.sign_ins = None
        self.assertIn('skip sign-in x: not judged this run: the faucet does not report its sign-ins',
                      self.run_monitor().stdout)
        for malformed in [{'since': 1000, 'providers': {'x': {'verified': -1, 'failed': 0, 'denied': 0}}},
                          {'since': 'yesterday', 'providers': {}},
                          {'since': 1000, 'providers': {'x': {'verified': True, 'failed': 0, 'denied': 0}}},
                          {'since': 1000, 'providers': {'x': {'verified': 0, 'failed': 0, 'denied': 0,
                                                             'inactive': None}}},
                          {'since': 1000, 'providers': {'X Corp': {'verified': 0, 'failed': 0, 'denied': 0}}},
                          {'since': 1000, 'providers': []}, []]:
            self.fake.raw['/f/status'] = {'amount': 230, 'sign_ins': malformed}
            self.assertIn('skip sign-in x: not judged this run: the faucet\'s sign_ins is in the wrong shape',
                          self.run_monitor().stdout)
        del self.fake.raw['/f/status']
        self.fake.down.add('f')
        self.assertIn("skip sign-in x: not judged this run: the faucet's /status could not be read: HTTP 500",
                      self.run_monitor().stdout)
        self.assertEqual(len(self.fake.posts), 1, 'nothing resolved')
        self.fake.down.clear()
        # A state file without the readings, or with them in the wrong
        # shape, loads with none.
        path = self.state / 'state.json'
        for kept in ['junk', [[1, 2, {'x': [1, 2]}]], None]:
            state = json.loads(path.read_text())
            if kept is None:
                del state['sign_ins']
            else:
                state['sign_ins'] = kept
            path.write_text(json.dumps(state))
            self.fake.sign_ins = {'x': (0, 4, 0)}
            self.run_monitor()
            self.assertEqual(len(json.loads(path.read_text())['sign_ins']), 1)
        # Turned off: the check is dropped without a message.
        self.run_monitor(MONITOR_SIGN_IN_WINDOW_SECONDS='0')
        state = json.loads(path.read_text())
        self.assertNotIn('sign-in x', state['checks'])
        self.assertEqual(state['sign_ins'], [])
        self.assertEqual(len(self.fake.posts), 1)

    def test_digest_gives_each_providers_sign_ins(self):
        self.fake.sign_ins = {'github': (1, 0, 0), 'x': (5, 1, 2)}
        self.assertIsNone(self.sent())
        self.fake.sign_ins = {'github': (3, 0, 0), 'x': (25, 6, 4)}
        self.assertIsNone(self.sent(), '5 failed against 20 verified is no alert')
        self.digest_due()
        text = self.sent()
        self.assertIn('0 enrolled by GitHub/X sign-in (5 this campaign); GitHub sign-ins: 2 verified, 0 failed, 0 cancelled; '
                      'X sign-ins: 20 verified, 5 failed, 2 cancelled; ', text)
        # The next digest counts from where this one ended.
        self.fake.sign_ins = {'github': (3, 0, 0), 'x': (26, 6, 4)}
        self.digest_due()
        self.assertIn('GitHub sign-ins: 0 verified, 0 failed, 0 cancelled; '
                      'X sign-ins: 1 verified, 0 failed, 0 cancelled; ', self.sent())

    def test_digest_gives_sign_ins_turned_away_for_low_activity_where_counted(self):
        # An older faucet gives no inactive count; the upgraded one, after a
        # restart, does for X, counted from its start.
        self.fake.sign_ins = {'x': (5, 1, 2)}
        self.assertIsNone(self.sent())
        self.fake.sign_ins_since = int(time.time())
        self.fake.sign_ins = {'github': (1, 0, 0, 0), 'x': (4, 0, 1, 3)}
        self.assertIsNone(self.sent(), 'turned away is no failure')
        self.fake.sign_ins = {'github': (2, 0, 0, 0), 'x': (9, 0, 1, 5)}
        self.assertIsNone(self.sent())
        self.digest_due()
        self.assertIn('GitHub sign-ins: 2 verified, 0 failed, 0 cancelled, 0 turned away for low activity; '
                      'X sign-ins: 9 verified, 0 failed, 1 cancelled, 5 turned away for low activity; ',
                      self.sent())
        # Kept in the readings of the state file, it counts from where the
        # last digest ended.
        state = json.loads((self.state / 'state.json').read_text())
        self.assertEqual(state['sign_ins'][-1][2]['x'], [9, 0, 1, 5])
        self.fake.sign_ins = {'github': (2, 0, 0, 0), 'x': (10, 0, 1, 6)}
        self.digest_due()
        self.assertIn('X sign-ins: 1 verified, 0 failed, 0 cancelled, 1 turned away for low activity; ',
                      self.sent())
        # Back to a faucet without it: the line leaves it out.
        self.fake.sign_ins_since = int(time.time()) + 1
        self.fake.sign_ins = {'x': (1, 0, 0)}
        self.run_monitor()
        self.digest_due()
        self.assertIn('X sign-ins: 1 verified, 0 failed, 0 cancelled; ', self.sent())

    def test_a_young_count_among_the_sign_ins_changes_nothing(self):
        # A faucet that also counts sign-ins turned away as young: the
        # monitor reads the counts it knows, as before, and alerts on none.
        self.fake.sign_ins_young = 7
        self.fake.sign_ins = {'github': (1, 0, 0, 0)}
        self.assertIsNone(self.sent())
        self.fake.sign_ins = {'github': (3, 0, 1, 1)}
        self.fake.sign_ins_young = 9
        self.assertIsNone(self.sent())
        state = json.loads((self.state / 'state.json').read_text())
        self.assertEqual(state['sign_ins'][-1][2]['github'], [3, 0, 1, 1])
        self.digest_due()
        self.assertIn('GitHub sign-ins: 2 verified, 0 failed, 1 cancelled, 1 turned away for low activity; ',
                      self.sent())

    def test_refusals_at_the_caps_alert_and_resolve(self):
        self.fake.admission.update(refused=20, requests=90, welcomed=30)
        text = self.sent()
        self.assertRegex(text, r'\[test net\] ALERT welcome caps: the wallet server refused 20 welcome '
                               r'requests at their per-client caps in the hour \d\d:00-\d\d:00 UTC '
                               r'\(90 requests, 30 new welcomes; alert at 20\): ')
        self.assertIn("The caps and the faucet's welcome sigil budget already limit what it is paid",
                      text)
        self.assertNotIn('welcome network', text)
        self.assertIsNone(self.sent(), 'the same hour does not alert again')
        self.fake.admission['refused'] = 19
        self.assertIn('RESOLVED welcome caps', self.sent())
        # The threshold comes from the environment; 0 turns the check off,
        # which drops its record without a message.
        self.fake.admission['refused'] = 40
        self.assertIsNone(self.sent(MONITOR_WELCOME_REFUSED_MAX='41'))
        self.assertIn('ALERT welcome caps', self.sent())
        result = self.run_monitor('--dry-run', MONITOR_WELCOME_REFUSED_MAX='0')
        self.assertNotIn('welcome caps', result.stdout)
        self.assertIsNone(self.sent(MONITOR_WELCOME_REFUSED_MAX='0'))
        self.assertNotIn('welcome caps', json.loads((self.state / 'state.json').read_text())['checks'])
        self.assertIn('ALERT welcome caps', self.sent(), 'turned on again, it alerts afresh')

    def test_one_network_making_most_requests_alerts(self):
        self.fake.admission.update(requests=30, top_network_share=0.5)
        text = self.sent()
        self.assertRegex(text, r'ALERT welcome network: 50% of the 30 welcome requests in the hour '
                               r'\d\d:00-\d\d:00 UTC came from one network \(an IPv4 /24 or IPv6 /48; '
                               r'alert at 50% of 30 or more\), with 12 new welcomes and 2 refused')
        self.assertIn('the server keeps no address to name it by', text)
        # Below the minimum of requests a dominant network is no alert.
        self.fake.admission.update(requests=29, top_network_share=1)
        self.assertIn('RESOLVED welcome network', self.sent())
        self.assertIsNone(self.sent(MONITOR_WELCOME_NETWORK_MIN_REQUESTS='29',
                                    MONITOR_WELCOME_NETWORK_SHARE_PERCENT='101'))
        self.assertIn('ALERT welcome network: 100% of the 29',
                      self.sent(MONITOR_WELCOME_NETWORK_MIN_REQUESTS='29'))
        self.fake.admission.update(requests=100, top_network_share=0.49)
        self.assertIn('RESOLVED welcome network', self.sent())

    def test_an_hour_the_wallet_server_did_not_count_whole_is_not_judged(self):
        self.fake.admission.update(refused=50, requests=60, top_network_share=0.9)
        text = self.sent()
        self.assertIn('ALERT welcome caps', text)
        self.assertIn('ALERT welcome network', text)
        # A restart within the hour: its counts are low, but say nothing.
        self.fake.admission.update(refused=0, requests=0, top_network_share=0)
        self.fake.admission_started = 600
        result = self.run_monitor('--dry-run')
        for key in ['welcome caps', 'welcome network']:
            self.assertIn(f'skip {key}: not judged this run: the wallet server started within the '
                          'last hour, which it did not count whole', result.stdout)
        self.assertIn('ok   admission', result.stdout)
        self.assertIsNone(self.sent())
        # So is one in which it did not run at all.
        self.fake.admission_started = 3600 + 5
        self.assertIsNone(self.sent())
        self.fake.admission_started = None
        text = self.sent()
        self.assertIn('RESOLVED welcome caps', text)
        self.assertIn('RESOLVED welcome network', text)

    def test_unreadable_admission_counts_fail_admission_only(self):
        self.fake.admission['refused'] = 50
        self.assertIn('ALERT welcome caps', self.sent())
        self.fake.admission['refused'] = 0
        answer = self.fake.admission_answer()
        previous = answer['previous']
        for bad in [[], {**answer, 'hour': '2026-12-19T10:30:00.000Z'},
                    {**answer, 'hour': '2026-12-19 10:00:00'},
                    {**answer, 'hour': '2026-02-30T10:00:00.000Z'},
                    {**answer, 'previous': {**previous, 'refused': -1}},
                    {**answer, 'previous': {**previous, 'requests': True}},
                    {**answer, 'previous': {**previous, 'top_network_share': 1.5}},
                    {**answer, 'previous': {**previous, 'top_network_share': '0.5'}},
                    {**answer, 'previous': {**previous, 'since': '2000-01-01T00:00:00.000Z'}},
                    {k: v for k, v in answer.items() if k != 'current'}]:
            self.fake.raw['/w/metrics/admission'] = bad
            result = self.run_monitor('--dry-run')
            self.assertIn(f'FAIL admission: wallet server admission counts {self.base}/w/metrics/'
                          'admission answered in the wrong shape', result.stdout, bad)
            self.assertNotIn('welcome caps', result.stdout, bad)
            self.assertNotIn('welcome network', result.stdout, bad)
        del self.fake.raw['/w/metrics/admission']
        self.fake.down.add('w')
        text = self.sent()
        self.assertIn(f'ALERT admission: wallet server admission counts {self.base}/w/metrics/admission '
                      'unreachable: HTTP 500', text)
        self.assertNotIn('RESOLVED welcome caps', text)
        self.fake.down.clear()
        text = self.sent()
        self.assertIn('RESOLVED admission', text)
        self.assertIn('RESOLVED welcome caps', text)

    def test_without_an_admission_url_its_checks_do_not_run(self):
        self.fake.admission['refused'] = 50
        self.assertIn('ALERT welcome caps', self.sent())
        result = self.run_monitor('--dry-run', MONITOR_ADMISSION_URL='')
        self.assertNotIn('admission', result.stdout)
        self.assertNotIn('welcome network', result.stdout)
        # Turned off, its record is dropped without a message.
        self.assertIsNone(self.sent(MONITOR_ADMISSION_URL=''))
        self.assertNotIn('welcome caps', json.loads((self.state / 'state.json').read_text())['checks'])
        self.assertNotIn('welcome caps', self.run_monitor(MONITOR_ADMISSION_URL='').stdout)
        bad = self.run_monitor(code=2, MONITOR_ADMISSION_URL='file:///etc/passwd')
        self.assertIn('MONITOR_ADMISSION_URL', bad.stderr)

    def welcomes(self, readings=None):
        """The welcome rate check's readings as [seconds ago, welcomed];
        given `readings` in that form, they replace the saved ones first."""
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        now = int(time.time())
        if readings is not None:
            state['welcomes'] = [[now - ago, welcomed] for ago, welcomed in readings]
            path.write_text(json.dumps(state))
        return [[now - taken, welcomed] for taken, welcomed in state['welcomes']]

    def test_welcomes_paid_fast_alert_from_the_faucet_alone(self):
        env = {'MONITOR_ADMISSION_URL': ''}
        self.assertIsNone(self.sent(**env), 'the first reading only starts counting')
        self.welcomes([[1800, 20]])
        self.fake.welcomed += 2 * 100
        self.assertIn("skip welcome rate: not judged this run: no reading of the faucet's welcomes "
                      'from an hour ago yet', self.run_monitor('--dry-run', **env).stdout)
        # 60 new welcomes (of 2 units each) since the oldest reading within
        # the hour; the one before it is not counted.
        self.welcomes([[3900, 0], [3300, 20]])
        self.fake.welcomed = 20 + 2 * 60
        text = self.sent(**env)
        self.assertIn('ALERT welcome rate: the faucet paid 60 new welcomes in the last 55 min '
                      '(alert at 60 in an hour): more than usual, as from a farm spread over many '
                      'addresses, which per-client caps do not see.', text)
        self.assertIn("The faucet's welcome sigil budget already bounds", text)
        self.assertIsNone(self.sent(**env), 'still failing, not repeated yet')
        # An hour on with none paid since, it resolves.
        self.welcomes([[3900, 20], [3300, 140]])
        self.assertIn('RESOLVED welcome rate', self.sent(**env))
        # 59 is under the threshold, which comes from the environment.
        self.welcomes([[3900, 140], [3300, 140]])
        self.fake.welcomed = 140 + 2 * 59
        self.assertIsNone(self.sent(**env))
        self.welcomes([[3900, 140], [3300, 140]])
        self.assertIsNone(self.sent(MONITOR_WELCOMES_PER_HOUR_MAX='60', **env))
        self.welcomes([[3900, 140], [3300, 140]])
        self.assertIn('ALERT welcome rate: the faucet paid 59 new welcomes',
                      self.sent(MONITOR_WELCOMES_PER_HOUR_MAX='59', **env))
        # Readings older than two hours are dropped.
        self.welcomes([[8000, 0], [3300, 140]])
        self.run_monitor('--dry-run', **env)
        self.run_monitor(**env)
        self.assertEqual([welcomed for _, welcomed in self.welcomes()], [140, 258])

    def test_welcome_rate_skips_a_faucet_it_cannot_read_and_restarts_on_a_new_network(self):
        self.run_monitor()
        self.welcomes([[3900, 20], [3300, 20]])
        self.fake.welcomed = 20 + 2 * 70
        self.assertIn('ALERT welcome rate', self.sent())
        for fault in ['down', 'missing']:
            if fault == 'down':
                self.fake.down.add('f')
            else:
                self.fake.raw['/f/status'] = {'amount': 230, 'welcome_amount': 0, 'welcomed': 5}
            self.welcomes([[3900, 20], [3300, 20]])
            result = self.run_monitor('--dry-run')
            self.assertIn('skip welcome rate: not judged this run: the faucet', result.stdout, fault)
            self.assertIsNone(self.sent(), fault)
            self.fake.down.clear()
            self.fake.raw.clear()
        # A new network's faucet starts from fewer welcomes: the readings
        # start again, and the alert stands until judged.
        self.welcomes([[3900, 20], [3300, 20]])
        self.fake.welcomed = 4
        self.assertIsNone(self.sent())
        self.assertEqual([welcomed for _, welcomed in self.welcomes()], [4])
        self.welcomes([[3900, 4], [3300, 4]])
        self.assertIn('RESOLVED welcome rate', self.sent())
        # Turned off, it does not run, and keeps no readings.
        result = self.run_monitor(MONITOR_WELCOMES_PER_HOUR_MAX='0')
        self.assertNotIn('welcome rate', result.stdout)
        self.assertEqual(self.welcomes(), [])

    def enrolments(self, readings=None):
        """The enrolment check's readings as [seconds ago, enrolled,
        {provider: verified}]; given `readings` in that form, they replace
        the saved ones first, under the fake faucet's `since` and
        campaign."""
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        now = int(time.time())
        if readings is not None:
            state['enrolments'] = [[now - ago, self.fake.sign_ins_since, self.fake.campaign, enrolled, verified]
                                   for ago, enrolled, verified in readings]
            path.write_text(json.dumps(state))
        return [[now - entry[0], entry[3], entry[4]] for entry in state['enrolments']]

    def enrol(self, enrolled, github, x):
        """Set the fake faucet's enrolments and verified sign-ins."""
        self.fake.enrolled = enrolled
        self.fake.sign_ins = {'github': (github, 0, 0), 'x': (x, 0, 0)}

    def test_enrolments_alert_at_each_window(self):
        self.enrol(5, 0, 0)
        first = self.run_monitor()
        for provider in ['github', 'x']:
            self.assertIn(f"skip enrolment {provider}: not judged this run: no two readings of the "
                          "faucet's enrolments since its counters started", first.stdout)
        self.assertIsNone(self.sent())
        # 60 minutes: X's 20, from a reading 50 minutes ago; nothing newer
        # than this run's in the shorter windows.
        self.enrolments([[3000, 5, {'github': 0, 'x': 0}]])
        self.enrol(25, 0, 20)
        text = self.sent()
        self.assertEqual(text, '[test net] ALERT enrolment x: X sign-ins enrolled accounts fast: up to 20 '
                               'in the last 60 min (alert at 20). They may be farmed accounts. Each count is '
                               'the lesser of new enrolments and verified X sign-ins in the faucet\'s '
                               '/status; the monitor changes nothing on the faucet.')
        # The public history leaves the limit out.
        row = json.loads((self.state / 'history.jsonl').read_text().splitlines()[-1])
        self.assertTrue(row['checks']['enrolment x'].startswith(
            'X sign-ins enrolled accounts fast: up to 20 in the last 60 min. They may be'), row)
        self.assertNotIn('alert at', row['checks']['enrolment x'])
        self.assertEqual(row['checks']['enrolment github'], 'ok')
        self.assertIsNone(self.sent(), 'still failing, not repeated yet')
        # 30 minutes: 15 since a reading 28 minutes ago, which the 60
        # minute window also counts from (15, under its 20).
        self.enrolments([[1700, 10, {'github': 0, 'x': 5}]])
        self.assertIn('FAIL enrolment x: X sign-ins enrolled accounts fast: up to 15 in the last 30 min '
                      '(alert at 15). They', self.run_monitor('--dry-run').stdout)
        # 10 minutes: a reading one window and a few seconds ago counts.
        self.enrolments([[3000, 0, {'github': 0, 'x': 0}], [610, 19, {'github': 0, 'x': 14}]])
        result = self.run_monitor('--dry-run')
        self.assertIn('FAIL enrolment x: X sign-ins enrolled accounts fast: up to 6 in the last 10 min '
                      '(alert at 6), up to 20 in the last 60 min (alert at 20). They', result.stdout)
        # GitHub's limits are its own: 5 in 10 minutes.
        self.enrolments([[600, 20, {'github': 0, 'x': 20}]])
        self.enrol(25, 5, 20)
        result = self.run_monitor('--dry-run')
        self.assertIn('FAIL enrolment github: GitHub sign-ins enrolled accounts fast: up to 5 in the last '
                      '10 min (alert at 5)', result.stdout)
        self.assertIn('ok   enrolment x', result.stdout)
        # One under every limit resolves it; a reminder follows
        # MONITOR_REPEAT_SECONDS meanwhile.
        self.enrolments([[3000, 5, {'github': 0, 'x': 0}]])
        self.enrol(25, 0, 20)
        self.assertIn('STILL FAILING enrolment x: X sign-ins enrolled accounts fast: up to 20',
                      self.sent(MONITOR_REPEAT_SECONDS='0'))
        self.enrolments([[3000, 6, {'github': 0, 'x': 1}]])
        self.assertIn('[test net] RESOLVED enrolment x (failing since ', self.sent())

    def test_logins_without_enrolments_do_not_alert(self):
        self.enrol(5, 0, 0)
        self.run_monitor()
        # Fifty X sign-ins by accounts already enrolled: no enrolment.
        self.enrolments([[300, 5, {'github': 0, 'x': 0}]])
        self.enrol(5, 0, 50)
        result = self.run_monitor('--dry-run')
        self.assertIn('ok   enrolment x', result.stdout)
        self.assertIn('ok   enrolment github', result.stdout)
        # 30 enrolments, 28 of them GitHub's: X's estimate stays at its own
        # verified sign-ins.
        self.enrol(35, 28, 52)
        self.enrolments([[300, 5, {'github': 0, 'x': 50}]])
        text = self.sent()
        self.assertIn('ALERT enrolment github: GitHub sign-ins enrolled accounts fast: up to 28 in the last '
                      '10 min (alert at 5), up to 28 in the last 30 min (alert at 10), up to 28 in the '
                      'last 60 min (alert at 15).', text)
        self.assertNotIn('enrolment x', text)

    def test_enrolment_readings_start_again_after_a_reset(self):
        self.enrol(5, 0, 0)
        self.run_monitor()
        self.enrolments([[300, 5, {'github': 0, 'x': 0}]])
        self.enrol(6, 0, 1)
        self.assertIn('ok   enrolment x', self.run_monitor().stdout)
        # A faucet restart: its counters start at zero, so the new counts
        # are never compared with the old ones, and the check waits for a
        # second reading.
        for reset in ['since', 'down', 'campaign', 'provider', 'enrolled down']:
            self.enrolments([[300, 6, {'github': 0, 'x': 40}]])
            if reset == 'provider':
                # A provider the last reading does not have has no count
                # to grow from.
                self.enrolments([[300, 6, {'github': 0}]])
                self.enrol(40, 0, 40)
            elif reset == 'since':
                self.fake.sign_ins_since += 100
                self.enrol(40, 0, 0)
            elif reset == 'down':
                self.enrol(40, 0, 30)
            elif reset == 'campaign':
                self.fake.campaign += 1
                self.enrol(40, 0, 40)
            else:
                self.enrol(1, 0, 40)
            result = self.run_monitor()
            self.assertIn("skip enrolment x: not judged this run: no two readings of the faucet's enrolments "
                          'since its counters started', result.stdout, reset)
            self.assertEqual(len(self.enrolments()), 1, reset)
            self.assertEqual(self.fake.posts, [], reset)
        # From the reading after the reset, it counts again.
        self.enrol(7, 0, 46)
        self.assertIn('ALERT enrolment x: X sign-ins enrolled accounts fast: up to 6 in the last 10 min',
                      self.sent())
        # No campaign window open: nobody can enrol, so it passes.
        self.fake.enrolled = None
        self.assertIn('RESOLVED enrolment x', self.sent())
        self.assertEqual(self.enrolments(), [])
        # A faucet that cannot be read, or gives no counts, leaves a failing
        # check as it was.
        self.enrol(7, 0, 0)
        self.run_monitor()
        self.enrol(13, 0, 6)
        self.assertIn('ALERT enrolment x', self.sent())
        self.fake.down.add('f')
        self.assertIn("skip enrolment x: not judged this run: the faucet's /status could not be read",
                      self.run_monitor().stdout)
        self.fake.down.clear()
        self.fake.sign_ins = None
        self.assertIn('skip enrolment x: not judged this run: the faucet does not report its enrolments',
                      self.run_monitor().stdout)
        self.assertEqual(len(self.fake.posts), 3, 'nothing resolved')

    def test_enrolments_judge_missed_runs_by_time(self):
        self.enrol(5, 0, 0)
        self.run_monitor()
        # The last reading is 25 minutes old: the 10 minute window has
        # nothing but this run's, so 10 enrolments count only against the
        # 30 and 60 minute limits.
        self.enrolments([[1500, 5, {'github': 0, 'x': 0}]])
        self.enrol(15, 0, 10)
        self.assertIn('ok   enrolment x', self.run_monitor('--dry-run').stdout)
        self.enrolments([[1500, 5, {'github': 0, 'x': 0}]])
        self.enrol(20, 0, 15)
        result = self.run_monitor('--dry-run')
        self.assertIn('FAIL enrolment x: X sign-ins enrolled accounts fast: up to 15 in the last 30 min '
                      '(alert at 15). They', result.stdout)
        # A reading older than the longest window (and its minute of
        # grace) is dropped: with no other, the check is not judged.
        self.enrolments([[3700, 0, {'github': 0, 'x': 0}]])
        self.assertIn("skip enrolment x: not judged this run: no two readings",
                      self.run_monitor().stdout)
        self.assertEqual(len(self.enrolments()), 1)
        # Readings are kept for the longest window and its grace only.
        self.enrolments([[3700, 0, {'github': 0, 'x': 0}], [3500, 20, {'github': 0, 'x': 15}],
                         [300, 20, {'github': 0, 'x': 15}]])
        self.run_monitor()
        self.assertEqual([enrolled for _, enrolled, _ in self.enrolments()], [20, 20, 20])

    def test_enrolment_limits_are_settings(self):
        self.enrol(5, 0, 0)
        self.run_monitor()
        self.enrolments([[300, 5, {'github': 0, 'x': 0}]])
        self.enrol(7, 2, 0)
        self.assertIsNone(self.sent())
        self.enrolments([[300, 5, {'github': 0, 'x': 0}]])
        self.assertIn('ALERT enrolment github: GitHub sign-ins enrolled accounts fast: up to 2 in the last '
                      '10 min (alert at 2)', self.sent(MONITOR_ENROLMENT_RATE_GITHUB='600:2'))
        # Empty or 0 turns a provider's check off, dropping its record
        # without a message; the other keeps its readings.
        for off in ['', '0']:
            result = self.run_monitor(MONITOR_ENROLMENT_RATE_GITHUB=off)
            self.assertNotIn('enrolment github', result.stdout)
            self.assertIn('enrolment x', result.stdout)
            state = json.loads((self.state / 'state.json').read_text())
            self.assertNotIn('enrolment github', state['checks'])
            self.assertTrue(state['enrolments'])
        self.assertEqual(len(self.fake.posts), 1)
        # Both off, or no faucet: no readings are kept.
        result = self.run_monitor(MONITOR_ENROLMENT_RATE_GITHUB='0', MONITOR_ENROLMENT_RATE_X='')
        self.assertNotIn('enrolment', result.stdout)
        self.assertEqual(self.enrolments(), [])
        for bad in ['600', '600:0', '0:5', '600:5 600:6', '86401:5', 'ten:5']:
            refused = self.run_monitor(code=2, MONITOR_ENROLMENT_RATE_X=bad)
            self.assertIn('MONITOR_ENROLMENT_RATE_X must be space-separated WINDOW_SECONDS:LIMIT pairs',
                          refused.stderr, bad)

    def test_a_state_file_from_before_the_welcome_checks_loads(self):
        self.fake.confirmed = 1
        self.assertIn('ALERT balance', self.sent())
        path = self.state / 'state.json'
        state = json.loads(path.read_text())
        del state['welcomes']
        path.write_text(json.dumps(state))
        self.assertIsNone(self.sent(), 'the balance alert is still known')
        self.assertEqual(len(self.welcomes()), 1)
        # Readings in the wrong shape are dropped, nothing else.
        state = json.loads(path.read_text())
        state['welcomes'] = [[1, 'x']]
        path.write_text(json.dumps(state))
        self.assertIsNone(self.sent())
        self.assertEqual(len(self.welcomes()), 1)
        self.fake.confirmed = 2_000_000
        self.assertIn('RESOLVED balance', self.sent())

    def test_telegram_settings_are_checked(self):
        both = self.run_monitor('--test-alert', code=2, **self.telegram(MONITOR_WEBHOOK_URL=f'{self.base}/hook/{SECRET}'))
        self.assertIn('not both', both.stderr)
        no_chat = self.run_monitor(code=2, **self.telegram(MONITOR_TELEGRAM_CHAT_ID=''))
        self.assertIn('no alert sink', no_chat.stderr)
        bad = self.run_monitor(code=2, **self.telegram(MONITOR_TELEGRAM_BOT_TOKEN='tg-s3cr3t_7f2c9a\nX=1'))
        self.assertIn('not a bot token', bad.stderr)
        self.assertNotIn('tg-s3cr3t', bad.stderr)
        chat = self.run_monitor(code=2, **self.telegram(MONITOR_TELEGRAM_CHAT_ID='group'))
        self.assertIn('is not a chat id', chat.stderr)

    # --- History and metrics page --------------------------------------------

    def recorded(self):
        path = self.state / 'history.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()]

    def test_a_run_appends_one_row_and_renders_the_page(self):
        self.fake.sign_ins = {'github': (2, 1, 0), 'x': (5, 0, 1, 1)}
        self.fake.queued = 2
        env = {'MONITOR_WALLET_METRICS_URL': f'{self.base}/w/metrics'}
        self.run_monitor(**env)
        rows = self.recorded()
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertLessEqual(abs(row['t'] - time.time()), 60)
        for key, value in {'balance': 2_000_000, 'tip': 100, 'shielded_blocks': 3, 'scanned_height': 100,
                           'newest': 3, 'open': 0, 'queued': 2, 'welcomed': 20, 'welcome_amount': 2,
                           'enrolled': 5, 'campaign': 100}.items():
            self.assertEqual(row[key], value, key)
        self.assertEqual(row['sign_ins'], {'since': 1000, 'providers': {'github': [2, 1, 0],
                                                                         'x': [5, 0, 1, 1]}})
        admission = row['admission']
        self.assertEqual(admission['hour'] % 3600, 0)
        self.assertEqual(admission['since'], admission['hour'] - 3600)
        self.assertEqual({key: admission[key] for key in self.fake.admission}, self.fake.admission)
        self.assertEqual(row['wallets'], self.fake.wallet_metrics, 'the first row has every day')
        self.assertEqual(row['checks']['bitcoind'], 'ok')
        self.assertEqual(row['checks']['welcome rate'], 'skip')
        self.assertEqual(row['checks'][f'endpoint {self.base}/h1/health'], 'ok')
        self.assertNotIn('backfilled', row)
        # A second run: one more row, its wallets the newest two days; a
        # failing check's row holds its text.
        self.fake.wallet_metrics['2026-12-20'] = {'wallet_created': 1}
        self.fake.down.add('/h2/health')
        self.run_monitor(**env)
        rows = self.recorded()
        self.assertEqual(len(rows), 2)
        self.assertEqual(sorted(rows[1]['wallets']), ['2026-12-19', '2026-12-20'])
        self.assertIn('did not answer 2xx', rows[1]['checks'][f'endpoint {self.base}/h2/health'])
        page = self.state / 'page'
        html = (page / 'index.html').read_text()
        self.assertIn('<title>Shielded CSV mainnet metrics</title>', html)
        self.assertIn('<meta name="robots" content="noindex">', html)
        lines = (page / 'metrics.csv').read_text().splitlines()
        self.assertEqual(len(lines), 3)
        self.assertEqual(lines[2].split(',')[-2:], ['1', f'endpoint {self.base}/h2/health'])
        self.assertEqual(self.fake.wallet_metrics_requests, 2, 'one read a run')

    def test_the_history_and_the_page_hold_no_secret(self):
        self.fake.sign_ins = {'x': (1, 0, 0)}
        self.fake.hook_status = 500  # queued messages stay in the state, never in the history
        self.fake.down.add('/h1/health')
        self.run_monitor(code=1)
        self.fake.tg_ok = False
        self.run_monitor(code=1, **self.telegram())
        files = [self.state / 'history.jsonl', self.state / 'page/index.html', self.state / 'page/metrics.csv']
        self.assertEqual(len(self.recorded()), 2, 'an undelivered alert still records the run')
        for path in files:
            text = path.read_text()
            for secret in [SECRET, TOKEN, TOKEN.split(':')[1], GROUP, 'ALERT']:
                self.assertNotIn(secret, text, f'{path.name} holds {secret}')

    def test_a_dry_run_records_and_renders_nothing(self):
        self.run_monitor('--dry-run')
        self.assertFalse((self.state / 'history.jsonl').exists())
        self.assertFalse((self.state / 'page').exists())
        self.run_monitor('--test-alert')
        self.assertFalse((self.state / 'history.jsonl').exists())

    def test_a_history_or_page_that_cannot_be_written_changes_no_exit_status(self):
        self.state.mkdir(parents=True)
        (self.state / 'page').write_text('not a directory')
        result = self.run_monitor()
        self.assertIn('metrics page not rendered: FileExistsError', result.stderr)
        self.assertEqual(len(self.recorded()), 1)
        (self.state / 'history.jsonl').unlink()
        (self.state / 'history.jsonl').mkdir()
        self.fake.down.add('/h1/health')
        result = self.run_monitor()
        self.assertIn('history not appended', result.stderr)
        self.assertEqual(len(self.fake.posts), 1, 'the alert went out all the same')
        # A failed send still exits 1, whatever the page does.
        self.fake.hook_status = 500
        self.fake.down.add('/h2/health')
        self.run_monitor(code=1)

    def test_too_little_time_left_skips_the_page_only(self):
        # A webhook that takes most of the budget: the row is appended, the
        # page is not rendered.
        self.fake.down.add('/h1/health')
        self.fake.hook_hang = threading.Event()
        threading.Timer(15, self.fake.hook_hang.set).start()
        result = self.run_monitor(MONITOR_RUN_SECONDS='30', MONITOR_TIMEOUT_SECONDS='20', code=1)
        self.assertIn('metrics page not rendered: only', result.stderr)
        self.assertEqual(len(self.recorded()), 1)
        self.assertFalse((self.state / 'page/index.html').exists())

    def test_a_torn_last_line_is_skipped_and_the_next_row_starts_its_own(self):
        self.run_monitor()
        path = self.state / 'history.jsonl'
        with open(path, 'a') as file:
            file.write('{"t": 5, "balance": 12')
        self.run_monitor()
        lines = path.read_text().splitlines()
        self.assertEqual(len(lines), 3)
        self.assertEqual(lines[1], '{"t": 5, "balance": 12')
        self.assertGreater(json.loads(lines[2])['t'], 5)
        csv_lines = (self.state / 'page/metrics.csv').read_text().splitlines()
        self.assertEqual(len(csv_lines), 3, 'the header and the two whole rows')

    def test_wallet_metrics_are_kept_only_when_valid_and_never_alert(self):
        env = {'MONITOR_WALLET_METRICS_URL': f'{self.base}/w/metrics'}
        for answer in [{'2026-12-19': {'wallet_created': -1}}, {'2026-12-19': {'logged_in': 1}},
                       {'2026-02-30': {'wallet_created': 1}}, {'yesterday': {}}, [1, 2]]:
            with self.subTest(answer=answer):
                self.fake.wallet_metrics = answer
                result = self.run_monitor(**env)
                self.assertIn('wallet metrics not recorded: the answer is in the wrong shape', result.stderr)
                self.assertNotIn('wallets', self.recorded()[-1])
        self.fake.down.add('/w/metrics')
        result = self.run_monitor(**env)
        self.assertIn('wallet metrics not recorded: HTTP 500', result.stderr)
        self.assertEqual(self.fake.posts, [], 'no alert')
        self.assertNotIn('wallets', self.recorded()[-1])
        requests = self.fake.wallet_metrics_requests
        self.run_monitor()
        self.assertEqual(self.fake.wallet_metrics_requests, requests, 'not asked without the setting')
        self.run_monitor('--dry-run', MONITOR_WALLET_METRICS_URL='file:///etc/passwd', code=2)

    def test_backfill_from_the_journal_rebuilds_each_runs_checks(self):
        self.fake.down.add('/h1/health')
        first = self.run_monitor().stdout.splitlines()
        self.fake.down.clear()
        second = self.run_monitor().stdout.splitlines()
        journal = Path(self.state) / 'journal.json'
        entries = [{'__REALTIME_TIMESTAMP': str((1_797_000_000 + i) * 1_000_000), 'MESSAGE': 'Starting the monitor',
                    '_SYSTEMD_INVOCATION_ID': 'a' * 32} for i in range(1)]
        entries += [{'__REALTIME_TIMESTAMP': str((1_797_000_001 + i) * 1_000_000), 'MESSAGE': line,
                     '_SYSTEMD_INVOCATION_ID': 'a' * 32} for i, line in enumerate(first)]
        entries += [{'__REALTIME_TIMESTAMP': str((1_797_000_300 + i) * 1_000_000),
                     'MESSAGE': list(line.encode()), 'INVOCATION_ID': 'b' * 32} for i, line in enumerate(second)]
        journal.write_text(''.join(json.dumps(entry) + '\n' for entry in entries) + '{"torn')
        result = self.run_monitor('--backfill', '--journal', str(journal))
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual([row['t'] for row in rows], [1_797_000_000, 1_797_000_300])
        self.assertEqual({row['backfilled'] for row in rows}, {'journal'})
        recorded = self.recorded()
        for row, run in zip(rows, recorded):
            self.assertEqual(row['checks'], run['checks'])
        self.assertTrue(rows[0]['checks'][f'endpoint {self.base}/h1/health'].startswith(
            f'{self.base}/h1/health did not answer 2xx'))

    def test_backfill_from_digests_parses_what_the_digest_says(self):
        self.fake.sign_ins = {'github': (1, 0, 0), 'x': (2, 1, 0, 0)}
        self.run_monitor()
        self.fake.confirmed = 1_990_000
        self.fake.sign_ins = {'github': (4, 0, 1), 'x': (1_202, 5, 2, 3)}
        self.fake.welcomed, self.fake.enrolled = 2_028, 8
        self.digest_due()
        text = self.sent()
        self.assertIn('X sign-ins: 1,200 verified, 4 failed, 2 cancelled, 3 turned away for low activity', text)
        digests = self.state / 'digests.txt'
        digests.write_text(f'1797000000 {text}\n\n2026-12-19T10:00Z [test net] DIGEST past 60 min: '
                           'faucet counts unknown (HTTP 500); ledger blocks: 3 in all; publisher spent 0 sats '
                           '(0 spent since 2026-12-18 20:40 UTC); its balance is unknown\n'
                           '1797000100 [test net] ALERT bitcoind: something\n')
        rows = [json.loads(line) for line in
                self.run_monitor('--backfill', '--digests', str(digests)).stdout.splitlines()]
        self.assertEqual(len(rows), 2)
        first = next(row for row in rows if row['t'] == 1_797_000_000)
        self.assertEqual({key: first[key] for key in ('welcomes', 'enrolled', 'shielded_blocks', 'balance')},
                         {'welcomes': 1_014, 'enrolled': 8, 'shielded_blocks': 3, 'balance': 1_990_000})
        self.assertEqual(first['digest'], {'seconds': 3600, 'spent': 10_000, 'sign_ins': {
            'github': [3, 0, 1], 'x': [1_200, 4, 2, 3]}})
        self.assertEqual(first['backfilled'], 'digest')
        second = next(row for row in rows if row['t'] != 1_797_000_000)
        self.assertEqual(second['t'], calendar.timegm((2026, 12, 19, 10, 0, 0)))
        self.assertEqual(second['shielded_blocks'], 3)
        self.assertNotIn('balance', second)
        # A Telegram export of the same message: its text split into entities.
        export = self.state / 'result.json'
        cut = text.index('DIGEST') + 20
        export.write_text(json.dumps({'messages': [
            {'id': 1, 'type': 'message', 'date_unixtime': '1797000000',
             'text': [text[:cut], {'type': 'bold', 'text': text[cut:cut + 5]}, text[cut + 5:]]},
            {'id': 2, 'type': 'service', 'date_unixtime': '1797000050', 'text': ''}]}))
        rows = [json.loads(line) for line in
                self.run_monitor('--backfill', '--digests', str(export)).stdout.splitlines()]
        self.assertEqual(rows, [first])
        # A plain line without a time is refused.
        digests.write_text(text + '\n')
        result = self.run_monitor('--backfill', '--digests', str(digests), code=1)
        self.assertIn('line 1: no time at its start', result.stderr)

    def test_backfill_from_the_state_needs_block_times(self):
        self.state.mkdir(parents=True)
        state = self.state / 'copy.json'
        state.write_text(json.dumps({'version': 6, 'history': [[100, 3], [101, 5], [102, 7]],
                                     'digest': {'since': 1}}))
        result = self.run_monitor('--backfill', '--state', str(state))
        self.assertEqual(result.stdout, '')
        self.assertIn('only --heights dates', result.stderr)
        self.assertIn('holds only totals', result.stderr)
        heights = self.state / 'heights.txt'
        heights.write_text('100 1797000000\n102 1797001200\n')
        rows = [json.loads(line) for line in
                self.run_monitor('--backfill', '--state', str(state), '--heights', str(heights)).stdout.splitlines()]
        self.assertEqual(rows, [
            {'t': 1_797_000_000, 'newest': 3, 'scanned_height': 100, 'backfilled': 'state'},
            {'t': 1_797_001_200, 'newest': 7, 'scanned_height': 102, 'backfilled': 'state'}])
        heights.write_text(json.dumps({'101': 1_797_000_600}))
        rows = [json.loads(line) for line in
                self.run_monitor('--backfill', '--state', str(state), '--heights', str(heights)).stdout.splitlines()]
        self.assertEqual([row['newest'] for row in rows], [5])
        self.run_monitor('--journal', str(state), code=2)
        self.run_monitor('--backfill', code=2)

    def test_backfill_merges_before_the_first_recorded_row_only(self):
        self.run_monitor()
        recorded = self.recorded()[0]
        heights = self.state / 'heights.txt'
        heights.write_text(f"100 {recorded['t'] - 600}\n101 {recorded['t']}\n102 {recorded['t'] + 1}\n")
        state = self.state / 'copy.json'
        state.write_text(json.dumps({'history': [[100, 1], [101, 2], [102, 3]]}))
        history = self.state / 'history.jsonl'
        mode = history.stat().st_mode & 0o777
        result = self.run_monitor('--backfill', '--state', str(state), '--heights', str(heights),
                                  '--merge', str(history))
        self.assertIn('merged 1 of 3 rows', result.stderr)
        rows = self.recorded()
        self.assertEqual([row['t'] for row in rows], [recorded['t'] - 600, recorded['t']])
        self.assertEqual(rows[1], recorded, 'the recorded row wins')
        self.assertEqual(history.stat().st_mode & 0o777, mode)
        # Merging again adds nothing, and runs append after the merge.
        self.assertIn('merged 0 of 3 rows', self.run_monitor(
            '--backfill', '--state', str(state), '--heights', str(heights), '--merge', str(history)).stderr)
        self.run_monitor()
        self.assertEqual(len(self.recorded()), 3)
        self.assertEqual(self.recorded()[0]['backfilled'], 'state')

    def test_backfill_from_the_faucet_journal_counts_each_hour_and_keeps_no_cause(self):
        # Hours before the runs below record their rows.
        hour = int(time.time()) // 3600 * 3600 - 10 * 3600
        cause = 'CAUSE-7f2c9a token=abc at https://api.x.com/2/users/me'

        def entry(t, message):
            return json.dumps({'__REALTIME_TIMESTAMP': str(t * 1_000_000), 'MESSAGE': message,
                               '_SYSTEMD_UNIT': 'glass-mainnet-faucet.service'})
        lines = [
            entry(hour + 1_500, 'faucet: listening on 127.0.0.1:8090'),
            # Many welcomes on one sigil, then a batch of one.
            entry(hour + 1_600, 'faucet: welcomed 24 on one sigil'),
            entry(hour + 1_700, 'faucet: welcomed 1 on one sigil'),
            entry(hour + 1_800, f'faucet: x login failed: {cause}'),
            entry(hour + 1_801, f'faucet: github login failed: {cause}'),
            # The names service's failures share the faucet's counter.
            entry(hour + 1_802, f'names: x login failed: {cause}'),
            entry(hour + 1_803, 'faucet: the x user info has no follower count at /data/public_metrics'),
            # Counted verified by the faucet: not a failure.
            entry(hour + 1_804, 'faucet: the x user info has no creation date at /data/created_at'),
            entry(hour + 1_805, f'faucet: 3 welcomes not paid: {cause}'),
            # Lines that are not a journal entry, or have no message.
            '{"__REALTIME_TIMESTAMP": "1797', '[1, 2]',
            json.dumps({'__REALTIME_TIMESTAMP': str((hour + 1_806) * 1_000_000), 'MESSAGE': 7}),
            # Nothing in the next hour; a non-UTF-8 message in the one after.
            json.dumps({'__REALTIME_TIMESTAMP': str((hour + 2 * 3600 + 5) * 1_000_000),
                        'MESSAGE': list(b'faucet: welcomed 2 on one sigil')}),
            entry(hour + 2 * 3600 + 6, 'faucet: welcomed 3 on one sigil\n'),
        ]
        self.state.mkdir(parents=True)
        journal = self.state / 'faucet.json'
        journal.write_text('\n'.join(lines) + '\n{"torn')
        result = self.run_monitor('--backfill', '--faucet-journal', str(journal))
        self.assertIn('3 hours', result.stderr)
        self.assertNotIn('CAUSE', result.stdout)
        rows = [json.loads(line) for line in result.stdout.splitlines()]

        def faucet(welcomes, sigils, github, x):
            return {'seconds': 3600, 'welcomes': welcomes, 'sigils': sigils, 'failed': {'github': github, 'x': x}}
        self.assertEqual(rows, [
            {'t': hour + 3600, 'backfilled': 'faucet', 'faucet': faucet(25, 2, 1, 3)},
            {'t': hour + 2 * 3600, 'backfilled': 'faucet', 'faucet': faucet(0, 0, 0, 0)},
            {'t': hour + 3 * 3600, 'backfilled': 'faucet', 'faucet': faucet(5, 2, 0, 0)}])
        # Merged before the first recorded row, once; the page and the CSV
        # carry the figures and nothing of a cause.
        self.run_monitor()
        history = self.state / 'history.jsonl'
        self.assertIn('merged 3 of 3 rows', self.run_monitor(
            '--backfill', '--faucet-journal', str(journal), '--merge', str(history)).stderr)
        self.assertIn('merged 0 of 3 rows', self.run_monitor(
            '--backfill', '--faucet-journal', str(journal), '--merge', str(history)).stderr)
        self.run_monitor()
        self.assertEqual([row.get('backfilled') for row in self.recorded()], ['faucet'] * 3 + [None, None])
        page = self.state / 'page'
        html = (page / 'index.html').read_text()
        metrics = (page / 'metrics.csv').read_text()
        self.assertNotIn('CAUSE', history.read_text() + html + metrics)
        self.assertIn('"welcome_sigils":[2,0,2', html)
        lines = metrics.splitlines()
        header = lines[0].split(',')
        first = dict(zip(header, lines[1].split(',')))
        self.assertEqual({key: first[key] for key in ('backfilled', 'faucet_welcomes', 'faucet_welcome_sigils',
                                                      'faucet_github_failed', 'faucet_x_failed',
                                                      'faucet_other_failed')},
                         {'backfilled': 'faucet', 'faucet_welcomes': '25', 'faucet_welcome_sigils': '2',
                          'faucet_github_failed': '1', 'faucet_x_failed': '3', 'faucet_other_failed': ''})
        self.assertEqual(dict(zip(header, lines[-1].split(',')))['faucet_welcomes'], '')
        # A journal without a single valid line gives nothing.
        journal.write_text('{"torn\n')
        self.assertEqual(self.run_monitor('--backfill', '--faucet-journal', str(journal)).stdout, '')
        self.run_monitor('--faucet-journal', str(journal), code=2)


class MainnetMonitorFiles(unittest.TestCase):
    def test_no_host_url_or_address_is_built_in(self):
        for path in [SCRIPT, *UNITS]:
            # Telegram's Bot API is the one fixed service, the same for
            # every operator.
            text = path.read_text().replace('"https://api.telegram.org"', '')
            for word in ['mempool.space', 'blockstream', 'mutinynet', 'shieldedcsv', '2.29.129.43',
                         '89.167.40.38', '://']:
                self.assertNotIn(word, text.lower(), f'{path.name} names {word}')
            self.assertIsNone(re.search(r'\b\d{1,3}(\.\d{1,3}){3}\b', text), path.name)
            self.assertIsNone(re.search(r'\b(bc1|tb1|bcrt1)[02-9ac-hj-np-z]{6,}', text), path.name)

    def test_unit_runs_keyless_with_both_environment_files(self):
        service = UNITS[0].read_text()
        for line in ['Type=oneshot', 'DynamicUser=yes', 'StateDirectory=glass-mainnet-monitor',
                     'EnvironmentFile=/etc/glass-mainnet-monitor/monitor.env',
                     'EnvironmentFile=/etc/glass-mainnet-monitor/webhook.env',
                     'ExecStart=/usr/bin/python3 /opt/glass-mainnet-monitor/mainnet-monitor.py',
                     'NoNewPrivileges=yes', 'ProtectSystem=strict',
                     'RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX']:
            self.assertIn(f'\n{line}\n', service)
        self.assertIn('\nOnUnitActiveSec=5min\n', UNITS[1].read_text())

    def test_example_names_every_setting_but_the_sink(self):
        # The sink's secrets go in webhook.env; MONITOR_TELEGRAM_API is for tests.
        sink = {'MONITOR_WEBHOOK_URL', 'MONITOR_TELEGRAM_BOT_TOKEN', 'MONITOR_TELEGRAM_CHAT_ID',
                'MONITOR_TELEGRAM_TOPIC_ID'}
        read = set(re.findall(r'"(MONITOR_[A-Z_]+)"', SCRIPT.read_text()))
        example = (MONITOR / 'monitor.env.example').read_text()
        listed = set(re.findall(r'(?m)^(MONITOR_[A-Z_]+)=', example))
        self.assertEqual(read - sink - {'MONITOR_TELEGRAM_API', 'MONITOR_STATE_DIR'}, listed)
        for setting in sink:
            self.assertNotIn(f'{setting}=', example)



def load_monitor():
    spec = importlib.util.spec_from_file_location('mainnet_monitor', SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class MetricsPage(unittest.TestCase):
    """The history's derivations and the page, from the script's own
    functions."""

    @classmethod
    def setUpClass(cls):
        cls.monitor = load_monitor()

    def build(self, rows, fine_from=0):
        data = self.monitor.PageData(fine_from)
        for row in rows:
            data.add(row)
        return data.data(rows[-1]['t'])

    def hourly(self, data, key):
        return dict(zip(data['hourly']['t'], data['hourly'][key]))

    def test_spend_and_funding_follow_the_digest_rule(self):
        hour = 1_797_001_200 - 1_797_001_200 % 3600
        balances = [1_000_000, 990_000, 990_500, 1_100_500, 1_090_500]
        rows = [{'t': hour + 300 * i, 'balance': balance} for i, balance in enumerate(balances)]
        # A row without a balance (bitcoind not current) breaks nothing.
        rows.insert(2, {'t': rows[1]['t'] + 1})
        data = self.build(rows)
        # 10,000 spent, 500 given back, 110,000 funded, 10,000 spent.
        self.assertEqual(self.hourly(data, 'spent')[hour], 19_500)
        self.assertEqual(self.hourly(data, 'funded')[hour], 110_000)
        # A back-filled digest gives its period's spend itself; the balance
        # difference across it is not counted again.
        later = rows[-1]['t'] + 7200
        rows += [{'t': later, 'balance': 1_000_000, 'backfilled': 'digest',
                  'digest': {'seconds': 3600, 'spent': 4_000, 'funded': 0}},
                 {'t': later + 300, 'balance': 999_000}]
        data = self.build(rows)
        spent = self.hourly(data, 'spent')
        self.assertEqual(spent[(later - 1800) // 3600 * 3600], 4_000)
        self.assertEqual(spent[(later + 300) // 3600 * 3600], 1_000)

    def test_sign_ins_are_counted_as_the_check_counts_them(self):
        t = 1_797_000_000 - 1_797_000_000 % 3600

        def row(offset, since, verified, failed):
            return {'t': t + offset, 'sign_ins': {'since': since, 'providers': {'x': [verified, failed, 0]}}}
        rows = [row(0, 100, 10, 1), row(300, 100, 12, 2),
                # Restarted after the last reading: every count is new.
                row(600, t + 400, 1, 1),
                # A since before the last reading, or a counter that went
                # down: the interval is left out.
                row(900, 50, 40, 40), row(1200, 50, 30, 41), row(1500, 50, 31, 41)]
        data = self.build(rows)
        x = data['hourly']['providers']['x']
        self.assertEqual(x['label'], 'X')
        self.assertEqual((x['verified'][0], x['failed'][0], x['denied'][0], x['inactive'][0]), (2 + 1 + 1, 1 + 1, 0, None))
        # Back-filled digests give their period's counts.
        rows.append({'t': t + 7200, 'backfilled': 'digest',
                     'digest': {'seconds': 3600, 'spent': 0, 'sign_ins': {'x': [5, 1, 2, 3]}}})
        x = self.build(rows)['hourly']['providers']['x']
        self.assertEqual([x[key][1] for key in ('verified', 'failed', 'denied', 'inactive')], [5, 1, 2, 3])

    def test_welcomes_and_failed_sign_ins_take_one_source_an_hour(self):
        h = [1_797_001_200 - 1_797_001_200 % 3600 + 3600 * i for i in range(6)]

        def faucet(hour, welcomes, sigils, x):
            return {'t': hour + 3600, 'backfilled': 'faucet',
                    'faucet': {'seconds': 3600, 'welcomes': welcomes, 'sigils': sigils,
                               'failed': {'github': 0, 'x': x}}}

        def digest(t, welcomes, sign_ins):
            return {'t': t, 'backfilled': 'digest', 'welcomes': welcomes,
                    'digest': {'seconds': 3600, 'spent': 0, 'sign_ins': sign_ins}}

        def recorded(t, welcomes, x):
            return {'t': t, 'welcomed': welcomes * 2, 'welcome_amount': 2,
                    'sign_ins': {'since': h[0], 'providers': {'x': [0, x, 0, 0]}}}
        rows = [
            # Digests' totals grow 10 -> 15 -> 17, across hours the journal
            # gives: that growth is the journal's to count.
            digest(h[0] + 1800, 10, {'x': [1, 1, 0]}),
            digest(h[1] + 1800, 15, {'github': [1, 0, 0]}),
            faucet(h[1], 4, 3, 2),
            digest(h[2] + 1800, 17, {}),
            faucet(h[2], 2, 1, 0),
            # The first recorded runs: 17 -> 20 touches journal hour 2, so
            # it is left out; 20 -> 23 is the recorded runs' own.
            recorded(h[3] + 600, 20, 0), recorded(h[3] + 900, 22, 1), recorded(h[3] + 1200, 23, 3),
            # A journal hour recorded runs touch is theirs, not the journal's.
            faucet(h[3], 9, 4, 5),
            recorded(h[4] + 300, 24, 3),
            # A new network: the total goes down, which counts nothing.
            recorded(h[5] + 300, 2, 3),
        ]
        data = self.build(rows)
        hourly = data['hourly']
        self.assertEqual(hourly['t'], h)
        self.assertEqual(hourly['welcomes'], [None, 4, 2, 3, 1, None])
        self.assertEqual(hourly['welcome_sigils'], [None, 3, 1, 4, None, None],
                         'known from the journal alone, blank elsewhere')
        # Welcomes in all come from the totals alone.
        self.assertEqual([v for v in data['levels']['welcomes'] if v is not None], [10, 15, 17, 20, 22, 23, 24, 2])
        x, github = hourly['providers']['x'], hourly['providers']['github']
        # Hour 0: the digest's; hour 1: the journal's failures alone (the
        # digest of hour 0 does not touch it for X); hour 3: the recorded
        # runs', not the journal's 5.
        self.assertEqual(x['failed'][:4], [1, 2, 0, 3])
        self.assertEqual(x['verified'][:4], [1, None, None, 0])
        self.assertEqual(x['denied'][1:3], [None, None])
        # The GitHub digest touches hours 0 and 1: its counts stand there.
        self.assertEqual(github['verified'][:3], [None, 1, None])
        self.assertEqual(github['failed'][:4], [None, 0, 0, 0])
        for series in [hourly['welcomes'], hourly['welcome_sigils'], *[p[f] for p in (x, github) for f in
                                                                       self.monitor.SIGN_IN_FIELDS]]:
            self.assertTrue(all(v is None or v >= 0 for v in series))
        # Two rows for one journal hour (merging keeps one of a time) count once.
        self.assertEqual(self.build([faucet(h[1], 4, 3, 2), faucet(h[1], 9, 9, 9)])['hourly']['welcomes'], [4])

    def test_old_rows_become_one_point_an_hour_and_the_page_is_safe(self):
        hour = 1_797_001_200 - 1_797_001_200 % 3600
        rows = [{'t': hour + 300 * i, 'shielded_blocks': i,
                 'checks': {'bitcoind': 'ok' if i != 3 else '</script><b>failed</b>', 'balance': 'skip'}}
                for i in range(24)]
        data = self.build(rows, fine_from=hour + 3600)
        self.assertEqual(data['levels']['t'][:2], [hour, hour + 3600])
        self.assertEqual(data['levels']['shielded_blocks'][0], 11, 'the hour\'s last reading')
        self.assertEqual(len(data['levels']['t']), 13)
        self.assertEqual(data['health']['codes']['bitcoind'][0], 'f', 'the hour failed once')
        self.assertEqual(data['health']['codes']['balance'], 's' * 13)
        self.assertEqual(self.hourly(data, 'blocks'), {hour: 11, hour + 3600: 12})
        html = self.monitor.page_html(data)
        self.assertNotIn('</script><b>', html)
        self.assertEqual(html.count('</script>'), 2)
        # Nothing is loaded from anywhere: no external script, style, font or image.
        self.assertIsNone(re.search(r'<(?:script|link|img|iframe)[^>]*\b(?:src|href)=', html))
        self.assertNotIn('url(', html)
        self.assertNotIn('@import', html)
        self.assertNotIn('fetch(', html)

    def test_wallet_counts_keep_every_day_then_the_newest_two(self):
        wallets = {f'2026-12-{day}': {'wallet_created': day} for day in range(10, 20)}
        observed = {'wallets': wallets}
        first = self.monitor.history_row(1_797_000_000, {}, observed)
        self.assertEqual(first['wallets'], wallets)
        second = self.monitor.history_row(1_797_000_300, {}, observed, first)
        self.assertEqual(sorted(second['wallets']), ['2026-12-18', '2026-12-19'])
        # A new UTC day, or a row before without them, carries every day again.
        third = self.monitor.history_row(1_797_000_300 + 86400, {}, observed, second)
        self.assertEqual(third['wallets'], wallets)
        self.assertEqual(self.monitor.history_row(1_797_000_600, {}, observed, {'t': 1_797_000_300})['wallets'],
                         wallets)
        data = self.build([second, {'t': 1_797_000_400, 'wallets': {'2026-12-19': {'wallet_created': 50}}}])
        self.assertEqual(data['wallets']['wallet_created'], [18, 50])

    def test_recorded_failures_name_no_alert_threshold(self):
        strip = self.monitor.without_threshold
        caps = strip('the wallet server refused 34 welcome requests at their per-client caps in the hour '
                     '09:00-10:00 UTC (140 requests, 61 new welcomes; alert at 20): some address keeps asking.')
        self.assertEqual(caps, 'the wallet server refused 34 welcome requests at their per-client caps in the '
                               'hour 09:00-10:00 UTC (140 requests, 61 new welcomes): some address keeps asking.')
        network = strip('62% of the 140 welcome requests came from one network (an IPv4 /24 or IPv6 /48; '
                        'alert at 50% of 30 or more), with 61 new welcomes')
        self.assertEqual(network, '62% of the 140 welcome requests came from one network (an IPv4 /24 or '
                                  'IPv6 /48), with 61 new welcomes')
        rate = strip('the faucet paid 75 new welcomes in the last 60 min (alert at 60 in an hour): more than usual')
        self.assertEqual(rate, 'the faucet paid 75 new welcomes in the last 60 min: more than usual')
        self.assertEqual(strip('explorer unreachable: HTTP 502'), 'explorer unreachable: HTTP 502')
        row = self.monitor.history_row(1_797_000_000, {'welcome caps': caps.replace('welcomes)', 'welcomes; alert at 20)')},
                                       {})
        self.assertNotIn('alert at', row['checks']['welcome caps'])

    def test_csv_columns_are_stable_and_rows_partial(self):
        monitor = self.monitor
        row = {'t': 1_797_000_000, 'backfilled': 'digest', 'welcomes': 7, 'balance': 5,
               'sign_ins': {'since': 1_796_990_000, 'providers': {'github': [1, 2, 3], 'x': [4, 5, 6, 7],
                                                                  'gitlab': [1, 0, 0]}},
               'digest': {'seconds': 3600, 'spent': 9}, 'checks': {'b': 'ok', 'a': 'boom', 'c': 'boom'}}
        fields = dict(zip(monitor.CSV_COLUMNS, monitor.csv_fields(row, {'wallet_created': 3})))
        self.assertEqual(len(monitor.csv_fields(row, None)), len(monitor.CSV_COLUMNS))
        self.assertEqual(fields['time'], '2026-12-11T14:40:00Z')
        self.assertEqual((fields['balance'], fields['tip'], fields['welcomes']), (5, '', 7))
        self.assertEqual((fields['github_inactive'], fields['x_inactive']), ('', 7))
        self.assertEqual(fields['other_sign_ins'], 'gitlab:1/0/0')
        self.assertEqual((fields['digest_spent'], fields['wallet_created'], fields['backup_restored']), (9, 3, ''))
        self.assertEqual((fields['failing'], fields['failing_checks']), (2, 'a;c'))
        self.assertEqual({key: fields[key] for key in fields if key.startswith('faucet_')},
                         dict.fromkeys(('faucet_welcomes', 'faucet_welcome_sigils', 'faucet_github_failed',
                                        'faucet_x_failed', 'faucet_other_failed'), ''))
        # A faucet-journal row: its hour's figures after the digest's columns.
        columns = list(monitor.CSV_COLUMNS)
        self.assertEqual(columns[columns.index('digest_sign_ins') + 1:columns.index('wallet_day')],
                         ['faucet_welcomes', 'faucet_welcome_sigils', 'faucet_github_failed', 'faucet_x_failed',
                          'faucet_other_failed'])
        row = {'t': 1_797_000_000, 'backfilled': 'faucet', 'faucet': {
            'seconds': 3600, 'welcomes': 24, 'sigils': 7, 'failed': {'github': 0, 'x': 2, 'gitlab': 1}}}
        fields = dict(zip(monitor.CSV_COLUMNS, monitor.csv_fields(row, None)))
        self.assertEqual([fields[key] for key in columns if key.startswith('faucet_')], [24, 7, 0, 2, 'gitlab:1'])
        self.assertEqual((fields['welcomes'], fields['x_failed'], fields['digest_seconds']), ('', '', ''))

    @unittest.skipUnless(shutil.which('node'), 'Node.js is not installed')
    def test_the_page_script_runs_with_a_minimal_dom(self):
        hour = 1_797_001_200 - 1_797_001_200 % 3600
        rows = [{'t': hour + 300 * i, 'balance': 1_000_000 - i * 100, 'shielded_blocks': i, 'open': i % 3,
                 'welcomed': i * 2, 'welcome_amount': 2,
                 'sign_ins': {'since': 5, 'providers': {'x': [i, 0, 0, 0]}},
                 'admission': {'hour': hour, 'since': hour - 3600, 'requests': 3, 'welcomed': 1, 'refused': 0,
                               'challenged': 1, 'top_network_share': 0.5},
                 'wallets': {'2026-12-19': {'wallet_created': i}},
                 'checks': {'bitcoind': 'ok' if i % 5 else 'down'}} for i in range(30)]
        # A back-filled faucet-journal hour before them draws the welcome sigils.
        rows.insert(0, {'t': hour, 'backfilled': 'faucet', 'faucet': {
            'seconds': 3600, 'welcomes': 3, 'sigils': 2, 'failed': {'github': 1, 'x': 0}}})
        html = self.monitor.page_html(self.build(rows))
        script = html.split('<script>', 1)[1].split('</script>', 1)[0]
        blob = html.split('id="data">', 1)[1].split('</script>', 1)[0]
        stub = DOM_STUB.replace('BLOB', json.dumps(blob))
        result = subprocess.run(['node', '-e', stub + script + '\nconsole.log("svg " + count());'],
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(result.stdout, r'svg [1-9]')

    def test_publish_copies_regular_files_and_refuses_anything_else(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source, served = root / 'page', root / 'served'

            def publish(directory=source, code=0):
                result = subprocess.run([sys.executable, str(PUBLISH), str(directory), str(served)],
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual([path.name for path in served.iterdir() if path.name.startswith('.')], [])
                return result.stderr

            publish()  # no page rendered yet
            self.assertEqual(list(served.iterdir()), [])
            self.assertEqual(served.stat().st_mode & 0o777, 0o755)
            source.mkdir()
            (source / 'index.html').write_text('<p>page</p>')
            secret = root / 'secret'
            secret.write_text('root only')
            (source / 'metrics.csv').symlink_to(secret)
            self.assertIn('metrics.csv: not opened', publish(code=1))
            self.assertEqual((served / 'index.html').read_text(), '<p>page</p>')
            self.assertEqual((served / 'index.html').stat().st_mode & 0o777, 0o644)
            self.assertFalse((served / 'metrics.csv').exists())
            (source / 'metrics.csv').unlink()
            (source / 'metrics.csv').write_text('time,t\n')
            (source / 'index.html').write_text('<p>newer</p>')
            publish()
            self.assertEqual((served / 'index.html').read_text(), '<p>newer</p>')
            self.assertEqual((served / 'metrics.csv').read_text(), 'time,t\n')
            # A pipe, a file too large and a linked page directory are refused.
            (source / 'metrics.csv').unlink()
            os.mkfifo(source / 'metrics.csv')
            self.assertIn('metrics.csv: not a regular file', publish(code=1))
            (source / 'metrics.csv').unlink()
            with open(source / 'metrics.csv', 'wb') as file:
                file.truncate(32 * 1024 * 1024 + 1)
            self.assertIn('larger than', publish(code=1))
            self.assertEqual((served / 'metrics.csv').read_text(), 'time,t\n', 'the last good copy stays')
            link = root / 'link'
            link.symlink_to(source)
            self.assertIn('not a directory to publish from', publish(link, code=1))



# Enough of a DOM for the page's script to run under Node: it records the
# markup each element is given.
DOM_STUB = r'''
let made = [];
function element(tag) {
  const el = {tag, children: [], style: {}, attributes: {}, clientWidth: 600, offsetWidth: 100, hidden: false,
    textContent: "", _html: "",
    set innerHTML(v) { this._html = v; }, get innerHTML() { return this._html; },
    appendChild(c) { this.children.push(c); return c; }, append(...c) { this.children.push(...c); },
    setAttribute(k, v) { this.attributes[k] = v; }, querySelectorAll() { return []; },
    querySelector() { return element("x"); }, remove() {},
    getBoundingClientRect() { return {left: 0, width: 600}; },
    get lastChild() { return element("div"); }, get firstChild() { return element("svg"); }};
  made.push(el);
  return el;
}
const nodes = {data: Object.assign(element("script"), {textContent: BLOB})};
globalThis.document = {getElementById: id => nodes[id] || (nodes[id] = element(id)), createElement: element};
globalThis.window = {addEventListener() {}};
function count() { return made.filter(el => el._html.includes("<svg")).length; }
'''


if __name__ == '__main__':
    unittest.main()
