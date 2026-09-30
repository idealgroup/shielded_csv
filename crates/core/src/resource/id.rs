use crate::{
    account::AccountState,
    claim::sigil::Sigil,
    hash::{Digest, hash_bytes},
    resource::Resource,
};
use bitcoin::Network;
use bitcoin::bip32::{ChildNumber, Xpriv};
use rand::{RngExt, rngs::StdRng};
use secp256k1::{Keypair, Parity, SECP256K1, SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

/// The wallet-side root of an account: a seed bound to a ledger accumulator.
///
/// Everything account-side derives from this pair — the genesis key
/// ([`Self::genesis_privkey`]), the salt, and from those the protocol's
/// account id ([`account_id`]) and the [`Self::identity`] digest an
/// [`Address`] commits to. All are fixed when the account is created and
/// never move.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
    /// The ledger accumulator the account was created against — `com(ledger)`
    /// in the spec's `id`. The signed history-MMR root
    /// ([`StateRoot::digest`](crate::ledger::StateRoot::digest)) at that
    /// point — append-only, so the bound root stays provably an ancestor of
    /// every later signed root — or
    /// [`ZERO_DIGEST`](crate::hash::ZERO_DIGEST) for a cold-created account.
    pub ledger_accumulator: Digest,
}

impl ID {
    /// This ID's identity digest — what its addresses commit to.
    pub fn identity(&self) -> Digest {
        self.randomness.identity(&self.ledger_accumulator)
    }

    /// The genesis ephemeral private key this ID derives.
    pub fn genesis_privkey(&self) -> PrivateKey {
        self.randomness.genesis_privkey(&self.ledger_accumulator)
    }

    /// This ID's diversified address at `index` (see [`Address::derive`]).
    pub fn address(&self, index: u32) -> Address {
        Address::derive(&self.identity(), &self.randomness.address_blind(index))
    }

    /// This ID's ephemeral key at rotation `index` (see
    /// [`IDSeed::ephemeral_privkey`]).
    pub fn ephemeral_privkey(&self, index: u32) -> PrivateKey {
        self.randomness
            .ephemeral_privkey(&self.ledger_accumulator, index)
    }
}

/// Domain-separation tags for the account-side preimages below. Several of
/// them hash the same `seed ‖ ledger_accumulator` — the genesis key, the salt
/// and the key-schedule master — so without distinct tags two different
/// quantities could collide.
///
/// **These tags are protocol format.** They are inside the byte string that
/// [`hash_bytes`] absorbs, which itself carries the hash-level tag separating a
/// byte-string hash from an accumulator node merge (see [`crate::hash`]).
pub(crate) mod tag {
    /// [`identity`] — the hashed account id addresses are built on.
    pub const IDENTITY: u8 = 0x01;
    /// [`IDSeed::genesis_privkey`] — the genesis nullifying key.
    pub const GENESIS_KEY: u8 = 0x02;
    /// [`IDSeed::address_blind`] — a per-index address blinding factor.
    pub const ADDRESS_BLIND: u8 = 0x03;
    /// [`Address::derive`] — a diversified address.
    pub const ADDRESS: u8 = 0x04;
    /// The re-hash step of the digest→scalar mapping in
    /// [`IDSeed::genesis_privkey`].
    pub const KEY_RETRY: u8 = 0x05;
    /// [`IDSeed::master_xpriv`] — the BIP32 master the ephemeral keys after
    /// genesis descend from.
    pub const KEY_SCHEDULE: u8 = 0x06;
    /// The message a sigil's signature is over: the account commitment and
    /// the sigil anchor (`claim::sigil`).
    pub const SIGIL_MESSAGE: u8 = 0x07;
    /// [`account_id`] — the account id binding its root and genesis key.
    pub const ACCOUNT_ID: u8 = 0x08;
    /// [`IDSeed::salt`] — the secret that hides the account id.
    pub const SALT: u8 = 0x09;
}

