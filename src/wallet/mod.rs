//! A minimal client wallet over a real [`AccountState`].
//!
//! The wallet is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It owns a BIP32 master seed and
//! a real account state (balance + coins): `send` debits that balance, produces
//! a [`Coin`] for the recipient, signs the account-state transition as a
//! [`Transaction`], and POSTs it.
//!
//! # Account ID, addresses, and keys
//!
//! Everything hangs off an [`ID`](crate::resource::id::ID) — the spec's
//! `(randomSeed, ledgerAccumulator)` — fixed once at [`Wallet::generate`] and
//! never moved:
//!
//! - the **identity** digest ([`IDSeed::identity`]), which the committed
//!   [`AccountState::identity`] pins and every address opens to;
//! - the account's **diversified addresses**, `H(identity ‖ blind_i)` with
//!   per-index blinds derived from the seed — see [`Wallet::new_address`]. Many
//!   are valid at once and are mutually unlinkable, so a payer holding one
//!   cannot link it to payments made to another;
//! - the **genesis ephemeral key** `H(seed ‖ ledgerAccumulator)`
//!   ([`IDSeed::genesis_privkey`]), which nullifies the first transition;
//! - the **key schedule** ([`IDSeed::ephemeral_privkey`]), which supplies the
//!   three consecutive keys an account state carries.
//!
//! The ID's accumulator is the **ledger's [`StateRoot`] digest** at creation —
//! the history MMR root, the one append-only, consistency-provable commitment
//! every node shape signs (see [`Wallet::generate_at`]). Because it is a
//! creation *lower bound* rather than a freshness requirement, `generate`
//! never needs connectivity: it takes the best root the device knows
//! ([`Wallet::generate_at`]) or falls back to the empty one
//! ([`Wallet::generate`]). A stale or empty root is sound — it only lengthens
//! the genesis lifetime-uniqueness range, and the empty root degenerates to the
//! full-history range that is the defined fallback. Addresses are therefore
//! issuable fully offline in every case, and [`Wallet::next_nullifier`] is stable
//! from birth: later anchoring never moves it.
//!
//! Keys after genesis keep the demo's BIP32 rotation (child `index + 1`);
//! sending bumps the index. Addresses never change with it. The whole
//! [`AccountState`] is persisted as a bincode keyfile, but nothing secret in it
//! is *only* there: keys, nonces and address blinds all re-derive from the seed
//! plus the two counters, with the single exception of the genesis signing
//! nonce discussed below, so a seed-plus-counter recovery restores them.
//!
//! # Which nonce signs
//!
//! Only the **genesis** transition signs with the nonce its state committed
//! to. That is the one whose proof has to tie the *derived scalar* `H(id)` to
//! the point published on-chain, and it does so as `k + e·x = s` — cheap,
//! because it keeps curve arithmetic out of the circuit, and sound only
//! because `k` was fixed before `e = h(P, R, cm(σ))` could be known. Every
//! later transition carries its key forward as a point (`pubkey` = the
//! previous state's `nullifier`), needs no scalar-to-point tie, and constrains
//! no nonce, so [`Wallet::send`] signs those with BIP340's own message-derived
//! nonce, which cannot repeat across two different states.
//!
//! That leaves one nonce that must not be reused, and [`Wallet::send`] draws
//! it **fresh per attempt**. It can, because the genesis state is never
//! published: nothing outside the wallet has pinned `cm(σ0)`, so a retry after
//! a failed submit is free to commit a different `k`, and two attempts sign
//! different messages under different nonces instead of leaking the key
//! through a shared one. The `k` that signed is kept on the wallet as
//! `genesis_nonce` — the sole piece of key material the seed cannot reproduce,
//! and the witness the Initialise proof opens.
//!
//! Every state after the genesis one commits **no** nonce at all
//! ([`AccountState::nullifier_nonce`] is `None`), since none is constrained.
//!
//! # Lifetime-uniqueness anchor
//!
//! [`Wallet::key_anchor`] is the [`HistoryPoint`] at which the current ephemeral
//! key came into existence — the start of the range a lifetime non-inclusion
//! proof must cover ([`Wallet::verify_lifetime_uniqueness`]).

