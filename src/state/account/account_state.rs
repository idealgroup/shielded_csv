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

use bitcoin::XOnlyPublicKey;
use secp256k1::SecretKey;
use serde::{Deserialize, Serialize};

use crate::claim::coin::{Coin, CoinId, coin_identifier};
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
/// It holds **no private key**. Three consecutive ephemeral keys pass through
/// it as public halves — [`Self::prev_pubkey`] (already exposed on-chain),
/// [`Self::pubkey`] (exposed by this state's own spend) and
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
    /// Account balance in the current account state.
    pub balance: Value,
    /// The ephemeral public key that was used in the last finalisation. This
    /// will be used as the starting range of the exclusion proof for the
    /// current account's pubkey.
    ///
    /// `None` for a genesis account, which has no previous finalisation. It
    /// commits as 32 zero bytes, which no x-only public key can serialize to
    /// (zero is not a valid curve x-coordinate), so the absent case cannot
    /// collide with a real predecessor.
    pub prev_pubkey: Option<PublicKey>,
    /// The ephemeral public key this state's own spend exposes — the
    /// nullifier the next sigil publishes.
    ///
    /// With [`Self::prev_pubkey`] and [`Self::nullifier_pubkey`] this is the
    /// middle of three consecutive keys: spent, spending next, and upcoming.
    /// Each ratchet shifts them down one slot.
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
    /// The tuple `(k, R)` the Schnorr signature exposing [`Self::pubkey`]
    /// signs with — `k` the nonce secret, `R` its commitment. The one secret a
    /// state holds, and it has to be: `k + e·x = s` binds only against a
    /// *committed* `k`, and unlike the private key `x` there is nothing a
    /// circuit could recompute it from.
    ///
    /// Present only on a **genesis** state, and only once its spend has picked
    /// the nonce. That is the single transition whose proof constrains a
    /// nonce: Initialise ties the derived scalar `H(id)` to the point
    /// published on-chain as `k + e·x = s`, which binds only if `k` was
    /// committed. Ratchet has no such check — later keys move forward as
    /// points — so every later signature picks its own nonce and this is
    /// `None`, committing 64 zero bytes.
    pub nullifier_nonce: Option<(SecretKey, XOnlyPublicKey)>,
    /// The ledger root this account state is anchored to.
    pub ledger_state: StateRoot,
    /// The ledger root in which this account state was finalised.
    ///
    /// The genesis account has no finalisation, so this is the empty root
    /// ([`StateRoot::empty`]).
    pub finalised_ledger_state: StateRoot,
    /// Identifiers of coins this account has received.
    pub received_coins: Vec<CoinId>,
    /// Identifiers of unfinalised coins this account has sent.
    pub sent_coins: Vec<CoinId>,
    /// Identifiers of finalised coins this account has sent.
    pub finalised_sent_coins: Vec<CoinId>,
}

impl AccountState {
    /// The genesis state for `identity`: zero balance, no coins, no previous
    /// finalisation, anchored at `ledger_state`.
    ///
    /// `pubkey` is the key this state's own spend exposes — the public half of
    /// the spec's `H(id)` — and `upcoming` the key that succeeds it. Both come
    /// from the account's key schedule
    /// ([`IDSeed::ephemeral_privkey`](crate::resource::id::IDSeed::ephemeral_privkey)),
    /// which the wallet re-derives at will; only the public halves are state.
    /// The signing nonce is not set here either: it is drawn when the spend
    /// signs (see [`Wallet::send`](crate::wallet::Wallet::send)).
    pub fn genesis(
        identity: Digest,
        pubkey: PublicKey,
        upcoming: PublicKey,
        ledger_state: StateRoot,
    ) -> Self {
        Self {
            identity,
            balance: Value::default(),
            prev_pubkey: None,
            pubkey,
            nullifier_pubkey: upcoming,
            nullifier_nonce: None,
            ledger_state,
            finalised_ledger_state: StateRoot::empty(),
            received_coins: Vec::new(),
            sent_coins: Vec::new(),
            finalised_sent_coins: Vec::new(),
        }
    }

    /// Commitment to this account state, hidden by `blind`: a Keccak hash
    /// binding every committed field — the **identity**, the current
    /// (post-transition) public key, the balance, both coin lists, and the
    /// ledger anchor. This is the value a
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
            + 8 // balance
            + 32 // prev_pubkey
            + 32 // pubkey
            + 32 // nullifier_pubkey
            + 32 * 2 // nullifier_nonce := (k, R)
            + 32 // ledger_state
            + 32 // finalised_ledger_state
            + 3 * 4 // coin list lengths
            + coins * 32 // coins
            + 16, // blind
        );
        preimage.extend_from_slice(&self.identity);
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.prev_pubkey.map_or([0u8; 32], PublicKey::to_bytes));
        preimage.extend_from_slice(&self.pubkey.to_bytes());
        preimage.extend_from_slice(&self.nullifier_pubkey.to_bytes());
        match &self.nullifier_nonce {
            Some((k, r)) => {
                preimage.extend_from_slice(k.as_ref());
                preimage.extend_from_slice(&r.serialize());
            }
            None => preimage.extend_from_slice(&[0u8; 64]),
        }
        preimage.extend_from_slice(&self.ledger_state.digest());
        preimage.extend_from_slice(&self.finalised_ledger_state.digest());
        for list in [
            &self.received_coins,
            &self.sent_coins,
            &self.finalised_sent_coins,
        ] {
            preimage.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for id in list.iter() {
                preimage.extend_from_slice(id);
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
        self.sent_coins.push(identifier);
        Ok(Coin {
            identifier,
            recipient,
            amount,
        })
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
    /// see [`Wallet::receive`](crate::wallet::Wallet::receive).)
    ///
    /// Receiving the *same* coin twice is a separate check — the duplicate-coin
    /// test below, which the spec proves as non-inclusion in the account's
    /// `incomingCoinAccumulator`. It is unaffected by which address was used.
    pub fn receive(&mut self, coin: &Coin, blind: &Digest) -> Result<(), BalanceError> {
        if coin.recipient != Address::derive(&self.identity, blind) {
            return Err(BalanceError::WrongRecipient);
        }
        if self.received_coins.contains(&coin.identifier) {
            return Err(BalanceError::AlreadyReceived);
        }
        self.balance = self
            .balance
            .checked_add(coin.amount)
            .ok_or(BalanceError::Overflow)?;
        self.received_coins.push(coin.identifier);
        Ok(())
    }
}
