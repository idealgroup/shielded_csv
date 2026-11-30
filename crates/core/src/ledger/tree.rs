//! Fixed-depth 4-ary Merkle trees: the ledger's history, a block's sigils,
//! the window and an account's coins.
//!
//! The layouts are the MORPS prover's (`docs/morps.md` §3), so a proof
//! opens these trees as built:
//!
//! - A [`Tree`] of depth `D` has `4^D` leaf positions, filled densely from
//!   index 0. A node is [`node`] of its four children, and leaf `i` sits
//!   under digit `(i >> 2k) & 3` at level `k + 1`: least significant first.
//!   An empty position at level `k` is [`empty_root`]`(k)`, with `Z_0 = 0^32`
//!   and `Z_{k+1} = node(Z_k ×4)`. Its root does not bind its leaf count; a
//!   [`Path`] opens one position.
//! - A [`CountedTree`] is a tree whose root binds its count `N`, as
//!   `H_LEDGER(root ‖ N)` ([`bound_root`]): the history's root is the
//!   [`StateRoot`](super::StateRoot) a validator signs. One root extends
//!   another by a [`PrefixProof`], and an append needs the tree's
//!   [`Frontier`], the path of its first free position. It holds fewer than
//!   `4^D` leaves, so that position always exists.
//! - An [`IndexedTree`] is a tree of gap leaves `H_GAP(key ‖ next)` over the
//!   32-byte keys in byte order, with sentinels `0^32` and `1^256`: leaf 0 is
//!   the sentinel gap, and each insert rewrites the gap holding the key and
//!   appends the key's own, in arrival order. Absence of `x` is one leaf with
//!   `key < x < next` ([`GapProof`]); an insert is proven from a root by that
//!   leaf and the path of the first free position ([`InsertProof`]).
//!
//! Complete nodes are stored in completion order, in memory or in a flat
//! file ([`Tree::open`]), so the root and any path as of an earlier leaf
//! count cost `O(D)` hashes.

use std::collections::BTreeMap;
use std::io;
use std::path::Path as FsPath;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::accumulator::{
    Accumulator, AppendOnlyAccumulator, InclusionAccumulator, NonInclusionAccumulator,
    RemovableAccumulator, TruncateError,
};
use super::store::FileStore;
use crate::hash::{Digest, ZERO_DIGEST, hash, kind, node};
use crate::resource::id::tag;

/// The deepest tree: the ledger's
/// ([`LEDGER_DEPTH`](crate::parameters::LEDGER_DEPTH)).
const MAX_DEPTH: usize = crate::parameters::LEDGER_DEPTH;

/// `Z_k`, the root of an empty subtree of height `k`.
///
/// # Panics
///
/// Past the deepest tree.
pub fn empty_root(k: usize) -> Digest {
    static Z: OnceLock<[Digest; MAX_DEPTH + 1]> = OnceLock::new();
    Z.get_or_init(|| {
        let mut z = [ZERO_DIGEST; MAX_DEPTH + 1];
        for k in 0..MAX_DEPTH {
            z[k + 1] = node(&[z[k]; 4]);
        }
        z
    })[k]
}

/// The digit of `index` at `level`: its child slot under level `level + 1`.
fn digit(index: u64, level: usize) -> usize {
    ((index >> (2 * level)) & 3) as usize
}

/// Whether `index` is a position of a tree of depth `D`.
fn in_range<const D: usize>(index: u64) -> bool {
    2 * D >= 64 || index >> (2 * D) == 0
}

/// The four children of a node: `siblings` in slot order around `at` in
/// slot `slot`.
fn children(siblings: &[Digest; 3], slot: usize, at: Digest) -> [Digest; 4] {
    let mut rest = siblings.iter();
    std::array::from_fn(|j| {
        if j == slot {
            at
        } else {
            *rest.next().expect("three siblings")
        }
    })
}

/// The three children of a node other than the one in `slot`.
fn siblings_of(children: &[Digest; 4], slot: usize) -> [Digest; 3] {
    let mut rest = (0..4).filter(|&j| j != slot).map(|j| children[j]);
    std::array::from_fn(|_| rest.next().expect("three siblings"))
}

/// An opening of one position: its index and each level's three siblings,
/// from the leaves up, in slot order with the position's own slot left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Path {
    /// The position.
    pub index: u64,
    /// Each level's other three children.
    pub siblings: Vec<[Digest; 3]>,
}

impl Path {
    /// The root over `leaf` at this path's position.
    pub fn root(&self, leaf: &Digest) -> Digest {
        self.siblings
            .iter()
            .enumerate()
            .fold(*leaf, |current, (level, siblings)| {
                node(&children(siblings, digit(self.index, level), current))
            })
    }

    /// Whether this opens `leaf` under `root`, a tree of depth `D`.
    pub fn verifies<const D: usize>(&self, root: &Digest, leaf: &Digest) -> bool {
        self.siblings.len() == D && in_range::<D>(self.index) && self.root(leaf) == *root
    }

    /// This position's path in the prefix of the tree that ends at it: the
    /// siblings right of the path, which hold only later positions, emptied.
    /// The siblings left of it are the prefix's own.
    pub fn newest(&self) -> Path {
        Path {
            index: self.index,
            siblings: self
                .siblings
                .iter()
                .enumerate()
                .map(|(level, siblings)| {
                    let d = digit(self.index, level);
                    std::array::from_fn(|s| {
                        if s < d {
                            siblings[s]
                        } else {
                            empty_root(level)
                        }
                    })
                })
                .collect(),
        }
    }
}

/// Digests in memory or in a flat file.
#[derive(Debug)]
enum Store {
    Mem(Vec<Digest>),
    File(FileStore<32>),
}

impl Store {
    fn len(&self) -> u64 {
        match self {
            Store::Mem(v) => v.len() as u64,
            Store::File(s) => s.count(),
        }
    }

