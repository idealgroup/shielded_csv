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
        self.opening(index).address()
    }

    /// The public opening `(Q, b)` of this ID's address at `index`.
    pub fn opening(&self, index: u32) -> AddressOpening {
        AddressOpening {
            key: self.randomness.address_key(index).derive_pubkey(),
            binding: Address::binding(&self.identity(), &self.randomness.address_blind(index)),
        }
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
    // 0x0a, 0x0b and 0x0c are retired: the backup message, the per-seed
    // contact key and the request message moved to the courier's tagged
    // hashes (`crate::courier`) and per-address keys. Never reuse them.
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
    /// over: the network's identity, the block's ordinal, its body digest
    /// and its root (`crate::validator`).
    pub const BLOCK_MESSAGE: u8 = 0x13;
    /// [`Address::binding`] — the half of an address that binds it to the
    /// account id: `H_bid(identity, blind)`.
    pub const ADDRESS_BINDING: u8 = 0x14;
    /// [`IDSeed::address_key`] — the per-index key an address commits to.
    pub const ADDRESS_KEY: u8 = 0x15;

    // The ledger-side preimages. They start at 0x20, leaving the values
    // below for account-side tags.

    /// [`AccountState::commit`] — the account-state commitment a sigil
    /// signs.
    ///
    /// [`AccountState::commit`]: crate::account::AccountState::commit
    pub const ACCOUNT_COMMITMENT: u8 = 0x20;
    /// [`AccountState::hash`] — the account-state hash this wallet's coin
    /// tags are built on.
    ///
    /// [`AccountState::hash`]: crate::account::AccountState::hash
    pub const ACCOUNT_STATE_HASH: u8 = 0x21;
    /// [`coin_tag`] — this wallet's choice of tag for a coin it sends.
    ///
    /// [`coin_tag`]: crate::claim::coin::coin_tag
    pub const COIN_TAG: u8 = 0x22;
    /// [`ReceivedCoin::received_leaf`] — a coin's leaf in its receiver's
    /// accumulator.
    ///
    /// [`ReceivedCoin::received_leaf`]: crate::claim::coin::ReceivedCoin::received_leaf
    pub const RECEIVED_LEAF: u8 = 0x23;
    /// [`Coin::outgoing_leaf`] — a coin's leaf in its sender's accumulator.
    ///
    /// [`Coin::outgoing_leaf`]: crate::claim::coin::Coin::outgoing_leaf
    pub const OUTGOING_LEAF: u8 = 0x24;
    /// [`inclusion_leaf`] — an accepted sigil's leaf in its block's sigil
    /// tree.
    ///
    /// [`inclusion_leaf`]: crate::claim::sigil::inclusion_leaf
    pub const INCLUSION_LEAF: u8 = 0x25;
    /// [`bundle_signing_message`] — the message a publisher's bundle
    /// signature is over.
    ///
    /// [`bundle_signing_message`]: crate::claim::sigil::bundle_signing_message
    pub const BUNDLE_MESSAGE: u8 = 0x26;
    /// [`history_leaf`] — a block's leaf in the history MMR.
    ///
    /// [`history_leaf`]: crate::ledger::history_leaf
    pub const HISTORY_LEAF: u8 = 0x27;
    /// A node of the window sparse Merkle tree: every digest its hasher
    /// produces ([`KeccakSmtHasher`]).
    ///
    /// [`KeccakSmtHasher`]: crate::hash::KeccakSmtHasher
    pub const SMT_NODE: u8 = 0x28;
    /// [`key_of`] — the sparse Merkle tree key an item is stored under.
    ///
    /// [`key_of`]: crate::ledger::smt::key_of
    pub const SMT_KEY: u8 = 0x29;
    /// An MMR leaf: the hash of an appended item (`crate::ledger::mmr`).
    pub const MMR_LEAF: u8 = 0x2a;
    /// A block's sigil root: its sigil tree's root bound to the leaf count
    /// (`crate::ledger::block_tree`).
    pub const SIGIL_ROOT: u8 = 0x2b;
    /// [`NetworkId::derive`] — a network's identity, which its genesis leaf
    /// and its validator's signatures bind.
    ///
    /// [`NetworkId::derive`]: crate::parameters::NetworkId::derive
    pub const NETWORK: u8 = 0x2c;
    /// The message a validator's root signature is over: the network's
    /// identity and the root (`crate::validator`).
    pub const ROOT_MESSAGE: u8 = 0x2d;
    /// [`block_body_digest`] — a validator-sequenced block's body, its
    /// sigils' anchor groups, as the validator's block signature binds it.
    ///
    /// [`block_body_digest`]: crate::claim::sigil::block_body_digest
    pub const BLOCK_BODY: u8 = 0x2e;
    /// [`deposit_key`](crate::claim::deposit::deposit_key) — the key of a
    /// block's deposit account, a hash nobody can sign for.
    pub const DEPOSIT_KEY: u8 = 0x2f;
    /// [`deposit_coin_tag`](crate::claim::deposit::deposit_coin_tag) — a
    /// deposit coin's tag, from its L1 outpoint.
    pub const DEPOSIT_COIN: u8 = 0x30;
    /// [`send_coin_id`](crate::claim::coin::send_coin_id) — the spec's
    /// `H_send`, a sent coin's ID from its tag.
    pub const SEND_COIN_ID: u8 = 0x31;
    /// [`deposit_coin_id`](crate::claim::coin::deposit_coin_id) — the spec's
    /// `H_dep`, a deposit coin's ID from its tag.
    pub const DEPOSIT_COIN_ID: u8 = 0x32;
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
/// `genesis_key` is the key's 32 bytes — an x-only key's serialisation
/// ([`PublicKey::to_bytes`]) for an account, and the hash a deposit account
/// uses as its key ([`crate::claim::deposit::deposit_key`]), which is no
/// curve point.
///
/// **Layout is protocol format** — the genesis relation recomputes it, and the
/// transition-4 circuit ("verify recipient: Address belongs to current
/// account") opens addresses against it.
pub fn identity(ledger_accumulator: &Digest, genesis_key: &Digest, salt: &Digest) -> Digest {
    let mut preimage = [0u8; 97];
    preimage[0] = tag::IDENTITY;
    preimage[1..33].copy_from_slice(ledger_accumulator);
    preimage[33..65].copy_from_slice(genesis_key);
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
            &self
                .genesis_privkey(ledger_accumulator)
                .derive_pubkey()
                .to_bytes(),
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

    /// The secret key of the account's address at `index`, which the address
    /// commits to and which signs its requests and mailbox access and
    /// receives its courier messages:
    ///
    /// ```text
    /// q_i = H(0x15 ‖ seed ‖ i_le)
    /// ```
    ///
    /// A hash of the seed rather than a BIP32 child, so that the openings of
    /// two addresses show no relation between their keys. From the seed, so
    /// seed-only recovery restores every address with its key.
    pub fn address_key(&self, index: u32) -> PrivateKey {
        let mut preimage = [0u8; 37];
        preimage[0] = tag::ADDRESS_KEY;
        preimage[1..33].copy_from_slice(&self.0);
        preimage[33..].copy_from_slice(&index.to_le_bytes());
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

/// A payment address: a commitment to a per-address key and, blinded, to an
/// account ID (the spec's Address).
///
/// ```text
/// b_i       = H(0x14 ‖ identity ‖ blind_i)     (Address::binding)
/// address_i = H(0x04 ‖ Q_i ‖ b_i)              (Address::derive)
/// ```
///
/// where `identity` is [`IDSeed::identity`], `blind_i` is
/// [`IDSeed::address_blind`] and `Q_i` the x-only public key of
/// [`IDSeed::address_key`]. The blind hides *which* account an address
/// belongs to; varying `i` gives **diversified addresses** — many
/// simultaneously valid, mutually unlinkable addresses for one ID.
///
/// `Q_i` is what a payer verifies a request's signature under and encrypts
/// courier messages to. The receive relation takes it as a free witness and
/// only hashes it: binding the address to the account is `b_i`'s job, which
/// opens against the credited account's own identity. Parties share an
/// address as its [`AddressOpening`] `(Q, b)`, which shows nothing of the
/// account.
///
/// **Layout is protocol format**: the receiving side re-derives it to check the
/// spec's "Address belongs to current account" condition — see
/// [`AccountState::receive`](crate::account::AccountState::receive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address(pub Digest);

impl Address {
    /// The address committing to `key` and `binding`.
    pub fn derive(key: &PublicKey, binding: &Digest) -> Self {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::ADDRESS;
        preimage[1..33].copy_from_slice(&key.to_bytes());
        preimage[33..].copy_from_slice(binding);
        Self(hash_bytes(&preimage))
    }

    /// The binding `b = H_bid(identity, blind)` of an address to an account.
    pub fn binding(identity: &Digest, blind: &Digest) -> Digest {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::ADDRESS_BINDING;
        preimage[1..33].copy_from_slice(identity);
        preimage[33..].copy_from_slice(blind);
        hash_bytes(&preimage)
    }

    /// The address under `key` opening to `identity` with `blind`.
    pub fn open(key: &PublicKey, identity: &Digest, blind: &Digest) -> Self {
        Self::derive(key, &Self::binding(identity, blind))
    }

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

/// The public opening `(Q, b)` of an address: what parties share in place of
/// the bare address, so that a payer can check signatures by `Q` and encrypt
/// to it. It identifies one address and nothing of its account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressOpening {
    pub key: PublicKey,
    pub binding: Digest,
}

impl AddressOpening {
    /// The address this opens: `H_addr(Q, b)`.
    pub fn address(&self) -> Address {
        Address::derive(&self.key, &self.binding)
    }

    /// `Q ‖ b`.
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut bytes = [0u8; 64];
        bytes[..32].copy_from_slice(&self.key.to_bytes());
        bytes[32..].copy_from_slice(&self.binding);
        bytes
    }

    /// Parse `Q ‖ b`; `Err` if `Q` is not a valid x-only key.
    pub fn from_bytes(bytes: &[u8; 64]) -> Result<Self, secp256k1::Error> {
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes[..32]);
        let mut binding = [0u8; 32];
        binding.copy_from_slice(&bytes[32..]);
        Ok(Self {
            key: PublicKey::from_bytes(key)?,
            binding,
        })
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

    /// Every ledger-side preimage opens with a tag of its own, so two of
    /// them of one length are still different hashes. Each is recomputed
    /// here from its documented layout.
    #[test]
    fn the_ledger_side_preimages_open_with_their_tags() {
        use crate::claim::coin::{Coin, coin_tag, deposit_coin_id, send_coin_id};
        use crate::claim::deposit::{deposit_coin_tag, deposit_key};
        use crate::claim::sigil::{block_body_digest, bundle_signing_message};
        use crate::ledger::accumulator::Accumulator;
        use crate::ledger::mmr::MmrAccumulator;
        use crate::ledger::{StateRoot, history_leaf, smt::key_of};
        use crate::resource::value::Value;
        use crate::testing::{genesis_account_state, sigil, test_publisher};

        let tagged = |tag: u8, parts: &[&[u8]]| {
            let mut preimage = vec![tag];
            for part in parts {
                preimage.extend_from_slice(part);
            }
            hash_bytes(&preimage)
        };

        let state = genesis_account_state();
        let blind = 7u128;
        assert_eq!(
            state.commit(blind).0,
            tagged(
                tag::ACCOUNT_COMMITMENT,
                &[
                    &state.identity,
                    &state.balance.0.to_le_bytes(),
                    &state.pubkey.to_bytes(),
                    &state.nullifier_pubkey.to_bytes(),
                    &state.ledger_state.digest(),
                    &state.anchor.digest(),
                    &state.received_root().digest(),
                    &state.sent_root().digest(),
                    &state.finalised_index.to_le_bytes(),
                    &blind.to_le_bytes(),
                ]
            )
        );
        assert_eq!(
            state.hash(),
            tagged(
                tag::ACCOUNT_STATE_HASH,
                &[
                    &state.identity,
                    &state.balance.0.to_le_bytes(),
                    &state.pubkey.to_bytes(),
                ]
            )
        );

        let recipient = Address([3; 32]);
        let coin_tag = coin_tag([1; 32], 2, recipient, Value(5));
        assert_eq!(
            coin_tag,
            tagged(
                tag::COIN_TAG,
                &[
                    &[1; 32],
                    &2u64.to_be_bytes(),
                    &recipient.to_bytes(),
                    &5u64.to_le_bytes(),
                ]
            )
        );
        let coin = Coin {
            tag: coin_tag,
            recipient,
            amount: Value(5),
        };
        assert_eq!(
            coin.outgoing_leaf(),
            tagged(
                tag::OUTGOING_LEAF,
                &[&coin_tag, &recipient.to_bytes(), &5u64.to_le_bytes()]
            )
        );
        assert_eq!(
            send_coin_id(&coin_tag),
            tagged(tag::SEND_COIN_ID, &[&coin_tag])
        );
        assert_eq!(
            deposit_coin_id(&coin_tag),
            tagged(tag::DEPOSIT_COIN_ID, &[&coin_tag])
        );
        let received = coin.sent(StateRoot([9; 32]));
        assert_eq!(
            received.received_leaf(),
            tagged(tag::RECEIVED_LEAF, &[&received.to_bytes()])
        );
        assert_eq!(
            deposit_coin_tag(&[4; 32], 6),
            tagged(tag::DEPOSIT_COIN, &[&[4; 32], &6u32.to_le_bytes()])
        );
        assert_eq!(
            deposit_key(&StateRoot([9; 32])).0,
            tagged(tag::DEPOSIT_KEY, &[&[9; 32]])
        );

        let sigil = sigil(1).published();
        let publisher = test_publisher().public();
        assert_eq!(
            sigil.inclusion_leaf(&publisher),
            tagged(
                tag::INCLUSION_LEAF,
                &[
                    &sigil.nullifier().0,
                    &sigil.msg.0,
                    &sigil.anchor,
                    &sigil.nonce,
                    &publisher.to_bytes(),
                ]
            )
        );
        // The bundle's unsigned body: the aggregate response, then one
        // anchor group holding the one sigil.
        let response = [7; 32];
        assert_eq!(
            bundle_signing_message(&publisher, &[sigil], &response).as_ref(),
            &tagged(
                tag::BUNDLE_MESSAGE,
                &[
                    &publisher.to_bytes(),
                    &response,
                    &sigil.anchor,
                    &[1],
                    &sigil.nullifier().0,
                    &sigil.msg.0,
                    &sigil.nonce,
                ]
            )
        );
        // A validator-sequenced block's body: the same anchor groups, with
        // no publisher and no response.
        assert_eq!(
            block_body_digest(&[sigil]),
            tagged(
                tag::BLOCK_BODY,
                &[
                    &sigil.anchor,
                    &[1],
                    &sigil.nullifier().0,
                    &sigil.msg.0,
                    &sigil.nonce,
                ]
            )
        );
        // Two sigils under two anchors: a group each, in publication order.
        let other = crate::testing::sigil_anchored(2, StateRoot([0xff; 32])).published();
        assert_eq!(
            block_body_digest(&[sigil, other]),
            tagged(
                tag::BLOCK_BODY,
                &[
                    &sigil.anchor,
                    &[1],
                    &sigil.nullifier().0,
                    &sigil.msg.0,
                    &sigil.nonce,
                    &[0xff; 32],
                    &[1],
                    &other.nullifier().0,
                    &other.msg.0,
                    &other.nonce,
                ]
            )
        );

        assert_eq!(
            history_leaf(4, &[5; 32], &[6; 32]),
            tagged(
                tag::HISTORY_LEAF,
                &[&4u32.to_le_bytes(), &[5; 32], &[6; 32]]
            )
        );
        assert_eq!(key_of(&[8; 32]), tagged(tag::SMT_KEY, &[&[8; 32]]));

        // A lone MMR leaf is the tree's only peak, so its hash is the bagged
        // digest the counted root binds.
        let mut mmr = MmrAccumulator::new();
        mmr.append([8; 32]);
        let leaf = tagged(tag::MMR_LEAF, &[&[8; 32]]);
        assert_eq!(
            mmr.get_root(),
            tagged(tag::MMR_ROOT, &[&1u64.to_le_bytes(), &leaf])
        );
        // The same 32 bytes as an SMT key and as an MMR leaf are two hashes.
        assert_ne!(key_of(&[8; 32]), leaf);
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
            hex(&seed.address_key(0).derive_pubkey().to_bytes()),
            "a66e674b7f9a9f1ef93443b35cd3856ff7155f76dc2d4a372f7780097979dff2"
        );
        assert_eq!(
            hex(&Address::binding(&identity, &seed.address_blind(0))),
            "3830fc474ed364db52acf6b30f42462f4c5baee716eb634619e498ee999ba3a8"
        );
        assert_eq!(
            hex(&Address::open(
                &seed.address_key(0).derive_pubkey(),
                &identity,
                &seed.address_blind(0)
            )
            .0),
            "fbaa598867a77c6688c3ea07c84250c0522d1f4ada93786576e452de16880192"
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
    }
}
