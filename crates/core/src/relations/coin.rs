//! Coin proofs: a coin is among the sent coins of a state whose sigil is
//! published as the first publication of its key — so the coin is finalised
//! — and the handoff a payee completes such a proof from.
//!
//! The spec's account coin case builds on a prepared sigil
//! ([`PreparedSigil`], the spec's `π_prep`): the sender proved, before
//! publishing, that the sigil commits to a valid state and that its key was
//! unpublished from the account anchor through the root `ℓ_t`; the statement
//! exposes the sigil, `ℓ_t` and the state's sent-coin accumulator `(R, N)`.
//! [`CoinProof::prove`] then checks the sigil landed under `ℓ_pub`
//! ([`verify_sigil`]) and opens the coin's leaf under `R` at an index below
//! `N`. Nothing in it needs the sender's account: whoever holds the prepared
//! sigil and a publication proof can run it. A [`PendingCoin`] is what a
//! sender hands a payee for that — the prepared sigil, the coin, its opening
//! and the receipt that promises the sigil will land — and
//! [`PendingCoin::complete`] turns it into the coin proof once it has. A
//! sender that stays online can complete the proof itself; the proof is the
//! same either way, and it never depends on the sender's own ratchet.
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
//! [`CoinProof::verify`] redoes the opening, hash-only, so a receiver checks
//! something real.
//!
//! What a receiver checks beyond the proof is the anchor: that it is a root
//! the ledger's validator stands behind ([`CoinProof::anchor_is_attested`],
//! a signature check made outside the relations), and that it sits in the
//! receiving account's own history
//! ([`super::state_transition::incoming_coin`] in the relation, the wallet's
//! `receive_proof` outside it, both hash-only).

use serde::{Deserialize, Serialize};

use crate::{
    claim::{
        coin::{Coin, CoinAccumulatorRoot},
        sigil::{Nullifier, Signature},
    },
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof, MmrInclusionProof},
    },
    relations::{
        RelationError, ensure,
        prepare_sigil::{PreparedSigil, verify_sigil},
    },
    validator::AttestedRoot,
    vrpc::InclusionResponse,
};

/// The recursive proof of the coin relation — the PCD stub.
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
pub struct CoinProof {
    /// The coin as its sender addressed it and appended it to its sent
    /// coins: untimed, the leaf the opening proves.
    pub coin: Coin,
    /// The coin's index in the sender's sent coins.
    pub index: u64,
    /// The MMR opening of `coin`'s leaf at `index` under `sent_root`.
    pub opening: MmrInclusionProof,
    /// `R`: the sent-coin root of the state the finalising sigil committed
    /// to, from the prepared sigil's statement.
    pub sent_root: CoinAccumulatorRoot,
    /// `N`: its length; every leaf below it is finalised.
    pub sent_count: u64,
    /// `ℓ_pub`: the root the sigil's publication verified under, the coin's
    /// time.
    pub anchor: StateRoot,
    /// Consensus uniqueness window claimed in the proof statement.
    pub uniqueness_window: u32,
    pub proof: CoinRelationProof,
}

/// The private inputs of [`CoinProof::prove`]: a prepared sigil, the
/// evidence that it landed, and the coin's place in the sent coins it
/// exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinWitness {
    pub prepared: PreparedSigil,
    /// The publication proof of `prepared.sigil`.
    pub publication: InclusionResponse,
    /// `ℓ_pub`: the root `publication` verifies under, which the prover has
    /// seen the validator attest.
    pub published_at: StateRoot,
    /// The consistency proof from `prepared.end` to `published_at`.
    pub chain: MmrConsistencyProof,
    /// The coin, untimed, at `index` in the sent coins `prepared` exposes,
    /// with its `opening` there.
    pub coin: Coin,
    pub index: u64,
    pub opening: MmrInclusionProof,
}

impl CoinProof {
    /// The spec's account coin case: prove `witness.coin` finalised by the
    /// prepared sigil's publication.
    ///
    /// - The prepared sigil verifies: the predecessor, recursively.
    /// - [`verify_sigil`]: the sigil itself landed under `published_at`,
    ///   which extends the exclusion evidence's root, within `B` blocks of it
    ///   — so it is the first publication of its key since the account
    ///   anchor, and the state it commits to is finalised.
    /// - The coin's leaf opens at `index` under the sent root that state
    ///   committed to, below its count: the coin is in the finalised state.
    ///
    /// `uniqueness_window` is the consensus window `B`, a public input. The
    /// statement carries the coin, `(R, N)`, `published_at`, and this window.
    pub fn prove(witness: CoinWitness, uniqueness_window: u32) -> Result<Self, RelationError> {
        let CoinWitness {
            prepared,
            publication,
            published_at,
            chain,
            coin,
            index,
            opening,
        } = witness;
        verify_sigil(
            &prepared,
            &publication,
            &published_at,
            &chain,
            uniqueness_window,
        )?;
        let proof = Self {
            coin,
            index,
            opening,
            sent_root: prepared.sent_root,
            sent_count: prepared.sent_count,
            anchor: published_at,
            uniqueness_window,
            proof: CoinRelationProof,
        };
        ensure(
            proof.opens(),
            "coin does not open below the prepared sigil's sent count",
        )?;
        Ok(proof)
    }