    fn get(&self, index: u64) -> Option<Digest> {
        match self {
            Store::Mem(v) => v.get(usize::try_from(index).ok()?).copied(),
            Store::File(s) => s.read_at(index).ok().flatten(),
        }
    }

    fn put(&mut self, index: u64, digest: Digest) {
        match self {
            Store::Mem(v) if index == v.len() as u64 => v.push(digest),
            Store::Mem(v) => v[index as usize] = digest,
            Store::File(s) => s.write_at(index, &[digest]).expect("tree store write"),
        }
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        match self {
            Store::Mem(v) => v.truncate(len as usize),
            Store::File(s) => s.truncate(len)?,
        }
        Ok(())
    }

    fn check_prefix(&self, len: u64) -> io::Result<()> {
        match self {
            Store::Mem(_) => Ok(()),
            Store::File(s) => s.check_prefix(len),
        }
    }

    /// The digests in memory, a file's read in whole.
    fn to_mem(&self) -> Self {
        match self {
            Store::Mem(v) => Store::Mem(v.clone()),
            Store::File(s) => Store::Mem(
                s.read_range(0, s.count() as usize)
                    .expect("an open tree's files are readable"),
            ),
        }
    }
}

/// A fixed-depth 4-ary tree of depth `D` over leaves `[0, n)` (see the
/// module docs). Its root does not bind `n`.
#[derive(Debug)]
pub struct Tree<const D: usize> {
    leaves: Store,
    /// Complete nodes above the leaves, in completion order.
    nodes: Store,
}

impl<const D: usize> Default for Tree<D> {
    fn default() -> Self {
        Self {
            leaves: Store::Mem(Vec::new()),
            nodes: Store::Mem(Vec::new()),
        }
    }
}

/// An independent in-memory copy, nothing hashed. A disk-backed tree
/// ([`Tree::open`]) is read into memory: the copy shares no file with it and
/// writes none. Panics if those files cannot be read.
impl<const D: usize> Clone for Tree<D> {
    fn clone(&self) -> Self {
        Self {
            leaves: self.leaves.to_mem(),
            nodes: self.nodes.to_mem(),
        }
    }
}

/// Complete nodes above the leaves of a tree of `n` leaves: `Σ_k ⌊n / 4^k⌋`.
fn completed<const D: usize>(n: u64) -> u64 {
    (1..=D).map(|k| n >> (2 * k).min(63)).sum()
}

impl<const D: usize> Tree<D> {
    /// Open (creating if absent) a disk-backed tree under `dir`. The files
    /// keep the names `mmr_leaves` and `mmr_nodes` of the history's earlier
    /// tree, which deployment checks read (`deploy/check-l2-uncommitted.py`).
    pub fn open(dir: &FsPath) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            leaves: Store::File(FileStore::open(&dir.join("mmr_leaves"))?),
            nodes: Store::File(FileStore::open(&dir.join("mmr_nodes"))?),
        })
    }

    /// Whether the files under `dir` hold at least the `leaves` leaves and
    /// `nodes` nodes of a checkpoint, and those counts agree.
    pub(crate) fn check_files(dir: &FsPath, leaves: u64, nodes: u64) -> io::Result<()> {
        if completed::<D>(leaves) != nodes {
            return Err(inconsistent());
        }
        FileStore::<32>::check_file_prefix(&dir.join("mmr_nodes"), nodes)?;
        FileStore::<32>::check_file_prefix(&dir.join("mmr_leaves"), leaves)
    }

    /// Leaves appended.
    pub fn leaf_count(&self) -> u64 {
        self.leaves.len()
    }

    /// Complete nodes stored.
    pub fn node_count(&self) -> u64 {
        self.nodes.len()
    }

    /// Truncate back to `leaves` leaves and `nodes` nodes (a checkpoint).
    pub fn truncate(&mut self, leaves: u64, nodes: u64) -> io::Result<()> {
        if completed::<D>(leaves) != nodes
            || leaves > self.leaf_count()
            || nodes > self.node_count()
        {
            return Err(inconsistent());
        }
        // Check both files before truncating either one.
        self.leaves.check_prefix(leaves)?;
        self.nodes.check_prefix(nodes)?;
        self.leaves.truncate(leaves)?;
        self.nodes.truncate(nodes)
    }

    /// Leaf `index`, if appended.
    pub fn leaf(&self, index: u64) -> Option<Digest> {
        self.leaves.get(index)
    }

    /// The position of complete node `j` at level `k ≥ 1` in the node store:
    /// it completes with leaf `(j + 1)·4^k − 1`, after the nodes below it
    /// that leaf completes.
    fn position(k: usize, j: u64) -> u64 {
        completed::<D>(((j + 1) << (2 * k)) - 1) + k as u64 - 1
    }

    /// Node `j` at level `k` of the tree as it stood at `n` leaves.
    fn at(&self, k: usize, j: u64, n: u64) -> Digest {
        if j << (2 * k) >= n {
            return empty_root(k);
        }
        if k == 0 {
            return self.leaves.get(j).expect("a leaf below the count");
        }
        if (j + 1) << (2 * k) <= n {
            return self
                .nodes
                .get(Self::position(k, j))
                .expect("a complete node");
        }
        node(&std::array::from_fn(|c| {
            self.at(k - 1, 4 * j + c as u64, n)
        }))
    }

    /// Set leaf `index`: append at the leaf count, or rewrite an earlier one.
    ///
    /// # Panics
    ///
    /// Past the end, or past the tree's capacity.
    pub fn set(&mut self, index: u64, leaf: Digest) {
        let n = self.leaf_count();
        assert!(
            index <= n && in_range::<D>(index),
            "a tree position in order"
        );
        self.leaves.put(index, leaf);
        let n = n.max(index + 1);
        for k in 1..=D {
            let j = index >> (2 * k);
            if (j + 1) << (2 * k) > n {
                break;
            }
            let up = node(&std::array::from_fn(|c| {
                self.at(k - 1, 4 * j + c as u64, n)
            }));
            self.nodes.put(Self::position(k, j), up);
        }
    }

    /// Append the next leaf.
    ///
    /// # Panics
    ///
    /// Past the tree's capacity.
    pub fn append(&mut self, leaf: Digest) {
        self.set(self.leaf_count(), leaf);
    }

    /// The root.
    pub fn root(&self) -> Digest {
        self.at(D, 0, self.leaf_count())
    }

    /// The root at `n` leaves; `None` past the count.
    pub fn root_at(&self, n: u64) -> Option<Digest> {
        (n <= self.leaf_count()).then(|| self.at(D, 0, n))
    }

    /// Position `index`'s path in the tree at `n` leaves; `None` unless
    /// `index ≤ n ≤` [`Self::leaf_count`] and `index` is a position.
    pub fn path_at(&self, index: u64, n: u64) -> Option<Path> {
        (index <= n && n <= self.leaf_count() && in_range::<D>(index)).then(|| Path {
            index,
            siblings: (0..D)
                .map(|level| {
                    let (parent, d) = (index >> (2 * (level + 1)), digit(index, level));
                    std::array::from_fn(|s| {
                        self.at(level, 4 * parent + (s + usize::from(s >= d)) as u64, n)
                    })
                })
                .collect(),
        })
    }

    /// The tree at `n1` leaves is a prefix of the tree at `n2`; `None` unless
    /// `n1 ≤ n2 ≤` [`Self::leaf_count`] and `n1` is a position.
    pub fn prefix(&self, n1: u64, n2: u64) -> Option<PrefixProof> {
        let old = self.path_at(n1, n1)?;
        let new = self.path_at(n1, n2)?;
        Some(PrefixProof {
            from: n1,
            to: n2,
            old: old.siblings,
            new: new.siblings,
            next: self.at(0, n1, n2),
        })
    }
}

