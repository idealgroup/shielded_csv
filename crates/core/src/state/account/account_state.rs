//! The account state and its committed record — the live, shipping account
//! model.
//!
//! [`AccountRecord`] is the data that is committed and proven: the core,
//! the excluded point, the ledger state and the mode under one account
//! commitment (`docs/shielded-csv-sigil-mac.md` §3.1). It carries no key —
//! only the key slots' digests; the wallet re-derives the keys from its seed
//! and rotation index.
//!
//! [`AccountState`] is everything the owner holds for the account: the
//! record, the coins and finalisations behind its trees, and the trees,
//! kept built. The shipping `Wallet` owns one and drives it (`send`,
//! `receive`, `mint`, `exclude`, `disprove`, `ratchet`: one method a transition, each
//! moving the state in place and returning the witness its relation takes,
//! and [`AccountState::undo`] back to the prior record when the proof is
//! refused), and takes from it the witnesses the relations need.
//!
//! The exploratory trait-model wiring around the record — `impl State`,
//! [`Validator`](crate::state::ledger::Validator), and the genesis/transition
//! stubs — lives in [`crate::state`], the seam for the future PCD circuits.

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::claim::coin::{Coin, CoinId, PendingRoot, Received, ReceivedCoinsRoot, coin_seed};
use crate::claim::sigil::{AccountStateCommitment, list::key_slot};
use crate::hash::{Digest, ZERO_DIGEST, hash, kind};
use crate::ledger::LedgerRef;
use crate::ledger::accumulator::{
    Accumulator, AppendOnlyAccumulator, FinalisationOpening, Finalisations, FinalisationsFrontier,
    InclusionAccumulator, NonInclusionAccumulator, PendingCoins, PendingFrontier, PendingOpening,
    ReceivedAbsence, ReceivedCoins, RemovableAccumulator,
};
use crate::parameters::{FINALISATIONS_DEPTH, PENDING_DEPTH, SEND_SLOTS};
use crate::resource::id::{Address, ID, tag};
use crate::resource::value::Value;

/// Why a balance operation was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceError {
    /// Spending more than the account holds.
    InsufficientBalance,
    /// An amount, or the balance it would produce, is outside
    /// `[0, MAX_MONEY]`.
    Overflow,
    /// The coin is addressed to a different account.
    WrongRecipient,
    /// The coin was already received by this account.
    AlreadyReceived,
    /// The proof offered does not show the coin's ID absent from the
    /// received set under its current root.
    NotProvenUnreceived,
    /// The pending tree has no room for another Send's slots.
    PendingFull,
    /// The finalisations tree has no room for another finalisation.
    FinalisationsFull,
    /// The received set has no room for another coin.
    ReceivedFull,
}

impl std::fmt::Display for BalanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            BalanceError::InsufficientBalance => "insufficient balance",
            BalanceError::Overflow => "amount or balance out of range",
            BalanceError::WrongRecipient => "coin is addressed to a different account",
            BalanceError::AlreadyReceived => "coin already received",
            BalanceError::NotProvenUnreceived => {
                "coin is not proven unreceived under the account's received root"
            }
            BalanceError::PendingFull => "the pending tree is full",
            BalanceError::FinalisationsFull => "the finalisations tree is full",
            BalanceError::ReceivedFull => "the received set is full",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for BalanceError {}

/// A finalisation: the pending tree one sigil finalised and the ledger it
/// was published in, the leaf
///
/// ```text
/// H_FIN(pending.root ‖ published.root ‖ pending.n ‖ published.n)   // bytes 0–31, 32–63, 64–71, 72–79
/// ```
///
/// a Ratchet appends to the account's finalisations (`docs/morps.md` §4).
/// **Protocol format.**
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finalisation {
    pub pending: PendingRoot,
    pub published: LedgerRef,
}

impl Finalisation {
    /// Its leaf in the finalisations tree.
    pub fn leaf(&self) -> Digest {
        hash(
            kind::FIN,
            &[
                &self.pending.root,
                &self.published.root,
                &self.pending.n.to_le_bytes(),
                &self.published.n.to_le_bytes(),
            ],
        )
    }
}

/// The committed account record: the data that is persisted and proven, and
/// what [`Self::commit`] hashes (`docs/shielded-csv-sigil-mac.md` §3.1).
///
/// It holds **no key**: [`Self::nf_cur`] and [`Self::c_cur`] are the
/// digest of the nullifier this state's own sigil exposes and the
/// commitment to the MAC key that tags it
/// ([`key_commit`](crate::claim::sigil::list::key_commit)), and
/// [`Self::next_slot`] the next key slot's digest. The secrets stay with
/// whoever can derive them: the wallet, from its seed and rotation index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    /// The account's **identity**, its ID
    /// ([`identity`](crate::resource::id::identity)), which all of its
    /// addresses open to: one pinned value, so the receive check is an
    /// equality against this account; see [`Self::receive`].
    pub identity: Digest,
    /// The digest of the nullifier this state's own sigil exposes.
    pub nf_cur: Digest,
    /// The commitment `C = H_KEYCOMMIT(K)` to the MAC key of this state's
    /// own sigil.
    pub c_cur: Digest,
    /// The next key slot `H_KEYSLOT(nf ‖ C)`, held as its digest and
    /// opened at the next ratchet, when it becomes the current slot.
    pub next_slot: Digest,
    /// The latest ledger this account knows of. Moves only to a ledger on
    /// one chain with it, newer or older, against a prefix proof
    /// ([`Chain`](crate::relations::Chain)).
    pub ledger_state: LedgerRef,
    /// The head of [`Self::nf_cur`]'s list the account has disproved
    /// through, the excluded point's `q`.
    pub q: Digest,
    /// The ledger through which the account has excluded [`Self::nf_cur`]
    /// since its last finalisation, the excluded point's anchor: a ratchet
    /// sets it to the publication ledger, and an exclusion moves it over
    /// blocks it proves free of the key or listed through [`Self::q`].
    /// Every valid state holds it a prefix of [`Self::ledger_state`].
    pub anchor: LedgerRef,
    /// The segment of the block Disprove is folding, the excluded point's
    /// `x`; read as zero at [`Mode::None`] ([`Self::segment`]).
    pub x: Digest,
    /// Disprove's work inside one block.
    pub mode: Mode,
    /// The finalisations, one a ratchet, reduced to the tree's frontier:
    /// the record commits to the root and count.
    pub finalisations: FinalisationsFrontier,
    /// The received set, keyed by coin ID in arrival order.
    pub received: ReceivedCoinsRoot,
    /// The pending tree — the coins sent since the last finalisation, in
    /// sending order, fillers included — reduced to its frontier.
    pub pending: PendingFrontier,
    /// Account balance in the current account state.
    pub balance: Value,
}

