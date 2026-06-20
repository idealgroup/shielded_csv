# Hybrid Hardware Flow

The hybrid flow adds a hardware state machine that can sign account-state
commitments before ledger finality.

The hardware model has:

- a long-lived hardware private key,
- an issuer attestation placeholder,
- a monotonic nonce,
- the latest account-state commitment,
- a revocation-list view,
- a list of unfinalized notes.

## Hardware Proofs

`HardwareProof` is a placeholder zero-knowledge proof object:

```rust
pub struct HardwareProof {
    pub attestation: Attestation,
    pub pubkey: PublicKey,
    pub signature: Signature,
    pub nonce: Nonce,
    pub non_revocation_proof: NonRevocationProof,
}
```

Conceptually, this proves that a non-revoked, attested hardware device signed a
nonce and account-state commitment. The proof is meant to hide the hardware
public key while still proving that the device is authorized and not revoked.

## Preconfirmation

In `examples/e2e_hybrid.rs`, Bob accepts Alice's payment before Alice's
tachygram is finalized on the ledger. He does this by checking Alice's
hardware-backed state transition proof.

Bob then stores the unfinalized note and related tachygrams in his hardware
firmware state. Later, he submits the tachygrams to the ledger and updates the
payment using Alice's finalized state proof.

## Security Intent

The hybrid flow is designed around recoverability. If faulty hardware signs
conflicting offline transitions, the conflict should be detected at checkpoint
time. The prototype models this with nonce-bearing hardware proofs and ledger
revocation-list state, but the real cryptographic enforcement is still future
work.

One important recovery case is duplicate ephemeral-key use after a hardware
exploit. If two conflicting tachygrams reuse the same ephemeral public key,
their one-time extractable signatures can reveal the ephemeral private key.
That private key decrypts the long-lived ID embedded in the tachygram, allowing
the conflicting account to be de-anonymised. The detailed mechanism is covered
in [De-anonymisation](de-anonymisation.md).
