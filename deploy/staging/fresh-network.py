#!/usr/bin/env python3
"""Give the staging config a network of its own for this deploy:
`fresh-network.py <config> <deploy> <tip> <record> [<other config> ...]`.

An explicit staging reset starts a new network. This rewrites two settings of <config>
(deploy/staging/shielded_csv.toml) that make it new, and prints both:

- `marker`, the DA txid marker. It is part of the network identity, so
  wallets and services of the deploy before refuse this network as another
  one rather than open on it with coins it never had. It is two bytes: the
  publisher grinds a txid to the marker within a bounded number of tries,
  which two bytes meet and three do not. Two bytes are few enough for two
  deploys to share, and the scan start height is no part of the identity,
  so a marker is never taken twice: <record> lists, one to a line, every
  marker a staging network has had, as the host keeps it
  (deploy/staging/reserve-marker.sh, which adds this one before the config
  is installed and refuses a repeat). The marker is the first two bytes of the SHA-256 of <deploy>, a
  name for this deploy (the run's id and attempt), that are not in
  <record>, are not a marker staging had before the record was kept
  (LEGACY), are not a retired demo network's (RETIRED) and are not set by
  one of the <other config>s, the demo networks on the same chain; then of
  the hash of that hash, and so on.
- `scan_start_height`, where the node starts scanning: MARGIN blocks below
  <tip>, the DA chain's height now. Nothing of this network is published
  before the node starts, and the margin leaves the scan's first blocks a
  little depth.

Each setting must be there exactly once, in the plain form the checked-in
file has, before its first table; anything else stops the deploy rather
than start a network on a value nobody chose.
"""
import hashlib
from pathlib import Path
import re
import sys

MARGIN = 6
# Staging's markers from before the host kept a record of them.
LEGACY = {"d3a7", "d3b6"}
# Markers of demo networks on the same chain that no longer run, whose
# publications stay on it: the validator-sequenced demo's.
RETIRED = {"5c06"}
_MARKER = re.compile(r'(?m)^marker = "([0-9a-fA-F]*)"$')
_HEIGHT = re.compile(r"(?m)^scan_start_height = [0-9]+$")


def top(text):
    """The settings before the first table, where both of these are."""
    return re.split(r"(?m)^\[", text, maxsplit=1)[0]


def marker_of(path):
    found = _MARKER.findall(top(Path(path).read_text(encoding="utf-8")))
    if len(found) != 1:
        raise SystemExit(f"{path} does not set marker exactly once")
    return found[0].lower()


def recorded(path):
    """The markers <record> lists. A line that is not one stops the deploy:
    a record that cannot be read is no record of what is free."""
    markers = Path(path).read_text(encoding="utf-8").splitlines()
    if not all(re.fullmatch(r"[0-9a-f]{4}", marker) for marker in markers):
        raise SystemExit(f"{path} holds a line that is not a marker")
    return set(markers)


def choose_marker(deploy, taken):
    if len(taken) >= 16**4:
        raise SystemExit("no marker is free")
    digest = hashlib.sha256(deploy.encode()).hexdigest()
    while True:
        for start in range(0, len(digest), 4):
            marker = digest[start:start + 4]
            if marker not in taken:
                return marker
        digest = hashlib.sha256(digest.encode()).hexdigest()


def main(config_path, deploy, tip, record, *others):
    if not deploy:
        raise SystemExit("the deploy has no name")
    if not re.fullmatch(r"[1-9][0-9]*", tip) or int(tip) <= MARGIN:
        raise SystemExit("the tip is not a block height")
    text = Path(config_path).read_text(encoding="utf-8")
    head = top(text)
    for name, pattern in [("marker", _MARKER), ("scan_start_height", _HEIGHT)]:
        if len(pattern.findall(head)) != 1 or len(re.findall(rf"(?m)^[ \t]*{name}[ \t]*=", head)) != 1:
            raise SystemExit(f"{config_path} does not set {name} exactly once, in its plain form")
    rest = text[len(head):]
    marker = choose_marker(deploy, recorded(record) | LEGACY | RETIRED | {marker_of(other) for other in others})
    height = int(tip) - MARGIN
    head = _MARKER.sub(f'marker = "{marker}"', head)
    head = _HEIGHT.sub(f"scan_start_height = {height}", head)
    Path(config_path).write_text(head + rest, encoding="utf-8")
    print(f"marker {marker}, scan_start_height {height}")


if __name__ == "__main__":
    if len(sys.argv) < 5:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
