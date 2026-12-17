//! The shared check `next` (`docs/shielded-csv-sigil-mac.md` §5): a prepared
//! sigil is the next entry of its nullifier's list after the excluded point
//! its statement carries. Ratchet runs it on the account's own prepared
//! sigil, and a coin's check on the sender's ([`super::coin`]).
//!
//! With the statement's entry `(d, t)`, `d` opened to `(nf, core, ·)`, and
//! its excluded point `(q, anchor, x)`:
//!
//! 1. the landing block is the newest of a ledger `ℓ_pub`, at ordinal `n`;
//! 2. `anchor ≼ ℓ_pub`, by a prefix proof, and `h(anchor) < h(ℓ_pub) ≤
//!    h(anchor) + B`, `h` a ledger's block count;
//! 3. a published sigil's leaf opens under the block's sigil root, and its
//!    `head` is read; its auth and publisher are not, and no nullifier is
//!    named: the head is the sigil's nullifier's because its list holds `d`;
//! 4. `head = H_OCC(q ‖ s ‖ n)`, with `s = H_ENT(d ‖ t ‖ rest)` at form
//!    `first`, `rest` a free witness, and `s = x` at form `within`.
//!
//! The check reads no signature and no MAC key. `B` is the consensus
//! window, held by the verifier as a public input.

use serde::{Deserialize, Serialize};

use crate::{
    claim::sigil::{AccountStateCommitment, list::link, sigil_digest},
    hash::Digest,
    ledger::{
        LedgerRef, SigilInclusion, StateRoot,
        accumulator::{
            AppendOnlyAccumulator, BlockSigils, History, HistoryExtension, InclusionAccumulator,
        },
    },
    relations::{
        RelationError, ensure,
        prepare::{Form, PrepareStatement},
    },
};

/// Where a prepared sigil landed, the witness of [`next`]: a published
/// sigil's record opened in its block's sigil tree, the block the newest of
/// `published_at`; the segment `rest` after the sigil's entry in its block,
/// unread at form `within`; and the prefix proof from the statement's
/// excluded anchor to `published_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landing {
    pub inclusion: SigilInclusion,
    pub published_at: LedgerRef,
    pub rest: Digest,
    pub prefix: HistoryExtension,
}

impl Landing {
    /// The landing in the ledger `inclusion`'s block is the newest of.
    pub fn new(inclusion: SigilInclusion, rest: Digest, prefix: HistoryExtension) -> Self {
        Self {
            published_at: inclusion.block.ledger(),
            inclusion,
            rest,
            prefix,
        }
    }
}

/// Check that `landing` shows the sigil of the prepared `statement` next
/// after its excluded point, within `uniqueness_window` blocks of its
/// anchor (see the module docs); the ledger it landed in.
pub fn next(
    statement: &PrepareStatement,
    landing: &Landing,
    uniqueness_window: u32,
) -> Result<LedgerRef, RelationError> {
    let PrepareStatement::Sigil {
        entry,
        nf,
        core,
        sigil_anchor,
        excluded,
        form,
        ..
    } = statement
    else {
        return Err(RelationError::Violated(
            "prepare proof is not of a prepared sigil",
        ));
    };
    ensure(
        entry.d == sigil_digest(nf, &AccountStateCommitment(*core), sigil_anchor),
        "statement's sigil digest does not open to its nullifier and core",
    )?;
    let published = landing.published_at;
    let SigilInclusion {
        record,
        block_proof,
        block,
    } = &landing.inclusion;
    ensure(
        block.newest(&StateRoot::of(&published).digest()),
        "landing block is not the newest of its ledger",
    )?;
    ensure(
        History::verify_consistency(
            &StateRoot::of(&published).digest(),
            &StateRoot::of(&excluded.anchor).digest(),
            &landing.prefix,
        ),
        "landing ledger does not extend the excluded point's anchor",
    )?;
    let gap = published
        .n
        .checked_sub(excluded.anchor.n)
        .filter(|&gap| gap >= 1)
        .ok_or(RelationError::Violated(
            "landing block is not later than the excluded point's anchor",
        ))?;
    ensure(
        gap <= u64::from(uniqueness_window),
        "landing block is more than B blocks after the excluded point's anchor",
    )?;
    ensure(
        record.publisher.is_some(),
        "landing's leaf is not a published sigil's",
    )?;
    ensure(
        BlockSigils::verify_inclusion(&block.sigil_root, &record.inclusion_leaf(), block_proof),
        "landing's leaf is not in its block's sigil tree",
    )?;
    let segment = match form {
        Form::First => entry.over(&landing.rest),
        Form::Within => excluded.x,
    };
    lands(&record.head, &excluded.q, &segment, block.ordinal)?;
    Ok(published)
}

