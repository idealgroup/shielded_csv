use crate::{
    account::AccountRecord,
    claim::sigil::{
        Nullifier, Sigil,
        list::{key_commit, key_slot},
    },
    hash::{Digest, hash, kind},
    ledger::{LedgerRef, StateRoot},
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
/// ([`Self::genesis_privkey`]), the first MAC key ([`Self::mac_key`]), and
/// from those the account's [`Self::identity`], which an [`Address`] commits
/// to. All are fixed when the account is created and never move.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct ID {
    pub randomness: IDSeed,
    /// The ledger the account was created against, which its [`identity`]
    /// binds: append-only, so it stays provably a prefix of every later
    /// ledger.
    pub ledger: LedgerRef,
}

impl ID {
    /// The signed root of [`Self::ledger`], which the key schedule binds
    /// ([`IDSeed::master_xpriv`]).
    pub fn ledger_accumulator(&self) -> Digest {
        StateRoot::of(&self.ledger).digest()
    }

    /// This ID's identity digest — what its addresses commit to.
    pub fn identity(&self) -> Digest {
        self.randomness.identity(&self.ledger)
    }

    /// The genesis ephemeral private key this ID derives.
    pub fn genesis_privkey(&self) -> PrivateKey {
        self.randomness.genesis_privkey(&self.ledger_accumulator())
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
            .ephemeral_privkey(&self.ledger_accumulator(), index)
    }

    /// The digest of the key at rotation `index`, 0 the genesis key: what a
    /// record names the key by ([`Nullifier`]'s `From<PublicKey>`).
    pub fn nullifier_digest(&self, index: u32) -> Digest {
        Nullifier::from(self.ephemeral_privkey(index).derive_pubkey()).0
    }

    /// This ID's MAC key at rotation `index` (see [`IDSeed::mac_key`]).
    pub fn mac_key(&self, index: u32) -> Digest {
        self.randomness.mac_key(&self.ledger_accumulator(), index)
    }

    /// The commitment `C = H_KEYCOMMIT(K)` to the MAC key at rotation
    /// `index`: what a record names the MAC key by.
    pub fn mac_commitment(&self, index: u32) -> Digest {
        key_commit(&self.mac_key(index))
    }

    /// The key slot `H_KEYSLOT(nf ‖ C)` at rotation `index`
    /// (`docs/shielded-csv-sigil-mac.md` §3.1).
    pub fn key_slot(&self, index: u32) -> Digest {
        key_slot(&self.nullifier_digest(index), &self.mac_commitment(index))
    }
}

/// Domain-separation tags for the account-side preimages below. Several of
/// them hash the seed — the MAC keys, the address blinds and the
/// key-schedule master — so without distinct tags two different quantities could collide.
///
/// **These tags are protocol format.** Each is the [`Label`](crate::hash::Label) of an unproven
/// string: its first byte, which [`hash`] writes. The unproven family tells
/// no two strings apart; its callers do, by these tags (see [`crate::hash`]).
/// The proven records carry a [`Kind`](crate::hash::Kind) instead.
pub(crate) mod tag {
    use crate::hash::Label;

