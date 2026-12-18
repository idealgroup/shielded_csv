//! Coins: the value-bearing objects an account sends and receives.
//!
//! A coin has a `seed` the sender picks, a `recipient` [`Address`], and an
//! `amount`; its ID is `H_SEND(seed)` (`docs/spec.md`, "Coin"). The account-side balance mechanics
//! live on [`AccountRecord`](crate::account::AccountRecord).
//!
//! The handoffs a sender gives a payee — a [`SentCoin`], or a
//! [`PendingCoin`] the payee completes into one once the sigil lands — and
//! their tagged hex encoding ([`CoinHandoff`]) are here too: transport, not
//! part of any relation.

use serde::{Deserialize, Serialize};

use crate::{
    claim::sigil::{Nullifier, Receipt, Sigil, sigil_digest},
    hash::{Digest, ZERO_DIGEST, hash, kind},
    ledger::{
        StateRoot,
        accumulator::{
            AppendOnlyAccumulator, History, HistoryExtension, InclusionAccumulator, PendingCoins,
            PendingOpening,
        },
        tree::bound_root,
    },
    relations::{
        AccountProver, Mock, RelationError, coin::SentCoin, landing::Landing,
        prepare::PrepareStatement,
    },
    resource::{
        id::{Address, tag},
        value::Value,
    },
    validator::AttestedRoot,
};

/// A coin's ID (a 32-byte digest): what a receiver's set holds it under.
pub type CoinId = Digest;

/// The seed a wallet picks for an account coin, from the sending state's
/// hash, the coin's index in its pending tree and the payment terms:
///
/// ```text
/// H(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)
/// ```
///
/// No relation checks it: the seed is the sender's to choose
/// (`docs/morps.md` §4). [`AccountRecord::hash`](crate::account::AccountRecord::hash)
/// binds the sender identity, balance and current nullifier, which changes
/// at every finalisation, and the index tells apart the coins sent under
/// one key, so an honest sender never repeats a seed.
pub fn coin_seed(
    account_state_hash: Digest,
    index: u64,
    recipient: Address,
    amount: Value,
) -> Digest {
    hash(
        tag::COIN_SEED,
        &[
            &account_state_hash,
            &index.to_be_bytes(),
            &recipient.to_bytes(),
            &amount.0.to_le_bytes(),
        ],
    )
}

/// Derive a deposit coin's seed from its L1 outpoint: the spec's
/// `depSeed`.
///
/// ```text
/// H(0x30 ‖ txid ‖ vout_le32)   // 1 + 32 + 4 = 37 bytes
/// ```
///
/// `txid` is the transaction's 32-byte double-SHA-256 hash in Bitcoin's
/// internal byte order, the order an outpoint serialises it in, which is the
/// reverse of the hex a block explorer displays. `vout` is the output index
/// as an unsigned 32-bit little-endian integer, as in an outpoint.
///
/// This preimage is protocol format. The ledger extracts no L1 deposits
/// yet; the genesis deposit takes the network identity as its `txid` and
/// output 0 ([`GenesisDeposit::coin`](crate::claim::deposit::GenesisDeposit::coin)).
/// The deposit's ID is `H_DEP` of this seed, a hash kind no sent coin's ID
/// takes, whatever seed its sender picks ([`Received::id`]).
pub fn deposit_coin_seed(txid: [u8; 32], vout: u32) -> Digest {
    hash(tag::DEPOSIT_COIN_SEED, &[&txid, &vout.to_le_bytes()])
}

/// A coin: `amount` sent to `recipient` under `seed`, which makes it
/// unique (`docs/spec.md`, "Coin").
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coin {
    pub seed: Digest,
    pub recipient: Address,
    pub amount: Value,
    /// The coin's *time*, as its receiver keeps it: the ledger root the
    /// sigil finalising it was published under. Not part of any leaf; a
    /// sender and a handoff carry the coin with this field empty
    /// ([`StateRoot::empty`]), and the receiver sets it from the coin's
    /// check ([`SentCoin::check`]).
    pub anchor: StateRoot,
}

