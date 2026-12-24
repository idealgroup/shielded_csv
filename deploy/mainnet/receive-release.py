#!/usr/bin/python3 -I
"""One operator-approved release from stdin. Install this entry point out of band."""
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile

APPROVAL = Path("/etc/glasscoins/release.allow")
MAX_BYTES = 512 * 1024 * 1024
RESULTS = (b"first\n", b"cutover\n", b"activation\n", b"routine\n", b"web\n")
FILES = {
    "release.id", "glass", "app.tar.gz", "glass_coins_mainnet.toml", "site.caddy",
    "network-id", "install-mainnet-node.sh", "glasscoins-node-mainnet.service",
    "keep-sdk-builds.sh", "morps-release.py", "node_config.py", "check-validator-key.py",
    "check-publisher-key.py", "check-faucet-records.py", "check-discovery.py",
    "ingress.sh", "identity.py", "payouts.mjs", "glass-mainnet-app.service",
    "glass-mainnet-faucet.service", "glass-mainnet-ip-intel.service",
    "glass-mainnet-ip-intel.timer", "glass-mainnet-payouts.service",
    "bitcoin-metrics.py", "glass-mainnet-metrics.service",
    "ingress-state.py", "glass-mainnet-ingress-rollback.service",
    "global.caddy", "caddy-guard.conf",
}


def require(ok):
    if not ok:
        raise ValueError("release refused")


def receive(source, stage, approval):
    commit, mode, digest = approval.split()
    # true: first start; false: full upgrade; web: the static app files only.
    require(re.fullmatch("[0-9a-f]{40}", commit) and mode in ("true", "false", "web")
            and re.fullmatch("[0-9a-f]{64}", digest))
    # No parsing or execution before checking the exact operator-approved bytes.
    sha = hashlib.sha256()
    with tempfile.TemporaryFile(dir=stage) as package:
        # Leave the same SSH stream open for external cutover acceptance.
        header = source.readline(16)
        require(re.fullmatch(rb"[1-9][0-9]{0,9}\n", header))
        remaining = int(header)
        require(remaining <= MAX_BYTES)
        while remaining:
            chunk = source.read(min(1024 * 1024, remaining))
            require(chunk)
            remaining -= len(chunk)
            sha.update(chunk)
            package.write(chunk)
        require(sha.hexdigest() == digest)
        package.seek(0)
        pending = FILES.copy()
        with tarfile.open(fileobj=package, mode="r:") as archive:
            for item in archive:
                require(item.name in pending and item.isreg() and not item.issparse()
                        and 0 < item.size <= MAX_BYTES)
                pending.remove(item.name)
                with archive.extractfile(item) as src, (stage / item.name).open("xb") as dest:
                    shutil.copyfileobj(src, dest)
        require(not pending)
    require((stage / "release.id").read_text() == f"{commit} {mode}\n")
    (stage / "glass").chmod(0o700)
    return mode


def timed_out(*_):
    raise TimeoutError


def install():
    require(len(sys.argv) == 1 and os.geteuid() == 0)
    os.chdir("/")
    os.umask(0o077)
    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(300)
    # A second admin approval may appear after the first is consumed. Serialize
    # through the whole install and acceptance on the stable, root-owned directory.
    directory = os.open(APPROVAL.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return authorized_install(directory, sys.stdin.buffer, "/var/tmp", "/var/log/scsv-mainnet-install.log")
    finally:
        os.close(directory)


def authorized_install(directory, source, temp_root, log_path):
    with APPROVAL.open("rb") as permission, tempfile.TemporaryDirectory(dir=temp_root) as tmp:
        fcntl.flock(permission, fcntl.LOCK_EX | fcntl.LOCK_NB)
        info = os.fstat(permission.fileno())
        require(info.st_uid == os.geteuid() and stat.S_ISREG(info.st_mode)
                and stat.S_IMODE(info.st_mode) == 0o600 and info.st_nlink == 1 and info.st_size <= 128)
        stage = Path(tmp)
        mode = receive(source, stage, permission.read(128).decode("ascii"))
        signal.alarm(0)
        require(os.path.samestat(APPROVAL.lstat(), info))
        # Consume even on installation failure. Re-approval requires inspection.
        APPROVAL.unlink()
        os.fsync(directory)
        # Use the normal installer umask in its fresh process. No runner-supplied
        # shell commands, arguments, environment or privileged diagnostic stream.
        with open(log_path, "ab") as log:
            return run(["/bin/bash", stage / "install-mainnet-node.sh", stage, mode], stage, log, directory)


def run(command, stage, log, lock):
    """Run the installer writing straight to the log, then return the result
    it wrote last into the private stage: first, cutover, activation, routine or web. The
    public cutover needs a separate decision on the same connection."""
    # Only the controlled pending/final records travel on SSH stdout. All
    # service diagnostics remain in the host log.
    reply = os.dup(1)
    decision = os.dup(0)
    try:
        # The installer inherits the locked directory descriptor. It holds the
        # same lock, so a receiver that dies first cannot admit a second install.
        subprocess.run(command, umask=0o022, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                       check=True, pass_fds=(reply, decision, lock),
                       env={"PATH": "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "HOME": "/root",
                            "CUTOVER_REPLY_FD": str(reply), "CUTOVER_DECISION_FD": str(decision)})
    finally:
        os.close(reply)
        os.close(decision)
    result = (stage / "install-result").read_bytes()
    require(result in RESULTS)
    return result.decode().strip()


if __name__ == "__main__":
    try:
        result = install()
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError):
        raise SystemExit("Release refused or installation failed. Inspect on the host.") from None
    print(f"install={result}")
