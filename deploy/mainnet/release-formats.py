"""Print the formats a release reads and writes, one `NAME value` line each.

Each line names a constant that gates reading persisted or signed data: the
consensus version, wallet keyfile and browser storage, node, bridge and
Lightning stores, the publisher's signed records, the validator's leaf
stores, the names registry, courier envelopes, payment requests and coin
files. A build that changes any of them writes data an older build refuses
or misreads, so the host's rollback (glass-mainnet-rollback) compares these
lines and refuses on any difference. A constant that is not found fails the
build.

    release-formats.py [ROOT]    ROOT defaults to this checkout.
"""
from pathlib import Path
import re
import runpy
import sys

HERE = Path(__file__).resolve().parent
# The six the launch baseline pins (check-baseline.py), as crate paths.
BASELINE = runpy.run_path(str(HERE / "check-baseline.py"))["FORMATS"]

NUMBER = r"^(?:pub(?:\([a-z]+\))? )?const {name}: u(?:8|16|32|64) = ([0-9]+);$"
MAGIC = r'^(?:pub(?:\([a-z]+\))? )?const {name}: &\[u8; [0-9]+\] = b"([A-Za-z0-9]+)";$'
SCRIPT = r"^export const {name} = ([0-9]+);$"

FORMATS = [(f"crates/{path}", name, NUMBER) for path, name in BASELINE.items()] + [
    # The publisher's signed DA publication records.
    ("crates/node/src/da/annex.rs", "STATE_VERSION", NUMBER),
    # The names registry: names.json and the used-token file.
    ("crates/cli/src/names.rs", "BOOK_FORMAT", NUMBER),
    ("crates/cli/src/names.rs", "USED_MAGIC", MAGIC),
    # The validator's leaf, key, subtree and used stores.
    ("crates/node/src/validator/store.rs", "MAGIC", MAGIC),
    ("crates/node/src/validator/store.rs", "KEY_MAGIC", MAGIC),
    ("crates/node/src/validator/store.rs", "SUBTREE_MAGIC", MAGIC),
    ("crates/node/src/validator/store.rs", "USED_MAGIC", MAGIC),
    # Sealed courier envelopes, held in mailboxes until opened.
    ("crates/core/src/courier.rs", "ENVELOPE_VERSION", NUMBER),
    # Payment requests, signed, that wallets and services save.
    ("crates/wallet/src/request.rs", "VERSION", NUMBER),
    # Coin files that wallets save and hand over.
    ("crates/morps-scsv/src/coin.rs", "VERSION", NUMBER),
    # The browser wallet's app data and its IndexedDB database.
    ("web/client/src/app-data.js", "APP_DATA_VERSION", SCRIPT),
    ("web/client/src/client-wallet.js", "glass-wallet-db",
     r'indexedDB\.open\("glass-wallet", ([0-9]+)\)'),
]


def formats(root):
    lines = []
    for path, name, pattern in FORMATS:
        source = (root / path).read_text(encoding="utf-8")
        found = re.findall(pattern.format(name=re.escape(name)), source, re.MULTILINE)
        if len(found) != 1:
            raise SystemExit(f"Release formats: {name} not found once in {path}.")
        lines.append(f"{path}:{name} {found[0]}\n")
    return "".join(lines)


if __name__ == "__main__":
    sys.stdout.write(formats(Path(sys.argv[1]) if len(sys.argv) > 1 else HERE.parents[1]))