    // 0x01 is retired: the account id is a proven record
    // ([`kind::ID`](crate::hash::kind::ID)). Never reuse it.
    // 0x02 is retired: the identity's salt, whose place the first MAC key's
    // commitment took (`docs/shielded-csv-sigil-mac.md` §3.1). Never reuse
    // it.
    /// [`IDSeed::address_blind`] — a per-index address blinding factor.
    pub const ADDRESS_BLIND: Label = Label(0x03);
    /// [`MailboxId::of`] — the courier mailbox of an address.
    pub const MAILBOX: Label = Label(0x04);
    /// [`IDSeed::master_xpriv`] — the BIP32 master every ephemeral key
    /// descends from.
    pub const KEY_SCHEDULE: Label = Label(0x05);
    /// The message a sigil's signature is over: the account commitment and
    /// the sigil anchor (`claim::sigil`).
    pub const SIGIL_MESSAGE: Label = Label(0x06);
    /// The message a publisher's receipt is over: its key and the sigil it
    /// accepted (`claim::sigil`).
    pub const RECEIPT_MESSAGE: Label = Label(0x07);
    /// [`IDSeed::backup_key`] — the key that signs the account's backup and
    /// names it at a courier.
    pub const BACKUP_KEY: Label = Label(0x08);
    /// [`IDSeed::backup_cipher_key`] — the key the backup is encrypted under.
    pub const BACKUP_CIPHER: Label = Label(0x09);
    // 0x0a, 0x0b and 0x0c are retired: the backup message, the per-seed
    // contact key and the request message moved to the courier's tagged
    // hashes (`crate::courier`) and per-mailbox keys. Never reuse them.
    // 0x0d is retired: the history's root is a proven record
    // ([`kind::LEDGER`](crate::hash::kind::LEDGER)). Never reuse it.
    /// [`WithdrawalOpening::commitment`] — a withdrawal commitment, the
    /// recipient field of a coin paid to an L1 script rather than an account
    /// (`claim::withdrawal`).
    ///
    /// [`WithdrawalOpening::commitment`]: crate::claim::withdrawal::WithdrawalOpening::commitment
    pub const WITHDRAWAL: Label = Label(0x0e);
    /// [`withdrawal_key`] — the key the bridge records a paid withdrawal
    /// under: a hash of the coin's whole outgoing leaf.
    ///
    /// [`withdrawal_key`]: crate::claim::withdrawal::withdrawal_key
    pub const WITHDRAWAL_KEY: Label = Label(0x0f);
    /// The message a bridge's acknowledgement of a withdrawal claim is
    /// signed over: its key and the claim's withdrawal key
    /// (`claim::withdrawal`).
    pub const ACKNOWLEDGEMENT_MESSAGE: Label = Label(0x10);
    /// [`IDSeed::faucet_token_key`] — the secret a wallet's faucet claim
    /// tokens derive from.
    pub const FAUCET_TOKEN_KEY: Label = Label(0x11);
    // 0x12 is retired: it was the Lightning withdrawal commitment, removed
    // in consensus version 22 (Lightning is paid through the Lightning payout service).
    // Never reuse it.
    /// The message a validator's signature over a block it sequenced is
    /// over: the network's identity, the block's ordinal, its body digest
    /// and its root (`crate::validator`).
    pub const BLOCK_MESSAGE: Label = Label(0x13);
    // 0x14 is retired: the address binding is a proven record
    // ([`kind::ADDRESS`](crate::hash::kind::ADDRESS)). Never reuse it.
    /// [`IDSeed::mailbox_key`] — the per-index key of an address's mailbox.
    pub const MAILBOX_KEY: Label = Label(0x15);
    /// [`Address::note_blind`] — the blind of an address derived from a
    /// payer's note, `H(0x16 ‖ note)`: kept apart from every seed-derived
    /// blind ([`ADDRESS_BLIND`]), so a note never names an issued address.
    pub const NOTE_BLIND: Label = Label(0x16);
    /// [`IDSeed::escrow_secret`] — the secret of the escrow account a wallet
    /// tips an unregistered handle through.
    pub const ESCROW_SECRET: Label = Label(0x17);
    /// The message a wallet signs with its name key to authenticate to a
    /// names service (`crate::names`).
    pub const NAMES_MESSAGE: Label = Label(0x18);
    /// [`IDSeed::name_key`] — the key a names service binds one X account
    /// of a wallet's to.
    pub const NAME_KEY: Label = Label(0x19);
    /// [`IDSeed::payout_hint_mask`] — what masks the address index a
    /// wallet's claim at a names service carries.
    pub const PAYOUT_HINT: Label = Label(0x1a);
    /// [`IDSeed::mac_key`] — the MAC key that tags a key slot's sigil.
    pub const MAC_KEY: Label = Label(0x1b);
    /// [`IDSeed::state_blind`] — the blind of the account's core.
    pub const ACCOUNT_BLIND: Label = Label(0x1c);

