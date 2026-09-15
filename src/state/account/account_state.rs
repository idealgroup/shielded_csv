//! The committed account state — the live, shipping account model.
//!
//! [`AccountState`] is the data that is persisted and proven: owner, the
//! ephemeral public keys in flight, balance, coin lists, and the ledger
//! anchors. The shipping [`Wallet`](crate::wallet::Wallet) owns one and drives
//! it (`mint`/`send`/`receive`). It carries no private key — the wallet
//! re-derives those from its seed and rotation index.
//!
//! The exploratory trait-model wiring around this struct — `impl State`,
//! [`Validator`](crate::state::ledger::Validator), and the genesis/transition
//! stubs — lives in [`crate::state`], the seam for the future PCD circuits.

use secp256k1::SecretKey;
use serde::{Deserialize, Serialize};

use crate::claim::coin::{Coin, coin_identifier};
use crate::claim::sigil::AccountStateCommitment;
use crate::hash::{Digest, hash_bytes};
use crate::ledger::StateRoot;
use crate::resource::id::{Address, PublicKey};
use crate::resource::value::Value;

/// Why a balance operation was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceError {
    /// Spending more than the account holds.
    InsufficientBalance,
    /// Receiving a coin would overflow the balance.
    Overflow,
    /// The coin is addressed to a different account.
    WrongRecipient,
    /// The coin was already received by this account.
    AlreadyReceived,
}

impl std::fmt::Display for BalanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            BalanceError::InsufficientBalance => "insufficient balance",
            BalanceError::Overflow => "balance overflow",
            BalanceError::WrongRecipient => "coin is addressed to a different account",
            BalanceError::AlreadyReceived => "coin already received",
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
/// whoever can derive them: the wallet, from its seed and rotation index. The
/// single secret here is [`Self::nullifier_nonce`], which a relation has to
/// open and nothing can recompute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountState {
    /// The account's **identity**: its ID hashed
    /// ([`IDSeed::identity`](crate::resource::id::IDSeed::identity)), which all
    /// of its addresses open to.
    ///
    /// This is one pinned value, not one address — an account has arbitrarily
    /// many diversified addresses, and each is `H(identity ‖ blind_i)`. Pinning
    /// the identity in the committed state is what makes the receive check an
    /// *equality against this account* rather than "any opening the caller can
    /// produce"; see [`Self::receive`].
    pub identity: Digest,
    /// Whether this account has published its first sigil.
    ///
    /// An account's ID-derived fields — [`Self::identity`] and its genesis
    /// [`Self::pubkey`] — are constrained by exactly one relation, the
    /// initialising transition. Every other transition an account can make
    /// before then (advancing its ledger state, receiving a coin, sending
    /// one) leaves them unchecked, so the flag records that the check
    /// happened rather than which relation ran last. A ratchet requires it,
    /// which is what keeps an account whose fields never derived from its own
    /// ID from ever spending.
    ///
    /// It is part of the commitment, so a sigil attests it like any other
    /// field.
    pub initialised: bool,
    /// Account balance in the current account state.
    pub balance: Value,
    /// The ephemeral public key this state's own spend exposes — the
    /// nullifier the next sigil publishes.
    ///
    /// With [`Self::nullifier_pubkey`] this is the front of the account's key
    /// schedule: spending next, and upcoming. Each ratchet shifts them down
    /// one slot. The key this state's own spend just exposed is not carried
    /// here — it is recoverable from the wallet's seed and rotation index
    /// (see [`Wallet::last_nullifier`](crate::wallet::Wallet::last_nullifier)).
    pub pubkey: PublicKey,
    /// The ephemeral public key that succeeds [`Self::pubkey`] — promoted to
    /// `pubkey` at the next ratchet, and exposed by the spend after this one.
    ///
    /// Naming a key one state before it is exposed is what gives it a provable
    /// birth point: by the time a sigil reveals it, an earlier committed state
    /// already contained it, so the exclusion range proving it unspent starts
    /// somewhere both sides can pin.
    ///
    /// Only the public half is here. The matching secret is not a field of any
    /// state: Initialise recomputes the genesis one in-circuit as `H(id)` from
    /// the committed `id`, and no other relation uses a private key at all.
    /// The wallet re-derives the whole schedule from its seed and rotation
    /// index (`IDSeed::ephemeral_privkey`).
    pub nullifier_pubkey: PublicKey,
    /// The nonce `k` the Schnorr signature exposing [`Self::pubkey`] signs
    /// with. The one secret a state holds, and it has to be: `k + e·x = s`
    /// binds only against a *committed* `k`, and unlike the private key `x`
    /// there is nothing a circuit could recompute it from. The matching
    /// nonce commitment `R = [k]G` needs no separate storage: it is already
    /// bound into the Schnorr challenge `e = h(P, R, cm(Σ))`, which the
    /// sigil's [`Signature`](crate::claim::sigil::Signature) carries
    /// alongside the raw `(R, s)` signature.
    ///
    /// Present from the moment a **genesis** state exists ([`Self::genesis`]
    /// draws it), since the account can receive coins before it ever spends —
    /// a well-formed genesis witness has it in hand regardless. Genesis is
    /// the single transition whose proof constrains a nonce: Initialise ties
    /// the derived scalar `H(id)` to the point published on-chain as
    /// `k + e·x = s`, which binds only if `k` was committed *before* signing
    /// — it is drawn once, at wallet generation, and
    /// [`Wallet::finalise`](crate::wallet::Wallet::finalise) signs with the value
    /// committed here, exactly once: a retry resends the sigil it signed.
    /// Ratchet has no such check — later keys move forward as points — so
    /// every later signature picks its own nonce and this is `None`,
    /// committing 32 zero bytes.
    pub nullifier_nonce: Option<SecretKey>,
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
    /// The coins this account has received — each in the clear, identifier,
    /// payee, amount and time, so the commitment binds all four.
    pub received_coins: Vec<Coin>,
    /// The unfinalised coins this account has sent.
    pub sent_coins: Vec<Coin>,
    /// The finalised coins this account has sent, each timed at the root the
    /// ratchet that finalised it anchored at.
    pub finalised_sent_coins: Vec<Coin>,
}

