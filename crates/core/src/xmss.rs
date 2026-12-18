//! Service signatures: the stateful hash-based signatures validators,
//! publishers and the bridge sign with (idealgroup/shielded_csv#318,
//! "leanXMSS signatures").
//!
//! The scheme is leanSig's generalized XMSS (revision `3fec7a64`,
//! `src/signature/generalized_xmss.rs`) with checksum Winternitz over FIPS 202
//! SHA3-256, at the Glass sizes: 31-byte nodes, an 18-byte public parameter, a
//! 21-byte randomizer, 18 message digits and 2 checksum digits of radix 256.
//! It is written out here because leanSig keeps its SHA3 components private to
//! its crate and instantiates only heights 18 and 20; the tests pin it to
//! leanSig's bytes and to #318's vectors.
//!
//! Entry points: [`ServicePublicKey`], [`ServiceSignature`], [`verify`],
//! [`ServiceSecretKey`], [`ServiceSigner`] over a [`LeafStore`], and
//! [`receipt_digest`]. The root and block digests are
//! [`crate::validator::root_digest`] and [`crate::validator::block_digest`].
//!
//! The tree height `H` is a type parameter, even and at most [`MAX_HEIGHT`]
//! (the size bounds hold only up to it); [`GLASS_HEIGHT`] is deployed. Neither
//! a public key nor its service ID names the height: the network's parameters
//! fix it. A key covers an active range of whole bottom subtrees; nodes outside
//! it are padding derived from the key, so a key need not compute all `2^H`
//! leaves. Signing state and its rules: [`LeafStore`].
//!
//! Outside this module the height is [`GLASS_HEIGHT`] alone: [`Signature`],
//! [`SecretKey`] and [`Signer`] name it ([`PublicKey`] has none), and
//! nothing else carries `H`.

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use sha3::{Digest as _, Sha3_256};

use crate::claim::sigil::Tag;
use crate::hash::{Digest, hash};
use crate::resource::id::tag;

/// The deployed tree height: one leaf for every `u32` index.
pub const GLASS_HEIGHT: usize = 32;
/// A service public key (it names no height).
pub type PublicKey = ServicePublicKey;
/// A service signature at the deployed height.
pub type Signature = ServiceSignature<GLASS_HEIGHT>;
/// A service secret key at the deployed height.
pub type SecretKey = ServiceSecretKey<GLASS_HEIGHT>;
/// A signer at the deployed height over the store `S`.
pub type Signer<S> = ServiceSigner<GLASS_HEIGHT, S>;
/// The largest height the sizes below are secure for.
pub const MAX_HEIGHT: usize = 32;
/// A public key's encoding: `root[31] ‖ public_parameter[18]`.
pub const PUBLIC_KEY_LEN: usize = NODE + PARAMETER;

const NODE: usize = 31;
const PARAMETER: usize = 18;
const RANDOMIZER: usize = 21;
const MESSAGE_DIGITS: usize = 18;
const CHECKSUM_DIGITS: usize = 2;
const CHAINS: usize = MESSAGE_DIGITS + CHECKSUM_DIGITS;
/// The last position of a chain: radix 256.
const CHAIN_END: u8 = 255;

// leanSig's domain separators (`src/lib.rs`, `src/symmetric/prf/sha.rs`).
const CHAIN_TWEAK: u8 = 0x00;
const TREE_TWEAK: u8 = 0x01;
const MESSAGE_TWEAK: u8 = 0x02;
const PRF_SEPARATOR: [u8; 16] = [
    0x00, 0x01, 0x12, 0xff, 0x00, 0x01, 0xfa, 0xff, 0x00, 0xaf, 0x12, 0xff, 0x01, 0xfa, 0xff, 0x00,
];
const PRF_CHAIN_START: u8 = 0x00;
const PRF_RANDOMIZER: u8 = 0x01;

// The first byte of a secret key's encoding: a key, or a sparse test key.
const KEY: u8 = 0x00;
#[cfg(any(test, feature = "testing"))]
const SPARSE_KEY: u8 = 0x01;

type Node = [u8; NODE];
type Parameter = [u8; PARAMETER];
type PrfKey = [u8; 32];

/// A service's public key: its tree root and public parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServicePublicKey {
    root: Node,
    parameter: Parameter,
}

/// A service signature at height `H`:
/// `leaf_le32 ‖ randomizer[21] ‖ chains[20][31] ‖ siblings[H][31]`, the
/// chains in digit order and the siblings from the leaf to the root. The
/// nodes are on the heap, so a signature held in a type stays small on a
/// thread's stack; its bytes are [`Self::to_bytes`] either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSignature<const H: usize> {
    leaf: u32,
    randomizer: [u8; RANDOMIZER],
    chains: Box<[Node; CHAINS]>,
    siblings: Box<[Node; H]>,
}

