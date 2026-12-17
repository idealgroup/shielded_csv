//! A nullifier's list of accepted sigils as consensus hashes it, natively
//! (`docs/shielded-csv-sigil-mac.md` §4): [`segment`] folds one block's
//! entries, [`link`] puts a block on the list, [`tag()`] is a sigil's MAC.

use crate::object::{Payload, Tag, ent, occ, tag};
use crate::tree::Digest;

/// The head of a list with no entry, and the segment after a block's last.
pub const EMPTY: Digest = [0; 32];

/// An accepted sigil: its digest and its tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The sigil digest `d`.
    pub d: Digest,
    /// The tag `t`.
    pub t: Tag,
}

impl Entry {
    /// `H_ENT(d, t, rest)`: this entry ahead of the segment `rest`.
    pub fn over(&self, rest: &Digest) -> Digest {
        Payload::new(ent::KIND).with(ent::D, &self.d).with(ent::T, &self.t).with(ent::REST, rest).digest()
    }
}

/// `H_TAG(d, K)`: the tag of the sigil digest `d` under the MAC key `k`.
pub fn tag(d: &Digest, k: &Digest) -> Tag {
    Payload::new(tag::KIND).with(tag::D, d).with(tag::K, k).digest()[..16].try_into().expect("16 bytes")
}

/// A block's segment over its entries in accepted order: the first is
/// outermost.
pub fn segment(entries: &[Entry]) -> Digest {
    entries.iter().rev().fold(EMPTY, |rest, e| e.over(&rest))
}

/// `H_OCC(prev, s, n)`: the head after block `n`'s segment `s` over `prev`.
pub fn link(prev: &Digest, s: &Digest, n: u64) -> Digest {
    Payload::new(occ::KIND).with(occ::PREV, prev).with(occ::SEGMENT, s).with(occ::N, &n.to_le_bytes()).digest()
}

/// The first bit `a` and `b` differ at, bytes in order and each byte's low
/// bit first: [`crate::gadget::differ`]'s witness. `None` if they are equal.
pub fn differs_at(a: &Tag, b: &Tag) -> Option<usize> {
    let i = (0..a.len()).find(|&i| a[i] != b[i])?;
    Some(8 * i + (a[i] ^ b[i]).trailing_zeros() as usize)
}
