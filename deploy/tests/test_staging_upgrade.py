"""Exercise a staged release without contacting staging or the DA chain."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

from deploy_test_support import ROOT, workflow_step

WORKFLOW = 'deploy-staging.yml'
STAGING = ROOT / 'deploy/staging'
NETWORK = 'ab' * 32
SPEND_KEY, PASS_KEY = '5e' * 32, '9a' * 32
ADDRESS = 'cd' * 32
OLD_MARKER = '8bf6'
OLD_NONCE = 'ef' * 32
UNIT_FILES = [path.name for path in STAGING.glob('*.service')] + ['glass-faucet-test-ip-intel.timer']
# The installed app's build of the wallet module, in the directory its content
# names (web/build.mjs), which is what keep-sdk-builds.sh keeps.
OLD_GLUE, OLD_WASM = b'old glue', b'old wasm'
OLD_SDK = hashlib.sha256(f'{hashlib.sha256(OLD_GLUE).hexdigest()}\n{hashlib.sha256(OLD_WASM).hexdigest()}\n'
                         .encode()).hexdigest()[:16]


class StagingUpgrade(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name)
        self.install, self.stage, self.units, self.caddy, self.bin, self.data = [
            self.base / name for name in ('install', 'stage', 'units', 'caddy', 'bin', 'data')]
        self.calls = self.base / 'calls'
        self.permit = self.install / 'first-start'
        self.installed = self.install / 'glass_coins.toml'
        self.candidate = self.stage / 'glass_coins.toml'
        self.site = self.caddy / 'conf.d/faucet-test.caddy'
        for directory in [self.install / 'app/dist', self.stage, self.units, self.site.parent, self.bin]:
            directory.mkdir(parents=True)
        (self.caddy / 'Caddyfile').write_text('import /etc/caddy/conf.d/*.caddy\n')
        self.site.write_text('old site')
        (self.install / 'app/dist/index.html').write_text('old app')
        (self.install / 'app/dist/network.json').write_text('old network JSON')
        (self.install / f'app/dist/sdk/{OLD_SDK}').mkdir(parents=True)
        (self.install / f'app/dist/sdk/{OLD_SDK}/glass_wallet.js').write_bytes(OLD_GLUE)
        (self.install / f'app/dist/sdk/{OLD_SDK}/glass_wallet_bg.wasm').write_bytes(OLD_WASM)
        shutil.copy(ROOT / 'deploy/keep-sdk-builds.sh', self.stage)
        # The builds deploys published, which root keeps outside the app.
        self.sdk_list = self.base / 'etc/sdk-builds'
        self.sdk_list.parent.mkdir()
        self.sdk_list.write_text(f'{OLD_SDK}\n')
        (self.install / 'x-standin.mjs').write_text('old stand-in')
        for unit in UNIT_FILES:
            (self.units / unit).write_text(f'old {unit}')
            (self.stage / unit).write_text(f'new {unit}')
        (self.stage / 'site.caddy').write_text('new site')
        (self.stage / 'x-standin.mjs').write_text('new stand-in')
        self.config = (STAGING / 'glass_coins.toml').read_text().replace('/var/lib/glass-faucet-test/', f'{self.data}/')
        # The secrets made on the host by hand.
        self.spend_key = self.base / 'etc/spend.key'
        self.spend_key.write_text(f'{SPEND_KEY}\n')
        self.faucet_env = self.base / 'etc/faucet.env'
        self.faucet_env.write_text(f'GLASS_FAUCET_X_SECRET=x\nGLASS_FAUCET_WITHDRAWALS_KEY={PASS_KEY}\n')
        self.config = self.config.replace('/etc/glass-faucet-test/lightning/spend.key', str(self.spend_key))
        installed = re.sub(r'(?m)^nonce = ".*"$', f'nonce = "{OLD_NONCE}"', self.config)
        installed = installed.replace('d3b6', OLD_MARKER).replace('3599933', '3633993')
        self.installed.write_text(installed.replace('FAUCET_ADDRESS', ADDRESS))
        (self.stage / 'staging-network-id').write_text(NETWORK + '\n')
        digest = hashlib.sha256(self.installed.read_bytes()).hexdigest()
        (self.stage / 'staging-config.sha256').write_text(f'{digest}  -\n')

        self.durable = {
            'node-v12/archive/state.bin': 'checkpoint',
            'node-v12/courier/messages': 'message',
            'bridge-v12/claims': 'claims',
            'faucet/wallet/wallet.bin': ADDRESS,
            'names/registry': 'names',
            'lightning/wallet/wallet.bin': 'payout wallet',
            'lightning/wallet/payouts.jsonl': 'payouts',
        }
        for relative, content in self.durable.items():
            path = self.data / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        self.stub(self.install / 'glass', 'old')
        self.stub(self.stage / 'glass', 'new')
        self.write_stub('systemctl', '''
echo "systemctl $*" >> "$CALLS"
if [[ $1 == start && $2 == glass-faucet-test-node && ${BAD_NODE:-0} == 1 ]] &&
   grep -q 'BUILD=new' "$INSTALL/glass"; then exit 1; fi
for name in "$@"; do
  case $name in
    glass-faucet-test-faucet|glass-faucet-test-lightning)
      if [[ $1 == stop ]]; then touch "$CALLS.$name.unlocked"; fi
      if [[ $1 == start ]]; then rm -f "$CALLS.$name.unlocked"; fi ;;
  esac
done
if [[ $1 == is-failed && ${!#} == glass-faucet-test-lightning ]]; then exit 1; fi
exit 0
''')
        self.write_stub('curl', '''
if [[ ${!#} == */network.json ]]; then
  cp "$INSTALL/app/dist/network.json" "$5"
fi
if [[ ${!#} == *:9575/status && ${LND_OFFLINE:-0} == 1 ]]; then exit 7; fi
''')
        self.write_stub('caddy', '''
echo "caddy $*" >> "$CALLS"
if [[ ${BAD_CADDY:-0} == 1 ]] && grep -q 'new site' "$SITE"; then exit 1; fi
''')
        self.write_stub('sleep', ':')
        self.write_stub('journalctl', ':')

    def write_stub(self, name, body):
        path = self.bin / name
        path.write_text('#!/bin/bash\nset -euo pipefail\n' + body)
        path.chmod(0o755)

    def stub(self, path, build):
        path.write_text(f'#!/bin/bash\nset -euo pipefail\nBUILD={build}\n' + '''
if [[ ${!#} == network ]]; then
  if [[ $BUILD == new && ${NEW_CONSENSUS:-0} == 1 ]]; then
    printf '%064d\n' 2
  else
    printf '%s\n' "$NETWORK"
  fi
elif [[ ${!#} == address ]]; then
  [[ -f "$CALLS.glass-faucet-test-faucet.unlocked" ]]
  echo "verify faucet $BUILD" >> "$CALLS"
  [[ $BUILD != new || ${BAD_WALLET:-0} != 1 ]]
  cat "$DATA/faucet/wallet/wallet.bin"
else
  [[ ${!#} == balance && -f "$CALLS.glass-faucet-test-lightning.unlocked" ]]
  echo "verify lightning $BUILD" >> "$CALLS"
  [[ $BUILD != new || ${BAD_LIGHTNING:-0} != 1 ]] || exit 1
  [[ $BUILD != old || ${BAD_PREVIOUS_LIGHTNING:-0} != 1 ]]
fi
''')
        path.chmod(0o755)

    def prepare(self, config):
        self.candidate.write_text(config)
        return subprocess.run([sys.executable, str(STAGING / 'preserve-network.py'),
                               str(self.installed), str(self.candidate)], text=True, capture_output=True)

    def upgrade(self, **changes):
        result = self.prepare(self.config.replace('mailbox_cap = 64', 'mailbox_cap = 96'))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.candidate.write_text(self.candidate.read_text().replace(
            '/run/glass-faucet-test-node/first-start', str(self.permit)))
        dist = self.base / 'dist'
        dist.mkdir()
        (dist / 'index.html').write_text('new app')
        (dist / 'network.json').write_text('new network JSON')
        (dist / 'sdk/cccc').mkdir(parents=True)
        (dist / 'sdk/manifest.json').write_text('{"glue":"cccc/glass_wallet.js","wasm":"cccc/glass_wallet_bg.wasm","network":{}}')
        with tarfile.open(self.stage / 'app-staging.tar.gz', 'w:gz') as archive:
            archive.add(dist, arcname='dist')
        env = {**os.environ, 'INSTALL': str(self.install), 'CALLS': str(self.calls), 'NETWORK': NETWORK,
               'DATA': str(self.data), 'SITE': str(self.site), 'PATH': f'{self.bin}{os.pathsep}{os.environ["PATH"]}',
               **changes}
        result = subprocess.run(['bash', str(STAGING / 'upgrade.sh'), str(self.stage), str(self.install),
                                 str(self.units), str(self.caddy), env['USER'], str(self.permit), str(self.bin / 'caddy'),
                                 str(self.sdk_list), str(self.faucet_env)],
                                text=True, capture_output=True, env=env, timeout=15)
        self.assertEqual({str(path.relative_to(self.data)): path.read_text()
                          for path in self.data.rglob('*') if path.is_file()}, self.durable)
        self.assertFalse(list(self.install.glob('.release.*')), result.stderr)
        return result

    def test_same_network_updates_backend_routing_and_app_together(self):
        result = self.upgrade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('BUILD=new', (self.install / 'glass').read_text())
        self.assertIn('mailbox_cap = 96', self.installed.read_text())
        self.assertIn(f'marker = "{OLD_MARKER}"', self.installed.read_text())
        self.assertIn(f'nonce = "{OLD_NONCE}"', self.installed.read_text())
        self.assertIn('scan_start_height = 3633993', self.installed.read_text())
        self.assertIn(f'recipient = "{ADDRESS}"', self.installed.read_text())
        self.assertTrue(all((self.units / unit).read_text() == f'new {unit}' for unit in UNIT_FILES))
        self.assertEqual(self.site.read_text(), 'new site')
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'new app')
        # The wallet module's earlier build stays beside the new one.
        self.assertEqual(sorted(path.name for path in (self.install / 'app/dist/sdk').iterdir() if path.is_dir()),
                         sorted([OLD_SDK, 'cccc']))
        self.assertEqual(self.sdk_list.read_text().split(), [OLD_SDK, 'cccc'])
        calls = self.calls.read_text().splitlines()
        self.assertLess(calls.index('verify faucet new'), calls.index('systemctl start glass-faucet-test-node'))
        self.assertIn('systemctl start glass-faucet-test-faucet', calls)
        self.assertIn('systemctl start glass-faucet-test-lightning', calls)
        self.assertFalse(self.permit.exists())

    def test_consensus_change_requires_a_separate_staging_reset(self):
        result = self.upgrade(NEW_CONSENSUS='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('reset_staging_network=true', result.stderr)
        self.assertFalse(self.calls.exists())
        self.assert_installed_release()

    def test_stale_config_snapshot_is_refused_before_services_stop(self):
        self.installed.write_text(self.installed.read_text() + '\n# local edit\n')
        result = self.upgrade()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('changed during the build', result.stderr)
        self.assertFalse(self.calls.exists())
        self.assert_installed_release()

    def refused_for_a_secret(self, says):
        result = self.upgrade()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(says, result.stderr)
        for secret in [SPEND_KEY, PASS_KEY]:
            self.assertNotIn(secret, result.stdout + result.stderr)
        self.assertFalse(self.calls.exists(), 'nothing is stopped')
        self.assert_installed_release()

    def test_a_missing_spend_key_is_refused_before_services_stop(self):
        self.spend_key.unlink()
        self.refused_for_a_secret('spend key file')

    def test_a_short_spend_key_is_refused_before_services_stop(self):
        self.spend_key.write_text(SPEND_KEY[:31] + '\n')
        self.refused_for_a_secret('at least 32 visible ASCII characters')

    def test_a_faucet_env_without_the_pass_key_is_refused_before_services_stop(self):
        self.faucet_env.write_text(f'GLASS_FAUCET_X_SECRET=x\n#GLASS_FAUCET_WITHDRAWALS_KEY={PASS_KEY}\n')
        self.refused_for_a_secret('must set GLASS_FAUCET_WITHDRAWALS_KEY')

    def test_a_missing_faucet_env_is_refused_before_services_stop(self):
        self.faucet_env.unlink()
        self.refused_for_a_secret('must set GLASS_FAUCET_WITHDRAWALS_KEY')

    def test_changed_data_paths_require_operator_action(self):
        result = self.prepare(self.config.replace('bridge-v12', 'bridge-v13'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('reset_staging_network=true', result.stderr)
        self.assertFalse(self.calls.exists())

    def test_upgrade_keeps_the_running_genesis_amount(self):
        amount = re.search(r'(?m)^amount = (\d+)$', self.config).group(1)
        self.installed.write_text(self.installed.read_text().replace(f'amount = {amount}', 'amount = 4000000', 1))
        result = self.prepare(self.config)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('takes effect on the next reset', result.stdout)
        candidate = self.candidate.read_text()
        self.assertIn('\namount = 4000000\n', candidate)
        self.assertNotIn(f'amount = {amount}\n', candidate)
        self.assertIn('campaign_repeat = true', candidate)

    def test_publishing_carrier_changes_without_a_reset(self):
        # da_publish is not part of the network identity: it picks the
        # carrier the node writes with, and every node reads both, so a
        # network running without it upgrades in place.
        self.assertIn('\nda_publish = "witness"\n', self.config)
        self.installed.write_text(self.installed.read_text()
                                  .replace('\nda_publish = "witness"\n', '\n'))
        result = self.prepare(self.config)
        self.assertEqual(result.returncode, 0, result.stderr)
        candidate = self.candidate.read_text()
        self.assertIn('\nda_publish = "witness"\n', candidate)
        self.assertIn(f'marker = "{OLD_MARKER}"', candidate)
        self.assertIn(f'nonce = "{OLD_NONCE}"', candidate)

    def assert_installed_release(self):
        self.assertEqual(self.sdk_list.read_text().split(), [OLD_SDK])
        self.assertIn('BUILD=old', (self.install / 'glass').read_text())
        self.assertIn('mailbox_cap = 64', self.installed.read_text())
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'old app')
        self.assertEqual([path.name for path in (self.install / 'app/dist/sdk').iterdir()], [OLD_SDK])
        self.assertEqual(self.site.read_text(), 'old site')
        self.assertTrue(all((self.units / unit).read_text() == f'old {unit}' for unit in UNIT_FILES))

    def test_failed_candidate_wallet_resumes_the_installed_payout_services(self):
        result = self.upgrade(BAD_LIGHTNING='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Could not open the existing staging Lightning wallet', result.stderr)
        self.assertIn('verify faucet old', self.calls.read_text())
        self.assertNotIn('systemctl start glass-faucet-test-node', self.calls.read_text())
        self.assert_installed_release()

    def test_failed_node_restart_restores_the_backend_and_app_as_a_set(self):
        result = self.upgrade(BAD_NODE='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('previous staging node, web app and faucet are serving again', result.stderr)
        self.assertEqual(self.calls.read_text().count('systemctl start glass-faucet-test-node\n'), 2)
        self.assert_installed_release()
        # A rollback records nothing: the published builds are as they were.
        self.assertEqual(self.sdk_list.read_text().split(), [OLD_SDK])

    def test_lnd_outage_keeps_the_new_release(self):
        result = self.upgrade(LND_OFFLINE='1')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('::warning::The staging Lightning payout service is unavailable', result.stderr)
        self.assertNotIn('Restoring the previous release', result.stderr)
        self.assertIn('BUILD=new', (self.install / 'glass').read_text())
        self.assertEqual((self.install / 'app/dist/index.html').read_text(), 'new app')
        self.assertEqual(self.site.read_text(), 'new site')

    def test_lnd_outage_does_not_mask_a_successful_core_rollback(self):
        result = self.upgrade(BAD_NODE='1', LND_OFFLINE='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('::warning::The staging Lightning payout service is unavailable', result.stderr)
        self.assertIn('previous staging node, web app and faucet are serving again', result.stderr)
        self.assertNotIn('Could not restore staging service', result.stderr)
        self.assert_installed_release()

    def test_rollback_restores_core_if_the_previous_lightning_cannot_open_its_wallet(self):
        result = self.upgrade(BAD_NODE='1', BAD_PREVIOUS_LIGHTNING='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('previous binary must be able to open its existing wallet', result.stderr)
        self.assertIn('previous staging node, web app and faucet are serving again', result.stderr)
        self.assertNotIn('systemctl start glass-faucet-test-lightning', self.calls.read_text())
        self.assert_installed_release()

    def test_https_warns_on_lightning_outage_and_rejects_the_wrong_network(self):
        self.write_stub('curl', """
