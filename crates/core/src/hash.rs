//! The one hash function, used by the accumulators and every commitment.
//!
//! Everything downstream only ever sees 32-byte digests, so the hash choice is
//! localised to this module. [`hash_bytes`] is the only hash: FIPS 202
//! `SHA3-256` (`Keccak-f[1600]`, rate 136 bytes, capacity 512 bits) of a
//! message in the MORPS proof system's fresh-sponge format, the format its
//! prover arithmetizes.
//!
//! # The format
//!
//! The **payload** is `len(data) as u64 LE ‖ data`. A 136-byte rate block
//! holds 128 payload bytes, lanes 0–15, and an 8-byte side channel, lane 16,
//! which no payload byte reaches:
//!
//! - payload byte `i` is byte `i mod 128` of block `⌊i / 128⌋`;
//! - block 0's side channel is the domain tag `0x14` (morps-hash's
//!   `APPLICATION`) and seven zero bytes; a payload under 128 bytes is
//!   zero-filled to 128, so the tag is always rate byte 128;
//! - every later block's side channel is zero;
//! - the last block is closed by FIPS 202's padding: `0x06` after the tag in
//!   a one-block message, after the payload's last byte otherwise, and `0x80`
//!   at rate byte 135.
//!
//! So the digest is stock `SHA3-256` of the blocks' bytes before the
//! padding, and a hash of `n` bytes costs `max(1, ⌈(n + 8) / 128⌉)`
//! permutations. The length keeps a short payload apart from the same one
//! with zeros after it, which the zero fill alone would not.
//!
//! # Domain separation
//!
//! [`hash_bytes`] does not tell one string from another; its callers do.
//! The first byte of every protocol preimage is its own tag from
//! [`crate::resource::id::tag`]. [`hash_pair`], the node merge of the
//! accumulators, is the string `0x2f ‖ left ‖ right`: the caller applies the
//! reserved node tag, so a node is never also another protocol hash. The
//! tag, the layout and the string tags are consensus format: every node must
//! compute the same digest for the same input.
//!
//! Some callers outside the protocol hash strings with no registry tag:
//! identifiers a service keeps for itself (a courier message's id, a
//! publisher's bundle id) and the wallet's token and post-code secrets. Such
//! a string of 65 bytes opening with `0x2f` has a node's digest, so none of
//! these digests may be taken where a proof or a signature expects a
//! protocol hash.

use sparse_merkle_tree::{H256, traits::Hasher};

/// A 32-byte hash digest.
pub type Digest = [u8; 32];

/// The all-zero digest, used as the root of an empty accumulator.
pub const ZERO_DIGEST: Digest = [0u8; 32];

/// The domain tag in lane 16 of block 0; morps-hash's `APPLICATION`.
const TAG: u8 = 0x14;

/// SHA3-256's rate in bytes (1088 bits). The capacity is 512 bits.
const RATE: usize = 136;

/// Payload bytes of a rate block: lanes 0–15. Lane 16 is the side channel.
const PAYLOAD: usize = 128;

/// Hash an arbitrary byte string: the one hash, of the payload
/// `len(data) as u64 LE ‖ data` (see the module docs).
pub fn hash_bytes(data: &[u8]) -> Digest {
    let mut lanes = [0u64; 25];
    let (mut rest, mut head) = (data, 8);
    loop {
        let mut block = [0u8; RATE];
        if head == 8 {
            block[..8].copy_from_slice(&(data.len() as u64).to_le_bytes());
            block[PAYLOAD] = TAG;
        }
        let (chunk, tail) = rest.split_at(rest.len().min(PAYLOAD - head));
        block[head..head + chunk.len()].copy_from_slice(chunk);
        if tail.is_empty() {
            // FIPS 202's close: after the tag in a one-block message,
            // after the payload's last byte otherwise.
            let end = if head == 8 { PAYLOAD + 1 } else { chunk.len() };
            block[end] ^= 0x06;
            block[RATE - 1] ^= 0x80;
        }
        for (lane, bytes) in lanes.iter_mut().zip(block.as_chunks::<8>().0) {
            *lane ^= u64::from_le_bytes(*bytes);
        }
        keccak::f1600(&mut lanes);
        if tail.is_empty() {
            break;
        }
        (rest, head) = (tail, 0);
    }
    let mut out = [0u8; 32];
    for (bytes, lane) in out.as_chunks_mut::<8>().0.iter_mut().zip(&lanes) {
        *bytes = lane.to_le_bytes();
    }
    out
}

/// Hash two digests into one (the arity-2 MMR node merge): [`hash_bytes`]
/// of `0x2f ‖ left ‖ right`.
pub fn hash_pair(left: &Digest, right: &Digest) -> Digest {
    let mut node = [crate::resource::id::tag::NODE; 65];
    node[1..33].copy_from_slice(left);
    node[33..].copy_from_slice(right);
    hash_bytes(&node)
}

/// Adapter implementing the [`sparse_merkle_tree`] byte-sink [`Hasher`] on
/// top of [`hash_bytes`]: every digest the tree asks for is
///
/// ```text
/// H(0x28 ‖ the bytes the tree wrote)
/// ```
///
/// under the tag [`SMT_NODE`](crate::resource::id::tag::SMT_NODE), so no
/// node of the tree, whatever the tree writes, is also another protocol
/// hash. **Consensus format.**
pub struct KeccakSmtHasher {
    buf: Vec<u8>,
}