/// The protocol's **account id**: the ledger accumulator the account is bound
/// to, its genesis key, and a salt.
///
/// ```text
/// id = H(0x08 ‖ ledger_accumulator ‖ genesis_pubkey ‖ salt)
/// ```
///
/// Hashing the genesis key in is what fixes an account's first nullifier:
/// two genesis states of one identity carry the same key, so at most one of
/// them is ever finalised, and a coin credited to both is spent at most once.
/// The genesis relation checks it with hashing alone. The salt keeps the id
/// unguessable from the published key and the public roots.
///
/// **Layout is protocol format** — the genesis relation recomputes it.
pub fn account_id(
    ledger_accumulator: &Digest,
    genesis_pubkey: &PublicKey,
    salt: &Digest,
) -> Digest {
    let mut preimage = [0u8; 97];
    preimage[0] = tag::ACCOUNT_ID;
    preimage[1..33].copy_from_slice(ledger_accumulator);
    preimage[33..65].copy_from_slice(&genesis_pubkey.to_bytes());
    preimage[65..].copy_from_slice(salt);
    hash_bytes(&preimage)
}

/// The **identity** of the account `account_id` names: the value every one of
/// its addresses is built on.
///
/// ```text
/// identity = H(0x01 ‖ account_id)
/// ```
///
/// The blind that makes an address unlinkable enters at [`Address::derive`].
///
/// **Layout is protocol format** — the genesis relation recomputes it, and the
/// transition-4 circuit ("verify recipient: Address belongs to current
/// account") opens addresses against it.
pub fn identity(account_id: &Digest) -> Digest {
    let mut preimage = [0u8; 33];
    preimage[0] = tag::IDENTITY;
    preimage[1..].copy_from_slice(account_id);
    hash_bytes(&preimage)
}

impl Resource for ID {
    type Claim = Sigil;
    type Owner = AccountState;
    // `AccountState` no longer implements `State` (`StateTransitionProof` and
    // its `impl State for AccountState` were removed as redundant with
    // `crate::relations`); `Validator` is the only `State` impl left in this
    // exploratory seam.
    type State = crate::state::ledger::Validator;
}

/// The 32-byte master entropy of an account, seeding its BIP32 key tree.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct IDSeed(pub [u8; 32]);

impl IDSeed {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    /// The BIP32 master key the ephemeral keys after genesis descend from:
    ///
    /// ```text
    /// master = H(0x06 ‖ seed ‖ ledger_accumulator)
    /// ```
    ///
    /// The accumulator is in the preimage so that one seed bound at two
    /// accumulators — two identities — has two disjoint key schedules, not
    /// one shared past the genesis key. **Layout is protocol format.**
    pub fn master_xpriv(&self, ledger_accumulator: &Digest) -> Xpriv {
        let entropy = hash_bytes(&Self::tagged(
            tag::KEY_SCHEDULE,
            &self.0,
            ledger_accumulator,
        ));
        Xpriv::new_master(Network::Bitcoin, &entropy)
            .expect("a 32-byte digest is a valid master key")
    }

    /// The account's **identity** at `ledger_accumulator`: the [`identity`]
    /// of the [`account_id`] binding that accumulator, this seed's genesis key
    /// there and its [`Self::salt`].
    pub fn identity(&self, ledger_accumulator: &Digest) -> Digest {
        identity(&account_id(
            ledger_accumulator,
            &self.genesis_privkey(ledger_accumulator).derive_pubkey(),
            &self.salt(ledger_accumulator),
        ))
    }

    /// The salt hiding the account id:
    ///
    /// ```text
    /// salt = H(0x09 ‖ seed ‖ ledger_accumulator)
    /// ```
    ///
    /// Derived rather than drawn, so seed-only recovery restores the id.
    pub fn salt(&self, ledger_accumulator: &Digest) -> Digest {
        hash_bytes(&Self::tagged(tag::SALT, &self.0, ledger_accumulator))
    }

