//! Exclude (MORPS `shielded-csv-compatibility.md` §4.2): move the account's
//! anchor forward over blocks proven free of its current nullifier, three
//! window tiles a step. A dormant account runs several steps; catching up
//! is a step with `ℓ` the newer ledger.
//!
//! [`AccountProver::exclude`](crate::relations::AccountProver::exclude)
//! checks that `claimed` is `state` with its anchor moved to `step.to` (`ℓ`).
//! With `a = h(anchor)`, the anchor's newest block:
//!
//! 1. the account proof verifies and opens to `state`;
//! 2. `ℓ` and `σ.ledgerState` are on one chain, in the order `step.chain`
//!    gives, by one prefix proof ([`Chain`](crate::relations::Chain));
//! 3. each tile's block leaf opens at its ordinal `h_j` under `ℓ`, and
//!    `nf_cur` is absent from its window root;
//! 4. the tiles cover every block after the anchor through `ℓ`: with
//!    `h_0 = a`, `0 ≤ h_j − h_{j−1} ≤ B` for each tile — so the first tile
//!    sits at most `B` after the anchor, `h_1 ≤ h(anchor) + B` — and the
//!    last is `ℓ`'s newest block;
//!
//! then `claimed` must equal `state` with `anchor := ℓ` and
//! `ledgerState :=` the newer of the two ([`AccountRecord::exclude`]).
//!
//! A tile at `h` shows the key unpublished in `(h − B, h]`, so no chain of
//! steps moves an anchor past a publication of its key. The anchor's own
//! block needs no cover, which is why the first tile may sit a whole window
//! after it (§4.2, "The first tile may sit a whole window after the
//! anchor"). No `prefix(anchor, ℓ)` runs: every valid state holds the anchor
//! a prefix of its ledger state, and step 2 and 4 carry that to `ℓ`. A
//! repeated tile pads a step that needs fewer than three.
//!
//! `B` is the prover's consensus window, the public input. No validator
//! signature is read: whether `ℓ` is real is settled when a sigil anchored
//! at it is admitted.

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountRecord,
    ledger::{
        HistoricalNonInclusion, LedgerRef, StateRoot,
        accumulator::{NonInclusionAccumulator, Window},
    },
    parameters::EXCLUSION_TILES,
    relations::{Chain, Mock, RelationError, ensure, state_transition::Account},
};

/// One Exclude step's witness: the ledger `ℓ` the anchor moves to, how it
/// sits against the account's ledger state, and the tiles, oldest first,
/// opened under `ℓ`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exclusion {
    pub to: LedgerRef,
    pub chain: Chain,
    pub tiles: [HistoricalNonInclusion; EXCLUSION_TILES],
}

impl Exclusion {
    /// The step to `to` over `tiles`, oldest first, padded to
    /// [`EXCLUSION_TILES`] by repeating the first (see the module docs).
    /// `None` for no tiles or too many.
    pub fn padded(to: LedgerRef, chain: Chain, tiles: &[HistoricalNonInclusion]) -> Option<Self> {
        let pad = EXCLUSION_TILES.checked_sub(tiles.len())?;
        let first = tiles.first()?;
        let mut padded = std::iter::repeat_n(first, pad).chain(tiles).cloned();
        Some(Self {
            to,
            chain,
            tiles: std::array::from_fn(|_| padded.next().expect("three tiles")),
        })
    }
}