/// Why bytes are not a key or a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Not exactly the encoding's length: a signature of another height, a
    /// truncation or trailing bytes.
    Length { expected: usize, found: usize },
    /// A leaf index past the tree.
    Leaf,
}

/// Why a key or a signer cannot be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// An active range that is empty, past the tree, or not whole bottom
    /// subtrees; a signer's range outside its key's.
    Range,
    /// Secret-key bytes of the wrong length for their range.
    Encoding,
    /// Subtree bytes that are not one of the key's active bottom subtrees
    /// ([`ServiceSecretKey::load_subtree`]).
    Subtree,
}

/// Why a signer did not sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignError<E> {
    /// The store's next leaf is outside the signer's range: the range is used
    /// up (or the store is not this signer's). Stop signing under the range.
    Exhausted,
    /// The store could not record the reservation; nothing was signed.
    Store(E),
    /// The leaf is not reserved for this message in the store.
    NotReserved,
    /// The slot holds another message: a signer signs one message a slot.
    Taken,
}

impl ServicePublicKey {
    /// Whether this is a public test key: every one
    /// ([`ServiceSecretKey::sparse_for_testing`], the spec's vector keys)
    /// has a public parameter of one byte repeated, which a key generated
    /// from a seed has with negligible probability.
    pub fn is_public_test_key(&self) -> bool {
        self.parameter.iter().all(|byte| *byte == self.parameter[0])
    }

    pub fn to_bytes(&self) -> [u8; PUBLIC_KEY_LEN] {
        let mut bytes = [0; PUBLIC_KEY_LEN];
        bytes[..NODE].copy_from_slice(&self.root);
        bytes[NODE..].copy_from_slice(&self.parameter);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let bytes: &[u8; PUBLIC_KEY_LEN] = bytes.try_into().map_err(|_| DecodeError::Length {
            expected: PUBLIC_KEY_LEN,
            found: bytes.len(),
        })?;
        let (root, parameter) = bytes.split_at(NODE);
        Ok(Self {
            root: root.try_into().expect("split at NODE"),
            parameter: parameter.try_into().expect("the rest"),
        })
    }

    /// The key named in 32 bytes: `H(0x3b ‖ public_key[49])`.
    pub fn service_id(&self) -> Digest {
        hash(tag::SERVICE_ID, &[&self.to_bytes()])
    }
}

impl<const H: usize> ServiceSignature<H> {
    const HEIGHT: () = assert!(H >= 2 && H <= MAX_HEIGHT && H.is_multiple_of(2));

    /// The encoding's length: 1,637 bytes at [`GLASS_HEIGHT`].
    pub const LEN: usize = 4 + RANDOMIZER + (CHAINS + H) * NODE;

    /// The leaf index this signature used.
    pub fn leaf(&self) -> u32 {
        self.leaf
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::LEN);
        bytes.extend_from_slice(&self.leaf.to_le_bytes());
        bytes.extend_from_slice(&self.randomizer);
        bytes.extend(self.chains.iter().chain(self.siblings.iter()).flatten());
        bytes
    }

    /// Exactly [`Self::LEN`] bytes, with a leaf inside the tree.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let () = Self::HEIGHT;
        if bytes.len() != Self::LEN {
            return Err(DecodeError::Length {
                expected: Self::LEN,
                found: bytes.len(),
            });
        }
        let (leaf, rest) = bytes.split_first_chunk::<4>().expect("length checked");
        let leaf = u32::from_le_bytes(*leaf);
        if u64::from(leaf) >> H != 0 {
            return Err(DecodeError::Leaf);
        }
        let (randomizer, rest) = rest.split_first_chunk().expect("length checked");
        let nodes = rest.as_chunks::<NODE>().0;
        Ok(Self {
            leaf,
            randomizer: *randomizer,
            chains: Box::new(std::array::from_fn(|i| nodes[i])),
            siblings: Box::new(std::array::from_fn(|i| nodes[CHAINS + i])),
        })
    }
}

/// Whether `signature` is `key`'s over `message`. The sibling count is the
/// type's height, never the signature's.
pub fn verify<const H: usize>(
    key: &ServicePublicKey,
    message: &Digest,
    signature: &ServiceSignature<H>,
) -> bool {
    let () = ServiceSignature::<H>::HEIGHT;
    let (parameter, leaf) = (&key.parameter, signature.leaf);
    let digits = digits(parameter, leaf, &signature.randomizer, message);
    let ends: [Node; CHAINS] = std::array::from_fn(|i| {
        let start = signature.chains[i];
        chain(
            parameter,
            leaf,
            i as u8,
            digits[i],
            CHAIN_END - digits[i],
            start,
        )
    });
    let mut node = tree_hash(parameter, 0, leaf, &ends);
    let mut position = leaf;
    for (level, sibling) in signature.siblings.iter().enumerate() {
        let pair = if position & 1 == 0 {
            [node, *sibling]
        } else {
            [*sibling, node]
        };
        position >>= 1;
        node = tree_hash(parameter, level as u8 + 1, position, &pair);
    }
    node == key.root
}

