//! **The coin file** (`docs/shielded-csv-family.md` §1.4,
//! `MORPS docs/public-api.md` §4.1): what a sender hands a receiver, as bytes,
//! and the receiver's native check before proving its Receive. A loader
//! type, not prover or verifier code; on `morps` alone.
//!
//! [`Coin::encode`] writes, little-endian, at fixed widths
//! (`docs/shielded-csv.md` §8.1): the version (1 B, `0`), the kind (1 B, `0`
//! `PREP`, `1` `FIN`), the family key (32), the index (8), the `OUT_COIN`
//! leaf (128), the statement (the `PREP`, `XI`, `AUTH` and `EXCL` payloads,
//! 512; or
//! the `FIN` payload, 128), the path ([`D_P`] levels of four digests, 768),
//! the proof's length (4) and `P`'s proof file: 1,454 B beyond the proof
//! at `PREP`, 1,070 B at `FIN`. [`Coin::decode`] refuses every other input
//! with a [`CoinError`]. [`Coin::check`] returns a [`Checked`] coin, the
//! only way to a [`Receive`] witness's coin half ([`Checked::receive`]).

use morps::Verifier;

use crate::gadget::Landing;
use crate::list::{self, Entry};
use crate::object::{KIND_WORD, Payload, address_of, auth, block, coin_id, excl, fin, kind_word, out_coin, prep, publ, xi};
use crate::transition::{CoinOpening, Credit, Delivered, Prepared, Receive};
use crate::tree::{Digest, Path, PrefixPath, root_of};
use crate::{D_P, Network, NetworkError, P};

/// The coin file's version.
const VERSION: u8 = 0;

/// A coin's path in its batch's pending tree.
pub type CoinPath = Path<D_P>;

/// **A coin**: a proof of `P`, its statement's preimages, and the coin's
/// leaf in the statement's batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coin {
    /// The family key the proof runs under.
    pub family: [u8; 32],
    /// `σ_P`'s preimages.
    pub statement: Statement,
    /// The coin's index in the batch.
    pub index: u64,
    /// The coin's `OUT_COIN` leaf.
    pub leaf: Payload,
    /// Its path in the batch's pending tree.
    pub path: CoinPath,
    /// `P`'s proof file (`MORPSP01`).
    pub proof: Vec<u8>,
}

/// A statement of `P`, by its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant, reason = "a coin file's statement, decoded once and read by reference")]
pub enum Statement {
    /// `f = false`: the `PREP` payload and the payloads it is over.
    Prepared {
        /// The `PREP` payload.
        prep: Payload,
        /// The sigil digest's `XI` payload.
        xi: Payload,
        /// The `AUTH` payload: the sigil digest and its tag.
        auth: Payload,
        /// The sender's `EXCL` payload: its excluded point.
        excl: Payload,
    },
    /// `f = true`: the `FIN` payload.
    Finalised {
        /// The `FIN` payload.
        fin: Payload,
    },
}

/// Where a `PREP` coin's sigil was published, fetched by the receiver from
/// the ledger, not carried (`docs/shielded-csv-family.md` §1.4).
#[derive(Clone, Debug)]
pub struct Publication {
    /// The sigil's block, the ledger ending at it and the nullifier's leaf
    /// in the block's window.
    pub landing: Landing,
    /// From the excluded point's anchor to that ledger.
    pub history: PrefixPath,
}

