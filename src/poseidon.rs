//! Poseidon hashing over BN254, used by the accumulators.
//!
//! This is a *placeholder* hash choice: the demo needs a circuit-friendly
//! hash and Poseidon (circom parameters, via [`light_poseidon`]) is the
//! obvious stand-in until the proof system pins down the real one. Everything
//! downstream only sees 32-byte digests, so swapping the hash later is
//! localised to this module.
//!
//! # Byte inputs vs. field elements
//!
//! Poseidon permutes BN254 scalar field elements (~254 bits), not bytes.
//! Arbitrary byte strings are absorbed by:
//!
//! 1. prepending the input length (in bytes) as a field element, which
//!    domain-separates inputs of different lengths from each other and from
//!    the fixed-arity node hashes, then
//! 2. splitting the bytes into 31-byte little-endian limbs, each of which is
//!    guaranteed to be smaller than the field modulus.
//!
//! Digests are the canonical little-endian serialisation of a field element
//! and therefore always round-trip back into the field.

use ark_bn254::Fr;
use ark_ff::{BigInteger, PrimeField};
use light_poseidon::{Poseidon, PoseidonHasher};
use sparse_merkle_tree::{H256, traits::Hasher};

/// A 32-byte hash digest (a canonical little-endian BN254 scalar).
pub type Digest = [u8; 32];

/// The all-zero digest, used as the root of an empty accumulator.
pub const ZERO_DIGEST: Digest = [0u8; 32];

/// Largest number of inputs supported by a single circom-parameter Poseidon
/// instance in [`light_poseidon`] (width 13 → 12 inputs).
const MAX_INPUTS: usize = 12;

/// Bytes per absorbed limb; 31 bytes (248 bits) is always below the ~254-bit
/// BN254 modulus, so limbs can never overflow the field.
const LIMB_BYTES: usize = 31;

/// Hash field elements with a single Poseidon instance of matching arity.
///
/// Inputs longer than [`MAX_INPUTS`] are folded sequentially: the running
/// digest is carried as the first input of the next permutation.
fn hash_felts(inputs: &[Fr]) -> Fr {
    assert!(!inputs.is_empty(), "poseidon: empty input");
    if inputs.len() <= MAX_INPUTS {
        let mut poseidon = Poseidon::<Fr>::new_circom(inputs.len()).expect("supported arity");
        return poseidon.hash(inputs).expect("inputs are field elements");
    }
    let (head, rest) = inputs.split_at(MAX_INPUTS);
    let mut acc = hash_felts(head);
    for chunk in rest.chunks(MAX_INPUTS - 1) {
        let mut round = Vec::with_capacity(1 + chunk.len());
        round.push(acc);
        round.extend_from_slice(chunk);
        acc = hash_felts(&round);
    }
    acc
}

/// Serialise a field element into its canonical 32-byte digest.
fn fr_to_digest(f: &Fr) -> Digest {
    let bytes = f.into_bigint().to_bytes_le();
    let mut digest = ZERO_DIGEST;
    digest[..bytes.len()].copy_from_slice(&bytes);
    digest
}

/// Interpret a digest as a field element (reducing mod order; canonical
/// digests produced by this module always round-trip).
fn digest_to_fr(d: &Digest) -> Fr {
    Fr::from_le_bytes_mod_order(d)
}

/// Hash an arbitrary byte string (length-prefixed, 31-byte limbs).
pub fn hash_bytes(data: &[u8]) -> Digest {
    let mut inputs = Vec::with_capacity(1 + data.len().div_ceil(LIMB_BYTES));
    inputs.push(Fr::from(data.len() as u64));
    inputs.extend(data.chunks(LIMB_BYTES).map(Fr::from_le_bytes_mod_order));
    fr_to_digest(&hash_felts(&inputs))
}

/// Hash two digests into one (fixed arity 2, e.g. an MMR node merge).
pub fn hash_pair(left: &Digest, right: &Digest) -> Digest {
    fr_to_digest(&hash_felts(&[digest_to_fr(left), digest_to_fr(right)]))
}

/// Adapter implementing the [`sparse_merkle_tree`] byte-sink [`Hasher`] on
/// top of [`hash_bytes`].
#[derive(Default)]
pub struct PoseidonSmtHasher {
    buf: Vec<u8>,
}

impl Hasher for PoseidonSmtHasher {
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
        // Same limb content, different length prefix.
        assert_ne!(hash_bytes(&[0u8; 31]), hash_bytes(&[0u8; 62]));
    }

    #[test]
    fn hash_pair_differs_from_hash_bytes_of_concatenation() {
        let l = hash_bytes(b"left");
        let r = hash_bytes(b"right");
        let node = hash_pair(&l, &r);
        let mut concat = Vec::new();
        concat.extend_from_slice(&l);
        concat.extend_from_slice(&r);
        // Different absorption (arity-2 vs length-prefixed limbs) must not
        // collide.
        assert_ne!(node, hash_bytes(&concat));
        // And ordering matters.
        assert_ne!(node, hash_pair(&r, &l));
    }

    #[test]
    fn digests_round_trip_through_the_field() {
        let d = hash_bytes(b"round trip");
        assert_eq!(fr_to_digest(&digest_to_fr(&d)), d);
    }

    #[test]
    fn long_inputs_fold() {
        // 13 limbs > MAX_INPUTS forces the sequential fold path.
        let long = vec![0xabu8; 13 * LIMB_BYTES];
        let a = hash_bytes(&long);
        assert_eq!(a, hash_bytes(&long));
        let mut tweaked = long.clone();
        tweaked[400] ^= 1;
        assert_ne!(a, hash_bytes(&tweaked));
    }

    #[test]
    fn smt_hasher_matches_hash_bytes() {
        let mut hasher = PoseidonSmtHasher::default();
        hasher.write_byte(1);
        hasher.write_h256(&hash_bytes(b"x").into());
        let mut expected = vec![1u8];
        expected.extend_from_slice(&hash_bytes(b"x"));
        assert_eq!(hasher.finish(), hash_bytes(&expected).into());
    }
}
