"""Run the mainnet installer against a temporary host. No service or network access."""
import datetime
import importlib.util
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

from deploy_test_support import ROOT

DEPLOY = ROOT / 'deploy'
CONFIG = 'glass_coins_mainnet.toml'
NETWORK, RECIPIENT = 'ab' * 32, 'cd' * 32
COMMIT, OTHER = '1f' * 20, '2e' * 20
DEFERRED = json.dumps({'withdrawals': 'deferred'})
FORMATS = subprocess.run([sys.executable, '-I', DEPLOY / 'mainnet/release-formats.py'],
                         capture_output=True, text=True, check=True).stdout
MAINTENANCE = 'wallet.example, faucet.example {\n\trespond "Maintenance" 503\n}\n'

# Every path used by a service points into HOST. The real rendered TOML is
# unchanged so identity.py checks the same paths as on a deployment.
COMMAND = r'''#!/usr/bin/env bash
set -eu
case ${0##*/} in
  getent|sleep) ;;
  # Root unless told otherwise; the installer asks only for its own id.
  id) if [[ ${1:-} == -u ]]; then echo "${USER_ID:-0}"; fi ;;
  sync)
    echo "sync $*" >> "$HOST/calls"
    # Stops the installer abruptly once a replaced site is in place.
    if [[ -n ${INTERRUPT_SITE:-} && $* == */conf.d ]]; then kill -KILL "$PPID"; exit 1; fi ;;
  systemd-run) echo "$*" >> "$HOST/timers" ;;
  caddy)
    # The installer parses only its own staged site.
    [[ $1 == validate && $* == *'--adapter caddyfile'* && ${!#} == */site.caddy ]] || exit 2
    echo "$*" >> "$HOST/caddy-runs" ;;
  date)
    [[ $* == "-u +%FT%T+00:00" ]] || exit 2
    echo "${TODAY:-2026-12-17}T${HOUR:-00}:00:00+00:00" ;;
  install)
    args=()
    while (( $# )); do
      case "$1" in
        -o|-g) shift 2 ;;
        *) args+=("$1"); shift ;;
      esac
    done
    exec "$REAL_INSTALL" "${args[@]}" ;;
  ss)
    port=${2##*:}
    echo "$port" >> "$HOST/ports"
    if [[ $port == "${LISTENER:-}" ]]; then echo 'LISTEN users:(("glass",pid=123,fd=4))'; fi ;;
  ps) echo "${OWNER:-other.service}" ;;
  runuser)
    [[ $1 == -u && $3 == -- ]]
    if [[ $2 == glass-mainnet-status ]]; then
      [[ $5 == ./payouts.mjs && $6 == --check && -f $5 && ($7 == first || $7 == upgrade) ]]
      echo "$7" >> "$HOST/payout-checks"
      if grep -q '"deferred"' "$HOST/etc/glasscoins/payouts-mainnet.json"; then
        [[ $(cat withdrawals) == deferred ]] || exit 1
      else
        [[ $(cat withdrawals) == providers ]] || exit 1
      fi
      [[ -z ${FAIL_PAYOUTS:-} ]]
      exit
    fi
    [[ $2 == glass-mainnet-faucet ]]
    shift 3
    exec "$@" ;;
  glass|glass-mainnet)
    case ${!#} in
      network) echo "$NETWORK" ;;
      address)
        wallet=$HOST/var/lib/glass-mainnet-faucet/faucet/wallet/wallet.bin
        if [[ ! -e $wallet ]]; then
          mkdir -p "${wallet%/*}"
          echo "$RECIPIENT" > "$wallet"
        fi
        cat "$wallet" ;;
      *) exit 2 ;;
    esac ;;
  systemctl)
    echo "$*" >> "$HOST/calls"
    site=$HOST/etc/caddy/conf.d/glass-mainnet.caddy
    if [[ "$*" == "reload caddy" ]]; then
      # Caddy refuses a site that matches FAIL_RELOAD_MATCH; a stale reload
      # leaves the running configuration as it was.
      if [[ -n ${FAIL_RELOAD_MATCH:-} ]] && grep -qF -- "$FAIL_RELOAD_MATCH" "$site"; then exit 1; fi
      # FAIL_ROLLBACK_RELOAD refuses only the reload that restores maintenance
      # from a trial record.
      if [[ -n ${FAIL_ROLLBACK_RELOAD:-} ]] && grep -q Maintenance "$site" &&
         grep -q '^trial ' "$HOST/etc/glasscoins/ingress-mainnet" 2>/dev/null; then exit 1; fi
      [[ -n ${STALE_RELOAD:-} ]] || cp "$site" "$HOST/live-site"
      # Kills the installer once Caddy serves the trial.
      if [[ -n ${KILL_IN_TRIAL:-} ]] && ! grep -q Maintenance "$site"; then
        kill -KILL "$PPID" "$(/bin/ps -o ppid= -p "$PPID" | tr -d ' ')"
      fi
      exit 0
    fi
    if [[ "$*" == "is-active caddy" ]]; then
      if [[ -n ${CADDY_INACTIVE:-} ]]; then echo inactive; exit 3; fi
      echo "${CADDY_STATE:-active}"; exit
    fi
    if [[ "$*" == "is-enabled --quiet glass-mainnet-ingress-rollback" ]]; then
      [[ -z ${ROLLBACK_DISABLED:-} ]]; exit
    fi
    if [[ $1 == stop && $2 == glass-mainnet-cutover.timer ]]; then exit 0; fi
    if [[ $1 == stop ]]; then
      # systemd refuses to stop a unit it has no file for.
      for unit in "${@:2}"; do
        [[ $unit == *.* ]] || unit=$unit.service
        [[ -e $HOST/etc/systemd/system/$unit ]] || exit 5
      done
    fi
    if [[ $1 == start && $2 == glass-mainnet-faucet ]]; then
      # The faucet writes its welcome record at start, and opens the
      # campaign's window, writing its secret and records, at any start
      # before the campaign ends on December 25.
      records=$HOST/var/lib/glass-mainnet-faucet/faucet/wallet
      [[ -e $records/welcomed.json ]] || echo 0 > "$records/welcomed.json"
      if [[ ${TODAY:-2026-12-17}T${HOUR:-00} < 2026-12-25T08 ]]; then
        for name in tokens.key issued.json spent.json; do
          [[ -e $records/$name ]] || echo '{}' > "$records/$name"
        done
      fi
      names=$HOST/var/lib/glass-mainnet-faucet/names/$NETWORK
      if [[ ! -e $names ]]; then
        mkdir -p "$names/escrow"
        echo '{}' > "$names/names.json"
        echo 'used' > "$names/used.bin"
      fi
    fi
    if [[ $1 == start && $2 == glasscoins-node-mainnet ]]; then
      node=$HOST/var/lib/glasscoins/node-mainnet
      config=$HOST/etc/glasscoins/glass_coins_mainnet.toml
      if [[ -s $node/archive/state.bin ]]; then
        [[ ! -e $node/first-start ]]
        echo resumed >> "$HOST/starts"
      else
        [[ $(cat "$node/first-start") == "$(sed -n 's/^nonce = "\([0-9a-f]*\)"$/\1/p' "$config")" ]]
        [[ -z ${INTERRUPT:-} ]] || exit 1
        mkdir -p "$node/archive" "$node/courier"
        echo ledger > "$node/archive/state.bin"
        rm "$node/first-start"
        echo initialized >> "$HOST/starts"
      fi
    fi ;;
  curl)
    if [[ -z ${PAYOUTS_CLOSED:-} && ${TODAY:-2026-12-17}T${HOUR:-00} < 2026-12-25T08 ]]; then
      PAYOUTS_CLOSED='{"bridge":"test","gate":{"key":"02"},"opens_at":"2026-12-25T08:00:00Z"}'
    fi
    case ${!#} in
      https://wallet.example/|https://faucet.example/)
        echo "${!#}" >> "$HOST/maintenance-probes"
        if [[ ${FAIL_MAINTENANCE:-} == "${!#}" ]] ||
           [[ ${FAIL_POST_MAINTENANCE:-} == 1 && -e $HOST/starts ]] ||
           ! grep -q 'respond "Maintenance" 503' "$HOST/live-site"; then
          status=200
        else status=503; fi
        # The rollback timer fires once, after the trial's last public check.
        if [[ -n ${FIRE_TIMER_AT_PROBE:-} && $status == 200 && ${!#} == https://faucet.example/ &&
              ! -e $HOST/fired ]]; then
          touch "$HOST/fired"
          timer=$(tail -1 "$HOST/timers")
          python3 ${timer#*/usr/bin/python3 } >&2
        fi
        echo "$status" ;;
      http://127.0.0.3:9580/health) echo '{"chain":"main"}' ;;
      http://127.0.0.3:*/health) ;;
      http://127.0.0.3:9561/lightning/status)
        [[ $* == *%{http_code}* ]] || exit 2
        if [[ -n ${PAYOUTS_CLOSED:-} ]]; then echo 503; else echo 200; fi ;;
      http://127.0.0.3:9550/network.json)
        [[ -z ${FAIL_APP:-} ]] || exit 22
        cat "$HOST/opt/glass-mainnet/app/dist/network.json" ;;
      http://127.0.0.3:9540/status) echo '{"providers":["github","x"]}' ;;
      http://127.0.0.3:9561/bridge/status)
        if [[ -n ${PAYOUTS_CLOSED:-} ]]; then echo "${PAYOUTS_CLOSED}"
        else echo '{"lightning":"https://wallet.example/lightning","opens_at":"2026-12-25T08:00:00Z"}'; fi ;;
      *) exit 2 ;;
    esac ;;
  *) exit 2 ;;
esac
'''


