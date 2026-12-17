//! Disprove (`docs/shielded-csv-sigil-mac.md` §6.3): extend the head `q`
//! the account has disproved through, one block at a time, through the
//! segment `x`. It opens the current key slot's MAC key `K`.
//!
//! [`AccountProver::disprove`](crate::relations::AccountProver::disprove)
//! checks that `claimed` is `state` with the head, segment and mode a step
//! folds them to ([`Disproof::fold`]):
//!
//! 1. the account proof verifies and opens to `state`;
//! 2. `K` opens the current key slot's commitment `C`;
//! 3. the segment starts at `x`, read as `0` at mode `none`;
//! 4. `own`, if present: requires mode `none`; `d = H_XI(nf_cur ‖ core ‖
//!    a)` over the account's core and the witness's sigil anchor `a`,
//!    `t = H_TAG(d ‖ K)`; `x := H_ENT(d ‖ t ‖ rest)`; mode `:= own`;
//! 5. then each of at most [`DISPROVE_ENTRIES`] slots, in order: an entry
//!    requires `t_j ≠ H_TAG(d_j ‖ K)`, `x := H_ENT(d_j ‖ t_j ‖ x)`, and
//!    mode `none` becomes `partial`; an end of block at ordinal `n`
//!    requires mode not `own`, `q := H_OCC(q ‖ x ‖ n)`, `x := 0`, mode
//!    `:= none`.
//!
//! Within a block the entries come last accepted first, as consensus
//! hashed them. The anchor, the ledger state and the core are carried. No
//! tree path is opened: a `q` or `x` built from entries not on chain
//! matches no head.

use serde::{Deserialize, Serialize};

use crate::{
    account::{AccountRecord, Mode},
    claim::sigil::{
        AccountStateCommitment,
        list::{Entry, key_commit, link, tag},
        sigil_digest,
    },
    hash::{Digest, ZERO_DIGEST},
    ledger::LedgerRef,
    parameters::DISPROVE_ENTRIES,
    relations::{Mock, RelationError, ensure, state_transition::Account},
};

/// The account's own published sigil, which a step starts its block's
/// segment at: its sigil anchor, which with the account's nullifier and
/// core gives its digest, and the segment `rest` after it in its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Own {
    pub sigil_anchor: LedgerRef,
    pub rest: Digest,
}

/// One slot of a step: an entry to fold, the end of a block at its
/// ordinal, both or neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fold {
    pub entry: Option<Entry>,
    pub end: Option<u64>,
}

/// One Disprove step's witness: the MAC key `k`, the account's own sigil
/// if the step starts its block's segment, and the slots in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disproof {
    pub k: Digest,
    pub own: Option<Own>,
    pub slots: Vec<Fold>,
}

impl Disproof {
    /// The head, segment and mode this step folds `record`, its core under
    /// `blind`, to: steps 2–5 of the module docs, the first rule broken
    /// refused.
    pub fn fold(
        &self,
        record: &AccountRecord,
        blind: u128,
    ) -> Result<(Digest, Digest, Mode), RelationError> {
        ensure(
            key_commit(&self.k) == record.c_cur,
            "MAC key does not open the current key slot's commitment",
        )?;
        ensure(
            self.slots.len() <= DISPROVE_ENTRIES,
            "a disprove step holds more than its slots",
        )?;
        let (mut q, mut x, mut mode) = (record.q, record.segment(), record.mode);
        if let Some(own) = &self.own {
            ensure(mode == Mode::None, "own sigil taken in a block in progress")?;
            let core = AccountStateCommitment(record.core(blind));
            let d = sigil_digest(&record.nf_cur, &core, &own.sigil_anchor);
            x = Entry {
                d,
                t: tag(&d, &self.k),
            }
            .over(&own.rest);
            mode = Mode::Own;
        }
        for fold in &self.slots {
            if let Some(entry) = &fold.entry {
                ensure(
                    entry.t != tag(&entry.d, &self.k),
                    "a disproved entry's tag is valid",
                )?;
                x = entry.over(&x);
                if mode == Mode::None {
                    mode = Mode::Partial;
                }
            }
            if let Some(n) = fold.end {
                ensure(mode != Mode::Own, "own segment linked into the head")?;
                (q, x, mode) = (link(&q, &x, n), ZERO_DIGEST, Mode::None);
            }
        }
        Ok((q, x, mode))
    }
}

