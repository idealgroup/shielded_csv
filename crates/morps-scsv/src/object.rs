//! The byte layout of every object (`docs/shielded-csv-compatibility.md` §3).

use morps::app::{Cs, Field, PAYLOAD_BYTES, Preimage, digest, lits};

use crate::tree::Digest;

/// Where the kind word lies.
pub const KIND_WORD: Field = Field::new(120, 8);

/// Child `j` of a tree node.
pub const fn slot(j: usize) -> Field {
    Field::new(32 * j, 32)
}

/// The kind word of kind `k`.
pub const fn kind_word(k: u8) -> [u8; 8] {
    [0x53, 0x43, 0x53, 0x56, 0, 0, 0, k]
}

/// A typed object being filled: a record under its kind, whose kind word is
/// set and whose every byte no field names [`Preimage::finish`] pins to zero.
pub fn kinded<C: Cs>(cs: &mut C, kind: u8) -> Preimage {
    let mut p = Preimage::record(cs, kind);
    let word = lits(cs, &kind_word(kind));
    p.set(cs, KIND_WORD, &word);
    p
}

/// A typed object whose `fields` are taken from the witness's payload.
pub fn inputs<C: Cs>(cs: &mut C, kind: u8, fields: &'static [Field], rec: impl Fn(&C::Witness) -> &Payload + Copy) -> Preimage {
    let mut p = kinded(cs, kind);
    for &f in fields {
        p.input(cs, f, move |w| rec(w).get(f).to_vec());
    }
    p
}

/// **A 128-byte payload of a typed object**: its fields at the byte
/// offsets of its kind's module, words little-endian, the kind word in
/// bytes 120..128 and every other byte zero
/// (`docs/shielded-csv-compatibility.md` §3, `docs/wallet-integration.md`
/// §5.2). Its digest is `SHA3-256(payload ‖ 0x14)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Payload(pub [u8; PAYLOAD_BYTES]);

impl Payload {
    /// All zero but the kind word.
    pub fn new(kind: u8) -> Self {
        Self([0; PAYLOAD_BYTES]).with(KIND_WORD, &kind_word(kind))
    }

    /// This payload with field `f` set.
    #[must_use]
    pub fn with(mut self, f: Field, v: &[u8]) -> Self {
        assert_eq!(v.len(), f.len, "field of {} bytes given {}", f.len, v.len());
        self.0[f.byte..f.byte + f.len].copy_from_slice(v);
        self
    }

    /// Field `f`'s bytes.
    pub fn get(&self, f: Field) -> &[u8] {
        &self.0[f.byte..f.byte + f.len]
    }

    /// Field `f`, a `u64`.
    pub fn u64(&self, f: Field) -> u64 {
        u64::from_le_bytes(self.get(f).try_into().expect("a lane"))
    }

    /// Field `f`, a sigil's tag.
    pub fn tag_at(&self, f: Field) -> Tag {
        self.get(f).try_into().expect("a tag field")
    }

    /// Field `f`, a digest.
    pub fn digest_at(&self, f: Field) -> Digest {
        self.get(f).try_into().expect("a digest field")
    }

    /// The hash of this payload.
    pub fn digest(&self) -> Digest {
        digest(&self.0)
    }
}

