# Implementation Status

The current crate is a runnable protocol sketch. Its main purpose is to make
state transitions concrete enough to inspect and evolve.

## Implemented Structurally

The code currently includes structural models for:

- value notes,
- account IDs,
- account-state commitments,
- tachygrams,
- account state transitions,
- ledger inclusion and uniqueness proof slots,
- hardware attestation and non-revocation proof slots,
- online and hybrid end-to-end examples.

## Placeholder Logic

Several important methods intentionally return placeholder results:

- signature verification,
- proof verification,
- accumulator updates,
- hardware non-revocation checks,
- zero-knowledge proof checks.

These placeholders make the protocol path executable while avoiding premature
commitment to specific cryptographic constructions.

## Not Yet Production Safe

This crate should not be used as a secure payment, credential, or identity
system. It does not yet provide:

- real cryptographic signatures,
- binding commitments,
- real accumulators,
- sound proof systems,
- consensus implementation,
- persistent storage,
- adversarial tests.

Any production path should replace the placeholder proofs first, then add
tests that exercise invalid transitions as carefully as valid ones.
