//! The account state and its committed record — the live, shipping account
//! model.
//!
//! [`AccountRecord`] is the data that is committed and proven: owner, the
//! ephemeral public keys in flight, balance, the roots of the two coin
//! accumulators, and the ledger anchors. It carries no private key — the
//! wallet re-derives those from its seed and rotation index.
//!
//! [`AccountState`] is everything the owner holds for the account: the
//! record, the coins behind its two roots, and the trees over those coins,
//! kept built. The shipping `Wallet` owns one and drives it (`send`,
//! `receive`, `mint`, `update_ledger_state`, `ratchet`: one method a
//! transition, each moving the state in place and returning the witness its
//! relation takes, and [`AccountState::undo`] back to the prior record when
//! the proof is refused), and takes from it the witnesses the relations
//! need.
//!
//! The exploratory trait-model wiring around the record — `impl State`,
//! [`Validator`](crate::state::ledger::Validator), and the genesis/transition
//! stubs — lives in [`crate::state`], the seam for the future PCD circuits.

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::claim::coin::{Coin, CoinId, ReceivedCoinsRoot, SentCoinsRoot, coin_identifier};
use crate::claim::sigil::AccountStateCommitment;
use crate::hash::{Digest, hash_bytes};
use crate::ledger::StateRoot;
use crate::ledger::accumulator::{
    Accumulator, AppendOnlyAccumulator, NonInclusionAccumulator, ReceivedAbsence, ReceivedCoins,
    RemovableAccumulator, SentCoins, SentFrontier, SentOpening,
};
use crate::resource::id::{Address, PublicKey, tag};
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
    /// The proof offered does not show the coin's identifier absent from the
    /// received accumulator under its current root.
    NotProvenUnreceived,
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
        };
        f.write_str(msg)
    }
}

impl std::error::Error for BalanceError {}

/// The committed account record: the data that is persisted and proven, and
/// what [`Self::commit`] hashes.
///
/// It holds **no private key**. Two ephemeral keys pass through it as public
/// halves — [`Self::pubkey`] (exposed by this state's own spend) and
/// [`Self::nullifier_pubkey`] (the one after) — while the secrets stay with
/// whoever can derive them: the wallet, from its seed and rotation index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    /// The account's **identity**: its account id `H(0x01 ‖ accumulator ‖ P ‖
    /// salt)` ([`IDSeed::identity`](crate::resource::id::IDSeed::identity)),
    /// which all of its addresses open to.
    ///
    /// This is one pinned value, not one address — an account has arbitrarily
    /// many diversified addresses, and each is `H(identity ‖ blind_i)`. Pinning
    /// the identity in the committed state is what makes the receive check an
    /// *equality against this account* rather than "any opening the caller can
    /// produce"; see [`Self::receive`].
    pub identity: Digest,
    /// Account balance in the current account state.
    pub balance: Value,
    /// The ephemeral public key this state's own spend exposes — the
    /// nullifier the next sigil publishes.
    ///
    /// With [`Self::nullifier_pubkey`] this is the front of the account's key
    /// schedule: spending next, and upcoming. Each ratchet shifts them down
    /// one slot. The key this state's own spend just exposed is not carried
    /// here — it is recoverable from the wallet's seed and rotation index
    /// (see `Wallet::last_nullifier`).
    pub pubkey: PublicKey,
    /// The ephemeral public key that succeeds [`Self::pubkey`] — promoted to
    /// `pubkey` at the next ratchet, and exposed by the spend after this one.
    ///
    /// Naming a key one state before it is exposed is what gives it a provable
    /// birth point: by the time a sigil reveals it, an earlier committed state
    /// already contained it, so the exclusion range proving it unspent starts
    /// somewhere both sides can pin.
    ///
    /// Only the public half is here: no relation uses a private key. The
    /// wallet re-derives the whole schedule from its seed and rotation index
    /// (`IDSeed::ephemeral_privkey`).
    pub nullifier_pubkey: PublicKey,
    /// The latest ledger root this account knows of. Moves only forward, and
    /// only against a proof that the new root contains it — the spec's
    /// *"constrain `σ.ledgerState` to be in the history of `ℓ`"*, checked by
    /// `check_ledger_state_advance` in
    /// [`update_ledger_state`](crate::relations::state_transition::update_ledger_state)
    /// wherever it moves.
    pub ledger_state: StateRoot,
    /// The ledger root in which this account state was finalised — the
    /// spec's `anchor`. A lifetime exclusion (non-inclusion) proof for the key
    /// this state exposes starts here: the key cannot have appeared any
    /// earlier than the point this state itself was finalised.
    ///
    /// A finalising transition sets this and [`Self::ledger_state`] to the
    /// same root, the one the publication proof of its sigil is itself
    /// verified against (`Π_publish.ledgerState`): publishing is both the
    /// account's finalisation and the moment it demonstrably learns of that
    /// root.
    ///
    /// The genesis account has no finalisation via a published sigil, so this
    /// is instead the `ledger_accumulator` its `id` is bound to (again the
    /// same value as `ledger_state`) — the point the account cannot have
    /// existed any earlier than, per the ID binding.
    pub anchor: StateRoot,
    /// The root of the received-coins accumulator — the spec's
    /// `incomingCoinAccumulator`: a sparse Merkle tree keyed by coin
    /// identifier and holding each coin's whole leaf, so a repeated
    /// identifier is refused by non-inclusion whatever payee or time it is
    /// presented with, and every received coin's terms and time stay bound: a
    /// fork rollback has to find which credits sat in the rolled-back
    /// history, and it is the coin's time that says so. Updated from a
    /// non-inclusion proof ([`Self::receive`]); the coins themselves are the
    /// [`AccountState`]'s.
    pub received: ReceivedCoinsRoot,
    /// The sent-coins accumulator — the spec's `sentCoins` and
    /// `finalisedOutgoingCoins` in one append-only MMR over every coin this
    /// account has sent, in sending order — reduced to its frontier
    /// ([`SentFrontier`], the MMR's peaks): the root in the form that admits
    /// an append, so a coin is added without the list ([`Self::send`]). The commitment binds the
    /// bagged root ([`Self::sent_root`]); a coin proof opens one leaf against
    /// it. A leaf never changes once appended.
    pub sent: SentFrontier,
    /// How many leading sent coins are finalised: a ratchet sets it to the
    /// sent count, and nothing else moves it. The coins at index
    /// `< finalised_index` have been published on-chain in a sigil this
    /// account has ratcheted on, and a coin proof shows a coin's index below
    /// this to show it finalised; those at or beyond it are the spec's
    /// unfinalised `sentCoins`.
    pub finalised_index: u64,
}

