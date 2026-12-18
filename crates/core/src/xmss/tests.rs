use std::collections::BTreeMap;

use super::*;

/// The tests' height: 16 leaves in 4 bottom subtrees of 4.
const H: usize = 4;
type Signature = ServiceSignature<H>;

/// A store in memory, with a switch that makes it forget its records.
#[derive(Default)]
struct Memory {
    next: u64,
    /// Each reserved leaf's slot and message.
    reserved: BTreeMap<u32, (Digest, Digest)>,
    forgets: bool,
}

impl Memory {
    fn at(next: u64) -> Self {
        Self {
            next,
            ..Self::default()
        }
    }
}

impl LeafStore for Memory {
    type Error = ();
    fn next(&self) -> u64 {
        self.next
    }
    fn reserve(&mut self, leaf: u32, slot: &Digest, message: &Digest) -> Result<(), ()> {
        if !self.forgets {
            self.reserved.insert(leaf, (*slot, *message));
            self.next = u64::from(leaf) + 1;
        }
        Ok(())
    }
    fn reserved(&self, leaf: u32) -> Option<Digest> {
        self.reserved.get(&leaf).map(|(_, message)| *message)
    }
    fn leaf_in(&self, slot: &Digest) -> Option<u32> {
        self.reserved
            .iter()
            .find_map(|(leaf, (held, _))| (held == slot).then_some(*leaf))
    }
}

fn signer(active: Range<u64>, store: Memory) -> ServiceSigner<H, Memory> {
    let key = ServiceSecretKey::generate(&[7; 32], active.clone()).unwrap();
    ServiceSigner::new(key, active, store).unwrap()
}

/// Refused as bytes or as a signature.
fn refused(key: &ServicePublicKey, message: &Digest, bytes: &[u8]) -> bool {
    !Signature::from_bytes(bytes).is_ok_and(|signature| verify(key, message, &signature))
}

#[test]
fn signs_and_verifies_with_the_pinned_layout() {
    let mut signer = signer(0..16, Memory::default());
    let key = signer.public_key();
    let signature = signer.sign(&[1; 32], &[1; 32]).unwrap();
    assert!(verify(&key, &[1; 32], &signature));
    assert!(!verify(&key, &[2; 32], &signature));

    let bytes = signature.to_bytes();
    assert_eq!(bytes.len(), 4 + 21 + 20 * 31 + H * 31);
    assert_eq!(bytes[..4], 0u32.to_le_bytes());
    assert_eq!(bytes[4..25], signature.randomizer);
    assert_eq!(bytes[25..56], signature.chains[0]);
    assert_eq!(bytes[bytes.len() - 31..], signature.siblings[H - 1]);
    assert_eq!(Signature::from_bytes(&bytes), Ok(signature));

    assert_eq!(ServiceSignature::<GLASS_HEIGHT>::LEN, 1637);
    assert_eq!(PUBLIC_KEY_LEN, 49);
    assert_eq!(ServicePublicKey::from_bytes(&key.to_bytes()), Ok(key));
}

#[test]
fn every_field_is_bound() {
    let mut signer = signer(0..16, Memory::at(6));
    let key = signer.public_key();
    let bytes = signer.sign(&[1; 32], &[1; 32]).unwrap().to_bytes();
    // The index, the randomizer, each chain value and each sibling.
    let fields = [0, 4]
        .into_iter()
        .chain((0..20).map(|i| 25 + 31 * i))
        .chain((0..H).map(|i| 25 + 31 * (20 + i) + 30));
    for at in fields {
        let mut tampered = bytes.clone();
        tampered[at] ^= 1;
        assert!(refused(&key, &[1; 32], &tampered), "byte {at}");
    }
    let other = ServiceSecretKey::<H>::generate(&[8; 32], 0..16)
        .unwrap()
        .public_key();
    assert!(refused(&other, &[1; 32], &bytes));
}

