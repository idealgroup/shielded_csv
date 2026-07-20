//! A minimal client wallet: holds a BIP32 master seed and the current
//! rotation index, builds [`Transaction`]s, and (via [`PublisherClient`]) posts
//! them to a publisher.
//!
//! This is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It mirrors ZeroSync's
//! ZKCoins/Coins wallet: a master key persisted to disk and a `send` that signs
//! a transaction and POSTs it to the configured publisher URL.
//!
//! The account's ephemeral key is the BIP32 child at the current `index`.
//! Sending advances the account state by bumping the index — a deterministic
//! rotation, so every send nullifies a distinct key and a re-derived wallet at
//! the same index reproduces the same key (a lost keyfile write is
//! recoverable). The keyfile stores `seed_hex:index`.

use rand::{RngExt, rngs::StdRng};

use crate::claim::sigil::AccountStateCommitment;
use crate::resource::id::{IDSeed, PrivateKey, PublicKey};
use crate::transaction::{Transaction, TxProof};

pub mod client;

pub use client::PublisherClient;

/// A client wallet: a 32-byte BIP32 master seed plus the current rotation
/// index (the account-state position).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wallet {
    seed: [u8; 32],
    index: u32,
}

impl Wallet {
    /// A wallet with a fresh random master seed at index 0.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self {
            seed: rng.random(),
            index: 0,
        }
    }

    /// A wallet from an explicit master seed at index 0.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self { seed, index: 0 }
    }

    /// The current rotation index.
    pub fn index(&self) -> u32 {
        self.index
    }

    fn id_seed(&self) -> IDSeed {
        IDSeed(self.seed)
    }

    /// The current ephemeral private key: the BIP32 child at `index`.
    fn privkey(&self) -> PrivateKey {
        PrivateKey::derive(&self.id_seed().master_xpriv(), self.index)
    }

    /// The current x-only public key — the nullifier of the next transaction.
    pub fn public_key(&self) -> PublicKey {
        self.privkey().derive_pubkey()
    }

    /// Serialise for keyfile storage as `seed_hex:index`.
    pub fn to_keyfile(&self) -> String {
        format!("{}:{}", hex::encode(self.seed), self.index)
    }

    /// Parse a wallet from the `seed_hex:index` encoding of [`Wallet::to_keyfile`].
    pub fn from_keyfile(contents: &str) -> Result<Self, WalletError> {
        let (seed_hex, index) = contents
            .trim()
            .split_once(':')
            .ok_or(WalletError::BadKeyEncoding)?;
        let bytes = hex::decode(seed_hex).map_err(|_| WalletError::BadKeyEncoding)?;
        let seed: [u8; 32] = bytes.try_into().map_err(|_| WalletError::BadKeyEncoding)?;
        let index = index.parse().map_err(|_| WalletError::BadKeyEncoding)?;
        Ok(Self { seed, index })
    }

    /// Build a transaction transitioning the account to `commitment`, signed by
    /// the current ephemeral key.
    pub fn build_transaction(&self, commitment: AccountStateCommitment) -> Transaction {
        let (sigil, _sig) = self
            .privkey()
            .sign_account_state(self.id_seed(), &commitment);
        Transaction::new(sigil, TxProof)
    }

    /// Build a payment transaction to `recipient` for `amount`.
    ///
    /// Placeholder: with no note model yet, the recipient and amount fold into
    /// the new account-state commitment — enough for a well-formed, signed
    /// transaction per payment for the end-to-end publisher flow.
    pub fn build_payment(&self, recipient: u128, amount: u64) -> Transaction {
        let commitment = AccountStateCommitment(
            recipient
                .wrapping_mul(0x9E37_79B9)
                .wrapping_add(amount as u128),
        );
        self.build_transaction(commitment)
    }

    /// Advance to the next account state by bumping the BIP32 rotation index.
    ///
    /// Deterministic — a wallet re-derived at the same index reproduces the same
    /// key, so a send whose keyfile write is lost can be recovered rather than
    /// stranding the account.
    pub fn advance(&self) -> Wallet {
        Self {
            seed: self.seed,
            index: self.index + 1,
        }
    }
}

/// Errors from wallet key handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletError {
    /// The keyfile was not a `seed_hex:index` pair with a 32-byte seed.
    BadKeyEncoding,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::BadKeyEncoding => {
                write!(f, "keyfile must be `seed_hex:index` with a 32-byte seed")
            }
        }
    }
}

impl std::error::Error for WalletError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyfile_round_trips() {
        let wallet = Wallet::from_seed([7u8; 32]).advance().advance();
        assert_eq!(Wallet::from_keyfile(&wallet.to_keyfile()), Ok(wallet));
    }

    #[test]
    fn from_keyfile_rejects_bad_input() {
        assert_eq!(
            Wallet::from_keyfile("abcd"),
            Err(WalletError::BadKeyEncoding)
        );
        assert_eq!(
            Wallet::from_keyfile("nothex:0"),
            Err(WalletError::BadKeyEncoding)
        );
    }

    #[test]
    fn advancing_nullifies_a_distinct_key() {
        let wallet = Wallet::from_seed([9u8; 32]);
        let a = wallet.build_payment(1, 5);
        let b = wallet.advance().build_payment(1, 5);
        assert_ne!(a.sigil.nullifier(), b.sigil.nullifier());
    }

    #[test]
    fn advance_is_deterministic() {
        // Re-deriving at the same index reproduces the same key.
        let wallet = Wallet::from_seed([3u8; 32]).advance();
        let same = Wallet::from_keyfile(&wallet.to_keyfile()).unwrap();
        assert_eq!(
            wallet.build_payment(1, 5).sigil.nullifier(),
            same.build_payment(1, 5).sigil.nullifier()
        );
    }
}
