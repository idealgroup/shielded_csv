"""Compare linked assets at their original paths and preserve links on rollback."""
import os
from pathlib import Path
import tempfile
import unittest

import test_caddy
from deploy_test_support import ROOT


class CaddySymlinks(unittest.TestCase):
    def fixture(self, base, *, binary_changed=False, unit_changed=False):
        fixture = test_caddy.Caddy()
        self.addCleanup(fixture.doCleanups)
        host, stage, snapshot, step, originals = fixture.fixture(base, binary_changed, unit_changed)
        return fixture, host, stage, snapshot, step, originals

    def link_asset(self, host, name, *, relative=True):
        path = Path(host.env[name])
        target = path.with_name(path.name + '.target')
        path.rename(target)
        link = target.name if relative else str(target)
        path.symlink_to(link)
        return path, target, link

    def runtime_actions(self, fixture, host):
        return [action for action in fixture.actions(host) if action in ['start', 'stop', 'restart', 'reload']]

    def test_relative_binary_unchanged_generation_reloads(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, host, _, snapshot, step, _ = self.fixture(Path(tmp))
            path, target, link = self.link_asset(host, 'CADDY_BIN')
            original = target.read_bytes()
            result = host.run(step)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.runtime_actions(fixture, host), ['reload'])
            self.assertFalse(snapshot.exists())
            self.assertTrue(path.is_symlink())
            self.assertEqual(os.readlink(path), link)
            self.assertEqual(target.read_bytes(), original)

    def test_absolute_links_unchanged_generation_reload(self):
        for asset in ['CADDY_BIN', 'CADDY_UNIT']:
            with self.subTest(asset=asset), tempfile.TemporaryDirectory() as tmp:
                fixture, host, _, snapshot, step, _ = self.fixture(Path(tmp))
                _, target, _ = self.link_asset(host, asset, relative=False)
                original = target.read_bytes()
                result = host.run(step)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.runtime_actions(fixture, host), ['reload'])
                self.assertEqual(target.read_bytes(), original)
                self.assertFalse(snapshot.exists())

    def test_relative_unit_unchanged_generation_reloads(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, host, stage, snapshot, step, _ = self.fixture(Path(tmp))
            path, target, _ = self.link_asset(host, 'CADDY_UNIT')
            original = target.read_bytes()
            result = host.run(step)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(self.runtime_actions(fixture, host), ['reload'])
            self.assertFalse(path.is_symlink(), 'deployment installs a regular unit with the same contents')
            self.assertEqual(path.read_bytes(), (stage / 'caddy.service').read_bytes())
            self.assertEqual(target.read_bytes(), original)
            self.assertFalse(snapshot.exists())

    def test_changed_linked_binary_version_or_unit_contents_still_restart(self):
        for asset in ['CADDY_BIN', 'CADDY_UNIT']:
            with self.subTest(asset=asset), tempfile.TemporaryDirectory() as tmp:
                fixture, host, _, snapshot, step, _ = self.fixture(
                    Path(tmp), binary_changed=asset == 'CADDY_BIN', unit_changed=asset == 'CADDY_UNIT',
                )
                path, target, _ = self.link_asset(host, asset)
                original = target.read_bytes()
                result = host.run(step)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.runtime_actions(fixture, host), ['restart'])
                self.assertFalse(path.is_symlink())
                self.assertNotEqual(path.read_bytes(), original)
                self.assertEqual(target.read_bytes(), original, 'installation must not write through the old link')
                self.assertTrue(host.read()['caddy_active'])
                self.assertEqual(host.read()['caddy_runtime_config'], 'new config')
                self.assertFalse(snapshot.exists())

    def test_failed_rollback_restores_link_bodies_and_keeps_target_contents(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, host, _, snapshot, step, originals = self.fixture(
                Path(tmp), binary_changed=True, unit_changed=True,
            )
            links = {}
            for asset, saved_name in [('CADDY_BIN', 'binary'), ('CADDY_UNIT', 'unit')]:
                path, target, link = self.link_asset(host, asset)
                links[saved_name] = (path, target, link, target.read_bytes())
            result = host.run(step, FAIL_NEW_ACTIVATION='1', FAIL_OLD_ACTIVATION='1')
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(snapshot.exists())
            self.assertEqual((snapshot / 'manifest').read_text().splitlines()[2], 'rollback')
            fixture.originals(host, originals)
            for name, (path, target, link, contents) in links.items():
                with self.subTest(asset=name):
                    self.assertTrue(path.is_symlink())
                    self.assertEqual(os.readlink(path), link)
                    self.assertEqual(target.read_bytes(), contents)
                    self.assertTrue((snapshot / name).is_symlink())
                    self.assertEqual(os.readlink(snapshot / name), link)
                    comparison = snapshot / (name + '.contents')
                    self.assertTrue(comparison.is_file())
                    self.assertFalse(comparison.is_symlink())
                    self.assertEqual(comparison.read_bytes(), contents)
            # Comparison copies are optional in existing format-3 snapshots;
            # restoration must still use the preserved links when they are absent.
            for name in links:
                (snapshot / (name + '.contents')).unlink()
            recovered = host.run(ROOT / 'deploy/caddy-transaction.sh', 'recover')
            self.assertEqual(recovered.returncode, 0, recovered.stderr)
            self.assertTrue(host.read()['caddy_active'])
            self.assertEqual(host.read()['caddy_runtime_config'], 'old config')
            self.assertFalse(snapshot.exists())
            for path, target, link, contents in links.values():
                self.assertTrue(path.is_symlink())
                self.assertEqual(os.readlink(path), link)
                self.assertEqual(target.read_bytes(), contents)
