//! The committed account state — the live, shipping account model.
//!
//! [`AccountState`] is the data that is persisted and proven: owner, the
//! ephemeral public keys in flight, balance, the roots of the two coin
//! accumulators, and the ledger anchors. The shipping `Wallet` owns one and
//! drives it (`genesis`, `mint`, `send`, `receive`, `update_ledger_state`,
//! `ratchet`: one method a transition), keeping the plaintext coins beside it
//! as the witnesses the roots are updated from. It carries no private key —
//! the wallet re-derives those from its seed and rotation index.
//!
//! The exploratory trait-model wiring around this struct — `impl State`,
//! [`Validator`](crate::state::ledger::Validator), and the genesis/transition
//! stubs — lives in [`crate::state`], the seam for the future PCD circuits.

use serde::{Deserialize, Serialize};

use crate::claim::coin::{Coin, CoinId, ReceivedCoinsRoot, SentCoinsRoot, coin_identifier};
use crate::claim::sigil::AccountStateCommitment;
use crate::hash::{Digest, hash_bytes};
use crate::ledger::StateRoot;
use crate::ledger::accumulator::{
    Accumulator, AppendOnlyAccumulator, InclusionAccumulator, NonInclusionAccumulator,
    ReceivedAbsence, ReceivedCoins, SentCoins, SentFrontier, SentOpening,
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

/// The committed account state: the data that is persisted and proven.
///
/// It holds **no private key**. Two ephemeral keys pass through it as public
/// halves — [`Self::pubkey`] (exposed by this state's own spend) and
/// [`Self::nullifier_pubkey`] (the one after) — while the secrets stay with
/// whoever can derive them: the wallet, from its seed and rotation index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountState {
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
    /// wallet's.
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

impl AccountState {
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
    /// must prove under the current root ([`received_coin_absence`] produces
    /// it from the coins the wallet keeps). The same proof then yields the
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

/// The received-coins accumulator over `coins`, as the wallet holding them
/// rebuilds it: each coin's leaf ([`Coin::received_leaf`]) under the key of
/// its identifier. Its root is [`AccountState::received`] for an account
/// that received exactly these.
pub fn received_coins_smt(coins: &[Coin]) -> ReceivedCoins {
    let mut received = ReceivedCoins::default();
    for coin in coins {
        received.insert(
            &ReceivedCoins::key_of(&coin.identifier),
            &coin.received_leaf(),
        );
    }
    received
}

/// Non-inclusion of `identifier` among `coins`, verifiable under
/// [`received_coins_smt`]`(coins)`'s root — the witness
/// [`AccountState::receive`] and the incoming-coin relation take. `None` if
/// a coin with that identifier is among them.
pub fn received_coin_absence(coins: &[Coin], identifier: &CoinId) -> Option<ReceivedAbsence> {
    if coins.iter().any(|c| &c.identifier == identifier) {
        return None;
    }
    Some(received_coins_smt(coins).get_non_inclusion_proof(&ReceivedCoins::key_of(identifier)))
}

/// The sent-coins accumulator over `coins` in order, as the wallet holding
/// them rebuilds it. Its frontier is [`AccountState::sent`] for an account
/// that sent exactly these.
pub fn sent_coins_mmr(coins: &[Coin]) -> SentCoins {
    let mut sent = SentCoins::default();
    sent.batch_append(coins.iter().map(Coin::outgoing_leaf));
    sent
}

/// The opening of `coins[index]` under [`sent_coins_mmr`]`(coins)`'s root,
/// verifiable with [`InclusionAccumulator::verify_inclusion_at`]. `None` if
/// there is no such coin.
pub fn sent_coin_opening(coins: &[Coin], index: usize) -> Option<SentOpening> {
    sent_coins_mmr(coins).get_inclusion_proof(&(index as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::resource::id::{IDSeed, PublicKey};
    use secp256k1::SecretKey;

    fn state() -> AccountState {
        let key = PublicKey(
            secp256k1::Keypair::from_secret_key(
                secp256k1::SECP256K1,
                &SecretKey::from_slice(&[3u8; 32]).unwrap(),
            )
            .x_only_public_key()
            .0,
        );
        AccountState::genesis(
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
    /// sent peaks and tracks the accumulator over the coins sent.
    #[test]
    fn sending_appends_to_the_sent_accumulator() {
        let mut s = state();
        assert_eq!(s.received_root(), ReceivedCoinsRoot::empty());
        assert_eq!(s.sent_root(), SentCoinsRoot::empty());
        assert_eq!(s.sent_count(), 0);
        assert_eq!(SentCoinsRoot::empty().digest(), ZERO_DIGEST);
        assert_eq!(ReceivedCoinsRoot::empty().digest(), ZERO_DIGEST);
        assert_eq!(sent_coin_opening(&[], 0), None);

        s.mint(Value(10)).unwrap();
        let a = s.send(Address([2u8; 32]), Value(1)).unwrap();
        let b = s.send(Address([2u8; 32]), Value(2)).unwrap();
        assert_ne!(a.identifier, b.identifier);
        assert!(!a.is_finalised());
        let coins = [a, b];
        assert_eq!(s.sent_count(), 2);
        assert_eq!(s.sent, sent_coins_mmr(&coins).frontier());
        assert_eq!(s.sent_root().digest(), sent_coins_mmr(&coins).get_root());
        // Each sent coin opens at its own index under the sent root.
        let opening = sent_coin_opening(&coins, 0).expect("in range");
        assert!(SentCoins::verify_inclusion_at(
            &s.sent_root().digest(),
            &a.outgoing_leaf(),
            0,
            &opening
        ));
        assert!(!SentCoins::verify_inclusion_at(
            &s.sent_root().digest(),
            &b.outgoing_leaf(),
            0,
            &opening
        ));
        assert_eq!(sent_coin_opening(&coins, 2), None);
    }

    /// A receive moves the received root by the non-inclusion proof of the
    /// coin's identifier, to the root of the accumulator over the coins held;
    /// a proof for an identifier already present is refused, as is a stale
    /// one.
    #[test]
    fn receiving_inserts_by_the_absence_proof() {
        let mut s = state();
        let blind = IDSeed([1u8; 32]).address_blind(0);
        let mine = Address::open(&s.identity, &blind);
        let first = Coin {
            recipient: mine,
            ..coin(4, StateRoot::genesis())
        };
        let second = Coin {
            recipient: mine,
            ..coin(5, StateRoot::genesis())
        };

        let absent = received_coin_absence(&[], &first.identifier).expect("nothing received");
        s.receive(&first, &blind, &absent).unwrap();
        assert_eq!(s.balance, Value(4));
        assert_eq!(
            s.received_root().digest(),
            received_coins_smt(&[first]).get_root()
        );
        assert_ne!(s.received_root(), ReceivedCoinsRoot::empty());

        // Received: no absence proof exists, and the old one is stale.
        assert_eq!(received_coin_absence(&[first], &first.identifier), None);
        assert_eq!(
            s.receive(&first, &blind, &absent),
            Err(BalanceError::NotProvenUnreceived)
        );
        // The same identifier under other terms is the same coin.
        let retimed = Coin {
            anchor: StateRoot([7u8; 32]),
            amount: Value(40),
            ..first
        };
        assert_eq!(
            s.receive(&retimed, &blind, &absent),
            Err(BalanceError::NotProvenUnreceived)
        );

        // Another coin, with a proof from the coins now held.
        let absent = received_coin_absence(&[first], &second.identifier).expect("not received");
        s.receive(&second, &blind, &absent).unwrap();
        assert_eq!(
            s.received_root().digest(),
            received_coins_smt(&[first, second]).get_root()
        );
        assert_eq!(s.balance, Value(9));
        // Addressed elsewhere: refused before the accumulator is touched.
        let root = s.received_root();
        assert_eq!(
            s.receive(&coin(6, StateRoot::genesis()), &blind, &absent),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(s.received_root(), root);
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
