use crate::{
    account::AccountState,
    claim::sigil::Sigil,
    hash::{Digest, hash_bytes},
    resource::Resource,
};
use bitcoin::Network;
use bitcoin::bip32::{ChildNumber, Xpriv};
use rand::{RngExt, rngs::StdRng};
use secp256k1::{Keypair, SECP256K1, SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

/// The wallet-side root of an account: a seed bound to a ledger accumulator.
///
/// Everything account-side derives from this pair — the genesis key
/// ([`Self::genesis_privkey`]), the salt, and from those the account's
/// [`Self::identity`], which an [`Address`] commits to. All are fixed when the
/// account is created and never move.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
    /// The ledger accumulator the account was created against, which its
    /// [`identity`] binds: the signed history-MMR root
    /// ([`StateRoot::digest`](crate::ledger::StateRoot::digest)) at that
    /// point — append-only, so the bound root stays provably an ancestor of
    /// every later signed root.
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
/// them hash the seed — the salt, the address blinds and the key-schedule
/// master — so without distinct tags two different quantities could collide.
///
/// **These tags are protocol format.** They are inside the byte string that
/// [`hash_bytes`] absorbs, which itself carries the hash-level tag separating a
/// byte-string hash from an accumulator node merge (see [`crate::hash`]).
pub(crate) mod tag {
    /// [`identity`] — the account id addresses are built on.
    pub const IDENTITY: u8 = 0x01;
    /// [`IDSeed::salt`] — the secret that hides the identity.
    pub const SALT: u8 = 0x02;
    /// [`IDSeed::address_blind`] — a per-index address blinding factor.
    pub const ADDRESS_BLIND: u8 = 0x03;
    /// [`Address::derive`] — a diversified address.
    pub const ADDRESS: u8 = 0x04;
    /// [`IDSeed::master_xpriv`] — the BIP32 master every ephemeral key
    /// descends from.
    pub const KEY_SCHEDULE: u8 = 0x05;
    /// The message a sigil's signature is over: the account commitment and
    /// the sigil anchor (`claim::sigil`).
    pub const SIGIL_MESSAGE: u8 = 0x06;
    /// The message a publisher's receipt is over: its key and the sigil it
    /// accepted (`claim::sigil`).
    pub const RECEIPT_MESSAGE: u8 = 0x07;
    /// [`IDSeed::backup_key`] — the key that signs the account's backup and
    /// names it at a courier.
    pub const BACKUP_KEY: u8 = 0x08;
    /// [`IDSeed::backup_cipher_key`] — the key the backup is encrypted under.
    pub const BACKUP_CIPHER: u8 = 0x09;
    /// The message a backup's signature is over: its key, the backup it
    /// replaces and its own hash (`crate::backup`).
    pub const BACKUP_MESSAGE: u8 = 0x0a;
    /// [`IDSeed::contact_key`] — the key that signs the payment requests a
    /// wallet sends its contacts.
    pub const CONTACT_KEY: u8 = 0x0b;
    /// The message a payment request sent to a contact is signed over
    /// (`crate::contact`).
    pub const REQUEST_MESSAGE: u8 = 0x0c;
    /// An MMR root: the bagged peaks bound to the leaf count
    /// (`crate::ledger::mmr`).
    pub const MMR_ROOT: u8 = 0x0d;
    /// [`WithdrawalOpening::commitment`] — a withdrawal commitment, the
    /// recipient field of a coin paid to an L1 script rather than an account
    /// (`claim::withdrawal`).
    ///
    /// [`WithdrawalOpening::commitment`]: crate::claim::withdrawal::WithdrawalOpening::commitment
    pub const WITHDRAWAL: u8 = 0x0e;
    /// [`withdrawal_key`] — the key the bridge records a paid withdrawal
    /// under: a hash of the coin's whole outgoing leaf.
    ///
    /// [`withdrawal_key`]: crate::claim::withdrawal::withdrawal_key
    pub const WITHDRAWAL_KEY: u8 = 0x0f;
    /// The message a bridge's acknowledgement of a withdrawal claim is
    /// signed over: its key and the claim's withdrawal key
    /// (`claim::withdrawal`).
    pub const ACKNOWLEDGEMENT_MESSAGE: u8 = 0x10;
    /// [`IDSeed::faucet_token_key`] — the secret a wallet's faucet claim
    /// tokens derive from.
    pub const FAUCET_TOKEN_KEY: u8 = 0x11;
    /// A Lightning withdrawal commitment to a canonical signed BOLT11
    /// invoice and a fresh salt (`claim::withdrawal`).
    pub const LIGHTNING_WITHDRAWAL: u8 = 0x12;
    /// The message a validator's signature over a block it sequenced is
    /// over: the consensus version, the block's ordinal, its bundle and
    /// its root (`crate::validator`).
    pub const BLOCK_MESSAGE: u8 = 0x13;
    /// [`IDSeed::escrow_secret`] — the secret of the escrow account a wallet
    /// tips an unregistered handle through.
    pub const ESCROW_SECRET: u8 = 0x14;
    /// The message a wallet signs with its name key to authenticate to a
    /// names service (`crate::contact`).
    pub const NAMES_MESSAGE: u8 = 0x15;
    /// [`IDSeed::name_key`] — the key a names service binds an X account
    /// to.
    pub const NAME_KEY: u8 = 0x16;
    /// [`IDSeed::payout_hint_mask`] — what masks the address index a
    /// wallet's claim at a names service carries.
    pub const PAYOUT_HINT: u8 = 0x17;
}

/// The account's **identity** — its account id: the ledger accumulator the
/// account is bound to, its genesis key, and a salt.
///
/// ```text
/// identity = H(0x01 ‖ ledger_accumulator ‖ genesis_pubkey ‖ salt)
/// ```
///
/// Every address of the account opens to it; the blind that makes an address
/// unlinkable enters at [`Address::derive`]. Hashing the genesis key in is
/// what fixes an account's first nullifier: two genesis states of one
/// identity carry the same key, so at most one of them is ever finalised, and
/// a coin credited to both is spent at most once. The salt keeps the identity
/// unguessable from the published key and the public roots.
///
/// **Layout is protocol format** — the genesis relation recomputes it, and the
/// transition-4 circuit ("verify recipient: Address belongs to current
/// account") opens addresses against it.
pub fn identity(ledger_accumulator: &Digest, genesis_pubkey: &PublicKey, salt: &Digest) -> Digest {
    let mut preimage = [0u8; 97];
    preimage[0] = tag::IDENTITY;
    preimage[1..33].copy_from_slice(ledger_accumulator);
    preimage[33..65].copy_from_slice(&genesis_pubkey.to_bytes());
    preimage[65..].copy_from_slice(salt);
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
#[derive(PartialEq, Eq, Clone, Copy)]
pub struct IDSeed(pub [u8; 32]);

/// Redacted: a seed is never printed.
impl std::fmt::Debug for IDSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IDSeed(..)")
    }
}