fn inconsistent() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "history checkpoint is inconsistent with its tree files; \
         this data directory cannot be resumed — re-sync into a fresh directory",
    )
}

/// A tree's leaves by index, opened under its root ([`Path`]).
impl<const D: usize> Accumulator for Tree<D> {
    type Item = Digest;
    /// The leaf's index.
    type Key = u64;
    type Root = Digest;

    fn append(&mut self, item: Digest) {
        Tree::append(self, item);
    }

    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        for item in items {
            Tree::append(self, item);
        }
    }

    fn retrieve(&self, key: &u64) -> Option<Digest> {
        self.leaf(*key)
    }

    fn get_root(&self) -> Digest {
        self.root()
    }
}

impl<const D: usize> InclusionAccumulator for Tree<D> {
    type InclusionProof = Path;

    fn get_inclusion_proof(&self, key: &u64) -> Option<Path> {
        (*key < self.leaf_count())
            .then(|| self.path_at(*key, self.leaf_count()))
            .flatten()
    }

    /// No position past the leaves opens a leaf: they hold `Z_0`, which no
    /// hash equals.
    fn verify_inclusion(root: &Digest, item: &Digest, proof: &Path) -> bool {
        proof.verifies::<D>(root, item)
    }

    fn proven_index(proof: &Path) -> u64 {
        proof.index
    }
}

/// The root of a tree of `n` leaves under `root`, bound to its count:
/// `H_LEDGER(root ‖ N)`, `root` at bytes 0–31 and `n` at 32–39.
/// **Consensus format**: it is the [`StateRoot`](super::StateRoot) a
/// validator signs.
pub fn bound_root(root: &Digest, n: u64) -> Digest {
    hash(kind::LEDGER, &[root, &n.to_le_bytes()])
}

/// A [`Tree`] whose root binds its leaf count ([`bound_root`]), verified from
/// root to root; it holds fewer than `4^D` leaves.
#[derive(Debug, Clone, Default)]
pub struct CountedTree<const D: usize>(Tree<D>);

/// A leaf's opening under a [`CountedTree`]'s root: the tree's count, which
/// the root binds, and the leaf's path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountedPath {
    /// The tree's leaf count.
    pub n: u64,
    /// The leaf's path.
    pub path: Path,
}

/// The tree of `from` leaves is a prefix of the tree of `to`
/// (`docs/morps.md` §3): the paths of position `from` in both, which
/// agree left of the path, and the older of which is empty right of it.
/// A root has one over itself, of no leaves (`docs/consensus.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixProof {
    /// The older tree's count.
    pub from: u64,
    /// The newer tree's count.
    pub to: u64,
    /// Position `from`'s siblings in the older tree.
    pub old: Vec<[Digest; 3]>,
    /// Position `from`'s siblings in the newer tree.
    pub new: Vec<[Digest; 3]>,
    /// The newer tree's leaf at `from`.
    pub next: Digest,
}

impl PrefixProof {
    /// The raw roots (depth `D`) of the older tree, of `self.from` leaves,
    /// and of a newer tree it is a prefix of; `None` if the proof shows no
    /// such pair. The counts are not bound here; [`bound_root`] binds them.
    fn roots<const D: usize>(&self) -> Option<(Digest, Digest)> {
        if self.from > self.to
            || !in_range::<D>(self.to)
            || self.old.len() != D
            || self.new.len() != D
        {
            return None;
        }
        let (mut old, mut new) = (empty_root(0), self.next);
        for level in 0..D {
            let d = digit(self.from, level);
            let o = children(&self.old[level], d, old);
            let n = children(&self.new[level], d, new);
            if (0..d).any(|j| o[j] != n[j]) || (d + 1..4).any(|j| o[j] != empty_root(level)) {
                return None;
            }
            (old, new) = (node(&o), node(&n));
        }
        Some((old, new))
    }
}

