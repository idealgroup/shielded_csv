//! Prepare: the prepare proof `P`, the one proof a sender hands over
//! (`docs/shielded-csv-sigil-mac.md` §6.4). It verifies the account's
//! proof and, by its witness, states one of two digests:
//!
//! - **`f = false`** ([`PrepareWitness::Sigil`]): the account is caught up,
//!   `σ.anchor = σ.ledgerState`; the MAC key `K` opens the current key
//!   slot's commitment `C`; its sigil is `d = H_XI(nf_cur ‖ core ‖ a)` over
//!   the account's core and a sigil anchor `a` the wallet picks, tagged
//!   `t = H_TAG(d ‖ K)`; the statement is
//!   `prep = H_PREP(H_AUTH(d ‖ t) ‖ R ‖ N ‖ excl ‖ form)` over the pending
//!   tree it finalises once published, the account's excluded point and
//!   the form, `within` exactly when the account's mode is `own` (§3.3).
//! - **`f = true`** ([`PrepareWitness::Finalised`]): one of the account's
//!   finalisations — any past one — opens in its finalisations tree; the
//!   statement is that finalisation's leaf
//!   `fin = H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.n)`. The publication is already
//!   proven, by the account's Ratchet, so no sigil or landing is read. Old
//!   coins are re-delivered this way.
//!
//! The statement's kind tells the two apart, so a consumer that reads one
//! refuses the other: [`Ratchet`](super::state_transition::ratchet) takes a
//! prepared sigil only, a coin either. The prepare proof is not a
//! transition: it produces no account state. Its public input is the
//! statement's one digest; the prover's consensus window `B` is carried
//! beside it.

use serde::{Deserialize, Serialize};

use crate::{
    account::{ExcludedPoint, Finalisation, Mode},
    claim::{
        coin::PendingRoot,
        sigil::{
            AccountStateCommitment,
            list::{Entry, key_commit, tag},
            sigil_digest,
        },
    },
    hash::{Digest, hash, kind},
    ledger::{
        LedgerRef,
        accumulator::{FinalisationOpening, Finalisations, InclusionAccumulator},
    },
    relations::{AccountProver, Mock, RelationError, ensure, state_transition::Account},
};

/// Where a prepared sigil stands in its block (`docs/shielded-csv-sigil-mac.md`
/// §3.3): the `H_PREP` form byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Form {
    /// The sigil is the first entry of its block.
    First = 0,
    /// Entries are ahead of it in its block, and the excluded point's `x` is
    /// the block's whole segment.
    Within = 1,
}

/// What a prepare proof states: the preimage of its one public digest
/// ([`Self::digest`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    clippy::large_enum_variant,
    reason = "a statement is a few hundred bytes, copied as a value"
)]
pub enum PrepareStatement {
    /// `f = false`: the sigil `entry` (its digest opened to `nf`, `core` and
    /// `sigil_anchor`), the pending tree it finalises, the account's
    /// excluded point and the form.
    Sigil {
        entry: Entry,
        nf: Digest,
        core: Digest,
        sigil_anchor: LedgerRef,
        excluded: ExcludedPoint,
        pending: PendingRoot,
        form: Form,
    },
    /// `f = true`: a finalisation of the account's.
    Finalised(Finalisation),
}

impl PrepareStatement {
    /// The proof's public digest:
    /// `prep = H_PREP(auth ‖ R ‖ N ‖ excl ‖ form)`, bytes 0–31, 32–63,
    /// 64–71, 72–103, 104, or the finalisation's leaf. **Protocol format.**
    pub fn digest(&self) -> Digest {
        match self {
            Self::Sigil {
                entry,
                excluded,
                pending,
                form,
                ..
            } => hash(
                kind::PREP,
                &[
                    &entry.auth(),
                    &pending.root,
                    &pending.n.to_le_bytes(),
                    &excluded.digest(),
                    &[*form as u8],
                ],
            ),
            Self::Finalised(finalisation) => finalisation.leaf(),
        }
    }

    /// The pending tree the statement's coins open under.
    pub fn pending(&self) -> PendingRoot {
        match self {
            Self::Sigil { pending, .. } => *pending,
            Self::Finalised(finalisation) => finalisation.pending,
        }
    }
}