/// An inclusion receipt's message: `H(0x33 ‖ service_id ‖ d ‖ t)`, the
/// issuer's service ID, the sigil's digest and its MAC (#318, "Receipt").
pub fn receipt_digest(service_id: &Digest, d: &Digest, t: &Tag) -> Digest {
    hash(tag::RECEIPT_V2, &[service_id, d, t])
}

/// A service's secret key at height `H`, over an active range of leaves.
///
/// It holds the tree's upper half over the active bottom subtrees and the
/// [`SUBTREES`] bottom subtrees it last signed in; signing in another bottom
/// subtree computes that one (`2^(H/2)` one-time leaves), once however many
/// handles ask for it at the same time. [`Self::share`] gives a second
/// handle on the same key and the same subtrees; a subtree's bytes
/// ([`Self::subtree`]) load into a key read back later
/// ([`Self::load_subtree`]), checked against its root.
pub struct ServiceSecretKey<const H: usize> {
    prf_key: PrfKey,
    parameter: Parameter,
    active: Range<u64>,
    /// Levels `H/2..=H` (all of `0..=H` for a sparse key), padded at both
    /// ends to whole pairs; shared by every handle on the key.
    top: Arc<[Layer]>,
    bottom: Bottom,
}

/// How many bottom subtrees a key holds: each of three duties' current one
/// and the next it is about to reach.
pub const SUBTREES: usize = 6;

/// A bottom subtree's levels `0..=H/2`: its one-time leaves up to its root.
type Levels = Vec<Vec<Node>>;

/// Where a key's levels below its `top` come from.
enum Bottom {
    /// The bottom subtrees, shared by every handle on the key.
    Subtrees(Arc<Subtrees>),
    /// None: `top` holds every level ([`ServiceSecretKey::sparse_for_testing`]),
    /// whose test byte it keeps for the encoding.
    #[cfg(any(test, feature = "testing"))]
    Sparse(u8),
}

/// The bottom subtrees a key's handles hold: the [`SUBTREES`] most recently
/// used, each a cell its first user builds while the others wait.
#[derive(Default)]
struct Subtrees {
    /// By index, the most recently used last.
    held: Mutex<Vec<(u64, Arc<OnceLock<Levels>>)>>,
    /// How many subtrees were built, not loaded.
    builds: AtomicUsize,
}

impl Subtrees {
    /// Subtree `index`'s cell, now the most recently used.
    fn cell(&self, index: u64) -> Arc<OnceLock<Levels>> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let cell = match held.iter().position(|(at, _)| *at == index) {
            Some(i) => held.remove(i).1,
            None => Arc::default(),
        };
        if held.len() == SUBTREES {
            held.remove(0);
        }
        held.push((index, Arc::clone(&cell)));
        cell
    }
}

/// One level of the upper tree: the position of its first node, and nodes.
struct Layer {
    start: u64,
    nodes: Vec<Node>,
}

impl<const H: usize> ServiceSecretKey<H> {
    const HALF: usize = H / 2;

    /// The key `seed` derives (PRF key and public parameter under
    /// [`tag::SERVICE_KEY`]), active over `active`: whole bottom subtrees of
    /// `2^(H/2)` leaves. Computes every active leaf.
    pub fn generate(seed: &[u8; 32], active: Range<u64>) -> Result<Self, KeyError> {
        let prf_key = hash(tag::SERVICE_KEY, &[seed, &[0]]);
        let parameter = truncate(hash(tag::SERVICE_KEY, &[seed, &[1]]));
        Self::with_parts(prf_key, parameter, active)
    }

    fn with_parts(
        prf_key: PrfKey,
        parameter: Parameter,
        active: Range<u64>,
    ) -> Result<Self, KeyError> {
        let size = Self::check(&active)?;
        let subtrees = Subtrees::default();
        let roots = (active.start / size..active.end / size)
            .map(|index| {
                let tree = bottom_tree(&prf_key, &parameter, Self::HALF, index);
                let root = tree[Self::HALF][0];
                subtrees.cell(index).get_or_init(|| tree);
                root
            })
            .collect();
        let mut key = Self::with_roots(prf_key, parameter, active, roots);
        key.bottom = Bottom::Subtrees(subtrees.into());
        Ok(key)
    }

    /// The bottom subtree size, if `active` is whole bottom subtrees of the
    /// tree.
    fn check(active: &Range<u64>) -> Result<u64, KeyError> {
        let () = ServiceSignature::<H>::HEIGHT;
        let size = 1u64 << Self::HALF;
        let whole = active.start.is_multiple_of(size) && active.end.is_multiple_of(size);
        if active.is_empty() || active.end > 1 << H || !whole {
            return Err(KeyError::Range);
        }
        Ok(size)
    }

