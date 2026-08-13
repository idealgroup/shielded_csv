//! The account-facing [`State`] view over the real ledger.
//!
//! The ledger itself is [`crate::ledger::Ledger`] (the accumulator state
//! machine) and deliberately holds no signing key. A [`Validator`] pairs a
//! [`Ledger<Archival>`] with the [`ValidatorKey`] that attests its roots, and
//! wires the pair into the `Claim`/`State` abstraction: it implements
//! [`State`] for [`Sigil`] claims with real [`SignedRoot`] validity proofs and
//! real inclusion (MMR) / non-inclusion (SMT) proofs against its roots.

use crate::{
    account::AccountState,
    claim::sigil::{self, Sigil, Signature, encode_bundle},
    ledger::{
        Archival, BlockHeight, Ledger, SignedRoot, StateRoot, ValidatorKey,
        accumulator::{Accumulator, InclusionAccumulator, NonInclusionAccumulator},
        smt::key_of,
    },
    publisher::PublisherKey,
    resource::id::PublicKey,
    state::{State, account::StateTransitionProof},
};

impl AccountState {
    /// Advance the account's view of the ledger to a newer root.
    pub fn update_ledger_state(
        &mut self,
        state_transition_proof: StateTransitionProof,
        root: StateRoot,
    ) -> StateTransitionProof {
        assert!(state_transition_proof.verify());
        self.ledger_state = root;
        StateTransitionProof::UpdateLedgerState
    }
}

/// A validator: the full-state ledger paired with the key that signs its
/// roots. Every [`State`] transition returns a fresh [`SignedRoot`]
/// attestation, and each update requires the previous one — so the validity
/// proofs chain from root to root.
///
/// This is the *exploratory* `Claim`/`State`-trait wiring, not a running
/// service: the node's services attest roots with [`ValidatorKey`] directly
/// (see the `vrpc`/`archive`/`publisher` modules). Kept to prototype the
/// account-state transition abstraction.
pub struct Validator {
    ledger: Ledger<Archival>,
    key: ValidatorKey,
    /// In the permissioned iteration the validator *is* the publisher, so it
    /// signs the single-sigil bundles it ingests — ingest verifies them like
    /// any other, and the resulting sigils are attributed to this key.
    publisher: PublisherKey,
}

impl Validator {
    pub fn new(ledger: Ledger<Archival>, key: ValidatorKey, publisher: PublisherKey) -> Self {
        Self {
            ledger,
            key,
            publisher,
        }
    }

    /// The publishing identity this validator attributes its sigils to.
    pub fn publisher(&self) -> PublicKey {
        self.publisher.public()
    }

    /// The underlying accumulator state machine.
    pub fn ledger(&self) -> &Ledger<Archival> {
        &self.ledger
    }

    /// The validator's identity — the key clients pin attestations against.
    pub fn public(&self) -> crate::resource::id::PublicKey {
        PublicKey(self.key.public())
    }

    /// Sign the ledger's current root.
    pub fn attest(&self) -> SignedRoot {
        self.key.sign(self.ledger.root())
    }
}

impl State for Validator {
    type Genesis = ();
    type GenesisClaim = ();
    type Claim = Sigil;
    type ValidityProof = SignedRoot;

    fn genesis(_genesis: &(), _claim: &(), initial: &Self) -> SignedRoot {
        initial.attest()
    }

    /// Ingest a signed sigil as a single-sigil block, appending its nullifier
    /// to the accumulators and attesting the new root.
    fn update(
        &mut self,
        sigil: &Sigil,
        signature: &Signature,
        ledger_validity_proof: &SignedRoot,
    ) -> SignedRoot {
        // The prior proof must be this validator's own attestation of the
        // state being advanced — not just any valid signature.
        assert_eq!(ledger_validity_proof.validator, self.key.public());
        assert_eq!(ledger_validity_proof.root, self.ledger.root());
        assert!(ledger_validity_proof.verify());
        assert!(sigil.verify(signature));
        let height = self.ledger.last_height().map_or(0, |h| h + 1);
        let bundle = self.publisher.sign(vec![*sigil]);
        let outcome = self.ledger.ingest_block(height, [encode_bundle(&bundle)]);
        // The ledger silently drops rejected sigils (double spend within the
        // window, etc.); refuse to attest a transition that did not happen —
        // otherwise a later prove_claim_inclusion would panic on the absent
        // nullifier.
        assert_eq!(
            outcome.accepted, 1,
            "ledger rejected the sigil (double spend or malformed)"
        );
        self.attest()
    }

