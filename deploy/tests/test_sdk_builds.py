import gzip
import hashlib
import json
import tarfile
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / 'keep-sdk-builds.sh'


def pair_name(glue, wasm):
    """The directory web/build.mjs names a build of `glue` and `wasm` by."""
    digest = lambda data: hashlib.sha256(data).hexdigest()
    return digest(f'{digest(glue)}\n{digest(wasm)}\n'.encode())[:16]


def build(app, age, seed=None, glue=None, wasm=None):
    """A module build in `app`, built `age` days ago, in the directory its
    content names (web/build.mjs), with the siblings the build compresses.
    Returns its name."""
    seed = f'build {age}' if seed is None else seed
    glue = glue if glue is not None else f'glue of {seed}'.encode()
    wasm = wasm if wasm is not None else f'\0asm of {seed}'.encode()
    name = pair_name(glue, wasm)
    directory = app / 'dist/sdk' / name
    directory.mkdir(parents=True)
    for file, content in [('shielded_csv_wallet.js', glue), ('shielded_csv_wallet_bg.wasm', wasm)]:
        (directory / file).write_bytes(content)
        (directory / f'{file}.gz').write_bytes(gzip.compress(content))
        (directory / f'{file}.br').write_bytes(b'brotli of ' + content)
    stamp = 1_800_000_000 - age * 86400
    os.utime(directory, (stamp, stamp))
    return name


def run(mode, *args):
    return subprocess.run(['sh', str(SCRIPT), mode, *map(str, args)], check=True,
                          capture_output=True, text=True).stdout.strip()


def release(base, app):
    """The release tarball of `app`, as the deploys pack it."""
    tarball = base / 'app.tar.gz'
    with tarfile.open(tarball, 'w:gz') as archive:
        archive.add(app / 'dist', arcname='dist')
    return tarball


def manifest(app, name):
    """The release's manifest, naming build `name` as web/build.mjs does."""
    (app / 'dist/sdk').mkdir(parents=True, exist_ok=True)
    (app / 'dist/sdk/manifest.json').write_text(json.dumps(
        {'glue': f'{name}/shielded_csv_wallet.js', 'wasm': f'{name}/shielded_csv_wallet_bg.wasm', 'network': {}},
        separators=(',', ':')))


def builds(app):
    return sorted(p.name for p in (app / 'dist/sdk').iterdir() if p.is_dir())


def entries(listed):
    return listed.read_text().split()


