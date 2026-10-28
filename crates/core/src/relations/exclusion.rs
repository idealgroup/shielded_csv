//! Exclusion proofs: a nullifier is absent from the uniqueness-window SMTs
//! covering the range from `Σ.anchor` to some later root of the account's
//! own history.
//!
//! That range starts at the account's own finalisation point, which can be
//! arbitrarily older than one `B`-window, so the witness is the tiled
//! [`RangeNonInclusionResponse`] rather than a single window tile.
//! [`RangeNonInclusionResponse::verify_against_root`] checks the tiles
//! themselves, hash-only, and locates both ends of the range by proof: the
//! range starts at the newest block of `Σ.anchor` — the block the previous
//! sigil landed in, or the genesis leaf for an account that has never
//! published — opened as that root's newest leaf, so a caller cannot shrink
//! it to trivialise it, and ends at the newest block of the root the tiles
//! are checked under.
//!
//! The root the tiles are checked under is the prover's choice — the tip
//! when the sigil was signed, or any later root, as far as needed for the
//! landing block to fall within `B` of the range's end
//! ([`super::publication::check_publication`]) — and is tied to the
//! account's history by a consistency proof to the anchor the claimed state
//! names ([`ExclusionEvidence::chain`]), which the publication proof pins:
//! no root outside this history can carry evidence about it. The response's
//! own signature is ignored, and the sigil's `anchor` field plays no part.

use super::{RelationError, ensure};
use crate::{
    claim::sigil::Nullifier,
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
    },
    resource::id::PublicKey,
    vrpc::RangeNonInclusionResponse,
};

/// The exclusion witness: a range ending at some root of the account's
/// history, and the consistency proof tying that root to the anchor the
/// claimed state names — the identity proof when the two are the same root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExclusionEvidence {
    pub range: RangeNonInclusionResponse,
    pub chain: MmrConsistencyProof,
}

