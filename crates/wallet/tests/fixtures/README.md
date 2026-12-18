`pending-format<N>-no-sent.bin` is a deterministic, unencrypted **public test
wallet** with unbacked demo balance and no sent-history rows. It holds a signed
pending sigil over a caught-up genesis account, under the network's prover
(Mock's arm of `glass_morps::network::NetworkProver`), as the browser wallet
saves it. Never fund this wallet or broadcast the sigil. The WASM import
regression uses it to verify that retry pauses without inferring pending state
from transfer history.

`pending-current.json` selects the fixture matching this branch's keyfile schema
and records its compiled consensus version.

Regenerate the current binary and manifest from the repository root:

```sh
python3 scripts/regenerate-pending-fixture.py
```

The utility uses the workspace's locked dependencies and a seeded public test
RNG. It prepares a demo mint with the current wallet API, checks the keyfile
round-trip and unchanged pending transaction, and writes only the binary and
manifest. Its temporary Rust example is removed after the command finishes. It
reads no real wallet files and contacts no publisher, proof service or Bitcoin
node. Cargo may fetch missing locked build dependencies.