/// A [`CountedTree`] reduced to the path of its first free position: what
/// appending needs beside the root, and a prover's append witness. The
/// default is the empty tree's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Frontier<const D: usize> {
    /// The first free position's path: its index is the tree's count.
    pub path: Path,
}

impl<const D: usize> Default for Frontier<D> {
    fn default() -> Self {
        Self {
            path: Path {
                index: 0,
                siblings: (0..D).map(|k| [empty_root(k); 3]).collect(),
            },
        }
    }
}

impl<const D: usize> Frontier<D> {
    /// The tree's raw root.
    fn raw_root(&self) -> Digest {
        self.path.root(&ZERO_DIGEST)
    }

    /// The tree's raw root and leaf count: the pair its bound root is the
    /// hash of, as [`CountedTree::reference_at`] gives it.
    pub fn reference(&self) -> (Digest, u64) {
        (self.raw_root(), self.path.index)
    }

    /// The tree's root, bound to its count ([`bound_root`]).
    pub fn root(&self) -> Digest {
        bound_root(&self.raw_root(), self.path.index)
    }

    /// The tree's leaf count.
    pub fn leaf_count(&self) -> u64 {
        self.path.index
    }

    /// The frontier once `leaf` is appended; `None` when the tree would then
    /// hold `4^D` leaves.
    pub fn append(&self, leaf: &Digest) -> Option<Self> {
        let n = self.path.index;
        let next = n.checked_add(1)?;
        if !in_range::<D>(next) || self.path.siblings.len() != D {
            return None;
        }
        let mut siblings = self.path.siblings.clone();
        let mut current = *leaf;
        for (level, slot) in siblings.iter_mut().enumerate() {
            let d = digit(n, level);
            let c = children(slot, d, current);
            if d < 3 {
                // Position `n + 1` sits in the next slot of this node; the
                // levels below it start empty subtrees.
                *slot = siblings_of(&c, d + 1);
                break;
            }
            *slot = [empty_root(level); 3];
            current = node(&c);
        }
        Some(Self {
            path: Path {
                index: next,
                siblings,
            },
        })
    }
}

impl<const D: usize> CountedTree<D> {
    /// Open a disk-backed tree under `dir` ([`Tree::open`]).
    pub fn open(dir: &FsPath) -> io::Result<Self> {
        Tree::open(dir).map(Self)
    }

    pub(crate) fn check_files(dir: &FsPath, leaves: u64, nodes: u64) -> io::Result<()> {
        if !in_range::<D>(leaves) {
            return Err(inconsistent());
        }
        Tree::<D>::check_files(dir, leaves, nodes)
    }

    /// Complete nodes stored ([`Tree::node_count`]).
    pub fn node_count(&self) -> u64 {
        self.0.node_count()
    }

    /// Truncate back to a checkpoint ([`Tree::truncate`]).
    pub fn truncate(&mut self, leaves: u64, nodes: u64) -> io::Result<()> {
        if !in_range::<D>(leaves) {
            return Err(inconsistent());
        }
        self.0.truncate(leaves, nodes)
    }

    /// The tree's raw root at `n` leaves, with `n`: the pair its bound root
    /// is the hash of. `None` past the count.
    pub fn reference_at(&self, n: u64) -> Option<(Digest, u64)> {
        Some((self.0.root_at(n)?, n))
    }
}

impl<const D: usize> Accumulator for CountedTree<D> {
    type Item = Digest;
    /// The leaf's index.
    type Key = u64;
    type Root = Digest;

    /// # Panics
    ///
    /// When the tree would then hold `4^D` leaves; callers refuse that first.
    fn append(&mut self, item: Digest) {
        assert!(
            in_range::<D>(self.0.leaf_count() + 1),
            "a counted tree holds fewer than 4^D leaves"
        );
        self.0.append(item);
    }

    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        for item in items {
            self.append(item);
        }
    }

    fn retrieve(&self, key: &u64) -> Option<Digest> {
        self.0.leaf(*key)
    }

    fn get_root(&self) -> Digest {
        bound_root(&self.0.root(), self.0.leaf_count())
    }
}

impl<const D: usize> InclusionAccumulator for CountedTree<D> {
    type InclusionProof = CountedPath;

    fn get_inclusion_proof(&self, key: &u64) -> Option<CountedPath> {
        self.get_inclusion_proof_as_of(*key, self.0.leaf_count())
    }

    fn verify_inclusion(root: &Digest, item: &Digest, proof: &CountedPath) -> bool {
        proof.path.index < proof.n
            && proof.path.siblings.len() == D
            && in_range::<D>(proof.n)
            && bound_root(&proof.path.root(item), proof.n) == *root
    }

    fn proven_index(proof: &CountedPath) -> u64 {
        proof.path.index
    }
}

impl<const D: usize> AppendOnlyAccumulator for CountedTree<D> {
    type ExtensionProof = PrefixProof;
    type Frontier = Frontier<D>;

    fn leaf_count(&self) -> u64 {
        self.0.leaf_count()
    }

    fn get_root_as_of(&self, count: u64) -> Option<Digest> {
        Some(bound_root(&self.0.root_at(count)?, count))
    }

    fn get_extension_proof(&self, from: u64, to: u64) -> Option<PrefixProof> {
        self.0.prefix(from, to)
    }

    fn verified_extension(
        new_root: &Digest,
        prev_root: &Digest,
        proof: &PrefixProof,
    ) -> Option<u64> {
        let (old, new) = proof.roots::<D>()?;
        (bound_root(&old, proof.from) == *prev_root && bound_root(&new, proof.to) == *new_root)
            .then(|| proof.to - proof.from)
    }