macro_rules! object {
    ($(#[$doc:meta])* $name:ident, $kind:expr, { $($(#[$f:meta])* $field:ident = ($b:expr, $l:expr)),* $(,)? }) => {
        $(#[$doc])*
        pub mod $name {
            use super::Field;
            /// The kind byte.
            pub const KIND: u8 = $kind;
            $($(#[$f])* #[allow(missing_docs, reason = "a field is documented by its layout table")] pub const $field: Field = Field::new($b, $l);)*
            /// Every field but the kind word.
            pub const FIELDS: &[Field] = &[$($field),*];
        }
    };
}

/// A sigil's tag: the first 16 bytes of `H_TAG(d, K)`
/// (`docs/shielded-csv-sigil-mac.md` §3.2).
pub type Tag = [u8; 16];

object!(/// Ledger leaf.
    block, 0x02, { WINDOW_ROOT = (0, 32), SIGIL_ROOT = (32, 32), DA_HEIGHT = (64, 8) });
object!(/// Sigil-tree leaf of a deposit's sigil: its digest. The other two
    /// fields are free witnesses, which the ledger leaves zero
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    sigil, 0x03, { XI = (0, 32), SD = (32, 32), PUBLISHER = (64, 32) });
object!(/// Sigil-tree leaf of a published sigil: its authorisation, its
    /// publisher and the head of its nullifier's list after its block
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    publ, 0x46, { AUTH = (0, 32), PUBLISHER = (32, 32), HEAD = (64, 32) });
object!(/// Gap-tree leaf (`docs/shielded-csv-compatibility.md` §3.6). In a
    /// window, `HEAD` is the head of `KEY`'s list
    /// (`docs/shielded-csv-sigil-mac.md` §4); in a received set it is zero.
    gap, 0x04, { KEY = (0, 32), NEXT = (32, 32), HEAD = (64, 32) });
object!(/// State commitment: the core, the excluded point, the ledger state
    /// and Disprove's mode (`docs/shielded-csv-sigil-mac.md` §3.1).
    account, 0x05, { CORE = (0, 32), EXCL = (32, 32), STATE_ROOT = (64, 32), STATE_N = (96, 8), MODE = (104, 1) });
object!(/// Keys record: the identity and the current and next key slots.
    keys, 0x06, { ID = (0, 32), CUR = (32, 32), NEXT = (64, 32) });
object!(/// Account ID (`docs/shielded-csv-compatibility.md` §3.2): `C` is the
    /// first MAC key's commitment.
    id, 0x08, { ROOT = (0, 32), NF = (32, 32), C = (64, 32), N = (96, 8) });
object!(/// Address.
    address, 0x09, { ID = (0, 32), R = (32, 32) });
object!(/// Outgoing-coin leaf.
    out_coin, 0x0A, { SEED = (0, 32), RECIPIENT = (32, 32), VALUE = (64, 8) });
object!(/// Coins record (`docs/shielded-csv-compatibility.md` §3.3).
    coins, 0x0E, { RECV_ROOT = (0, 32), PENDING_ROOT = (32, 32), BALANCE = (64, 8), RECV_N = (72, 8), PENDING_N = (80, 8) });
object!(/// Sigil digest: the nullifier, the account's core and the sigil's
    /// anchor (`docs/shielded-csv-sigil-mac.md` §3.2).
    xi, 0x13, { NF = (0, 32), CORE = (32, 32), ANCHOR_ROOT = (64, 32), ANCHOR_N = (96, 8) });
object!(/// Prepared sigil statement (`docs/shielded-csv-sigil-mac.md` §3.3).
    prep, 0x14, { AUTH = (0, 32), R = (32, 32), N = (64, 8), EXCL = (72, 32), FORM = (104, 1) });
object!(
    /// MAC key commitment `C = H_KEYCOMMIT(K)` (`docs/shielded-csv-sigil-mac.md` §3.1).
    key_commit,
    0x40,
    { K = (0, 32) }
);
object!(/// Key slot: a nullifier and its MAC key commitment (`docs/shielded-csv-sigil-mac.md` §3.1).
    key_slot, 0x41, { NF = (0, 32), C = (32, 32) });
object!(/// Sigil tag `t = H_TAG(d, K)` (`docs/shielded-csv-sigil-mac.md` §3.2).
    tag, 0x42, { D = (0, 32), K = (32, 32) });
object!(/// Authorisation: a sigil digest and its tag (`docs/shielded-csv-sigil-mac.md` §3.3).
    auth, 0x43, { D = (0, 32), T = (32, 16) });
object!(/// List link: one block's segment over the head before it (`docs/shielded-csv-sigil-mac.md` §4).
    occ, 0x45, { PREV = (0, 32), SEGMENT = (32, 32), N = (64, 8) });
object!(/// List entry: a sigil over the rest of its block's segment (`docs/shielded-csv-sigil-mac.md` §4).
    ent, 0x47, { D = (0, 32), T = (32, 16), REST = (48, 32) });
object!(/// The account's core: what a sigil commits to
    /// (`docs/shielded-csv-sigil-mac.md` §3.1).
    core, 0x48, { KEYS = (0, 32), COINS = (32, 32), HISTORY_ROOT = (64, 32), HISTORY_N = (96, 8), R = (104, 16) });
object!(/// The excluded point: the list head disproved through, the anchor and
    /// the block segment in progress (`docs/shielded-csv-sigil-mac.md` §3.1).
    excl, 0x49, { Q = (0, 32), ANCHOR_ROOT = (32, 32), ANCHOR_N = (64, 8), X = (72, 32) });
object!(/// Deposit nullifier over a ledger.
    dep_nf, 0x16, { ROOT = (0, 32), N = (32, 8) });
object!(/// Finalisation: a history leaf (`docs/shielded-csv-compatibility.md` §3.4).
    fin, 0x17, { R = (0, 32), PUB_ROOT = (32, 32), N = (64, 8), PUB_N = (72, 8) });

/// Coin IDs: a seed under the kind of a sent or a deposited coin
/// (`docs/shielded-csv-compatibility.md` §3.4).
pub mod coin_id {
    use super::{Digest, Field, Payload};
    /// `H_SEND`.
    pub const SEND: u8 = 0x11;
    /// `H_DEP`.
    pub const DEP: u8 = 0x12;
    /// The seed.
    pub const SEED: Field = Field::new(0, 32);

    /// The ID of the coin of seed `seed` under `kind` ([`SEND`] or [`DEP`]):
    /// the key a receipt inserts into the received set.
    pub fn of(kind: u8, seed: &Digest) -> Digest {
        Payload::new(kind).with(SEED, seed).digest()
    }
}

/// The address `H_ADDRESS(id ‖ r)` of the account of identity `identity`
/// under the blinder `r`: an `OUT_COIN`'s recipient.
pub fn address_of(identity: &Digest, r: &[u8; 32]) -> Digest {
    Payload::new(address::KIND).with(address::ID, identity).with(address::R, r).digest()
}

/// A gap tree's sentinel leaf: `(0^32, 1^256)`.
pub fn gap_sentinel() -> Payload {
    Payload::new(gap::KIND).with(gap::NEXT, &[0xff; 32])
}

/// The key slot `H_KEYSLOT(nf ‖ c)` of the nullifier `nf` and the MAC key
/// commitment `c`.
pub fn key_slot_of(nf: &Nf, c: &Digest) -> Payload {
    Payload::new(key_slot::KIND).with(key_slot::NF, nf).with(key_slot::C, c)
}

/// The commitment `H_KEYCOMMIT(k)` to the MAC key `k`.
pub fn key_commit_of(k: &Digest) -> Digest {
    Payload::new(key_commit::KIND).with(key_commit::K, k).digest()
}

/// A nullifier: a 32-byte digest (`docs/shielded-csv-compatibility.md` §3.5).
pub type Nf = Digest;

/// Disprove's work inside one block (`docs/shielded-csv-sigil-mac.md`
/// §3.1): [`account::MODE`]'s byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No block in progress: the segment is read as empty.
    None = 0,
    /// Some entries of a block folded, all invalid.
    Partial = 1,
    /// The segment holds the account's own sigil and the entries ahead of it.
    Own = 2,
}

impl Mode {
    /// The mode of [`account::MODE`]'s byte, if it is one.
    pub fn of(byte: u8) -> Option<Self> {
        [Self::None, Self::Partial, Self::Own].into_iter().find(|m| *m as u8 == byte)
    }
}

/// An account's private state (`docs/wallet-integration.md` §5.2,
/// `docs/shielded-csv-sigil-mac.md` §3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// The [`keys`] record.
    pub keys: Payload,
    /// The [`coins`] record.
    pub coins: Payload,
    /// The finalisations: the history tree and its count.
    pub history: LedgerRef,
    /// The core's blinder, [`core::R`].
    pub r: [u8; 16],
    /// The [`excl`] record.
    pub excl: Payload,
    /// The ledger state.
    pub state: LedgerRef,
    /// Disprove's mode.
    pub mode: Mode,
}

impl Account {
    /// The [`core`] record: what a sigil commits to.
    pub fn core(&self) -> Payload {
        Payload::new(core::KIND)
            .with(core::KEYS, &self.keys.digest())
            .with(core::COINS, &self.coins.digest())
            .with(core::HISTORY_ROOT, &self.history.root)
            .with(core::HISTORY_N, &self.history.n.to_le_bytes())
            .with(core::R, &self.r)
    }

    /// The state commitment's payload.
    pub fn payload(&self) -> Payload {
        Payload::new(account::KIND)
            .with(account::CORE, &self.core().digest())
            .with(account::EXCL, &self.excl.digest())
            .with(account::STATE_ROOT, &self.state.root)
            .with(account::STATE_N, &self.state.n.to_le_bytes())
            .with(account::MODE, &[self.mode as u8])
    }

    /// The state commitment `H_ACCOUNT(core ‖ excl ‖ state ‖ mode)`: `σ` of
    /// the `A` proof of this account.
    pub fn cm(&self) -> Digest {
        self.payload().digest()
    }

    /// The anchor: the ledger the account has excluded through.
    pub fn anchor(&self) -> LedgerRef {
        LedgerRef { n: self.excl.u64(excl::ANCHOR_N), root: self.excl.digest_at(excl::ANCHOR_ROOT) }
    }
}

/// A ledger reference `(root, n)`, or a tree and its count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedgerRef {
    /// Blocks in the ledger (leaves in the tree).
    pub n: u64,
    /// The tree's root.
    pub root: Digest,
}
