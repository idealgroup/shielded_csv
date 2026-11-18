"""Execute the workflow's staging shell with local SSH/SCP stand-ins."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/deploy-l2.yml"


from deploy_test_support import workflow_step


def step_script(name):
    return workflow_step(name, "deploy-l2.yml")


class L2Staging(unittest.TestCase):
    def test_private_staging_and_cleanup_after_success_or_failed_copy(self):
        for fail in [False, True]:
            with self.subTest(failed_copy=fail), tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                runner = base / "runner"
                remote = base / "remote"
                commands = base / "bin"
                for directory in [runner, remote, commands]:
                    directory.mkdir()
                # An existing predictable directory must not be used.
                attacker = remote / "glasscoins-node-l2"
                attacker.mkdir()
                (attacker / "sentinel").write_text("untouched")
                for name in ["target/release/glass", "app-l2.tar.gz"]:
                    path = base / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text("fixture")
                (base / "deploy").symlink_to(ROOT / "deploy", target_is_directory=True)
                (commands / "ssh").write_text("""#!/usr/bin/env python3
import os, subprocess, sys, tempfile
if sys.argv[-1] == 'mktemp -d':
    print(tempfile.mkdtemp(dir=os.environ['MOCK_REMOTE']))
    sys.exit(0)
result = subprocess.run(['bash', '-e', '-c', sys.argv[-1]], env={**os.environ, 'TMPDIR': os.environ['MOCK_REMOTE']})
sys.exit(result.returncode)
""")
                (commands / "scp").write_text("""#!/usr/bin/env python3
import os, pathlib, shutil, stat, sys
sources = sys.argv[3:-1]  # -F config, then the actual sources
stage = pathlib.Path(sys.argv[-1].removeprefix('deploy:'))
assert stage.parent.resolve() == pathlib.Path(os.environ['MOCK_REMOTE']).resolve(), str(stage)
assert stat.S_IMODE(stage.stat().st_mode) == 0o700
for source in sources:
    path = pathlib.Path(source)
    if path.name == 'node-l2.env':
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert path.parent.stat().st_mode & 0o077 == 0
        assert path.read_text() == ''.join(f'{name}={os.environ[name]}\\n' for name in ['GLASS_DA_SECRET', 'GLASS_PUBLISHER_SECRET', 'GLASS_VALIDATOR_SECRET'])
    if path.name == 'glass_coins_l2.toml':
        assert 'L2_VALIDATOR_PUBKEY' not in path.read_text()
        assert 'scan_start_height = 123456' in path.read_text()
        assert all(os.environ[name] not in path.read_text() for name in ['GLASS_DA_SECRET', 'GLASS_PUBLISHER_SECRET', 'GLASS_VALIDATOR_SECRET'])
    shutil.copy2(path, stage / path.name)
sys.exit(9 if os.environ['MOCK_FAIL'] == '1' else 0)
""")
                for command in commands.iterdir():
                    command.chmod(0o755)
                env_file = base / "job.env"
                env = {
                    **os.environ,
                    "PATH": f"{commands}:{os.environ['PATH']}",
                    "RUNNER_TEMP": str(runner),
                    "GITHUB_ENV": str(env_file),
                    "MOCK_REMOTE": str(remote),
                    "MOCK_FAIL": "1" if fail else "0",
                    "GLASS_DA_SECRET": "fixture-da-key",
                    "GLASS_PUBLISHER_SECRET": "fixture-publisher-key",
                    "GLASS_VALIDATOR_SECRET": "fixture-validator-key",
                    "L2_PUBLISHER_PUBKEY": "11" * 32,
                    "L2_VALIDATOR_PUBKEY": "22" * 32,
                    "L2_SCAN_START_HEIGHT": "123456",
                }
                result = subprocess.run(
                    ["bash", "-e", "-o", "pipefail", "-c", step_script("Copy the binary, config, units, app and keys")],
                    cwd=base, env=env, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 9 if fail else 0, result.stderr)
                self.assertEqual(list(runner.glob("l2-inputs.*")), [])
                stage = Path(env_file.read_text().strip().split("=", 1)[1])
                self.assertTrue((stage / "node-l2.env").exists())
                for secret in ["fixture-da-key", "fixture-publisher-key", "fixture-validator-key"]:
                    self.assertNotIn(secret, result.stdout + result.stderr)
                cleanup = step_script("Remove the remote staging directory").replace("${{ env.L2_STAGE }}", str(stage))
                subprocess.run(["bash", "-e", "-c", cleanup], cwd=base, env=env, check=True)
                self.assertFalse(stage.exists())
                self.assertEqual((attacker / "sentinel").read_text(), "untouched")

    def test_rebuild_keeps_signed_state_in_place(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            ledger = base / "archive"
            ledger.mkdir()
            protected = {"queue.bin": b"pending signed sigil", "bundles.jsonl": b"signed posted and unposted blocks"}
            for name, content in protected.items():
                (ledger / name).write_bytes(content)
            (ledger / "state.bin").write_bytes(b"old format")
            (ledger / "history").mkdir()
            (ledger / "history" / "leaves").write_bytes(b"old history")
            courier = base / "courier"
            courier.mkdir()
            (courier / "backup").write_bytes(b"encrypted backup")
            # A partial previous reset is harmless; repeat the actual reset
            # operation, with no point at which signed state leaves archive/.
            for attempt in range(2):
                backup = base / f"backup-{attempt}"
                subprocess.run(["bash", str(ROOT / "deploy/rebuild-l2-ledger.sh"), str(ledger), str(backup)], check=True)
                for name, content in protected.items():
                    self.assertEqual((ledger / name).read_bytes(), content)
                self.assertEqual((courier / "backup").read_bytes(), b"encrypted backup")
            self.assertEqual((base / "backup-0/state.bin").read_bytes(), b"old format")
            self.assertFalse((ledger / "state.bin").exists())
            # Only the mode the node's status 66 selects moves them, and no
            # other word does.
            refused = subprocess.run(["bash", str(ROOT / "deploy/rebuild-l2-ledger.sh"), str(ledger), str(base / "backup-x"), "everything"])
            self.assertNotEqual(refused.returncode, 0)
            for name, content in protected.items():
                self.assertEqual((ledger / name).read_bytes(), content)
            subprocess.run(["bash", str(ROOT / "deploy/rebuild-l2-ledger.sh"), str(ledger), str(base / "old-network"), "new-network"], check=True)
            self.assertEqual(list(ledger.iterdir()), [])
            for name, content in protected.items():
                self.assertEqual((base / "old-network" / name).read_bytes(), content)
            self.assertEqual((courier / "backup").read_bytes(), b"encrypted backup")

    def test_invalid_origin_fails_before_remote_staging(self):
        script = step_script("Copy the binary, config, units, app and keys")
        for origin in ["", "abc", "-1", "01", "4294967296"]:
            with self.subTest(origin=origin):
                result = subprocess.run(["bash", "-e", "-c", script], env={**os.environ, "L2_SCAN_START_HEIGHT": origin}, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("invalid L2_SCAN_START_HEIGHT", result.stdout)

    def test_workflow_shell_syntax(self):
        # Check every run block without executing any deployment action.
        text = WORKFLOW.read_text()
        for section in text.split("      - name: ")[1:]:
            name = section.split("\n", 1)[0]
            script = step_script(name)
            script = re.sub(r"\$\{\{.*?\}\}", "fixture", script)
            result = subprocess.run(["bash", "-n"], input=script, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, f"{name}: {result.stderr}")
