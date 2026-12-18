"""Drive the mainnet cutover against a real, offline Caddy on localhost.

Skipped unless a Caddy binary is available (CADDY_BIN, else `caddy` on PATH).
The installer's own ingress.sh and ingress-state.py run unchanged. Shims stand
in for systemd only: `systemctl reload caddy` runs the unit's reload against
the running Caddy, `systemd-run` records the rollback timer's command so a
test can fire it, and `curl` reaches the two public names on local ports.
"""
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

from deploy_test_support import ROOT

MAINNET = ROOT / 'deploy/mainnet'
CADDY = os.environ.get('CADDY_BIN') or shutil.which('caddy')
CURL = shutil.which('curl')
MAINTENANCE = 'wallet.test, faucet.test {\n\trespond "Maintenance" 503\n}\n'
PUBLIC = '# withdrawals=deferred\nwallet.test, faucet.test {\n\trespond "Public" 200\n}\n'
REFUSED = '# withdrawals=deferred\nwallet.test, faucet.test {\n\tno_such_directive\n}\n'
HEX = 'ab' * 32

SYSTEMCTL = r'''#!/usr/bin/env bash
echo "$*" >> "$ROOT/calls"
running() { [[ -s $ROOT/caddy.pid ]] && kill -0 "$(cat "$ROOT/caddy.pid")" 2>/dev/null; }
case "$*" in
  "reload caddy") running || exit 1
    exec "$CADDY_BIN" reload --config "$ROOT/Caddyfile" --force 2>> "$ROOT/caddy-reloads" ;;
  "is-active caddy") if running; then echo active; else echo inactive; exit 3; fi ;;
  *) exit 0 ;;
esac
'''
CURL_SHIM = r'''#!/usr/bin/env bash
url=${!#}
host=${url#https://}
host=${host%%/*}
exec "$REAL_CURL" -k --connect-to "$host:443:127.0.0.1:$HTTPS_PORT" "$@"
'''
DRIVER = r'''set -euo pipefail
etc=$ROOT/etc lib=$ROOT/lib units=$ROOT/units stage=$ROOT/stage site=$ROOT/conf.d/glass-mainnet.caddy
fail() { echo "$*" >&2; exit 1; }
source "$stage/ingress.sh"
origins=(wallet.test faucet.test)
commit=$(printf '1f%.0s' {1..20}) site_digest=$HEX config_digest=$HEX installer_digest=$HEX
[[ -e $ingress_record ]] || write_ingress private
require_maintenance
open_ingress
echo committed
'''


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


