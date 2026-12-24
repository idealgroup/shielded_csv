"""The address the mainnet and staging sites hand their upstreams behind
Cloudflare (deploy/cloudflare_site.py).

The static checks always run. The live checks run the sites in a real,
offline Caddy, as test_restarting_caddy.py does, and are skipped without one
or without the `openssl` command, which makes the client certificates.
"""
import base64
import http.server
import json
from pathlib import Path
import re
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest

from deploy_test_support import ROOT
import test_restarting_caddy as caddy

PATTERN = re.compile(r'(?m)(?<=vars_regexp \{http\.request\.remote\.host\} )\S+$')
CA = ROOT / 'deploy/mainnet/cloudflare-origin-ca.pem'
TRUSTED = re.compile(r'(?m)(?<=^\t\t\t\ttrust_der ).+$')
CERTIFICATE = 'not vars {http.request.tls.client.certificate_der_base64} ""\n'
# Replacing the CA takes a deploy to both hosts and a new client certificate
# in Cloudflare's dashboard, so its expiry fails these tests a year ahead.
CA_NOTICE = 365 * 24 * 3600
OPENSSL = shutil.which('openssl')
PROXY = re.compile(r'(?m)^\t*reverse_proxy\b.*$')
PAIR = re.compile(r'(?m)^(\t*)reverse_proxy @glass_cloudflare (127\.0\.0\.1:\d+) \{\n'
                  r'\1\theader_up X-Forwarded-For \{http\.request\.header\.CF-Connecting-IP\}\n'
                  r'\1\}\n'
                  r'\1reverse_proxy \2$')


def openssl(*args):
    return subprocess.run([OPENSSL, *map(str, args)], check=True, capture_output=True, text=True).stdout


class Authority:
    """A throwaway CA in `root`, and the certificates it signs."""
    def __init__(self, root, name):
        self.root = root / name
        self.root.mkdir()
        self.config = self.root / 'openssl.cnf'
        self.config.write_text(f'''[req]
distinguished_name = dn
prompt = no
[dn]
CN = {name}
[authority]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
[client]
basicConstraints = CA:FALSE
keyUsage = digitalSignature
extendedKeyUsage = clientAuth
[ca]
default_ca = signer
[signer]
database = {self.root}/index
new_certs_dir = {self.root}
default_md = sha256
serial = {self.root}/serial
policy = any
[any]
commonName = supplied
''')
        (self.root / 'index').write_text('')
        self.count = 0
        self.certificate, self.key = self.issue('ca', '20200101000000Z', '20491231000000Z')

    def issue(self, kind, start, end):
        """A CA or client certificate valid from `start` to `end`: its files."""
        self.count += 1
        path, key, request = (self.root / f'{self.count}{suffix}' for suffix in ('.crt', '.key', '.csr'))
        openssl('req', '-new', '-newkey', 'rsa:2048', '-nodes', '-config', self.config, '-keyout', key, '-out', request)
        (self.root / 'serial').write_text(f'{self.count:02X}\n')
        signer = (['-selfsign', '-keyfile', key, '-extensions', 'authority'] if kind == 'ca' else
                  ['-cert', self.certificate, '-keyfile', self.key, '-extensions', 'client'])
        (self.root / 'index').write_text('')  # the same name again
        openssl('ca', '-batch', '-notext', '-config', self.config,
                '-startdate', start, '-enddate', end, '-in', request, '-out', path, *signer)
        return path, key

    def der(self):
        return base64.b64encode(ssl.PEM_cert_to_DER_cert(self.certificate.read_text())).decode()


