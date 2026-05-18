# Ledger Finality

The ledger records tachygrams:

```rust
pub struct Ledger {
    height: BlockHeight,
    accumulator: Accumulator,
    tachygrams: Vec<(Tachygram, BlockHeight)>,
    signature: ValidatorSignature,
    revocation_list: Vec<hardware::PublicKey>,
}
```

The ledger state contains a block height, an accumulator, a list of accepted
tachygrams, a validator signature placeholder, and a hardware revocation list.

## Updating the Ledger

The ledger accepts a tachygram when:

- the previous ledger validity proof verifies,
- the tachygram signature verifies,
- the tachygram well-formation proof verifies.

In the current prototype these checks return `true`, but the call structure
shows where real consensus and proof verification would be added.

## Inclusion Proofs

An inclusion proof shows that a tachygram is present in the ledger accumulator.
The prototype asserts that the tachygram exists in the ledger's local vector,
then returns a placeholder inclusion proof with the account-state commitment
and current accumulator.

## Uniqueness Proofs

A tachygram uniqueness proof is a non-inclusion proof over the relevant ledger
interval. Conceptually, it says that the ephemeral public key used to nullify an
account state was not used twice between the previous and current account-state
tachygrams.

This is the core ledger-side double-spend prevention mechanism in the online
flow.
