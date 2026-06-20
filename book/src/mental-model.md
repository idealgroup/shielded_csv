# Mental Model

The crate models a world with three layers:

- accounts hold private state,
- notes move value between accounts,
- the ledger records commitments and nullifiers of account states.

An account's long-lived identity is represented by an `ID`. The account does
not publish the full account state. Instead, it publishes tachygrams: compact
claims that nullify an old account state and commit to a new one.

Value moves through notes. A note has an owner, a value, and a serial number.
The serial number is what lets an account prove it has not already claimed the
same incoming note.

The ledger does not track account balances directly. It records tachygrams and
maintains enough state to prove that an account state was included and that the
ephemeral key used to nullify an account state was unique in the relevant
window.

## Online and Hybrid Paths

The online path finalizes the sender's state through the ledger before the
receiver accepts the payment as final.

The hybrid path lets a receiver accept an unfinalized transfer when a hardware
device has signed the sender's account-state commitment. The receiver later
submits the necessary tachygrams to the ledger and updates the payment from
preconfirmed to finalized.

The hardware path is not an alternative ledger. It is a local assurance layer
that helps bridge the time between an off-chain transfer and ledger finality.
