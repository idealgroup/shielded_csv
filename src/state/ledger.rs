//! The account-facing [`State`] view over the real ledger.
//!
//! The ledger itself is [`crate::ledger::Ledger`] (the accumulator state
//! machine). This module wires it into the `Claim`/`State` abstraction: a
//! [`Ledger<FullState>`] implements [`State`] for [`Sigil`] claims, producing
//! real inclusion (MMR) and non-inclusion (SMT) proofs against its roots.

use crate::{
    claim::sigil::{self, Sigil, Signature},
    ledger::{
        BlockHeight, FullState, Ledger, StateRoot, ValidatorSignature,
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

impl State for Ledger<FullState> {
    type Genesis = ();
    type GenesisClaim = ();
    type Claim = Sigil;
    type ValidityProof = ValidatorSignature;

    fn genesis(_genesis: &(), _claim: &(), _initial: &Self) -> ValidatorSignature {
        ValidatorSignature
    }

    /// Ingest a signed sigil as a single-sigil block, appending its nullifier
    /// to the accumulators.
    fn update(
        &mut self,
        sigil: &Sigil,
        signature: &Signature,
        ledger_validity_proof: &ValidatorSignature,
    ) -> ValidatorSignature {
        assert!(ledger_validity_proof.verify());
        assert!(sigil.verify(signature));
        let height = self.last_height().map_or(0, |h| h + 1);
        let outcome = self.ingest_block(height, [sigil::encode_bundle(&[*sigil])]);
        // The ledger silently drops rejected sigils (double spend within the
        // window, etc.); refuse to attest a transition that did not happen —
        // otherwise a later prove_claim_inclusion would panic on the absent
        // nullifier.
        assert_eq!(
            outcome.accepted, 1,
            "ledger rejected the sigil (double spend or malformed)"
        );
        ValidatorSignature
    }

    /// Prove the sigil's nullifier is included in the ledger's MMR.
    fn prove_claim_inclusion(&self, sigil: &Sigil) -> sigil::InclusionProof {
        let nullifier = sigil.nullifier();
        let mmr = &self.state().mmr;
        let leaf = (0..mmr.leaf_count())
            .find(|index| mmr.retrieve(index) == Some(nullifier))
            .expect("the sigil's nullifier is in the ledger");
        let proof = mmr
            .get_inclusion_proof(&leaf)
            .expect("the leaf is retained");
        sigil::InclusionProof {
            nullifier,
            proof,
            root: self.root(),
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
            .state()
            .smt
            .get_non_inclusion_proof(&key_of(&nullifier));
        sigil::NonInclusionProof {
            t0: BlockHeight(0),
            t1: BlockHeight(self.last_height().unwrap_or(0)),
            nullifier,
            proof,
            root: self.root(),
        }
    }
}

#[cfg(test)]
mod tests {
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

    fn ledger() -> Ledger<FullState> {
        Ledger::new(LedgerConfig { window_blocks: 8 })
    }

    #[test]
    fn ledger_serves_real_inclusion_and_non_inclusion_proofs() {
        let mut ledger = ledger();
        let (spent, sig) = signed_sigil(1);
        ledger.update(&spent, &sig, &ValidatorSignature);

        // The ingested sigil's nullifier proves inclusion against the MMR root.
        assert!(ledger.prove_claim_inclusion(&spent).verify());

        // A nullifier never spent proves non-inclusion against the SMT root.
        let (unspent, _) = signed_sigil(2);
        assert!(
            ledger
                .prove_claim_uniqueness(&unspent.pubkey, &spent.pubkey)
                .verify()
        );

        // The spent nullifier's "non-inclusion" proof must NOT verify — it is
        // in the window.
        assert!(
            !ledger
                .prove_claim_uniqueness(&spent.pubkey, &spent.pubkey)
                .verify()
        );
    }
}