/// A coin as its receiver holds it: which kind of coin it is fixes its ID,
/// and so where its received set records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Received {
    /// A coin another account sent ([`SentCoin`]).
    Sent(Coin),
    /// A deposit coin ([`crate::claim::deposit`]).
    Deposit(Coin),
}

impl Received {
    /// The coin.
    pub fn coin(&self) -> &Coin {
        match self {
            Self::Sent(coin) | Self::Deposit(coin) => coin,
        }
    }

    /// The coin's ID: `H_SEND(seed)` ([`Coin::id`]) for a sent coin and
    /// `H_DEP(seed)` for a deposit. **Protocol format.**
    pub fn id(&self) -> CoinId {
        match self {
            Self::Sent(coin) => coin.id(),
            Self::Deposit(coin) => hash(kind::DEP, &[&coin.seed]),
        }
    }
}

/// An account's received set as its coins record holds it: the gap tree's
/// root ([`ReceivedCoins`](crate::ledger::accumulator::ReceivedCoins)) and
/// the index its next insert appends at, the sentinel counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReceivedCoinsRoot {
    pub root: Digest,
    pub n: u64,
}

/// An account's pending tree as its coins record and a prepared sigil hold
/// it: the raw root of [`PendingCoins`] and its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingRoot {
    pub root: Digest,
    pub n: u64,
}

impl ReceivedCoinsRoot {
    /// No received coins: the set holding only its sentinel.
    pub fn empty() -> Self {
        use crate::ledger::accumulator::{Accumulator, ReceivedCoins};
        Self {
            root: ReceivedCoins::default().get_root(),
            n: 1,
        }
    }
}

impl PendingRoot {
    /// Whether `opening` opens `leaf` in this tree, below its count.
    pub fn opens(&self, leaf: &Digest, opening: &PendingOpening) -> bool {
        PendingCoins::verify_inclusion(&bound_root(&self.root, self.n), leaf, opening)
    }
}

impl Coin {
    /// An unused slot of a Send: amount 0 and recipient zero. No address is
    /// zero, so no account receives one. The Send gives it a seed like any
    /// coin's ([`AccountRecord::coins_for`](crate::account::AccountRecord::coins_for));
    /// this one's is zero.
    pub fn filler() -> Self {
        Self {
            seed: ZERO_DIGEST,
            recipient: Address(ZERO_DIGEST),
            amount: Value(0),
            anchor: StateRoot::empty(),
        }
    }

    /// Whether this is a Send's unused slot ([`Self::filler`]), whatever
    /// seed the Send gave it.
    pub fn is_filler(&self) -> bool {
        self.recipient == Self::filler().recipient
    }

    pub fn recipient(&self) -> Address {
        self.recipient
    }

    /// Whether the coin carries a time — a real root, not the empty one.
    pub fn is_finalised(&self) -> bool {
        self.anchor != StateRoot::empty()
    }

    /// The coin's ID, `H_SEND(seed)`: what a receiver's set holds it under.
    /// **Protocol format.**
    pub fn id(&self) -> CoinId {
        hash(kind::SEND, &[&self.seed])
    }

    /// The coin's leaf in its sender's pending tree, the proven record
    ///
    /// ```text
    /// H_OUT_COIN(seed ‖ recipient ‖ amount)   // bytes 0–31, 32–63, 64–71
    /// ```
    ///
    /// with no time. **Protocol format.**
    pub fn outgoing_leaf(&self) -> Digest {
        hash(
            kind::OUT_COIN,
            &[
                &self.seed,
                &self.recipient.to_bytes(),
                &self.amount.0.to_le_bytes(),
            ],
        )
    }

    /// This coin with its time set to `anchor`: what a receiver credits.
    pub fn anchored(&self, anchor: StateRoot) -> Coin {
        Coin { anchor, ..*self }
    }
}

