//! A minimal client wallet over a real [`AccountState`].
//!
//! The wallet is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It owns a BIP32 master seed and
//! a real account state (balance + coins): `send` debits that balance and
//! produces a [`Coin`] for the recipient; `finalise` signs the account-state
//! transition as a [`Transaction`] for the publisher; `ratchet` takes it up
//! once published.
//!
//! # Account ID, addresses, and keys
//!
//! Everything hangs off an [`ID`](glass_core::resource::id::ID) — the spec's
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
//! ([`Wallet::generate_at`]) or falls back to the ledger's genesis root
//! ([`Wallet::generate`]), a protocol constant. A stale root is sound — it
//! only lengthens the genesis lifetime-uniqueness range, and the genesis root
//! gives the full-history range. Addresses are therefore issuable fully
//! offline in every case, and [`Wallet::next_nullifier`] is stable from
//! birth: later anchoring never moves it.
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
//! no nonce, so [`Wallet::finalise`] signs those with BIP340's own message-derived
//! nonce, which cannot repeat across two different states.
//!
//! That leaves one nonce that must not be reused, and it is drawn **once, at
//! [`Wallet::generate`]**: the genesis state carries it from birth, which is
//! what the relations require — an account can receive coins before it ever
//! spends, so the state cannot wait until signing time to commit one.
//! [`Wallet::finalise`] signs with whatever nonce the state it finalises commits
//! to. It is kept on the wallet as `genesis_nonce`, the sole piece of key
//! material the seed cannot reproduce, and the witness the Initialise proof
//! opens.
//!
//! Because that `k` is fixed for the life of the genesis state, two
//! *different* first payments signed under it would share a nonce across two
//! messages and leak the key. The wallet therefore never signs a second
//! message under it: [`Wallet::finalise`] stores the sigil it signed, every
//! transition is refused until that sigil is ratcheted on, and a retry after
//! a failed submission resends the stored sigil
//! ([`Wallet::pending_transaction`]) rather than signing again. The one way
//! out of a pending sigil is proving it dead — its anchor older than the
//! protocol's `A` roots, so no block will ever accept it, and its nullifier
//! unpublished since — after which
//! [`Wallet::abandon_dead_finalisation`] drops it and, at genesis, draws a
//! fresh `k`: the dead sigil's commitment was accepted nowhere, so the state
//! is free to commit another.
//!
//! Every state after the genesis one commits **no** nonce at all
//! ([`AccountState::nullifier_nonce`] is `None`), since none is constrained.
//!
//! # Lifetime-uniqueness anchor
//!
//! The account's anchor ([`AccountState::anchor`]) is the root the ledger had
//! right after the block the current ephemeral key became spendable in, and
//! the start of the range a lifetime non-inclusion proof must cover
//! ([`Wallet::verify_lifetime_uniqueness`]). The range locates it by proof —
//! its newest block, opened under the root — so the wallet keeps no history
//! point for it, only the root itself.
//!
//! # Sending, finalising, and ratcheting
//!
//! The wallet follows the spec's transitions one at a time. [`Wallet::send`]
//! is *update outgoing coin accumulator*: it debits the balance and adds a
//! coin to `sentCoins`, signing nothing. Any number of sends accumulate on
//! the current state. [`Wallet::finalise`] then signs the one sigil that
//! publishes that state — every pending coin included — and records the
//! state it signed. [`Wallet::ratchet`] (the CLI's
//! `ratchet`) takes up its publication: the account moves to the root the
//! publication proof verifies under, every sent coin is finalised (the
//! finalised index moves to the sent count), and the key schedule
//! rotates. Until then, every transition on the
//! state — `send`, `finalise`, receiving a coin, advancing the ledger state —
//! is refused ([`WalletError::PublicationPending`]): the pending sigil
//! commits to a fixed state, and the next state's anchor is the root it
//! lands in, so nothing can be built on top of it before it is ratcheted on. Ratcheting records the key the sigil exposed ([`Wallet::ratcheted`]),
//! so no publication is ratcheted on twice
//! ([`WalletError::AlreadyRatcheted`]).
//!
//! A coin proof ([`Wallet::coin_proof`]) is the coin, its opening in the
//! account's sent coins, and the account's validity proof at its current
//! anchor, sent root and finalised index; the anchor is the coin's time, so
//! the proof needs nothing fetched. Receiving one
//! ([`Wallet::receive_proof`]) checks the proof and places that time in
//! this wallet's own history. A coin is one
//! payment by its identifier, which the account's received-coins accumulator
//! records, so it is credited once whatever time it is handed over with.

use bip39::Mnemonic;
use rand::{RngExt, rngs::StdRng};
use secp256k1::{SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

use glass_core::account::{AccountState, BalanceError};
use glass_core::claim::coin::{Coin, CoinId};
use glass_core::claim::sigil::{AccountStateCommitment, Nullifier, Sigil};
use glass_core::hash::Digest;
use glass_core::ledger::StateRoot;
use glass_core::ledger::mmr::{MmrAccumulator, MmrConsistencyProof};
use glass_core::resource::id::{Address, IDSeed, PrivateKey};
use glass_core::resource::value::Value;
use glass_core::state::account::account_state::{
    received_coin_absence, received_coins_smt, sent_coin_opening, sent_coins_mmr,
};
use glass_core::state::account::schnorr_sig::random_nonce;
use glass_core::transaction::{Transaction, TxProof};
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse};

pub use crate::history::{Direction, Status, Transfer};
pub use crate::publisher::PublisherClient;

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
    /// genesis root when no root is supplied). Fixed at
    /// generation, never changed: both the identity and the genesis key
    /// derive from it.
    id_accumulator: Digest,
    /// The keys this account has ratcheted on, oldest first: the nullifier
    /// each published sigil exposed. Each sigil ratchets the account once
    /// ([`Self::ratchet`] refuses a key already here), and the count is the
    /// number of ratchets — which the rotation index equals.
    ratcheted: Vec<Nullifier>,
    /// How many diversified addresses have been issued; blind indices
    /// `0..addresses_issued` are this account's.
    addresses_issued: u32,
    /// The nonce the genesis transition signs with, drawn at generation and
    /// kept: it is the only key material the seed cannot reproduce, and the
    /// witness the Initialise proof opens. [`Self::rotate_keys`] puts it back
    /// into the state at index 0, so a reload rebuilds the same commitment.
    genesis_nonce: Option<SecretKey>,
    /// The sigil [`Self::finalise`] signed over `state`, until
    /// [`Self::ratchet`] takes its publication up. Every transition on the
    /// account is refused meanwhile ([`WalletError::PublicationPending`]),
    /// so `state` stays the Σ it commits to. It is kept so a failed
    /// submission is retried with exactly the message already signed, never
    /// a second one under the same nonce, and so the ratchet can match the
    /// publication against it.
    pending: Option<Sigil>,
    /// The BIP39 entropy the seed was derived from, for backup; `None` for a
    /// wallet built from a raw seed.
    entropy: Option<[u8; 16]>,
    history: Vec<Transfer>,
    state: AccountState,
    /// The coins received, in order: the witnesses `state.received` is
    /// updated from, and what a fork rollback would read.
    received_coins: Vec<Coin>,
    /// Every coin sent, in order: the leaves of `state.sent`, from which a
    /// coin proof's opening is made. Those below `state.finalised_index`
    /// are finalised.
    sent_coins: Vec<Coin>,
}

/// The keyfile format [`Persisted`] is written in. [`Wallet::from_keyfile`]
/// refuses any other.
const KEYFILE_FORMAT: u32 = 5;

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
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    seed: [u8; 32],
    index: u32,
    /// The state-commitment blind (address blinds derive from the seed).
    state_blind: u128,
    /// The committed account state: balance, coin accumulator roots, and
    /// ledger anchors.
    state: AccountState,
    /// The nullifiers the account has ratcheted on, oldest first.
    ratcheted: Vec<Nullifier>,
    /// The ledger accumulator the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    id_accumulator: Digest,
    /// How many diversified addresses have been issued. The only address state
    /// worth persisting — the blinds themselves re-derive from the seed, so a
    /// seed-plus-counter recovery restores every address.
    addresses_issued: u32,
    /// The nonce the genesis transition signed with — the one value here that
    /// no derivation reproduces.
    genesis_nonce: Option<SecretKey>,
    /// The finalisation awaiting its ratchet (see [`Wallet`]).
    pending: Option<Sigil>,
    entropy: Option<[u8; 16]>,
    history: Vec<Transfer>,
    /// The plaintext coins behind the state's accumulator roots.
    received_coins: Vec<Coin>,
    sent_coins: Vec<Coin>,
}

