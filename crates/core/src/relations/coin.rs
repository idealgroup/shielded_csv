//! Coin proofs: a coin is among the sent coins of a state whose sigil is
//! published as the first publication of its key — so the coin is finalised
//! — or it is one a DA block deposited; and the handoff a payee completes
//! the first kind of proof from.
//!
//! A [`CoinProof`] proves one of the spec's two cases, both under the same
//! public [`CoinStatement`].
//!
//! The spec's **account coin case** builds on a prepared sigil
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
//! The **deposit case** ([`DepositCoinWitness`], [`CoinProof::prove_deposit`])
//! takes the ledger root `ℓ` a DA block's deposit account was built on, that
//! block's deposit outputs, the coin's index among them, and the publication
//! proof of the deposit sigil consensus inserted for it
//! ([`crate::claim::deposit`]). The verifier rebuilds the deposit account
//! from `ℓ` and the outputs, so the sigil the publication proof has to place
//! in the block's sigil tree is a function of the witness: a list of deposits
//! other than the one consensus extracted gives another commitment, hence a
//! sigil in no block. No prepared sigil and no exclusion proof are involved —
//! the deposit key has no holder, so the only way its sigil enters a sigil
//! tree is consensus inserting it.
//!
//! The proof's **statement** is the coin as its receiver credits it — under
//! its ID, which the case derives from the leaf's tag in its own domain
//! ([`send_coin_id`], [`deposit_coin_id`]), with its value and recipient,
//! timed at `ℓ_pub` ([`CoinProof::time`]): the root containing the
//! finalisation of every coin below `N` — and the accumulator `(R, N)` its
//! leaf is opened under. [`CoinProof::credited`] is that coin — what a
//! receiver holds; the incoming-coin relation reads the statement alone, so a
//! receiver credits a deposit exactly as it credits a payment. Every coin one sigil finalises shares
//! `R`, `N` and the time, so the payees of one finalisation can tell they
//! were paid together; nothing else about the sender shows. A finalisation
//! older than the latest can be re-proved under a later sigil of the same
//! account — sent leaves never change — and so carries a later time; a fork
//! rollback that loses that later root rolls the coin back too, and the
//! sender can reissue its proof.
//!
//! The proof also carries a [`CoinWitness`], which the spec's wrapper would
//! keep inside the circuit: the leaf, its index and opening for an account
//! coin, and the whole deposit witness for a deposit. With the recursive
//! proof a stub, [`CoinProof::verify`] redoes the opening, or the deposit
//! case, hash-only, and holds the statement to it, so a receiver checks
//! something real. A receiver that looks can therefore see the case and the
//! coin's tag; nothing downstream of `verify` reads them.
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
        coin::{Coin, CoinAccumulatorRoot, CoinId, ReceivedCoin, deposit_coin_id, send_coin_id},
        deposit::{DepositAccount, DepositOutput, deposit_key, deposit_sigil_record},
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
    pub fn verify(&self) -> bool {
        true
    }
}

/// The spec's coin proof, as handed from whoever proved it to the receiver:
/// the public statement it certifies, the plaintext witness
/// [`Self::verify`] rechecks, and the recursive proof (the stub).
///
/// [`Self::verify`] is the one check a receiver makes of the proof, and
/// after it the receive relation reads the [`statement`] alone.
///
/// Serialises to a hex string (like a coin code, just larger) for the
/// handoff; see the `Display`/`FromStr` impls below.
///
/// [`statement`]: Self::statement
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinProof {
    /// The public statement: what the receiver credits, and the sent coins
    /// it was opened under.
    pub statement: CoinStatement,
    /// The part of the witness that travels, one of the two cases. Public so
    /// that a prover can build it and tests can tamper with it; the receive
    /// relation never reads it.
    pub witness: CoinWitness,
    pub proof: CoinRelationProof,
}

/// The coin proof's public statement, the same for both cases: the coin as
/// its receiver credits it — the spec's `coinID`, `value`, `recipient` and
/// supplied `anchor` — and the sent-coin accumulator `(R, N)` its leaf was
/// opened under. The ID is derived by the case that proved the coin, never
/// supplied; the statement carries no tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinStatement {
    /// The coin, under its ID and timed at `ℓ_pub`, the root its finalising
    /// sigil's publication verified under.
    pub coin: ReceivedCoin,
    /// `R`: the sent-coin root of the state the finalising sigil committed
    /// to — the prepared sigil's for an account coin, the deposit account's
    /// for a deposit.
    pub sent_root: CoinAccumulatorRoot,
    /// `N`: its length; every leaf below it is finalised.
    pub sent_count: u64,
}

/// What a [`CoinProof`] carries of its witness: which case proved the coin,
/// and the inputs [`CoinProof::verify`] rechecks hash-only. The spec keeps
/// all of this inside the wrapper circuit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoinWitness {
    /// The coin is among the sent coins a published sigil committed to: its
    /// leaf and opening. The prepared sigil and the publication evidence
    /// ([`AccountCoinWitness`]) stay with the prover, behind the stub.
    Account(CoinOpening),
    /// The coin is a deposit of a DA block, finalised by its deposit sigil:
    /// the whole witness, every check of which is a hash.
    Deposit(Box<DepositCoinWitness>),
}

