"""The answer the mainnet and staging sites give while a service is restarting.

The static checks always run. The live checks run the rendered sites in a
real, offline Caddy on localhost and are skipped unless a Caddy binary is
available (CADDY_BIN, else `caddy` on PATH). No service listens behind them,
except a stand-in for the app that answers 503 itself.
"""
import http.client
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest

from deploy_test_support import ROOT

MAINNET = ROOT / 'deploy/mainnet'
STAGING = ROOT / 'deploy/staging'
CADDY = os.environ.get('CADDY_BIN') or shutil.which('caddy')
ENV = {
    'MAINNET_WALLET_HOST': 'wallet.test',
    'MAINNET_FAUCET_HOST': 'faucet.test',
    'MAINNET_GITHUB_CLIENT_ID': 'public-github',
    'MAINNET_MONITOR_SOURCE_IPS': '192.0.2.7',
    'MAINNET_X_CLIENT_ID': 'public-x',
    'MAINNET_SCAN_START_HEIGHT': '880000',
    'MAINNET_VALIDATOR_SERVICE_KEY': 'b0' * 49,
}
BODY = {'maintenance': 'restart', 'retry_after': 60}


def render(withdrawals):
    with tempfile.TemporaryDirectory() as temporary:
        out = Path(temporary)
        shutil.copyfile(ROOT / 'web/client/network.json', out / 'network.json')
        subprocess.run([sys.executable, MAINNET / 'render.py', out, out / 'network.json', 'ae03bf1'], check=True,
                       env={**os.environ, **ENV, 'MAINNET_WITHDRAWALS': withdrawals}, capture_output=True)
        return (out / 'site.caddy').read_text()


def staging():
    """The staging site as its workflow builds it."""
    with tempfile.TemporaryDirectory() as temporary:
        site = Path(temporary) / 'site.caddy'
        site.write_text((STAGING / 'site.caddy').read_text().replace('DEPLOY_HOST {', 'wallet.test {')
                        .replace('FAUCET_HOST {', 'faucet.test {'))
        subprocess.run([sys.executable, ROOT / 'deploy/cloudflare_site.py', site], check=True, capture_output=True)
        return site.read_text()


def blocks(site):
    """Each site block's address and body, braces balanced."""
    found = {}
    for match in re.finditer(r'(?m)^([a-z][a-z.]*) \{$', site):
        depth, at = 1, match.end()
        while depth:
            depth += {'{': 1, '}': -1}.get(site[at], 0)
            at += 1
        found[match[1]] = site[match.end():at]
    return found


class RestartingSite(unittest.TestCase):
    def sites(self):
        return {'deferred': render('deferred'), 'providers': render('providers'), 'staging': staging()}

    def test_every_site_block_answers_restarts(self):
        for name, site in self.sites().items():
            with self.subTest(site=name):
                snippet = 'glass-staging-restarting' if name == 'staging' else 'glass-mainnet-restarting'
                self.assertEqual(site.count(f'({snippet}) {{'), 1)
                found = blocks(site)
                self.assertEqual(set(found), {'wallet.test', 'faucet.test'})
                for body in found.values():
                    self.assertTrue(body.startswith(f'\n\timport {snippet}\n'))

    def test_only_caddys_own_upstream_failures_get_the_answer(self):
        for name, site in self.sites().items():
            with self.subTest(site=name):
                self.assertEqual(site.count('handle_errors {'), 1)
                self.assertIn('@restarting expression `{err.status_code} in [502, 503, 504]`', site)
                self.assertIn('header Retry-After 60\n', site)
                self.assertIn('header x-maintenance restart\n', site)
                self.assertIn('header Cache-Control no-store\n', site)
                self.assertIn('header Access-Control-Expose-Headers "Retry-After, x-maintenance"\n', site)
                self.assertIn('respond `' + json.dumps(BODY, separators=(',', ':')) + '` 503', site)

    def test_the_deferred_site_keeps_its_own_answers_and_mode_line(self):
        site = render('deferred')
        self.assertTrue(site.startswith('# withdrawals=deferred\n'))
        self.assertIn('@deferred path /bridge /bridge/* /lightning /lightning/*', site)
        self.assertNotRegex(site, r':(9560|9561|9575)')

    def test_the_public_site_never_reads_as_the_maintenance_include(self):
        # The installer's tests tell the operator's include (`respond
        # "Maintenance" 503`) from the public site by that word.
        for name, site in self.sites().items():
            with self.subTest(site=name):
                self.assertNotIn('Maintenance', site)


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