@unittest.skipUnless(CADDY and CURL, 'needs a Caddy binary (CADDY_BIN) and curl')
class CutoverWithCaddy(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name)
        self.etc, lib, units, self.stage, conf = (root / name for name in ('etc', 'lib', 'units', 'stage', 'conf.d'))
        shims = root / 'shims'
        for path in (self.etc, lib, units, self.stage, conf, shims, root / 'home'):
            path.mkdir()
        self.site = conf / 'glass-mainnet.caddy'
        self.record = self.etc / 'ingress-mainnet'
        for directory in (self.stage, lib):
            shutil.copy(MAINNET / 'ingress-state.py', directory)
        shutil.copy(MAINNET / 'ingress.sh', self.stage)
        for directory in (self.stage, units):
            shutil.copy(MAINNET / 'glass-mainnet-ingress-rollback.service', directory)
        (self.stage / 'site.caddy').write_text(PUBLIC)
        self.site.write_text(MAINTENANCE)
        # An unrelated enabled site, and a disabled one Caddy's import skips.
        (conf / 'other.caddy').write_text('other.test {\n\trespond "Other" 200\n}\n')
        (conf / '.old-site.caddy').write_text('old.test {\n\trespond "Old" 200\n}\n')
        self.https = free_port()
        admin, http = free_port(), free_port()
        (root / 'Caddyfile').write_text(
            '{\n'
            f'\tadmin localhost:{admin}\n'
            f'\tstorage file_system {root}/storage\n'
            f'\thttp_port {http}\n\thttps_port {self.https}\n'
            '\tlocal_certs\n\tskip_install_trust\n\tpersist_config off\n'
            '}\n'
            f'import {conf}/*.caddy\n')
        for name, text in (('systemctl', SYSTEMCTL), ('curl', CURL_SHIM),
                           ('systemd-run', '#!/usr/bin/env bash\necho "$*" >> "$ROOT/timers"\n'),
                           ('sync', '#!/bin/sh\n')):
            (shims / name).write_text(text)
            (shims / name).chmod(0o755)
        self.env = dict(os.environ, ROOT=str(root), CUTOVER_REPLY_FD='1', CUTOVER_DECISION_FD='0', CADDY_BIN=CADDY, REAL_CURL=CURL, HTTPS_PORT=str(self.https),
                        HEX=HEX, HOME=str(root / 'home'), XDG_DATA_HOME=str(root / 'home/data'),
                        XDG_CONFIG_HOME=str(root / 'home/config'), PATH=f"{shims}:{os.environ['PATH']}")
        (root / 'calls').write_text('')
        self.caddy = None
        self.start_caddy()
        self.addCleanup(self.stop_caddy)

    def start_caddy(self):
        """Start Caddy from the files on disk, as its unit does."""
        with open(self.root / 'caddy-log', 'ab') as log:
            self.caddy = subprocess.Popen([CADDY, 'run', '--config', str(self.root / 'Caddyfile')], env=self.env,
                                          stdout=subprocess.DEVNULL, stderr=log)
        (self.root / 'caddy.pid').write_text(str(self.caddy.pid))
        deadline = time.monotonic() + 30
        while self.status('other.test') != 200:
            self.assertIsNone(self.caddy.poll(), (self.root / 'caddy-log').read_text())
            self.assertLess(time.monotonic(), deadline, 'Caddy did not start')
            time.sleep(0.2)

    def stop_caddy(self):
        if self.caddy and self.caddy.poll() is None:
            self.caddy.terminate()
            self.caddy.wait(10)
        (self.root / 'caddy.pid').write_text('')

    def status(self, host):
        result = subprocess.run([CURL, '-k', '--silent', '--max-time', '5', '-o', '/dev/null', '-w', '%{http_code}',
                                 '--connect-to', f'{host}:443:127.0.0.1:{self.https}', f'https://{host}/'],
                                capture_output=True, text=True)
        return int(result.stdout or 0)

    def statuses(self):
        return {host: self.status(host) for host in ('wallet.test', 'faucet.test', 'other.test', 'old.test')}

    def served(self, public):
        code = 200 if public else 503
        # The unrelated site answers throughout; the disabled one never does.
        self.assertEqual(self.statuses(), {'wallet.test': code, 'faucet.test': code, 'other.test': 200,
                                           'old.test': 0})

    def cutover(self):
        driver = subprocess.Popen(['bash', '-c', DRIVER], env=self.env, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
        self.addCleanup(lambda: driver.poll() is None and os.killpg(driver.pid, signal.SIGKILL))
        return driver

    def pending(self, driver):
        self.assertEqual(driver.stdout.readline(), 'cutover=pending\n', driver.stderr.read() if driver.poll() else '')
        # The trial is the real thing: Caddy serves the public site from disk.
        self.assertEqual(self.site.read_text(), PUBLIC)
        self.assertTrue(self.record.read_text().startswith('trial '))
        self.served(public=True)

    def fire_timer(self):
        timer = (self.root / 'timers').read_text().splitlines()[-1]
        self.assertIn('--unit=glass-mainnet-cutover --on-active=240s', timer)
        command = timer.split('/usr/bin/python3 ', 1)[1].split()
        result = subprocess.run([sys.executable, *command], env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_private(self):
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.assertTrue(self.record.read_text().startswith('private '))
        self.served(public=False)

    def test_accepted_cutover_commits_and_a_late_timer_changes_nothing(self):
        self.served(public=False)
        driver = self.cutover()
        self.pending(driver)
        stdout, stderr = driver.communicate('accept\n', timeout=60)
        self.assertEqual((driver.returncode, stdout), (0, 'committed\n'), stderr)
        self.assertTrue(self.record.read_text().startswith('public '))
        self.assertEqual(self.site.read_text(), PUBLIC)
        self.served(public=True)
        self.fire_timer()
        self.assertTrue(self.record.read_text().startswith('public '))
        self.served(public=True)

    def test_no_acceptance_rolls_back(self):
        driver = self.cutover()
        self.pending(driver)
        _, stderr = driver.communicate('', timeout=60)
        self.assertNotEqual(driver.returncode, 0)
        self.assertIn('Outside cutover acceptance failed', stderr)
        self.assert_private()

    def killed_trial(self):
        driver = self.cutover()
        self.pending(driver)
        os.killpg(driver.pid, signal.SIGKILL)
        driver.wait(10)
        for stream in (driver.stdin, driver.stdout, driver.stderr):
            stream.close()
        self.served(public=True)

    def test_the_timer_rolls_back_a_killed_installer(self):
        self.killed_trial()
        self.fire_timer()
        self.assert_private()

    def test_a_reboot_mid_trial_comes_back_in_maintenance(self):
        self.killed_trial()
        self.stop_caddy()
        unit = (MAINNET / 'glass-mainnet-ingress-rollback.service').read_text()
        command = re.search(r'(?m)^ExecStart=/usr/bin/python3 (.*)$', unit)[1]
        for real, here in (('/usr/local/lib/glass-mainnet', self.root / 'lib'),
                           ('/etc/caddy/conf.d/glass-mainnet.caddy', self.site), ('/etc/glasscoins', self.etc)):
            command = command.replace(real, str(here))
        (self.root / 'calls').write_text('')
        result = subprocess.run([sys.executable, *command.split()], env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        # Caddy is not running: the rollback leaves loading to its start.
        self.assertNotIn('reload caddy', (self.root / 'calls').read_text())
        self.start_caddy()
        self.assert_private()

    def test_a_site_caddy_refuses_rolls_back(self):
        (self.stage / 'site.caddy').write_text(REFUSED)
        driver = self.cutover()
        _, stderr = driver.communicate('accept\n', timeout=60)
        self.assertNotEqual(driver.returncode, 0)
        self.assertIn('Caddy refused the public site', stderr)
        self.assert_private()


if __name__ == '__main__':
    unittest.main()
