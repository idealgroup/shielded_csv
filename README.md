# Shielded CSV

**A private payment protocol whose entire on-chain footprint is one nullifier**

Shielded CSV keeps balances, amounts, addresses and the payment graph off-chain.
Payments are validated by the payer and the payee, client-side; the only thing
that ever reaches Bitcoin is a small *sigil* tucked into the Taproot
annex of an ordinary transaction, which nullifies an account's publication key
and commits to the state being finalised. Consensus never learns who paid whom,
or how much.

This repository is a WIP demo of the protocol with the proof system
still stubbed out. See [Status](#status).

<p align="center">
  <img src="docs/demo.gif" width="100%"
       alt="Three terminal panes: Alice's wallet paying 3, Bob's wallet crediting the coin, and the node publishing the block underneath">
</p>

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer (the crate
uses the 2024 edition). With `rustup`, the first `cargo` command installs the
version [rust-toolchain.toml](rust-toolchain.toml) pins, which CI also uses.

```sh
cargo build --release

# shielded_csv reads shielded_csv.toml from the working directory,
# so put one there
cp config/shielded_csv.example.toml shielded_csv.toml

# the validator signs with an XMSS service key: make one (about a minute),
# put the service_key line it prints in [validator], and uncomment
# service_key_file, service_leaves and data_dir there, which name these paths
mkdir -p .data
SHIELDED_CSV_SERVICE_SEED=$(openssl rand -hex 32) ./target/release/shielded_csv node keygen \
  --out .data/validator.key --leaves 0 65536 --data-dir .data/validator

# which roles a node runs — payment intake, proof serving, archive — is
# toggled per section in that file
./target/release/shielded_csv node
```

```sh
# ...and in another terminal
ALICE="./target/release/shielded_csv wallet --keyfile .data/alice.bin"
BOB="./target/release/shielded_csv wallet --keyfile .data/bob.bin"

$ALICE init && $BOB init          # creating an account publishes nothing
$ALICE mint --amount 10           # bootstrap a balance
$BOB address --new                # a payment request on a fresh diversified address
$ALICE pay --to <request> 3             # one sigil for every --to; waits for the block,
                                        # ratchets and delivers to Bob's courier
$BOB receive                            # pull proofs from the courier
# Step by step: create-coin (repeatable), publish, ratchet, deliver <id>.
# Handoff by file: $ALICE pay --to <request> 3 coin.handoff; $BOB receive coin.handoff
$ALICE balance && $BOB balance
```

`shielded_csv wallet --help` documents the rest (each payment-flow step,
`update-ledger-state`, `status`, diversified addresses, endpoint overrides, and
`contact` and `request` for introducing wallets to each other and asking a contact
to pay).

Configuration is one `shielded_csv.toml`, bitcoin.conf style, read from the
working directory unless `--config` points elsewhere, with CLI flags taking
precedence. See [`config/shielded_csv.example.toml`](config/shielded_csv.example.toml).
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

What exists today is the node side: the consensus accumulator, the proofs
served over it, the publishing path onto Bitcoin, and a wallet that drives all
three. The client-side proof system is stubbed, so complete account validity is
not cryptographically established. The demo also has no deposits (`mint`
credits a balance out of thin air) and no fee handling.

## Links

- [Shielded CSV protocol specification](docs/spec.md) — also published as a book: `mdbook serve docs` (see [Contributing](CONTRIBUTING.md))
- [API.md](API.md) — the services' HTTP endpoints
- [Architecture](docs/architecture.md) and [implementation status](docs/status.md)
- [Contributing](CONTRIBUTING.md) — build, test, and review guidance
- [Agent workflow](docs/agent-workflow.md) — shared context and domain skills for coding agents
- [Mutinynet](https://mutinynet.com/) — the signet the publishing path is tested on