impl<P: AccountProver> SentCoin<P> {
    /// Whether the coin's time is a root the ledger's validator stands
    /// behind: `consistency` must prove the attested `tip` an append-only
    /// extension of it, or of itself when the two are the same root.
    /// `false` for a coin with no time yet (a prepared sigil's coin before
    /// its publication).
    ///
    /// This is a receiver's own check, made outside the relations: it rests
    /// on a validator's attestation, which none of them do.
    pub fn anchor_is_attested(&self, tip: &AttestedRoot, consistency: &HistoryExtension) -> bool {
        self.time().is_some_and(|time| {
            History::verify_consistency(
                &tip.root().digest(),
                &StateRoot::of(&time).digest(),
                consistency,
            )
        })
    }
}

/// What a sender hands a payee for a coin of a sigil not yet ratcheted,
/// before it lands: the coin, its publication still to fetch, the signed
/// sigil its prepare proof names, and the admitting party's receipt. The
/// payee completes it once the sigil is published ([`Self::complete`]); the
/// sender can go offline as soon as it is delivered.
///
/// The receipt is the admitting party's, in its sequencing mode's form
/// ([`Receipt`], checked with
/// [`ReceiptKey::verify`](crate::claim::sigil::ReceiptKey::verify)), its promise that the
/// sigil will land: with it the payee holds the same preconfirmation the
/// sender does. It settles which sigil will land under the key, since the admitting
/// party admits one sigil per nullifier, but it is a promise, not evidence:
/// nothing is credited until the publication completes the coin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct PendingCoin<P: AccountProver = Mock> {
    pub coin: SentCoin<P>,
    pub sigil: Sigil,
    pub receipt: Receipt,
}

impl<P: AccountProver> PendingCoin<P> {
    /// What a payee checks on delivery: the coin opens under its prepare
    /// proof, decided by `prover` ([`SentCoin::opens`]), and that proof names
    /// this sigil ([`Self::names_its_sigil`]). The receipt is checked by the
    /// payee against the key its network pins, which no relation holds.
    pub fn verify(&self, prover: &P) -> bool {
        self.coin.opens(prover) && self.names_its_sigil()
    }

    /// Whether the prepare statement is this sigil's: its key, core and
    /// sigil anchor's count, its tag, and the entry the proof names opening
    /// to them, as [`next`](crate::relations::landing::next) requires. The
    /// key, core and anchor are no part of the proof's digest; the entry is.
    /// Decides no proof.
    pub fn names_its_sigil(&self) -> bool {
        match &self.coin.prepared.statement {
            PrepareStatement::Sigil {
                entry,
                nf,
                core,
                sigil_anchor,
                ..
            } => {
                *nf == self.sigil.nullifier().0
                    && *core == self.sigil.msg.0
                    && sigil_anchor.n == self.sigil.anchor
                    && entry.t == self.sigil.t
                    && entry.d == sigil_digest(nf, &self.sigil.msg, sigil_anchor)
            }
            PrepareStatement::Finalised(_) => false,
        }
    }

    /// The key the sigil exposes: what the payee looks up on the ledger.
    pub fn nullifier(&self) -> Nullifier {
        self.sigil.nullifier()
    }

    /// Complete the handoff after its sigil lands: the prepare statement
    /// must name the signed sigil, and [`SentCoin::check`] verifies the coin
    /// and that `landing` shows its sigil next after the statement's
    /// excluded point ([`crate::relations::landing::next`]).
    pub fn complete(self, landing: Landing, prover: &P) -> Result<SentCoin<P>, RelationError> {
        if !self.names_its_sigil() {
            return Err(RelationError::Violated(
                "prepare statement does not name the signed sigil",
            ));
        }
        let coin = SentCoin {
            landing: Some(landing),
            ..self.coin
        };
        coin.check(prover)?;
        Ok(coin)
    }
}

/// What a sender hands over for one coin: the coin, or the pending coin
/// the payee completes. One wire encoding covers both, tagged, so neither
/// can be read as the other. Boxed: either carries whole Merkle paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub enum CoinHandoff<P: AccountProver = Mock> {
    Coin(Box<SentCoin<P>>),
    Pending(Box<PendingCoin<P>>),
}

