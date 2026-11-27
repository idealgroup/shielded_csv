//! Ratchet (MORPS `shielded-csv-compatibility.md` §4.6,
//! `multi-proof-architecture.md` §2.1): the transition run once the sigil
//! the account prepared is published. It finalises the pending tree into
//! the account's finalisations and rotates its keys.
//!
//! [`AccountProver::ratchet`](crate::relations::AccountProver::ratchet)
//! consumes the account's own prepare proof, not its account proof: the
//! prepare proof verified that, and its statement names the state by its
//! commitment. It checks that `ratcheted` is `finalised` (σ′) correctly
//! ratcheted:
//!
//! - the prepare proof verifies and is a prepared sigil (`f = false`);
//! - the publication check ([`check_publication`]) passes for its sigil:
//!   published in the newest block of `ℓ_pub`, which extends the sigil's
//!   anchor, within `B` blocks of it;
//! - σ′ opens the sigil: `cm(σ′, blind)` is its commitment and σ′'s
//!   `nf_cur` its nullifier;
//!
//! then `ratcheted` must equal σ′ with the finalisation `H_FIN(R ‖ ℓ_pub ‖
//! N)` of its pending tree appended, the pending tree reset, `nf_cur :=
//! nf_next`, `anchor := ledgerState := ℓ_pub`
//! ([`AccountRecord::ratchet`]). `ratcheted.nf_next` is drawn at random, so
//! it is the one field the claim supplies. The output commitment uses the
//! same blind. `ℓ_pub` is determined: the sigil's block is its newest.
//!
//! σ′'s ledger state is the sigil's anchor (the prepare proof required the
//! account caught up), so the publication's prefix proof is the spec's
//! `π_hist`.

use crate::{
    account::AccountRecord,
    relations::{
        Mock, RelationError, ensure,
        prepare::{PrepareStatement, Prepared},
        publication::{Publication, check_publication},
    },
};

/// The check [`Mock`]'s Ratchet makes.
pub(crate) fn check(
    prepared: &Prepared,
    finalised: &AccountRecord,
    blind: u128,
    ratcheted: &AccountRecord,
    publication: &Publication,
    prover: &Mock,
) -> Result<(), RelationError> {
    use crate::relations::AccountProver;
    ensure(
        prover.verify_prepared(prepared),
        "prepare proof does not verify",
    )?;
    let PrepareStatement::Sigil {
        nf,
        commitment,
        anchor,
        ..
    } = prepared.statement
    else {
        return Err(RelationError::Violated(
            "prepare proof is not of a prepared sigil",
        ));
    };
    let published = check_publication(
        &prepared.statement.sigil_digest().expect("a sigil"),
        &anchor,
        publication,
        prover.uniqueness_window,
    )?;
    ensure(
        commitment == finalised.commit(blind),
        "sigil's commitment does not open to the finalised state",
    )?;
    ensure(nf == finalised.nf_cur, "sigil does not nullify this state")?;
    let mut expected = finalised.clone();
    expected
        .ratchet(ratcheted.nf_next, published)
        .map_err(|_| RelationError::Violated("finalisations tree is full"))?;
    ensure(
        *ratcheted == expected,
        "claimed state does not match the ratchet",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::accumulator::HistoryExtension;
    use crate::relations::{AccountProver, prepare::PrepareWitness};
    use crate::testing::{MOCK, Payment, SEED, payment, refresh_account_stub};

    fn ratcheted(pay: &Payment) -> AccountRecord {
        let mut ratcheted = pay.sender.state.clone();
        ratcheted
            .ratchet([9; 32], pay.publication.published_at)
            .unwrap();
        ratcheted
    }

    #[test]
    fn ratchets_on_the_publication_of_its_own_sigil() {
        let pay = payment(&[]);
        let claimed = ratcheted(&pay);
        let account = MOCK
            .ratchet(
                &pay.prepared,
                pay.sender.state.clone(),
                pay.sender.blind,
                claimed.clone(),
                &pay.publication,
                SEED,
            )
            .unwrap();
        assert!(account.verify(&MOCK));
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.anchor, pay.publication.published_at);
        assert_eq!(account.state.nf_cur, pay.sender.state.nf_next);
        assert_eq!(account.state.pending_root().n, 0);
        assert_eq!(account.state.finalised_count(), 1);
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let mut pay = payment(&[]);
        let claimed = ratcheted(&pay);
        let refused = |prepared: &Prepared,
                       finalised: &AccountRecord,
                       blind: u128,
                       claimed: &AccountRecord,
                       publication: &Publication| {
            MOCK.ratchet(
                prepared,
                finalised.clone(),
                blind,
                claimed.clone(),
                publication,
                SEED,
            )
            .map(|_| ())
            .unwrap_err()
        };
        let (sender, blind) = (&pay.sender.state, pay.sender.blind);
        let violated = RelationError::Violated;

        let mut window = pay.prepared.clone();
        window.uniqueness_window += 1;
        assert_eq!(
            refused(&window, sender, blind, &claimed, &pay.publication),
            violated("prepare proof does not verify")
        );
        // The prepare proof of a finalisation is no prepared sigil.
        let mut state = pay.state.clone();
        state
            .ratchet([9; 32], pay.publication.published_at)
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
            refused(&fin, sender, blind, &claimed, &pay.publication),
            violated("prepare proof is not of a prepared sigil")
        );
        let mut unchained = pay.publication.clone();
        unchained.prefix = HistoryExtension::default();
        assert_eq!(
            refused(&pay.prepared, sender, blind, &claimed, &unchained),
            violated("publication ledger does not extend the sigil's anchor")
        );
        assert_eq!(
            refused(&pay.prepared, sender, blind + 1, &claimed, &pay.publication),
            violated("sigil's commitment does not open to the finalised state")
        );
        // Another key's sigil over the same commitment, published, and a
        // prepare statement naming that key: the state it opens holds
        // another.
        let other = crate::resource::id::IDSeed([7; 32]).genesis_privkey(&[0; 32]);
        let forged = other.sign_account_state(&pay.sender.proof.commitment, pay.sigil.anchor);
        pay.vrpc
            .ingest_block(2, [crate::testing::bundle(&[forged])]);
        let inclusion = pay.vrpc.inclusion(forged.nullifier()).unwrap();
        let publication = Publication {
            published_at: crate::testing::ledger_ref(&pay.vrpc, &inclusion.root),
            prefix: pay
                .vrpc
                .root_consistency_between(
                    &crate::ledger::StateRoot(pay.sigil.anchor),
                    &inclusion.root,
                )
                .unwrap()
                .proof,
            inclusion: inclusion.inclusion,
        };
        let mut rekeyed = pay.prepared.clone();
        if let PrepareStatement::Sigil { nf, .. } = &mut rekeyed.statement {
            *nf = forged.nullifier().digest();
        }
        rekeyed.proof = crate::relations::prepare::PrepareProof(rekeyed.statement.digest());
        assert_eq!(
            refused(&rekeyed, sender, blind, &claimed, &publication),
            violated("sigil does not nullify this state")
        );
        let mut unrotated = claimed.clone();
        unrotated.nf_cur = sender.nf_cur;
        assert_eq!(
            refused(&pay.prepared, sender, blind, &unrotated, &pay.publication),
            violated("claimed state does not match the ratchet")
        );
        let mut unfinalised = claimed.clone();
        unfinalised.pending = sender.pending.clone();
        assert_eq!(
            refused(&pay.prepared, sender, blind, &unfinalised, &pay.publication),
            violated("claimed state does not match the ratchet")
        );
    }
}
