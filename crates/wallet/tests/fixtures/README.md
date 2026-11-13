`main-format11-history.bin` is a deterministic, unencrypted test wallet,
not a funded or user wallet. It was generated with main revision
`058e45c5c8d91a96a6f44a3856c4691a4e222266`, whose keyfile format is 11 and
whose transfers do not contain `anchor`.

Reproduction code, run against that revision with its existing dependencies:

```rust
use glass_wallet::Wallet;
use glass_core::resource::value::Value;
use rand::SeedableRng;

let mut rng = rand::rngs::StdRng::seed_from_u64(11);
let mut wallet = Wallet::generate(&mut rng);
let payee = Wallet::generate(&mut rng);
wallet.mint(Value(10)).unwrap();
wallet.send(payee.address(), Value(3)).unwrap();
std::fs::write("main-format11-history.bin", wallet.to_keyfile()).unwrap();
```

The compatibility regression recognises this as older before decoding the
changed transfer schema. There is no migration.

`pending-format<N>-no-sent.bin` files are deterministic, unencrypted **public
test wallets**, with unbacked demo balance and no sent-history rows. Each holds a
signed pending sigil with a real genesis exclusion range. They are never funded
or broadcast. The WASM import regression uses the current branch's fixture to
verify retry pauses without inferring pending state from transfer history.

`pending-current.json` selects the fixture matching this branch's keyfile schema
and records its compiled consensus version. Older fixtures remain historical
encodings; they are not migrations and cannot be imported by later formats.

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