impl AccountState {
    /// The genesis state for `identity`: zero balance, no coins, `anchor` and
    /// `ledger_state` both set to `ledger_state` — there is no previous
    /// finalisation to distinguish them yet.
    ///
    /// `pubkey` is the key this state's own spend exposes — the public half of
    /// the spec's `H(id)` — and `upcoming` the key that succeeds it. Both come
    /// from the account's key schedule
    /// ([`IDSeed::ephemeral_privkey`](crate::resource::id::IDSeed::ephemeral_privkey)),
    /// which the wallet re-derives at will; only the public halves are state.
    ///
    /// `nonce` is the `k` this state commits to
    /// ([`AccountState::nullifier_nonce`]), drawn by the caller that will also
    /// keep it: the genesis relation requires one present from the moment the
    /// state exists — it can receive coins before it ever spends — so it
    /// cannot be left `None` here the way every later state's is, and the
    /// value must be the one the first sigil actually signs with.
    pub fn genesis(
        nonce: SecretKey,
        identity: Digest,
        pubkey: PublicKey,
        upcoming: PublicKey,
        ledger_state: StateRoot,
    ) -> Self {
        Self {
            identity,
            initialised: false,
            balance: Value::default(),
            pubkey,
            nullifier_pubkey: upcoming,
            nullifier_nonce: Some(nonce),
            ledger_state,
            anchor: ledger_state,
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            finalised_sent_coins: Vec::new(),
        }
    }