/// [`CoinHandoff`] by reference, encoding identically, so a proof or pending
/// coin can be written without cloning it.
#[derive(Serialize)]
#[serde(bound = "")]
enum CoinHandoffRef<'a, P: AccountProver> {
    Coin(&'a SentCoin<P>),
    Pending(&'a PendingCoin<P>),
}

impl<P: AccountProver> CoinHandoff<P> {
    /// The coin handed over.
    pub fn coin(&self) -> &Coin {
        match self {
            Self::Coin(coin) => &coin.coin,
            Self::Pending(pending) => &pending.coin.coin,
        }
    }
}

/// The handoff was not a hex-encoded sent coin or pending coin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCoinProofError;
impl std::fmt::Display for ParseCoinProofError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a valid coin handoff")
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

impl<P: AccountProver> std::fmt::Display for SentCoin<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_hex(&CoinHandoffRef::<P>::Coin(self), f)
    }
}

impl<P: AccountProver> std::str::FromStr for SentCoin<P> {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        match s.parse()? {
            CoinHandoff::Coin(coin) => Ok(*coin),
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
            CoinHandoff::Coin(_) => Err(ParseCoinProofError),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{id::Address, value::Value};
    use crate::testing::{MOCK, Payment, attested, bundle, payment, sigil, validator_key};

    fn pay() -> Payment {
        payment(&[(Address([2; 32]), Value(5)), (Address([3; 32]), Value(4))])
    }

    /// A pending coin is checked on delivery, and a handoff naming another
    /// sigil, or landed in a block that is not its ledger's newest, does
    /// not complete.
    #[test]
    fn a_pending_coin_is_checked_on_delivery_and_completion() {
        let pay = pay();
        let pending = pay.pending(1);
        assert!(pending.verify(&MOCK));
        assert_eq!(pending.nullifier(), pay.sigil.nullifier());
        let mut swapped = pending.clone();
        swapped.coin.coin = pay.coins[0];
        assert!(!swapped.verify(&MOCK));
        let mut resigned = pending.clone();
        resigned.sigil = sigil(1);
        assert!(!resigned.verify(&MOCK));
        // The statement's key, core and anchor relabelled to another sigil's:
        // its proof still verifies, as none of them is in its digest, but
        // its entry does not open to them.
        let mut relabelled = resigned.clone();
        if let PrepareStatement::Sigil {
            nf,
            core,
            sigil_anchor,
            ..
        } = &mut relabelled.coin.prepared.statement
        {
            (*nf, *core) = (relabelled.sigil.nullifier().0, relabelled.sigil.msg.0);
            sigil_anchor.n = relabelled.sigil.anchor;
        }
        assert!(relabelled.coin.opens(&MOCK));
        assert!(!relabelled.verify(&MOCK));
        let mut retagged = relabelled.clone();
        if let PrepareStatement::Sigil { entry, .. } = &mut retagged.coin.prepared.statement {
            entry.t = relabelled.sigil.t;
        }
        assert!(!retagged.verify(&MOCK));
        assert_eq!(
            resigned.complete(pay.landing.clone(), &MOCK),
            Err(RelationError::Violated(
                "prepare statement does not name the signed sigil"
            ))
        );
        let mut stale = pay.landing.clone();
        stale.published_at = crate::ledger::LedgerRef::genesis();
        assert_eq!(
            pending.complete(stale, &MOCK),
            Err(RelationError::Violated(
                "landing block is not the newest of its ledger"
            ))
        );
    }

    /// A pending coin completes into exactly the coin the sender would have
    /// handed over once landed.
    #[test]
    fn a_pending_coin_completes_into_the_landed_coin() {
        let pay = pay();
        let completed = pay.pending(1).complete(pay.landing.clone(), &MOCK);
        assert_eq!(completed, Ok(pay.coin(1)));
    }