    /// The hash-only half of the statement: the coin, untimed as its sender
    /// holds it, opens at `index` under `sent_root`, below `sent_count`.
    fn opens(&self) -> bool {
        !self.coin.is_finalised()
            && self.index < self.sent_count
            && MmrAccumulator::verify_inclusion_at(
                &self.sent_root.digest(),
                &self.coin.outgoing_leaf(),
                self.index,
                &self.opening,
            )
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

    /// The spec's "recursively verify incoming coin proof π_c": the proof
    /// holds (the PCD stub), the statement uses the verifier's consensus
    /// window, and the coin's leaf opens at `index` against the
    /// sent root below the count the statement carries
    /// ([`MmrAccumulator::verify_inclusion_at`]). All hash-only, so a
    /// relation can make them; whether the anchor is real is the receiver's
    /// check, out of circuit.
    pub fn verify(&self, uniqueness_window: u32) -> bool {
        self.uniqueness_window == uniqueness_window
            && self.proof.verify(uniqueness_window)
            && self.opens()
    }

    /// Whether the coin's `anchor` is a root the ledger's validator stands
    /// behind: `consistency` must prove the attested `tip` an append-only
    /// extension of it — the identity proof when the two are the same root.
    ///
    /// This is a receiver's own check, made outside the relations: it rests
    /// on a validator's attestation, which none of them do. The relations tie
    /// the anchor to the receiving account's own ledger state instead
    /// ([`super::state_transition::incoming_coin`]).
    pub fn anchor_is_attested(
        &self,
        tip: &AttestedRoot,
        consistency: &MmrConsistencyProof,
    ) -> bool {
        MmrAccumulator::verify_consistency(&tip.root().digest(), &self.anchor.digest(), consistency)
    }
}

/// What a sender hands a payee before its sigil lands: everything but the
/// publication proof, which the payee fetches once the sigil is published
/// and completes the coin proof with ([`Self::complete`]). The sender can
/// go offline as soon as it is delivered.
///
/// The receipt is the admitting party's signature over the sigil
/// ([`crate::claim::sigil::verify_receipt`]), its promise that the sigil
/// will land: with it the payee holds the same preconfirmation the sender
/// does. It settles which sigil will land under the key, since the admitting
/// party admits one sigil per nullifier, but it is a promise, not evidence:
/// nothing is credited until the publication proof completes the coin proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCoin {
    pub prepared: PreparedSigil,
    /// The coin, untimed, at `index` in the sent coins `prepared` exposes.
    pub coin: Coin,
    pub index: u64,
    pub opening: MmrInclusionProof,
    pub receipt: Signature,
}

impl PendingCoin {
    /// What a payee checks on delivery: the prepared sigil verifies and the
    /// coin opens under the sent coins it exposes, below their count. The
    /// receipt is checked by the payee against the key its network pins,
    /// which no relation holds.
    pub fn verify(&self, uniqueness_window: u32) -> bool {
        self.prepared.verify(uniqueness_window)
            && self.opens_under(&self.prepared.sent_root, self.prepared.sent_count)
    }

    /// Whether the coin opens under the sent-coin root `root` of length
    /// `count`, at an index below it: the part of [`Self::verify`] that needs
    /// no proof, so a payee holding the `R` and `N` of a prepared sigil it
    /// verified can check another handoff on that sigil against them.
    pub fn opens_under(&self, root: &CoinAccumulatorRoot, count: u64) -> bool {
        !self.coin.is_finalised()
            && self.index < count
            && MmrAccumulator::verify_inclusion_at(
                &root.digest(),
                &self.coin.outgoing_leaf(),
                self.index,
                &self.opening,
            )
    }

    /// The key the sigil exposes: what the payee looks up on the ledger.
    pub fn nullifier(&self) -> Nullifier {
        self.prepared.sigil.nullifier()
    }