/// Check that `exclusion` proves `nullifier` — the key the sigil exposes —
/// absent from `finalised_anchor`'s newest block through the newest block of
/// the range's own root, and that root an ancestor of `claimed_anchor`.
///
/// `uniqueness_window` is the consensus uniqueness window `B` the tiles were
/// cut to — a public input, held by the verifier as a consensus rule of the
/// ledger this history belongs to rather than read off any witness (see the
/// soundness precondition on
/// [`RangeNonInclusion::verify`](crate::ledger::RangeNonInclusion::verify)).
///
/// Returns the ordinal of the last covered block, which
/// [`super::publication::check_publication`] measures freshness against.
pub fn check_exclusion(
    nullifier: PublicKey,
    finalised_anchor: StateRoot,
    claimed_anchor: StateRoot,
    exclusion: &ExclusionEvidence,
    uniqueness_window: u32,
) -> Result<u64, RelationError> {
    let ExclusionEvidence { range, chain } = exclusion;
    let end = range.root;
    ensure(
        range.verify_against_root(
            &end,
            &Nullifier::from(nullifier),
            &finalised_anchor,
            uniqueness_window,
        ),
        "exclusion proof does not verify under its own root",
    )?;
    ensure(
        MmrAccumulator::verify_consistency(&claimed_anchor.digest(), &end.digest(), chain),
        "exclusion range's root does not chain to the claimed anchor",
    )?;
    Ok(range
        .range
        .tip_ordinal()
        .expect("a verified range has tiles"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The account's anchor and the range's root in one ledger, with the
    /// range's root chained to a later one the claim would anchor at.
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

    #[test]
    fn accepts_a_range_since_the_accounts_own_anchor() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let finalised_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;

        let account = crate::testing::genesis_account_state();
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(2)])]);
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.pubkey), &finalised_anchor)
            .expect("a real range within retention");
        // The claim anchors two blocks on.
        vrpc.ingest_block(3, [crate::testing::bundle(&[crate::testing::sigil(3)])]);
        vrpc.ingest_block(4, [crate::testing::bundle(&[crate::testing::sigil(4)])]);
        let claimed_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let exclusion = evidence(&vrpc, range, &claimed_anchor);

        let covered_through = check_exclusion(
            account.pubkey,
            finalised_anchor,
            claimed_anchor,
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        // The range ends at its root's newest leaf: block 2, ordinal 2.
        assert_eq!(covered_through, 2);
    }

    /// A range fetched after the sigil landed, ending at a later root, is
    /// as good: the prover ranges as far as it needs.
    #[test]
    fn accepts_a_range_ending_at_the_claimed_anchor_itself() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let finalised_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let account = crate::testing::genesis_account_state();
        for i in 2..=5u128 {
            vrpc.ingest_block(
                i as u32,
                [crate::testing::bundle(&[crate::testing::sigil(i)])],
            );
        }
        let claimed_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let range = vrpc
            .range_non_inclusion_as_of(
                Nullifier::from(account.pubkey),
                &finalised_anchor,
                &claimed_anchor,
            )
            .expect("a real range within retention");
        let exclusion = ExclusionEvidence {
            range,
            chain: MmrConsistencyProof::identity(),
        };

        let covered_through = check_exclusion(
            account.pubkey,
            finalised_anchor,
            claimed_anchor,
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert_eq!(covered_through, 5);
    }

    /// An account that has never published anchors at the genesis root, and
    /// its range starts at the genesis leaf — a real tile like any other.
    #[test]
    fn accepts_a_range_from_the_genesis_root() {
        let mut vrpc = crate::testing::range_vrpc();
        let account = crate::testing::genesis_account_state();
        assert_eq!(account.anchor, StateRoot::genesis());
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let claimed_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.pubkey), &StateRoot::genesis())
            .expect("a range from birth");
        assert_eq!(range.range.anchor_block.ordinal, 0);
        let exclusion = ExclusionEvidence {
            range,
            chain: MmrConsistencyProof::identity(),
        };

        let covered_through = check_exclusion(
            account.pubkey,
            StateRoot::genesis(),
            claimed_anchor,
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert_eq!(covered_through, 1);
    }

    /// A range from another ledger's history does not chain to the claimed
    /// anchor, however well its tiles verify under their own root.
    #[test]
    #[should_panic(expected = "does not chain to the claimed anchor")]
    fn rejects_a_range_from_a_foreign_ledger() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let claimed_anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let account = crate::testing::genesis_account_state();

        let mut elsewhere = crate::testing::range_vrpc();
        elsewhere.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(99)])]);
        let range = elsewhere
            .range_non_inclusion(Nullifier::from(account.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        let exclusion = ExclusionEvidence {
            range,
            chain: MmrConsistencyProof::identity(),
        };

        check_exclusion(
            account.pubkey,
            StateRoot::genesis(),
            claimed_anchor,
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "does not verify under its own root")]
    fn rejects_a_range_that_skips_the_accounts_own_anchor() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(2)])]);
        let later = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let account = crate::testing::genesis_account_state();
        // The account's own anchor is the root after block 1, but the served
        // range starts at the root after block 2 — skipping the block right
        // after finalisation.
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.pubkey), &later)
            .expect("a real range within retention");
        let exclusion = ExclusionEvidence {
            range,
            chain: MmrConsistencyProof::identity(),
        };

        check_exclusion(
            account.pubkey,
            anchor,
            later,
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }

    /// A range whose tiles do not verify under the root it names is refused
    /// before anything else is read off it.
    #[test]
    #[should_panic(expected = "does not verify under its own root")]
    fn rejects_a_range_whose_root_is_not_its_tiles() {
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let account = crate::testing::genesis_account_state();
        let mut range = vrpc
            .range_non_inclusion(Nullifier::from(account.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        range.root = StateRoot([9u8; 32]);
        let exclusion = ExclusionEvidence {
            range,
            chain: MmrConsistencyProof::identity(),
        };

        check_exclusion(
            account.pubkey,
            StateRoot::genesis(),
            StateRoot([9u8; 32]),
            &exclusion,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }
}
