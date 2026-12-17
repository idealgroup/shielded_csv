"""The main demo's node install (deploy/install-node.sh): a network that has
started is never reset by a deploy, and a new one starts only under a new
nonce, with the start permit the node needs to start a ledger from nothing.
Runs the script against a temporary directory with stand-ins for systemd,
the node, curl and `shielded_csv faucet address`; no host service is touched."""
import getpass
import grp
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

from deploy_test_support import ROOT, workflow_step
from l2_deploy_test_support import Host

SCRIPT = ROOT / 'deploy/install-node.sh'
UNIT = ROOT / 'deploy/shieldedcsv-node.service'
CONFIG = (ROOT / 'deploy/shielded_csv.toml').read_text()
NONCE = re.search(r'(?m)^nonce = "([0-9a-f]{64})"$', CONFIG).group(1)
AMOUNT = re.search(r'(?m)^amount = ([0-9]+)$', CONFIG).group(1)
PERMIT = '/var/lib/shieldedcsv/permit/first-start'
OTHER_NONCE = '11' * 32
FIRST, SECOND, ELSEWHERE, OLD = 'cd' * 32, 'ce' * 32, 'ef' * 32, 'aa' * 32
STAMP = re.compile(r'^(node|faucet)\.bak-[0-9]{8}T[0-9]{6}Z$')

# The identity `shielded_csv faucet network` prints for a config's nonce under a
# binary of consensus `version`: what the stand-in below prints.
def identity(nonce, version='24'):
    return hashlib.sha256(f'{version}:{nonce}'.encode()).hexdigest()


# `shielded_csv faucet network`: prints the identity of the config's nonce under
# the consensus version SHIELDED_CSV_VERSION (24 by default), logging nothing.
# `shielded_csv faucet address`: prints the keyfile's address, making the keyfile
# (from NEW_ADDRESS) when there is none. SHIELDED_CSV_ADDRESS=fail refuses, as the
# command does for a keyfile of an older format or another network, with
# nothing on stdout; `other` prints another address; `garbled` makes the
# wallet and prints no address. SHIELDED_CSV_INSTALLED_ADDRESS applies the same
# modes to the installed binary instead of the candidate.
FAKE_SHIELDED_CSV = r'''#!/usr/bin/env python3
import hashlib, json, os, pathlib, re, sys
args = sys.argv[1:]
config = pathlib.Path(args[args.index('--config') + 1]).read_text()
if args[-1] == 'network':
    nonce = re.search(r'(?m)^nonce = "(.*)"$', config.split('\n[', 1)[0]).group(1)
    version = os.environ.get('SHIELDED_CSV_VERSION', '24')
    print(hashlib.sha256(f'{version}:{nonce}'.encode()).hexdigest())
    sys.exit(0)
with open(os.environ['SHIELDED_CSV_LOG'], 'a') as log:
    log.write(json.dumps(args) + '\n')
if os.environ.get('RECOVER_CHECK_LOCK') and json.loads(pathlib.Path(os.environ['HOST_STATE']).read_text())['faucet_active']:
    sys.exit('faucet owns the wallet lock')
directory = re.search(r'(?ms)^\[faucet\]$.*?^data_dir = "(.*?)"$', config).group(1)
keyfile = pathlib.Path(directory) / 'wallet/wallet.bin'
mode = os.environ.get('SHIELDED_CSV_INSTALLED_ADDRESS' if pathlib.Path(sys.argv[0]).name == 'shielded_csv'
                      else 'SHIELDED_CSV_ADDRESS', '')
if mode == 'fail':
    print('Error: the faucet keyfile is of an older format', file=sys.stderr)
    sys.exit(1)
if mode == 'other':
    print('ef' * 32)
    sys.exit(0)
if not keyfile.exists():
    keyfile.parent.mkdir(parents=True, exist_ok=True)
    keyfile.write_text(os.environ['NEW_ADDRESS'])
print('not an address' if mode == 'garbled' else keyfile.read_text())
'''

# A clock that moves a day on each call, so that every run has a stamp of
# its own.
DATE = '''#!/bin/sh
n=$(cat "$DATE_COUNTER" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$DATE_COUNTER"
printf '202611%02dT000000Z\\n' "$n"
'''

# `systemctl`, in front of the stand-in host's: each start or restart of the
# node does what the node does with its ledger and start permit, on the
# installed config. On a checkpoint (state.bin in its ledger directory, the
# archive's for this stand-in) it removes any permit and runs; with none, a
# permit holding the config's nonce lets it write the checkpoint and remove
# the permit (NODE_OFFLINE: it cannot reach the DA chain yet and does
# neither); otherwise it exits 77 having written nothing: is-failed, with
# ExecMainStatus 77, and its health checks fail. Each start is logged with
# the permit it found and what it did.
SYSTEMCTL = r'''#!/usr/bin/env python3
import json, os, pathlib, re, sys
args = sys.argv[1:]
refused = pathlib.Path(os.environ['NODE_LOG'] + '.refused')
if args[-1] == 'shieldedcsv-faucet':
    path = pathlib.Path(os.environ['HOST_STATE'])
    loaded = (pathlib.Path(os.environ['SHIELDED_CSV_UNIT_DIR']) / 'shieldedcsv-faucet.service').exists()
    state = json.loads(path.read_text())
    state['calls'].append(['systemctl', *args])
    status = 0
    if args[0] == 'is-active':
        status = 0 if loaded and state['faucet_active'] else 3
    elif args[0] == 'stop':
        if loaded and os.environ.get('FAUCET_STOP_FAIL'):
            status = 1
        else:
            status = 0 if loaded else 5
            state['faucet_active'] = False
    elif args[:3] == ['show', '-p', 'LoadState']:
        print('loaded' if loaded else 'not-found')
    elif args[0] == 'start':
        status = 1 if os.environ.get('FAUCET_START_FAIL') else 0
        state['faucet_active'] = status == 0
    elif args[0] != 'reset-failed':
        raise AssertionError(args)
    path.write_text(json.dumps(state))
    sys.exit(status)
if args[:1] in (['start'], ['restart']) and args[-1] == 'shieldedcsv-node':
    config = (pathlib.Path(os.environ['SHIELDED_CSV_ETC']) / 'shielded_csv.toml').read_text()
    head = config.split('\n[', 1)[0]
    nonce = re.search(r'(?m)^nonce = "(.*)"$', head).group(1)
    permit = pathlib.Path(re.search(r'(?m)^ledger_start_permit = "(.*)"$', head).group(1))
    ledger = pathlib.Path(re.search(r'(?ms)^\[archive\]$.*?^data_dir = "(.*?)"$', config).group(1))
    checkpoint = ledger / 'state.bin'
    found = permit.read_text() if permit.exists() else None
    candidate_status = os.environ.get('CANDIDATE_NODE_FAILURE')
    if candidate_status and args[0] == 'restart':
        outcome = 'failed'
    elif checkpoint.exists():
        permit.unlink(missing_ok=True)
        outcome = 'resumed'
    elif found is not None and found.strip() == nonce:
        if os.environ.get('NODE_OFFLINE'):
            outcome = 'waiting'
        else:
            ledger.mkdir(parents=True, exist_ok=True)
            checkpoint.write_text(f'checkpoint of {nonce}')
            permit.unlink()
            outcome = 'initialised'
    else:
        outcome = 'refused'
    with open(os.environ['NODE_LOG'], 'a') as log:
        log.write(json.dumps(dict(action=args[0], permit=found, outcome=outcome)) + '\n')
    if outcome in ('refused', 'failed'):
        refused.write_text('77' if outcome == 'refused' else candidate_status)
    else:
        refused.unlink(missing_ok=True)
elif refused.exists() and args[-1] == 'shieldedcsv-node':
    if args[:1] == ['is-failed']:
        sys.exit(0)
    if args[:3] == ['show', '-p', 'ExecMainStatus']:
        print(refused.read_text())
        sys.exit(0)
mock = os.environ['MOCK_SYSTEMCTL']
os.execv(mock, [mock, *args])
'''

