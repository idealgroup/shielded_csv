//! Relation checkers. Each takes the witnesses a prover would present — the
//! claimed output state included — and constrains them against each other,
//! returning the first violated constraint as a [`RelationError`].
//!
//! The recursive proofs are the one stub; every other check here — Merkle
//! and tree openings, hash derivations — is real. No relation verifies a
//! signature, reads a receipt or attestation, or takes a vRPC response:
//! those checks are its callers' (`docs/relations.md`).
//!
//! The relations are the two proofs of the MORPS prover's two-proof design
//! (`docs/morps.md` §5): the account proof `A`, which every
//! account transition makes ([`state_transition`]), and the prepare proof
//! `P` ([`prepare`]), the one proof a sender hands over. A coin is a `P`
//! with Merkle paths attached and no proof of its own ([`coin`]).
//!
//! This is the proof system's seam: [`AccountProver`], one method per
//! transition where a proof is made and one per proof kind where one is
//! decided. In tests, [`Mock`] implements it by checking each relation in
//! the clear. Production callers supply the network's prover and decider.

pub mod coin;

pub mod landing;

mod mock;

pub use mock::Mock;

pub mod prepare;

pub mod state_transition;

use std::fmt;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::{
        LedgerRef, StateRoot,
        accumulator::{AppendOnlyAccumulator, History, HistoryExtension, ReceivedAbsence},
    },
    parameters::SEND_SLOTS,
};

use self::{
    coin::SentCoin,
    landing::Landing,
    prepare::{PrepareWitness, Prepared},
    state_transition::{
        Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof, exclude::Exclusion,
    },
};

/// The proof system for the account relations (`docs/relations.md`): one
/// prove method per transition, each taking its witnesses and returning its
/// output statement, and one decide method per proof kind. A prover holds
/// its own public parameters — the consensus window `B` for [`Mock`] — so no
/// method takes them. The associated types are the proofs the statements
/// carry; a relation that consumes a coin's prepare statement decides it
/// with the same prover. An account predecessor is the caller's own, decided
/// when its wallet was built (`Wallet::build`) or proved by this prover, and
/// a prover may take it as given; [`Mock`] decides it. A refused witness is
/// the first violated constraint.
///
/// A prover computes no state. The next account state is its caller's to
/// compute (the [`AccountRecord`] methods) and to pass in as the claimed
/// state; a state transition returns that same state, unchanged, with the
/// proof of it, opened by `next_blind` where the transition changes the
/// core (Send, Receive, ReceiveDeposit, Ratchet, Mint): a fresh blind the
/// caller draws (`docs/shielded-csv-sigil-mac.md` §3.1). Exclude and
/// Disprove keep their input's. Every prove method takes `seed`, the 256-bit
/// seed its randomness is expanded from; [`Mock`] ignores it.
pub trait AccountProver: Sized + Clone + fmt::Debug + PartialEq + Eq {
    /// The proof an [`AccountValidityProof`] carries: an `A`.
    type AccountProof: Clone + fmt::Debug + Eq + Serialize + DeserializeOwned;
    /// The proof a [`Prepared`] carries: a `P`.
    type PrepareProof: Clone + fmt::Debug + Eq + Serialize + DeserializeOwned;

    /// Genesis ([`state_transition::genesis`]). The claimed state supplies
    /// both key slots, the current one open and the next as its digest.
    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// The demo's unbacked issuance ([`state_transition::check_mint`]). Mock
    /// only: a real prover refuses it.
    fn mint(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Send ([`state_transition::outgoing_coin`]).
    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coins: &[Coin; SEND_SLOTS],
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Exclude ([`state_transition::exclude`]).
    fn exclude(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Exclusion,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Disprove ([`state_transition::disprove`]).
    fn disprove(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Disproof,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Ratchet ([`state_transition::ratchet`]): from the account's own
    /// prepare proof, the state whose core it prepared opened by `blind`.
    #[allow(clippy::too_many_arguments)]
    fn ratchet(
        &self,
        prepared: &Prepared<Self>,
        finalised: AccountRecord,
        blind: u128,
        ratcheted: AccountRecord,
        landing: &Landing,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Receive ([`state_transition::incoming_coin`]).
    #[allow(clippy::too_many_arguments)]
    fn receive(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coin: &SentCoin<Self>,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// ReceiveDeposit ([`state_transition::deposit`]).
    #[allow(clippy::too_many_arguments)]
    fn receive_deposit(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        deposit: &DepositCoin,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError>;
    /// Prepare ([`prepare`]).
    fn prepare(
        &self,
        account: &Account<Self>,
        witness: &PrepareWitness,
        seed: [u8; 32],
    ) -> Result<Prepared<Self>, RelationError>;

    /// Whether this prover handles the proof's system. This distinguishes
    /// an incompatible stored proof from a failed verification. Provers
    /// whose proof type names just one system accept the type by default.
    fn supports_account_proof(&self, _proof: &Self::AccountProof) -> bool {
        true
    }
    /// Decide an account proof's statement. [`Account::verify`] adds the
    /// opening of its commitment.
    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool;
    /// Decide a prepare proof's statement.
    fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool;
    /// The consensus uniqueness window `B` this prover proves and decides
    /// under: what a coin's publication is checked against, never the window
    /// a statement carries.
    fn uniqueness_window(&self) -> u32;
}

/// Two ledgers on one chain, ordered by the prover — a witness bit of
/// Exclude and Receive (`docs/morps.md` §5) — with
/// the one prefix proof from the older to the newer. Prefix is reflexive, so
/// either order holds equal ledgers with the ledger's proof over itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Chain {
    /// The other ledger extends the account's ledger state.
    Extends(HistoryExtension),
    /// The account's ledger state extends the other ledger.
    Within(HistoryExtension),
}

impl Chain {
    /// The newer of the account's `held` ledger and `other`, if the prefix
    /// proof shows the older a prefix of the newer in this order.
    pub fn newer(&self, held: &LedgerRef, other: &LedgerRef) -> Option<LedgerRef> {
        let (older, newer, proof) = match self {
            Self::Extends(proof) => (held, other, proof),
            Self::Within(proof) => (other, held, proof),
        };
        History::verify_consistency(
            &StateRoot::of(newer).digest(),
            &StateRoot::of(older).digest(),
            proof,
        )
        .then_some(*newer)
    }
}

/// A relation's constraint does not hold for the witnesses it was given,
/// named by its message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelationError {
    Violated(&'static str),
}

impl fmt::Display for RelationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Violated(message) => f.write_str(message),
        }
    }
}

// The message alone, so an unwrapped error panics with the constraint it
// names.
impl fmt::Debug for RelationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RelationError {}

/// `Ok` if `holds`, else the constraint `message` names as violated.
fn ensure(holds: bool, message: &'static str) -> Result<(), RelationError> {
    if holds {
        Ok(())
    } else {
        Err(RelationError::Violated(message))
    }
}