/// Disprove's work inside one block, the account record's mode byte
/// (`docs/shielded-csv-sigil-mac.md` §3.1, §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum Mode {
    /// No block in progress: the segment is read as empty.
    #[default]
    None = 0,
    /// Some entries of a block folded, all with invalid tags.
    Partial = 1,
    /// The segment holds the account's own sigil and the invalid entries
    /// ahead of it.
    Own = 2,
}

/// The excluded point `(q, anchor, x)`: the list head and the ledger the
/// account has excluded through, and the segment in progress
/// (`docs/shielded-csv-sigil-mac.md` §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedPoint {
    pub q: Digest,
    pub anchor: LedgerRef,
    pub x: Digest,
}

impl ExcludedPoint {
    /// `excl = H_EXCL(q ‖ anchor.root ‖ anchor.n ‖ x)`, bytes 0–31, 32–63,
    /// 64–71, 72–103. **Protocol format.**
    pub fn digest(&self) -> Digest {
        hash(
            kind::EXCL,
            &[
                &self.q,
                &self.anchor.root,
                &self.anchor.n.to_le_bytes(),
                &self.x,
            ],
        )
    }
}

impl AccountRecord {
    /// The genesis state of `id`: zero balance, no coins and no
    /// finalisation, `anchor` and `ledger_state` both at its ledger, an
    /// empty excluded head and mode none (`docs/shielded-csv-sigil-mac.md`
    /// §6.1).
    ///
    /// The current key slot is the genesis key's nullifier digest and MAC
    /// key commitment, which the identity binds, and the next slot is key
    /// index 1's.
    pub fn genesis(id: &ID) -> Self {
        Self {
            identity: id.identity(),
            nf_cur: id.nullifier_digest(0),
            c_cur: id.mac_commitment(0),
            next_slot: id.key_slot(1),
            ledger_state: id.ledger,
            q: ZERO_DIGEST,
            anchor: id.ledger,
            x: ZERO_DIGEST,
            mode: Mode::None,
            finalisations: FinalisationsFrontier::default(),
            received: ReceivedCoinsRoot::empty(),
            pending: PendingFrontier::default(),
            balance: Value::default(),
        }
    }

    /// The pending tree's root and count.
    pub fn pending_root(&self) -> PendingRoot {
        let (root, n) = self.pending.reference();
        PendingRoot { root, n }
    }

    /// How many finalisations the account holds — the index the next one
    /// takes.
    pub fn finalised_count(&self) -> u64 {
        self.finalisations.leaf_count()
    }

    /// The keys record `H_KEYS(identity ‖ key_slot(nf_cur, c_cur) ‖
    /// next_slot)`, bytes 0–31, 32–63, 64–95. **Protocol format.**
    pub fn keys(&self) -> Digest {
        hash(
            kind::KEYS,
            &[
                &self.identity,
                &key_slot(&self.nf_cur, &self.c_cur),
                &self.next_slot,
            ],
        )
    }

    /// The core, what a sigil commits to, hidden by `blind`
    /// (`docs/shielded-csv-sigil-mac.md` §3.1):
    ///
    /// ```text
    /// core  = H_CORE(keys ‖ coins ‖ finalisations.root ‖ finalisations.n ‖ blind)
    ///                                              // bytes 0–31, 32–63, 64–95, 96–103, 104–119
    /// coins = H_COINS(received.root ‖ pending.root ‖ balance ‖ received.n ‖ pending.n)
    /// ```
    ///
    /// `blind` hides the state, and is a different secret from the
    /// per-index address blinds. **Protocol format.**
    pub fn core(&self, blind: u128) -> Digest {
        self.core_over(&self.pending_root(), blind)
    }

    /// [`Self::core`] with `pending` in place of the record's pending tree:
    /// a deposit account's tree, which no frontier holds
    /// ([`crate::claim::deposit::commitment`]).
    pub(crate) fn core_over(&self, pending: &PendingRoot, blind: u128) -> Digest {
        let coins = hash(
            kind::COINS,
            &[
                &self.received.root,
                &pending.root,
                &self.balance.0.to_le_bytes(),
                &self.received.n.to_le_bytes(),
                &pending.n.to_le_bytes(),
            ],
        );
        let (finalisations, count) = self.finalisations.reference();
        hash(
            kind::CORE,
            &[
                &self.keys(),
                &coins,
                &finalisations,
                &count.to_le_bytes(),
                &blind.to_le_bytes(),
            ],
        )
    }

    /// The excluded point as the record holds it.
    pub fn excluded(&self) -> ExcludedPoint {
        ExcludedPoint {
            q: self.q,
            anchor: self.anchor,
            x: self.x,
        }
    }

    /// The excluded point's digest `H_EXCL`, over `x` as the record holds
    /// it ([`ExcludedPoint::digest`]).
    pub fn excl(&self) -> Digest {
        self.excluded().digest()
    }

    /// The segment Disprove continues: `x`, or zero at [`Mode::None`]
    /// (`docs/shielded-csv-sigil-mac.md` §3.1).
    pub fn segment(&self) -> Digest {
        match self.mode {
            Mode::None => ZERO_DIGEST,
            Mode::Partial | Mode::Own => self.x,
        }
    }

