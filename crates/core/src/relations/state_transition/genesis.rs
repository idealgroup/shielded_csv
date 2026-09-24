//! Genesis: check that a claimed `(ID, AccountState)` pair is a well-formed
//! genesis account. A genesis state is never published on-chain, so there is
//! no sub-proof to verify here — only the deterministic mapping
//! `(seed, ledgerAccumulator) -> σ` every later relation assumes.
//!
//! Only the account's *shape* is checked here. Everything derived from the
//! ID — `identity` and the genesis `pubkey` — is constrained by
//! [`super::initialise::initialise`], which already holds the `ID` those
//! values come from.

use crate::{
    account::AccountState,
    resource::{id::ID, value::Value},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GenesisProof;

impl GenesisProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Check that `state` is the genesis [`AccountState`] `id` claims:
///
/// - `σ.ledgerState`'s digest is `id`'s bound accumulator, pinning the
///   account to the root its ID names. No validator signature is verified
///   anywhere in this module.
/// - `σ.anchor = σ.ledgerState`: with no finalising sigil to set `anchor`
///   from, it is the bound accumulator — the root the account cannot have
///   existed before, and so a sound start for a lifetime exclusion range,
///   which locates it in history by that root's own newest block.
/// - a blank account: zero balance, no coins.
/// - `nullifierNonce = Some(k)`: a genesis account must have drawn the nonce
///   its first sigil signs with. `k` is random, drawn once at generation, and
///   so has no formula; only its presence is checked here, its value where
///   it is used ([`super::initialise::initialise`]'s `k + e·x = s`).
///
/// `state.nullifier_pubkey` is a random ephemeral key, so nothing constrains
/// it. Neither `identity` nor `pubkey` is constrained here either: both are
/// derived from `id`, and [`super::initialise::initialise`] is where that
/// derivation is checked — `identity` directly, `pubkey` through the genesis
/// key its sigil exposes. `check_advance` carries both forward unchanged, so
/// the account's first spend fixes them for every later state.
///
/// Deferring them costs nothing. An account whose `identity` or `pubkey` does
/// not derive from its `id` can still be constructed here, and can still
/// receive coins — but it cannot initialise, and so can never spend them.
///
/// Genesis is the root of the relation graph — no prior [`super::Account`] to
/// verify — so it returns a fresh one wrapping `state` and its own proof.
pub fn genesis(id: ID, state: AccountState) -> super::Account {
    let ledger_accumulator = id.ledger_accumulator;

    assert!(!state.initialised, "genesis account is already initialised");
    assert_eq!(
        state.ledger_state.digest(),
        ledger_accumulator,
        "σ.ledgerState is not the root id.ledger_accumulator was bound to"
    );
    assert_eq!(
        state.anchor, state.ledger_state,
        "σ.anchor is not the id's bound ledger accumulator"
    );
    assert_eq!(state.balance, Value::default(), "genesis balance != 0");
    assert_eq!(
        state.received,
        crate::claim::coin::CoinAccumulatorRoot::empty(),
        "genesis account has received coins"
    );
    assert_eq!(state.sent_count(), 0, "genesis account has sent coins");
    assert_eq!(
        state.finalised_index, 0,
        "genesis account has finalised coins"
    );
    assert!(
        state.nullifier_nonce.is_some(),
        "genesis account has not drawn its nullifier nonce"
    );

    let proof = super::AccountValidityProof {
        relation: super::RelationProof::Genesis(GenesisProof),
        anchor: state.anchor,
        sent_root: state.sent_root(),
        finalised_index: state.finalised_index,
    };
    super::Account { state, proof }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::ledger::StateRoot;
    use crate::resource::id::IDSeed;

    fn valid_genesis(seed: IDSeed, ledger_state: StateRoot) -> (ID, AccountState) {
        let (id, mut state) = crate::testing::genesis_account_state_at(seed, ledger_state);
        // A well-formed genesis witness has already drawn its nonce.
        state.nullifier_nonce = Some(secp256k1::SecretKey::from_slice(&[9u8; 32]).unwrap());
        (id, state)
    }

    #[test]
    fn accepts_a_correctly_derived_genesis_account_at_the_empty_root() {
        let (id, state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());

        assert!(genesis(id, state).proof.verify());
    }

    /// The proof's public inputs are the state's anchor, sent root and
    /// finalised index, and an account whose proof restates any of them is
    /// not fit to advance.
    #[test]
    fn the_proof_carries_the_states_anchor_sent_root_and_finalised_index() {
        let (id, state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());
        let account = genesis(id, state);
        assert_eq!(account.proof.anchor, account.state.anchor);
        assert_eq!(
            account.proof.sent_root,
            crate::claim::coin::CoinAccumulatorRoot::empty()
        );
        assert_eq!(account.proof.finalised_index, 0);
        assert!(account.verify());

        let mut restated = account.clone();
        restated.proof.sent_root = crate::claim::coin::CoinAccumulatorRoot([7u8; 32]);
        assert!(!restated.verify());
        let mut finalised = account.clone();
        finalised.proof.finalised_index = 1;
        assert!(!finalised.verify());
        let mut moved = account;
        moved.proof.anchor = StateRoot([7u8; 32]);
        assert!(!moved.verify());
    }

    /// A warm account anchors at the root its ID bound.
    #[test]
    fn accepts_a_correctly_derived_warm_genesis_account() {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let root = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        let (id, state) = valid_genesis(IDSeed([3u8; 32]), root);

        let account = genesis(id, state);

        assert!(account.proof.verify());
        assert_eq!(account.state.anchor, root);
        assert_eq!(account.proof.anchor, root);
    }

    /// The anchor is the bound accumulator, not a root of the prover's
    /// choosing.
    #[test]
    #[should_panic(expected = "σ.anchor is not the id's bound ledger accumulator")]
    fn rejects_an_anchor_other_than_the_bound_accumulator() {
        let (id, mut state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());
        state.anchor = StateRoot([4u8; 32]);

        genesis(id, state);
    }
}
