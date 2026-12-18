# Glass Coins

**A private payment protocol whose entire on-chain footprint is one nullifier**

Glass Coins keeps balances, amounts, addresses and the payment graph off-chain.
Payments are validated by the payer and the payee, client-side; the only thing
that ever reaches Bitcoin is a small *sigil* tucked into the Taproot
annex of an ordinary transaction, which nullifies an account's publication key
and commits to the state being finalised. Consensus never learns who paid whom,
or how much.

Released wallets use the experimental MORPS prover. See [Status](#status).

<p align="center">
  <img src="docs/demo.gif" width="100%"
       alt="Three terminal panes: Alice's wallet paying 3, Bob's wallet crediting the coin, and the node publishing the block underneath">
</p>

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer (the crate
uses the 2024 edition). With `rustup`, the first `cargo` command installs the
version [rust-toolchain.toml](rust-toolchain.toml) pins, which CI also uses.

To run two local wallets against an in-memory node, install `tmux` and run:

```sh
scripts/demo.sh
```

The script generates the public MORPS proof keys and a temporary validator key.
It funds Alice from the genesis deposit, pays Bob, and shows both balances.
For your own local configuration, generate the public keys with
`glass morps keygen morps-keys.bin`. Set `morps_keys` to that file and
`morps_key` to the family key printed by the command.

`glass wallet --help` documents the rest (each payment-flow step,
`update-ledger-state`, `status`, diversified addresses, endpoint overrides, and
`contact` and `request` for introducing wallets to each other and asking a contact
to pay).

Configuration is one `glass_coins.toml`, bitcoin.conf style, read from the
working directory unless `--config` points elsewhere, with CLI flags taking
precedence. See [`config/glass_coins.example.toml`](config/glass_coins.example.toml).
Switching `da = "memory"` to `da = "mutinynet"` and supplying a funded key
publishes to a real chain. [`config/mutinynet.toml`](config/mutinynet.toml) is a
ready-made [Mutinynet](https://mutinynet.com/) setup. `da = "regtest"` uses a
local `bitcoind -regtest` instead.

The HTTP endpoints every role exposes are documented in [API.md](API.md).

```sh
cargo test            # unit plus end-to-end wallet ↔ node flows
```

## Status

> [!WARNING]
> Experimental. Not completed, not audited, not for real money.

Released wallets construct and verify proofs with MORPS under the family key
pinned by their network. Full account-validity security remains unestablished.
Tests can use Mock, which checks relations in the clear and returns stub
proofs. Its `mint` credits an unbacked balance.
See the [proof boundary](docs/relations.md#proof-boundary) and
[implementation status](docs/status.md).

## Links

- [Glass Coins protocol specification](docs/spec.md) — also published as a book: `mdbook serve docs` (see [Contributing](CONTRIBUTING.md))
- [API.md](API.md) — the services' HTTP endpoints
- [Architecture](docs/architecture.md) and [implementation status](docs/status.md)
- [Contributing](CONTRIBUTING.md) — build, test, and review guidance
- [Agent workflow](docs/agent-workflow.md) — shared context and domain skills for coding agents
- [Mutinynet](https://mutinynet.com/) — the signet the publishing path is tested on
