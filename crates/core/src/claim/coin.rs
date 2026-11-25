//! Coins: the value-bearing objects an account sends and receives.
//!
//! A coin has a unique `identifier` (derived from the sending account state),
//! a `recipient` [`Address`], and an `amount`. The account-side balance
//! mechanics live on [`AccountState`](crate::account::AccountState).
//!
//! The handoffs a sender gives a payee — a [`CoinProof`], or a
//! [`PendingCoin`] the payee completes into one once the sigil lands — and
//! their tagged hex encoding ([`CoinHandoff`]) are here too: transport, not
//! part of any relation.

use serde::{Deserialize, Serialize};

use crate::{
    claim::sigil::{Nullifier, Signature},
    hash::{Digest, hash_bytes},
    ledger::{
        StateRoot,
        accumulator::{
            AppendOnlyAccumulator, History, HistoryExtension, InclusionAccumulator, SentCoins,
            SentOpening,
        },
    },
    relations::{
        AccountProver, Mock, RelationError,
        coin::{CoinProof, CoinWitness},
        prepare_sigil::PreparedSigil,
    },
    resource::{
        id::{Address, tag},
        value::Value,
    },
    validator::AttestedRoot,
    vrpc::InclusionResponse,
};

/// A coin's unique identifier (a 32-byte digest).
pub type CoinId = Digest;

/// Derive an account coin's identifier from the post-debit state hash, the
/// zero-based index at which the coin will be appended, and the payment terms.
///
/// ```text
/// hash_bytes(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)
/// ```
///
/// This preimage is protocol format. The Send relation recomputes it before
/// appending the coin. [`AccountState::hash`](crate::account::AccountState::hash)
/// binds the sender identity, balance and current public key. The sender
/// identity distinguishes accounts and the append index distinguishes sends
/// along one account history, even when the payment terms match.
///
/// The coin proof opens the immutable leaf, binding the same identifier,
/// recipient and amount across all proofs of that leaf. The sender's account
/// proof certifies the derivation using the private account state.
pub fn coin_identifier(
    account_state_hash: Digest,
    index: u64,
    recipient: Address,
    amount: Value,
) -> CoinId {
    let mut preimage = [0u8; 81];
    preimage[0] = tag::COIN_IDENTIFIER;
    preimage[1..33].copy_from_slice(&account_state_hash);
    preimage[33..41].copy_from_slice(&index.to_be_bytes());
    preimage[41..73].copy_from_slice(&recipient.to_bytes());
    preimage[73..].copy_from_slice(&amount.0.to_le_bytes());
    hash_bytes(&preimage)
}

/// Derive a deposit coin's identifier from its L1 outpoint: the spec's
/// `H_dep(txid, vout)`.
///
/// ```text
/// hash_bytes(0x30 ‖ txid ‖ vout_le32)   // 1 + 32 + 4 = 37 bytes
/// ```
///
/// `txid` is the transaction's 32-byte double-SHA-256 hash in Bitcoin's
/// internal byte order, the order an outpoint serialises it in, which is the
/// reverse of the hex a block explorer displays. `vout` is the output index
/// as an unsigned 32-bit little-endian integer, as in an outpoint.
///
/// This preimage is protocol format, reserved for the spec's deposit flow:
/// the ledger extracts no deposits yet, so nothing calls it outside tests.
/// Its tag differs from [`coin_identifier`]'s, so no account coin shares a
/// deposit's identifier without a hash collision.
pub fn deposit_coin_identifier(txid: [u8; 32], vout: u32) -> CoinId {
    let mut preimage = [0u8; 37];
    preimage[0] = tag::DEPOSIT_COIN_IDENTIFIER;
    preimage[1..33].copy_from_slice(&txid);
    preimage[33..].copy_from_slice(&vout.to_le_bytes());
    hash_bytes(&preimage)
}