use rand::{RngExt, rngs::StdRng};
use secp256k1::{SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

use crate::account::{AccountState, BalanceError};
use crate::claim::coin::Coin;
use crate::claim::sigil::AccountStateCommitment;
use crate::hash::{Digest, ZERO_DIGEST};
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof};
use crate::ledger::{HistoryPoint, StateRoot};
use crate::resource::id::{Address, IDSeed, PrivateKey, PublicKey};
use crate::resource::value::Value;
use crate::state::account::schnorr_sig::random_nonce;
use crate::transaction::{Transaction, TxProof};
use crate::vrpc::{InclusionResponse, RangeNonInclusionResponse};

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
    /// half of the spec's `id`: the [`StateRoot`] digest at creation (the
    /// empty ledger's [`ZERO_DIGEST`] for a cold wallet). Fixed at `generate`,
    /// never changed: both the identity and the genesis key derive from it.
    id_accumulator: Digest,
    /// The point of the anchored `ledger_state` — the leaf count its root
    /// commits to. A new root is only trusted if it proves an append-only
    /// extension from here.
    anchor: HistoryPoint,
    /// The point in ledger history at which the *current* ephemeral key came
    /// into existence — the start of its lifetime-uniqueness range. See
    /// [`Wallet::key_anchor`].
    key_anchor: HistoryPoint,
    /// How many diversified addresses have been issued; blind indices
    /// `0..addresses_issued` are this account's.
    addresses_issued: u32,
    /// The nonce the genesis transition actually signed with, once it has
    /// signed. See [`Self::send`]: that one nonce is drawn fresh rather than
    /// derived, so it is the only key material the seed cannot reproduce, and
    /// the Initialise proof opens it.
    genesis_nonce: Option<SecretKey>,
    state: AccountState,
}

/// The persisted form of a wallet: the committed [`AccountState`] plus the
/// wallet-only material around it. Also the constructor argument for
/// [`Wallet::build`], so there is one list of fields rather than two.
///
/// The state is stored whole rather than as the handful of fields a reload
/// cannot re-derive. Every secret in it — the nullifying key, the signing
/// nonce — still derives from `(seed, id_accumulator, index)`
/// ([`Wallet::rotate_keys`]), so what is *recoverable* from a seed is
/// unchanged; carrying the struct just keeps one field list instead of two as
/// the state grows its finalisation half.
#[derive(Serialize, Deserialize)]
struct Persisted {
    seed: [u8; 32],
    index: u32,
    /// The state-commitment blind (address blinds derive from the seed).
    state_blind: u128,
    /// The committed account state: balance, coin lists, ledger anchors, and
    /// the previous nullifier ([`AccountState::prev_pubkey`]).
    state: AccountState,
    /// The point of the anchored ledger root.
    anchor: HistoryPoint,
    /// The ledger accumulator the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    id_accumulator: Digest,
    /// The history point at which the current ephemeral key was created.
    key_anchor: HistoryPoint,
    /// How many diversified addresses have been issued. The only address state
    /// worth persisting — the blinds themselves re-derive from the seed, so a
    /// seed-plus-counter recovery restores every address.
    addresses_issued: u32,
    /// The nonce the genesis transition signed with — the one value here that
    /// no derivation reproduces.
    genesis_nonce: Option<SecretKey>,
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
    /// `root`'s digest (at the [`HistoryPoint`] `at`) — the best accumulator
    /// the device knows, cached from a prior sync or fetched now.
    ///
    /// The ID binds the ledger accumulator (the history MMR root): it is
    /// append-only, so the bound root stays provable as an ancestor of any
    /// later signed root by a consistency proof — the spec's *Update Global
    /// Accumulator* check — and every node shape signs it.
    ///
    /// The account's `ledger_state` is anchored at `root` too — the spec's
    /// Genesis constraint (set `ledgerState` to the bound accumulator). The
    /// caller must therefore have verified `root` (e.g. checked the
    /// validator's signature): from here every newer root has to prove itself
    /// an append-only successor via [`Self::try_advance_anchor`], with no
    /// trust-on-first-use window left open.
    ///
    /// Any real root is sound; a stale one only lengthens the genesis range,
    /// and the empty root degrades to the cold binding ([`ZERO_DIGEST`],
    /// [`HistoryPoint::GENESIS`], unanchored). Nothing here needs
    /// connectivity — the caller resolves where `root` came from.
    pub fn generate_at(rng: &mut StdRng, root: StateRoot, at: HistoryPoint) -> Self {
        // An empty accumulator carries no history to anchor in, so it degrades
        // to the cold binding whatever point the caller named.
        let (id_accumulator, ledger_state, anchor) = if root.digest() == ZERO_DIGEST {
            (ZERO_DIGEST, StateRoot::empty(), HistoryPoint::GENESIS)
        } else {
            (root.digest(), root, at)
        };
        let seed: [u8; 32] = rng.random();
        Self::build(Persisted {
            seed,
            index: 0,
            state_blind: rng.random(),
            state: AccountState::genesis(
                IDSeed(seed).identity(&id_accumulator),
                IDSeed(seed)
                    .ephemeral_privkey(&id_accumulator, 0)
                    .derive_pubkey(),
                IDSeed(seed)
                    .ephemeral_privkey(&id_accumulator, 1)
                    .derive_pubkey(),
                ledger_state,
            ),
            anchor,
            id_accumulator,
            key_anchor: anchor,
            addresses_issued: 1,
            genesis_nonce: None,
        })
    }

