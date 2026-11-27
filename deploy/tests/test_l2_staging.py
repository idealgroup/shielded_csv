"""Execute the workflow's staging shell with local SSH/SCP stand-ins."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/deploy-l2.yml"


from deploy_test_support import workflow_step


def step_script(name):
    return workflow_step(name, "deploy-l2.yml")


class L2Staging(unittest.TestCase):
    def render(self, runner, **env):
        """Run the workflow's render step from the repository root, with
        `runner` as RUNNER_TEMP; returns the result and the rendered path."""
        env = {**os.environ, "RUNNER_TEMP": str(runner),
               "L2_VALIDATOR_PUBKEY": "b0" * 32, "L2_SCAN_START_HEIGHT": "123456",
               "DEPLOY_HOST": "l2.example", **env}
        result = subprocess.run(["bash", "-e", "-c", step_script("Render the node config")],
                                cwd=ROOT, env=env, capture_output=True, text=True)
        return result, runner / "l2-config/glass_coins_l2.toml"

    def build_network(self, tmp, runner):
        """The step's sed edit and network-identity.py command, as the
        workflow writes them, on a copy of the local network.json."""
        import json
        step = step_script("Build the web app for the validator-sequenced network")
        edit = re.search(r"(?ms)^sed -i .*?client/network.json$", step).group()
        if os.uname().sysname == "Darwin":
            edit = edit.replace("sed -i ", "sed -i '' ", 1)
        edit = re.sub(r"\$\{\{[^}]*\}\}", "example.org", edit)
        copy = re.search(r"(?m)^python3 ../deploy/network-identity\.py .*$", step).group()
        self.assertEqual(copy, 'python3 ../deploy/network-identity.py "$RUNNER_TEMP/l2-config/glass_coins_l2.toml" '
                               "client/network.json")
        self.assertLess(step.index(copy), step.index("npm run build"))
        web = Path(tmp) / "web"
        (web / "client").mkdir(parents=True)
        (Path(tmp) / "deploy").symlink_to(ROOT / "deploy", target_is_directory=True)
        source = json.loads((ROOT / "web/client/network.json").read_text())
        (web / "client/network.json").write_text(json.dumps(source, indent=2) + "\n")
        result = subprocess.run(["bash", "-ec", edit + "\n" + copy], cwd=web,
                                env={**os.environ, "RUNNER_TEMP": str(runner)}, capture_output=True, text=True)
        return result, source, json.loads((web / "client/network.json").read_text())

    def test_the_app_is_built_from_the_rendered_node_config(self):
        # The wallet derives its network identity from the node's settings;
        # built with other values than the node runs, it takes none of the
        # node's signed roots. The app is built from the same rendered file
        # the copy step stages for the node.
        import json
        sys.path.insert(0, str(ROOT / "deploy"))
        try:
            import node_config
        finally:
            sys.path.pop(0)
        workflow = WORKFLOW.read_text()
        self.assertLess(workflow.index("      - name: Render the node config"),
                        workflow.index("      - name: Build the web app for the validator-sequenced network"))
        self.assertNotIn("placeholder", step_script("Build the web app for the validator-sequenced network"))
        with tempfile.TemporaryDirectory() as tmp:
            runner = Path(tmp) / "runner"
            runner.mkdir()
            result, rendered = self.render(runner)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(rendered.stat().st_mode & 0o077, 0)
            self.assertEqual(rendered.parent.stat().st_mode & 0o077, 0)
            text = rendered.read_text()
            self.assertNotIn("L2_PUBLISHER_PUBKEY", text)
            self.assertIn("scan_start_height = 123456\n", text)
            result, source, built = self.build_network(tmp, runner)
            self.assertEqual(result.returncode, 0, result.stderr)
            config = (ROOT / "deploy/glass_coins_l2.toml").read_text().split("\n[", 1)[0]
            marker = re.search(r'(?m)^marker = "([0-9a-f]*)"$', config).group(1)
            self.assertNotEqual(source["marker"], marker)
            self.assertEqual(built["marker"], marker)
            self.assertEqual(built["sequencing"], "validator")
            # The validator is the publisher: no publisher key of its own.
            self.assertEqual(built["validator"], "b0" * 32)
            self.assertNotIn("publisher_key", built)
            self.assertEqual((built["uniqueness_window"], built["max_anchor_age"]), (200, 100))
            self.assertEqual(built["chain"], "test")
            # Every network setting the app has is the rendered config's.
            values = node_config.app_settings(text)
            self.assertEqual({key: built.get(key) for key in values}, values)
            # The cleanup step removes the rendered config.
            subprocess.run(["bash", "-e", "-c", step_script("Remove the rendered node config")],
                           env={**os.environ, "RUNNER_TEMP": str(runner)}, check=True)
            self.assertFalse((runner / "l2-config").exists())

    def test_network_identity_reads_the_config_it_is_given(self):
        import json
        script = ROOT / "deploy/network-identity.py"
        with tempfile.TemporaryDirectory() as tmp:
            client = Path(tmp) / "network.json"
            client.write_text((ROOT / "web/client/network.json").read_text())
            run = lambda toml, *args: subprocess.run(
                [sys.executable, str(script), *args, str(toml), str(client)], capture_output=True, text=True)
            # The unrendered template names its keys by placeholders, which
            # are no keys: it stops the build, as do the options that once
            # kept a key from network.json in their place.
            self.assertNotEqual(run(ROOT / "deploy/glass_coins_l2.toml").returncode, 0)
            self.assertNotEqual(run(ROOT / "deploy/glass_coins_l2.toml", "--publisher-placeholder",
                                    "L2_PUBLISHER_PUBKEY").returncode, 0)
            # A marker the node sets reaches the app, and one it stops
            # setting is cleared; a value the script cannot read stops the
            # build instead of leaving the app on another network.
            toml = Path(tmp) / "node.toml"
            pubkey = 'pubkey = "' + "b0" * 32 + '"\n[validator]\npubkey = "' + "c2" * 32 + '"\n'
            toml.write_text('marker = "ab12"  # ours\n[publisher]\nmarker = "ffff"\n' + pubkey)
            self.assertEqual(run(toml).returncode, 0)
            built = json.loads(client.read_text())
            self.assertEqual(built["marker"], "ab12")
            toml.write_text('[publisher]\nmarker = "ffff"\n' + pubkey)
            self.assertEqual(run(toml).returncode, 0)
            built = json.loads(client.read_text())
            self.assertEqual(built["marker"], "")
            self.assertEqual(built["publisher_key"], "b0" * 32)
            for unknown in ['[publisher]\nenable = true\n', '[publisher]\npubkey = "L2_PUBLISHER_PUBKEY"\n']:
                toml.write_text(unknown + '[validator]\npubkey = "' + "c2" * 32 + '"\n')
                self.assertNotEqual(run(toml).returncode, 0, unknown)
            for unreadable in ["marker = 'ab12'\n", 'marker = "a"\nmarker = "b"\n', 'marker = 5\n']:
                toml.write_text(unreadable + '[publisher]\n' + pubkey)
                self.assertNotEqual(run(toml).returncode, 0, unreadable)
            self.assertEqual(json.loads(client.read_text()), built)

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
        # Under validator sequencing the validator is the publisher: no
        # publisher secret is staged, even when the runner has one.
        assert path.read_text() == ''.join(f'{name}={os.environ[name]}\\n' for name in ['GLASS_DA_SECRET', 'GLASS_VALIDATOR_SECRET'])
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
                    "L2_PUBLISHER_PUBKEY": "12" * 32,
                    "L2_VALIDATOR_PUBKEY": "22" * 32,
                    "L2_SCAN_START_HEIGHT": "123456",
                    "DEPLOY_HOST": "l2.example",
                }
                # The copy step stages the config the render step wrote,
                # and nothing without it.
                copy = step_script("Copy the binary, config, units, app and keys")
                missing = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", copy],
                                         cwd=base, env=env, capture_output=True, text=True)
                self.assertNotEqual(missing.returncode, 0)
                self.assertIn("the rendered node config is missing", missing.stdout)
                self.assertFalse(env_file.exists())
                subprocess.run(["bash", "-e", "-c", step_script("Render the node config")],
                               cwd=base, env=env, check=True, capture_output=True)
                result = subprocess.run(["bash", "-e", "-o", "pipefail", "-c", copy],
                                        cwd=base, env=env, capture_output=True, text=True)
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
            protected = {"queue.bin": b"pending signed sigil", "bundles.jsonl": b"signed posted and unposted blocks",
                         "da-publications.json": b"anchored publications"}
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

    def test_invalid_origin_or_key_fails_before_the_build(self):
        for name, value in [("L2_SCAN_START_HEIGHT", origin)
                            for origin in ["", "abc", "-1", "01", "4294967296", "99999999999999999999"]] + \
                           [(key, bad) for key in ["L2_VALIDATOR_PUBKEY"]
                            for bad in ["", "aa" * 31, "zz" * 32, "aa" * 32 + "#"]]:
            with self.subTest(name=name, value=value), tempfile.TemporaryDirectory() as tmp:
                result, rendered = self.render(Path(tmp), **{name: value})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"invalid {name}", result.stdout)
                self.assertFalse(rendered.exists())
                self.assertEqual(list(rendered.parent.iterdir()), [])
        with tempfile.TemporaryDirectory() as tmp:
            result, rendered = self.render(Path(tmp), L2_SCAN_START_HEIGHT="4294967295")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("scan_start_height = 4294967295\n", rendered.read_text())

    def test_a_template_without_the_origin_line_is_refused(self):
        script = ROOT / "deploy/render-l2-node-config.sh"
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / "template.toml").write_text((ROOT / "deploy/glass_coins_l2.toml").read_text()
                                                .replace("scan_start_height = 0", "scan_start_height = 5"))
            env = {**os.environ, "L2_PUBLISHER_PUBKEY": "aa" * 32, "L2_VALIDATOR_PUBKEY": "b0" * 32,
                   "L2_SCAN_START_HEIGHT": "7", "DEPLOY_HOST": "l2.example"}
            result = subprocess.run(["bash", str(script), str(base / "template.toml"), str(base / "out.toml")],
                                    env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(sorted(path.name for path in base.iterdir()), ["template.toml"])

    def test_workflow_shell_syntax(self):
        # Check every run block without executing any deployment action.
        text = WORKFLOW.read_text()
        for section in text.split("      - name: ")[1:]:
            name = section.split("\n", 1)[0]
            script = step_script(name)
            script = re.sub(r"\$\{\{.*?\}\}", "fixture", script)
            result = subprocess.run(["bash", "-n"], input=script, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, f"{name}: {result.stderr}")
