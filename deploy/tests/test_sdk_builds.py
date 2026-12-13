import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / 'keep-sdk-builds.sh'


def build(app, name, age):
    """A module build directory `name` in `app`, built `age` days ago."""
    directory = app / 'dist/sdk' / name
    directory.mkdir(parents=True)
    (directory / 'glass_wallet.js').write_text(name)
    stamp = 1_800_000_000 - age * 86400
    os.utime(directory, (stamp, stamp))


def run(mode, app, kept):
    subprocess.run(['sh', str(SCRIPT), mode, str(app), str(kept)], check=True)


def builds(app):
    return sorted(p.name for p in (app / 'dist/sdk').iterdir() if p.is_dir())


class KeepSdkBuilds(unittest.TestCase):
    def deploy(self, base, old, new):
        """Deploy `new` (its build names) over an app holding `old` (name: age)."""
        app, kept = base / 'app', base / 'kept'
        for name, age in old.items():
            build(app, name, age)
        (app / 'dist/sdk').mkdir(parents=True, exist_ok=True)
        (app / 'dist/sdk/manifest.json').write_text('old')
        run('save', app, kept)
        # The deploy removes the old app and unpacks the new one.
        subprocess.run(['rm', '-rf', str(app)], check=True)
        for name in new:
            build(app, name, 0)
        (app / 'dist/sdk/manifest.json').write_text('new')
        run('restore', app, kept)
        return app, kept

    def test_earlier_builds_stay_beside_the_new_one(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, kept = self.deploy(Path(temporary), {'aaaa': 2, 'bbbb': 1}, ['cccc'])
            self.assertEqual(builds(app), ['aaaa', 'bbbb', 'cccc'])
            self.assertEqual((app / 'dist/sdk/aaaa/glass_wallet.js').read_text(), 'aaaa')
            self.assertEqual((app / 'dist/sdk/manifest.json').read_text(), 'new')
            self.assertFalse(kept.exists())

    def test_an_unchanged_module_keeps_its_one_directory(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, _ = self.deploy(Path(temporary), {'aaaa': 1}, ['aaaa'])
            self.assertEqual(builds(app), ['aaaa'])

    def test_only_the_newest_five_earlier_builds_stay(self):
        with tempfile.TemporaryDirectory() as temporary:
            old = {f'b{age}': age for age in range(1, 9)}
            app, kept = self.deploy(Path(temporary), old, ['cccc'])
            self.assertEqual(builds(app), ['b1', 'b2', 'b3', 'b4', 'b5', 'cccc'])
            self.assertFalse(kept.exists())

    def test_the_old_app_keeps_its_builds(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, kept = Path(temporary) / 'app', Path(temporary) / 'kept'
            build(app, 'aaaa', 1)
            run('save', app, kept)
            # A deploy that swaps directories falls back on the old app whole.
            self.assertEqual((app / 'dist/sdk/aaaa/glass_wallet.js').read_text(), 'aaaa')

    def test_what_is_not_a_build_is_left_behind(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            sdk = base / 'app/dist/sdk'
            build(base / 'app', 'a b', 1)
            build(base / 'app', 'Build', 1)
            (base / 'elsewhere').mkdir()
            (sdk / 'dddd').symlink_to(base / 'elsewhere')
            app, kept = self.deploy(base, {'aaaa': 2}, ['cccc'])
            self.assertEqual(builds(app), ['aaaa', 'cccc'])
            self.assertFalse(kept.exists())

    def test_a_first_deploy_and_an_app_without_the_module_are_left_alone(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            run('save', base / 'app', base / 'kept')
            (base / 'app').mkdir()
            run('restore', base / 'app', base / 'kept')
            self.assertEqual(list((base / 'app').iterdir()), [])
            self.assertFalse((base / 'kept').exists())


if __name__ == '__main__':
    unittest.main()
