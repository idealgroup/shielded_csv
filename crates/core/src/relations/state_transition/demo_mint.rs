//! Unbacked demo credit. This is a stub-only relation outside the protocol's
//! account transition graph.

use crate::{
    account::AccountState,
    claim::sigil::AccountStateCommitment,
    ledger::StateRoot,
    relations::{RelationError, ensure},
    resource::value::Value,
};

use super::{Account, RelationProof};

/// Marker for demo issuance. A production PCD verifier must refuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DemoMintProof;

impl DemoMintProof {
    pub(super) fn verify(
        &self,
        _commitment: AccountStateCommitment,
        _ledger_state: StateRoot,
    ) -> bool {
        true
    }
}

/// Re-attest the account after its existing unbacked demo credit, binding the
/// resulting balance to a new statement tagged as demo issuance.
pub fn demo_mint(
    account: Account,
    claimed: AccountState,
    amount: Value,
) -> Result<Account, RelationError> {
    ensure(account.verify(), "account validity proof does not verify")?;
    let mut expected = account.state;
    expected
        .mint(amount)
        .map_err(|_| RelationError::Violated("demo mint balance out of range"))?;
    ensure(
        claimed == expected,
        "claimed state does not match the demo mint credit",
    )?;

    Ok(Account::from_transition(
        claimed,
        account.blind,
        RelationProof::DemoMint(DemoMintProof),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::id::IDSeed;

    #[test]
    fn binds_only_the_claimed_balance_credit() {
        let (_, account) =
            crate::testing::genesis_account_at(IDSeed([3u8; 32]), StateRoot::genesis());
        let amount = Value(5);
        let mut credited = account.state.clone();
        credited.mint(amount).unwrap();
        let prior_commitment = account.proof.commitment;
        let prior_ledger_state = account.proof.ledger_state;

        let mut changed = credited.clone();
        changed.anchor = StateRoot([7u8; 32]);
        assert_eq!(
            demo_mint(account.clone(), changed, amount).unwrap_err(),
            RelationError::Violated("claimed state does not match the demo mint credit")
        );

        let minted = demo_mint(account, credited, amount).unwrap();
        assert!(minted.verify());
        assert_ne!(minted.proof.commitment, prior_commitment);
        assert_eq!(minted.proof.ledger_state, prior_ledger_state);
        assert!(matches!(minted.proof.relation, RelationProof::DemoMint(_)));
    }
}
