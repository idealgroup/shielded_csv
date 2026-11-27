//! Coin proofs: a coin is among the sent coins of a state whose sigil is
//! published as the first publication of its key — so the coin is finalised.
//! The handoffs a payee completes such a proof from, and their encodings, are
//! in [`crate::claim::coin`].
//!
//! The spec's account coin case builds on a prepared sigil
//! ([`PreparedSigil`], the spec's `π_prep`): the sender proved, before
//! publishing, that the sigil commits to a valid state and that its key was
//! unpublished from the account anchor through the root `ℓ_t`; the statement
//! exposes the sigil, `ℓ_t` and the state's sent-coin accumulator `(R, N)`.
//! [`AccountProver::coin_proof`] then checks the sigil landed under `ℓ_pub`
//! ([`verify_sigil`]) and opens the coin's leaf under `R` at an index below
//! `N`. Nothing in it needs the sender's account: whoever holds the prepared
//! sigil and a publication proof can run it — the payee, from the
//! [`PendingCoin`](crate::claim::coin::PendingCoin) a sender hands it, or the
//! sender itself. The proof is the same either way, and it never depends on
//! the sender's own ratchet.
//!
//! The proof's **statement** is the coin — as its sender appended it to its
//! sent coins, untimed — the accumulator `(R, N)` it is opened under, and
//! `ℓ_pub`, the coin's time ([`CoinProof::time`]): the root containing the
//! finalisation of every coin below `N`. [`CoinProof::credited`] is the coin
//! so timed — what a receiver holds. Every coin one sigil finalises shares
//! `R`, `N` and the time, so the payees of one finalisation can tell they
//! were paid together; nothing else about the sender shows. A finalisation
//! older than the latest can be re-proved under a later sigil of the same
//! account — sent leaves never change — and so carries a later time; a fork
//! rollback that loses that later root rolls the coin back too, and the
//! sender can reissue its proof.
//!
//! The proof also carries the coin's index and opening, which the spec's
//! wrapper would keep inside the circuit: with the recursive proof a stub,
//! [`Mock`]'s [`AccountProver::verify_coin`] redoes the opening, hash-only,
//! so a receiver checks something real.
//!
//! What a receiver checks beyond the proof is the anchor: that it is a root
//! the ledger's validator stands behind (`CoinProof::anchor_is_attested`,
//! in [`crate::claim::coin`], a receiver's check outside the relations), and
//! that it sits in the receiving account's own history
//! ([`super::state_transition::incoming_coin`] in the relation, the wallet's
//! `receive_proof` outside it, both hash-only).
//!
//! The spec's account coin case ([`AccountProver::coin_proof`]): prove
//! `witness.coin` finalised by the prepared sigil's publication.
//!
//! - The prepared sigil verifies: the predecessor, recursively.
//! - [`verify_sigil`]: the sigil itself landed under `published_at`,
//!   which extends the exclusion evidence's root, within `B` blocks of it
//!   — so it is the first publication of its key since the account
//!   anchor, and the state it commits to is finalised.
//! - The coin's leaf opens at `index` under the sent root that state
//!   committed to, below its count: the coin is in the finalised state.
//!
//! The public input is the prover's consensus window `B`. The statement
//! carries the coin, `(R, N)`, `published_at`, and this window.
//!
//! [`verify_sigil`]: super::prepare_sigil::verify_sigil

use serde::{Deserialize, Serialize};

use crate::{
    claim::coin::{Coin, SentCoinsRoot},
    ledger::{
        SigilInclusion, StateRoot,
        accumulator::{HistoryExtension, SentOpening},
    },
    relations::{AccountProver, Mock, prepare_sigil::PreparedSigil},
};

/// [`Mock`]'s proof of the coin relation — the PCD stub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinRelationProof;

impl CoinRelationProof {
    pub fn verify(&self, uniqueness_window: u32) -> bool {
        uniqueness_window != 0
    }
}

/// The spec's coin proof, as handed from whoever proved it to the receiver.
///
/// Serialises to a hex string (like a coin code, just larger) for the
/// handoff; see the `Display`/`FromStr` impls below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct CoinProof<P: AccountProver = Mock> {
    /// The coin as its sender addressed it and appended it to its sent
    /// coins: untimed, the leaf the opening proves.
    pub coin: Coin,
    /// The coin's index in the sender's sent coins.
    pub index: u64,
    /// The opening of `coin`'s leaf at `index` under `sent_root`.
    pub opening: SentOpening,
    /// `R`: the sent-coin root of the state the finalising sigil committed
    /// to, from the prepared sigil's statement.
    pub sent_root: SentCoinsRoot,
    /// `N`: its length; every leaf below it is finalised.
    pub sent_count: u64,
    /// `ℓ_pub`: the root the sigil's publication verified under, the coin's
    /// time.
    pub anchor: StateRoot,
    /// Consensus uniqueness window claimed in the proof statement.
    pub uniqueness_window: u32,
    pub proof: P::CoinProof,
}