impl AccountRecord {
    /// The genesis state for `identity`: zero balance, no coins, `anchor` and
    /// `ledger_state` both set to `ledger_state` — there is no previous
    /// finalisation to distinguish them yet.
    ///
    /// `pubkey` is the key this state's own spend exposes — the genesis key
    /// `identity` binds — and `upcoming` the key that succeeds it. Both come
    /// from the account's key schedule
    /// ([`IDSeed::ephemeral_privkey`](crate::resource::id::IDSeed::ephemeral_privkey)),
    /// which the wallet re-derives at will; only the public halves are state.
    pub fn genesis(
        identity: Digest,
        pubkey: PublicKey,
        upcoming: PublicKey,
        ledger_state: StateRoot,
    ) -> Self {
        Self {
            identity,
            balance: Value::default(),
            pubkey,
            nullifier_pubkey: upcoming,
            ledger_state,
            anchor: ledger_state,
            received: ReceivedCoinsRoot::empty(),
            sent: SentFrontier::default(),
            finalised_index: 0,
        }
    }

    /// The root of the received-coins accumulator ([`Self::received`]).
    pub fn received_root(&self) -> ReceivedCoinsRoot {
        self.received
    }

    /// The root of the sent-coins accumulator: the peaks bagged. The empty
    /// root when nothing has been sent.
    pub fn sent_root(&self) -> SentCoinsRoot {
        SentCoinsRoot(SentCoins::frontier_root(&self.sent))
    }

    /// How many coins this account has sent — the index the next one takes.
    pub fn sent_count(&self) -> u64 {
        SentCoins::frontier_len(&self.sent)
    }