/// A coin: `amount` sent to `recipient`, identified by `identifier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coin {
    pub identifier: CoinId,
    pub recipient: Address,
    pub amount: Value,
    /// The coin's *time*: a ledger root containing the finalisation of the
    /// account that sent it — the spec's `c.anchor`. It belongs to the coin
    /// as a receiver holds it ([`Self::received_leaf`]). The sender's leaf
    /// ([`Self::outgoing_leaf`]) has no such field. A sender, a pending
    /// handoff and a coin proof carry the coin with this field empty
    /// ([`StateRoot::empty`]) by convention; the coin proof supplies the
    /// time, the publication root of a sigil that finalises the coin
    /// ([`CoinProof::credited`](crate::relations::coin::CoinProof::credited)).
    pub anchor: StateRoot,
}

/// The root of an account's received coins
/// ([`ReceivedCoins`](crate::ledger::accumulator::ReceivedCoins)), what
/// `cm(σ)` binds for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReceivedCoinsRoot(pub Digest);

/// The root of an account's sent coins ([`SentCoins`]), what `cm(σ)` binds
/// for them and the public input a coin proof opens a leaf against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SentCoinsRoot(pub Digest);

impl ReceivedCoinsRoot {
    /// The root of no received coins: the all-zero digest.
    pub fn empty() -> Self {
        Self(crate::hash::ZERO_DIGEST)
    }

    pub fn digest(&self) -> Digest {
        self.0
    }
}

impl SentCoinsRoot {
    /// The root of no sent coins: the all-zero digest.
    pub fn empty() -> Self {
        Self(crate::hash::ZERO_DIGEST)
    }

    pub fn digest(&self) -> Digest {
        self.0
    }
}

impl Coin {
    pub fn recipient(&self) -> Address {
        self.recipient
    }

    /// Whether the coin carries a time — a real root, not the empty one. A
    /// coin as a receiver holds it does; one a sender or a coin proof
    /// carries does not.
    pub fn is_finalised(&self) -> bool {
        self.anchor != StateRoot::empty()
    }

    /// The coin's bytes as a receiver holds it, the preimage of its leaf in
    /// the received-coins accumulator ([`Self::received_leaf`]):
    ///
    /// ```text
    /// identifier ‖ recipient ‖ amount_le ‖ anchor
    /// //  32     ‖ 32        ‖ 8         ‖ 32 (the coin's time)
    /// ```
    ///
    /// **This layout and its ordering are protocol format.** The received
    /// root binds every field of every received coin, time included, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too.
    pub fn to_bytes(&self) -> [u8; 104] {
        let mut bytes = [0u8; 104];
        bytes[..32].copy_from_slice(&self.identifier);
        bytes[32..64].copy_from_slice(&self.recipient.to_bytes());
        bytes[64..72].copy_from_slice(&self.amount.0.to_le_bytes());
        bytes[72..].copy_from_slice(&self.anchor.digest());
        bytes
    }

    /// The coin's leaf in its receiver's accumulator: the hash of
    /// [`Self::to_bytes`] under [`tag::RECEIVED_LEAF`],
    ///
    /// ```text
    /// H(0x23 ‖ identifier ‖ recipient ‖ amount_le ‖ anchor)
    /// ```
    ///
    /// **Protocol format.**
    pub fn received_leaf(&self) -> Digest {
        let mut preimage = [0u8; 105];
        preimage[0] = tag::RECEIVED_LEAF;
        preimage[1..].copy_from_slice(&self.to_bytes());
        hash_bytes(&preimage)
    }