    /// Commitment to this account state, its core hidden by `blind`: the
    /// proven record
    ///
    /// ```text
    /// cm = H_ACCOUNT(core ‖ excl ‖ ledger_state.root ‖ ledger_state.n ‖ mode)
    ///                                              // bytes 0–31, 32–63, 64–95, 96–103, 104
    /// ```
    ///
    /// (`docs/shielded-csv-sigil-mac.md` §3.1). An account transition's
    /// proof states it. **Protocol format.**
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        AccountStateCommitment(hash(
            kind::ACCOUNT,
            &[
                &self.core(blind),
                &self.excl(),
                &self.ledger_state.root,
                &self.ledger_state.n.to_le_bytes(),
                &[self.mode as u8],
            ],
        ))
    }

    /// A hash of the account state — identity, balance, and current
    /// nullifier digest, under [`tag::ACCOUNT_STATE_HASH`] — the base of the
    /// seeds a wallet picks ([`coin_seed`]). No proof opens it.
    pub fn hash(&self) -> [u8; 32] {
        hash(
            tag::ACCOUNT_STATE_HASH,
            &[&self.identity, &self.balance.0.to_le_bytes(), &self.nf_cur],
        )
    }

    /// The coins a Send of `payments` appends: one coin a payment and
    /// fillers in the slots left, each seeded with [`coin_seed`] of this
    /// state's hash and its index in the pending tree. A filler's seed is
    /// derived like a payment's, so a recipient's path cannot tell its leaf
    /// from a payment's.
    ///
    /// # Panics
    ///
    /// Past [`SEND_SLOTS`] payments.
    pub fn coins_for(&self, payments: &[(Address, Value)]) -> [Coin; SEND_SLOTS] {
        assert!(
            payments.len() <= SEND_SLOTS,
            "a Send has {SEND_SLOTS} slots"
        );
        let (hash, start) = (self.hash(), self.pending_root().n);
        let mut coins = [Coin::filler(); SEND_SLOTS];
        for (&(recipient, amount), coin) in payments.iter().zip(&mut coins) {
            (coin.recipient, coin.amount) = (recipient, amount);
        }
        for (slot, coin) in coins.iter_mut().enumerate() {
            coin.seed = coin_seed(hash, start + slot as u64, coin.recipient, coin.amount);
        }
        coins
    }

    /// Send `coins` (`docs/morps.md` §5): each
    /// amount debited, the coins' leaves appended to the pending tree
    /// through its frontier, and the mode set to none, the core changed
    /// (`docs/shielded-csv-sigil-mac.md` §6.6). Refused with the record
    /// unchanged.
    pub fn send(&mut self, coins: &[Coin; SEND_SLOTS]) -> Result<(), BalanceError> {
        let mut next = self.clone();
        for coin in coins {
            if !coin.amount.in_range() {
                return Err(BalanceError::Overflow);
            }
            next.balance = next
                .balance
                .checked_sub(coin.amount)
                .ok_or(BalanceError::InsufficientBalance)?;
            next.pending = next
                .pending
                .append(&coin.outgoing_leaf())
                .ok_or(BalanceError::PendingFull)?;
        }
        next.mode = Mode::None;
        *self = next;
        Ok(())
    }

    /// Receive `coin`, addressed to this account under `blind` and timed at
    /// `time`, crediting the balance, moving the ledger state to
    /// `ledger_state`, the newer of the two, and setting the mode to none
    /// (`docs/shielded-csv-sigil-mac.md` §6.6).
    ///
    /// The address check is an **identity-equality opening**:
    /// `coin.recipient` must equal `H_ADDRESS(identity ‖ blind)` for *this*
    /// account's pinned identity, with only the blind supplied by the caller,
    /// so knowing another account's identity and blinds does not let this
    /// account credit a coin addressed to them.
    ///
    /// Receiving the same coin twice is refused by non-inclusion of its ID
    /// in the received set, which `absence` must prove under the current
    /// root, appending at the set's next index
    /// ([`AccountState::received_absence`] produces it); a proof that does
    /// not — stale, malformed, or for another root — is refused as
    /// [`BalanceError::NotProvenUnreceived`].
    pub fn receive(
        &mut self,
        coin: &Coin,
        blind: &Digest,
        absence: &ReceivedAbsence,
        ledger_state: LedgerRef,
    ) -> Result<(), BalanceError> {
        self.credit(&Received::Sent(*coin), blind, absence, ledger_state)
    }

    /// [`Self::receive`] of a deposit coin, recorded under its deposit ID
    /// ([`Received::id`]): ReceiveDeposit's credit.
    pub fn receive_deposit(
        &mut self,
        coin: &Coin,
        blind: &Digest,
        absence: &ReceivedAbsence,
        ledger_state: LedgerRef,
    ) -> Result<(), BalanceError> {
        self.credit(&Received::Deposit(*coin), blind, absence, ledger_state)
    }

    /// The one credit of a received coin: see [`Self::receive`].
    pub(crate) fn credit(
        &mut self,
        received: &Received,
        blind: &Digest,
        absence: &ReceivedAbsence,
        ledger_state: LedgerRef,
    ) -> Result<(), BalanceError> {
        let coin = received.coin();
        if coin.recipient != Address::open(&self.identity, blind) {
            return Err(BalanceError::WrongRecipient);
        }
        let root = ReceivedCoins::root_after_insert(
            &self.received.root,
            self.received.n,
            &received.id(),
            absence,
        )
        .ok_or(BalanceError::NotProvenUnreceived)?;
        self.balance = self
            .balance
            .checked_add(coin.amount)
            .ok_or(BalanceError::Overflow)?;
        self.received = ReceivedCoinsRoot {
            root,
            n: self.received.n + 1,
        };
        self.ledger_state = ledger_state;
        self.mode = Mode::None;
        Ok(())
    }

    /// Exclude (`docs/shielded-csv-sigil-mac.md` §6.2): the anchor moves
    /// to `to`, the head to `q` and the ledger state to `ledger_state`, the
    /// newer of the two. The checks that make it valid are
    /// [`exclude`](crate::relations::state_transition::exclude)'s.
    pub fn exclude(&mut self, to: LedgerRef, ledger_state: LedgerRef, q: Digest) {
        self.anchor = to;
        self.ledger_state = ledger_state;
        self.q = q;
    }

    /// The ratchet once this state's sigil was published in `published`
    /// (`docs/shielded-csv-sigil-mac.md` §6.5): the pending tree's
    /// finalisation appended and the tree reset, the current key slot
    /// `(nf, c)` (the opening of [`Self::next_slot`]) and the next slot
    /// `next_slot`, the excluded point `(0, published, 0)`, mode none and
    /// `ledger_state` at `published`. Refused with the record unchanged
    /// when the finalisations are full. The checks that make it a valid
    /// ratchet are [`ratchet`](crate::relations::state_transition::ratchet)'s.
    pub fn ratchet(
        &mut self,
        (nf, c): (Digest, Digest),
        next_slot: Digest,
        published: LedgerRef,
    ) -> Result<(), BalanceError> {
        let finalisation = Finalisation {
            pending: self.pending_root(),
            published,
        };
        self.finalisations = self
            .finalisations
            .append(&finalisation.leaf())
            .ok_or(BalanceError::FinalisationsFull)?;
        self.pending = PendingFrontier::default();
        (self.nf_cur, self.c_cur, self.next_slot) = (nf, c, next_slot);
        (self.q, self.anchor, self.x) = (ZERO_DIGEST, published, ZERO_DIGEST);
        self.mode = Mode::None;
        self.ledger_state = published;
        Ok(())
    }

    /// Disprove (`docs/shielded-csv-sigil-mac.md` §6.3): the head, the
    /// segment and the mode a step folded to
    /// ([`Disproof::fold`](crate::relations::state_transition::disprove::Disproof::fold)).
    pub fn disprove(&mut self, q: Digest, x: Digest, mode: Mode) {
        (self.q, self.x, self.mode) = (q, x, mode);
    }

    /// Credit `amount` to the balance out of thin air — a bootstrap for the demo
    /// until there is a real deposit/bridge — and set the mode to none, as
    /// every change to the core does. Checked against overflow.
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.balance = self
            .balance
            .checked_add(amount)
            .ok_or(BalanceError::Overflow)?;
        self.mode = Mode::None;
        Ok(())
    }
}