/// The private inputs of [`AccountProver::coin_proof`]: a prepared sigil,
/// the evidence that it landed, and the coin's place in the sent coins it
/// exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinWitness<P: AccountProver = Mock> {
    pub prepared: PreparedSigil<P>,
    /// The publication proof of `prepared.sigil`.
    pub publication: SigilInclusion,
    /// `ℓ_pub`: the root `publication` verifies under, which the prover has
    /// seen the validator attest.
    pub published_at: StateRoot,
    /// The consistency proof from `prepared.end` to `published_at`.
    pub chain: HistoryExtension,
    /// The coin, untimed, at `index` in the sent coins `prepared` exposes,
    /// with its `opening` there.
    pub coin: Coin,
    pub index: u64,
    pub opening: SentOpening,
}

impl<P: AccountProver> CoinProof<P> {
    /// The hash-only half of the statement: the coin, untimed as its sender
    /// holds it, opens at `index` under `sent_root`, below `sent_count`.
    /// Part of every prover's [`AccountProver::verify_coin`].
    pub fn opens(&self) -> bool {
        self.coin
            .opens_at(self.index, &self.opening, &self.sent_root, self.sent_count)
    }

    /// The coin's time: the root the finalising sigil's publication verified
    /// under, a ledger state that contains the finalisation of this coin.
    pub fn time(&self) -> StateRoot {
        self.anchor
    }

    /// The coin's `ledgerState` (the spec's Coin field): a ledger state that
    /// contains the sender's finalisation. Fork rollback — the field's
    /// consumer in the spec — waits on fork handling.
    pub fn ledger_state(&self) -> StateRoot {
        self.time()
    }

    /// The coin as a receiver credits and holds it: timed at
    /// [`Self::time`].
    pub fn credited(&self) -> Coin {
        self.coin.anchored(self.time())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::claim::coin::{CoinHandoff, PendingCoin};
    use crate::claim::sigil::Nullifier;
    use crate::relations::RelationError;
    use crate::{
        ledger::StateRoot,
        resource::{
            id::{Address, IDSeed},
            value::Value,
        },
        state::account::AccountState,
        testing::{bundle, sigil},
        vrpc::{FullVrpc, InclusionResponse},
    };

    pub(crate) const B: u32 = crate::parameters::UNIQUENESS_WINDOW;
    pub(crate) const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    pub(crate) fn coin(i: u8) -> Coin {
        Coin {
            identifier: [i; 32],
            recipient: Address([3u8; 32]),
            amount: Value(u64::from(i)),
            anchor: StateRoot::empty(),
        }
    }

    /// A sender that sent `coins`, prepared the sigil over them, and whose
    /// sigil then landed in block 2: the vRPC, the prepared sigil, the
    /// publication and the chain from the exclusion root to it.
    pub(crate) struct Landed {
        pub(crate) vrpc: FullVrpc,
        /// The sender's state over the coins it sent.
        sender: AccountState,
        pub(crate) prepared: PreparedSigil,
        pub(crate) publication: InclusionResponse,
        pub(crate) chain: HistoryExtension,
    }

    pub(crate) fn landed(coins: &[Coin]) -> Landed {
        let (id, mut account) =
            crate::testing::genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
        for coin in coins {
            account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        }
        crate::testing::refresh_account_stub(&mut account);
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.state.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        let signed = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        let ledger_consistency = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .expect("the exclusion root extends the account's ledger state");
        let prepared = MOCK
            .prepare_sigil(
                &account,
                7,
                signed,
                range.root,
                &range.range,
                &ledger_consistency.proof,
            )
            .unwrap();
        vrpc.ingest_block(2, [bundle(&[signed])]);
        let publication = vrpc
            .inclusion(signed.nullifier())
            .expect("sigil was ingested");
        let chain = vrpc
            .root_consistency_between(&prepared.end, &publication.root)
            .expect("the exclusion root precedes the publication")
            .proof;
        Landed {
            vrpc,
            sender: AccountState::new(account.state, Vec::new(), coins.to_vec())
                .expect("the record's coins"),
            prepared,
            publication,
            chain,
        }
    }

    impl Landed {
        pub(crate) fn witness(&self, index: usize) -> CoinWitness {
            CoinWitness {
                prepared: self.prepared.clone(),
                publication: self.publication.inclusion.clone(),
                published_at: self.publication.root,
                chain: self.chain.clone(),
                coin: self.sender.sent_coins()[index],
                index: index as u64,
                opening: self.opening(index),
            }
        }

        fn opening(&self, index: usize) -> SentOpening {
            let count = self.sender.sent_coins().len() as u64;
            self.sender
                .sent_opening(index as u64, count)
                .expect("in range")
        }

        pub(crate) fn pending(&self, index: usize) -> PendingCoin {
            PendingCoin {
                prepared: self.prepared.clone(),
                coin: self.sender.sent_coins()[index],
                index: index as u64,
                opening: self.opening(index),
                receipt: self.prepared.sigil.sig,
            }
        }
    }

    /// The statement is the coin, its place in the sent coins, the sent
    /// accumulator the prepared sigil exposed, and the publication root.
    #[test]
    fn the_statement_is_the_coin_the_sent_coins_and_the_publication_root() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proof = MOCK.coin_proof(landed.witness(1)).unwrap();
        assert!(MOCK.verify_coin(&proof));
        assert_eq!(proof.coin, coin(4));
        assert_eq!(proof.index, 1);
        assert_eq!(proof.sent_root, landed.prepared.sent_root);
        assert_eq!(proof.sent_count, 3);
        assert_eq!(proof.anchor, landed.publication.root);
        assert_eq!(proof.time(), landed.publication.root);
        assert_eq!(proof.credited(), coin(4).anchored(landed.publication.root));
        assert!(proof.credited().is_finalised());
        assert_eq!(
            crate::wire::encode(&proof),
            crate::wire::encode(&(
                proof.coin,
                proof.index,
                proof.opening.clone(),
                proof.sent_root,
                proof.sent_count,
                proof.anchor,
                B,
                CoinRelationProof
            ))
        );
    }