#[test]
fn wrong_lengths_and_leaves_are_refused() {
    let mut signer = signer(0..16, Memory::default());
    let bytes = signer.sign(&[1; 32], &[1; 32]).unwrap().to_bytes();
    let length = |found| {
        Err(DecodeError::Length {
            expected: Signature::LEN,
            found,
        })
    };
    assert_eq!(
        Signature::from_bytes(&bytes[..bytes.len() - 1]),
        length(bytes.len() - 1)
    );
    assert_eq!(
        Signature::from_bytes(&[&bytes[..], &[0]].concat()),
        length(bytes.len() + 1)
    );
    // Another height's signature is another length.
    assert!(matches!(
        ServiceSignature::<6>::from_bytes(&bytes),
        Err(DecodeError::Length { .. })
    ));
    let mut past = bytes.clone();
    past[..4].copy_from_slice(&16u32.to_le_bytes());
    assert_eq!(Signature::from_bytes(&past), Err(DecodeError::Leaf));
    let key = signer.public_key().to_bytes();
    assert!(ServicePublicKey::from_bytes(&key[..48]).is_err());
    assert!(ServicePublicKey::from_bytes(&[&key[..], &[0]].concat()).is_err());
}

#[test]
fn the_last_leaf_signs_then_the_range_is_exhausted() {
    let mut signer = signer(0..16, Memory::at(15));
    let signature = signer.sign(&[1; 32], &[1; 32]).unwrap();
    assert_eq!(signature.leaf(), 15);
    assert!(verify(&signer.public_key(), &[1; 32], &signature));
    assert_eq!(signer.store().next(), 16);
    assert_eq!(signer.sign(&[2; 32], &[2; 32]), Err(SignError::Exhausted));
}

#[test]
fn a_leaf_signs_only_its_reserved_message() {
    let mut signer = signer(0..16, Memory::default());
    let first = signer.sign(&[1; 32], &[1; 32]).unwrap();
    let second = signer.sign(&[2; 32], &[1; 32]).unwrap();
    assert_eq!((first.leaf(), second.leaf()), (0, 1));
    // A retry at the reserved leaf is the same bytes.
    assert_eq!(signer.resume(0, &[1; 32]), Ok(first));
    assert_eq!(signer.resume(0, &[2; 32]), Err(SignError::NotReserved));
    assert_eq!(signer.resume(2, &[1; 32]), Err(SignError::NotReserved));
    // A store that does not record its reservations gets no signature.
    let mut forgetful = self::signer(
        0..16,
        Memory {
            forgets: true,
            ..Memory::default()
        },
    );
    assert_eq!(
        forgetful.sign(&[1; 32], &[1; 32]),
        Err(SignError::NotReserved)
    );
}

#[test]
fn a_partial_key_signs_only_its_active_range() {
    let key = ServiceSecretKey::<H>::generate(&[7; 32], 4..12).unwrap();
    assert_eq!(key.active(), 4..12);
    let public = key.public_key();
    let mut signer = ServiceSigner::new(key, 4..12, Memory::at(4)).unwrap();
    for byte in 1..=8 {
        let signature = signer.sign(&[byte; 32], &[byte; 32]).unwrap();
        assert!(verify(&public, &[byte; 32], &signature));
    }
    assert_eq!(signer.sign(&[9; 32], &[9; 32]), Err(SignError::Exhausted));

    let key = || ServiceSecretKey::<H>::generate(&[7; 32], 4..12).unwrap();
    assert!(ServiceSigner::new(key(), 0..4, Memory::default()).is_err());
    assert!(ServiceSigner::new(key(), 8..16, Memory::default()).is_err());
    let mut below = ServiceSigner::new(key(), 8..12, Memory::at(4)).unwrap();
    assert_eq!(below.sign(&[1; 32], &[1; 32]), Err(SignError::Exhausted));
    for active in [0..0, 0..3, 2..8, 0..20] {
        assert_eq!(
            ServiceSecretKey::<H>::generate(&[7; 32], active).err(),
            Some(KeyError::Range)
        );
    }
}