impl Default for KeccakSmtHasher {
    fn default() -> Self {
        Self {
            buf: vec![crate::resource::id::tag::SMT_NODE],
        }
    }
}

impl Hasher for KeccakSmtHasher {
    fn write_h256(&mut self, h: &H256) {
        self.buf.extend_from_slice(h.as_slice());
    }

    fn write_byte(&mut self, b: u8) {
        self.buf.push(b);
    }

    fn finish(self) -> H256 {
        hash_bytes(&self.buf).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_bytes_is_deterministic_and_length_separated() {
        let a = hash_bytes(b"nullifier");
        assert_eq!(a, hash_bytes(b"nullifier"));
        assert_ne!(a, hash_bytes(b"nullifier\0"));
        // Same content, different length prefix.
        assert_ne!(hash_bytes(&[0u8; 31]), hash_bytes(&[0u8; 62]));
        // The empty string is a legal input with a distinct digest.
        assert_ne!(hash_bytes(b""), hash_bytes(&[0u8; 1]));
    }

    #[test]
    fn hash_pair_is_domain_separated_from_hash_bytes() {
        let l = hash_bytes(b"left");
        let r = hash_bytes(b"right");
        let node = hash_pair(&l, &r);

        // A node merge opens with its own tag, so it can never be passed
        // off as a hash of the concatenated operands.
        let mut concat = Vec::new();
        concat.extend_from_slice(&l);
        concat.extend_from_slice(&r);
        assert_ne!(node, hash_bytes(&concat));
        // And ordering matters.
        assert_ne!(node, hash_pair(&r, &l));
    }

    #[test]
    fn hash_bytes_handles_long_inputs() {
        let long = vec![0xabu8; 4096];
        let a = hash_bytes(&long);
        assert_eq!(a, hash_bytes(&long));
        let mut tweaked = long.clone();
        tweaked[400] ^= 1;
        assert_ne!(a, hash_bytes(&tweaked));
    }

    /// Pin the format against digests computed by the MORPS reference
    /// (`python/morpsa/sponge.py`, `fresh_hash(0x14, len ‖ data)`): these
    /// are consensus preimages, so an accidental change to the tag, the
    /// framing or the padding must fail here. The 120-byte input fills one
    /// block's payload exactly, and the 248-byte one two.
    #[test]
    fn matches_morps_hash_vectors() {
        let kat = |digest: Digest, expected_hex: &str| {
            assert_eq!(hex::encode(digest), expected_hex);
        };
        kat(
            hash_bytes(b""),
            "7503f2cfe87870f46d636bdbb72f31590e32aa8ac8d570afc076169b99e92dfa",
        );
        kat(
            hash_bytes(b"abc"),
            "b4fe9697495440b1fb987b1f830f97f3d8de83bf192a839c51c119c8e09325ac",
        );
        kat(
            hash_bytes(&[0xab; 119]),
            "28a24255171e491c30b846725474ece5e5d2a46392e0fd228b482401e78f5b12",
        );
        kat(
            hash_bytes(&[0xab; 120]),
            "8d2ad9231bd7f21001ee885e5a544e8369cbffd90f2e8d145328f1b351ebbfdc",
        );
        kat(
            hash_bytes(&[0xab; 121]),
            "83fc4199dab9ab0c558aa27d6c6612dac5988b27112ef44ea6772f1cc82807a5",
        );
        kat(
            hash_bytes(&[0xab; 248]),
            "ee9ea8ddddac51df94a48ee8463d65abf4a0307c317d419714ed741220561ad3",
        );
        kat(
            hash_bytes(&[0xab; 4096]),
            "3d6322729f43c7f9eb63829a3bdbc977341dc5721ef80852210034e896f5d5bb",
        );
        kat(
            hash_pair(&[7u8; 32], &[9u8; 32]),
            "6f5f4f3acd9c8557ccdb01e5472a786f68402de88d2f19a416ea792b1b6a7d13",
        );
    }

    /// The SMT's digests are tagged apart from every other preimage. A base
    /// node hashes a height byte and two digests, 65 bytes, which is also
    /// the shape of a sigil's signing message (`0x06 ‖ cm ‖ anchor`): at
    /// height 6 the two would be one hash without the tag.
    #[test]
    fn smt_hasher_tags_its_digests() {
        use crate::resource::id::tag;
        let (a, b) = (hash_bytes(b"a"), hash_bytes(b"b"));
        let mut hasher = KeccakSmtHasher::default();
        hasher.write_byte(tag::SIGIL_MESSAGE);
        hasher.write_h256(&a.into());
        hasher.write_h256(&b.into());
        let digest: Digest = hasher.finish().into();

        let mut untagged = vec![tag::SIGIL_MESSAGE];
        untagged.extend_from_slice(&a);
        untagged.extend_from_slice(&b);
        assert_ne!(digest, hash_bytes(&untagged));

        let mut expected = vec![tag::SMT_NODE];
        expected.extend_from_slice(&untagged);
        assert_eq!(digest, hash_bytes(&expected));
    }
}
