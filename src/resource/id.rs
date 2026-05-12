use crate::{
    claim::tachygram::Tachygram,
    resource::Resource,
    state::{account::AccountState, ledger::BlockHeight},
};
use rand::{RngExt, rngs::StdRng};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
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

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PublicKey(u128);