    fn with_roots(
        prf_key: PrfKey,
        parameter: Parameter,
        active: Range<u64>,
        roots: Vec<Node>,
    ) -> Self {
        let pad = |level: usize, position: u64| -> Node {
            truncate(hash(
                tag::SERVICE_KEY,
                &[&[2], &prf_key, &[level as u8], &position.to_le_bytes()],
            ))
        };
        let top = layers::<H>(
            &parameter,
            Self::HALF,
            active.start >> Self::HALF,
            roots,
            pad,
        );
        Self {
            prf_key,
            parameter,
            active,
            top: top.into(),
            bottom: Bottom::Subtrees(Arc::default()),
        }
    }

    /// The same key, sharing its upper tree and its bottom subtrees: the
    /// handle a second signer over another range of the key signs with.
    pub fn share(&self) -> Self {
        Self {
            prf_key: self.prf_key,
            parameter: self.parameter,
            active: self.active.clone(),
            top: Arc::clone(&self.top),
            bottom: match &self.bottom {
                Bottom::Subtrees(subtrees) => Bottom::Subtrees(Arc::clone(subtrees)),
                #[cfg(any(test, feature = "testing"))]
                Bottom::Sparse(byte) => Bottom::Sparse(*byte),
            },
        }
    }

    /// Bottom subtree `index`'s levels: held, or built now (once, however
    /// many handles ask at the same time). `None` for a sparse key.
    fn levels(&self, index: u64) -> Option<Arc<OnceLock<Levels>>> {
        match &self.bottom {
            Bottom::Subtrees(subtrees) => {
                let cell = subtrees.cell(index);
                cell.get_or_init(|| {
                    subtrees.builds.fetch_add(1, Ordering::Relaxed);
                    bottom_tree(&self.prf_key, &self.parameter, Self::HALF, index)
                });
                Some(cell)
            }
            #[cfg(any(test, feature = "testing"))]
            Bottom::Sparse(_) => None,
        }
    }

    /// The key's node at level `H/2` for bottom subtree `index`, if the
    /// subtree is active.
    fn subtree_root(&self, index: u64) -> Option<Node> {
        let active = (self.active.start >> Self::HALF)..(self.active.end >> Self::HALF);
        let layer = &self.top[0];
        match self.bottom {
            Bottom::Subtrees(_) if active.contains(&index) => {
                Some(layer.nodes[(index - layer.start) as usize])
            }
            _ => None,
        }
    }

    /// Bottom subtree `index` as bytes, `index_le64 ‖ leaves[2^(H/2)][31]`,
    /// built now if the key does not hold it: what [`Self::load_subtree`]
    /// reads back. Each leaf is the hash of a one-time public key, so the
    /// bytes are public, as every signature's siblings are; they bind
    /// nothing a signature would not reveal. [`KeyError::Subtree`] for a
    /// subtree outside the active range, and for a sparse key, which has none.
    pub fn subtree(&self, index: u64) -> Result<Vec<u8>, KeyError> {
        self.subtree_root(index).ok_or(KeyError::Subtree)?;
        let cell = self.levels(index).ok_or(KeyError::Subtree)?;
        let leaves = &cell.get().expect("built")[0];
        let mut bytes = Vec::with_capacity(8 + leaves.len() * NODE);
        bytes.extend_from_slice(&index.to_le_bytes());
        bytes.extend(leaves.iter().flatten());
        Ok(bytes)
    }

    /// Hold the bottom subtree `bytes` encode ([`Self::subtree`]), shared by
    /// every handle on the key, once its levels rebuilt from its leaves
    /// reach the key's own node for it: bytes that are anything else are
    /// [`KeyError::Subtree`], never held. Returns its index.
    pub fn load_subtree(&self, bytes: &[u8]) -> Result<u64, KeyError> {
        let (index, leaves) = bytes.split_first_chunk::<8>().ok_or(KeyError::Subtree)?;
        let index = u64::from_le_bytes(*index);
        let root = self.subtree_root(index).ok_or(KeyError::Subtree)?;
        let (leaves, tail) = leaves.as_chunks::<NODE>();
        if !tail.is_empty() || leaves.len() != 1 << Self::HALF {
            return Err(KeyError::Subtree);
        }
        let levels = bottom_levels(&self.parameter, Self::HALF, index, leaves.to_vec());
        if levels[Self::HALF][0] != root {
            return Err(KeyError::Subtree);
        }
        if let Bottom::Subtrees(subtrees) = &self.bottom {
            subtrees.cell(index).get_or_init(|| levels);
        }
        Ok(index)
    }

    pub fn public_key(&self) -> ServicePublicKey {
        ServicePublicKey {
            root: self.top.last().expect("the root level").nodes[0],
            parameter: self.parameter,
        }
    }

    /// The leaves this key can sign at.
    pub fn active(&self) -> Range<u64> {
        self.active.clone()
    }

