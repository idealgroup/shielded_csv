#!/usr/bin/python3 -I
"""Commit or roll back the mainnet cutover trial, deciding from the ingress
record under one lock.

    ingress-state.py rollback ETC SITE
    ingress-state.py commit ETC SITE STAGED_SITE

During a trial the record is `trial` and ETC/ingress-maintenance.caddy holds
the maintenance include the public site replaced. Rollback puts that include
back, reloads Caddy unless it is stopped (a stopped Caddy reads the file when it
starts), and only then writes `private`; for any other state it does nothing.
Commit writes `public` only while the record is `trial` and SITE is the
staged public site. The installer's failure path, the transient rollback
timer and the boot unit all run the same rollback.
"""
import fcntl
import os
from pathlib import Path
import subprocess
import sys


def replace(path, data, mode):
    """Replace path whole and durably."""
    temp = path.with_name(path.name + ".restore")
    descriptor = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
    try:
        os.fchmod(descriptor, mode)
        os.write(descriptor, data)
        os.fsync(descriptor)
    finally:
        os.close(descriptor)
    os.replace(temp, path)
    sync_directory(path.parent)


def sync_directory(path):
    descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def main(command, etc, site, *staged):
    etc, site = Path(etc), Path(site)
    record = etc / "ingress-mainnet"
    copy = etc / "ingress-maintenance.caddy"
    with open(etc / "ingress-mainnet.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            state, _, binding = record.read_text().partition(" ")
        except FileNotFoundError:
            state = binding = ""
        if command == "rollback" and not staged:
            if state != "trial":
                return
            replace(site, copy.read_bytes(), 0o644)
            # Skip the reload only for a stopped Caddy. Any other state,
            # such as a reload in progress, must load the restored include.
            running = subprocess.run(["systemctl", "is-active", "caddy"], capture_output=True, text=True)
            if running.stdout.strip() not in ("inactive", "failed"):
                subprocess.run(["systemctl", "reload", "caddy"], check=True)
            replace(record, ("private " + binding).encode(), 0o600)
            copy.unlink()
            sync_directory(etc)
        elif command == "commit" and len(staged) == 1:
            if state != "trial" or site.read_bytes() != Path(staged[0]).read_bytes():
                sys.exit("The trial was rolled back before it was committed.")
            replace(record, ("public " + binding).encode(), 0o600)
            copy.unlink(missing_ok=True)
            sync_directory(etc)
        else:
            sys.exit(__doc__)


if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except (OSError, subprocess.CalledProcessError, TypeError) as error:
        sys.exit(f"Ingress {sys.argv[1:2]} failed: {error}")