    /// Commitment to this account state, hidden by `blind`. It binds the
    /// identity, balance, current and successor public keys, latest ledger
    /// root, account anchor, received and sent coin roots, and finalised index.
    /// A sigil signs this commitment, and an account transition uses it in
    /// its output proof statement.
    ///
    /// Every field is fixed-width, so the preimage needs no framing beyond
    /// its tag ([`tag::ACCOUNT_COMMITMENT`]) and the length prefix the hash
    /// itself applies.
    ///
    /// `blind` hides the *state*, and is a different secret from the per-index
    /// address blinds
    /// ([`IDSeed::address_blind`](crate::resource::id::IDSeed::address_blind)).
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        let mut preimage = Vec::with_capacity(
            1 // tag
            + 32 // identity
            + 8 // balance
            + 32 // pubkey
            + 32 // nullifier_pubkey
            + 32 // ledger_state
            + 32 // anchor
            + 2 * 32 // coin accumulator roots
            + 8 // finalised_index
            + 16, // blind
        );
        preimage.push(tag::ACCOUNT_COMMITMENT);
        preimage.extend_from_slice(&self.identity);
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.pubkey.to_bytes());
        preimage.extend_from_slice(&self.nullifier_pubkey.to_bytes());
        preimage.extend_from_slice(&self.ledger_state.digest());
        preimage.extend_from_slice(&self.anchor.digest());
        preimage.extend_from_slice(&self.received_root().digest());
        preimage.extend_from_slice(&self.sent_root().digest());
        preimage.extend_from_slice(&self.finalised_index.to_le_bytes());
        preimage.extend_from_slice(&blind.to_le_bytes());
        AccountStateCommitment(hash_bytes(&preimage))
    }

    /// A hash of the account state — identity, balance, and current public
    /// key, under [`tag::ACCOUNT_STATE_HASH`] — used as the base preimage for
    /// coin identifiers.
    pub fn hash(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(73);
        preimage.push(tag::ACCOUNT_STATE_HASH);
        preimage.extend_from_slice(&self.identity);
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.pubkey.to_bytes());
        hash_bytes(&preimage)
    }

    /// Move `ledger_state` to `root`, every other field kept: the spec's
    /// *Update ledger state*. That `root` extends the one held is the
    /// caller's to prove
    /// ([`update_ledger_state`](crate::relations::state_transition::update_ledger_state)).
    pub fn update_ledger_state(&mut self, root: StateRoot) {
        self.ledger_state = root;
    }

    /// The ratchet once this state's sigil landed under `published_at`: the
    /// key schedule shifts down one slot (`pubkey` takes `nullifier_pubkey`,
    /// and `upcoming` follows it), `anchor` and `ledger_state` both move to
    /// `published_at`, and every coin sent so far is finalised. The checks
    /// that make it a valid ratchet are
    /// [`ratchet`](crate::relations::state_transition::ratchet)'s.
    pub fn ratchet(&mut self, upcoming: PublicKey, published_at: StateRoot) {
        self.pubkey = self.nullifier_pubkey;
        self.nullifier_pubkey = upcoming;
        self.anchor = published_at;
        self.ledger_state = published_at;
        self.finalised_index = self.sent_count();
    }

    /// Credit `amount` to the balance out of thin air — a bootstrap for the demo
    /// until there is a real deposit/bridge. Checked against overflow.
    pub fn mint(&mut self, amount: Value) -> Result<(), BalanceError> {
        self.balance = self
            .balance
            .checked_add(amount)
            .ok_or(BalanceError::Overflow)?;
        Ok(())
    }

    /// Spend `amount` to `recipient`, debiting the balance and returning the
    /// coin. Its identifier binds the post-debit account-state hash, the coin's
    /// index, and the payee and amount — see [`coin_identifier`]. The coin's
    /// leaf is appended to the sent accumulator through its frontier; the
    /// coin itself is the caller's to keep.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        if !amount.in_range() {
            return Err(BalanceError::Overflow);
        }
        self.balance = self
            .balance
            .checked_sub(amount)
            .ok_or(BalanceError::InsufficientBalance)?;
        let identifier = coin_identifier(self.hash(), self.sent_count(), recipient, amount);
        let coin = Coin {
            identifier,
            recipient,
            amount,
            // A sent coin is never timed in its sender's accumulator.
            anchor: crate::ledger::StateRoot::empty(),
        };
        self.sent = SentCoins::root_after_append(
            &self.sent_root().digest(),
            &coin.outgoing_leaf(),
            &self.sent,
        )
        .expect("a state's sent frontier is its sent root's")
        .1;
        Ok(coin)
    }

    /// Receive a coin addressed to this account under `blind`,
    /// crediting the balance. Rejects a coin for another account or one
    /// already received.
    ///
    /// The check is the spec's transition-4 condition — *"verify recipient:
    /// Address belongs to current account"* — as an **identity-equality
    /// opening**: `coin.recipient` must equal `H_bid(identity, blind)` for
    /// *this* account's pinned identity, with only the blind supplied by the
    /// caller.
    ///
    /// That shape is deliberate. Knowing another account's identity digest and
    /// blinds does not let this account credit a coin addressed to them: the
    /// identity half is read from the state being mutated, never from the
    /// caller. Knowledge is not the credential — the account being credited is.
    /// (A wallet finds the right `blind` by scanning the indices it has issued;
    /// see the wallet's `receive`.)
    ///
    /// Receiving the *same* coin twice is a separate check — non-inclusion
    /// of the coin's identifier in the received accumulator, which `absence`
    /// must prove under the current root ([`AccountState::received_absence`]
    /// produces it from the coins the account holds). The same proof then yields the
    /// root with the coin's leaf inserted. A coin is the same coin by its
    /// identifier, whatever address or time it is presented with; a proof
    /// that does not show the identifier absent — stale, malformed, or for
    /// another root — is refused as [`BalanceError::NotProvenUnreceived`].
    pub fn receive(
        &mut self,
        coin: &Coin,
        blind: &Digest,
        absence: &ReceivedAbsence,
    ) -> Result<(), BalanceError> {
        if coin.recipient != Address::open(&self.identity, blind) {
            return Err(BalanceError::WrongRecipient);
        }
        let received = ReceivedCoins::root_after_insert(
            &self.received.digest(),
            &ReceivedCoins::key_of(&coin.identifier),
            &coin.received_leaf(),
            absence,
        )
        .ok_or(BalanceError::NotProvenUnreceived)?;
        self.balance = self
            .balance
            .checked_add(coin.amount)
            .ok_or(BalanceError::Overflow)?;
        self.received = ReceivedCoinsRoot(received);
        Ok(())
    }
}

