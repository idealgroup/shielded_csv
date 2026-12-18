//! Gadgets over [`Cs`] (`docs/shielded-csv.md` §§3–4,
//! `docs/shielded-csv-compatibility.md` §§3.6, 4.5).

use morps::app::{B, Cs, Field, Out, Preimage, add, all_zero, eq, le, le_bits, lits, lt, not, sub, word};

use crate::object::{LedgerRef, Payload, Tag, block, ent, gap, inputs, kinded, occ, publ, sigil, slot, tag};
use crate::tree::Digest;
use crate::tree::{Path, PrefixPath, Siblings, path_of};
use crate::{AMOUNT_BITS, D_L, D_R, D_S, D_W, MAX_MONEY, Params, W_B};

/// The one-hot of a base-4 digit: `e[d]` is one.
pub fn digit<C: Cs>(cs: &mut C, b0: &B<C>, b1: &B<C>) -> [B<C>; 4] {
    let zero = cs.lit(false);
    let e3 = cs.mul(b0, b1, &zero);
    let e2 = cs.xor(b1, &e3);
    let e1 = cs.xor(b0, &e3);
    let either = cs.xor(b0, b1);
    let e0 = not(cs, &cs.xor(&either, &e3));
    [e0, e1, e2, e3]
}

fn provide_children<C: Cs>(cs: &mut C, n: &mut Preimage, nodes: impl Fn(&C::Witness) -> &[[Digest; 4]] + Copy, level: usize) {
    for j in 0..4 {
        n.input(cs, slot(j), move |w| nodes(w)[level][j].to_vec());
    }
}

/// The root over `leaf` at `index`, two bits a level.
pub fn path<C: Cs>(cs: &mut C, leaf: &[B<C>], index: &[B<C>], nodes: impl Fn(&C::Witness) -> &[[Digest; 4]] + Copy) -> Vec<B<C>> {
    let mut current = leaf.to_vec();
    for (level, d) in index.chunks(2).enumerate() {
        let e = digit(cs, &d[0], &d[1]);
        let mut n = Preimage::node(cs);
        provide_children(cs, &mut n, nodes, level);
        for (j, ej) in e.iter().enumerate() {
            n.set_when(cs, ej, slot(j), &current);
        }
        current = n.finish(cs).bits().to_vec();
    }
    current
}

/// One leaf changed at `index` and nothing else: the old and the new root.
pub fn update<C: Cs>(cs: &mut C, old: &[B<C>], new: &[B<C>], index: &[B<C>], nodes: impl Fn(&C::Witness) -> &[[Digest; 4]] + Copy) -> (Vec<B<C>>, Vec<B<C>>) {
    let (mut before, mut after) = (old.to_vec(), new.to_vec());
    for (level, d) in index.chunks(2).enumerate() {
        let e = digit(cs, &d[0], &d[1]);
        let mut o = Preimage::node(cs);
        provide_children(cs, &mut o, nodes, level);
        let mut n = Preimage::node(cs);
        for (j, ej) in e.iter().enumerate() {
            o.set_when(cs, ej, slot(j), &before);
            n.set_when(cs, ej, slot(j), &after);
            let sibling = o.read(cs, slot(j));
            let other = not(cs, ej);
            n.set_when(cs, &other, slot(j), &sibling);
        }
        before = o.finish(cs).bits().to_vec();
        after = n.finish(cs).bits().to_vec();
    }
    (before, after)
}

