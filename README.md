# Glass Coins

**Private payments on Bitcoin, without a second chain.**

Glass Coins keeps balances, amounts, addresses and the payment graph off-chain.
Payments are validated by the payer and the payee, client-side; the only thing
that ever reaches Bitcoin is a small *sigil* tucked into the Taproot
annex of an ordinary transaction, which spends one account state and commits to
the next. Consensus never learns who paid whom, or how much.

Moving proving and validation to the client is what keeps the on-chain footprint
flat and the ledger cheap to follow: a node tracks a single accumulator, and a
wallet catches up from a signed root and a handful of Merkle proofs.

This repository is a WIP demo of the protocol with the proof system
still stubbed out. See [Status](#status).

<p align="center">
  <img src="docs/demo.gif" width="100%"
       alt="Three terminal panes: Alice's wallet paying 3, Bob's wallet crediting the coin, and the node publishing the block underneath">
</p>

## How it works

A **sigil** is one account-state transition. It carries the **nullifier** of the
state it spends (an ephemeral public key, revealed exactly once), a commitment to
the **new account state**, an anchor, and a signature. Publishing it atomically
retires the old state and commits to the new one.

A **coin** is the value that moves. It never touches the chain: `send` emits one
and it travels to the recipient off-chain. Once the sigil carrying the payment
has landed, the sender assembles a **coin proof** — the coin together with the
proofs that its state was unspent beforehand and that the transition was
published — and hands that file over. The recipient verifies it against the root
signature it already trusts, so crediting a payment costs no round-trip to
anyone.

Full details are in the protocol specification linked below.

## Quick start

Requires [Rust](https://www.rust-lang.org/tools/install) 1.89 or newer (install
via `rustup`; the crate uses the 2024 edition).

The fastest way to see the whole thing work is the scripted demo — the one in
the recording above. It builds, starts a node, and runs two wallets side by side
in a three-pane terminal while they pay each other, all locally in a scratch
directory with no Bitcoin backend and no funded key. It needs `tmux`:

```sh
./scripts/demo.sh
```

It publishes a few unrelated payments first, so Alice pays into a ledger that
already has history rather than an empty one — that is what gives her proof's
exclusion half a range to cover and her spend a real uniqueness window. The
wallets then take strict turns, so one pane acts at a time, handing each other
a receiving address and a coin proof through files: each pane waits on a real
dependency rather than a timer. Alice cannot assemble the proof until the node
has published her transition, which is what the bottom pane shows happening;
Bob then verifies it against the signing key he already pinned, without asking
any service for anything.

To drive it yourself, start a node and talk to it with two wallets:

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
$ALICE coin-proof --coin <code> > coin.proof   # once the sigil lands
$BOB receive coin.proof                        # verified against --validator alone
$ALICE balance && $BOB balance
```

`glass wallet --help` documents the rest (`confirm`, `status`, diversified addresses,
endpoint overrides).

Configuration is one `glass_coins.toml`, bitcoin.conf style, read from the
working directory unless `--config` points elsewhere, with CLI flags taking
precedence — see [`config/glass_coins.example.toml`](config/glass_coins.example.toml).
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
  mint / send / coin-proof / receive / confirm, and root advancement.
- Sender-assembled coin proofs, so a recipient credits a payment by verifying
  one handoff string against its pinned key rather than querying a service.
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