#[test]
fn disjoint_ranges_share_one_key() {
    let full = ServiceSecretKey::<H>::generate(&[7; 32], 0..16).unwrap();
    let public = full.public_key();
    let bytes = full.to_bytes();
    let mut low = ServiceSigner::new(full, 0..8, Memory::at(0)).unwrap();
    let high_key = ServiceSecretKey::<H>::from_bytes(&bytes).unwrap();
    assert_eq!(high_key.public_key(), public);
    let mut high = ServiceSigner::new(high_key, 8..16, Memory::at(8)).unwrap();
    let (a, b) = (
        low.sign(&[1; 32], &[1; 32]).unwrap(),
        high.sign(&[1; 32], &[1; 32]).unwrap(),
    );
    assert_eq!((a.leaf(), b.leaf()), (0, 8));
    assert!(verify(&public, &[1; 32], &a) && verify(&public, &[1; 32], &b));
    assert_eq!(
        ServiceSecretKey::<H>::from_bytes(&bytes[..bytes.len() - 1]).err(),
        Some(KeyError::Encoding)
    );
}

/// leanSig's own signer at these sizes and height 4 (`leansig-h4.txt`: its
/// `bottom_tree_from_prf_key`, `new_top_tree` and `sign` at revision
/// `3fec7a64`, PRF key `[1; 32]`, parameter `[2; 18]`, leaf 5, message
/// `[3; 32]`): the same key and the same signature bytes.
#[test]
fn matches_leansig() {
    let vector = include_str!("leansig-h4.txt");
    let field = |name: &str| {
        let line = vector
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap();
        hex::decode(line.trim()).unwrap()
    };
    let key = ServiceSecretKey::<H>::with_parts([1; 32], [2; 18], 0..16).unwrap();
    assert_eq!(key.public_key().to_bytes()[..], field("PK ")[..]);
    let signature = key.sign_at(5, &[3; 32]);
    assert_eq!(signature.to_bytes(), field("SIG "));
}

/// #318's height-32 primitive vectors at leaves 0, 2^31, 2^32 − 1 and
/// 42, with their keys' service IDs. Each historical message digest is
/// an opaque input to this verifier.
#[test]
fn verifies_the_upstream_vectors() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../docs/spec/leanxmss-primitive-vectors.json"
    ))
    .unwrap();
    let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
    let digest = |value: &serde_json::Value| -> Digest { bytes(value).try_into().unwrap() };
    let key = |role: &str| {
        let entry = &vectors["service_keys"][role];
        let key = ServicePublicKey::from_bytes(&bytes(&entry["public_key"])).unwrap();
        assert_eq!(key.service_id(), digest(&entry["service_id"]), "{role}");
        key
    };
    let (validator, bridge) = (key("validator"), key("bridge_ack"));
    let cases = [
        (
            validator,
            bridge,
            "/validator_sequencing/root_attestation",
            0,
        ),
        (
            validator,
            bridge,
            "/validator_sequencing/carried_block",
            1 << 31,
        ),
        (validator, bridge, "/validator_sequencing/receipt", u32::MAX),
        (key("l1_bundle"), validator, "/l1_bundle", 1 << 31),
        (key("l1_receipt"), validator, "/l1_receipt", u32::MAX),
        (bridge, validator, "/bridge_ack", 42),
    ];
    for (key, other, path, leaf) in cases {
        let case = vectors.pointer(path).unwrap();
        let message = digest(&case["message_digest"]);
        let encoded = bytes(&case["signature"]);
        let signature = ServiceSignature::<GLASS_HEIGHT>::from_bytes(&encoded).unwrap();
        assert_eq!(signature.leaf(), leaf);
        assert_eq!(signature.to_bytes(), encoded);
        assert!(verify(&key, &message, &signature), "{path}");
        assert!(!verify(&other, &message, &signature), "{path}");
        let mut tampered = encoded.clone();
        *tampered.last_mut().unwrap() ^= 1;
        let tampered = ServiceSignature::<GLASS_HEIGHT>::from_bytes(&tampered).unwrap();
        assert!(!verify(&key, &message, &tampered), "{path}");
    }
}