/// `(n1, r1)` is a prefix of `(n2, r2)` (`docs/shielded-csv.md` §3.4).
pub fn prefix<C: Cs>(cs: &mut C, n1: &[B<C>], r1: &[B<C>], n2: &[B<C>], r2: &[B<C>], p: &Params, proof: impl Fn(&C::Witness) -> &PrefixPath + Copy) {
    all_zero(cs, &n1[2 * D_L..]);
    le(cs, n1, n2);
    let mut old_cur = lits(cs, &p.z[0]);
    let mut new_cur: Option<Vec<B<C>>> = None;
    for level in 0..D_L {
        let (b0, b1) = (n1[2 * level].clone(), n1[2 * level + 1].clone());
        let e = digit(cs, &b0, &b1);
        let left = [not(cs, &e[0]), b1, e[3].clone(), cs.lit(false)];
        let z = lits(cs, &p.z[level]);
        let mut o = Preimage::node(cs);
        let mut n = Preimage::node(cs);
        for j in 0..4 {
            o.input(cs, slot(j), move |w| proof(w).old[level][j].to_vec());
            n.input(cs, slot(j), move |w| proof(w).new[level][j].to_vec());
        }
        for j in 0..4 {
            o.set_when(cs, &e[j], slot(j), &old_cur);
            if let Some(v) = &new_cur {
                n.set_when(cs, &e[j], slot(j), v);
            }
            if j < 3 {
                let (a, b) = (o.read(cs, slot(j)), n.read(cs, slot(j)));
                cs.when_equal(&left[j], &a, &b);
            }
            if j > 0 {
                let right = not(cs, &cs.xor(&left[j], &e[j]));
                o.set_when(cs, &right, slot(j), &z);
            }
        }
        old_cur = o.finish(cs).bits().to_vec();
        new_cur = Some(n.finish(cs).bits().to_vec());
    }
    eq(cs, &old_cur, r1);
    eq(cs, new_cur.as_deref().expect("a level"), r2);
}

/// `leaf` is the newest of `(n, root)`: returns `n − 1`, its index.
pub fn newest<C: Cs>(cs: &mut C, n: &[B<C>], root: &[B<C>], leaf: &[B<C>], nodes: impl Fn(&C::Witness) -> &[[Digest; 4]] + Copy) -> Vec<B<C>> {
    let one = word(cs, 1);
    let index = sub(cs, n, &one);
    all_zero(cs, &index[2 * D_L..]);
    let got = path(cs, leaf, &index[..2 * D_L], nodes);
    eq(cs, &got, root);
    index
}

/// A digest from the witness, as free bits.
pub fn free_digest<C: Cs>(cs: &mut C, d: impl FnOnce(&C::Witness) -> Digest) -> Vec<B<C>> {
    cs.free(256, move |w| d(w).iter().flat_map(|b| le_bits(u64::from(*b), 8)).collect())
}

/// A sigil's tag from the witness, as free bits.
pub fn free_tag<C: Cs>(cs: &mut C, t: impl FnOnce(&C::Witness) -> Tag) -> Vec<B<C>> {
    cs.free(128, move |w| t(w).iter().flat_map(|b| le_bits(u64::from(*b), 8)).collect())
}

/// A `u64` from the witness, as free bits.
pub fn free_word<C: Cs>(cs: &mut C, v: impl FnOnce(&C::Witness) -> u64) -> Vec<B<C>> {
    cs.free(64, move |w| le_bits(v(w), 64))
}

/// The network's window `B` as a word: network parameter 0 read at
/// [`W_B`] bits, the rest zero (`MORPS docs/network-parameters.md` §4.4).
pub fn window<C: Cs>(cs: &mut C) -> Vec<B<C>> {
    let mut b = cs.param(0, W_B);
    b.extend(word(cs, 0).into_iter().skip(W_B));
    b
}

/// A 32-byte key's bits, least significant first, in byte-lexicographic
/// order (`docs/shielded-csv-compatibility.md` §2, row 18).
fn lex<C: Cs>(key: &[B<C>]) -> Vec<B<C>> {
    key.chunks(8).rev().flatten().cloned().collect()
}

/// An amount's low [`AMOUNT_BITS`] bits, which must hold at most
/// [`MAX_MONEY`].
pub fn money<C: Cs>(cs: &mut C, v: &[B<C>]) -> Vec<B<C>> {
    all_zero(cs, &v[AMOUNT_BITS..]);
    let low = v[..AMOUNT_BITS].to_vec();
    let max = word(cs, MAX_MONEY);
    le(cs, &low, &max[..AMOUNT_BITS]);
    low
}

/// A gap leaf from the witness whose gap holds `x` (§3.6): the leaf and its
/// digest.
fn gap_leaf<C: Cs>(cs: &mut C, x: &[B<C>], leaf: impl Fn(&C::Witness) -> &Payload + Copy) -> (Preimage, Out<B<C>>) {
    let mut g = kinded(cs, gap::KIND);
    let key = g.input(cs, gap::KEY, move |w| leaf(w).get(gap::KEY).to_vec());
    let next = g.input(cs, gap::NEXT, move |w| leaf(w).get(gap::NEXT).to_vec());
    let digest = g.finish(cs);
    let x = lex::<C>(x);
    lt(cs, &lex::<C>(&key), &x);
    lt(cs, &x, &lex::<C>(&next));
    (g, digest)
}