class StagingSite(unittest.TestCase):
    def test_every_proxy_is_paired_behind_the_pattern_mainnet_renders(self):
        template = (caddy.STAGING / 'site.caddy').read_text()
        site = caddy.staging()
        self.assertNotRegex(site, 'CLOUDFLARE_(PEERS|ORIGIN_CA)')
        proxies = re.findall(r'(?m)^\t*reverse_proxy (\S+)$', template)
        self.assertTrue(proxies)
        self.assertEqual([upstream for _, upstream in PAIR.findall(site)], proxies)
        self.assertEqual(len(PROXY.findall(site)), 2 * len(proxies))
        found = caddy.blocks(site)
        self.assertEqual(set(found), {'wallet.test', 'faucet.test'})
        for host, block in found.items():
            self.assertEqual(block.count('@glass_cloudflare {'), 1, host)
            self.assertIn(f'\t\t{CERTIFICATE}\t\theader_regexp CF-Connecting-IP ^[0-9A-Fa-f:.]+$\n\t}}\n', block, host)
        mainnet = set(PATTERN.findall(caddy.render('providers')))
        self.assertEqual(len(mainnet), 1)
        self.assertEqual(PATTERN.findall(site), 2 * list(mainnet))

    def test_a_site_it_cannot_pair_is_refused_and_left_alone(self):
        good = 'a.test {\n\t# CLOUDFLARE_ORIGIN_CA\n\t@glass_cloudflare {\n\t\tvars_regexp {http.request.remote.host} CLOUDFLARE_PEERS\n\t}\n%s}\n'
        plain = '\treverse_proxy 127.0.0.1:9550\n'
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'site.caddy'

            def run(text):
                path.write_text(text)
                return subprocess.run([sys.executable, ROOT / 'deploy/cloudflare_site.py', path],
                                      capture_output=True, text=True).returncode

            self.assertEqual(run(good % plain), 0)
            for bad in [path.read_text(),  # already filled in
                        good % '', plain,
                        (good % plain).replace('CLOUDFLARE_ORIGIN_CA', ''),
                        (good % plain).replace('CLOUDFLARE_PEERS', ''),
                        good % (plain + '\treverse_proxy 192.0.2.1:9550\n'),
                        good % (plain + '\treverse_proxy /x 127.0.0.1:9550\n'),
                        good % (plain + '\treverse_proxy /x 127.0.0.1:9550 {\n\t\tunhealthy_request_count 3\n\t}\n'),
                        good % (plain + '\treverse_proxy 127.0.0.1:9550 127.0.0.1:9551\n'),
                        good % (plain + '\treverse_proxy 127.0.0.1:9550 {\n\t\ttransport http {\n'
                                '\t\t\tdial_timeout 3s\n\t\t}\n\t}\n')]:
                with self.subTest(site=bad):
                    self.assertNotEqual(run(bad), 0)
                    self.assertEqual(path.read_text(), bad)

    def test_a_proxy_with_options_gives_them_to_both_halves(self):
        proxy = '\t\treverse_proxy 127.0.0.1:9550 {\n\t\t\tunhealthy_request_count 3\n\t\t\tflush_interval -1\n\t\t}\n'
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'site.caddy'
            path.write_text('CLOUDFLARE_PEERS CLOUDFLARE_ORIGIN_CA\n' + proxy)
            subprocess.run([sys.executable, ROOT / 'deploy/cloudflare_site.py', path], check=True)
            self.assertEqual(path.read_text().split('\n', 1)[1],
                             '\t\treverse_proxy @glass_cloudflare 127.0.0.1:9550 {\n'
                             '\t\t\tunhealthy_request_count 3\n\t\t\tflush_interval -1\n'
                             '\t\t\theader_up X-Forwarded-For {http.request.header.CF-Connecting-IP}\n'
                             '\t\t}\n' + proxy)