/// A statement signed again in its slot takes no new leaf and is the same
/// bytes; another message in a held slot is refused.
#[test]
fn a_slot_holds_one_message_signed_at_one_leaf() {
    let mut signer = signer(0..16, Memory::default());
    let first = signer.sign(&[7; 32], &[1; 32]).unwrap();
    assert_eq!(signer.sign(&[7; 32], &[1; 32]), Ok(first.clone()));
    assert_eq!(signer.sign(&[7; 32], &[2; 32]), Err(SignError::Taken));
    assert_eq!(signer.sign(&[8; 32], &[2; 32]).unwrap().leaf(), 1);
    assert_eq!((first.leaf(), signer.store().next()), (0, 2));
}

/// A shared handle on a key signs as the key does; a sparse test key round-trips its encoding.
#[test]
fn a_shared_key_signs_as_the_key_and_a_sparse_key_round_trips() {
    let key = ServiceSecretKey::<H>::generate(&[7; 32], 0..16).unwrap();
    let shared = key.share();
    assert_eq!(shared.to_bytes(), key.to_bytes());
    let mut low = ServiceSigner::new(key, 0..8, Memory::at(0)).unwrap();
    let mut high = ServiceSigner::new(shared, 8..16, Memory::at(8)).unwrap();
    for _ in 0..2 {
        let (a, b) = (
            low.sign(&[1; 32], &[1; 32]).unwrap(),
            high.sign(&[1; 32], &[1; 32]).unwrap(),
        );
        assert!(
            verify(&low.public_key(), &[1; 32], &b) && verify(&high.public_key(), &[1; 32], &a)
        );
    }
    let sparse = ServiceSecretKey::<H>::sparse_for_testing(9, 4..12).unwrap();
    let back = ServiceSecretKey::<H>::from_bytes(&sparse.to_bytes()).unwrap();
    assert_eq!(
        (back.public_key(), back.active()),
        (sparse.public_key(), 4..12)
    );
    assert_eq!(
        sparse.to_bytes(),
        [&[1, 9][..], &4u64.to_le_bytes(), &12u64.to_le_bytes()].concat()
    );
    assert_eq!(
        ServiceSecretKey::<H>::from_bytes(&sparse.to_bytes()[..17]).err(),
        Some(KeyError::Encoding)
    );
}