/// The check [`Mock`]'s Disprove makes.
pub(crate) fn check(
    state: &Account,
    claimed: &AccountRecord,
    step: &Disproof,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    let (q, x, mode) = step.fold(&state.state, state.blind)?;
    let mut expected = state.state.clone();
    expected.disprove(q, x, mode);
    ensure(
        *claimed == expected,
        "claimed state does not match the disproof",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::list::segment;
    use crate::relations::AccountProver;
    use crate::testing::{MOCK, SEED, genesis_account, genesis_id, refresh_account_stub};

    fn k() -> Digest {
        genesis_id().mac_key(0)
    }

    /// An entry with an invalid tag under [`k`].
    fn spam(i: u8) -> Entry {
        Entry {
            d: [i; 32],
            t: [i ^ 0xff; 16],
        }
    }

    fn step(own: Option<Own>, slots: &[Fold]) -> Disproof {
        Disproof {
            k: k(),
            own,
            slots: slots.to_vec(),
        }
    }

    fn entry(e: Entry) -> Fold {
        Fold {
            entry: Some(e),
            end: None,
        }
    }

    fn end(n: u64) -> Fold {
        Fold {
            entry: None,
            end: Some(n),
        }
    }

    fn claim(account: &Account, step: &Disproof) -> AccountRecord {
        let (q, x, mode) = step.fold(&account.state, account.blind).unwrap();
        let mut claimed = account.state.clone();
        claimed.disprove(q, x, mode);
        claimed
    }

    fn disprove(account: &Account, step: &Disproof) -> Result<Account, RelationError> {
        MOCK.disprove(account.clone(), claim(account, step), step, SEED)
    }

    /// A block of spam folds into the head as consensus links it, in one
    /// step or over two that stop inside the block; the account's own block
    /// starts at its sigil, takes the entries ahead of it and stays `own`.
    #[test]
    fn folds_spam_into_the_head_and_its_own_block_into_the_segment() {
        let account = genesis_account();
        let (a, b, c) = (spam(1), spam(2), spam(3));
        // Block 4 accepted a, b; block 6 accepted c.
        let head = link(&link(&ZERO_DIGEST, &segment(&[a, b]), 4), &segment(&[c]), 6);

        let whole = step(
            None,
            &[
                entry(b),
                Fold {
                    entry: Some(a),
                    end: Some(4),
                },
                entry(c),
                end(6),
            ],
        );
        let folded = disprove(&account, &whole).unwrap();
        assert!(folded.verify(&MOCK));
        assert_eq!(
            (folded.state.q, folded.state.x, folded.state.mode),
            (head, ZERO_DIGEST, Mode::None)
        );
        assert_eq!(
            folded.state.core(folded.blind),
            account.state.core(account.blind)
        );

        let first = disprove(&account, &step(None, &[entry(b)])).unwrap();
        assert_eq!(first.state.mode, Mode::Partial);
        let second = disprove(&first, &step(None, &[entry(a), end(4), entry(c), end(6)])).unwrap();
        assert_eq!(second.state.q, head);

        // Our sigil landed third in block 8, behind a and b.
        let anchor = account.state.anchor;
        let core = AccountStateCommitment(account.state.core(account.blind));
        let d = sigil_digest(&account.state.nf_cur, &core, &anchor);
        let ours = Entry {
            d,
            t: tag(&d, &k()),
        };
        let rest = segment(&[spam(9)]);
        let own = Own {
            sigil_anchor: anchor,
            rest,
        };
        let mine = disprove(&account, &step(Some(own), &[entry(b), entry(a)])).unwrap();
        assert_eq!(
            (mine.state.x, mine.state.mode),
            (segment(&[a, b, ours, spam(9)]), Mode::Own)
        );
        // The x it carries at mode none is read as zero.
        let mut stale = account.clone();
        stale.state.x = [7; 32];
        refresh_account_stub(&mut stale);
        let restarted = disprove(&stale, &step(None, &[entry(c), end(6)])).unwrap();
        assert_eq!(restarted.state.q, link(&ZERO_DIGEST, &segment(&[c]), 6));
    }

    /// Each rule refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let account = genesis_account();
        let violated = RelationError::Violated;
        let refused = |account: &Account, step: &Disproof| {
            step.fold(&account.state, account.blind).unwrap_err()
        };
        let own = Own {
            sigil_anchor: account.state.anchor,
            rest: ZERO_DIGEST,
        };

        let mut stale = account.clone();
        stale.state.x = [1; 32];
        let good = step(None, &[entry(spam(1))]);
        assert_eq!(
            MOCK.disprove(stale, claim(&account, &good), &good, SEED)
                .map(|_| ())
                .unwrap_err(),
            violated("account validity proof does not verify")
        );
        let mut other_key = good.clone();
        other_key.k = genesis_id().mac_key(1);
        assert_eq!(
            refused(&account, &other_key),
            violated("MAC key does not open the current key slot's commitment")
        );
        assert_eq!(
            refused(
                &account,
                &step(None, &[Fold::default(); DISPROVE_ENTRIES + 1])
            ),
            violated("a disprove step holds more than its slots")
        );
        // A valid sigil counted as disproved.
        let d = [5; 32];
        let valid = Entry {
            d,
            t: tag(&d, &k()),
        };
        assert_eq!(
            refused(&account, &step(None, &[entry(valid)])),
            violated("a disproved entry's tag is valid")
        );
        // An own segment ended into the head, in the step that starts it or
        // a later one.
        assert_eq!(
            refused(&account, &step(Some(own), &[end(4)])),
            violated("own segment linked into the head")
        );
        let mine = disprove(&account, &step(Some(own), &[])).unwrap();
        assert_eq!(
            refused(&mine, &step(None, &[entry(spam(1)), end(4)])),
            violated("own segment linked into the head")
        );
        // A second own, and an own inside a block in progress.
        assert_eq!(
            refused(&mine, &step(Some(own), &[])),
            violated("own sigil taken in a block in progress")
        );
        let partial = disprove(&account, &step(None, &[entry(spam(1))])).unwrap();
        assert_eq!(
            refused(&partial, &step(Some(own), &[])),
            violated("own sigil taken in a block in progress")
        );
        let mut unfolded = claim(&account, &good);
        unfolded.mode = Mode::None;
        assert_eq!(
            MOCK.disprove(account.clone(), unfolded, &good, SEED)
                .map(|_| ())
                .unwrap_err(),
            violated("claimed state does not match the disproof")
        );
    }
}