    /// Commitment to this account state, hidden by `blind`: a Keccak hash
    /// binding every committed field — the **identity**, the initialised
    /// flag, the current (post-transition) public key, the balance, both coin
    /// lists, and the ledger anchor. This is the value a
    /// [`Sigil`](crate::claim::sigil::Sigil) signs, and the value a
    /// state-transition proof will eventually open.
    ///
    /// The coin lists are count-prefixed so the boundary between them is
    /// unambiguous; the total input is length-prefixed by the hash itself.
    ///
    /// `blind` hides the *state*, and is a different secret from the per-index
    /// address blinds
    /// ([`IDSeed::address_blind`](crate::resource::id::IDSeed::address_blind)).
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        // FIXME use Merkle trees for the coins
        let coins =
            self.received_coins.len() + self.sent_coins.len() + self.finalised_sent_coins.len();
        let mut preimage = Vec::with_capacity(
            32 // identity
            + 1 // initialised
            + 8 // balance
            + 32 // pubkey
            + 32 // nullifier_pubkey
            + 32 // nullifier_nonce := k
            + 32 // ledger_state
            + 32 // anchor
            + 3 * 4 // coin list lengths
            + coins * 104 // coins (`Coin::to_bytes`)
            + 16, // blind
        );
        preimage.extend_from_slice(&self.identity);
        preimage.push(u8::from(self.initialised));
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.pubkey.to_bytes());
        preimage.extend_from_slice(&self.nullifier_pubkey.to_bytes());
        match &self.nullifier_nonce {
            Some(k) => preimage.extend_from_slice(k.as_ref()),
            None => preimage.extend_from_slice(&[0u8; 32]),
        }
        preimage.extend_from_slice(&self.ledger_state.digest());
        preimage.extend_from_slice(&self.anchor.digest());
        for list in [
            &self.received_coins,
            &self.sent_coins,
            &self.finalised_sent_coins,
        ] {
            preimage.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for coin in list.iter() {
                preimage.extend_from_slice(&coin.to_bytes());
            }
        }
        preimage.extend_from_slice(&blind.to_le_bytes());
        AccountStateCommitment(hash_bytes(&preimage))
    }

    /// A hash of the account state — identity, balance, and current public
    /// key — used as the base preimage for coin identifiers.
    pub fn hash(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(72);
        preimage.extend_from_slice(&self.identity);
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.pubkey.to_bytes());
        hash_bytes(&preimage)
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
    /// index, and the payee and amount — see [`coin_identifier`].
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        self.balance = self
            .balance
            .checked_sub(amount)
            .ok_or(BalanceError::InsufficientBalance)?;
        let index = self.sent_coins.len() as u32;
        let identifier = coin_identifier(self.hash(), index, recipient, amount);
        let coin = Coin {
            identifier,
            recipient,
            amount,
            // Unfinalised: this account has not ratcheted yet.
            anchor: crate::ledger::StateRoot::empty(),
        };
        self.sent_coins.push(coin);
        Ok(coin)
    }

    /// Receive a coin addressed to this account at `blind`, crediting the
    /// balance. Rejects a coin for another account or one already received.
    ///
    /// The check is the spec's transition-4 condition — *"verify recipient:
    /// Address belongs to current account"* — as an **identity-equality
    /// opening**: `coin.recipient` must equal `H(identity ‖ blind)` for *this*
    /// account's pinned identity, with only the blind supplied by the caller.
    ///
    /// That shape is deliberate. Knowing another account's identity digest and
    /// blinds does not let this account credit a coin addressed to them: the
    /// identity half is read from the state being mutated, never from the
    /// caller. Knowledge is not the credential — the account being credited is.
    /// (A wallet finds the right `blind` by scanning the indices it has issued;
    /// see `Wallet::receive` in [`crate::wallet`].)
    ///
    /// Receiving the *same* coin twice is a separate check — the duplicate-coin
    /// test below, which the spec proves as non-inclusion in the account's
    /// `incomingCoinAccumulator`. A coin is the same coin by its identifier,
    /// whatever address or time it is presented with.
    pub fn receive(&mut self, coin: &Coin, blind: &Digest) -> Result<(), BalanceError> {
        if coin.recipient != Address::derive(&self.identity, blind) {
            return Err(BalanceError::WrongRecipient);
        }
        if self
            .received_coins
            .iter()
            .any(|c| c.identifier == coin.identifier)
        {
            return Err(BalanceError::AlreadyReceived);
        }
        self.balance = self
            .balance
            .checked_add(coin.amount)
            .ok_or(BalanceError::Overflow)?;
        self.received_coins.push(*coin);
        Ok(())
    }
}