/// One exclusion tile over the window tree `root`
/// (`docs/shielded-csv-sigil-mac.md` §6.2): the witness's leaf is a gap that
/// holds `nf`, or, at `present`, `nf`'s own with the head `q`. Returns the
/// running head: `q` at `present`, else empty.
pub fn tile<C: Cs>(
    cs: &mut C,
    (nf, q): (&[B<C>], &[B<C>]),
    root: &[B<C>],
    present: &B<C>,
    leaf: impl Fn(&C::Witness) -> &Payload + Copy,
    index: impl Fn(&C::Witness) -> u64 + Copy,
    nodes: impl Fn(&C::Witness) -> &[[Digest; 4]] + Copy,
) -> Vec<B<C>> {
    let mut g = inputs(cs, gap::KIND, gap::FIELDS, leaf);
    let (key, next, head) = (g.read(cs, gap::KEY), g.read(cs, gap::NEXT), g.read(cs, gap::HEAD));
    let digest = g.finish(cs);
    let bits = cs.free(2 * D_W, move |w| le_bits(index(w), 2 * D_W));
    let got = path(cs, digest.bits(), &bits, nodes);
    eq(cs, &got, root);
    cs.when_equal(present, &key, nf);
    cs.when_equal(present, &head, q);
    // At `present` the gap's bounds are the whole key space.
    let (zero, ones) = (lits(cs, &[0; 32]), lits(cs, &[0xff; 32]));
    let low = cs.mux(present, &zero, &key);
    let high = cs.mux(present, &ones, &next);
    let x = lex::<C>(nf);
    lt(cs, &lex::<C>(&low), &x);
    lt(cs, &x, &lex::<C>(&high));
    cs.mux(present, q, &zero)
}

/// **An insertion into the received tree** (§3.6,
/// `docs/wallet-integration.md` §5.3): the key's gap split, its low leaf
/// `(k, n)` becoming `(k, key)` and `(key, n)` appended at the count.
/// A witness's is of the received set's depth [`D_R`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertProof<const D: usize = D_R> {
    /// The low `GAP` leaf `(k, n)`, `k < key < n`, before the update.
    pub low: Payload,
    /// Its index.
    pub low_index: u64,
    /// Its path before the update.
    pub low_path: Path<D>,
    /// The path of the first free position, the count, after the low
    /// leaf's update, from the empty leaf `0^32`.
    pub append_path: Path<D>,
}

impl<const D: usize> InsertProof<D> {
    /// The insertion from the low leaf's gap proof (`low` at `low_index`
    /// over `low_siblings`) and the siblings of position `count` after the
    /// low leaf's update ([`path_of`]).
    pub fn of(low: Payload, low_index: u64, low_siblings: &Siblings<D>, count: u64, append_siblings: &Siblings<D>) -> Self {
        Self { low, low_index, low_path: path_of(&low.digest(), low_index, low_siblings), append_path: path_of(&[0; 32], count, append_siblings) }
    }
}

/// Insert `key` into the received tree `(root, n)`; returns the new root.
/// Absence and insertion on one witness (§3.6).
pub fn insert<C: Cs>(cs: &mut C, key: &[B<C>], root: &[B<C>], n: &[B<C>], p: &Params, proof: impl Fn(&C::Witness) -> &InsertProof + Copy) -> Vec<B<C>> {
    let (low, low_digest) = gap_leaf(cs, key, move |w| &proof(w).low);
    let mut moved = kinded(cs, gap::KIND);
    carry(cs, &mut moved, &low, &[gap::KEY]);
    moved.set(cs, gap::NEXT, key);
    let moved_digest = moved.finish(cs);

    let mut fresh = kinded(cs, gap::KIND);
    fresh.set(cs, gap::KEY, key);
    carry(cs, &mut fresh, &low, &[gap::NEXT]);
    let fresh_digest = fresh.finish(cs);

    let index = cs.free(2 * D_R, move |w| le_bits(proof(w).low_index, 2 * D_R));
    let (r0, r1) = update(cs, low_digest.bits(), moved_digest.bits(), &index, move |w| &proof(w).low_path);
    eq(cs, &r0, root);
    let empty = lits(cs, &p.z[0]);
    let (r1b, r2) = update(cs, &empty, fresh_digest.bits(), &n[..2 * D_R], move |w| &proof(w).append_path);
    eq(cs, &r1, &r1b);
    r2
}

