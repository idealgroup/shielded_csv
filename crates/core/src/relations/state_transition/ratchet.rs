//! Ratchet: the transition run once the sigil finalising Σ_i is published.
//! Shifts the key schedule down one slot and moves Σ_i's outgoing coins into
//! the finalised set.

use crate::{
    account::AccountState,
    ledger::SigilInclusion,
    relations::{RelationError, ensure, prepare_sigil::PreparedSigil},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RatchetProof;

impl RatchetProof {
    pub fn verify(
        &self,
        _commitment: crate::claim::sigil::AccountStateCommitment,
        _ledger_state: crate::ledger::StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        uniqueness_window != 0
    }
}

/// Check that `claimed` is `finalised` (Σ_i) correctly ratcheted, from the
/// prepared sigil (ξ_i) that published it, with `blind` opening ξ_i's
/// commitment to Σ_i's plaintext fields. The output statement uses the
/// account's proof blind to commit to `ratcheted`.
///
/// PCD must verify `prepared` as Ratchet's recursive predecessor and open its
/// exact sigil commitment to the input state. The host also runs its existing
/// account sanity check. `publication` is the evidence that ξ_i
/// landed, checked against the consensus window `uniqueness_window` (`B`, a
/// public input) by `verify_sigil`, which `check_advance` runs. `sigil_chain`
/// proves the publication root extends the root the exclusion evidence ended
/// at, and `ledger_consistency` that it extends Σ_i's ledger state; a wallet
/// signs against the ledger state it holds, so it passes one proof twice.
#[allow(clippy::too_many_arguments)]
pub fn ratchet(
    finalised: super::Account,
    ratcheted: AccountState,
    blind: u128,
    prepared: &PreparedSigil,
    publication: &SigilInclusion,
    sigil_chain: impl Into<crate::ledger::mmr::MmrConsistencyProof>,
    ledger_consistency: impl Into<crate::ledger::mmr::MmrConsistencyProof>,
    uniqueness_window: u32,
) -> Result<super::Account, RelationError> {
    ensure(
        finalised.verify(uniqueness_window),
        "finalised account validity proof does not verify",
    )?;

    super::check_advance(
        &finalised.state,
        &ratcheted,
        prepared,
        publication,
        blind,
        &sigil_chain.into(),
        &ledger_consistency.into(),
        uniqueness_window,
    )?;
    Ok(super::Account::from_transition(
        ratcheted,
        finalised.blind,
        super::RelationProof::Ratchet(RatchetProof),
        uniqueness_window,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::coin::Coin;
    use crate::claim::sigil::{Nullifier, Sigil};
    use crate::relations::prepare_sigil::prepare_sigil;
    use crate::vrpc::{InclusionResponse, RangeNonInclusionResponse};
    use crate::{
        ledger::StateRoot,
        resource::id::{ID, IDSeed},
        vrpc::RootConsistencyResponse,
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

    /// A coin this account has sent but not yet finalised.
    fn unfinalised_coin() -> Coin {
        Coin {
            identifier: [9u8; 32],
            recipient: crate::resource::id::Address(crate::hash::ZERO_DIGEST),
            amount: crate::resource::value::Value(1),
            anchor: crate::ledger::StateRoot::empty(),
        }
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

    /// Sign `finalised`'s sigil with `blind` against the range's root and
    /// prepare it: what a wallet does at `finalise`.
    fn prepare(
        id: &ID,
        finalised: &super::super::Account,
        blind: u128,
        range: &RangeNonInclusionResponse,
        vrpc: &crate::vrpc::FullVrpc,
    ) -> PreparedSigil {
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&finalised.state.commit(blind), range.root.digest());
        let ledger_consistency = vrpc
            .root_consistency_between(&finalised.state.ledger_state, &range.root)
            .expect("the exclusion root extends the account's ledger state");
        prepare_sigil(
            finalised,
            blind,
            sigil,
            range.root,
            &range.range,
            &ledger_consistency.proof,
            B,
        )
        .unwrap()
    }

    /// Land `sigil` in block `height` and return its publication proof with
    /// the consistency proof from `from` to the publication root.
    fn land(
        vrpc: &mut crate::vrpc::FullVrpc,
        height: u32,
        sigil: Sigil,
        from: &StateRoot,
    ) -> (InclusionResponse, RootConsistencyResponse) {
        vrpc.ingest_block(height, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let consistency = vrpc
            .root_consistency_between(from, &publication.root)
            .expect("a real gap to prove consistency over");
        (publication, consistency)
    }

    /// A sigil anchored at a *newer* root than the account held moves
    /// `ledgerState`, so the ratchet needs a real consistency proof and is
    /// rejected without one.
    fn warm_ratchet_moving_the_ledger_state() -> (
        ID,
        super::super::Account,
        PreparedSigil,
        InclusionResponse,
        RootConsistencyResponse,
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

        // A second block moves the ledger on; the exclusion range ends at
        // *that* root and the sigil signs against it, so ratcheting advances
        // `ledgerState` from `held` to the publication root.
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_002)])],
        );
        let range = vrpc
            .range_non_inclusion(Nullifier::from(finalised.state.pubkey), &held)
            .expect("a real range within retention");
        let prepared = prepare(&id, &finalised, 7, &range, &vrpc);
        let (publication, sigil_chain) = land(&mut vrpc, 3, prepared.sigil, &prepared.end);
        // The ledger state ends at the root of the sigil's block, so the
        // advance from the root it held is what the consistency proof covers.
        let consistency = vrpc
            .root_consistency_between(&held, &publication.root)
            .expect("a real gap to prove consistency over");
        (
            id,
            finalised,
            prepared,
            publication,
            sigil_chain,
            consistency,
        )
    }

    #[test]
    fn ratchets_across_a_ledger_state_advance_with_a_consistency_proof() {
        let (id, finalised, prepared, publication, sigil_chain, consistency) =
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
            &prepared,
            &publication.inclusion,
            sigil_chain,
            consistency,
            B,
        )
        .unwrap();

        assert!(account.proof.verify(B));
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
        let range = vrpc
            .range_non_inclusion(Nullifier::from(finalised.state.pubkey), &held)
            .expect("a real range within retention");
        let prepared = prepare(&id, &finalised, 7, &range, &vrpc);

        // The sigil lands in block 2 — history leaf 1, so leaf count 2.
        vrpc.ingest_block(2, [crate::testing::bundle(&[prepared.sigil])]);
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
            .inclusion(prepared.sigil.nullifier())
            .expect("sigil was ingested");
        assert_eq!(publication.inclusion.block.ordinal, 2);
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
            &prepared,
            &publication.inclusion,
            consistency.proof.clone(),
            consistency,
            B,
        )
        .unwrap();

        assert_eq!(account.state.anchor, published_at);
        // The proof carries the same anchor: the coins' time.
        assert_eq!(account.proof.anchor, published_at);
    }

    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_a_ledger_state_advance_with_only_the_identity_proof() {
        let (id, finalised, prepared, publication, sigil_chain, _consistency) =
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
            &prepared,
            &publication.inclusion,
            sigil_chain,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
            B,
        )
        .unwrap();
    }

    /// Two genesis states of one identity — alike but for their next key, so
    /// a coin addressed to that identity can be credited to both — share one
    /// genesis key, and only the first publication of it can be prepared and
    /// ratcheted on. The second lands once the first has left the uniqueness
    /// window, but its exclusion range has to start at the anchor the
    /// identity binds, which the first publication falls inside; a range
    /// started after it is refused at `prepare_sigil`.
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
        let twin = super::super::genesis::genesis(seed.salt(), twin, 0, uniqueness_window).unwrap();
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

        // A range from the anchor the identity binds catches the first
        // publication; the only one that verifies starts after it.
        let twin_sigil = key.sign_account_state(&twin.state.commit(blind), signed_against.digest());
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

        // Consensus would accept the twin's publication under the same key,
        // but the twin cannot even prepare it: its anchor is the bound root.
        let ledger_consistency = vrpc
            .root_consistency_between(&twin.state.ledger_state, &range.root)
            .expect("the exclusion root extends the account's ledger state");
        prepare_sigil(
            &twin,
            blind,
            twin_sigil,
            range.root,
            &range.range,
            &ledger_consistency.proof,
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
        finalised.proof.relation = super::super::RelationProof::IncomingCoin(
            super::super::incoming_coin::IncomingCoinProof,
        );

        let (mut vrpc, range) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let prepared = prepare(&id, &finalised, 7, &range, &vrpc);
        let (publication, chain) = land(&mut vrpc, 2, prepared.sigil, &StateRoot::genesis());
        let publication_root = publication.root;

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );

        let sigil_chain = vrpc
            .root_consistency_between(&prepared.end, &publication_root)
            .expect("a real gap");
        let account = ratchet(
            finalised,
            claimed.clone(),
            7,
            &prepared,
            &publication.inclusion,
            sigil_chain,
            chain,
            B,
        )
        .unwrap();
        assert!(account.verify(B));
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
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, StateRoot::genesis());
        finalised.proof.uniqueness_window = b;
        let blind = 7u128;
        // A vRPC at `A = B = b` with one filler block (ordinal 1), the range
        // from the genesis anchor to it, the sigil prepared against the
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
            let range = vrpc
                .range_non_inclusion(
                    Nullifier::from(finalised.state.pubkey),
                    &StateRoot::genesis(),
                )
                .expect("a real range within retention");
            let sigil = id
                .genesis_privkey()
                .sign_account_state(&finalised.state.commit(blind), range.root.digest());
            let ledger_consistency = vrpc
                .root_consistency_between(&finalised.state.ledger_state, &range.root)
                .expect("the exclusion root extends the account's ledger state");
            let prepared = prepare_sigil(
                &finalised,
                blind,
                sigil,
                range.root,
                &range.range,
                &ledger_consistency.proof,
                b,
            )
            .unwrap();
            for k in 0..fillers {
                let now = vrpc.non_inclusion(Nullifier::RESERVED).root;
                let filler = crate::testing::sigil_anchored(1_000_001 + u128::from(k), now);
                vrpc.ingest_block(2 + k, [crate::testing::bundle(&[filler])]);
            }
            let accepted = vrpc
                .ingest_block(2 + fillers, [crate::testing::bundle(&[sigil])])
                .accepted;
            (vrpc, prepared, accepted)
        };

        // `n − t = A + 1`: never lands, so there is nothing to ratchet.
        assert_eq!(land_after(b).2, 0);

        // `n − t = A = B`: lands, with a publication gap of `B − 1`.
        let (vrpc, prepared, accepted) = land_after(b - 1);
        assert_eq!(accepted, 1);
        let publication = vrpc
            .inclusion(prepared.sigil.nullifier())
            .expect("sigil was ingested");
        assert_eq!(
            publication.inclusion.block.ordinal - prepared.end_ordinal,
            u64::from(b)
        );
        let publication_root = publication.root;
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication_root)
            .expect("a proof from the genesis root");
        let sigil_chain = vrpc
            .root_consistency_between(&prepared.end, &publication_root)
            .expect("a real gap");
        let account = ratchet(
            finalised.clone(),
            claimed.clone(),
            blind,
            &prepared,
            &publication.inclusion,
            sigil_chain,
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
        crate::testing::refresh_account_stub(&mut finalised);

        let (mut vrpc, range) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let blind = 7u128;
        let prepared = prepare(&id, &finalised, blind, &range, &vrpc);
        // The prepared sigil exposes the sent coins the ratchet finalises.
        assert_eq!(prepared.sent_root, finalised.state.sent_root());
        assert_eq!(prepared.sent_count, 1);
        let (publication, ledger_consistency) =
            land(&mut vrpc, 2, prepared.sigil, &StateRoot::genesis());
        let publication_root = publication.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            new_nullifier,
            publication_root,
        );

        let sigil_chain = vrpc
            .root_consistency_between(&prepared.end, &publication_root)
            .expect("a real gap");
        let account = ratchet(
            finalised.clone(),
            claimed.clone(),
            blind,
            &prepared,
            &publication.inclusion,
            sigil_chain,
            ledger_consistency,
            B,
        )
        .unwrap();

        assert!(account.proof.verify(B));
        assert_eq!(account.state, claimed);
        assert_eq!(account.proof.anchor, publication_root);
        assert_eq!(claimed.pubkey, finalised.state.nullifier_pubkey);
        assert_eq!(claimed.nullifier_pubkey, new_nullifier);
        assert_eq!(claimed.anchor, publication_root);
        assert_eq!(claimed.ledger_state, publication_root);
        // The coin stays where it was sent; the watermark moves past it, and
        // it is timed at the publication root from here on — the same root,
        // sent root and count a coin proof built from the prepared sigil
        // states.
        assert_eq!(claimed.sent_count(), 1);
        assert_eq!(claimed.sent_root(), prepared.sent_root);
        assert_eq!(claimed.finalised_index, prepared.sent_count);
        assert_eq!(account.proof.finalised_index, 1);
        assert_eq!(account.proof.sent_root, claimed.sent_root());
        assert_eq!(account.proof.ledger_state, publication_root);
        assert_eq!(account.proof.commitment, claimed.commit(finalised.blind));
    }

    #[test]
    #[should_panic(expected = "transition's constraints")]
    fn rejects_a_claimed_state_that_keeps_sent_coins_unfinalised() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, mut finalised) = crate::testing::genesis_account_at(seed, root);
        let coin = unfinalised_coin();
        finalised.state.sent = finalised.state.sent.append(&coin.outgoing_leaf());
        crate::testing::refresh_account_stub(&mut finalised);

        let (mut vrpc, range) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let blind = 7u128;
        let prepared = prepare(&id, &finalised, blind, &range, &vrpc);
        let (publication, ledger_consistency) =
            land(&mut vrpc, 2, prepared.sigil, &StateRoot::genesis());
        let publication_root = publication.root;

        let mut claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );
        claimed.finalised_index = 0;

        let sigil_chain = vrpc
            .root_consistency_between(&prepared.end, &publication_root)
            .expect("a real gap");
        ratchet(
            finalised,
            claimed,
            blind,
            &prepared,
            &publication.inclusion,
            sigil_chain,
            ledger_consistency,
            B,
        )
        .unwrap();
    }

    /// The ratchet's input state has to be the one the prepared sigil is
    /// about: another state under the same key does not open the sigil's
    /// commitment.
    #[test]
    #[should_panic(expected = "does not open to the finalised state")]
    fn rejects_a_state_that_does_not_open_the_prepared_sigils_commitment() {
        let seed = IDSeed([5u8; 32]);
        let root = StateRoot::genesis();
        let (id, finalised) = crate::testing::genesis_account_at(seed, root);

        let (mut vrpc, range) =
            exclusion_over_one_filler_block(Nullifier::from(finalised.state.pubkey));
        let prepared = prepare(&id, &finalised, 99, &range, &vrpc);
        let (publication, ledger_consistency) =
            land(&mut vrpc, 2, prepared.sigil, &StateRoot::genesis());
        let publication_root = publication.root;

        let claimed = crate::testing::advanced_account_state(
            &finalised.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication_root,
        );

        let sigil_chain = vrpc
            .root_consistency_between(&prepared.end, &publication_root)
            .expect("a real gap");
        // Opened with a different blind than the one the sigil was prepared
        // over.
        ratchet(
            finalised,
            claimed,
            7,
            &prepared,
            &publication.inclusion,
            sigil_chain,
            ledger_consistency,
            B,
        )
        .unwrap();
    }
}
