# Notes and Value Transfers

Notes are the value-transfer claims in the model:

```rust
pub struct Note {
    pub owner: ID,
    pub value: Value,
    pub serial_number: SerialNumber,
    pub ledger_state: Option<ledger::Accumulator>,
}
```

A note is addressed to an account ID and carries a serial number. The receiver
uses that serial number to prove that the same note has not already been
received by the account.

## Mint

Minting adds value to an account. The prototype models this with
`ValidityProof::Mint`, which contains a non-inclusion proof for the note serial
number relative to the receiver account.

## Spend

Spending subtracts value from the sender account. The note is addressed to the
receiver, so when the sender applies it locally the account treats it as an
outgoing note and decreases its balance.

## Receive

Receiving adds value to the receiver account. The receiver needs evidence that:

- the sender account state is valid,
- the outgoing note was included in the sender account state,
- the receiver has not already claimed the note serial number.

That bundle is represented by `ValidityProof::Receive`.

## Conservation

`Value` is the conserved resource. The code models conservation locally through
account balance updates:

- incoming notes increase balance,
- outgoing notes decrease balance,
- inclusion checks assert that the sender balance can cover the note value.

The current implementation does not yet enforce all conservation properties
cryptographically. It lays out the state transitions and proof slots where
those checks belong.
