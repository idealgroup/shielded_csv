//! Keccak hashing, used by the accumulators and every commitment.
//!
//! Everything downstream only ever sees 32-byte digests, so the hash choice is
//! localised to this module. The construction is the MORPS proof system's
//! `morps-hash`, replicated bit-for-bit: an **overwrite-mode duplex sponge**
//! over `Keccak-f[1600]` — state 200 bytes held as 25 little-endian `u64`
//! lanes, rate 136 bytes (1088 bits), capacity 512 bits — with **no
//! `pad10*1`**. A raw duplex is collision-safe only across fixed-length or
//! length-framed inputs, so every absorption here carries a domain tag, and
//! the variable-length one an absorbed length as well. Matching MORPS exactly
//! is the point: its GKR prover arithmetizes this one primitive, so every
//! digest produced here is a statement that prover can prove without a new
//! domain registry entry.
//!
//! # Domain separation
//!
//! Two absorptions live here, and they must never collide: a verifier that
//! recomputes a leaf must not be able to pass off a node merge as a byte-string
//! hash or vice versa. Each opens a fresh sponge whose first absorbed byte is
//! a distinct tag from the MORPS domain registry:
//!
//! - [`hash_bytes`] — `H(0x10 ‖ len(data) as u64 LE ‖ data)`, for arbitrary
//!   byte strings; bit-identical to morps-hash's `hash_leaf`. The length
//!   prefix keeps concatenations unambiguous even between callers that build
//!   variable-width preimages.
//! - [`hash_pair`] — `H(0x11 ‖ left ‖ right)`, the fixed arity-2 merge the
//!   MMR uses for internal nodes; bit-identical to morps-hash's `hash_node`.
//!
//! Both tags and both layouts are consensus format: every node must compute the
//! same digest for the same input.
//!
//! Those two tags separate a byte string from a node merge. What separates
//! one byte string from another is a second tag, the first byte of the
//! string itself: every protocol preimage passed to [`hash_bytes`] opens
//! with its own value from [`crate::resource::id::tag`].

use sparse_merkle_tree::{H256, traits::Hasher};

/// A 32-byte hash digest.
pub type Digest = [u8; 32];

/// The all-zero digest, used as the root of an empty accumulator.
pub const ZERO_DIGEST: Digest = [0u8; 32];

/// Domain tag for variable-length byte-string absorption ([`hash_bytes`]);
/// morps-hash's `MERKLE_LEAF`.
const TAG_BYTES: u8 = 0x10;

/// Domain tag for the fixed arity-2 node merge ([`hash_pair`]);
/// morps-hash's `MERKLE_NODE`.
const TAG_PAIR: u8 = 0x11;

/// Sponge width in bytes (`Keccak-f[1600]`).
const WIDTH: usize = 200;

/// Duplex rate in bytes (1088 bits). Capacity is `WIDTH - RATE` = 512 bits,
/// never touched by input — which is what carries security.
const RATE: usize = 136;

/// The overwrite-mode duplex sponge, operation-for-operation the sponge of
/// morps-hash (itself spongefish's `Keccak` duplex): `absorb` **overwrites**
/// rate positions rather than XOR-ing them, permuting when the rate fills;
/// `squeeze` reads them, permuting when they are exhausted.
struct Sponge {
    state: [u8; WIDTH],
    absorb_pos: usize,
    squeeze_pos: usize,
}

impl Sponge {
    fn new() -> Self {
        Self {
            state: [0u8; WIDTH],
            absorb_pos: 0,
            squeeze_pos: RATE,
        }
    }

    /// `Keccak-f[1600]` on the byte state, read and written as little-endian
    /// lanes (the lane encoding Keccak defines).
    fn permute(&mut self) {
        let mut lanes = [0u64; 25];
        let (bytes, _) = self.state.as_chunks::<8>();
        for (lane, chunk) in lanes.iter_mut().zip(bytes) {
            *lane = u64::from_le_bytes(*chunk);
        }
        keccak::f1600(&mut lanes);
        let (bytes, _) = self.state.as_chunks_mut::<8>();
        for (lane, chunk) in lanes.iter().zip(bytes) {
            *chunk = lane.to_le_bytes();
        }
    }