class KeepSdkBuilds(unittest.TestCase):
    def deploy(self, base, old, new, change=None, published=None):
        """Deploy a build (built `new` days ago) over an app holding builds
        of `old` (ages, oldest first), each published in that order unless
        `published(names)` says which, after `change(app, names)` has had
        its way with the old app's builds. Returns the app, <kept>, <list>,
        and the names of the old builds and the new one."""
        app, kept, listed = base / 'app', base / 'kept', base / 'etc/sdk-builds'
        olds = [build(app, age) for age in old]
        if olds:
            manifest(app, olds[-1])
        listed.parent.mkdir(exist_ok=True)
        listed.write_text(''.join(f'{name}\n' for name in (published(olds) if published else olds)))
        if change:
            change(app, olds)
        run('save', app, kept, listed)
        # The deploy removes the old app and unpacks the new one.
        subprocess.run(['rm', '-rf', str(app)], check=True)
        name = build(app, new, seed=f'new {new}')
        manifest(app, name)
        run('restore', app, kept, listed, name)
        run('record', listed, name)
        return app, kept, listed, olds, name

    def test_earlier_builds_stay_beside_the_new_one(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, kept, listed, (a, b), c = self.deploy(Path(temporary), [2, 1], 0)
            self.assertEqual(builds(app), sorted([a, b, c]))
            self.assertEqual((app / f'dist/sdk/{a}/shielded_csv_wallet.js').read_text(), 'glue of build 2')
            self.assertIn(c, (app / 'dist/sdk/manifest.json').read_text())
            self.assertFalse(kept.exists())
            self.assertEqual(entries(listed), [a, b, c])
            # The .gz copies are made again from the files checked; no .br.
            self.assertEqual(sorted(p.name for p in (app / f'dist/sdk/{a}').iterdir()), [
                'shielded_csv_wallet.js', 'shielded_csv_wallet.js.gz', 'shielded_csv_wallet_bg.wasm', 'shielded_csv_wallet_bg.wasm.gz'])
            for file in ['shielded_csv_wallet.js', 'shielded_csv_wallet_bg.wasm']:
                path = app / f'dist/sdk/{a}/{file}'
                self.assertEqual(gzip.decompress(path.with_name(f'{file}.gz').read_bytes()), path.read_bytes())

    def test_an_unchanged_module_keeps_its_one_directory(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            app, kept, listed = base / 'app', base / 'kept', base / 'sdk-builds'
            first = build(app, 2)
            name = build(app, 1)
            manifest(app, name)
            listed.write_text(f'{first}\n{name}\n')
            run('save', app, kept, listed)
            subprocess.run(['rm', '-rf', str(app)], check=True)
            self.assertEqual(build(app, 1), name)
            manifest(app, name)
            run('restore', app, kept, listed, name)
            run('record', listed, name)
            self.assertEqual(builds(app), sorted([first, name]))
            # Listed once, still the newest.
            self.assertEqual(entries(listed), [first, name])

    def test_only_the_newest_five_earlier_builds_stay(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, kept, listed, olds, new = self.deploy(Path(temporary), range(8, 0, -1), 0)
            self.assertEqual(builds(app), sorted(olds[-5:] + [new]))
            self.assertFalse(kept.exists())
            # The list holds the new build and the five before it.
            self.assertEqual(entries(listed), olds[-5:] + [new])

    def test_the_old_app_keeps_its_builds(self):
        with tempfile.TemporaryDirectory() as temporary:
            app, kept, listed = Path(temporary) / 'app', Path(temporary) / 'kept', Path(temporary) / 'sdk-builds'
            name = build(app, 1)
            listed.write_text(f'{name}\n')
            run('save', app, kept, listed)
            # A deploy that swaps directories falls back on the old app whole.
            self.assertEqual((app / f'dist/sdk/{name}/shielded_csv_wallet.js').read_text(), 'glue of build 1')
            self.assertTrue((app / f'dist/sdk/{name}/shielded_csv_wallet.js.br').exists())

    def test_what_is_not_a_build_is_left_behind(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            (base / 'elsewhere').mkdir()

            def change(app, _):
                sdk = app / 'dist/sdk'
                for name in ['a b', 'Build']:
                    (sdk / name).mkdir()
                (sdk / 'dddd').symlink_to(base / 'elsewhere')

            app, kept, _, (a,), c = self.deploy(base, [2], 0, change)
            self.assertEqual(builds(app), sorted([a, c]))
            self.assertFalse(kept.exists())

    def test_a_build_whose_content_is_not_its_name_is_dropped(self):
        with tempfile.TemporaryDirectory() as temporary:
            def change(app, names):
                glue, wasm, missing, short, _ = names
                sdk = app / 'dist/sdk'
                (sdk / glue / 'shielded_csv_wallet.js').write_text('changed glue')
                (sdk / wasm / 'shielded_csv_wallet_bg.wasm').write_bytes(b'changed wasm')
                # A build without its wasm, and one whose name is not a hash.
                (sdk / missing / 'shielded_csv_wallet_bg.wasm').unlink()
                (sdk / short / 'shielded_csv_wallet.js').rename(sdk / short / 'kept.js')
                (sdk / 'abcd').mkdir()
                (sdk / short / 'kept.js').rename(sdk / 'abcd/shielded_csv_wallet.js')
                (sdk / short / 'shielded_csv_wallet_bg.wasm').rename(sdk / 'abcd/shielded_csv_wallet_bg.wasm')

            app, kept, _, (_, _, _, _, good), new = self.deploy(
                Path(temporary), [5, 4, 3, 2, 1], 0, change, lambda names: names + ['abcd'])
            self.assertEqual(builds(app), sorted([good, new]))
            self.assertFalse(kept.exists())

    def test_links_and_other_files_in_a_build_are_not_carried_over(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            (base / 'secret').write_text('not for the web')
            (base / 'secret-dir').mkdir()

            def change(app, names):
                linked, swapped = names
                sdk = app / 'dist/sdk'
                (sdk / linked / 'secret').symlink_to(base / 'secret')
                (sdk / linked / 'nested').symlink_to(base / 'secret-dir')
                (sdk / linked / 'extra.txt').write_text('extra')
                (sdk / linked / 'sub').mkdir()
                (sdk / linked / 'sub/inner').write_text('inner')
                # The pair's own files as links, even to their own content.
                (base / 'glue').write_bytes((sdk / swapped / 'shielded_csv_wallet.js').read_bytes())
                (sdk / swapped / 'shielded_csv_wallet.js').unlink()
                (sdk / swapped / 'shielded_csv_wallet.js').symlink_to(base / 'glue')

            app, kept, _, (linked, swapped), new = self.deploy(base, [2, 1], 0, change)
            self.assertEqual(builds(app), sorted([linked, new]))
            self.assertEqual(sorted(p.name for p in (app / f'dist/sdk/{linked}').iterdir()), [
                'shielded_csv_wallet.js', 'shielded_csv_wallet.js.gz', 'shielded_csv_wallet_bg.wasm', 'shielded_csv_wallet_bg.wasm.gz'])
            self.assertFalse(any(p.is_symlink() for p in (app / 'dist/sdk').rglob('*')))

    def test_bytes_moved_between_the_files_are_not_the_build(self):
        with tempfile.TemporaryDirectory() as temporary:
            def change(app, names):
                # The same bytes end to end, split at another place.
                directory = app / 'dist/sdk' / names[0]
                glue = (directory / 'shielded_csv_wallet.js').read_bytes()
                wasm = (directory / 'shielded_csv_wallet_bg.wasm').read_bytes()
                (directory / 'shielded_csv_wallet.js').write_bytes(glue + wasm[:3])
                (directory / 'shielded_csv_wallet_bg.wasm').write_bytes(wasm[3:])

            app, kept, _, _, new = self.deploy(Path(temporary), [1], 0, change)
            self.assertEqual(builds(app), [new])

    def test_compressed_copies_are_made_again_from_the_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            def change(app, names):
                directory = app / 'dist/sdk' / names[0]
                (directory / 'shielded_csv_wallet.js.gz').write_bytes(gzip.compress(b'other glue'))
                # The right bytes, then a trailer that does not check out.
                good = gzip.compress((directory / 'shielded_csv_wallet_bg.wasm').read_bytes())
                (directory / 'shielded_csv_wallet_bg.wasm.gz').write_bytes(good[:-8] + bytes(8))

            app, kept, _, (name,), _ = self.deploy(Path(temporary), [1], 0, change)
            directory = app / f'dist/sdk/{name}'
            self.assertEqual(sorted(p.name for p in directory.iterdir()), [
                'shielded_csv_wallet.js', 'shielded_csv_wallet.js.gz', 'shielded_csv_wallet_bg.wasm', 'shielded_csv_wallet_bg.wasm.gz'])
            for file in ['shielded_csv_wallet.js', 'shielded_csv_wallet_bg.wasm']:
                subprocess.run(['gzip', '-t', str(directory / f'{file}.gz')], check=True)
                self.assertEqual(gzip.decompress((directory / f'{file}.gz').read_bytes()),
                                 (directory / file).read_bytes())

    def test_a_first_deploy_keeps_nothing_and_starts_the_list(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            listed = base / 'etc/sdk-builds'
            run('save', base / 'app', base / 'kept', listed)
            new = build(base / 'app', 0)
            run('restore', base / 'app', base / 'kept', listed, new)
            self.assertEqual(builds(base / 'app'), [new])
            self.assertFalse((base / 'kept').exists())
            self.assertFalse(listed.exists())
            run('record', listed, new)
            self.assertEqual(entries(listed), [new])

    def test_without_a_list_nothing_earlier_is_kept_and_the_list_starts(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            app, kept, listed = base / 'app', base / 'kept', base / 'etc/sdk-builds'
            old = build(app, 1)
            manifest(app, old)
            run('save', app, kept, listed)
            subprocess.run(['rm', '-rf', str(app)], check=True)
            new = build(app, 0, seed='new')
            manifest(app, new)
            run('restore', app, kept, listed, new)
            run('record', listed, new)
            self.assertEqual(builds(app), [new])
            self.assertEqual(entries(listed), [new])
            self.assertEqual(listed.stat().st_mode & 0o777, 0o644)

    def test_a_build_the_list_does_not_name_is_dropped(self):
        with tempfile.TemporaryDirectory() as temporary:
            # Written into the old app, named by its own hash, and named by
            # the old app's manifest too: not published by a deploy.
            def change(app, names):
                manifest(app, build(app, 0, seed='planted'))

            app, kept, listed, (a, b), new = self.deploy(Path(temporary), [2, 1], 0, change)
            self.assertEqual(builds(app), sorted([a, b, new]))
            self.assertEqual(entries(listed), [a, b, new])

    def test_the_list_orders_the_builds_not_their_ages(self):
        with tempfile.TemporaryDirectory() as temporary:
            # The oldest published build, made to look the newest.
            def change(app, names):
                stamp = 1_900_000_000
                os.utime(app / 'dist/sdk' / names[0], (stamp, stamp))

            app, _, listed, olds, new = self.deploy(Path(temporary), range(6, 0, -1), 0, change)
            self.assertEqual(builds(app), sorted(olds[1:] + [new]))
            self.assertEqual(entries(listed), olds[1:] + [new])

    def test_a_listed_build_the_old_app_lacks_is_passed_over(self):
        with tempfile.TemporaryDirectory() as temporary:
            # A deploy that was rolled back left its build listed.
            app, _, listed, olds, new = self.deploy(
                Path(temporary), [3, 2, 1], 0, published=lambda names: names + ['0123456789abcdef'])
            self.assertEqual(builds(app), sorted(olds + [new]))
            self.assertEqual(entries(listed), olds + ['0123456789abcdef', new])

    def test_the_new_build_is_read_from_the_release_not_the_app(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source, app, kept, listed = base / 'source', base / 'app', base / 'kept', base / 'etc/sdk-builds'
            old = build(app, 1)
            listed.parent.mkdir()
            listed.write_text(f'{old}\n')
            new = build(source, 0, seed='new')
            manifest(source, new)
            tarball = release(base, source)
            # Read before the app is touched, from the release in the stage.
            self.assertEqual(run('release', tarball), new)
            run('save', app, kept, listed)
            subprocess.run(['rm', '-rf', str(app / 'dist')], check=True)
            with tarfile.open(tarball) as archive:
                archive.extractall(app)
            # The service user rewrites the unpacked app before restore runs.
            planted = build(app, 0, seed='planted')
            manifest(app, planted)
            run('restore', app, kept, listed, new)
            run('record', listed, new)
            self.assertEqual(entries(listed), [old, new])

    def test_a_release_whose_manifest_names_no_build_is_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            source = base / 'source'
            (source / 'dist/sdk').mkdir(parents=True)
            (source / 'dist/sdk/manifest.json').write_text('{"glue":"../x/shielded_csv_wallet.js"}')
            with self.assertRaises(subprocess.CalledProcessError):
                run('release', release(base, source))
            with self.assertRaises(subprocess.CalledProcessError):
                run('record', base / 'sdk-builds', 'not hex')

    def test_rolled_back_deploys_leave_the_list_as_it_was(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            app, listed = base / 'app', base / 'etc/sdk-builds'
            olds = [build(app, age) for age in range(6, 0, -1)]
            manifest(app, olds[-1])
            listed.parent.mkdir()
            listed.write_text(''.join(f'{name}\n' for name in olds))
            before = listed.read_text()
            # Two upgrades that roll back: each builds a new app beside the
            # installed one, and the installed one stays.
            for attempt in ['first', 'second']:
                candidate, kept = base / f'candidate-{attempt}', base / f'kept-{attempt}'
                name = build(candidate, 0, seed=attempt)
                run('save', app, kept, listed)
                run('restore', candidate, kept, listed, name)
            self.assertEqual(listed.read_text(), before)
            # The next upgrade succeeds, and keeps the five builds before it.
            new = base / 'new'
            name = build(new, 0, seed='third')
            run('save', app, base / 'kept', listed)
            run('restore', new, base / 'kept', listed, name)
            run('record', listed, name)
            self.assertEqual(builds(new), sorted(olds[1:] + [name]))
            self.assertEqual(entries(listed), olds[1:] + [name])

    def test_record_moves_a_build_to_the_end_and_keeps_six(self):
        with tempfile.TemporaryDirectory() as temporary:
            listed = Path(temporary) / 'etc/sdk-builds'
            for name in ['a1', 'a2', 'a3', 'a4', 'a5', 'a6', 'a7', 'a3']:
                run('record', listed, name)
            self.assertEqual(entries(listed), ['a2', 'a4', 'a5', 'a6', 'a7', 'a3'])
            self.assertFalse(Path(f'{listed}.new').exists())


if __name__ == '__main__':
    unittest.main()
