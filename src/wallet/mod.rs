//! A minimal client wallet: holds an account secret, builds
//! [`Transaction`]s, and (via [`PublisherClient`]) posts them to a publisher.
//!
//! This is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It mirrors the wallet in
//! ZeroSync's ZKCoins/Coins: a secret key persisted as hex, a locally tracked
//! nonce for replay-freshness, and a `send` that signs a transaction and POSTs
//! it to the configured publisher URL.
//!
//! The crypto is still stubbed (keys and signatures are `u128`s), so the
//! wallet's secret doubles as the account seed and its current ephemeral
//! private key. Sending a transaction advances the account state — it rotates
//! to a fresh ephemeral key — so every send nullifies a distinct key. The
//! caller persists the advanced wallet (see the `wallet` binary), which is why
//! there is no separate nonce to track.

use rand::{RngExt, rngs::StdRng};

use crate::claim::tachygram::AccountStateCommitment;
use crate::resource::id::{IDSeed, PrivateKey, PublicKey};
use crate::transaction::{Transaction, TxProof};

pub mod client;

pub use client::PublisherClient;

/// A client wallet holding its current account-state secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wallet {
    /// The current ephemeral private key (and account seed) — the key the next
    /// transaction nullifies. Rotated by [`Wallet::advance`].
    secret: u128,
}

impl Wallet {
    /// A wallet from a raw secret. The all-zero secret is bumped to `1` so the
    /// wallet never nullifies the reserved all-zero key.
    pub fn from_secret(secret: u128) -> Self {
        Self {
            secret: nonzero(secret),
        }
    }

    /// A wallet with a fresh random secret.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::from_secret(rng.random())
    }

    /// Parse a wallet from the hex encoding written by [`Wallet::to_hex`].
    pub fn from_hex(hex_str: &str) -> Result<Self, WalletError> {
        let bytes = hex::decode(hex_str.trim()).map_err(|_| WalletError::BadKeyEncoding)?;
        let bytes: [u8; 16] = bytes.try_into().map_err(|_| WalletError::BadKeyEncoding)?;
        Ok(Self::from_secret(u128::from_le_bytes(bytes)))
    }

    /// The wallet secret as little-endian hex, for keyfile storage.
    pub fn to_hex(&self) -> String {
        hex::encode(self.secret.to_le_bytes())
    }

    fn privkey(&self) -> PrivateKey {
        PrivateKey(self.secret)
    }

    /// The current public key — the nullifier preimage of the next transaction.
    pub fn public_key(&self) -> PublicKey {
        self.privkey().derive_pubkey()
    }

    /// Build a transaction transitioning the account to `commitment`.
    ///
    /// The tachygram nullifies the current ephemeral key and commits to the new
    /// account state; the proof is a placeholder.
    pub fn build_transaction(&self, commitment: AccountStateCommitment) -> Transaction {
        let (tachygram, _sig) = self.privkey().sign_account_state(IDSeed(self.secret), &commitment);
        Transaction::new(tachygram, TxProof)
    }

    /// Build a payment transaction to `recipient` for `amount`.
    ///
    /// With the stub crypto there are no note objects yet, so the recipient and
    /// amount are folded into the new account-state commitment — enough to
    /// produce a well-formed transaction per payment for the end-to-end
    /// publisher flow.
    pub fn build_payment(&self, recipient: u128, amount: u64) -> Transaction {
        let commitment = AccountStateCommitment(
            recipient
                .wrapping_mul(0x9E37_79B9)
                .wrapping_add(amount as u128),
        );
        self.build_transaction(commitment)
    }

    /// Advance to the next account state: a wallet with a fresh ephemeral key.
    ///
    /// Real account-state advancement picks a new ephemeral key committed to in
    /// the new state; with the stub crypto that is just a fresh random secret.
    /// The caller persists the result so the next send nullifies this new key.
    pub fn advance(&self, rng: &mut StdRng) -> Wallet {
        Wallet::generate(rng)
    }
}

/// The all-zero nullifier is reserved, so never let a wallet hold the all-zero
/// secret (which, under the stub crypto, would produce it).
fn nonzero(secret: u128) -> u128 {
    if secret == 0 { 1 } else { secret }
}

/// Errors from wallet key handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletError {
    /// The keyfile did not contain a 16-byte little-endian hex secret.
    BadKeyEncoding,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::BadKeyEncoding => {
                write!(f, "keyfile must be 16 bytes of little-endian hex")
            }
        }
    }
}

impl std::error::Error for WalletError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let wallet = Wallet::from_secret(0xDEAD_BEEF_CAFE);
        assert_eq!(Wallet::from_hex(&wallet.to_hex()), Ok(wallet));
    }

    #[test]
    fn from_hex_rejects_short_input() {
        assert_eq!(Wallet::from_hex("abcd"), Err(WalletError::BadKeyEncoding));
    }

    #[test]
    fn advancing_nullifies_a_distinct_key() {
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let wallet = Wallet::from_secret(7);
        let a = wallet.build_payment(1, 5);
        let b = wallet.advance(&mut rng).build_payment(1, 5);
        assert_ne!(a.tachygram.nullifier(), b.tachygram.nullifier());
    }

    #[test]
    fn zero_secret_avoids_the_reserved_nullifier() {
        // secret 0 would nullify the all-zero key without the `nonzero` bump.
        let wallet = Wallet::from_secret(0);
        assert_ne!(wallet.build_payment(0, 0).tachygram.nullifier(), [0u8; 32]);
    }
}
