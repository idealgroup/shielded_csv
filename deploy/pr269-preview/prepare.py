"""Package an already-built PR 269 wallet for the gift-preview VPS site."""

import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("web", type=Path, help="built web directory containing dist")
    parser.add_argument("output", type=Path, help="new local package directory")
    parser.add_argument("release", help="absolute destination directory on the VPS")
    parser.add_argument("--glass", type=Path, required=True, help="Linux release glass binary to package")
    parser.add_argument("--preview-ln", type=Path, required=True, help="standalone preview Lightning binary")
    args = parser.parse_args()
    if not re.fullmatch(r"/opt/glass-gift-preview/release-[a-zA-Z0-9.-]+", args.release):
        parser.error("expected a PR preview release path")

    templates = Path(__file__).resolve().parent
    expected = json.loads((templates / "network.json").read_text())
    network = json.loads((args.web / "dist/network.json").read_text())
    validator = network.get("validator")
    if not isinstance(validator, str) or not re.fullmatch(r"[0-9a-fA-F]{98}", validator):
        parser.error("build the wallet with the preview validator's 49-byte public service key")
    if expected["validator"] == "PR269_VALIDATOR_SERVICE_KEY":
        expected["validator"] = validator
    if network != expected:
        parser.error("build the wallet with the preview network.json before packaging")
    keys = args.web / "dist/morps-keys.bin"
    if not keys.is_file():
        parser.error("the built wallet is missing dist/morps-keys.bin")
    glass = args.glass.resolve()
    # Clap exits 2 for an unknown subcommand; the test CLI recognizes mint.
    mint = subprocess.run([glass, "wallet", "mint", "--help"], capture_output=True)
    if mint.returncode != 2:
        parser.error("build the release glass binary separately from tests and examples before packaging")
    family = subprocess.run([glass, "morps", "key", str(keys)], check=True,
                            text=True, stdout=subprocess.PIPE).stdout.strip()
    if not re.fullmatch(r"[0-9a-f]{64}", family) or family != network.get("morps_key"):
        parser.error("dist/morps-keys.bin must match the preview's MORPS family key")
    preview = args.preview_ln.resolve()
    version = subprocess.run([preview, "--version"], capture_output=True, text=True)
    if version.returncode or not version.stdout.startswith("preview-ln "):
        parser.error("build the standalone preview-ln binary before packaging")
    # The wallet and the node are one network only under one nonce.
    node = (templates / "node.toml").read_text()
    nonce = re.search(r'^nonce = "([0-9a-f]{64})"$', node.split("\n[", 1)[0], re.M)
    if not nonce or network.get("nonce") != nonce[1]:
        parser.error("node.toml and network.json must name the same nonce")
    # The version the checkout's wallet and node speak, for the deploy to
    # compare with the running publisher's before the site is activated.
    parameters = (templates.parent.parent / "crates/core/src/parameters.rs").read_text()
    consensus = re.search(r"^pub const CONSENSUS_VERSION: u32 = (\d+);$", parameters, re.M)
    if not consensus:
        parser.error("could not read CONSENSUS_VERSION from crates/core")
    args.output.mkdir()
    shutil.copy2(glass, args.output / "glass")
    (args.output / "glass").chmod(0o755)
    shutil.copy2(preview, args.output / "preview-ln")
    (args.output / "preview-ln").chmod(0o755)
    (args.output / "consensus-version").write_text(consensus[1] + "\n")
    shutil.copytree(args.web / "dist", args.output / "dist")
    # Every local module server.js loads; test_pr269_preview_package.py
    # starts the server from this package.
    (args.output / "client/src").mkdir(parents=True)
    for name in ("server.js", "create-handler.js", "report-handler.js", "derive-pool.js", "derive-worker.js", "ip-intel.js",
                 "client/src/argon2-key.js", "client/src/report-format.js", "package.json", "package-lock.json"):
        shutil.copy2(args.web / name, args.output / name)
    for template in sorted(templates.iterdir()):
        if template.suffix in (".toml", ".service", ".caddy"):
            content = template.read_text().replace("@RELEASE@", args.release)
            content = content.replace("@MORPS_KEY@", family)
            content = content.replace("@VALIDATOR@", network["validator"])
            content = content.replace("@COURIER_URL@", network["courier"])
            (args.output / template.name).write_text(content)


if __name__ == "__main__":
    main()
