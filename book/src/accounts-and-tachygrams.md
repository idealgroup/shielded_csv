# Accounts and Tachygrams

An account has a persistent identity, but the active account state is bound to
an ephemeral private key:

```rust
pub struct AccountState {
    pub id: ID,
    pub privkey: PrivateKey,
    pub balance: Value,
    pub incoming_notes: Vec<note::SerialNumber>,
    pub outgoing_notes: Vec<note::SerialNumber>,
    pub ledger_state: ledger::Accumulator,
}
```

The persistent `ID` lets the account remain the same account across state
updates. The ephemeral private key lets each finalized state be nullified once.

## Genesis

Account initialization starts with an `IDSeed`. The seed derives the first
private key used to sign the genesis tachygram. Once that tachygram is included
in the ledger, the account ID also records the ledger height:

```rust
pub struct ID {
    pub randomness: IDSeed,
    pub genesis_block_height: BlockHeight,
}
```

The ledger height is included because consensus cannot otherwise check global
uniqueness of a randomly chosen identity.

## Tachygrams

A tachygram is the account-state transition object:

```rust
pub struct Tachygram {
    pub pubkey: PublicKey,
    pub msg: AccountStateCommitment,
    pub sig: Signature,
    pub enc_id: Ciphertext,
}
```

It does two things at once:

- nullifies the previous account state by revealing its ephemeral public key,
- commits to the next account state.

The encrypted identity field is intended for de-anonymising double-spends. The
tachygram signature is modeled as a one-time extractable signature: if the same
ephemeral public key appears in two tachygrams, the duplicate signatures can be
used to extract the ephemeral private key, which then decrypts `enc_id` and
recovers the long-lived account identity. See
[De-anonymisation](de-anonymisation.md) for the full flow.

## Finalization

Finalizing an account state means ingesting ledger proofs:

- an inclusion proof for the new tachygram,
- a uniqueness proof showing the nullifying public key was not already used in
  the relevant interval.

After finalization, the account can safely update its local ledger state.
