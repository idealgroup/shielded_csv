"""Prepare a MORPS build locally or install its public directory on the host."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import node_config  # noqa: E402


def require(ok):
    if not ok:
        raise SystemExit("Missing or inconsistent MORPS release material")


def pins(config, wallet):
    settings = json.loads(wallet)
    family = node_config.setting(config, "", "morps_key")
    require(re.fullmatch("[0-9a-f]{64}", family or "") and settings.get("morps_key") == family)
    path = node_config.setting(config, "", "morps_keys")
    directory = {"main": "glasscoins", "staging": "glass-faucet-test"}.get(settings.get("network"))
    require(directory and path == f"/etc/{directory}/morps-keys.bin")
    return family, Path(path)


def glass(binary, *args):
    return subprocess.check_output([binary, *args], text=True).strip()


def build(binary, config_path, client):
    config = node_config.read_file(config_path)
    family, installed = pins(config, (client / "network.json").read_text())
    keys = client.resolve() / installed.name
    require(not keys.is_symlink())
    if not keys.exists() or glass(binary, "morps", "key", keys) != family:
        require(glass(binary, "morps", "keygen", keys) == family)
    require(glass(binary, "morps", "key", keys) == family)
    # Only the local file path differs. Leave the release config intact.
    with tempfile.TemporaryDirectory() as tmp:
        local = Path(tmp) / "node.toml"
        local.write_text(config.replace(json.dumps(str(installed)), json.dumps(str(keys))))
        require(node_config.setting(local.read_text(), "", "morps_keys") == str(keys))
        print(glass(binary, "faucet", "--config", local, "network"))


def install(binary, config_path, archive):
    config = node_config.read_file(config_path)
    with tarfile.open(archive, "r:gz") as app:
        family, path = pins(config, app.extractfile("dist/network.json").read())
        data = app.extractfile("dist/morps-keys.bin").read()
        require(data and app.extractfile("dist/sdk/morps-keys.bin").read() == data)
    # Never replace an installed file during an upgrade. Validate before
    # linking, so a crash cannot leave a partial public file in service.
    with tempfile.NamedTemporaryFile(dir=path.parent) as candidate:
        candidate.write(data)
        candidate.flush()
        require(glass(binary, "morps", "key", candidate.name) == family)
        if not path.exists():
            os.fchmod(candidate.fileno(), 0o644)
            os.link(candidate.name, path)
        require(not path.is_symlink() and path.is_file() and path.read_bytes() == data)
        require(path.stat().st_mode & 0o7777 == 0o644 and path.stat().st_uid == os.geteuid())


if __name__ == "__main__":
    command, *args = sys.argv[1:]
    {"build": build, "install": install}[command](*map(Path, args))