/// The newer of two ledgers on one chain: the one with more blocks.
fn newer(a: LedgerRef, b: LedgerRef) -> LedgerRef {
    if b.n > a.n { b } else { a }
}

/// The account state: everything the owner holds for the account — its
/// committed [`AccountRecord`], the coins and finalisations behind the
/// record's trees, and the trees.
///
/// The trees are derived data: built once from the coins when the state is
/// opened ([`Self::new`]), then advanced in place with each transition, and
/// read for every absence proof and opening, so nothing rebuilds a tree from
/// the lists but an opening of a finalised batch. They are not serialised,
/// and equality ignores them (it compares the record and the lists, which
/// determine them). Debug shows the record and the list lengths. They sit
/// behind a lock that is never contended, so the state is `Sync` while the
/// trees' stores are not. A clone is an independent deep copy, trees
/// included, made without hashing.
///
/// It holds no key, no blind and no proof. A transition — [`Self::send`],
/// [`Self::receive`], [`Self::mint`], [`Self::exclude`],
/// [`Self::disprove`], [`Self::ratchet`] — moves the state in place and returns the witness its relation takes
/// beside the records; a refused one leaves the state unchanged. A caller
/// keeps the record from before the move to prove the move from, and
/// returns to it with [`Self::undo`] if the proof is refused.
pub struct AccountState {
    record: AccountRecord,
    /// The coins received, in order: what a fork rollback would read.
    received_coins: Vec<Received>,
    /// Every coin sent, fillers included, in sending order: each
    /// finalisation's batch in turn, then the pending tree's coins.
    sent_coins: Vec<Coin>,
    /// The finalisations, in order.
    finalisations: Vec<Finalisation>,
    /// The trees over them.
    trees: Mutex<Trees>,
}

/// The trees an [`AccountState`] keeps.
#[derive(Clone)]
struct Trees {
    /// The received set, rooted at the record's [`AccountRecord::received`].
    received: ReceivedCoins,
    /// The pending tree, whose frontier is the record's
    /// [`AccountRecord::pending`].
    pending: PendingCoins,
    /// The finalisations, whose frontier is the record's
    /// [`AccountRecord::finalisations`].
    finalisations: Finalisations,
}

/// The number of coins the finalised batches hold: where the pending tree's
/// coins start among the sent coins.
fn finalised_coins(finalisations: &[Finalisation]) -> usize {
    finalisations.iter().map(|f| f.pending.n as usize).sum()
}

/// The pending tree over `coins`.
fn pending_tree(coins: &[Coin]) -> PendingCoins {
    let mut tree = PendingCoins::default();
    tree.batch_append(coins.iter().map(Coin::outgoing_leaf));
    tree
}

impl Trees {
    /// The trees over these lists; `None` unless they are `record`'s.
    fn of(
        record: &AccountRecord,
        received_coins: &[Received],
        sent_coins: &[Coin],
        finalisations: &[Finalisation],
    ) -> Option<Self> {
        let pending_capacity = 1 << (2 * PENDING_DEPTH);
        let finalisations_capacity = 1 << (2 * FINALISATIONS_DEPTH);
        if received_coins.len() > ReceivedCoins::CAPACITY
            || finalisations.len() > finalisations_capacity
        {
            return None;
        }

        let mut pending = sent_coins;
        for finalisation in finalisations {
            let count = usize::try_from(finalisation.pending.n).ok()?;
            if count > pending_capacity {
                return None;
            }
            let (batch, rest) = pending.split_at_checked(count)?;
            if pending_tree(batch).reference_at(finalisation.pending.n)
                != Some((finalisation.pending.root, finalisation.pending.n))
            {
                return None;
            }
            pending = rest;
        }
        if pending.len() > pending_capacity {
            return None;
        }

        let mut received = ReceivedCoins::default();
        received.insert_all(received_coins.iter().map(Received::id).map(|id| (id, id)));
        if received.len() != received_coins.len() {
            return None;
        }
        let mut tree = Finalisations::default();
        tree.batch_append(finalisations.iter().map(Finalisation::leaf));
        let trees = Self {
            received,
            pending: pending_tree(pending),
            finalisations: tree,
        };
        trees.are_of(record).then_some(trees)
    }

    /// Whether these are `record`'s trees.
    fn are_of(&self, record: &AccountRecord) -> bool {
        record.received
            == (ReceivedCoinsRoot {
                root: self.received.get_root(),
                n: self.received.len() as u64 + 1,
            })
            && record.pending == self.pending.frontier()
            && record.finalisations == self.finalisations.frontier()
    }