    fn absorb(&mut self, mut input: &[u8]) {
        self.squeeze_pos = RATE;
        while !input.is_empty() {
            if self.absorb_pos == RATE {
                self.permute();
                self.absorb_pos = 0;
            } else {
                let n = input.len().min(RATE - self.absorb_pos);
                let (chunk, rest) = input.split_at(n);
                self.state[self.absorb_pos..self.absorb_pos + n].copy_from_slice(chunk);
                self.absorb_pos += n;
                input = rest;
            }
        }
    }

    fn squeeze(&mut self, mut output: &mut [u8]) {
        if output.is_empty() {
            return;
        }
        self.absorb_pos = 0;
        while !output.is_empty() {
            if self.squeeze_pos == RATE {
                self.squeeze_pos = 0;
                self.permute();
            }
            let n = output.len().min(RATE - self.squeeze_pos);
            let (chunk, rest) = output.split_at_mut(n);
            chunk.copy_from_slice(&self.state[self.squeeze_pos..self.squeeze_pos + n]);
            self.squeeze_pos += n;
            output = rest;
        }
    }
}

/// Squeeze a digest out of a fresh sponge that has absorbed `f`'s writes.
#[inline]
fn digest_of(f: impl FnOnce(&mut Sponge)) -> Digest {
    let mut sponge = Sponge::new();
    f(&mut sponge);
    let mut out = [0u8; 32];
    sponge.squeeze(&mut out);
    out
}

/// Hash an arbitrary byte string (tagged and length-prefixed).
pub fn hash_bytes(data: &[u8]) -> Digest {
    digest_of(|s| {
        s.absorb(&[TAG_BYTES]);
        s.absorb(&(data.len() as u64).to_le_bytes());
        s.absorb(data);
    })
}

/// Hash two digests into one (the arity-2 MMR node merge).
pub fn hash_pair(left: &Digest, right: &Digest) -> Digest {
    digest_of(|s| {
        s.absorb(&[TAG_PAIR]);
        s.absorb(left);
        s.absorb(right);
    })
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

        // The two absorptions are tagged apart, so a node merge can never be
        // passed off as a hash of the concatenated operands.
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

    /// Pin the wire format against digests computed by morps-hash itself
    /// (`hash_leaf` / `hash_node`): these are consensus preimages, and the
    /// bit-compatibility with MORPS is load-bearing, so an accidental change
    /// to the tags, the framing, or the sponge must fail here. The 127- and
    /// 128-byte inputs straddle the rate boundary (tag + length frame + 127
    /// bytes = exactly one 136-byte block).
    #[test]
    fn matches_morps_hash_vectors() {
        let kat = |digest: Digest, expected_hex: &str| {
            assert_eq!(hex::encode(digest), expected_hex);
        };
        kat(
            hash_bytes(b""),
            "6d5f5c9265ca2d3c50dd803e89e7b62ae123c6e56af64444d73d2940fae93886",
        );
        kat(
            hash_bytes(b"abc"),
            "d2f388d2061b738806ab6de2e00524a829d9479cc069a1633c776465697f45d3",
        );
        kat(
            hash_bytes(&[0xab; 127]),
            "d738ec95491ec86d02a10dbe97235d6c1d8cdb295e357417a4a43e623f8e9f41",
        );
        kat(
            hash_bytes(&[0xab; 128]),
            "fb72dea76121522a7ecf1f8130e7ea4e88ff3b91752560d3abb25ff7445f2f72",
        );
        kat(
            hash_bytes(&[0xab; 4096]),
            "16a4ac5dee81ab5c5435c0e52855d3680e326b1db4d76757b743daaa0c7ba9fb",
        );
        kat(
            hash_pair(&[7u8; 32], &[9u8; 32]),
            "de7f3fe99f9f2aa28903b74e2b55a18cd593d81c7ee5968e523754eeacef5856",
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