    /// The two handoffs share one tagged encoding: each round-trips, and
    /// neither reads as the other.
    #[test]
    fn handoffs_round_trip_and_are_told_apart() {
        let pay = pay();
        let coin = pay.coin(0);
        let pending = pay.pending(0);

        assert_eq!(coin.to_string().parse::<SentCoin>().unwrap(), coin);
        assert_eq!(pending.to_string().parse::<PendingCoin>().unwrap(), pending);
        assert_eq!(
            coin.to_string().parse::<CoinHandoff>().unwrap(),
            CoinHandoff::Coin(Box::new(coin.clone()))
        );
        assert_eq!(
            pending.to_string().parse::<CoinHandoff>().unwrap(),
            CoinHandoff::Pending(Box::new(pending.clone()))
        );
        assert!(coin.to_string().parse::<PendingCoin>().is_err());
        assert!(pending.to_string().parse::<SentCoin>().is_err());
        assert!("zz".parse::<CoinHandoff>().is_err());
        assert!(
            hex::encode(crate::wire::encode(&coin))
                .parse::<CoinHandoff>()
                .is_err()
        );
    }

    /// The time is attested once a root the pinned validator signed either
    /// is the coin's time or provably extends it; a stranger's signature, the
    /// time's proof over itself for a later root, or a coin with no time all
    /// fail.
    #[test]
    fn the_time_is_attested_by_a_signed_root_that_contains_it() {
        let key = validator_key(5);
        let mut pay = pay();
        let coin = pay.coin(0);
        let at_time = StateRoot::of(&pay.landing.published_at);
        // The time over itself, from the landing's block.
        let block = &pay.landing.inclusion.block;
        let itself = History::reflexive_extension(&block.history_proof, &block.leaf()).unwrap();
        assert!(coin.anchor_is_attested(&attested(&key, at_time), &itself));
        assert!(
            key.sign(&crate::parameters::NetworkId::unbound(), at_time)
                .unwrap()
                .attested(
                    &validator_key(6).service_key(),
                    &crate::parameters::NetworkId::unbound()
                )
                .is_none()
        );

        // The ledger moves on: the tip is signed, and extends the time.
        pay.vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let tip = attested(&key, pay.vrpc.non_inclusion(Nullifier::RESERVED).root);
        let consistency = pay
            .vrpc
            .root_consistency_between(&at_time, &tip.root())
            .expect("a real gap");
        assert!(coin.anchor_is_attested(&tip, &consistency.proof));
        assert!(!coin.anchor_is_attested(&tip, &itself));

        let mut untimed = coin;
        untimed.landing = None;
        assert!(!untimed.anchor_is_attested(&tip, &consistency.proof));
    }

    /// The txid of Bitcoin's genesis coinbase, as explorers display it.
    const GENESIS_COINBASE_TXID_HEX: &str =
        "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

    fn internal_order(displayed: &str) -> [u8; 32] {
        let mut txid: [u8; 32] = hex::decode(displayed).unwrap().try_into().unwrap();
        txid.reverse();
        txid
    }

    /// Pin the deposit seeds of two outpoints of one real transaction,
    /// so the preimage, the txid byte order and the vout encoding cannot
    /// drift. Vout 0 encodes the same in either byte order; vout 1 pins the
    /// little-endian encoding.
    #[test]
    fn deposit_coin_seed_matches_its_test_vectors() {
        let txid = internal_order(GENESIS_COINBASE_TXID_HEX);
        assert_eq!(
            hex::encode(deposit_coin_seed(txid, 0)),
            "1aba085994c9fa314e87312f92b4548901c78965ff9d7bb59c0657fc5d68cd97"
        );
        assert_eq!(
            hex::encode(deposit_coin_seed(txid, 1)),
            "c01a987e68a278ba8c71a3d3ddd3c47edd2e04c63a94c0dff0c4c4f97e4fb78b"
        );
        let mut preimage = vec![0x30];
        preimage.extend_from_slice(&txid);
        preimage.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(preimage.len(), 37);
        assert_eq!(
            deposit_coin_seed(txid, 0),
            hash(crate::hash::Untagged, &[&preimage])
        );
    }

    #[test]
    fn deposit_coin_seeds_bind_the_txid_order_and_the_vout() {
        let txid = internal_order(GENESIS_COINBASE_TXID_HEX);
        let seed = deposit_coin_seed(txid, 0);
        assert_ne!(seed, deposit_coin_seed(txid, 1));
        assert_ne!(seed, deposit_coin_seed(txid, 1 << 24));
        let mut displayed = txid;
        displayed.reverse();
        assert_ne!(seed, deposit_coin_seed(displayed, 0));
    }
}
