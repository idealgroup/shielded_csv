//! Genesis (`docs/shielded-csv-sigil-mac.md` §6.1): check that a claimed
//! [`AccountRecord`] is a well-formed genesis account. A genesis state is
//! never published on-chain, so there is no sub-proof to verify here.
//!
//! [`AccountProver::genesis`](crate::relations::AccountProver::genesis)
//! checks that `state` is a genesis account:
//!
//! - `σ.anchor = σ.ledgerState`: with no finalisation, the anchor is the
//!   ledger the account is bound to. No validator signature is verified
//!   anywhere in this module.
//! - `σ.identity = H_ID(σ.anchor ‖ σ.nf_cur ‖ σ.c_cur)`
//!   ([`identity`](crate::resource::id::identity)): the identity binds the
//!   ledger the account's exclusions start from and its first key slot.
//!   Every later transition carries `identity` forward unchanged, so an
//!   identity fixes one first slot and one start.
//! - the excluded point is `(0, σ.anchor, 0)` and the mode none.
//! - a blank account: zero balance, an empty received set, pending tree and
//!   finalisations.
//!
//! The next key slot is free: a digest that opens to nothing blocks only
//! its owner. The wallet derives both slots from its keys; the relation
//! binds the supplied digests in the output commitment and checks no key
//! preimage. The prover's consensus window `B` must be positive.

use crate::{
    account::{AccountRecord, Mode},
    claim::coin::ReceivedCoinsRoot,
    hash::ZERO_DIGEST,
    ledger::accumulator::{FinalisationsFrontier, PendingFrontier},
    relations::{Mock, RelationError, ensure},
    resource::{id::identity, value::Value},
};

/// The check [`Mock`]'s genesis makes of `state`.
pub(crate) fn check(state: &AccountRecord, prover: &Mock) -> Result<(), RelationError> {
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
        state.identity == identity(&state.anchor, &state.nf_cur, &state.c_cur),
        "σ.identity does not bind σ.anchor and the current key slot",
    )?;
    ensure(
        state.q == ZERO_DIGEST && state.x == ZERO_DIGEST && state.mode == Mode::None,
        "genesis account has disproved entries",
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
    use crate::account::Mode;
    use crate::claim::coin::Coin;
    use crate::ledger::LedgerRef;
    use crate::relations::{AccountProver, Mock, RelationError};
    use crate::resource::id::IDSeed;
    use crate::testing::{MOCK, SEED, genesis_account_state_at};

    #[test]
    fn accepts_a_well_formed_genesis_account() {
        let seed = IDSeed([3; 32]);
        let (id, state) = genesis_account_state_at(seed, LedgerRef::genesis());
        assert_eq!(state.c_cur, id.mac_commitment(0));
        assert_eq!(state.next_slot, id.key_slot(1));
        let account = MOCK.genesis(state.clone(), 12, SEED).unwrap();
        assert_eq!(account.state, state);
        assert!(account.verify(&MOCK));
    }

    #[test]
    fn genesis_binds_the_digest_without_a_publication_key() {
        let seed = IDSeed([3; 32]);
        let (_, mut state) = genesis_account_state_at(seed, LedgerRef::genesis());

        // A deposit digest is a valid witness value. It belongs to a different
        // hash domain from the digest consensus computes for a signed sigil.
        state.nf_cur = crate::claim::deposit::nullifier(&state.anchor).0;
        assert_eq!(
            MOCK.genesis(state.clone(), 12, SEED).unwrap_err(),
            RelationError::Violated("σ.identity does not bind σ.anchor and the current key slot")
        );
        state.identity = super::identity(&state.anchor, &state.nf_cur, &state.c_cur);
        let account = MOCK.genesis(state.clone(), 12, SEED).unwrap();
        assert_eq!(account.proof.commitment, state.commit(12));
        assert!(account.verify(&MOCK));
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_malformed_genesis_witness() {
        let seed = IDSeed([3; 32]);
        let (_, state) = genesis_account_state_at(seed, LedgerRef::genesis());
        let refused = |prover: &Mock, state: &crate::account::AccountRecord| {
            prover.genesis(state.clone(), 12, SEED).unwrap_err()
        };
        let violated = RelationError::Violated;
        assert_eq!(
            refused(
                &Mock {
                    uniqueness_window: 0
                },
                &state,
            ),
            violated("consensus uniqueness window is zero")
        );
        let mut moved = state.clone();
        moved.ledger_state.n += 1;
        assert_eq!(
            refused(&MOCK, &moved),
            violated("σ.anchor is not σ.ledgerState")
        );
        let mut empty = state.clone();
        empty.anchor.n = 0;
        empty.ledger_state = empty.anchor;
        assert_eq!(refused(&MOCK, &empty), violated("σ.anchor holds no block"));
        // Another MAC key commitment, another first digest, or another
        // start: the identity binds all three.
        let unbound = "σ.identity does not bind σ.anchor and the current key slot";
        let mut remac = state.clone();
        remac.c_cur = [9; 32];
        assert_eq!(refused(&MOCK, &remac), violated(unbound));
        let mut rekeyed = state.clone();
        rekeyed.nf_cur = [9; 32];
        assert_eq!(refused(&MOCK, &rekeyed), violated(unbound));
        let mut elsewhere = state.clone();
        elsewhere.anchor.n += 1;
        elsewhere.ledger_state = elsewhere.anchor;
        assert_eq!(refused(&MOCK, &elsewhere), violated(unbound));
        for (q, x, mode) in [
            ([1; 32], [0; 32], Mode::None),
            ([0; 32], [1; 32], Mode::None),
            ([0; 32], [0; 32], Mode::Partial),
        ] {
            let mut disproved = state.clone();
            disproved.disprove(q, x, mode);
            assert_eq!(
                refused(&MOCK, &disproved),
                violated("genesis account has disproved entries")
            );
        }
        let mut rich = state.clone();
        rich.mint(crate::resource::value::Value(1)).unwrap();
        assert_eq!(refused(&MOCK, &rich), violated("genesis balance != 0"));
        let mut received = state.clone();
        received.received.n += 1;
        assert_eq!(
            refused(&MOCK, &received),
            violated("genesis account has received coins")
        );
        let mut sent = state.clone();
        sent.send(&[Coin::filler(); crate::parameters::SEND_SLOTS])
            .unwrap();
        assert_eq!(
            refused(&MOCK, &sent),
            violated("genesis account has sent coins")
        );
        let mut finalised = state.clone();
        finalised.finalisations = finalised.finalisations.append(&[1; 32]).unwrap();
        assert_eq!(
            refused(&MOCK, &finalised),
            violated("genesis account has finalisations")
        );
    }
}