    #[test]
    fn rejects_a_prepared_or_completed_coin_for_another_window() {
        let landed = landed(&[coin(4)]);
        let proof = MOCK.coin_proof(landed.witness(0)).unwrap();
        assert!(MOCK.verify_coin(&proof));
        assert!(
            !Mock {
                uniqueness_window: B + 1
            }
            .verify_coin(&proof)
        );
        assert!(!landed.pending(0).verify(&Mock {
            uniqueness_window: B + 1
        }));
        assert!(matches!(
            Mock {
                uniqueness_window: B + 1
            }
            .coin_proof(landed.witness(0)),
            Err(RelationError::Violated(
                "prepared sigil proof does not verify"
            ))
        ));

        let mut no_window = proof;
        no_window.uniqueness_window = 0;
        assert!(
            !Mock {
                uniqueness_window: 0
            }
            .verify_coin(&no_window)
        );
        let mut pending = landed.pending(0);
        pending.prepared.uniqueness_window = 0;
        assert!(!pending.verify(&Mock {
            uniqueness_window: 0
        }));
    }

    /// Every coin of one finalisation proves under the same prepared sigil
    /// and publication, with the same statement but for the coin.
    #[test]
    fn one_landed_sigil_proves_every_coin_it_finalised() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proofs: Vec<CoinProof> = (0..3)
            .map(|i| MOCK.coin_proof(landed.witness(i)).unwrap())
            .collect();
        for (i, proof) in proofs.iter().enumerate() {
            assert_eq!(proof.coin, landed.sender.sent_coins()[i]);
            assert_eq!(
                (proof.sent_root, proof.sent_count, proof.anchor),
                (proofs[0].sent_root, proofs[0].sent_count, proofs[0].anchor)
            );
        }
    }

    /// The coin has to open, as the untimed leaf it is, at the index the
    /// witness names, against the sent root the prepared sigil exposes:
    /// another index, a coin with any term changed, or a timed coin all fail
    /// to prove, and a proof altered the same way fails to verify.
    #[test]
    fn the_coin_opens_against_the_prepared_sigils_sent_root() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proof = MOCK.coin_proof(landed.witness(1)).unwrap();
        let refused = |witness: CoinWitness| {
            assert!(matches!(
                MOCK.coin_proof(witness),
                Err(RelationError::Violated(
                    "coin does not open below the prepared sigil's sent count"
                ))
            ));
        };

        let mut moved = landed.witness(1);
        moved.index = 0;
        refused(moved);
        let mut swapped = landed.witness(1);
        swapped.coin = coin(5);
        refused(swapped);
        let mut repriced = landed.witness(1);
        repriced.coin.amount = Value(70);
        refused(repriced);
        // A timed coin is not a leaf a sender's accumulator holds.
        let mut timed = landed.witness(1);
        timed.coin.anchor = StateRoot([9u8; 32]);
        refused(timed);

        let mut elsewhere = proof.clone();
        elsewhere.sent_root = SentCoinsRoot([8u8; 32]);
        assert!(!MOCK.verify_coin(&elsewhere));
        let mut beyond = proof.clone();
        beyond.sent_count = 1;
        assert!(!MOCK.verify_coin(&beyond));
    }

    /// A coin at or past the exposed count is not in the finalised state —
    /// the opening is made against the accumulator as the sigil committed
    /// to it, so a later send cannot be smuggled in.
    #[test]
    fn only_coins_below_the_sent_count_prove() {
        let landed = landed(&[coin(4), coin(5)]);
        assert!(MOCK.coin_proof(landed.witness(0)).is_ok());
        assert!(MOCK.coin_proof(landed.witness(1)).is_ok());
        let mut later = landed.sender.clone();
        let sent = later
            .send(Address([3u8; 32]), Value(0))
            .expect("a zero-value send");
        let mut witness = landed.witness(1);
        witness.coin = sent;
        witness.index = 2;
        witness.opening = later.sent_opening(2, 3).unwrap();
        assert!(matches!(
            MOCK.coin_proof(witness),
            Err(RelationError::Violated(
                "coin does not open below the prepared sigil's sent count"
            ))
        ));
    }

    /// The sigil has to have landed: a publication of another sigil, or a
    /// publication root that does not extend the exclusion root, proves no
    /// coin.
    #[test]
    fn the_coin_proves_only_under_its_own_sigils_publication() {
        let landed = landed(&[coin(4)]);
        let mut unchained = landed.witness(0);
        unchained.chain = HistoryExtension::default();
        assert!(matches!(
            MOCK.coin_proof(unchained),
            Err(RelationError::Violated(
                "publication root does not extend the exclusion proof's root"
            ))
        ));

        let mut other = landed.witness(0);
        other.publication.record.commitment =
            crate::claim::sigil::AccountStateCommitment::dummy(99);
        assert!(MOCK.coin_proof(other).is_err());
    }

    /// The wire bytes of both handoffs, of the prepared sigil and of an
    /// account proof, pinned by length and digest: none of them is
    /// otherwise pinned, and each is sent or persisted.
    #[test]
    fn handoff_and_statement_encodings_are_pinned() {
        let pin = |bytes: Vec<u8>| {
            (
                bytes.len(),
                hex::encode(crate::hash::hash(crate::hash::Untagged, &[&bytes])),
            )
        };
        let landed = landed(&[coin(5), coin(4)]);
        let proof = MOCK.coin_proof(landed.witness(1)).unwrap();
        let pending = landed.pending(1);
        let (_, account) =
            crate::testing::genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());

        let handoff = CoinHandoff::Proof(Box::new(proof.clone()));
        assert_eq!(
            proof.to_string(),
            hex::encode(crate::wire::encode(&handoff))
        );
        assert_eq!(
            pin(crate::wire::encode(&handoff)),
            (
                1322,
                "70988c9552423a7acb7bdb1d0c549ef3c41bed6ddeb26a492f5fac49f90f1d28".to_string()
            )
        );
        let handoff = CoinHandoff::Pending(Box::new(pending.clone()));
        assert_eq!(
            pending.to_string(),
            hex::encode(crate::wire::encode(&handoff))
        );
        assert_eq!(
            pin(crate::wire::encode(&handoff)),
            (
                1549,
                "3c6759d87bfd2f477ab6f23caa92d09d61d1932f6cb00cfaff4c9533a100a44f".to_string()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&landed.prepared)),
            (
                230,
                "8d29d814ed483fac30eac77c6cabd71ae9137da9c8d6d5273436407193892f27".to_string()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&account.proof)),
            (
                132,
                "da4dfc66c8289e23fb3a8b25e7c872ad22a606e4a3be1669997d707646d3bfd7".to_string()
            )
        );
    }
}
