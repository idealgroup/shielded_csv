//! Coins: a coin is the sender's prepare proof `P` with the coin's leaf, its
//! path in the pending tree `P` names and, for a sigil not yet ratcheted
//! (`f = false`), where the sigil landed — no proof of its own
//! (`docs/morps.md` §5). The handoffs that carry one, and
//! their encodings, are in [`crate::claim::coin`].
//!
//! [`SentCoin::check`] is the one check of a coin, hash-only beside the
//! prover's decision of `P`: the wallet runs it before proving Receive, and
//! the bridge runs it in place of proving anything. It finds the coin's
//! time, the ledger the finalising sigil landed in: for a prepared sigil by
//! [`next`] (`docs/shielded-csv-sigil-mac.md` §5), for a finalisation by
//! reading it, since the sender's Ratchet already checked that landing.
//! Every coin of one sigil shares its pending tree and time, so the payees
//! of one finalisation can tell they were paid together.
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
        landing::{Landing, next},
        prepare::{PrepareStatement, Prepared},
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
    /// Where the prepared sigil landed; `None` for a finalisation, or
    /// before a payee fetched it.
    pub landing: Option<Landing>,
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

    /// Check the coin (see the module docs): it opens, and its sigil landed
    /// next after the statement's excluded point within the window `B` the
    /// prepare proof states, which `prover`'s decision matches to its own;
    /// the coin's time.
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
            statement @ PrepareStatement::Sigil { .. } => next(
                statement,
                self.landing
                    .as_ref()
                    .ok_or(RelationError::Violated("coin's landing is missing"))?,
                prover.uniqueness_window(),
            ),
            PrepareStatement::Finalised(finalisation) => Ok(finalisation.published),
        }
    }

    /// The coin's time as the coin states it, unchecked: the landing's
    /// ledger, or the finalisation's. `None` for a prepared sigil whose
    /// landing is not attached.
    pub fn time(&self) -> Option<LedgerRef> {
        match &self.prepared.statement {
            PrepareStatement::Sigil { .. } => self.landing.as_ref().map(|l| l.published_at),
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

    /// A landed coin checks to its landing ledger, every slot of the Send,
    /// fillers included.
    #[test]
    fn a_landed_coin_checks_to_its_landing() {
        let pay = pay();
        for slot in [0, 1, 15] {
            assert_eq!(pay.coin(slot).check(&MOCK), Ok(pay.landing.published_at));
        }
    }

    /// A coin opened at another slot, under another window, or with no
    /// landing does not check.
    #[test]
    fn refuses_each_violating_coin() {
        let pay = pay();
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
        let mut unlanded = pay.coin(0);
        unlanded.landing = None;
        assert!(unlanded.opens(&MOCK));
        assert_eq!(unlanded.time(), None);
        assert_eq!(
            unlanded.check(&MOCK),
            Err(violated("coin's landing is missing"))
        );
        let mut late = pay.coin(0);
        late.prepared.uniqueness_window = 0;
        assert!(!late.opens(&MOCK));
    }

    /// A coin of a finalised batch is re-delivered under a prepare proof of
    /// its finalisation, with no landing: its time is the finalisation's.
    #[test]
    fn a_finalised_coin_checks_to_its_finalisation() {
        let pay = pay();
        let mut state = pay.state.clone();
        let published = pay.landing.published_at;
        state
            .ratchet(
                (pay.id.nullifier_digest(1), pay.id.mac_commitment(1)),
                [9; 32],
                published,
            )
            .unwrap();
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
            landing: None,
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
                6716,
                "5a6702a3909bf03e3ff966157bcef28292187f71e7a11a4cd16a77552f6469fe".to_owned()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&CoinHandoff::Pending(Box::new(
                pay.pending(0)
            )))),
            (
                1202,
                "b6dd7c23e3e29b1443e267416ecd6a51694d63a433c86c0330be3dc8ecd09d98".to_owned()
            )
        );
    }
}