/// A prepare proof: its statement, the consensus window it was checked
/// under, and the prover's proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Prepared<P: AccountProver = Mock> {
    pub statement: PrepareStatement,
    pub uniqueness_window: u32,
    pub proof: P::PrepareProof,
}

/// The prepare proof's witness beside the account: its bit `f`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrepareWitness {
    /// `f = false`: the caught-up account's sigil at `sigil_anchor`, a free
    /// witness read by consensus alone, and the MAC key `k` the current key
    /// slot commits to.
    Sigil { sigil_anchor: LedgerRef, k: Digest },
    /// `f = true`: one of the account's finalisations and its opening in
    /// the finalisations tree.
    Finalised {
        finalisation: Finalisation,
        opening: FinalisationOpening,
    },
}

/// [`Mock`]'s prepare proof: the stub, holding the digest it states, so a
/// statement changed after proving is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareProof(pub Digest);

/// The check [`Mock`]'s prepare makes, and the statement it proves.
pub(crate) fn check(
    account: &Account,
    witness: &PrepareWitness,
    prover: &Mock,
) -> Result<PrepareStatement, RelationError> {
    ensure(
        account.verify(prover),
        "account validity proof does not verify",
    )?;
    let state = &account.state;
    match witness {
        PrepareWitness::Sigil { sigil_anchor, k } => {
            ensure(
                state.anchor == state.ledger_state,
                "account is not caught up: σ.anchor is not σ.ledgerState",
            )?;
            ensure(
                key_commit(k) == state.c_cur,
                "MAC key does not open the current key slot's commitment",
            )?;
            let core = state.core(account.blind);
            let d = sigil_digest(&state.nf_cur, &AccountStateCommitment(core), sigil_anchor);
            Ok(PrepareStatement::Sigil {
                entry: Entry { d, t: tag(&d, k) },
                nf: state.nf_cur,
                core,
                sigil_anchor: *sigil_anchor,
                excluded: state.excluded(),
                pending: state.pending_root(),
                form: match state.mode {
                    Mode::Own => Form::Within,
                    Mode::None | Mode::Partial => Form::First,
                },
            })
        }
        PrepareWitness::Finalised {
            finalisation,
            opening,
        } => {
            ensure(
                Finalisations::verify_inclusion(
                    &state.finalisations.root(),
                    &finalisation.leaf(),
                    opening,
                ),
                "finalisation is not in the account's finalisations",
            )?;
            Ok(PrepareStatement::Finalised(*finalisation))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parameters::SEND_SLOTS;
    use crate::testing::{MOCK, SEED, genesis_account, genesis_id, refresh_account_stub};

    /// The genesis account's sigil witness at its own anchor.
    fn sigil() -> PrepareWitness {
        let account = genesis_account();
        PrepareWitness::Sigil {
            sigil_anchor: account.state.anchor,
            k: genesis_id().mac_key(0),
        }
    }

    /// A caught-up account prepares its sigil; the statement names the
    /// account's key slot, core and excluded point, its pending tree, and
    /// the form its mode gives.
    #[test]
    fn a_caught_up_account_prepares_its_sigil() {
        let account = genesis_account();
        let prepared = MOCK.prepare(&account, &sigil(), SEED).unwrap();
        assert!(MOCK.verify_prepared(&prepared));
        let core = account.state.core(account.blind);
        let d = sigil_digest(
            &account.state.nf_cur,
            &AccountStateCommitment(core),
            &account.state.anchor,
        );
        let k = genesis_id().mac_key(0);
        let statement = PrepareStatement::Sigil {
            entry: Entry { d, t: tag(&d, &k) },
            nf: account.state.nf_cur,
            core,
            sigil_anchor: account.state.anchor,
            excluded: account.state.excluded(),
            pending: account.state.pending_root(),
            form: Form::First,
        };
        assert_eq!(prepared.statement, statement);
        assert_eq!(
            statement.digest(),
            hash(
                kind::PREP,
                &[
                    &hash(kind::AUTH, &[&d, &tag(&d, &k)]),
                    &account.state.pending_root().root,
                    &0u64.to_le_bytes(),
                    &account.state.excl(),
                    &[0],
                ]
            )
        );
        // A statement changed after proving, or another window, is refused.
        let mut changed = prepared.clone();
        if let PrepareStatement::Sigil { pending, .. } = &mut changed.statement {
            pending.n += SEND_SLOTS as u64;
        }
        assert!(!MOCK.verify_prepared(&changed));
        let mut window = prepared;
        window.uniqueness_window += 1;
        assert!(!MOCK.verify_prepared(&window));

        // At mode own the form is `within`, and the statement carries the
        // segment; at partial it is `first`.
        for (mode, form) in [(Mode::Own, Form::Within), (Mode::Partial, Form::First)] {
            let mut moded = account.clone();
            moded.state.disprove([1; 32], [2; 32], mode);
            refresh_account_stub(&mut moded);
            let PrepareStatement::Sigil {
                form: got,
                excluded,
                ..
            } = MOCK.prepare(&moded, &sigil(), SEED).unwrap().statement
            else {
                unreachable!()
            };
            assert_eq!((got, excluded.x), (form, [2; 32]));
        }
    }

    /// Any finalisation the account holds re-proves its batch, the latest or
    /// an earlier one.
    #[test]
    fn any_past_finalisation_is_prepared() {
        let mut state = crate::account::AccountState::new(
            genesis_account().state,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let publication = |n| LedgerRef {
            root: [n as u8; 32],
            n,
        };
        for n in [2, 3] {
            state
                .ratchet(([n as u8; 32], [1; 32]), [n as u8; 32], publication(n))
                .unwrap();
        }
        let mut account = genesis_account();
        account.state = state.record().clone();
        refresh_account_stub(&mut account);
        for index in 0..2 {
            let finalisation = state.finalisations()[index];
            let witness = PrepareWitness::Finalised {
                finalisation,
                opening: state.finalisation_opening(index as u64).unwrap(),
            };
            let prepared = MOCK.prepare(&account, &witness, SEED).unwrap();
            assert!(MOCK.verify_prepared(&prepared));
            assert_eq!(
                prepared.statement,
                PrepareStatement::Finalised(finalisation)
            );
            assert_eq!(prepared.statement.digest(), finalisation.leaf());
        }
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let violated = RelationError::Violated;
        let account = genesis_account();
        let mut stale = account.clone();
        stale.state.balance = crate::resource::value::Value(1);
        assert_eq!(
            MOCK.prepare(&stale, &sigil(), SEED).unwrap_err(),
            violated("account validity proof does not verify")
        );
        let mut behind = account.clone();
        behind.state.ledger_state.n += 1;
        refresh_account_stub(&mut behind);
        assert_eq!(
            MOCK.prepare(&behind, &sigil(), SEED).unwrap_err(),
            violated("account is not caught up: σ.anchor is not σ.ledgerState")
        );
        // Another index's MAC key.
        let other = PrepareWitness::Sigil {
            sigil_anchor: account.state.anchor,
            k: genesis_id().mac_key(1),
        };
        assert_eq!(
            MOCK.prepare(&account, &other, SEED).unwrap_err(),
            violated("MAC key does not open the current key slot's commitment")
        );
        // A finalisation the account never made.
        let mut state = crate::account::AccountState::new(
            account.state.clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        state.send(&[]).unwrap();
        state
            .ratchet(
                ([2; 32], [2; 32]),
                [2; 32],
                LedgerRef {
                    root: [2; 32],
                    n: 2,
                },
            )
            .unwrap();
        let mut finalised = account.clone();
        finalised.state = state.record().clone();
        refresh_account_stub(&mut finalised);
        let mut forged = state.finalisations()[0];
        forged.published.n += 1;
        let witness = PrepareWitness::Finalised {
            finalisation: forged,
            opening: state.finalisation_opening(0).unwrap(),
        };
        assert_eq!(
            MOCK.prepare(&finalised, &witness, SEED).unwrap_err(),
            violated("finalisation is not in the account's finalisations")
        );
    }
}
