//! Coins: a coin is the sender's prepare proof `P` with the coin's leaf, its
//! path in the pending tree `P` names and, for a sigil not yet ratcheted
//! (`f = false`), the sigil's publication — no proof of its own
//! (`docs/morps.md` §5). The handoffs that carry one, and
//! their encodings, are in [`crate::claim::coin`].
//!
//! [`SentCoin::check`] is the one check of a coin, hash-only beside the
//! prover's decision of `P`: the wallet runs it before proving Receive, and
//! the bridge runs it in place of proving anything. It finds the coin's
//! time, the ledger the finalising sigil was published in: for a prepared
//! sigil by the publication check ([`super::publication`]), for a
//! finalisation by reading it, since the sender's Ratchet already checked
//! that publication. Every coin of one sigil shares its pending tree and
//! time, so the payees of one finalisation can tell they were paid together.
//!
//! What a receiver checks beyond it is the time: that it is a ledger the
//! validator stands behind (`SentCoin::anchor_is_attested`, a receiver's
//! check outside the relations), and that it sits on the receiving
//! account's own chain ([`super::state_transition::incoming_coin`]).

use serde::{Deserialize, Serialize};

use crate::{
    claim::coin::Coin,
    ledger::{LedgerRef, accumulator::PendingOpening},
    relations::{
        AccountProver, Mock, RelationError, ensure,
        prepare::{PrepareStatement, Prepared},
        publication::{Publication, check_publication},
    },
};

/// A coin as a sender hands it over (see the module docs): `coin`'s leaf
/// opens at `opening` in the pending tree `prepared` states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct SentCoin<P: AccountProver = Mock> {
    pub prepared: Prepared<P>,
    pub coin: Coin,
    pub opening: PendingOpening,
    /// The prepared sigil's publication; `None` for a finalisation, or
    /// before a payee fetched it.
    pub publication: Option<Publication>,
}

impl<P: AccountProver> SentCoin<P> {
    /// What a payee checks on delivery: `prover` decides the prepare proof
    /// and the coin opens in the pending tree it states.
    pub fn opens(&self, prover: &P) -> bool {
        prover.verify_prepared(&self.prepared)
            && self
                .prepared
                .statement
                .pending()
                .opens(&self.coin.outgoing_leaf(), &self.opening)
    }

    /// Check the coin (see the module docs): it opens, and its sigil was
    /// published within the window `B` the prepare proof states, which
    /// `prover`'s decision matches to its own; the coin's time.
    pub fn check(&self, prover: &P) -> Result<LedgerRef, RelationError> {
        ensure(
            prover.verify_prepared(&self.prepared),
            "coin's prepare proof does not verify",
        )?;
        ensure(
            self.prepared
                .statement
                .pending()
                .opens(&self.coin.outgoing_leaf(), &self.opening),
            "coin does not open in the prepared pending tree",
        )?;
        match &self.prepared.statement {
            PrepareStatement::Sigil { anchor, .. } => check_publication(
                &self.prepared.statement.sigil_digest().expect("a sigil"),
                anchor,
                self.publication
                    .as_ref()
                    .ok_or(RelationError::Violated("coin's publication is missing"))?,
                prover.uniqueness_window(),
            ),
            PrepareStatement::Finalised(finalisation) => Ok(finalisation.published),
        }
    }

    /// The coin's time as the coin states it, unchecked: the publication's
    /// ledger, or the finalisation's. `None` for a prepared sigil whose
    /// publication is not attached.
    pub fn time(&self) -> Option<LedgerRef> {
        match &self.prepared.statement {
            PrepareStatement::Sigil { .. } => self.publication.as_ref().map(|p| p.published_at),
            PrepareStatement::Finalised(finalisation) => Some(finalisation.published),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::claim::coin::CoinHandoff;
    use crate::relations::prepare::PrepareWitness;
    use crate::resource::{id::Address, value::Value};
    use crate::testing::{MOCK, SEED, payment, refresh_account_stub};

    fn pay() -> crate::testing::Payment {
        payment(&[(Address([2; 32]), Value(5)), (Address([3; 32]), Value(7))])
    }

    /// A published coin checks to its publication ledger, every slot of the
    /// Send, fillers included; one opened at another slot, or under another
    /// window, does not.
    #[test]
    fn a_published_coin_checks_to_its_publication() {
        let pay = pay();
        for slot in [0, 1, 15] {
            assert_eq!(
                pay.coin(slot).check(&MOCK),
                Ok(pay.publication.published_at)
            );
        }
        let violated = RelationError::Violated;
        let mut swapped = pay.coin(0);
        swapped.coin = pay.coins[1];
        assert_eq!(
            swapped.check(&MOCK),
            Err(violated("coin does not open in the prepared pending tree"))
        );
        let other = Mock {
            uniqueness_window: MOCK.uniqueness_window + 1,
        };
        assert_eq!(
            pay.coin(0).check(&other),
            Err(violated("coin's prepare proof does not verify"))
        );
        let mut unpublished = pay.coin(0);
        unpublished.publication = None;
        assert!(unpublished.opens(&MOCK));
        assert_eq!(unpublished.time(), None);
        assert_eq!(
            unpublished.check(&MOCK),
            Err(violated("coin's publication is missing"))
        );
        let mut late = pay.coin(0);
        late.prepared.uniqueness_window = 0;
        assert!(!late.opens(&MOCK));
    }

    /// A coin of a finalised batch is re-delivered under a prepare proof of
    /// its finalisation, with no publication: its time is the finalisation's.
    #[test]
    fn a_finalised_coin_checks_to_its_finalisation() {
        let pay = pay();
        let mut state = pay.state.clone();
        let published = pay.publication.published_at;
        state.ratchet([9; 32], published).unwrap();
        let mut sender = pay.sender.clone();
        sender.state = state.record().clone();
        refresh_account_stub(&mut sender);
        let witness = PrepareWitness::Finalised {
            finalisation: state.finalisations()[0],
            opening: state.finalisation_opening(0).unwrap(),
        };
        let prepared = MOCK.prepare(&sender, &witness, SEED).unwrap();
        let coin = SentCoin {
            prepared,
            coin: pay.coins[0],
            opening: state.sent_opening(0).unwrap(),
            publication: None,
        };
        assert_eq!(coin.check(&MOCK), Ok(published));
        assert_eq!(coin.time(), Some(published));
    }

    /// The coin encodings are wire format, so a coin and a pending coin are
    /// pinned by length and digest.
    #[test]
    fn handoff_encodings_are_pinned() {
        let pay = pay();
        let pin = |bytes: Vec<u8>| {
            (
                bytes.len(),
                hex::encode(crate::hash::hash(crate::hash::Untagged, &[&bytes])),
            )
        };
        assert_eq!(
            pin(crate::wire::encode(&CoinHandoff::Coin(Box::new(
                pay.coin(0)
            )))),
            (
                6521,
                "b1eddf983cbcf74fbe36ee736307a568c3ef73b6d1faf21a062583c327aa20e8".to_owned()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&CoinHandoff::Pending(Box::new(
                pay.pending(0)
            )))),
            (
                1070,
                "fa72395f490b89d155f0c21dd3d525e2ac7bdb8449b69fe7e7cf1b3b57014ff8".to_owned()
            )
        );
    }
}