    /// `0x00 ‖ prf_key ‖ parameter ‖ start_le64 ‖ end_le64 ‖ bottom
    /// roots[31]`: what [`Self::from_bytes`] rebuilds the key from without
    /// its leaves. Secret. A sparse test key is `0x01 ‖ byte ‖ start_le64 ‖
    /// end_le64`, which only a build with the `testing` feature reads back.
    pub fn to_bytes(&self) -> Vec<u8> {
        let range = [
            self.active.start.to_le_bytes(),
            self.active.end.to_le_bytes(),
        ]
        .concat();
        #[cfg(any(test, feature = "testing"))]
        if let Bottom::Sparse(byte) = self.bottom {
            return [&[SPARSE_KEY, byte][..], &range].concat();
        }
        let first = (self.active.start >> Self::HALF) - self.top[0].start;
        let roots = (self.active.end - self.active.start) >> Self::HALF;
        let mut bytes = [&[KEY][..], &self.prf_key, &self.parameter, &range].concat();
        bytes.extend(
            self.top[0].nodes[first as usize..(first + roots) as usize]
                .iter()
                .flatten(),
        );
        bytes
    }

    /// The key [`Self::to_bytes`] wrote. [`KeyError::Encoding`] for any other
    /// bytes, and for a sparse test key in a build without `testing`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let (&kind, bytes) = bytes.split_first().ok_or(KeyError::Encoding)?;
        #[cfg(any(test, feature = "testing"))]
        if kind == SPARSE_KEY {
            let (&byte, range) = bytes.split_first().ok_or(KeyError::Encoding)?;
            let range: &[u8; 16] = range.try_into().map_err(|_| KeyError::Encoding)?;
            let (start, end) = range.split_at(8);
            let word = |b: &[u8]| u64::from_le_bytes(b.try_into().expect("8 bytes"));
            return Self::sparse_for_testing(byte, word(start)..word(end));
        }
        if kind != KEY {
            return Err(KeyError::Encoding);
        }
        let (prf_key, rest) = bytes.split_first_chunk::<32>().ok_or(KeyError::Encoding)?;
        let (parameter, rest) = rest
            .split_first_chunk::<PARAMETER>()
            .ok_or(KeyError::Encoding)?;
        let (start, rest) = rest.split_first_chunk::<8>().ok_or(KeyError::Encoding)?;
        let (end, rest) = rest.split_first_chunk::<8>().ok_or(KeyError::Encoding)?;
        let active = u64::from_le_bytes(*start)..u64::from_le_bytes(*end);
        let size = Self::check(&active)?;
        let (roots, tail) = rest.as_chunks::<NODE>();
        if !tail.is_empty() || roots.len() as u64 != (active.end - active.start) / size {
            return Err(KeyError::Encoding);
        }
        Ok(Self::with_roots(
            *prf_key,
            *parameter,
            active,
            roots.to_vec(),
        ))
    }

    /// The signature at `leaf` over `message`. Deterministic: the randomizer
    /// is the PRF of the leaf and the message. Only a [`ServiceSigner`] calls
    /// it, at a leaf its store reserved for `message`.
    fn sign_at(&self, leaf: u32, message: &Digest) -> ServiceSignature<H> {
        let leaf64 = u64::from(leaf);
        let index = leaf64 >> Self::HALF;
        let cell = self.levels(index);
        let bottom = cell.as_deref().map(|cell| cell.get().expect("built"));
        // The first level `top` holds.
        let base = H + 1 - self.top.len();
        let siblings = std::array::from_fn(|level| {
            let sibling = (leaf64 >> level) ^ 1;
            match bottom {
                Some(bottom) if level < base => {
                    bottom[level][(sibling - ((index << Self::HALF) >> level)) as usize]
                }
                _ => {
                    let layer = &self.top[level - base];
                    layer.nodes[(sibling - layer.start) as usize]
                }
            }
        });
        let randomizer = truncate(sha3(&[
            &PRF_SEPARATOR,
            &[PRF_RANDOMIZER],
            &self.prf_key,
            &leaf.to_be_bytes(),
            message,
            &0u64.to_be_bytes(),
        ]));
        let digits = digits(&self.parameter, leaf, &randomizer, message);
        let chains = std::array::from_fn(|i| {
            let start = chain_start(&self.prf_key, leaf, i);
            chain(&self.parameter, leaf, i as u8, 0, digits[i], start)
        });
        ServiceSignature {
            leaf,
            randomizer,
            chains: Box::new(chains),
            siblings: Box::new(siblings),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl<const H: usize> ServiceSecretKey<H> {
    /// How many bottom subtrees the key's handles built to sign or for
    /// [`Self::subtree`]: not [`Self::generate`]'s, nor loaded ones. 0 for a
    /// sparse key.
    pub fn builds_for_testing(&self) -> usize {
        match &self.bottom {
            Bottom::Subtrees(subtrees) => subtrees.builds.load(Ordering::Relaxed),
            Bottom::Sparse(_) => 0,
        }
    }

    /// A sparse key built as #318's vector keys are
    /// (`profile.test_key_construction` in `docs/spec/validator-vectors.json`):
    /// PRF key `[byte; 32]`, parameter `[byte; 18]`, real one-time leaves at
    /// `listed` only, and every node outside them the public fixture filler.
    /// Its signatures have the normal format and verify under [`verify`],
    /// but its secrets are public test data: **not a key anyone may deploy**.
    /// It signs only at `listed`; its encoding ([`Self::to_bytes`]) names
    /// the byte and the range, and only a `testing` build reads it.
    pub fn sparse_for_testing(byte: u8, listed: Range<u64>) -> Result<Self, KeyError> {
        let () = ServiceSignature::<H>::HEIGHT;
        if listed.is_empty() || listed.end > 1 << H {
            return Err(KeyError::Range);
        }
        let (prf_key, parameter) = ([byte; 32], [byte; PARAMETER]);
        let leaves = listed
            .clone()
            .map(|leaf| leaf_node(&prf_key, &parameter, leaf as u32))
            .collect();
        let filler = |level: usize, position: u64| -> Node {
            truncate(sha3(&[
                b"Glass Coins H32 public fixture sibling v1",
                &[byte, level as u8],
                &(position as u32).to_be_bytes(),
            ]))
        };
        Ok(Self {
            prf_key,
            parameter,
            active: listed.clone(),
            top: layers::<H>(&parameter, 0, listed.start, leaves, filler).into(),
            bottom: Bottom::Sparse(byte),
        })
    }
}

/// A signer's durable record of the leaves it reserved (#318, "Signing
/// state"). The rules:
///
/// - **Record, then sign.** [`ServiceSigner::sign`] reserves the store's next
///   leaf for the message through [`Self::reserve`], which returns only once
///   the record survives a crash, and signs only after.
/// - **Never rewind.** [`Self::next`] never decreases: not on restart, resync
///   or restore from backup. After a restart the signer continues from it.
/// - **One message a leaf.** A leaf signs only the message it was reserved
///   for. A retry of that message at that leaf ([`ServiceSigner::resume`])
///   gives the same bytes; a crash that leaves a leaf's use uncertain burns
///   it, and the statement is signed again at a fresh leaf.
/// - **One message a slot.** A reservation names the slot its statement
///   fills (a block's network and ordinal, or the message itself where a
///   duty has no slots); a slot holds one message, however often it is
///   signed again.
/// - **Disjoint ranges.** Each signer owns a range of its key's leaves, and no
///   two signers of one key (duties, processes, failover instances) share a
///   leaf. Exhausting a range is [`SignError::Exhausted`], distinct from
///   leaf 0.
pub trait LeafStore {
    type Error;
    /// The first leaf not yet reserved: the range's start for a fresh signer,
    /// its end once exhausted.
    fn next(&self) -> u64;
    /// Durably record `leaf` as reserved for `message` in `slot`, and
    /// `leaf + 1` as the next leaf.
    fn reserve(&mut self, leaf: u32, slot: &Digest, message: &Digest) -> Result<(), Self::Error>;
    /// The message `leaf` was reserved for, if any.
    fn reserved(&self, leaf: u32) -> Option<Digest>;
    /// The leaf reserved in `slot`, if any.
    fn leaf_in(&self, slot: &Digest) -> Option<u32>;
}

impl<S: LeafStore + ?Sized> LeafStore for Box<S> {
    type Error = S::Error;
    fn next(&self) -> u64 {
        (**self).next()
    }
    fn reserve(&mut self, leaf: u32, slot: &Digest, message: &Digest) -> Result<(), Self::Error> {
        (**self).reserve(leaf, slot, message)
    }
    fn reserved(&self, leaf: u32) -> Option<Digest> {
        (**self).reserved(leaf)
    }
    fn leaf_in(&self, slot: &Digest) -> Option<u32> {
        (**self).leaf_in(slot)
    }
}

/// A key signing over its own range of leaves, through its [`LeafStore`].
pub struct ServiceSigner<const H: usize, S> {
    key: ServiceSecretKey<H>,
    range: Range<u64>,
    store: S,
}

impl<const H: usize, S: LeafStore> ServiceSigner<H, S> {
    /// A signer over `range`, inside the key's active range.
    pub fn new(key: ServiceSecretKey<H>, range: Range<u64>, store: S) -> Result<Self, KeyError> {
        if range.is_empty() || range.start < key.active.start || range.end > key.active.end {
            return Err(KeyError::Range);
        }
        Ok(Self { key, range, store })
    }

    /// `message`, the statement filling `slot`: at the leaf the store holds
    /// for the slot when it holds this message there (a statement signed
    /// again uses no leaf and gives the same bytes), [`SignError::Taken`]
    /// when it holds another, and otherwise at the store's next leaf,
    /// reserved first.
    pub fn sign(
        &mut self,
        slot: &Digest,
        message: &Digest,
    ) -> Result<ServiceSignature<H>, SignError<S::Error>> {
        let leaf = self.reserve(slot, message)?;
        self.resume(leaf, message)
    }

    /// [`Self::sign`]'s leaf for `message` in `slot`, durably reserved and
    /// not yet signed: the leaf the slot holds for it, or the next one.
    /// [`Self::resume`] signs it.
    pub fn reserve(&mut self, slot: &Digest, message: &Digest) -> Result<u32, SignError<S::Error>> {
        if let Some(leaf) = self.store.leaf_in(slot) {
            if self.store.reserved(leaf) != Some(*message) {
                return Err(SignError::Taken);
            }
            return Ok(leaf);
        }
        let next = self.store.next();
        if !self.range.contains(&next) {
            return Err(SignError::Exhausted);
        }
        let leaf = u32::try_from(next).expect("inside a tree of at most 2^32 leaves");
        self.store
            .reserve(leaf, slot, message)
            .map_err(SignError::Store)?;
        Ok(leaf)
    }

    /// The signature at `leaf`, which the store holds reserved for `message`:
    /// a retry gets the bytes the first attempt made.
    pub fn resume(
        &mut self,
        leaf: u32,
        message: &Digest,
    ) -> Result<ServiceSignature<H>, SignError<S::Error>> {
        let reserved = self.range.contains(&u64::from(leaf))
            && self.store.next() > u64::from(leaf)
            && self.store.reserved(leaf) == Some(*message);
        if !reserved {
            return Err(SignError::NotReserved);
        }
        Ok(self.key.sign_at(leaf, message))
    }

    pub fn public_key(&self) -> ServicePublicKey {
        self.key.public_key()
    }

    /// The bottom subtrees this signer signs in next: its next leaf's, and
    /// once that leaf is in its subtree's second half the following one
    /// inside its range, which can then be built before the signer reaches
    /// it. None once the range is used up.
    pub fn subtrees(&self) -> Vec<u64> {
        let next = self.store.next();
        if !self.range.contains(&next) {
            return Vec::new();
        }
        let half = ServiceSecretKey::<H>::HALF;
        let index = next >> half;
        let second_half = next & (1 << (half - 1)) != 0;
        if second_half && (index + 1) << half < self.range.end {
            vec![index, index + 1]
        } else {
            vec![index]
        }
    }

    /// The leaves this signer may use.
    pub fn range(&self) -> Range<u64> {
        self.range.clone()
    }

    pub fn store(&self) -> &S {
        &self.store
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Length { expected, found } => {
                write!(f, "expected {expected} bytes, found {found}")
            }
            Self::Leaf => f.write_str("a leaf index past the tree"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl<E: std::fmt::Display> std::fmt::Display for SignError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exhausted => f.write_str("its leaves are used up: replace the service key"),
            Self::Store(e) => write!(f, "its leaf store failed: {e}"),
            Self::NotReserved => f.write_str("its leaf store did not record the reservation"),
            Self::Taken => f.write_str("it signed another statement in this slot"),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for SignError<E> {}

// Serde: hex in human-readable formats, raw bytes otherwise (bincode).
impl serde::Serialize for ServicePublicKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_bytes(&self.to_bytes(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ServicePublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_bytes(&deserialize_bytes(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl<const H: usize> serde::Serialize for ServiceSignature<H> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_bytes(&self.to_bytes(), serializer)
    }
}

impl<'de, const H: usize> serde::Deserialize<'de> for ServiceSignature<H> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_bytes(&deserialize_bytes(deserializer)?).map_err(serde::de::Error::custom)
    }
}

fn serialize_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        serializer.serialize_str(&hex::encode(bytes))
    } else {
        serializer.serialize_bytes(bytes)
    }
}

fn deserialize_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<u8>, D::Error> {
    struct Bytes;
    impl serde::de::Visitor<'_> for Bytes {
        type Value = Vec<u8>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bytes, or hex")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Vec<u8>, E> {
            hex::decode(v).map_err(E::custom)
        }
        fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
            Ok(v.to_vec())
        }
    }
    if deserializer.is_human_readable() {
        deserializer.deserialize_str(Bytes)
    } else {
        deserializer.deserialize_bytes(Bytes)
    }
}