/// Copy fields of an old record into a new one.
pub fn carry<C: Cs>(cs: &mut C, new: &mut Preimage, old: &Preimage, fields: &[Field]) {
    for &f in fields {
        let v = old.read(cs, f);
        new.set(cs, f, &v);
    }
}

/// **A leaf of a block's sigil tree**, the block the newest of a ledger
/// (§4.5, steps 1 and 2, `docs/wallet-integration.md` §5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sighting {
    /// The leaf: a deposit's `SIGIL`, of which only the gadget's own
    /// fields are read (its `XI` the deposit digest, the other slots
    /// zero), or a published sigil's `PUBL`.
    pub sigil: Payload,
    /// Its index in the block's sigil tree.
    pub sigil_index: u64,
    /// Its path.
    pub sigil_path: Path<D_S>,
    /// The publication `BLOCK` leaf, whose `SIGIL_ROOT` is the tree's root.
    pub block: Payload,
    /// The ledger ending at that block: `n − 1` is the block's index.
    pub published: LedgerRef,
    /// The block's path in it.
    pub newest_path: Path<D_L>,
}

impl Sighting {
    /// The sighting from siblings ([`path_of`]): the leaf's in its block's
    /// sigil tree, and the block's as the newest of `published`.
    pub fn of(sigil: Payload, sigil_index: u64, sigil_siblings: &Siblings<D_S>, block: Payload, published: LedgerRef, newest_siblings: &Siblings<D_L>) -> Self {
        let sigil_path = path_of(&sigil.digest(), sigil_index, sigil_siblings);
        let newest_path = path_of(&block.digest(), published.n.wrapping_sub(1), newest_siblings);
        Self { sigil, sigil_index, sigil_path, block, published, newest_path }
    }
}

/// The digest `leaf` is in the sigil tree of the newest block of a ledger:
/// that ledger's root and count, and the block's ordinal.
fn sighted<C: Cs>(cs: &mut C, leaf: &[B<C>], w: impl Fn(&C::Witness) -> &Sighting + Copy) -> [Vec<B<C>>; 3] {
    let j = cs.free(2 * D_S, move |x| le_bits(w(x).sigil_index, 2 * D_S));
    let sigil_root = path(cs, leaf, &j, move |x| &w(x).sigil_path);
    let mut b = inputs(cs, block::KIND, block::FIELDS, move |x| &w(x).block);
    let expected = b.read(cs, block::SIGIL_ROOT);
    eq(cs, &sigil_root, &expected);
    let block_d = b.finish(cs);
    let root = free_digest(cs, move |x| w(x).published.root);
    let n = free_word(cs, move |x| w(x).published.n);
    let height = newest(cs, &n, &root, block_d.bits(), move |x| &w(x).newest_path);
    [root, n, height]
}

/// The deposit sigil's leaf over the digest `xi`, its other two slots zero
/// as consensus inserts it, is in the newest block of a ledger: returns
/// that ledger's root and count (§4.5, steps 1 and 2).
pub fn published<C: Cs>(cs: &mut C, xi: &[B<C>], w: impl Fn(&C::Witness) -> &Sighting + Copy) -> (Vec<B<C>>, Vec<B<C>>) {
    let mut s = kinded(cs, sigil::KIND);
    s.set(cs, sigil::XI, xi);
    let zero = lits(cs, &[0; 32]);
    for f in [sigil::SD, sigil::PUBLISHER] {
        s.set(cs, f, &zero);
    }
    let leaf = s.finish(cs);
    let [root, n, _] = sighted(cs, leaf.bits(), w);
    (root, n)
}

