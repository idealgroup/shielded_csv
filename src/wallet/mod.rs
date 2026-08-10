//! A minimal client wallet over a real [`AccountState`].
//!
//! The wallet is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It owns a BIP32 master seed and a
//! real account state (balance + coins), and mirrors ZeroSync's ZKCoins/Coins
//! wallet: `send` debits a real balance, produces a [`Coin`] for the recipient,
//! signs the account-state transition as a [`Transaction`], and POSTs it.
//!
//! # Account ID, addresses, and keys
//!
//! Everything hangs off an [`ID`] — the spec's `(randomSeed, ledgerAccumulator)`
//! — fixed once at [`Wallet::generate`] and never moved:
//!
//! - the **identity** digest ([`IDSeed::identity`]), which the committed
//!   [`AccountState::identity`] pins and every address opens to;
//! - the account's **diversified addresses**, `H(identity ‖ blind_i)` with
//!   per-index blinds derived from the seed — see [`Wallet::new_address`]. Many
//!   are valid at once and are mutually unlinkable, so a payer holding one
//!   cannot link it to payments made to another;
//! - the **genesis ephemeral key** `H(seed ‖ ledgerAccumulator)`
//!   ([`IDSeed::genesis_privkey`]), which nullifies the first transition.
//!
//! The ID's accumulator is the **inclusion MMR root** at creation — the one
//! append-only, consistency-provable commitment every node shape signs (see
//! [`Wallet::generate_at`]). Because it is a creation *lower bound* rather than a
//! freshness requirement, `generate` never needs connectivity: it takes the best
//! root the device knows ([`Wallet::generate_at`]) or falls back to the empty
//! one ([`Wallet::generate`]). A stale or empty root is sound — it only lengthens
//! the genesis lifetime-uniqueness range, and the empty root degenerates to the
//! full-history range that is the defined fallback. Addresses are therefore
//! issuable fully offline in every case, and [`Wallet::next_nullifier`] is stable
//! from birth: later anchoring never moves it.
//!
//! Keys after genesis keep the demo's BIP32 rotation (child `index + 1`);
//! sending bumps the index. Addresses never change with it. State is persisted
//! as a bincode keyfile, but every address is re-derivable from the seed plus the
//! issued-address counter, so a seed-only recovery restores them all.
//!
//! # Lifetime-uniqueness anchor
//!
//! [`Wallet::key_anchor`] records the [`HistoryPoint`] at which the *current*
//! ephemeral key came into existence — the bind point for the genesis key, and
//! the root a spend was signed against for every later one. It is the start of
//! the range a lifetime non-inclusion proof must cover; see
//! [`Wallet::verify_lifetime_uniqueness`].

use rand::{RngExt, rngs::StdRng};
use secp256k1::XOnlyPublicKey;
use serde::{Deserialize, Serialize};

use crate::account::{AccountState, BalanceError};
use crate::claim::coin::Coin;
use crate::claim::sigil::AccountStateCommitment;
use crate::hash::{Digest, ZERO_DIGEST};
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof};
use crate::ledger::{HistoryPoint, StateRoot};
use crate::resource::id::{Address, IDSeed, PrivateKey};
use crate::resource::value::Value;
use crate::transaction::{Transaction, TxProof};
use crate::vrpc::RangeNonInclusionResponse;

pub mod client;

pub use client::PublisherClient;

/// A client wallet: a BIP32 seed plus a real [`AccountState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wallet {
    seed: [u8; 32],
    /// Ephemeral rotation counter (see [`Wallet::ephemeral_privkey`]).
    index: u32,
    /// Blinding factor hiding the *state commitment* — distinct from the
    /// per-index address blinds, which derive from the seed.
    state_blind: u128,
    /// The ledger accumulator the account's ID is bound to — the `com(ledger)`
    /// half of the spec's `id`: the **inclusion MMR root** at creation (the
    /// empty-MMR [`ZERO_DIGEST`] for a cold wallet). Fixed at `generate`,
    /// never changed: both the identity and the genesis key derive from it.
    id_accumulator: Digest,
    /// The nullifier of the last published transition, if any — what a
    /// `confirm` checks landed on the ledger.
    last_nullifier: Option<[u8; 32]>,
    /// The SMT-history leaf count at the anchored `ledger_state` — the
    /// position the anchor's `smt_history` root commits to. A new root is
    /// only trusted if it proves an append-only extension from here.
    anchor_history_leaves: u64,
    /// The point in ledger history at which the *current* ephemeral key came
    /// into existence — the start of its lifetime-uniqueness range. See
    /// [`Wallet::key_anchor`].
    key_anchor: HistoryPoint,
    /// How many diversified addresses have been issued; blind indices
    /// `0..addresses_issued` are this account's.
    addresses_issued: u32,
    state: AccountState,
}

/// The persisted form of a wallet (the recoverable/mutable fields; the address
/// and keys are re-derived on load). Also the constructor argument for
/// [`Wallet::build`], so there is one list of fields rather than two.
#[derive(Serialize, Deserialize)]
struct Persisted {
    seed: [u8; 32],
    index: u32,
    /// The state-commitment blind (address blinds derive from the seed).
    state_blind: u128,
    balance: u64,
    received_coins: Vec<[u8; 32]>,
    sent_coins: Vec<[u8; 32]>,
    /// The ledger root the account state is anchored to — part of the
    /// committed state, so it must survive reloads.
    ledger_state: StateRoot,
    /// The nullifier of the last published transition, if any.
    last_nullifier: Option<[u8; 32]>,
    /// SMT-history leaf count at the anchored ledger root.
    #[serde(default)]
    anchor_history_leaves: u64,
    /// The ledger accumulator the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    #[serde(default)]
    id_accumulator: Digest,
    /// The history point at which the current ephemeral key was created.
    #[serde(default)]
    key_anchor: HistoryPoint,
    /// How many diversified addresses have been issued. The only address state
    /// worth persisting — the blinds themselves re-derive from the seed, so a
    /// seed-plus-counter recovery restores every address.
    #[serde(default)]
    addresses_issued: u32,
}