/// The levels `0..=half` of bottom subtree `index`: its one-time leaves up to
/// its root.
fn bottom_tree(prf_key: &PrfKey, parameter: &Parameter, half: usize, index: u64) -> Levels {
    let first = index << half;
    let leaves = (first..first + (1 << half))
        .map(|leaf| leaf_node(prf_key, parameter, leaf as u32))
        .collect();
    bottom_levels(parameter, half, index, leaves)
}

/// The levels `0..=half` of bottom subtree `index` over its `leaves`.
fn bottom_levels(parameter: &Parameter, half: usize, index: u64, leaves: Vec<Node>) -> Levels {
    let first = index << half;
    let mut levels = vec![leaves];
    for level in 0..half {
        let next = parents(parameter, level, first >> level, &levels[level]);
        levels.push(next);
    }
    levels
}

/// One-time leaf `leaf`'s node: the tree hash of its chains' ends.
fn leaf_node(prf_key: &PrfKey, parameter: &Parameter, leaf: u32) -> Node {
    let ends: [Node; CHAINS] = std::array::from_fn(|i| {
        chain(
            parameter,
            leaf,
            i as u8,
            0,
            CHAIN_END,
            chain_start(prf_key, leaf, i),
        )
    });
    tree_hash(parameter, 0, leaf, &ends)
}