    /// Prove the sigil itself is included in the ledger's MMR — the leaf binds
    /// the nullifier, the account-state commitment, the signature, and the
    /// publisher, so this attests the whole transition and who submitted it
    /// (see [`inclusion_leaf`](sigil::inclusion_leaf)).
    fn prove_claim_inclusion(&self, sigil: &Sigil) -> sigil::InclusionProof {
        let mmr = self.ledger.inclusion().mmr();
        let publisher = self.publisher.public();
        let leaf = sigil.inclusion_leaf(&publisher);
        let index = (0..mmr.leaf_count())
            .find(|index| mmr.retrieve(index) == Some(leaf))
            .expect("the sigil is in the ledger");
        let proof = mmr
            .get_inclusion_proof(&index)
            .expect("the leaf is retained");
        sigil::InclusionProof {
            nullifier: sigil.nullifier(),
            commitment: sigil.msg,
            signature: sigil.sig,
            publisher,
            proof,
            root: self.ledger.root(),
        }
    }

    /// Prove the sigil's nullifier is *not* included in the ledger's recent
    /// window (SMT), i.e. it is unique.
    fn prove_claim_uniqueness(
        &self,
        pubkey: &PublicKey,
        _old_pubkey: &PublicKey,
    ) -> sigil::NonInclusionProof {
        let nullifier = pubkey.to_bytes();
        let proof = self
            .ledger
            .window()
            .smt()
            .get_non_inclusion_proof(&key_of(&nullifier));
        sigil::NonInclusionProof {
            t0: BlockHeight(0),
            t1: BlockHeight(self.ledger.last_height().unwrap_or(0)),
            nullifier,
            proof,
            root: self.ledger.root(),
        }
    }
}

#[cfg(test)]
mod tests {
    use secp256k1::SecretKey;

    use super::*;
    use crate::ledger::LedgerConfig;

    fn signed_sigil(i: u128) -> (Sigil, Signature) {
        let sigil = crate::testing::sigil(i);
        let sig = sigil.sig;
        (sigil, sig)
    }

    fn validator() -> Validator {
        Validator::new(
            Ledger::new(LedgerConfig::new(8)),
            ValidatorKey::new(SecretKey::from_slice(&[7u8; 32]).unwrap()),
            crate::testing::test_publisher(),
        )
    }

    #[test]
    fn validator_serves_real_inclusion_and_non_inclusion_proofs() {
        let mut validator = validator();
        let genesis = Validator::genesis(&(), &(), &validator);
        assert!(genesis.verify());

        let (spent, sig) = signed_sigil(1);
        let attestation = validator.update(&spent, &sig, &genesis);
        // The returned proof attests the *new* root, by this validator.
        assert!(attestation.verify());
        assert_eq!(attestation.root, validator.ledger().root());
        assert_eq!(attestation.validator, validator.public().0);

        // The ingested sigil's nullifier proves inclusion against the MMR root.
        assert!(validator.prove_claim_inclusion(&spent).verify());

        // A nullifier never spent proves non-inclusion against the SMT root.
        let (unspent, _) = signed_sigil(2);
        assert!(
            validator
                .prove_claim_uniqueness(&unspent.pubkey, &spent.pubkey)
                .verify()
        );

        // The spent nullifier's "non-inclusion" proof must NOT verify — it is
        // in the window.
        assert!(
            !validator
                .prove_claim_uniqueness(&spent.pubkey, &spent.pubkey)
                .verify()
        );
    }

    #[test]
    fn inclusion_proof_binds_the_commitment_and_the_signature() {
        let mut validator = validator();
        let genesis = Validator::genesis(&(), &(), &validator);
        let (spent, sig) = signed_sigil(1);
        validator.update(&spent, &sig, &genesis);

        let proof = validator.prove_claim_inclusion(&spent);
        assert!(proof.verify());

        // The MMR leaf commits to the whole sigil, so swapping in a *different*
        // account-state commitment breaks the proof even though the nullifier
        // and the Merkle path are untouched — an inclusion proof now attests
        // which transition was accepted, not merely that a nullifier appeared.
        let other = signed_sigil(2).0;
        let mut tampered = proof.clone();
        tampered.commitment = other.msg;
        assert!(!tampered.verify());

        // Same for the signature that authorised it...
        let mut tampered = proof.clone();
        tampered.signature = other.sig;
        assert!(!tampered.verify());

        // ...and for the nullifier itself.
        let mut tampered = proof;
        tampered.nullifier = other.nullifier();
        assert!(!tampered.verify());
    }

    #[test]
    #[should_panic(expected = "assertion")]
    fn update_rejects_a_stale_attestation() {
        let mut validator = validator();
        let genesis = Validator::genesis(&(), &(), &validator);
        let (a, sig_a) = signed_sigil(1);
        validator.update(&a, &sig_a, &genesis);
        // Reusing the genesis attestation after the root moved must panic —
        // proofs chain, they don't float.
        let (b, sig_b) = signed_sigil(2);
        validator.update(&b, &sig_b, &genesis);
    }
}
