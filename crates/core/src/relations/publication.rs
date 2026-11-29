//! The publication check (`docs/morps.md` §5, the spec's `verifySigil`): a prepared sigil `ξd` with anchor `ℓ_t` was
//! published in the newest block of a ledger `ℓ_pub` that extends `ℓ_t`,
//! within `B` blocks of it. Ratchet runs it on the account's own prepared
//! sigil, and a coin's check on the sender's ([`super::coin`]).
//!
//! 1. The sigil leaf `(ξd, sd, publisher)` opens under the block's sigil
//!    root: the record's digest is `ξd` ([`SigilRecord::digest`]), and its
//!    public nonce and publisher are free witness.
//! 2. That block is the newest of `ℓ_pub`, at ordinal `n`.
//! 3. `ℓ_t ≼ ℓ_pub`, by a prefix proof, and `1 ≤ n − t ≤ B`, `t` the anchor's
//!    newest block.
//!
//! The anchor's freshness against consensus's `A` is ingest's, so a sigil
//! with a stale anchor never lands. The check reads no signature: every
//! caller that matches a publication to a signed sigil does so outside it
//! ([`InclusionResponse::matches_sigil`]), and a proof names a sigil by
//! `ξd` alone, so two sigils with one digest are one finalisation of one
//! state. `B` is the consensus window, held by the verifier as a public
//! input.
//!
//! [`SigilRecord::digest`]: crate::ledger::sigil_log::SigilRecord::digest
//! [`InclusionResponse::matches_sigil`]: crate::vrpc::InclusionResponse::matches_sigil

use serde::{Deserialize, Serialize};

use crate::{
    hash::Digest,
    ledger::{
        LedgerRef, SigilInclusion, StateRoot,
        accumulator::{AppendOnlyAccumulator, History, HistoryExtension},
    },
    relations::{RelationError, ensure},
};

/// A prepared sigil's publication witness: the sigil's record, its path in
/// the block's sigil tree and the block's opening, the ledger `ℓ_pub` the
/// block is the newest of, and the prefix proof from the sigil's anchor to
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub inclusion: SigilInclusion,
    pub published_at: LedgerRef,
    pub prefix: HistoryExtension,
}

impl Publication {
    /// The publication `inclusion` proves, in the ledger its block is the
    /// newest of, which `prefix` proves an extension of the sigil's anchor.
    /// Pass an inclusion whose block opening has already been verified.
    pub fn new(inclusion: SigilInclusion, prefix: HistoryExtension) -> Self {
        Self {
            published_at: inclusion.block.ledger(),
            inclusion,
            prefix,
        }
    }
}

/// Check that `publication` publishes the sigil `xi`, anchored at `anchor`,
/// within `uniqueness_window` blocks of it; the ledger it was published in.
pub fn check_publication(
    xi: &Digest,
    anchor: &LedgerRef,
    publication: &Publication,
    uniqueness_window: u32,
) -> Result<LedgerRef, RelationError> {
    let published_at = publication.published_at;
    ensure(
        publication.inclusion.record.digest() == *xi,
        "publication is not of the prepared sigil",
    )?;
    ensure(
        publication.inclusion.opens(&StateRoot::of(&published_at)),
        "publication proof does not verify",
    )?;
    ensure(
        History::verify_consistency(
            &StateRoot::of(&published_at).digest(),
            &StateRoot::of(anchor).digest(),
            &publication.prefix,
        ),
        "publication ledger does not extend the sigil's anchor",
    )?;
    let gap = publication
        .inclusion
        .block
        .ordinal
        .checked_sub(anchor.n.saturating_sub(1))
        .filter(|&gap| gap >= 1)
        .ok_or(RelationError::Violated(
            "publication block is not later than the sigil's anchor",
        ))?;
    ensure(
        gap <= u64::from(uniqueness_window),
        "publication landed more than B blocks after the sigil's anchor",
    )?;
    Ok(published_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Payment, payment};

    /// The sigil published right after its anchor passes, and each step of
    /// the check refuses the witness that breaks it alone.
    #[test]
    fn checks_each_step_of_the_publication() {
        let Payment {
            prepared,
            publication,
            mut vrpc,
            ..
        } = payment(&[]);
        let (xi, anchor) = match prepared.statement {
            crate::relations::prepare::PrepareStatement::Sigil { anchor, .. } => {
                (prepared.statement.sigil_digest().unwrap(), anchor)
            }
            _ => unreachable!(),
        };
        let b = prepared.uniqueness_window;
        assert_eq!(
            check_publication(&xi, &anchor, &publication, b),
            Ok(publication.published_at)
        );
        let violated = RelationError::Violated;
        assert_eq!(
            check_publication(&[0; 32], &anchor, &publication, b),
            Err(violated("publication is not of the prepared sigil"))
        );
        // The same block under a later ledger, where it is not the newest.
        let tip = vrpc
            .non_inclusion(crate::claim::sigil::Nullifier::RESERVED)
            .root;
        vrpc.ingest_block(
            9,
            [crate::testing::bundle(&[crate::testing::sigil_anchored(
                9, tip,
            )])],
        );
        let later_root = vrpc
            .non_inclusion(crate::claim::sigil::Nullifier::RESERVED)
            .root;
        let mut later = publication.clone();
        later.published_at = crate::testing::ledger_ref(&vrpc, &later_root);
        later.prefix = vrpc
            .root_consistency_between(&StateRoot::of(&anchor), &later_root)
            .unwrap()
            .proof;
        assert_eq!(
            check_publication(&xi, &anchor, &later, b),
            Err(violated("publication proof does not verify"))
        );
        // The publication ledger over itself, from its newest block.
        let block = &publication.inclusion.block;
        let mut unchained = publication.clone();
        unchained.prefix =
            History::reflexive_extension(&block.history_proof, &block.leaf()).unwrap();
        assert_eq!(
            check_publication(&xi, &anchor, &unchained, b),
            Err(violated(
                "publication ledger does not extend the sigil's anchor"
            ))
        );
        // Measured from an anchor at the publication block itself, or more
        // than a window before it.
        assert_eq!(
            check_publication(&xi, &publication.published_at, &unchained, b),
            Err(violated(
                "publication block is not later than the sigil's anchor"
            ))
        );
        assert_eq!(
            check_publication(&xi, &anchor, &publication, 0),
            Err(violated(
                "publication landed more than B blocks after the sigil's anchor"
            ))
        );
    }
}