/// The levels `from..=H` over the run `nodes` at level `from` starting at
/// position `start`, each padded at both ends to whole pairs with `pad(level,
/// position)`.
fn layers<const H: usize>(
    parameter: &Parameter,
    from: usize,
    start: u64,
    nodes: Vec<Node>,
    pad: impl Fn(usize, u64) -> Node,
) -> Vec<Layer> {
    let mut top = Vec::with_capacity(H + 1 - from);
    let mut layer = Layer { start, nodes };
    for level in from..H {
        if layer.start % 2 == 1 {
            layer.start -= 1;
            layer.nodes.insert(0, pad(level, layer.start));
        }
        if layer.nodes.len() % 2 == 1 {
            layer
                .nodes
                .push(pad(level, layer.start + layer.nodes.len() as u64));
        }
        let parent = Layer {
            start: layer.start / 2,
            nodes: parents(parameter, level, layer.start, &layer.nodes),
        };
        top.push(std::mem::replace(&mut layer, parent));
    }
    top.push(layer);
    top
}

/// The parents at `level + 1` of `nodes`, whole pairs at `level` from
/// position `start`.
fn parents(parameter: &Parameter, level: usize, start: u64, nodes: &[Node]) -> Vec<Node> {
    nodes
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .map(|(i, pair)| {
            tree_hash(
                parameter,
                level as u8 + 1,
                (start / 2 + i as u64) as u32,
                pair,
            )
        })
        .collect()
}