impl Wallet {
    /// A **cold** wallet: fresh seed, zero balance, ID bound to the *empty*
    /// ledger accumulator. Fully offline and always available.
    ///
    /// The empty root is the sound fallback (see the module docs): it costs only
    /// a longer genesis lifetime-uniqueness range — `key_anchor` is
    /// [`HistoryPoint::GENESIS`], so that range spans all history — and never
    /// blocks address issuance.
    /// Prefer [`Self::generate_at`] when a root is already known.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::generate_at(rng, StateRoot::empty(), HistoryPoint::GENESIS)
    }

    /// A **warm** wallet: as [`Self::generate`], but with its ID bound to
    /// `root`'s **inclusion MMR root** (the [`HistoryPoint`] `at`) — the best
    /// accumulator the device knows, cached from a prior sync or fetched now.
    ///
    /// The ID binds the inclusion root specifically, not the whole
    /// [`StateRoot`] digest: the MMR is append-only, so "this accumulator is
    /// in the history of the current one" stays provable forever by a
    /// consistency proof against any later signed root, with no archival
    /// replay — the check the spec's *Update Global Accumulator* transition
    /// needs, and one a flat three-root digest cannot support. Every node
    /// shape signs it (the pruned shape via its peaks-only MMR).
    ///
    /// Any real root is sound; a stale one only lengthens the genesis range.
    /// A root *without* an inclusion commitment degrades to the cold binding
    /// (empty accumulator, [`HistoryPoint::GENESIS`]) rather than pinning an
    /// anchor the bound accumulator could not back. Nothing here needs
    /// connectivity — the caller resolves where `root` came from.
    pub fn generate_at(rng: &mut StdRng, root: StateRoot, at: HistoryPoint) -> Self {
        let (id_accumulator, key_anchor) = match root.inclusion {
            Some(mmr_root) => (mmr_root, at),
            None => (ZERO_DIGEST, HistoryPoint::GENESIS),
        };
        Self::build(Persisted {
            seed: rng.random(),
            index: 0,
            state_blind: rng.random(),
            balance: 0,
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            ledger_state: StateRoot::empty(),
            last_nullifier: None,
            anchor_history_leaves: 0,
            id_accumulator,
            key_anchor,
            addresses_issued: 1,
        })
    }

    fn build(p: Persisted) -> Self {
        let identity = IDSeed(p.seed).identity(&p.id_accumulator);
        let mut wallet = Self {
            seed: p.seed,
            index: p.index,
            state_blind: p.state_blind,
            id_accumulator: p.id_accumulator,
            last_nullifier: p.last_nullifier,
            anchor_history_leaves: p.anchor_history_leaves,
            key_anchor: p.key_anchor,
            addresses_issued: p.addresses_issued.max(1),
            state: AccountState {
                identity,
                // Placeholder: replaced below, once `wallet` can derive its own
                // ephemeral key.
                public_key: IDSeed(p.seed)
                    .genesis_privkey(&p.id_accumulator)
                    .derive_pubkey(),
                balance: Value(p.balance),
                received_coins: p.received_coins,
                sent_coins: p.sent_coins,
                ledger_state: p.ledger_state,
            },
        };
        wallet.state.public_key = wallet.ephemeral_privkey().derive_pubkey();
        wallet
    }

    /// The account's identity digest — what all of its addresses open to, and
    /// what its committed state pins.
    pub fn identity(&self) -> Digest {
        self.state.identity
    }

    /// The account's first receiving address (blind index 0), always issued.
    pub fn address(&self) -> Address {
        self.address_at(0)
    }

    /// The account's diversified address at blind index `index`. Addresses are
    /// mutually unlinkable and all simultaneously valid; see [`Address`].
    pub fn address_at(&self, index: u32) -> Address {
        Address::derive(
            &self.state.identity,
            &IDSeed(self.seed).address_blind(index),
        )
    }

    /// Issue a **fresh** diversified address, bumping the issued counter.
    /// Hand a different one to every payer to keep them from linking payments.
    pub fn new_address(&mut self) -> Address {
        let index = self.addresses_issued;
        self.addresses_issued += 1;
        self.address_at(index)
    }

    /// How many addresses this wallet has issued — the only address state the
    /// keyfile needs, since the blinds re-derive from the seed.
    pub fn addresses_issued(&self) -> u32 {
        self.addresses_issued
    }

    /// The blind opening `address` as one of this account's own, if it is one:
    /// a scan over the issued indices (fine at demo scale; a real wallet would
    /// index it). `None` means the address is not this account's.
    fn blind_for(&self, address: Address) -> Option<Digest> {
        (0..self.addresses_issued)
            .map(|index| IDSeed(self.seed).address_blind(index))
            .find(|blind| Address::derive(&self.state.identity, blind) == address)
    }

    /// The current balance.
    pub fn balance(&self) -> Value {
        self.state.balance
    }

    /// The current ephemeral private key (nullifies the next transition).
    fn ephemeral_privkey(&self) -> PrivateKey {
        match self.index {
            // Genesis: bound to the ID's ledger accumulator as well as the seed
            // — the spec's `gen_privkey = H(id)`, `id = (seed, com(ledger))`.
            // Fixed at `generate`, so this never moves under the wallet.
            0 => IDSeed(self.seed).genesis_privkey(&self.id_accumulator),
            // Later keys keep the demo's BIP32 rotation at child `index + 1`.
            // Children 0 and 1 go unused: 0 was the old identity key, which an
            // ID-committing address no longer needs, and 1 was genesis, which is
            // not BIP32-derived at all.
            //
            // Divergence: the spec picks each *finalised* state's next key at
            // random and carries it in the account state, rather than
            // deriving it deterministically from the seed. That is a separate,
            // larger change to the whole rotation scheme; unchanged here.
            n => PrivateKey::derive(&IDSeed(self.seed).master_xpriv(), n + 1),
        }
    }

    /// The ledger accumulator this account's ID is bound to — `com(ledger)` in
    /// the spec's `id`, fixed at [`Self::generate`].
    pub fn id_accumulator(&self) -> Digest {
        self.id_accumulator
    }

    /// The nullifier the *next* [`Self::send`] will spend: the current
    /// ephemeral public key. Lets a caller fetch proofs for the upcoming
    /// transition before building it.
    ///
    /// Stable from birth: the genesis key's accumulator is fixed at
    /// [`Self::generate`], so later anchoring never moves this.
    pub fn next_nullifier(&self) -> [u8; 32] {
        self.ephemeral_privkey().derive_pubkey().to_bytes()
    }

    /// The SMT-history leaf count at which the current ephemeral key came into
    /// existence — the anchor of its lifetime-uniqueness range:
    ///
    /// - **genesis key**: the point of the root it was bound to. Per spec
    ///   `gen_privkey = H(seed, com(ledger))`, so the key could not exist
    ///   before that root and nothing earlier can be a spend of it.
    /// - **every later key**: the point the previous sigil — the one that
    ///   committed to this key — was signed against. That sigil could not be
    ///   published before its own anchor, so its landing ordinal is at or after
    ///   that point, and a range starting here covers everything from the
    ///   moment the key became spendable.
    ///
    /// [`HistoryPoint::GENESIS`] means a **cold-generated** account, whose ID
    /// bound the empty ledger accumulator: there is no ledger point to start
    /// from, so the range spans all history instead (see
    /// [`Self::range_anchor`]) — sound, just longer, and the price of issuing
    /// an address with no connectivity.
    ///
    /// It is deliberately *not* caller-supplied: it is the wallet's own record
    /// of its own key history, advanced only by anchors it verified. A server
    /// cannot move it forward to trivialise the range.
    pub fn key_anchor(&self) -> HistoryPoint {
        self.key_anchor
    }

    /// The point a lifetime-uniqueness range must start at: normally
    /// [`Self::key_anchor`], except that a cold account's
    /// [`HistoryPoint::GENESIS`] is not an expressible range anchor (no
    /// ordinal precedes the first leaf), so it widens to the first leaf — the
    /// full-history range.
    pub fn range_anchor(&self) -> HistoryPoint {
        HistoryPoint::at_leaf_count(self.key_anchor.leaf_count().max(1))
    }

    /// The SMT-history leaf count the current anchor commits to (0 before the
    /// wallet has ever anchored to a real root).
    pub fn anchor_history_leaves(&self) -> u64 {
        self.anchor_history_leaves
    }

    /// Whether the wallet has anchored to a root with real history yet — i.e.
    /// the next root it accepts must chain from it (vs. trust-on-first-use).
    /// An anchor at zero SMT-history leaves (the empty ledger) is not yet a
    /// chainable point — there is no history to extend from.
    pub fn is_anchored(&self) -> bool {
        self.anchor_history_leaves > 0
    }

    /// Set the anchor root directly, without a consistency check (the caller
    /// vouches for it). Trust-on-first-use / pre-consistency path; prefer
    /// [`Self::try_advance_anchor`] once a consistency proof is available.
    pub fn anchor_ledger_state(&mut self, root: StateRoot) {
        self.state.ledger_state = root;
    }

    /// Advance the account's trusted anchor to `new_root` (at
    /// `new_history_leaves` SMT-history leaves), but only if it is a genuine
    /// append-only successor of the current anchor — so an untrusted server
    /// cannot feed the wallet a stale or forged root.
    ///
    /// - First anchor ([`Self::is_anchored`] is `false`): trust-on-first-use,
    ///   accepted on the caller's signature check alone.
    /// - Same `smt_history` root: a no-op success (no new blocks since).
    /// - Otherwise: `consistency` must prove `new_root.smt_history` extends the
    ///   anchor's `smt_history` (see [`MmrAccumulator::verify_consistency`]).
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    ///
    /// Note `new_history_leaves` is a plain server-supplied count, not
    /// cryptographically bound to `new_root` (an MMR root implies its size but
    /// nothing here checks it). A wrong count is a *liveness* hazard, not a
    /// forgery: the next advance's consistency proof is generated for that
    /// count, so a wrong one simply fails to reconstruct this wallet's pinned
    /// (true) anchor root and the chain stalls — it can never advance the wallet
    /// to a root it hasn't re-verified. Binding the count (e.g. signing it into
    /// the root) is future work.
    pub fn try_advance_anchor(
        &mut self,
        new_root: StateRoot,
        new_history_leaves: u64,
        consistency: Option<&MmrConsistencyProof>,
    ) -> Result<(), WalletError> {
        if self.is_anchored() {
            match (self.state.ledger_state.smt_history, new_root.smt_history) {
                (Some(prev), Some(new)) if prev != new => {
                    let ok = consistency.is_some_and(|proof| {
                        MmrAccumulator::verify_consistency(&new, &prev, proof)
                    });
                    if !ok {
                        return Err(WalletError::UnchainableRoot);
                    }
                }
                (Some(_), Some(_)) => {} // unchanged root
                // Anchored means the prior root had `smt_history`; a new root
                // that dropped it cannot be chained.
                _ => return Err(WalletError::UnchainableRoot),
            }
        }
        self.state.ledger_state = new_root;
        self.anchor_history_leaves = new_history_leaves;
        Ok(())
    }

    /// Credit `amount` to the balance (bootstrap mint — no bridge yet).
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.state.mint(amount)
    }

    /// Receive a coin addressed to any of this wallet's issued addresses.
    ///
    /// Finds the blind that opens `coin.recipient` as one of *our* addresses and
    /// hands it to [`AccountState::receive`], which re-derives and compares
    /// against the account's own pinned identity. A coin addressed to another
    /// account has no such opening here, whatever the caller knows about that
    /// account — see [`AccountState::receive`].
    pub fn receive(&mut self, coin: &Coin) -> Result<(), BalanceError> {
        let blind = self
            .blind_for(coin.recipient)
            .ok_or(BalanceError::WrongRecipient)?;
        self.state.receive(coin, &blind)
    }

    /// Spend `amount` to `recipient`: debits the balance and returns the coin
    /// (to hand to the recipient) plus the signed [`Transaction`] (the
    /// account-state transition) to publish. Advances the ephemeral key.
    pub fn send(
        &mut self,
        recipient: Address,
        amount: Value,
    ) -> Result<(Coin, Transaction), BalanceError> {
        let coin = self.state.send(recipient, amount)?;
        // The key being nullified is the current ephemeral key; rotate *before*
        // committing, so the new state's commitment binds the next key.
        let nullified_key = self.ephemeral_privkey();
        self.index += 1;
        self.state.public_key = self.ephemeral_privkey().derive_pubkey();
        // Sign the new account state's commitment with the nullified key,
        // anchored to the wallet's current ledger anchor.
        let sigil =
            nullified_key.sign_account_state(&self.commitment(), self.state.ledger_state.digest());
        self.last_nullifier = Some(sigil.nullifier());
        // The key just rotated into `public_key` comes into existence with this
        // sigil, which cannot land before the root it is anchored to — so that
        // root's leaf count anchors the new key's lifetime-uniqueness range.
        self.key_anchor = HistoryPoint::at_leaf_count(self.anchor_history_leaves);
        let tx = Transaction::new(sigil, TxProof);
        Ok((coin, tx))
    }

    /// Check a [`RangeNonInclusionResponse`] proves the wallet's *next*
    /// nullifier has never been spent over its whole lifetime — from the point
    /// the current ephemeral key came into existence
    /// ([`Self::key_anchor`]) up to `tip`.
    ///
    /// This is the lifetime-uniqueness check the publisher cannot do: consensus
    /// only enforces uniqueness within the window `B` (see the repo
    /// `CLAUDE.md`), so a nullifier spent longer than `B` blocks ago is
    /// invisible to it.
    ///
    /// The anchor is the wallet's own ([`Self::range_anchor`]) — it is
    /// *not* read out of the response — which is exactly what stops it being
    /// trivialised: a server that shrinks the range (say to `[tip, tip]`)
    /// produces a response whose `anchor` no longer matches, and the
    /// check fails. `window_blocks` must likewise be the caller's own known
    /// consensus `B`, never a server-advertised one (see
    /// [`RangeNonInclusion::verify`](crate::ledger::RangeNonInclusion::verify)).
    ///
    /// A cold-generated account ranges over all history rather than failing —
    /// the empty accumulator its ID bound is a real lower bound, just the
    /// weakest one.
    pub fn verify_lifetime_uniqueness(
        &self,
        response: &RangeNonInclusionResponse,
        validator: &XOnlyPublicKey,
        tip: HistoryPoint,
        window_blocks: u32,
    ) -> Result<(), WalletError> {
        response
            .verify(
                validator,
                &self.next_nullifier(),
                self.range_anchor(),
                tip,
                window_blocks,
            )
            .then_some(())
            .ok_or(WalletError::NotLifetimeUnique)
    }

    /// The nullifier of the last published transition, if any — what a
    /// `confirm` checks landed on the ledger.
    pub fn last_nullifier(&self) -> Option<[u8; 32]> {
        self.last_nullifier
    }

    /// Commitment to the current account state, signed by the sigil.
    fn commitment(&self) -> AccountStateCommitment {
        self.state.commit(self.state_blind)
    }

    /// Serialise for keyfile storage.
    pub fn to_keyfile(&self) -> Vec<u8> {
        let persisted = Persisted {
            seed: self.seed,
            index: self.index,
            state_blind: self.state_blind,
            balance: self.state.balance.0,
            received_coins: self.state.received_coins.clone(),
            sent_coins: self.state.sent_coins.clone(),
            ledger_state: self.state.ledger_state,
            last_nullifier: self.last_nullifier,
            anchor_history_leaves: self.anchor_history_leaves,
            id_accumulator: self.id_accumulator,
            key_anchor: self.key_anchor,
            addresses_issued: self.addresses_issued,
        };
        bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("wallet serialises")
    }

    /// Parse a wallet from its keyfile bytes.
    pub fn from_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        crate::wire::decode_exact(bytes)
            .map(Self::build)
            .ok_or(WalletError::BadKeyfile)
    }
}

