"""Exercise the release boundary without SSH, sudo or network access."""
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

from deploy_test_support import ROOT

HERE = ROOT / 'deploy/mainnet'
spec = importlib.util.spec_from_file_location('receiver', HERE / 'receive-release.py')
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)
COMMIT = 'a' * 40


def package(extra=(), skip=None):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode='w') as tar:
        for name in [*receiver.FILES, *extra]:
            if name == skip:
                continue
            content = (COMMIT + ' false\n').encode() if name == 'release.id' else b'file'
            info = tarfile.TarInfo(name)
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return data.getvalue()


class Receiver(unittest.TestCase):
    def receive(self, data, mode='false', digest=None):
        with tempfile.TemporaryDirectory() as tmp:
            pin = digest or hashlib.sha256(data).hexdigest()
            return receiver.receive(io.BytesIO(data), Path(tmp), f'{COMMIT} {mode} {pin}\n')

    def test_only_approved_bytes_and_mode(self):
        data = package()
        self.assertEqual(self.receive(data), 'false')
        with self.assertRaises(ValueError):
            self.receive(data, 'true')
        with self.assertRaises(ValueError):
            self.receive(data, digest='0' * 64)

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
            write = 'echo "Payout providers activated."; echo detail >&2; printf "$0" > "$1/install-result"'
            for written, reported in [('first\\n', 'first'), ('activation\\n', 'activation'),
                                      ('routine\\n', 'routine')]:
                with self.subTest(written=written), log.open('ab') as out:
                    result.unlink(missing_ok=True)
                    self.assertEqual(receiver.run(['/bin/sh', '-c', write, written, stage], stage, out),
                                     reported)
            # Log lines are not consulted.
            self.assertIn(b'Payout providers activated.\ndetail\n', log.read_bytes())
            for written in ['', 'activation', 'activation\\n\\n', 'Activation\\n', ' routine\\n', 'other\\n']:
                with self.subTest(written=written), log.open('ab') as out, self.assertRaises(ValueError):
                    result.unlink(missing_ok=True)
                    receiver.run(['/bin/sh', '-c', write, written, stage], stage, out)
            result.unlink()
            with log.open('ab') as out, self.assertRaises(FileNotFoundError):
                receiver.run(['/bin/sh', '-c', 'echo "Payout providers activated."'], stage, out)
            with log.open('ab') as out, self.assertRaises(subprocess.CalledProcessError):
                receiver.run(['/bin/sh', '-c', 'echo activation > "$0/install-result"; exit 1', stage],
                             stage, out)

    def test_no_shell_or_alternate_commands(self):
        for cmd in ['', 'install --first', 'install; id', 'scp -t /tmp', 'internal-sftp']:
            result = subprocess.run(['sh', HERE / 'ssh-entry.sh'],
                                    env=dict(os.environ, SSH_ORIGINAL_COMMAND=cmd))
            self.assertEqual(result.returncode, 1)
