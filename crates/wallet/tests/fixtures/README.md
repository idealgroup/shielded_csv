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
