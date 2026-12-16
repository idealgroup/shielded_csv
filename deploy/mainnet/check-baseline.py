"""Refuse a launch build until the coordinated version reset has landed."""
from pathlib import Path
import re
import sys

FORMATS = {
    "core/src/parameters.rs": "CONSENSUS_VERSION",
    "wallet/src/wallet.rs": "KEYFILE_FORMAT",
    "core/src/ledger/mod.rs": "SIDECAR_FORMAT",
    "node/src/publisher/index.rs": "INDEX_FORMAT",
    "node/src/bridge.rs": "STORE_FORMAT",
    "cli/src/lightning/mod.rs": "LOG_FORMAT",
}


def check(root):
    for path, name in FORMATS.items():
        source = (root / "crates" / path).read_text(encoding="utf-8")
        if not re.search(rf"^(?:pub )?const {name}: u32 = 1;$", source, re.MULTILINE):
            raise SystemExit(f"Mainnet launch requires the version-1 baseline ({name}).")


if __name__ == "__main__":
    check(Path(sys.argv[1]) if len(sys.argv) > 1 else Path.cwd())
