//! Ratchet: the transition run once the sigil finalising Σ_i is published.
//! Shifts the key schedule down one slot and moves Σ_i's outgoing coins into
//! the finalised set.

use crate::{
    account::AccountState,
    claim::{coin::Coin, sigil::Sigil},
    relations::exclusion::ExclusionEvidence,
    vrpc::InclusionResponse,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RatchetProof;

impl RatchetProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Check that `claimed` is `finalised` (Σ_i) correctly ratcheted, from the
/// sigil (ξ_i) that published it, with `blind` opening ξ_i's commitment to
/// Σ_i's plaintext fields. The state constraints themselves are
/// `check_advance`.
///
/// `finalised.state` must carry `initialised`. Its ID-derived fields —
/// `identity` and the genesis `pubkey` — are checked nowhere else, so letting
/// an uninitialised state ratchet straight through would leave an account
/// that never derived from its own ID able to spend. The flag, rather than
/// the proof marker, is what records the check: an account can advance its
/// ledger state or move coins before initialising, and any of those would
/// replace a `Genesis` marker while leaving the ID-derived fields unchecked.
///
/// `exclusion` and `publication` are the evidence about ξ_i, checked against
/// the consensus window `window_blocks` (`B`, a public input);
/// `check_advance` is what checks them, and in which order.
#[allow(clippy::too_many_arguments)]
pub fn ratchet(
    finalised: super::Account,
    ratcheted: AccountState,
    blind: u128,
    sigil: Sigil,
    exclusion: ExclusionEvidence,
    publication: InclusionResponse,
    finalising: Vec<Coin>,
    ledger_consistency: impl Into<crate::ledger::mmr::MmrConsistencyProof>,
    window_blocks: u32,
) -> super::Account {
    assert!(
        finalised.verify(),
        "finalised account validity proof does not verify"
    );
    // An uninitialised account has never had its ID-derived fields checked —
    // that is `initialise`'s job, and the flag is what records it happened.
    assert!(
        finalised.state.initialised,
        "account has not been initialised"
    );

    let proof = super::check_advance(
        &finalised.state,
        &ratcheted,
        &sigil,
        &exclusion,
        &publication,
        &finalising,
        blind,
        &ledger_consistency.into(),
        window_blocks,
        super::RelationProof::Ratchet(RatchetProof),
    );
    super::Account {
        state: ratcheted,
        proof,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::vrpc::RangeNonInclusionResponse;
    use crate::{
        ledger::StateRoot,
        resource::id::{ID, IDSeed},
        vrpc::RootConsistencyResponse,
    };

    /// A coin this account has sent but not yet finalised.
    fn unfinalised_coin() -> Coin {
        Coin {
            identifier: [9u8; 32],
            recipient: crate::resource::id::Address(crate::hash::ZERO_DIGEST),
            amount: crate::resource::value::Value(1),
            anchor: crate::ledger::StateRoot::empty(),
        }
    }

    /// The exclusion witness: `range`, chained from its own root to the
    /// anchor the claim names.
    fn evidence(
        vrpc: &crate::vrpc::FullVrpc,
        range: RangeNonInclusionResponse,
        claimed_anchor: &StateRoot,
    ) -> ExclusionEvidence {
        let chain = vrpc
            .root_consistency_between(&range.signed_root.root, claimed_anchor)
            .expect("the range's root precedes the claimed anchor")
            .proof;
        ExclusionEvidence { range, chain }
    }

    /// A [`RangeNonInclusionResponse`] for `pubkey` covering one filler block
    /// — the minimal range a from-birth account anchor needs — plus the vRPC
    /// it came from, still open for the caller to ingest the real sigil into.
    fn exclusion_over_one_filler_block(
        pubkey: Nullifier,
    ) -> (crate::vrpc::FullVrpc, RangeNonInclusionResponse) {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_000)])],
        );
        // The accounts using this are anchored at the genesis root — from
        // birth — so the range starts at the genesis leaf.
        let exclusion = vrpc
            .range_non_inclusion(pubkey, &StateRoot::genesis())
            .expect("a real range within retention");
        (vrpc, exclusion)
    }

    /// A sigil anchored at a *newer* root than the account held moves
    /// `ledgerState`, so the ratchet needs a real consistency proof and is
    /// rejected without one.
    fn warm_ratchet_moving_the_ledger_state() -> (
        ID,
        super::super::Account,
        Sigil,
        InclusionResponse,
        ExclusionEvidence,
        RootConsistencyResponse,
    ) {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_001)])],
        );
        let held = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;

        // The account is anchored at, and knows, the root after block 1.
        let (id, finalised) = crate::testing::initialised_account_at(IDSeed([8u8; 32]), held);

        // A second block moves the ledger on; the sigil signs against *that*
        // root, so ratcheting advances `ledgerState` from `held` to it.
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_002)])],
        );
        let signed_against = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(finalised.state.pubkey), &held)
            .expect("a real range within retention");
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(7), signed_against.digest());
        vrpc.ingest_block(3, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        // The ledger state ends at the root of the sigil's block, so the
        // advance from the root it held is what the consistency proof covers.
        let consistency = vrpc
            .root_consistency_between(&held, &publication.signed_root.root)
            .expect("a real gap to prove consistency over");
        // The range was fetched at the root the sigil signed against, so it
        // chains from there to the publication root.
        let exclusion = evidence(&vrpc, exclusion, &publication.signed_root.root);
        (id, finalised, sigil, publication, exclusion, consistency)
    }

    #[test]
    fn ratchets_across_a_ledger_state_advance_with_a_consistency_proof() {
        let (id, finalised, sigil, publication, exclusion, consistency) =
            warm_ratchet_moving_the_ledger_state();
        let published_at = publication.signed_root.root;
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            published_at,
            &[],
        );

        let account = ratchet(
            finalised,
            claimed.clone(),
            7,
            sigil,
            exclusion,
            publication,
            vec![],
            consistency,
            crate::parameters::B,
        );

        assert!(account.proof.verify());
        assert_eq!(account.state.ledger_state, published_at);
        assert_eq!(account.state.anchor, published_at);
    }

    /// A publication proof asked for well after the sigil landed is still
    /// served under the root the ledger had right after the landing block, so
    /// the new state anchors at that block's root — where the next
    /// transition's exclusion range starts.
    #[test]
    fn the_anchor_is_the_landing_blocks_own_root() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(2_000_001)])],
        );
        let held = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        let (id, finalised) = crate::testing::initialised_account_at(IDSeed([3u8; 32]), held);
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(finalised.state.pubkey), &held)
            .expect("a real range within retention");

        // The sigil lands in block 2 — history leaf 1, so leaf count 2.
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(7), held.digest());
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let after_landing = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        // Two more blocks pass before the proof is asked for.
        vrpc.ingest_block(
            3,
            [crate::testing::bundle(&[crate::testing::sigil(2_000_003)])],
        );
        vrpc.ingest_block(
            4,
            [crate::testing::bundle(&[crate::testing::sigil(2_000_004)])],
        );
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        assert_eq!(publication.block.ordinal, 2);
        let published_at = publication.signed_root.root;
        assert_eq!(published_at, after_landing);
        let consistency = vrpc
            .root_consistency_between(&held, &after_landing)
            .expect("a real gap to prove consistency over");

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            published_at,
            &[],
        );

        let account = ratchet(
            finalised,
            claimed,
            7,
            sigil,
            ExclusionEvidence {
                range: exclusion,
                chain: consistency.proof.clone(),
            },
            publication,
            vec![],
            consistency,
            crate::parameters::B,
        );

        assert_eq!(account.state.anchor, published_at);
        // The proof carries the same anchor: what a coin proof hands a
        // receiver.
        assert_eq!(account.proof.anchor, published_at);
    }

    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_a_ledger_state_advance_with_only_the_identity_proof() {
        let (id, finalised, sigil, publication, exclusion, _consistency) =
            warm_ratchet_moving_the_ledger_state();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication.signed_root.root,
            &[],
        );

        ratchet(
            finalised,
            claimed,
            7,
            sigil,
            exclusion,
            publication,
            vec![],
            crate::ledger::mmr::MmrConsistencyProof::identity(),
            crate::parameters::B,
        );
    }

    /// `identity` and the genesis `pubkey` are checked only by `initialise`,
    /// so an uninitialised state cannot ratchet: that is what stops an account
    /// whose fields never derived from its own ID from spending what it was
    /// sent.
    ///
    /// The account here has already made another transition — its proof marker
    /// says `IncomingCoin`, not `Genesis` — which is exactly the case a check
    /// on the marker alone would let through.
    #[test]
    #[should_panic(expected = "account has not been initialised")]
    fn rejects_an_uninitialised_account_that_skips_initialise() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, root);
        finalised.proof = finalised
            .proof
            .advanced_by(super::super::RelationProof::IncomingCoin(
                super::super::incoming_coin::IncomingCoinProof,
            ));
        assert!(!finalised.state.initialised);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let blind = 7u128;
        let anchor = exclusion.signed_root.root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
            &[],
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    fn ratchet_shifts_keys_and_finalises_sent_coins() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::initialised_account_at(seed, root);
        let coin = unfinalised_coin();
        finalised.state.sent_coins.push(coin);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.signed_root.root.digest();
        // Later sigils are ordinary BIP340 signatures (no committed nonce).
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
            &[coin],
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        let account = ratchet(
            finalised.clone(),
            claimed.clone(),
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            vec![coin],
            ledger_consistency,
            crate::parameters::B,
        );

        assert!(account.proof.verify());
        assert_eq!(account.state, claimed);
        assert_eq!(account.proof.anchor, publication_root);
        assert_eq!(claimed.pubkey, finalised.state.nullifier_pubkey);
        assert_eq!(claimed.nullifier_pubkey, new_nullifier);
        assert_eq!(claimed.anchor, publication_root);
        assert_eq!(claimed.ledger_state, publication_root);
        assert!(claimed.sent_coins.is_empty());
        // The coin moved with its time set to the account's new anchor.
        assert_eq!(
            claimed.finalised_sent_coins,
            vec![coin.anchored(publication_root)]
        );
        assert_ne!(coin.anchored(publication_root), coin);
    }

    #[test]
    #[should_panic(expected = "transition's constraints")]
    fn rejects_a_claimed_state_that_keeps_sent_coins_unfinalised() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::initialised_account_at(seed, root);
        let coin = unfinalised_coin();
        finalised.state.sent_coins.push(coin);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.signed_root.root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let mut claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
            &[],
        );
        claimed.sent_coins.push(coin);
        claimed.finalised_sent_coins.clear();

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            vec![coin],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "does not nullify this state")]
    fn rejects_a_sigil_that_nullifies_a_different_key() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, finalised) = crate::testing::initialised_account_at(seed, root);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.signed_root.root.digest();
        // Signed by an unrelated key, not `finalised.state.pubkey`.
        let other =
            crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[2u8; 32]).unwrap());
        let sigil = other.sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "does not open to the finalised state")]
    fn rejects_a_sigil_whose_commitment_does_not_open_to_the_finalised_state() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, finalised) = crate::testing::initialised_account_at(seed, root);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let anchor = exclusion.signed_root.root.digest();
        // Signed over a commitment to a *different* blind than what's
        // checked against below.
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(99), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            7,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }
}