    // The ledger-side preimages. They start at 0x20, leaving the values
    // below for account-side tags.

    // 0x20 is retired: the account commitment is a proven record
    // ([`kind::ACCOUNT`](crate::hash::kind::ACCOUNT)). Never reuse it.
    /// [`AccountRecord::hash`] — the account-state hash a wallet's coin
    /// seeds are built on.
    ///
    /// [`AccountRecord::hash`]: crate::account::AccountRecord::hash
    pub const ACCOUNT_STATE_HASH: Label = Label(0x21);
    /// [`coin_seed`] — the seed a wallet picks for a coin.
    ///
    /// [`coin_seed`]: crate::claim::coin::coin_seed
    pub const COIN_SEED: Label = Label(0x22);
    // 0x23 and 0x24 are retired: a received set holds coin IDs, and a
    // sent coin's leaf is a proven record
    // ([`kind::OUT_COIN`](crate::hash::kind::OUT_COIN)). Never reuse them.
    // 0x25 is retired: an accepted sigil's leaf is a proven record
    // ([`kind::SIGIL`](crate::hash::kind::SIGIL)). Never reuse it.
    /// [`bundle_signing_message`] — the message a publisher's bundle
    /// signature is over.
    ///
    /// [`bundle_signing_message`]: crate::claim::sigil::bundle_signing_message
    pub const BUNDLE_MESSAGE: Label = Label(0x26);
    // 0x27 is retired: a block's leaf is a proven record
    // ([`kind::BLOCK`](crate::hash::kind::BLOCK)). Never reuse it.
    // 0x28, 0x2a and 0x2b are retired: the sparse Merkle tree's nodes, the
    // MMR's leaves and the bound sigil root. Tree nodes are proven
    // ([`node`](crate::hash::node)). Never reuse them.
    /// `H_nf`, a published key's nullifier digest, which the window holds
    /// ([`Nullifier`](crate::claim::sigil::Nullifier)'s `From<PublicKey>`).
    pub const GAP_KEY: Label = Label(0x29);
    /// [`NetworkId::derive`] — a network's identity, which its genesis leaf
    /// and its validator's signatures bind.
    ///
    /// [`NetworkId::derive`]: crate::parameters::NetworkId::derive
    pub const NETWORK: Label = Label(0x2c);
    /// The message a validator's root signature is over: the network's
    /// identity and the root (`crate::validator`).
    pub const ROOT_MESSAGE: Label = Label(0x2d);
    /// [`block_body_digest`] — a validator-sequenced block's body, its
    /// sigils' anchor groups, as the validator's block signature binds it.
    ///
    /// [`block_body_digest`]: crate::claim::sigil::block_body_digest
    pub const BLOCK_BODY: Label = Label(0x2e);
    // 0x2f is retired: the binary node merge. Never reuse it.
    /// [`deposit_coin_seed`] — a deposit coin's seed, derived
    /// from its L1 outpoint. Reserved for the spec's deposit flow, which the
    /// ledger does not implement yet.
    ///
    /// [`deposit_coin_seed`]: crate::claim::coin::deposit_coin_seed
    pub const DEPOSIT_COIN_SEED: Label = Label(0x30);
    // 0x31 and 0x32 are upstream's key schedule and sigil signing digest
    // (idealgroup/shielded_csv#318). Not used here yet.
    /// [`receipt_digest`] — the message a service's inclusion receipt is
    /// signed over: its service ID and the sigil's digest and MAC.
    ///
    /// [`receipt_digest`]: crate::xmss::receipt_digest
    pub const RECEIPT_V2: Label = Label(0x33);
    /// [`ServicePublicKey::service_id`] — a service signing key named in 32
    /// bytes.
    ///
    /// [`ServicePublicKey::service_id`]: crate::xmss::ServicePublicKey::service_id
    pub const SERVICE_ID: Label = Label(0x3b);
    /// [`ServiceSecretKey::generate`] — a service key's PRF key, public
    /// parameter and padding nodes, from its seed.
    ///
    /// [`ServiceSecretKey::generate`]: crate::xmss::ServiceSecretKey::generate
    pub const SERVICE_KEY: Label = Label(0x3c);
}