    /// The trees behind `lock`, held exclusively. Nothing is left
    /// half-written under the lock, so a poisoned one holds whole trees.
    fn held(lock: &mut Mutex<Trees>) -> &mut Trees {
        lock.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AccountState {
    /// The state of `record` holding these lists, its trees built once from
    /// them; `None` unless the received set, the pending tree, every
    /// finalised batch and the finalisations agree with the record.
    pub fn new(
        record: AccountRecord,
        received_coins: Vec<Received>,
        sent_coins: Vec<Coin>,
        finalisations: Vec<Finalisation>,
    ) -> Option<Self> {
        let trees = Trees::of(&record, &received_coins, &sent_coins, &finalisations)?;
        Some(Self {
            record,
            received_coins,
            sent_coins,
            finalisations,
            trees: Mutex::new(trees),
        })
    }

    /// The committed record.
    pub fn record(&self) -> &AccountRecord {
        &self.record
    }

    /// The coins received, in order.
    pub fn received_coins(&self) -> &[Received] {
        &self.received_coins
    }

    /// Every coin sent, fillers included, in order.
    pub fn sent_coins(&self) -> &[Coin] {
        &self.sent_coins
    }

    /// The sent coins the finalisations hold, fillers included, in order.
    pub fn finalised_sent(&self) -> &[Coin] {
        &self.sent_coins[..finalised_coins(&self.finalisations)]
    }

    /// The sent coins of the pending tree, fillers included, in order.
    pub fn pending_sent(&self) -> &[Coin] {
        &self.sent_coins[finalised_coins(&self.finalisations)..]
    }

    /// The finalisations, in order.
    pub fn finalisations(&self) -> &[Finalisation] {
        &self.finalisations
    }

    /// Each finalisation in order with the sent coins its pending root binds.
    pub fn finalised_batches(&self) -> impl Iterator<Item = (&Finalisation, &[Coin])> {
        let mut remaining = self.sent_coins.as_slice();
        self.finalisations.iter().map(move |finalisation| {
            let (batch, rest) = remaining.split_at(finalisation.pending.n as usize);
            remaining = rest;
            (finalisation, batch)
        })
    }

    /// The trees, locked for reading.
    fn trees(&self) -> MutexGuard<'_, Trees> {
        // As in `Trees::held`: a poisoned lock holds whole trees.
        self.trees.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a coin with ID `id` has been received.
    pub fn has_received(&self, id: &CoinId) -> bool {
        self.trees().received.retrieve(id).is_some()
    }

    /// Non-inclusion of `id` in the received set, as the proof of its
    /// insert — the witness [`AccountRecord::receive`] and the receive
    /// relation take. `None` if a coin with that ID has been received, or
    /// the set is full.
    pub fn received_absence(&self, id: &CoinId) -> Option<ReceivedAbsence> {
        let trees = self.trees();
        trees
            .received
            .retrieve(id)
            .is_none()
            .then(|| trees.received.get_insert_proof(id))
            .flatten()
    }

    /// The opening of sent coin `index` (an index of [`Self::sent_coins`])
    /// in the pending tree it was sent into, the current one or a finalised
    /// batch's, which is rebuilt for it. `None` past the sent coins.
    pub fn sent_opening(&self, mut index: u64) -> Option<PendingOpening> {
        for (_, batch) in self.finalised_batches() {
            if index < batch.len() as u64 {
                return pending_tree(batch).get_inclusion_proof(&index);
            }
            index -= batch.len() as u64;
        }
        self.trees().pending.get_inclusion_proof(&index)
    }

    /// The openings of sent coins `indices`, in order, each the one
    /// [`Self::sent_opening`] gives, but rebuilding each finalised batch's
    /// tree at most once however many of its coins are asked for.
    pub fn sent_openings(&self, indices: &[u64]) -> Vec<Option<PendingOpening>> {
        // Each finalised batch with the index of its first sent coin.
        let mut batches = Vec::with_capacity(self.finalisations.len());
        let mut finalised = 0;
        for (_, batch) in self.finalised_batches() {
            batches.push((finalised, batch));
            finalised += batch.len() as u64;
        }
        let mut built: Vec<Option<PendingCoins>> = vec![None; batches.len()];
        let mut trees = None;
        indices
            .iter()
            .map(|&index| {
                if index < finalised {
                    // The last batch starting at or before `index`: the
                    // one holding it, since an empty batch holds nothing.
                    let k = batches.partition_point(|&(start, _)| start <= index) - 1;
                    let (start, batch) = batches[k];
                    built[k]
                        .get_or_insert_with(|| pending_tree(batch))
                        .get_inclusion_proof(&(index - start))
                } else {
                    trees
                        .get_or_insert_with(|| self.trees())
                        .pending
                        .get_inclusion_proof(&(index - finalised))
                }
            })
            .collect()
    }

    /// The opening of finalisation `index` in the finalisations tree — the
    /// witness a prepare proof of an old batch takes. `None` past them.
    pub fn finalisation_opening(&self, index: u64) -> Option<FinalisationOpening> {
        self.trees().finalisations.get_inclusion_proof(&index)
    }

    /// Send `payments` ([`AccountRecord::coins_for`],
    /// [`AccountRecord::send`]): the coins appended to the sent coins and
    /// the pending tree, and returned — the witness the Send relation takes.
    /// Refused with the state unchanged.
    ///
    /// # Panics
    ///
    /// Past [`SEND_SLOTS`] payments.
    pub fn send(
        &mut self,
        payments: &[(Address, Value)],
    ) -> Result<[Coin; SEND_SLOTS], BalanceError> {
        let coins = self.record.coins_for(payments);
        self.record.send(&coins)?;
        let trees = Trees::held(&mut self.trees);
        trees
            .pending
            .batch_append(coins.iter().map(Coin::outgoing_leaf));
        self.sent_coins.extend(coins);
        debug_assert!(
            trees.are_of(&self.record),
            "a send moves tree and record together"
        );
        Ok(coins)
    }

    /// Receive `coin`, addressed to this account under `blind` and timed at
    /// `time` ([`AccountRecord::receive`]), proven unreceived from the
    /// received set: the coin is inserted into the received coins and their
    /// set, the ledger state moved to the newer of it and `time`, and the
    /// absence proof the insert was made under returned — the witness the
    /// receive relation takes. A coin already received is refused as
    /// [`BalanceError::AlreadyReceived`], one past the set's capacity as
    /// [`BalanceError::ReceivedFull`]; any refusal leaves the state
    /// unchanged.
    pub fn receive(
        &mut self,
        coin: &Coin,
        blind: &Digest,
        time: LedgerRef,
    ) -> Result<ReceivedAbsence, BalanceError> {
        self.credit(Received::Sent(*coin), blind, time)
    }

    /// [`Self::receive`] of a deposit coin, under its deposit ID
    /// ([`AccountRecord::receive_deposit`]).
    pub fn receive_deposit(
        &mut self,
        coin: &Coin,
        blind: &Digest,
        time: LedgerRef,
    ) -> Result<ReceivedAbsence, BalanceError> {
        self.credit(Received::Deposit(*coin), blind, time)
    }

    /// The one credit of a received coin: see [`Self::receive`].
    fn credit(
        &mut self,
        received: Received,
        blind: &Digest,
        time: LedgerRef,
    ) -> Result<ReceivedAbsence, BalanceError> {
        let id = received.id();
        let trees = Trees::held(&mut self.trees);
        if trees.received.retrieve(&id).is_some() {
            return Err(BalanceError::AlreadyReceived);
        }
        let absence = trees
            .received
            .get_insert_proof(&id)
            .ok_or(BalanceError::ReceivedFull)?;
        let ledger_state = newer(self.record.ledger_state, time);
        self.record
            .credit(&received, blind, &absence, ledger_state)?;
        trees.received.insert(&id, &id);
        let anchored = received
            .coin()
            .anchored(crate::ledger::StateRoot::of(&time));
        self.received_coins.push(match received {
            Received::Sent(_) => Received::Sent(anchored),
            Received::Deposit(_) => Received::Deposit(anchored),
        });
        debug_assert!(
            trees.are_of(&self.record),
            "a receive moves set and record together"
        );
        Ok(absence)
    }

    /// Credit `amount` ([`AccountRecord::mint`]); refused with the state
    /// unchanged.
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.record.mint(amount)
    }

    /// Move the anchor to `to`, the head to `q`
    /// ([`Exclusion::head`](crate::relations::state_transition::exclude::Exclusion::head)),
    /// and the ledger state to the newer of the two
    /// ([`AccountRecord::exclude`]).
    pub fn exclude(&mut self, to: LedgerRef, q: Digest) {
        let ledger_state = newer(self.record.ledger_state, to);
        self.record.exclude(to, ledger_state, q);
    }

    /// Move the head, the segment and the mode to what a Disprove step
    /// folded them to ([`AccountRecord::disprove`]).
    pub fn disprove(&mut self, q: Digest, x: Digest, mode: Mode) {
        self.record.disprove(q, x, mode);
    }

    /// Ratchet on a publication in `published` ([`AccountRecord::ratchet`]):
    /// the finalisation appended to the finalisations and their tree, and
    /// the pending tree started afresh. Refused with the state unchanged.
    pub fn ratchet(
        &mut self,
        current: (Digest, Digest),
        next_slot: Digest,
        published: LedgerRef,
    ) -> Result<(), BalanceError> {
        let finalisation = Finalisation {
            pending: self.record.pending_root(),
            published,
        };
        self.record.ratchet(current, next_slot, published)?;
        let trees = Trees::held(&mut self.trees);
        trees.finalisations.append(finalisation.leaf());
        trees.pending = PendingCoins::default();
        self.finalisations.push(finalisation);
        debug_assert!(
            trees.are_of(&self.record),
            "a ratchet moves trees and record together"
        );
        Ok(())
    }

    /// Return to `prior`, the record this state held before its last
    /// transition, the coins and finalisation that transition added removed
    /// from the lists and their trees: a finalisation past `prior`'s count
    /// (its batch pending again), the sent coins past `prior`'s pending
    /// count, and the last received coin when `prior`'s received set is not
    /// the one held. A transition followed by moves of the record alone is
    /// undone by one call to the record before it. `prior` must be a record
    /// this state held, after which it received at most one coin.
    pub fn undo(&mut self, prior: AccountRecord) {
        let trees = Trees::held(&mut self.trees);
        let finalised = prior.finalised_count() as usize;
        if finalised < self.finalisations.len() {
            self.finalisations.truncate(finalised);
            trees
                .finalisations
                .truncate_to(finalised as u64)
                .expect("an in-memory tree truncates to an earlier size");
        }
        let start = finalised_coins(&self.finalisations);
        self.sent_coins
            .truncate(start + prior.pending_root().n as usize);
        if trees.pending.frontier() != prior.pending {
            trees.pending = pending_tree(&self.sent_coins[start..]);
        }
        if prior.received != self.record.received {
            let coin = self.received_coins.pop().expect("a received coin to undo");
            trees.received.remove(&coin.id());
        }
        debug_assert!(
            trees.are_of(&prior),
            "an undo returns to a record this state held"
        );
        self.record = prior;
    }
}

/// An independent deep copy: the record, the lists, and the trees, copied
/// without hashing.
impl Clone for AccountState {
    fn clone(&self) -> Self {
        Self {
            record: self.record.clone(),
            received_coins: self.received_coins.clone(),
            sent_coins: self.sent_coins.clone(),
            finalisations: self.finalisations.clone(),
            trees: Mutex::new(self.trees().clone()),
        }
    }
}

/// Equal when the records and the lists are: the trees are functions of
/// them.
impl PartialEq for AccountState {
    fn eq(&self, other: &Self) -> bool {
        self.record == other.record
            && self.received_coins == other.received_coins
            && self.sent_coins == other.sent_coins
            && self.finalisations == other.finalisations
    }
}

impl Eq for AccountState {}

impl std::fmt::Debug for AccountState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountState")
            .field("record", &self.record)
            .field("received_coins", &self.received_coins.len())
            .field("sent_coins", &self.sent_coins.len())
            .field("finalisations", &self.finalisations.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::accumulator::InclusionAccumulator;
    use crate::resource::id::IDSeed;

    fn state() -> AccountRecord {
        crate::testing::genesis_account_state()
    }

    fn ledger(n: u64) -> LedgerRef {
        LedgerRef {
            root: [n as u8; 32],
            n,
        }
    }

    fn to(i: u8, amount: u64) -> (Address, Value) {
        (Address([i; 32]), Value(amount))
    }

    /// A send appends its sixteen slots to the pending tree and its frontier
    /// together, fillers after the payments, and each coin opens at its own
    /// index under the pending root. An undo returns to the state before,
    /// and a clone moves on its own.
    #[test]
    fn sending_appends_sixteen_slots_to_the_pending_tree() {
        let mut s =
            AccountState::new(state(), Vec::new(), Vec::new(), Vec::new()).expect("no coins");
        assert_eq!(s.record().pending_root().n, 0);
        assert_eq!(s.record().received, ReceivedCoinsRoot::empty());
        assert_eq!(s.sent_opening(0), None);

        s.mint(Value(10)).unwrap();
        let minted = s.clone();
        // A refused send leaves the state as it was.
        assert_eq!(s.send(&[to(2, 11)]), Err(BalanceError::InsufficientBalance));
        assert_eq!(
            s.send(&[to(2, crate::parameters::MAX_MONEY + 1)]),
            Err(BalanceError::Overflow)
        );
        assert_eq!(s, minted);
        let first = s.send(&[to(2, 1), to(3, 2)]).unwrap();
        assert_eq!(first[0].amount, Value(1));
        // Fillers carry derived seeds, so no two leaves of the Send are equal.
        for filler in &first[2..] {
            assert_eq!(
                (filler.recipient, filler.amount),
                (Coin::filler().recipient, Value(0))
            );
        }
        let leaves: std::collections::BTreeSet<_> = first.iter().map(Coin::outgoing_leaf).collect();
        assert_eq!(leaves.len(), SEND_SLOTS);
        assert_eq!(s.record().balance, Value(7));
        assert_eq!(s.record().pending_root().n, SEND_SLOTS as u64);
        let one = s.clone();
        let second = s.send(&[to(2, 1)]).unwrap();
        // The same terms in a later send take another seed.
        assert_ne!(second[0].seed, first[0].seed);
        let two = s;
        assert_eq!(two.sent_coins().len(), 2 * SEND_SLOTS);

        let root = two.record().pending_root();
        for (index, coin) in two.sent_coins().iter().enumerate() {
            let opening = two.sent_opening(index as u64).expect("sent");
            assert!(root.opens(&coin.outgoing_leaf(), &opening));
        }
        assert!(!root.opens(&first[1].outgoing_leaf(), &two.sent_opening(0).unwrap()));

        // Undone, the send is as if never made.
        let mut undone = two.clone();
        undone.undo(one.record().clone());
        assert_eq!(undone, one);
        assert_eq!(undone.send(&[to(2, 1)]), Ok(second));
        assert_eq!(undone, two);

        // Reopened from its record and lists, the state is the same one.
        let reopened = AccountState::new(
            two.record().clone(),
            Vec::new(),
            two.sent_coins().to_vec(),
            Vec::new(),
        )
        .expect("its coins");
        assert_eq!(reopened, two);
        // Lists that are not the record's are refused.
        let mut swapped = two.sent_coins().to_vec();
        swapped.swap(0, 1);
        assert!(AccountState::new(two.record().clone(), Vec::new(), swapped, Vec::new()).is_none());
        assert!(
            AccountState::new(
                two.record().clone(),
                vec![Received::Sent(first[0])],
                two.sent_coins().to_vec(),
                Vec::new()
            )
            .is_none()
        );
    }

    /// A ratchet appends the pending tree's finalisation and starts the tree
    /// afresh; a coin of the finalised batch still opens under the batch's
    /// root, and the finalisation under the finalisations' root. An undo
    /// makes the batch pending again.
    #[test]
    fn a_ratchet_finalises_the_pending_tree() {
        let mut s =
            AccountState::new(state(), Vec::new(), Vec::new(), Vec::new()).expect("no coins");
        s.mint(Value(10)).unwrap();
        let coins = s.send(&[to(2, 1)]).unwrap();
        let sent = s.clone();
        let batch = s.record().pending_root();
        s.disprove([4; 32], [5; 32], Mode::Own);
        s.ratchet(([7; 32], [8; 32]), [9; 32], ledger(3)).unwrap();
        assert_eq!(
            (s.record().nf_cur, s.record().c_cur, s.record().next_slot),
            ([7; 32], [8; 32], [9; 32])
        );
        assert_eq!(
            s.record().excluded(),
            ExcludedPoint {
                q: ZERO_DIGEST,
                anchor: ledger(3),
                x: ZERO_DIGEST
            }
        );
        assert_eq!(
            (s.record().mode, s.record().ledger_state),
            (Mode::None, ledger(3))
        );
        assert_eq!(s.record().pending_root().n, 0);
        assert_eq!(s.record().finalised_count(), 1);
        let finalisation = Finalisation {
            pending: batch,
            published: ledger(3),
        };
        assert_eq!(s.finalisations(), &[finalisation]);
        assert!(Finalisations::verify_inclusion_at(
            &s.record().finalisations.root(),
            &finalisation.leaf(),
            0,
            &s.finalisation_opening(0).unwrap()
        ));
        assert!(batch.opens(&coins[0].outgoing_leaf(), &s.sent_opening(0).unwrap()));

        // A later send fills a new pending tree; the old coins still open
        // under their batch.
        let later = s.send(&[to(4, 2)]).unwrap();
        assert!(s.record().pending_root().opens(
            &later[0].outgoing_leaf(),
            &s.sent_opening(SEND_SLOTS as u64).unwrap()
        ));
        assert!(batch.opens(&coins[0].outgoing_leaf(), &s.sent_opening(0).unwrap()));
        assert_eq!(
            AccountState::new(
                s.record().clone(),
                Vec::new(),
                s.sent_coins().to_vec(),
                s.finalisations().to_vec()
            ),
            Some(s.clone())
        );

        let mut undone = s.clone();
        let ratcheted = {
            let mut r = sent.clone();
            r.disprove([4; 32], [5; 32], Mode::Own);
            r.ratchet(([7; 32], [8; 32]), [9; 32], ledger(3)).unwrap();
            r
        };
        undone.undo(ratcheted.record().clone());
        assert_eq!(undone, ratcheted);
        undone.undo(sent.record().clone());
        assert_eq!(undone, sent);
    }

    /// Openings asked for together, across finalised batches, an empty one
    /// among them, and the pending tree, in any order and with repeats, are
    /// each the one asked for alone.
    #[test]
    fn sent_openings_match_each_sent_opening_across_batches() {
        let mut s =
            AccountState::new(state(), Vec::new(), Vec::new(), Vec::new()).expect("no coins");
        s.mint(Value(100)).unwrap();
        for (round, sends) in [2, 0, 1, 3].into_iter().enumerate() {
            for i in 0..sends {
                s.send(&[to(2 + i, 1)]).unwrap();
            }
            let round = round as u64;
            s.disprove([10 + round as u8; 32], [20; 32], Mode::Own);
            s.ratchet(([30; 32], [40; 32]), [50; 32], ledger(round + 1))
                .unwrap();
        }
        s.send(&[to(9, 1)]).unwrap();
        s.send(&[to(9, 2)]).unwrap();
        let sent = s.sent_coins().len() as u64;
        assert_eq!(sent, 8 * SEND_SLOTS as u64);
        assert_eq!(s.finalisations().len(), 4);
        let slots = SEND_SLOTS as u64;
        let mut indices: Vec<u64> = (0..sent).rev().collect();
        indices.extend([
            0,
            2 * slots,
            3 * slots - 1,
            6 * slots,
            sent - 1,
            sent,
            sent + 5,
        ]);
        let expected: Vec<_> = indices.iter().map(|&i| s.sent_opening(i)).collect();
        assert_eq!(s.sent_openings(&indices), expected);
        assert!(expected[..sent as usize].iter().all(Option::is_some));
        assert_eq!(expected[expected.len() - 2..], [None, None]);
        assert!(s.sent_openings(&[]).is_empty());
    }

    /// A receive inserts the coin's ID by its absence proof and moves the
    /// ledger state to the newer ledger; a second receive of the coin, a
    /// stale proof, or one appending elsewhere is refused. An undo removes
    /// the coin again.
    #[test]
    fn receiving_inserts_by_the_absence_proof() {
        let s = AccountState::new(state(), Vec::new(), Vec::new(), Vec::new()).expect("no coins");
        let blind = IDSeed([6u8; 32]).address_blind(0);
        let mine = Address::open(&s.record().identity, &blind);
        let coin = |i: u8, amount| Coin {
            seed: [i; 32],
            recipient: mine,
            amount: Value(amount),
            anchor: crate::ledger::StateRoot::empty(),
        };
        let (first, second) = (coin(4, 4), coin(5, 5));
        let absent = s.received_absence(&first.id()).expect("nothing received");
        let mut one = s.clone();
        assert_eq!(one.receive(&first, &blind, ledger(5)), Ok(absent.clone()));
        assert_eq!(one.record().balance, Value(4));
        assert_eq!(one.record().ledger_state, ledger(5));
        assert_eq!(one.record().received.n, 2);

        // Received: no absence proof exists, and the old one is stale.
        assert_eq!(one.received_absence(&first.id()), None);
        assert_eq!(
            one.receive(&first, &blind, ledger(5)),
            Err(BalanceError::AlreadyReceived)
        );
        let mut record = one.record().clone();
        assert_eq!(
            record.receive(&first, &blind, &absent, ledger(5)),
            Err(BalanceError::NotProvenUnreceived)
        );
        // The same seed under other terms is the same coin.
        assert_eq!(
            one.receive(&coin(4, 40), &blind, ledger(5)),
            Err(BalanceError::AlreadyReceived)
        );
        // A proof of the right gap appending past the set's next index is
        // refused.
        let mut skipping = one.received_absence(&second.id()).unwrap();
        skipping.append.index += 1;
        assert_eq!(
            record.receive(&second, &blind, &skipping, ledger(5)),
            Err(BalanceError::NotProvenUnreceived)
        );

        // An older ledger does not move the ledger state back.
        let mut two = one.clone();
        two.receive(&second, &blind, ledger(2)).unwrap();
        assert_eq!(two.record().ledger_state, ledger(5));
        assert_eq!(two.record().balance, Value(9));
        assert_eq!(
            AccountState::new(
                two.record().clone(),
                two.received_coins().to_vec(),
                Vec::new(),
                Vec::new()
            ),
            Some(two.clone())
        );
        // Addressed elsewhere: refused before the set is touched.
        let before = two.clone();
        let stranger = Coin {
            recipient: Address([2; 32]),
            ..coin(6, 1)
        };
        assert_eq!(
            two.receive(&stranger, &blind, ledger(5)),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(two, before);

        two.undo(one.record().clone());
        assert_eq!(two, one);
        assert_eq!(
            two.received_absence(&second.id()),
            one.received_absence(&second.id())
        );
    }

    /// The pending tree holds whole Sends up to its last position: the Send
    /// that would overrun it is refused with a typed error.
    #[test]
    fn a_full_pending_tree_refuses_a_send() {
        let mut record = state();
        let fillers = [Coin::filler(); SEND_SLOTS];
        let capacity = 1u64 << (2 * crate::parameters::PENDING_DEPTH);
        for _ in 0..capacity / SEND_SLOTS as u64 {
            record.send(&fillers).unwrap();
        }
        assert_eq!(record.pending_root().n, capacity);
        let full = record.clone();
        assert_eq!(record.send(&fillers), Err(BalanceError::PendingFull));
        assert_eq!(record, full);
    }

    /// Amounts are bounded by `MAX_MONEY` on top of never wrapping: a mint or
    /// a receive that would exceed it is refused, as is a coin worth more.
    #[test]
    fn amounts_are_bounded_by_max_money() {
        use crate::parameters::MAX_MONEY;
        let mut s = state();
        s.mint(Value(MAX_MONEY)).unwrap();
        assert_eq!(s.mint(Value(1)), Err(BalanceError::Overflow));
        let coins = s.coins_for(&[to(2, MAX_MONEY + 1)]);
        assert_eq!(s.send(&coins), Err(BalanceError::Overflow));
        // Zero is a permitted value.
        s.send(&s.coins_for(&[to(2, 0)])).unwrap();
        assert_eq!(s.balance, Value(MAX_MONEY));
    }

    /// The commitment binds every field of the core, the excluded point,
    /// the ledger state, the mode and the blind; a sigil's core binds the
    /// core's fields and the blind alone.
    #[test]
    fn the_commitment_binds_every_record_field() {
        let mut s = state();
        s.mint(Value(10)).unwrap();
        s.send(&s.coins_for(&[to(2, 1)])).unwrap();
        let (base, core) = (s.commit(7), s.core(7));
        assert_eq!(s.clone().commit(7), base);
        assert_ne!(s.commit(8), base);
        assert_ne!(s.core(8), core);
        let in_core: [fn(&mut AccountRecord); 8] = [
            |r| r.identity[0] ^= 1,
            |r| r.nf_cur[0] ^= 1,
            |r| r.c_cur[0] ^= 1,
            |r| r.next_slot[0] ^= 1,
            |r| r.finalisations = r.finalisations.append(&[1; 32]).unwrap(),
            |r| r.received.n += 1,
            |r| r.pending = PendingFrontier::default(),
            |r| r.balance = Value(r.balance.0 + 1),
        ];
        let outside: [fn(&mut AccountRecord); 6] = [
            |r| r.ledger_state.n += 1,
            |r| r.q[0] ^= 1,
            |r| r.anchor.root[0] ^= 1,
            |r| r.anchor.n += 1,
            |r| r.x[0] ^= 1,
            |r| r.mode = Mode::Partial,
        ];
        for change in in_core {
            let mut changed = s.clone();
            change(&mut changed);
            assert_ne!(changed.commit(7), base);
            assert_ne!(changed.core(7), core);
        }
        for change in outside {
            let mut changed = s.clone();
            change(&mut changed);
            assert_ne!(changed.commit(7), base);
            assert_eq!(changed.core(7), core);
        }
    }

    /// Send, receive and mint set the mode to none; exclude and disprove
    /// leave the core alone.
    #[test]
    fn a_change_to_the_core_clears_the_mode() {
        let blind = IDSeed([6u8; 32]).address_blind(0);
        let mut s = AccountState::new(state(), Vec::new(), Vec::new(), Vec::new()).unwrap();
        let mine = Address::open(&s.record().identity, &blind);
        s.disprove([1; 32], [2; 32], Mode::Own);
        let core = s.record().core(7);
        s.exclude(ledger(4), [3; 32]);
        assert_eq!(s.record().core(7), core);
        assert_eq!((s.record().q, s.record().mode), ([3; 32], Mode::Own));
        s.mint(Value(10)).unwrap();
        assert_eq!(s.record().mode, Mode::None);
        s.disprove([1; 32], [2; 32], Mode::Partial);
        s.send(&[to(2, 1)]).unwrap();
        assert_eq!(s.record().mode, Mode::None);
        s.disprove([1; 32], [2; 32], Mode::Own);
        let coin = Coin {
            seed: [4; 32],
            recipient: mine,
            amount: Value(4),
            anchor: crate::ledger::StateRoot::empty(),
        };
        s.receive(&coin, &blind, ledger(5)).unwrap();
        assert_eq!(s.record().mode, Mode::None);
        // The segment is read as zero at mode none, and kept as it is.
        assert_eq!((s.record().x, s.record().segment()), ([2; 32], ZERO_DIGEST));
    }
}
