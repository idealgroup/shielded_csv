#!/usr/bin/env python3
"""Give a web app's network.json its node's network settings:
`network-identity.py <config> <file>`.

Writes into <file> (web/client/network.json) what <config> (a node's
glass_coins.toml) decides, as node_config.app_settings reads it: the
`marker` ("" when unset), `nonce` (absent when unset: the zero nonce),
`morps_key` (absent when unset: Mock's proofs),
`uniqueness_window` and `max_anchor_age` (the node's defaults, 10000 and
100, when unset),
`sequencing` ("validator", or absent under L1 sequencing), `validator` from
`[validator] pubkey` and, under L1 sequencing, `publisher_key` from
`[publisher] pubkey` (under validator sequencing the validator is the
publisher, and `publisher_key` is removed). With
the consensus version they are the network identity the wallet derives,
creates accounts under and checks every signed root under, and `validator`
is the key it checks those signatures with. A wallet built with another
value of any of them is on another network than its node: it takes none of
the node's roots, and an account it makes binds a genesis root the node's
ledger never had.

The whole config must be in the subset node_config.py reads, and each of
these settings in its plainest form; anything else stops the build instead
of being guessed at or defaulted. So does a config without a
`[validator] pubkey`, or under L1 sequencing without a `[publisher] pubkey`,
or one that is not a key: the node then pins the key of its secret, which
the build does not have. So does one under validator sequencing whose
`[publisher] pubkey` is not the validator's, which the node refuses. A marker or a pinned key
the node refuses at startup stops the build as well, before anything is
installed. A config with
placeholders for its keys is rendered first
(deploy/render-l2-node-config.sh), and the app built from the rendered file.
"""
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import node_config  # noqa: E402


def main(config_path, network_path):
    config = node_config.read_file(config_path)
    with open(network_path, encoding="utf-8") as file:
        network = json.load(file)
    values = node_config.app_settings(config)
    node_config.apply(network, values)
    with open(network_path, "w", encoding="utf-8") as file:
        json.dump(network, file, indent=2)
        file.write("\n")
    print(f"network settings: marker {values['marker']!r}, "
          f"uniqueness_window {values['uniqueness_window']}, max_anchor_age {values['max_anchor_age']}, "
          f"sequencing {values['sequencing'] or 'l1'}, "
          f"publisher_key {values['publisher_key'] or '(the validator)'}, "
          f"validator {values['validator']}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    main(*sys.argv[1:])