/// The account state: everything the owner holds for the account — its
/// committed [`AccountRecord`], the coins behind the record's two roots, and
/// the trees over those coins.
///
/// The trees are derived data: built once from the coins when the state is
/// opened ([`Self::new`]), then advanced in place with each coin sent or
/// received, and read for every absence proof and opening, so nothing
/// rebuilds a tree from the coin lists. They are not serialised, and
/// equality ignores them (it compares the record and the coins, which
/// determine them). Debug shows the record and the coin counts, not the
/// coins. They sit behind a lock that is never contended, so the state is
/// `Sync` while the trees' stores are not. A clone is an independent deep
/// copy, trees included, made without hashing.
///
/// It holds no private key, no blind and no proof. A transition —
/// [`Self::send`], [`Self::receive`], [`Self::mint`],
/// [`Self::update_ledger_state`], [`Self::ratchet`] — moves the state in
/// place and returns the witness its relation takes beside the records; a
/// refused one leaves the state unchanged. A caller keeps the record from
/// before the move to prove the move from, and returns to it with
/// [`Self::undo`] if the proof is refused.
pub struct AccountState {
    record: AccountRecord,
    /// The coins received, in order: what a fork rollback would read.
    received_coins: Vec<Coin>,
    /// Every coin sent, in sending order. Those below the record's
    /// [`AccountRecord::finalised_index`] are finalised.
    sent_coins: Vec<Coin>,
    /// The trees over the coins.
    trees: Mutex<Trees>,
}

/// The trees an [`AccountState`] keeps over its coins.
#[derive(Clone)]
struct Trees {
    /// The received-coins set, rooted at the record's
    /// [`AccountRecord::received`].
    received: ReceivedCoins,
    /// The sent-coins tree, whose frontier is the record's
    /// [`AccountRecord::sent`].
    sent: SentCoins,
}

impl Trees {
    /// The trees over these coins; `None` unless they are `record`'s: the
    /// received root and the sent frontier theirs, and the finalised index
    /// within the sent coins.
    fn of(record: &AccountRecord, received_coins: &[Coin], sent_coins: &[Coin]) -> Option<Self> {
        let mut received = ReceivedCoins::default();
        for coin in received_coins {
            received.insert(
                &ReceivedCoins::key_of(&coin.identifier),
                &coin.received_leaf(),
            );
        }
        let mut sent = SentCoins::default();
        sent.batch_append(sent_coins.iter().map(Coin::outgoing_leaf));
        (record.received.digest() == received.get_root()
            && record.sent == sent.frontier()
            && record.finalised_index <= sent.leaf_count())
        .then_some(Self { received, sent })
    }