    fn proves_newest(proof: &CountedPath) -> bool {
        proof.path.index.checked_add(1) == Some(proof.n)
    }

    /// From the frontier the newest path gives (`docs/consensus.md`).
    fn reflexive_extension(newest: &CountedPath, leaf: &Digest) -> Option<PrefixProof> {
        if !Self::proves_newest(newest) {
            return None;
        }
        let frontier = Frontier::<D> {
            path: newest.path.clone(),
        }
        .append(leaf)?;
        Some(PrefixProof {
            from: newest.n,
            to: newest.n,
            old: frontier.path.siblings.clone(),
            new: frontier.path.siblings,
            next: empty_root(0),
        })
    }

    fn frontier(&self) -> Frontier<D> {
        let n = self.0.leaf_count();
        Frontier {
            path: self
                .0
                .path_at(n, n)
                .expect("a counted tree has a free position"),
        }
    }

    fn get_inclusion_proof_as_of(&self, index: u64, count: u64) -> Option<CountedPath> {
        (index < count).then_some(())?;
        Some(CountedPath {
            n: count,
            path: self.0.path_at(index, count)?,
        })
    }

    fn truncate_to(&mut self, count: u64) -> Result<(), TruncateError> {
        self.truncate(count, completed::<D>(count))
            .map_err(|_| TruncateError)
    }
}

/// A gap leaf: `H_GAP(key ‖ next)`, `key` at bytes 0–31 and `next` at 32–63.
/// **Consensus format.**
pub fn gap_leaf(key: &Digest, next: &Digest) -> Digest {
    hash(kind::GAP, &[key, next])
}

/// The top sentinel key, `1^256`.
pub const TOP_KEY: Digest = [0xff; 32];

/// The gap holding a key, and where it sits: the key's absence when
/// `key < x < next`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapProof {
    /// The gap's lower key.
    pub key: Digest,
    /// The gap's upper key.
    pub next: Digest,
    /// The leaf's path.
    pub path: Path,
}

/// An insert into an [`IndexedTree`], proven from its root: the gap holding
/// the key, and the path of the first free position once that gap is
/// rewritten.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertProof {
    /// The gap holding the key.
    pub low: GapProof,
    /// The first free position's path.
    pub append: Path,
}

/// A set of 32-byte keys as a [`Tree`] of gap leaves in arrival order (see
/// the module docs), each key holding an item beside the tree.
#[derive(Debug, Clone)]
pub struct IndexedTree<const D: usize> {
    tree: Tree<D>,
    /// Each position's gap `(key, next)`.
    gaps: Vec<(Digest, Digest)>,
    /// Each position's item; the sentinel's is zero.
    items: Vec<Digest>,
    /// Each key's position, the sentinel `0^32` at 0.
    positions: BTreeMap<Digest, u64>,
}

impl<const D: usize> Default for IndexedTree<D> {
    /// The tree holding only the sentinel gap `(0^32, 1^256)`.
    fn default() -> Self {
        let mut tree = Tree::default();
        tree.append(gap_leaf(&ZERO_DIGEST, &TOP_KEY));
        Self {
            tree,
            gaps: vec![(ZERO_DIGEST, TOP_KEY)],
            items: vec![ZERO_DIGEST],
            positions: BTreeMap::from([(ZERO_DIGEST, 0)]),
        }
    }
}

impl<const D: usize> IndexedTree<D> {
    /// The most keys the tree holds: its positions less the sentinel's and
    /// the one left free.
    pub const CAPACITY: usize = (1 << (2 * D)) - 2;

    /// Keys held, the sentinel's not counted.
    pub fn len(&self) -> usize {
        self.gaps.len() - 1
    }

    /// Whether the tree holds no key.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The position of the gap holding `x`: the greatest key not above it.
    fn low(&self, x: &Digest) -> u64 {
        *self
            .positions
            .range(..=*x)
            .next_back()
            .expect("the sentinel 0^32 is below every key")
            .1
    }

    /// The items in arrival order, the sentinel's left out.
    pub fn items(&self) -> &[Digest] {
        &self.items[1..]
    }

    /// The tree's items as snapshot bytes: in arrival order, the order that
    /// rebuilds it ([`Self::from_snapshot_bytes`]).
    pub fn to_snapshot_bytes(&self) -> Vec<u8> {
        crate::wire::encode(&self.items())
    }

    /// The tree [`Self::to_snapshot_bytes`] wrote; `None` if malformed, an
    /// item repeats, or the items overrun the tree.
    pub fn from_snapshot_bytes(bytes: &[u8]) -> Option<Self> {
        let items: Vec<Digest> = crate::wire::decode_exact(bytes)?;
        if items.len() > Self::CAPACITY {
            return None;
        }
        let mut tree = Self::default();
        tree.batch_append(items.iter().copied());
        (tree.len() == items.len()).then_some(tree)
    }
}

impl<const D: usize> Accumulator for IndexedTree<D> {
    type Item = Digest;
    /// The item's [`NonInclusionAccumulator::key_of`].
    type Key = Digest;
    type Root = Digest;

    fn append(&mut self, item: Digest) {
        self.batch_append([item]);
    }

    /// One insert per item, the tree's nodes rehashed once at the end:
    /// building a tree of `m` keys costs about `4m / 3` hashes.
    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        self.insert_all(items.into_iter().map(|item| (Self::key_of(&item), item)));
    }

    fn retrieve(&self, key: &Digest) -> Option<Digest> {
        let at = *self.positions.get(key)?;
        (at != 0).then(|| self.items[at as usize])
    }

    fn get_root(&self) -> Digest {
        self.tree.root()
    }
}