/// The message's 18 digits and their 2 checksum digits (little-endian).
fn digits(
    parameter: &Parameter,
    leaf: u32,
    randomizer: &[u8; RANDOMIZER],
    message: &Digest,
) -> [u8; CHAINS] {
    let hash = sha3(&[
        randomizer,
        parameter,
        &[MESSAGE_TWEAK],
        &leaf.to_le_bytes(),
        message,
    ]);
    let checksum: u16 = hash[..MESSAGE_DIGITS]
        .iter()
        .map(|&d| u16::from(CHAIN_END - d))
        .sum();
    let mut digits = [0; CHAINS];
    digits[..MESSAGE_DIGITS].copy_from_slice(&hash[..MESSAGE_DIGITS]);
    digits[MESSAGE_DIGITS..].copy_from_slice(&checksum.to_le_bytes()[..CHECKSUM_DIGITS]);
    digits
}

/// Chain `chain_index`'s start at `leaf`: the PRF's domain element.
fn chain_start(prf_key: &PrfKey, leaf: u32, chain_index: usize) -> Node {
    truncate(sha3(&[
        &PRF_SEPARATOR,
        &[PRF_CHAIN_START],
        prf_key,
        &leaf.to_be_bytes(),
        &(chain_index as u64).to_be_bytes(),
    ]))
}

/// `steps` chain hashes from `node` at position `from`.
fn chain(
    parameter: &Parameter,
    leaf: u32,
    chain_index: u8,
    from: u8,
    steps: u8,
    mut node: Node,
) -> Node {
    let mut tweak = [CHAIN_TWEAK, 0, 0, 0, 0, chain_index, 0];
    tweak[1..5].copy_from_slice(&leaf.to_be_bytes());
    for step in 1..=steps {
        tweak[6] = from + step;
        node = tweakable(parameter, &tweak, &[node]);
    }
    node
}

fn tree_hash(parameter: &Parameter, level: u8, position: u32, inputs: &[Node]) -> Node {
    let mut tweak = [TREE_TWEAK, level, 0, 0, 0, 0];
    tweak[2..].copy_from_slice(&position.to_be_bytes());
    tweakable(parameter, &tweak, inputs)
}

/// leanSig's tweakable hash: `SHA3-256(parameter ‖ tweak ‖ inputs)`, cut to
/// a node.
fn tweakable(parameter: &Parameter, tweak: &[u8], inputs: &[Node]) -> Node {
    let mut hasher = Sha3_256::new();
    hasher.update(parameter);
    hasher.update(tweak);
    for input in inputs {
        hasher.update(input);
    }
    truncate(hasher.finalize().into())
}

fn sha3(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha3_256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn truncate<const N: usize>(digest: [u8; 32]) -> [u8; N] {
    *digest.first_chunk().expect("a prefix of a digest")
}

#[cfg(test)]
mod tests;
