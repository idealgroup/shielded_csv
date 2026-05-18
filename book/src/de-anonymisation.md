# De-anonymisation

Tachygrams are designed to keep the long-lived account identity hidden during
normal operation, while still making double-use of an ephemeral key accountable.

The mechanism relies on one-time extractable signatures. A valid account-state
transition signs with the ephemeral private key belonging to the previous
account state. If that ephemeral key is used once, the tachygram only reveals
the corresponding ephemeral public key. If the same ephemeral public key is
used twice, the two signatures become extraction material.

## Tachygram Fields

The relevant tachygram fields are:

```rust
pub struct Tachygram {
    pub pubkey: PublicKey,
    pub msg: AccountStateCommitment,
    pub sig: Signature,
    pub enc_id: Ciphertext,
}
```

`pubkey` is the ephemeral public key for the nullified account state. `sig` is
the one-time extractable signature over the account-state commitment. `enc_id`
is the long-lived account identity encrypted under the ephemeral private key.

In the prototype, this is modeled with simple XOR stand-ins:

```rust
let sig = Signature(self.0);
let enc_id = Ciphertext(self.0 ^ id.0);
```

These lines are not a real signature or encryption scheme. They encode the
intended data dependency: the identity ciphertext can be decrypted if and only if
the ephemeral private key is recovered.

## Duplicate-Key Detection

The ledger and checkpointing flows look for duplicate ephemeral public keys.
A duplicate means two tachygrams tried to nullify the same account state:

```rust
assert_eq!(self.pubkey, duplicate.pubkey);
```

In the honest path, each ephemeral public key is used exactly once. Reuse is
therefore evidence of an equivocation or double-spend attempt.

## Extraction

When duplicate tachygrams share the same ephemeral public key, the one-time
extractable signatures allow recovery of the ephemeral private key:

```rust
let privkey = self.sig.extract_privkey(&duplicate.sig);
```

In a production construction, `extract_privkey` would be the extractor for the
one-time signature scheme. In this prototype, it is represented structurally:

```rust
pub fn extract_privkey(&self, duplicate: &Self) -> PrivateKey {
    PrivateKey(self.0 ^ duplicate.0)
}
```

The important property is not the placeholder arithmetic. The important
property is that two valid signatures under the same one-time public key expose
the corresponding private key.

## Identity Recovery

Once the ephemeral private key is extracted, it decrypts the long-lived ID
stored in the tachygram:

```rust
let id = IDSeed(self.enc_id.0 ^ privkey.0);
```

The output is the long-lived `IDSeed` plus an `ExtractionProof`:

```rust
pub fn deanonymise(&self, duplicate: &Self) -> (IDSeed, ExtractionProof)
```

Conceptually, `ExtractionProof` should prove that the identity was recovered
from a genuine duplicate-key event. The current code only provides a marker
type; a real implementation would make this proof verifiable.

## Hardware Exploit Case

The hybrid hardware flow uses hardware to sign preconfirmed account-state
commitments. If an exploit causes the hardware or host flow to reuse an
ephemeral public key across conflicting transitions, the duplicate key becomes
detectable at checkpoint time.

That duplicate key is enough to run extraction:

1. detect two tachygrams with the same ephemeral public key,
2. use their one-time extractable signatures to recover the ephemeral private
   key,
3. decrypt the tachygram's encrypted long-lived ID,
4. produce an extraction proof tying the recovered ID to the duplicate-key
   event.

This gives the protocol a recoverability path: privacy is preserved in honest
single-use operation, but a duplicate ephemeral key can deanonymise the account
that produced conflicting transitions.