    /// The blinding factor for the account's address at `index`:
    ///
    /// ```text
    /// blind_i = H(0x03 ‖ seed ‖ i_le)
    /// ```
    ///
    /// Deriving blinds from the seed (rather than storing them) is what makes
    /// **seed-only recovery** restore every address the wallet ever issued: the
    /// keyfile needs to remember only how many were issued, not what they were.
    ///
    /// **Layout is protocol format** (same circuit as [`Self::identity`]).
    pub fn address_blind(&self, index: u32) -> Digest {
        let mut preimage = [0u8; 37];
        preimage[0] = tag::ADDRESS_BLIND;
        preimage[1..33].copy_from_slice(&self.0);
        preimage[33..].copy_from_slice(&index.to_le_bytes());
        hash_bytes(&preimage)
    }

    /// `tag ‖ seed ‖ accumulator`, the shared shape of the seed-derived
    /// preimages.
    pub(crate) fn tagged(tag: u8, seed: &[u8; 32], accumulator: &Digest) -> [u8; 65] {
        let mut preimage = [0u8; 65];
        preimage[0] = tag;
        preimage[1..33].copy_from_slice(seed);
        preimage[33..].copy_from_slice(accumulator);
        preimage
    }

    /// The account's **genesis** ephemeral (nullifying) private key, bound to
    /// the ledger accumulator the account was created against:
    ///
    /// ```text
    /// gen_privkey = H(0x02 ‖ seed ‖ ledger_accumulator)
    /// ```
    ///
    /// Binding the accumulator in keeps one seed's genesis keys at two
    /// accumulators apart, so a wallet never reuses a published key as the
    /// genesis key of a later account. No relation checks this derivation:
    /// the account id binds the resulting public key directly
    /// ([`account_id`]).
    ///
    /// # Digest → secp256k1 scalar
    ///
    /// A candidate is accepted only when it is in `[1, n)` *and* its point has
    /// even Y: a rejected candidate is re-hashed with an appended counter
    /// byte, the counter rising until one is accepted. Half of all candidates
    /// pass the parity test, so the search is short.
    ///
    /// Each candidate hashes the *base* digest rather than the previous
    /// candidate (`Self::genesis_key_at`), so the key at any counter is one
    /// hash away and a verifier handed the counter that worked reproduces it
    /// without repeating the search.
    pub fn genesis_privkey(&self, ledger_accumulator: &Digest) -> PrivateKey {
        let base = hash_bytes(&Self::tagged(tag::GENESIS_KEY, &self.0, ledger_accumulator));
        if let Some(secret) = even_y_scalar(&base) {
            return PrivateKey(secret);
        }
        for counter in 0u8..=u8::MAX {
            if let Some(secret) = even_y_scalar(&Self::genesis_key_at(&base, counter)) {
                return PrivateKey(secret);
            }
        }
        unreachable!("256 consecutive candidates rejected")
    }

    /// The genesis-key candidate at retry `counter`: `H(0x05 ‖ base ‖
    /// counter)`, where `base` is `H(0x02 ‖ seed ‖ ledger_accumulator)`.
    /// Indexed off the base rather than chained off the previous candidate,
    /// so any counter is one hash away.
    fn genesis_key_at(base: &Digest, counter: u8) -> Digest {
        let mut retry = [0u8; 34];
        retry[0] = tag::KEY_RETRY;
        retry[1..33].copy_from_slice(base);
        retry[33] = counter;
        hash_bytes(&retry)
    }

    /// The account's ephemeral (nullifying) key at rotation `index` — the key
    /// whose x-only pubkey is the nullifier that transition exposes.
    ///
    /// Index 0 is the genesis key, [`Self::genesis_privkey`]. Every later index is the BIP32 child at `index + 1`
    /// of the master key [`Self::master_xpriv`] derives from the seed and the
    /// accumulator. Children 0 and 1 go unused: 0 was the old identity key,
    /// which an ID-committing address no longer needs, and 1 was genesis,
    /// which is not BIP32-derived at all.
    ///
    /// Deriving the whole schedule from `(seed, accumulator, index)` is what
    /// lets an account state carry three consecutive keys — the one it already
    /// spent, the one its own spend exposes, and the one after that — while
    /// persisting none of them. The spec draws each afresh at random per
    /// finalisation instead; that divergence is confined to this function.
    pub fn ephemeral_privkey(&self, ledger_accumulator: &Digest, index: u32) -> PrivateKey {
        match index {
            0 => self.genesis_privkey(ledger_accumulator),
            n => PrivateKey::derive(&self.master_xpriv(ledger_accumulator), n + 1),
        }
    }
}

