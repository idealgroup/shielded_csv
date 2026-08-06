//! SHA-256 hashing, used by the accumulators and every commitment.
//!
//! Everything downstream only ever sees 32-byte digests, so the hash choice is
//! localised to this module. SHA-256 comes from `bitcoin::hashes` — already in
//! the dependency graph for the DA layer — so the crate has exactly one hash
//! function and no extra dependency.
//!
//! # Domain separation
//!
//! Two absorptions live here, and they must never collide: a verifier that
//! recomputes a leaf must not be able to pass off a node merge as a byte-string
//! hash or vice versa. Each is therefore prefixed with a distinct one-byte tag:
//!
//! - [`hash_bytes`] — `SHA256(0x00 ‖ len(data) as u64 LE ‖ data)`, for arbitrary
//!   byte strings. The length prefix keeps concatenations unambiguous even
//!   between callers that build variable-width preimages.
//! - [`hash_pair`] — `SHA256(0x01 ‖ left ‖ right)`, the fixed arity-2 merge the
//!   MMR uses for internal nodes.
//!
//! Both tags and both layouts are consensus format: every node must compute the
//! same digest for the same input.
//!
//! # Note on circuit cost
//!
//! SHA-256 is *not* SNARK-friendly — a compression function is tens of
//! thousands of constraints, against a few hundred for an algebraic hash like
//! Poseidon. This crate's PCD circuits are stubs (see the repo `CLAUDE.md`), so
//! nothing pays that cost today, but a real recursive prover would want an
//! algebraic hash here instead. Swapping it back is confined to this module.

use bitcoin::hashes::{Hash, HashEngine, sha256};
use sparse_merkle_tree::{H256, traits::Hasher};

/// A 32-byte hash digest.
pub type Digest = [u8; 32];

/// The all-zero digest, used as the root of an empty accumulator.
pub const ZERO_DIGEST: Digest = [0u8; 32];

/// Domain tag for variable-length byte-string absorption ([`hash_bytes`]).
const TAG_BYTES: u8 = 0x00;

/// Domain tag for the fixed arity-2 node merge ([`hash_pair`]).
const TAG_PAIR: u8 = 0x01;

/// Hash an arbitrary byte string (tagged and length-prefixed).
pub fn hash_bytes(data: &[u8]) -> Digest {
    let mut engine = sha256::Hash::engine();
    engine.input(&[TAG_BYTES]);
    engine.input(&(data.len() as u64).to_le_bytes());
    engine.input(data);
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// Hash two digests into one (the arity-2 MMR node merge).
pub fn hash_pair(left: &Digest, right: &Digest) -> Digest {
    let mut engine = sha256::Hash::engine();
    engine.input(&[TAG_PAIR]);
    engine.input(left);
    engine.input(right);
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// Adapter implementing the [`sparse_merkle_tree`] byte-sink [`Hasher`] on
/// top of [`hash_bytes`].
#[derive(Default)]
pub struct Sha256SmtHasher {
    buf: Vec<u8>,
}

impl Hasher for Sha256SmtHasher {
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

    #[test]
    fn matches_the_raw_sha256_of_the_tagged_preimage() {
        // Pin the wire format: these are consensus preimages, so an accidental
        // change to the tag or the length encoding must fail here.
        let mut preimage = vec![TAG_BYTES];
        preimage.extend_from_slice(&3u64.to_le_bytes());
        preimage.extend_from_slice(b"abc");
        assert_eq!(
            hash_bytes(b"abc"),
            sha256::Hash::hash(&preimage).to_byte_array()
        );

        let (l, r) = ([7u8; 32], [9u8; 32]);
        let mut preimage = vec![TAG_PAIR];
        preimage.extend_from_slice(&l);
        preimage.extend_from_slice(&r);
        assert_eq!(
            hash_pair(&l, &r),
            sha256::Hash::hash(&preimage).to_byte_array()
        );
    }

    #[test]
    fn smt_hasher_matches_hash_bytes() {
        let mut hasher = Sha256SmtHasher::default();
        hasher.write_byte(1);
        hasher.write_h256(&hash_bytes(b"x").into());
        let mut expected = vec![1u8];
        expected.extend_from_slice(&hash_bytes(b"x"));
        assert_eq!(hasher.finish(), hash_bytes(&expected).into());
    }
}