/// **A refused coin**: its bytes, or a step of the receiver's check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoinError {
    /// The bytes end inside a field.
    Truncated,
    /// A version not known.
    Version(u8),
    /// A kind byte neither `PREP`'s nor `FIN`'s.
    Kind(u8),
    /// The proof's stated length runs past the bytes.
    Length {
        /// The length stated.
        stated: u32,
        /// The bytes left.
        left: usize,
    },
    /// Bytes past the proof.
    Trailing(usize),
    /// A payload whose kind word is not its field's.
    KindWord {
        /// The field.
        field: &'static str,
    },
    /// The `PREP` payload is not over the `XI`, `AUTH` and `EXCL` payloads.
    Xi,
    /// Another family's coin.
    Family,
    /// The index is at or past the batch's size.
    Index,
    /// The path does not open the leaf at its index to the batch's root.
    Path,
    /// The leaf is addressed to another account.
    Recipient,
    /// The publication is missing, not expected, or does not open.
    Publication(&'static str),
    /// The verifier's parameters are not a network's.
    Network(NetworkError),
    /// The verifier refuses the proof at `P` and the statement's state.
    Proof(morps::Error),
}

impl std::fmt::Display for CoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => f.write_str("a coin file cut short"),
            Self::Version(v) => write!(f, "a coin file of version {v}"),
            Self::Kind(k) => write!(f, "a coin of kind {k}"),
            Self::Length { stated, left } => write!(f, "a proof of {stated} B with {left} B left"),
            Self::Trailing(n) => write!(f, "{n} B past the proof"),
            Self::KindWord { field } => write!(f, "the {field} payload's kind word"),
            Self::Xi => f.write_str("the PREP payload is over other payloads"),
            Self::Family => f.write_str("a coin of another family"),
            Self::Index => f.write_str("an index at or past the batch's size"),
            Self::Path => f.write_str("a path that does not open to the batch's root"),
            Self::Recipient => f.write_str("a coin addressed to another account"),
            Self::Publication(why) => write!(f, "the publication: {why}"),
            Self::Network(e) => write!(f, "the verifier's network: {e}"),
            Self::Proof(e) => write!(f, "P's proof: {e}"),
        }
    }
}

impl std::error::Error for CoinError {}

/// `p`'s kind word is `kind`'s, else the field's refusal.
fn kinded(p: &Payload, kind: u8, field: &'static str) -> Result<(), CoinError> {
    (p.get(KIND_WORD) == kind_word(kind)).then_some(()).ok_or(CoinError::KindWord { field })
}

impl Statement {
    /// Its kind byte.
    fn kind(&self) -> u8 {
        match self {
            Self::Prepared { .. } => 0,
            Self::Finalised { .. } => 1,
        }
    }

    /// `σ_P`: the `PREP` or the `FIN` payload.
    fn payload(&self) -> Payload {
        match self {
            Self::Prepared { prep, .. } => *prep,
            Self::Finalised { fin } => *fin,
        }
    }

    /// Its batch's pending tree `(R, N)`.
    fn batch(&self) -> (Digest, u64) {
        match self {
            Self::Prepared { prep: st, .. } => (st.digest_at(prep::R), st.u64(prep::N)),
            Self::Finalised { fin: st } => (st.digest_at(fin::R), st.u64(fin::N)),
        }
    }

    /// Each payload of its field's kind, and a `PREP` over the others.
    fn holds(&self) -> Result<(), CoinError> {
        match self {
            Self::Prepared { prep: st, xi: x, auth: a, excl: e } => {
                for (p, kind, field) in [(st, prep::KIND, "PREP"), (x, xi::KIND, "XI"), (a, auth::KIND, "AUTH"), (e, excl::KIND, "EXCL")] {
                    kinded(p, kind, field)?;
                }
                let over = st.digest_at(prep::AUTH) == a.digest() && a.digest_at(auth::D) == x.digest() && st.digest_at(prep::EXCL) == e.digest();
                over.then_some(()).ok_or(CoinError::Xi)
            }
            Self::Finalised { fin: st } => kinded(st, fin::KIND, "FIN"),
        }
    }
}

/// A cursor over a coin file.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CoinError> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(CoinError::Truncated)?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CoinError> {
        Ok(self.take(N)?.try_into().expect("N bytes taken"))
    }

    fn payload(&mut self) -> Result<Payload, CoinError> {
        self.array().map(Payload)
    }
}