/// A coin's place in a sent-coin accumulator: the outgoing leaf, its index
/// and its opening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinOpening {
    /// The coin as its sender addressed it and appended it to its sent
    /// coins: the leaf the opening proves.
    pub coin: Coin,
    /// The coin's index in the sender's sent coins.
    pub index: u64,
    /// The MMR opening of `coin`'s leaf at `index`.
    pub opening: MmrInclusionProof,
}

impl CoinOpening {
    /// Whether the coin opens under the sent-coin root `root` of length
    /// `count`, at an index below it.
    pub fn opens_under(&self, root: &CoinAccumulatorRoot, count: u64) -> bool {
        self.index < count
            && MmrAccumulator::verify_inclusion_at(
                &root.digest(),
                &self.coin.outgoing_leaf(),
                self.index,
                &self.opening,
            )
    }
}

/// The private inputs of [`CoinProof::prove`], the spec's account coin case:
/// a prepared sigil, the evidence that it landed, and the coin's place in
/// the sent coins it exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCoinWitness {
    pub prepared: PreparedSigil,
    /// The publication proof of `prepared.sigil`.
    pub publication: InclusionResponse,
    /// `ℓ_pub`: the root `publication` verifies under, which the prover has
    /// seen the validator attest.
    pub published_at: StateRoot,
    /// The consistency proof from `prepared.end` to `published_at`.
    pub chain: MmrConsistencyProof,
    /// The coin at `index` in the sent coins `prepared` exposes, with its
    /// `opening` there.
    pub coin: Coin,
    pub index: u64,
    pub opening: MmrInclusionProof,
}

/// The deposit case of a coin proof: the spec's private inputs `ℓ`, the
/// block's deposit outputs in order, the index `i`, the publication root
/// `ℓ_pub` and the publication proof `Π_pub`, plus the coin they prove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepositCoinWitness {
    /// The deposit coin: the `index`-th of `deposits` as
    /// [`DepositOutput::coin`] forms it.
    pub coin: Coin,
    /// The coin's index among the block's deposit coins.
    pub index: u64,
    /// The ledger root the deposit account was built on: the root at the
    /// height before the block's, the spec's `ℓ`.
    pub ledger_root: StateRoot,
    /// The block's deposit outputs, in (transaction index, `vout`) order —
    /// the whole list, since the deposit account is a function of all of
    /// them.
    pub deposits: Vec<DepositOutput>,
    /// The root the deposit sigil's publication is proved under, the spec's
    /// `ℓ_pub`: the root the ledger had right after the block, of which the
    /// block is the newest leaf. The coin's time.
    pub publication_root: StateRoot,
    /// The publication proof of the deposit sigil, as a vRPC or archive
    /// serves it for the deposit key.
    pub publication: InclusionResponse,
}

impl DepositCoinWitness {
    /// The witness for the `index`-th deposit of the block whose deposit
    /// outputs are `deposits`, built on `ledger_root`, from the publication
    /// proof a node served for its deposit sigil, under the root that
    /// response names. `None` if there is no such deposit. Whether the result
    /// verifies is [`Self::verify`]'s to say.
    pub fn new(
        ledger_root: StateRoot,
        deposits: Vec<DepositOutput>,
        index: u64,
        publication: InclusionResponse,
    ) -> Option<Self> {
        let coin = deposits.get(usize::try_from(index).ok()?)?.coin();
        Some(Self {
            coin,
            index,
            ledger_root,
            deposits,
            publication_root: publication.root,
            publication,
        })
    }

    /// The coin's time: the root the deposit sigil's publication verifies
    /// under.
    pub fn time(&self) -> StateRoot {
        self.publication_root
    }

    /// The statement this witness proves: the deposit coin under its
    /// deposit-domain ID ([`deposit_coin_id`]), timed at the publication
    /// root, and the deposit account's sent coins — `Σ_dep.sentCoins` and
    /// its length — as `(R, N)`.
    pub fn statement(&self) -> CoinStatement {
        let account = DepositAccount::new(&self.ledger_root, &self.deposits);
        CoinStatement {
            coin: ReceivedCoin {
                coin_id: deposit_coin_id(&self.coin.tag),
                recipient: self.coin.recipient,
                amount: self.coin.amount,
                anchor: self.time(),
            },
            sent_root: account.sent_root(),
            sent_count: account.count(),
        }
    }

    /// The spec's deposit case:
    ///
    /// - the coin is the leaf of the `index`-th deposit, with `index` below
    ///   the block's deposit count — its tag the outpoint's, its terms the
    ///   output's;
    /// - its value is in range;
    /// - the deposit account, rebuilt from `ledger_root` and `deposits`,
    ///   gives the deposit key and the commitment, and `publication` places
    ///   exactly the deposit sigil `(P_dep(ℓ), cm(Σ_dep), ℓ, ⊥)` — nullifier,
    ///   commitment, anchor, absent nonce and consensus attribution all
    ///   recomputed, as [`deposit_sigil_record`] — in the sigil tree of the
    ///   newest block under `publication_root`
    ///   ([`InclusionResponse::verify_against_root`]).
    ///
    /// The supplied anchor is `publication_root` by construction
    /// ([`Self::time`]). All hash-only; whether `publication_root` is a root
    /// the validator stands behind is the receiver's check, out of circuit.
    pub fn verify(&self) -> bool {
        let Some(deposit) = usize::try_from(self.index)
            .ok()
            .and_then(|index| self.deposits.get(index))
        else {
            return false;
        };
        deposit.coin() == self.coin
            && self.coin.amount.in_range()
            && self
                .publication
                .verify_against_root(&self.publication_root, &deposit_key(&self.ledger_root))
            && self.publication.record() == deposit_sigil_record(&self.ledger_root, &self.deposits)
    }
}

