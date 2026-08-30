# Glass Coins

**A private payment protocol whose entire on-chain footprint is one nullifier**

Glass Coins keeps balances, amounts, addresses and the payment graph off-chain.
Payments are validated by the payer and the payee, client-side; the only thing
that ever reaches Bitcoin is a small *sigil* tucked into the Taproot
annex of an ordinary transaction, which spends one account state and commits to
the next. Consensus never learns who paid whom, or how much.

This repository is a WIP demo of the protocol with the proof system
still stubbed out. See [Status](#status).

<p align="center">
  <img src="docs/demo.gif" width="100%"
       alt="Three terminal panes: Alice's wallet paying 3, Bob's wallet crediting the coin, and the node publishing the block underneath">
</p>

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer (install
via `rustup`; the crate uses the 2024 edition).

```sh
cargo build --release

# glass reads glass_coins.toml from the working directory, so put one there
cp config/glass_coins.example.toml glass_coins.toml

# which roles a node runs — payment intake, proof serving, archive — is
# toggled per section in that file
./target/release/glass node
```

```sh
# ...and in another terminal
ALICE="./target/release/glass wallet --keyfile .data/alice.bin"
BOB="./target/release/glass wallet --keyfile .data/bob.bin"

$ALICE init && $BOB init          # accounts are created offline
$ALICE mint --amount 10           # bootstrap a balance
$BOB address --new                # a fresh, unlinkable receiving address
$ALICE send --to <address> --amount 3
$ALICE coin-proof <code> > coin.proof          # once the sigil lands
$BOB receive coin.proof                        # verified against --validator alone
$ALICE balance && $BOB balance
```

`glass wallet --help` documents the rest (`confirm`, `status`, diversified addresses,
endpoint overrides).

Configuration is one `glass_coins.toml`, bitcoin.conf style, read from the
working directory unless `--config` points elsewhere, with CLI flags taking
precedence. See [`config/glass_coins.example.toml`](config/glass_coins.example.toml).
Switching `da = "memory"` to `da = "mutinynet"` and supplying a funded key
publishes to a real chain. [`config/mutinynet.toml`](config/mutinynet.toml) is a
ready-made [Mutinynet](https://mutinynet.com/) setup.

The HTTP endpoints every role exposes are documented in [API.md](API.md).

```sh
cargo test            # unit plus end-to-end wallet ↔ node flows
```

## Status

> [!WARNING]
> Experimental. Not completed, not audited, not for real money.

What exists today is the node side: the consensus accumulator, the proofs
served over it, the publishing path onto Bitcoin, and a wallet that drives all
three. The client-side proof system is stubbed — the data flows carry the
witnesses a real circuit needs, so the shape is right, but nothing is enforced
cryptographically until it lands. The demo also has no bridge (`mint` credits a
balance out of thin air) and no fee handling.

## Links

- [Glass Coins protocol specification](https://hackmd.io/H7BO61ART0CazAh752K2eQ)
- [Earlier design note](https://hackmd.io/0m_lNUfnTju2dciJCg9ZUA) (published
  under the project's former name, Shielded CSV)
- [API.md](API.md) — the services' HTTP endpoints
- [Mutinynet](https://mutinynet.com/) — the signet the publishing path is tested on
