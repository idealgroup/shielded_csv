//! Prepare: the prepare proof `P`, the one proof a sender hands over (MORPS
//! `multi-proof-architecture.md` §1.2, §2.2). It verifies the account's
//! proof and, by its witness, states one of two digests:
//!
//! - **`f = false`** ([`PrepareWitness::Sigil`]): the account is caught up,
//!   `σ.anchor = σ.ledgerState = ℓ`, and its next sigil is
//!   `ξd = H_XI(nf_cur ‖ cm ‖ ℓ)`; the statement is
//!   `prep = H_PREP(ξd ‖ R ‖ N)` over the pending tree it finalises once
//!   published. The anchor is the exclusion endpoint, so the account's
//!   Exclude steps are this sigil's exclusion proof.
//! - **`f = true`** ([`PrepareWitness::Finalised`]): one of the account's
//!   finalisations — any past one — opens in its finalisations tree; the
//!   statement is that finalisation's leaf
//!   `fin = H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.n)`. The publication is already
//!   proven, by the account's Ratchet, so no sigil or publication proof is
//!   read. Old coins are re-delivered this way.
//!
//! The statement's kind tells the two apart, so a consumer that reads one
//! refuses the other: [`Ratchet`](super::state_transition::ratchet) takes a
//! prepared sigil only, a coin either. The prepare proof is not a
//! transition: it produces no account state. Its public input is the
//! statement's one digest; the prover's consensus window `B` is carried
//! beside it.

use serde::{Deserialize, Serialize};

use crate::{
    account::Finalisation,
    claim::{
        coin::PendingRoot,
        sigil::{AccountStateCommitment, sigil_digest},
    },
    hash::{Digest, hash, kind},
    ledger::{
        LedgerRef,
        accumulator::{
            AppendOnlyAccumulator, FinalisationOpening, Finalisations, InclusionAccumulator,
        },
    },
    relations::{AccountProver, Mock, RelationError, ensure, state_transition::Account},
};

/// What a prepare proof states: the preimage of its one public digest
/// ([`Self::digest`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrepareStatement {
    /// `f = false`: the sigil `(nf, commitment, anchor)` and the pending
    /// tree it finalises.
    Sigil {
        nf: Digest,
        commitment: AccountStateCommitment,
        anchor: LedgerRef,
        pending: PendingRoot,
    },
    /// `f = true`: a finalisation of the account's.
    Finalised(Finalisation),
}

impl PrepareStatement {
    /// The proof's public digest: `prep = H_PREP(ξd ‖ R ‖ N)` or the
    /// finalisation's leaf. **Protocol format.**
    pub fn digest(&self) -> Digest {
        match self {
            Self::Sigil { pending, .. } => hash(
                kind::PREP,
                &[
                    &self.sigil_digest().expect("a sigil"),
                    &pending.root,
                    &pending.n.to_le_bytes(),
                ],
            ),
            Self::Finalised(finalisation) => finalisation.leaf(),
        }
    }

    /// The sigil digest `ξd` of a prepared sigil; `None` for a finalisation.
    pub fn sigil_digest(&self) -> Option<Digest> {
        match self {
            Self::Sigil {
                nf,
                commitment,
                anchor,
                ..
            } => Some(sigil_digest(nf, commitment, anchor)),
            Self::Finalised(_) => None,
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
    /// `f = false`: the caught-up account's next sigil.
    Sigil,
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
        PrepareWitness::Sigil => {
            ensure(
                state.anchor == state.ledger_state,
                "account is not caught up: σ.anchor is not σ.ledgerState",
            )?;
            Ok(PrepareStatement::Sigil {
                nf: state.nf_cur,
                commitment: account.proof.commitment,
                anchor: state.anchor,
                pending: state.pending_root(),
            })
        }
        PrepareWitness::Finalised {
            finalisation,
            opening,
        } => {
            ensure(
                Finalisations::verify_inclusion(
                    &Finalisations::frontier_root(&state.finalisations),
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
    use crate::testing::{MOCK, SEED, genesis_account, refresh_account_stub};

    /// A caught-up account prepares its sigil; the statement names the
    /// account's commitment, key and anchor, and its pending tree.
    #[test]
    fn a_caught_up_account_prepares_its_sigil() {
        let account = genesis_account();
        let prepared = MOCK
            .prepare(&account, &PrepareWitness::Sigil, SEED)
            .unwrap();
        assert!(MOCK.verify_prepared(&prepared));
        assert_eq!(
            prepared.statement,
            PrepareStatement::Sigil {
                nf: account.state.nf_cur,
                commitment: account.proof.commitment,
                anchor: account.state.anchor,
                pending: account.state.pending_root(),
            }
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
            state.ratchet([n as u8; 32], publication(n)).unwrap();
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
            MOCK.prepare(&stale, &PrepareWitness::Sigil, SEED)
                .unwrap_err(),
            violated("account validity proof does not verify")
        );
        let mut behind = account.clone();
        behind.state.ledger_state.n += 1;
        refresh_account_stub(&mut behind);
        assert_eq!(
            MOCK.prepare(&behind, &PrepareWitness::Sigil, SEED)
                .unwrap_err(),
            violated("account is not caught up: σ.anchor is not σ.ledgerState")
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