/// A coin handoff code: everything the recipient needs to receive a payment,
/// as a single copy-pasteable string (hex of the bincode encoding). Carries
/// the coin (identifier + recipient + amount) plus the sender's nullifier so
/// the recipient can verify the spend landed before crediting.
///
/// The `recipient` is what the receiving wallet checks against its *own*
/// address ([`BalanceError::WrongRecipient`]) — it must never be re-asserted
/// by the receiver, or a leaked code would be claimable by whoever holds it.
///
/// # What the code does and does not authenticate
///
/// The code is plaintext and unsigned: an interceptor can rewrite any field,
/// including `recipient`. What stops that is not the code but the
/// `identifier`, which binds the payee and amount into the sender's published
/// sigil (see [`coin_identifier`](crate::claim::coin::coin_identifier)) — an
/// edited code no longer matches an identifier the sender committed to, which
/// is what the coin proof will check once the PCD exists. Carrying the
/// recipient here is what makes that check possible and stops the honest-path
/// mis-credit today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinCode {
    pub identifier: [u8; 32],
    /// The address the coin is payable to — the sender's real payee.
    pub recipient: [u8; 32],
    pub amount: u64,
    /// The nullifier of the sender's transition that emitted the coin.
    pub nullifier: [u8; 32],
}

impl CoinCode {
    /// The handoff code for `coin`, emitted by the transition that `nullifier`
    /// spends.
    pub fn new(coin: &Coin, nullifier: [u8; 32]) -> Self {
        Self {
            identifier: coin.identifier,
            recipient: coin.recipient.to_bytes(),
            amount: coin.amount.0,
            nullifier,
        }
    }