/// `bytes` as a secp256k1 scalar, if it lies in `[1, n)` and its point has
/// even Y.
pub fn even_y_scalar(bytes: &Digest) -> Option<SecretKey> {
    SecretKey::from_slice(bytes)
        .ok()
        .filter(|secret| secret.x_only_public_key(SECP256K1).1 == Parity::Even)
}

/// An account's ephemeral private key (a secp256k1 secret key).
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct PrivateKey(pub SecretKey);

impl PrivateKey {
    /// The BIP32 child private key at `index` of `master` — the key rotation
    /// used to advance the account state (see `glass_wallet`).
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

/// A payment address: a **blinded commitment to an account ID**, which coins
/// can be sent to (the spec's Address).
///
/// ```text
/// address_i = H(0x04 ‖ identity ‖ blind_i)
/// ```
///
/// where `identity` is [`IDSeed::identity`] and `blind_i` is
/// [`IDSeed::address_blind`]. The blind hides *which* account an address
/// belongs to; varying `i` gives **diversified addresses** — many
/// simultaneously valid, mutually unlinkable addresses for one ID, so a payer
/// holding one cannot link it to payments made to another. That is the
/// recipient-privacy property a single lifetime address cannot have.
///
/// **Layout is protocol format**: the receiving side re-derives it to check the
/// spec's transition-4 condition, "Address belongs to current account". Note
/// what is *pinned* in that check and what is free — see
/// [`AccountState::receive`](crate::account::AccountState::receive).
///
/// It commits to the ID, deliberately not to any *key*: an account's ephemeral
/// keys rotate on every spend, so an address built on one could not outlive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address(pub Digest);

impl Address {
    /// Derive the address opening to `identity` under `blind`.
    pub fn derive(identity: &Digest, blind: &Digest) -> Self {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::ADDRESS;
        preimage[1..33].copy_from_slice(identity);
        preimage[33..].copy_from_slice(blind);
        Self(hash_bytes(&preimage))
    }

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole key schedule is a function of the seed *and* the
    /// accumulator: one seed bound at two accumulators yields two identities
    /// with disjoint keys at every index, while the same binding reproduces
    /// the same schedule.
    #[test]
    fn the_key_schedule_binds_the_accumulator_at_every_index() {
        let seed = IDSeed([7u8; 32]);
        let (a, b) = ([1u8; 32], [2u8; 32]);
        for index in 0..4 {
            assert_eq!(
                seed.ephemeral_privkey(&a, index),
                seed.ephemeral_privkey(&a, index),
                "deterministic at {index}"
            );
            assert_ne!(
                seed.ephemeral_privkey(&a, index),
                seed.ephemeral_privkey(&b, index),
                "distinct across accumulators at {index}"
            );
        }
        // Consecutive indices are distinct keys, and the genesis key is
        // hashed from the seed rather than a BIP32 child.
        assert_ne!(seed.ephemeral_privkey(&a, 1), seed.ephemeral_privkey(&a, 2));
        assert_eq!(seed.ephemeral_privkey(&a, 0), seed.genesis_privkey(&a));
        assert_ne!(seed.identity(&a), seed.identity(&b));
    }

    /// The genesis key's point has even Y for every seed; roughly half the
    /// raw digests fail that and take the retry path.
    #[test]
    fn the_genesis_key_always_has_an_even_y_point() {
        let mut retried = 0;
        for byte in 0..64u8 {
            let seed = IDSeed([byte; 32]);
            let key = seed.genesis_privkey(&[1u8; 32]);
            assert_eq!(key.0.x_only_public_key(SECP256K1).1, Parity::Even);
            let base = hash_bytes(&IDSeed::tagged(tag::GENESIS_KEY, &seed.0, &[1u8; 32]));
            if even_y_scalar(&base).is_none() {
                retried += 1;
            }
        }
        assert!(retried > 0, "some seeds take the retry path");
    }
}
