"""Check the packaged synthetic release without installing it or publishing an artifact."""
import hashlib
import json
from pathlib import Path
import runpy
import sys
import tarfile


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def sha256(stream):
    digest = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        digest.update(block)
    return digest.hexdigest()


def verify(inputs, commit):
    receiver = runpy.run_path(str(Path(__file__).with_name("receive-release.py")))
    formats = runpy.run_path(str(Path(__file__).with_name("release-formats.py")))
    archive = inputs / "release.tar"
    require(0 < archive.stat().st_size <= receiver["MAX_BYTES"], "Release exceeds the receiver size limit")
    with tarfile.open(archive, "r:") as release:
        members = release.getmembers()
        require({part.name for part in members} == receiver["FILES"]
                and len(members) == len(receiver["FILES"])
                and all(part.isreg() and not part.issparse() and part.size > 0 for part in members),
                "Release does not match the receiver's flat file set")
        require(release.extractfile("release.id").read() == f"{commit} true\n".encode("ascii"),
                "Wrong rehearsal revision or first-start mode")
        require(release.extractfile("network-id").read() == (inputs / "network-id").read_bytes(),
                "Packaged network ID differs from the verified native build")
        require(release.extractfile("formats").read().decode() ==
                formats["formats"](Path(__file__).resolve().parents[2]),
                "Packaged formats differ from this checkout's")
        with release.extractfile("glass") as packaged, (inputs / "glass").open("rb") as selected:
            require(sha256(packaged) == sha256(selected), "Packaged CLI differs from the selected native build")
        with tarfile.open(fileobj=release.extractfile("app.tar.gz"), mode="r:gz") as app:
            wallet = app.extractfile("dist/network.json").read()
            keys = app.extractfile("dist/morps-keys.bin").read()
            require(wallet == (inputs / "network.json").read_bytes()
                    and keys == (inputs / "morps-keys.bin").read_bytes()
                    and keys == app.extractfile("dist/sdk/morps-keys.bin").read(),
                    "Web/SDK sidecars differ from the verified build")
            manifest = json.load(app.extractfile("dist/sdk/manifest.json"))
            require(manifest["network"] == json.loads(wallet), "SDK manifest pins another network")
            hashes = []
            for key in ("glue", "wasm"):
                with app.extractfile("dist/sdk/" + manifest[key]) as module:
                    hashes.append(sha256(module))
            build = hashlib.sha256(("\n".join(hashes) + "\n").encode("ascii")).hexdigest()[:16]
            require(manifest["glue"] == f"{build}/glass_wallet.js"
                    and manifest["wasm"] == f"{build}/glass_wallet_bg.wasm",
                    "SDK files do not match the manifest's content-addressed build")
    print(f"Verified synthetic release ({archive.stat().st_size:,} bytes).")


if __name__ == "__main__":
    verify(Path(sys.argv[1]), sys.argv[2])
