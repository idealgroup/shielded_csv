//! Ratchet (`docs/shielded-csv-sigil-mac.md` §6.5): the transition run once
//! the sigil the account prepared has landed. It finalises the pending tree
//! into the account's finalisations and rotates its key slots.
//!
//! [`AccountProver::ratchet`](crate::relations::AccountProver::ratchet)
//! consumes the account's own prepare proof, not its account proof: the
//! prepare proof verified that, and its statement names the state by its
//! core. It checks that `ratcheted` is `finalised` (σ′) correctly
//! ratcheted:
//!
//! - the prepare proof verifies and is a prepared sigil (`f = false`);
//! - [`next`] holds for its statement: the sigil is the next entry after
//!   its excluded point, in the newest block of `ℓ_pub`;
//! - σ′ opens the sigil: `core(σ′, blind)` is its core and σ′'s `nf_cur`
//!   its nullifier;
//! - σ′'s next key slot opens to `ratcheted`'s current one;
//!
//! then `ratcheted` must equal σ′ with the finalisation `H_FIN(R ‖ ℓ_pub ‖
//! N)` of its pending tree appended, the pending tree reset, the current
//! key slot the old next one, the excluded point `(0, ℓ_pub, 0)`, mode none
//! and `ledgerState := ℓ_pub` ([`AccountRecord::ratchet`]). The new next
//! slot is drawn by the wallet, so it is the one field the claim supplies.
//! The output core is opened by the caller's fresh blind.
//! Ratchet opens no MAC key, and σ′'s
//! excluded point, ledger state and mode are not read: the core is what
//! the sigil fixed.

use crate::{
    account::AccountRecord,
    claim::sigil::list::key_slot,
    relations::{
        Mock, RelationError, ensure,
        landing::{Landing, next},
        prepare::{PrepareStatement, Prepared},
    },
};