    /// The coin's immutable leaf in its sender's accumulator: the hash,
    /// under [`tag::OUTGOING_LEAF`], of
    ///
    /// ```text
    /// 0x24 ‖ identifier ‖ recipient ‖ amount_le
    /// // 1 ‖  32        ‖ 32        ‖ 8
    /// ```
    ///
    /// with no anchor: [`Self::anchor`] is not part of the preimage, and a
    /// coin proof supplies the time instead. **Protocol format.** The sent
    /// root binds every sent coin's terms, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too, and a coin proof that opens a leaf pins all three.
    pub fn outgoing_leaf(&self) -> Digest {
        let mut bytes = [0u8; 73];
        bytes[0] = tag::OUTGOING_LEAF;
        bytes[1..33].copy_from_slice(&self.identifier);
        bytes[33..65].copy_from_slice(&self.recipient.to_bytes());
        bytes[65..].copy_from_slice(&self.amount.0.to_le_bytes());
        hash_bytes(&bytes)
    }

    /// Whether this coin, untimed, opens at `index` under the sent-coin root
    /// `root` of length `count`, below it: the hash-only check a coin proof's
    /// statement and a pending coin make of their coin.
    pub fn opens_at(
        &self,
        index: u64,
        opening: &SentOpening,
        root: &SentCoinsRoot,
        count: u64,
    ) -> bool {
        !self.is_finalised()
            && index < count
            && SentCoins::verify_inclusion_at(&root.digest(), &self.outgoing_leaf(), index, opening)
    }

    /// This coin with its time set to `anchor`: what a receiver credits,
    /// timed at the publication root its coin proof names.
    pub fn anchored(&self, anchor: StateRoot) -> Coin {
        Coin { anchor, ..*self }
    }
}

impl<P: AccountProver> CoinProof<P> {
    /// Whether the coin's `anchor` is a root the ledger's validator stands
    /// behind: `consistency` must prove the attested `tip` an append-only
    /// extension of it — the identity proof when the two are the same root.
    ///
    /// This is a receiver's own check, made outside the relations: it rests
    /// on a validator's attestation, which none of them do. The relations tie
    /// the anchor to the receiving account's own ledger state instead
    /// ([`crate::relations::state_transition::incoming_coin`]).
    pub fn anchor_is_attested(&self, tip: &AttestedRoot, consistency: &HistoryExtension) -> bool {
        History::verify_consistency(&tip.root().digest(), &self.anchor.digest(), consistency)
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
#[serde(bound = "")]
pub struct PendingCoin<P: AccountProver = Mock> {
    pub prepared: PreparedSigil<P>,
    /// The coin, untimed, at `index` in the sent coins `prepared` exposes.
    pub coin: Coin,
    pub index: u64,
    pub opening: SentOpening,
    pub receipt: Signature,
}

impl<P: AccountProver> PendingCoin<P> {
    /// What a payee checks on delivery: `prover` decides the prepared sigil
    /// and the coin opens under the sent coins it exposes, below their count.
    /// The receipt is checked by the payee against the key its network pins,
    /// which no relation holds.
    pub fn verify(&self, prover: &P) -> bool {
        prover.verify_prepared(&self.prepared)
            && self.opens_under(&self.prepared.sent_root, self.prepared.sent_count)
    }

    /// Whether the coin opens under the sent-coin root `root` of length
    /// `count`, at an index below it: the part of [`Self::verify`] that needs
    /// no proof, so a payee holding the `R` and `N` of a prepared sigil it
    /// verified can check another handoff on that sigil against them.
    pub fn opens_under(&self, root: &SentCoinsRoot, count: u64) -> bool {
        self.coin.opens_at(self.index, &self.opening, root, count)
    }

    /// The key the sigil exposes: what the payee looks up on the ledger.
    pub fn nullifier(&self) -> Nullifier {
        self.prepared.sigil.nullifier()
    }

    /// The coin proof, once the sigil landed: `publication` proves it under
    /// `published_at`, which `chain` proves an extension of the exclusion
    /// evidence's root, proved with `prover` ([`AccountProver::coin_proof`]).
    /// The publication must match the signed sigil, signature included
    /// ([`InclusionResponse::matches_sigil`]): the relation reads only the
    /// published fields, so this public helper makes the match itself.
    pub fn complete(
        self,
        publication: InclusionResponse,
        published_at: StateRoot,
        chain: HistoryExtension,
        prover: &P,
    ) -> Result<CoinProof<P>, RelationError> {
        if !publication.matches_sigil(&self.prepared.sigil) {
            return Err(RelationError::Violated(
                "publication proof does not match the signed sigil",
            ));
        }
        prover.coin_proof(CoinWitness {
            prepared: self.prepared,
            publication: publication.inclusion,
            published_at,
            chain,
            coin: self.coin,
            index: self.index,
            opening: self.opening,
        })
    }
}

/// What a sender hands over for one coin: the proof, or the pending coin
/// the payee completes. One wire encoding covers both, tagged, so neither
/// can be read as the other. Boxed: either carries whole Merkle paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub enum CoinHandoff<P: AccountProver = Mock> {
    Proof(Box<CoinProof<P>>),
    Pending(Box<PendingCoin<P>>),
}

/// [`CoinHandoff`] by reference, encoding identically, so a proof or pending
/// coin can be written without cloning it.
#[derive(Serialize)]
#[serde(bound = "")]
enum CoinHandoffRef<'a, P: AccountProver> {
    Proof(&'a CoinProof<P>),
    Pending(&'a PendingCoin<P>),
}

impl<P: AccountProver> CoinHandoff<P> {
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

impl<P: AccountProver> std::fmt::Display for CoinHandoff<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(self, f)
    }
}

impl<P: AccountProver> std::str::FromStr for CoinHandoff<P> {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        let bytes = hex::decode(s.trim()).map_err(|_| ParseCoinProofError)?;
        crate::wire::decode_exact(&bytes).ok_or(ParseCoinProofError)
    }
}