    fn build(p: Persisted) -> Self {
        let mut wallet = Self {
            seed: p.seed,
            index: p.index,
            state_blind: p.state_blind,
            id_accumulator: p.id_accumulator,
            anchor: p.anchor,
            key_anchor: p.key_anchor,
            addresses_issued: p.addresses_issued.max(1),
            genesis_nonce: p.genesis_nonce,
            state: p.state,
        };
        // The identity and every key in the state are functions of the seed,
        // the ID accumulator and the rotation counter, so re-derive them: a
        // keyfile can then never carry a key that disagrees with its seed.
        wallet.state.identity = IDSeed(p.seed).identity(&p.id_accumulator);
        wallet.rotate_keys();
        wallet
    }

    /// Point the state's key material at the current rotation index: the three
    /// consecutive keys the account keeps in flight, and the `(k, R)` that
    /// signs with the middle one.
    ///
    /// ```text
    /// prev_pubkey      = key(index - 1)   already exposed on-chain
    /// pubkey           = key(index)       exposed by the next spend
    /// nullifier_pubkey = key(index + 1)   promoted at the ratchet after
    /// ```
    ///
    /// so a ratchet is a bump of `index` and nothing else: every slot shifts
    /// down one, matching the spec's `σ.prevPubkey = Σ.pubkey`,
    /// `σ.pubkey = Σ.nullifier`. All of it is derived, never drawn — the
    /// account reconstructs whole from `(seed, id_accumulator, index)`, where
    /// the spec draws a fresh key per finalisation. The signing nonce is not
    /// part of the schedule: only the genesis transition commits one, drawn
    /// when it signs (see [`Self::send`]).
    ///
    /// Called from exactly two places: [`Self::build`], which re-derives what
    /// the index already implies, and [`Self::send`], which bumps it first.
    fn rotate_keys(&mut self) {
        let seed = IDSeed(self.seed);
        self.state.prev_pubkey = self.index.checked_sub(1).map(|prev| {
            seed.ephemeral_privkey(&self.id_accumulator, prev)
                .derive_pubkey()
        });
        self.state.pubkey = self.ephemeral_privkey().derive_pubkey();
        self.state.nullifier_pubkey = seed
            .ephemeral_privkey(&self.id_accumulator, self.index + 1)
            .derive_pubkey();
        // A ratcheted state constrains no nonce, so it commits none. Only a
        // genesis state carries one, and only from the moment its spend draws
        // it ([`Self::send`]).
        self.state.nullifier_nonce = None;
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

    /// The current ephemeral private key (nullifies the next transition) — the
    /// account's key schedule at this rotation index, see
    /// [`IDSeed::ephemeral_privkey`].
    fn ephemeral_privkey(&self) -> PrivateKey {
        IDSeed(self.seed).ephemeral_privkey(&self.id_accumulator, self.index)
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

    /// The point at which the current ephemeral key came into existence — the
    /// anchor of its lifetime-uniqueness range, and a lower bound on any spend
    /// of that key:
    ///
    /// - **genesis key**: the point of the root the ID bound. Per spec
    ///   `gen_privkey = H(seed, com(ledger))`, so the key postdates that root.
    /// - **every later key**: the point the sigil committing to it was signed
    ///   against, which is at or before that sigil's landing ordinal.
    ///
    /// [`HistoryPoint::GENESIS`] marks a cold-generated account, whose ID bound
    /// the empty accumulator; [`Self::range_anchor`] widens it to all history.
    ///
    /// Advanced only by anchors the wallet verified itself.
    pub fn key_anchor(&self) -> HistoryPoint {
        self.key_anchor
    }

    /// The point a lifetime-uniqueness range starts at: [`Self::key_anchor`],
    /// with a cold account's [`HistoryPoint::GENESIS`] widened to the first
    /// leaf — the full-history range.
    pub fn range_anchor(&self) -> HistoryPoint {
        HistoryPoint::at_leaf_count(self.key_anchor.leaf_count().max(1))
    }

    /// The point the current anchor commits to ([`HistoryPoint::GENESIS`]
    /// before the wallet has ever anchored to a real root).
    pub fn anchor(&self) -> HistoryPoint {
        self.anchor
    }

    /// Whether the wallet has anchored to a root with real history yet — i.e.
    /// the next root it accepts must chain from it (vs. trust-on-first-use).
    /// An anchor at zero history leaves (the empty ledger) is not yet a
    /// chainable point — there is no history to extend from.
    pub fn is_anchored(&self) -> bool {
        self.anchor > HistoryPoint::GENESIS
    }

    /// Set the anchor root directly, without a consistency check (the caller
    /// vouches for it). Trust-on-first-use / pre-consistency path; prefer
    /// [`Self::try_advance_anchor`] once a consistency proof is available.
    pub fn anchor_ledger_state(&mut self, root: StateRoot) {
        self.state.ledger_state = root;
    }

    /// Advance the account's trusted anchor to `new_root` (at the point `at`),
    /// but only if it is a genuine append-only successor of the current anchor
    /// — so an untrusted server cannot feed the wallet a stale or forged root.
    ///
    /// - First anchor ([`Self::is_anchored`] is `false`): trust-on-first-use,
    ///   accepted on the caller's signature check alone.
    /// - Same root: a no-op success (no new blocks since).
    /// - Otherwise: `consistency` must prove `new_root` extends the anchored
    ///   root (see [`MmrAccumulator::verify_consistency`]).
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    ///
    /// Note `at` is a plain server-supplied count, not cryptographically bound
    /// to `new_root` (an MMR root implies its size but nothing here checks
    /// it). A wrong count is a *liveness* hazard, not a forgery: the next
    /// advance's consistency proof is generated for that count, so a wrong one
    /// simply fails to reconstruct this wallet's pinned (true) anchor root and
    /// the chain stalls — it can never advance the wallet to a root it hasn't
    /// re-verified. Binding the count (e.g. signing it into the root) is
    /// future work.
    pub fn try_advance_anchor(
        &mut self,
        new_root: StateRoot,
        at: HistoryPoint,
        consistency: Option<&MmrConsistencyProof>,
    ) -> Result<(), WalletError> {
        let (prev, new) = (self.state.ledger_state.digest(), new_root.digest());
        // An unchanged root means no new blocks since — nothing to chain.
        if self.is_anchored() && prev != new {
            let ok = consistency
                .is_some_and(|proof| MmrAccumulator::verify_consistency(&new, &prev, proof));
            if !ok {
                return Err(WalletError::UnchainableRoot);
            }
        }
        self.state.ledger_state = new_root;
        self.anchor = at;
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
        // The genesis transition is the one whose nonce a proof constrains, and
        // it is drawn fresh here rather than taken from the derived schedule.
        // The genesis state is never published, so every attempt may commit a
        // different `k` — which is what makes a retry after a failed submit
        // safe: two attempts then sign different messages under different
        // nonces instead of leaking the key through a shared one. Later
        // transitions constrain no nonce and sign with BIP340's own.
        let committed_nonce = (self.index == 0).then(|| {
            let nonce = random_nonce(&mut rand::make_rng());
            self.state.nullifier_nonce = Some(nonce);
            self.genesis_nonce = Some(nonce.0);
            nonce.0
        });
        let coin = self.state.send(recipient, amount)?;
        // The key being nullified is the current ephemeral key; capture it
        // before rotating.
        let nullified_key = self.ephemeral_privkey();
        // Rotate *before* committing, so the new state's commitment binds the
        // shifted key schedule: the key just spent becomes `prev_pubkey`, the
        // upcoming one becomes `pubkey`, and a further key enters behind it.
        self.index += 1;
        self.rotate_keys();
        // Sign the new account state's commitment with the nullified key,
        // anchored to the wallet's current ledger anchor.
        let commitment = self.commitment();
        let anchor = self.state.ledger_state.digest();
        let sigil = match committed_nonce {
            // First transition: the proof ties the *derived* genesis scalar
            // `H(id)` to the point published on-chain, and does it as
            // `k + e·x = s` to keep curve arithmetic out of the circuit. That
            // binds only because `k` was fixed before `e` could be known, so
            // this signature must use the `k` committed just above.
            Some(k) => nullified_key.sign_account_state_with_nonce(&commitment, anchor, &k),
            // Every later transition carries its key forward as a *point*
            // (`pubkey = prev nullifier`), so it needs no scalar-to-point tie
            // and constrains no nonce. BIP340's own nonce derives from the
            // message, which cannot repeat across two different states — the
            // reuse hazard a committed nonce carries simply does not arise.
            None => nullified_key.sign_account_state(&commitment, anchor),
        };
        // The key rotated in here is committed by this sigil, which cannot land
        // before the root it is anchored to: that root anchors its lifetime.
        self.key_anchor = self.anchor;
        let tx = Transaction::new(sigil, TxProof);
        Ok((coin, tx))
    }

    /// Check a [`RangeNonInclusionResponse`] proves the wallet's *next*
    /// nullifier unspent from [`Self::range_anchor`] up to `tip`.
    ///
    /// The anchor is the wallet's own, so a response covering a shorter range
    /// than the wallet's key history fails the check.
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
    /// `confirm` checks landed on the ledger. It is the account state's
    /// [`prev_pubkey`](AccountState::prev_pubkey): the key the last transition
    /// spent *is* the nullifier it exposed.
    pub fn last_nullifier(&self) -> Option<[u8; 32]> {
        self.state.prev_pubkey.map(PublicKey::to_bytes)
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
            state: self.state.clone(),
            anchor: self.anchor,
            id_accumulator: self.id_accumulator,
            key_anchor: self.key_anchor,
            addresses_issued: self.addresses_issued,
            genesis_nonce: self.genesis_nonce,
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

/// The spec's **coin proof**: everything a receiver needs to verify a payment
/// without querying any proof service — the coin ([`CoinCode`]) plus the
/// sender-assembled evidence that its emitting transition is on the ledger:
///
/// - `finalisation`: the account-state finalisation proof (the PCD stub,
///   [`TxProof`]);
/// - `exclusion` (the spec's *exclusion proof* — a
///   [`RangeNonInclusionResponse`]): the sender's nullifier absent from the
///   consensus window as of the block *immediately before* its publication —
///   "exclusion up to time `t`, published at `t' ≥ t`, `t' − t < B`", with a
///   one-block gap. `None` only when the publication block is the ledger's
///   first (there is no earlier window to be absent from);
/// - `publication` (the spec's *publication proof* — an
///   [`InclusionResponse`]): the sender's transition accepted on the ledger,
///   at an authenticated block ordinal.
///
/// Each component response is self-verifying against its own validator-signed
/// root, so [`Self::verify`] needs only the pinned validator key and the
/// consensus window `B` — no service round-trip. Serialises to a hex string
/// (like [`CoinCode`], just larger) for the sender-to-receiver handoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoinProof {
    pub code: CoinCode,
    pub finalisation: TxProof,
    pub exclusion: Option<RangeNonInclusionResponse>,
    pub publication: InclusionResponse,
}

impl CoinProof {
    /// Verify the whole proof against the pinned `validator` for the consensus
    /// window `window_blocks`: the publication proves `code.nullifier` was
    /// accepted at its block ordinal `p`, and the exclusion proves it absent
    /// from the window as of ordinal `p − 1` (both endpoints recomputed from
    /// the publication, so a server or sender cannot substitute a tile from
    /// elsewhere). A publication at ordinal 0 requires no exclusion — there is
    /// no earlier window — and any tile whose window overlapped the
    /// publication block would carry the nullifier and fail, so a verifying
    /// exclusion is necessarily the tile at exactly `p − 1`.
    pub fn verify(&self, validator: &XOnlyPublicKey, window_blocks: u32) -> bool {
        if !self.publication.verify(validator, &self.code.nullifier) || !self.finalisation.verify()
        {
            return false;
        }
        let before_publication = HistoryPoint::at_leaf_count(self.publication.block.ordinal);
        match &self.exclusion {
            None => before_publication == HistoryPoint::GENESIS,
            Some(exclusion) => {
                before_publication > HistoryPoint::GENESIS
                    && exclusion.verify(
                        validator,
                        &self.code.nullifier,
                        before_publication,
                        before_publication,
                        window_blocks,
                    )
            }
        }
    }

    /// The coin's `ledgerState` (the spec's Coin field): a ledger state that
    /// contains the sender's finalisation — the signed root the publication
    /// proof verifies against. It cannot exist when the coin is created and
    /// committed (the sigil has not landed yet), so it is attached here,
    /// post-landing and authenticated, rather than as a bare field on the
    /// coin. Fork rollback — the field's consumer in the spec — waits on fork
    /// handling.
    pub fn ledger_state(&self) -> StateRoot {
        self.publication.signed_root.root
    }
}

impl std::fmt::Display for CoinProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("coin proof serialises");
        f.write_str(&hex::encode(bytes))
    }
}

impl std::str::FromStr for CoinProof {
    type Err = WalletError;