impl CoinWitness {
    /// The coin's index among the sent coins it is opened under: the
    /// sender's, or the deposit account's.
    pub fn index(&self) -> u64 {
        match self {
            Self::Account(opening) => opening.index,
            Self::Deposit(witness) => witness.index,
        }
    }

    /// The coin's outgoing leaf, as the account that sent it — or the
    /// deposit account — holds it.
    pub fn coin(&self) -> &Coin {
        match self {
            Self::Account(opening) => &opening.coin,
            Self::Deposit(witness) => &witness.coin,
        }
    }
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
    /// - The coin's ID is its tag's in the send domain ([`send_coin_id`]).
    ///
    /// `uniqueness_window` is the consensus window `B`, a public input. The
    /// statement is the coin under that ID timed at `published_at`, and
    /// `(R, N)`.
    pub fn prove(
        witness: AccountCoinWitness,
        uniqueness_window: u32,
    ) -> Result<Self, RelationError> {
        let AccountCoinWitness {
            prepared,
            publication,
            published_at,
            chain,
            coin,
            index,
            opening,
        } = witness;
        ensure(prepared.verify(), "prepared sigil proof does not verify")?;
        verify_sigil(
            &prepared,
            &publication,
            &published_at,
            &chain,
            uniqueness_window,
        )?;
        let proof = Self {
            statement: CoinStatement {
                coin: coin.sent(published_at),
                sent_root: prepared.sent_root,
                sent_count: prepared.sent_count,
            },
            witness: CoinWitness::Account(CoinOpening {
                coin,
                index,
                opening,
            }),
            proof: CoinRelationProof,
        };
        ensure(
            proof.witness_proves_statement(),
            "coin does not open below the prepared sigil's sent count",
        )?;
        Ok(proof)
    }

    /// The spec's deposit coin case: prove the `witness.index`-th deposit of
    /// a block finalised by the deposit sigil consensus inserted for it
    /// ([`DepositCoinWitness::verify`]). The statement is the deposit under
    /// its deposit-domain ID timed at the publication root, and the deposit
    /// account's sent coins as `(R, N)`.
    pub fn prove_deposit(witness: DepositCoinWitness) -> Result<Self, RelationError> {
        ensure(
            witness.verify(),
            "deposit coin is not one the deposit sigil finalises",
        )?;
        Ok(Self {
            statement: witness.statement(),
            witness: CoinWitness::Deposit(Box::new(witness)),
            proof: CoinRelationProof,
        })
    }

    /// The hash-only half of the relation: the witness the proof carries
    /// satisfies its case, and the statement is the one it proves — the
    /// public inputs constrained to the witness, as the circuit would.
    fn witness_proves_statement(&self) -> bool {
        match &self.witness {
            CoinWitness::Account(opening) => {
                opening.opens_under(&self.statement.sent_root, self.statement.sent_count)
                    && self.statement.coin == opening.coin.sent(self.statement.coin.anchor)
            }
            CoinWitness::Deposit(witness) => {
                witness.verify() && witness.statement() == self.statement
            }
        }
    }

    /// The coin's outgoing leaf, as its sender holds it.
    pub fn coin(&self) -> &Coin {
        self.witness.coin()
    }

    /// The coin's time: the root the finalising sigil's publication verified
    /// under, a ledger state that contains the finalisation of this coin.
    pub fn time(&self) -> StateRoot {
        self.statement.coin.anchor
    }

    /// The coin's `ledgerState` (the spec's Coin field): a ledger state that
    /// contains the sender's finalisation. Fork rollback — the field's
    /// consumer in the spec — waits on fork handling.
    pub fn ledger_state(&self) -> StateRoot {
        self.time()
    }

    /// The coin as a receiver credits and holds it: under its ID, timed at
    /// [`Self::time`].
    pub fn credited(&self) -> ReceivedCoin {
        self.statement.coin
    }

