use crate::{
    claim::tachygram::Tachygram,
    resource::Resource,
    state::{account::AccountState, ledger::BlockHeight},
};
use rand::{RngExt, rngs::StdRng};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
    /// Since consensus is unable to check the global uniqueness of an ID, the
    /// block height is included in the definition of ID to ensure uniqueness.
    pub genesis_block_height: BlockHeight,
}

impl Resource for ID {
    type Claim = Tachygram;
    type Owner = AccountState;
    type State = AccountState;
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct IDSeed(pub u128);

impl IDSeed {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    pub fn derive_privkey(&self) -> PrivateKey {
        PrivateKey(self.0)
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PrivateKey(pub u128);

impl PrivateKey {
    pub fn from_seed(seed: IDSeed) -> Self {
        Self(seed.0)
    }

    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    pub fn derive_pubkey(&self) -> PublicKey {
        PublicKey(self.0)
    }
}

#[derive(Debug, PartialEq, Clone, Copy, Serialize, Deserialize)]
pub struct PublicKey(u128);

impl PublicKey {
    pub fn to_le_bytes(self) -> [u8; 16] {
        self.0.to_le_bytes()
    }

    pub fn from_le_bytes(bytes: [u8; 16]) -> Self {
        Self(u128::from_le_bytes(bytes))
    }
}