    fn from_str(s: &str) -> Result<Self, WalletError> {
        let bytes = hex::decode(s.trim()).map_err(|_| WalletError::BadCoinProof)?;
        crate::wire::decode_exact(&bytes).ok_or(WalletError::BadCoinProof)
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
    /// The string was not a valid coin proof.
    BadCoinProof,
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
            WalletError::BadCoinProof => write!(f, "not a valid coin proof"),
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
        build_at([secret; 32], secret as u128, ZERO_DIGEST)
    }

    /// A genesis wallet on `seed`, bound to `accumulator`. `build` re-derives
    /// the state's identity and key material, so this passes the genesis state
    /// through the same construction [`Wallet::generate_at`] uses.
    fn build_at(seed: [u8; 32], state_blind: u128, accumulator: Digest) -> Wallet {
        Wallet::build(Persisted {
            seed,
            index: 0,
            state_blind,
            state: AccountState::genesis(
                IDSeed(seed).identity(&accumulator),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 0)
                    .derive_pubkey(),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 1)
                    .derive_pubkey(),
                StateRoot::empty(),
            ),
            anchor: HistoryPoint::GENESIS,
            id_accumulator: accumulator,
            key_anchor: HistoryPoint::GENESIS,
            addresses_issued: 1,
            genesis_nonce: None,
        })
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

