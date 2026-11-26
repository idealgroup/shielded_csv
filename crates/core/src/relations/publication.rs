//! Publication proofs: a sigil is included in the consensus accumulator.
//!
//! [`SigilInclusion::verify`] does the local merkle/MMR work,
//! hash-only, against the `ledger_state` its caller supplies — the root the
//! publication is claimed under, `ℓ_pub`, which the caller
//! ([`super::prepare_sigil::verify_sigil`]) separately proves an append-only
//! extension of the root the exclusion evidence ended at. That check proves
//! the sigil's block the *newest* leaf of the root, so `ℓ_pub` is the root
//! the ledger had right after the sigil landed. The inclusion names no root
//! of its own, and no signature is verified. This module adds the checks
//! neither makes: that the accepted transition it proves is `sigil` itself —
//! same key, commitment, anchor and public nonce, its published fields — and
//! not merely another transition sharing its nullifier (nullifiers can
//! legitimately recur once they age out of the uniqueness window `B`; see
//! [`crate::ledger::sigil_log::SigilLog::find`]); that it landed strictly
//! after the exclusion evidence's own range; and that the exclusion evidence
//! ends at most `B` blocks before publication, `B` being the consensus
//! window the verifier holds as a public input.
//!
//! The other freshness bound — `sigil.anchor` within `A` blocks of the tip —
//! is consensus's, enforced at ingest by [`crate::ledger::Ledger`], so a
//! sigil with a stale anchor never lands and no publication proof for one
//! exists to check here. A wallet anchors its sigil at the root its
//! exclusion evidence ends at, and `A <= B`, so a sigil that landed always
//! passes the bound here: no fresher evidence is ever needed.
//!
//! The sigil's BIP340 signature is not the relation's: every caller that
//! runs one over a publication first matches the signed sigil to it,
//! signature included ([`InclusionResponse::matches_sigil`]).
//!
//! [`InclusionResponse::matches_sigil`]: crate::vrpc::InclusionResponse::matches_sigil

use super::{RelationError, ensure};
use crate::{
    claim::sigil::PublishedSigil,
    ledger::{SigilInclusion, StateRoot},
};

/// The number of blocks between the last one the exclusion evidence covered
/// and the one the sigil landed in — `None` if the sigil did not land
/// strictly after it (the sigil cannot have landed at or before a block its
/// own exclusion evidence already covered).
fn publication_gap(covered_through: u64, publication_ordinal: u64) -> Option<u64> {
    publication_ordinal
        .checked_sub(covered_through)?
        .checked_sub(1)
}

