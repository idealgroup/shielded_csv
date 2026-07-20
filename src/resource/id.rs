use crate::{
    claim::sigil::Sigil,
    resource::Resource,
    state::{account::AccountState, ledger::BlockHeight},
};
use bitcoin::Network;
use bitcoin::bip32::{ChildNumber, Xpriv};
use bitcoin::hashes::{Hash, sha256};
use rand::{RngExt, rngs::StdRng};
use secp256k1::{Keypair, SECP256K1, SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
    /// Since consensus is unable to check the global uniqueness of an ID, the
    /// block height is included in the definition of ID to ensure uniqueness.
    pub genesis_block_height: BlockHeight,
}

impl Resource for ID {
    type Claim = Sigil;
    type Owner = AccountState;
    type State = AccountState;
}

/// The 32-byte master entropy of an account, seeding its BIP32 key tree.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct IDSeed(pub [u8; 32]);

impl IDSeed {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    /// The BIP32 master key derived from this seed.
    pub fn master_xpriv(&self) -> Xpriv {
        Xpriv::new_master(Network::Bitcoin, &self.0).expect("a 32-byte seed is a valid master key")
    }

    /// The account's genesis (index 0) private key.
    pub fn derive_privkey(&self) -> PrivateKey {
        PrivateKey::derive(&self.master_xpriv(), 0)
    }
}

/// An account's ephemeral private key (a secp256k1 secret key).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct PrivateKey(pub SecretKey);

impl PrivateKey {
    /// The account's genesis private key from its seed.
    pub fn from_seed(seed: IDSeed) -> Self {
        seed.derive_privkey()
    }

    /// The BIP32 child private key at `index` of `master` — the key rotation
    /// used to advance the account state (see [`crate::wallet`]).
    pub fn derive(master: &Xpriv, index: u32) -> Self {
        let child = master
            .derive_priv(SECP256K1, &[ChildNumber::Normal { index }])
            .expect("normal child derivation cannot fail");
        Self(child.private_key)
    }

    pub fn random(rng: &mut StdRng) -> Self {
        // A uniformly random 32-byte string is a valid secret key with
        // overwhelming probability; retry the negligible bad draws.
        loop {
            if let Ok(secret) = SecretKey::from_slice(&rng.random::<[u8; 32]>()) {
                return Self(secret);
            }
        }
    }

    pub(crate) fn keypair(&self) -> Keypair {
        Keypair::from_secret_key(SECP256K1, &self.0)
    }

    /// The x-only public key this secret nullifies to.
    pub fn derive_pubkey(&self) -> PublicKey {
        PublicKey(XOnlyPublicKey::from_keypair(&self.keypair()).0)
    }
}

/// An account's public key: a 32-byte x-only key, used directly as the
/// nullifier.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct PublicKey(pub XOnlyPublicKey);

impl PublicKey {
    /// The 32-byte x-only serialization (also the nullifier).
    pub fn to_bytes(self) -> [u8; 32] {
        self.0.serialize()
    }

    /// Parse an x-only key from its 32-byte serialization; `Err` if the bytes
    /// are not a valid x-only public key.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, secp256k1::Error> {
        Ok(Self(XOnlyPublicKey::from_slice(&bytes)?))
    }
}

/// A payment address: a commitment to an account that coins are sent to.
///
/// Derived by hashing the account's public key with a blinding factor, so the
/// address can't be linked to the pubkeys the account publishes on-chain
/// (following ZKCoins). An account can expose several diversified addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address(pub [u8; 32]);

impl Address {
    /// Derive an address from `pubkey` blinded by `blind`.
    pub fn derive(pubkey: PublicKey, blind: u128) -> Self {
        let mut preimage = [0u8; 48];
        preimage[..32].copy_from_slice(&pubkey.to_bytes());
        preimage[32..].copy_from_slice(&blind.to_le_bytes());
        Self(sha256::Hash::hash(&preimage).to_byte_array())
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }
}
