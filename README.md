# shielded_csv

A demo implementation of [Shielded CSV](https://hackmd.io/0m_lNUfnTju2dciJCg9ZUA):
private payments on Bitcoin without a separate chain. Transfers happen off-chain;
the only thing published, inside the Taproot annex of ordinary Bitcoin
transactions, is a small nullifier that spends the sender's previous account
state, so no amounts, addresses, or transaction graph ever hit the chain.

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer
(install via `rustup`; the crate uses the 2024 edition).

```sh
# run a node (publisher, proof server, and archive roles are toggled in the config)
cargo run --bin node -- --config config/shielded_csv.example.toml

# run the wallet CLI
cargo run --bin wallet -- --help

# tests, including end-to-end wallet ↔ node flows
cargo test
```

Example configs live in `config/`, including one for
[Mutinynet](https://mutinynet.com/), where the publishing path has been tested
end-to-end. The services' HTTP endpoints are documented in [API.md](API.md).

## Status

Experimental. The nullifier accumulators, Poseidon/Merkle proofs, persistence, and
the live annex publishing path are real; the client-side recursive proofs (PCD)
are stubbed, so the demo models the data flows without enforcing them
cryptographically.
