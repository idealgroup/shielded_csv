"""Check the operator's local DA credential without printing it or its pin."""
import hashlib
from pathlib import Path
import re
import stat
import sys

ORDER = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141


def protected(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0
            or stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1
            or info.st_size > 128):
        raise ValueError
    return path.read_bytes()


def check(etc):
    directory = etc.lstat()
    if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != 0
            or directory.st_mode & 0o022):
        raise ValueError
    data = protected(etc / "node-mainnet.env")
    match = re.fullmatch(rb"GLASS_DA_SECRET=([a-fA-F0-9]{64})\n?", data)
    if not match or not 0 < int(match[1], 16) < ORDER:
        raise ValueError
    # Provisioned once by the operator. A deployment cannot initialize a
    # missing pin or silently adopt a different key on restart.
    pin = protected(etc / "node-mainnet.env.sha256")
    if pin != hashlib.sha256(data).hexdigest().encode() + b"\n":
        raise ValueError


if __name__ == "__main__":
    try:
        check(Path(sys.argv[1]))
    except (OSError, ValueError, IndexError):
        raise SystemExit("Refusing missing, unsafe, malformed or changed publisher credentials.") from None