impl<const D: usize> IndexedTree<D> {
    /// Insert each `(key, item)` in order; a key already held, or a
    /// sentinel, is skipped.
    ///
    /// # Panics
    ///
    /// Past [`Self::CAPACITY`]; callers refuse that first.
    pub(crate) fn insert_all(&mut self, entries: impl IntoIterator<Item = (Digest, Digest)>) {
        let held = self.gaps.len() as u64;
        let mut rewritten = Vec::new();
        for (key, item) in entries {
            if key == TOP_KEY || self.positions.contains_key(&key) {
                continue;
            }
            assert!(self.len() < Self::CAPACITY, "an indexed tree has room");
            let low = self.low(&key);
            let at = self.gaps.len() as u64;
            let next = std::mem::replace(&mut self.gaps[low as usize].1, key);
            self.gaps.push((key, next));
            self.items.push(item);
            self.positions.insert(key, at);
            if low < held {
                rewritten.push(low);
            }
        }
        rewritten.sort_unstable();
        rewritten.dedup();
        for at in rewritten {
            let (key, next) = self.gaps[at as usize];
            self.tree.set(at, gap_leaf(&key, &next));
        }
        for (key, next) in &self.gaps[held as usize..] {
            self.tree.append(gap_leaf(key, next));
        }
    }

    /// The root once each of `items` is appended, the tree unchanged: only
    /// the gaps the inserts write and their ancestors are computed, so the
    /// work and the memory are the inserts', not the tree's.
    ///
    /// # Panics
    ///
    /// Past [`Self::CAPACITY`], as [`Accumulator::batch_append`].
    pub fn root_after_appending(&self, items: impl IntoIterator<Item = Digest>) -> Digest {
        let held = self.gaps.len() as u64;
        let mut gaps: BTreeMap<u64, (Digest, Digest)> = BTreeMap::new();
        let mut added: BTreeMap<Digest, u64> = BTreeMap::new();
        for item in items {
            let key = Self::key_of(&item);
            if key == TOP_KEY || self.positions.contains_key(&key) || added.contains_key(&key) {
                continue;
            }
            let at = held + added.len() as u64;
            assert!((at as usize) <= Self::CAPACITY, "an indexed tree has room");
            // The greatest key below `key`, held or added.
            let held_low = self.low(&key);
            let low = match added.range(..key).next_back() {
                Some((newer, &at)) if *newer > self.gaps[held_low as usize].0 => at,
                _ => held_low,
            };
            let (low_key, next) = gaps
                .get(&low)
                .copied()
                .unwrap_or_else(|| self.gaps[low as usize]);
            gaps.insert(low, (low_key, key));
            gaps.insert(at, (key, next));
            added.insert(key, at);
        }
        let n = held + added.len() as u64;
        let mut level: BTreeMap<u64, Digest> = gaps
            .iter()
            .map(|(&at, (key, next))| (at, gap_leaf(key, next)))
            .collect();
        for k in 0..D {
            let parents: Vec<u64> = level.keys().map(|j| j >> 2).collect();
            let mut up = BTreeMap::new();
            for parent in parents {
                if up.contains_key(&parent) {
                    continue;
                }
                let children = std::array::from_fn(|c| {
                    let j = 4 * parent + c as u64;
                    level.get(&j).copied().unwrap_or_else(|| {
                        if j << (2 * k) >= n {
                            empty_root(k)
                        } else {
                            self.tree.at(k, j, held)
                        }
                    })
                });
                up.insert(parent, node(&children));
            }
            level = up;
        }
        level.get(&0).copied().unwrap_or_else(|| self.tree.root())
    }
}

impl<const D: usize> NonInclusionAccumulator for IndexedTree<D> {
    type NonInclusionProof = GapProof;
    type InsertProof = InsertProof;

    /// The gap holding `key`: its absence when absent, and a proof that
    /// fails when it is held.
    fn get_non_inclusion_proof(&self, key: &Digest) -> GapProof {
        let at = self.low(key);
        let (low, next) = self.gaps[at as usize];
        GapProof {
            key: low,
            next,
            path: self
                .tree
                .path_at(at, self.tree.leaf_count())
                .expect("a held position"),
        }
    }

    fn verify_non_inclusion(root: &Digest, key: &Digest, proof: &GapProof) -> bool {
        proof.key < *key
            && *key < proof.next
            && proof
                .path
                .verifies::<D>(root, &gap_leaf(&proof.key, &proof.next))
    }

    /// The key a gap tree holds an item under: `H(0x29 ‖ item)`, under
    /// [`tag::GAP_KEY`]. **Consensus format.**
    fn key_of(item: &Digest) -> Digest {
        hash(tag::GAP_KEY, &[item])
    }

    fn insert(&mut self, key: &Digest, item: &Digest) {
        self.insert_all([(*key, *item)]);
    }

    /// `None` when the tree is full.
    fn get_insert_proof(&self, key: &Digest) -> Option<InsertProof> {
        let low = self.get_non_inclusion_proof(key);
        let n = self.tree.leaf_count();
        if !in_range::<D>(n + 1) {
            return None;
        }
        let mut append = self.tree.path_at(n, n)?;
        // The first free position's siblings once the gap holding `key` is
        // rewritten: where the gap's ancestor is one, it changes.
        let mut rewritten = gap_leaf(&low.key, key);
        let at = low.path.index;
        for level in 0..D {
            let (mine, free) = (at >> (2 * level), n >> (2 * level));
            if mine == free {
                break;
            }
            if mine >> 2 == free >> 2 {
                let (slot, own) = (digit(at, level), digit(n, level));
                append.siblings[level][slot - usize::from(slot > own)] = rewritten;
            }
            rewritten = node(&children(
                &low.path.siblings[level],
                digit(at, level),
                rewritten,
            ));
        }
        Some(InsertProof { low, append })
    }