# `curl`: a node that refused to start answers nothing.
CURL = r'''#!/usr/bin/env python3
import os, pathlib, sys
if pathlib.Path(os.environ['NODE_LOG'] + '.refused').exists():
    sys.exit(7)
mock = os.environ['MOCK_CURL']
os.execv(mock, [mock, *sys.argv[1:]])
'''

STAGED = ['shieldedcsv-node.service', 'shieldedcsv-faucet.service', 'shieldedcsv-prune',
          'shieldedcsv-prune.service', 'shieldedcsv-prune.timer']


class MainNode(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.base = Path(self.temporary.name)
        (self.base / 'host').mkdir()
        self.host = Host(self.base / 'host')
        (self.host.bin / 'date').write_text(DATE)
        self.stage, self.etc, self.units, self.bin, self.var, self.wrap = (
            self.base / name for name in ['stage', 'etc', 'units', 'usr-bin', 'var', 'wrap'])
        for directory in [self.stage, self.etc, self.units, self.bin, self.var, self.wrap]:
            directory.mkdir()
        for name, text in [('systemctl', SYSTEMCTL), ('curl', CURL)]:
            (self.wrap / name).write_text(text)
            (self.wrap / name).chmod(0o755)
        # The start permit, /var/lib/shieldedcsv/permit/first-start on the host.
        self.permit_dir = self.var / 'permit'
        self.permit = self.permit_dir / 'first-start'
        self.node_log = self.base / 'node.log'
        self.records = self.base / 'deploy-state'
        self.record = self.records / 'network'
        self.retired = self.records / 'retired-networks'
        self.log = self.base / 'shielded_csv.log'

    def tearDown(self):
        self.temporary.cleanup()

    def fresh(self):
        """A new host for a subtest."""
        self.tearDown()
        self.setUp()

    def staged(self, nonce=NONCE, change=None):
        config = CONFIG.replace('/var/lib/shieldedcsv/', f'{self.var}/')
        config = config.replace(f'nonce = "{NONCE}"', f'nonce = "{nonce}"')
        return change(config) if change else config

    def run_script(self, statuses='0', nonce=NONCE, change=None, new_address=FIRST, build='1',
                   faucet_active=True, user=None, **env):
        """One deploy: stage the files and run the script on the stand-in
        host, whose node exits with `statuses` (see l2_deploy_test_support).
        `build` tells the staged binary apart from an installed one."""
        (self.stage / 'shielded_csv.toml').write_text(self.staged(nonce, change))
        (self.stage / 'shielded_csv').write_text(f'{FAKE_SHIELDED_CSV}# build {build}\n')
        (self.stage / 'shielded_csv').chmod(0o755)
        (self.stage / 'node.env').write_text('SHIELDED_CSV_DA_SECRET=00\n')
        for name in STAGED:
            (self.stage / name).write_text((ROOT / 'deploy' / name).read_text())
        self.host.state.write_text(json.dumps(dict(calls=[], clock=0, curls=0, restarts=0,
                                                   running=True, faucet_active=faucet_active)))
        self.log.write_text('')
        self.node_log.write_text('')
        Path(f'{self.node_log}.refused').unlink(missing_ok=True)
        return self.host.run(
            SCRIPT, self.stage, EXIT_STATUS=statuses, NEW_ADDRESS=new_address,
            SHIELDED_CSV_ETC=str(self.etc), SHIELDED_CSV_NODE_DIR=str(self.var / 'node'),
            SHIELDED_CSV_RECORD_DIR=str(self.records), SHIELDED_CSV_BIN_DIR=str(self.bin),
            SHIELDED_CSV_UNIT_DIR=str(self.units), SHIELDED_CSV_USER=user or getpass.getuser(),
            SHIELDED_CSV_GROUP=grp.getgrgid(os.getgid()).gr_name, SHIELDED_CSV_LOG=str(self.log),
            SHIELDED_CSV_PERMIT_DIR=str(self.permit_dir), NODE_LOG=str(self.node_log),
            MOCK_SYSTEMCTL=str(self.host.bin / 'systemctl'), MOCK_CURL=str(self.host.bin / 'curl'),
            PATH=f"{self.wrap}:{self.host.env['PATH']}",
            DATE_COUNTER=str(self.base / 'date-counter'), **env)

    def node_starts(self):
        """The node's starts and restarts in the last run, each as (action,
        the permit it found, what it did)."""
        return [tuple(json.loads(line).values()) for line in self.node_log.read_text().splitlines()]

    def files(self, root):
        return {str(p.relative_to(root)): p.read_text() for p in sorted(root.rglob('*')) if p.is_file()}

    def calls(self):
        return self.host.read()['calls']

    def node_actions(self):
        return [call[1] for call in self.calls()
                if call[0] == 'systemctl' and call[-1] == 'shieldedcsv-node']

    def faucet_actions(self):
        actions = [call[1] for call in self.calls() if call[0] == 'systemctl'
                   and call[-1] == 'shieldedcsv-faucet' and call[1] != 'reset-failed']
        # Readiness queries after the restart are separate from the initial
        # activity check which determines whether the installer should restore it.
        return actions[:1] + [action for action in actions[1:] if action != 'is-active']

    def address_calls(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def recipient(self):
        return re.search(r'(?m)^recipient = "(.*)"$', (self.etc / 'shielded_csv.toml').read_text()).group(1)

    def record_of(self, nonce, recipient, version='24'):
        return f'network={identity(nonce, version)}\nnonce={nonce}\nrecipient={recipient}\namount={AMOUNT}\n'

    def permit_syncs(self):
        return [i for i, call in enumerate(self.calls())
                if call == ['sync', str(self.permit), str(self.permit_dir), str(self.var)]]

    def record_syncs(self):
        return [i for i, call in enumerate(self.calls())
                if call == ['sync', str(self.record), str(self.records), str(self.base)]]

    def old_network(self):
        """Data of a network the host ran before it kept a record."""
        for path, text in {'node/archive/ledger.bin': 'old ledger', 'node/.hidden': 'old',
                           'node/courier/mailbox': 'mail', 'faucet/wallet/wallet.bin': OLD}.items():
            (self.var / path).parent.mkdir(parents=True, exist_ok=True)
            (self.var / path).write_text(text)

    def checkpoint(self, nonce=NONCE):
        return {'node/archive/state.bin': f'checkpoint of {nonce}'}

    def started(self):
        """A host whose network has started: the first install, run, and
        the ledger the node then built beside its checkpoint."""
        self.old_network()
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.var / 'node/archive/state.bin').exists())
        (self.var / 'node/archive/ledger.bin').write_text('this network')

    def snapshot(self):
        return (self.files(self.var), self.files(self.records), self.files(self.etc))

    def everything(self):
        return self.snapshot(), self.files(self.bin), self.files(self.units)

    def assert_refused_before_anything_changes(self, result, before, *messages):
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Nothing was changed', result.stderr)
        for message in messages:
            self.assertIn(message, result.stderr)
        self.assertEqual(self.everything(), before)
        self.assertEqual(self.calls(), [])
        self.assertEqual(self.address_calls(), [])
        self.assertEqual(self.node_starts(), [])

    def test_first_install_sets_the_old_data_aside_and_starts_the_ledger_under_a_permit(self):
        self.old_network()
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        files = self.files(self.var)
        # The old network's data is in dated backups, all but the courier's;
        # the node initialised the new ledger and consumed its permit.
        self.assertEqual(files, {
            'faucet.bak-20261101T000000Z/wallet/wallet.bin': OLD,
            'faucet/wallet/wallet.bin': FIRST,
            'node.bak-20261101T000000Z/.hidden': 'old',
            'node.bak-20261101T000000Z/archive/ledger.bin': 'old ledger',
            'node/courier/mailbox': 'mail',
            **self.checkpoint(),
        })
        # Names shieldedcsv-prune takes for backups; the permit's directory
        # is not one of them.
        backups = sorted(p.name for p in self.var.glob('*.bak-*'))
        self.assertEqual(len(backups), 2)
        for name in backups:
            self.assertRegex(name, STAMP)
        self.assertIn('for d in /var/lib/shieldedcsv/*.bak-*; do', (ROOT / 'deploy/shieldedcsv-prune').read_text())
        self.assertTrue(self.permit_dir.is_dir())
        self.assertEqual(self.permit_dir.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.permit_dir.stat().st_uid, os.getuid())
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
        self.assertEqual(self.recipient(), FIRST)
        self.assertNotIn('recipient = "FAUCET_ADDRESS"', (self.etc / 'shielded_csv.toml').read_text())
        self.assertFalse((self.etc / 'shielded_csv.toml.new').exists())
        # The permit is synced before the record, the record before the
        # config naming it is installed, and both before the node starts.
        calls = self.calls()
        start = calls.index(['systemctl', 'start', 'shieldedcsv-node'])
        installed = calls.index(['sync', str(self.etc / 'shielded_csv.toml'), str(self.etc)])
        self.assertEqual(len(self.permit_syncs()), 1)
        self.assertEqual(len(self.record_syncs()), 1)
        self.assertLess(self.permit_syncs()[0], self.record_syncs()[0])
        self.assertLess(self.record_syncs()[0], installed)
        self.assertLess(installed, start)
        # The node's first start found the permit naming its nonce and
        # initialised the ledger; the permit is gone with that.
        self.assertEqual(self.node_starts(), [('start', NONCE + '\n', 'initialised')])
        self.assertFalse(self.permit.exists())
        # A host with no record has no nonce to retire.
        self.assertFalse(self.retired.exists())
        # The node stopped before anything moved, then started once.
        self.assertEqual(self.node_actions().count('start'), 1)
        self.assertNotIn('restart', self.node_actions())
        self.assertLess(self.node_actions().index('stop'), self.node_actions().index('start'))
        self.assertEqual(len(self.address_calls()), 1)
        for name in ['shieldedcsv-node.service', 'shieldedcsv-faucet.service']:
            self.assertTrue((self.units / name).exists())
        self.assertFalse((self.units / 'shieldedcsv-prune.timer').exists())
        self.assertFalse((self.bin / 'shieldedcsv-node-guard').exists())
        self.assertTrue((self.etc / 'node.env').exists())
        self.assertFalse((self.stage / 'node.env').exists())

    def test_a_clean_host_has_nothing_to_set_aside(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.var.glob('*.bak-*')), [])
        self.assertEqual(self.files(self.var), {'faucet/wallet/wallet.bin': FIRST, **self.checkpoint()})
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))

    def test_a_redeploy_under_the_same_nonce_writes_no_permit_and_leaves_none(self):
        for stray in [None, NONCE, OTHER_NONCE]:
            with self.subTest(stray_permit=stray):
                self.fresh()
                try:
                    self.started()
                    if stray:
                        self.permit.write_text(stray + '\n')
                    before = self.files(self.var)
                    before.pop('permit/first-start', None)
                    result = self.run_script(new_address=SECOND)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(self.files(self.var), before)
                    self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
                    self.assertEqual(self.recipient(), FIRST)
                    self.assertEqual(self.node_actions().count('restart'), 1)
                    self.assertNotIn('stop', self.node_actions())
                    self.assertNotIn('start', self.node_actions())
                    self.assertEqual(len(self.address_calls()), 1)
                    # The node resumed on its checkpoint and removed any
                    # permit it found; the deploy wrote none.
                    self.assertEqual(self.node_starts(), [('restart', stray and stray + '\n', 'resumed')])
                    self.assertEqual(self.permit_syncs(), [])
                    self.assertEqual(self.record_syncs(), [])
                    self.assertFalse(self.permit.exists())
                finally:
                    self.tearDown()

    def test_candidate_address_failure_preserves_the_installed_network_and_faucet(self):
        for mode in ['other', 'fail']:
            for active in [True, False]:
                with self.subTest(mode=mode, faucet_active=active):
                    self.fresh()
                    self.started()
                    before = self.everything()
                    result = self.run_script(change=lambda c: c.replace('retention = 400', 'retention = 500'),
                                             build='2', SHIELDED_CSV_ADDRESS=mode, faucet_active=active)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('Could not verify the faucet wallet', result.stderr)
                    self.assertIn('Nothing was reset', result.stderr)
                    self.assertEqual(self.everything(), before)
                    self.assertEqual(self.node_actions(), ['is-active'] if active else [])
                    self.assertEqual(self.faucet_actions(), ['is-active', 'stop'] + (['start'] if active else []))
                    self.assertEqual(self.host.read()['faucet_active'], active)
                    expected = [['faucet', '--config', str(self.etc / 'shielded_csv.toml.new'), 'address']]
                    if active:
                        expected.append(['faucet', '--config', str(self.etc / 'shielded_csv.toml'), 'address'])
                        self.assertIn('Started the previously running faucet', result.stderr)
                    self.assertEqual(self.address_calls(), expected)

    def test_a_missing_faucet_wallet_is_refused_without_stopping_the_service(self):
        self.started()
        (self.var / 'faucet/wallet/wallet.bin').unlink()
        before = self.everything()
        result = self.run_script(build='2')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('it has no wallet', result.stderr)
        self.assertEqual(self.everything(), before)
        self.assertEqual(self.calls(), [])
        self.assertEqual(self.address_calls(), [])

    def test_the_installed_faucet_stays_stopped_if_its_wallet_cannot_be_verified(self):
        for mode in ['other', 'fail']:
            with self.subTest(mode=mode):
                self.fresh()
                self.started()
                before = self.everything()
                result = self.run_script(build='2', SHIELDED_CSV_ADDRESS='fail', SHIELDED_CSV_INSTALLED_ADDRESS=mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('could not verify the recorded faucet wallet', result.stderr)
                self.assertEqual(self.everything(), before)
                self.assertEqual(self.faucet_actions(), ['is-active', 'stop'])
                self.assertFalse(self.host.read()['faucet_active'])

    def test_a_failed_faucet_stop_aborts_the_candidate_check(self):
        self.started()
        before = self.everything()
        result = self.run_script(build='2', FAUCET_STOP_FAIL='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Could not stop shieldedcsv-faucet', result.stderr)
        self.assertEqual(self.everything(), before)
        self.assertEqual(self.faucet_actions(), ['is-active', 'stop', 'show'])
        self.assertEqual(self.address_calls(), [])
        self.assertTrue(self.host.read()['faucet_active'])

    def test_the_deploy_reports_a_failed_faucet_restore(self):
        self.started()
        before = self.everything()
        result = self.run_script(build='2', SHIELDED_CSV_ADDRESS='fail', FAUCET_START_FAIL='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Could not start the previously running faucet', result.stderr)
        self.assertEqual(self.everything(), before)
        self.assertEqual(self.faucet_actions(), ['is-active', 'stop', 'start'])

    def test_preserve_mode_requires_a_matching_record_before_anything_changes(self):
        for mode in ['missing', 'different nonce', 'different version', 'record nonce disagrees', 'invalid flag']:
            with self.subTest(mode=mode):
                self.fresh()
                self.started()
                if mode == 'missing':
                    self.record.unlink()
                elif mode == 'record nonce disagrees':
                    self.record.write_text(self.record.read_text().replace(f'nonce={NONCE}', f'nonce={OTHER_NONCE}'))
                before = self.everything()
                result = self.run_script(nonce=OTHER_NONCE if mode == 'different nonce' else NONCE,
                                         SHIELDED_CSV_VERSION='25' if mode == 'different version' else '24',
                                         SHIELDED_CSV_REQUIRE_EXISTING_NETWORK='yes' if mode == 'invalid flag' else '1')
                self.assert_refused_before_anything_changes(result, before, 'SHIELDED_CSV_REQUIRE_EXISTING_NETWORK')
                if mode in ('different nonce', 'different version'):
                    self.assertIn('Deploy from main with reset_network=true', result.stderr)

    def test_a_host_without_the_services_user_is_refused_before_anything_changes(self):
        for require_existing in ['0', '1']:
            with self.subTest(require_existing=require_existing):
                self.fresh()
                before = self.everything()
                result = self.run_script(user='no-such-shielded-csv-user',
                                         SHIELDED_CSV_REQUIRE_EXISTING_NETWORK=require_existing)
                self.assert_refused_before_anything_changes(result, before, 'no user no-such-shielded-csv-user')

    def test_preserve_mode_allows_a_redeploy_of_the_recorded_network(self):
        self.started()
        before = self.snapshot()
        result = self.run_script(SHIELDED_CSV_REQUIRE_EXISTING_NETWORK='1')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(self.node_starts(), [('restart', None, 'resumed')])
        self.assertEqual(self.permit_syncs(), [])
        self.assertEqual(self.record_syncs(), [])

    def test_a_node_that_cannot_resume_fails_the_deploy_with_its_data_in_place(self):
        for status in ['65', '66', '77', '1']:
            with self.subTest(status=status):
                self.fresh()
                try:
                    self.started()
                    before = self.files(self.var), self.files(self.records)
                    result = self.run_script(statuses=status, new_address=SECOND)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f'exit status {status}', result.stderr)
                    self.assertEqual('no ledger checkpoint and no start permit' in result.stderr, status == '77')
                    self.assertIn('never starts a started network over', result.stderr)
                    self.assertIn('new nonce in deploy/shielded_csv.toml', result.stderr)
                    self.assertEqual((self.files(self.var), self.files(self.records)), before)
                    self.assertEqual(list(self.var.glob('*.bak-2026110[2-9]*')), [])
                    self.assertEqual(self.recipient(), FIRST)
                    # Restarted once, never stopped for a reset or started again.
                    self.assertEqual([a for a in self.node_actions() if a in ['stop', 'start', 'restart']], ['restart'])
                    self.assertEqual(len(self.address_calls()), 1)
                finally:
                    self.tearDown()

    def test_failed_candidate_node_restores_the_previous_runtime_and_faucet(self):
        self.started()
        before = self.everything()
        result = self.run_script(build='2', CANDIDATE_NODE_FAILURE='65',
                                 change=lambda config: config.replace('retention = 400', 'retention = 500'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('exit status 65', result.stderr)
        self.assertIn('Started the previously running faucet', result.stderr)
        self.assertEqual(self.node_starts(), [('restart', None, 'failed'), ('start', None, 'resumed')])
        self.assertTrue(self.host.read()['faucet_active'])
        self.assertEqual(len(self.address_calls()), 2)
        self.assertEqual(self.everything(), before)
        self.assertEqual(list(self.records.glob('.previous-release.*')), [])

    def test_failed_candidate_node_restores_the_node_when_the_faucet_was_stopped(self):
        for unit_present in (True, False):
            with self.subTest(unit_present=unit_present):
                self.fresh()
                self.started()
                if not unit_present:
                    (self.units / 'shieldedcsv-faucet.service').unlink()
                (self.bin / 'shieldedcsv-prune').write_text('previous pruner')
                (self.units / 'shieldedcsv-prune.service').write_text('previous prune service')
                (self.units / 'shieldedcsv-prune.timer').write_text('previous prune timer')
                before = self.everything()

                result = self.run_script(build='2', CANDIDATE_NODE_FAILURE='65', faucet_active=False)

                self.assertNotEqual(result.returncode, 0)
                self.assertIn('Restored the previous main node on the recorded network', result.stderr)
                self.assertNotIn('could not resume', result.stderr)
                self.assertEqual(self.node_starts(), [('restart', None, 'failed'), ('start', None, 'resumed')])
                self.assertTrue(self.host.read()['running'])
                self.assertFalse(self.host.read()['faucet_active'])
                self.assertEqual(len(self.address_calls()), 1)
                self.assertEqual(self.everything(), before)
                self.assertFalse(any('shieldedcsv-prune.timer' in call for call in self.calls()))

    def test_failed_candidate_node_does_not_start_an_unverified_previous_faucet(self):
        self.started()
        before = self.files(self.var)
        result = self.run_script(build='2', CANDIDATE_NODE_FAILURE='65', SHIELDED_CSV_INSTALLED_ADDRESS='other')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('could not verify the recorded faucet wallet', result.stderr)
        self.assertNotIn('Started the previously running faucet', result.stderr)
        self.assertEqual(self.node_starts(), [('restart', None, 'failed'), ('start', None, 'resumed')])
        self.assertFalse(self.host.read()['faucet_active'])
        self.assertEqual(self.files(self.var), before)

    def test_a_started_network_whose_ledger_is_lost_is_refused_by_the_node(self):
        def remove_checkpoint():
            (self.var / 'node/archive/state.bin').unlink()

        def remove_archive():
            for path in sorted((self.var / 'node/archive').rglob('*'), reverse=True):
                path.unlink() if path.is_file() else path.rmdir()
            (self.var / 'node/archive').rmdir()

        def stray_permit():
            remove_archive()
            self.permit.write_text(OTHER_NONCE + '\n')
        cases = {
            'checkpoint removed': (remove_checkpoint, None),
            'archive directory removed': (remove_archive, None),
            'a permit naming another nonce': (stray_permit, None),
            # The node would open a ledger in another, empty directory.
            'ledger moved by the config': (lambda: None, lambda c: c.replace(
                f'data_dir = "{self.var}/node/archive"', f'data_dir = "{self.var}/node/ledger"')),
        }
        for name, (damage, change) in cases.items():
            with self.subTest(name):
                self.fresh()
                try:
                    self.started()
                    damage()
                    before = self.files(self.var), self.files(self.records)
                    result = self.run_script(change=change, new_address=SECOND)
                    self.assertNotEqual(result.returncode, 0)
                    for message in ['exit status 77', 'no ledger checkpoint and no start permit',
                                    'Nothing was reset', 'no new wallet or start permit',
                                    'never starts a started network over', 'new nonce in deploy/shielded_csv.toml']:
                        self.assertIn(message, result.stderr)
                    # Nothing moved, no permit written or removed, the
                    # record untouched; the node's refusal ended the wait.
                    self.assertEqual((self.files(self.var), self.files(self.records)), before)
                    self.assertEqual(list(self.var.glob('*.bak-2026110[2-9]*')), [])
                    self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
                    self.assertEqual(self.permit_syncs(), [])
                    self.assertFalse(self.retired.exists())
                    found = OTHER_NONCE + '\n' if name == 'a permit naming another nonce' else None
                    expected = [('restart', found, 'refused')]
                    if name != 'a permit naming another nonce':
                        expected.append(('start', None, 'resumed' if name == 'ledger moved by the config' else 'refused'))
                    self.assertEqual(self.node_starts(), expected)
                    self.assertEqual([call for call in self.calls() if call[0] == 'sleep'], [])
                    self.assertEqual(self.host.read()['faucet_active'], name == 'ledger moved by the config')
                finally:
                    self.tearDown()

    def test_a_new_nonce_starts_a_new_network(self):
        self.started()
        result = self.run_script(nonce=OTHER_NONCE, new_address=SECOND)
        self.assertEqual(result.returncode, 0, result.stderr)
        files = self.files(self.var)
        self.assertEqual(files['node.bak-20261102T000000Z/archive/ledger.bin'], 'this network')
        self.assertEqual(files['node.bak-20261102T000000Z/archive/state.bin'], f'checkpoint of {NONCE}')
        self.assertEqual(files['faucet.bak-20261102T000000Z/wallet/wallet.bin'], FIRST)
        self.assertEqual(files['faucet/wallet/wallet.bin'], SECOND)
        self.assertEqual(files['node/courier/mailbox'], 'mail')
        self.assertEqual(files['node/archive/state.bin'], f'checkpoint of {OTHER_NONCE}')
        self.assertNotIn('node/archive/ledger.bin', files)
        self.assertEqual(self.record.read_text(), self.record_of(OTHER_NONCE, SECOND))
        self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
        self.assertEqual(self.recipient(), SECOND)
        self.assertEqual(self.node_starts(), [('start', OTHER_NONCE + '\n', 'initialised')])
        self.assertFalse(self.permit.exists())
        # Retired, then stopped, then the permit, then the record.
        calls = self.calls()
        retired = calls.index(['sync', str(self.retired), str(self.records), str(self.base)])
        stop = calls.index(['systemctl', 'stop', 'shieldedcsv-node'])
        self.assertLess(retired, stop)
        self.assertLess(stop, self.permit_syncs()[0])
        self.assertLess(self.permit_syncs()[0], self.record_syncs()[0])

    def test_a_consensus_bump_under_the_same_nonce_starts_a_new_network(self):
        self.started()
        result = self.run_script(new_address=SECOND, build='2', SHIELDED_CSV_VERSION='25')
        self.assertEqual(result.returncode, 0, result.stderr)
        files = self.files(self.var)
        self.assertEqual(files['node.bak-20261102T000000Z/archive/ledger.bin'], 'this network')
        self.assertEqual(files['faucet.bak-20261102T000000Z/wallet/wallet.bin'], FIRST)
        self.assertEqual(files['faucet/wallet/wallet.bin'], SECOND)
        self.assertEqual(files['node/courier/mailbox'], 'mail')
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, SECOND, version='25'))
        self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
        self.assertEqual(self.recipient(), SECOND)
        # The permit names the nonce, which the node checks; it is consumed.
        self.assertEqual(self.node_starts(), [('start', NONCE + '\n', 'initialised')])
        self.assertFalse(self.permit.exists())
        self.assertTrue((self.bin / 'shielded_csv').read_text().endswith('# build 2\n'))
        # A rollback to the binary before, under the same config, names the
        # retired network.
        before = self.everything()
        result = self.run_script(new_address=ELSEWHERE)
        self.assert_refused_before_anything_changes(result, before, 'named a network this host ran before')

    def test_a_config_without_a_valid_nonce_deposit_permit_or_directory_fails_before_anything_changes(self):
        nonce_line = f'nonce = "{NONCE}"\n'
        permit_line = lambda: f'ledger_start_permit = "{self.var}/permit/first-start"\n'
        changes = [
            lambda c: c.replace(nonce_line, ''),
            lambda c: c.replace(nonce_line, nonce_line.upper().replace('NONCE', 'nonce')),
            lambda c: c.replace(nonce_line, f'nonce = "{NONCE[:62]}"\n'),
            lambda c: c.replace(nonce_line, nonce_line + f'nonce = "{OTHER_NONCE}"\n'),
            lambda c: c.replace(nonce_line, '') + f'\n[extra]\nnonce = "{NONCE}"\n',
            lambda c: c.replace('recipient = "FAUCET_ADDRESS"', f'recipient = "{FIRST}"'),
            lambda c: c.replace(f'amount = {AMOUNT}', 'amount = "lots"'),
            lambda c: c.replace(f'{self.var}/node/courier', f'{self.var}/courier'),
            # No start permit, another one, or one in a table.
            lambda c: c.replace(permit_line(), ''),
            lambda c: c.replace(permit_line(), f'ledger_start_permit = "{self.var}/node/first-start"\n'),
            lambda c: c.replace(permit_line(), f'ledger_start_permit = "{self.var}/faucet/first-start"\n'),
            lambda c: c.replace(permit_line(), '') + f'\n[extra]\n{permit_line()}',
            # A faucet directory holding the permit's.
            lambda c: c.replace(f'data_dir = "{self.var}/faucet"', f'data_dir = "{self.var}"'),
            # A ledger directory outside the node's, which a new network
            # would not set aside, or in the courier's, which it keeps.
            lambda c: c.replace(f'data_dir = "{self.var}/node/archive"', f'data_dir = "{self.var}/archive"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node/archive"', f'data_dir = "{self.var}/node/courier/ledger"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node/archive"', f'data_dir = "{self.var}/node"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node/vrpc"', f'data_dir = "{self.var}/vrpc"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node/publisher"', f'data_dir = "{self.var}/node/courier"'),
            # The validator's leaf stores or key file where a new network
            # would move or rewrite them, or not an absolute path.
            lambda c: c.replace(f'data_dir = "{self.var}/node-validator"', f'data_dir = "{self.var}/node/validator"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node-validator"', f'data_dir = "{self.var}/faucet/validator"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node-validator"', f'data_dir = "{self.permit_dir}/validator"'),
            lambda c: c.replace(f'data_dir = "{self.var}/node-validator"', 'data_dir = "validator"'),
            lambda c: c.replace(f'service_key_file = "{self.var}/node-validator-key/node-service.key"',
                                f'service_key_file = "{self.var}/node/service.key"'),
        ]
        for started in [False, True]:
            for index, change in enumerate(changes):
                with self.subTest(started=started, case=index):
                    self.fresh()
                    try:
                        if started:
                            self.started()
                        else:
                            self.old_network()
                        before = self.everything()
                        result = self.run_script(change=change, new_address=SECOND)
                        self.assert_refused_before_anything_changes(result, before)
                    finally:
                        self.tearDown()

    def test_the_checked_in_config_names_the_permit_outside_every_moved_directory(self):
        head = CONFIG.split('\n[', 1)[0]
        self.assertIn(f'\nledger_start_permit = "{PERMIT}"\n', head)
        self.assertIn(f'SHIELDED_CSV_PERMIT_DIR:-{PERMIT.rsplit("/", 1)[0]}}}', SCRIPT.read_text())
        for section in ['faucet', 'courier', 'archive', 'vrpc', 'publisher']:
            directory = re.search(rf'(?ms)^\[{section}\]$.*?^data_dir = "(.*?)"$', CONFIG).group(1)
            self.assertFalse(PERMIT.startswith(directory + '/'), section)
        self.assertFalse(PERMIT.startswith('/var/lib/shieldedcsv/node/'))
        self.assertNotRegex(PERMIT, r'\.bak-')

    def test_a_started_network_keeps_its_amount_and_an_unreadable_record_stops_the_deploy(self):
        cases = [
            dict(change=lambda c: c.replace(f'amount = {AMOUNT}', 'amount = 1')),
            dict(record='nonce=' + NONCE + '\n'),
            dict(record='garbage\n'),
            dict(record=self.record_of(NONCE, FIRST) + 'extra=1\n'),
            dict(record=self.record_of(NONCE, FIRST) + 'started=yes\n'),
            dict(record=self.record_of(NONCE, FIRST) + 'started=no\n'),
            dict(record=self.record_of(NONCE, FIRST) + 'nonce=' + NONCE + '\n'),
            dict(record=self.record_of(NONCE, FIRST).replace(f'amount={AMOUNT}', 'amount=lots')),
        ]
        for nonce in [NONCE, OTHER_NONCE]:
            for index, case in enumerate(cases):
                if nonce != NONCE and 'change' in case:
                    continue
                with self.subTest(nonce=nonce, case=index):
                    self.fresh()
                    try:
                        self.started()
                        if 'record' in case:
                            self.record.write_text(case['record'])
                        before = self.everything()
                        result = self.run_script(nonce=nonce, change=case.get('change'), new_address=SECOND)
                        self.assert_refused_before_anything_changes(result, before)
                    finally:
                        self.tearDown()

    def test_a_first_install_cut_short_after_the_record_initialises_under_the_surviving_permit(self):
        for lose_config in [False, True]:
            with self.subTest(lose_config=lose_config):
                self.fresh()
                try:
                    self.old_network()
                    # Cut short after the record and the config, before the
                    # node starts.
                    result = self.run_script(FAIL_PRE_ACTIVATION='daemon-reload')
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
                    self.assertEqual(self.node_starts(), [])
                    self.assertEqual(self.permit.read_text(), NONCE + '\n')
                    self.assertFalse((self.var / 'node/archive/state.bin').exists())
                    if lose_config:
                        # As if cut short between the record and the config.
                        (self.etc / 'shielded_csv.toml').unlink()
                        (self.units / 'shieldedcsv-faucet.service').unlink()
                    before = self.files(self.var)
                    result = self.run_script(new_address=SECOND)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    # The recorded network: same wallet, no new permit; the
                    # node initialises under the one the first run wrote.
                    del before['permit/first-start']
                    self.assertEqual(self.files(self.var), {**before, **self.checkpoint()})
                    self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
                    self.assertEqual(self.recipient(), FIRST)
                    self.assertEqual(self.node_starts(), [('restart', NONCE + '\n', 'initialised')])
                    self.assertEqual(self.permit_syncs(), [])
                    self.assertFalse(self.permit.exists())
                    self.assertEqual(len(self.address_calls()), 1)
                    if lose_config:
                        self.assertEqual(self.faucet_actions(), ['is-active', 'stop', 'show'])
                finally:
                    self.tearDown()

    def test_a_first_install_cut_short_before_the_record_starts_the_new_network_again(self):
        # Before the permit: the wallet is made, but prints no address.
        # After it: the record's directory cannot be made.
        for cut in ['before the permit', 'after the permit']:
            with self.subTest(cut):
                self.fresh()
                try:
                    self.old_network()
                    if cut == 'before the permit':
                        result = self.run_script(SHIELDED_CSV_ADDRESS='garbled')
                    else:
                        self.records.write_text('in the way')
                        result = self.run_script()
                        self.records.unlink()
                        self.assertEqual(self.permit.read_text(), NONCE + '\n')
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(self.record.exists())
                    self.assertFalse((self.etc / 'shielded_csv.toml').exists(), 'no config of the old network is left to start')
                    self.assertEqual(self.node_starts(), [])
                    result = self.run_script(new_address=SECOND)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    files = self.files(self.var)
                    # The wallet no record names is set aside with the rest;
                    # the permit is rewritten, then consumed; the record and
                    # the config name the wallet in place.
                    self.assertEqual(files['faucet.bak-20261102T000000Z/wallet/wallet.bin'], FIRST)
                    self.assertEqual(files['faucet/wallet/wallet.bin'], SECOND)
                    self.assertEqual(files['node/courier/mailbox'], 'mail')
                    self.assertEqual(len(self.permit_syncs()), 1)
                    self.assertEqual(self.node_starts(), [('start', NONCE + '\n', 'initialised')])
                    self.assertFalse(self.permit.exists())
                    self.assertEqual(self.record.read_text(), self.record_of(NONCE, SECOND))
                    self.assertEqual(self.recipient(), SECOND)
                finally:
                    self.tearDown()

    def test_a_first_start_that_stays_unhealthy_keeps_its_permit_and_the_nonce(self):
        self.old_network()
        # The node cannot reach the DA chain yet: it neither initialises nor
        # answers.
        result = self.run_script(statuses='0,1', NODE_OFFLINE='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the new network's node is not healthy", result.stderr)
        self.assertIn('start permit', result.stderr)
        self.assertIn('initialises it under the same permit', result.stderr)
        self.assertEqual(self.node_starts(), [('start', NONCE + '\n', 'waiting')])
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
        # The permit stays, the node's to remove, on disk.
        self.assertEqual(self.permit.read_text(), NONCE + '\n')
        self.assertEqual(self.permit.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.permit.stat().st_uid, os.getuid())
        self.assertFalse((self.var / 'node/archive/state.bin').exists())
        # A later deploy under the same nonce, with the DA chain reachable:
        # the recorded network, whose node initialises under that permit.
        before = self.files(self.var)
        del before['permit/first-start']
        result = self.run_script(new_address=SECOND)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.files(self.var), {**before, **self.checkpoint()})
        self.assertEqual(self.node_starts(), [('restart', NONCE + '\n', 'initialised')])
        self.assertEqual(self.permit_syncs(), [])
        self.assertFalse(self.permit.exists())
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
        self.assertFalse(self.retired.exists())
        # From here on a lost ledger is refused.
        (self.var / 'node/archive/state.bin').unlink()
        result = self.run_script(new_address=SECOND)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('no ledger checkpoint and no start permit', result.stderr)
        self.assertEqual(self.node_starts(), [('restart', None, 'refused'), ('start', None, 'refused')])
        self.assertFalse(self.host.read()['faucet_active'])

    def test_a_retired_nonce_never_names_a_network_again(self):
        self.started()
        result = self.run_script(nonce=OTHER_NONCE, new_address=SECOND)
        self.assertEqual(result.returncode, 0, result.stderr)
        (self.var / 'node/archive/ledger.bin').write_text('the second network')
        # A rollback to the first nonce.
        before = self.everything()
        result = self.run_script(new_address=ELSEWHERE)
        self.assert_refused_before_anything_changes(
            result, before, 'named a network this host ran before',
            "give that network's wallets a different ledger",
            'a nonce never used before', 'openssl rand -hex 32')
        self.assertFalse(self.permit.exists())
        self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
        self.assertEqual(self.record.read_text(), self.record_of(OTHER_NONCE, SECOND))
        # The second network is untouched and still deploys.
        result = self.run_script(nonce=OTHER_NONCE, new_address=ELSEWHERE)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.recipient(), SECOND)
        self.assertEqual(self.files(self.var)['node/archive/ledger.bin'], 'the second network')
        self.assertEqual(self.node_starts(), [('restart', None, 'resumed')])
        # A third network retires the second's nonce, once each.
        third = '22' * 32
        result = self.run_script(nonce=third, new_address=ELSEWHERE)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.retired.read_text(), f'{identity(NONCE)}\n{identity(OTHER_NONCE)}\n')
        for nonce in [NONCE, OTHER_NONCE]:
            with self.subTest(rollback=nonce):
                before = self.everything()
                result = self.run_script(nonce=nonce, new_address=FIRST)
                self.assert_refused_before_anything_changes(result, before, 'named a network this host ran before')

    def test_a_rerun_after_the_nonce_is_retired_and_before_the_record_starts_the_new_network(self):
        self.started()
        # The first nonce is retired and the old data set aside, but the
        # deploy stops before the new permit and record.
        result = self.run_script(nonce=OTHER_NONCE, SHIELDED_CSV_ADDRESS='garbled')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
        self.assertEqual(self.record.read_text(), self.record_of(NONCE, FIRST))
        self.assertFalse(self.permit.exists())
        synced = [call[1:] for call in self.calls() if call[0] == 'sync']
        self.assertIn([str(self.retired), str(self.records), str(self.base)], synced)
        # The retired nonce is refused although the record still names it.
        before = self.everything()
        result = self.run_script(new_address=SECOND)
        self.assert_refused_before_anything_changes(result, before, 'named a network this host ran before')
        # The new nonce goes on, and its record, once written, resumes it.
        for attempt in range(2):
            with self.subTest(attempt=attempt):
                result = self.run_script(nonce=OTHER_NONCE, new_address=SECOND)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
                self.assertEqual(self.record.read_text(), self.record_of(OTHER_NONCE, SECOND))
                self.assertEqual(self.recipient(), SECOND)
                self.assertEqual(self.files(self.var)['faucet/wallet/wallet.bin'], SECOND)
                self.assertEqual(self.node_starts(), [
                    ('start', OTHER_NONCE + '\n', 'initialised') if attempt == 0 else ('restart', None, 'resumed')])
                self.assertFalse(self.permit.exists())

    def test_a_rerun_of_the_new_nonce_after_its_record_is_written_resumes_it(self):
        self.started()
        result = self.run_script(nonce=OTHER_NONCE, new_address=SECOND, FAIL_PRE_ACTIVATION='daemon-reload')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.record.read_text(), self.record_of(OTHER_NONCE, SECOND))
        self.assertEqual(self.permit.read_text(), OTHER_NONCE + '\n')
        result = self.run_script(nonce=OTHER_NONCE, new_address=ELSEWHERE)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.record.read_text(), self.record_of(OTHER_NONCE, SECOND))
        self.assertEqual(self.retired.read_text(), identity(NONCE) + '\n')
        self.assertEqual(self.recipient(), SECOND)
        self.assertEqual(self.node_starts(), [('restart', OTHER_NONCE + '\n', 'initialised')])
        self.assertFalse(self.permit.exists())

    def test_an_unreadable_retired_list_stops_the_deploy(self):
        lists = ['garbage\n', NONCE.upper() + '\n', f'{OTHER_NONCE}\n{OTHER_NONCE}\n',
                 f'{OTHER_NONCE}\n\n', OTHER_NONCE[:62] + '\n']
        for nonce in [NONCE, '33' * 32]:
            for index, text in enumerate(lists):
                with self.subTest(nonce=nonce, case=index):
                    self.fresh()
                    try:
                        self.started()
                        self.retired.write_text(text)
                        before = self.everything()
                        result = self.run_script(nonce=nonce, new_address=SECOND)
                        self.assert_refused_before_anything_changes(result, before, 'is not a list of network identities')
                    finally:
                        self.tearDown()

    def recover_faucet(self, active=True, **env):
        runuser = self.wrap / 'runuser'
        runuser.write_text('#!/bin/bash\nshift 3\nexec "$@"\n')
        runuser.chmod(0o755)
        self.host.state.write_text(json.dumps(dict(calls=[], clock=0, curls=0, restarts=0,
                                                   running=True, faucet_active=active)))
        self.log.write_text('')
        return self.host.run(
            ROOT / 'deploy/recover-main-faucet.sh',
            SHIELDED_CSV_ETC=str(self.etc), SHIELDED_CSV_BIN_DIR=str(self.bin), SHIELDED_CSV_RECORD_DIR=str(self.records),
            SHIELDED_CSV_FAUCET_DIR=str(self.var / 'faucet'), SHIELDED_CSV_UNIT_DIR=str(self.units),
            SHIELDED_CSV_LOG=str(self.log), NODE_LOG=str(self.node_log), RECOVER_CHECK_LOCK='1',
            MOCK_SYSTEMCTL=str(self.host.bin / 'systemctl'), MOCK_CURL=str(self.host.bin / 'curl'),
            PATH=f"{self.wrap}:{self.host.env['PATH']}", **env)

    def test_recovery_verifies_the_wallet_even_when_the_faucet_was_active(self):
        self.started()
        before = self.everything()
        for active in (True, False):
            with self.subTest(active=active):
                result = self.recover_faucet(active=active)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn('Verified the recorded genesis recipient', result.stdout)
                self.assertEqual(self.address_calls(),
                                 [['faucet', '--config', str(self.etc / 'shielded_csv.toml'), 'address']])
                self.assertTrue(self.host.read()['faucet_active'])
                self.assertEqual(self.everything(), before)

    def test_recovery_cannot_report_success_after_a_failed_stop_or_wallet_check(self):
        self.started()
        for failure in ({'FAUCET_STOP_FAIL': '1'}, {'SHIELDED_CSV_INSTALLED_ADDRESS': 'fail'},
                        {'SHIELDED_CSV_INSTALLED_ADDRESS': 'other'}):
            with self.subTest(failure=failure):
                result = self.recover_faucet(**failure)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn('Verified', result.stdout)
                self.assertNotIn('start', self.faucet_actions())
                self.assertEqual(self.host.read()['faucet_active'], 'FAUCET_STOP_FAIL' in failure)

    def test_the_workflow_runs_the_script_and_resets_nothing_itself(self):
        step = workflow_step('Install and restart the node')
        payload = step.split("<<'REMOTE'\n", 1)[1].rsplit('\nREMOTE', 1)[0] + '\n'
        self.assertIn('ssh -F "$RUNNER_TEMP/deploy-ssh/config" deploy bash -s -- "$STAGE" '
                      '"$REQUIRE_EXISTING_NETWORK" <<\'REMOTE\'\n', step)
        self.assertEqual(payload.split(), ['set', '-e', 'stage=$1', 'SHIELDED_CSV_REQUIRE_EXISTING_NETWORK=$2',
                                          'bash', '"$stage/install-node.sh"', '"$stage"'])
        for reset in ['mv ', '.bak-', 'ExecMainStatus', 'faucet address', 'FAUCET_ADDRESS', 'rm ', 'permit']:
            self.assertNotIn(reset, step)
        # The payload is literal stdin: no quoting an apostrophe could end.
        self.assertNotIn("'", payload)
        checked = subprocess.run(['bash', '-n'], input=payload, capture_output=True, text=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)
        copy = workflow_step('Copy binary, config, units, app and DA key')
        self.assertIn(' deploy/install-node.sh ', copy)
        for name in STAGED:
            self.assertIn(f'deploy/{name} ', copy)
        self.assertNotIn('guard', copy)
        self.assertFalse((ROOT / 'deploy/shieldedcsv-node-guard').exists())
        checked = subprocess.run(['bash', '-n', str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_the_workflow_updates_prune_after_the_public_health_checks(self):
        workflow = (ROOT / '.github/workflows/deploy.yml').read_text()
        self.assertLess(workflow.index('      - name: Check HTTPS'),
                        workflow.index('      - name: Install the backup prune timer'))
        step = workflow_step('Install the backup prune timer')
        self.assertIn('install -m 755 "$stage/shieldedcsv-prune" /usr/local/bin/shieldedcsv-prune', step)
        self.assertIn('"$stage/shieldedcsv-prune.service" "$stage/shieldedcsv-prune.timer"', step)
        self.assertIn('systemctl enable --now shieldedcsv-prune.timer', step)

    def test_the_unit_leaves_the_start_to_the_node_and_never_restarts_its_refusal(self):
        unit = UNIT.read_text()
        for directive in ['ExecCondition', 'ExecStartPre']:
            self.assertNotRegex(unit, rf'(?m)^{directive}')
        self.assertIn('\nExecStart=/usr/local/bin/shielded_csv node --config /etc/shieldedcsv/shielded_csv.toml\n', unit)
        self.assertIn('\nRestart=always\n', unit)
        self.assertIn('\nRestartPreventExitStatus=65 66 77 78\n', unit)

    def test_prune_removes_backups_by_the_stamp_in_their_name(self):
        # The stand-in `date` puts the cutoff at 2026-11-05.
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            host = Host(base)
            old = [base / 'node.bak-20260101T000000Z', base / 'faucet.bak-20261104T235959Z']
            recent = [base / 'node.bak-20261112T000000Z', base / 'node.bak-20261105T000000Z.ABCDEFGH']
            for directory in old + recent:
                directory.mkdir()
                (directory / 'state.bin').write_text('old ledger')
            script = base / 'prune'
            script.write_text((ROOT / 'deploy/shieldedcsv-prune').read_text().replace('/var/lib/shieldedcsv', str(base)))
            result = host.run(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(any(directory.exists() for directory in old))
            self.assertTrue(all(directory.exists() for directory in recent))


if __name__ == '__main__':
    unittest.main()
