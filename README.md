# Glass Coins

**Private payments on Bitcoin, without a second chain.**

Glass Coins keeps balances, amounts, addresses and the payment graph off-chain.
Payments are validated by the payer and the payee, client-side; the only thing
that ever reaches Bitcoin is a small *sigil* tucked into the Taproot
annex of an ordinary transaction, which spends one account state and commits to
the next. Consensus never learns who paid whom, or how much — it only has to
answer one question about each sigil: *has this state been spent before?*

Moving proving and validation to the client is what keeps the on-chain footprint
flat and the ledger cheap to follow: a node tracks a single accumulator, and a
wallet catches up from a signed root and a handful of Merkle proofs.

This repository is a working demo of the protocol — real accumulators, real
proofs, real publishing to Bitcoin — with the recursive client-side proof system
still stubbed out. See [Status](#status).

<p align="center">
  <img src="docs/demo.gif" alt="Alice pays Bob 3 through a local Glass Coins node" width="100%">
</p>

## How it works

A **sigil** is one account-state transition. It carries the **nullifier** of the
state it spends (an ephemeral public key, revealed exactly once), a commitment to
the **new account state**, an anchor, and a signature. Publishing it atomically
retires the old state and commits to the new one.

A **coin** is the value that moves. It never touches the chain: `send` emits one
and it travels to the recipient off-chain as a short code naming its payee and
amount. The published sigil commits to it, so the recipient can check that the
sender's transition really landed before crediting anything.

Nodes fold every accepted sigil into **one block-structured accumulator**:

| Structure | Answers |
|---|---|
| History Merkle mountain range, one leaf per block | *Is the root I trust an ancestor of this newer one?* — how a wallet advances |
| Per-block Merkle tree over the block's sigils | *Was this transition ever accepted, and in which block?* — finality |
| Sliding-window sparse Merkle tree of recent nullifiers | *Is this state unspent right now?* — uniqueness |

Everything a wallet needs is a proof against the one signed root: non-inclusion
before spending, inclusion before crediting, and a consistency proof to move from
an older root to a newer one. Uniqueness over an account's whole lifetime — not
just the recent window — is proved by tiling the range with overlapping
window proofs. The [history accumulator note](docs/history-accumulator.pdf)
sketches the shape.

Full details are in the protocol specification linked below.

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer (install
via `rustup`; the crate uses the 2024 edition).

The fastest way to see the whole thing work is the scripted demo — it builds,
starts a node, creates two accounts, and pays one to the other, all locally in a
scratch directory with no Bitcoin backend and no funded key:

```sh
./scripts/demo.sh
```

To drive it yourself, start a node and talk to it with two wallets:

```sh
cargo build --release

# which roles a node runs — payment intake, proof serving, archive — is
# toggled per section in the config
./target/release/node --config config/glass_coins.example.toml
```

```sh
# ...and in another terminal
CFG="--config config/glass_coins.example.toml"
ALICE="./target/release/wallet $CFG --keyfile .data/alice.bin"
BOB="./target/release/wallet $CFG --keyfile .data/bob.bin"

$ALICE init && $BOB init          # accounts are created offline
$ALICE mint --amount 10           # bootstrap a balance
$BOB address --new                # a fresh, unlinkable receiving address
$ALICE send --to <address> --amount 3
$BOB receive --coin <code>        # the code the send printed
$ALICE balance && $BOB balance
```

`wallet --help` documents the rest (`confirm`, `status`, diversified addresses,
endpoint overrides).

Configuration is one `glass_coins.toml`, bitcoin.conf style, with CLI flags
taking precedence — see [`config/glass_coins.example.toml`](config/glass_coins.example.toml).
Switching `da = "memory"` to `da = "mutinynet"` and supplying a funded key
publishes to a real chain; [`config/mutinynet.toml`](config/mutinynet.toml) is a
ready-made [Mutinynet](https://mutinynet.com/) setup. Its key is **test-only** —
never fund it anywhere else.

The HTTP endpoints every role exposes are documented in [API.md](API.md).

```sh
cargo test            # unit plus end-to-end wallet ↔ node flows
```

## Status

Experimental. Not audited, not for real money.

**Working today**

- Account-state transitions, signed and published in publisher-attributed
  bundles, with a versioned on-chain framing.
- Live publishing and scanning through the Taproot annex, exercised end-to-end
  on Mutinynet.
- The consensus accumulator: history mountain range, per-block sigil trees, and
  the sliding-window sparse Merkle tree, with crash-consistent persistence and
  checkpoints.
- Real inclusion, non-inclusion, lifetime-range and consistency proofs, verified
  client-side against a pinned signing key.
- Three node roles in one binary over one shared ledger, config-toggled, with
  the node shape chosen to match the roles enabled.
- A CLI wallet: offline account creation, unlinkable diversified addresses,
  mint / send / receive / confirm, and root advancement.
- Keccak duplex-sponge hashing throughout, bit-compatible with the MORPS proof
  system so the same digests can later be proved in-circuit.

**Planned**

- The client-side proof system. `TxProof` and `StateTransitionProof` are no-ops
  today: the data flows carry all the right witnesses, but nothing is enforced
  cryptographically yet. This is the big one, and most of what follows waits on
  it.
- A constant-size lifetime-uniqueness proof, folding the current growing list of
  window tiles into one recursive object — and, once an account's history is
  provable, enforcing lifetime uniqueness at intake rather than only in the
  consensus window.
- Coin accumulators and account finalisation, so coin validity becomes an
  inclusion proof rather than a flat list hashed into the state commitment.
- Freshly random per-finalisation key rotation, replacing the demo's
  deterministic derivation.
- Fork handling, which is what the currently-unchecked sigil anchor is for.
- A bridge. `mint` credits a balance out of thin air today.

## Links

- [Glass Coins protocol specification](https://hackmd.io/H7BO61ART0CazAh752K2eQ)
- [Earlier design note](https://hackmd.io/0m_lNUfnTju2dciJCg9ZUA) (published
  under the project's former name, Shielded CSV)
- [API.md](API.md) — the services' HTTP endpoints
- [Mutinynet](https://mutinynet.com/) — the signet the publishing path is tested on
