"""One main revision deploys main before the independent dev-wallet host.

These checks read workflow control fields; they never dispatch a run or use
the deployment credentials. The legacy validator-demo network is separate
from dev-wallet and is deliberately outside this automatic pipeline.
"""
import json
import re
import tempfile
from pathlib import Path
import subprocess
import unittest

from deploy_test_support import ROOT, workflow_step


def block(source, key, indent=0):
    """Read the workflow mappings below without parsing embedded shell/YAML."""
    lines = source.splitlines()
    header = re.compile(r'^' + ' ' * indent + re.escape(key) + r':\s*(?:#.*)?$')
    for start, line in enumerate(lines):
        if header.fullmatch(line):
            break
    else:
        raise AssertionError(f'missing mapping {key!r} at indentation {indent}')
    end = start + 1
    while end < len(lines):
        line = lines[end]
        if line.strip() and not line.lstrip().startswith('#'):
            indentation = len(line) - len(line.lstrip())
            if indentation <= indent:
                break
        end += 1
    return '\n'.join(lines[start + 1:end])


def value(source, key, indent):
    match = re.search(r'^' + ' ' * indent + re.escape(key) + r':[ \t]*([^\n]*?)[ \t]*$', source, re.MULTILINE)
    return match[1] if match else None


def expression(text):
    text = (text or '').strip()
    if text.startswith('${{') and text.endswith('}}'):
        text = text[3:-2].strip()
    return text


class DeployAutomation(unittest.TestCase):
    def setUp(self):
        self.main = (ROOT / '.github/workflows/deploy.yml').read_text()
        self.dev = (ROOT / '.github/workflows/deploy-staging.yml').read_text()

    def test_main_automatically_calls_dev_only_after_successful_main_deploy(self):
        events = block(self.main, 'on')
        self.assertIn('main', value(block(events, 'push', 2), 'branches', 4))
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        jobs = block(self.main, 'jobs')
        main_job = block(jobs, 'deploy', 2)
        dev_job = block(jobs, 'deploy-dev', 2)
        self.assertIn('runs-on:', main_job)
        self.assertEqual(expression(value(main_job, 'if', 4)), "github.ref == 'refs/heads/main'",
                      'manual runs must not deploy an arbitrary branch with production credentials')
        self.assertIn(value(dev_job, 'needs', 4), ['deploy', '[deploy]'])
        self.assertEqual(value(dev_job, 'uses', 4), './.github/workflows/deploy-staging.yml',
                         'dev-wallet uses the actual staging host, not the legacy validator-demo network')
        self.assertEqual(value(dev_job, 'secrets', 4), 'inherit')
        self.assertNotRegex(value(dev_job, 'if', 4) or '', r'\b(?:always|failure|cancelled)\s*\(',
                            'dev must not bypass a failed/cancelled main deployment')
        self.assertIn(value(dev_job, 'continue-on-error', 4), [None, 'false'])

    def test_dev_is_reusable_or_manually_dispatched_without_a_competing_push(self):
        events = block(self.dev, 'on')
        self.assertRegex(events, r'(?m)^  workflow_call:')
        self.assertRegex(events, r'(?m)^  workflow_dispatch:')
        self.assertNotRegex(events, r'(?m)^  (?:push|pull_request|workflow_run):',
                            'an independent event must not race the parent deployment chain')
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        # Called from deploy.yml it runs for main only; a manual dispatch
        # deploys whichever ref was dispatched, for a try before merging.
        self.assertEqual(expression(value(job, 'if', 4)),
                         "github.ref == 'refs/heads/main' || github.event_name == 'workflow_dispatch'")

    def test_checkout_cannot_float_to_a_different_revision_from_the_caller(self):
        for name, source in [('main', self.main), ('dev', self.dev)]:
            with self.subTest(workflow=name):
                actions = re.findall(r'(?ms)^      - uses: actions/checkout@[^\n]+\n(.*?)(?=^      - |\Z)', source)
                self.assertEqual(len(actions), 1)
                self.assertIn(value(actions[0], 'ref', 10), [None, '${{ github.sha }}'],
                              'checkout must use the caller event SHA, not a floating deployment branch')
        call = block(block(self.main, 'jobs'), 'deploy-dev', 2)
        self.assertNotIn('deploy-l2.yml', call)
        self.assertNotIn('validator-demo', block(self.dev, 'on'))

    def test_dev_keeps_its_host_environment_and_a_distinct_non_cancelling_lock(self):
        job = block(block(self.dev, 'jobs'), 'deploy', 2)
        self.assertEqual(value(job, 'environment', 4), 'staging')
        self.assertEqual(value(job, 'runs-on', 4), '[self-hosted, chat-demo]')
        self.assertIn('${{ vars.DEPLOY_HOST }}', job)
        self.assertIn('${{ secrets.DEPLOY_SSH_KEY }}', job)
        self.assertNotIn('environment: l2-demo', job)
        self.assertNotIn('secrets.GLASS_L2_DA_SECRET', job)
        main_lock = block(self.main, 'concurrency')
        dev_lock = block(self.dev, 'concurrency')
        self.assertEqual(value(dev_lock, 'group', 2), 'deploy-staging')
        self.assertNotEqual(value(main_lock, 'group', 2), value(dev_lock, 'group', 2),
                            'the child must not wait on or cancel its caller concurrency group')
        self.assertEqual(value(main_lock, 'cancel-in-progress', 2), 'false')
        self.assertEqual(value(dev_lock, 'cancel-in-progress', 2), 'false')

    def test_main_build_configures_the_faucet_trusted_wallet_origin(self):
        sed = re.search(r"(?ms)^          sed -i .*?client/network.json$", self.main).group()
        sed = sed.replace('${{ vars.DEPLOY_HOST }}', 'wallet.ideal.group')
        with tempfile.TemporaryDirectory() as temporary:
            client = Path(temporary) / 'client'
            client.mkdir()
            network = client / 'network.json'
            network.write_text((ROOT / 'web/client/network.json').read_text())
            # BSD sed needs an explicit empty backup suffix on macOS.
            import sys
            if sys.platform == 'darwin':
                sed = sed.replace('sed -i ', "sed -i '' ", 1)
            result = subprocess.run(['bash', '-c', sed], cwd=temporary, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            config = json.loads(network.read_text())
            self.assertEqual(config['faucet_wallet_origin'], 'https://wallet.ideal.group')
            self.assertEqual(config['faucet_page'], 'https://faucet.ideal.group/')

    def test_last_step_extraction_stops_before_the_reusable_job(self):
        cleanup = workflow_step('Remove the ssh key and config')
        self.assertEqual(cleanup, 'rm -rf "$RUNNER_TEMP/deploy-ssh"\n',
                         'the next job mapping must never become shell source')
        checked = subprocess.run(['bash', '-n'], input=cleanup, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_staging_heredoc_extraction_preserves_the_remote_payload(self):
        script = workflow_step('Install and restart the node', 'deploy-staging.yml')
        self.assertIn("<<'REMOTE'", script)
        self.assertIn('stage=$1', script)
        self.assertRegex(script, r'(?m)^\s*REMOTE\s*$')
        self.assertNotIn('      - name:', script)
        checked = subprocess.run(['bash', '-n'], input=script, text=True, capture_output=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)


if __name__ == '__main__':
    unittest.main()
