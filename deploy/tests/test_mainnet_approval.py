"""The two manual dispatches restrict the release runner and separate its credentials."""
import re
import unittest

from deploy_test_support import ROOT, workflow_step

WORKFLOWS = ROOT / '.github/workflows'
BUILD = (WORKFLOWS / 'build-mainnet.yml').read_text()
DEPLOY = (WORKFLOWS / 'deploy-mainnet.yml').read_text()


class JobSelection(unittest.TestCase):
    def test_gate_applies_before_either_job_can_run(self):
        for workflow in [BUILD, DEPLOY]:
            with self.subTest(workflow=workflow.splitlines()[2]):
                gate = re.search(r'^    if: >-\n((?:      .*\n)+)', workflow, re.M)[1]
                clauses = [s.strip() for s in gate.split('&&')]
                self.assertEqual(clauses, [
                    "github.repository_id == '1179041667'", "github.ref == 'refs/heads/main'",
                    "github.run_attempt == '1'",
                    "vars.MAINNET_OPERATOR_ID != ''", "github.actor_id == vars.MAINNET_OPERATOR_ID",
                ])
                events = workflow.split('\non:\n')[1].split('\npermissions:')[0]
                self.assertEqual(re.findall(r'^  (\w+):', events, re.M), ['workflow_dispatch'])

    def test_production_build_requires_the_standard_hosted_image(self):
        self.assertEqual(re.findall(r"(?m)^    runs-on: (.+)$", BUILD), ["ubuntu-24.04"])
        self.assertIn('    timeout-minutes: 60', BUILD)
        self.assertIn('HOST_ENV: ${{ runner.environment }}', BUILD)
        name = 'Require the standard GitHub-hosted Linux x64 image'
        check = workflow_step(name, 'build-mainnet.yml')
        for condition in ['"$HOST_ENV" == github-hosted', '"$RUNNER_OS" == Linux', '"$RUNNER_ARCH" == X64',
                          '"$ID" == ubuntu', '"$VERSION_ID" == 24.04', '"$(uname -m)" == x86_64']:
            self.assertIn(condition, check)
        self.assertLess(BUILD.index(name), BUILD.index('actions/checkout@'))
        self.assertIn('uses: ./.github/actions/mainnet-build-tools', BUILD)
        setup = (ROOT / '.github/actions/mainnet-build-tools/action.yml').read_text()
        for forbidden in ['self-hosted', 'Swatinem/rust-cache', 'actions/cache@', 'cache: npm']:
            self.assertNotIn(forbidden, BUILD + setup)
        self.assertIn('    runs-on: ubuntu-latest\n', DEPLOY)
        self.assertIn('    environment: bitcoin-mainnet\n', DEPLOY)
        self.assertNotIn('environment:', BUILD)
        self.assertNotIn('secrets.', BUILD)
        self.assertNotIn('MAINNET_DEPLOY_', BUILD)
        self.assertNotIn('ssh ', BUILD)
        self.assertNotIn('workflow_run:', DEPLOY)
        self.assertNotIn('actions/upload-artifact', DEPLOY)

    def test_summary_has_the_identifiers_and_raw_digest(self):
        package = (ROOT / "deploy/mainnet/package-release.sh").read_text()
        self.assertIn('digest=$(sha256sum "$INPUTS/release.tar")', package)
        self.assertIn('steps.package.outputs.release_sha256', BUILD)
        self.assertIn('steps.upload.outputs.artifact-id', BUILD)
        # The mode the host approval names: true, false or web.
        self.assertIn('RELEASE_MODE: ${{ steps.package.outputs.release_mode }}', BUILD)
        self.assertIn('echo "release_mode=$mode" >> "$GITHUB_OUTPUT"', package)
        summary = workflow_step('Record identifiers for operator review', 'build-mainnet.yml')
        for name in ['GITHUB_SHA', 'RELEASE_MODE', 'MAINNET_WITHDRAWALS', 'ACCELERATED_X86',
                     'GITHUB_RUN_ID', 'ARTIFACT_ID', 'RELEASE_SHA256']:
            self.assertRegex(summary, rf'\${name}.*GITHUB_STEP_SUMMARY')
        self.assertIn('retention-days: 1', BUILD)

    def test_order_of_provenance_and_installation(self):
        order = ['Verify the build and artifact provenance', 'actions/download-artifact@',
                 'Match the reviewed archive', 'secrets.MAINNET_DEPLOY_SSH_KEY',
                 'Install one approved release', 'python3 -I deploy/mainnet/send-release.py']
        self.assertEqual(DEPLOY.count('bash deploy/mainnet/check-build.sh'), 2)
        self.assertIn('git/ref/heads/main', (ROOT / 'deploy/mainnet/check-build.sh').read_text())
        self.assertEqual([DEPLOY.index(step) for step in order], sorted(DEPLOY.index(step) for step in order))


if __name__ == '__main__':
    unittest.main()
