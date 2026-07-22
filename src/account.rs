//! The committed account state — the live, shipping account model.
//!
//! [`AccountState`] is the data that is persisted and proven: owner, current
//! public key, balance, coin lists, and the ledger anchor. The shipping
//! [`Wallet`](crate::wallet::Wallet) owns one and drives it (`mint`/`send`/
//! `receive`). It deliberately excludes wallet-only material such as the
//! private key (the same split as ZKCoins' `AccountState` vs `ClientAccount`).
//!
//! The exploratory trait-model wiring around this struct — `impl State`,
//! [`Validator`](crate::state::ledger::Validator), and the genesis/transition
//! stubs — lives in [`crate::state`], the seam for the future PCD circuits.

use bitcoin::hashes::{Hash, sha256};

use crate::claim::coin::{Coin, CoinId, coin_identifier};
use crate::claim::sigil::AccountStateCommitment;
use crate::ledger::StateRoot;
use crate::poseidon::hash_bytes;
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
/// It deliberately excludes wallet-only material such as the private key — that
/// lives on [`Account`](crate::state::account::Account), which owns one of
/// these (the same split as ZKCoins' `AccountState` vs `ClientAccount`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountState {
    /// The address coins are sent to.
    pub owner: Address,
    /// The account's current public key.
    pub public_key: PublicKey,
    /// Account balance in the current account state.
    pub balance: Value,
    /// Identifiers of coins this account has received.
    pub received_coins: Vec<CoinId>,
    /// Identifiers of coins this account has sent.
    pub sent_coins: Vec<CoinId>,
    /// The ledger root this account state is anchored to.
    pub ledger_state: StateRoot,
}

impl AccountState {
    pub fn owner(&self) -> Address {
        self.owner
    }

    pub fn balance(&self) -> Value {
        self.balance
    }

    /// Commitment to this account state, hidden by `blind`: a Poseidon hash
    /// binding every committed field — the owner, the current (post-transition)
    /// public key, the balance, both coin lists, and the ledger anchor. This is
    /// the value a [`Sigil`](crate::claim::sigil::Sigil) signs, and the value a
    /// state-transition proof will eventually open.
    ///
    /// The coin lists are count-prefixed so the boundary between them is
    /// unambiguous; the total input is length-prefixed by the hash itself.
    pub fn commit(&self, blind: u128) -> AccountStateCommitment {
        let coins = self.received_coins.len() + self.sent_coins.len();
        let mut preimage = Vec::with_capacity(32 + 32 + 8 + 16 + 66 + 2 * 4 + coins * 32);
        preimage.extend_from_slice(&self.owner.to_bytes());
        preimage.extend_from_slice(&self.public_key.to_bytes());
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&blind.to_le_bytes());
        preimage.extend_from_slice(&self.ledger_state.commitment_bytes());
        for list in [&self.received_coins, &self.sent_coins] {
            preimage.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for id in list.iter() {
                preimage.extend_from_slice(id);
            }
        }
        AccountStateCommitment(hash_bytes(&preimage))
    }

    /// A hash of the account state, used to derive coin identifiers (ZKCoins
    /// `AccountState::hash`).
    pub fn hash(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(72);
        preimage.extend_from_slice(&self.owner.to_bytes());
        preimage.extend_from_slice(&self.balance.0.to_le_bytes());
        preimage.extend_from_slice(&self.public_key.to_bytes());
        sha256::Hash::hash(&preimage).to_byte_array()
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
    /// coin. Its identifier binds to the post-debit account-state hash and the
    /// coin's index (ZKCoins construction).
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, BalanceError> {
        self.balance = self
            .balance
            .checked_sub(amount)
            .ok_or(BalanceError::InsufficientBalance)?;
        let index = self.sent_coins.len() as u32;
        let identifier = coin_identifier(self.hash(), index);
        self.sent_coins.push(identifier);
        Ok(Coin {
            identifier,
            recipient,
            amount,
        })
    }

    /// Receive a coin addressed to this account, crediting the balance. Rejects
    /// a coin for another account or one already received.
    pub fn receive(&mut self, coin: &Coin) -> Result<(), BalanceError> {
        if coin.recipient != self.owner {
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