    /// The genesis transition signs with the nonce it commits — the one
    /// signature a proof constrains — and every later one signs with BIP340's
    /// message-derived nonce, which no committed value has to match.
    #[test]
    fn only_the_genesis_transition_signs_with_the_committed_nonce() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        let (_, first) = w.send(wallet(2).address(), Value(3)).unwrap();
        // BIP340 puts R in the first 32 bytes of the signature, and it is the
        // R of the k the wallet kept as the Initialise witness.
        let witness = PrivateKey(w.genesis_nonce.expect("genesis nonce kept"));
        assert_eq!(
            first.sigil.sig.0.serialize()[..32],
            witness.derive_pubkey().to_bytes()[..]
        );
        assert!(first.sigil.verify(&first.sigil.sig));

        // The ratcheted state commits no nonce at all — nothing constrains
        // one — and the next signature picks its own.
        assert_eq!(w.state.nullifier_nonce, None);
        let (_, second) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(w.state.nullifier_nonce, None);
        assert!(second.sigil.verify(&second.sigil.sig));
        assert_ne!(
            second.sigil.sig.0.serialize()[..32],
            first.sigil.sig.0.serialize()[..32]
        );
    }

    /// A retried genesis send draws a *new* nonce, so two attempts by the same
    /// wallet never sign different messages under one `k` — the reuse that
    /// would hand over the genesis key.
    #[test]
    fn a_retried_genesis_send_signs_under_a_fresh_nonce() {
        let attempt = |amount: u64| {
            let mut w = wallet(1);
            w.mint(Value(10)).unwrap();
            let (_, tx) = w.send(wallet(2).address(), Value(amount)).unwrap();
            tx.sigil
        };
        // Same wallet state, a retry with different terms: same key exposed...
        let (first, retry) = (attempt(3), attempt(4));
        assert_eq!(first.nullifier(), retry.nullifier());
        // ...under a different nonce, which is what keeps the key secret.
        assert_ne!(first.sig.0.serialize()[..32], retry.sig.0.serialize()[..32]);
    }

    /// The account keeps three consecutive keys, and a send shifts each one
    /// slot down — the spec's `σ.prevPubkey = Σ.pubkey`,
    /// `σ.pubkey = Σ.nullifier`, with a further key entering behind them.
    #[test]
    fn a_send_shifts_the_three_key_pipeline_down_one_slot() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        // A genesis account has spent nothing, so the first slot is empty.
        assert_eq!(w.state.prev_pubkey, None);
        let (spending, upcoming) = (w.state.pubkey, w.state.nullifier_pubkey);
        assert_ne!(spending, upcoming);

        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        // The key the sigil exposed is the one the spent state named `pubkey`.
        assert_eq!(tx.sigil.nullifier(), spending.to_bytes());
        assert_eq!(w.state.prev_pubkey, Some(spending));
        assert_eq!(w.state.pubkey, upcoming);
        // ...and a further key entered behind it.
        assert_ne!(w.state.nullifier_pubkey, upcoming);

        // The next send exposes what is now `pubkey`, so each key is named a
        // full transition before the sigil that reveals it.
        let next = w.state.nullifier_pubkey;
        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(tx.sigil.nullifier(), upcoming.to_bytes());
        assert_eq!(w.state.pubkey, next);
    }

    /// The spent key is recorded as the state's `prev_pubkey`, which is what a
    /// `confirm` looks for on the ledger.
    #[test]
    fn the_spent_key_becomes_the_states_prev_pubkey() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.state.prev_pubkey, None);
        assert_eq!(w.last_nullifier(), None);

        let (_, tx) = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(
            w.state.prev_pubkey.map(PublicKey::to_bytes),
            Some(tx.sigil.nullifier())
        );
        assert_eq!(w.last_nullifier(), Some(tx.sigil.nullifier()));
        // ...and it survives the keyfile round-trip, since the state does.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded.last_nullifier(), w.last_nullifier());
    }

    #[test]
    fn ledger_anchor_binds_the_commitment_and_persists() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let root = StateRoot([9u8; 32]);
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
        StateRoot([byte; 32])
    }

    /// The ID's accumulator is fixed at `generate` and feeds both halves of the
    /// account: the identity its addresses commit to, and the genesis key.
    #[test]
    fn the_id_accumulator_binds_the_identity_and_the_genesis_key() {
        let mut rng: StdRng = rand::make_rng();
        let seed = [7u8; 32];
        let build_at = |accumulator: Digest| build_at(seed, 1, accumulator);

        // Same seed, different accumulator → a different account entirely:
        // different identity, different addresses, different genesis nullifier.
        // That is the ambiguity the spec's ID section exists to remove.
        let (a, b) = (build_at(root(1).digest()), build_at(root(2).digest()));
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
        w.try_advance_anchor(root(9), at(5), None).unwrap();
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

    /// Both generate paths yield a sound range anchor: cold (empty accumulator)
    /// ranges over all history, warm (a known root) from that root's point.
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
        // empty ledger's root, and the range starts at the first leaf.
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
        // A range skipping the early history the cold anchor demands is refused.
        let short = archive
            .range_non_inclusion(cold.next_nullifier(), at(2), at(tip))
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&short, &vpub, at(tip), B),
            Err(WalletError::NotLifetimeUnique)
        );

        // Warm: generated against the tip, whose root digest the ID
        // binds, so the range is short.
        let tip_root = archive.signed_root().root;
        let warm = Wallet::generate_at(&mut rng, tip_root, at(tip));
        assert_eq!(warm.id_accumulator(), tip_root.digest());
        assert_eq!(warm.range_anchor(), at(tip));
        let range = archive
            .range_non_inclusion(warm.next_nullifier(), at(tip), at(tip))
            .unwrap();
        assert_eq!(
            warm.verify_lifetime_uniqueness(&range, &vpub, at(tip), B),
            Ok(())
        );

        // The empty accumulator cannot back an anchor, so it degrades to the
        // cold binding rather than pinning the named point.
        let degraded = Wallet::generate_at(&mut rng, StateRoot::empty(), at(tip));
        assert_eq!(degraded.id_accumulator(), ZERO_DIGEST);
        assert_eq!(degraded.key_anchor(), HistoryPoint::GENESIS);

        // Different accumulators mean different accounts.
        assert_ne!(cold.identity(), warm.identity());
    }

    /// A warm generate anchors the account's ledger state at the bound root
    /// (the spec's Genesis constraint), so there is no trust-on-first-use
    /// window: a newer root must prove itself an append-only successor.
    #[test]
    fn warm_generate_anchors_the_ledger_state_at_the_bound_root() {
        use crate::ledger::{Archival, Ledger, LedgerConfig};
        use crate::testing::{bundle, sigil};

        let mut ledger = Ledger::<Archival>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let (root1, leaves1) = (ledger.root(), ledger.history_leaf_count());

        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1, at(leaves1));
        assert!(w.is_anchored());
        assert_eq!(w.anchor(), at(leaves1));
        assert_eq!(w.state.ledger_state, root1);

        // A root that does not prove itself a successor is refused outright —
        // no trust-on-first-use for a warm wallet.
        assert_eq!(
            w.clone()
                .try_advance_anchor(StateRoot([9u8; 32]), at(leaves1 + 1), None),
            Err(WalletError::UnchainableRoot)
        );

        // The genuine successor with its consistency proof advances.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let (root2, leaves2) = (ledger.root(), ledger.history_leaf_count());
        let proof = ledger.history_consistency_proof(leaves1, leaves2).unwrap();
        w.try_advance_anchor(root2, at(leaves2), Some(&proof))
            .unwrap();
        assert_eq!(w.anchor(), at(leaves2));

        // A first spend's sigil is anchored to the bound root's lineage, not
        // the empty root: the wallet had a real anchor from birth.
        w.mint(Value(2)).unwrap();
        let (_, tx) = w.send(wallet(2).address(), Value(1)).unwrap();
        assert_eq!(tx.sigil.anchor, root2.digest());

        // Cold generation stays unanchored: trust-on-first-use remains the
        // only option when no root was known at creation.
        assert!(!Wallet::generate(&mut rng).is_anchored());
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

    /// The lifetime-uniqueness range is anchored at the point the wallet's
    /// current key came into existence, taken from the wallet's own verified
    /// anchor history.
    #[test]
    fn lifetime_range_is_anchored_at_the_key_and_cannot_be_trivialised() {
        use crate::archive::Archive;
        use crate::testing::{bundle, sigil, validator_key};

        // A tiny window, so the range has to cover uniqueness beyond it.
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

        // Generated warm against the archive's current root: the ID, and so the
        // genesis key, cannot predate that point, where the range starts.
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

        // A server shrinking the range to nothing is rejected: the wallet checks
        // against its own anchor, which the response no longer matches.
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
        use crate::ledger::{Archival, Ledger, LedgerConfig};
        use crate::testing::{bundle, sigil};

        let mut ledger = Ledger::<Archival>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);

        // Generated warm: the genesis key's origin is the root the ID bound,
        // fixed at generate and unmoved by a later anchor.
        let (root1, leaves1) = (ledger.root(), ledger.history_leaf_count());
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1, at(leaves1));
        w.mint(Value(10)).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));
        w.try_advance_anchor(root1, at(leaves1), None).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));

        // Spending rotates in the next key, committed by a sigil anchored to
        // `root1`, so its lifetime also starts at `leaves1`.
        w.send(wallet(2).address(), Value(1)).unwrap();
        assert_eq!(w.key_anchor(), at(leaves1));

        // Advance the anchor over two more blocks, then spend again: the key
        // that spend rotates in only becomes spendable from the new root.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let (root3, leaves3) = (ledger.root(), ledger.history_leaf_count());
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();
        w.try_advance_anchor(root3, at(leaves3), Some(&proof))
            .unwrap();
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
        w.try_advance_anchor(archive.signed_root().root, at(anchor), None)
            .unwrap();

        // The genesis key gets spent; `stale` is a copy that has not noticed.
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

    /// The sender-assembled coin proof — exclusion + publication + stub
    /// finalisation — verifies offline against the pinned validator, and each
    /// component is bound: the endpoints of the exclusion are recomputed from
    /// the publication ordinal, so no tile from elsewhere can stand in.
    #[test]
    fn a_coin_proof_verifies_offline_and_binds_its_components() {
        use crate::archive::Archive;
        use crate::testing::{bundle, sigil, validator_key};
        use crate::transaction::TxProof;

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);

        // Two filler blocks, then the spend lands in block 3 (ordinal 2).
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
        archive.ingest_block(3, [bundle(&[tx.sigil])]);

        let code = CoinCode::new(&coin, tx.sigil.nullifier());
        let publication = archive.inclusion(code.nullifier).unwrap();
        let before = HistoryPoint::at_leaf_count(publication.block.ordinal); // 2
        let exclusion = archive.range_non_inclusion(code.nullifier, before, before);
        let proof = CoinProof {
            code,
            finalisation: TxProof,
            exclusion,
            publication,
        };

        // The receiver verifies the handoff string with no service round-trip,
        // then credits the coin.
        let wire: CoinProof = proof.to_string().parse().unwrap();
        assert_eq!(wire, proof);
        assert!(wire.verify(&vpub, B));
        bob.receive(&wire.code.coin()).unwrap();
        assert_eq!(bob.balance(), Value(3));

        // Bound to the validator...
        assert!(!proof.verify(&validator_key(6).public(), B));
        // ...to the nullifier (a code for a different spend fails, even one
        // that also landed)...
        let mut tampered = proof.clone();
        tampered.code.nullifier = sigil(1).nullifier();
        assert!(!tampered.verify(&vpub, B));
        // ...the exclusion is required once history precedes the
        // publication...
        let mut missing = proof.clone();
        missing.exclusion = None;
        assert!(!missing.verify(&vpub, B));
        // ...and an exclusion tile from a different point is rejected: the
        // expected endpoints are recomputed from the publication ordinal.
        let mut moved = proof.clone();
        moved.exclusion = archive.range_non_inclusion(proof.code.nullifier, at(1), at(1));
        assert!(!moved.verify(&vpub, B));

        // Garbage does not parse.
        assert_eq!(
            "not hex".parse::<CoinProof>().err(),
            Some(WalletError::BadCoinProof)
        );
    }

    /// A publication in the ledger's very first block needs no exclusion —
    /// there is no earlier window — and cannot smuggle one in.
    #[test]
    fn a_first_block_coin_proof_carries_no_exclusion() {
        use crate::archive::Archive;
        use crate::testing::validator_key;
        use crate::testing::{bundle, sigil};
        use crate::transaction::TxProof;

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);

        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = alice.send(bob.address(), Value(3)).unwrap();
        archive.ingest_block(1, [bundle(&[tx.sigil])]);

        let code = CoinCode::new(&coin, tx.sigil.nullifier());
        let publication = archive.inclusion(code.nullifier).unwrap();
        assert_eq!(publication.block.ordinal, 0);
        let proof = CoinProof {
            code,
            finalisation: TxProof,
            exclusion: None,
            publication,
        };
        assert!(proof.verify(&vpub, B));
        // The coin's ledgerState — a root containing the finalisation — is the
        // publication proof's signed root.
        assert_eq!(proof.ledger_state(), proof.publication.signed_root.root);

        // A stray exclusion attached to a first-block publication is refused.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let mut padded = proof.clone();
        padded.exclusion = archive.range_non_inclusion(proof.code.nullifier, at(2), at(2));
        assert!(padded.exclusion.is_some());
        assert!(!padded.verify(&vpub, B));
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
        use crate::ledger::{Archival, Ledger, LedgerConfig};
        use crate::testing::{bundle, sigil};

        // A ledger produces the roots + consistency proofs a client chains on.
        let mut ledger = Ledger::<Archival>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = ledger.root();
        let leaves1 = ledger.history_leaf_count();

        let mut w = wallet(1);
        // First anchor: trust-on-first-use, no proof needed.
        w.try_advance_anchor(root1, at(leaves1), None).unwrap();
        assert_eq!(w.state.ledger_state, root1);
        assert_eq!(w.anchor(), at(leaves1));

        // Ledger advances two blocks.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let leaves3 = ledger.history_leaf_count();
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();

        // Without the proof (or with a wrong one), the new root is refused.
        assert_eq!(
            w.clone().try_advance_anchor(root3, at(leaves3), None),
            Err(WalletError::UnchainableRoot)
        );
        // A forged root that the proof does not attest is refused.
        let forged = StateRoot([9u8; 32]);
        assert_eq!(
            w.clone()
                .try_advance_anchor(forged, at(leaves3), Some(&proof)),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, advances the anchor.
        w.try_advance_anchor(root3, at(leaves3), Some(&proof))
            .unwrap();
        assert_eq!(w.state.ledger_state, root3);
        assert_eq!(w.anchor(), at(leaves3));
    }
}