    /// The [`Coin`] this code hands over, as the *sender* addressed it. The
    /// receiver passes this straight to [`Wallet::receive`], which rejects it
    /// unless the recipient is the receiving account's own address.
    pub fn coin(&self) -> Coin {
        Coin {
            identifier: self.identifier,
            recipient: Address(self.recipient),
            amount: Value(self.amount),
        }
    }
}

impl std::fmt::Display for CoinCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("coin code serialises");
        f.write_str(&hex::encode(bytes))
    }
}

impl std::str::FromStr for CoinCode {
    type Err = WalletError;

    fn from_str(s: &str) -> Result<Self, WalletError> {
        let bytes = hex::decode(s.trim()).map_err(|_| WalletError::BadCoinCode)?;
        let (code, read): (Self, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                .map_err(|_| WalletError::BadCoinCode)?;
        if read != bytes.len() {
            return Err(WalletError::BadCoinCode);
        }
        Ok(code)
    }
}

/// Errors from wallet key handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletError {
    /// The keyfile was not a valid serialised wallet.
    BadKeyfile,
    /// The string was not a valid coin handoff code.
    BadCoinCode,
    /// A new ledger root could not be proven to extend the wallet's trusted
    /// anchor (stale, forged, or missing consistency proof).
    UnchainableRoot,
    /// A range proof did not show the next nullifier unspent over the whole
    /// lifetime of the current key.
    NotLifetimeUnique,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::BadKeyfile => write!(f, "keyfile is not a valid wallet"),
            WalletError::BadCoinCode => write!(f, "not a valid coin code"),
            WalletError::UnchainableRoot => write!(
                f,
                "the ledger root does not provably extend the wallet's trusted anchor"
            ),
            WalletError::NotLifetimeUnique => write!(
                f,
                "the range proof does not show this nullifier unspent since the current key was \
                 created"
            ),
        }
    }
}

