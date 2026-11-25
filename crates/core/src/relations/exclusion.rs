//! Exclusion proofs: a nullifier is absent from the uniqueness-window SMTs
//! covering the range from `Σ.anchor` to some later root of the account's
//! own history.
//!
//! That range starts at the account's own finalisation point, which can be
//! arbitrarily older than one `B`-window, so the witness is the tiled
//! [`RangeNonInclusion`] rather than a single window tile.
//! [`RangeNonInclusion::verify`] checks the tiles
//! themselves, hash-only, and locates both ends of the range by proof: the
//! range starts at the newest block of `Σ.anchor` — the block the previous
//! sigil landed in, or the genesis leaf for an account that has never
//! published — opened as that root's newest leaf, so a caller cannot shrink
//! it to trivialise it, and ends at the newest block of the root the tiles
//! are checked under.
//!
//! The root the tiles are checked under, `ℓ_t`, is the prover's choice: the
//! tip when the sigil was signed. [`super::AccountProver::prepare_sigil`]
//! checks the range here before the sigil is published and exposes `ℓ_t` in
//! its statement; [`super::prepare_sigil::verify_sigil`] later ties `ℓ_t` to
//! the root the sigil's publication verifies under by a consistency proof,
//! so no root outside the account's history can carry evidence about it.
//! The sigil's `anchor` field plays no part here.

use super::{RelationError, ensure};
use crate::{
    claim::sigil::Nullifier,
    ledger::{RangeNonInclusion, StateRoot},
    resource::id::PublicKey,
};

/// Check that `range` proves `nullifier` — the key the sigil exposes —
/// absent from `finalised_anchor`'s newest block through the newest block of
/// `end`, the root the tiles are checked under.
///
/// `uniqueness_window` is the consensus uniqueness window `B` the tiles were
/// cut to — a public input, held by the verifier as a consensus rule of the
/// ledger this history belongs to rather than read off any witness (see the
/// soundness precondition on
/// [`RangeNonInclusion::verify`](crate::ledger::RangeNonInclusion::verify)).
///
/// Returns the ordinal of the last covered block, `t`, which
/// [`super::publication::check_publication`] measures freshness against.
pub fn check_exclusion(
    nullifier: PublicKey,
    finalised_anchor: StateRoot,
    end: StateRoot,
    range: &RangeNonInclusion,
    uniqueness_window: u32,
) -> Result<u64, RelationError> {
    ensure(
        range.verify(
            &end.digest(),
            &Nullifier::from(nullifier),
            &finalised_anchor,
            uniqueness_window,
        ),
        "exclusion proof does not verify under its own root",
    )?;
    Ok(range.tip_ordinal().expect("a verified range has tiles"))
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let covered_through = check_exclusion(
            account.pubkey,
            finalised_anchor,
            range.root,
            &range.range,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        // The range ends at its root's newest leaf: block 2, ordinal 2.
        assert_eq!(covered_through, 2);
    }

    /// A range ending at a later root is as good: the prover ranges as far
    /// as it needs.
    #[test]
    fn accepts_a_range_ending_at_a_later_root() {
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
        let end = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let range = vrpc
            .range_non_inclusion_as_of(Nullifier::from(account.pubkey), &finalised_anchor, &end)
            .expect("a real range within retention");

        let covered_through = check_exclusion(
            account.pubkey,
            finalised_anchor,
            range.root,
            &range.range,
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
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.pubkey), &StateRoot::genesis())
            .expect("a range from birth");
        assert_eq!(range.range.anchor_block.ordinal, 0);

        let covered_through = check_exclusion(
            account.pubkey,
            StateRoot::genesis(),
            range.root,
            &range.range,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert_eq!(covered_through, 1);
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

        check_exclusion(
            account.pubkey,
            anchor,
            range.root,
            &range.range,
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

        check_exclusion(
            account.pubkey,
            StateRoot::genesis(),
            range.root,
            &range.range,
            crate::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
    }
}