impl Coin {
    /// Its bytes, as the module header lays them out.
    ///
    /// # Panics
    ///
    /// For a proof of 4 GiB or more.
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![VERSION, self.statement.kind()];
        b.extend_from_slice(&self.family);
        b.extend_from_slice(&self.index.to_le_bytes());
        b.extend_from_slice(&self.leaf.0);
        match &self.statement {
            Statement::Prepared { prep, xi, auth, excl } => b.extend_from_slice(&[prep.0, xi.0, auth.0, excl.0].concat()),
            Statement::Finalised { fin } => b.extend_from_slice(&fin.0),
        }
        b.extend(self.path.iter().flatten().flatten());
        b.extend_from_slice(&u32::try_from(self.proof.len()).expect("a proof under 4 GiB").to_le_bytes());
        b.extend_from_slice(&self.proof);
        b
    }

    /// The coin `bytes` holds.
    ///
    /// # Errors
    ///
    /// A field cut short, a version or kind not known, a payload whose kind
    /// word is not its field's or a `PREP` over other payloads, a proof
    /// length past the end, or bytes past the proof.
    pub fn decode(bytes: &[u8]) -> Result<Self, CoinError> {
        let mut r = Reader(bytes);
        let [version, kind] = r.array()?;
        if version != VERSION {
            return Err(CoinError::Version(version));
        }
        let family = r.array()?;
        let index = u64::from_le_bytes(r.array()?);
        let leaf = r.payload()?;
        let statement = match kind {
            0 => Statement::Prepared { prep: r.payload()?, xi: r.payload()?, auth: r.payload()?, excl: r.payload()? },
            1 => Statement::Finalised { fin: r.payload()? },
            k => return Err(CoinError::Kind(k)),
        };
        statement.holds()?;
        kinded(&leaf, out_coin::KIND, "OUT_COIN")?;
        let mut path = [[[0; 32]; 4]; D_P];
        for d in path.iter_mut().flatten() {
            *d = r.array()?;
        }
        let stated = u32::from_le_bytes(r.array()?);
        let left = r.0.len();
        let proof = r.take(stated as usize).map_err(|_| CoinError::Length { stated, left })?.to_vec();
        match r.0.len() {
            0 => Ok(Self { family, statement, index, leaf, path, proof }),
            n => Err(CoinError::Trailing(n)),
        }
    }

    /// `σ_P`: the digest of the `PREP` or the `FIN` payload.
    pub fn state(&self) -> Digest {
        self.statement.payload().digest()
    }

    /// **The receiver's native check** before proving its Receive
    /// (`docs/shielded-csv-family.md` §1.4), for the account of identity
    /// `id` and address blinder `address_r`, cheapest first: the family is
    /// the verifier's, its parameters a [`Network`]; each payload is of its
    /// kind; the index is below the batch's size `N` and the path opens the
    /// leaf there to its root `R` (`prep::R`, `fin::R`); the leaf's
    /// recipient is the account's address; at `PREP`, the `publication`
    /// (`None` at `FIN`) opens the nullifier's leaf in its block's window,
    /// the block is the newest of a ledger within the verifier's window
    /// after the excluded point's anchor, and the leaf's head is the
    /// sigil's segment linked onto the excluded point's; then `P`'s proof
    /// verifies at `σ_P`, so under that window. Its history prefix is left
    /// to the Receive step.
    ///
    /// # Errors
    ///
    /// The first step that fails, as its [`CoinError`].
    pub fn check(&self, verifier: &Verifier, id: &Digest, address_r: &[u8; 32], publication: Option<Publication>) -> Result<Checked, CoinError> {
        if self.family != verifier.key() {
            return Err(CoinError::Family);
        }
        let net = Network::of(verifier.params()).map_err(CoinError::Network)?;
        self.statement.holds()?;
        kinded(&self.leaf, out_coin::KIND, "OUT_COIN")?;
        let (root, n) = self.statement.batch();
        if self.index >= n {
            return Err(CoinError::Index);
        }
        if root_of(&self.leaf.digest(), self.index, &self.path) != Some(root) {
            return Err(CoinError::Path);
        }
        if self.leaf.digest_at(out_coin::RECIPIENT) != address_of(id, address_r) {
            return Err(CoinError::Recipient);
        }
        let delivered = match (self.statement, publication) {
            (Statement::Prepared { prep, xi, auth, excl }, Some(Publication { landing, history })) => {
                let prepared = Prepared { prep, xi, auth, excl, landing, history };
                landed(&net, &prepared)?;
                Delivered::Prepared(prepared)
            }
            (Statement::Prepared { .. }, None) => return Err(CoinError::Publication("missing for a PREP coin")),
            (Statement::Finalised { fin }, None) => Delivered::Finalised { fin },
            (Statement::Finalised { .. }, Some(_)) => return Err(CoinError::Publication("given for a FIN coin, which has none")),
        };
        verifier.verify(&self.proof, P, &self.state()).map_err(CoinError::Proof)?;
        Ok(Checked { delivered, coin: CoinOpening { coin: self.leaf, index: self.index, path: self.path } })
    }
}