impl std::error::Error for WalletError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet(secret: u8) -> Wallet {
        Wallet::build(Persisted {
            seed: [secret; 32],
            index: 0,
            state_blind: secret as u128,
            balance: 0,
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            ledger_state: StateRoot::empty(),
            last_nullifier: None,
            anchor_history_leaves: 0,
            id_accumulator: ZERO_DIGEST,
            key_anchor: HistoryPoint::GENESIS,
            addresses_issued: 1,
        })
    }

    #[test]
    fn keyfile_round_trips_with_balance() {
        let mut w = wallet(7);
        w.mint(Value(10)).unwrap();
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.balance(), Value(10));
    }

    #[test]
    fn address_is_stable_across_sends() {
        let mut w = wallet(1);
        let addr = w.address();
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();
        w.send(recipient, Value(3)).unwrap();
        w.send(recipient, Value(3)).unwrap();
        // The receiving address never changes, even as the ephemeral key rotates.
        assert_eq!(w.address(), addr);
        assert_eq!(w.balance(), Value(4));
    }

    #[test]
    fn send_produces_distinct_nullifiers_and_a_coin() {
        let mut alice = wallet(1);
        let mut bob = wallet(2);
        alice.mint(Value(10)).unwrap();

        let (coin_a, tx_a) = alice.send(bob.address(), Value(3)).unwrap();
        let (_, tx_b) = alice.send(bob.address(), Value(2)).unwrap();
        // Each send nullifies a fresh key.
        assert_ne!(tx_a.sigil.nullifier(), tx_b.sigil.nullifier());

        // The recipient can receive the coin.
        bob.receive(&coin_a).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(alice.balance(), Value(5));
    }

    #[test]
    fn sigil_commits_to_the_post_send_state() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        // The signed commitment opens to the wallet's state *after* the send:
        // post-debit, with the rotated (next) ephemeral key bound in.
        assert_eq!(tx.sigil.msg, w.state.commit(w.state_blind));
        // It is hidden by the wallet's blind — a different opening fails.
        assert_ne!(tx.sigil.msg, w.state.commit(w.state_blind ^ 1));
    }

    #[test]
    fn ledger_anchor_binds_the_commitment_and_persists() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let root = StateRoot {
            inclusion: None,
            non_inclusion: Some([9u8; 32]),
            smt_history: None,
        };
        w.anchor_ledger_state(root);

        // The anchored send's nullifier is known in advance, and its sigil
        // commits to the anchored state.
        let expected_nullifier = w.next_nullifier();
        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(tx.sigil.nullifier(), expected_nullifier);
        // ...and is remembered for a later `confirm`.
        assert_eq!(w.last_nullifier(), Some(expected_nullifier));
        assert_eq!(tx.sigil.msg, w.state.commit(w.state_blind));

        // A different anchor opens to a different commitment.
        let mut other = w.clone();
        other.anchor_ledger_state(StateRoot::empty());
        assert_ne!(tx.sigil.msg, other.state.commit(other.state_blind));

        // The anchor survives the keyfile round-trip.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.state.ledger_state, root);
    }

    /// Shorthand for [`HistoryPoint::at_leaf_count`] in test assertions.
    fn at(leaves: u64) -> HistoryPoint {
        HistoryPoint::at_leaf_count(leaves)
    }

    fn root(byte: u8) -> StateRoot {
        StateRoot {
            inclusion: Some([byte; 32]),
            non_inclusion: Some([byte; 32]),
            smt_history: Some([byte; 32]),
        }
    }

    /// The ID's accumulator is fixed at `generate` and feeds both halves of the
    /// account: the identity its addresses commit to, and the genesis key.
    #[test]
    fn the_id_accumulator_binds_the_identity_and_the_genesis_key() {
        let mut rng: StdRng = rand::make_rng();
        let seed = [7u8; 32];
        let build_at = |accumulator: Digest| {
            Wallet::build(Persisted {
                seed,
                index: 0,
                state_blind: 1,
                balance: 0,
                received_coins: Vec::new(),
                sent_coins: Vec::new(),
                ledger_state: StateRoot::empty(),
                last_nullifier: None,
                anchor_history_leaves: 0,
                id_accumulator: accumulator,
                key_anchor: HistoryPoint::GENESIS,
                addresses_issued: 1,
            })
        };

        // Same seed, different accumulator → a different account entirely:
        // different identity, different addresses, different genesis nullifier.
        // That is the ambiguity the spec's ID section exists to remove.
        let (a, b) = (
            build_at(root(1).inclusion.unwrap()),
            build_at(root(2).inclusion.unwrap()),
        );
        assert_ne!(a.identity(), b.identity());
        assert_ne!(a.address(), b.address());
        assert_ne!(a.next_nullifier(), b.next_nullifier());

        // The identity digest and the genesis key hash the same two inputs, so
        // they must be domain-separated — never the same value.
        assert_ne!(a.identity(), a.next_nullifier());

        // The committed state pins the identity, and every address opens to it.
        assert_eq!(a.state.identity, a.identity());
        assert_eq!(
            a.address(),
            Address::derive(&a.identity(), &IDSeed(seed).address_blind(0))
        );

        // Genesis-key stability: the accumulator is fixed at generate, so later
        // anchoring cannot move the nullifier under a wallet that has already
        // handed out its address.
        let mut w = Wallet::generate(&mut rng);
        let (nullifier, address, identity) = (w.next_nullifier(), w.address(), w.identity());
        w.anchor_ledger_state(root(9));
        w.try_advance_anchor(root(9), 5, None).unwrap();
        assert_eq!(w.next_nullifier(), nullifier);
        assert_eq!(w.address(), address);
        assert_eq!(w.identity(), identity);
    }

    /// Diversified addresses: many valid at once, all receivable, none of them
    /// usable by another account.
    #[test]
    fn diversified_addresses_are_distinct_receivable_and_account_bound() {
        let mut alice = wallet(1);
        let mut bob = wallet(2);
        let mut mallory = wallet(3);
        alice.mint(Value(30)).unwrap();

        // Bob issues three addresses; all are distinct and all are his.
        let first = bob.address();
        let second = bob.new_address();
        let third = bob.new_address();
        assert_eq!(bob.addresses_issued(), 3);
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_ne!(first, third);

        // Alice pays each one; Bob credits all three.
        for (i, address) in [first, second, third].into_iter().enumerate() {
            let (coin, _tx) = alice.send(address, Value(1)).unwrap();
            bob.receive(&coin).unwrap();
            assert_eq!(bob.balance(), Value(i as u64 + 1));
        }

        // Cross-account rejection. Mallory knows Bob's identity digest and can
        // derive Bob's blinds (they are a public function of a seed she could
        // guess at) — but the receive check reads the identity from the account
        // being credited, so hers never matches.
        let (coin, _tx) = alice.send(second, Value(5)).unwrap();
        assert_eq!(mallory.receive(&coin), Err(BalanceError::WrongRecipient));
        assert_eq!(
            mallory
                .state
                .receive(&coin, &IDSeed(bob.seed).address_blind(1)),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(mallory.balance(), Value(0));
        // Even handed Bob's own identity *as data*, she cannot credit it — the
        // pinned half is her account's, not the one she names.
        assert_ne!(mallory.identity(), bob.identity());

        // An address Bob has not issued is not receivable, even though it is
        // derivable from his own seed.
        let unissued = bob.address_at(bob.addresses_issued() + 5);
        let (coin, _tx) = alice.send(unissued, Value(1)).unwrap();
        assert_eq!(bob.receive(&coin), Err(BalanceError::WrongRecipient));

        // Duplicate-coin rejection is unchanged, whichever address was used.
        let (coin, _tx) = alice.send(third, Value(2)).unwrap();
        bob.receive(&coin).unwrap();
        assert_eq!(bob.receive(&coin), Err(BalanceError::AlreadyReceived));
    }

    /// The ID's accumulator is a creation lower bound, not a freshness
    /// requirement, so both generate paths are sound and issue addresses
    /// offline: cold (no connectivity, empty accumulator) ranges over all
    /// history; warm (a known root) ranges from that root's point.
    #[test]
    fn cold_and_warm_generate_both_yield_a_sound_range_anchor() {
        use crate::archive::Archive;
        use crate::testing::{bundle, sigil, validator_key};

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        for i in 1..=4u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive
            .inclusion(sigil(1).nullifier())
            .unwrap()
            .history_leaves; // 4
        let mut rng: StdRng = rand::make_rng();

        // Cold: generated with no root at all — the bound accumulator is the
        // empty inclusion MMR's root, and the range starts at the first leaf.
        let cold = Wallet::generate(&mut rng);
        assert_eq!(cold.id_accumulator(), ZERO_DIGEST);
        assert_eq!(cold.key_anchor(), HistoryPoint::GENESIS);
        assert_eq!(cold.range_anchor(), at(1));
        assert_ne!(cold.address(), cold.address_at(1));
        let range = archive
            .range_non_inclusion(cold.next_nullifier(), at(1), at(tip))
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&range, &vpub, at(tip), B),
            Ok(())
        );
        // A range that skips the early history the cold anchor demands is
        // refused — the weaker anchor is still enforced, not ignored.
        let short = archive
            .range_non_inclusion(cold.next_nullifier(), at(2), at(tip))
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&short, &vpub, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );

        // Warm: generated against the tip — the ID binds that root's inclusion
        // MMR root — so the range is short.
        let tip_root = archive.signed_root().root;
        let warm = Wallet::generate_at(&mut rng, tip_root, at(tip));
        assert_eq!(warm.id_accumulator(), tip_root.inclusion.unwrap());
        assert_eq!(warm.range_anchor(), at(tip));
        let range = archive
            .range_non_inclusion(warm.next_nullifier(), at(tip), at(tip))
            .unwrap();
        assert_eq!(
            warm.verify_lifetime_uniqueness(&range, &vpub, at(tip), B),
            Ok(())
        );

        // A root with no inclusion commitment cannot back an anchor, so it
        // degrades to the cold binding rather than pinning `root_leaves`.
        let degraded = Wallet::generate_at(
            &mut rng,
            StateRoot {
                inclusion: None,
                ..tip_root
            },
            at(tip),
        );
        assert_eq!(degraded.id_accumulator(), ZERO_DIGEST);
        assert_eq!(degraded.key_anchor(), HistoryPoint::GENESIS);

        // Different accumulators mean different accounts.
        assert_ne!(cold.identity(), warm.identity());
    }

    /// Seed-only recovery: the blinds are derived, so the keyfile needs to
    /// remember only how many addresses were issued.
    #[test]
    fn seed_and_counter_recover_every_issued_address() {
        let mut w = wallet(1);
        let issued: Vec<Address> = std::iter::once(w.address())
            .chain((0..4).map(|_| w.new_address()))
            .collect();
        assert_eq!(w.addresses_issued(), 5);

        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.addresses_issued(), 5);
        for (index, address) in issued.iter().enumerate() {
            assert_eq!(reloaded.address_at(index as u32), *address);
        }
    }

    /// The lifetime-uniqueness range: anchored at the point the wallet's
    /// current key came into existence, sourced from the wallet's own verified
    /// anchor history rather than from whoever serves the proof.
    #[test]
    fn lifetime_range_is_anchored_at_the_key_and_cannot_be_trivialised() {
        use crate::archive::Archive;
        use crate::testing::{bundle, sigil, validator_key};

        // A deliberately tiny consensus window: uniqueness beyond it is
        // exactly what the range has to cover.
        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        let leaves = |archive: &Archive| {
            archive
                .inclusion(sigil(1).nullifier())
                .expect("block 1 was ingested")
                .history_leaves
        };
        for i in 1..=3u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }

        // A wallet generated *warm* against the archive's current root: its ID
        // — and so its genesis key — cannot predate that point, which is where
        // its lifetime range starts.
        let anchor = leaves(&archive); // 3
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, archive.signed_root().root, at(anchor));
        w.mint(Value(10)).unwrap();
        assert_eq!(w.key_anchor(), at(anchor));
        assert_eq!(w.range_anchor(), at(anchor));

        // History moves on well past the window B.
        for i in 4..=8u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = leaves(&archive); // 8
        let nullifier = w.next_nullifier();

        // Unspent since the key existed: the range over [3, 8] verifies.
        let range = archive
            .range_non_inclusion(nullifier, w.key_anchor(), at(tip))
            .unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&range, &vpub, at(tip), B),
            Ok(())
        );

        // A server that shrinks the range to nothing — the trivialisation the
        // client-supplied anchor used to allow — is rejected: the wallet
        // checks against its OWN anchor, which the response no longer matches.
        let trivial = archive
            .range_non_inclusion(nullifier, at(tip), at(tip))
            .unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&trivial, &vpub, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );
        // Likewise a genuine range that stops short of the tip.
        let short = archive
            .range_non_inclusion(nullifier, w.key_anchor(), at(tip - 1))
            .unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&short, &vpub, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );
        // ...and a range for the right span pinned to a different validator.
        let other = validator_key(6).public();
        assert_eq!(
            w.verify_lifetime_uniqueness(&range, &other, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );
    }

    #[test]
    fn the_key_anchor_advances_with_each_spend() {
        use crate::ledger::{FullState, Ledger, LedgerConfig, WindowQueries};
        use crate::testing::{bundle, sigil};

        let mut ledger = Ledger::<FullState>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);

        // Generated warm: the genesis key's origin is the root the ID bound,
        // fixed at generate rather than moved by a later anchor.
        let (root1, leaves1) = (ledger.root(), ledger.history_leaf_count());
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1, at(leaves1));
        w.mint(Value(10)).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));
        w.try_advance_anchor(root1, leaves1, None).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));

        // Spending rotates in the *next* key. It is committed by a sigil that
        // cannot land before the root that sigil is anchored to, so its
        // lifetime still starts at `leaves1` — not at some later tip.
        w.send(wallet(2).address(), Value(1)).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));

        // Advance the anchor over two more blocks, then spend again: the key
        // that spend rotates in only becomes spendable from the new root.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let (root3, leaves3) = (ledger.root(), ledger.history_leaf_count());
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();
        w.try_advance_anchor(root3, leaves3, Some(&proof)).unwrap();
        // Advancing the anchor alone does not move a key that already exists.
        assert_eq!(w.key_anchor(), at(leaves1));
        w.send(wallet(2).address(), Value(1)).unwrap();
        assert_eq!(w.key_anchor(), at(leaves3));

        // The anchor is part of the wallet's own key history, so it persists.
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).unwrap().key_anchor(),
            at(leaves3)
        );
    }

    /// The range catches exactly what the window `B` cannot: a spend of this
    /// key that happened longer than `B` blocks ago.
    #[test]
    fn lifetime_range_rejects_a_key_already_spent_outside_the_window() {
        use crate::archive::Archive;
        use crate::testing::{bundle, sigil, validator_key};

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let anchor = archive
            .inclusion(sigil(1).nullifier())
            .unwrap()
            .history_leaves;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, archive.signed_root().root, at(anchor));
        w.mint(Value(10)).unwrap();
        w.try_advance_anchor(archive.signed_root().root, anchor, None)
            .unwrap();

        // The account's genesis key gets spent — by this wallet, or by anyone
        // else holding it. `stale` is a copy that has not noticed.
        let stale = w.clone();
        let (_coin, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(tx.sigil.nullifier(), stale.next_nullifier());
        archive.ingest_block(2, [bundle(&[tx.sigil])]);

        // Push the spend past the consensus window, so window-B uniqueness no
        // longer sees it at all...
        for i in 3..=6u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive
            .inclusion(sigil(1).nullifier())
            .unwrap()
            .history_leaves;
        let nullifier = stale.next_nullifier();
        assert!(
            archive
                .range_non_inclusion(nullifier, at(tip), at(tip))
                .unwrap()
                .verify(&vpub, &nullifier, at(tip), at(tip), B),
            "the window has forgotten the spend — this is the gap the range closes"
        );

        // ...but the lifetime range, anchored where the key was created, still
        // sees it and refuses.
        let range = archive
            .range_non_inclusion(nullifier, stale.key_anchor(), at(tip))
            .unwrap();
        assert_eq!(
            stale.verify_lifetime_uniqueness(&range, &vpub, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );
    }

    /// A coin code names its payee, so only that payee can credit it. Before
    /// the recipient was carried on the wire the receiving side stamped in its
    /// *own* address, which made a leaked code claimable by whoever held it.
    #[test]
    fn a_coin_code_is_only_claimable_by_its_named_recipient() {
        let (mut alice, mut bob, mut mallory) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();

        let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
        let code = CoinCode::new(&coin, tx.sigil.nullifier());
        // The handoff string is what actually travels between them.
        let code: CoinCode = code.to_string().parse().unwrap();
        assert_eq!(code.recipient, bob.address().to_bytes());

        // Mallory holds the code but is not the payee.
        assert_eq!(
            mallory.receive(&code.coin()),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(mallory.balance(), Value(0));

        // Bob is, so he credits it — once.
        bob.receive(&code.coin()).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(
            bob.receive(&code.coin()),
            Err(BalanceError::AlreadyReceived)
        );

        // Rewriting the payee does not help Mallory either: the identifier
        // commits to the real recipient, so a doctored code no longer opens
        // the coin the sender actually published (what the coin proof will
        // check once the PCD exists — see `coin_identifier`).
        let doctored = CoinCode {
            recipient: mallory.address().to_bytes(),
            ..code
        };
        assert_ne!(
            doctored.identifier,
            crate::claim::coin::coin_identifier(alice.state.hash(), 0, mallory.address(), Value(3))
        );
    }

    #[test]
    fn coin_identifiers_bind_the_recipient_and_amount() {
        // Two sends that differ *only* in payee, from the same account state.
        let mut to_bob = wallet(1);
        let mut to_mallory = wallet(1);
        to_bob.mint(Value(10)).unwrap();
        to_mallory.mint(Value(10)).unwrap();
        let bob = to_bob.send(wallet(2).address(), Value(3)).unwrap().0;
        let mallory = to_mallory.send(wallet(3).address(), Value(3)).unwrap().0;
        assert_ne!(bob.identifier, mallory.identifier);

        // ...and two that differ only in amount.
        let mut three = wallet(1);
        let mut four = wallet(1);
        three.mint(Value(10)).unwrap();
        four.mint(Value(10)).unwrap();
        let a = three.send(wallet(2).address(), Value(3)).unwrap().0;
        let b = four.send(wallet(2).address(), Value(4)).unwrap().0;
        assert_ne!(a.identifier, b.identifier);
    }

    #[test]
    fn coin_codes_round_trip_and_reject_garbage() {
        let code = CoinCode {
            identifier: [7u8; 32],
            recipient: [3u8; 32],
            amount: 42,
            nullifier: [9u8; 32],
        };
        assert_eq!(code.to_string().parse::<CoinCode>().unwrap(), code);
        // The recipient survives the round trip and opens the coin.
        assert_eq!(code.coin().recipient, Address([3u8; 32]));
        assert!("not hex".parse::<CoinCode>().is_err());
        // Trailing data must not decode.
        assert!(format!("{code}00").parse::<CoinCode>().is_err());
    }

    #[test]
    fn anchor_advances_only_on_a_valid_consistency_proof() {
        use crate::ledger::{FullState, Ledger, LedgerConfig, WindowQueries};
        use crate::testing::{bundle, sigil};

        // A ledger produces the roots + consistency proofs a client chains on.
        let mut ledger = Ledger::<FullState>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = ledger.root();
        let leaves1 = ledger.history_leaf_count();

        let mut w = wallet(1);
        // First anchor: trust-on-first-use, no proof needed.
        w.try_advance_anchor(root1, leaves1, None).unwrap();
        assert_eq!(w.state.ledger_state, root1);
        assert_eq!(w.anchor_history_leaves(), leaves1);

        // Ledger advances two blocks.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let leaves3 = ledger.history_leaf_count();
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();

        // Without the proof (or with a wrong one), the new root is refused.
        assert_eq!(
            w.clone().try_advance_anchor(root3, leaves3, None),
            Err(WalletError::UnchainableRoot)
        );
        // A forged root that the proof does not attest is refused.
        let mut forged = root3;
        forged.smt_history = Some([9u8; 32]);
        assert_eq!(
            w.clone().try_advance_anchor(forged, leaves3, Some(&proof)),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, advances the anchor.
        w.try_advance_anchor(root3, leaves3, Some(&proof)).unwrap();
        assert_eq!(w.state.ledger_state, root3);
        assert_eq!(w.anchor_history_leaves(), leaves3);
    }

    #[test]
    fn send_rejects_overspend() {
        let mut w = wallet(1);
        w.mint(Value(2)).unwrap();
        assert_eq!(
            w.send(wallet(2).address(), Value(5)).err(),
            Some(BalanceError::InsufficientBalance)
        );
    }
}
