# shielded-csv

`shielded-csv` is a Rust prototype for modeling shielded payments.
It sketches how private account states, transferable notes,
ledger commitments, and optional hardware-assisted offline transfers can fit
together.

The crate is currently a protocol model rather than a production
implementation. Many cryptographic operations are represented by placeholder
types and `TODO` verification methods so the flow can be explored without a
full proof system, signature scheme, accumulator, or consensus implementation.

## What It Models

The model is built around three core abstractions:

- `Resource`: something conserved by a state, such as `Value` or `ID`.
- `Claim`: a claim over a resource, such as a value-bearing `Note` or an
  account-state `Tachygram`.
- `State`: a state machine that accepts claims and produces validity proofs.

The main state machines are:

- `AccountState`: tracks an account's persistent identity, ephemeral private
  key, balance, incoming notes, outgoing notes, and latest ledger state.
- `Ledger`: records tachygrams, tracks block height, and represents validator
  consensus through placeholder validator signatures.
- `Hardware`: models a secure hardware device that signs account-state
  commitments with a monotonic nonce for hybrid online/offline transfers.

## Main Concepts

### Notes

A `Note` represents a value transfer. It contains:

- an owner `ID`,
- a `Value`,
- a serial number used for uniqueness,
- an optional ledger accumulator state.

Accounts can update themselves with note validity proofs for three cases:

- `Mint`: receive a newly minted note.
- `Spend`: send a note to another account.
- `Receive`: receive a note from another account state, including proofs that
  the sender state included the outgoing note and the receiver has not already
  claimed it.

### Tachygrams

A `Tachygram` atomically nullifies an old account state and commits to a new
account state. It contains:

- the ephemeral public key from the nullified state,
- a commitment to the new account state,
- a one-time extractable signature used by the ledger to validate the
  transition,
- encrypted long-lived account identity material used for double-spend
  de-anonymisation.

The ledger maintains tachygrams and can produce placeholder inclusion and
uniqueness proofs.

If a hardware exploit or other fault causes the same ephemeral public key to be
used in two tachygrams, the duplicate one-time signatures can be used to
extract the ephemeral private key. That key decrypts the long-lived account ID
embedded in the tachygram, making the conflicting account recoverable and
accountable.

### Account State

An account has a persistent `ID`, but each finalized account state uses an
ephemeral private key. Sending value advances the account state by:

1. Recording an outgoing note.
2. Creating a new ephemeral private key.
3. Signing a new account-state commitment with the previous private key.
4. Submitting the resulting tachygram to the ledger.
5. Finalizing the account state after ledger inclusion and uniqueness proofs
   are available.

### Hybrid Hardware Flow

The hardware model supports a preconfirmation flow where a receiver can accept
an unfinalized transfer up to a configured depth. Hardware signs account-state
commitments with a monotonic nonce and produces a placeholder zero-knowledge
hardware proof that includes attestation and non-revocation data.

This is demonstrated in `examples/e2e_hybrid.rs`.

## Repository Layout

```text
src/
  claim/
    note.rs              Value-transfer claims.
    tachygram/           Account-state transition claims.
  resource/
    id.rs                Persistent account identity resources.
    value.rs             Conserved value resources.
  state/
    account.rs           Account state machine.
    ledger.rs            Ledger state machine.
    hardware.rs          Hardware-assisted state machine.
examples/
  e2e_consensus.rs       Online consensus-backed transfer flow.
  e2e_hybrid.rs          Hybrid hardware/preconfirmation transfer flow.
```

## Getting Started

Install Rust, then build and test the crate:

```sh
cargo test
```

Run the online consensus example:

```sh
cargo run --example e2e_consensus
```

Run the hybrid hardware example:

```sh
cargo run --example e2e_hybrid
```

The examples do not print output; successful completion means all modeled
assertions passed.

## Book

This repository also includes an mdBook guide under `book/src`.

If `mdbook` is installed, build it with:

```sh
mdbook build
```

The rendered HTML is written to `book/html`.

## Example Flow

The online consensus example follows this shape:

1. Create a ledger.
2. Initialize Alice and Bob accounts by submitting genesis tachygrams.
3. Mint a value note to Alice.
4. Have Alice create a note addressed to Bob.
5. Update Alice's state and submit her tachygram to the ledger.
6. Finalize Alice's state using ledger inclusion and uniqueness proofs.
7. Have Bob receive the note using Alice's finalized state proof.

The hybrid example follows a similar transfer, but Bob temporarily accepts
Alice's unfinalized state through a hardware proof, then later finalizes the
transfer after submitting the relevant tachygrams to the ledger.

## Current Limitations

This repository intentionally leaves many production pieces as placeholders:

- Signature verification returns `true`.
- Proof verification returns `true`.
- Accumulator updates are not implemented.
- Hardware attestation and non-revocation proofs are modeled structurally only.
- There are no adversarial tests or cryptographic soundness guarantees.
- Some APIs are still public for convenience while the model is being shaped.

Treat the code as an executable protocol sketch, useful for reasoning about
state transitions and API boundaries, not as a secure payment or identity
system.

## Development Notes

The project uses Rust 2024 edition and currently depends on `rand` for random
seeds, serial numbers, keys, and commitments.

Useful commands:

```sh
cargo fmt
cargo test
cargo run --example e2e_consensus
cargo run --example e2e_hybrid
```

When extending the model, prefer adding explicit proof types and verification
relations before replacing the placeholder checks. That keeps the protocol flow
readable while making each security assumption visible.
