"""Exercise the release boundary without SSH, sudo or network access."""
import fcntl
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from unittest import mock

from deploy_test_support import ROOT

HERE = ROOT / 'deploy/mainnet'
spec = importlib.util.spec_from_file_location('receiver', HERE / 'receive-release.py')
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)
COMMIT = 'a' * 40


def package(extra=(), skip=None, mode='false'):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode='w') as tar:
        for name in [*receiver.FILES, *extra]:
            if name == skip:
                continue
            content = f'{COMMIT} {mode}\n'.encode() if name == 'release.id' else b'file'
            info = tarfile.TarInfo(name)
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return data.getvalue()


class Receiver(unittest.TestCase):
    def receive(self, data, mode='false', digest=None):
        with tempfile.TemporaryDirectory() as tmp:
            pin = digest or hashlib.sha256(data).hexdigest()
            return receiver.receive(io.BytesIO(f"{len(data)}\n".encode() + data), Path(tmp), f'{COMMIT} {mode} {pin}\n')

    def test_only_approved_bytes_and_mode(self):
        data = package()
        self.assertEqual(self.receive(data), 'false')
        with self.assertRaises(ValueError):
            self.receive(data, 'true')
        with self.assertRaises(ValueError):
            self.receive(data, digest='0' * 64)

    def test_the_flood_protection_files_are_required(self):
        for name in ('global.caddy', 'caddy-guard.conf'):
            with self.subTest(name=name):
                self.assertIn(name, receiver.FILES)
                with self.assertRaises(ValueError):
                    self.receive(package(skip=name))

    def test_each_release_mode_binds_its_identity(self):
        # A web release ships the same file set as any other.
        for mode in ('true', 'false', 'web'):
            with self.subTest(mode=mode):
                self.assertEqual(self.receive(package(mode=mode), mode), mode)
                for other in {'true', 'false', 'web'} - {mode}:
                    with self.assertRaises(ValueError):
                        self.receive(package(mode=mode), other)
        for mode in ('Web', 'routine', 'web-only'):
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                self.receive(package(mode=mode), mode)

    def test_missing_and_consumed_approval_refuse_before_install(self):
        data = package()
        message = f"{len(data)}\n".encode() + data
        digest = hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            approval = root / 'release.allow'
            directory = os.open(root, os.O_RDONLY)
            self.addCleanup(os.close, directory)
            with mock.patch.object(receiver, 'APPROVAL', approval), \
                    mock.patch.object(receiver, 'run', return_value='cutover') as install:
                def invoke():
                    return receiver.authorized_install(directory, io.BytesIO(message), root, root / 'log')
                with self.assertRaises(FileNotFoundError):
                    invoke()
                approval.write_text(f'{COMMIT} false {digest}\n')
                approval.chmod(0o600)
                self.assertEqual(invoke(), 'cutover')
                self.assertFalse(approval.exists())
                with self.assertRaises(FileNotFoundError):
                    invoke()
                install.assert_called_once()
                # The installer inherits the receiver's locked directory.
                self.assertEqual(install.call_args.args[3], directory)

    def test_frame_leaves_cutover_receipt_on_stream(self):
        data = package()
        approval = f'{COMMIT} false {hashlib.sha256(data).hexdigest()}'
        with tempfile.TemporaryDirectory() as tmp:
            source = io.BytesIO(f"{len(data)}\n".encode() + data + b'accept\n')
            self.assertEqual(receiver.receive(source, Path(tmp), approval), 'false')
            self.assertEqual(source.read(), b'accept\n')
            for frame in (b'0\n', b'-1\n', b'10\nabc', b'9999999999\n', b'1234567890123456'):
                with self.subTest(frame=frame), self.assertRaises(ValueError):
                    receiver.receive(io.BytesIO(frame), Path(tmp), approval)

    def test_flat_unique_complete_public_files(self):
        for data in [package(['./glass']), package(['glass']), package(['node-mainnet.env']),
                     package(skip='identity.py')]:
            with self.assertRaises(ValueError):
                self.receive(data)

    def test_reports_only_the_result_the_installer_wrote(self):
        # The installer writes its result into the private stage. A
        # received file of that name is refused.
        self.assertNotIn('install-result', receiver.FILES)
        with self.assertRaises(ValueError):
            self.receive(package(['install-result']))
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp)
            log = stage / 'log'
            result = stage / 'install-result'
            lock = os.open(stage, os.O_RDONLY)
            self.addCleanup(os.close, lock)
            write = 'echo "Payout providers activated."; echo detail >&2; printf "$0" > "$1/install-result"'
            for written, reported in [('first\\n', 'first'), ('cutover\\n', 'cutover'), ('activation\\n', 'activation'),
                                      ('routine\\n', 'routine'), ('web\\n', 'web')]:
                with self.subTest(written=written), log.open('ab') as out:
                    result.unlink(missing_ok=True)
                    self.assertEqual(receiver.run(['/bin/sh', '-c', write, written, stage], stage, out, lock),
                                     reported)
            # Log lines are not consulted.
            self.assertIn(b'Payout providers activated.\ndetail\n', log.read_bytes())
            for written in ['', 'activation', 'activation\\n\\n', 'Activation\\n', ' routine\\n', 'other\\n']:
                with self.subTest(written=written), log.open('ab') as out, self.assertRaises(ValueError):
                    result.unlink(missing_ok=True)
                    receiver.run(['/bin/sh', '-c', write, written, stage], stage, out, lock)
            result.unlink()
            with log.open('ab') as out, self.assertRaises(FileNotFoundError):
                receiver.run(['/bin/sh', '-c', 'echo "Payout providers activated."'], stage, out, lock)
            with log.open('ab') as out, self.assertRaises(subprocess.CalledProcessError):
                receiver.run(['/bin/sh', '-c', 'echo activation > "$0/install-result"; exit 1', stage],
                             stage, out, lock)

    def test_installer_keeps_the_install_lock_after_the_receiver_lets_go(self):
        # The receiver may die while its installer runs. The installer's
        # inherited descriptor must keep a second install out.
        child = (
            'import fcntl, os, sys, time\n'
            'stage = sys.argv[1]\n'
            'open(stage + "/started", "w").close()\n'
            'while not os.path.exists(stage + "/released"): time.sleep(0.01)\n'
            'fresh = os.open(stage, os.O_RDONLY)\n'
            'try:\n'
            '    fcntl.flock(fresh, fcntl.LOCK_EX | fcntl.LOCK_NB)\n'
            'except BlockingIOError:\n'
            '    open(stage + "/install-result", "w").write("routine\\n")\n'
            'else:\n'
            '    sys.exit("the install lock was released")\n')
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp)
            lock = os.open(stage, os.O_RDONLY)
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            outcome = {}

            def install():
                with (stage / 'log').open('ab') as out:
                    try:
                        outcome['result'] = receiver.run([sys.executable, '-c', child, stage], stage, out, lock)
                    except Exception as error:  # reported below
                        outcome['error'] = error
            thread = threading.Thread(target=install)
            thread.start()
            deadline = time.monotonic() + 10
            while not (stage / 'started').exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            # The receiver's own descriptor goes away while the installer runs.
            os.close(lock)
            (stage / 'released').touch()
            thread.join(20)
            self.assertEqual(outcome, {'result': 'routine'})

    def test_no_shell_or_alternate_commands(self):
        for cmd in ['', 'install --first', 'install; id', 'scp -t /tmp', 'internal-sftp']:
            result = subprocess.run(['sh', HERE / 'ssh-entry.sh'],
                                    env=dict(os.environ, SSH_ORIGINAL_COMMAND=cmd))
            self.assertEqual(result.returncode, 1)
