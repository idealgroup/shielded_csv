//! The account-facing [`State`] view over the real ledger.
//!
//! The ledger itself is [`crate::ledger::Ledger`] (the accumulator state
//! machine) and deliberately holds no signing key. A [`Validator`] pairs a
//! [`Ledger<FullState>`] with the [`ValidatorKey`] that attests its roots, and
//! wires the pair into the `Claim`/`State` abstraction: it implements
//! [`State`] for [`Sigil`] claims with real [`SignedRoot`] validity proofs and
//! real inclusion (MMR) / non-inclusion (SMT) proofs against its roots.

use crate::{
    claim::sigil::{self, Sigil, Signature},
    ledger::{
        BlockHeight, FullState, Ledger, SignedRoot, StateRoot, ValidatorKey,
        accumulator::{Accumulator, InclusionAccumulator, NonInclusionAccumulator},
        smt::key_of,
    },
    resource::id::PublicKey,
    state::{
        State,
        account::{AccountState, StateTransitionProof},
    },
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
    ledger: Ledger<FullState>,
    key: ValidatorKey,
}

impl Validator {
    pub fn new(ledger: Ledger<FullState>, key: ValidatorKey) -> Self {
        Self { ledger, key }
    }

    /// The underlying accumulator state machine.
    pub fn ledger(&self) -> &Ledger<FullState> {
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
        let outcome = self
            .ledger
            .ingest_block(height, [sigil::encode_bundle(&[*sigil])]);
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

    /// Prove the sigil's nullifier is included in the ledger's MMR.
    fn prove_claim_inclusion(&self, sigil: &Sigil) -> sigil::InclusionProof {
        let nullifier = sigil.nullifier();
        let mmr = &self.ledger.state().mmr;
        let leaf = (0..mmr.leaf_count())
            .find(|index| mmr.retrieve(index) == Some(nullifier))
            .expect("the sigil's nullifier is in the ledger");
        let proof = mmr
            .get_inclusion_proof(&leaf)
            .expect("the leaf is retained");
        sigil::InclusionProof {
            nullifier,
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
            .state()
            .smt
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
    use crate::claim::sigil::AccountStateCommitment;
    use crate::ledger::LedgerConfig;
    use crate::resource::id::IDSeed;

    fn signed_sigil(i: u128) -> (Sigil, Signature) {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        let sigil = seed
            .derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i));
        let sig = sigil.sig;
        (sigil, sig)
    }

    fn validator() -> Validator {
        Validator::new(
            Ledger::new(LedgerConfig::new(8)),
            ValidatorKey::new(SecretKey::from_slice(&[7u8; 32]).unwrap()),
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
