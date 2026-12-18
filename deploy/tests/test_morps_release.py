"""Exercise public proof material preparation with temporary paths only."""
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from deploy_test_support import ROOT

spec = importlib.util.spec_from_file_location("release", ROOT / "deploy/morps-release.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class MorpsRelease(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.client = Path(tmp.name)
        self.config = ROOT / "deploy/staging/glass_coins.toml"
        self.family = release.node_config.setting(self.config.read_text(), "", "morps_key")
        self.wallet = {"network": "staging", "morps_key": self.family}
        self.keys = self.client / "morps-keys.bin"
        self.archive = self.client / "app.tar.gz"

    def test_no_missing_or_mismatched_pin(self):
        for family in (None, "ff" * 32):
            self.wallet["morps_key"] = family
            with self.assertRaises(SystemExit):
                release.pins(self.config.read_text(), json.dumps(self.wallet))
        with self.assertRaises(SystemExit):
            release.pins("", json.dumps(self.wallet))

    def test_build_uses_the_runner_file_without_changing_config(self):
        (self.client / "network.json").write_text(json.dumps(self.wallet))
        self.keys.write_bytes(b"directory")
        original = self.config.read_text()

        def cli(binary, command, *args):
            if command == "morps":
                return self.family
            self.assertEqual(release.node_config.setting(args[1].read_text(), "", "morps_keys"),
                             str(self.keys.resolve()))
            return "identity"

        with patch.object(release, "glass", cli), patch("builtins.print") as output:
            release.build("glass", self.config, self.client)
            output.assert_called_once_with("identity")
        self.assertEqual(self.config.read_text(), original)

    def install(self, sdk=b"public", mismatch=False):
        with tarfile.open(self.archive, "w:gz") as app:
            for name, data in [("network.json", json.dumps(self.wallet).encode()),
                               ("morps-keys.bin", b"public"), ("sdk/morps-keys.bin", sdk)]:
                info = tarfile.TarInfo("dist/" + name)
                info.size = len(data)
                app.addfile(info, io.BytesIO(data))
        with patch.object(release, "pins", return_value=(self.family, self.keys)), \
                patch.object(release, "glass", return_value="wrong" if mismatch else self.family):
            release.install("glass", self.config, self.archive)

    def test_install_only_matching_material_and_never_replace(self):
        with self.assertRaises(SystemExit):
            self.install(sdk=b"other")
        with self.assertRaises(SystemExit):
            self.install(mismatch=True)
        self.assertFalse(self.keys.exists())
        self.install()
        self.install()
        self.assertEqual(self.keys.read_bytes(), b"public")
        self.assertEqual(self.keys.stat().st_mode & 0o777, 0o644)
        self.keys.write_bytes(b"original")
        with self.assertRaises(SystemExit):
            self.install()
        self.assertEqual(self.keys.read_bytes(), b"original")
