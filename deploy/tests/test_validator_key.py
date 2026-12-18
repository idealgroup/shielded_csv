"""The host-side check that a validator's key file and leaf stores are in place
(deploy/check-validator-key.py)."""
import getpass
import shutil
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from deploy_test_support import ROOT

CHECK = ROOT / 'deploy/check-validator-key.py'
PRF = bytes(range(32))
PARAMETER = bytes(range(100, 118))
SERVICE_KEY = ('ab' * 31) + PARAMETER.hex()


def key_file(parameter=PARAMETER, start=0, end=65536):
    roots = (end - start) >> 16
    return (b'GLXSKEY1' + b'\x00' + PRF + parameter + start.to_bytes(8, 'little')
            + end.to_bytes(8, 'little') + b'\x07' * 31 * roots)


class ValidatorKey(unittest.TestCase):
    def fixture(self, base):
        key, leaves = base / 'etc/node-service.key', base / 'node-validator'
        key.parent.mkdir()
        key.write_bytes(key_file())
        key.chmod(0o600)
        leaves.mkdir(mode=0o700)
        (leaves / 'roots.leaves').write_bytes(b'')
        (leaves / 'subtree-0').write_bytes(b'GLXSUBT1')
        config = base / 'glass_coins.toml'
        config.write_text((ROOT / 'deploy/glass_coins.toml').read_text()
                          .replace('service_key = "VALIDATOR_SERVICE_KEY"', f'service_key = "{SERVICE_KEY}"')
                          .replace('/var/lib/glasscoins/node-validator-key/node-service.key', str(key))
                          .replace('/var/lib/glasscoins/node-validator', str(leaves)))
        return config, key, leaves

    def check(self, config, *away, user=None):
        return subprocess.run([sys.executable, str(CHECK), str(config), user or getpass.getuser(),
                               *map(str, away)], capture_output=True, text=True)

    def refused(self, result, why):
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the validator's key is not in place", result.stderr)
        self.assertIn(why, result.stderr)
        # The key file's secret bytes are never printed.
        self.assertNotIn(PRF.hex(), result.stdout + result.stderr)

    def test_the_installed_key_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, _, _ = self.fixture(Path(tmp))
            result = self.check(config, Path(tmp) / 'node')
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_missing_subtree_cache_is_a_warning_not_a_refusal(self):
        # subtree-* files are public and rebuilt: they may be deleted, unlike
        # the key file and the *.leaves files.
        with tempfile.TemporaryDirectory() as tmp:
            config, _, leaves = self.fixture(Path(tmp))
            self.assertNotIn('warning', self.check(config).stderr)
            (leaves / 'subtree-0').unlink()
            result = self.check(config)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('warning', result.stderr)
            self.assertIn('subtree-*', result.stderr)

    def test_a_missing_key_file_or_leaf_directory_stops_the_deploy(self):
        for missing in ['key', 'leaves']:
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as tmp:
                config, key, leaves = self.fixture(Path(tmp))
                if missing == 'key':
                    key.unlink()
                else:
                    shutil.rmtree(leaves)
                self.refused(self.check(config), 'glass node keygen')

    def test_a_key_that_has_signed_needs_all_three_leaf_stores(self):
        # The node writes <key file>.used before it first signs; from then on
        # a missing store is refused, never created afresh.
        with tempfile.TemporaryDirectory() as tmp:
            config, key, leaves = self.fixture(Path(tmp))
            key.with_name(key.name + '.used').write_bytes(b'GLXUSED1')
            self.refused(self.check(config), 'blocks.leaves, receipts.leaves')
            for name in ['blocks.leaves', 'receipts.leaves']:
                (leaves / name).write_bytes(b'')
            result = self.check(config)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_key_that_keeps_checkpoints_needs_its_checkpoint_file(self):
        # GLXUSED1 predates checkpoints: the node creates the file once and
        # rewrites the marker as GLXUSED2, which requires it from then on.
        with tempfile.TemporaryDirectory() as tmp:
            config, key, leaves = self.fixture(Path(tmp))
            for name in ['blocks.leaves', 'receipts.leaves']:
                (leaves / name).write_bytes(b'')
            key.with_name(key.name + '.used').write_bytes(b'GLXUSED2')
            self.refused(self.check(config), 'roots.checkpoints')
            (leaves / 'roots.checkpoints').write_bytes(b'')
            result = self.check(config)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_marker_the_node_would_refuse_is_refused(self):
        # A dangling link and unknown contents are refused, as the node
        # refuses them, not passed or met with a traceback.
        for case in ['dangling', 'unknown']:
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                config, key, leaves = self.fixture(Path(tmp))
                for name in ['blocks.leaves', 'receipts.leaves', 'roots.checkpoints']:
                    (leaves / name).write_bytes(b'')
                marker = key.with_name(key.name + '.used')
                if case == 'dangling':
                    marker.symlink_to(Path(tmp) / 'nowhere')
                    self.refused(self.check(config), 'cannot be read')
                else:
                    marker.write_bytes(b'GLXUSEDX')
                    self.refused(self.check(config), 'is not a used marker')

    def test_the_node_can_write_the_used_marker_beside_the_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, key, _ = self.fixture(Path(tmp))
            key.parent.chmod(0o500)
            try:
                self.refused(self.check(config), 'cannot create')
            finally:
                key.parent.chmod(0o700)

    def test_the_key_file_is_its_owners_alone_and_no_link(self):
        for mode in [0o640, 0o604, 0o660]:
            with self.subTest(mode=oct(mode)), tempfile.TemporaryDirectory() as tmp:
                config, key, _ = self.fixture(Path(tmp))
                key.chmod(mode)
                self.refused(self.check(config), 'chmod 600')
        with tempfile.TemporaryDirectory() as tmp:
            config, key, _ = self.fixture(Path(tmp))
            real = key.with_name('real.key'); key.rename(real); key.symlink_to(real)
            self.refused(self.check(config), 'not a regular file')
        with tempfile.TemporaryDirectory() as tmp:
            config, _, _ = self.fixture(Path(tmp))
            self.refused(self.check(config, user='root' if getpass.getuser() != 'root' else 'nobody'),
                         'not owned by the node')

    def test_another_keys_file_or_range_is_refused(self):
        for bytes_, why in [(key_file(parameter=bytes(18)), 'another key'),
                            (key_file(start=65536, end=131072), 'not active over'),
                            (key_file(end=131072), 'not a service key file'),
                            (key_file()[:-1], 'not a service key file'),
                            (key_file() + b'\x00', 'not a service key file'),
                            (b'GLXSUBT1' + key_file()[8:], 'not a service key file')]:
            with self.subTest(why=why, size=len(bytes_)), tempfile.TemporaryDirectory() as tmp:
                config, key, _ = self.fixture(Path(tmp))
                key.write_bytes(bytes_)
                self.refused(self.check(config), why)

    def test_a_placeholder_or_malformed_setting_is_refused(self):
        for old, new, why in [(SERVICE_KEY, 'VALIDATOR_SERVICE_KEY', '98 hex digits'),
                              (SERVICE_KEY, 'ab' * 32, '98 hex digits'),
                              ('service_leaves = [0, 65536]', 'service_leaves = [0, 1000]', 'whole bottom subtrees'),
                              ('service_leaves = [0, 65536]', '', 'service_leaves is not'),
                              ('data_dir = "/', 'data_dir = "relative/', 'not an absolute path')]:
            with self.subTest(new=new), tempfile.TemporaryDirectory() as tmp:
                config, _, _ = self.fixture(Path(tmp))
                text = config.read_text()
                self.assertIn(old, text)
                config.write_text(text.replace(old, new))
                self.refused(self.check(config), why)

    def test_leaf_stores_are_their_owners_and_regular_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, _, leaves = self.fixture(Path(tmp))
            leaves.chmod(0o777)
            self.refused(self.check(config), 'writable by others')
        with tempfile.TemporaryDirectory() as tmp:
            config, _, leaves = self.fixture(Path(tmp))
            (leaves / 'blocks.leaves').symlink_to(Path(tmp) / 'elsewhere')
            self.refused(self.check(config), 'not a regular file')

    def test_neither_is_inside_a_directory_a_reset_moves_aside(self):
        with tempfile.TemporaryDirectory() as tmp:
            config, key, leaves = self.fixture(Path(tmp))
            for away in [leaves.parent, key.parent, leaves]:
                with self.subTest(away=away):
                    self.refused(self.check(config, Path(tmp) / 'node', away), 'moves aside')

    def test_the_shipped_configs_keep_key_and_leaves_out_of_the_node_directories(self):
        # A new network or reset moves these node directories aside; the key
        # file and its leaf stores must stay where they are.
        for name, node_dirs in [('deploy/glass_coins.toml', ['/var/lib/glasscoins/node'])]:
            with self.subTest(config=name):
                text = (ROOT / name).read_text().split('\n[validator]\n', 1)[1].split('\n[', 1)[0]
                for key in ['service_key_file', 'data_dir']:
                    value = text.split(f'\n{key} = "', 1)[1].split('"', 1)[0]
                    for node_dir in node_dirs:
                        self.assertFalse(value == node_dir or value.startswith(node_dir + '/'),
                                         f'{key} {value} is inside {node_dir}')


if __name__ == '__main__':
    unittest.main()
