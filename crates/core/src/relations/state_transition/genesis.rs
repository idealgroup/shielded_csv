//! Genesis (`docs/morps.md` §5): check that a
//! claimed [`AccountRecord`] is a well-formed genesis account. A genesis
//! state is never published on-chain, so there is no sub-proof to verify
//! here. The identity binds the genesis ledger and first nullifier digest.
//!
//! [`AccountProver::genesis`](crate::relations::AccountProver::genesis)
//! checks that `state` is a genesis account, with `salt` opening its
//! identity:
//!
//! - `σ.anchor = σ.ledgerState`: with no finalisation, the anchor is the
//!   ledger the account is bound to. No validator signature is verified
//!   anywhere in this module.
//! - `σ.identity = H_ID(σ.anchor ‖ σ.nf_cur ‖ salt)`
//!   ([`identity`](crate::resource::id::identity)): the identity binds the
//!   ledger the account's exclusions start from and its first nullifier.
//!   Every later transition carries `identity` forward unchanged, so an
//!   identity fixes one first digest and one start. The first occurrence of
//!   that digest after the start excludes later occurrences.
//! - a blank account: zero balance, an empty received set, pending tree and
//!   finalisations.
//!
//! The wallet derives both digests from its keys. The relation uses the
//! supplied digest bytes, binds them in the output commitment, and checks
//! no key preimage. Consensus derives the digest of a signed sigil from its
//! verified public key. The prover's consensus window `B` must be positive.

use crate::{
    account::AccountRecord,
    claim::coin::ReceivedCoinsRoot,
    hash::Digest,
    ledger::accumulator::{FinalisationsFrontier, PendingFrontier},
    relations::{Mock, RelationError, ensure},
    resource::{id::identity, value::Value},
};

/// The check [`Mock`]'s genesis makes of `state`, with `salt` opening its
/// identity.
pub(crate) fn check(
    state: &AccountRecord,
    salt: &Digest,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        prover.uniqueness_window != 0,
        "consensus uniqueness window is zero",
    )?;
    ensure(
        state.anchor == state.ledger_state,
        "σ.anchor is not σ.ledgerState",
    )?;
    ensure(state.anchor.n != 0, "σ.anchor holds no block")?;
    ensure(
        state.identity == identity(&state.anchor, &state.nf_cur, salt),
        "σ.identity does not bind σ.anchor and σ.nf_cur",
    )?;
    ensure(state.balance == Value::default(), "genesis balance != 0")?;
    ensure(
        state.received == ReceivedCoinsRoot::empty(),
        "genesis account has received coins",
    )?;
    ensure(
        state.pending == PendingFrontier::default(),
        "genesis account has sent coins",
    )?;
    ensure(
        state.finalisations == FinalisationsFrontier::default(),
        "genesis account has finalisations",
    )
}

#[cfg(test)]
mod tests {
    use crate::claim::coin::Coin;
    use crate::ledger::LedgerRef;
    use crate::relations::{AccountProver, Mock, RelationError};
    use crate::resource::id::IDSeed;
    use crate::testing::{MOCK, SEED, genesis_account_state_at};

    #[test]
    fn accepts_a_well_formed_genesis_account() {
        let seed = IDSeed([3; 32]);
        let (_, state) = genesis_account_state_at(seed, LedgerRef::genesis());
        let account = MOCK.genesis(seed.salt(), state.clone(), 12, SEED).unwrap();
        assert_eq!(account.state, state);
        assert!(account.verify(&MOCK));
    }

    #[test]
    fn genesis_binds_the_digest_without_a_publication_key() {
        let seed = IDSeed([3; 32]);
        let (_, mut state) = genesis_account_state_at(seed, LedgerRef::genesis());
        let salt = seed.salt();

        // A deposit digest is a valid witness value. It belongs to a different
        // hash domain from the digest consensus computes for a signed sigil.
        state.nf_cur = crate::claim::deposit::nullifier(&state.anchor).0;
        assert_eq!(
            MOCK.genesis(salt, state.clone(), 12, SEED).unwrap_err(),
            RelationError::Violated("σ.identity does not bind σ.anchor and σ.nf_cur")
        );
        state.identity = super::identity(&state.anchor, &state.nf_cur, &salt);
        let account = MOCK.genesis(salt, state.clone(), 12, SEED).unwrap();
        assert_eq!(account.proof.commitment, state.commit(12));
        assert!(account.verify(&MOCK));
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_malformed_genesis_witness() {
        let seed = IDSeed([3; 32]);
        let (_, state) = genesis_account_state_at(seed, LedgerRef::genesis());
        let refused = |prover: &Mock, state: &crate::account::AccountRecord, salt| {
            prover.genesis(salt, state.clone(), 12, SEED).unwrap_err()
        };
        let violated = RelationError::Violated;
        assert_eq!(
            refused(
                &Mock {
                    uniqueness_window: 0
                },
                &state,
                seed.salt()
            ),
            violated("consensus uniqueness window is zero")
        );
        let mut moved = state.clone();
        moved.ledger_state.n += 1;
        assert_eq!(
            refused(&MOCK, &moved, seed.salt()),
            violated("σ.anchor is not σ.ledgerState")
        );
        let mut empty = state.clone();
        empty.anchor.n = 0;
        empty.ledger_state = empty.anchor;
        assert_eq!(
            refused(&MOCK, &empty, seed.salt()),
            violated("σ.anchor holds no block")
        );
        // Another salt, another first digest, or another start: the identity
        // binds all three.
        assert_eq!(
            refused(&MOCK, &state, [9; 32]),
            violated("σ.identity does not bind σ.anchor and σ.nf_cur")
        );
        let mut rekeyed = state.clone();
        rekeyed.nf_cur = rekeyed.nf_next;
        assert_eq!(
            refused(&MOCK, &rekeyed, seed.salt()),
            violated("σ.identity does not bind σ.anchor and σ.nf_cur")
        );
        let mut elsewhere = state.clone();
        elsewhere.anchor.n += 1;
        elsewhere.ledger_state = elsewhere.anchor;
        assert_eq!(
            refused(&MOCK, &elsewhere, seed.salt()),
            violated("σ.identity does not bind σ.anchor and σ.nf_cur")
        );
        let mut rich = state.clone();
        rich.mint(crate::resource::value::Value(1)).unwrap();
        assert_eq!(
            refused(&MOCK, &rich, seed.salt()),
            violated("genesis balance != 0")
        );
        let mut received = state.clone();
        received.received.n += 1;
        assert_eq!(
            refused(&MOCK, &received, seed.salt()),
            violated("genesis account has received coins")
        );
        let mut sent = state.clone();
        sent.send(&[Coin::filler(); crate::parameters::SEND_SLOTS])
            .unwrap();
        assert_eq!(
            refused(&MOCK, &sent, seed.salt()),
            violated("genesis account has sent coins")
        );
        let mut finalised = state.clone();
        finalised.finalisations = finalised.finalisations.append(&[1; 32]).unwrap();
        assert_eq!(
            refused(&MOCK, &finalised, seed.salt()),
            violated("genesis account has finalisations")
        );
    }
}
