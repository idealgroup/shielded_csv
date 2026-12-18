//! The account-facing [`State`] view over the real ledger.
//!
//! The ledger itself is [`crate::ledger::Ledger`] (the accumulator state
//! machine) and deliberately holds no signing key. A [`Validator`] pairs a
//! [`Ledger<Archival>`] with the [`ValidatorKey`] that attests its roots, and
//! wires the pair into the `Claim`/`State` abstraction: it implements
//! [`State`] for [`Sigil`] claims with real [`SignedRoot`] validity proofs and
//! real inclusion (history tree) / non-inclusion (gap tree) proofs against its roots.

use crate::claim::sigil::{AnchorRoots, PublisherKey};
use crate::{
    claim::sigil::{Nullifier, Sigil, Signature, encode_bundle},
    ledger::{Archival, HistoricalNonInclusion, Ledger},
    resource::id::PublicKey,
    state::State,
    validator::{SignedRoot, ValidatorKey},
    vrpc::{self, InclusionResponse, InclusionStart},
};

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
    pub fn public(&self) -> crate::xmss::PublicKey {
        self.key.service_key()
    }

    /// Sign the ledger's current root. Panics once the key's root leaves
    /// are used up: this wiring is a prototype, not a service.
    pub fn attest(&self) -> SignedRoot {
        self.key
            .sign(&self.ledger.network(), self.ledger.root())
            .expect("root leaves left")
    }
}

impl State for Validator {
    type Claim = Sigil;
    type ValidityProof = SignedRoot;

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
        assert_eq!(ledger_validity_proof.validator, self.key.service_key());
        assert_eq!(ledger_validity_proof.root, self.ledger.root());
        assert!(ledger_validity_proof.verify(&self.ledger.network()));
        let signed = Sigil {
            sig: *signature,
            ..*sigil
        };
        assert!((self.ledger.root_at(sigil.anchor)).is_some_and(|anchor| signed.verify(&anchor)));
        let height = self.ledger.last_height().map_or(0, |h| h + 1);
        let bundle = self.publisher.sign(vec![*sigil], &self.ledger);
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

    /// Prove the sigil itself is included in ledger history — the block-tree
    /// leaf binds the nullifier, the account-state commitment, anchor, tag,
    /// list head and the publisher, and the block's history leaf binds its ordinal, so
    /// this attests the whole transition, who submitted it, and in which block
    /// (see [`SigilRecord::inclusion_leaf`](crate::ledger::sigil_log::SigilRecord::inclusion_leaf)). Served under the root
    /// the ledger had right after the sigil's block, as the vRPC and archive
    /// serve it.
    fn prove_claim_inclusion(&self, sigil: &Sigil) -> InclusionResponse {
        vrpc::canonical_inclusion_from(
            &self.ledger,
            sigil.nullifier(),
            InclusionStart::After(
                (self.ledger.root_at(sigil.anchor)).expect("its anchor is a root of the ledger"),
            ),
        )
        .filter(|publication| publication.matches_sigil(sigil))
        .expect("the exact sigil is in the ledger")
    }

    /// Prove the sigil's nullifier is *not* included in the ledger's recent
    /// window (gap tree), i.e. it is unique — the tip window tile.
    fn prove_claim_uniqueness(
        &self,
        pubkey: &PublicKey,
        _old_pubkey: &PublicKey,
    ) -> HistoricalNonInclusion {
        self.ledger.tip_non_inclusion(&Nullifier::from(*pubkey))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::LedgerConfig;

    fn signed_sigil(i: u128) -> (Sigil, Signature) {
        let sigil = crate::testing::sigil(i);
        let sig = sigil.sig;
        (sigil, sig)
    }

    fn validator() -> Validator {
        Validator::new(
            Ledger::new_for_testing(LedgerConfig::new(8)),
            crate::testing::validator_key(7),
            crate::testing::test_publisher(),
        )
    }

    #[test]
    fn validator_serves_real_inclusion_and_non_inclusion_proofs() {
        let mut validator = validator();
        let genesis = validator.attest();
        assert!(genesis.verify(&validator.ledger().network()));

        let (spent, sig) = signed_sigil(1);
        let attestation = validator.update(&spent, &sig, &genesis);
        // The returned proof attests the *new* root, by this validator.
        assert!(attestation.verify(&validator.ledger().network()));
        assert_eq!(attestation.root, validator.ledger().root());
        assert_eq!(attestation.validator, validator.public());

        // The ingested sigil proves inclusion under the root right after its
        // block.
        assert!(
            validator
                .prove_claim_inclusion(&spent)
                .verify(&spent.nullifier())
        );

        // A nullifier never spent proves non-inclusion at the tip.
        let root = validator.ledger().root().digest();
        let (unspent, _) = signed_sigil(2);
        assert!(
            validator
                .prove_claim_uniqueness(&unspent.pubkey, &spent.pubkey)
                .verify_tip(&root, &unspent.nullifier())
        );

        // The spent nullifier's "non-inclusion" proof must NOT verify — it is
        // in the window.
        assert!(
            !validator
                .prove_claim_uniqueness(&spent.pubkey, &spent.pubkey)
                .verify_tip(&root, &spent.nullifier())
        );
    }

    #[test]
    fn inclusion_proof_binds_the_commitment_and_the_signature() {
        let mut validator = validator();
        let genesis = validator.attest();
        let (spent, sig) = signed_sigil(1);
        validator.update(&spent, &sig, &genesis);

        let proof = validator.prove_claim_inclusion(&spent);
        let nullifier = spent.nullifier();
        assert!(proof.verify(&nullifier));

        // The history leaf commits to the whole sigil, so swapping in a *different*
        // account-state commitment breaks the proof even though the nullifier
        // and the Merkle path are untouched — an inclusion proof attests
        // which transition was accepted, not merely that a nullifier appeared.
        let other = signed_sigil(2).0;
        let mut tampered = proof.clone();
        tampered.inclusion.record.commitment = other.msg;
        assert!(!tampered.verify(&nullifier));

        assert!(proof.matches_sigil(&spent));
        let mut altered = spent;
        let mut bytes = altered.sig.0.serialize();
        bytes[63] ^= 1;
        altered.sig = Signature(secp256k1::schnorr::Signature::from_slice(&bytes).unwrap());
        assert_eq!(altered.published(), spent.published());
        assert!(!proof.matches_sigil(&altered));
        let mut tampered = proof.clone();
        tampered.inclusion.record.anchor.n += 1;
        assert!(!tampered.verify(&nullifier));

        // The tag and the list head are part of the authenticated leaf.
        let mut tampered = proof.clone();
        tampered.inclusion.record.t = [7; 16];
        assert!(!tampered.verify(&nullifier));
        let mut tampered = proof.clone();
        tampered.inclusion.record.head = [7; 32];
        assert!(!tampered.verify(&nullifier));

        // ...and for the nullifier itself.
        let mut tampered = proof;
        tampered.inclusion.record.nullifier = other.nullifier();
        assert!(!tampered.verify(&nullifier));
        assert!(!tampered.verify(&other.nullifier()));
    }

    #[test]
    #[should_panic(expected = "assertion")]
    fn update_rejects_a_stale_attestation() {
        let mut validator = validator();
        let genesis = validator.attest();
        let (a, sig_a) = signed_sigil(1);
        validator.update(&a, &sig_a, &genesis);
        // Reusing the genesis attestation after the root moved must panic —
        // proofs chain, they don't float.
        let (b, sig_b) = signed_sigil(2);
        validator.update(&b, &sig_b, &genesis);
    }
}