/// The sigil of `p` is next after its excluded point
/// (`docs/shielded-csv-sigil-mac.md` §5), but for the anchor's prefix: a
/// published leaf opens in its block's sigil tree, the block is the newest
/// of a ledger past the anchor and within `net`'s window, and the leaf's
/// head is the block's segment linked onto the excluded point's.
fn landed(net: &Network, p: &Prepared) -> Result<(), CoinError> {
    let refuse = CoinError::Publication;
    let (l, rest) = (&p.landing.sighting, &p.landing.rest);
    kinded(&l.sigil, publ::KIND, "PUBL")?;
    if root_of(&l.sigil.digest(), l.sigil_index, &l.sigil_path) != Some(l.block.digest_at(block::SIGIL_ROOT)) {
        return Err(refuse("its leaf does not open in its block's sigil tree"));
    }
    let newest = l.published.n.checked_sub(1).ok_or(refuse("an empty ledger"))?;
    if root_of(&l.block.digest(), newest, &l.newest_path) != Some(l.published.root) {
        return Err(refuse("its block is not its ledger's newest"));
    }
    let anchor = p.excl.u64(excl::ANCHOR_N);
    if !(anchor < l.published.n && l.published.n <= anchor.saturating_add(net.window())) {
        return Err(refuse("its ledger is not within the window after the anchor"));
    }
    let segment = match p.prep.get(prep::FORM) {
        [0] => Entry { d: p.xi.digest(), t: p.auth.tag_at(auth::T) }.over(rest),
        _ => p.excl.digest_at(excl::X),
    };
    if l.sigil.digest_at(publ::HEAD) != list::link(&p.excl.digest_at(excl::Q), &segment, newest) {
        return Err(refuse("its sigil is not next after the excluded point"));
    }
    Ok(())
}

/// **A checked coin**: what [`Coin::check`] accepted, the coin half of a
/// [`Receive`] witness.
#[derive(Clone, Debug)]
pub struct Checked {
    delivered: Delivered,
    coin: CoinOpening,
}

impl Checked {
    /// The coin's ID, `H_SEND(seed)`: the key the account's received set
    /// takes ([`Credit::insert`]).
    pub fn id(&self) -> Digest {
        coin_id::of(coin_id::SEND, &self.coin.coin.digest_at(out_coin::SEED))
    }