class SelfUnavailable(http.server.BaseHTTPRequestHandler):
    """A service that answers 503 itself, as the app does when its faucet is off."""
    def do_GET(self):
        body = b'{"error":"unavailable"}'
        self.send_response(503)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class Holding(SelfUnavailable):
    """A service that answers /hold only once released."""
    def do_GET(self):
        if self.path == '/hold':
            self.server.held.release()
            self.server.released.wait(20)
        super().do_GET()


class FloodProtection(unittest.TestCase):
    def test_the_drop_in_restarts_and_bounds_caddy(self):
        lines = [line for line in (MAINNET / 'caddy-guard.conf').read_text().splitlines()
                 if line and not line.startswith('#')]
        self.assertEqual(lines, ['[Unit]', 'StartLimitIntervalSec=0', '[Service]', 'Restart=on-failure',
                                 'RestartSec=2s', 'MemoryMax=8G', 'MemorySwapMax=0', 'OOMScoreAdjust=500',
                                 'Environment=GOMEMLIMIT=6GiB'])

    def test_the_global_options_are_one_block(self):
        lines = [line.strip() for line in (MAINNET / 'global.caddy').read_text().splitlines()
                 if not line.startswith('#')]
        self.assertEqual(lines, ['{', 'servers {', 'protocols h1', 'max_header_size 16kb', 'timeouts {',
                                 'read_header 10s', 'read_body 2m', 'write_idle 15s', 'idle 60s', '}', '}', '}'])

    @unittest.skipUnless(CADDY, 'needs a Caddy binary (CADDY_BIN)')
    def test_caddy_loads_the_host_layout_and_the_staged_pair(self):
        maintenance = 'wallet.test, faucet.test {\n\trespond "Maintenance" 503\n}\n'
        for name, site in (('deferred', render('deferred')), ('providers', render('providers')),
                           ('maintenance', maintenance)):
            with self.subTest(site=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                conf = root / 'conf.d'
                conf.mkdir()
                shutil.copy(MAINNET / 'global.caddy', conf / '00-glass-mainnet-global.caddy')
                (conf / 'glass-mainnet.caddy').write_text(site)
                (root / 'Caddyfile').write_text(f'import {conf}/*.caddy\n')
                # As the installer checks the staged pair.
                (root / 'pair').write_text(f'import {conf}/00-glass-mainnet-global.caddy\n'
                                           f'import {conf}/glass-mainnet.caddy\n')
                env = dict(os.environ, HOME=temporary, XDG_DATA_HOME=temporary, XDG_CONFIG_HOME=temporary)
                for file in ('Caddyfile', 'pair'):
                    def caddy(command):
                        result = subprocess.run([CADDY, command, '--adapter', 'caddyfile', '--config', root / file],
                                                env=env, capture_output=True, text=True)
                        self.assertEqual(result.returncode, 0, result.stderr)
                        return result.stdout
                    caddy('validate')
                    servers = json.loads(caddy('adapt'))['apps']['http']['servers']
                    self.assertTrue(servers)
                    for server in servers.values():
                        self.assertEqual(server['protocols'], ['h1'])
                        self.assertEqual(server['max_header_bytes'], 16000)
                        self.assertEqual({key: server[key] // 10**9 for key in server if 'timeout' in key},
                                         {'read_header_timeout': 10, 'read_timeout': 120, 'write_idle_timeout': 15,
                                          'idle_timeout': 60})


class CaddySite(unittest.TestCase):
    """Serves a rendered site from a real Caddy on localhost, with `handler`
    behind the upstream ports `ports` matches (the app's by default). Over
    plain HTTP, or with `tls` as on a host: the site unchanged, its
    certificates from Caddy's automatic HTTPS (a local CA in place of the
    public one) and `http_port` answering plain HTTP."""
    tls = False

    def serve(self, site, handler=SelfUnavailable, ports='9550', tls=False):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        app = self.app = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
        threading.Thread(target=app.serve_forever, daemon=True).start()
        self.addCleanup(app.server_close)
        self.addCleanup(app.shutdown)
        self.port, self.tls = free_port(), tls
        if tls:
            self.http_port = free_port()
            https = (f'\thttp_port {self.http_port}\n\thttps_port {self.port}\n'
                     '\tlocal_certs\n\tskip_install_trust\n')
        else:
            https = '\tauto_https off\n'
            site = re.sub(r'(?m)^(wallet|faucet)\.test \{$', rf'http://\1.test:{self.port} {{', site)
            # Caddy refuses TLS settings on a plain HTTP listener.
            site = re.sub(r'(?m)^\timport glass-\w+-origin-pull\n', '', site)
        # The stand-in takes the given ports only.
        site = re.sub(rf'127\.0\.0\.[13]:(?:{ports})\b', f'127.0.0.1:{app.server_address[1]}', site)
        (root / 'site.caddy').write_text(site)
        (root / 'Caddyfile').write_text(
            f'{{\n\tadmin off\n{https}\tpersist_config off\n'
            f'\tstorage file_system {root}/storage\n}}\nimport {root}/site.caddy\n')
        with open(root / 'log', 'ab') as log:
            caddy = subprocess.Popen([CADDY, 'run', '--config', str(root / 'Caddyfile')], stdout=subprocess.DEVNULL,
                                     stderr=log, env=dict(os.environ, HOME=str(root), XDG_DATA_HOME=str(root),
                                                          XDG_CONFIG_HOME=str(root)))
        self.addCleanup(lambda: (caddy.terminate(), caddy.wait(10)))
        deadline = time.monotonic() + 30
        while True:
            try:
                self.ask('wallet.test', '/monitor/other')
                break
            except OSError:
                self.assertIsNone(caddy.poll(), (root / 'log').read_text())
                self.assertLess(time.monotonic(), deadline, 'Caddy did not start')
                time.sleep(0.2)

    def ask(self, host, path, method='GET', certificate=None, server_name=None, plain=False, **headers):
        """One request: over TLS when served so, presenting `certificate`
        (certificate and key files) if given, unless `plain`."""
        port = self.http_port if plain else self.port
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=20)
        try:
            if self.tls and not plain:
                context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                context.check_hostname, context.verify_mode = False, ssl.CERT_NONE
                if certificate:
                    context.load_cert_chain(*certificate)
                connection.connect()
                connection.sock = context.wrap_socket(connection.sock, server_hostname=server_name or host)
            connection.request(method, path, headers={'Host': host, **headers})
            response = connection.getresponse()
            return response.status, {k.lower(): v for k, v in response.getheaders()}, response.read().decode()
        finally:
            connection.close()


@unittest.skipUnless(CADDY, 'needs a Caddy binary (CADDY_BIN)')
class RestartingWithCaddy(CaddySite):
    def assert_restarting(self, host, path):
        status, headers, body = self.ask(host, path, Accept='application/json', Origin='https://elsewhere.test')
        self.assertEqual(status, 503, body)
        self.assertEqual(headers['x-maintenance'], 'restart')
        self.assertEqual(headers['retry-after'], '60')
        self.assertEqual(headers['cache-control'], 'no-store')
        self.assertEqual(headers['access-control-allow-origin'], '*')
        self.assertEqual(headers['access-control-expose-headers'], 'Retry-After, x-maintenance')
        self.assertEqual(headers['content-type'], 'application/json')
        self.assertEqual(json.loads(body), BODY)

    def assert_own_answer(self, host, path, status, body=None):
        answered, headers, text = self.ask(host, path)
        self.assertEqual(answered, status, text)
        self.assertNotIn('x-maintenance', headers)
        if body is not None:
            self.assertEqual(text, body)

    def test_the_deferred_site(self):
        self.serve(render('deferred'))
        for path in ('/publisher/status', '/vrpc/health', '/courier/health', '/explorer-api/health',
                     '/faucet/status', '/validator/health', '/archive/health'):
            with self.subTest(path=path):
                self.assert_restarting('wallet.test', path)
        self.assert_restarting('faucet.test', '/faucet/status')
        # A navigation gets a page that says so and reloads by itself.
        status, headers, page = self.ask('wallet.test', '/explorer-api/', Accept='text/html,application/xhtml+xml,*/*;q=0.8')
        self.assertEqual((status, headers['x-maintenance']), (503, 'restart'))
        self.assertEqual(headers['content-type'], 'text/html; charset=utf-8')
        self.assertIn('<title>Back in a minute</title>', page)
        # By script: a refresh to an address with a fragment (a pay link, the
        # faucet page opened from a wallet) moves to the fragment and loads
        # nothing. The refresh is left for a browser without scripts.
        self.assertIn('<script>setTimeout(location.reload.bind(location), 20000)</script>', page)
        self.assertIn('<noscript><meta http-equiv="refresh" content="20"></noscript>', page)
        self.assertNotIn('test', page)
        # A preflight is allowed, so another origin reads the answer itself.
        status, headers, _ = self.ask('wallet.test', '/courier/backup', 'OPTIONS', Origin='https://elsewhere.test',
                                      **{'Access-Control-Request-Method': 'PUT',
                                         'Access-Control-Request-Headers': 'authorization,content-type'})
        self.assertEqual(status, 204)
        self.assertEqual(headers['access-control-allow-origin'], '*')
        self.assertEqual(headers['access-control-allow-methods'], '*')
        self.assertEqual(headers['access-control-allow-headers'], 'Authorization, *')
        self.assertNotIn('x-maintenance', headers)
        # Deliberate answers pass unchanged: the deferred payout routes, a
        # service's own 503, and the routes that are not found.
        self.assert_own_answer('wallet.test', '/lightning/status', 503, '')
        self.assert_own_answer('wallet.test', '/bridge/claims', 503, '')
        self.assert_own_answer('wallet.test', '/bridge/status', 200, '{"withdrawals":"deferred"}')
        self.assert_own_answer('wallet.test', '/', 503, '{"error":"unavailable"}')
        self.assert_own_answer('faucet.test', '/assets/app.js', 503, '{"error":"unavailable"}')
        self.assert_own_answer('wallet.test', '/monitor/other', 404, 'Not found')
        self.assert_own_answer('faucet.test', '/publisher/status', 404, 'Not found')

    def test_a_service_at_its_cap_gets_the_answer(self):
        # Two requests in place of 300, counted over both origins.
        self.serve(render('deferred').replace('unhealthy_request_count 300', 'unhealthy_request_count 2'), Holding)
        self.app.held, self.app.released = threading.Semaphore(0), threading.Event()
        self.addCleanup(self.app.released.set)
        held = [threading.Thread(target=self.ask, args=('wallet.test', '/hold')) for _ in range(2)]
        for thread in held:
            thread.start()
            self.assertTrue(self.app.held.acquire(timeout=20))
        self.assert_restarting('wallet.test', '/')
        self.assert_restarting('faucet.test', '/assets/app.js')
        self.app.released.set()
        for thread in held:
            thread.join(20)
        self.assert_own_answer('wallet.test', '/', 503, '{"error":"unavailable"}')

    def test_the_provider_site(self):
        self.serve(render('providers'))
        for path in ('/bridge/status', '/bridge/claims', '/lightning/fee-quote', '/publisher/status'):
            with self.subTest(path=path):
                self.assert_restarting('wallet.test', path)

    def test_the_staging_site(self):
        self.serve(staging())
        for host, path in (('wallet.test', '/publisher/status'), ('wallet.test', '/bridge/status'),
                           ('faucet.test', '/faucet/status')):
            with self.subTest(host=host, path=path):
                self.assert_restarting(host, path)
        self.assert_own_answer('wallet.test', '/', 503, '{"error":"unavailable"}')
        self.assert_own_answer('faucet.test', '/elsewhere', 404, 'Not found')
        # The bridge's internal route is not proxied, however it is spelled;
        # the wallets' own token routes are.
        for path in ('/bridge/tokens/spend', '/bridge/tokens/spend/', '/bridge/tokens/spend/x', '/bridge/tokens/spend?x',
                     '/bridge//tokens/spend', '/bridge/tokens%2Fspend', '/bridge/tokens/sp%65nd'):
            with self.subTest(path=path):
                self.assert_own_answer('wallet.test', path, 404, 'Not found')
        self.assertEqual(self.ask('wallet.test', '/bridge/tokens/spend', 'POST')[0], 404)
        for path in ('/bridge/tokens', '/bridge/tokens/check'):
            self.assert_restarting('wallet.test', path)


if __name__ == '__main__':
    unittest.main()
