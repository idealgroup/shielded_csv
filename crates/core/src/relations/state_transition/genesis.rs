//! Genesis: check that a claimed [`AccountState`] is a well-formed genesis
//! account. A genesis state is never published on-chain, so there is no
//! sub-proof to verify here — only the hashes binding its identity to the
//! root it starts at and the key its first spend exposes.

use crate::{
    account::AccountState,
    hash::Digest,
    relations::{RelationError, ensure},
    resource::{id::identity, value::Value},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GenesisProof;

impl GenesisProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Check that `state` is a genesis [`AccountState`], with `salt` opening its
/// identity:
///
/// - `σ.anchor = σ.ledgerState`: with no finalising sigil to set `anchor`
///   from, it is the root the account is bound to — a sound start for a
///   lifetime exclusion range, which locates it in history by that root's
///   own newest block. No validator signature is verified anywhere in this
///   module.
/// - `σ.identity = H(0x01 ‖ σ.anchor ‖ σ.pubkey ‖ salt)` ([`identity`]):
///   the identity binds the root the
///   exclusion range starts at and the genesis key. `check_advance` carries
///   `identity` forward unchanged and only a ratchet moves `anchor`, so an
///   identity fixes one first nullifier and one range start: a coin credited
///   to two genesis states of it is spent at most once, since the second
///   spend of that key fails its exclusion range from that root.
/// - a blank account: zero balance, no coins.
///
/// `state.nullifier_pubkey` is a random ephemeral key, so nothing constrains
/// it.
///
/// Genesis is the root of the relation graph — no prior [`super::Account`] to
/// verify — so it returns a fresh one wrapping `state` and its own proof.
pub fn genesis(salt: Digest, state: AccountState) -> Result<super::Account, RelationError> {
    ensure(
        state.anchor == state.ledger_state,
        "σ.anchor is not σ.ledgerState",
    )?;
    ensure(
        state.identity == identity(&state.anchor.digest(), &state.pubkey.to_bytes(), &salt),
        "σ.identity does not bind σ.anchor and σ.pubkey",
    )?;
    ensure(state.balance == Value::default(), "genesis balance != 0")?;
    ensure(
        state.received == crate::claim::coin::CoinAccumulatorRoot::empty(),
        "genesis account has received coins",
    )?;
    ensure(state.sent_count() == 0, "genesis account has sent coins")?;
    ensure(
        state.finalised_index == 0,
        "genesis account has finalised coins",
    )?;

    let proof = super::AccountValidityProof {
        relation: super::RelationProof::Genesis(GenesisProof),
        anchor: state.anchor,
        sent_root: state.sent_root(),
        finalised_index: state.finalised_index,
    };
    Ok(super::Account { state, proof })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::ledger::StateRoot;
    use crate::resource::id::IDSeed;

    fn valid_genesis(seed: IDSeed, ledger_state: StateRoot) -> (Digest, AccountState) {
        let (_, state) = crate::testing::genesis_account_state_at(seed, ledger_state);
        (seed.salt(), state)
    }

    #[test]
    fn accepts_a_correctly_derived_genesis_account_at_the_empty_root() {
        let (salt, state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());

        assert!(genesis(salt, state).unwrap().proof.verify());
    }

    /// The proof's public inputs are the state's anchor, sent root and
    /// finalised index, and an account whose proof restates any of them is
    /// not fit to advance.
    #[test]
    fn the_proof_carries_the_states_anchor_sent_root_and_finalised_index() {
        let (salt, state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());
        let account = genesis(salt, state).unwrap();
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

    /// A warm account anchors at the root its identity binds.
    #[test]
    fn accepts_a_correctly_derived_warm_genesis_account() {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let root = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let (salt, state) = valid_genesis(IDSeed([3u8; 32]), root);

        let account = genesis(salt, state).unwrap();

        assert!(account.proof.verify());
        assert_eq!(account.state.anchor, root);
        assert_eq!(account.proof.anchor, root);
    }

    #[test]
    #[should_panic(expected = "σ.anchor is not σ.ledgerState")]
    fn rejects_an_anchor_other_than_the_ledger_state() {
        let (salt, mut state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());
        state.anchor = StateRoot([4u8; 32]);

        genesis(salt, state).unwrap();
    }

    /// An identity bound to one root cannot stand up an account anchored at
    /// another: the range the account proves exclusion over starts at its
    /// anchor, so the identity has to bind that root.
    #[test]
    #[should_panic(expected = "does not bind")]
    fn rejects_an_identity_bound_to_another_root() {
        let seed = IDSeed([3u8; 32]);
        let (salt, mut state) = valid_genesis(seed, StateRoot::genesis());
        let later = StateRoot([4u8; 32]);
        state.anchor = later;
        state.ledger_state = later;

        genesis(salt, state).unwrap();
    }

    /// The identity fixes the account's first nullifier: a state carrying
    /// another genesis key does not open it.
    #[test]
    #[should_panic(expected = "does not bind")]
    fn rejects_an_identity_bound_to_another_key() {
        let (salt, mut state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());
        state.pubkey = state.nullifier_pubkey;

        genesis(salt, state).unwrap();
    }

    #[test]
    #[should_panic(expected = "does not bind")]
    fn rejects_a_salt_that_does_not_open_the_identity() {
        let (_, state) = valid_genesis(IDSeed([3u8; 32]), StateRoot::genesis());

        genesis([9u8; 32], state).unwrap();
    }
}