impl Wallet {
    /// A **cold** wallet: fresh seed, zero balance, ID bound to the ledger's
    /// genesis root ([`StateRoot::genesis`]), a protocol constant. Fully
    /// offline and always available.
    ///
    /// Binding the genesis root costs only a longer lifetime-uniqueness range
    /// for the genesis key — one spanning all history — and never blocks
    /// address issuance. Prefer [`Self::generate_at`] when a later root is
    /// already known.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::generate_at(rng, StateRoot::genesis())
    }

    /// The BIP39 mnemonic (12 words) the seed derives from — the backup
    /// half beside the account proof. `None` for a wallet built from a raw
    /// seed.
    pub fn mnemonic(&self) -> Option<Mnemonic> {
        self.entropy
            .map(|entropy| Mnemonic::from_entropy(&entropy).expect("16 bytes of entropy"))
    }

    /// The account `mnemonic` derives at `root`: the seed is the first 32
    /// bytes of the BIP39 seed (empty passphrase). Only the keys are
    /// deterministic; the state is a fresh genesis, so this restores an
    /// account that never spent or received.
    pub fn from_mnemonic(rng: &mut StdRng, mnemonic: &Mnemonic, root: StateRoot) -> Self {
        let mut entropy = [0u8; 16];
        let (bytes, len) = mnemonic.to_entropy_array();
        assert_eq!(len, 16, "a 12-word mnemonic");
        entropy.copy_from_slice(&bytes[..16]);
        Self::generate_with(rng, entropy, root)
    }

    /// A **warm** wallet: as [`Self::generate`], but with its ID bound to
    /// `root`'s digest — the best accumulator the device knows, cached from a
    /// prior sync or fetched now.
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
    /// an append-only successor via [`Self::try_advance_anchor`].
    ///
    /// Any real root is sound; a stale one only lengthens the genesis range.
    /// Nothing here needs connectivity — the caller resolves where `root`
    /// came from.
    pub fn generate_at(rng: &mut StdRng, root: StateRoot) -> Self {
        let entropy: [u8; 16] = rng.random();
        Self::generate_with(rng, entropy, root)
    }

    /// [`Self::generate_at`] with the seed derived from `entropy` — the 12
    /// words' worth [`Self::mnemonic`] shows for backup — as the first 32
    /// bytes of the BIP39 seed (empty passphrase).
    fn generate_with(rng: &mut StdRng, entropy: [u8; 16], root: StateRoot) -> Self {
        let (id_accumulator, ledger_state) = (root.digest(), root);
        let mnemonic = Mnemonic::from_entropy(&entropy).expect("16 bytes of entropy");
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&mnemonic.to_seed("")[..32]);
        // Drawn once, here: the genesis state carries the nonce its first
        // sigil will sign with from the moment the account exists.
        let genesis_nonce = random_nonce(rng);
        Self::build(Persisted {
            format: KEYFILE_FORMAT,
            seed,
            index: 0,
            state_blind: rng.random(),
            state: AccountState::genesis(
                genesis_nonce,
                IDSeed(seed).identity(&id_accumulator),
                IDSeed(seed)
                    .ephemeral_privkey(&id_accumulator, 0)
                    .derive_pubkey(),
                IDSeed(seed)
                    .ephemeral_privkey(&id_accumulator, 1)
                    .derive_pubkey(),
                ledger_state,
            ),
            ratcheted: Vec::new(),
            id_accumulator,
            addresses_issued: 1,
            genesis_nonce: Some(genesis_nonce),
            pending: None,
            entropy: Some(entropy),
            history: Vec::new(),
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
        })
        .expect("a freshly generated wallet is consistent")
    }

    /// Rebuild a wallet from its persisted form, refusing one whose fields
    /// disagree: the last finalisation must be the state's own anchor, since
    /// the coin proofs this wallet issues name the former and the relations
    /// check the latter.
    fn build(p: Persisted) -> Result<Self, WalletError> {
        // The key rotates exactly once per ratchet, and every ratchet is
        // recorded, so the rotation index is the count of them.
        if p.index as usize != p.ratcheted.len() {
            return Err(WalletError::BadKeyfile);
        }
        // Until the first ratchet moves it, the anchor is the root the ID
        // binds — what `initialise` will hold the account to.
        if p.ratcheted.is_empty() && p.state.anchor.digest() != p.id_accumulator {
            return Err(WalletError::BadKeyfile);
        }
        // The plaintext coins are the witnesses behind the state's roots, so
        // the roots have to be theirs, and the watermark within the list.
        if p.state.received.digest()
            != glass_core::ledger::accumulator::Accumulator::get_root(&received_coins_smt(
                &p.received_coins,
            ))
            || p.state.sent != sent_coins_mmr(&p.sent_coins).peaks()
            || p.state.finalised_index as usize > p.sent_coins.len()
        {
            return Err(WalletError::BadKeyfile);
        }
        let mut wallet = Self {
            seed: p.seed,
            index: p.index,
            state_blind: p.state_blind,
            id_accumulator: p.id_accumulator,
            ratcheted: p.ratcheted,
            addresses_issued: p.addresses_issued.max(1),
            genesis_nonce: p.genesis_nonce,
            pending: p.pending,
            entropy: p.entropy,
            history: p.history,
            state: p.state,
            received_coins: p.received_coins,
            sent_coins: p.sent_coins,
        };
        // The identity and every key in the state are functions of the seed,
        // the ID accumulator and the rotation counter, so re-derive them: a
        // keyfile can then never carry a key that disagrees with its seed.
        wallet.state.identity = IDSeed(p.seed).identity(&p.id_accumulator);
        wallet.rotate_keys();
        // A pending sigil is the one `finalise` signed over this very state:
        // by its key, over its commitment, at its ledger state. The ratchet
        // matches the publication against the sigil, so the sigil has to be
        // the state's own.
        if let Some(pending) = &wallet.pending
            && (pending.pubkey != wallet.state.pubkey
                || pending.msg != wallet.commitment()
                || pending.anchor != wallet.state.ledger_state.digest())
        {
            return Err(WalletError::BadKeyfile);
        }
        Ok(wallet)
    }

    /// Point the state's key material at the current rotation index: the two
    /// consecutive keys the account keeps in flight, and the `(k, R)` that
    /// signs with the first one.
    ///
    /// ```text
    /// pubkey           = key(index)       exposed by the next spend
    /// nullifier_pubkey = key(index + 1)   promoted at the ratchet after
    /// ```
    ///
    /// so a ratchet is a bump of `index` and nothing else: both slots shift
    /// down one, matching the spec's `σ.pubkey = Σ.nullifier`. The key just
    /// spent (`key(index - 1)`) is not carried in the committed state — see
    /// [`Self::last_nullifier`] for how it is recovered. All of it is
    /// derived, never drawn — the account reconstructs whole from
    /// `(seed, id_accumulator, index)`, where the spec draws a fresh key per
    /// finalisation. The signing nonce is not part of the schedule: only the
    /// genesis transition commits one, drawn when it signs (see
    /// [`Self::send`]).
    ///
    /// Called from exactly two places: [`Self::build`], which re-derives what
    /// the index already implies, and [`Self::send`], which bumps it first.
    fn rotate_keys(&mut self) {
        let seed = IDSeed(self.seed);
        self.state.pubkey = self.ephemeral_privkey().derive_pubkey();
        self.state.nullifier_pubkey = seed
            .ephemeral_privkey(&self.id_accumulator, self.index + 1)
            .derive_pubkey();
        // A ratcheted state constrains no nonce, so it commits none. Only the
        // genesis state carries one, drawn at generation and kept in
        // `genesis_nonce`, so re-deriving the schedule restores it too.
        self.state.nullifier_nonce = if self.index == 0 {
            self.genesis_nonce
        } else {
            None
        };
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
    pub fn next_nullifier(&self) -> Nullifier {
        Nullifier::from(self.ephemeral_privkey().derive_pubkey())
    }

    /// The account's anchor ([`AccountState::anchor`]): the root the ledger
    /// had right after the block the current ephemeral key became spendable
    /// in, and the start of its lifetime-uniqueness range. For a genesis key
    /// that is the root the ID bound — per spec
    /// `gen_privkey = H(seed, com(ledger))`, so the key postdates that root
    /// — and for every later key the root the publication proof verified
    /// under at [`Self::ratchet`].
    pub fn anchor(&self) -> StateRoot {
        self.state.anchor
    }

    /// The ledger root the account currently trusts — its `ledgerState`.
    pub fn ledger_state(&self) -> StateRoot {
        self.state.ledger_state
    }

    /// Set the anchored ledger state directly, with no consistency check: a
    /// test fixture for placing a wallet at a known root. Real callers go
    /// through [`Self::try_advance_anchor`].
    #[cfg(test)]
    pub(crate) fn anchor_ledger_state(&mut self, root: StateRoot) {
        self.state.ledger_state = root;
    }

    /// Advance the account's trusted ledger state to `new_root`, but only
    /// if it is a genuine append-only successor of the one held — so an
    /// untrusted server cannot feed the wallet a stale or forged root. Every
    /// wallet holds a real root from birth, the genesis root at the least,
    /// so there is no first root taken on trust: `consistency` must prove
    /// `new_root` extends the held root ([`MmrAccumulator::verify_consistency`])
    /// — the identity proof when the root is unchanged.
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    pub fn try_advance_anchor(
        &mut self,
        new_root: StateRoot,
        consistency: &MmrConsistencyProof,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !MmrAccumulator::verify_consistency(
            &new_root.digest(),
            &self.state.ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        self.state.ledger_state = new_root;
        Ok(())
    }

    /// Credit `amount` to the balance (bootstrap mint — no bridge yet).
    pub fn mint(&mut self, amount: Value) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        self.state.mint(amount).map_err(WalletError::Balance)
    }

    /// Receive a coin addressed to any of this wallet's issued addresses.
    ///
    /// Finds the blind that opens `coin.recipient` as one of *our* addresses and
    /// hands it to [`AccountState::receive`], which re-derives and compares
    /// against the account's own pinned identity. A coin addressed to another
    /// account has no such opening here, whatever the caller knows about that
    /// account — see [`AccountState::receive`].
    ///
    /// Only a finalised coin — one carrying its time — is credited: a sender
    /// must be finalised before its coins can be received, and a coin with
    /// no time is not the form any sender's account holds. A coin is one
    /// payment however it is timed: the state refuses a repeated identifier.
    pub(crate) fn receive(&mut self, coin: &Coin) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !coin.is_finalised() {
            return Err(WalletError::Unfinalised);
        }
        let blind = self
            .blind_for(coin.recipient)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        let absence = received_coin_absence(&self.received_coins, &coin.identifier)
            .ok_or(WalletError::Balance(BalanceError::AlreadyReceived))?;
        self.state
            .receive(coin, &blind, &absence)
            .map_err(WalletError::Balance)?;
        self.received_coins.push(*coin);
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Received,
            amount: coin.amount,
            counterparty: coin.recipient,
            coin: coin.identifier,
            nullifier: None,
            status: Status::Confirmed,
            timestamp: None,
            txid: None,
        });
        Ok(())
    }

    /// The transfer history, oldest first.
    pub fn history(&self) -> &[Transfer] {
        &self.history
    }

    /// Sent payments the account has not ratcheted on yet.
    pub fn unconfirmed_payments(&self) -> impl Iterator<Item = &Transfer> {
        self.history.iter().filter(|t| {
            t.direction == Direction::Sent
                && matches!(t.status, Status::Pending | Status::Published)
        })
    }

    /// Sent payments ratcheted on whose proof has not been handed to a courier.
    pub fn undelivered_payments(&self) -> impl Iterator<Item = &Transfer> {
        self.history
            .iter()
            .filter(|t| t.direction == Direction::Sent && t.status == Status::Confirmed)
    }

    /// Mark sent payment `id` delivered, its proof handed to the courier
    /// once; false unless it is confirmed.
    pub fn mark_delivered(&mut self, id: u64) -> bool {
        if let Some(t) = self
            .history
            .iter_mut()
            .find(|t| t.id == id && t.direction == Direction::Sent && t.status == Status::Confirmed)
        {
            t.status = Status::Delivered;
            true
        } else {
            false
        }
    }

    /// Whether a coin with this identifier has been credited.
    pub fn has_received(&self, identifier: &CoinId) -> bool {
        self.received_coins
            .iter()
            .any(|coin| &coin.identifier == identifier)
    }

    /// The most recent transfer.
    pub fn last_transfer(&self) -> Option<&Transfer> {
        self.history.last()
    }

    /// Stamp the most recent transfer with the platform's clock.
    pub fn stamp_last_transfer(&mut self, timestamp: Option<u64>) {
        if let Some(last) = self.history.last_mut() {
            last.timestamp = timestamp;
        }
    }

    /// Link the most recent transfer to the DA transaction carrying its
    /// sigil.
    pub fn link_last_transfer(&mut self, txid: String) {
        if let Some(last) = self.history.last_mut() {
            last.txid = Some(txid);
        }
    }

    /// Link every payment the sigil `nullifier` exposes finalises to the DA
    /// transaction that carried it.
    pub fn link_publication(&mut self, nullifier: &Nullifier, txid: &str) {
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(*nullifier) {
                t.txid = Some(txid.to_string());
            }
        }
    }

    /// Record that the publisher holds the sigil `nullifier` exposes: every
    /// payment it finalises is published.
    pub fn mark_published(&mut self, nullifier: &Nullifier) {
        self.set_status(nullifier, Status::Published);
    }

    fn set_status(&mut self, nullifier: &Nullifier, status: Status) {
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(*nullifier) {
                t.status = status;
            }
        }
    }

    fn record(&mut self, transfer: Transfer) {
        self.history.push(transfer);
    }

    /// Credit the coin a [`CoinProof`] proves, as the incoming-coin relation
    /// would: the proof verifies, and the coin's time is placed in this
    /// wallet's history by `consistency` in whichever direction the two
    /// roots stand ([`MmrAccumulator::verify_consistency`], hash-only) —
    /// the identity proof when they are the same root. A wallet ahead of the
    /// coin's time keeps its ledger state; one behind it moves onto the
    /// coin's time, the same ledger-state advance any other move makes.
    ///
    /// Whether the proof's anchors are roots the validator signed is the
    /// caller's check, made before this
    /// ([`AccountValidityProof::anchor_is_attested`](glass_core::relations::state_transition::AccountValidityProof::anchor_is_attested)).
    pub fn receive_proof(
        &mut self,
        proof: &CoinProof,
        consistency: &MmrConsistencyProof,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !proof.verify() {
            return Err(WalletError::CoinProofRejected);
        }
        let placed = self
            .placed_ledger_state(proof.time(), consistency)
            .ok_or(WalletError::UnchainableRoot)?;
        self.receive(&proof.credited())?;
        self.state.ledger_state = placed;
        Ok(())
    }

    /// Where the ledger state ends once a coin timed at `time` is placed in
    /// this wallet's history by `consistency` — the incoming-coin relation's
    /// tie, in the same three cases: the held root stands when it is `time`
    /// (the identity proof) or extends it; `time` is adopted when it extends
    /// the held root; and `None` when neither direction chains.
    fn placed_ledger_state(
        &self,
        time: StateRoot,
        consistency: &MmrConsistencyProof,
    ) -> Option<StateRoot> {
        let held = self.state.ledger_state;
        if MmrAccumulator::verify_consistency(&held.digest(), &time.digest(), consistency) {
            return Some(held);
        }
        if MmrAccumulator::verify_consistency(&time.digest(), &held.digest(), consistency) {
            return Some(time);
        }
        None
    }

    /// The sigil awaiting its ratchet — the one that publishes the state as
    /// it stands — or `None` when nothing is pending.
    pub fn pending_sigil(&self) -> Option<&Sigil> {
        self.pending.as_ref()
    }

    /// The pending sigil as a [`Transaction`] to submit again: what a retry
    /// after a failed submission sends, so the state is never signed twice.
    pub fn pending_transaction(&self) -> Option<Transaction> {
        self.pending.map(|sigil| Transaction::new(sigil, TxProof))
    }

    /// Drop a pending sigil that can never land, so the state can be signed
    /// afresh. `exclusion` must prove, against `validator`'s signed root,
    /// that the sigil's nullifier has not been published since the sigil's
    /// own anchor — the sigil did not land — and that at least the
    /// protocol's `A` blocks have since, so no block will ever accept it:
    /// the same rule ingest applies, read off the range's two ends.
    ///
    /// At genesis the nonce is redrawn: the dead sigil's signature under it
    /// is public, so the state must commit a different one before it is
    /// signed again, and it may, since the dead sigil's commitment was
    /// accepted nowhere. Every later state signs with a message-derived
    /// nonce and needs nothing.
    pub fn abandon_dead_finalisation(
        &mut self,
        validator: &XOnlyPublicKey,
        exclusion: &RangeNonInclusionResponse,
        window_blocks: u32,
    ) -> Result<(), WalletError> {
        let Some(sigil) = self.pending else {
            return Err(WalletError::NothingToRatchet);
        };
        let anchor = StateRoot(sigil.anchor);
        if !exclusion.verify(validator, &sigil.nullifier(), &anchor, window_blocks) {
            return Err(WalletError::ExclusionRejected);
        }
        // Leaves appended since the sigil's anchor: the tip's ordinal past
        // the anchor block's. Ingest takes an anchor within the last `A`
        // roots.
        let tip = exclusion
            .range
            .tip_ordinal()
            .expect("a verified range has tiles");
        let since_anchor = tip - exclusion.range.anchor_block.ordinal;
        if since_anchor < u64::from(glass_core::parameters::A) {
            return Err(WalletError::FinalisationLive);
        }
        self.pending = None;
        if self.index == 0 {
            let nonce = random_nonce(&mut rand::make_rng());
            self.genesis_nonce = Some(nonce);
            self.state.nullifier_nonce = Some(nonce);
        }
        // The dead sigil finalised nothing: its payments await the next one,
        // which the same key signs.
        self.set_status(&sigil.nullifier(), Status::Pending);
        Ok(())
    }

    /// Whether a finalisation is still awaiting its ratchet
    /// ([`Self::ratchet`]).
    pub fn ratchet_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Spend `amount` to `recipient`: the spec's *update outgoing coin
    /// accumulator*. Debits the balance, adds the coin to `sentCoins`, and
    /// returns it for the recipient. Nothing is signed and no key moves —
    /// any number of these accumulate on the current state until
    /// [`Self::finalise`] publishes them together.
    ///
    /// Refused while a ratchet is pending: the state a published sigil
    /// commits to is fixed until that sigil is ratcheted on, and a coin
    /// added now would belong to no state the relations could reach.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let coin = self
            .state
            .send(recipient, amount)
            .map_err(WalletError::Balance)?;
        self.sent_coins.push(coin);
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Sent,
            amount,
            counterparty: recipient,
            coin: coin.identifier,
            // The key that will finalise it: stable until the ratchet.
            nullifier: Some(self.next_nullifier()),
            status: Status::Pending,
            timestamp: None,
            txid: None,
        });
        Ok(coin)
    }

    /// Finalise the current state: sign the sigil that publishes it — every
    /// coin sent since the last ratchet included — and return the
    /// [`Transaction`] to submit. The key does not move here; the ratchet
    /// on the sigil's publication rotates it ([`Self::ratchet`]). With no
    /// coins pending this finalises the state as it stands, which is legal:
    /// an account may re-finalise itself at any time.
    ///
    /// Refused while an earlier finalisation awaits its ratchet: the next
    /// state's anchor is the root that publication lands in, unknown until
    /// then, so a second sigil could not be signed over any valid state.
    pub fn finalise(&mut self) -> Result<Transaction, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        // Whatever nonce this state commits to is what signs it: `Some` for
        // the genesis transition, drawn at generation, and `None` for every
        // later one, which constrains no nonce and signs with BIP340's own.
        let committed_nonce = self.state.nullifier_nonce;
        // The sigil signs Σ — the state being finalised, coins already in
        // `sentCoins` — with Σ's own key (`ξ = (Σ.pubkey, cm(Σ), sig,
        // anchor)`); that commitment is what `k + e·x = s` hashes into its
        // challenge and what
        // [`check_advance`](glass_core::relations::state_transition) opens.
        let commitment = self.commitment();
        let anchor = self.state.ledger_state.digest();
        let sigil = match committed_nonce {
            // First transition: the proof ties the *derived* genesis scalar
            // `H(id)` to the point published on-chain, and does it as
            // `k + e·x = s` to keep curve arithmetic out of the circuit. That
            // binds only because `k` was fixed before `e` could be known —
            // at generation, and committed by the state being signed.
            Some(k) => {
                self.ephemeral_privkey()
                    .sign_account_state_with_nonce(&commitment, anchor, &k)
            }
            // Every later transition carries its key forward as a *point*
            // (`pubkey = prev nullifier`), so it needs no scalar-to-point tie
            // and constrains no nonce. BIP340's own nonce derives from the
            // message, which cannot repeat across two different states — the
            // reuse hazard a committed nonce carries simply does not arise.
            None => self
                .ephemeral_privkey()
                .sign_account_state(&commitment, anchor),
        };
        self.pending = Some(sigil);
        Ok(Transaction::new(sigil, TxProof))
    }

    /// Ratchet on the publication of the pending finalisation: the spec's
    /// *Ratchet* (the *Initialise*, for a first publication). The account is
    /// finalised in `publication`'s own ledger state, so
    /// [`AccountState::anchor`] and [`AccountState::ledger_state`] both move
    /// there, every pending sent coin takes that root as its time, and the
    /// key schedule shifts down one slot — the key the sigil exposed is
    /// spent, and the one it committed as upcoming becomes the account's.
    ///
    /// `publication` is verified here against `validator`
    /// ([`InclusionResponse::verify`]): the signature over its root, and the
    /// sigil's block as that root's newest leaf; and that it is the pending
    /// sigil — its nullifier and its commitment — is checked too.
    /// `consistency` must prove the publication's root an append-only
    /// extension of the ledger state this wallet holds.
    ///
    /// Returns the coins as they now sit in `finalisedOutgoingCoins` — times
    /// set. Those, not the unfinalised ones [`Self::send`] hands back, are
    /// what a coin proof opens and therefore what a payee is given: a coin is
    /// only transferable once the account that sent it has been ratcheted on
    /// its publication.
    pub fn ratchet(
        &mut self,
        publication: &InclusionResponse,
        validator: &XOnlyPublicKey,
        consistency: &MmrConsistencyProof,
    ) -> Result<Vec<Coin>, WalletError> {
        // A sigil ratchets the account exactly once. Ratcheting again on the
        // same publication would rotate the keys a second time and re-time
        // nothing, so it is refused outright.
        if self.ratcheted.contains(&publication.nullifier) {
            return Err(WalletError::AlreadyRatcheted);
        }
        let Some(pending) = self.pending.as_ref() else {
            return Err(WalletError::NothingToRatchet);
        };
        // The publication must be of the pending sigil itself — its key,
        // its commitment and its signature, as the relations'
        // `check_publication` matches them — not merely a transition under
        // the same key, which a node could serve once the nullifier has aged
        // out of the window.
        let nullifier = self.next_nullifier();
        if !publication.verify(validator, &nullifier) {
            return Err(WalletError::PublicationRejected);
        }
        if publication.commitment != pending.msg || publication.signature != pending.sig {
            return Err(WalletError::NotOurPublication);
        }
        let published_at = publication.signed_root.root;
        // The ratchet relation moves `ledgerState` onto the publication root
        // by an append-only advance from what the account held; so does the
        // wallet.
        if !MmrAccumulator::verify_consistency(
            &published_at.digest(),
            &self.state.ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        // The account anchors at the root right after the sigil's block — the
        // publication proof verifies the block as that root's newest leaf
        // (`InclusionResponse::verify`) — which is where the key rotated in
        // became spendable.
        self.pending = None;
        self.ratcheted.push(nullifier);
        self.index += 1;
        self.rotate_keys();
        self.state.initialised = true;
        self.state.anchor = published_at;
        self.state.ledger_state = published_at;
        // Every coin sent so far is finalised by this publication: `send` is
        // refused while a ratchet is pending, so the list is exactly what
        // the sigil committed to, and the watermark moves to its end.
        let first = self.state.finalised_index as usize;
        self.state.finalised_index = self.sent_coins.len() as u64;
        let finalised: Vec<Coin> = self.sent_coins[first..]
            .iter()
            .map(|coin| coin.anchored(published_at))
            .collect();
        self.set_status(&nullifier, Status::Confirmed);
        Ok(finalised)
    }

    /// The index in the sent coins of the coin `code` names, if this account
    /// has finalised it: sent, published in a sigil, and ratcheted on
    /// ([`Self::ratchet`]). `None` for a coin never sent by this account or
    /// still pending.
    fn finalised_coin_index(&self, code: &CoinCode) -> Option<usize> {
        self.sent_coins[..self.state.finalised_index as usize]
            .iter()
            .position(|c| c.identifier == code.identifier)
    }

    /// The coins this account has received, in order.
    pub fn received_coins(&self) -> &[Coin] {
        &self.received_coins
    }

    /// Every coin this account has sent, in order; those below the state's
    /// finalised index are finalised.
    pub fn sent_coins(&self) -> &[Coin] {
        &self.sent_coins
    }

    /// The sent coins this account has finalised, timed at its anchor: the
    /// form a coin proof hands over and a receiver credits.
    pub fn finalised_coins(&self) -> impl Iterator<Item = Coin> + '_ {
        self.sent_coins[..self.state.finalised_index as usize]
            .iter()
            .map(|coin| coin.anchored(self.state.anchor))
    }

    /// The coin `code` names as this account hands it over — timed at the
    /// account's current anchor — or `None` for a coin not among its
    /// finalised sent coins: never sent by it, or its publication not yet
    /// ratcheted on ([`Self::ratchet`]).
    pub fn finalised_coin(&self, code: &CoinCode) -> Option<Coin> {
        self.finalised_coin_index(code)
            .map(|index| self.sent_coins[index].anchored(self.state.anchor))
    }

    /// The keys this account has ratcheted on, oldest first — the
    /// nullifiers its published sigils exposed.
    pub fn ratcheted(&self) -> &[Nullifier] {
        &self.ratcheted
    }

    /// The spec's coin proof for a coin this account has sent and finalised:
    /// the coin as it sits in the sent coins, its opening there, and this
    /// account's validity proof at its current anchor, sent root and
    /// finalised index. What the payee is given, and what `receive`
    /// verifies; the anchor is the coin's time, so nothing is fetched.
    ///
    /// The opening is made against the current sent root, from the list the
    /// wallet holds, so a proof issued now is good under the root the
    /// validity proof carries now.
    ///
    /// The relation named is the one that last finalised this account: its
    /// initialising publication if it has been finalised once, a ratchet
    /// after that.
    pub fn coin_proof(&self, code: &CoinCode) -> Result<CoinProof, WalletError> {
        use glass_core::relations::state_transition::{
            AccountValidityProof, RelationProof, initialise::InitialiseProof, ratchet::RatchetProof,
        };
        let index = self
            .finalised_coin_index(code)
            .ok_or(WalletError::NotFinalised)?;
        let opening = sent_coin_opening(&self.sent_coins, index).expect("the coin is in the list");
        // The first sigil to finalise the account is its initialising
        // publication; every later one is a ratchet.
        let relation = match self.ratcheted.len() {
            1 => RelationProof::Initialise(InitialiseProof),
            _ => RelationProof::Ratchet(RatchetProof),
        };
        Ok(CoinProof {
            // The coin as this account recorded it, not as the code restates
            // it: the proof carries the sender's own terms.
            coin: self.sent_coins[index],
            index: index as u64,
            opening,
            account: AccountValidityProof {
                relation,
                anchor: self.state.anchor,
                sent_root: self.state.sent_root(),
                finalised_index: self.state.finalised_index,
            },
        })
    }

    /// Check a [`RangeNonInclusionResponse`] proves the wallet's *next*
    /// nullifier unspent from the account's own anchor
    /// ([`AccountState::anchor`]) up to the response's signed root.
    ///
    /// The anchor is the wallet's own, located by the proof's opening of its
    /// newest block, so a response covering a shorter range than the key's
    /// history fails the check.
    pub fn verify_lifetime_uniqueness(
        &self,
        response: &RangeNonInclusionResponse,
        validator: &XOnlyPublicKey,
        window_blocks: u32,
    ) -> Result<(), WalletError> {
        response
            .verify(
                validator,
                &self.next_nullifier(),
                &self.state.anchor,
                window_blocks,
            )
            .then_some(())
            .ok_or(WalletError::NotLifetimeUnique)
    }

    /// The nullifier of the last published sigil, if any — what a `ratchet`
    /// looks for on the ledger. While a finalisation is pending that is the
    /// current key, which the sigil exposed; after the ratchet it is the key
    /// just rotated out. `None` for an account that has published nothing.
    pub fn last_nullifier(&self) -> Option<Nullifier> {
        if self.ratchet_pending() {
            return Some(self.next_nullifier());
        }
        self.index.checked_sub(1).map(|prev| {
            Nullifier::from(
                IDSeed(self.seed)
                    .ephemeral_privkey(&self.id_accumulator, prev)
                    .derive_pubkey(),
            )
        })
    }

    /// Commitment to the current account state, signed by the sigil.
    fn commitment(&self) -> AccountStateCommitment {
        self.state.commit(self.state_blind)
    }

    /// Serialise for keyfile storage.
    pub fn to_keyfile(&self) -> Vec<u8> {
        let persisted = Persisted {
            format: KEYFILE_FORMAT,
            seed: self.seed,
            index: self.index,
            state_blind: self.state_blind,
            state: self.state.clone(),
            ratcheted: self.ratcheted.clone(),
            id_accumulator: self.id_accumulator,
            addresses_issued: self.addresses_issued,
            genesis_nonce: self.genesis_nonce,
            pending: self.pending,
            entropy: self.entropy,
            history: self.history.clone(),
            received_coins: self.received_coins.clone(),
            sent_coins: self.sent_coins.clone(),
        };
        bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("wallet serialises")
    }

    /// Parse a wallet from its keyfile bytes.
    pub fn from_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        glass_core::wire::decode_exact::<Persisted>(bytes)
            .filter(|p| p.format == KEYFILE_FORMAT)
            .ok_or(WalletError::BadKeyfile)
            .and_then(Self::build)
    }
}