    /// Non-inclusion of `identifier` in the received set; `None` if it is
    /// there.
    fn received_absence(&self, identifier: &CoinId) -> Option<ReceivedAbsence> {
        let key = ReceivedCoins::key_of(identifier);
        self.received
            .retrieve(&key)
            .is_none()
            .then(|| self.received.get_non_inclusion_proof(&key))
    }

    /// Whether these are `record`'s trees: its received root and sent
    /// frontier.
    fn are_of(&self, record: &AccountRecord) -> bool {
        record.received.digest() == self.received.get_root() && record.sent == self.sent.frontier()
    }

    /// The trees behind `lock`, held exclusively. Nothing is left
    /// half-written under the lock, so a poisoned one holds whole trees.
    fn held(lock: &mut Mutex<Trees>) -> &mut Trees {
        lock.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AccountState {
    /// The state of `record` holding these coins, its trees built once from
    /// them; `None` unless they are the record's coins: the received root
    /// and the sent frontier theirs, and the finalised index within the sent
    /// coins.
    pub fn new(
        record: AccountRecord,
        received_coins: Vec<Coin>,
        sent_coins: Vec<Coin>,
    ) -> Option<Self> {
        let trees = Trees::of(&record, &received_coins, &sent_coins)?;
        Some(Self {
            record,
            received_coins,
            sent_coins,
            trees: Mutex::new(trees),
        })
    }

    /// The committed record.
    pub fn record(&self) -> &AccountRecord {
        &self.record
    }

    /// The coins received, in order.
    pub fn received_coins(&self) -> &[Coin] {
        &self.received_coins
    }

    /// Every coin sent, in order; those below the record's finalised index
    /// are finalised.
    pub fn sent_coins(&self) -> &[Coin] {
        &self.sent_coins
    }

    /// The trees, locked for reading.
    fn trees(&self) -> MutexGuard<'_, Trees> {
        // As in `Trees::held`: a poisoned lock holds whole trees.
        self.trees.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Non-inclusion of `identifier` among the received coins, verifiable
    /// under the record's received root — the witness
    /// [`AccountRecord::receive`] and the incoming-coin relation take.
    /// `None` if a coin with that identifier has been received.
    pub fn received_absence(&self, identifier: &CoinId) -> Option<ReceivedAbsence> {
        self.trees().received_absence(identifier)
    }

    /// The opening of sent coin `index` under the sent root as it stood
    /// after the first `count` coins — the root a prepared sigil exposed —
    /// verifiable with
    /// [`InclusionAccumulator::verify_inclusion_at`](crate::ledger::accumulator::InclusionAccumulator::verify_inclusion_at). `None`
    /// unless `index < count <= ` the sent count.
    pub fn sent_opening(&self, index: u64, count: u64) -> Option<SentOpening> {
        self.trees().sent.inclusion_proof_as_of(index, count)
    }

    /// Spend `amount` to `recipient` ([`AccountRecord::send`]): the coin is
    /// appended to the sent coins and their tree, and returned — the witness
    /// the outgoing-coin relation takes. Refused with the state unchanged.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        let coin = self.record.send(recipient, amount)?;
        let trees = Trees::held(&mut self.trees);
        trees.sent.append(coin.outgoing_leaf());
        self.sent_coins.push(coin);
        debug_assert!(
            trees.are_of(&self.record),
            "a send moves tree and record together"
        );
        Ok(coin)
    }

    /// Receive `coin`, addressed to this account under `blind`
    /// ([`AccountRecord::receive`]), proven unreceived from the received
    /// set: the coin is inserted into the received coins and their set, and
    /// the absence proof the insert was made under returned — the witness
    /// the incoming-coin relation takes. A coin already received is refused
    /// as [`BalanceError::AlreadyReceived`]; any refusal leaves the state
    /// unchanged.
    pub fn receive(
        &mut self,
        coin: &Coin,
        blind: &Digest,
    ) -> Result<ReceivedAbsence, BalanceError> {
        let trees = Trees::held(&mut self.trees);
        let absence = trees
            .received_absence(&coin.identifier)
            .ok_or(BalanceError::AlreadyReceived)?;
        self.record.receive(coin, blind, &absence)?;
        trees.received.insert(
            &ReceivedCoins::key_of(&coin.identifier),
            &coin.received_leaf(),
        );
        self.received_coins.push(*coin);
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

    /// Move the ledger state to `root` ([`AccountRecord::update_ledger_state`]).
    pub fn update_ledger_state(&mut self, root: StateRoot) {
        self.record.update_ledger_state(root);
    }

    /// Ratchet on a publication under `published_at`
    /// ([`AccountRecord::ratchet`]).
    pub fn ratchet(&mut self, upcoming: PublicKey, published_at: StateRoot) {
        self.record.ratchet(upcoming, published_at);
    }

    /// Return to `prior`, the record this state held before its last
    /// transition, the coins that transition added removed from the coins
    /// and their trees: the sent coins past `prior`'s sent count, and the
    /// last received coin when `prior`'s received root is not the one held.
    /// A transition followed by moves of the record alone (a receive placed
    /// onto its coin's time) is undone by one call to the record before it.
    /// `prior` must be a record this state held, after which it received at
    /// most one coin.
    pub fn undo(&mut self, prior: AccountRecord) {
        let trees = Trees::held(&mut self.trees);
        let sent = prior.sent_count();
        if sent < self.record.sent_count() {
            self.sent_coins.truncate(sent as usize);
            let nodes = 2 * sent - u64::from(sent.count_ones());
            trees
                .sent
                .truncate(sent, nodes)
                .expect("an in-memory tree truncates to an earlier size");
        }
        if prior.received != self.record.received {
            let coin = self.received_coins.pop().expect("a received coin to undo");
            trees
                .received
                .remove(&ReceivedCoins::key_of(&coin.identifier));
        }
        debug_assert!(
            trees.are_of(&prior),
            "an undo returns to a record this state held"
        );
        self.record = prior;
    }
}

/// An independent deep copy: the record, the coins, and the trees, copied
/// without hashing.
impl Clone for AccountState {
    fn clone(&self) -> Self {
        Self {
            record: self.record.clone(),
            received_coins: self.received_coins.clone(),
            sent_coins: self.sent_coins.clone(),
            trees: Mutex::new(self.trees().clone()),
        }
    }
}

/// Equal when the records and the coins are: the trees are functions of the
/// coins.
impl PartialEq for AccountState {
    fn eq(&self, other: &Self) -> bool {
        self.record == other.record
            && self.received_coins == other.received_coins
            && self.sent_coins == other.sent_coins
    }
}

impl Eq for AccountState {}

impl std::fmt::Debug for AccountState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountState")
            .field("record", &self.record)
            .field("received_coins", &self.received_coins.len())
            .field("sent_coins", &self.sent_coins.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::ledger::accumulator::InclusionAccumulator;
    use crate::resource::id::{IDSeed, PublicKey};
    use secp256k1::SecretKey;

    fn state() -> AccountRecord {
        let key = PublicKey(
            secp256k1::Keypair::from_secret_key(
                secp256k1::SECP256K1,
                &SecretKey::from_slice(&[3u8; 32]).unwrap(),
            )
            .x_only_public_key()
            .0,
        );
        AccountRecord::genesis(
            IDSeed([1u8; 32]).identity(&ZERO_DIGEST),
            key,
            key,
            StateRoot::genesis(),
        )
    }

    fn coin(i: u8, anchor: StateRoot) -> Coin {
        Coin {
            identifier: [i; 32],
            recipient: Address([2u8; 32]),
            amount: Value(u64::from(i)),
            anchor,
        }
    }

    /// Empty accumulators root to the all-zero digest; a send appends to the
    /// sent tree and its frontier together, and each sent coin opens at its
    /// own index under the sent root as of any count that holds it. An undo
    /// returns to the state before, and a clone moves on its own.
    #[test]
    fn sending_appends_to_the_sent_accumulator() {
        let mut s = AccountState::new(state(), Vec::new(), Vec::new()).expect("no coins");
        assert_eq!(s.record().received_root(), ReceivedCoinsRoot::empty());
        assert_eq!(s.record().sent_root(), SentCoinsRoot::empty());
        assert_eq!(s.record().sent_count(), 0);
        assert_eq!(SentCoinsRoot::empty().digest(), ZERO_DIGEST);
        assert_eq!(ReceivedCoinsRoot::empty().digest(), ZERO_DIGEST);
        assert_eq!(s.sent_opening(0, 0), None);

        s.mint(Value(10)).unwrap();
        let minted = s.clone();
        // A refused send leaves the state as it was.
        assert_eq!(
            s.send(Address([2u8; 32]), Value(11)),
            Err(BalanceError::InsufficientBalance)
        );
        assert_eq!(s, minted);
        let a = s.send(Address([2u8; 32]), Value(1)).unwrap();
        assert_eq!(s.sent_coins(), &[a]);
        assert_eq!(s.record().balance, Value(9));
        let one = s.clone();
        let b = s.send(Address([2u8; 32]), Value(2)).unwrap();
        let two = s;
        assert_ne!(a.identifier, b.identifier);
        assert!(!a.is_finalised());
        assert_eq!(two.sent_coins(), &[a, b]);
        assert_eq!(two.record().sent_count(), 2);
        assert_eq!(two.trees().sent.frontier(), two.record().sent);
        assert_eq!(one.sent_coins(), &[a]);
        assert_eq!(one.trees().sent.frontier(), one.record().sent);

        // Undone, the send is as if never made, and the same send again makes
        // the same coin.
        let mut undone = two.clone();
        undone.undo(one.record().clone());
        assert_eq!(undone, one);
        assert_eq!(undone.sent_opening(0, 1), one.sent_opening(0, 1));
        assert_eq!(undone.sent_opening(1, 2), None);
        assert_eq!(undone.send(Address([2u8; 32]), Value(2)), Ok(b));
        assert_eq!(undone, two);
        // A clone moves on its own: another send from `one` touches neither
        // `two`'s coins nor its tree.
        let mut other = one.clone();
        let c = other.send(Address([3u8; 32]), Value(2)).unwrap();
        assert_ne!(c, b);
        assert_eq!(two.sent_coins(), &[a, b]);
        assert_eq!(two.trees().sent.frontier(), two.record().sent);
        assert_eq!(one.sent_coins(), &[a]);
        assert_eq!(one.trees().sent.frontier(), one.record().sent);

        let opening = two.sent_opening(0, 2).expect("in range");
        let root = two.record().sent_root().digest();
        assert!(SentCoins::verify_inclusion_at(
            &root,
            &a.outgoing_leaf(),
            0,
            &opening
        ));
        assert!(!SentCoins::verify_inclusion_at(
            &root,
            &b.outgoing_leaf(),
            0,
            &opening
        ));
        // As of one coin: the opening is the earlier state's, under its root.
        let earlier = two.sent_opening(0, 1).expect("in range");
        assert_eq!(Some(earlier.clone()), one.sent_opening(0, 1));
        assert!(SentCoins::verify_inclusion_at(
            &one.record().sent_root().digest(),
            &a.outgoing_leaf(),
            0,
            &earlier
        ));
        assert_eq!(two.sent_opening(1, 1), None);
        assert_eq!(two.sent_opening(2, 3), None);

        // Reopened from its record and coins, the state is the same one.
        let reopened =
            AccountState::new(two.record().clone(), Vec::new(), vec![a, b]).expect("its coins");
        assert_eq!(reopened, two);
        assert_eq!(reopened.sent_opening(0, 2), Some(opening));
        // Coins that are not the record's are refused.
        assert!(AccountState::new(two.record().clone(), Vec::new(), vec![b, a]).is_none());
        assert!(AccountState::new(two.record().clone(), vec![a], vec![a, b]).is_none());
        let mut overfinalised = two.record().clone();
        overfinalised.finalised_index = 3;
        assert!(AccountState::new(overfinalised, Vec::new(), vec![a, b]).is_none());
    }

    /// A receive moves the received root by the non-inclusion proof of the
    /// coin's identifier, to the root of the set over the coins held; a
    /// proof for an identifier already present is refused, as is a stale
    /// one. An undo removes the coin from the set again.
    #[test]
    fn receiving_inserts_by_the_absence_proof() {
        let s = AccountState::new(state(), Vec::new(), Vec::new()).expect("no coins");
        let blind = IDSeed([1u8; 32]).address_blind(0);
        let mine = Address::open(&s.record().identity, &blind);
        let first = Coin {
            recipient: mine,
            ..coin(4, StateRoot::genesis())
        };
        let second = Coin {
            recipient: mine,
            ..coin(5, StateRoot::genesis())
        };

        let absent = s
            .received_absence(&first.identifier)
            .expect("nothing received");
        let mut one = s.clone();
        assert_eq!(one.receive(&first, &blind), Ok(absent.clone()));
        assert_eq!(one.record().balance, Value(4));
        assert_eq!(one.received_coins(), &[first]);
        assert_eq!(
            one.record().received.digest(),
            one.trees().received.get_root()
        );
        assert_ne!(one.record().received_root(), ReceivedCoinsRoot::empty());

        // Received: no absence proof exists, and the old one is stale.
        assert_eq!(one.received_absence(&first.identifier), None);
        assert_eq!(
            one.receive(&first, &blind),
            Err(BalanceError::AlreadyReceived)
        );
        let mut record = one.record().clone();
        assert_eq!(
            record.receive(&first, &blind, &absent),
            Err(BalanceError::NotProvenUnreceived)
        );
        // The same identifier under other terms is the same coin.
        let retimed = Coin {
            anchor: StateRoot([7u8; 32]),
            amount: Value(40),
            ..first
        };
        assert_eq!(
            record.receive(&retimed, &blind, &absent),
            Err(BalanceError::NotProvenUnreceived)
        );
        assert_eq!(
            one.receive(&retimed, &blind),
            Err(BalanceError::AlreadyReceived)
        );

        // Another coin, with a proof from the coins now held.
        let mut two = one.clone();
        two.receive(&second, &blind).unwrap();
        assert_eq!(
            two.record().received.digest(),
            two.trees().received.get_root()
        );
        assert_eq!(one.received_coins(), &[first]);
        assert_eq!(two.record().balance, Value(9));
        assert_eq!(
            AccountState::new(two.record().clone(), vec![first, second], Vec::new()),
            Some(two.clone())
        );
        // Addressed elsewhere: refused before the accumulator is touched.
        let before = two.clone();
        assert_eq!(
            two.receive(&coin(6, StateRoot::genesis()), &blind),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(two, before);

        // Undone, and moved on as well (as a receive placed onto its coin's
        // time is), the receive is as if never made.
        two.update_ledger_state(StateRoot([9u8; 32]));
        two.undo(one.record().clone());
        assert_eq!(two, one);
        assert_eq!(
            two.trees().received.get_root(),
            one.record().received.digest()
        );
        assert_eq!(
            two.received_absence(&second.identifier),
            one.received_absence(&second.identifier)
        );
    }

    /// Amounts are bounded by `MAX_MONEY` on top of never wrapping: a mint or
    /// a receive that would exceed it is refused, as is a coin worth more.
    #[test]
    fn amounts_are_bounded_by_max_money() {
        use crate::parameters::MAX_MONEY;
        let mut s = state();
        s.mint(Value(MAX_MONEY)).unwrap();
        assert_eq!(s.mint(Value(1)), Err(BalanceError::Overflow));
        assert_eq!(
            s.send(Address([2u8; 32]), Value(MAX_MONEY + 1)),
            Err(BalanceError::Overflow)
        );
        // Zero is a permitted value.
        s.send(Address([2u8; 32]), Value(0)).unwrap();
        assert_eq!(s.balance, Value(MAX_MONEY));
    }

    /// The commitment binds every coin's fields through the roots, and the
    /// finalised index.
    #[test]
    fn the_commitment_binds_the_coins_through_their_roots() {
        let mut s = state();
        s.mint(Value(10)).unwrap();
        s.send(Address([2u8; 32]), Value(1)).unwrap();
        s.send(Address([2u8; 32]), Value(2)).unwrap();
        s.finalised_index = 1;
        let base = s.commit(7);
        assert_eq!(s.clone().commit(7), base);

        let mut finalised = s.clone();
        finalised.finalised_index = 2;
        assert_ne!(finalised.commit(7), base);

        let mut resent = s.clone();
        resent.sent = SentFrontier::default().append(&coin(1, StateRoot::empty()).outgoing_leaf());
        assert_ne!(resent.commit(7), base);

        let mut received = s.clone();
        received.received = ReceivedCoinsRoot([4u8; 32]);
        assert_ne!(received.commit(7), base);

        assert_ne!(s.commit(8), base);
    }
}