/// Check that `publication` proves `sigil` itself landed under `ledger_state`,
/// close enough after `covered_through` (the last block the exclusion
/// evidence covered, from [`super::exclusion::check_exclusion`]) for the two
/// to compose soundly.
///
/// - The record's nullifier (checked by [`SigilInclusion::verify`]),
///   commitment, anchor and public nonce must all match `sigil`'s own
///   ([`SigilInclusion::matches_published`]).
///   No signature is read.
/// - `publication.block.ordinal` must be later than `covered_through`, and by
///   at most `uniqueness_window` blocks: fewer than `B` intervening blocks —
///   see `publication_gap`. The window
///   `B` is a public input: the consensus rule of the ledger this
///   publication is on, held by the verifier.
pub fn check_publication(
    sigil: &PublishedSigil,
    covered_through: u64,
    publication: &SigilInclusion,
    ledger_state: &StateRoot,
    uniqueness_window: u32,
) -> Result<(), RelationError> {
    ensure(
        publication.verify(ledger_state, &sigil.nullifier()),
        "publication proof does not verify",
    )?;
    ensure(
        publication.matches_published(sigil),
        "publication proof does not match the signed sigil",
    )?;

    let gap = publication_gap(covered_through, publication.block.ordinal).ok_or(
        RelationError::Violated("publication block is not later than the exclusion proof's range"),
    )?;
    ensure(
        gap < u64::from(uniqueness_window),
        "publication landed more than B blocks after the exclusion proof's range",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{claim::sigil::AccountStateCommitment, hash::ZERO_DIGEST, resource::id::IDSeed};

    /// The same key [`crate::testing::sigil`] derives for `i = 1` — reused
    /// here to sign a second, distinct transition sharing its nullifier.
    fn key() -> crate::resource::id::PrivateKey {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&1u128.to_le_bytes());
        IDSeed(bytes).genesis_privkey(&ZERO_DIGEST)
    }

    #[test]
    fn accepts_a_publication_proof_for_the_sigil_itself() {
        let sigil = crate::testing::sigil(1);
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");

        // The exclusion evidence covered the genesis block, ordinal 0; the
        // sigil lands at ordinal 1, right after it.
        let root = publication.root;
        check_publication(
            &sigil.published(),
            0,
            &publication.inclusion,
            &root,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    fn equal_windows_allow_publication_at_the_last_fresh_anchor_block() {
        for b in [1, 2, 3] {
            let mut vrpc = crate::vrpc::FullVrpc::new(crate::vrpc::VrpcConfig {
                uniqueness_window: b,
                max_anchor_age: b,
                retention: b,
            });
            for ordinal in 1..b {
                let filler = crate::testing::sigil(100 + u128::from(ordinal));
                assert_eq!(
                    vrpc.ingest_block(ordinal, [crate::testing::bundle(&[filler])])
                        .accepted,
                    1
                );
            }
            let sigil = crate::testing::sigil(1);
            let outcome = vrpc.ingest_block(b, [crate::testing::bundle(&[sigil])]);
            assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
            let publication = vrpc.inclusion(sigil.nullifier()).unwrap();
            assert_eq!(publication.inclusion.block.ordinal, u64::from(b));
            // Exclusion through genesis still composes at n - t = A = B.
            check_publication(
                &sigil.published(),
                0,
                &publication.inclusion,
                &publication.root,
                b,
            )
            .unwrap();

            // One block later, a previously unseen nullifier with the same
            // genesis anchor is rejected by freshness, not uniqueness.
            let late = crate::testing::sigil(2);
            let outcome = vrpc.ingest_block(b + 1, [crate::testing::bundle(&[late])]);
            assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        }
    }

    #[test]
    #[should_panic(expected = "publication proof does not match the signed sigil")]
    fn rejects_a_publication_proof_for_a_different_transition_sharing_the_nullifier() {
        let sigil = crate::testing::sigil(1);
        // Same key, so the same nullifier — but a different transition, the
        // way a nullifier can legitimately recur once it ages out of B.
        let recurred = key().sign_account_state(
            &AccountStateCommitment::dummy(999),
            StateRoot::genesis().digest(),
        );
        assert_eq!(sigil.nullifier(), recurred.nullifier());

        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[recurred])]);
        // Genuinely proves `recurred` landed — but `sigil` never did.
        let publication = vrpc
            .inclusion(recurred.nullifier())
            .expect("sigil was ingested");

        let root = publication.root;
        check_publication(
            &sigil.published(),
            0,
            &publication.inclusion,
            &root,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "not later than the exclusion proof's range")]
    fn rejects_a_publication_block_no_later_than_the_exclusion_tip() {
        let sigil = crate::testing::sigil(1);
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");

        // The sigil landed at ordinal 1, but the exclusion evidence already
        // covers ordinal 1 — i.e. up to (or past) the sigil's own publication.
        let root = publication.root;
        check_publication(
            &sigil.published(),
            1,
            &publication.inclusion,
            &root,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    fn publication_gap_measures_blocks_since_the_last_covered_block() {
        assert_eq!(publication_gap(0, 1), Some(0));
        assert_eq!(publication_gap(4, 5), Some(0));
        assert_eq!(publication_gap(4, 8), Some(3));
        assert_eq!(publication_gap(4, 4), None);
        assert_eq!(publication_gap(u64::MAX, 1), None);
        assert_eq!(publication_gap(u64::MAX, u64::MAX), None);
        assert_eq!(publication_gap(u64::MAX - 1, u64::MAX), Some(0));
    }

    #[test]
    fn rejects_an_overflowing_exclusion_endpoint_with_a_real_publication() {
        let sigil = crate::testing::sigil(1);
        let mut vrpc = crate::vrpc::FullVrpc::new(crate::vrpc::VrpcConfig {
            max_anchor_age: 2,
            uniqueness_window: 2,
            retention: 2,
        });
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc.inclusion(sigil.nullifier()).unwrap();
        assert!(matches!(
            check_publication(
                &sigil.published(),
                u64::MAX,
                &publication.inclusion,
                &publication.root,
                2
            ),
            Err(RelationError::Violated(
                "publication block is not later than the exclusion proof's range"
            ))
        ));
        check_publication(
            &sigil.published(),
            0,
            &publication.inclusion,
            &publication.root,
            2,
        )
        .unwrap();
    }

    #[test]
    fn rejects_a_gap_of_b_or_more() {
        // A gap exercised directly, since actually simulating `B` real blocks
        // to trigger this through `check_publication` would cost seconds for
        // no additional soundness coverage: `publication_gap` is the only
        // thing standing between the bound and a real ordinal, and it is pure
        // arithmetic.
        let b = u64::from(crate::parameters::UNIQUENESS_WINDOW);
        assert!(publication_gap(0, b).unwrap() < b);
        assert!(publication_gap(0, b + 1).unwrap() >= b);
    }

    /// A publication that landed far outside the window its exclusion evidence
    /// covers must stay rejected even when its block ordinal is forged.
    ///
    /// The composition rule is `1 <= n - t <= B`: a sigil at block `n` is
    /// sound against evidence covering through block `t` only while fewer than
    /// `B` blocks separate them, so consensus itself ruled out an intervening
    /// publication of the key. The real publication here lands `B + 4` blocks
    /// past the evidence, so honestly it is refused as landing more than `B`
    /// blocks after the exclusion proof's range.
    ///
    /// Relabelling the publication block's ordinal shrinks the apparent gap.
    /// A history MMR with `k` leaves and one with `k'` leaves can bag to the
    /// same digest if the root does not also bind the count, so before the
    /// fix the tip of a 9-leaf history passed as the tip of a 3-leaf one
    /// (ordinal 8 -> 2) and `check_publication` returned `Ok`: an over-window
    /// publication accepted as fresh, the enabler for a second finalisation of
    /// one key. Binding the leaf count into the root
    /// ([`MmrAccumulator::get_root`](crate::ledger::mmr)) defeats the relabel —
    /// the forged proof no longer verifies at all.
    #[test]
    fn a_forged_publication_ordinal_cannot_shrink_the_window_gap() {
        use crate::claim::sigil::Nullifier;
        use crate::vrpc::{FullVrpc, VrpcConfig};

        let b = 3u32;
        // `A > B` is nonsense for a real network; `new_for_testing` skips the
        // bound check and keeps every anchor fresh across the eight blocks.
        let mut vrpc = FullVrpc::new_for_testing(VrpcConfig {
            uniqueness_window: b,
            max_anchor_age: 100,
            retention: 100,
        });
        // Seven fillers, then the target in the eighth block: the genesis leaf
        // is ordinal 0, so the target lands at ordinal 8 of nine leaves.
        let mut target = None;
        for i in 1..=8u128 {
            let now = vrpc.non_inclusion(Nullifier::RESERVED).root;
            let s = crate::testing::sigil_anchored(3_000_000 + i, now);
            vrpc.ingest_block(i as u32, [crate::testing::bundle(&[s])]);
            if i == 8 {
                target = Some(s);
            }
        }
        let target = target.unwrap();
        let honest = vrpc.inclusion(target.nullifier()).expect("target ingested");
        let ledger_state = honest.root;
        assert_eq!(honest.inclusion.block.ordinal, 8);

        // Evidence covers only the genesis block: the real gap is 8 - 0 - 1 = 7,
        // well past `B`, so the honest publication is stale.
        let covered_through = 0;
        assert!(matches!(
            check_publication(
                &target.published(),
                covered_through,
                &honest.inclusion,
                &ledger_state,
                b
            ),
            Err(RelationError::Violated(
                "publication landed more than B blocks after the exclusion proof's range"
            )),
        ));

        // Forge the block from the tip of nine leaves to the tip of three
        // (ordinal 8 -> 2), the same sibling digests relabelled. The apparent
        // gap becomes 2 - 0 - 1 = 1, inside the window.
        let mut forged = honest.clone();
        forged.inclusion.block.ordinal = 2;
        forged.inclusion.block.history_proof = honest.inclusion.block.history_proof.relabelled(2);
        assert_eq!(forged.inclusion.block.ordinal - covered_through - 1, 1);

        // The bound root makes the relabelled proof fail verification outright,
        // so the over-window publication is still refused.
        assert!(matches!(
            check_publication(
                &target.published(),
                covered_through,
                &forged.inclusion,
                &ledger_state,
                b
            ),
            Err(RelationError::Violated("publication proof does not verify")),
        ));
    }

    /// The relation reads no signature: a sigil whose response scalar alone
    /// was altered passes it, and only the signed-sigil match its callers
    /// make refuses it.
    #[test]
    fn the_publication_check_reads_no_signature() {
        let sigil = crate::testing::sigil(1);
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc.inclusion(sigil.nullifier()).unwrap();
        let bad = crate::testing::with_bad_response(sigil);
        assert!(!bad.verify(&bad.sig));
        assert_eq!(bad.published(), sigil.published());
        check_publication(
            &bad.published(),
            0,
            &publication.inclusion,
            &publication.root,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert!(publication.matches_sigil(&sigil));
        assert!(!publication.matches_sigil(&bad));
    }
}