/// A sparse key is #318's vector key construction: over leaf 0 alone with
/// the validator's test byte, its root attestation at leaf 0 is the
/// vector's bytes but for the top sibling, the one subtree holding the
/// vector's other listed leaves (2^31 and 2^32 − 1). It verifies under its
/// own public key with the normal verifier.
#[test]
fn a_sparse_key_is_the_vector_construction() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../docs/spec/leanxmss-primitive-vectors.json"
    ))
    .unwrap();
    let case = &vectors["validator_sequencing"]["root_attestation"];
    let message: Digest = hex::decode(case["message_digest"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let expected = hex::decode(case["signature"].as_str().unwrap()).unwrap();
    let key = ServiceSecretKey::<GLASS_HEIGHT>::sparse_for_testing(0x60, 0..1).unwrap();
    let public = key.public_key();
    let mut signer = ServiceSigner::new(key, 0..1, Memory::default()).unwrap();
    let signature = signer.sign(&message, &message).unwrap();
    assert!(verify(&public, &message, &signature));
    let bytes = signature.to_bytes();
    assert_eq!(
        bytes[..bytes.len() - NODE],
        expected[..expected.len() - NODE]
    );
    assert_ne!(
        bytes[bytes.len() - NODE..],
        expected[expected.len() - NODE..]
    );
    assert_eq!(signer.sign(&[0; 32], &[0; 32]), Err(SignError::Exhausted));
    assert_eq!(
        ServiceSecretKey::<H>::sparse_for_testing(1, 4..20).err(),
        Some(KeyError::Range)
    );
}

/// Keys and signatures round-trip through bincode as raw bytes and through
/// JSON as hex.
#[test]
fn keys_and_signatures_serialize_as_bytes_or_hex() {
    let mut signer = signer(0..16, Memory::default());
    let (key, signature) = (
        signer.public_key(),
        signer.sign(&[1; 32], &[1; 32]).unwrap(),
    );
    let config = bincode::config::standard();
    let encoded = bincode::serde::encode_to_vec(&signature, config).unwrap();
    // A varint length (251 and a u16), then the bytes.
    assert_eq!(encoded.len(), 3 + Signature::LEN);
    let (decoded, _): (Signature, _) = bincode::serde::decode_from_slice(&encoded, config).unwrap();
    assert_eq!(decoded, signature);
    let json = serde_json::to_string(&key).unwrap();
    assert_eq!(json, format!("\"{}\"", hex::encode(key.to_bytes())));
    assert_eq!(
        serde_json::from_str::<ServicePublicKey>(&json).unwrap(),
        key
    );
    assert!(serde_json::from_str::<ServicePublicKey>("\"00\"").is_err());
}

/// The sizes meet the bounds of the parameter script #318 cites
/// (hashsig-parameters `95a80bcd`, `lower_bounds.py`: 128-bit classical,
/// 64-bit quantum) at [`MAX_HEIGHT`], and the hash and randomizer bounds,
/// which grow with the height, fail above it.
#[test]
fn sizes_meet_the_security_bounds() {
    let (classical, quantum, log5) = (128.0, 64.0, 5f64.log2());
    let bytes = |bits: f64| (bits.ceil() as usize).div_ceil(8);
    let (chunk, chains) = (8.0, (CHAINS as f64).log2());
    let hash = |height: f64| {
        let c = classical + log5 + 2.0 * chunk + height + chains;
        let q = 2.0 * (quantum + log5 + 2.0 * chunk + height + chains + 12f64.log2());
        bytes(c.max(q))
    };
    let randomizer = |height: f64| {
        let c = classical + log5 + height + 1.0;
        let q = 2.0 * (quantum + log5 + 3f64.log2()) + height;
        bytes(c.max(q))
    };
    let parameter = bytes((classical + log5 + 3.0).max(2.0 * (quantum + log5 + 2.0) + 5.0));
    let message = bytes((classical + log5 + 1.0).max(2.0 * (quantum + log5 + 1.0) + 3.0));
    let top = MAX_HEIGHT as f64;
    assert_eq!(hash(top), NODE);
    assert_eq!(randomizer(top), RANDOMIZER);
    assert_eq!(parameter, PARAMETER);
    assert_eq!(message, MESSAGE_DIGITS);
    assert!(hash(top + 2.0) > NODE);
    assert!(randomizer(top + 2.0) > RANDOMIZER);
    // Two base-256 digits hold the largest checksum, 18 · 255, and one does
    // not.
    const { assert!(MESSAGE_DIGITS * 255 < 1 << (8 * CHECKSUM_DIGITS)) };
    const { assert!(MESSAGE_DIGITS * 255 >= 1 << (8 * (CHECKSUM_DIGITS - 1))) };
}

/// The key read back from `key`'s bytes: no bottom subtree held.
fn restarted(key: &ServiceSecretKey<H>) -> ServiceSecretKey<H> {
    ServiceSecretKey::from_bytes(&key.to_bytes()).unwrap()
}

/// Three handles on one key (a validator's three duties) signing in one
/// bottom subtree at the same time build it once.
#[test]
fn three_duties_in_one_subtree_build_it_once() {
    let key = restarted(&ServiceSecretKey::generate(&[7; 32], 0..16).unwrap());
    let public = key.public_key();
    let mut signers: Vec<_> = [0..1, 1..2, 2..4]
        .into_iter()
        .map(|range| {
            ServiceSigner::new(key.share(), range.clone(), Memory::at(range.start)).unwrap()
        })
        .collect();
    std::thread::scope(|scope| {
        for signer in &mut signers {
            scope.spawn(|| {
                assert!(verify(
                    &public,
                    &[1; 32],
                    &signer.sign(&[1; 32], &[1; 32]).unwrap()
                ))
            });
        }
    });
    assert_eq!(key.builds_for_testing(), 1);
}

/// A key read back with its subtrees' bytes loaded signs in them without
/// building any, the same bytes as the key that built them.
#[test]
fn a_restart_with_the_cache_signs_without_rebuilding() {
    let key = ServiceSecretKey::generate(&[7; 32], 0..16).unwrap();
    let cache: Vec<_> = (0..4).map(|index| key.subtree(index).unwrap()).collect();
    let back = restarted(&key);
    for (index, bytes) in cache.iter().enumerate() {
        assert_eq!(back.load_subtree(bytes), Ok(index as u64));
    }
    for (range, leaf) in [(0..4, 0), (4..8, 5), (8..16, 13)] {
        let mut before = ServiceSigner::new(key.share(), range.clone(), Memory::at(leaf)).unwrap();
        let mut after = ServiceSigner::new(back.share(), range, Memory::at(leaf)).unwrap();
        assert_eq!(
            after.sign(&[2; 32], &[2; 32]).unwrap(),
            before.sign(&[2; 32], &[2; 32]).unwrap()
        );
    }
    assert_eq!(
        (key.builds_for_testing(), back.builds_for_testing()),
        (0, 0)
    );
}

/// Subtree bytes that are not the key's own subtree are refused, whatever
/// is wrong with them, and the key builds the subtree instead.
#[test]
fn a_corrupt_or_foreign_cache_is_not_trusted() {
    let key = ServiceSecretKey::generate(&[7; 32], 4..16).unwrap();
    let bytes = key.subtree(1).unwrap();
    let back = restarted(&key);
    let mut flipped = bytes.clone();
    flipped[8 + 3 * NODE] ^= 1;
    let mut moved = bytes.clone();
    moved[0] = 2;
    let foreign = ServiceSecretKey::<H>::generate(&[8; 32], 4..16).unwrap();
    let full = ServiceSecretKey::<H>::generate(&[7; 32], 0..16).unwrap();
    let sparse = ServiceSecretKey::<H>::sparse_for_testing(9, 4..12).unwrap();
    for wrong in [
        flipped,
        moved,
        bytes[..bytes.len() - 1].to_vec(),
        [&bytes[..], &[0]].concat(),
        foreign.subtree(1).unwrap(),
        full.subtree(0).unwrap(),
        bytes[..4].to_vec(),
    ] {
        assert_eq!(back.load_subtree(&wrong), Err(KeyError::Subtree));
    }
    assert_eq!(sparse.load_subtree(&bytes), Err(KeyError::Subtree));
    assert_eq!(sparse.subtree(1), Err(KeyError::Subtree));
    assert_eq!(key.subtree(0), Err(KeyError::Subtree));
    let mut signer = ServiceSigner::new(back.share(), 4..8, Memory::at(4)).unwrap();
    assert!(verify(
        &key.public_key(),
        &[1; 32],
        &signer.sign(&[1; 32], &[1; 32]).unwrap()
    ));
    assert_eq!(back.builds_for_testing(), 1);
}

/// A signer names its next leaf's subtree, and the following one inside its
/// range once that leaf is in its subtree's second half.
#[test]
fn a_signer_names_the_subtree_it_reaches_next() {
    let key = ServiceSecretKey::<H>::generate(&[7; 32], 0..16).unwrap();
    let subtrees = |range: Range<u64>, next| {
        ServiceSigner::new(key.share(), range, Memory::at(next))
            .unwrap()
            .subtrees()
    };
    assert_eq!(subtrees(0..16, 0), [0]);
    assert_eq!(subtrees(0..16, 2), [0, 1]);
    assert_eq!(subtrees(0..16, 14), [3]);
    assert!(subtrees(0..16, 16).is_empty());
    assert_eq!(subtrees(0..5, 3), [0, 1]);
    assert_eq!(subtrees(0..4, 3), [0]);
}