/// **Where a prepared sigil landed** (`docs/shielded-csv-sigil-mac.md`
/// §5): a published leaf of its nullifier in its block's sigil tree, the
/// block the newest of a ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    /// The `PUBL` leaf and its block. Only its `HEAD` is read.
    pub sighting: Sighting,
    /// The segment after the sigil's entry in its block; unread at
    /// `within`.
    pub rest: Digest,
}

/// A sigil and the excluded point its statement carries: what [`next`]
/// checks a landing against.
pub struct Claim<'a, C: Cs> {
    /// The sigil digest `d`, which names its nullifier.
    pub d: &'a [B<C>],
    /// The tag `t`.
    pub t: &'a [B<C>],
    /// The excluded point's head `q`.
    pub q: &'a [B<C>],
    /// The excluded point's anchor, root then count.
    pub anchor: (&'a [B<C>], &'a [B<C>]),
    /// The excluded point's segment `x`.
    pub x: &'a [B<C>],
    /// The statement's form: the block's segment is `x`.
    pub within: &'a B<C>,
}

/// **The sigil is next after the excluded point**
/// (`docs/shielded-csv-sigil-mac.md` §5): its block is the newest of a
/// ledger the anchor is a prefix of, within the network's window after it,
/// and the head a published leaf of that block carries is the block's
/// segment linked onto `q`. The leaf is the sigil's nullifier's because
/// its list holds `d`, which consensus computes from the nullifier (§8).
/// Returns the publication ledger's root and count.
pub fn next<C: Cs>(
    cs: &mut C,
    p: &Params,
    c: &Claim<'_, C>,
    w: impl Fn(&C::Witness) -> &Landing + Copy,
    history: impl Fn(&C::Witness) -> &PrefixPath + Copy,
) -> (Vec<B<C>>, Vec<B<C>>) {
    let mut l = inputs(cs, publ::KIND, publ::FIELDS, move |x| &w(x).sighting.sigil);
    let head = l.read(cs, publ::HEAD);
    let leaf_d = l.finish(cs);
    let [root, n, height] = sighted(cs, leaf_d.bits(), move |x| &w(x).sighting);
    let (a_root, a_n) = c.anchor;
    prefix(cs, a_n, a_root, &n, &root, p, history);
    lt(cs, a_n, &n);
    let reach = window(cs);
    let limit = add(cs, a_n, &reach);
    le(cs, &n, &limit);

    let rest = free_digest(cs, move |x| w(x).rest);
    let first = entry(cs, c.d, c.t, &rest);
    let segment = cs.mux(c.within, c.x, first.bits());
    let want = link(cs, c.q, &segment, &height);
    eq(cs, want.bits(), &head);
    (root, n)
}

/// `a ≠ b`: the bit of `a ⊕ b` at the witness's index `at` is one
/// ([`crate::list::differs_at`]). A halving selection, with no product.
pub fn differ<C: Cs>(cs: &mut C, a: &[B<C>], b: &[B<C>], at: impl FnOnce(&C::Witness) -> usize) {
    assert!(a.len() == b.len() && a.len().is_power_of_two(), "widths {} and {}", a.len(), b.len());
    let mut cur: Vec<B<C>> = (0..a.len()).map(|i| cs.xor(&a[i], &b[i])).collect();
    let levels = cur.len().trailing_zeros() as usize;
    let index = cs.free(levels, move |w| le_bits(at(w) as u64, levels));
    for s in index.iter().rev() {
        let (low, high) = cur.split_at(cur.len() / 2);
        cur = cs.mux(s, high, low);
    }
    let unset = not(cs, &cur[0]);
    cs.zero(&unset);
}

/// `H_TAG(d, k)` (`docs/shielded-csv-sigil-mac.md` §3.2).
pub fn tagged<C: Cs>(cs: &mut C, d: &[B<C>], k: &[B<C>]) -> Out<B<C>> {
    let mut p = kinded(cs, tag::KIND);
    p.set(cs, tag::D, d);
    p.set(cs, tag::K, k);
    p.finish(cs)
}

/// `H_ENT(d, t, rest)`: an entry ahead of the segment `rest`
/// (`docs/shielded-csv-sigil-mac.md` §4).
pub fn entry<C: Cs>(cs: &mut C, d: &[B<C>], t: &[B<C>], rest: &[B<C>]) -> Out<B<C>> {
    let mut p = kinded(cs, ent::KIND);
    for (f, v) in [(ent::D, d), (ent::T, t), (ent::REST, rest)] {
        p.set(cs, f, v);
    }
    p.finish(cs)
}