class OriginCa(unittest.TestCase):
    def test_every_site_trusts_the_committed_ca_and_only_it(self):
        der = base64.b64encode(ssl.PEM_cert_to_DER_cert(CA.read_text())).decode()
        for name, site in {'providers': caddy.render('providers'), 'deferred': caddy.render('deferred'),
                           'staging': caddy.staging()}.items():
            with self.subTest(site=name):
                self.assertEqual(TRUSTED.findall(site), [der])
                self.assertEqual(len(re.findall(r'(?m)^\s*(?:tls|client_auth|trust_\w+|mode)\b', site)), 5)
                self.assertIn('\t\t\tmode verify_if_given\n', site)
                for host, block in caddy.blocks(site).items():
                    snippet = f"glass-{'staging' if name == 'staging' else 'mainnet'}-origin-pull"
                    self.assertEqual(block.count(f'\timport {snippet}\n'), 1, host)
                # Wherever the peer is matched, so is the certificate.
                self.assertEqual(len(re.findall(r'vars_regexp .*\n\t+' + re.escape(CERTIFICATE), site)),
                                 len(PATTERN.findall(site)))

    def test_the_committed_ca_is_one_with_time_left(self):
        store = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        store.load_verify_locations(cadata=CA.read_text())
        (authority,) = store.get_ca_certs()  # CA certificates only
        self.assertEqual(authority['subject'], ((('commonName', 'shieldedcsv.com Cloudflare origin pulls CA'),),))
        self.assertGreater(ssl.cert_time_to_seconds(authority['notAfter']) - time.time(), CA_NOTICE,
                           'replace the CA (deploy/mainnet/README.md, The origin-pull certificate)')

    @unittest.skipUnless(OPENSSL, 'needs openssl')
    def test_a_bad_ca_file_is_refused_and_two_cas_are_trusted(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            deploy = root / 'deploy'
            shutil.copytree(ROOT / 'deploy', deploy, ignore=shutil.ignore_patterns('tests'))
            ca, site = deploy / 'mainnet/cloudflare-origin-ca.pem', root / 'site.caddy'
            current, other = CA.read_text(), Authority(root, 'other')
            source = (caddy.STAGING / 'site.caddy').read_text()

            def run(text):
                ca.unlink()
                if text is not None:
                    ca.write_text(text)
                site.write_text(source)
                return subprocess.run([sys.executable, deploy / 'cloudflare_site.py', site],
                                      capture_output=True, text=True)

            leaf, _ = other.issue('client', '20200101000000Z', '20491231000000Z')
            expired, _ = other.issue('ca', '20200101000000Z', '20210101000000Z')
            truncated = current.replace(current.splitlines()[5] + '\n', '')
            # Refused as text beside a certificate; no key is read.
            key = '-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n'
            for name, text in {'empty': '', 'text': 'none\n', 'truncated': truncated, 'client': leaf.read_text(),
                               'expired': expired.read_text(), 'key': current + key,
                               'one bad of two': current + expired.read_text()}.items():
                with self.subTest(ca=name):
                    result = run(text)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('cloudflare-origin-ca.pem', result.stderr)
                    self.assertNotIn('Traceback', result.stderr)
                    self.assertEqual(site.read_text(), source)
            ca.write_text('')
            self.assertIn('cannot read', run(None).stderr)
            ca.write_text('')
            result = run(current + other.certificate.read_text())
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(TRUSTED.findall(site.read_text()),
                             [base64.b64encode(ssl.PEM_cert_to_DER_cert(current)).decode() + ' ' + other.der()])


class EchoForwarded(http.server.BaseHTTPRequestHandler):
    """Answers with every X-Forwarded-For value it was sent."""
    def do_GET(self):
        self.server.asked = getattr(self.server, 'asked', 0) + 1
        body = ' | '.join(self.headers.get_all('X-Forwarded-For', [])).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


@unittest.skipUnless(caddy.CADDY and OPENSSL, 'needs a Caddy binary (CADDY_BIN) and openssl')
class ForwardedWithCaddy(caddy.CaddySite):
    # A node service, the app's catch-all, and the faucet host's two kinds.
    ROUTES = [('wallet.test', '/publisher/status'), ('wallet.test', '/'),
              ('faucet.test', '/faucet/status'), ('faucet.test', '/assets/app.js')]
    SPOOFED = {'X-Forwarded-For': '198.51.100.1'}
    VISITOR = {'CF-Connecting-IP': '203.0.113.9'}
    MONITOR = {'CF-Connecting-IP': caddy.ENV['MAINNET_MONITOR_SOURCE_IPS']}

    @classmethod
    def setUpClass(cls):
        temporary = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        root = Path(temporary.name)
        cls.zone, cls.stranger = Authority(root, 'zone'), Authority(root, 'stranger')
        lifetime = '20200101000000Z', '20491231000000Z'
        cls.pull = cls.zone.issue('client', *lifetime)
        cls.foreign = cls.stranger.issue('client', *lifetime)
        cls.expired = cls.zone.issue('client', '20200101000000Z', '20210101000000Z')

    def sites(self):
        return {'providers': caddy.render('providers'), 'deferred': caddy.render('deferred'),
                'staging': caddy.staging()}

    def trusting(self, site, *authorities):
        """The site with throwaway CAs in place of the committed one."""
        site, count = TRUSTED.subn(' '.join(ca.der() for ca in authorities or [self.zone]), site)
        self.assertEqual(count, 1)
        return site

    def local(self, site):
        """The site taking this client for Cloudflare: the ranges hold no
        local address, so the pattern is exchanged."""
        site, count = PATTERN.subn('^127[.]0[.]0[.]1$', site)
        self.assertIn(count, (2, 3))
        return site

    def assert_forwarded(self, expected, certificate=None, **headers):
        for host, path in self.ROUTES:
            with self.subTest(host=host, path=path, certificate=certificate, headers=headers):
                status, _, body = self.ask(host, path, certificate=certificate, **self.SPOOFED, **headers)
                self.assertEqual((status, body), (200, expected))

    def assert_no_handshake(self, certificate):
        asked = self.app.asked
        for host, path in self.ROUTES:
            with self.subTest(host=host, path=path), self.assertRaises(OSError):
                self.ask(host, path, certificate=certificate, **self.VISITOR)
        self.assertEqual(self.app.asked, asked)

    def test_the_sites_validate_and_keep_automatic_https(self):
        for name, site in self.sites().items():
            with self.subTest(site=name), tempfile.TemporaryDirectory() as temporary:
                path = Path(temporary) / 'site.caddy'

                def run(command, text):
                    path.write_text(text)
                    result = subprocess.run([caddy.CADDY, command, '--adapter', 'caddyfile', '--config', path],
                                            env={'HOME': temporary, 'PATH': '/usr/bin:/bin'},
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    return result.stdout

                run('validate', site)
                # Client authentication adds connection policies for the two
                # names and changes nothing else, certificates included.
                config = json.loads(run('adapt', site))
                (server,) = config['apps']['http']['servers'].values()
                policies = server.pop('tls_connection_policies')
                names = [host for policy in policies for host in policy.get('match', {}).get('sni', [])]
                self.assertEqual(sorted(names), ['faucet.test', 'wallet.test'])
                for policy in policies:
                    self.assertLessEqual(set(policy), {'match', 'client_authentication'})
                plain = re.sub(r'(?m)^\timport glass-\w+-origin-pull\n', '', site)
                self.assertEqual(config, json.loads(run('adapt', plain)))
                self.assertEqual(set(config['apps']), {'http'})

    def test_only_this_zones_connections_name_the_visitor(self):
        for name, site in self.sites().items():
            with self.subTest(site=name):
                self.serve(self.local(self.trusting(site)), EchoForwarded, r'\d+', tls=True)
                self.assert_forwarded('203.0.113.9', self.pull, **self.VISITOR)
                self.assert_forwarded('127.0.0.1', self.pull)
                self.assert_forwarded('127.0.0.1', self.pull, **{'CF-Connecting-IP': 'not-an-address'})
                # Another customer's Worker: a peer in the ranges that names
                # an address and has no certificate of this zone's.
                self.assert_forwarded('127.0.0.1', **self.VISITOR)
                self.assert_no_handshake(self.foreign)
                self.assert_no_handshake(self.expired)
                # Plain HTTP reaches no upstream.
                asked = self.app.asked
                for host, path in self.ROUTES:
                    status, headers, _ = self.ask(host, path, plain=True, **self.VISITOR)
                    self.assertEqual((status, headers['location'].split('/')[0]), (308, 'https:'))
                self.assertEqual(self.app.asked, asked)
                # Client authentication holds a request to the name its
                # connection asked for.
                self.assertEqual(self.ask('wallet.test', '/', server_name='faucet.test')[0], 421)
                if name != 'staging':
                    # The metrics answer the monitor this zone names, and no other.
                    metrics = 'wallet.test', '/monitor/bitcoin'
                    self.assertEqual(self.ask(*metrics, certificate=self.pull, **self.MONITOR)[::2], (200, '192.0.2.7'))
                    self.assertEqual(self.ask(*metrics, certificate=self.pull, **self.VISITOR)[0], 404)
                    self.assertEqual(self.ask(*metrics, **self.MONITOR)[0], 404)

    def test_a_certificate_outside_the_ranges_names_nobody(self):
        for name, site in self.sites().items():
            with self.subTest(site=name):
                self.serve(self.trusting(site), EchoForwarded, r'\d+', tls=True)
                self.assert_forwarded('127.0.0.1', self.pull, **self.VISITOR)
                self.assert_forwarded('127.0.0.1', **self.VISITOR)
                if name != 'staging':
                    self.assertEqual(self.ask('wallet.test', '/monitor/bitcoin', certificate=self.pull,
                                              **self.MONITOR)[0], 404)

    def test_plain_http_names_nobody(self):
        # Served without TLS, which the sites are not, from the ranges.
        for name, site in self.sites().items():
            with self.subTest(site=name):
                self.serve(self.local(site), EchoForwarded, r'\d+')
                self.assert_forwarded('127.0.0.1', **self.VISITOR)
                if name != 'staging':
                    self.assertEqual(self.ask('wallet.test', '/monitor/bitcoin', **self.MONITOR)[0], 404)

    def test_two_cas_are_both_trusted_while_one_replaces_the_other(self):
        self.serve(self.local(self.trusting(caddy.render('deferred'), self.zone, self.stranger)),
                   EchoForwarded, r'\d+', tls=True)
        for certificate in (self.pull, self.foreign):
            self.assert_forwarded('203.0.113.9', certificate, **self.VISITOR)

    def test_both_proxies_of_a_pair_share_one_cap(self):
        # Two requests in place of 300, one held through each proxy. Counted
        # apart, neither proxy would be at its cap.
        site = self.local(self.trusting(caddy.render('deferred')))
        self.serve(site.replace('unhealthy_request_count 300', 'unhealthy_request_count 2'), caddy.Holding, tls=True)
        self.app.held, self.app.released = threading.Semaphore(0), threading.Event()
        self.addCleanup(self.app.released.set)
        requests = [(host, path, headers) for host, path in (('wallet.test', '/'), ('faucet.test', '/assets/app.js'))
                    for headers in (self.VISITOR, {})]
        # The stand-in answers 503 itself; only Caddy's own carries the marker.
        def assert_capped(capped):
            for host, path, headers in requests:
                with self.subTest(host=host, headers=headers, capped=capped):
                    status, answered, _ = self.ask(host, path, certificate=self.pull, **headers)
                    self.assertEqual((status, answered.get('x-maintenance')), (503, 'restart' if capped else None))

        held = []
        for headers in (self.VISITOR, {}):
            assert_capped(False)
            held.append(threading.Thread(target=self.ask, args=('wallet.test', '/hold'),
                                         kwargs={'certificate': self.pull, **headers}))
            held[-1].start()
            self.assertTrue(self.app.held.acquire(timeout=20))
        assert_capped(True)
        self.app.released.set()
        for thread in held:
            thread.join(20)
        assert_capped(False)


if __name__ == '__main__':
    unittest.main()
