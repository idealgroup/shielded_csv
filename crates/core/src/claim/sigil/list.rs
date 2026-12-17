//! A nullifier's list of accepted sigils as consensus hashes it, and the
//! MAC records beside it (`docs/shielded-csv-sigil-mac.md` §3–§4): one
//! [`link`] a block that has entries, over that block's [`segment`].

use serde::{Deserialize, Serialize};

use crate::hash::{Digest, ZERO_DIGEST, hash, kind};

/// The head of a list with no entry, and the segment after a block's last.
pub const EMPTY: Digest = ZERO_DIGEST;

/// A sigil's MAC tag `t`: the first 16 bytes of `H_TAG(d ‖ K)` ([`tag`]).
pub type Tag = [u8; 16];

/// An accepted sigil: its digest `d` and its tag `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Entry {
    pub d: Digest,
    pub t: Tag,
}

impl Entry {
    /// `H_ENT(d ‖ t ‖ rest)`: this entry ahead of the segment `rest`.
    /// **Consensus format.**
    pub fn over(&self, rest: &Digest) -> Digest {
        hash(kind::ENT, &[&self.d, &self.t, rest])
    }

    /// `H_AUTH(d ‖ t)`: what a prepare statement names its sigil by.
    /// **Protocol format.**
    pub fn auth(&self) -> Digest {
        hash(kind::AUTH, &[&self.d, &self.t])
    }
}

/// `C = H_KEYCOMMIT(K)`: the commitment to the MAC key `k`.
pub fn key_commit(k: &Digest) -> Digest {
    hash(kind::KEY_COMMIT, &[k])
}

/// `H_KEYSLOT(nf ‖ C)`: a key slot, a nullifier digest and the commitment
/// to the MAC key that authenticates its sigil.
pub fn key_slot(nf: &Digest, c: &Digest) -> Digest {
    hash(kind::KEY_SLOT, &[nf, c])
}

/// `t = H_TAG(d ‖ K)[..16]`: the tag of the sigil digest `d` under `k`.
pub fn tag(d: &Digest, k: &Digest) -> Tag {
    hash(kind::TAG, &[d, k])[..16]
        .try_into()
        .expect("16-byte tag")
}

/// A block's segment over its entries in accepted order: the first is
/// outermost.
pub fn segment(entries: &[Entry]) -> Digest {
    entries.iter().rev().fold(EMPTY, |rest, e| e.over(&rest))
}

/// `H_OCC(prev ‖ s ‖ n)`: the head after block `n`'s segment `s` over the
/// head `prev`. **Consensus format.**
pub fn link(prev: &Digest, s: &Digest, n: u64) -> Digest {
    hash(kind::OCC, &[prev, s, &n.to_le_bytes()])
}

/// One block's entries under one nullifier, in accepted order, and the
/// block's ordinal: what a link is made from, and what Disprove folds
/// (`docs/shielded-csv-sigil-mac.md` §4, §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListBlock {
    /// The block's index in the ledger.
    pub ordinal: u64,
    /// The nullifier's entries in the block, first accepted first.
    pub entries: Vec<Entry>,
}

/// The head after linking each of `blocks`, oldest first, over `head`.
pub fn extend(head: &Digest, blocks: &[ListBlock]) -> Digest {
    blocks.iter().fold(*head, |head, block| {
        link(&head, &segment(&block.entries), block.ordinal)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tag is the first 16 bytes of the tag record's hash, pinned with
    /// the relations' `the_tag_is_pinned` (`crates/morps-scsv`).
    #[test]
    fn the_tag_is_pinned() {
        let (d, k) = ([0x11; 32], [0x22; 32]);
        assert_eq!(
            hex::encode(hash(kind::TAG, &[&d, &k])),
            "618bc1dd1b42fa90b090a84753cb14380c06091d78e6ab4bc56ddc26c3dcf4c4"
        );
        assert_eq!(hex::encode(tag(&d, &k)), "618bc1dd1b42fa90b090a84753cb1438");
    }

    /// A segment and two links, pinned against Python's `hashlib` over the
    /// proven-record layout (`docs/shielded-csv-sigil-mac.md` §4): the first
    /// entry outermost, the empty head and segment end zero, the ordinal
    /// little-endian at bytes 64–71.
    #[test]
    fn segments_and_links_are_pinned() {
        let entry = |d: u8, t: u8| Entry {
            d: [d; 32],
            t: [t; 16],
        };
        let s = segment(&[entry(1, 2), entry(3, 4)]);
        assert_eq!(
            hex::encode(s),
            "c7d2ded4183eef020e0b8375ff93390aab94a874c95d8f3ed505a5738f614ebf"
        );
        let head = link(&EMPTY, &s, 7);
        assert_eq!(
            hex::encode(head),
            "e8355941c353d2b612147c282a13ad2d5a1c2b0fdb1452565c2a7eb44a96cd25"
        );
        let blocks = [
            ListBlock {
                ordinal: 7,
                entries: vec![entry(1, 2), entry(3, 4)],
            },
            ListBlock {
                ordinal: 9,
                entries: vec![entry(5, 6)],
            },
        ];
        assert_eq!(
            hex::encode(extend(&EMPTY, &blocks)),
            "baa7b5fc4dea66f99cfc04d469a9c8b344a0f050dc7b40006afaddd5bee7617a"
        );
        assert_eq!(extend(&head, &blocks[1..]), extend(&EMPTY, &blocks));
    }
}