    /// The spec's "recursively verify incoming coin proof π_c": the proof
    /// holds (the PCD stub), and the witness it carries proves its statement
    /// — for an account coin the leaf opens at its index against the sent
    /// root below the count the statement carries
    /// ([`MmrAccumulator::verify_inclusion_at`]) and the ID is the tag's in
    /// the send domain; for a deposit the whole case
    /// ([`DepositCoinWitness::verify`]). All hash-only, so a relation can
    /// make them; whether the anchor is real is the receiver's check, out of
    /// circuit.
    pub fn verify(&self) -> bool {
        self.proof.verify() && self.witness_proves_statement()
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
        MmrAccumulator::verify_consistency(&tip.root().digest(), &self.time().digest(), consistency)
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
    /// The coin at `index` in the sent coins `prepared` exposes.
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
    pub fn verify(&self) -> bool {
        self.prepared.verify()
            && self.opens_under(&self.prepared.sent_root, self.prepared.sent_count)
    }

    /// Whether the coin opens under the sent-coin root `root` of length
    /// `count`, at an index below it: the part of [`Self::verify`] that needs
    /// no proof, so a payee holding the `R` and `N` of a prepared sigil it
    /// verified can check another handoff on that sigil against them.
    pub fn opens_under(&self, root: &CoinAccumulatorRoot, count: u64) -> bool {
        self.index < count
            && MmrAccumulator::verify_inclusion_at(
                &root.digest(),
                &self.coin.outgoing_leaf(),
                self.index,
                &self.opening,
            )
    }

    /// The ID the completed proof will state for the coin: its tag's in the
    /// send domain, a pending coin being an account's.
    pub fn coin_id(&self) -> CoinId {
        send_coin_id(&self.coin.tag)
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
            AccountCoinWitness {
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
    /// The ID a receiver records the coin under: the one the proof states,
    /// or the one a pending coin's proof will.
    pub fn coin_id(&self) -> CoinId {
        match self {
            Self::Proof(proof) => proof.statement.coin.coin_id,
            Self::Pending(pending) => pending.coin_id(),
        }
    }

    /// The coin handed over, as its sender's outgoing leaf.
    pub fn coin(&self) -> &Coin {
        match self {
            Self::Proof(proof) => proof.coin(),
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
        claim::deposit::consensus_publisher,
        ledger::StateRoot,
        relations::prepare_sigil::prepare_sigil,
        resource::{
            id::{Address, IDSeed},
            value::Value,
        },
        state::account::account_state::sent_coin_opening,
        testing::{attested, bundle, sigil, test_publisher, validator_key},
        vrpc::FullVrpc,
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

    fn coin(i: u8) -> Coin {
        Coin {
            tag: [i; 32],
            recipient: Address([3u8; 32]),
            amount: Value(u64::from(i)),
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
        account.proof.sent_root = account.state.sent_root();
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
        fn witness(&self, index: usize) -> AccountCoinWitness {
            AccountCoinWitness {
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

    /// The opening an account proof carries.
    fn opening(proof: &CoinProof) -> &CoinOpening {
        match &proof.witness {
            CoinWitness::Account(opening) => opening,
            CoinWitness::Deposit(_) => panic!("an account coin"),
        }
    }

    fn opening_mut(proof: &mut CoinProof) -> &mut CoinOpening {
        match &mut proof.witness {
            CoinWitness::Account(opening) => opening,
            CoinWitness::Deposit(_) => panic!("an account coin"),
        }
    }

    /// The statement is the coin under its send-domain ID timed at the
    /// publication root, and the sent accumulator the prepared sigil
    /// exposed; the proof carries the leaf and its place there.
    #[test]
    fn the_statement_is_the_coin_the_sent_coins_and_the_publication_root() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proof = CoinProof::prove(landed.witness(1), B).unwrap();
        assert!(proof.verify());
        assert_eq!(proof.coin(), &coin(4));
        assert_eq!(opening(&proof).index, 1);
        assert_eq!(proof.witness.index(), 1);
        assert_eq!(proof.statement.sent_root, landed.prepared.sent_root);
        assert_eq!(proof.statement.sent_count, 3);
        assert_eq!(proof.time(), landed.publication.root);
        assert_eq!(
            proof.statement.coin,
            ReceivedCoin {
                coin_id: send_coin_id(&coin(4).tag),
                recipient: coin(4).recipient,
                amount: coin(4).amount,
                anchor: landed.publication.root,
            }
        );
        assert_eq!(proof.credited(), coin(4).sent(landed.publication.root));
        assert_eq!(
            crate::wire::encode(&proof),
            crate::wire::encode(&(proof.statement, proof.witness.clone(), CoinRelationProof))
        );
    }

    /// The statement is held to the witness: a proof whose statement claims
    /// another value, payee, ID or time than its witness proves does not
    /// verify, however sound the witness.
    #[test]
    fn the_statement_must_be_the_one_the_witness_proves() {
        let landed = landed(&[coin(4)]);
        let proof = CoinProof::prove(landed.witness(0), B).unwrap();
        assert!(proof.verify());

        let mut inflated = proof.clone();
        inflated.statement.coin.amount = Value(400);
        assert!(!inflated.verify());
        let mut readdressed = proof.clone();
        readdressed.statement.coin.recipient = Address([7u8; 32]);
        assert!(!readdressed.verify());
        let mut renamed = proof.clone();
        renamed.statement.coin.coin_id = [8u8; 32];
        assert!(!renamed.verify());
        // The tag itself is not the ID.
        let mut bare = proof.clone();
        bare.statement.coin.coin_id = coin(4).tag;
        assert!(!bare.verify());
        // And a sound statement over an unsound witness fails on the witness.
        let mut unsound = proof.clone();
        opening_mut(&mut unsound).index = 5;
        assert!(!unsound.verify());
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
            assert_eq!(proof.coin(), &landed.coins[i]);
            assert_eq!(
                (
                    proof.statement.sent_root,
                    proof.statement.sent_count,
                    proof.time()
                ),
                (
                    proofs[0].statement.sent_root,
                    proofs[0].statement.sent_count,
                    proofs[0].time()
                )
            );
        }
    }

    /// The coin has to open, as the leaf it is, at the index the witness
    /// names, against the sent root the prepared sigil exposes: another
    /// index or a coin with any term changed fails to prove, and a proof
    /// altered the same way fails to verify.
    #[test]
    fn the_coin_opens_against_the_prepared_sigils_sent_root() {
        let landed = landed(&[coin(5), coin(4), coin(6)]);
        let proof = CoinProof::prove(landed.witness(1), B).unwrap();
        let refused = |witness: AccountCoinWitness| {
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
        let mut retagged = landed.witness(1);
        retagged.coin.tag = [9u8; 32];
        refused(retagged);

        let mut elsewhere = proof.clone();
        elsewhere.statement.sent_root = CoinAccumulatorRoot([8u8; 32]);
        assert!(!elsewhere.verify());
        let mut beyond = proof.clone();
        beyond.statement.sent_count = 1;
        assert!(!beyond.verify());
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
        assert!(pending.verify());
        assert_eq!(pending.nullifier(), landed.prepared.sigil.nullifier());
        assert_eq!(pending.coin_id(), send_coin_id(&coin(4).tag));
        let mut beyond = pending.clone();
        beyond.index = 5;
        assert!(!beyond.verify());
        let mut swapped = pending.clone();
        swapped.coin = coin(5);
        assert!(!swapped.verify());

        let completed = pending
            .complete(
                landed.publication.clone(),
                landed.publication.root,
                landed.chain.clone(),
                B,
            )
            .unwrap();
        assert_eq!(completed, CoinProof::prove(landed.witness(1), B).unwrap());
        assert_eq!(
            CoinHandoff::Proof(Box::new(completed.clone())).coin_id(),
            landed.pending(1).coin_id()
        );
        assert_eq!(completed.credited().coin_id, landed.pending(1).coin_id());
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
            .root_consistency_between(&proof.time(), &tip.root)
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
                .root_consistency_between(&tip.root, &proof.time())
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
        let at_anchor = proof.time();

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
        forged.statement.coin.anchor = StateRoot([0xab; 32]);
        assert!(!forged.anchor_is_attested(&tip, &consistency.proof));
    }

    // The deposit case.
    // ------------------------------------------------------------------

    /// Two deposits of a block, paying two addresses.
    fn deposits() -> Vec<DepositOutput> {
        vec![
            DepositOutput {
                txid: [0xa1; 32],
                vout: 0,
                value: Value(5),
                recipient: Address([0x11; 32]),
            },
            DepositOutput {
                txid: [0xb2; 32],
                vout: 1,
                value: Value(7),
                recipient: Address([0x22; 32]),
            },
        ]
    }

    /// A ledger whose first block carries [`deposits`] beside one bundled
    /// sigil, and the deposit sigil's publication proof as the node serves
    /// it: the deposit account was built on the genesis root, the root
    /// entering block 1.
    fn ledger_with_deposits() -> (FullVrpc, InclusionResponse) {
        let mut vrpc = crate::testing::test_vrpc();
        let outcome = vrpc.ingest_block_with_deposits(1, &deposits(), [bundle(&[sigil(1)])]);
        assert_eq!((outcome.accepted, outcome.rejected), (2, 0));
        let publication = vrpc
            .inclusion(deposit_key(&StateRoot::genesis()))
            .expect("consensus inserted the deposit sigil");
        (vrpc, publication)
    }

    /// The deposit proof of `deposits()[index]` in that ledger.
    fn deposit_proof(publication: InclusionResponse, index: u64) -> DepositCoinWitness {
        DepositCoinWitness::new(StateRoot::genesis(), deposits(), index, publication)
            .expect("in range")
    }

    /// Consensus inserts the deposit sigil first in its block, unsigned and
    /// attributed to the deposit key, and a node serves its publication
    /// proof like any other's: the record it serves is the one every party
    /// recomputes from the root and the deposits.
    #[test]
    fn consensus_inserts_the_deposit_sigil_first_in_its_block() {
        let (vrpc, publication) = ledger_with_deposits();
        let genesis = StateRoot::genesis();

        assert_eq!(publication.block_proof.index, 0);
        assert_eq!(publication.block_proof.leaf_count, 2);
        assert_eq!(publication.block.ordinal, 1);
        assert_eq!(
            publication.record(),
            deposit_sigil_record(&genesis, &deposits())
        );
        assert_eq!(publication.anchor, genesis.digest());
        assert_eq!(publication.nonce, [0u8; 32]);
        assert_eq!(publication.publisher, consensus_publisher());
        assert_eq!(
            publication.commitment,
            DepositAccount::new(&genesis, &deposits()).commit()
        );
        assert!(publication.verify_against_root(&publication.root, &deposit_key(&genesis)));
        // The bundled sigil follows it, attributed to its publisher.
        let bundled = vrpc.inclusion(sigil(1).nullifier()).expect("accepted");
        assert_eq!(bundled.block_proof.index, 1);
        assert_eq!(bundled.publisher, test_publisher().public());
        // The deposit key is spent in the window like any nullifier, and the
        // outcome's publishers are the bundles', not consensus.
        assert!(
            !vrpc
                .non_inclusion(deposit_key(&genesis))
                .verify(&deposit_key(&genesis))
        );
    }

    /// A block with deposits and no bundle is nullifier-bearing: the deposit
    /// sigil alone gives it a leaf. The deposit account of each block is
    /// built on the root entering it, so two blocks' deposit keys differ.
    #[test]
    fn a_block_of_deposits_alone_is_nullifier_bearing() {
        let mut vrpc = crate::testing::test_vrpc();
        let root0 = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let outcome = vrpc.ingest_block_with_deposits(1, &deposits()[..1], Vec::<Vec<u8>>::new());
        assert_eq!(outcome.accepted, 1);
        assert!(outcome.publishers.is_empty());
        let root1 = outcome.root;
        assert_ne!(root1, root0);

        let outcome = vrpc.ingest_block_with_deposits(2, &deposits()[1..], Vec::<Vec<u8>>::new());
        let root2 = outcome.root;
        assert_ne!(root2, root1);
        assert_ne!(deposit_key(&root0), deposit_key(&root1));
        let first = vrpc
            .inclusion(deposit_key(&root0))
            .expect("block 1's deposit sigil");
        let second = vrpc
            .inclusion(deposit_key(&root1))
            .expect("block 2's deposit sigil");
        assert_eq!((first.block.ordinal, second.block.ordinal), (1, 2));
        assert_eq!((first.root, second.root), (root1, root2));

        // A block with no deposits and no bundle leaves no leaf, as before.
        let outcome = vrpc.ingest_block_with_deposits(3, &[], Vec::<Vec<u8>>::new());
        assert_eq!(outcome.accepted, 0);
        assert_eq!(outcome.root, root2);
    }

    /// A rescanned block — re-presented at or below the last ingested
    /// height after a DA reorganisation — inserts no second deposit sigil:
    /// its deposits were recorded the first time, and like its bundles they
    /// change nothing on the rescan.
    #[test]
    fn a_rescanned_blocks_deposits_are_not_inserted_again() {
        let (mut vrpc, publication) = ledger_with_deposits();
        let root1 = publication.root;
        let outcome = vrpc.ingest_block_with_deposits(1, &deposits(), [bundle(&[sigil(1)])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert_eq!(outcome.root, root1);
        // The deposit sigil of the first ingest is the only one, and no
        // deposit account was built on root 1 for the rescan.
        assert!(vrpc.inclusion(deposit_key(&root1)).is_none());
        assert!(vrpc.inclusion(deposit_key(&StateRoot::genesis())).is_some());
    }

    /// Rescanning several deposit blocks in turn inserts none of them again:
    /// the first rescan moves the scan cursor back below the second block,
    /// and the second block is still recognised as one the ledger holds.
    /// A deposit block above every recorded height is new, whatever the
    /// cursor says.
    #[test]
    fn rescanning_two_deposit_blocks_inserts_neither_again() {
        let mut vrpc = crate::testing::test_vrpc();
        let none = Vec::<Vec<u8>>::new;
        vrpc.ingest_block_with_deposits(1, &deposits()[..1], none());
        let root1 = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block_with_deposits(2, &deposits()[1..], none());
        let root2 = vrpc.non_inclusion(Nullifier::RESERVED).root;

        for _ in 0..2 {
            let first = vrpc.ingest_block_with_deposits(1, &deposits()[..1], none());
            let second = vrpc.ingest_block_with_deposits(2, &deposits()[1..], none());
            assert_eq!((first.accepted, second.accepted), (0, 0));
            assert_eq!((first.root, second.root), (root2, root2));
        }
        assert!(vrpc.inclusion(deposit_key(&root2)).is_none());
        assert!(vrpc.inclusion(deposit_key(&root1)).is_some());

        // An empty block above the tip moves the cursor but leaves no ledger
        // block, so a deposit block at that height is still taken, once.
        vrpc.ingest_block(3, none());
        let third = vrpc.ingest_block_with_deposits(3, &deposits(), none());
        assert_eq!(third.accepted, 1);
        assert_ne!(third.root, root2);
        let again = vrpc.ingest_block_with_deposits(3, &deposits(), none());
        assert_eq!((again.accepted, again.root), (0, third.root));
    }

    /// A bundle cannot carry a deposit sigil. Its nullifier is a hash: when
    /// that is no x-only key the bundle does not decode, and when it happens
    /// to be one nobody can sign under it, so the bundle's aggregate does
    /// not verify. Consensus takes the deposit sigil from the block, never
    /// from a bundle.
    #[test]
    fn a_bundled_deposit_sigil_is_rejected() {
        use crate::claim::sigil::{Sigil, decode_bundle};
        use crate::resource::id::PublicKey;

        let mut vrpc = crate::testing::test_vrpc();
        let genesis = StateRoot::genesis();
        let record = deposit_sigil_record(&genesis, &deposits());
        let forged = match PublicKey::from_bytes(record.nullifier.0) {
            // The common case: the deposit key is not an x coordinate, so no
            // bundle can even name it. Forge the bytes directly: the one
            // sigil's nullifier follows the publisher, the bundle signature,
            // the aggregate response, and its group's anchor and count.
            Err(_) => {
                let mut bundle = bundle(&[sigil(1)]);
                let entry = 32 + 64 + 32 + 32 + 1;
                assert_eq!(bundle[entry..entry + 32], sigil(1).nullifier().0);
                bundle[entry..entry + 32].copy_from_slice(&record.nullifier.0);
                assert!(decode_bundle(&bundle).is_none());
                bundle
            }
            // The rare case: it is one, and no signature for it exists; one
            // made under another key does not aggregate.
            Ok(pubkey) => bundle(&[Sigil {
                pubkey,
                msg: record.commitment,
                anchor: genesis.digest(),
                sig: sigil(1).sig,
            }]),
        };
        let outcome = vrpc.ingest_block(1, [forged.clone()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert!(vrpc.inclusion(deposit_key(&genesis)).is_none());

        // Beside the block's own deposits, consensus's copy is the one
        // accepted and the bundle still rejected.
        let root1 = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let outcome = vrpc.ingest_block_with_deposits(2, &deposits(), [forged]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        let served = vrpc
            .inclusion(deposit_key(&root1))
            .expect("consensus's deposit sigil");
        assert_eq!(served.block_proof.leaf_count, 1);
        assert_eq!(served.publisher, consensus_publisher());
    }

    /// A deposit coin is proved through the deposit sigil: rebuilt from the
    /// root and the block's deposits, found in the block by the publication
    /// proof, the coin the `i`-th deposit's leaf. Its time is the root right
    /// after the block, and what a receiver credits is the deposit timed
    /// there.
    #[test]
    fn a_deposit_coin_is_proved_through_the_deposit_sigil() {
        let (_vrpc, publication) = ledger_with_deposits();
        let publication_root = publication.root;
        for index in 0..2u64 {
            let proof = deposit_proof(publication.clone(), index);
            assert!(proof.verify());
            let deposit = deposits()[index as usize];
            assert_eq!(proof.coin, deposit.coin());
            assert_eq!(proof.time(), publication_root);

            let wrapped = CoinProof::prove_deposit(proof).unwrap();
            assert!(wrapped.verify());
            assert_eq!(wrapped.time(), publication_root);
            assert_eq!(wrapped.coin(), &deposit.coin());
            let account = DepositAccount::new(&StateRoot::genesis(), &deposits());
            assert_eq!(
                wrapped.statement,
                CoinStatement {
                    coin: ReceivedCoin {
                        coin_id: deposit_coin_id(&deposit.coin().tag),
                        amount: deposit.value,
                        recipient: deposit.recipient,
                        anchor: publication_root,
                    },
                    sent_root: account.sent_root(),
                    sent_count: 2,
                }
            );
            assert_eq!(wrapped.credited(), deposit.received(publication_root));
            // In the deposit domain: the same tag sent by an account would
            // be another coin to the receiver.
            assert_ne!(
                wrapped.statement.coin.coin_id,
                send_coin_id(&deposit.coin().tag)
            );
            // The statement is held to the witness here too.
            let mut inflated = wrapped.clone();
            inflated.statement.coin.amount = Value(1_000);
            assert!(!inflated.verify());
            let mut elsewhere = wrapped.clone();
            elsewhere.statement.sent_root = CoinAccumulatorRoot([8u8; 32]);
            assert!(!elsewhere.verify());
        }
        // There is no third deposit to prove.
        assert_eq!(
            DepositCoinWitness::new(StateRoot::genesis(), deposits(), 2, publication),
            None
        );
    }

    /// The coin has to be the `i`-th deposit's leaf and in range: another
    /// index, another coin, a repriced, readdressed or retagged one, or an
    /// index past the block's deposits all fail, to verify and to prove.
    #[test]
    fn the_deposit_coin_is_the_indexed_deposits_leaf() {
        let (_vrpc, publication) = ledger_with_deposits();
        let proof = deposit_proof(publication, 1);
        assert!(proof.verify());

        let mut moved = proof.clone();
        moved.index = 0;
        assert!(!moved.verify());
        let mut swapped = proof.clone();
        swapped.coin = deposits()[0].coin();
        assert!(!swapped.verify());
        let mut repriced = proof.clone();
        repriced.coin.amount = Value(700);
        assert!(!repriced.verify());
        let mut readdressed = proof.clone();
        readdressed.coin.recipient = Address([0x33; 32]);
        assert!(!readdressed.verify());
        let mut retagged = proof.clone();
        retagged.coin.tag = [9u8; 32];
        assert!(!retagged.verify());
        let mut beyond = proof.clone();
        beyond.index = 2;
        assert!(!beyond.verify());
        let mut huge = proof.clone();
        huge.index = u64::MAX;
        assert!(!huge.verify());
        assert!(matches!(
            CoinProof::prove_deposit(huge),
            Err(RelationError::Violated(
                "deposit coin is not one the deposit sigil finalises"
            ))
        ));
    }

    /// The deposit list has to be the one consensus extracted: a list with
    /// an output added, dropped, reordered or repriced rebuilds another
    /// deposit account, whose sigil is in no block. The coin proved is
    /// bound to the list through it, so a deposit cannot be inflated by
    /// restating the block.
    #[test]
    fn a_deposit_list_other_than_consensuss_has_no_sigil() {
        let (_vrpc, publication) = ledger_with_deposits();
        let proof = deposit_proof(publication, 0);
        assert!(proof.verify());

        let mut inflated = proof.clone();
        inflated.deposits[0].value = Value(500);
        inflated.coin = inflated.deposits[0].coin();
        assert!(!inflated.verify());
        let mut extra = proof.clone();
        extra.deposits.push(DepositOutput {
            txid: [0xc3; 32],
            vout: 0,
            value: Value(1),
            recipient: Address([0x33; 32]),
        });
        assert!(!extra.verify());
        let mut dropped = proof.clone();
        dropped.deposits.pop();
        assert!(!dropped.verify());
        let mut reordered = proof.clone();
        reordered.deposits.reverse();
        reordered.index = 1;
        assert!(!reordered.verify());
    }

    /// The deposit sigil is specific to the root the account was built on,
    /// and its publication to the root right after its block: another
    /// ledger root gives another key, and the proof under a later root — or
    /// under one the ledger never had — does not place the block as the
    /// newest leaf.
    #[test]
    fn the_deposit_proof_is_bound_to_both_roots() {
        let (mut vrpc, publication) = ledger_with_deposits();
        let proof = deposit_proof(publication, 0);
        assert!(proof.verify());

        let mut other_root = proof.clone();
        other_root.ledger_root = proof.publication_root;
        assert!(!other_root.verify());

        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let mut later = proof.clone();
        later.publication_root = tip;
        assert!(!later.verify());
        let mut forged = proof.clone();
        forged.publication_root = StateRoot([0xab; 32]);
        assert!(!forged.verify());

        // The proof still verifies under the root it was served under,
        // however far the tip has moved; and a receiver attests that root
        // by a consistency proof to the signed tip, as for any coin's time.
        assert!(proof.verify());
        let key = validator_key(5);
        let consistency = vrpc
            .root_consistency_between(&proof.publication_root, &tip)
            .expect("a real gap");
        let wrapped = CoinProof::prove_deposit(proof).unwrap();
        assert!(wrapped.anchor_is_attested(&attested(&key, tip), &consistency.proof));
        assert!(
            !wrapped.anchor_is_attested(&attested(&key, tip), &MmrConsistencyProof::identity())
        );
    }

    /// A publication proof for a signed sigil in the same block is not the
    /// deposit sigil's, nor does one deposit block's sigil prove another's
    /// deposits.
    #[test]
    fn a_deposit_proof_needs_the_deposit_sigils_own_publication() {
        let (mut vrpc, publication) = ledger_with_deposits();
        let bundled = vrpc.inclusion(sigil(1).nullifier()).expect("accepted");
        let mut other_sigil = deposit_proof(publication.clone(), 0);
        other_sigil.publication = bundled;
        assert!(!other_sigil.verify());

        // Block 2 deposits the same outputs again (as if a second block
        // paid the same way): its deposit sigil is another key's, and does
        // not prove block 1's deposits, nor block 1's sigil block 2's.
        let root1 = publication.root;
        vrpc.ingest_block_with_deposits(2, &deposits(), Vec::<Vec<u8>>::new());
        let second = vrpc
            .inclusion(deposit_key(&root1))
            .expect("block 2's deposit sigil");
        let mut crossed = deposit_proof(publication, 0);
        crossed.publication = second.clone();
        assert!(!crossed.verify());
        crossed.publication_root = second.root;
        assert!(!crossed.verify());
        // Built on root 1 for block 2, the same outputs prove again — as a
        // different coin? No: the same outpoint is the same tag and so the
        // same ID, so a receiver credits it once.
        let again = DepositCoinWitness::new(root1, deposits(), 0, second).expect("in range");
        assert!(again.verify());
        assert_eq!(again.coin.tag, deposits()[0].coin().tag);
        assert_eq!(
            again.statement().coin.coin_id,
            deposit_coin_id(&deposits()[0].coin().tag)
        );
    }

    /// A deposit above `MAX_MONEY` is not creditable, however faithfully
    /// consensus recorded it.
    #[test]
    fn a_deposit_above_max_money_is_refused() {
        let mut vrpc = crate::testing::test_vrpc();
        let deposits = vec![DepositOutput {
            value: Value(crate::parameters::MAX_MONEY + 1),
            ..deposits()[0]
        }];
        vrpc.ingest_block_with_deposits(1, &deposits, Vec::<Vec<u8>>::new());
        let publication = vrpc
            .inclusion(deposit_key(&StateRoot::genesis()))
            .expect("inserted");
        let proof = DepositCoinWitness::new(StateRoot::genesis(), deposits, 0, publication)
            .expect("in range");
        assert!(!proof.verify());
    }

    /// Both cases cross the handoff wire and come back verifying.
    #[test]
    fn coin_proofs_of_both_cases_round_trip_the_handoff() {
        let landed = landed(&[coin(4)]);
        let account = CoinProof::prove(landed.witness(0), B).unwrap();
        let wire: CoinProof = account.to_string().parse().expect("a coin proof");
        assert_eq!(wire, account);
        assert!(wire.verify());

        let (_vrpc, publication) = ledger_with_deposits();
        let deposit = CoinProof::prove_deposit(deposit_proof(publication, 1)).unwrap();
        let wire: CoinProof = deposit.to_string().parse().expect("a coin proof");
        assert_eq!(wire, deposit);
        assert!(wire.verify());
        assert_ne!(account.to_string(), deposit.to_string());
        assert_eq!("not hex".parse::<CoinProof>(), Err(ParseCoinProofError));
        // A deposit has no pending form: its sigil is consensus's own.
        assert!(deposit.to_string().parse::<PendingCoin>().is_err());
    }
}
