//! Prepared sigils: everything about a sigil that does not depend on where it
//! lands, proved by the sender before publication, and the publication check
//! that completes it afterwards.
//!
//! The spec's `verifySigil` used to check a sigil whole, at the ratchet:
//! that it nullifies the state's key and opens to the state, that the key
//! was unpublished from the account anchor through some root `ℓ_t`, and that
//! the sigil landed within `B` blocks of `ℓ_t`. Only the last needs the sigil
//! on the ledger. The spec therefore splits it:
//!
//! - [`AccountProver::prepare_sigil`], the spec's `PrepareSigil`, is proved
//!   by the sender as soon as the sigil is signed. It recursively verifies the account's
//!   validity proof, ties the sigil to the state and checks the exclusion
//!   range, and its statement, a [`PreparedSigil`], exposes the sigil, `ℓ_t`
//!   and the state's sent-coin accumulator. It is not a transition: it
//!   produces no account state.
//! - [`verify_sigil`], the spec's `verifySigil`, takes that statement and a
//!   publication proof, and checks the sigil landed under `ℓ_pub`, that
//!   `ℓ_pub` extends `ℓ_t`, and that it did so within `B` blocks. It reads no
//!   account state, so anyone holding the prepared sigil can run it once the
//!   sigil is published.
//!
//! Two relations build on the pair: the sender's
//! [`AccountProver::ratchet`], whose predecessor proof is the prepared sigil
//! rather than the account proof, and the coin proof
//! ([`AccountProver::coin_proof`]), which anyone the sender handed the
//! prepared sigil to — the payee, say — completes once the sigil lands,
//! without the sender's ratchet. A sender can thus pay and go offline.
//!
//! [`AccountProver::prepare_sigil`] proves, before publication, that `sigil`
//! (ξ) finalises the account `account` (Σ) once it lands, with `blind`
//! opening ξ's commitment and `range` the exclusion evidence for Σ's key,
//! checked under `end`.
//!
//! - The current Rust checks validate Σ's ledger root against the account
//!   proof statement, and the legacy account proof metadata.
//!   PCD must recursively verify the predecessor statement and check that Σ
//!   opens its commitment and matches its ledger root.
//! - `ξ.pubkey == Σ.pubkey` — ξ nullifies exactly this state. The two are
//!   independently suppliable witnesses, so the equality needs checking.
//! - `ξ.msg == cm(Σ, blind)` — ξ's commitment opens to Σ's plaintext fields,
//!   which is what ties every field of Σ, not just its pubkey, to what is
//!   published on-chain. PCD must use the same Σ for both openings. The
//!   account and sigil commitments may use different blinds.
//! - `ξ.anchor == end` — consensus freshness and exclusion freshness
//!   refer to the same root.
//! - `range` proves Σ's key absent from Σ's own anchor through the newest
//!   block of `end` ([`super::exclusion::check_exclusion`]); that root
//!   is `ℓ_t`.
//! - `ledger_consistency` proves `ℓ_t` extends Σ's `ledgerState`. Together
//!   with `verify_sigil`'s link to the publication root, this binds every
//!   received coin in Σ to the publication history even without a ratchet.
//!   The witness stays private; the prepared statement exposes no new root.
//!
//! The prover's window is the consensus uniqueness window `B` the tiles were
//! cut to: the ledger's rule, held by the verifier, never read off a witness.
//! It returns the statement a verifier reads, or the first violated
//! constraint.

use serde::{Deserialize, Serialize};

use crate::{
    claim::{coin::CoinAccumulatorRoot, sigil::Sigil},
    ledger::{
        SigilInclusion, StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
    },
    relations::{AccountProver, Mock, RelationError, ensure},
};

/// [`Mock`]'s proof of [`AccountProver::prepare_sigil`] — the PCD stub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareSigilProof;

impl PrepareSigilProof {
    pub(crate) fn verify(&self, _statement: &PreparedSigil, uniqueness_window: u32) -> bool {
        uniqueness_window != 0
    }
}