    /// The Receive witness of this coin and the payee's `credit`, `σ_1` the
    /// coin's statement.
    pub fn receive(self, credit: Credit) -> Receive {
        Receive { credit, delivered: self.delivered, coin: self.coin }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Params;
    use crate::object::out_coin;
    use crate::tree::Tree;

    /// A `PREP` and a `FIN` coin over one batch of two leaves, unproved.
    fn coins() -> [Coin; 2] {
        let p = Params::default();
        let leaf = Payload::new(out_coin::KIND).with(out_coin::VALUE, &7u64.to_le_bytes());
        let mut t = Tree::<D_P>::new(&p.z);
        t.set(1, leaf.digest());
        let (r, n) = (t.root(), 2u64.to_le_bytes());
        let x = Payload::new(xi::KIND).with(xi::ANCHOR_N, &3u64.to_le_bytes());
        let (a, e) = (Payload::new(auth::KIND).with(auth::D, &x.digest()), Payload::new(excl::KIND));
        let st = Payload::new(prep::KIND).with(prep::AUTH, &a.digest()).with(prep::R, &r).with(prep::N, &n).with(prep::EXCL, &e.digest());
        let f = Payload::new(fin::KIND).with(fin::R, &r).with(fin::N, &n);
        let coin = |statement| Coin { family: [9; 32], statement, index: 1, leaf, path: t.path(1), proof: vec![1, 2, 3] };
        [coin(Statement::Prepared { prep: st, xi: x, auth: a, excl: e }), coin(Statement::Finalised { fin: f })]
    }

    /// **The bytes**: the sizes beyond the proof, a round trip, and every
    /// refusal typed: each cut, a version, a kind, a length past the end,
    /// trailing bytes, and each kind's bytes under the other's.
    #[test]
    fn a_coin_file_is_its_bytes() {
        let [prepared, finalised] = coins();
        for (c, beyond) in [(&prepared, 1_454), (&finalised, 1_070)] {
            let b = c.encode();
            assert_eq!(b.len() - c.proof.len(), beyond, "the bytes beyond the proof");
            assert_eq!(Coin::decode(&b).as_ref(), Ok(c), "a round trip");
            for cut in 0..b.len() {
                let e = Coin::decode(&b[..cut]).expect_err("a cut file");
                assert!(matches!(e, CoinError::Truncated | CoinError::Length { .. }), "cut at {cut}: {e}");
            }
            assert_eq!(Coin::decode(&b[..b.len() - 1]), Err(CoinError::Length { stated: 3, left: 2 }));
            assert_eq!(Coin::decode(&[&b[..], &[0]].concat()), Err(CoinError::Trailing(1)));
            let edit = |at: usize, v: u8| {
                let mut e = b.clone();
                e[at] = v;
                Coin::decode(&e)
            };
            assert_eq!(edit(0, 1), Err(CoinError::Version(1)));
            assert_eq!(edit(1, 2), Err(CoinError::Kind(2)));
            assert_eq!(edit(1, 1 - c.statement.kind()).map(drop), Err(CoinError::KindWord { field: if c == &prepared { "FIN" } else { "PREP" } }));
            assert_eq!(edit(42 + 120, 0).map(drop), Err(CoinError::KindWord { field: "OUT_COIN" }));
        }
        let mut b = prepared.encode();
        b[170] ^= 1;
        assert_eq!(Coin::decode(&b), Err(CoinError::Xi), "a PREP over another AUTH");
    }

    /// **The path helper** is the tree's: every leaf of a sparse tree opens
    /// to its root at its index and at no other.
    #[test]
    fn a_path_opens_its_leaf() {
        let p = Params::default();
        let mut t = Tree::<D_P>::new(&p.z);
        for i in [0u64, 5, 17] {
            t.set(i, Payload::new(out_coin::KIND).with(out_coin::VALUE, &i.to_le_bytes()).digest());
        }
        for i in [0u64, 5, 17] {
            let leaf = Payload::new(out_coin::KIND).with(out_coin::VALUE, &i.to_le_bytes()).digest();
            assert_eq!(root_of(&leaf, i, &t.path(i)), Some(t.root()));
            assert_eq!(root_of(&leaf, i + 1, &t.path(i)), None);
            assert_eq!(root_of(&leaf, i + (1 << (2 * D_P)), &t.path(i)), None, "an index past the depth");
        }
    }
}