/// The account's **identity** — its account id: the ledger the account is
/// bound to, its first nullifier's digest, and its first MAC key's
/// commitment, the proven record
///
/// ```text
/// identity = H_ID(ledger.root ‖ nf_0 ‖ C_0 ‖ ledger.n)   // bytes 0–31, 32–63, 64–95, 96–103
/// ```
///
/// (`docs/shielded-csv-sigil-mac.md` §3.1). Every address of the account
/// opens to it; the blind that makes an address unlinkable enters at
/// [`Address::open`]. Two genesis states of one identity bind the same first
/// key slot and exclusion start. `C_0` commits to a secret key, so it keeps
/// the identity unguessable from the published key and the public roots.
///
/// **Layout is protocol format** — the genesis relation recomputes it, and
/// the receive relation opens addresses against it.
pub fn identity(ledger: &LedgerRef, nf_0: &Digest, c_0: &Digest) -> Digest {
    hash(
        kind::ID,
        &[&ledger.root, nf_0, c_0, &ledger.n.to_le_bytes()],
    )
}

impl Resource for ID {
    type Claim = Sigil;
    type Owner = AccountRecord;
    // `AccountRecord` no longer implements `State` (`StateTransitionProof` and
    // its `impl State for AccountRecord` were removed as redundant with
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
        let entropy = hash(tag::KEY_SCHEDULE, &[&self.0, ledger_accumulator]);
        Xpriv::new_master(Network::Bitcoin, &entropy)
            .expect("a 32-byte digest is a valid master key")
    }

    /// The account's **identity** at `ledger`: the [`identity`] binding that
    /// ledger, the digest of this seed's genesis key there and the
    /// commitment to its first MAC key.
    pub fn identity(&self, ledger: &LedgerRef) -> Digest {
        let accumulator = StateRoot::of(ledger).digest();
        let genesis = self.genesis_privkey(&accumulator);
        identity(
            ledger,
            &Nullifier::from(genesis.derive_pubkey()).0,
            &key_commit(&self.mac_key(&accumulator, 0)),
        )
    }

    /// The MAC key of the key slot at rotation `index`, which tags that
    /// slot's sigil (`docs/shielded-csv-sigil-mac.md` §3.2):
    ///
    /// ```text
    /// K_i = H(0x1b ‖ seed ‖ ledger_accumulator ‖ i_le)
    /// ```
    ///
    /// Derived beside the Schnorr key of the same index
    /// ([`Self::ephemeral_privkey`]) and bound to the accumulator like it, so
    /// seed-only recovery restores every slot. **Layout is protocol
    /// format.**
    pub fn mac_key(&self, ledger_accumulator: &Digest, index: u32) -> Digest {
        hash(
            tag::MAC_KEY,
            &[&self.0, ledger_accumulator, &index.to_le_bytes()],
        )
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
        hash(tag::ADDRESS_BLIND, &[&self.0, &index.to_le_bytes()])
    }

    /// The blind of the account's next core, whose content (the core under
    /// the zero blind) is `content`, after a core opened by `prior`: a fresh
    /// blind at every change to the core (`docs/shielded-csv-sigil-mac.md`
    /// §3.1). Two copies of an account that hold different blinds keep
    /// them apart, so their cores, and sigils, differ:
    ///
    /// ```text
    /// blind = H(0x1c ‖ seed ‖ prior_le ‖ content)[..16]   // little-endian
    /// ```
    pub fn state_blind(&self, prior: u128, content: &Digest) -> u128 {
        let digest = hash(
            tag::ACCOUNT_BLIND,
            &[&self.0, &prior.to_le_bytes(), content],
        );
        u128::from_le_bytes(digest[..16].try_into().expect("16 bytes"))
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
        PrivateKey(
            SecretKey::from_slice(&hash(tag::MAILBOX_KEY, &[&self.0, &index.to_le_bytes()]))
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
        PrivateKey(
            SecretKey::from_slice(&hash(tag::BACKUP_KEY, &[&self.0]))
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
        hash(tag::FAUCET_TOKEN_KEY, &[&self.0])
    }

    /// The key a names service binds the X account `account` (its numeric
    /// id, as the service names it) to, for this seed's wallet: it signs the
    /// calls the wallet makes as that name and, beside each request's own
    /// address key, the payment requests (bundles) it uploads for that
    /// account (`crate::names`):
    ///
    /// ```text
    /// name_key = H(0x19 ‖ seed ‖ account_utf8)
    /// ```
    ///
    /// One key per account, so that two X accounts linked to one wallet
    /// share no key the service or a sender sees. The account id is the
    /// preimage's last field, after the fixed-length seed, so no two ids
    /// share a preimage. Apart from every [`Self::address_key`], so that a
    /// lookup of the handle, which returns this key, does not name the
    /// wallet to whoever holds one of its contact cards. From the seed and the id
    /// alone, so a restored wallet speaks for its names again once it is
    /// told their ids.
    pub fn name_key(&self, account: &str) -> PrivateKey {
        PrivateKey(
            SecretKey::from_slice(&hash(tag::NAME_KEY, &[&self.0, account.as_bytes()]))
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
    /// payout_hint_mask = H(0x1a ‖ seed ‖ address)[..4]
    /// ```
    ///
    /// The claim carries `index_le ⊕ mask`; the wallet recovers the index
    /// from the payout's address and checks the address is the one at it.
    pub fn payout_hint_mask(&self, address: &Address) -> [u8; 4] {
        let digest = hash(tag::PAYOUT_HINT, &[&self.0, &address.to_bytes()]);
        let mut mask = [0u8; 4];
        mask.copy_from_slice(&digest[..4]);
        mask
    }

    /// The 16-byte secret of the escrow account this seed's wallet tips the
    /// handle `handle` through, in the `epoch`-th escrow account it opened
    /// (counted across all handles):
    ///
    /// ```text
    /// escrow_secret = H(0x17 ‖ seed ‖ epoch_le ‖ handle)[..16]
    /// ```
    ///
    /// `handle` is the handle as the wallet normalises it (lowercase, no
    /// `@`). The secret is a gift secret: its BIP39 words derive the escrow
    /// account (the wallet crate's `Gift`), so the wallet re-derives the
    /// account from its own seed to take a tip back, and whoever is handed
    /// the secret can spend from it too.
    pub fn escrow_secret(&self, handle: &str, epoch: u32) -> [u8; 16] {
        let digest = hash(
            tag::ESCROW_SECRET,
            &[&self.0, &epoch.to_le_bytes(), handle.as_bytes()],
        );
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
        hash(tag::BACKUP_CIPHER, &[&self.0])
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
/// address_i = b_i = H_ADDRESS(identity ‖ blind_i)   (Address::open)
/// mailbox_i = H(0x04 ‖ Q_i ‖ b_i)                   (MailboxId::of)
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
/// [`AccountRecord::receive`](crate::account::AccountRecord::receive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address(pub Digest);

impl Address {
    /// The binding `b = H_ADDRESS(identity ‖ blind)` of an address to an
    /// account: a proven record, `identity` at bytes 0–31 and `blind` at
    /// 32–63.
    pub fn binding(identity: &Digest, blind: &Digest) -> Digest {
        hash(kind::ADDRESS, &[identity, blind])
    }

    /// The address opening to `identity` with `blind`: what a coin pays.
    pub fn open(identity: &Digest, blind: &Digest) -> Self {
        Self(Self::binding(identity, blind))
    }

    /// The blind an address derives from the exact bytes of a note,
    /// `H(0x16 ‖ note)`: what opens [`Self::of_note`]. The hash takes the
    /// note's length too ([`hash`]), so no two notes share a blind.
    pub fn note_blind(note: &[u8]) -> Digest {
        hash(tag::NOTE_BLIND, &[note])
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
        Self(hash(tag::MAILBOX, &[&key.to_bytes(), binding]))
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
        let ledger = |root| LedgerRef { root, n: 1 };
        assert_ne!(seed.identity(&ledger(a)), seed.identity(&ledger(b)));
    }

    /// Every ledger-side preimage opens with a tag of its own, so two of
    /// them of one length are still different hashes. Each is recomputed
    /// here from its documented layout.
    #[test]
    fn the_ledger_side_preimages_open_with_their_tags() {
        use crate::claim::coin::{Coin, coin_seed};
        use crate::claim::sigil::{block_body_digest, bundle_signing_message};
        use crate::ledger::{StateRoot, history_leaf};
        use crate::resource::value::Value;
        use crate::testing::{genesis_account_state, sigil, test_publisher};

        let tagged = |tag: crate::hash::Label, parts: &[&[u8]]| hash(tag, parts);

        let mut state = genesis_account_state();
        state
            .send(&state.coins_for(&[(Address([3; 32]), Value(0))]))
            .unwrap();
        state
            .ratchet(([4; 32], [5; 32]), [6; 32], state.ledger_state)
            .unwrap();
        (state.q, state.x, state.mode) = ([8; 32], [9; 32], crate::account::Mode::Partial);
        let blind = 7u128;
        let (pending, finalisations) = (state.pending_root(), state.finalisations.reference());
        let keys = hash(
            kind::KEYS,
            &[
                &state.identity,
                &hash(kind::KEY_SLOT, &[&state.nf_cur, &state.c_cur]),
                &state.next_slot,
            ],
        );
        let coins = hash(
            kind::COINS,
            &[
                &state.received.root,
                &pending.root,
                &state.balance.0.to_le_bytes(),
                &state.received.n.to_le_bytes(),
                &pending.n.to_le_bytes(),
            ],
        );
        let core = hash(
            kind::CORE,
            &[
                &keys,
                &coins,
                &finalisations.0,
                &finalisations.1.to_le_bytes(),
                &blind.to_le_bytes(),
            ],
        );
        let excl = hash(
            kind::EXCL,
            &[
                &state.q,
                &state.anchor.root,
                &state.anchor.n.to_le_bytes(),
                &state.x,
            ],
        );
        assert_eq!(state.core(blind), core);
        assert_eq!(
            state.commit(blind).0,
            hash(
                kind::ACCOUNT,
                &[
                    &core,
                    &excl,
                    &state.ledger_state.root,
                    &state.ledger_state.n.to_le_bytes(),
                    &[1],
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
                    &state.nf_cur,
                ]
            )
        );

        let recipient = Address([3; 32]);
        let seed = coin_seed([1; 32], 2, recipient, Value(5));
        assert_eq!(
            seed,
            tagged(
                tag::COIN_SEED,
                &[
                    &[1; 32],
                    &2u64.to_be_bytes(),
                    &recipient.to_bytes(),
                    &5u64.to_le_bytes(),
                ]
            )
        );
        let coin = Coin {
            seed,
            recipient,
            amount: Value(5),
            anchor: StateRoot([9; 32]),
        };
        assert_eq!(coin.id(), hash(kind::SEND, &[&seed]));
        assert_eq!(
            coin.outgoing_leaf(),
            hash(
                kind::OUT_COIN,
                &[&seed, &recipient.to_bytes(), &5u64.to_le_bytes()]
            )
        );

        let sigil = sigil(1).published();
        let publisher = test_publisher().public();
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
                    &sigil.anchor.to_le_bytes(),
                    &[1],
                    &sigil.pubkey.to_bytes(),
                    &sigil.msg.0,
                    &sigil.nonce,
                    &sigil.t,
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
                    &sigil.anchor.to_le_bytes(),
                    &[1],
                    &sigil.pubkey.to_bytes(),
                    &sigil.msg.0,
                    &sigil.nonce,
                    &sigil.t,
                ]
            )
        );
        // Two sigils under two anchors: a group each, in publication order.
        let other = crate::testing::sigil_anchored(
            2,
            crate::ledger::LedgerRef {
                root: [0xff; 32],
                n: 0xff,
            },
        )
        .published();
        assert_eq!(
            block_body_digest(&[sigil, other]),
            tagged(
                tag::BLOCK_BODY,
                &[
                    &sigil.anchor.to_le_bytes(),
                    &[1],
                    &sigil.pubkey.to_bytes(),
                    &sigil.msg.0,
                    &sigil.nonce,
                    &sigil.t,
                    &0xffu64.to_le_bytes(),
                    &[1],
                    &other.pubkey.to_bytes(),
                    &other.msg.0,
                    &other.nonce,
                    &other.t,
                ]
            )
        );

        assert_eq!(
            history_leaf(4, &[5; 32], &[6; 32]),
            hash(kind::BLOCK, &[&[5; 32], &[6; 32], &4u64.to_le_bytes()])
        );
        let key = test_publisher().public();
        assert_eq!(
            crate::claim::sigil::Nullifier::from(key).0,
            tagged(tag::GAP_KEY, &[&key.to_bytes()])
        );
    }

    /// Every tag of the registry is a value of its own, so no two
    /// preimages share a first byte; and a note-derived blind is never the
    /// seed-derived blind of the same bytes, whatever the note.
    #[test]
    fn the_tags_are_distinct_and_a_note_blind_is_no_address_blind() {
        let tags = [
            tag::MAC_KEY,
            tag::ADDRESS_BLIND,
            tag::MAILBOX,
            tag::KEY_SCHEDULE,
            tag::SIGIL_MESSAGE,
            tag::RECEIPT_MESSAGE,
            tag::BACKUP_KEY,
            tag::BACKUP_CIPHER,
            tag::WITHDRAWAL,
            tag::WITHDRAWAL_KEY,
            tag::ACKNOWLEDGEMENT_MESSAGE,
            tag::FAUCET_TOKEN_KEY,
            tag::BLOCK_MESSAGE,
            tag::MAILBOX_KEY,
            tag::NOTE_BLIND,
            tag::ACCOUNT_BLIND,
            tag::ESCROW_SECRET,
            tag::NAMES_MESSAGE,
            tag::NAME_KEY,
            tag::PAYOUT_HINT,
            tag::ACCOUNT_STATE_HASH,
            tag::COIN_SEED,
            tag::BUNDLE_MESSAGE,
            tag::GAP_KEY,
            tag::NETWORK,
            tag::ROOT_MESSAGE,
            tag::BLOCK_BODY,
            tag::DEPOSIT_COIN_SEED,
        ]
        .map(|label| label.0);
        for (i, a) in tags.iter().enumerate() {
            assert!(!tags[i + 1..].contains(a), "tag {a:#04x} is used twice");
        }
        // Retired values are never reused.
        assert!(![0x01, 0x0a, 0x0b, 0x0c, 0x0d, 0x12, 0x14].contains(&tag::NOTE_BLIND.0));

        // The note blind is `H(0x16 ‖ note)`.
        let mut preimage = vec![0x16];
        preimage.extend_from_slice(b"pay lnbc1...");
        assert_eq!(
            Address::note_blind(b"pay lnbc1..."),
            hash(crate::hash::Untagged, &[&preimage])
        );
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
        let identity = seed.identity(&LedgerRef {
            root: [1u8; 32],
            n: 1,
        });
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

    /// The account-side derivations are protocol format, so their outputs
    /// are pinned for one wallet seed and accumulator.
    #[test]
    fn the_account_derivations_are_pinned() {
        let seed = IDSeed([7u8; 32]);
        let accumulator = [1u8; 32];
        let hex = |bytes: &[u8]| hex::encode(bytes);

        assert_eq!(
            hex(&seed.mac_key(&accumulator, 0)),
            "5e8998fa56f121ac066ac36c934fc520448c08d237fbd2343f9237061cf66647"
        );
        assert_eq!(
            hex(&seed
                .genesis_privkey(&accumulator)
                .derive_pubkey()
                .to_bytes()),
            "9fd942e8b29d0db0b97ed278e3c17eb793a1c381d065b33d9174ae646791a054"
        );
        assert_eq!(
            hex(&seed
                .ephemeral_privkey(&accumulator, 1)
                .derive_pubkey()
                .to_bytes()),
            "2f434f20c558527aab5226f638aca11a74a4eb2ec559ed9bcc72c2bfca311908"
        );
        let identity = seed.identity(&LedgerRef {
            root: accumulator,
            n: 1,
        });
        assert_eq!(
            hex(&identity),
            "992379060577cb55d5e2f028a27f50229041f1208031b06174121a85b73bf53a"
        );
        assert_eq!(
            hex(&seed.address_blind(0)),
            "8fb426b2b1f66755ba70637414714d2514fccdd01723dbeb8d36e86f55bfe5e0"
        );
        assert_eq!(
            hex(&seed.mailbox_key(0).derive_pubkey().to_bytes()),
            "38af16e5efb8e57eda9d64458002bef6c8408ad1a4a6e677518c1baa346a022d"
        );
        assert_eq!(
            hex(&Address::binding(&identity, &seed.address_blind(0))),
            "92853665858cd90ed47e8b650bc3da4c0594f7aeb4d0711dacfa7ca09612e19f"
        );
        assert_eq!(
            hex(&MailboxId::of(
                &seed.mailbox_key(0).derive_pubkey(),
                &Address::binding(&identity, &seed.address_blind(0))
            )
            .0),
            "3f2fa167fbd2dad58f091baf6e6a1c52d5a74e535b7409355f45526cdd283bed"
        );
        assert_eq!(
            hex(&seed.backup_key().derive_pubkey().to_bytes()),
            "39b6326f073048d032f87f92b17472ab65cc6532e6edb250babdd260e99b30c6"
        );
        assert_eq!(
            hex(&seed.backup_cipher_key()),
            "dccabb37360ce5a0f301ccc42cc14b2672e40641ee07911618873807424e7812"
        );
        assert_eq!(
            hex(&Address::of_note(&identity, b"note").0),
            "bfe52e79ad3dae4bc2ed4b02875c04c4f453779ebfee0be3c7308d206de1d66a"
        );
        assert_eq!(
            hex(&seed.faucet_token_key()),
            "bc6a86052bed11e2a2abead14dde95530defc1f0d77ae093fe601011734cddf5"
        );
        assert_eq!(
            hex(&seed.escrow_secret("alice", 0)),
            "fe8560e4aa75b2d2b5d7b9de7c93ab64"
        );
        assert_ne!(
            seed.escrow_secret("alice", 1),
            seed.escrow_secret("alice", 0)
        );
        assert_ne!(seed.escrow_secret("bob", 0), seed.escrow_secret("alice", 0));
        assert_eq!(
            hex(&seed.name_key("12").derive_pubkey().to_bytes()),
            "a82903134959606b3e3c3265f2fc2977c73fbb1ed75151161a4cddb07df6fafc"
        );
        assert_ne!(
            seed.name_key("1").derive_pubkey(),
            seed.name_key("12").derive_pubkey()
        );
        assert_ne!(
            IDSeed([0x44; 32]).name_key("12").derive_pubkey(),
            seed.name_key("12").derive_pubkey()
        );
        assert_eq!(hex(&seed.payout_hint_mask(&Address([7; 32]))), "3b9055a2");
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