/// The spec's `π_prep`: the statement of an
/// [`AccountProver::prepare_sigil`] proof, which is all that a verifier
/// reads. Everything else about the state the sigil commits to stays private — its anchor included, which is the publication
/// root of the account's previous sigil and would link this finalisation's
/// payees to the previous one's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct PreparedSigil<P: AccountProver = Mock> {
    /// The sigil `ξ`, signed over the state's commitment.
    pub sigil: Sigil,
    /// `ℓ_t`: the root the exclusion evidence was checked under, which the
    /// sigil's publication must extend ([`verify_sigil`]).
    pub end: StateRoot,
    /// `t = h(ℓ_t)`: the ordinal of `end`'s newest block, the last one the
    /// exclusion evidence covered, located under `end` by the range's
    /// opening of it. The publication must follow it by at most `B` blocks.
    pub end_ordinal: u64,
    /// The committed state's sent-coin root `R`: what a coin proof opens the
    /// coin against.
    pub sent_root: CoinAccumulatorRoot,
    /// Its length `N`: every leaf below it is finalised once the sigil lands.
    pub sent_count: u64,
    /// Consensus uniqueness window claimed for exclusion coverage.
    pub uniqueness_window: u32,
    pub proof: P::SigilProof,
}

/// The spec's `verifySigil`: check that `prepared`'s sigil landed, as
/// `publication` proves under `published_at` (`ℓ_pub`), close enough after
/// the exclusion evidence for the two to compose — so the sigil is the first
/// publication of its key at or after the account anchor.
///
/// - `publication` proves the sigil — same key, commitment, anchor and
///   public nonce — landed under `published_at`, its block that root's
///   newest leaf ([`super::publication::check_publication`]). The signature
///   is the caller's to match
///   ([`InclusionResponse::matches_sigil`](crate::vrpc::InclusionResponse::matches_sigil)).
/// - `chain` proves `published_at` an append-only extension of
///   `prepared.end` (`ℓ_t`) and authenticates the number of blocks appended.
///   The verified gap and publication ordinal determine the exclusion ordinal.
/// - The sigil landed at most `B` blocks after `ℓ_t`'s newest block, `B`
///   being `prover`'s window, the consensus rule the verifier holds.
///
/// `prover` decides the prepared predecessor
/// ([`AccountProver::verify_prepared`]) before publication is checked.
/// Nothing here reads account state.
pub fn verify_sigil(
    prepared: &PreparedSigil,
    publication: &SigilInclusion,
    published_at: &StateRoot,
    chain: &MmrConsistencyProof,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        prover.verify_prepared(prepared),
        "prepared sigil proof does not verify",
    )?;
    super::publication::check_publication(
        &prepared.sigil.published(),
        prepared.end_ordinal,
        publication,
        published_at,
        prover.uniqueness_window,
    )?;
    let gap =
        MmrAccumulator::verified_extension(&published_at.digest(), &prepared.end.digest(), chain)
            .ok_or(RelationError::Violated(
            "publication root does not extend the exclusion proof's root",
        ))?;
    ensure(
        publication.block.ordinal.checked_sub(gap) == Some(prepared.end_ordinal),
        "exclusion ordinal does not match the authenticated history",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::state_transition::Account;
    use crate::{
        claim::sigil::Nullifier,
        resource::id::IDSeed,
        vrpc::{FullVrpc, InclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse},
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    /// A genesis account at the genesis root, a vRPC one filler block in,
    /// the account's exclusion range from birth to that block, and its sigil
    /// signed against the range's root — the state a wallet is in right
    /// after `finalise`.
    fn prepared_from_birth() -> (
        FullVrpc,
        crate::resource::id::ID,
        Account,
        Sigil,
        RangeNonInclusionResponse,
        PreparedSigil,
    ) {
        let (id, account) =
            crate::testing::genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_000)])],
        );
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.state.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        let prepared = MOCK
            .prepare_sigil(
                &account,
                7,
                sigil,
                range.root,
                &range.range,
                &vrpc
                    .root_consistency_between(&account.state.ledger_state, &range.root)
                    .unwrap()
                    .proof,
            )
            .unwrap();
        (vrpc, id, account, sigil, range, prepared)
    }

    /// Land `sigil` in the vRPC's next block and return its publication
    /// proof with the consistency proof from `from` to the publication root.
    fn land(
        vrpc: &mut FullVrpc,
        height: u32,
        sigil: Sigil,
        from: &StateRoot,
    ) -> (InclusionResponse, RootConsistencyResponse) {
        assert_eq!(
            vrpc.ingest_block(height, [crate::testing::bundle(&[sigil])])
                .accepted,
            1
        );
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let chain = vrpc
            .root_consistency_between(from, &publication.root)
            .expect("the exclusion root precedes the publication");
        (publication, chain)
    }

    /// The statement is the sigil, the exclusion root and its ordinal, and
    /// the state's sent-coin accumulator; nothing else about the state.
    #[test]
    fn the_statement_is_the_sigil_the_exclusion_end_and_the_sent_coins() {
        let (_vrpc, _id, account, sigil, range, prepared) = prepared_from_birth();
        assert_eq!(prepared.sigil, sigil);
        assert_eq!(prepared.end, range.root);
        assert_eq!(prepared.end_ordinal, 1);
        assert_eq!(prepared.sent_root, account.state.sent_root());
        assert_eq!(prepared.sent_count, 0);
        assert!(MOCK.verify_prepared(&prepared));
        assert_eq!(
            crate::wire::encode(&prepared),
            crate::wire::encode(&(
                sigil,
                range.root,
                1u64,
                account.state.sent_root(),
                0u64,
                B,
                PrepareSigilProof
            ))
        );
    }

    #[test]
    fn rejects_an_account_proof_for_another_window() {
        let (vrpc, _, account, sigil, range, prepared) = prepared_from_birth();
        let ancestry = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .unwrap();
        assert!(MOCK.verify_prepared(&prepared));
        assert!(matches!(
            Mock {
                uniqueness_window: B + 1
            }
            .prepare_sigil(
                &account,
                7,
                sigil,
                range.root,
                &range.range,
                &ancestry.proof
            ),
            Err(RelationError::Violated(
                "account validity proof does not verify"
            ))
        ));
    }

    #[test]
    fn prepares_when_the_account_already_holds_the_exclusion_root() {
        let (vrpc, id, account, _, range, _) = prepared_from_birth();
        let ancestry = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .unwrap();
        let mut claimed = account.state.clone();
        claimed.ledger_state = range.root;
        let account = MOCK
            .update_ledger(account, claimed, ancestry.proof)
            .unwrap();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        let prepared = MOCK
            .prepare_sigil(
                &account,
                7,
                sigil,
                range.root,
                &range.range,
                &MmrConsistencyProof::identity(),
            )
            .unwrap();
        assert_eq!(prepared.end, range.root);
    }

    /// Both accounts are reached through genuine ledger-state transitions.
    /// One follows a competing fork; the other is ahead of the exclusion
    /// endpoint on the same history. Neither can hide that state behind
    /// genuine exclusion evidence from the older, honest history.
    #[test]
    fn rejects_account_histories_outside_the_exclusion_endpoint() {
        let (mut vrpc, id, account, _, range, _) = prepared_from_birth();
        let genesis = account.state.ledger_state;
        let honest_ancestry = vrpc
            .root_consistency_between(&genesis, &range.root)
            .unwrap();
        let mut fork = crate::testing::range_vrpc();
        fork.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(2_000_000)])],
        );
        let fork_root = fork.non_inclusion(Nullifier::RESERVED).root;
        assert_ne!(fork_root, range.root);
        let fork_ancestry = fork.root_consistency_between(&genesis, &fork_root).unwrap();
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_001)])],
        );
        let later_root = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let later_ancestry = vrpc
            .root_consistency_between(&genesis, &later_root)
            .unwrap();

        for (root, ancestry) in [
            (fork_root, fork_ancestry.proof),
            (later_root, later_ancestry.proof),
        ] {
            let mut claimed = account.state.clone();
            claimed.ledger_state = root;
            let divergent = MOCK
                .update_ledger(account.clone(), claimed, ancestry)
                .unwrap();
            assert!(divergent.verify(&MOCK));
            let sigil = id
                .genesis_privkey()
                .sign_account_state(&divergent.state.commit(7), range.root.digest());
            // The exclusion path itself remains valid. Only the missing
            // account-history binding should reject this preparation.
            for witness in [&honest_ancestry.proof, &MmrConsistencyProof::identity()] {
                assert_eq!(
                    MOCK.prepare_sigil(&divergent, 7, sigil, range.root, &range.range, witness),
                    Err(RelationError::Violated(
                        "exclusion root does not extend the account's ledger state"
                    ))
                );
            }
        }
    }

    #[test]
    fn rejects_a_missing_history_proof_for_a_newer_exclusion_root() {
        let (_vrpc, _id, account, sigil, range, _) = prepared_from_birth();
        assert_eq!(
            MOCK.prepare_sigil(
                &account,
                7,
                sigil,
                range.root,
                &range.range,
                &MmrConsistencyProof::identity()
            ),
            Err(RelationError::Violated(
                "exclusion root does not extend the account's ledger state"
            ))
        );
    }

    #[test]
    #[should_panic(expected = "does not nullify this state")]
    fn rejects_a_sigil_that_nullifies_a_different_key() {
        let (vrpc, _id, account, _sigil, range, _) = prepared_from_birth();
        let other =
            crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[2u8; 32]).unwrap());
        let sigil = other.sign_account_state(&account.state.commit(7), range.root.digest());
        MOCK.prepare_sigil(
            &account,
            7,
            sigil,
            range.root,
            &range.range,
            &vrpc
                .root_consistency_between(&account.state.ledger_state, &range.root)
                .unwrap()
                .proof,
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "does not open to the finalised state")]
    fn rejects_a_sigil_whose_commitment_does_not_open_to_the_state() {
        let (vrpc, _id, account, sigil, range, _) = prepared_from_birth();
        // Checked against a different blind than the one signed over.
        MOCK.prepare_sigil(
            &account,
            99,
            sigil,
            range.root,
            &range.range,
            &vrpc
                .root_consistency_between(&account.state.ledger_state, &range.root)
                .unwrap()
                .proof,
        )
        .unwrap();
    }

    /// The range has to start at the account's own anchor: one that skips
    /// the block right after it is refused, however well its tiles verify.
    #[test]
    #[should_panic(expected = "does not verify under its own root")]
    fn rejects_a_range_that_does_not_start_at_the_account_anchor() {
        let (mut vrpc, id, account, _, _, _) = prepared_from_birth();
        let later = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_001)])],
        );
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.state.pubkey), &later)
            .expect("a real range within retention");
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        MOCK.prepare_sigil(
            &account,
            7,
            sigil,
            range.root,
            &range.range,
            &vrpc
                .root_consistency_between(&account.state.ledger_state, &range.root)
                .unwrap()
                .proof,
        )
        .unwrap();
    }

    /// Once the sigil lands, the prepared statement and the publication
    /// proof are all `verify_sigil` needs.
    #[test]
    fn a_landed_prepared_sigil_verifies_from_its_statement_alone() {
        let (mut vrpc, _id, _, sigil, _, prepared) = prepared_from_birth();
        let (publication, chain) = land(&mut vrpc, 2, sigil, &prepared.end);
        verify_sigil(
            &prepared,
            &publication.inclusion,
            &publication.root,
            &chain.proof,
            &MOCK,
        )
        .unwrap();
    }

    #[test]
    fn rejects_an_exclusion_ordinal_inconsistent_with_the_authenticated_gap() {
        let (mut vrpc, _id, _, sigil, _, mut prepared) = prepared_from_birth();
        let (publication, chain) = land(&mut vrpc, 2, sigil, &prepared.end);
        prepared.end_ordinal -= 1;
        assert_eq!(
            verify_sigil(
                &prepared,
                &publication.inclusion,
                &publication.root,
                &chain.proof,
                &MOCK
            ),
            Err(RelationError::Violated(
                "exclusion ordinal does not match the authenticated history"
            ))
        );
    }

    /// The publication must be of the prepared sigil itself, not another
    /// transition under its key.
    #[test]
    #[should_panic(expected = "publication proof does not match the signed sigil")]
    fn rejects_a_publication_of_another_sigil_under_the_key() {
        let (mut vrpc, id, account, _, _, prepared) = prepared_from_birth();
        let other = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(99), prepared.end.digest());
        let (publication, chain) = land(&mut vrpc, 2, other, &prepared.end);
        verify_sigil(
            &prepared,
            &publication.inclusion,
            &publication.root,
            &chain.proof,
            &MOCK,
        )
        .unwrap();
    }

    /// The publication root has to extend the root the exclusion evidence
    /// was checked under: a publication in another ledger's history, or a
    /// missing chain, is refused.
    #[test]
    fn rejects_a_publication_root_that_does_not_extend_the_exclusion_root() {
        let (mut vrpc, _id, _, sigil, _, prepared) = prepared_from_birth();
        let (publication, _chain) = land(&mut vrpc, 2, sigil, &prepared.end);
        assert!(matches!(
            verify_sigil(
                &prepared,
                &publication.inclusion,
                &publication.root,
                &MmrConsistencyProof::identity(),
                &MOCK
            ),
            Err(RelationError::Violated(
                "publication root does not extend the exclusion proof's root"
            ))
        ));
    }

    /// The latest landing consensus admits, at `A = B`, still verifies: the
    /// sigil anchors at the range's root `t`, ingest takes it while
    /// `n − t <= A`, and the bound here composes while `n − t <= B`.
    #[test]
    fn verifies_a_sigil_landing_a_equal_to_b_blocks_after_its_range() {
        let b = 3;
        let (id, mut account) =
            crate::testing::genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
        account.proof.uniqueness_window = b;
        let mut vrpc = FullVrpc::new(crate::vrpc::VrpcConfig {
            uniqueness_window: b,
            max_anchor_age: b,
            retention: 4 * b,
        });
        vrpc.ingest_block(
            1,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_000)])],
        );
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.state.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        let ancestry = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .unwrap();
        let prepared = Mock {
            uniqueness_window: b,
        }
        .prepare_sigil(
            &account,
            7,
            sigil,
            range.root,
            &range.range,
            &ancestry.proof,
        )
        .unwrap();
        for k in 0..b - 1 {
            let now = vrpc.non_inclusion(Nullifier::RESERVED).root;
            let filler = crate::testing::sigil_anchored(1_000_001 + u128::from(k), now);
            vrpc.ingest_block(2 + k, [crate::testing::bundle(&[filler])]);
        }
        let (publication, chain) = land(&mut vrpc, 1 + b, sigil, &prepared.end);
        assert_eq!(
            publication.inclusion.block.ordinal - prepared.end_ordinal,
            u64::from(b)
        );
        verify_sigil(
            &prepared,
            &publication.inclusion,
            &publication.root,
            &chain.proof,
            &Mock {
                uniqueness_window: b,
            },
        )
        .unwrap();
    }
    #[test]
    fn preparation_requires_the_sigil_anchor_to_equal_the_exclusion_endpoint() {
        let (mut vrpc, id, account, _, range, prepared) = prepared_from_birth();
        vrpc.ingest_block(
            2,
            [crate::testing::bundle(&[crate::testing::sigil(1_000_001)])],
        );
        let newer = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let ancestry = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .unwrap();
        // Both a newer anchor (late completion/premature expiry) and an older
        // one break the equality; neither is an admissible preparation witness.
        for anchor in [newer, StateRoot::genesis()] {
            let sigil = id
                .genesis_privkey()
                .sign_account_state(&account.state.commit(7), anchor.digest());
            assert_eq!(
                MOCK.prepare_sigil(
                    &account,
                    7,
                    sigil,
                    range.root,
                    &range.range,
                    &ancestry.proof
                ),
                Err(RelationError::Violated(
                    "sigil anchor is not the exclusion endpoint"
                ))
            );
            let mut altered = prepared.clone();
            altered.sigil = sigil;
            assert!(
                !MOCK.verify_prepared(&altered),
                "handoff verification also enforces the public equality"
            );
        }
    }
}