impl<P: AccountProver> std::fmt::Display for CoinProof<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(&CoinHandoffRef::<P>::Proof(self), f)
    }
}

impl<P: AccountProver> std::str::FromStr for CoinProof<P> {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        match s.parse()? {
            CoinHandoff::Proof(proof) => Ok(*proof),
            CoinHandoff::Pending(_) => Err(ParseCoinProofError),
        }
    }
}

impl<P: AccountProver> std::fmt::Display for PendingCoin<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(&CoinHandoffRef::<P>::Pending(self), f)
    }
}

impl<P: AccountProver> std::str::FromStr for PendingCoin<P> {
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
    use crate::relations::coin::tests::{MOCK, coin, landed};
    use crate::testing::{attested, bundle, sigil, validator_key, with_bad_response};

    /// A pending coin is checked on delivery the way its proof will be, and
    /// completes into exactly the proof the sender would have made.
    #[test]
    fn a_pending_coin_completes_into_the_coin_proof() {
        let landed = landed(&[coin(5), coin(4)]);
        let pending = landed.pending(1);
        assert!(pending.verify(&MOCK));
        assert_eq!(pending.nullifier(), landed.prepared.sigil.nullifier());
        let mut beyond = pending.clone();
        beyond.index = 5;
        assert!(!beyond.verify(&MOCK));
        let mut swapped = pending.clone();
        swapped.coin = coin(5);
        assert!(!swapped.verify(&MOCK));

        let completed = pending
            .complete(
                landed.publication.clone(),
                landed.publication.root,
                landed.chain.clone(),
                &MOCK,
            )
            .unwrap();
        assert_eq!(completed, MOCK.coin_proof(landed.witness(1)).unwrap());
    }

    /// Completion matches the signed sigil, not only its published fields: a
    /// handoff whose sigil carries an invalid signature does not complete,
    /// even though the publication proves the same published fields
    /// (the public nonce included).
    #[test]
    fn a_pending_coin_with_an_invalid_signature_does_not_complete() {
        let landed = landed(&[coin(4)]);
        let mut forged = landed.pending(0);
        forged.prepared.sigil = with_bad_response(forged.prepared.sigil);
        assert!(MOCK.verify_prepared(&forged.prepared));
        assert!(
            landed
                .publication
                .inclusion
                .matches_published(&forged.prepared.sigil.published())
        );

        assert!(
            forged
                .complete(
                    landed.publication.clone(),
                    landed.publication.root,
                    landed.chain.clone(),
                    &MOCK,
                )
                .is_err()
        );
    }

