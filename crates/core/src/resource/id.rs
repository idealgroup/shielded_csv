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

    /// This ID's diversified address at `index` (see [`Address::open`]).
    pub fn address(&self, index: u32) -> Address {
        self.opening(index).address()
    }

    /// The mailbox opening `(Q, b)` of this ID's address at `index`.
    pub fn opening(&self, index: u32) -> MailboxOpening {
        MailboxOpening {
            key: self.randomness.mailbox_key(index).derive_pubkey(),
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
/// **These tags are protocol format.** Each is the first byte of the string
/// [`hash_bytes`] absorbs. The hash itself tells no two strings apart: an
/// accumulator node merge is kept from every other preimage by a tag of this
/// registry, [`tag::NODE`], which [`hash_pair`] applies (see [`crate::hash`]).
///
/// [`hash_pair`]: crate::hash::hash_pair
pub(crate) mod tag {
    /// [`identity`] — the account id addresses are built on.
    pub const IDENTITY: u8 = 0x01;
    /// [`IDSeed::salt`] — the secret that hides the identity.
    pub const SALT: u8 = 0x02;
    /// [`IDSeed::address_blind`] — a per-index address blinding factor.
    pub const ADDRESS_BLIND: u8 = 0x03;
    /// [`MailboxId::of`] — the courier mailbox of an address.
    pub const MAILBOX: u8 = 0x04;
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
    // hashes (`crate::courier`) and per-mailbox keys. Never reuse them.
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
    /// [`IDSeed::mailbox_key`] — the per-index key of an address's mailbox.
    pub const MAILBOX_KEY: u8 = 0x15;
    /// [`Address::note_blind`] — the blind of an address derived from a
    /// payer's note, `H(0x16 ‖ note)`: kept apart from every seed-derived
    /// blind ([`ADDRESS_BLIND`]), so a note never names an issued address.
    pub const NOTE_BLIND: u8 = 0x16;

    // The ledger-side preimages. They start at 0x20, leaving the values
    // below for account-side tags.

    /// [`AccountState::commit`] — the account-state commitment a sigil
    /// signs.
    ///
    /// [`AccountState::commit`]: crate::account::AccountState::commit
    pub const ACCOUNT_COMMITMENT: u8 = 0x20;
    /// [`AccountState::hash`] — the account-state hash coin identifiers are
    /// built on.
    ///
    /// [`AccountState::hash`]: crate::account::AccountState::hash
    pub const ACCOUNT_STATE_HASH: u8 = 0x21;
    /// [`coin_identifier`] — a coin's identifier.
    ///
    /// [`coin_identifier`]: crate::claim::coin::coin_identifier
    pub const COIN_IDENTIFIER: u8 = 0x22;
    /// [`Coin::received_leaf`] — a coin's leaf in its receiver's
    /// accumulator.
    ///
    /// [`Coin::received_leaf`]: crate::claim::coin::Coin::received_leaf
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
    /// [`hash_pair`] — an internal node of the history MMR and of a block's
    /// sigil tree.
    ///
    /// [`hash_pair`]: crate::hash::hash_pair
    pub const NODE: u8 = 0x2f;
    /// [`deposit_coin_identifier`] — a deposit coin's identifier, derived
    /// from its L1 outpoint. Reserved for the spec's deposit flow, which the
    /// ledger does not implement yet.
    ///
    /// [`deposit_coin_identifier`]: crate::claim::coin::deposit_coin_identifier
    pub const DEPOSIT_COIN_IDENTIFIER: u8 = 0x30;
}

/// The account's **identity** — its account id: the ledger accumulator the
/// account is bound to, its genesis key, and a salt.
///
/// ```text
/// identity = H(0x01 ‖ ledger_accumulator ‖ genesis_pubkey ‖ salt)
/// ```
///
/// Every address of the account opens to it; the blind that makes an address
/// unlinkable enters at [`Address::open`]. Hashing the genesis key in is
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

    /// The secret mailbox key of the account's address at `index`, which
    /// names the address's mailbox ([`MailboxId::of`]), signs its requests
    /// and mailbox access and receives its courier messages:
    ///
    /// ```text
    /// q_i = H(0x15 ‖ seed ‖ i_le)
    /// ```
    ///
    /// A hash of the seed rather than a BIP32 child, so that the openings of
    /// two addresses show no relation between their keys. From the seed, so
    /// seed-only recovery restores every address with its key.
    pub fn mailbox_key(&self, index: u32) -> PrivateKey {
        let mut preimage = [0u8; 37];
        preimage[0] = tag::MAILBOX_KEY;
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

/// A payment address: a blinded commitment to an account ID (the spec's
/// Address), what a coin pays.
///
/// ```text
/// address_i = b_i = H(0x14 ‖ identity ‖ blind_i)   (Address::open)
/// mailbox_i = H(0x04 ‖ Q_i ‖ b_i)                  (MailboxId::of)
/// ```
///
/// where `identity` is [`IDSeed::identity`], `blind_i` is
/// [`IDSeed::address_blind`] and `Q_i`, the mailbox key, the x-only public
/// key of [`IDSeed::mailbox_key`]. The blind hides *which* account an
/// address belongs to; varying `i` gives **diversified addresses** — many
/// simultaneously valid, mutually unlinkable addresses for one ID.
///
/// `Q_i` is the wallet's: what a payer verifies a request's signature under
/// and encrypts courier messages to, and, with `b_i`, the name of the
/// courier mailbox those messages are posted to ([`MailboxId`]). It is bound
/// to the address only by the signed request or card that carries both; no
/// relation reads it. Parties share an address as its [`MailboxOpening`]
/// `(Q, b)`, which shows nothing of the account.
///
/// **Layout is protocol format**: the receiving side re-derives it to check the
/// spec's "Address belongs to current account" condition — see
/// [`AccountState::receive`](crate::account::AccountState::receive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address(pub Digest);

impl Address {
    /// The binding `b = H_bid(identity, blind)` of an address to an account.
    pub fn binding(identity: &Digest, blind: &Digest) -> Digest {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::ADDRESS_BINDING;
        preimage[1..33].copy_from_slice(identity);
        preimage[33..].copy_from_slice(blind);
        hash_bytes(&preimage)
    }

    /// The address opening to `identity` with `blind`: what a coin pays.
    pub fn open(identity: &Digest, blind: &Digest) -> Self {
        Self(Self::binding(identity, blind))
    }

    /// The blind an address derives from the exact bytes of a note,
    /// `H(0x16 ‖ note)`: what opens [`Self::of_note`]. The hash takes the
    /// note's length too ([`hash_bytes`]), so no two notes share a blind.
    pub fn note_blind(note: &[u8]) -> Digest {
        let mut preimage = Vec::with_capacity(1 + note.len());
        preimage.push(tag::NOTE_BLIND);
        preimage.extend_from_slice(note);
        hash_bytes(&preimage)
    }

    /// The address of `identity` derived from `note`,
    /// `Address::open(identity, Address::note_blind(note))`: a coin paid
    /// here is bound to that exact note, since only its bytes open it.
    pub fn of_note(identity: &Digest, note: &[u8]) -> Self {
        Self::open(identity, &Self::note_blind(note))
    }

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

/// The courier mailbox of an address under a mailbox key, `H_addr(Q, b)`:
/// where messages to the address are posted, and never a coin's recipient
/// (see [`Address`]). Encoded as [`Address`] is, as one digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxId(pub Digest);

impl MailboxId {
    /// The mailbox of the address `binding` under the mailbox key `key`.
    pub fn of(key: &PublicKey, binding: &Digest) -> Self {
        let mut preimage = [0u8; 65];
        preimage[0] = tag::MAILBOX;
        preimage[1..33].copy_from_slice(&key.to_bytes());
        preimage[33..].copy_from_slice(binding);
        Self(hash_bytes(&preimage))
    }
}

/// The mailbox opening `(Q, b)` of an address: what parties share in place
/// of the bare address, so that a payer can check signatures by the mailbox
/// key `Q` and encrypt to it. It identifies one address and nothing of its
/// account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxOpening {
    pub key: PublicKey,
    pub binding: Digest,
}

impl MailboxOpening {
    /// The courier mailbox this opening names, `H(0x04 ‖ Q ‖ b)`
    /// ([`MailboxId::of`]).
    pub fn mailbox(&self) -> MailboxId {
        MailboxId::of(&self.key, &self.binding)
    }

    /// The address a coin to this opening pays, `b` ([`Address::open`]).
    pub fn address(&self) -> Address {
        Address(self.binding)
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
        use crate::claim::coin::{Coin, coin_identifier};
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
        let identifier = coin_identifier([1; 32], 2, recipient, Value(5));
        assert_eq!(
            identifier,
            tagged(
                tag::COIN_IDENTIFIER,
                &[
                    &[1; 32],
                    &2u64.to_be_bytes(),
                    &recipient.to_bytes(),
                    &5u64.to_le_bytes(),
                ]
            )
        );
        let coin = Coin {
            identifier,
            recipient,
            amount: Value(5),
            anchor: StateRoot([9; 32]),
        };
        assert_eq!(
            coin.received_leaf(),
            tagged(tag::RECEIVED_LEAF, &[&coin.to_bytes()])
        );
        assert_eq!(
            coin.outgoing_leaf(),
            tagged(tag::OUTGOING_LEAF, &[&coin.to_bytes()[..72]])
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

    /// Every tag of the registry is a value of its own, so no two
    /// preimages share a first byte; and a note-derived blind is never the
    /// seed-derived blind of the same bytes, whatever the note.
    #[test]
    fn the_tags_are_distinct_and_a_note_blind_is_no_address_blind() {
        let tags = [
            tag::IDENTITY,
            tag::SALT,
            tag::ADDRESS_BLIND,
            tag::MAILBOX,
            tag::KEY_SCHEDULE,
            tag::SIGIL_MESSAGE,
            tag::RECEIPT_MESSAGE,
            tag::BACKUP_KEY,
            tag::BACKUP_CIPHER,
            tag::MMR_ROOT,
            tag::WITHDRAWAL,
            tag::WITHDRAWAL_KEY,
            tag::ACKNOWLEDGEMENT_MESSAGE,
            tag::FAUCET_TOKEN_KEY,
            tag::LIGHTNING_WITHDRAWAL,
            tag::BLOCK_MESSAGE,
            tag::ADDRESS_BINDING,
            tag::MAILBOX_KEY,
            tag::NOTE_BLIND,
            tag::ACCOUNT_COMMITMENT,
            tag::ACCOUNT_STATE_HASH,
            tag::COIN_IDENTIFIER,
            tag::RECEIVED_LEAF,
            tag::OUTGOING_LEAF,
            tag::INCLUSION_LEAF,
            tag::BUNDLE_MESSAGE,
            tag::HISTORY_LEAF,
            tag::SMT_NODE,
            tag::SMT_KEY,
            tag::MMR_LEAF,
            tag::SIGIL_ROOT,
            tag::NETWORK,
            tag::ROOT_MESSAGE,
            tag::BLOCK_BODY,
            tag::NODE,
            tag::DEPOSIT_COIN_IDENTIFIER,
        ];
        for (i, a) in tags.iter().enumerate() {
            assert!(!tags[i + 1..].contains(a), "tag {a:#04x} is used twice");
        }
        // Retired values are never reused.
        assert!(![0x0a, 0x0b, 0x0c].contains(&tag::NOTE_BLIND));

        // The note blind is `H(0x16 ‖ note)`.
        let mut preimage = vec![0x16];
        preimage.extend_from_slice(b"pay lnbc1...");
        assert_eq!(Address::note_blind(b"pay lnbc1..."), hash_bytes(&preimage));
        // A note laid out as the address blind's preimage after its tag,
        // `seed ‖ i_le`, still gives another blind.
        let seed = IDSeed([7u8; 32]);
        let mut as_address_preimage = seed.0.to_vec();
        as_address_preimage.extend_from_slice(&0u32.to_le_bytes());
        assert_ne!(
            Address::note_blind(&as_address_preimage),
            seed.address_blind(0)
        );
        // So the note-derived address is not the issued one.
        let identity = seed.identity(&[1u8; 32]);
        assert_ne!(
            Address::of_note(&identity, &as_address_preimage),
            Address::open(&identity, &seed.address_blind(0))
        );
        assert_eq!(
            Address::of_note(&identity, b"x"),
            Address::open(&identity, &Address::note_blind(b"x"))
        );
        // One byte changed is another address; the empty note has one too.
        assert_ne!(
            Address::of_note(&identity, b"x"),
            Address::of_note(&identity, b"y")
        );
        assert_ne!(
            Address::of_note(&identity, b""),
            Address::of_note(&identity, b"\0")
        );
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
            "753a1ad26e7ccf6b130848d19dc8f511169d19f14880a86e28d45d7b47161caf"
        );
        assert_eq!(
            hex(&seed
                .genesis_privkey(&accumulator)
                .derive_pubkey()
                .to_bytes()),
            "145872a34cd92482831fc1134f0f2a17fca94e8701c9951ccd91cff9ee296016"
        );
        assert_eq!(
            hex(&seed
                .ephemeral_privkey(&accumulator, 1)
                .derive_pubkey()
                .to_bytes()),
            "c81d7db1aa5bcdae6c970f451fd6194fa3c51596b860fe4c5b513a3e0a4e1197"
        );
        let identity = seed.identity(&accumulator);
        assert_eq!(
            hex(&identity),
            "729649fdd208960b8d5bdd15b56b6026427a827da336bb192a1ab04bac0b0bd3"
        );
        assert_eq!(
            hex(&seed.address_blind(0)),
            "bcd1738c521ab59663deba090a70a5e70047727ffb1a5dd7b578a2dc2e97b79d"
        );
        assert_eq!(
            hex(&seed.mailbox_key(0).derive_pubkey().to_bytes()),
            "18e579fc924ae2decac038f768e22735733a2ecd83bfc28e1e6b69edd436f5d8"
        );
        assert_eq!(
            hex(&Address::binding(&identity, &seed.address_blind(0))),
            "9425cb4816704245ea2ed37b81df6f05ae1a56e4ec7a8daa36123b5e35695994"
        );
        assert_eq!(
            hex(&MailboxId::of(
                &seed.mailbox_key(0).derive_pubkey(),
                &Address::binding(&identity, &seed.address_blind(0))
            )
            .0),
            "cad96cdffd814f1c9832d4e424eeb5ab7259ede9d813852102fc102469e6b93a"
        );
        assert_eq!(
            hex(&seed.backup_key().derive_pubkey().to_bytes()),
            "983d75938575bb339e763b36d7a462db0adcaa345888b75db8edbb0feca2d438"
        );
        assert_eq!(
            hex(&seed.backup_cipher_key()),
            "df0528d7c4dbb9567e6e41385664c278c8ebd53fc4394b24df87bb99c3bfce4c"
        );
        assert_eq!(
            hex(&Address::of_note(&identity, b"note").0),
            "1b6e23b52b0e3fe4ae1b50ef8bf008d2bf9a70c8cfed585f5a82b9ee32c8e56b"
        );
        assert_eq!(
            hex(&seed.faucet_token_key()),
            "b2b1c1023ce7329dacd6742a7f5a30543234590e241ad980bba977bf006c25c6"
        );
    }
}