/// The check [`Mock`]'s Ratchet makes.
pub(crate) fn check(
    prepared: &Prepared,
    finalised: &AccountRecord,
    blind: u128,
    ratcheted: &AccountRecord,
    landing: &Landing,
    prover: &Mock,
) -> Result<(), RelationError> {
    use crate::relations::AccountProver;
    ensure(
        prover.verify_prepared(prepared),
        "prepare proof does not verify",
    )?;
    let published = next(&prepared.statement, landing, prover.uniqueness_window)?;
    let PrepareStatement::Sigil { nf, core, .. } = prepared.statement else {
        unreachable!("next takes a prepared sigil only")
    };
    ensure(
        core == finalised.core(blind),
        "sigil's core does not open to the finalised state",
    )?;
    ensure(nf == finalised.nf_cur, "sigil does not nullify this state")?;
    ensure(
        key_slot(&ratcheted.nf_cur, &ratcheted.c_cur) == finalised.next_slot,
        "the new current key slot is not the finalised state's next",
    )?;
    let mut expected = finalised.clone();
    expected
        .ratchet(
            (ratcheted.nf_cur, ratcheted.c_cur),
            ratcheted.next_slot,
            published,
        )
        .map_err(|_| RelationError::Violated("finalisations tree is full"))?;
    ensure(
        *ratcheted == expected,
        "claimed state does not match the ratchet",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::{AccountProver, prepare::PrepareWitness};
    use crate::testing::{MOCK, Payment, SEED, payment, refresh_account_stub};

    /// The sender ratcheted onto key index 1, its next slot index 9's
    /// stand-in.
    fn ratcheted(pay: &Payment) -> AccountRecord {
        let mut ratcheted = pay.sender.state.clone();
        let current = (pay.id.nullifier_digest(1), pay.id.mac_commitment(1));
        ratcheted
            .ratchet(current, [9; 32], pay.landing.published_at)
            .unwrap();
        ratcheted
    }

    fn refused(
        prepared: &Prepared,
        finalised: &AccountRecord,
        blind: u128,
        claimed: &AccountRecord,
        landing: &Landing,
    ) -> RelationError {
        MOCK.ratchet(
            prepared,
            finalised.clone(),
            blind,
            claimed.clone(),
            landing,
            blind,
            SEED,
        )
        .map(|_| ())
        .unwrap_err()
    }

    #[test]
    fn ratchets_on_the_landing_of_its_own_sigil() {
        let pay = payment(&[]);
        let claimed = ratcheted(&pay);
        let account = MOCK
            .ratchet(
                &pay.prepared,
                pay.sender.state.clone(),
                pay.sender.blind,
                claimed.clone(),
                &pay.landing,
                pay.sender.blind,
                SEED,
            )
            .unwrap();
        assert!(account.verify(&MOCK));
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.anchor, pay.landing.published_at);
        assert_eq!(account.state.pending_root().n, 0);
        assert_eq!(account.state.finalised_count(), 1);
    }

    /// Each constraint before the landing refuses the witness that breaks
    /// it alone.
    #[test]
    fn refuses_each_violating_statement() {
        let pay = payment(&[]);
        let claimed = ratcheted(&pay);
        let (sender, blind) = (&pay.sender.state, pay.sender.blind);
        let violated = RelationError::Violated;

        let mut window = pay.prepared.clone();
        window.uniqueness_window += 1;
        assert_eq!(
            refused(&window, sender, blind, &claimed, &pay.landing),
            violated("prepare proof does not verify")
        );
        // The prepare proof of a finalisation is no prepared sigil.
        let mut state = pay.state.clone();
        state
            .ratchet(([1; 32], [1; 32]), [9; 32], pay.landing.published_at)
            .unwrap();
        let mut finalised = pay.sender.clone();
        finalised.state = state.record().clone();
        refresh_account_stub(&mut finalised);
        let fin = MOCK
            .prepare(
                &finalised,
                &PrepareWitness::Finalised {
                    finalisation: state.finalisations()[0],
                    opening: state.finalisation_opening(0).unwrap(),
                },
                SEED,
            )
            .unwrap();
        assert_eq!(
            refused(&fin, sender, blind, &claimed, &pay.landing),
            violated("prepare proof is not of a prepared sigil")
        );
        // A statement whose sigil digest is not over its nullifier and core.
        let mut renamed = pay.prepared.clone();
        if let PrepareStatement::Sigil { nf, .. } = &mut renamed.statement {
            *nf = [7; 32];
        }
        renamed.proof = crate::relations::prepare::PrepareProof(renamed.statement.digest());
        assert_eq!(
            refused(&renamed, sender, blind, &claimed, &pay.landing),
            violated("statement's sigil digest does not open to its nullifier and core")
        );
    }

    /// Each constraint after the landing refuses the witness that breaks it
    /// alone.
    #[test]
    fn refuses_each_violating_witness() {
        let pay = payment(&[]);
        let claimed = ratcheted(&pay);
        let (sender, blind) = (&pay.sender.state, pay.sender.blind);
        let violated = RelationError::Violated;
        assert_eq!(
            refused(&pay.prepared, sender, blind + 1, &claimed, &pay.landing),
            violated("sigil's core does not open to the finalised state")
        );
        let mut rekeyed = claimed.clone();
        rekeyed.c_cur = [1; 32];
        assert_eq!(
            refused(&pay.prepared, sender, blind, &rekeyed, &pay.landing),
            violated("the new current key slot is not the finalised state's next")
        );
        let mut unfinalised = claimed.clone();
        unfinalised.pending = sender.pending.clone();
        assert_eq!(
            refused(&pay.prepared, sender, blind, &unfinalised, &pay.landing),
            violated("claimed state does not match the ratchet")
        );
        let mut unreset = claimed.clone();
        unreset.q = [1; 32];
        assert_eq!(
            refused(&pay.prepared, sender, blind, &unreset, &pay.landing),
            violated("claimed state does not match the ratchet")
        );
    }
}