    /// The two handoffs share one tagged encoding: each round-trips, and
    /// neither reads as the other.
    #[test]
    fn handoffs_round_trip_and_are_told_apart() {
        let landed = landed(&[coin(4)]);
        let proof = MOCK.coin_proof(landed.witness(0)).unwrap();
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

    /// A receiver holds roots, not their points, and asks the ledger for a
    /// consistency proof by root: a root the ledger has had is answered with
    /// the proof that attests it, and one it never had is not.
    #[test]
    fn a_consistency_proof_is_served_by_root() {
        let key = validator_key(5);
        let mut landed = landed(&[coin(4)]);
        let proof = MOCK.coin_proof(landed.witness(0)).unwrap();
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
        assert_eq!(same.proof, HistoryExtension::identity());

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
        let proof = MOCK.coin_proof(landed.witness(0)).unwrap();
        let at_anchor = proof.anchor;

        // The anchor is the signed root itself; a stranger's signature
        // attests nothing.
        assert!(
            proof.anchor_is_attested(&attested(&key, at_anchor), &HistoryExtension::identity())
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
        let identity = HistoryExtension::identity();
        assert!(proof.anchor_is_attested(&tip, &consistency.proof));
        assert!(!proof.anchor_is_attested(&tip, &identity));

        // An anchor the ledger never had is not extended by any real proof.
        let mut forged = proof.clone();
        forged.anchor = StateRoot([0xab; 32]);
        assert!(!forged.anchor_is_attested(&tip, &consistency.proof));
    }

    /// The txid of Bitcoin's genesis coinbase, as explorers display it.
    const GENESIS_COINBASE_TXID_HEX: &str =
        "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

    fn internal_order(displayed: &str) -> [u8; 32] {
        let mut txid: [u8; 32] = hex::decode(displayed).unwrap().try_into().unwrap();
        txid.reverse();
        txid
    }

    /// Pin the deposit identifiers of two outpoints of one real transaction,
    /// so the preimage, the txid byte order and the vout encoding cannot
    /// drift. Vout 0 encodes the same in either byte order; vout 1 pins the
    /// little-endian encoding.
    #[test]
    fn deposit_coin_identifier_matches_its_test_vectors() {
        let txid = internal_order(GENESIS_COINBASE_TXID_HEX);
        assert_eq!(
            hex::encode(deposit_coin_identifier(txid, 0)),
            "788d300ad36c2924f7350e88d8336837463b1cf6a8b6d5812f81e3047079b4d1"
        );
        assert_eq!(
            hex::encode(deposit_coin_identifier(txid, 1)),
            "d9151cc00eb10b18cf2a114f68e9190b4a1032785855e9bf4f79363688d6e2f7"
        );
        let mut preimage = vec![0x30];
        preimage.extend_from_slice(&txid);
        preimage.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(preimage.len(), 37);
        assert_eq!(deposit_coin_identifier(txid, 0), hash_bytes(&preimage));
    }

    #[test]
    fn deposit_coin_identifiers_bind_the_txid_order_and_the_vout() {
        let txid = internal_order(GENESIS_COINBASE_TXID_HEX);
        let id = deposit_coin_identifier(txid, 0);
        assert_ne!(id, deposit_coin_identifier(txid, 1));
        assert_ne!(id, deposit_coin_identifier(txid, 1 << 24));
        let mut displayed = txid;
        displayed.reverse();
        assert_ne!(id, deposit_coin_identifier(displayed, 0));
    }
}