/// `H_OCC(prev, s, n)`: the head after block `n`'s segment `s` over `prev`
/// (`docs/shielded-csv-sigil-mac.md` §4).
pub fn link<C: Cs>(cs: &mut C, prev: &[B<C>], s: &[B<C>], n: &[B<C>]) -> Out<B<C>> {
    let mut p = kinded(cs, occ::KIND);
    for (f, v) in [(occ::PREV, prev), (occ::SEGMENT, s), (occ::N, n)] {
        p.set(cs, f, v);
    }
    p.finish(cs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list::{self, EMPTY, Entry};
    use crate::tree::node;
    use morps::app::{Builder, Class, Fill, Shape, Usage};

    const SLOTS: usize = 4;
    const CLASS: Class = Class { hashes: 32, lg_t: 0 };

    /// A disproving fold's witness: the key and, a slot, an entry and the
    /// ordinal of the block it ends, if it does.
    struct Fold {
        k: Digest,
        slots: [(Entry, Option<u64>); SLOTS],
    }

    /// `slots` entries folded from the empty head and segment, each tag
    /// held invalid under `k`: the state is the node over `(q, x)`.
    fn fold<C: Cs<Witness = Fold>>(mut cs: C, slots: usize) -> C::Done {
        let c = &mut cs;
        let k = free_digest(c, |w: &Fold| w.k);
        let empty = lits(c, &EMPTY);
        let (mut q, mut x) = (empty.clone(), empty.clone());
        for j in 0..slots {
            let d = free_digest(c, move |w: &Fold| w.slots[j].0.d);
            let t = free_tag(c, move |w: &Fold| w.slots[j].0.t);
            let valid = tagged(c, &d, &k);
            differ(c, &t, &valid.bits()[..128], move |w: &Fold| list::differs_at(&w.slots[j].0.t, &list::tag(&w.slots[j].0.d, &w.k)).unwrap_or(0));
            let folded = entry(c, &d, &t, &x);
            let end = c.free(1, move |w: &Fold| vec![w.slots[j].1.is_some()]).remove(0);
            let n = free_word(c, move |w: &Fold| w.slots[j].1.unwrap_or(0));
            let head = link(c, &q, folded.bits(), &n);
            q = c.mux(&end, head.bits(), &q);
            x = c.mux(&end, &empty, folded.bits());
        }
        let mut out = Preimage::node(c);
        out.set(c, slot(0), &q);
        out.set(c, slot(1), &x);
        let d = out.finish(c);
        cs.output(&d)
    }

    fn rows(slots: usize) -> usize {
        let mut b = Builder::new(CLASS.hashes);
        b.transition(|t| {
            fold(Shape::new(t), slots);
        });
        b.build().rows_of(0)
    }

    /// **A disproving fold reaches the native head, refuses a valid tag,
    /// and a slot costs three hashes and 46 rows.**
    #[test]
    fn a_fold_disproves_each_entry() {
        let k = [7; 32];
        let e = |i: u8| Entry { d: [i; 32], t: [i ^ 0x55; 16] };
        let mut w = Fold { k, slots: [(e(1), None), (e(2), Some(9)), (e(3), None), (e(4), None)] };
        let filled = fold(Fill::new(CLASS, &w, &[], &[], 0), SLOTS).expect("an honest fold");
        let q = list::link(&EMPTY, &e(2).over(&e(1).over(&EMPTY)), 9);
        let x = e(4).over(&e(3).over(&EMPTY));
        assert_eq!(filled.step.state, node(&[q, x, EMPTY, EMPTY]));
        assert_eq!(filled.usage, Usage { hashes: 3 * SLOTS as u32 + 1, pool_slots: 5 });
        assert_eq!((rows(1), rows(SLOTS) - rows(SLOTS - 1)), (53, 46));

        w.slots[2].0.t = list::tag(&w.slots[2].0.d, &k);
        assert!(fold(Fill::new(CLASS, &w, &[], &[], 0), SLOTS).is_err(), "a valid tag is disproved");
    }
}