/// A coin code: a sent coin as a single copy-pasteable string (hex of the
/// bincode encoding) — identifier, payee and amount. It is the *sender's*
/// handle on the coin, the input to [`Wallet::coin_proof`] once the payment
/// is ratcheted on; a receiver credits nothing from it, since it carries no
/// time and no proof. The proof carries the coin as the sender recorded it,
/// so a code with restated terms yields a proof of the real ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinCode {
    pub identifier: [u8; 32],
    /// The address the coin is payable to — the sender's real payee.
    pub recipient: [u8; 32],
    pub amount: u64,
}

impl CoinCode {
    /// The code for `coin`.
    pub fn new(coin: &Coin) -> Self {
        Self {
            identifier: coin.identifier,
            recipient: coin.recipient.to_bytes(),
            amount: coin.amount.0,
        }
    }

    /// The [`Coin`] this code names, as the sender addressed it, untimed.
    pub fn coin(&self) -> Coin {
        Coin {
            identifier: self.identifier,
            recipient: Address(self.recipient),
            amount: Value(self.amount),
            // A coin code carries no time: the receiver learns it from the
            // coin proof (`CoinProof::coin`).
            anchor: glass_core::ledger::StateRoot::empty(),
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

pub use glass_core::relations::coin::CoinProof;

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
    /// A coin proof that decoded but does not verify
    /// ([`CoinProof::verify`]).
    CoinProofRejected,
    /// A publication proof that does not verify under the pinned validator,
    /// or is not for this wallet's nullifier ([`InclusionResponse::verify`]).
    PublicationRejected,
    /// An exclusion proof for the pending sigil's nullifier that does not
    /// verify from the sigil's anchor to the signed root — the sigil may
    /// have landed ([`Wallet::abandon_dead_finalisation`]).
    ExclusionRejected,
    /// The pending sigil's anchor is still among the last `A` roots, so it
    /// can still land: resend it rather than abandon it.
    FinalisationLive,
    /// A new ledger root could not be proven to extend the wallet's trusted
    /// anchor (stale, forged, or missing consistency proof).
    UnchainableRoot,
    /// A range proof did not show the next nullifier unspent over the whole
    /// lifetime of the current key.
    NotLifetimeUnique,
    /// [`Wallet::ratchet`] with no finalisation pending.
    NothingToRatchet,
    /// A publication proof for some other account's nullifier.
    NotOurPublication,
    /// [`Wallet::ratchet`] with a publication already ratcheted on.
    AlreadyRatcheted,
    /// [`Wallet::send`] or [`Wallet::finalise`] while a finalisation is
    /// still awaiting its ratchet ([`Wallet::ratchet`]).
    PublicationPending,
    /// [`Wallet::coin_proof`] for a coin not among this account's finalised
    /// sent coins — never sent by it, or its publication not yet ratcheted on.
    NotFinalised,
    /// A coin carrying no time was offered for receipt: its sender has not
    /// finalised it.
    Unfinalised,
    /// [`Wallet::receive_proof`]: the coin itself was refused.
    Balance(BalanceError),
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::BadKeyfile => write!(f, "keyfile is not a valid wallet"),
            WalletError::BadCoinCode => write!(f, "not a valid coin code"),
            WalletError::BadCoinProof => write!(f, "not a valid coin proof"),
            WalletError::CoinProofRejected => write!(f, "coin proof does not verify"),
            WalletError::PublicationRejected => {
                write!(
                    f,
                    "publication proof does not verify under the pinned validator"
                )
            }
            WalletError::ExclusionRejected => write!(
                f,
                "the pending sigil's nullifier is not shown unpublished since its anchor — it may \
                 have landed; run `ratchet`"
            ),
            WalletError::FinalisationLive => {
                write!(
                    f,
                    "the pending sigil can still land; resend it rather than re-sign"
                )
            }
            WalletError::NothingToRatchet => {
                write!(f, "this wallet has no finalisation awaiting its ratchet")
            }
            WalletError::NotOurPublication => {
                write!(
                    f,
                    "publication proof is not for this wallet's pending sigil"
                )
            }
            WalletError::AlreadyRatcheted => {
                write!(f, "this publication has already been ratcheted on")
            }
            WalletError::PublicationPending => write!(
                f,
                "a published transition is awaiting its ratchet — run `ratchet` first"
            ),
            WalletError::Unfinalised => write!(f, "coin has not been finalised by its sender"),
            WalletError::Balance(e) => write!(f, "{e}"),
            WalletError::NotFinalised => write!(
                f,
                "coin is not among this wallet's finalised payments — not sent by it, or its \
                 publication not yet ratcheted on"
            ),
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
    use glass_core::hash::ZERO_DIGEST;
    use glass_core::relations::exclusion::ExclusionEvidence;

    fn wallet(secret: u8) -> Wallet {
        build_at([secret; 32], secret as u128, StateRoot::genesis().digest())
    }

    /// `coin` as its sender would hand it over once finalised: timed at some
    /// root. Tests of the receiving checks other than the ledger tie need only
    /// *a* time, since `receive` does not place it.
    fn timed(coin: Coin) -> Coin {
        coin.anchored(StateRoot([0xcc; 32]))
    }

    /// One payment on its own sigil: `send` then `finalise`.
    fn pay(w: &mut Wallet, to: Address, amount: Value) -> (Coin, Transaction) {
        let coin = w.send(to, amount).unwrap();
        (coin, w.finalise().unwrap())
    }

    /// Land `tx` on `archive` in block `height` and ratchet on it — the
    /// CLI's `ratchet` — so the wallet can publish again.
    fn land(
        w: &mut Wallet,
        archive: &mut glass_core::archive::Archive,
        height: u32,
        tx: &Transaction,
    ) -> InclusionResponse {
        archive.ingest_block(height, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        w.ratchet(
            &publication,
            &archive.validator_pubkey(),
            &chain(archive, w, &publication),
        )
        .unwrap();
        publication
    }

    /// The consistency proof [`Wallet::ratchet`] needs to move `w` onto
    /// `publication`'s root: the archive's proof over the gap — a real one,
    /// since the sigil's anchor is a root before its block.
    fn chain(
        archive: &glass_core::archive::Archive,
        w: &Wallet,
        publication: &InclusionResponse,
    ) -> MmrConsistencyProof {
        archive
            .root_consistency_between(&w.ledger_state(), &publication.signed_root.root)
            .unwrap()
            .proof
    }

    fn test_archive() -> glass_core::archive::Archive {
        glass_core::archive::Archive::new(8, glass_core::testing::validator_key(5))
    }

    /// A genesis wallet on `seed`, bound to `accumulator`. `build` re-derives
    /// the state's identity and key material, so this passes the genesis state
    /// through the same construction [`Wallet::generate_at`] uses.
    fn build_at(seed: [u8; 32], state_blind: u128, accumulator: Digest) -> Wallet {
        let nonce = random_nonce(&mut rand::make_rng());
        Wallet::build(Persisted {
            format: KEYFILE_FORMAT,
            seed,
            index: 0,
            state_blind,
            state: AccountState::genesis(
                nonce,
                IDSeed(seed).identity(&accumulator),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 0)
                    .derive_pubkey(),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 1)
                    .derive_pubkey(),
                StateRoot(accumulator),
            ),
            id_accumulator: accumulator,
            ratcheted: Vec::new(),
            addresses_issued: 1,
            genesis_nonce: Some(nonce),
            pending: None,
            entropy: None,
            history: Vec::new(),
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn keyfile_round_trips_with_history_and_mnemonic() {
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate(&mut rng);
        let words = w.mnemonic().expect("generated from a mnemonic");
        assert_eq!(words.word_count(), 12);
        w.mint(Value(5)).unwrap();
        let to = Wallet::generate(&mut rng).address();
        let coin = w.send(to, Value(2)).unwrap();
        w.stamp_last_transfer(Some(1_700_000_000));
        let sent = w.history()[0].clone();
        assert_eq!(sent.direction, Direction::Sent);
        assert_eq!(sent.status, Status::Pending);
        assert_eq!(sent.nullifier, Some(w.next_nullifier()));
        assert_eq!(sent.coin_code(), CoinCode::new(&coin));
        assert_eq!(sent.timestamp, Some(1_700_000_000));
        // A second payment before the finalisation shares its sigil.
        w.send(to, Value(1)).unwrap();
        assert_eq!(w.history()[1].nullifier, sent.nullifier);
        let tx = w.finalise().unwrap();
        assert_eq!(Some(tx.sigil.nullifier()), sent.nullifier);
        w.mark_published(&tx.sigil.nullifier());
        assert!(w.history().iter().all(|t| t.status == Status::Published));
        assert_eq!(w.unconfirmed_payments().count(), 2);

        let back = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(back, w);
        assert_eq!(back.mnemonic(), Some(words.clone()));

        // The same words at the same root re-derive the same keys.
        let again = Wallet::from_mnemonic(&mut rng, &words, StateRoot::genesis());
        assert_eq!(again.identity(), w.identity());
        assert_eq!(again.address(), w.address());
    }

    #[test]
    fn the_ratchet_confirms_every_payment_the_sigil_finalised() {
        let mut archive = test_archive();
        let mut w = wallet(1);
        w.mint(Value(5)).unwrap();
        let to = wallet(2).address();
        w.send(to, Value(2)).unwrap();
        w.send(to, Value(1)).unwrap();
        let tx = w.finalise().unwrap();
        land(&mut w, &mut archive, 0, &tx);
        assert!(w.history().iter().all(|t| t.status == Status::Confirmed));
        assert_eq!(w.unconfirmed_payments().count(), 0);
        // A received coin is recorded confirmed, with no nullifier.
        let mut r = wallet(2);
        let coin = w.send(r.address(), Value(1)).unwrap();
        r.receive(&timed(coin)).unwrap();
        let got = r.last_transfer().unwrap();
        assert_eq!(got.direction, Direction::Received);
        assert_eq!(got.status, Status::Confirmed);
        assert_eq!(got.nullifier, None);
        assert_eq!(got.amount, Value(1));
    }

    #[test]
    fn an_old_format_keyfile_is_refused() {
        let w = wallet(1);
        let mut bytes = w.to_keyfile();
        // The format is the leading field.
        bytes[0] ^= 1;
        assert_eq!(Wallet::from_keyfile(&bytes), Err(WalletError::BadKeyfile));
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

        let mut archive = test_archive();
        let (coin_a, tx_a) = pay(&mut alice, bob.address(), Value(3));
        // A second publication waits for the first to be confirmed.
        assert_eq!(
            alice.send(bob.address(), Value(2)),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(alice.finalise(), Err(WalletError::PublicationPending));
        land(&mut alice, &mut archive, 1, &tx_a);
        let (_, tx_b) = pay(&mut alice, bob.address(), Value(2));
        // Each publication nullifies a fresh key.
        assert_ne!(tx_a.sigil.nullifier(), tx_b.sigil.nullifier());

        // The recipient can receive the coin once it carries a time — an
        // unfinalised coin is refused.
        assert_eq!(bob.receive(&coin_a), Err(WalletError::Unfinalised));
        bob.receive(&timed(coin_a)).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(alice.balance(), Value(5));
    }

    /// A finalisation keeps the sigil it signed: a retry resends exactly that
    /// message, nothing else can be signed meanwhile, and the stored sigil
    /// survives the keyfile — so no two messages are ever signed under the
    /// genesis nonce.
    #[test]
    fn a_pending_finalisation_is_resent_unchanged() {
        let mut w = wallet(21);
        w.mint(Value(5)).unwrap();
        let (_, tx) = pay(&mut w, wallet(22).address(), Value(1));

        assert_eq!(w.pending_sigil().copied(), Some(tx.sigil));
        assert_eq!(w.pending_transaction(), Some(tx.clone()));
        assert_eq!(w.finalise(), Err(WalletError::PublicationPending));
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile())
                .unwrap()
                .pending_transaction(),
            Some(tx)
        );
    }

    /// A pending sigil is abandoned only once it is provably dead: its
    /// nullifier unpublished since its anchor, and the anchor `A` or more
    /// blocks behind the signed tip, so no block will take it. Until then it
    /// is live and must be resent; once abandoned, the genesis nonce is
    /// redrawn and a fresh sigil commits a different state.
    #[test]
    fn a_dead_finalisation_is_abandoned_with_a_fresh_nonce() {
        use glass_core::parameters::A;
        use glass_core::testing::{bundle, sigil};

        let mut vrpc = glass_core::testing::range_vrpc();
        let vpub = vrpc.validator_pubkey();
        let window = glass_core::parameters::B;
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        w.mint(Value(5)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        let nullifier = tx.sigil.nullifier();
        assert_eq!(tx.sigil.anchor, root1.digest());
        let nonce_before = w.state.nullifier_nonce;

        // One block on: unpublished, but still fresh — live.
        let mut anchor = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        let filler = |i: u128, anchor: StateRoot| {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&(1_000_000 + i).to_le_bytes());
            IDSeed(bytes)
                .genesis_privkey(&ZERO_DIGEST)
                .sign_account_state(&AccountStateCommitment::dummy(i), anchor.digest())
        };
        vrpc.ingest_block(2, [bundle(&[filler(2, anchor)])]);
        let range = vrpc.range_non_inclusion(nullifier, &root1).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&vpub, &range, window),
            Err(WalletError::FinalisationLive)
        );
        assert!(w.ratchet_pending());

        // `A` blocks past the anchor: dead.
        for i in 3..=u128::from(A) + 1 {
            anchor = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let range = vrpc.range_non_inclusion(nullifier, &root1).unwrap();
        // A range for someone else's nullifier, or one that stops short,
        // proves nothing about this sigil.
        let other = vrpc
            .range_non_inclusion(sigil(9).nullifier(), &root1)
            .unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&vpub, &other, window),
            Err(WalletError::ExclusionRejected)
        );
        w.abandon_dead_finalisation(&vpub, &range, window).unwrap();
        assert!(!w.ratchet_pending());
        assert_ne!(w.state.nullifier_nonce, nonce_before);
        assert_eq!(w.genesis_nonce, w.state.nullifier_nonce);
        // The coins are still pending, and the fresh sigil commits a
        // different message under the new nonce.
        assert_eq!(w.sent_coins().len(), 1);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        w.try_advance_anchor(
            tip,
            &vrpc.root_consistency_between(&root1, &tip).unwrap().proof,
        )
        .unwrap();
        let fresh = w.finalise().unwrap();
        assert_ne!(fresh.sigil.msg, tx.sigil.msg);
        assert_eq!(fresh.sigil.nullifier(), nullifier);
        assert_eq!(fresh.sigil.anchor, tip.digest());

        // A sigil that did land is never abandoned: its nullifier is in the
        // range, so the exclusion does not verify.
        vrpc.ingest_block(A + 2, [bundle(&[fresh.sigil])]);
        for i in u128::from(A) + 3..=2 * u128::from(A) + 2 {
            anchor = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let landed = vrpc.range_non_inclusion(nullifier, &tip).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&vpub, &landed, window),
            Err(WalletError::ExclusionRejected)
        );
    }

    /// A wallet driven through every relation in the chain, in the order a
    /// real account meets them: genesis, an incoming coin, an outgoing coin,
    /// the initialising publication, a ledger-state advance, a second
    /// outgoing coin, and the ratchet that finalises it.
    ///
    /// Each step feeds the relation the wallet's *own* state, sigil and coins,
    /// and each relation's output account is what the next one consumes — so
    /// the chain only closes if the wallet computes, at every step, exactly
    /// the state the relations would accept. The final assertion is that the
    /// account the chain produces equals the wallet's own.
    ///
    /// The states are the wallet's own throughout — snapshots taken as it
    /// moves — with one reconstruction: the state a sigil commits to is
    /// rebuilt by replaying `AccountState::send` on the snapshot before it,
    /// checked to yield the same coins, and checked against the Σ the wallet
    /// itself kept for the ratchet. The first publication carries two coins, the spec's
    /// shape: several outgoing-coin transitions on one state, then one
    /// ratchet that finalises them all.
    #[test]
    fn a_wallet_satisfies_the_whole_relation_chain() {
        use glass_core::relations::state_transition::{
            genesis::genesis, incoming_coin::update_incoming_coin_accumulator,
            initialise::initialise, outgoing_coin::update_outgoing_coin_accumulator,
            ratchet::ratchet, update_ledger_state::update_ledger_state,
        };
        use glass_core::resource::id::{ID, IDSeed};

        let mut vrpc = glass_core::testing::range_vrpc();
        let filler = |n: u128| glass_core::testing::bundle(&[glass_core::testing::sigil(n)]);
        let root_now =
            |v: &glass_core::vrpc::FullVrpc| v.non_inclusion(Nullifier::RESERVED).signed_root.root;

        vrpc.ingest_block(1, [filler(9_000_001)]);
        let root1 = root_now(&vrpc);

        let mut w = wallet(11);
        let id = ID {
            randomness: IDSeed(w.seed),
            ledger_accumulator: w.id_accumulator,
        };
        let blind = w.state_blind;
        let genesis_state = w.state.clone();

        // --- an incoming coin ------------------------------------------
        let address_blind = IDSeed(w.seed).address_blind(0);
        // The sender's only sent coin, finalised; its validity proof is
        // anchored at root 1, the root the wallet will adopt as the coin's
        // time.
        let sent = Coin {
            identifier: [7u8; 32],
            recipient: w.address(),
            amount: Value(10),
            anchor: StateRoot::empty(),
        };
        use glass_core::ledger::accumulator::Accumulator;
        let mut senders_coins = glass_core::ledger::mmr::MmrAccumulator::new();
        senders_coins.append(sent.outgoing_leaf());
        let coin_proof = glass_core::relations::coin::CoinProof {
            coin: sent,
            index: 0,
            opening: senders_coins.inclusion_proof_as_of(0, 1).unwrap(),
            account: glass_core::relations::state_transition::AccountValidityProof {
                relation: glass_core::relations::state_transition::RelationProof::Ratchet(
                    glass_core::relations::state_transition::ratchet::RatchetProof,
                ),
                anchor: root1,
                sent_root: glass_core::claim::coin::CoinAccumulatorRoot(senders_coins.get_root()),
                finalised_index: 1,
            },
        };
        let incoming = coin_proof.credited();
        w.receive(&incoming).unwrap();
        // The coin's root is where the relation moves the ledger state, by
        // consistency from the genesis root; the wallet makes the same move.
        let genesis_to_root1 = vrpc
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .expect("a real gap from genesis");
        w.try_advance_anchor(root1, &genesis_to_root1.proof)
            .unwrap();
        let received_state = w.state.clone();

        // --- two spends, one publication --------------------------------
        let payee = wallet(12).address();
        let sent = w.send(payee, Value(4)).unwrap();
        let sent_state = {
            let mut s = received_state.clone();
            assert_eq!(s.send(payee, Value(4)).unwrap(), sent);
            s
        };
        let sent_more = w.send(payee, Value(1)).unwrap();
        let sent_more_state = {
            let mut s = sent_state.clone();
            assert_eq!(s.send(payee, Value(1)).unwrap(), sent_more);
            s
        };
        assert!(!w.ratchet_pending());
        let first_tx = w.finalise().unwrap();
        let first_sigil = first_tx.sigil;
        assert_eq!(first_sigil.msg, sent_more_state.commit(blind));
        // The wallet keeps Σ itself for the relation that will finalise it.
        assert!(w.ratchet_pending());
        assert_eq!(w.state, sent_more_state);

        // --- publish it ------------------------------------------------
        let first_exclusion = vrpc
            .range_non_inclusion(
                Nullifier::from(sent_more_state.pubkey),
                &sent_more_state.anchor,
            )
            .expect("a real range within retention");
        vrpc.ingest_block(2, [glass_core::testing::bundle(&[first_sigil])]);
        let first_publication = vrpc
            .inclusion(first_sigil.nullifier())
            .expect("the wallet's sigil was ingested");
        let first_consistency = vrpc
            .root_consistency_between(&root1, &first_publication.signed_root.root)
            .expect("a real gap");
        let first_publication_root = first_publication.signed_root.root;
        // `finalise` hands back the coins with their times set — what a payee
        // is given. The relation is finalising them, so it takes them as they
        // still sit in `sentCoins`, unanchored.
        let handed_over = w
            .ratchet(
                &first_publication,
                &vrpc.validator_pubkey(),
                &first_consistency.proof,
            )
            .unwrap();
        assert_eq!(
            handed_over,
            vec![
                sent.anchored(first_publication_root),
                sent_more.anchored(first_publication_root)
            ]
        );
        let initialised_state = w.state.clone();

        // --- relations 0, 4, 5, 1 --------------------------------------
        let absence = received_coin_absence(&[], &incoming.identifier).expect("not yet received");
        let account = genesis(id, genesis_state);
        let account = update_incoming_coin_accumulator(
            account,
            received_state,
            coin_proof,
            address_blind,
            absence,
            genesis_to_root1,
        );
        let account = update_outgoing_coin_accumulator(account, sent_state, sent);
        let account = update_outgoing_coin_accumulator(account, sent_more_state, sent_more);
        let account = initialise(
            id,
            account,
            initialised_state.clone(),
            blind,
            first_sigil,
            ExclusionEvidence {
                range: first_exclusion,
                chain: first_consistency.proof.clone(),
            },
            first_publication,
            first_consistency,
            glass_core::parameters::B,
        );
        assert_eq!(account.state, w.state);

        // --- relation 2: a ledger-state advance -------------------------
        vrpc.ingest_block(3, [filler(9_000_003)]);
        let root3 = root_now(&vrpc);
        let advance = vrpc
            .root_consistency_between(&w.ledger_state(), &root3)
            .expect("a real gap");
        w.try_advance_anchor(root3, &advance.proof).unwrap();
        let advanced_state = w.state.clone();
        let account = update_ledger_state(account, advanced_state, advance);
        assert_eq!(account.state, w.state);

        // --- relations 5 and 3: a second spend, ratcheted ---------------
        let (sent_again, second_tx) = pay(&mut w, payee, Value(3));
        let second_sigil = second_tx.sigil;
        let sent_again_state = {
            let mut s = account.state.clone();
            assert_eq!(s.send(payee, Value(3)).unwrap(), sent_again);
            s
        };
        assert_eq!(second_sigil.msg, sent_again_state.commit(blind));
        assert!(w.ratchet_pending());
        assert_eq!(w.state, sent_again_state);

        let second_exclusion = vrpc
            .range_non_inclusion(
                Nullifier::from(sent_again_state.pubkey),
                &account.state.anchor,
            )
            .expect("a real range within retention");
        vrpc.ingest_block(4, [glass_core::testing::bundle(&[second_sigil])]);
        let second_publication = vrpc
            .inclusion(second_sigil.nullifier())
            .expect("the wallet's second sigil was ingested");
        let second_consistency = vrpc
            .root_consistency_between(&root3, &second_publication.signed_root.root)
            .expect("a real gap");
        w.ratchet(
            &second_publication,
            &vrpc.validator_pubkey(),
            &second_consistency.proof,
        )
        .unwrap();

        let account = update_outgoing_coin_accumulator(account, sent_again_state, sent_again);
        let account = ratchet(
            account,
            w.state.clone(),
            blind,
            second_sigil,
            ExclusionEvidence {
                range: second_exclusion,
                chain: second_consistency.proof.clone(),
            },
            second_publication,
            second_consistency,
            glass_core::parameters::B,
        );

        assert_eq!(account.state, w.state);
        assert!(account.state.initialised);
        // 10 received, 4 + 1 + 3 sent.
        assert_eq!(account.state.balance, Value(2));
    }

    /// A real wallet's state, driven through the relation that checks it.
    ///
    /// `send` then [`Wallet::finalise`] must land on exactly the state
    /// [`check_advance`](glass_core::relations::state_transition) computes for the
    /// same transition — the keys shifted, both ledger fields at the
    /// publication's root, and the sent coin moved with its time set. Before
    /// `finalise` existed the wallet left `anchor` at its creation value, which
    /// no relation would have accepted.
    ///
    /// Everything checked here is the wallet's own output — including the
    /// sigil `send` returns, which is the point: the wallet and the relation
    /// have to agree on what that sigil commits to.
    #[test]
    fn a_finalised_wallet_state_satisfies_the_ratchet_relation() {
        use glass_core::relations::state_transition::{
            Account, AccountValidityProof, RelationProof, initialise::InitialiseProof,
            ratchet::ratchet,
        };

        let mut w = wallet(3);
        w.mint(Value(10)).unwrap();
        // A wallet's first spend is really an initialise; this one is checked
        // against `ratchet`, so it stands in for a wallet that has already
        // published a sigil. The flag is inside the commitment, so it has to
        // be set before the wallet signs.
        w.state.initialised = true;

        let mut vrpc = glass_core::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                2_000_001,
            )])],
        );
        // The wallet signs against the root it holds, so anchor it there.
        let held = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        w.anchor_ledger_state(held);
        let before = w.state.clone();
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(before.pubkey), &before.anchor)
            .expect("a real range within retention");

        // `prior` for the ratchet relation is the state *after* the coin was
        // added — what `AccountState::send` produces on its own, and what
        // the wallet's `finalise` signs.
        let recipient = wallet(4).address();
        let mut with_coin = before.clone();
        let expected_coin = with_coin.send(recipient, Value(3)).unwrap();

        let (coin, tx) = pay(&mut w, recipient, Value(3));
        assert_eq!(coin, expected_coin);
        // Signed over the state being finalised, at the root the exclusion
        // range ends on.
        let sigil = tx.sigil;
        assert_eq!(sigil.msg, with_coin.commit(w.state_blind));
        assert_eq!(sigil.anchor, exclusion.signed_root.root.digest());
        vrpc.ingest_block(2, [glass_core::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");

        let handed_over = w
            .ratchet(
                &publication,
                &vrpc.validator_pubkey(),
                &vrpc
                    .root_consistency_between(&held, &publication.signed_root.root)
                    .unwrap()
                    .proof,
            )
            .unwrap();
        // What `finalise` hands back is the coin as it now sits in
        // `finalisedOutgoingCoins` — the transferable form, time set.
        assert_eq!(
            handed_over,
            vec![coin.anchored(publication.signed_root.root)]
        );
        assert_eq!(w.state.finalised_index, 1);
        assert_eq!(
            w.finalised_coins().collect::<Vec<_>>(),
            vec![handed_over[0]]
        );
        assert!(handed_over[0].is_finalised());
        assert!(!coin.is_finalised());

        let prior = Account {
            proof: AccountValidityProof {
                relation: RelationProof::Initialise(InitialiseProof),
                anchor: with_coin.anchor,
                sent_root: with_coin.sent_root(),
                finalised_index: with_coin.finalised_index,
            },
            state: with_coin,
        };
        // The prior held root 1; the publication root is a real advance from
        // it, so the relation takes the same consistency proof the wallet did.
        let advance = vrpc
            .root_consistency_between(&held, &publication.signed_root.root)
            .unwrap();
        let accepted = ratchet(
            prior,
            w.state.clone(),
            w.state_blind,
            sigil,
            ExclusionEvidence {
                range: exclusion,
                chain: advance.proof.clone(),
            },
            publication,
            advance,
            glass_core::parameters::B,
        );
        assert_eq!(accepted.state, w.state);
        assert_eq!(w.state.anchor, w.state.ledger_state);
        assert_eq!(w.sent_coins(), &[coin]);
        assert_eq!(w.state.finalised_index, 1);
    }

    /// The sigil commits to Σ — the state it *finalises*, coin already in
    /// `sentCoins` and keys not yet rotated — not to the successor the send
    /// leaves behind. That is what `check_advance` opens against the finalised
    /// state and what the `k + e·x = s` challenge hashes.
    #[test]
    fn sigil_commits_to_the_state_being_finalised() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();

        // Σ, rebuilt independently: the same debit and the same coin.
        let mut finalised = w.state.clone();
        finalised.send(recipient, Value(3)).unwrap();

        let (_, tx) = pay(&mut w, recipient, Value(3));
        assert_eq!(tx.sigil.msg, finalised.commit(w.state_blind));
        // The sigil nullifies Σ's own key, the one it commits to — and the
        // wallet still holds Σ until the ratchet.
        assert_eq!(tx.sigil.pubkey, finalised.pubkey);
        assert!(w.ratchet_pending());
        assert_eq!(w.state, finalised);
        // Not the successor state, which the *next* sigil will commit to.
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_ne!(tx.sigil.msg, w.state.commit(w.state_blind));
        // It is hidden by the wallet's blind — a different opening fails.
        assert_ne!(tx.sigil.msg, finalised.commit(w.state_blind ^ 1));
    }

    /// The genesis transition signs with the nonce it commits — the one
    /// signature a proof constrains — and every later one signs with BIP340's
    /// message-derived nonce, which no committed value has to match.
    #[test]
    fn only_the_genesis_transition_signs_with_the_committed_nonce() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        let (_, first) = pay(&mut w, wallet(2).address(), Value(3));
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
        land(&mut w, &mut test_archive(), 1, &first);
        assert_eq!(w.state.nullifier_nonce, None);
        let (_, second) = pay(&mut w, wallet(2).address(), Value(3));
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
            let (_, tx) = pay(&mut w, wallet(2).address(), Value(amount));
            tx.sigil
        };
        // Same wallet state, a retry with different terms: same key exposed...
        let (first, retry) = (attempt(3), attempt(4));
        assert_eq!(first.nullifier(), retry.nullifier());
        // ...under a different nonce, which is what keeps the key secret.
        assert_ne!(first.sig.0.serialize()[..32], retry.sig.0.serialize()[..32]);
    }

    /// The account keeps two consecutive committed keys, and a send shifts
    /// each one slot down — the spec's `σ.pubkey = Σ.nullifier` — with a
    /// further key entering behind them. The just-spent key is recovered via
    /// [`Wallet::last_nullifier`] rather than carried in the committed state.
    #[test]
    fn a_send_shifts_the_key_pipeline_down_one_slot() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        // A genesis account has spent nothing, so there is no last nullifier yet.
        assert_eq!(w.last_nullifier(), None);
        let (spending, upcoming) = (w.state.pubkey, w.state.nullifier_pubkey);
        assert_ne!(spending, upcoming);

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        // The key the sigil exposed is the one the state named `pubkey`; it
        // stays the state's key until the ratchet.
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(spending));
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.pubkey, spending);
        // The ratchet shifts the schedule: the upcoming key moves to the
        // front, and a further key enters behind it.
        let mut archive = test_archive();
        land(&mut w, &mut archive, 1, &tx);
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.pubkey, upcoming);
        assert_ne!(w.state.nullifier_pubkey, upcoming);

        // The next finalisation exposes what is now `pubkey`, so each key is
        // named a full transition before the sigil that reveals it.
        let next = w.state.nullifier_pubkey;
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(upcoming));
        land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.state.pubkey, next);
    }

    /// The spent key is recoverable as [`Wallet::last_nullifier`], which is
    /// what a `ratchet` looks for on the ledger.
    #[test]
    fn the_spent_key_is_recoverable_as_the_last_nullifier() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.last_nullifier(), None);

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        assert_eq!(w.last_nullifier(), Some(tx.sigil.nullifier()));
        // ...and it survives the keyfile round-trip, since the rotation index
        // does.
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
        let mut finalised = w.state.clone();
        finalised.send(wallet(2).address(), Value(3)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        finalised.nullifier_nonce = w.genesis_nonce;
        assert_eq!(tx.sigil.nullifier(), expected_nullifier);
        // ...and is remembered for a later `ratchet`.
        assert_eq!(w.last_nullifier(), Some(expected_nullifier));
        assert_eq!(tx.sigil.msg, finalised.commit(w.state_blind));

        // A different anchor opens to a different commitment.
        let mut other = finalised.clone();
        other.ledger_state = StateRoot::empty();
        assert_ne!(tx.sigil.msg, other.commit(w.state_blind));

        // The anchor survives the keyfile round-trip.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.state.ledger_state, root);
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
        assert_ne!(a.identity(), a.next_nullifier().0);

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
        w.try_advance_anchor(
            root(9),
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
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
            let coin = alice.send(address, Value(1)).unwrap();
            bob.receive(&timed(coin)).unwrap();
            assert_eq!(bob.balance(), Value(i as u64 + 1));
        }

        // Cross-account rejection. Mallory knows Bob's identity digest and can
        // derive Bob's blinds (they are a public function of a seed she could
        // guess at) — but the receive check reads the identity from the account
        // being credited, so hers never matches.
        let coin = alice.send(second, Value(5)).unwrap();
        assert_eq!(
            mallory.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        assert_eq!(
            mallory.state.receive(
                &coin,
                &IDSeed(bob.seed).address_blind(1),
                &received_coin_absence(&[], &coin.identifier).unwrap()
            ),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(mallory.balance(), Value(0));
        // Even handed Bob's own identity *as data*, she cannot credit it — the
        // pinned half is her account's, not the one she names.
        assert_ne!(mallory.identity(), bob.identity());

        // An address Bob has not issued is not receivable, even though it is
        // derivable from his own seed.
        let unissued = bob.address_at(bob.addresses_issued() + 5);
        let coin = alice.send(unissued, Value(1)).unwrap();
        assert_eq!(
            bob.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );

        // Duplicate-coin rejection is unchanged, whichever address was used.
        let coin = alice.send(third, Value(2)).unwrap();
        bob.receive(&timed(coin)).unwrap();
        assert_eq!(
            bob.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );
    }

    /// Both generate paths yield a sound range anchor: cold (the genesis
    /// root) ranges over all history, warm (a known root) from that root's
    /// point.
    #[test]
    fn cold_and_warm_generate_both_yield_a_sound_range_anchor() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        let mut roots = Vec::new();
        for i in 1..=4u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
            roots.push(archive.signed_root().root);
        }
        let mut rng: StdRng = rand::make_rng();

        // Cold: generated with no root at all — the bound accumulator is the
        // genesis root, and the range starts at the first block.
        let cold = Wallet::generate(&mut rng);
        assert_eq!(cold.id_accumulator(), StateRoot::genesis().digest());
        assert_eq!(cold.anchor(), StateRoot::genesis());
        assert_ne!(cold.address(), cold.address_at(1));
        let range = archive
            .range_non_inclusion(cold.next_nullifier(), &StateRoot::genesis())
            .unwrap();
        assert_eq!(cold.verify_lifetime_uniqueness(&range, &vpub, B), Ok(()));
        // A range skipping the early history the cold anchor demands is refused.
        let short = archive
            .range_non_inclusion(cold.next_nullifier(), &roots[1])
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&short, &vpub, B),
            Err(WalletError::NotLifetimeUnique)
        );

        // Warm: generated against the tip, whose root digest the ID
        // binds, so the range is short.
        let tip_root = archive.signed_root().root;
        let warm = Wallet::generate_at(&mut rng, tip_root);
        assert_eq!(warm.id_accumulator(), tip_root.digest());
        assert_eq!(warm.anchor(), tip_root);
        let range = archive
            .range_non_inclusion(warm.next_nullifier(), &tip_root)
            .unwrap();
        assert_eq!(range.range.tiles.len(), 1);
        assert_eq!(warm.verify_lifetime_uniqueness(&range, &vpub, B), Ok(()));

        // Different accumulators mean different accounts.
        assert_ne!(cold.identity(), warm.identity());
    }

    /// A warm generate anchors the account's ledger state at the bound root
    /// (the spec's Genesis constraint): a newer root must prove itself an
    /// append-only successor of it.
    #[test]
    fn warm_generate_anchors_the_ledger_state_at_the_bound_root() {
        use glass_core::ledger::{Archival, Ledger, LedgerConfig};
        use glass_core::testing::{bundle, sigil};

        let mut ledger = Ledger::<Archival>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let (root1, leaves1) = (ledger.root(), ledger.history_leaf_count());

        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        assert_eq!(w.state.ledger_state, root1);

        // A root that does not prove itself a successor is refused outright.
        assert_eq!(
            w.clone().try_advance_anchor(
                StateRoot([9u8; 32]),
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );

        // The genuine successor with its consistency proof advances.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let (root2, leaves2) = (ledger.root(), ledger.history_leaf_count());
        let proof = ledger.history_consistency_proof(leaves1, leaves2).unwrap();
        w.try_advance_anchor(root2, &proof).unwrap();
        assert_eq!(w.ledger_state(), root2);

        // A first spend's sigil is anchored to the bound root's lineage: the
        // wallet had a real anchor from birth.
        w.mint(Value(2)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        assert_eq!(tx.sigil.anchor, root2.digest());

        // Cold generation binds the genesis root, which is real history too:
        // its first advance also needs a consistency proof.
        let mut cold = Wallet::generate(&mut rng);
        assert_eq!(cold.ledger_state(), StateRoot::genesis());
        assert_eq!(
            cold.try_advance_anchor(
                root2,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        cold.try_advance_anchor(
            root2,
            &ledger.history_consistency_proof(1, leaves2).unwrap(),
        )
        .unwrap();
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
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        // A tiny window, so the range has to cover uniqueness beyond it.
        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        for i in 1..=3u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }

        // Generated warm against the archive's current root: the ID, and so the
        // genesis key, cannot predate that root, where the range starts.
        let anchor = archive.signed_root().root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, anchor);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.anchor(), anchor);

        // History moves on well past the window B.
        for i in 4..=8u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive.signed_root().root;
        let nullifier = w.next_nullifier();

        // Unspent since the key existed: the range from the anchor's block
        // (ordinal 2) to the tip (ordinal 7) verifies.
        let range = archive.range_non_inclusion(nullifier, &anchor).unwrap();
        assert_eq!(w.verify_lifetime_uniqueness(&range, &vpub, B), Ok(()));

        // A server shrinking the range to nothing is rejected: the wallet checks
        // against its own anchor, whose block the response no longer opens.
        let trivial = archive.range_non_inclusion(nullifier, &tip).unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&trivial, &vpub, B),
            Err(WalletError::NotLifetimeUnique)
        );
        // Likewise a genuine range that stops short of the tip.
        let mut short = range.clone();
        short.range.tiles.pop();
        assert_eq!(
            w.verify_lifetime_uniqueness(&short, &vpub, B),
            Err(WalletError::NotLifetimeUnique)
        );
        // ...and a range for the right span pinned to a different validator.
        let other = validator_key(6).public();
        assert_eq!(
            w.verify_lifetime_uniqueness(&range, &other, B),
            Err(WalletError::NotLifetimeUnique)
        );
    }

    #[test]
    fn the_anchor_advances_with_each_ratchet() {
        use glass_core::testing::{bundle, sigil};

        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        // Generated warm: the genesis key's origin is the root the ID bound,
        // fixed at generate and unmoved by a later ledger-state advance.
        let root1 = archive.signed_root().root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.anchor(), root1);
        w.try_advance_anchor(
            root1,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
        assert_eq!(w.anchor(), root1);

        // Publishing rotates in the next key; finalising moves nothing, and
        // the ratchet anchors the key at the root of the block the sigil
        // landed in.
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), root1);
        let landed = land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.anchor(), landed.signed_root.root);
        assert_eq!(w.ledger_state(), landed.signed_root.root);

        // Advance the ledger state over two more blocks, then publish again:
        // the key that publication rotates in only becomes spendable from
        // the block it lands in.
        archive.ingest_block(3, [bundle(&[sigil(3)])]);
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let root4 = archive.signed_root().root;
        let advance = archive
            .root_consistency_between(&w.ledger_state(), &root4)
            .unwrap();
        w.try_advance_anchor(root4, &advance.proof).unwrap();
        // Advancing the ledger state alone does not move a key that already
        // exists, and neither does finalising: the key the sigil commits to
        // becomes the account's at the ratchet, anchored at the block the
        // sigil landed in.
        assert_eq!(w.anchor(), landed.signed_root.root);
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), landed.signed_root.root);
        let landed_again = land(&mut w, &mut archive, 5, &tx);
        assert_eq!(w.anchor(), landed_again.signed_root.root);
        assert_ne!(landed_again.signed_root.root, root4);

        // The anchor is committed state, so it persists.
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).unwrap().anchor(),
            landed_again.signed_root.root
        );
    }

    /// The range catches exactly what the window `B` cannot: a spend of this
    /// key that happened longer than `B` blocks ago.
    #[test]
    fn lifetime_range_rejects_a_key_already_spent_outside_the_window() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let anchor = archive.signed_root().root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, anchor);
        w.mint(Value(10)).unwrap();
        w.try_advance_anchor(
            anchor,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();

        // The genesis key gets spent; `stale` is a copy that has not noticed.
        let stale = w.clone();
        let (_coin, tx) = pay(&mut w, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), stale.next_nullifier());
        archive.ingest_block(2, [bundle(&[tx.sigil])]);

        // Push the spend past the consensus window, so window-B uniqueness no
        // longer sees it at all...
        for i in 3..=6u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive.signed_root().root;
        let nullifier = stale.next_nullifier();
        assert!(
            archive
                .range_non_inclusion(nullifier, &tip)
                .unwrap()
                .verify(&vpub, &nullifier, &tip, B),
            "the window has forgotten the spend — this is the gap the range closes"
        );

        // ...but the lifetime range, anchored where the key was created, still
        // sees it and refuses.
        let range = archive
            .range_non_inclusion(nullifier, &stale.anchor())
            .unwrap();
        assert_eq!(
            stale.verify_lifetime_uniqueness(&range, &vpub, B),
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

        let (coin, _tx) = pay(&mut alice, bob.address(), Value(3));
        let code = CoinCode::new(&coin);
        // The handoff string is what actually travels between them.
        let code: CoinCode = code.to_string().parse().unwrap();
        assert_eq!(code.recipient, bob.address().to_bytes());

        // Mallory holds the code but is not the payee.
        assert_eq!(
            mallory.receive(&timed(code.coin())),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        assert_eq!(mallory.balance(), Value(0));

        // Bob is, so he credits it — once.
        bob.receive(&timed(code.coin())).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(
            bob.receive(&timed(code.coin())),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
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
            glass_core::claim::coin::coin_identifier(
                alice.state.hash(),
                0,
                mallory.address(),
                Value(3)
            )
        );
    }

    #[test]
    fn coin_identifiers_bind_the_recipient_and_amount() {
        // Two sends that differ *only* in payee, from the same account state.
        let mut to_bob = wallet(1);
        let mut to_mallory = wallet(1);
        to_bob.mint(Value(10)).unwrap();
        to_mallory.mint(Value(10)).unwrap();
        let bob = to_bob.send(wallet(2).address(), Value(3)).unwrap();
        let mallory = to_mallory.send(wallet(3).address(), Value(3)).unwrap();
        assert_ne!(bob.identifier, mallory.identifier);

        // ...and two that differ only in amount.
        let mut three = wallet(1);
        let mut four = wallet(1);
        three.mint(Value(10)).unwrap();
        four.mint(Value(10)).unwrap();
        let a = three.send(wallet(2).address(), Value(3)).unwrap();
        let b = four.send(wallet(2).address(), Value(4)).unwrap();
        assert_ne!(a.identifier, b.identifier);
    }

    /// The coin proof is the sender's own account validity proof around the
    /// coin code. It round-trips through the handoff string, names the
    /// sender's anchor as the coin's time, and is attested by any root the
    /// validator signs that contains that anchor.
    #[test]
    fn a_coin_proof_carries_the_senders_anchor_and_round_trips() {
        use glass_core::archive::Archive;
        use glass_core::relations::state_transition::{RelationProof, initialise::InitialiseProof};
        use glass_core::testing::{bundle, sigil, validator_key};

        const B: u32 = 2;
        let key = validator_key(5);
        let vpub = key.public();
        let mut archive = Archive::new(B, key);

        // Two filler blocks, then the spend lands in block 3 (ordinal 2).
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(3, [bundle(&[tx.sigil])]);
        let code = CoinCode::new(&coin);

        // Unconfirmed, the coin has no time and cannot be proven.
        assert_eq!(alice.finalised_coin(&code), None);
        assert_eq!(alice.coin_proof(&code), Err(WalletError::NotFinalised));

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert!(publication.verify(&vpub, &tx.sigil.nullifier()));
        let finalised = alice
            .ratchet(
                &publication,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let proof = alice.coin_proof(&code).unwrap();

        // The coin's time is the account's anchor, at the publication's
        // point; the coin it hands over, timed, is the finalised one.
        assert_eq!(proof.time(), alice.state.anchor);
        assert!(!proof.coin.is_finalised());
        assert_eq!(proof.account.anchor, alice.state.anchor);
        assert_eq!(proof.account.anchor, publication.signed_root.root);
        assert_eq!(
            proof.account.relation,
            RelationProof::Initialise(InitialiseProof)
        );
        assert_eq!(proof.credited(), finalised[0]);
        assert_eq!(proof.ledger_state(), publication.signed_root.root);

        // The receiver verifies the handoff string, checks the anchor against
        // the validator's signed root, then credits the coin.
        let wire: CoinProof = proof.to_string().parse().unwrap();
        assert_eq!(wire, proof);
        assert!(wire.verify());
        assert!(wire.account.anchor_is_attested(
            &vpub,
            &publication.signed_root,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity()
        ));
        assert!(!wire.account.anchor_is_attested(
            &validator_key(6).public(),
            &publication.signed_root,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity()
        ));
        bob.receive(&wire.credited()).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.received_coins(), &[finalised[0]]);

        // The proof carries the coin as this account recorded it: a code
        // restating the amount is answered with the real terms...
        let inflated = CoinCode {
            amount: 1000,
            ..code
        };
        let proof = alice.coin_proof(&inflated).unwrap();
        assert_eq!(proof.coin.amount, Value(3));
        // ...and a coin this account never finalised has no proof.
        let stranger = CoinCode {
            identifier: [0xab; 32],
            ..code
        };
        assert_eq!(alice.coin_proof(&stranger), Err(WalletError::NotFinalised));

        // Garbage does not parse.
        assert_eq!(
            "not hex".parse::<CoinProof>().err(),
            Some(glass_core::relations::coin::ParseCoinProofError)
        );
    }

    /// Ratcheting anchors at the sigil's own block, however many blocks
    /// landed before the publication was fetched: the publication is served
    /// under the root right after that block, so a later consistency proof
    /// starts from that root.
    #[test]
    fn ratcheting_late_anchors_at_the_landing_blocks_own_point() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        let key = validator_key(5);
        let mut archive = Archive::new(2, key);
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (_coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        // Two more blocks before the publication is fetched.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        archive.ingest_block(3, [bundle(&[sigil(3)])]);

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert_eq!(publication.block.ordinal, 1);
        alice
            .ratchet(
                &publication,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        assert_eq!(alice.ledger_state(), publication.signed_root.root);
        assert_eq!(alice.state.anchor, publication.signed_root.root);

        // The next advance chains from that root.
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let tip = archive.signed_root().root;
        let consistency = archive
            .root_consistency_between(&alice.ledger_state(), &tip)
            .unwrap();
        alice.try_advance_anchor(tip, &consistency.proof).unwrap();
        assert_eq!(alice.state.ledger_state, tip);
        // The coin is still provable from the root it was finalised at.
        alice.coin_proof(&CoinCode::new(&_coin)).unwrap();
    }

    /// A coin finalised by an earlier ratchet keeps that ratchet's root as
    /// its time; the account, finalised again since, proves it from its
    /// current anchor by chaining the two.
    #[test]
    fn an_older_coin_is_proven_from_a_later_anchor_by_consistency() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();

        // First payment, confirmed at root 1.
        let (old_coin, tx1) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx1.sigil])]);
        let publication1 = archive.inclusion(tx1.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication1,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication1),
            )
            .unwrap();
        let old_code = CoinCode::new(&old_coin);
        let root1 = publication1.signed_root.root;

        // Second payment, confirmed at root 2: the account's anchor moves on.
        let (_new_coin, tx2) = pay(&mut alice, bob.address(), Value(2));
        archive.ingest_block(2, [bundle(&[tx2.sigil])]);
        let publication2 = archive.inclusion(tx2.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication2,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication2),
            )
            .unwrap();
        let root2 = publication2.signed_root.root;
        assert_ne!(root1, root2);
        assert_eq!(alice.state.anchor, root2);

        // The old coin is timed at the account's current anchor, root 2 — a
        // root containing its finalisation at root 1 — so its proof needs
        // nothing chained.
        assert_eq!(alice.finalised_coin(&old_code).unwrap().anchor, root2);
        let proof = alice.coin_proof(&old_code).unwrap();
        assert_eq!(proof.time(), root2);
        assert_eq!(proof.account.anchor, root2);
        // The old coin opens at its own index against the current two-coin
        // sent root, below the finalised index, and the proof carries both.
        assert_eq!(proof.account.sent_root, alice.state.sent_root());
        assert_eq!(proof.account.finalised_index, 2);
        assert_eq!(proof.index, 0);
        assert!(proof.verify());
        // The coin credited is the old coin, timed at root 2.
        assert_eq!(proof.credited(), old_coin.anchored(root2));
        bob.receive(&proof.credited()).unwrap();
        assert_eq!(bob.balance(), Value(3));
    }

    /// The relation a coin proof names is the one that last finalised the
    /// account, counted in finalisations — not in key rotations, which a
    /// `send` bumps before its sigil has landed.
    #[test]
    fn the_coin_proofs_relation_counts_ratchets_not_sends() {
        use glass_core::archive::Archive;
        use glass_core::relations::state_transition::{
            RelationProof, initialise::InitialiseProof, ratchet::RatchetProof,
        };
        use glass_core::testing::{bundle, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();

        let (coin, tx1) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx1.sigil])]);
        let publication1 = archive.inclusion(tx1.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication1,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication1),
            )
            .unwrap();
        let code = CoinCode::new(&coin);

        // A second, still unconfirmed send: the rotation index is 2, but the
        // account has been finalised exactly once — by its initialise.
        let (_, tx2) = pay(&mut alice, bob.address(), Value(1));
        assert_eq!(
            alice.coin_proof(&code).unwrap().account.relation,
            RelationProof::Initialise(InitialiseProof)
        );

        // Once that lands too, the last finalisation is a ratchet.
        archive.ingest_block(2, [bundle(&[tx2.sigil])]);
        let publication2 = archive.inclusion(tx2.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication2,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication2),
            )
            .unwrap();
        assert_eq!(
            alice.coin_proof(&code).unwrap().account.relation,
            RelationProof::Ratchet(RatchetProof)
        );
    }

    /// A ratchet takes up the pending sigil itself: a publication of another
    /// transition under the same key — a different commitment — is refused,
    /// as the relations' publication check refuses it.
    #[test]
    fn a_publication_of_another_sigil_under_the_same_key_is_refused() {
        use glass_core::testing::{bundle, sigil_committing_to_key};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));

        // Another transition signed by the same key over a different state:
        // the same nullifier, a different commitment.
        let other = sigil_committing_to_key(
            &IDSeed(w.seed).ephemeral_privkey(&w.id_accumulator, 0),
            AccountStateCommitment([0xee; 32]),
        );
        assert_eq!(other.nullifier(), tx.sigil.nullifier());
        assert_ne!(other.msg, tx.sigil.msg);
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[other])]);
        let publication = archive.inclusion(other.nullifier()).unwrap();
        assert_eq!(
            w.ratchet(
                &publication,
                &archive.validator_pubkey(),
                &MmrConsistencyProof::identity()
            ),
            Err(WalletError::NotOurPublication)
        );
        assert!(w.ratchet_pending());
    }

    /// The wallet verifies the publication itself, under the validator it is
    /// given: a proof signed by a stranger, or one for another nullifier, is
    /// refused before anything is read off it.
    #[test]
    fn a_publication_is_verified_under_the_pinned_validator() {
        use glass_core::testing::{bundle, sigil, validator_key};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[tx.sigil, sigil(1)])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();

        assert_eq!(
            w.ratchet(
                &publication,
                &validator_key(6).public(),
                &MmrConsistencyProof::identity()
            ),
            Err(WalletError::PublicationRejected)
        );
        let someone_elses = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert_eq!(
            w.ratchet(
                &someone_elses,
                &archive.validator_pubkey(),
                &MmrConsistencyProof::identity()
            ),
            Err(WalletError::PublicationRejected)
        );
        assert!(w.ratchet_pending());
        w.ratchet(
            &publication,
            &archive.validator_pubkey(),
            &chain(&archive, &w, &publication),
        )
        .unwrap();
    }

    /// A sigil ratchets the account once: ratcheting on the same publication
    /// again is refused, and the finalisation list — and with it the relation
    /// a coin proof names — is unchanged.
    #[test]
    fn a_sigil_cannot_finalise_the_account_twice() {
        use glass_core::archive::Archive;
        use glass_core::relations::state_transition::{RelationProof, initialise::InitialiseProof};
        use glass_core::testing::{bundle, sigil, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.ratcheted()[0], tx.sigil.nullifier());

        // The ledger moves on; the same sigil, fetched again, is the same
        // proof under the same root — and is refused.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let again = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert_eq!(again.signed_root.root, publication.signed_root.root);
        // Refused before any consistency proof is read.
        assert_eq!(
            alice.ratchet(
                &again,
                &archive.validator_pubkey(),
                &MmrConsistencyProof::identity()
            ),
            Err(WalletError::AlreadyRatcheted)
        );
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.state.anchor, publication.signed_root.root);
        let code = CoinCode::new(&coin);
        assert_eq!(
            alice.coin_proof(&code).unwrap().account.relation,
            RelationProof::Initialise(InitialiseProof)
        );
    }

    /// The key rotates once per ratchet and every ratchet is recorded, so a
    /// keyfile whose rotation index disagrees with its finalisations is
    /// refused.
    #[test]
    fn a_keyfile_whose_rotation_index_disagrees_with_its_ratchets_is_refused() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_eq!(w.index, 1);

        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert!(Wallet::from_keyfile(&w.to_keyfile()).is_ok());
        persisted.index = 2;
        let tampered = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&tampered).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// A keyfile's fields have to agree with each other beyond the seed
    /// derivations: an unratcheted account's anchor is the root its ID binds,
    /// and a pending sigil is signed over the stored state.
    #[test]
    fn a_keyfile_whose_anchor_or_pending_sigil_disagrees_with_its_state_is_refused() {
        fn tampered(persisted: &Persisted) -> Option<WalletError> {
            let bytes = bincode::serde::encode_to_vec(persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err()
        }

        // An ID bound to a root other than the account's anchor.
        let w = wallet(1);
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.id_accumulator = [7u8; 32];
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A pending sigil that does not commit to the stored state.
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        w.send(wallet(2).address(), Value(1)).unwrap();
        w.finalise().unwrap();
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.state.balance = Value(8);
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));
    }

    /// A publication with nothing pending is a bare ratchet: legal, finalises
    /// no coins, and moves the anchor like any other.
    #[test]
    fn a_bare_ratchet_finalises_nothing_and_moves_the_anchor() {
        let mut w = wallet(1);
        let before = w.state.clone();
        let tx = w.finalise().unwrap();
        assert!(w.ratchet_pending());
        assert_eq!(w.state, before);
        assert!(w.ratchet_pending());

        let mut archive = test_archive();
        let publication = land(&mut w, &mut archive, 1, &tx);
        assert!(!w.ratchet_pending());
        assert!(w.state.initialised);
        assert_eq!(w.state.anchor, publication.signed_root.root);
        assert!(w.sent_coins().is_empty());
        assert_eq!(w.state.finalised_index, 0);
        assert_eq!(w.ratcheted().len(), 1);
        // And the account can go on to pay.
        w.mint(Value(5)).unwrap();
        pay(&mut w, wallet(2).address(), Value(1));
    }

    /// A ratchet must chain: a publication root that does not extend the
    /// wallet's ledger state is refused, so a node serving a genuine
    /// publication under an unrelated history cannot re-anchor the account.
    #[test]
    fn ratcheting_requires_the_publication_root_to_extend_the_ledger_state() {
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let at_one = archive
            .inclusion(glass_core::testing::sigil(1).nullifier())
            .unwrap();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, at_one.signed_root.root);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        archive.ingest_block(2, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();

        let root1 = at_one.signed_root.root;
        // Without the chain from 1 to 2, or with an unrelated one, refused.
        assert_eq!(
            w.ratchet(
                &publication,
                &archive.validator_pubkey(),
                &MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        let unrelated = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            w.ratchet(&publication, &archive.validator_pubkey(), &unrelated.proof),
            Err(WalletError::UnchainableRoot)
        );
        assert!(w.ratchet_pending());
        // With it, finalised.
        let chain = archive
            .root_consistency_between(&root1, &publication.signed_root.root)
            .unwrap();
        w.ratchet(&publication, &archive.validator_pubkey(), &chain.proof)
            .unwrap();
        assert_eq!(w.state.anchor, publication.signed_root.root);
    }

    /// Between `finalise` and the ratchet the account is frozen: the sigil
    /// commits to the state as it stands, so receiving a coin, advancing the
    /// ledger state, and minting are all refused, and the state is unchanged
    /// until the ratchet lets them through again.
    #[test]
    fn every_transition_is_refused_while_a_publication_is_pending() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = archive.signed_root().root;
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        alice.anchor_ledger_state(root1);
        bob.mint(Value(5)).unwrap();
        bob.anchor_ledger_state(root1);

        // Alice pays Bob and Bob finalises a payment of his own, so Bob has
        // a publication pending when Alice's coin proof reaches him.
        let (coin, tx_a) = pay(&mut alice, bob.address(), Value(3));
        let (_, tx_b) = pay(&mut bob, alice.address(), Value(1));
        let frozen = bob.state.clone();
        assert!(bob.ratchet_pending());
        assert_eq!(bob.state, frozen);

        archive.ingest_block(2, [bundle(&[tx_a.sigil, tx_b.sigil])]);
        let publication_a = archive.inclusion(tx_a.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_a,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication_a),
            )
            .unwrap();
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
        let advance = archive
            .root_consistency_between(&root1, &archive.signed_root().root)
            .unwrap();

        assert_eq!(
            bob.receive_proof(&proof, &advance.proof),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(
            bob.receive(&proof.coin),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(
            bob.try_advance_anchor(archive.signed_root().root, &advance.proof),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(bob.mint(Value(1)), Err(WalletError::PublicationPending));
        assert_eq!(
            bob.send(alice.address(), Value(1)),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(bob.finalise(), Err(WalletError::PublicationPending));
        assert_eq!(bob.state, frozen);
        assert_eq!(bob.ledger_state(), root1);

        // Ratcheted on, the account moves again: it is anchored at its own
        // block, which is the coin's time, so the coin needs no chain.
        let publication_b = archive.inclusion(tx_b.sigil.nullifier()).unwrap();
        bob.ratchet(&publication_b, &archive.validator_pubkey(), &advance.proof)
            .unwrap();
        assert_eq!(bob.state.anchor, publication_b.signed_root.root);
        assert_eq!(bob.state.anchor, proof.time());
        bob.receive_proof(&proof, &MmrConsistencyProof::identity())
            .unwrap();
        assert_eq!(bob.balance(), Value(7));
    }

    /// A receiver behind the coin's time moves onto it, on the same terms as
    /// any other ledger-state advance; a cold one adopts it on trust. The
    /// wallet accepts exactly the cases the incoming-coin relation does.
    #[test]
    fn a_receiver_behind_the_coins_time_moves_onto_it() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = archive.signed_root().root;
        let (mut alice, mut bob, mut carol) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(2, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let root2 = publication.signed_root.root;
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob holds root 1, before the coin's time: the identity chains
        // nothing, and the forward proof moves him onto the coin's time.
        bob.anchor_ledger_state(root1);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        let forward = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &forward.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.ledger_state, root2);

        // Carol is cold: the coin's time is her first root, taken on trust.
        let (coin_c, tx_c) = pay(&mut alice, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication_c),
            )
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        assert_eq!(carol.ledger_state(), StateRoot::genesis());
        let from_genesis = archive
            .root_consistency_between(&StateRoot::genesis(), &publication_c.signed_root.root)
            .unwrap();
        carol.receive_proof(&proof_c, &from_genesis.proof).unwrap();
        assert_eq!(carol.balance(), Value(2));
        assert_eq!(carol.state.ledger_state, publication_c.signed_root.root);
    }

    /// Receiving by proof mirrors the incoming-coin relation's ledger tie: a
    /// wallet at the coin's time needs nothing more, one ahead of it needs
    /// the consistency proof placing that time in its history, and a coin is
    /// credited once however it is timed.
    #[test]
    fn receiving_by_proof_places_the_coins_time_in_the_wallets_history() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil, validator_key};

        let mut archive = Archive::new(2, validator_key(5));
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let root1 = publication.signed_root.root;
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob is ahead of the coin's time.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let root2 = archive.signed_root().root;
        bob.anchor_ledger_state(root2);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        // With the wrong chain (root 1 is not extended by root 1's own
        // predecessor) still refused; with the right one, credited.
        let wrong = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            bob.receive_proof(&proof, &wrong.proof),
            Err(WalletError::UnchainableRoot)
        );
        let right = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &right.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.ledger_state, root2);

        // The same coin timed differently — as a receiver-side lookup would
        // time it — is the same payment, and is refused.
        let retimed = Coin {
            anchor: root2,
            ..coin
        };
        assert_ne!(retimed, proof.coin);
        assert_eq!(
            bob.receive(&retimed),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );
        assert_eq!(bob.balance(), Value(3));

        // A wallet exactly at the coin's time needs no proof.
        let mut carol = wallet(3);
        let (coin_c, tx_c) = pay(&mut alice, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &archive.validator_pubkey(),
                &chain(&archive, &alice, &publication_c),
            )
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        carol.anchor_ledger_state(publication_c.signed_root.root);
        carol
            .receive_proof(
                &proof_c,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
            )
            .unwrap();
        assert_eq!(carol.balance(), Value(2));
        let _ = root1;
    }

    #[test]
    fn coin_codes_round_trip_and_reject_garbage() {
        let code = CoinCode {
            identifier: [7u8; 32],
            recipient: [3u8; 32],
            amount: 42,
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
        use glass_core::ledger::{Archival, Ledger, LedgerConfig};
        use glass_core::testing::{bundle, sigil};

        // A ledger produces the roots + consistency proofs a client chains on.
        let mut ledger = Ledger::<Archival>::new(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = ledger.root();
        let leaves1 = ledger.history_leaf_count();

        let mut w = wallet(1);
        // First anchor: from the genesis root the wallet holds from birth.
        w.try_advance_anchor(
            root1,
            &ledger.history_consistency_proof(1, leaves1).unwrap(),
        )
        .unwrap();
        assert_eq!(w.state.ledger_state, root1);

        // Ledger advances two blocks.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let leaves3 = ledger.history_leaf_count();
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();

        // Without the proof (or with a wrong one), the new root is refused.
        assert_eq!(
            w.clone().try_advance_anchor(
                root3,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        // A forged root that the proof does not attest is refused.
        let forged = StateRoot([9u8; 32]);
        assert_eq!(
            w.clone().try_advance_anchor(forged, &proof),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, advances the anchor.
        w.try_advance_anchor(root3, &proof).unwrap();
        assert_eq!(w.state.ledger_state, root3);
        // An unchanged root needs only the identity.
        w.try_advance_anchor(
            root3,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
        assert_eq!(w.state.ledger_state, root3);
    }
}