impl IDSeed {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }

    /// The BIP32 master key every ephemeral key descends from:
    ///
    /// ```text
    /// master = H(0x05 ‖ seed ‖ ledger_accumulator)
    /// ```
    ///
    /// The accumulator is in the preimage so that one seed bound at two
    /// accumulators — two identities — has two disjoint key schedules, genesis
    /// key included, so a wallet never reuses a published key as the genesis
    /// key of a later account. **Layout is protocol format.**
    pub fn master_xpriv(&self, ledger_accumulator: &Digest) -> Xpriv {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::KEY_SCHEDULE;
        preimage[1..33].copy_from_slice(&self.0);
        preimage[33..].copy_from_slice(ledger_accumulator);
        let entropy = hash_bytes(&preimage);
        Xpriv::new_master(Network::Bitcoin, &entropy)
            .expect("a 32-byte digest is a valid master key")
    }

    /// The account's **identity** at `ledger_accumulator`: the [`identity`]
    /// binding that accumulator, this seed's genesis key there and its
    /// [`Self::salt`].
    pub fn identity(&self, ledger_accumulator: &Digest) -> Digest {
        identity(
            ledger_accumulator,
            &self.genesis_privkey(ledger_accumulator).derive_pubkey(),
            &self.salt(),
        )
    }

    /// The salt hiding the identity:
    ///
    /// ```text
    /// salt = H(0x02 ‖ seed)
    /// ```
    ///
    /// Derived rather than drawn, so seed-only recovery restores the
    /// identity. The accumulator and the genesis key already make each
    /// account's identity distinct, so one salt serves every account of a
    /// seed.
    pub fn salt(&self) -> Digest {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::SALT;
        preimage[1..].copy_from_slice(&self.0);
        hash_bytes(&preimage)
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

    /// The key that signs the payment requests this seed's wallet sends its
    /// contacts, whose x-only public key its contact card carries:
    ///
    /// ```text
    /// contact_key = H(0x0b ‖ seed)
    /// ```
    ///
    /// From the seed alone, so a wallet restored from it signs as before and
    /// the cards its contacts saved still name it.
    pub fn contact_key(&self) -> PrivateKey {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::CONTACT_KEY;
        preimage[1..].copy_from_slice(&self.0);
        PrivateKey(
            SecretKey::from_slice(&hash_bytes(&preimage))
                .expect("a digest is a valid secret key with overwhelming probability"),
        )
    }

    /// The key that signs this seed's account backup, whose x-only public
    /// key names the backup at a courier:
    ///
    /// ```text
    /// backup_key = H(0x08 ‖ seed)
    /// ```
    ///
    /// From the seed alone, not the accumulator, so the words alone find the
    /// backup that holds the accumulator. A seed has one backup.
    pub fn backup_key(&self) -> PrivateKey {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::BACKUP_KEY;
        preimage[1..].copy_from_slice(&self.0);
        PrivateKey(
            SecretKey::from_slice(&hash_bytes(&preimage))
                .expect("a digest is a valid secret key with overwhelming probability"),
        )
    }

    /// The secret this seed's faucet claim tokens derive from (their nonces
    /// and blinds, in the wallet crate's `faucet_tokens`):
    ///
    /// ```text
    /// faucet_token_key = H(0x11 ‖ seed)
    /// ```
    ///
    /// From the seed alone, so a restored wallet asks a faucet for the same
    /// tokens again. Whoever holds it can redeem the wallet's unspent tokens
    /// and link them to the sign-in that issued them.
    pub fn faucet_token_key(&self) -> Digest {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::FAUCET_TOKEN_KEY;
        preimage[1..].copy_from_slice(&self.0);
        hash_bytes(&preimage)
    }

    /// The key a names service binds this seed's wallet's X account to: it
    /// signs the payment requests (bundles) the wallet uploads there and the
    /// calls it makes as that name:
    ///
    /// ```text
    /// name_key = H(0x16 ‖ seed)
    /// ```
    ///
    /// Apart from [`Self::contact_key`], so that a lookup of the handle,
    /// which returns this key, does not name the wallet to whoever holds one
    /// of its contact cards. From the seed alone, so a restored wallet
    /// speaks for its name again.
    pub fn name_key(&self) -> PrivateKey {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::NAME_KEY;
        preimage[1..].copy_from_slice(&self.0);
        PrivateKey(
            SecretKey::from_slice(&hash_bytes(&preimage))
                .expect("a digest is a valid secret key with overwhelming probability"),
        )
    }

    /// The mask over the index of the address `address` (one of this
    /// seed's, at that index) that a claim at a names service carries, so
    /// that a wallet restored from an earlier keyfile finds the address of
    /// a payout it has not issued yet without telling the service its
    /// index:
    ///
    /// ```text
    /// payout_hint_mask = H(0x17 ‖ seed ‖ address)[..4]
    /// ```
    ///
    /// The claim carries `index_le ⊕ mask`; the wallet recovers the index
    /// from the payout's address and checks the address is the one at it.
    pub fn payout_hint_mask(&self, address: &Address) -> [u8; 4] {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::PAYOUT_HINT;
        preimage[1..33].copy_from_slice(&self.0);
        preimage[33..].copy_from_slice(&address.to_bytes());
        let digest = hash_bytes(&preimage);
        let mut mask = [0u8; 4];
        mask.copy_from_slice(&digest[..4]);
        mask
    }

    /// The 16-byte secret of the escrow account this seed's wallet tips the
    /// handle `handle` through, in the `epoch`-th escrow account it opened
    /// (counted across all handles):
    ///
    /// ```text
    /// escrow_secret = H(0x14 ‖ seed ‖ epoch_le ‖ handle)[..16]
    /// ```
    ///
    /// `handle` is the handle as the wallet normalises it (lowercase, no
    /// `@`). The secret is a gift secret: its BIP39 words derive the escrow
    /// account (the wallet crate's `Gift`), so the wallet re-derives the
    /// account from its own seed to take a tip back, and whoever is handed
    /// the secret can spend from it too.
    pub fn escrow_secret(&self, handle: &str, epoch: u32) -> [u8; 16] {
        let mut preimage = Vec::with_capacity(1 + 32 + 4 + handle.len());
        preimage.push(tag::ESCROW_SECRET);
        preimage.extend_from_slice(&self.0);
        preimage.extend_from_slice(&epoch.to_le_bytes());
        preimage.extend_from_slice(handle.as_bytes());
        let digest = hash_bytes(&preimage);
        let mut secret = [0u8; 16];
        secret.copy_from_slice(&digest[..16]);
        secret
    }

    /// The symmetric key this seed's account backup is encrypted under:
    ///
    /// ```text
    /// backup_cipher_key = H(0x09 ‖ seed)
    /// ```
    pub fn backup_cipher_key(&self) -> Digest {
        let mut preimage = [0u8; 33];
        preimage[0] = tag::BACKUP_CIPHER;
        preimage[1..].copy_from_slice(&self.0);
        hash_bytes(&preimage)
    }

    /// The account's **genesis** ephemeral (nullifying) private key: the key
    /// schedule's first, [`Self::ephemeral_privkey`] at index 0. No relation
    /// checks this derivation: the identity binds the resulting public key
    /// directly ([`identity`]).
    pub fn genesis_privkey(&self, ledger_accumulator: &Digest) -> PrivateKey {
        self.ephemeral_privkey(ledger_accumulator, 0)
    }

    /// The account's ephemeral (nullifying) key at rotation `index` — the key
    /// whose x-only pubkey is the nullifier that transition exposes.
    ///
    /// The key at `index` is the BIP32 child at `index` of the master key
    /// [`Self::master_xpriv`] derives from the seed and the accumulator;
    /// index 0 is the genesis key.
    ///
    /// Deriving the whole schedule from `(seed, accumulator, index)` is what
    /// lets an account state carry three consecutive keys — the one it already
    /// spent, the one its own spend exposes, and the one after that — while
    /// persisting none of them. The spec draws each afresh at random per
    /// finalisation instead; that divergence is confined to this function.
    pub fn ephemeral_privkey(&self, ledger_accumulator: &Digest, index: u32) -> PrivateKey {
        PrivateKey::derive(&self.master_xpriv(ledger_accumulator), index)
    }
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
        // Consecutive indices are distinct keys, and the genesis key is the
        // schedule's first.
        assert_ne!(seed.ephemeral_privkey(&a, 1), seed.ephemeral_privkey(&a, 2));
        assert_eq!(seed.ephemeral_privkey(&a, 0), seed.genesis_privkey(&a));
        assert_ne!(seed.identity(&a), seed.identity(&b));
    }

    /// The account-side derivations are protocol format — a circuit and
    /// every wallet recompute them — so their outputs are pinned for one
    /// seed and accumulator.
    #[test]
    fn the_account_derivations_are_pinned() {
        let seed = IDSeed([7u8; 32]);
        let accumulator = [1u8; 32];
        let hex = |bytes: &[u8]| hex::encode(bytes);

        assert_eq!(
            hex(&seed.salt()),
            "f38302a325afb8852490bfdafe741cff8310a2ad19c06930164c17e489777de8"
        );
        assert_eq!(
            hex(&seed
                .genesis_privkey(&accumulator)
                .derive_pubkey()
                .to_bytes()),
            "3ff64486ff2bbf5213819603c1fc4f1e86ebe19563865284e4c9d9a2ae7001b5"
        );
        assert_eq!(
            hex(&seed
                .ephemeral_privkey(&accumulator, 1)
                .derive_pubkey()
                .to_bytes()),
            "9a223830169aafae37baf9ac11574ace28d4c387d8ef992b01ea966175e31a6d"
        );
        let identity = seed.identity(&accumulator);
        assert_eq!(
            hex(&identity),
            "1fac9267f988348d54766c39607c8eebb2cd8966820e517eb0b33f00f881759e"
        );
        assert_eq!(
            hex(&seed.address_blind(0)),
            "674631f74160bed2e8248a7a5f1948d70ae3002745658c77e1f3ccba27358772"
        );
        assert_eq!(
            hex(&Address::derive(&identity, &seed.address_blind(0)).0),
            "3d56fc214a8f81732b7d4150dc93e777918f28769f4ec0934ded16c50ef9b501"
        );
        assert_eq!(
            hex(&seed.contact_key().derive_pubkey().to_bytes()),
            "39821a17cdbffe86f8cd5d8663f6ef135c8320fbe0263a170853cd8a2adf82c3"
        );
        assert_eq!(
            hex(&seed.backup_key().derive_pubkey().to_bytes()),
            "489aa1ab64f1e3c1b84524299b8b4371848434b4184bbe2be9f4699dd8c21f9e"
        );
        assert_eq!(
            hex(&seed.backup_cipher_key()),
            "3ed1fca8106d80c93e97c5d5600983dc24515d2c452171b2e6940c3ca27c18ba"
        );
        assert_eq!(
            hex(&seed.faucet_token_key()),
            "f52abab02077f4379fd00ae58ed184c784d5774072ccc6698f2941bf8b77232e"
        );
        assert_eq!(
            hex(&seed.escrow_secret("alice", 0)),
            "b873f24ae75bfdb4436671dfd39b5158"
        );
        assert_ne!(
            seed.escrow_secret("alice", 1),
            seed.escrow_secret("alice", 0)
        );
        assert_ne!(seed.escrow_secret("bob", 0), seed.escrow_secret("alice", 0));
        assert_eq!(
            hex(&seed.name_key().derive_pubkey().to_bytes()),
            "0ca562a621167dba044974c80aa185bf09f6becf48d16ea618d1790548f69279"
        );
        assert_eq!(hex(&seed.payout_hint_mask(&Address([7; 32]))), "79406ac0");
        assert_ne!(
            seed.payout_hint_mask(&Address([8; 32])),
            seed.payout_hint_mask(&Address([7; 32]))
        );
        assert_ne!(
            IDSeed([0x44; 32]).payout_hint_mask(&Address([7; 32])),
            seed.payout_hint_mask(&Address([7; 32]))
        );
    }
}
