//! The native trees a witness opens (`docs/shielded-csv-compatibility.md`
//! §§3.1, 3.4, 3.6), and paths of a fixed depth from the wallet's siblings
//! (`docs/wallet-integration.md` §5.3).

use std::collections::HashMap;

use crate::D_L;
use crate::gadget::InsertProof;
use crate::object::{Payload, gap, gap_sentinel};
use morps::app::{PAYLOAD_BYTES, digest};

/// A digest.
pub type Digest = [u8; 32];

/// A tree node over four children: the payload is exactly the children.
pub fn node(children: &[Digest; 4]) -> Digest {
    let mut p = [0u8; PAYLOAD_BYTES];
    for (j, c) in children.iter().enumerate() {
        p[32 * j..32 * (j + 1)].copy_from_slice(c);
    }
    digest(&p)
}

/// **A path of `D` levels**: each level's four children, from the leaves
/// up, slot `j` holding child `j` (`docs/wallet-integration.md` §5.3). The
/// child on the path at level `k` is in slot `(index >> 2k) & 3`, and holds
/// the node below (the leaf at level 0).
pub type Path<const D: usize> = [[Digest; 4]; D];

/// **A path's siblings**: each level's three other children in slot order,
/// the path's own slot left out, from the leaves up; the wallet's form.
pub type Siblings<const D: usize> = [[Digest; 3]; D];

/// **The path of `leaf` at `index` over `siblings`**: each level's own slot
/// is the node below, computed here (`docs/wallet-integration.md` §5.3).
pub fn path_of<const D: usize>(leaf: &Digest, index: u64, siblings: &Siblings<D>) -> Path<D> {
    let (mut at, mut current) = (index, *leaf);
    siblings.map(|s| {
        let own = (at & 3) as usize;
        let mut children = [current; 4];
        children[..own].copy_from_slice(&s[..own]);
        children[own + 1..].copy_from_slice(&s[own..]);
        current = node(&children);
        at >>= 2;
        children
    })
}

/// The root `path` opens `leaf` at `index` to, as [`crate::gadget::path`]
/// computes it: `None` where a level's children do not hold the node below
/// at its slot, or `index` is past the path's depth.
pub fn root_of(leaf: &Digest, index: u64, path: &[[Digest; 4]]) -> Option<Digest> {
    let (mut at, mut current) = (index, *leaf);
    for children in path {
        if children[(at & 3) as usize] != current {
            return None;
        }
        current = node(children);
        at >>= 2;
    }
    (at == 0).then_some(current)
}

/// **A prefix proof** of a ledger `(r1, n1)` in a ledger `(r2, n2)`,
/// `n1 ≤ n2`: the path to position `n1`, the old ledger's first empty
/// one, in each tree (`docs/shielded-csv.md` §3.4,
/// `docs/wallet-integration.md` §5.3). The old path's slots right of the
/// position hold `Z_k`; left of it, the two paths agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixPath {
    /// In the old tree, from the empty leaf `0^32` at `n1`.
    pub old: Path<D_L>,
    /// In the new tree, from its leaf at `n1` (`0^32` where `n1 = n2`).
    pub new: Path<D_L>,
}

impl PrefixPath {
    /// The prefix proof at `n1` from each tree's siblings ([`path_of`]):
    /// the old path from `0^32`, the new from `new_leaf`.
    pub fn of(n1: u64, new_leaf: &Digest, old: &Siblings<D_L>, new: &Siblings<D_L>) -> Self {
        Self { old: path_of(&[0; 32], n1, old), new: path_of(new_leaf, n1, new) }
    }
}

/// A sparse 4-ary tree of depth `D`.
#[derive(Clone, Debug)]
pub struct Tree<const D: usize> {
    z: Vec<Digest>,
    levels: Vec<HashMap<u64, Digest>>,
}

impl<const D: usize> Tree<D> {
    /// The empty tree over the empty roots `z` (`Z_0` to at least `Z_D`).
    pub fn new(z: &[Digest]) -> Self {
        Self { z: z[..=D].to_vec(), levels: vec![HashMap::new(); D + 1] }
    }