    /// The coin proof, once the sigil landed: `publication` proves it under
    /// `published_at`, which `chain` proves an extension of the exclusion
    /// evidence's root ([`CoinProof::prove`]).
    pub fn complete(
        self,
        publication: InclusionResponse,
        published_at: StateRoot,
        chain: MmrConsistencyProof,
        uniqueness_window: u32,
    ) -> Result<CoinProof, RelationError> {
        CoinProof::prove(
            CoinWitness {
                prepared: self.prepared,
                publication,
                published_at,
                chain,
                coin: self.coin,
                index: self.index,
                opening: self.opening,
            },
            uniqueness_window,
        )
    }
}

/// What a sender hands over for one coin: the proof, or the pending coin
/// the payee completes. One wire encoding covers both, tagged, so neither
/// can be read as the other. Boxed: either carries whole Merkle paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoinHandoff {
    Proof(Box<CoinProof>),
    Pending(Box<PendingCoin>),
}

/// [`CoinHandoff`] by reference, encoding identically, so a proof or pending
/// coin can be written without cloning it.
#[derive(Serialize)]
enum CoinHandoffRef<'a> {
    Proof(&'a CoinProof),
    Pending(&'a PendingCoin),
}

impl CoinHandoff {
    /// The coin handed over.
    pub fn coin(&self) -> &Coin {
        match self {
            Self::Proof(proof) => &proof.coin,
            Self::Pending(pending) => &pending.coin,
        }
    }
}

/// The handoff was not a hex-encoded coin proof or pending coin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCoinProofError;
impl std::fmt::Display for ParseCoinProofError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a valid coin proof")
    }
}
impl std::error::Error for ParseCoinProofError {}

fn write_hex<T: Serialize>(value: &T, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&hex::encode(crate::wire::encode(value)))
}

impl std::fmt::Display for CoinHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(self, f)
    }
}

impl std::str::FromStr for CoinHandoff {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        let bytes = hex::decode(s.trim()).map_err(|_| ParseCoinProofError)?;
        crate::wire::decode_exact(&bytes).ok_or(ParseCoinProofError)
    }
}

impl std::fmt::Display for CoinProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(&CoinHandoffRef::Proof(self), f)
    }
}

impl std::str::FromStr for CoinProof {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        match s.parse()? {
            CoinHandoff::Proof(proof) => Ok(*proof),
            CoinHandoff::Pending(_) => Err(ParseCoinProofError),
        }
    }
}

impl std::fmt::Display for PendingCoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(&CoinHandoffRef::Pending(self), f)
    }
}

impl std::str::FromStr for PendingCoin {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        match s.parse()? {
            CoinHandoff::Pending(pending) => Ok(*pending),
            CoinHandoff::Proof(_) => Err(ParseCoinProofError),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ledger::StateRoot,
        relations::prepare_sigil::prepare_sigil,
        resource::{
            id::{Address, IDSeed},
            value::Value,
        },
        state::account::account_state::sent_coin_opening,
        testing::{attested, bundle, sigil, validator_key},
        vrpc::FullVrpc,
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

    fn coin(i: u8) -> Coin {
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
    struct Landed {
        vrpc: FullVrpc,
        coins: Vec<Coin>,
        prepared: PreparedSigil,
        publication: InclusionResponse,
        chain: MmrConsistencyProof,
    }

    fn landed(coins: &[Coin]) -> Landed {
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
        let prepared =
            prepare_sigil(&account, 7, signed, &range, &ledger_consistency.proof, B).unwrap();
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
            coins: coins.to_vec(),
            prepared,
            publication,
            chain,
        }
    }

    impl Landed {
        fn witness(&self, index: usize) -> CoinWitness {
            CoinWitness {
                prepared: self.prepared.clone(),
                publication: self.publication.clone(),
                published_at: self.publication.root,
                chain: self.chain.clone(),
                coin: self.coins[index],
                index: index as u64,
                opening: sent_coin_opening(&self.coins, index).expect("in range"),
            }
        }

        fn pending(&self, index: usize) -> PendingCoin {
            PendingCoin {
                prepared: self.prepared.clone(),
                coin: self.coins[index],
                index: index as u64,
                opening: sent_coin_opening(&self.coins, index).expect("in range"),
                receipt: self.prepared.sigil.sig,
            }
        }
    }