case ${!#} in
  */bridge/status)
    printf '{"gate":{"tokens":%s,"signin":{"issuer":"%s"}},"lightning":"https://staging.example.org/lightning"}\n' \
      "$TOKENS" "$ISSUER" ;;
  */bridge/tokens/spend) printf %s "$SPEND" ;;
  */faucet/status) printf '{"withdrawals":%s}\n' "$WITHDRAWALS" ;;
  */lightning/status)
    if [[ $LIGHTNING == offline ]]; then exit 22; fi
    printf '{"network":"%s","token_required":%s}\n' "$LIGHTNING" "$REQUIRED" ;;
esac
""")
        step = workflow_step('Check HTTPS', WORKFLOW)
        good = {'LIGHTNING': 'signet', 'TOKENS': '1', 'ISSUER': 'https://faucet.example.org/faucet', 'SPEND': '404',
                'WITHDRAWALS': '{"providers":["x"],"wait_days":1}', 'REQUIRED': 'true'}
        for changed, says in [
            ({}, None), ({'LIGHTNING': 'offline'}, None),
            ({'LIGHTNING': 'mainnet'}, 'must pay Lightning on Signet'),
            ({'REQUIRED': 'false'}, 'must require a withdrawal token'),
            ({'TOKENS': '8'}, 'one token per account'),
            ({'ISSUER': 'https://staging.example.org/faucet'}, 'sign-ins at the staging faucet'),
            ({'WITHDRAWALS': 'null'}, 'must offer the withdrawal sign-in'),
            ({'SPEND': '401'}, 'must answer 404 over HTTPS, not 401'),
        ]:
            with self.subTest(changed=changed):
                env = {**os.environ, 'PATH': f'{self.bin}{os.pathsep}{os.environ["PATH"]}',
                       'DEPLOY_HOST': 'staging.example.org', 'FAUCET_HOST': 'faucet.example.org',
                       **good, **changed}
                result = subprocess.run(['bash', '-e', '-o', 'pipefail', '-c', step],
                                        text=True, capture_output=True, env=env, timeout=10)
                self.assertEqual(result.returncode, 1 if says else 0, result.stderr)
                self.assertEqual('unavailable over HTTPS' in result.stdout, changed.get('LIGHTNING') == 'offline')
                if says:
                    self.assertIn(says, result.stdout + result.stderr)

    def test_only_the_dispatch_input_resets_staging(self):
        source = (ROOT / '.github/workflows' / WORKFLOW).read_text()
        self.assertIn('\non:\n  workflow_dispatch:\n', source)
        conditions = dict(re.findall(r'(?m)^      - name: (.*)\n        if: (.*)$', source))
        for step in ["Choose this deploy's network", 'Install and restart the node']:
            self.assertEqual(conditions[step],
                             "github.event_name == 'workflow_dispatch' && inputs.reset_staging_network == true")
        for step in ['Read the installed staging network', 'Upgrade the installed staging network']:
            self.assertEqual(conditions[step],
                             "github.event_name != 'workflow_dispatch' || inputs.reset_staging_network != true")
        for step in ['Build the staging binary', 'Build the web app', 'Verify the candidate staging identity',
                     'Copy the binary, config, units, app and Caddy site']:
            self.assertNotIn(step, conditions)
        self.assertIn('target/release/glass', workflow_step('Copy the binary, config, units, app and Caddy site', WORKFLOW))
        guard = workflow_step('Verify the candidate staging identity', WORKFLOW)
        self.assertIn('GlassWallet.network_id(network) !== process.argv[2]', guard)
        self.assertIn('"$candidate" != "$(cat "$RUNNER_TEMP/staging-network-id")"', guard)


if __name__ == '__main__':
    unittest.main()