    fn at(&self, level: usize, i: u64) -> Digest {
        self.levels[level].get(&i).copied().unwrap_or(self.z[level])
    }

    fn children(&self, level: usize, parent: u64) -> [Digest; 4] {
        std::array::from_fn(|j| self.at(level, (parent << 2) | j as u64))
    }

    /// Set leaf `i`.
    pub fn set(&mut self, i: u64, leaf: Digest) {
        self.levels[0].insert(i, leaf);
        let mut at = i;
        for level in 0..D {
            at >>= 2;
            let up = node(&self.children(level, at));
            self.levels[level + 1].insert(at, up);
        }
    }

    /// The root.
    pub fn root(&self) -> Digest {
        self.at(D, 0)
    }

    /// Leaf `i`'s path.
    pub fn path(&self, i: u64) -> Path<D> {
        std::array::from_fn(|level| self.children(level, i >> (2 * (level + 1))))
    }
}

/// A gap tree of depth `D`: keys as linked gaps, an indexed tree each
/// insert appends to at its count; the window's, built in arrival order,
/// or the received set's (`docs/shielded-csv-compatibility.md` §3.6).
#[derive(Clone, Debug)]
pub struct GapTree<const D: usize> {
    tree: Tree<D>,
    leaves: Vec<Payload>,
}

impl<const D: usize> GapTree<D> {
    /// The tree holding only its sentinel.
    pub fn new(z: &[Digest]) -> Self {
        let mut tree = Tree::new(z);
        let sentinel = gap_sentinel();
        tree.set(0, sentinel.digest());
        Self { tree, leaves: vec![sentinel] }
    }

    /// The root.
    pub fn root(&self) -> Digest {
        self.tree.root()
    }

    /// The index of the gap holding `x`.
    ///
    /// # Panics
    ///
    /// If `x` is in the set or is a sentinel.
    pub fn gap_of(&self, x: &Digest) -> u64 {
        let at = self.leaves.iter().position(|l| l.get(gap::KEY) < &x[..] && &x[..] < l.get(gap::NEXT));
        at.expect("a gap") as u64
    }

    /// The index of `x`'s own leaf, if `x` is in the set.
    fn own(&self, x: &Digest) -> Option<u64> {
        self.leaves.iter().position(|l| l.get(gap::KEY) == x).map(|i| i as u64)
    }

    /// The leaf holding `x`, its own or the gap it lies in: the leaf, its
    /// index and its path.
    pub fn gap(&self, x: &Digest) -> (Payload, u64, Path<D>) {
        let i = self.own(x).unwrap_or_else(|| self.gap_of(x));
        (self.leaves[i as usize], i, self.tree.path(i))
    }

    /// The head of `x`'s list: empty if `x` is not in the set.
    pub fn head(&self, x: &Digest) -> Digest {
        self.own(x).map_or([0; 32], |i| self.leaves[i as usize].digest_at(gap::HEAD))
    }

    /// Set the head of `x`'s list, inserting `x` first if it is absent
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    pub fn put(&mut self, x: &Digest, head: &Digest) {
        if self.own(x).is_none() {
            self.insert(x);
        }
        let i = self.own(x).expect("inserted");
        let leaf = self.leaves[i as usize].with(gap::HEAD, head);
        self.leaves[i as usize] = leaf;
        self.tree.set(i, leaf.digest());
    }

    /// Insert `x`, returning the witness of the insertion.
    ///
    /// # Panics
    ///
    /// If `x` is in the set or is a sentinel.
    pub fn insert(&mut self, x: &Digest) -> InsertProof<D> {
        let at = self.gap_of(x);
        let low = self.leaves[at as usize];
        let low_path = self.tree.path(at);
        let moved = low.with(gap::NEXT, x);
        self.leaves[at as usize] = moved;
        self.tree.set(at, moved.digest());
        let n = self.leaves.len() as u64;
        let append_path = self.tree.path(n);
        let fresh = Payload::new(gap::KIND).with(gap::KEY, x).with(gap::NEXT, low.get(gap::NEXT));
        self.tree.set(n, fresh.digest());
        self.leaves.push(fresh);
        InsertProof { low, low_index: at, low_path, append_path }
    }
}