/// The check [`Mock`]'s Exclude makes.
pub(crate) fn check(
    state: &Account,
    claimed: &AccountRecord,
    step: &Exclusion,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    let held = &state.state;
    let newer = step
        .chain
        .newer(&held.ledger_state, &step.to)
        .ok_or(RelationError::Violated(
            "exclusion ledger is not on the account's chain",
        ))?;
    let root = StateRoot::of(&step.to).digest();
    let b = u64::from(prover.uniqueness_window);
    let mut previous = held.anchor.n.checked_sub(1).ok_or(RelationError::Violated(
        "the account's anchor holds no block",
    ))?;
    for tile in &step.tiles {
        ensure(
            tile.block.verify(&root),
            "exclusion tile does not open under the exclusion ledger",
        )?;
        ensure(
            Window::verify_non_inclusion(&tile.block.smt_root, &held.nf_cur, &tile.smt_proof),
            "exclusion tile does not show the nullifier absent",
        )?;
        let gap = tile
            .block
            .ordinal
            .checked_sub(previous)
            .ok_or(RelationError::Violated(
                "exclusion tiles do not move forward",
            ))?;
        ensure(
            gap <= b,
            "exclusion tiles leave a gap of more than B blocks",
        )?;
        previous = tile.block.ordinal;
    }
    ensure(
        step.to.n.checked_sub(1) == Some(previous),
        "the last exclusion tile is not the exclusion ledger's newest block",
    )?;
    let mut expected = held.clone();
    expected.exclude(step.to, newer);
    ensure(
        *claimed == expected,
        "claimed state does not match the exclusion",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::ledger::accumulator::{AppendOnlyAccumulator, HistoryExtension};
    use crate::relations::AccountProver;
    use crate::testing::{SEED, bundle, genesis_account_at, ledger_ref, sigil, sigil_anchored};
    use crate::vrpc::{FullVrpc, VrpcConfig};

    /// A window of 4 blocks, so a few blocks make a dormant span.
    const B: u32 = 4;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    fn vrpc(blocks: u32) -> FullVrpc {
        let mut vrpc = FullVrpc::new_for_testing(VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: B,
            retention: 64,
        });
        for height in 1..=blocks {
            let tip = vrpc.non_inclusion(Nullifier::RESERVED).root;
            let filler = sigil_anchored(u128::from(height) + 100, tip);
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
        vrpc
    }

    /// The ledger after `n` blocks of `vrpc`, the genesis leaf counted.
    fn at(vrpc: &FullVrpc, n: u64) -> LedgerRef {
        let root = StateRoot(
            vrpc.ledger()
                .lock()
                .unwrap()
                .window()
                .history()
                .get_root_as_of(n)
                .unwrap(),
        );
        ledger_ref(vrpc, &root)
    }

    /// The tile of block `ordinal` for `nullifier`, opened under `to`: one
    /// of the range's, which sit at the ordinals `≡ B − 1 (mod B)` and at
    /// `to`'s newest block.
    fn tile(
        vrpc: &FullVrpc,
        nullifier: Nullifier,
        ordinal: u64,
        to: &LedgerRef,
    ) -> HistoricalNonInclusion {
        vrpc.range_non_inclusion_as_of(nullifier, &StateRoot::genesis(), &StateRoot::of(to))
            .expect("within retention")
            .range
            .tiles
            .into_iter()
            .find(|tile| tile.block.ordinal == ordinal)
            .expect("a tile at that ordinal")
    }

    /// An account at `ledger` whose current nullifier is `key`'s, with a
    /// stub proof under the test window.
    fn account_at(ledger: LedgerRef, key: Nullifier) -> Account {
        let (_, mut account) = genesis_account_at(crate::resource::id::IDSeed([8; 32]), ledger);
        account.state.nf_cur = key.digest();
        Account::from_transition(
            account.state,
            account.blind,
            super::super::RelationProof::Genesis,
            B,
        )
    }

    /// The key the tests exclude: never published.
    fn key() -> Nullifier {
        sigil(7).nullifier()
    }

    fn step(
        vrpc: &FullVrpc,
        key: Nullifier,
        ordinals: [u64; 3],
        to: LedgerRef,
        chain: Chain,
    ) -> Exclusion {
        Exclusion {
            to,
            chain,
            tiles: ordinals.map(|ordinal| tile(vrpc, key, ordinal, &to)),
        }
    }

    fn extends(vrpc: &FullVrpc, from: &LedgerRef, to: &LedgerRef) -> Chain {
        Chain::Extends(
            vrpc.root_consistency_between(&StateRoot::of(from), &StateRoot::of(to))
                .expect("a prefix")
                .proof,
        )
    }

    fn claimed(state: &AccountRecord, step: &Exclusion) -> AccountRecord {
        let mut claimed = state.clone();
        let newer = step.chain.newer(&state.ledger_state, &step.to).unwrap();
        claimed.exclude(step.to, newer);
        claimed
    }

    /// A step pads its tiles by repeating the first, and takes one to three;
    /// a tile names the ledger it is the newest block of from its opening
    /// under a later one.
    #[test]
    fn a_step_pads_its_tiles_and_a_tile_names_its_ledger() {
        let vrpc = vrpc(12);
        let to = at(&vrpc, 13);
        let tiles = [3, 7, 11, 12].map(|ordinal| tile(&vrpc, key(), ordinal, &to));
        let chain = Chain::Extends(HistoryExtension::default());
        let padded = Exclusion::padded(to, chain.clone(), &tiles[3..]).unwrap();
        assert_eq!(
            padded.tiles,
            [tiles[3].clone(), tiles[3].clone(), tiles[3].clone()]
        );
        let padded = Exclusion::padded(to, chain.clone(), &tiles[1..3]).unwrap();
        assert_eq!(
            padded.tiles,
            [tiles[1].clone(), tiles[1].clone(), tiles[2].clone()]
        );
        assert_eq!(Exclusion::padded(to, chain.clone(), &[]), None);
        assert_eq!(Exclusion::padded(to, chain, &tiles), None);
        // Block 7's opening under the tip names the ledger after it.
        assert_eq!(tiles[1].block.ledger(), at(&vrpc, 8));
        assert_eq!(tiles[3].block.ledger(), to);
    }

    /// A dormant account catches up over 12 blocks in two steps, and an
    /// account a step behind its ledger state moves its anchor within it.
    #[test]
    fn a_dormant_account_catches_up_in_steps() {
        let vrpc = vrpc(12);
        let account = account_at(LedgerRef::genesis(), key());
        let genesis = account.state.ledger_state;
        let middle = at(&vrpc, 9);
        let first = step(
            &vrpc,
            key(),
            [3, 7, 8],
            middle,
            extends(&vrpc, &genesis, &middle),
        );
        let moved = MOCK
            .exclude(
                account.clone(),
                claimed(&account.state, &first),
                &first,
                SEED,
            )
            .unwrap();
        assert_eq!(
            (moved.state.anchor, moved.state.ledger_state),
            (middle, middle)
        );

        // A repeated tile pads a step that needs two.
        let tip = at(&vrpc, 13);
        let second = step(
            &vrpc,
            key(),
            [11, 11, 12],
            tip,
            extends(&vrpc, &middle, &tip),
        );
        let caught_up = MOCK
            .exclude(moved.clone(), claimed(&moved.state, &second), &second, SEED)
            .unwrap();
        assert_eq!(caught_up.state.anchor, tip);
        assert_eq!(caught_up.state.ledger_state, tip);

        let mut ahead = account.clone();
        ahead.state.ledger_state = tip;
        crate::testing::refresh_account_stub(&mut ahead);
        let within = Exclusion {
            chain: Chain::Within(
                vrpc.root_consistency_between(&StateRoot::of(&middle), &StateRoot::of(&tip))
                    .unwrap()
                    .proof,
            ),
            ..first
        };
        let moved = MOCK
            .exclude(ahead.clone(), claimed(&ahead.state, &within), &within, SEED)
            .unwrap();
        assert_eq!(
            (moved.state.anchor, moved.state.ledger_state),
            (middle, tip)
        );
    }

    /// The first tile may sit a whole window after the anchor: the anchor's
    /// own block needs no cover.
    #[test]
    fn the_first_tile_may_sit_a_window_after_the_anchor() {
        let vrpc = vrpc(12);
        let anchor = at(&vrpc, 4);
        let account = account_at(anchor, key());
        let middle = at(&vrpc, 9);
        let step = step(
            &vrpc,
            key(),
            [7, 7, 8],
            middle,
            extends(&vrpc, &anchor, &middle),
        );
        assert_eq!(step.tiles[0].block.ordinal, anchor.n - 1 + u64::from(B));
        MOCK.exclude(account.clone(), claimed(&account.state, &step), &step, SEED)
            .unwrap();
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let vrpc = vrpc(12);
        let account = account_at(LedgerRef::genesis(), key());
        let genesis = account.state.ledger_state;
        let middle = at(&vrpc, 9);
        let chain = extends(&vrpc, &genesis, &middle);
        let good = step(&vrpc, key(), [3, 7, 8], middle, chain.clone());
        let refused = |account: &Account, step: &Exclusion, claimed: &AccountRecord| {
            MOCK.exclude(account.clone(), claimed.clone(), step, SEED)
                .map(|_| ())
                .unwrap_err()
        };
        let violated = RelationError::Violated;
        let claim = claimed(&account.state, &good);

        let mut stale = account.clone();
        stale.state.nf_next = [1; 32];
        assert_eq!(
            refused(&stale, &good, &claim),
            violated("account validity proof does not verify")
        );
        let unchained = Exclusion {
            chain: Chain::Extends(HistoryExtension::default()),
            ..good.clone()
        };
        assert_eq!(
            refused(&account, &unchained, &claim),
            violated("exclusion ledger is not on the account's chain")
        );
        let mut elsewhere = good.clone();
        elsewhere.tiles[0] = tile(&vrpc, key(), 3, &at(&vrpc, 13));
        assert_eq!(
            refused(&account, &elsewhere, &claim),
            violated("exclusion tile does not open under the exclusion ledger")
        );
        // A key published at ordinal 6, inside the window of the tile at 7.
        let spent = sigil(106).nullifier();
        let published = account_at(LedgerRef::genesis(), spent);
        assert_eq!(
            refused(
                &published,
                &step(&vrpc, spent, [3, 7, 8], middle, chain.clone()),
                &claimed(&published.state, &good)
            ),
            violated("exclusion tile does not show the nullifier absent")
        );
        assert_eq!(
            refused(
                &account,
                &step(&vrpc, key(), [3, 7, 3], middle, chain.clone()),
                &claim
            ),
            violated("exclusion tiles do not move forward")
        );
        // A first tile more than a window after the anchor, and a later gap
        // of more than a window.
        assert_eq!(
            refused(
                &account,
                &step(&vrpc, key(), [7, 7, 8], middle, chain.clone()),
                &claim
            ),
            violated("exclusion tiles leave a gap of more than B blocks")
        );
        assert_eq!(
            refused(
                &account,
                &step(&vrpc, key(), [3, 8, 8], middle, chain.clone()),
                &claim
            ),
            violated("exclusion tiles leave a gap of more than B blocks")
        );
        assert_eq!(
            refused(
                &account,
                &step(&vrpc, key(), [3, 7, 7], middle, chain),
                &claim
            ),
            violated("the last exclusion tile is not the exclusion ledger's newest block")
        );
        let mut unmoved = claim.clone();
        unmoved.anchor = genesis;
        assert_eq!(
            refused(&account, &good, &unmoved),
            violated("claimed state does not match the exclusion")
        );
    }
}