class MainnetInstall(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.host = Path(temp.name)
        self.etc = self.host / 'etc/glasscoins'
        self.stage = self.host / 'stage'
        self.node = self.host / 'var/lib/glasscoins/node-mainnet'
        self.faucet = self.host / 'var/lib/glass-mainnet-faucet'
        self.wallet = self.faucet / 'faucet/wallet/wallet.bin'
        self.permit = self.node / 'first-start'
        self.ledger = self.node / 'archive/state.bin'
        self.record = self.etc / 'network-mainnet'
        self.records = self.faucet / 'faucet/wallet'
        self.marker = self.etc / 'faucet-mainnet-campaign'
        self.binary = self.host / 'usr/local/bin/glass-mainnet'
        self.calls = self.host / 'calls'
        self.mode = self.etc / 'payouts-mainnet-mode'
        self.site = self.host / 'etc/caddy/conf.d/glass-mainnet.caddy'
        self.checks = self.host / 'payout-checks'
        self.config = self.stage / CONFIG
        commands = self.host / 'commands'
        caddy = self.host / 'etc/caddy'
        dist = self.host / 'dist'
        for path in (self.stage, commands, self.etc, self.binary.parent, caddy / 'conf.d',
                     self.host / 'etc/systemd/system', dist / 'sdk/abc', self.host / 'var/log'):
            path.mkdir(parents=True)
        self.site.write_text(MAINTENANCE)
        (self.host / 'live-site').write_text(MAINTENANCE)
        (caddy / 'Caddyfile').write_text(f'import {caddy}/conf.d/*.caddy\n')
        (self.etc / 'faucet-mainnet.env').write_text('GLASS_FAUCET_GITHUB_SECRET=test\nGLASS_FAUCET_X_SECRET=test\n')
        self.policy = self.etc / 'payouts-mainnet.json'
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        (self.stage / 'network-id').write_text(NETWORK + '\n')
        (self.stage / 'formats').write_text(FORMATS)
        self.release(COMMIT)
        self.publisher = self.etc / 'node-mainnet.env'
        self.pin = self.etc / 'node-mainnet.env.sha256'
        self.publisher.write_text('GLASS_DA_SECRET=' + '01' * 32 + '\n')
        self.pin.write_text(hashlib.sha256(self.publisher.read_bytes()).hexdigest() + '\n')
        for path in (self.publisher, self.pin):
            path.chmod(0o600)
        checker = (DEPLOY / 'mainnet/check-publisher-key.py').read_text()
        (self.stage / 'check-publisher-key.py').write_text(
            'import os\n' + checker.replace('st_uid != 0', 'st_uid != os.getuid()'))
        for name in 'getent id sync sleep systemd-run caddy install ss ps runuser systemctl curl node date'.split():
            path = commands / name
            path.write_text(COMMAND)
            path.chmod(0o755)
        (self.stage / 'glass').write_text(COMMAND)
        (self.stage / 'glass').chmod(0o755)
        self.env = dict(os.environ, HOST=str(self.host), NETWORK=NETWORK, RECIPIENT=RECIPIENT,
                        REAL_INSTALL=shutil.which('install'), PATH=f"{commands}:{os.environ['PATH']}")
        source = (DEPLOY / 'install-mainnet-node.sh').read_text()
        self.script = self.stage / 'install-mainnet-node.sh'
        source = source.replace('/usr/bin/node', str(commands / 'node'))
        source = re.sub(r'(?<!\w)/(etc|var/lib|var/log|usr/local|opt)/', rf'{self.host}/\1/', source)
        self.script.write_text(source)
        for path in (DEPLOY / 'keep-sdk-builds.sh', DEPLOY / 'node_config.py',
                     DEPLOY / 'glasscoins-node-mainnet.service', DEPLOY / 'mainnet/identity.py',
                     DEPLOY / 'mainnet/check-faucet-records.py', DEPLOY / 'mainnet/check-discovery.py',
                     DEPLOY / 'mainnet/payouts.mjs', DEPLOY / 'mainnet/bitcoin-metrics.py',
                     DEPLOY / 'mainnet/ingress.sh', DEPLOY / 'mainnet/ingress-state.py',
                     *(DEPLOY / 'mainnet').glob('*.service'),
                     *(DEPLOY / 'mainnet').glob('*.timer')):
            shutil.copy(path, self.stage)
        # The validator key check (deploy/check-validator-key.py, tested in
        # test_validator_key.py) reads the host's users and files: here it
        # records what it was asked and refuses when told to.
        (self.stage / 'check-validator-key.py').write_text(
            'import os, sys\n'
            'open(os.environ["HOST"] + "/key-checks", "a").write(" ".join(sys.argv[1:]) + "\\n")\n'
            'sys.exit("the validator\'s key is not in place" if os.environ.get("FAIL_KEY") else 0)\n')
        # Public proof file installation is exercised separately with a fake CLI.
        # Here it records what it was asked to check.
        (self.stage / 'morps-release.py').write_text(
            'import os, sys\nassert sys.argv[1] == "install"\n'
            'open(os.environ["HOST"] + "/morps-checks", "a").write(" ".join(sys.argv[1:]) + "\\n")\n')
        self.render('deferred')
        (dist / 'sdk/manifest.json').write_text('{"glue":"abc/glass_wallet.js"}')
        self.pack()

    def pack(self, files=None):
        """The app archive: the host's dist, plus `files` beside it."""
        with tarfile.open(self.stage / 'app.tar.gz', 'w:gz') as archive:
            archive.add(self.host / 'dist', arcname='dist')
            for name, text in (files or {}).items():
                path = self.host / 'app-files' / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
                archive.add(path, arcname=name)

    def render(self, mode, github='github'):
        network = self.host / 'dist/network.json'
        shutil.copy(ROOT / 'web/client/network.json', network)
        subprocess.run([sys.executable, DEPLOY / 'mainnet/render.py', self.stage, network, 'a1b2c3d'],
                       env=dict(os.environ, MAINNET_WALLET_HOST='wallet.example',
                                MAINNET_FAUCET_HOST='faucet.example', MAINNET_SCAN_START_HEIGHT='880000',
                                MAINNET_VALIDATOR_SERVICE_KEY='b0' * 49, MAINNET_GITHUB_CLIENT_ID=github,
                                MAINNET_X_CLIENT_ID='x', MAINNET_MONITOR_SOURCE_IPS='192.0.2.7',
                                MAINNET_WITHDRAWALS=mode), check=True)

    def release(self, commit):
        (self.stage / 'release.id').write_text(f'{commit} false\n')

    def deploy(self, first=False, refuse=False, decision='accept\n', **env):
        self.calls.write_text('')
        outcome = self.stage / 'install-result'
        outcome.unlink(missing_ok=True)
        if (self.stage / 'release.id').exists():
            # A production artifact binds the requested boolean in release.id.
            release_id = (self.stage / 'release.id').read_text().split()
            if len(release_id) == 2:
                (self.stage / 'release.id').write_text(f'{release_id[0]} {str(first).lower()}\n')
        if 'PAYOUTS_CLOSED' not in env and self.config.exists() and \
                (self.stage / 'site.caddy').read_text().startswith('# withdrawals=deferred'):
            env['PAYOUTS_CLOSED'] = DEFERRED
        result = subprocess.run(['bash', self.script, self.stage, str(first).lower()],
                                env={**self.env, 'CUTOVER_REPLY_FD': '1', 'CUTOVER_DECISION_FD': '0', **env}, input=decision, capture_output=True, text=True, timeout=20)
        if refuse:
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(outcome.exists())
            self.result = None
        else:
            self.assertEqual(result.returncode, 0, result.stderr + self.calls.read_text())
            self.result = outcome.read_text()
            self.assertIn(self.result, ('first\n', 'cutover\n', 'activation\n', 'routine\n', 'web\n'))
            self.result = self.result.strip()
        self.stdout = result.stdout
        return result.stderr

    def unchanged(self):
        # A reload of the unchanged files on disk changes nothing.
        calls = self.calls.read_text()
        self.assertNotRegex(calls, r'(?m)^(stop|start|restart|enable) |^reload (?!caddy$)')
        if 'reload caddy' in calls.splitlines():
            self.assertEqual((self.host / 'live-site').read_bytes(), self.site.read_bytes())
        self.assertFalse(self.permit.exists())

    def fire_timer(self, **env):
        """Run what the transient rollback timer would run."""
        timer = (self.host / 'timers').read_text().splitlines()[-1]
        self.assertIn(' --unit=glass-mainnet-cutover --on-active=240s ', f' {timer} ')
        command = timer.split('/usr/bin/python3 ', 1)[1].split()
        return subprocess.run([sys.executable, *command], env={**self.env, **env},
                              capture_output=True, text=True)

    def test_publisher_credential_is_local_and_pinned(self):
        for path in (self.publisher, self.pin):
            path.chmod(0o644)
            self.assertIn('publisher credentials', self.deploy(first=True, refuse=True))
            path.chmod(0o600)
        self.publisher.write_text('GLASS_DA_SECRET=' + '02' * 32 + '\n')
        error = self.deploy(first=True, refuse=True)
        self.assertIn('publisher credentials', error)
        self.assertNotIn('02' * 32, error)
        self.publisher.unlink()
        self.assertIn('publisher credentials', self.deploy(first=True, refuse=True))

    def test_first_start_uses_one_permit_and_redeploy_preserves_the_network(self):
        self.deploy(refuse=True)
        self.unchanged()
        self.deploy(first=True)
        self.assertEqual(self.result, 'first')
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.assertEqual(self.record.read_text().splitlines(), [NETWORK, '2390000', RECIPIENT])
        self.assertTrue(f'recipient = "{RECIPIENT}"' in (self.etc / CONFIG).read_text())
        self.assertEqual(self.record.stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.etc / 'node-mainnet.env').stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.host / 'ports').read_text().splitlines(),
                         '9480 9490 9500 9510 9520 9530 9540 9541 9550 9561 9580'.split())
        self.assertFalse(self.permit.exists())
        self.ledger.write_text('running ledger')
        backup = self.node / 'courier/backup'
        backup.write_text('saved')
        self.deploy(first=True, refuse=True)
        self.unchanged()
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        (self.stage / 'glass').write_text(COMMAND + '# next build\n')
        self.deploy(LISTENER='9510', OWNER='glasscoins-node-mainnet.service')
        self.assertEqual(self.result, 'routine')
        self.assertTrue(self.binary.read_text().endswith('# next build\n'))
        self.assertEqual((self.host / 'starts').read_text().splitlines(), ['initialized', 'resumed'])
        self.assertEqual(self.wallet.read_text().strip(), RECIPIENT)
        self.assertEqual(self.ledger.read_text(), 'running ledger')
        self.assertEqual(backup.read_text(), 'saved')
        self.assertFalse(self.permit.exists())

    def test_private_first_start_requires_both_maintenance_origins_and_preserves_ingress(self):
        for host in ('wallet.example', 'faucet.example'):
            with self.subTest(host=host):
                self.deploy(first=True, refuse=True, FAIL_MAINTENANCE=f'https://{host}/')
                self.unchanged()
                self.assertFalse(self.record.exists())
        self.render('providers')
        self.assertIn('deferred', self.deploy(first=True, refuse=True))
        self.unchanged()
        self.render('deferred')
        original = self.site.read_bytes()
        (self.host / 'maintenance-probes').unlink()
        self.deploy(first=True)
        self.assertEqual(self.result, 'first')
        self.assertEqual(self.site.read_bytes(), original)
        self.assertEqual((self.host / 'live-site').read_bytes(), original)
        self.assertEqual(self.calls.read_text().splitlines().count('reload caddy'), 2)
        self.assertLess(self.calls.read_text().index('reload caddy'),
                        self.calls.read_text().index('start glasscoins-node-mainnet'))
        self.assertEqual((self.host / 'maintenance-probes').read_text().splitlines(),
                         ['https://wallet.example/', 'https://faucet.example/'] * 2)

    def test_duplicate_caddy_import_blocks_first_start_before_host_state(self):
        config = self.host / 'etc/caddy/Caddyfile'
        config.write_text(config.read_text() * 2)
        self.assertIn('exactly once', self.deploy(first=True, refuse=True))
        self.assertFalse(self.record.exists())
        self.assertFalse(self.node.exists())
        self.assertFalse((self.host / 'key-checks').exists())
        self.unchanged()

    def test_first_start_with_failed_final_maintenance_check_cannot_open_or_repeat(self):
        self.deploy(first=True, refuse=True, FAIL_POST_MAINTENANCE='1')
        self.assertTrue(self.ledger.exists())
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.assertIn('Private launch did not complete', self.deploy(refuse=True))
        self.unchanged()
        self.deploy(first=True, refuse=True)
        self.unchanged()
        self.assertEqual((self.host / 'starts').read_text(), 'initialized\n')

    def test_failed_outside_first_check_never_marks_private_launch_ready(self):
        self.assertIn('Outside first acceptance failed', self.deploy(first=True, refuse=True, decision=''))
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.assertTrue((self.etc / 'ingress-mainnet').read_text().startswith('starting '))
        self.assertIn('Private launch did not complete', self.deploy(refuse=True))
        self.assertEqual((self.host / 'starts').read_text(), 'initialized\n')

    def test_cutover_requires_frozen_deferred_site_and_acceptance_then_leaves_ledger_running(self):
        self.deploy(first=True)
        frozen = (self.stage / 'site.caddy').read_bytes()
        record = self.etc / 'ingress-mainnet'
        private = record.read_bytes()
        self.release(OTHER)
        self.assertIn('private launch commit', self.deploy(refuse=True))
        self.unchanged()
        self.release(COMMIT)
        self.stage_providers()
        self.assertIn('private launch commit', self.deploy(refuse=True))
        self.unchanged()
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        with (self.stage / 'site.caddy').open('ab') as file:
            file.write(b'# different configuration\n')
        self.assertIn('private launch commit', self.deploy(refuse=True))
        self.unchanged()
        (self.stage / 'site.caddy').write_bytes(frozen)
        for reply in ('', 'reject\n', 'accept-extra\n'):
            with self.subTest(reply=reply):
                self.assertIn('Outside cutover acceptance failed', self.deploy(refuse=True, decision=reply))
                self.assertEqual(self.site.read_text(), MAINTENANCE)
                self.assertEqual((self.host / 'live-site').read_text(), MAINTENANCE)
                self.assertEqual(record.read_bytes(), private)
                self.assertNotIn('stop glass-mainnet-faucet', self.calls.read_text())
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        self.assertEqual((self.host / 'starts').read_text(), 'initialized\n')
        self.assertEqual(self.site.read_bytes(), frozen)
        self.assertTrue(record.read_text().startswith('public ' + COMMIT + ' '))
        self.assertFalse(self.permit.exists())

    def test_cutover_requires_the_first_starts_config_and_build_profile(self):
        self.deploy(first=True)
        record = self.etc / 'ingress-mainnet'
        private = record.read_bytes()
        digests = [hashlib.sha256(path.read_bytes()).hexdigest()
                   for path in (self.stage / 'site.caddy', self.config, self.script)]
        self.assertEqual(private.decode(), ' '.join(['private', COMMIT, *digests]) + '\n')
        # The same commit rendered with another OAuth client.
        self.render('deferred', github='another-client')
        self.assertIn('private launch commit', self.deploy(refuse=True))
        self.unchanged()
        self.render('deferred')
        # The same commit packaged with the accelerated build's CPU guard.
        portable = self.script.read_text()
        self.script.write_text(portable.replace('set -euo pipefail\n', 'set -euo pipefail\n# CPU guard\n', 1))
        self.assertIn('private launch commit', self.deploy(refuse=True))
        self.unchanged()
        self.assertEqual(record.read_bytes(), private)
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.script.write_text(portable)
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        self.assertEqual(record.read_text(), ' '.join(['public', COMMIT, *digests]) + '\n')

    def trial(self):
        """A private first start, then a cutover killed while the trial is live."""
        self.deploy(first=True)
        self.private = (self.etc / 'ingress-mainnet').read_bytes()
        self.deploy(refuse=True, KILL_IN_TRIAL='1')
        self.assertEqual(self.site.read_bytes(), (self.stage / 'site.caddy').read_bytes())
        self.assertNotIn('Maintenance', (self.host / 'live-site').read_text())
        self.assertTrue((self.etc / 'ingress-mainnet').read_text().startswith('trial '))

    def assert_private(self):
        self.assertEqual(self.site.read_text(), MAINTENANCE)
        self.assertEqual((self.etc / 'ingress-mainnet').read_bytes(), self.private)
        self.assertFalse((self.etc / 'ingress-maintenance.caddy').exists())

    def test_cutover_trial_is_the_public_site_then_only_the_record_commits(self):
        self.deploy(first=True)
        record = self.etc / 'ingress-mainnet'
        frozen = (self.stage / 'site.caddy').read_bytes()
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        self.assertEqual(self.site.read_bytes(), frozen)
        self.assertEqual((self.host / 'live-site').read_bytes(), frozen)
        self.assertTrue(record.read_text().startswith('public '))
        self.assertFalse((self.etc / 'ingress-maintenance.caddy').exists())
        calls = self.calls.read_text().splitlines()
        # The leftover timer is cleared, maintenance kept and the trial record
        # written before the timer is armed and the site replaced; nothing
        # Caddy reads changes after acceptance.
        sync_copy = calls.index(f'sync {self.etc}/ingress-maintenance.caddy {self.etc}')
        self.assertLess(calls.index('stop glass-mainnet-cutover.timer glass-mainnet-cutover.service'), sync_copy)
        self.assertLess(sync_copy, calls.index(f'sync {record} {self.etc}'))
        self.assertLess(calls.index(f'sync {self.site}.new'), len(calls) - 1 - calls[::-1].index('reload caddy'))
        self.assertEqual(calls[-1], 'reset-failed glass-mainnet-cutover.timer glass-mainnet-cutover.service')
        self.assertEqual(calls.count('reload caddy'), 2)
        # The rollback timer runs the installed tool; once committed it does nothing.
        self.assertEqual(self.fire_timer().returncode, 0)
        self.assertEqual(self.site.read_bytes(), frozen)
        self.assertTrue(record.read_text().startswith('public '))

    def test_a_refused_public_site_or_failed_check_rolls_back(self):
        self.deploy(first=True)
        self.private = (self.etc / 'ingress-mainnet').read_bytes()
        for env in ({'FAIL_RELOAD_MATCH': 'reverse_proxy'}, {'STALE_RELOAD': '1'}):
            with self.subTest(env=env):
                self.deploy(refuse=True, **env)
                self.assert_private()
                if 'STALE_RELOAD' not in env:
                    self.assertEqual((self.host / 'live-site').read_text(), MAINTENANCE)
        # A rollback that cannot confirm maintenance leaves the trial for the operator.
        error = self.deploy(refuse=True, decision='', FAIL_ROLLBACK_RELOAD='1')
        self.assertIn('Verify the running Caddy configuration and restore maintenance', error)
        self.assertTrue((self.etc / 'ingress-mainnet').read_text().startswith('trial '))
        # Cleared once before arming, never after: the timer stays armed.
        calls = self.calls.read_text().splitlines()
        self.assertEqual(calls.count('stop glass-mainnet-cutover.timer glass-mainnet-cutover.service'), 1)
        self.assertEqual(calls[-1], 'reload caddy')

    def test_the_timer_rolls_back_a_killed_trial_once(self):
        self.trial()
        result = self.fire_timer()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_private()
        self.assertEqual((self.host / 'live-site').read_text(), MAINTENANCE)
        self.assertEqual(self.fire_timer().returncode, 0)
        self.assert_private()

    def test_a_timer_before_the_commit_wins(self):
        self.deploy(first=True)
        self.private = (self.etc / 'ingress-mainnet').read_bytes()
        self.assertIn('ended before it was committed', self.deploy(refuse=True, FIRE_TIMER_AT_PROBE='1'))
        self.assert_private()
        self.assertEqual((self.host / 'live-site').read_text(), MAINTENANCE)

    def test_rollback_reloads_a_caddy_that_is_mid_reload(self):
        # Only a stopped Caddy skips the reload.
        self.trial()
        self.calls.write_text('')
        tool = self.host / 'usr/local/lib/glass-mainnet/ingress-state.py'
        result = subprocess.run([sys.executable, '-I', str(tool), 'rollback', str(self.etc), str(self.site)],
                                env={**self.env, 'CADDY_STATE': 'reloading'}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_private()
        self.assertEqual(self.calls.read_text(), 'is-active caddy\nreload caddy\n')

    def test_a_later_installer_rolls_back_a_trial_first(self):
        self.trial()
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        calls = self.calls.read_text().splitlines()
        # Old timer cleared, then the rollback's reload, then the new trial.
        self.assertLess(calls.index('stop glass-mainnet-cutover.timer glass-mainnet-cutover.service'),
                        calls.index('reload caddy'))
        self.assertEqual(calls.count('reload caddy'), 3)
        self.assertTrue((self.etc / 'ingress-mainnet').read_text().startswith('public '))

    def test_the_boot_unit_rolls_back_before_caddy_starts(self):
        self.trial()
        unit = (self.stage / 'glass-mainnet-ingress-rollback.service').read_text()
        self.assertIn('\nBefore=caddy.service\n', unit)
        self.assertIn('\nWantedBy=multi-user.target\n', unit)
        command = re.search(r'(?m)^ExecStart=/usr/bin/python3 (.*)$', unit)[1]
        command = re.sub(r'(?<!\w)/(etc|usr/local)/', rf'{self.host}/\1/', command).split()
        self.calls.write_text('')
        result = subprocess.run([sys.executable, *command], env={**self.env, 'CADDY_INACTIVE': '1'},
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_private()
        self.assertEqual(self.calls.read_text(), 'is-active caddy\n')
        # The unit is installed and enabled with the rest.
        self.assertEqual((self.host / 'etc/systemd/system/glass-mainnet-ingress-rollback.service').read_text(), unit)

    def test_cutover_needs_the_installed_rollback(self):
        self.deploy(first=True)
        tool = self.host / 'usr/local/lib/glass-mainnet/ingress-state.py'
        unit = self.host / 'etc/systemd/system/glass-mainnet-ingress-rollback.service'
        self.assertIn('glass-mainnet-ingress-rollback', [line for line in self.calls.read_text().splitlines()
                                                          if line.startswith('enable ')][0])
        for path in (tool, unit):
            with self.subTest(path=path):
                original = path.read_bytes()
                path.write_bytes(original + b'\n')
                self.assertIn('rollback tool and boot unit', self.deploy(refuse=True))
                self.unchanged()
                path.write_bytes(original)
        self.assertIn('rollback tool and boot unit', self.deploy(refuse=True, ROLLBACK_DISABLED='1'))
        self.unchanged()
        self.assertTrue((self.etc / 'ingress-mainnet').read_text().startswith('private '))
        self.assertEqual(self.site.read_text(), MAINTENANCE)

    def test_upgrades_rely_on_caddys_reload_and_restore_the_previous_site(self):
        self.launch_deferred()
        self.stage_providers()
        site = self.site.read_bytes()
        mode = self.mode.read_bytes()
        self.assertIn('Caddy refused the mainnet site', self.deploy(refuse=True, FAIL_RELOAD_MATCH=':9560'))
        self.assertEqual(self.site.read_bytes(), site)
        self.assertEqual(self.mode.read_bytes(), mode)
        # The installer parses only the staged site itself.
        self.assertEqual({line.split()[-1] for line in (self.host / 'caddy-runs').read_text().splitlines()},
                         {f'{self.stage}/site.caddy'})
        self.deploy()
        self.assertEqual(self.result, 'activation')

    def test_deferred_launch_then_strict_activation_on_the_original_ledger(self):
        deferred = json.dumps({'withdrawals': 'deferred'})
        pins = json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'})
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK}))
        self.deploy(first=True, refuse=True)
        self.unchanged()
        self.policy.write_text(pins)
        self.deploy(first=True, PAYOUTS_CLOSED=deferred)
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        site = self.site
        self.assertNotRegex(site.read_text(), r':(9560|9575)')
        self.assertEqual(self.mode.read_text(), 'deferred\n')
        backup = self.node / 'courier/backup'
        backup.write_text('saved')
        self.ledger.write_text('running ledger')
        files = [self.wallet, self.record, self.ledger, backup, self.records / 'spent.json',
                 self.faucet / 'names' / NETWORK / 'used.bin', self.etc / CONFIG]
        originals = [path.read_bytes() for path in files]
        self.deploy(PAYOUTS_CLOSED=deferred)
        self.render('providers')
        self.policy.write_text(json.dumps({'network_id': NETWORK}))
        self.assertIn('genesis recipient', self.deploy(refuse=True))
        self.unchanged()
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'genesis_recipient': '00' * 32}))
        self.assertIn('genesis recipient', self.deploy(refuse=True))
        self.unchanged()
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'genesis_recipient': RECIPIENT}))
        self.deploy(refuse=True, FAIL_PAYOUTS='1')
        self.unchanged()
        self.assertNotRegex(site.read_text(), r':(9560|9575)')
        earlier = len(self.calls.read_text().splitlines())
        self.deploy()
        self.assertIn(':9560', site.read_text())
        self.assertIn(':9575', site.read_text())
        self.assertEqual(self.checks.read_text().splitlines()[-2:], ['first', 'first'])
        self.assertEqual(self.result, 'activation')
        self.assertEqual(self.mode.read_text(), f'providers\n{COMMIT}\n')
        # The provider site and its directory are durable before Caddy loads them.
        calls = self.calls.read_text().splitlines()[earlier:]
        self.assertLess(calls.index(f'sync {site}.new'), calls.index(f'sync {site.parent}'))
        self.assertLess(calls.index(f'sync {site.parent}'), calls.index('reload caddy'))
        self.assertFalse(Path(f'{site}.new').exists())
        self.assertLess(calls.index('reload caddy'), calls.index(f'sync {self.mode} {self.etc}'))
        self.assertEqual((self.host / 'starts').read_text().splitlines(), ['initialized', 'resumed', 'resumed'])
        self.assertEqual([path.read_bytes() for path in files], originals)
        self.assertFalse(self.permit.exists())
        # Later provider releases are routine upgrades.
        self.release(OTHER)
        self.deploy(PAYOUTS_CLOSED='{}')
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
        self.assertEqual(self.result, 'routine')
        self.assertEqual(self.mode.read_text(), 'providers\n')
        self.render('deferred')
        self.policy.write_text(pins)
        self.assertIn('recovery routes', self.deploy(refuse=True))
        self.unchanged()

    def launch_deferred(self):
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        self.deploy(first=True, PAYOUTS_CLOSED=DEFERRED)
        self.deploy()
        self.assertEqual(self.result, 'cutover')

    def stage_providers(self):
        self.render('providers')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'genesis_recipient': RECIPIENT}))

    def test_failed_activation_retries_strictly_or_takes_a_deferred_repair(self):
        self.launch_deferred()
        self.stage_providers()
        # Readiness fails after the provider app is in place.
        self.assertIn('Check glass-mainnet-payouts', self.deploy(refuse=True, PAYOUTS_CLOSED='{}'))
        self.assertEqual((self.host / 'opt/glass-mainnet/app/withdrawals').read_text(), 'providers\n')
        self.assertEqual(self.mode.read_text(), 'deferred\n')
        self.assertNotRegex(self.site.read_text(), r':(9560|9575)')
        self.assertIn('Check glass-mainnet-payouts', self.deploy(refuse=True, PAYOUTS_CLOSED='{}'))
        self.assertEqual(self.checks.read_text().splitlines()[-2:], ['first', 'first'])
        # A deferred release repairs the host while the site is still deferred.
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        self.deploy(PAYOUTS_CLOSED=DEFERRED)
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
        self.assertEqual((self.host / 'opt/glass-mainnet/app/withdrawals').read_text(), 'deferred\n')
        self.assertEqual(self.mode.read_text(), 'deferred\n')
        self.assertNotRegex(self.site.read_text(), r':(9560|9561|9575)')
        self.assertEqual(self.result, 'routine')

    def test_a_provider_site_without_its_record_keeps_activation_strict(self):
        self.launch_deferred()
        # Stopped after installing the provider site, before the record.
        self.stage_providers()
        shutil.copy(self.stage / 'site.caddy', self.site)
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        self.assertIn('may have exposed payout routes', self.deploy(refuse=True, PAYOUTS_CLOSED=DEFERRED))
        self.unchanged()
        self.stage_providers()
        self.assertIn('Check glass-mainnet-payouts', self.deploy(refuse=True, PAYOUTS_CLOSED='{}'))
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'first')
        self.deploy()
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'first')
        self.assertEqual(self.result, 'activation')
        self.assertEqual(self.mode.read_text(), f'providers\n{COMMIT}\n')

    def test_a_retry_of_the_activation_release_stays_strict(self):
        self.launch_deferred()
        self.stage_providers()
        self.deploy()
        self.assertEqual(self.result, 'activation')
        # The public check failed. The same release again is still checked
        # as an activation and keeps the record's commit.
        self.assertIn('Check glass-mainnet-payouts', self.deploy(refuse=True, PAYOUTS_CLOSED='{}'))
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'first')
        self.deploy()
        self.assertEqual(self.result, 'activation')
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'first')
        self.assertEqual(self.mode.read_text(), f'providers\n{COMMIT}\n')
        # Another commit is routine and ends it, so a rollback is routine too.
        for commit in (OTHER, COMMIT):
            with self.subTest(commit=commit):
                self.release(commit)
                self.deploy(PAYOUTS_CLOSED='{}')
                self.assertEqual(self.result, 'routine')
                self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
                self.assertEqual(self.mode.read_text(), 'providers\n')

    def test_malformed_mode_records_and_release_ids_are_refused(self):
        self.launch_deferred()
        self.stage_providers()
        for record in ('providers\nxyz\n', f'deferred\n{COMMIT}\n', f'providers\n{COMMIT}\n{COMMIT}\n',
                       f'providers\n\n{COMMIT}\n', f'providers {COMMIT}\n', f'providers\n{COMMIT[:-1]}\n'):
            with self.subTest(record=record):
                self.mode.write_text(record)
                self.assertIn('Unknown installed payout mode', self.deploy(refuse=True))
                self.unchanged()
        self.mode.write_text('deferred\n')
        for release_id in (None, 'abc false\n', f'{COMMIT.upper()} false\n'):
            with self.subTest(release_id=release_id):
                if release_id is None:
                    (self.stage / 'release.id').unlink()
                else:
                    (self.stage / 'release.id').write_text(release_id)
                self.assertIn('release commit', self.deploy(refuse=True))
                self.unchanged()

    def test_a_legacy_provider_install_takes_its_first_upgrade(self):
        self.launch_deferred()
        self.stage_providers()
        self.deploy()
        self.release(OTHER)
        self.deploy()
        self.assertEqual(self.mode.read_text(), 'providers\n')
        # Installed by a release before the mode line and its record.
        self.mode.unlink()
        provider_site = self.site.read_text()
        self.site.write_text(provider_site.split('\n', 1)[1])
        self.deploy(PAYOUTS_CLOSED='{}')
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
        self.assertEqual(self.result, 'routine')
        self.assertEqual(self.mode.read_text(), 'providers\n')
        self.mode.unlink()
        self.site.write_text(provider_site.split('\n', 1)[1])
        self.render('deferred')
        self.policy.write_text(json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'}))
        self.assertIn('recovery routes', self.deploy(refuse=True, PAYOUTS_CLOSED=DEFERRED))
        self.unchanged()
        # Anything else without the record needs the operator.
        self.stage_providers()
        for site in ('# withdrawals=providers\n' + provider_site.split('\n', 1)[1],
                     provider_site.split('\n', 1)[1].replace('127.0.0.3:9575', '127.0.0.3:9999')):
            with self.subTest(site=site[:30]):
                self.site.write_text(site)
                self.assertIn('payout mode record', self.deploy(refuse=True))
                self.unchanged()
        self.site.unlink()
        self.assertIn('payout mode record', self.deploy(refuse=True))
        self.unchanged()
        self.mode.write_text('unknown\n')
        self.assertIn('Unknown installed payout mode', self.deploy(refuse=True))
        self.unchanged()

    def test_an_interrupted_legacy_upgrade_keeps_its_mode(self):
        self.launch_deferred()
        self.stage_providers()
        self.deploy()
        self.release(OTHER)
        self.deploy()
        self.mode.unlink()
        self.site.write_text(self.site.read_text().split('\n', 1)[1])
        # Stopped after replacing the legacy site, before Caddy loaded it.
        self.deploy(refuse=True, INTERRUPT_SITE='1')
        self.assertEqual(self.site.read_text().splitlines()[0], '# withdrawals=providers')
        self.assertEqual(self.mode.read_text(), 'providers\n')
        self.deploy(PAYOUTS_CLOSED='{}')
        self.assertEqual(self.result, 'routine')
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
        self.assertEqual(self.mode.read_text(), 'providers\n')

    def test_upgrade_from_a_release_without_the_metrics(self):
        self.launch_deferred()
        self.ledger.write_text('running ledger')
        (self.host / 'etc/systemd/system/glass-mainnet-metrics.service').unlink()
        self.deploy()
        calls = self.calls.read_text().splitlines()
        stop = next(c for c in calls if c.startswith('stop ') and 'glasscoins-node-mainnet' in c)
        self.assertNotIn('glass-mainnet-metrics', stop)
        self.assertIn('enable glasscoins-node-mainnet glass-mainnet-faucet glass-mainnet-app '
                      'glass-mainnet-payouts glass-mainnet-metrics glass-mainnet-ip-intel.timer '
                      'glass-mainnet-ingress-rollback', calls)
        self.assertTrue(any(c.startswith('start glass-mainnet-faucet') and 'glass-mainnet-metrics' in c
                            for c in calls))
        # Once installed, an upgrade stops it with the rest.
        self.deploy()
        stop = next(c for c in self.calls.read_text().splitlines()
                    if c.startswith('stop ') and 'glasscoins-node-mainnet' in c)
        self.assertIn('glass-mainnet-metrics', stop)

    def test_unexpected_listener_and_mismatched_payout_policy_block_first_start(self):
        self.assertIn('listener', self.deploy(first=True, refuse=True, LISTENER='9550'))
        self.unchanged()
        self.policy.write_text(json.dumps({'network_id': '00' * 32}))
        self.assertIn('policy', self.deploy(first=True, refuse=True))
        self.unchanged()
        self.assertFalse(self.record.exists())
        self.assertFalse(self.wallet.exists())

    def test_failed_payout_preflight_leaves_the_first_start_available(self):
        self.deploy(first=True, refuse=True, FAIL_PAYOUTS='1')
        self.unchanged()
        self.assertFalse(self.wallet.exists())
        self.assertFalse(self.record.exists())
        self.deploy(first=True)
        self.assertIn('another unit', self.deploy(refuse=True, LISTENER='9550'))
        self.unchanged()

    def test_a_validator_key_not_in_place_blocks_either_dispatch(self):
        self.assertIn("validator's key", self.deploy(first=True, refuse=True, FAIL_KEY='1'))
        self.unchanged()
        self.assertFalse(self.record.exists())
        self.assertFalse(self.wallet.exists())
        self.deploy(first=True)
        self.assertEqual((self.host / 'key-checks').read_text().splitlines()[-1],
                         f'{self.config} glass-mainnet-node {self.node} {self.faucet} '
                         f'{self.host}/opt/glass-mainnet')
        self.assertIn("validator's key", self.deploy(refuse=True, FAIL_KEY='1'))
        self.unchanged()

    def test_interrupted_first_start_never_reissues_the_permit(self):
        self.deploy(first=True, refuse=True, INTERRUPT='1')
        self.assertTrue(self.permit.is_file())
        self.assertEqual(self.permit.stat().st_mode & 0o777, 0o600)
        self.assertFalse(self.ledger.exists())
        before = self.permit.stat().st_ino
        for first in (True, False):
            self.deploy(first=first, refuse=True)
            self.assertEqual(self.permit.stat().st_ino, before)
            self.assertFalse(self.ledger.exists())
            self.assertNotIn('start glasscoins-node-mainnet', self.calls.read_text())

    def test_missing_state_cannot_be_recreated_by_either_dispatch(self):
        self.deploy(first=True)
        names = self.faucet / 'names' / NETWORK
        for path in (self.record, self.ledger, self.wallet, self.node / 'courier',
                     names / 'names.json', names / 'used.bin', names / 'escrow'):
            with self.subTest(path=path):
                saved = path.with_name(path.name + '.saved')
                path.rename(saved)
                for first in (False, True):
                    self.deploy(first=first, refuse=True)
                    self.unchanged()
                    self.assertFalse(path.exists())
                saved.rename(path)

    def test_candidate_changes_are_refused_before_stopping_any_service(self):
        self.launch_deferred()
        original = self.config.read_text()
        for field, replacement in [('scan_start_height', '880001'), ('marker', '"aaaa"'),
                                   ('amount', '1'), ('service_key', '"' + 'd3' * 49 + '"'),
                                   ('url', '"https://elsewhere.example"'), ('data_dir', '"/elsewhere"')]:
            with self.subTest(field=field):
                changed = re.sub(rf'(?m)^{field} = .*$', f'{field} = {replacement}', original, count=1)
                self.assertTrue(original != changed, field)
                self.config.write_text(changed)
                self.assertIn('refusing to change', self.deploy(refuse=True))
                self.unchanged()
        self.config.write_text(original)
        (self.stage / 'node-mainnet.env').write_text('changed mock credentials\n')
        self.assertIn('staged publisher', self.deploy(refuse=True))
        self.unchanged()

    def test_the_campaign_schedule_is_fixed_once_installed(self):
        # A first start takes any schedule.
        original = self.config.read_text()
        self.config.write_text(original.replace('campaign_days = 7', 'campaign_days = 8'))
        self.deploy(first=True)
        self.config.write_text(original.replace('campaign_days = 7', 'campaign_days = 8'))
        self.deploy()
        installed = self.config.read_text()
        # The faucet would delete its records as another window's.
        for field, replacement in [('campaign_start', '"2026-12-19"'), ('campaign_days', '7'),
                                   ('campaign_start_hour_utc', '0'), ('campaign_repeat', 'true')]:
            with self.subTest(field=field):
                changed = re.sub(rf'(?m)^{field} = .*$', f'{field} = {replacement}', installed, count=1)
                self.assertNotEqual(installed, changed)
                self.config.write_text(changed)
                stderr = self.deploy(refuse=True)
                self.assertIn(f'refusing to change installed [faucet] {field}', stderr)
                self.assertIn('fixed once installed', stderr)
                self.unchanged()
        self.config.write_text(installed)
        self.deploy()

    def test_matching_configs_cannot_replace_the_recorded_genesis_amount(self):
        self.launch_deferred()
        for path in (self.config, self.etc / CONFIG):
            path.write_text(path.read_text().replace('amount = 2390000', 'amount = 1'))
        self.assertIn('genesis deposit', self.deploy(refuse=True))
        self.unchanged()

    def test_wrong_faucet_wallet_restores_service_without_installing(self):
        self.launch_deferred()
        self.wallet.write_text('ef' * 32)
        (self.stage / 'glass').write_text(COMMAND + '# must not install\n')
        self.assertIn('recipient', self.deploy(refuse=True))
        calls = self.calls.read_text()
        self.assertIn('stop glass-mainnet-faucet\n', calls)
        self.assertIn('start glass-mainnet-faucet\n', calls)
        self.assertNotIn('glasscoins-node-mainnet', calls)
        self.assertEqual(self.binary.read_text(), COMMAND)
        self.assertEqual(self.record.read_text().splitlines(), [NETWORK, '2390000', RECIPIENT])
        self.assertFalse(self.permit.exists())

    def test_upgrades_refuse_incomplete_campaign_records_until_the_campaign_ends(self):
        # The faucet opens the campaign's window from its first start, so
        # the first install records that its records exist.
        self.launch_deferred()
        for name in ('welcomed.json', 'tokens.key', 'issued.json', 'spent.json'):
            self.assertTrue((self.records / name).is_file(), name)
        self.assertEqual(self.marker.read_text(), NETWORK + '\n')
        self.assertEqual(self.marker.stat().st_mode & 0o777, 0o600)
        # A restore that kept the token secret without its spent record
        # would pay redeemed tokens again, and one without its issuance
        # record would enrol accounts again.
        for name in ('spent.json', 'issued.json', 'tokens.key'):
            with self.subTest(name=name):
                saved = (self.records / name).read_text()
                (self.records / name).unlink()
                self.assertIn('Incomplete', self.deploy(refuse=True, TODAY='2026-12-20'))
                self.unchanged()
                (self.records / name).write_text(saved)
        # The root marker outlives a restore that lost all three.
        for name in ('tokens.key', 'issued.json', 'spent.json'):
            (self.records / name).unlink()
        self.assertIn('opened campaign', self.deploy(refuse=True, TODAY='2026-12-25', HOUR='07'))
        self.unchanged()
        self.marker.unlink()
        (self.records / 'tokens.key').write_text('restored alone')
        self.assertIn('Incomplete', self.deploy(refuse=True, TODAY='2026-12-24'))
        self.unchanged()
        (self.records / 'tokens.key').unlink()
        welcomed = self.records / 'welcomed.json'
        welcomed.rename(welcomed.with_name('saved'))
        self.assertIn('welcome record', self.deploy(refuse=True, TODAY='2026-12-26'))
        self.unchanged()
        welcomed.with_name('saved').rename(welcomed)
        # The faucet deletes the secret and records when the campaign ends.
        self.deploy(TODAY='2026-12-25', HOUR='08')
        (self.records / 'tokens.key').write_text('left by an interrupted deletion')
        self.deploy(TODAY='2027-01-10')

    def test_every_faucet_start_runs_the_installed_campaign_check_as_root(self):
        self.deploy(first=True)
        lib = self.host / 'usr/local/lib/glass-mainnet'
        for name in ('check-faucet-records.py', 'node_config.py'):
            self.assertEqual((lib / name).read_bytes(), (self.stage / name).read_bytes(), name)
        unit = (self.host / 'etc/systemd/system/glass-mainnet-faucet.service').read_text()
        pre = re.findall(r'(?m)^ExecStartPre=(.*)$', unit)
        self.assertEqual(pre, ['+/usr/bin/python3 -I /usr/local/lib/glass-mainnet/check-faucet-records.py '
                               '/etc/glasscoins/glass_coins_mainnet.toml /var/lib/glass-mainnet-faucet/faucet/wallet '
                               '/etc/glasscoins/faucet-mainnet-campaign /etc/glasscoins/network-mainnet'])
        # The service's start path, run against this host: a full loss of
        # the window's records after the marker is refused.
        command = pre[0][1:].split()
        command = [re.sub(r'^/(etc|var/lib|usr/local)/', rf'{self.host}/\1/', arg) for arg in command]
        start = lambda today: subprocess.run([sys.executable, *command[1:], today],
                                             capture_output=True, text=True)
        self.assertEqual(start('2026-12-20T00:00:00+00:00').returncode, 0)
        for name in ('tokens.key', 'issued.json', 'spent.json'):
            (self.records / name).unlink()
        refused = start('2026-12-20T00:00:00+00:00')
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('opened campaign', refused.stderr)
        self.assertIn('opened campaign', start('2026-12-25T07:59:59+00:00').stderr)
        self.assertEqual(start('2026-12-25T08:00:00+00:00').returncode, 0)


    def test_routine_upgrades_proceed_while_payouts_are_closed(self):
        self.launch_deferred()
        self.stage_providers()
        self.assertIn('Check glass-mainnet-payouts', self.deploy(refuse=True, PAYOUTS_CLOSED='{}'))
        self.deploy()
        self.release(OTHER)
        self.checks.write_text('')
        recovery = json.dumps({'bridge': '33' * 32, 'gate': {'key': '02'}})
        for closed in ('{}', recovery):
            with self.subTest(closed=closed):
                self.deploy(PAYOUTS_CLOSED=closed)
                self.assertIn('reload caddy', self.calls.read_text())
        self.assertEqual(self.checks.read_text().splitlines(), ['upgrade'] * 2)
        # A closed bridge may answer only `{}` or the recovery fields.
        self.assertIn('Check glass-mainnet-payouts',
                      self.deploy(refuse=True, PAYOUTS_CLOSED=json.dumps({'bridge': '33' * 32, 'min_value': 1})))
        self.deploy()

    APP_FILES = {'server.js': 'server', 'node_modules/pkg/dist/index.js': 'module'}

    def launch_public(self):
        """A launched, public host whose app holds APP_FILES beside dist."""
        self.pack(self.APP_FILES)
        self.launch_deferred()
        self.app = self.host / 'opt/glass-mainnet/app'

    def snapshot(self):
        """Everything a web release may not change, and the installed app."""
        paths = [self.binary, self.etc / CONFIG, self.site, self.mode, self.record,
                 self.etc / 'ingress-mainnet', self.etc / 'sdk-mainnet-builds',
                 *(self.host / 'etc/systemd/system').iterdir(),
                 *(self.host / 'usr/local/lib/glass-mainnet').iterdir(),
                 *(path for path in self.app.rglob('*') if path.is_file())]
        return {path: path.read_bytes() for path in paths}

    def no_service_calls(self):
        # The only host commands recorded besides systemctl are syncs.
        self.assertEqual([call for call in self.calls.read_text().splitlines()
                          if not call.startswith('sync ')], [])

    def test_a_web_release_replaces_dist_alone_without_touching_a_service(self):
        self.launch_public()
        (self.host / 'dist/index.html').write_text('new page')
        self.pack(self.APP_FILES)
        # A native build that differs is neither run nor installed.
        (self.stage / 'glass').write_text('#!/bin/sh\nexit 9\n')
        before = self.snapshot()
        self.deploy(first='web')
        self.assertEqual(self.result, 'web')
        self.no_service_calls()
        self.assertEqual((self.app / 'dist/index.html').read_text(), 'new page')
        after = self.snapshot()
        self.assertEqual({path: data for path, data in after.items() if 'dist' not in path.relative_to(self.host).parts},
                         {path: data for path, data in before.items() if 'dist' not in path.relative_to(self.host).parts})
        self.assertEqual(after[self.app / 'node_modules/pkg/dist/index.js'], b'module')
        self.assertIn('differs from the installed one, which stays in service', self.stdout)
        # The installed binary and config check the app's MORPS key file.
        self.assertEqual((self.host / 'morps-checks').read_text().splitlines()[-1],
                         f'install {self.binary} {self.etc / CONFIG} {self.stage}/app.tar.gz')
        # The replaced files leave with the release directory.
        self.assertEqual(list(self.app.parent.glob('.release.*')), [])
        self.assertEqual((self.etc / 'sdk-mainnet-builds').read_text(), 'abc\n')
        # An unchanged native build is reported as such.
        shutil.copy(self.binary, self.stage / 'glass')
        self.deploy(first='web')
        self.assertIn('matches the installed one', self.stdout)
        self.no_service_calls()

    def test_a_web_release_refuses_anything_beyond_the_static_files(self):
        self.launch_public()
        before = self.snapshot()
        staged = lambda name: self.stage / name
        lib = self.host / 'usr/local/lib/glass-mainnet'
        for path in (self.config, staged('site.caddy'), staged('glass-mainnet-app.service'),
                     staged('glasscoins-node-mainnet.service'), staged('glass-mainnet-ip-intel.timer'),
                     staged('payouts.mjs'), staged('ingress-state.py'), staged('check-faucet-records.py'),
                     self.app / 'withdrawals', lib / 'bitcoin-metrics.py'):
            with self.subTest(path=path):
                original = path.read_bytes()
                path.write_bytes(original + b'\n# changed\n')
                self.assertIn('more than web files', self.deploy(first='web', refuse=True))
                self.no_service_calls()
                path.write_bytes(original)
        for files in ({**self.APP_FILES, 'server.js': 'changed'},
                      {**self.APP_FILES, 'node_modules/pkg/dist/index.js': 'changed'},
                      {**self.APP_FILES, 'extra.js': 'new'}, {'server.js': 'server'}):
            with self.subTest(files=files):
                self.pack(files)
                self.assertIn('more than web files', self.deploy(first='web', refuse=True))
                self.no_service_calls()
        self.assertEqual(self.snapshot(), before)
        self.pack(self.APP_FILES)
        self.deploy(first='web')

    def test_a_web_release_needs_this_installed_public_network(self):
        self.assertIn('installed network', self.deploy(first='web', refuse=True))
        self.no_service_calls()
        self.pack(self.APP_FILES)
        self.deploy(first=True)
        self.app = self.host / 'opt/glass-mainnet/app'
        record = self.etc / 'ingress-mainnet'
        private = record.read_text()
        for state in (private, private.replace('private', 'trial', 1), 'public\n'):
            with self.subTest(state=state[:8]):
                record.write_text(state)
                self.assertIn('needs the public site', self.deploy(first='web', refuse=True))
                self.no_service_calls()
        record.write_text(private)
        self.deploy()
        self.assertEqual(self.result, 'cutover')
        before = self.snapshot()
        network = self.stage / 'network-id'
        network.write_text('ef' * 32 + '\n')
        self.assertIn('Installed network mismatch', self.deploy(first='web', refuse=True))
        network.write_text(NETWORK + '\n')
        installed = self.record.read_text()
        self.record.write_text(installed.replace(NETWORK, 'ef' * 32))
        self.assertIn('Installed network mismatch', self.deploy(first='web', refuse=True))
        self.record.write_text(installed)
        (self.stage / 'release.id').write_text('abc web\n')
        self.assertIn('release commit and mode', self.deploy(first='web', refuse=True))
        self.release(COMMIT)
        self.no_service_calls()
        self.assertEqual(self.snapshot(), before)
        # A host from before the ingress record serves its legacy public site.
        public = record.read_bytes()
        record.unlink()
        self.deploy(first='web')
        self.site.write_text(MAINTENANCE)
        self.assertIn('legacy public site', self.deploy(first='web', refuse=True))
        record.write_bytes(public)

    def test_a_web_release_the_app_does_not_serve_is_swapped_back(self):
        self.launch_public()
        before = self.snapshot()
        (self.host / 'dist/index.html').write_text('new page')
        self.pack(self.APP_FILES)
        self.assertIn('previous files are restored', self.deploy(first='web', refuse=True, FAIL_APP='1'))
        self.no_service_calls()
        self.assertEqual(self.snapshot(), before)
        self.assertFalse((self.app / 'dist/index.html').exists())
        self.assertEqual(list(self.app.parent.glob('.release.*')), [])
        self.deploy(first='web')
        self.assertEqual((self.app / 'dist/index.html').read_text(), 'new page')

    # glass-mainnet-rollback, as installed, against the same fake host.

    def rollback(self, refuse=False, **env):
        self.calls.write_text('')
        env.setdefault('PAYOUTS_CLOSED', DEFERRED)
        command = self.host / 'usr/local/sbin/glass-mainnet-rollback'
        self.assertEqual(command.stat().st_mode & 0o777, 0o700)
        result = subprocess.run([command], env={**self.env, **env}, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode != 0, refuse, result.stdout + result.stderr + self.calls.read_text())
        # The terminal and the install log get the same lines.
        self.assertTrue((self.host / 'var/log/scsv-mainnet-install.log').read_text().endswith(result.stdout))
        self.assertEqual(result.stderr, '')
        return result.stdout

    @property
    def slot(self):
        return self.host / 'opt/glass-mainnet/previous'

    def state(self):
        """The node's and faucet's state and the publisher credential, which nothing rolls back."""
        paths = [self.publisher, self.pin, *sorted((self.host / 'var/lib').rglob('*'))]
        return {path: (path.read_bytes() if path.is_file() else None, path.stat().st_mode, path.stat().st_mtime_ns)
                for path in paths}

    def upgrade(self, commit=OTHER, **env):
        """A routine release with another native build."""
        self.release(commit)
        (self.stage / 'glass').write_text(COMMAND + f'# build {commit}\n')
        self.deploy(**env)
        self.assertEqual(self.result, 'routine')

    def assert_refused(self, message, **env):
        slot = {path: path.read_bytes() for path in self.slot.rglob('*') if path.is_file()}
        self.assertIn(message, self.rollback(refuse=True, **env))
        self.assertEqual([call for call in self.calls.read_text().splitlines() if not call.startswith('sync ')], [])
        self.assertEqual({path: path.read_bytes() for path in self.slot.rglob('*') if path.is_file()}, slot)

    def test_a_routine_install_keeps_what_it_replaces_and_rolls_back(self):
        self.launch_public()
        release = self.etc / 'release-mainnet'
        lib = self.host / 'usr/local/lib/glass-mainnet'
        self.assertEqual(release.read_text(), f'{COMMIT} true\n')
        self.assertEqual((lib / 'formats').read_text(), FORMATS)
        # A first start and a cutover keep nothing.
        self.assertFalse(self.slot.exists())
        self.assertIn('No kept installation', self.rollback(refuse=True))
        units = self.host / 'etc/systemd/system'
        installed = {path: path.read_bytes() for path in
                     [self.binary, self.etc / CONFIG, self.site, self.mode, self.etc / 'sdk-mainnet-builds',
                      *units.iterdir(), *lib.iterdir(), *(p for p in self.app.rglob('*') if p.is_file())]}
        # The release changes the app beside dist and a unit, besides the binary.
        self.pack({**self.APP_FILES, 'server.js': 'next server'})
        unit = self.stage / 'glass-mainnet-app.service'
        unit.write_text(unit.read_text() + '# next\n')
        self.upgrade()
        self.assertEqual((self.app / 'server.js').read_text(), 'next server')
        self.assertTrue((units / unit.name).read_text().endswith('# next\n'))
        self.assertEqual(release.read_text(), f'{OTHER} false\n')
        self.assertEqual(self.slot.stat().st_mode & 0o777, 0o700)
        self.assertEqual((self.slot / 'manifest').read_text(), f'kind routine\nreplaced {COMMIT}\nby {OTHER}\n')
        kept = {self.binary: 'glass', self.etc / CONFIG: CONFIG, self.site: 'site.caddy',
                self.mode: 'payouts-mainnet-mode', self.etc / 'sdk-mainnet-builds': 'sdk-mainnet-builds',
                **{path: f'units/{path.name}' for path in units.iterdir()},
                **{path: f'lib/{path.name}' for path in lib.iterdir() if path.name != 'formats'},
                lib / 'formats': 'formats',
                **{path: f'app/{path.relative_to(self.app)}' for path in self.app.rglob('*') if path.is_file()}}
        self.assertEqual((self.slot / 'release-mainnet').read_text(), f'{COMMIT} true\n')
        for path, name in kept.items():
            with self.subTest(kept=name):
                self.assertEqual((self.slot / name).read_bytes(), installed[path])
        self.assertNotEqual(self.binary.read_bytes(), installed[self.binary])
        self.assertEqual(list(self.app.parent.glob('.release.*')), [])

        state = self.state()
        output = self.rollback()
        self.assertIn(f'Rolled back: {COMMIT} is installed again.', output)
        self.assertEqual(self.state(), state)
        self.assertFalse(self.slot.exists())
        self.assertEqual(list(self.app.parent.glob('.rollback.*')), [])
        for path, data in installed.items():
            with self.subTest(restored=path.name):
                self.assertEqual(path.read_bytes(), data)
        self.assertEqual(release.read_text(), f'{COMMIT} true\n')
        calls = self.calls.read_text().splitlines()
        # The faucet stops first and the kept build derives its recipient;
        # the rest stop and start in the installer's order. The site is
        # unchanged, so Caddy is not reloaded.
        services = [call for call in calls if call.split()[0] in ('stop', 'start')]
        self.assertEqual(services, ['stop glass-mainnet-faucet',
                                    'stop glass-mainnet-ip-intel.timer glass-mainnet-ip-intel glass-mainnet-app '
                                    'glass-mainnet-payouts glasscoins-node-mainnet glass-mainnet-metrics',
                                    'start glasscoins-node-mainnet',
                                    'start glass-mainnet-faucet glass-mainnet-app glass-mainnet-ip-intel.timer '
                                    'glass-mainnet-payouts glass-mainnet-metrics'])
        self.assertIn('daemon-reload', calls)
        self.assertNotIn('reload caddy', calls)
        # A rollback is not itself rolled back; the next release installs as usual.
        self.assertIn('No kept installation', self.rollback(refuse=True))
        self.upgrade()

    def test_a_web_install_keeps_dist_and_rolls_back_without_a_service(self):
        self.launch_public()
        self.upgrade()
        before = self.snapshot()
        (self.host / 'dist/index.html').write_text('new page')
        self.pack(self.APP_FILES)
        self.release(COMMIT)
        (self.stage / 'release.id').write_text(f'{COMMIT} web\n')
        self.deploy(first='web')
        self.assertEqual(self.result, 'web')
        # The web install replaces the routine install's slot.
        self.assertEqual(sorted(path.name for path in self.slot.iterdir()),
                         ['dist', 'formats', 'manifest', 'release-mainnet', 'sdk-mainnet-builds'])
        self.assertEqual((self.slot / 'manifest').read_text(), f'kind web\nreplaced {OTHER}\nby {COMMIT}\n')
        self.assertFalse((self.slot / 'dist/index.html').exists())
        self.assertEqual((self.slot / 'release-mainnet').read_text(), f'{OTHER} false\n')
        self.assertEqual((self.etc / 'release-mainnet').read_text(), f'{COMMIT} web\n')
        state = self.state()
        self.assertIn(f'Rolled back: {OTHER} is installed again.', self.rollback())
        self.no_service_calls()
        self.assertEqual(self.state(), state)
        self.assertFalse((self.app / 'dist/index.html').exists())
        self.assertEqual(self.snapshot(), before)
        self.assertEqual((self.etc / 'release-mainnet').read_text(), f'{OTHER} false\n')
        self.assertFalse(self.slot.exists())

    def test_a_web_rollback_the_app_does_not_serve_is_swapped_back(self):
        self.launch_public()
        (self.host / 'dist/index.html').write_text('new page')
        self.pack(self.APP_FILES)
        (self.stage / 'release.id').write_text(f'{COMMIT} web\n')
        self.deploy(first='web')
        self.assertIn('installed files are served again', self.rollback(refuse=True, FAIL_APP='1'))
        self.no_service_calls()
        self.assertEqual((self.app / 'dist/index.html').read_text(), 'new page')
        self.assertTrue((self.slot / 'manifest').exists())
        self.rollback()

    def test_a_changed_format_refuses_the_rollback(self):
        self.launch_public()
        changed = FORMATS.replace('wallet.rs:KEYFILE_FORMAT 1', 'wallet.rs:KEYFILE_FORMAT 2')
        self.assertNotEqual(changed, FORMATS)
        (self.stage / 'formats').write_text(changed)
        self.upgrade()
        binary = self.binary.read_bytes()
        output = self.rollback(refuse=True)
        self.assertIn('crates/wallet/src/wallet.rs:KEYFILE_FORMAT: installed 2, kept 1', output)
        self.assertIn('A signed log is never rolled back', output)
        self.assert_refused('changed a storage, keyfile or consensus format')
        self.assertEqual(self.binary.read_bytes(), binary)
        # A web release may change a format in the wasm; its rollback is refused the same way.
        (self.stage / 'formats').write_text(FORMATS)
        self.upgrade(COMMIT)
        (self.stage / 'formats').write_text(changed)
        (self.stage / 'release.id').write_text(f'{COMMIT} web\n')
        self.deploy(first='web')
        self.assertEqual((self.host / 'usr/local/lib/glass-mainnet/formats').read_text(), changed)
        self.assert_refused('KEYFILE_FORMAT: installed 2, kept 1')
        # A slot from a release before format records is refused as unknown.
        (self.slot / 'formats').unlink()
        self.assert_refused('its formats are unknown')

    def test_a_rollback_needs_root_the_lock_a_public_site_and_no_permit(self):
        self.launch_public()
        self.upgrade()
        self.assert_refused('as root', USER_ID='1000')
        lock = os.open(self.etc, os.O_RDONLY)
        self.addCleanup(os.close, lock)
        import fcntl
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.assert_refused('An install or rollback is running')
        fcntl.flock(lock, fcntl.LOCK_UN)
        record = self.etc / 'ingress-mainnet'
        public = record.read_text()
        record.write_text(public.replace('public', 'private', 1))
        self.assert_refused('A rollback needs the public site')
        record.write_text(public)
        self.permit.write_text('permit')
        self.assert_refused('first-start permit')
        self.permit.unlink()
        # A unit the release being rolled back added has no kept copy.
        unit = self.slot / 'units/glass-mainnet-metrics.service'
        data = unit.read_bytes()
        unit.unlink()
        self.assert_refused('added glass-mainnet-metrics.service')
        unit.write_bytes(data)
        (self.slot / 'app').rename(self.host / 'app-aside')
        self.assert_refused('incomplete')
        (self.host / 'app-aside').rename(self.slot / 'app')
        self.rollback()

    def test_a_provider_activation_is_never_rolled_back(self):
        self.launch_public()
        self.stage_providers()
        self.deploy()
        self.assertEqual(self.result, 'activation')
        self.assertEqual((self.slot / 'payouts-mainnet-mode').read_text(), 'deferred\n')
        self.assert_refused('Cannot remove payout recovery routes after activation.', PAYOUTS_CLOSED='{}')

    def test_a_provider_site_without_its_record_is_never_rolled_back(self):
        self.launch_public()
        self.upgrade()
        # An activation stopped after Caddy loaded its site, before the record.
        self.stage_providers()
        shutil.copy(self.stage / 'site.caddy', self.site)
        self.assertEqual(self.mode.read_text(), 'deferred\n')
        self.assert_refused('The installed site may have exposed payout routes. Nothing was rolled back')

    def test_a_refused_upgrade_leaves_the_kept_installation(self):
        self.launch_public()
        self.upgrade()
        manifest = (self.slot / 'manifest').read_text()
        kept = (self.slot / 'glass').read_bytes()
        # Refused before anything is replaced: the faucet's recipient differs.
        self.release(COMMIT)
        (self.stage / 'glass').write_text(COMMAND.replace('cat "$wallet" ;;', f'echo {"ef" * 32} ;;'))
        self.assertIn('Unable to verify the original faucet recipient', self.deploy(refuse=True))
        self.assertEqual((self.slot / 'manifest').read_text(), manifest)
        self.assertEqual((self.slot / 'glass').read_bytes(), kept)
        self.assertEqual((self.etc / 'release-mainnet').read_text(), f'{OTHER} false\n')
        self.assertIn(f'Rolled back: {COMMIT} is installed again.', self.rollback())

    def test_a_web_release_the_app_does_not_serve_keeps_the_recorded_formats(self):
        self.launch_public()
        self.upgrade()
        manifest = (self.slot / 'manifest').read_text()
        (self.stage / 'formats').write_text(FORMATS.replace('wallet.rs:KEYFILE_FORMAT 1', 'wallet.rs:KEYFILE_FORMAT 2'))
        self.release(COMMIT)
        (self.stage / 'release.id').write_text(f'{COMMIT} web\n')
        self.assertIn('previous files are restored', self.deploy(first='web', refuse=True, FAIL_APP='1'))
        self.assertEqual((self.host / 'usr/local/lib/glass-mainnet/formats').read_text(), FORMATS)
        self.assertEqual((self.slot / 'manifest').read_text(), manifest)
        self.rollback()

    def test_a_kept_build_that_derives_another_recipient_changes_nothing(self):
        self.launch_public()
        self.upgrade()
        binary = self.binary.read_bytes()
        (self.slot / 'glass').write_text(COMMAND.replace('cat "$wallet" ;;', f'echo {"ef" * 32} ;;'))
        state = self.state()
        self.assertIn('Unable to verify the original faucet recipient', self.rollback(refuse=True))
        self.assertEqual([call for call in self.calls.read_text().splitlines() if call.split()[0] in ('stop', 'start')],
                         ['stop glass-mainnet-faucet', 'start glass-mainnet-faucet'])
        self.assertEqual(self.binary.read_bytes(), binary)
        self.assertEqual(self.state(), state)
        self.assertTrue((self.slot / 'manifest').exists())
        self.assertEqual(list(self.app.parent.glob('.rollback.*')), [])

    def test_a_changed_site_is_restored_through_caddys_reload(self):
        self.launch_public()
        staged = self.stage / 'site.caddy'
        original = staged.read_text()
        staged.write_text(original + '# older\n')
        self.upgrade(COMMIT)
        older = self.site.read_bytes()
        staged.write_text(original)
        self.upgrade()
        newer = self.site.read_bytes()
        # A refused reload keeps the installed site and reports what was restored.
        output = self.rollback(refuse=True, FAIL_RELOAD_MATCH='# older')
        self.assertIn('Caddy refused the mainnet site.', output)
        self.assertIn('Restored: binary scripts config units app services. Not restored: site payout-mode '
                      'formats release-record sdk-list. No further recovery was attempted', output)
        self.assertEqual(self.site.read_bytes(), newer)
        self.assertEqual((self.host / 'live-site').read_bytes(), newer)
        self.assertEqual(len(list(self.app.parent.glob('.rollback.*'))), 1)
        # The administrator inspects the host; a new release sets it right.
        shutil.rmtree(self.slot)
        self.upgrade(COMMIT)
        staged.write_text(original + '# older\n')
        self.upgrade()
        self.rollback()
        self.assertIn('reload caddy', self.calls.read_text().splitlines())
        self.assertEqual(self.site.read_bytes(), self.host.joinpath('live-site').read_bytes())
        self.assertNotIn(b'# older', self.site.read_bytes())

    def test_a_failed_upgrade_rolls_back(self):
        self.launch_public()
        installed = self.binary.read_bytes()
        self.release(OTHER)
        (self.stage / 'glass').write_text(COMMAND + '# broken build\n')
        self.assertIn('Check glass-mainnet-app', self.deploy(refuse=True, FAIL_APP='1'))
        self.assertTrue(self.binary.read_text().endswith('# broken build\n'))
        self.assertEqual((self.slot / 'manifest').read_text(), f'kind routine\nreplaced {COMMIT}\nby {OTHER}\n')
        state = self.state()
        self.assertIn(f'{COMMIT} is installed again', self.rollback())
        self.assertEqual(self.binary.read_bytes(), installed)
        self.assertEqual(self.state(), state)


class FaucetRecordCheck(unittest.TestCase):
    """The check the faucet's unit runs before every start."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        # Installed as the installer does, beside the config reader.
        self.check = root / 'check-faucet-records.py'
        shutil.copy(DEPLOY / 'mainnet/check-faucet-records.py', self.check)
        shutil.copy(DEPLOY / 'node_config.py', root)
        self.config = root / CONFIG
        self.config.write_text('[faucet]\ncampaign_start = "2026-12-18"\ncampaign_days = 7\n'
                               'campaign_repeat = false\n')
        self.records = root / 'wallet'
        self.records.mkdir()
        self.marker = root / 'marker'
        self.network = root / 'network-mainnet'
        self.network.write_text(f'{NETWORK}\n2390000\n{RECIPIENT}\n')

    def run_check(self, today='2026-12-20'):
        return subprocess.run([sys.executable, '-I', self.check, self.config, self.records, self.marker,
                               self.network, today + 'T00:00:00+00:00'], capture_output=True, text=True)

    def files(self, *names):
        for name in ('welcomed.json', 'tokens.key', 'issued.json', 'spent.json'):
            path = self.records / name
            if name in names:
                path.write_text('{}')
            elif path.exists():
                path.unlink()

    def test_first_start_passes_and_whole_records_set_the_marker(self):
        # A first start: no records, no marker, the faucet makes them.
        self.files()
        self.assertEqual(self.run_check().returncode, 0)
        self.assertFalse(self.marker.exists())
        # Records written ahead of the secret, by a stop between them: the
        # faucet decides on their contents.
        for names in (('issued.json',), ('issued.json', 'spent.json')):
            self.files('welcomed.json', *names)
            self.assertEqual(self.run_check().returncode, 0, names)
            self.assertFalse(self.marker.exists())
        self.files('welcomed.json', 'tokens.key', 'issued.json', 'spent.json')
        self.assertEqual(self.run_check().returncode, 0)
        self.assertEqual(self.marker.read_text(), NETWORK + '\n')
        self.assertEqual(self.marker.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.run_check().returncode, 0)

    def test_refuses_lost_records_until_the_campaign_ends(self):
        # Partial sets the faucet never leaves, with or without the marker.
        for names in (('tokens.key',), ('tokens.key', 'issued.json'), ('tokens.key', 'spent.json'),
                      ('spent.json',), ('spent.json', 'tokens.key')):
            with self.subTest(names=names):
                self.files('welcomed.json', *names)
                result = self.run_check()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('Incomplete', result.stderr)
                self.assertFalse(self.marker.exists())
        # An empty file counts as lost.
        self.files('welcomed.json', 'tokens.key', 'issued.json', 'spent.json')
        (self.records / 'spent.json').write_text('')
        self.assertIn('Incomplete', self.run_check().stderr)
        # Once the marker exists, the window's records must all be there.
        self.marker.write_text(NETWORK + '\n')
        self.files('welcomed.json')
        self.assertIn('opened campaign', self.run_check().stderr)
        self.files('welcomed.json', 'issued.json', 'spent.json')
        self.assertIn('Incomplete', self.run_check().stderr)
        self.files('tokens.key', 'issued.json', 'spent.json')
        self.assertIn('welcome record', self.run_check().stderr)
        # The faucet deletes them when the campaign is over.
        self.files('welcomed.json')
        self.assertEqual(self.run_check('2026-12-25').returncode, 0)
        self.files('welcomed.json', 'tokens.key')
        self.assertEqual(self.run_check('2027-01-10').returncode, 0)
        self.files()
        self.assertIn('welcome record', self.run_check('2027-01-10').stderr)
        # A repeating campaign never ends.
        self.config.write_text(self.config.read_text().replace('false', 'true'))
        self.files('welcomed.json')
        self.assertIn('opened campaign', self.run_check('2027-06-01').stderr)

    def test_the_marker_and_its_rename_are_synced(self):
        spec = importlib.util.spec_from_file_location('check_faucet_records', self.check)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        synced = []
        real = os.fsync
        def fsync(descriptor):
            synced.append(os.fstat(descriptor))
            real(descriptor)
        self.files('welcomed.json', 'tokens.key', 'issued.json', 'spent.json')
        with mock.patch.object(module.os, 'fsync', fsync):
            module.check(self.config, self.records, self.marker, self.network,
                         datetime.datetime(2026, 12, 20, tzinfo=datetime.timezone.utc))
        self.assertEqual(self.marker.read_text(), NETWORK + '\n')
        parent = self.marker.parent.stat()
        self.assertEqual([stat.S_ISDIR(item.st_mode) for item in synced], [False, True])
        self.assertEqual((synced[1].st_dev, synced[1].st_ino), (parent.st_dev, parent.st_ino))


if __name__ == '__main__':
    unittest.main()