    /// The gap `(k, k⁺)` holding `key` becomes `(k, key)`, and `(key, k⁺)`
    /// fills position `count`, below `4^D − 1`. The root does not bind the
    /// count, so the position is checked against the caller's.
    fn root_after_insert(
        root: &Digest,
        count: u64,
        key: &Digest,
        proof: &InsertProof,
    ) -> Option<Digest> {
        let low = &proof.low;
        if !in_range::<D>(count.checked_add(1)?)
            || proof.append.index != count
            || !Self::verify_non_inclusion(root, key, low)
        {
            return None;
        }
        let rewritten = low.path.root(&gap_leaf(&low.key, key));
        proof
            .append
            .verifies::<D>(&rewritten, &ZERO_DIGEST)
            .then(|| proof.append.root(&gap_leaf(key, &low.next)))
    }
}

impl<const D: usize> RemovableAccumulator for IndexedTree<D> {
    /// # Panics
    ///
    /// If `key` is not the newest key inserted.
    fn remove(&mut self, key: &Digest) {
        let newest = self.gaps.len() as u64 - 1;
        assert!(
            newest > 0 && self.positions.get(key) == Some(&newest),
            "only the newest key is removed"
        );
        let (_, next) = self.gaps.pop().expect("the newest gap");
        self.items.pop();
        self.positions.remove(key);
        let low = self.low(key);
        self.gaps[low as usize].1 = next;
        self.tree
            .truncate(newest, completed::<D>(newest))
            .expect("an in-memory tree truncates");
        let (low_key, _) = self.gaps[low as usize];
        self.tree.set(low, gap_leaf(&low_key, &next));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(i: u64) -> Digest {
        hash(crate::hash::Untagged, &[&i.to_le_bytes()])
    }

    /// The empty subtrees, pinned against the MORPS prover's constants
    /// (`docs/morps.md` §6) and recomputed with Python's `hashlib` (`Z_1` is the proven hash of 128 zero bytes).
    #[test]
    fn empty_roots_are_pinned() {
        assert_eq!(
            hex::encode(empty_root(1)),
            "7503f2cfe87870f46d636bdbb72f31590e32aa8ac8d570afc076169b99e92dfa"
        );
        assert_eq!(
            hex::encode(empty_root(2)),
            "9946c1b5a09903630cb531cd9091d653641b6c6394c17bec6d4ce2c088f810c2"
        );
    }

    /// Every root and path as of every count matches a tree rebuilt from
    /// those leaves alone, a node at a time, and the paths open their leaves.
    #[test]
    fn roots_and_paths_as_of_every_count() {
        let mut tree = Tree::<3>::default();
        for i in 0..40 {
            tree.append(leaf(i));
        }
        for n in 0..=40 {
            let mut fresh = Tree::<3>::default();
            (0..n).for_each(|i| fresh.append(leaf(i)));
            assert_eq!(tree.root_at(n), Some(fresh.root()));
            for i in 0..n {
                let path = tree.path_at(i, n).unwrap();
                assert!(path.verifies::<3>(&fresh.root(), &leaf(i)));
                assert!(!path.verifies::<3>(&fresh.root(), &leaf(i + 1)));
            }
            // The first free position holds the empty leaf.
            assert!(
                tree.path_at(n, n)
                    .unwrap()
                    .verifies::<3>(&fresh.root(), &ZERO_DIGEST)
            );
        }
        assert_eq!(tree.root_at(41), None);
    }

    #[test]
    fn prefixes_verify_only_between_the_counts_they_name() {
        let mut tree = CountedTree::<3>::default();
        for i in 0..30 {
            tree.append(leaf(i));
        }
        for from in 0..30 {
            for to in [from, from + 1, 30] {
                let proof = tree.get_extension_proof(from, to).unwrap();
                let (old, new) = (
                    tree.get_root_as_of(from).unwrap(),
                    tree.get_root_as_of(to).unwrap(),
                );
                assert_eq!(
                    CountedTree::<3>::verified_extension(&new, &old, &proof),
                    Some(to - from)
                );
                if from < to {
                    assert_eq!(
                        CountedTree::<3>::verified_extension(&old, &new, &proof),
                        None
                    );
                }
                let lie = PrefixProof {
                    to: to + 1,
                    ..proof.clone()
                };
                assert_eq!(CountedTree::<3>::verified_extension(&new, &old, &lie), None);
            }
        }
        // A root over itself takes the proof too: no paths prove nothing.
        let root = tree.get_root();
        let empty = PrefixProof {
            from: 30,
            to: 30,
            old: Vec::new(),
            new: Vec::new(),
            next: ZERO_DIGEST,
        };
        assert_eq!(
            CountedTree::<3>::verified_extension(&root, &root, &empty),
            None
        );
    }

    /// The extension of a root over itself, from its newest leaf's opening,
    /// is the tree's; no older opening makes one.
    #[test]
    fn reflexive_extensions_from_the_newest_opening_are_the_trees() {
        let mut tree = CountedTree::<2>::default();
        for i in 0..15 {
            tree.append(leaf(i));
            let n = i + 1;
            let newest = tree.get_inclusion_proof(&i).unwrap();
            let proof = CountedTree::<2>::reflexive_extension(&newest, &leaf(i));
            assert_eq!(proof, tree.get_extension_proof(n, n));
            let root = tree.get_root();
            assert_eq!(
                CountedTree::<2>::verified_extension(&root, &root, &proof.unwrap()),
                Some(0)
            );
            if i > 0 {
                let older = tree.get_inclusion_proof(&(i - 1)).unwrap();
                assert_eq!(
                    CountedTree::<2>::reflexive_extension(&older, &leaf(i - 1)),
                    None
                );
            }
        }
    }

    #[test]
    fn counted_proofs_require_a_free_position() {
        // A plain tree may fill its last position. A counted tree cannot.
        let mut tree = Tree::<1>::default();
        for i in 0..4 {
            tree.append(leaf(i));
        }
        let full = bound_root(&tree.root(), 4);
        let opening = CountedPath {
            n: 4,
            path: tree.path_at(3, 4).unwrap(),
        };
        assert!(!CountedTree::<1>::verify_inclusion(
            &full,
            &leaf(3),
            &opening
        ));

        let proof = tree.prefix(3, 4).unwrap();
        let prior = bound_root(&tree.root_at(3).unwrap(), 3);
        assert_eq!(
            CountedTree::<1>::verified_extension(&full, &prior, &proof),
            None
        );
    }

    /// An append through the frontier is the tree's, every step of the way,
    /// and the last position stays free.
    #[test]
    fn frontier_appends_match_the_tree() {
        let mut tree = CountedTree::<2>::default();
        let mut frontier = Frontier::<2>::default();
        for i in 0..15 {
            frontier = frontier.append(&leaf(i)).unwrap();
            tree.append(leaf(i));
            assert_eq!(frontier.root(), tree.get_root());
            assert_eq!(frontier, tree.frontier());
        }
        assert_eq!(frontier.append(&leaf(15)), None);
        let root = frontier.root();
        let opening = tree.get_inclusion_proof(&14).unwrap();
        assert!(CountedTree::<2>::verify_tip_inclusion(
            &root,
            &leaf(14),
            14,
            &opening
        ));
        let older = tree.get_inclusion_proof(&13).unwrap();
        assert!(CountedTree::<2>::verify_inclusion_at(
            &root,
            &leaf(13),
            13,
            &older
        ));
        assert!(!CountedTree::<2>::verify_tip_inclusion(
            &root,
            &leaf(13),
            13,
            &older
        ));
        tree.truncate_to(9).unwrap();
        assert_eq!(tree.get_root(), tree.frontier().root());
        assert_eq!(tree.frontier().leaf_count(), 9);
    }

    /// Inserting proven from the root alone reaches the tree's root, and
    /// held keys and sentinels have no absence proof.
    #[test]
    fn proven_inserts_match_the_tree() {
        let mut tree = IndexedTree::<3>::default();
        for i in 0..40 {
            let key = IndexedTree::<3>::key_of(&leaf(i));
            let proof = tree.get_insert_proof(&key).unwrap();
            let root = tree.get_root();
            assert!(IndexedTree::<3>::verify_non_inclusion(
                &root, &key, &proof.low
            ));
            let count = tree.len() as u64 + 1;
            for wrong in [count - 1, count + 1] {
                assert_eq!(
                    IndexedTree::<3>::root_after_insert(&root, wrong, &key, &proof),
                    None
                );
            }
            let after = IndexedTree::<3>::root_after_insert(&root, count, &key, &proof);
            tree.insert(&key, &leaf(i));
            assert_eq!(after, Some(tree.get_root()));
            assert_eq!(tree.retrieve(&key), Some(leaf(i)));
            let held = tree.get_non_inclusion_proof(&key);
            assert!(!IndexedTree::<3>::verify_non_inclusion(
                &tree.get_root(),
                &key,
                &held
            ));
            let again = tree.get_insert_proof(&key).unwrap();
            assert_eq!(
                IndexedTree::<3>::root_after_insert(
                    &tree.get_root(),
                    tree.len() as u64 + 1,
                    &key,
                    &again
                ),
                None
            );
        }
        for sentinel in [ZERO_DIGEST, TOP_KEY] {
            let proof = tree.get_non_inclusion_proof(&sentinel);
            assert!(!IndexedTree::<3>::verify_non_inclusion(
                &tree.get_root(),
                &sentinel,
                &proof
            ));
        }
    }

    /// A batch builds the tree its inserts one at a time build, and its
    /// root is the one previewed; the snapshot bytes rebuild it, and
    /// removing the newest key returns to the tree before it.
    #[test]
    fn batches_snapshots_and_removal_agree() {
        let items: Vec<Digest> = (0..50).map(leaf).collect();
        let mut one_by_one = IndexedTree::<4>::default();
        let mut roots = vec![one_by_one.get_root()];
        for item in &items {
            one_by_one.append(*item);
            roots.push(one_by_one.get_root());
        }
        let mut batched = IndexedTree::<4>::default();
        assert_eq!(
            batched.root_after_appending(items[..20].iter().copied()),
            roots[20]
        );
        batched.batch_append(items[..20].iter().copied());
        assert_eq!(
            batched.root_after_appending(items[20..].iter().copied()),
            one_by_one.get_root()
        );
        batched.batch_append(items[20..].iter().copied());
        assert_eq!(batched.get_root(), one_by_one.get_root());
        let back = IndexedTree::<4>::from_snapshot_bytes(&batched.to_snapshot_bytes()).unwrap();
        assert_eq!(back.get_root(), batched.get_root());
        let twice = crate::wire::encode(&[items[0], items[0]]);
        assert!(IndexedTree::<4>::from_snapshot_bytes(&twice).is_none());
        for item in items.iter().rev() {
            roots.pop();
            batched.remove(&IndexedTree::<4>::key_of(item));
            assert_eq!(Some(&batched.get_root()), roots.last());
        }
    }

    /// The window is built in arrival order: the same keys in another order
    /// are another tree, and each absence proof is the gap of its key.
    #[test]
    fn arrival_order_is_the_layout() {
        let mut a = IndexedTree::<3>::default();
        a.batch_append([leaf(1), leaf(2)]);
        let mut b = IndexedTree::<3>::default();
        b.batch_append([leaf(2), leaf(1)]);
        assert_ne!(a.get_root(), b.get_root());
        let absent = IndexedTree::<3>::key_of(&leaf(3));
        for tree in [&a, &b] {
            let proof = tree.get_non_inclusion_proof(&absent);
            assert!(IndexedTree::<3>::verify_non_inclusion(
                &tree.get_root(),
                &absent,
                &proof
            ));
        }
    }
}
