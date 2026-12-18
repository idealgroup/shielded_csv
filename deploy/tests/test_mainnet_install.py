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

# Every path used by a service points into HOST. The real rendered TOML is
# unchanged so identity.py checks the same paths as on a deployment.
COMMAND = r'''#!/usr/bin/env bash
set -eu
case ${0##*/} in
  getent|id|sleep) ;;
  sync) echo "sync $*" >> "$HOST/calls" ;;
  caddy)
    # Stops the installer abruptly once the site is in place.
    if [[ -n ${INTERRUPT_CADDY:-} && $* != *--adapter* ]]; then kill -KILL "$PPID"; exit 1; fi ;;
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
      http://127.0.0.3:9580/health) echo '{"chain":"main"}' ;;
      http://127.0.0.3:*/health) ;;
      http://127.0.0.3:9561/lightning/status)
        [[ $* == *%{http_code}* ]] || exit 2
        if [[ -n ${PAYOUTS_CLOSED:-} ]]; then echo 503; else echo 200; fi ;;
      http://127.0.0.3:9550/network.json) cat "$HOST/opt/glass-mainnet/app/dist/network.json" ;;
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
                     self.host / 'etc/systemd/system', dist / 'sdk/abc'):
            path.mkdir(parents=True)
        (caddy / 'Caddyfile').write_text(f'import {caddy}/conf.d/*.caddy\n')
        (self.etc / 'faucet-mainnet.env').write_text('GLASS_FAUCET_GITHUB_SECRET=test\nGLASS_FAUCET_X_SECRET=test\n')
        self.policy = self.etc / 'payouts-mainnet.json'
        self.policy.write_text(json.dumps({'network_id': NETWORK}))
        (self.stage / 'network-id').write_text(NETWORK + '\n')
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
        for name in 'getent id sync sleep caddy install ss ps runuser systemctl curl node date'.split():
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
        source = re.sub(r'(?<!\w)/(etc|var/lib|usr/local|opt)/', rf'{self.host}/\1/', source)
        self.script.write_text(source)
        for path in (DEPLOY / 'keep-sdk-builds.sh', DEPLOY / 'node_config.py',
                     DEPLOY / 'glasscoins-node-mainnet.service', DEPLOY / 'mainnet/identity.py',
                     DEPLOY / 'mainnet/check-faucet-records.py', DEPLOY / 'mainnet/check-discovery.py',
                     DEPLOY / 'mainnet/payouts.mjs', DEPLOY / 'mainnet/bitcoin-metrics.py',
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
        (self.stage / 'morps-release.py').write_text('import sys\nassert sys.argv[1] == "install"\n')
        self.render('providers')
        (dist / 'sdk/manifest.json').write_text('{"glue":"abc/glass_wallet.js"}')
        with tarfile.open(self.stage / 'app.tar.gz', 'w:gz') as archive:
            archive.add(dist, arcname='dist')

    def render(self, mode):
        network = self.host / 'dist/network.json'
        shutil.copy(ROOT / 'web/client/network.json', network)
        subprocess.run([sys.executable, DEPLOY / 'mainnet/render.py', self.stage, network, 'a1b2c3d'],
                       env=dict(os.environ, MAINNET_WALLET_HOST='wallet.example',
                                MAINNET_FAUCET_HOST='faucet.example', MAINNET_SCAN_START_HEIGHT='880000',
                                MAINNET_VALIDATOR_SERVICE_KEY='b0' * 49, MAINNET_GITHUB_CLIENT_ID='github',
                                MAINNET_X_CLIENT_ID='x', MAINNET_MONITOR_SOURCE_IPS='192.0.2.7',
                                MAINNET_WITHDRAWALS=mode), check=True)

    def release(self, commit):
        (self.stage / 'release.id').write_text(f'{commit} false\n')

    def deploy(self, first=False, refuse=False, **env):
        self.calls.write_text('')
        outcome = self.stage / 'install-result'
        outcome.unlink(missing_ok=True)
        result = subprocess.run(['bash', self.script, self.stage, str(first).lower()],
                                env={**self.env, **env}, capture_output=True, text=True, timeout=20)
        if refuse:
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(outcome.exists())
            self.result = None
        else:
            self.assertEqual(result.returncode, 0, result.stderr + self.calls.read_text())
            self.result = outcome.read_text()
            self.assertIn(self.result, ('first\n', 'activation\n', 'routine\n'))
            self.result = self.result.strip()
        return result.stderr

    def unchanged(self):
        self.assertNotRegex(self.calls.read_text(), r'(?m)^(stop|start|restart|reload|enable) ')
        self.assertFalse(self.permit.exists())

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
        (self.stage / 'glass').write_text(COMMAND + '# next build\n')
        self.deploy(LISTENER='9510', OWNER='glasscoins-node-mainnet.service')
        self.assertEqual(self.result, 'routine')
        self.assertTrue(self.binary.read_text().endswith('# next build\n'))
        self.assertEqual((self.host / 'starts').read_text().splitlines(), ['initialized', 'resumed'])
        self.assertEqual(self.wallet.read_text().strip(), RECIPIENT)
        self.assertEqual(self.ledger.read_text(), 'running ledger')
        self.assertEqual(backup.read_text(), 'saved')
        self.assertFalse(self.permit.exists())

    def test_upgrade_from_a_release_without_the_metrics(self):
        self.deploy(first=True)
        self.ledger.write_text('running ledger')
        (self.host / 'etc/systemd/system/glass-mainnet-metrics.service').unlink()
        self.deploy()
        calls = self.calls.read_text().splitlines()
        stop = next(c for c in calls if c.startswith('stop ') and 'glasscoins-node-mainnet' in c)
        self.assertNotIn('glass-mainnet-metrics', stop)
        self.assertIn('enable glasscoins-node-mainnet glass-mainnet-faucet glass-mainnet-app '
                      'glass-mainnet-payouts glass-mainnet-metrics glass-mainnet-ip-intel.timer', calls)
        self.assertTrue(any(c.startswith('start glass-mainnet-faucet') and 'glass-mainnet-metrics' in c
                            for c in calls))
        # Once installed, an upgrade stops it with the rest.
        self.deploy()
        stop = next(c for c in self.calls.read_text().splitlines()
                    if c.startswith('stop ') and 'glasscoins-node-mainnet' in c)
        self.assertIn('glass-mainnet-metrics', stop)

    def test_deferred_launch_then_strict_activation_on_the_original_ledger(self):
        deferred = json.dumps({'withdrawals': 'deferred'})
        pins = json.dumps({'network_id': NETWORK, 'withdrawals': 'deferred'})
        self.render('deferred')
        self.deploy(first=True, refuse=True)
        self.unchanged()
        self.policy.write_text(pins)
        self.deploy(first=True, PAYOUTS_CLOSED=deferred)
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
        self.deploy()
        self.assertIn(':9560', site.read_text())
        self.assertIn(':9575', site.read_text())
        self.assertEqual(self.checks.read_text().splitlines()[-2:], ['first', 'first'])
        self.assertEqual(self.result, 'activation')
        self.assertEqual(self.mode.read_text(), f'providers\n{COMMIT}\n')
        # The provider site and its directory are durable before Caddy loads them.
        calls = self.calls.read_text().splitlines()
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
        # Nor does a site that lost its mode line show it is still deferred.
        provider_site = self.site.read_text()
        for damaged in ('', provider_site.split('\n', 1)[1], '# withdrawals=deferred'[:-1] + '\n'):
            with self.subTest(site=damaged[:30]):
                self.site.write_text(damaged)
                self.assertIn('may have exposed payout routes',
                              self.deploy(refuse=True, PAYOUTS_CLOSED=DEFERRED))
                self.unchanged()
        self.site.write_text(provider_site)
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
        self.deploy(first=True)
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
        self.deploy(first=True)
        self.mode.unlink()
        self.site.write_text(self.site.read_text().split('\n', 1)[1])
        # Stopped after replacing the legacy site, before Caddy loaded it.
        self.deploy(refuse=True, INTERRUPT_CADDY='1')
        self.assertEqual(self.site.read_text().splitlines()[0], '# withdrawals=providers')
        self.assertEqual(self.mode.read_text(), 'providers\n')
        self.deploy(PAYOUTS_CLOSED='{}')
        self.assertEqual(self.result, 'routine')
        self.assertEqual(self.checks.read_text().splitlines()[-1], 'upgrade')
        self.assertEqual(self.mode.read_text(), 'providers\n')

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
        self.deploy(first=True)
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
        self.deploy(first=True)
        for path in (self.config, self.etc / CONFIG):
            path.write_text(path.read_text().replace('amount = 2390000', 'amount = 1'))
        self.assertIn('genesis deposit', self.deploy(refuse=True))
        self.unchanged()

    def test_wrong_faucet_wallet_restores_service_without_installing(self):
        self.deploy(first=True)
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
        self.deploy(first=True)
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
        self.assertIn('Check glass-mainnet-payouts',
                      self.deploy(first=True, refuse=True, PAYOUTS_CLOSED='{}'))
        self.assertEqual((self.host / 'payout-checks').read_text().splitlines(), ['first'])
        recovery = json.dumps({'bridge': '33' * 32, 'gate': {'key': '02'}})
        for closed in ('{}', recovery):
            with self.subTest(closed=closed):
                self.deploy(PAYOUTS_CLOSED=closed)
                self.assertIn('reload caddy', self.calls.read_text())
        self.assertEqual((self.host / 'payout-checks').read_text().splitlines()[1:], ['upgrade'] * 2)
        # A closed bridge may answer only `{}` or the recovery fields.
        self.assertIn('Check glass-mainnet-payouts',
                      self.deploy(refuse=True, PAYOUTS_CLOSED=json.dumps({'bridge': '33' * 32, 'min_value': 1})))
        self.deploy()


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
