//! Ratchet: the transition run once the sigil finalising Σ_i is published.
//! Shifts the key schedule down one slot and moves Σ_i's outgoing coins into
//! the finalised set.

use crate::{
    account::AccountState,
    claim::sigil::Sigil,
    relations::{RelationError, ensure, exclusion::ExclusionEvidence},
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
/// `exclusion` and `publication` are the evidence about ξ_i, checked against
/// the consensus window `uniqueness_window` (`B`, a public input);
/// `check_advance` is what checks them, and in which order.
#[allow(clippy::too_many_arguments)]
pub fn ratchet(
    finalised: super::Account,
    ratcheted: AccountState,
    blind: u128,
    sigil: Sigil,
    exclusion: ExclusionEvidence,
    publication: InclusionResponse,
    ledger_consistency: impl Into<crate::ledger::mmr::MmrConsistencyProof>,
    uniqueness_window: u32,
) -> Result<super::Account, RelationError> {
    ensure(
        finalised.verify(),
        "finalised account validity proof does not verify",
    )?;

    let proof = super::check_advance(
        &finalised.state,
        &ratcheted,
        &sigil,
        &exclusion,
        &publication,
        blind,
        &ledger_consistency.into(),
        uniqueness_window,
        super::RelationProof::Ratchet(RatchetProof),
    )?;
    Ok(super::Account {
        state: ratcheted,
        proof,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::coin::Coin;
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
            .root_consistency_between(&range.root, claimed_anchor)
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
        let held = vrpc.non_inclusion(Nullifier::RESERVED).root;

        // The account is anchored at, and knows, the root after block 1.
        let (id, finalised) = crate::testing::genesis_account_at(IDSeed([8u8; 32]), held);

        // A second block moves the ledger on; the sigil signs against *that*
        // root, so ratcheting advances `ledgerState` from `held` to it.
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_002)])],
        );
        let signed_against = vrpc.non_inclusion(Nullifier::RESERVED).root;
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
            .root_consistency_between(&held, &publication.root)
            .expect("a real gap to prove consistency over");
        // The range was fetched at the root the sigil signed against, so it
        // chains from there to the publication root.
        let exclusion = evidence(&vrpc, exclusion, &publication.root);
        (id, finalised, sigil, publication, exclusion, consistency)
    }

    #[test]
    fn ratchets_across_a_ledger_state_advance_with_a_consistency_proof() {
        let (id, finalised, sigil, publication, exclusion, consistency) =
            warm_ratchet_moving_the_ledger_state();
        let published_at = publication.root;
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            published_at,
        );

        let account = ratchet(
            finalised,
            claimed.clone(),
            7,
            sigil,
            exclusion,
            publication,
            consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();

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
        let held = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let (id, finalised) = crate::testing::genesis_account_at(IDSeed([3u8; 32]), held);
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(finalised.state.pubkey), &held)
            .expect("a real range within retention");

        // The sigil lands in block 2 — history leaf 1, so leaf count 2.
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(7), held.digest());
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let after_landing = vrpc.non_inclusion(Nullifier::RESERVED).root;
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
        let published_at = publication.root;
        assert_eq!(published_at, after_landing);
        let consistency = vrpc
            .root_consistency_between(&held, &after_landing)
            .expect("a real gap to prove consistency over");

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            published_at,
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
            consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();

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
            publication.root,
        );

        ratchet(
            finalised,
            claimed,
            7,
            sigil,
            exclusion,
            publication,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    /// Two genesis states of one identity — alike but for their next key, so
    /// a coin addressed to that identity can be credited to both — share one
    /// genesis key, and only the first publication of it can be ratcheted on.
    /// The second lands once the first has left the uniqueness window, but
    /// its exclusion range has to start at the anchor the identity binds,
    /// which the first publication falls inside; a range started after it
    /// is refused.
    #[test]
    #[should_panic(expected = "exclusion proof does not verify under its own root")]
    fn a_second_genesis_state_of_one_identity_cannot_finalise() {
        let uniqueness_window = 2;
        let mut vrpc = crate::vrpc::FullVrpc::new_for_testing(crate::vrpc::VrpcConfig {
            uniqueness_window,
            max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
            retention: 3,
        });
        let mut archive = crate::archive::Archive::new_for_testing(uniqueness_window);
        let root_now = |v: &crate::vrpc::FullVrpc| v.non_inclusion(Nullifier::RESERVED).root;

        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, first) = crate::testing::genesis_account_at(seed, root);
        let mut twin = first.state.clone();
        twin.nullifier_pubkey = id.ephemeral_privkey(7).derive_pubkey();
        let twin = super::super::genesis::genesis(seed.salt(), twin).unwrap();
        assert_eq!(twin.state.identity, first.state.identity);
        assert_eq!(twin.state.pubkey, first.state.pubkey);

        // The first state publishes the genesis key, which leaves the window
        // two blocks later.
        let blind = 7u128;
        let key = id.genesis_privkey();
        let first_sigil = key.sign_account_state(&first.state.commit(blind), root.digest());
        let blocks = [
            crate::testing::bundle(&[first_sigil]),
            crate::testing::bundle(&[crate::testing::sigil(1_000_002)]),
            crate::testing::bundle(&[crate::testing::sigil(1_000_003)]),
        ];
        let mut after_filler = root;
        for (height, block) in (1..).zip(blocks) {
            vrpc.ingest_block(height, [block.clone()]);
            archive.ingest_block(height, [block]);
            if height == 2 {
                after_filler = root_now(&vrpc);
            }
        }
        let signed_against = root_now(&vrpc);

        // Consensus accepts the twin's publication under the same key.
        let twin_sigil = key.sign_account_state(&twin.state.commit(blind), signed_against.digest());
        let outcome = vrpc.ingest_block(4, [crate::testing::bundle(&[twin_sigil])]);
        assert_eq!(outcome.accepted, 1);
        let publication = vrpc
            .inclusion(twin_sigil.nullifier())
            .expect("the twin's sigil is the retained publication");
        assert_eq!(publication.commitment, twin_sigil.msg);
        let published_at = publication.root;

        // A range from the anchor the identity binds catches the first
        // publication; the only one that verifies starts after it.
        let from_bound = archive
            .range_non_inclusion_as_of(twin_sigil.nullifier(), &root, &signed_against)
            .expect("a full-history range from the bound anchor");
        assert!(!from_bound.verify_against_root(
            &signed_against,
            &twin_sigil.nullifier(),
            &root,
            uniqueness_window,
        ));
        let range = vrpc
            .range_non_inclusion_as_of(twin_sigil.nullifier(), &after_filler, &signed_against)
            .expect("the key is absent after its first publication");
        assert!(range.verify_against_root(
            &signed_against,
            &twin_sigil.nullifier(),
            &after_filler,
            uniqueness_window,
        ));
        let chain = vrpc
            .root_consistency_between(&signed_against, &published_at)
            .expect("a real gap")
            .proof;
        let consistency = vrpc
            .root_consistency_between(&root, &published_at)
            .expect("a proof from the genesis root");
        let claimed = crate::testing::advanced_account_state(
            &twin.state,
            id.ephemeral_privkey(8).derive_pubkey(),
            published_at,
        );

        ratchet(
            twin,
            claimed,
            blind,
            twin_sigil,
            ExclusionEvidence { range, chain },
            publication,
            consistency,
            uniqueness_window,
        )
        .unwrap();
    }

    /// An account's first publication is an ordinary ratchet, whatever
    /// transitions it made before: genesis already bound its identity to its
    /// key. The account here has moved past its `Genesis` marker.
    #[test]
    fn ratchets_a_first_publication_after_other_transitions() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, root);
        finalised.proof = finalised
            .proof
            .advanced_by(super::super::RelationProof::IncomingCoin(
                super::super::incoming_coin::IncomingCoinProof,
            ));

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let blind = 7u128;
        let anchor = exclusion.root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.root;

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.root)
            .expect("a proof from the genesis root");
        let account = ratchet(
            finalised,
            claimed.clone(),
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert!(account.verify());
        assert_eq!(account.state, claimed);
    }

    /// The latest landing consensus admits, at `A = B`, is still
    /// ratchetable. The wallet anchors its sigil at the root `t` its stored
    /// exclusion range ends at; ingest takes the sigil while `n − t <= A`,
    /// and the publication rule composes the range with the landing while
    /// `n − t <= B`. Landing at `n − t = A = B` ratchets; one block later
    /// ingest has already refused the sigil as stale.
    #[test]
    fn ratchets_a_sigil_landing_a_equal_to_b_blocks_after_its_range() {
        let b = 3;
        let seed = IDSeed([5u8; 32]);
        let (id, finalised) = crate::testing::genesis_account_at(seed, StateRoot::genesis());
        let blind = 7u128;
        // A vRPC at `A = B = b` with one filler block (ordinal 1), the range
        // from the genesis anchor to it, and the sigil signed against the
        // range's root, then `fillers` more blocks before the sigil's.
        let land_after = |fillers: u32| {
            let mut vrpc = crate::vrpc::FullVrpc::new(crate::vrpc::VrpcConfig {
                uniqueness_window: b,
                max_anchor_age: b,
                retention: 4 * b,
            });
            vrpc.ingest_block(
                1,
                [crate::testing::bundle(&[crate::testing::sigil(1_000_000)])],
            );
            let exclusion = vrpc
                .range_non_inclusion(
                    Nullifier::from(finalised.state.pubkey),
                    &StateRoot::genesis(),
                )
                .expect("a real range within retention");
            let sigil = id
                .genesis_privkey()
                .sign_account_state(&finalised.state.commit(blind), exclusion.root.digest());
            for k in 0..fillers {
                let now = vrpc.non_inclusion(Nullifier::RESERVED).root;
                let filler = crate::testing::sigil_anchored(1_000_001 + u128::from(k), now);
                vrpc.ingest_block(2 + k, [crate::testing::bundle(&[filler])]);
            }
            let accepted = vrpc
                .ingest_block(2 + fillers, [crate::testing::bundle(&[sigil])])
                .accepted;
            (vrpc, exclusion, sigil, accepted)
        };

        // `n − t = A + 1`: never lands, so there is nothing to ratchet.
        assert_eq!(land_after(b).3, 0);

        // `n − t = A = B`: lands, with a publication gap of `B − 1`.
        let (vrpc, exclusion, sigil, accepted) = land_after(b - 1);
        assert_eq!(accepted, 1);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let covered_through = exclusion.range.tip_ordinal().unwrap();
        assert_eq!(publication.block.ordinal - covered_through, u64::from(b));
        let publication_root = publication.root;
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication_root)
            .expect("a proof from the genesis root");
        let account = ratchet(
            finalised.clone(),
            claimed.clone(),
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            b,
        )
        .unwrap();
        assert_eq!(account.state, claimed);
    }

    #[test]
    fn ratchet_shifts_keys_and_finalises_sent_coins() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, root);
        let coin = unfinalised_coin();
        finalised.state.sent = finalised.state.sent.append(&coin.outgoing_leaf());
        finalised.proof.sent_root = finalised.state.sent_root();

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.root)
            .expect("a proof from the genesis root");
        let account = ratchet(
            finalised.clone(),
            claimed.clone(),
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();

        assert!(account.proof.verify());
        assert_eq!(account.state, claimed);
        assert_eq!(account.proof.anchor, publication_root);
        assert_eq!(claimed.pubkey, finalised.state.nullifier_pubkey);
        assert_eq!(claimed.nullifier_pubkey, new_nullifier);
        assert_eq!(claimed.anchor, publication_root);
        assert_eq!(claimed.ledger_state, publication_root);
        // The coin stays where it was sent; the watermark moves past it, and
        // it is timed at the account's new anchor from here on.
        assert_eq!(claimed.sent_count(), 1);
        assert_eq!(claimed.sent_root(), finalised.state.sent_root());
        assert_eq!(claimed.finalised_index, 1);
        assert_eq!(account.proof.finalised_index, 1);
        assert_eq!(account.proof.sent_root, claimed.sent_root());
    }

    #[test]
    #[should_panic(expected = "transition's constraints")]
    fn rejects_a_claimed_state_that_keeps_sent_coins_unfinalised() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, root);
        let coin = unfinalised_coin();
        finalised.state.sent = finalised.state.sent.append(&coin.outgoing_leaf());
        finalised.proof.sent_root = finalised.state.sent_root();

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let mut claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
        );
        claimed.finalised_index = 0;

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "does not nullify this state")]
    fn rejects_a_sigil_that_nullifies_a_different_key() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, finalised) = crate::testing::genesis_account_at(seed, root);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let blind = 7u128;
        let anchor = exclusion.root.digest();
        // Signed by an unrelated key, not `finalised.state.pubkey`.
        let other =
            crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[2u8; 32]).unwrap());
        let sigil = other.sign_account_state(&finalised.state.commit(blind), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            blind,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "does not open to the finalised state")]
    fn rejects_a_sigil_whose_commitment_does_not_open_to_the_finalised_state() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, finalised) = crate::testing::genesis_account_at(seed, root);

        let (mut vrpc, exclusion) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));

        let anchor = exclusion.root.digest();
        // Signed over a commitment to a *different* blind than what's
        // checked against below.
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(99), anchor);
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
        );

        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.root)
            .expect("a proof from the genesis root");
        ratchet(
            finalised,
            claimed,
            7,
            sigil,
            evidence(&vrpc, exclusion, &publication_root),
            publication,
            ledger_consistency,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }
}