/// Step 4: the leaf's head is `segment` linked as block `n`'s over `q`.
fn lands(head: &Digest, q: &Digest, segment: &Digest, n: u64) -> Result<(), RelationError> {
    ensure(
        *head == link(q, segment, n),
        "landing's list head is not the sigil's segment over the excluded head",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::list::{EMPTY, Entry, segment};
    use crate::relations::AccountProver;
    use crate::testing::{MOCK, bundle, ledger_ref, payment, range_vrpc, sigil_anchored};

    fn violated(message: &'static str) -> Result<(), RelationError> {
        Err(RelationError::Violated(message))
    }

    /// Step 4: the head is the segment linked over `q` at the block's
    /// ordinal; another segment, head or ordinal is refused.
    #[test]
    fn a_sigil_lands_where_its_segment_links_onto_the_excluded_head() {
        let (ours, spam) = (
            Entry {
                d: [1; 32],
                t: [2; 16],
            },
            Entry {
                d: [3; 32],
                t: [4; 16],
            },
        );
        let q = link(&[9; 32], &segment(&[spam]), 3);
        // First in block 7, with spam after it.
        let first = segment(&[ours, spam]);
        let head = link(&q, &first, 7);
        assert_eq!(lands(&head, &q, &ours.over(&segment(&[spam])), 7), Ok(()));
        let wrong = "landing's list head is not the sigil's segment over the excluded head";
        assert_eq!(
            lands(&head, &q, &segment(&[spam, ours]), 7),
            violated(wrong)
        );
        assert_eq!(lands(&head, &[0; 32], &first, 7), violated(wrong));
        assert_eq!(lands(&head, &q, &first, 8), violated(wrong));
    }

    /// The payment's own landing holds; each step refuses the landing that
    /// breaks it alone.
    #[test]
    fn refuses_each_violating_landing() {
        let pay = payment(&[]);
        let b = pay.prepared.uniqueness_window;
        let statement = pay.prepared.statement;
        let checked = |statement: &PrepareStatement, landing: &Landing, b| {
            next(statement, landing, b).map(|_| ())
        };
        assert_eq!(
            next(&statement, &pay.landing, b),
            Ok(pay.landing.published_at)
        );
        // A leaf with another head is not the one the block's tree holds.
        let mut reheaded = pay.landing.clone();
        reheaded.inclusion.record.head = [1; 32];
        assert_eq!(
            checked(&statement, &reheaded, b),
            violated("landing's leaf is not in its block's sigil tree")
        );
        // The record read as a deposit's leaf, which has no head.
        let mut deposit = pay.landing.clone();
        deposit.inclusion.record.publisher = None;
        assert_eq!(
            checked(&statement, &deposit, b),
            violated("landing's leaf is not a published sigil's")
        );
        let mut behind = pay.landing.clone();
        behind.rest = [1; 32];
        assert_eq!(
            checked(&statement, &behind, b),
            violated("landing's list head is not the sigil's segment over the excluded head")
        );
        let fin = PrepareStatement::Finalised(crate::account::Finalisation {
            pending: statement.pending(),
            published: pay.landing.published_at,
        });
        assert_eq!(
            checked(&fin, &pay.landing, b),
            violated("prepare proof is not of a prepared sigil")
        );
        let mut renamed = statement;
        if let PrepareStatement::Sigil { core, .. } = &mut renamed {
            *core = [7; 32];
        }
        assert_eq!(
            checked(&renamed, &pay.landing, b),
            violated("statement's sigil digest does not open to its nullifier and core")
        );
        // The block under a later ledger, of which it is not the newest.
        let mut vrpc = pay.vrpc;
        let tip = vrpc.ledger().lock().unwrap().tip();
        vrpc.ingest_block(2, [bundle(&[sigil_anchored(7, tip)])]);
        let root = vrpc.ledger().lock().unwrap().root();
        let mut later = pay.landing.clone();
        later.published_at = ledger_ref(&vrpc, &root);
        assert_eq!(
            checked(&statement, &later, b),
            violated("landing block is not the newest of its ledger")
        );
        // The landing ledger over itself, from its newest block.
        let block = &pay.landing.inclusion.block;
        let itself = History::reflexive_extension(&block.history_proof, &block.leaf()).unwrap();
        let mut unchained = pay.landing.clone();
        unchained.prefix = itself.clone();
        assert_eq!(
            checked(&statement, &unchained, b),
            violated("landing ledger does not extend the excluded point's anchor")
        );
        // Excluded through the landing block itself, or more than a window
        // before it.
        let mut caught_up = statement;
        if let PrepareStatement::Sigil { excluded, .. } = &mut caught_up {
            excluded.anchor = pay.landing.published_at;
        }
        assert_eq!(
            checked(&caught_up, &unchained, b),
            violated("landing block is not later than the excluded point's anchor")
        );
        assert_eq!(
            checked(&statement, &pay.landing, 0),
            violated("landing block is more than B blocks after the excluded point's anchor")
        );
    }

    /// A published leaf of another nullifier in the sigil's own block opens
    /// there, and its head is not the sigil's list.
    #[test]
    fn another_nullifiers_leaf_in_the_block_is_refused() {
        let pay = payment(&[]);
        let other = sigil_anchored(7, LedgerRef::genesis());
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[pay.sigil, other])]);
        let landing = |nullifier| {
            let inclusion = vrpc.inclusion(nullifier).expect("published");
            let prefix = vrpc
                .root_consistency_between(&StateRoot::genesis(), &inclusion.root)
                .expect("a prefix")
                .proof;
            Landing::new(inclusion.inclusion, EMPTY, prefix)
        };
        let b = pay.prepared.uniqueness_window;
        let statement = pay.prepared.statement;
        assert!(next(&statement, &landing(pay.sigil.nullifier()), b).is_ok());
        assert_eq!(
            next(&statement, &landing(other.nullifier()), b).map(|_| ()),
            violated("landing's list head is not the sigil's segment over the excluded head")
        );
    }

    /// The excluded point and the form are the statement's: a coin that
    /// reads another, or the other form, holds a statement the prepare
    /// proof does not decide.
    #[test]
    fn the_excluded_point_and_the_form_are_proven() {
        let pay = payment(&[]);
        assert!(MOCK.verify_prepared(&pay.prepared));
        let mut other_head = pay.prepared.clone();
        let mut other_form = pay.prepared.clone();
        if let PrepareStatement::Sigil { excluded, .. } = &mut other_head.statement {
            excluded.q = [1; 32];
        }
        if let PrepareStatement::Sigil { form, .. } = &mut other_form.statement {
            *form = Form::Within;
        }
        assert!(!MOCK.verify_prepared(&other_head));
        assert!(!MOCK.verify_prepared(&other_form));
    }
}