    /// The statement is the coin, its place in the sent coins, the sent
    /// accumulator the prepared sigil exposed, and the publication root.
    #[test]
    fn the_statement_is_the_coin_the_sent_coins_and_the_publication_root() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proof = CoinProof::prove(landed.witness(1), B).unwrap();
        assert!(proof.verify(B));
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
        let proof = CoinProof::prove(landed.witness(0), B).unwrap();
        assert!(proof.verify(B));
        assert!(!proof.verify(B + 1));
        assert!(!landed.pending(0).verify(B + 1));
        assert!(matches!(
            CoinProof::prove(landed.witness(0), B + 1),
            Err(RelationError::Violated(
                "prepared sigil proof does not verify"
            ))
        ));

        let mut no_window = proof;
        no_window.uniqueness_window = 0;
        assert!(!no_window.verify(0));
        let mut pending = landed.pending(0);
        pending.prepared.uniqueness_window = 0;
        assert!(!pending.verify(0));
    }

    /// Every coin of one finalisation proves under the same prepared sigil
    /// and publication, with the same statement but for the coin.
    #[test]
    fn one_landed_sigil_proves_every_coin_it_finalised() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proofs: Vec<CoinProof> = (0..3)
            .map(|i| CoinProof::prove(landed.witness(i), B).unwrap())
            .collect();
        for (i, proof) in proofs.iter().enumerate() {
            assert_eq!(proof.coin, landed.coins[i]);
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
        let proof = CoinProof::prove(landed.witness(1), B).unwrap();
        let refused = |witness: CoinWitness| {
            assert!(matches!(
                CoinProof::prove(witness, B),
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
        elsewhere.sent_root = CoinAccumulatorRoot([8u8; 32]);
        assert!(!elsewhere.verify(B));
        let mut beyond = proof.clone();
        beyond.sent_count = 1;
        assert!(!beyond.verify(B));
    }

    /// A coin at or past the exposed count is not in the finalised state —
    /// the opening is made against the accumulator as the sigil committed
    /// to it, so a later send cannot be smuggled in.
    #[test]
    fn only_coins_below_the_sent_count_prove() {
        let landed = landed(&[coin(4), coin(5)]);
        assert!(CoinProof::prove(landed.witness(0), B).is_ok());
        assert!(CoinProof::prove(landed.witness(1), B).is_ok());
        let later = [coin(4), coin(5), coin(6)];
        let mut witness = landed.witness(1);
        witness.coin = later[2];
        witness.index = 2;
        witness.opening = sent_coin_opening(&later, 2).unwrap();
        assert!(matches!(
            CoinProof::prove(witness, B),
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
        unchained.chain = MmrConsistencyProof::identity();
        assert!(matches!(
            CoinProof::prove(unchained, B),
            Err(RelationError::Violated(
                "publication root does not extend the exclusion proof's root"
            ))
        ));

        let mut other = landed.witness(0);
        other.publication.commitment = crate::claim::sigil::AccountStateCommitment::dummy(99);
        assert!(CoinProof::prove(other, B).is_err());
    }

    /// A pending coin is checked on delivery the way its proof will be, and
    /// completes into exactly the proof the sender would have made.
    #[test]
    fn a_pending_coin_completes_into_the_coin_proof() {
        let landed = landed(&[coin(5), coin(4)]);
        let pending = landed.pending(1);
        assert!(pending.verify(B));
        assert_eq!(pending.nullifier(), landed.prepared.sigil.nullifier());
        let mut beyond = pending.clone();
        beyond.index = 5;
        assert!(!beyond.verify(B));
        let mut swapped = pending.clone();
        swapped.coin = coin(5);
        assert!(!swapped.verify(B));

        let completed = pending
            .complete(
                landed.publication.clone(),
                landed.publication.root,
                landed.chain.clone(),
                B,
            )
            .unwrap();
        assert_eq!(completed, CoinProof::prove(landed.witness(1), B).unwrap());
    }

    /// The two handoffs share one tagged encoding: each round-trips, and
    /// neither reads as the other.
    #[test]
    fn handoffs_round_trip_and_are_told_apart() {
        let landed = landed(&[coin(4)]);
        let proof = CoinProof::prove(landed.witness(0), B).unwrap();
        let pending = landed.pending(0);

        assert_eq!(proof.to_string().parse::<CoinProof>().unwrap(), proof);
        assert_eq!(pending.to_string().parse::<PendingCoin>().unwrap(), pending);
        assert_eq!(
            proof.to_string().parse::<CoinHandoff>().unwrap(),
            CoinHandoff::Proof(Box::new(proof.clone()))
        );
        assert_eq!(
            pending.to_string().parse::<CoinHandoff>().unwrap(),
            CoinHandoff::Pending(Box::new(pending.clone()))
        );
        assert_eq!(
            proof.to_string(),
            CoinHandoff::Proof(Box::new(proof.clone())).to_string()
        );
        assert!(proof.to_string().parse::<PendingCoin>().is_err());
        assert!(pending.to_string().parse::<CoinProof>().is_err());
        assert!("zz".parse::<CoinHandoff>().is_err());
        assert!(
            hex::encode(crate::wire::encode(&proof))
                .parse::<CoinHandoff>()
                .is_err()
        );
    }

    /// The wire bytes of both handoffs, of the prepared sigil and of an
    /// account proof, pinned by length and digest: none of them is
    /// otherwise pinned, and each is sent or persisted.
    #[test]
    fn handoff_and_statement_encodings_are_pinned() {
        let pin = |bytes: Vec<u8>| (bytes.len(), hex::encode(crate::hash::hash_bytes(&bytes)));
        let landed = landed(&[coin(5), coin(4)]);
        let proof = CoinProof::prove(landed.witness(1), B).unwrap();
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
                202,
                "c37c9881dc2b37751eea3f0f1d76c014edfc0c2d6a69985ee4a76104055fac8c".to_string()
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
                429,
                "6b5fa8a59fd78f017f29f735ee4bf35f61aa1d62b60e33f28fe3efd1ff0bbd57".to_string()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&landed.prepared)),
            (
                230,
                "9d5bd5453148792cbbf78380d10d1dfd35148906ba932f7d6ee258f32eb5dc9f".to_string()
            )
        );
        assert_eq!(
            pin(crate::wire::encode(&account.proof)),
            (
                133,
                "c0cb344d458e9387dae277a89acbcd813c4b4a8e4fe611afc6816806571c727b".to_string()
            )
        );
    }

    /// A receiver holds roots, not their points, and asks the ledger for a
    /// consistency proof by root: a root the ledger has had is answered with
    /// the proof that attests it, and one it never had is not.
    #[test]
    fn a_consistency_proof_is_served_by_root() {
        let key = validator_key(5);
        let mut landed = landed(&[coin(4)]);
        let proof = CoinProof::prove(landed.witness(0), B).unwrap();
        landed.vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let tip = landed.vrpc.non_inclusion(Nullifier::RESERVED);

        let served = landed
            .vrpc
            .root_consistency_between(&proof.anchor, &tip.root)
            .expect("the anchor is in this ledger's history");
        assert!(proof.anchor_is_attested(&attested(&key, tip.root), &served.proof));

        // The same root twice is the identity.
        let same = landed
            .vrpc
            .root_consistency_between(&tip.root, &tip.root)
            .expect("a root chains to itself");
        assert_eq!(same.proof, MmrConsistencyProof::identity());

        // A root the ledger never had cannot be chained, and the order is
        // fixed.
        assert!(
            landed
                .vrpc
                .root_consistency_between(&StateRoot([0xab; 32]), &tip.root)
                .is_none()
        );
        assert!(
            landed
                .vrpc
                .root_consistency_between(&tip.root, &proof.anchor)
                .is_none()
        );
    }

    /// The anchor is attested once a root the pinned validator signed either
    /// is that anchor or provably extends it; a forged anchor, a stranger's
    /// signature, or a missing consistency proof all fail.
    #[test]
    fn the_anchor_is_attested_by_a_signed_root_that_contains_it() {
        let key = validator_key(5);
        let mut landed = landed(&[coin(4)]);
        let proof = CoinProof::prove(landed.witness(0), B).unwrap();
        let at_anchor = proof.anchor;

        // The anchor is the signed root itself; a stranger's signature
        // attests nothing.
        assert!(
            proof.anchor_is_attested(&attested(&key, at_anchor), &MmrConsistencyProof::identity())
        );
        assert!(
            key.sign(&crate::parameters::NetworkId::unbound(), at_anchor)
                .attested(
                    &validator_key(6).public(),
                    &crate::parameters::NetworkId::unbound()
                )
                .is_none()
        );

        // The ledger moves on: the tip is signed, and extends the anchor.
        landed.vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let tip = attested(&key, landed.vrpc.non_inclusion(Nullifier::RESERVED).root);
        let consistency = landed
            .vrpc
            .root_consistency_between(&at_anchor, &tip.root())
            .expect("a real gap");
        let identity = MmrConsistencyProof::identity();
        assert!(proof.anchor_is_attested(&tip, &consistency.proof));
        assert!(!proof.anchor_is_attested(&tip, &identity));

        // An anchor the ledger never had is not extended by any real proof.
        let mut forged = proof.clone();
        forged.anchor = StateRoot([0xab; 32]);
        assert!(!forged.anchor_is_attested(&tip, &consistency.proof));
    }
}
