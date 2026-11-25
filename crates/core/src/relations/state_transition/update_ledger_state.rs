//! Update ledgerState: advance the account's local copy of the ledger's MMR
//! accumulator. Can run at any time, including while a coin proof is being
//! assembled.

use crate::{
    account::AccountState,
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
    },
    relations::{RelationError, ensure},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UpdateLedgerStateProof;

impl UpdateLedgerStateProof {
    pub fn verify(
        &self,
        _commitment: crate::claim::sigil::AccountStateCommitment,
        _ledger_state: crate::ledger::StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        uniqueness_window != 0
    }
}

/// The ledger-state advance itself, shared by the relations that move an
/// account's `ledgerState` onto a validator-attested root: this one and
/// [`super::check_advance`]. Returns the root `ledgerState` should end at.
///
/// [`super::incoming_coin`] moves it too, but onto a root carried by a coin
/// rather than attested to the account directly, and checks that one
/// hash-only against the history the account already holds.
///
/// `to == from` is the no-move case: `consistency` must then be the identity
/// ([`MmrConsistencyProof::identity`]), which is what
/// [`MmrAccumulator::verify_consistency`] accepts between equal roots.
///
/// Otherwise `consistency` must be [`MmrAccumulator::verify_consistency`]
/// from `from` to `to`, so the account never moves onto a root that does not
/// contain what it already knew — which is what makes `to` trustworthy
/// without checking a signature over it: it is pinned to history the account
/// already holds, back to the genesis root every account starts from. That
/// the account's anchor lies within `to` follows, since it lay within `from`.
pub(super) fn check_ledger_state_advance(
    from: StateRoot,
    to: StateRoot,
    consistency: &MmrConsistencyProof,
) -> Result<StateRoot, RelationError> {
    if to == from {
        ensure(
            MmrAccumulator::verify_consistency(&to.digest(), &from.digest(), consistency),
            "ledger state does not move, but the consistency proof is not the identity",
        )?;
        return Ok(to);
    }
    ensure(
        MmrAccumulator::verify_consistency(&to.digest(), &from.digest(), consistency),
        "consistency proof does not extend the account's ledger state",
    )?;
    Ok(to)
}

/// Check that `claimed` is `prior` with only `ledgerState` advanced to the
/// root `claimed` itself names — see `check_ledger_state_advance`
/// for the advance itself. With the identity proof and an unchanged root
/// this is the identity transition, accepted as such: the account is
/// re-attested where it stands. Every other field is constrained equal to
/// `prior.state`'s by comparing the whole claimed state against an expected
/// one built by mutating a clone of it.
pub fn update_ledger_state(
    prior: super::Account,
    claimed: AccountState,
    consistency: impl Into<MmrConsistencyProof>,
    uniqueness_window: u32,
) -> Result<super::Account, RelationError> {
    ensure(
        prior.verify(uniqueness_window),
        "prior account validity proof does not verify",
    )?;
    let advanced = check_ledger_state_advance(
        prior.state.ledger_state,
        claimed.ledger_state,
        &consistency.into(),
    )?;

    let mut expected = prior.state;
    expected.update_ledger_state(advanced);
    ensure(
        claimed == expected,
        "claimed state changes a field other than ledgerState",
    )?;

    Ok(super::Account::from_transition(
        claimed,
        prior.blind,
        super::RelationProof::UpdateLedgerState(UpdateLedgerStateProof),
        uniqueness_window,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::{resource::id::IDSeed, vrpc::FullVrpc};

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

    /// A [`FullVrpc`] one nullifier-bearing block in, and an account anchored
    /// at that root, so its next advance proves a real gap.
    fn warm_vrpc_and_prior() -> (FullVrpc, StateRoot, super::super::Account) {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let root_at_from = vrpc.non_inclusion(Nullifier::RESERVED).root;

        let seed = IDSeed([1u8; 32]);
        let (_, prior) = crate::testing::genesis_account_at(seed, root_at_from);
        (vrpc, root_at_from, prior)
    }

    #[test]
    fn advances_ledger_state_once_consistency_checks_out() {
        let (mut vrpc, from, prior) = warm_vrpc_and_prior();
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(2)])]);
        let to = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let consistency = vrpc
            .root_consistency_between(&from, &to)
            .expect("a real gap to prove consistency over");

        let mut claimed = prior.state.clone();
        claimed.ledger_state = to;

        let account = update_ledger_state(prior, claimed.clone(), consistency, B).unwrap();

        assert!(account.proof.verify(B));
        assert_eq!(account.state, claimed);
    }

    /// An account that has never advanced holds the genesis root, and its
    /// first advance chains from it like any other: the genesis leaf is a
    /// real leaf, so a consistency proof from that root verifies.
    #[test]
    fn advances_from_the_genesis_root_by_consistency_proof() {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let root = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &root)
            .expect("a proof from the genesis root");

        let (_, prior) =
            crate::testing::genesis_account_at(IDSeed([2u8; 32]), StateRoot::genesis());
        let mut claimed = prior.state.clone();
        claimed.ledger_state = root;

        let account = update_ledger_state(prior, claimed.clone(), consistency, B).unwrap();

        assert!(account.proof.verify(B));
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, root);
        assert_eq!(account.proof.ledger_state, root);
        assert_eq!(account.proof.commitment, claimed.commit(account.blind));
        // Only the ledger state moves; the anchor stays where genesis put it.
        assert_eq!(account.state.anchor, StateRoot::genesis());
    }

    #[test]
    #[should_panic(expected = "other than ledgerState")]
    fn rejects_a_claimed_state_that_changes_another_field() {
        let (mut vrpc, from, prior) = warm_vrpc_and_prior();
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(2)])]);
        let to = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let consistency = vrpc
            .root_consistency_between(&from, &to)
            .expect("a real gap to prove consistency over");

        let mut claimed = prior.state.clone();
        claimed.ledger_state = to;
        claimed.balance = crate::resource::value::Value(1);

        update_ledger_state(prior, claimed, consistency, B).unwrap();
    }

    /// A target root the proof does not chain to the account's own is
    /// refused, however genuine the proof and root are on their own.
    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_a_root_the_proof_does_not_chain() {
        let (mut vrpc, _from, prior) = warm_vrpc_and_prior();
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(2)])]);
        let mid = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block(3, [crate::testing::bundle(&[crate::testing::sigil(3)])]);
        let to = vrpc.non_inclusion(Nullifier::RESERVED).root;
        // A proof over a different gap than the one claimed.
        let consistency = vrpc
            .root_consistency_between(&mid, &to)
            .expect("a real gap to prove consistency over");

        let mut claimed = prior.state.clone();
        claimed.ledger_state = to;

        update_ledger_state(prior, claimed, consistency, B).unwrap();
    }
}
