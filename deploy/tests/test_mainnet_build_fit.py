"""The cold capacity rehearsal covers the release build with fixture identities."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from deploy_test_support import ROOT

MAINNET = ROOT / "deploy/mainnet"
FIT = (ROOT / ".github/workflows/mainnet-build-fit.yml").read_text()
BUILD = (ROOT / ".github/workflows/build-mainnet.yml").read_text()


def load(name):
    spec = importlib.util.spec_from_file_location(name, MAINNET / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def tar_bytes(files, mode="w"):
    buffer = io.BytesIO()
    with tarfile.open(mode=mode, fileobj=buffer) as archive:
        for name, data in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(data)
            archive.addfile(member, io.BytesIO(data))
    return buffer.getvalue()


class FitTest(unittest.TestCase):
    def test_guard_precedes_allocation(self):
        gate = r"(?ms)^    if: >-\n(.*?)^    concurrency:"
        self.assertEqual(re.search(gate, FIT)[1], re.search(gate, BUILD)[1])
        self.assertIn("    runs-on: ubuntu-24.04\n", FIT)
        self.assertIn("    timeout-minutes: 60\n", FIT)
        self.assertIn("group: mainnet-build-fit", FIT)
        self.assertIn("ref: ${{ github.sha }}", FIT)
        self.assertIn("persist-credentials: false", FIT)
        self.assertIn("permissions:\n  contents: read\n", FIT)
        self.assertEqual(re.findall(r"^  (\w+):", FIT.split("\non:\n")[1].split("\npermissions:")[0], re.M),
                         ["workflow_dispatch"])
        self.assertEqual(set(re.findall(r"vars\.(\w+)", FIT)), {"MAINNET_OPERATOR_ID"})
        for token in ["secrets.", "environment:", "actions/upload-artifact", "ssh ", "send-release",
                      "actions/cache", "Swatinem/rust-cache"]:
            self.assertNotIn(token, FIT)

    def test_measures_cold_setup_through_shared_packaging(self):
        steps = ["measure-build-fit.py start", "./.github/actions/mainnet-build-tools",
                 "deploy/mainnet/build-native.sh", "scripts/build-wasm.sh web/client/pkg",
                 "deploy/mainnet/build-web.sh", "deploy/mainnet/package-release.sh"]
        for workflow in (FIT, BUILD):
            self.assertEqual([workflow.index(s) for s in steps], sorted(workflow.index(s) for s in steps))
            self.assertIn("if: always() && steps.measure.outcome == 'success'", workflow)
            self.assertGreater(workflow.index("measure-build-fit.py report"), workflow.index(steps[-1]))
        self.assertGreater(FIT.index("check-fit-package.py"), FIT.index(steps[-1]))
        for fixture in ["wallet.example.invalid", "faucet.example.invalid", "192.0.2.7",
                        "MAINNET_WITHDRAWALS: deferred", "FIRST_START: 'true'", "WEB_ONLY: 'false'"]:
            self.assertIn(fixture, FIT)

    def test_receiver_and_sdk_identity(self):
        receiver, verifier = load("receive-release"), load("check-fit-package")
        commit, wallet, keys = "a" * 40, b'{"network":"main"}', b"fixture-keys"
        glue, wasm = b"glue", b"wasm"
        hashes = "".join(hashlib.sha256(part).hexdigest() + "\n" for part in [glue, wasm])
        build = hashlib.sha256(hashes.encode()).hexdigest()[:16]
        manifest = {"network": json.loads(wallet), "glue": build + "/glass_wallet.js",
                    "wasm": build + "/glass_wallet_bg.wasm"}
        app = {"dist/network.json": wallet, "dist/morps-keys.bin": keys, "dist/sdk/morps-keys.bin": keys,
               "dist/sdk/manifest.json": json.dumps(manifest).encode(),
               "dist/sdk/" + manifest["glue"]: glue, "dist/sdk/" + manifest["wasm"]: wasm}
        members = dict.fromkeys(receiver.FILES, b"fixture")
        formats = load("release-formats").formats(ROOT).encode()
        members.update({"release.id": (commit + " true\n").encode(), "network-id": b"fixture-id", "formats": formats})
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stdout(io.StringIO()):
            path = Path(directory)
            (path / "glass").write_bytes(members["glass"])
            (path / "network-id").write_bytes(b"fixture-id")
            (path / "network.json").write_bytes(wallet)
            (path / "morps-keys.bin").write_bytes(keys)
            members["app.tar.gz"] = tar_bytes(app, "w:gz")
            (path / "release.tar").write_bytes(tar_bytes(members))
            verifier.verify(path, commit)
            (path / "glass").write_bytes(b"wrong")
            with self.assertRaisesRegex(SystemExit, "Packaged CLI"):
                verifier.verify(path, commit)
            (path / "glass").write_bytes(members["glass"])
            members["formats"] = formats.replace(b" 1\n", b" 2\n", 1)
            (path / "release.tar").write_bytes(tar_bytes(members))
            with self.assertRaisesRegex(SystemExit, "Packaged formats"):
                verifier.verify(path, commit)
            members["formats"] = formats
            app["dist/sdk/" + manifest["wasm"]] = b"wrong"
            members["app.tar.gz"] = tar_bytes(app, "w:gz")
            (path / "release.tar").write_bytes(tar_bytes(members))
            with self.assertRaisesRegex(SystemExit, "content-addressed"):
                verifier.verify(path, commit)

    def test_stalled_sampler_fails_after_writing_summary(self):
        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary"
            with patch.dict(os.environ, RUNNER_TEMP=directory, GITHUB_STEP_SUMMARY=str(summary),
                            GITHUB_SHA="a" * 40, ACCELERATED_X86="false"):
                sampler = load("measure-build-fit")
                sampler.STATS.mkdir()
                row = {"time": 0, "ram_total": 2**31, "ram_available": 2**30,
                       "disks": {"1": {"path": "/runner", "size": 2**33, "free": 2**32}}}
                sampler.SAMPLES.write_text("\n".join(json.dumps(dict(row, time=i)) for i in [0, 1]) + "\n")
                with contextlib.redirect_stdout(io.StringIO()):
                    with patch.object(sampler, "snapshot", return_value=dict(row, time=2)):
                        sampler.report()
                    with patch.object(sampler, "snapshot", return_value=dict(row, time=33)):
                        with self.assertRaisesRegex(SystemExit, "Incomplete"):
                            sampler.report()
                self.assertIn("32.0 seconds", summary.read_text())
                self.assertIn("4.00 GiB minimum free", summary.read_text())


if __name__ == "__main__":
    unittest.main()
