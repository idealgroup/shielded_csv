//! Validator-sequenced ledger blocks and the batches that post them to the
//! DA layer.
//!
//! Under [`Sequencing::Validator`](crate::parameters::Sequencing) the
//! validator orders admitted sigils into ledger (L2) blocks itself and signs
//! each block's root at once ([`Ledger::sequence_block`]). Only afterwards
//! does it post the blocks to the DA layer, several at a time, in a
//! [`Batch`]. Every other node, and the validator re-syncing, rebuilds the
//! ledger from batches ([`Ledger::ingest_block`] under that mode): a batched
//! block counts only if the pinned validator signed it, as that block with
//! that root, and applying it reproduces the root.
//!
//! Under this mode the publisher is the validator: there is no second key,
//! and the validator's service signature is the only one over a block. The
//! ledger leaves attribute a block's sigils to the validator's service ID.
//!
//! [`Ledger::sequence_block`]: crate::ledger::Ledger::sequence_block
//! [`Ledger::ingest_block`]: crate::ledger::Ledger::ingest_block

use std::borrow::Borrow;

use crate::claim::sigil::{
    AnchorRoots, GROUP_HEADER_BYTES, PublishedSigil, SIGIL_BYTES, Sigil, aggregate_response,
    decode_block_body, encode_block_body, encoded_block_body_len, verify_aggregate,
};
use crate::hash::Digest;
use crate::ledger::{Ledger, SigilRecord, SigilStore, StateRoot};
use crate::parameters::{NetworkId, Sequencing};
use crate::validator::verify_block;
use crate::xmss;

/// Bytes of the validator's signature over a block: a height-32 service
/// signature ([`xmss::Signature::LEN`]).
const SIGNATURE: usize = xmss::Signature::LEN;

/// Bytes a block's [`L2Block::encode`] takes besides its sigils: ordinal,
/// sigil count, root and the validator's signature.
pub const BLOCK_OVERHEAD: usize = 8 + 2 + 32 + SIGNATURE;

/// Bytes a [`Batch`] takes besides its blocks: the first block's ordinal and
/// the batch's aggregate response.
pub const BATCH_OVERHEAD: usize = 8 + 32;

/// Bytes a block takes in a [`Batch`] besides its anchor groups and sigil
/// entries: its body's length, its root, and the validator's signature. No
/// publisher key or signature: the validator is the publisher. No response:
/// the batch holds the one aggregate.
pub const CARRIED_BLOCK_OVERHEAD: usize = 4 + 32 + SIGNATURE;

/// The most bytes one sigil adds to a [`Batch`]: its entry (key, core,
/// nonce, tag), in an anchor group of its own (anchor count, sigil count).
pub const CARRIED_SIGIL_BYTES: usize = GROUP_HEADER_BYTES + 32 + 32 + 32 + 16;

/// The most sigils one block holds: what its `u16` count can name.
pub const MAX_BLOCK_SIGILS: usize = u16::MAX as usize;

/// One validator-sequenced ledger block, as the validator signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L2Block {
    /// The block's leaf index in the history tree: the first block after
    /// genesis is ordinal 1. Under validator sequencing it is also the
    /// block's height, the height component of its history leaf.
    pub ordinal: u64,
    /// The block's sigils, in publication order
    /// ([`publication_order`](crate::claim::sigil)).
    pub sigils: Vec<Sigil>,
    /// The ledger root right after the block.
    pub root: StateRoot,
    /// The validator's signature over the block: its network, ordinal,
    /// body and root ([`verify_block`]).
    pub signature: xmss::Signature,
}

impl L2Block {
    /// The block's record in the publisher's log:
    ///
    /// ```text
    /// ordinal u64 ‖ count u16 ‖ sigil ×count ‖ root 32 ‖ sig 1637
    /// ```
    ///
    /// with integers little-endian and each sigil in its
    /// [`canonical_bytes`](Sigil::canonical_bytes) form. A node-local
    /// format; the DA layer carries blocks in a [`Batch`].
    pub fn encode_into(&self, bytes: &mut Vec<u8>) {
        assert!(
            (1..=MAX_BLOCK_SIGILS).contains(&self.sigils.len()),
            "a block holds 1 to {MAX_BLOCK_SIGILS} sigils"
        );
        bytes.extend_from_slice(&self.ordinal.to_le_bytes());
        bytes.extend_from_slice(&(self.sigils.len() as u16).to_le_bytes());
        for sigil in &self.sigils {
            bytes.extend_from_slice(&sigil.canonical_bytes());
        }
        bytes.extend_from_slice(&self.root.0);
        bytes.extend_from_slice(&self.signature.to_bytes());
    }

    /// The block alone, as [`Self::encode_into`] writes it.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.encoded_len());
        self.encode_into(&mut bytes);
        bytes
    }

    /// The length of [`Self::encode`].
    pub fn encoded_len(&self) -> usize {
        BLOCK_OVERHEAD + self.sigils.len() * SIGIL_BYTES
    }

    /// The bytes the block takes inside a [`Batch`], besides the batch's
    /// own [`BATCH_OVERHEAD`].
    pub fn carried_len(&self) -> usize {
        CARRIED_BLOCK_OVERHEAD + encoded_block_body_len(&self.sigils)
    }

    /// The block's sigils as the DA layer carries them, and as the
    /// validator signed them.
    pub fn published(&self) -> Vec<PublishedSigil> {
        self.sigils.iter().map(Sigil::published).collect()
    }

    /// Whether every sigil's own BIP340 signature verifies over the root
    /// `roots` has at its count: what stands in for a batch aggregate when
    /// a block is replayed from a record that holds the full signatures
    /// (see [`Ledger::apply_block`]).
    pub fn verify_accounts(&self, roots: &impl AnchorRoots) -> bool {
        self.sigils
            .iter()
            .all(|sigil| (roots.root_at(sigil.anchor)).is_some_and(|anchor| sigil.verify(&anchor)))
    }

    /// Read one block off the front of `bytes`, returning it and the rest.
    pub fn decode_from(bytes: &[u8]) -> Option<(Self, &[u8])> {
        let (ordinal, rest) = bytes.split_first_chunk::<8>()?;
        let (count, rest) = rest.split_first_chunk::<2>()?;
        let count = u16::from_le_bytes(*count) as usize;
        if count == 0 {
            return None;
        }
        let (entries, rest) = rest.split_at_checked(count * SIGIL_BYTES)?;
        let mut sigils = Vec::with_capacity(count);
        for entry in entries.as_chunks::<SIGIL_BYTES>().0 {
            secp256k1::Scalar::from_be_bytes(entry[104..136].try_into().ok()?).ok()?;
            sigils.push(Sigil::from_canonical_bytes(entry)?);
        }
        let (root, rest) = rest.split_first_chunk::<32>()?;
        let (signature, rest) = rest.split_at_checked(SIGNATURE)?;
        Some((
            Self {
                ordinal: u64::from_le_bytes(*ordinal),
                sigils,
                root: StateRoot(*root),
                signature: xmss::Signature::from_bytes(signature).ok()?,
            },
            rest,
        ))
    }

    /// Exactly one block, in its [`Self::encode`] form.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        match Self::decode_from(bytes)? {
            (block, []) => Some(block),
            _ => None,
        }
    }
}

/// A block as a [`Batch`] carries it: its body (its sigils, as anchor
/// groups), the root right after it, and the validator's signature over
/// all of it. A follower takes the ordinal from the block's place in the
/// batch. Everything the validator signed is here, so the signature is
/// checked as the block is read ([`Self::signed_by`]); that the root is the
/// one the block produces is checked by applying it. The account signatures
/// of its sigils are not here: they are checked with the batch's aggregate
/// ([`Batch::verify_accounts`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CarriedBlock {
    pub ordinal: u64,
    /// The block's sigils, in publication order.
    pub sigils: Vec<PublishedSigil>,
    /// The ledger root right after the block, as the validator signed it.
    pub root: StateRoot,
    /// The validator's signature over the block ([`verify_block`]).
    pub signature: xmss::Signature,
}

impl CarriedBlock {
    /// Whether `validator` signed this block for `network`: these sigils,
    /// reaching this root, at this ordinal.
    pub fn signed_by(&self, validator: &xmss::PublicKey, network: &NetworkId) -> bool {
        verify_block(
            validator,
            network,
            self.ordinal,
            &self.sigils,
            &self.root,
            &self.signature,
        )
    }
}

impl From<&L2Block> for CarriedBlock {
    fn from(block: &L2Block) -> Self {
        Self {
            ordinal: block.ordinal,
            sigils: block.published(),
            root: block.root,
            signature: block.signature.clone(),
        }
    }
}

impl<I: SigilStore> Ledger<I> {
    /// The root a carried block reached, if the block is the one this node
    /// applied at its ordinal: it reaches the root the history holds there,
    /// its sigils, as the records ingest makes of them (the validator the
    /// publisher), are that block's ([`Self::carried_records_root`]), and
    /// the pinned validator signed it. A copy with a sigil removed, added,
    /// reordered or changed is refused; one differing only in a nonce, which
    /// no record holds, is the block. The check needs no record of the
    /// block, so it holds for a block past retention, and an exact replay
    /// can update its L1 location after a reorganisation without applying
    /// it again.
    ///
    /// The account signatures are not checked here: a block carries no
    /// aggregate of its own. A caller asking whether a DA payload carries the
    /// block also checks the batch it came in ([`Batch::verify_accounts`]),
    /// since ingest takes nothing from a batch whose aggregate fails.
    pub fn carried_block_root(&self, block: &CarriedBlock) -> Option<StateRoot> {
        if self.config.consensus.sequencing != Sequencing::Validator {
            return None;
        }
        let validator = self.config.validator?;
        let records = (block.sigils.iter())
            .map(|sigil| {
                let anchor = self.ledger_ref_at(sigil.anchor)?;
                Some(SigilRecord::published(sigil, anchor, &validator))
            })
            .collect::<Option<Vec<_>>>()?;
        let root = self.root_after(block.ordinal)?;
        (block.root == root
            && self.carried_records_root(&records) == Some(root)
            && block.signed_by(&validator, &self.network))
        .then_some(root)
    }
}

/// Consecutive validator-sequenced blocks, posted to the DA layer in one
/// payload, with one BIP 458 aggregate response over all their sigils.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// The aggregate of every sigil's signature, blocks in order and each
    /// block's sigils in publication order: the order the BIP 458
    /// randomizers run in.
    pub response: Digest,
    pub blocks: Vec<CarriedBlock>,
}

impl Batch {
    /// The batch carrying `blocks`, aggregating their sigils' full
    /// signatures over the roots `roots` has at their counts.
    ///
    /// # Panics
    /// If a signature's response is not a canonical scalar, or `roots` has
    /// no root at a sigil's count, which no block a ledger sequenced holds
    /// (it checks every signature first, at its own roots).
    pub fn from_blocks<B: Borrow<L2Block>>(blocks: &[B], roots: &impl AnchorRoots) -> Self {
        Self {
            response: aggregate_response(
                blocks.iter().flat_map(|block| block.borrow().sigils.iter()),
                roots,
            )
            .expect("anchor roots and canonical responses in signed blocks"),
            blocks: blocks
                .iter()
                .map(|block| CarriedBlock::from(block.borrow()))
                .collect(),
        }
    }

    /// Every sigil the batch carries, in aggregation order.
    pub fn sigils(&self) -> impl Iterator<Item = &PublishedSigil> + Clone {
        self.blocks.iter().flat_map(|block| block.sigils.iter())
    }

    /// Whether [`Self::response`] is the aggregate of valid BIP340
    /// signatures by every sigil of the batch, in order, each over the root
    /// at its count: `roots`' (the ledger's), else the root the batch's
    /// block before that count reached, as the validator signed it. A batch
    /// of exactly one sigil is checked as that sigil's ordinary BIP340
    /// signature. This is the only check of the batch's account signatures:
    /// ingest takes no block from a batch that fails it, and a block's
    /// sigils can be checked only with every other sigil of its batch.
    pub fn verify_accounts(&self, roots: &impl AnchorRoots) -> bool {
        verify_aggregate(self.sigils(), &self.response, &self.with_roots(roots))
    }

    /// Whether every sigil's count has a root to check its signature
    /// against, as [`Self::verify_accounts`] reads them.
    pub fn has_anchor_roots(&self, roots: &impl AnchorRoots) -> bool {
        let roots = self.with_roots(roots);
        self.sigils()
            .all(|sigil| roots.root_at(sigil.anchor).is_some())
    }

    /// `roots`, else the root the batch's block before the count reached.
    fn with_roots<'a>(&'a self, roots: &'a impl AnchorRoots) -> impl AnchorRoots + 'a {
        move |n: u64| {
            roots.root_at(n).or_else(|| {
                (self.blocks.iter())
                    .find(|block| block.ordinal.checked_add(1) == Some(n))
                    .map(|block| block.root)
            })
        }
    }

    /// The batch's DA payload:
    ///
    /// ```text
    /// batch = first_ordinal u64 ‖ response 32 ‖ (len u32 ‖ group+ ‖ root 32 ‖ validator_sig 1637)+
    /// ```
    ///
    /// with integers little-endian, each block's body `group+` exactly as
    /// an L1 bundle's ([`encode_block_body`]), `len` its length, and `root`
    /// the ledger root right after the block. Block `i` has ordinal
    /// `first_ordinal + i`. **Protocol format.** The encoding is unique,
    /// which [`Self::decode`] enforces: at least one block, ordinals
    /// consecutive, each body in its unique form, nothing after the last
    /// block.
    pub fn encode(&self) -> Vec<u8> {
        let first = self.blocks.first().expect("a batch holds a block");
        let mut bytes = first.ordinal.to_le_bytes().to_vec();
        bytes.extend_from_slice(&self.response);
        let mut body = Vec::new();
        for (i, block) in self.blocks.iter().enumerate() {
            assert_eq!(
                Some(block.ordinal),
                first.ordinal.checked_add(i as u64),
                "a batch's ordinals are consecutive"
            );
            body.clear();
            encode_block_body(&mut body, &block.sigils);
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
            bytes.extend_from_slice(&block.root.0);
            bytes.extend_from_slice(&block.signature.to_bytes());
        }
        bytes
    }

    /// [`Self::encode`] for the batch carrying `blocks`
    /// ([`Self::from_blocks`]).
    pub fn encode_blocks<B: Borrow<L2Block>>(blocks: &[B], roots: &impl AnchorRoots) -> Vec<u8> {
        Self::from_blocks(blocks, roots).encode()
    }

    /// The length of [`Self::encode_blocks`] for `blocks`.
    pub fn encoded_len<B: Borrow<L2Block>>(blocks: &[B]) -> usize {
        BATCH_OVERHEAD
            + blocks
                .iter()
                .map(|block| block.borrow().carried_len())
                .sum::<usize>()
    }

    /// A DA payload back into a batch; `None` unless `bytes` is exactly one
    /// batch in its unique [`Self::encode`] form. **Does not check the
    /// signatures or the blocks' contents** — ingest does, the aggregate
    /// included ([`Self::verify_accounts`]).
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (first, rest) = bytes.split_first_chunk::<8>()?;
        let (response, mut rest) = rest.split_first_chunk::<32>()?;
        let first = u64::from_le_bytes(*first);
        let mut blocks = Vec::new();
        while !rest.is_empty() {
            let (len, tail) = rest.split_first_chunk::<4>()?;
            let (body, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
            let (root, tail) = tail.split_first_chunk::<32>()?;
            let (signature, tail) = tail.split_at_checked(SIGNATURE)?;
            blocks.push(CarriedBlock {
                ordinal: first.checked_add(blocks.len() as u64)?,
                sigils: decode_block_body(body)?,
                root: StateRoot(*root),
                signature: xmss::Signature::from_bytes(signature).ok()?,
            });
            rest = tail;
        }
        (!blocks.is_empty()).then_some(Self {
            response: *response,
            blocks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Archival, LedgerConfig, LedgerRef, Pruned};
    use crate::parameters::Consensus;
    use crate::testing::{genesis_roots, sigil, sigil_anchored, test_validator, validator_key};

    fn block(ordinal: u64, sigils: Vec<Sigil>) -> L2Block {
        let key = validator_key(5);
        let root = StateRoot([ordinal as u8; 32]);
        let mut sigils = sigils;
        sigils.sort_by_key(crate::claim::sigil::publication_order);
        let published: Vec<_> = sigils.iter().map(Sigil::published).collect();
        let signature = key
            .sign_block(&NetworkId::unbound(), ordinal, &published, &root)
            .unwrap();
        L2Block {
            ordinal,
            sigils,
            root,
            signature,
        }
    }

    /// A sigil anchored at count `n` (from 2) of a stand-in history whose
    /// raw root there is `[n; 32]`, and the genesis before it ([`roots`]).
    fn anchored(i: u128, n: u8) -> Sigil {
        sigil_anchored(
            i,
            LedgerRef {
                root: [n; 32],
                n: n.into(),
            },
        )
    }

    /// The signed roots of the stand-in history of [`anchored`].
    fn roots(n: u64) -> Option<StateRoot> {
        let root = [u8::try_from(n).ok()?; 32];
        genesis_roots(n).or(Some(StateRoot::of(&LedgerRef { root, n })))
    }

    #[test]
    fn a_batch_round_trips_and_its_encoding_is_unique() {
        let blocks = [block(3, vec![sigil(1), sigil(2)]), block(4, vec![sigil(3)])];
        let bytes = Batch::encode_blocks(&blocks, &roots);
        assert_eq!(bytes.len(), Batch::encoded_len(&blocks));
        let batch = Batch::decode(&bytes).unwrap();
        assert_eq!(
            batch.blocks,
            blocks.iter().map(CarriedBlock::from).collect::<Vec<_>>()
        );
        assert_eq!(
            Some(batch.response),
            aggregate_response(blocks.iter().flat_map(|block| &block.sigils), &roots)
        );
        assert!(batch.verify_accounts(&roots));
        assert_eq!(batch.encode(), bytes);
        assert_eq!(
            L2Block::decode(&blocks[0].encode()),
            Some(blocks[0].clone())
        );

        // Trailing bytes, an empty batch, a length past the payload and a
        // body out of its unique order are all refused.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(Batch::decode(&trailing), None);
        assert_eq!(Batch::decode(&3u64.to_le_bytes()), None);
        assert_eq!(
            Batch::decode(&[&3u64.to_le_bytes()[..], &batch.response].concat()),
            None
        );
        let mut long = bytes.clone();
        long[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Batch::decode(&long), None);
        let mut unordered = block(3, vec![sigil(1), sigil(2)]);
        unordered.sigils.reverse();
        assert_eq!(
            Batch::decode(&Batch::encode_blocks(&[unordered], &roots)),
            None
        );
        // The block count after the first ordinal must not overflow.
        assert_eq!(
            Batch::decode(&Batch::encode_blocks(
                &[block(u64::MAX, vec![sigil(1)])],
                &roots
            ))
            .map(|batch| batch.blocks.len()),
            Some(1)
        );
        let mut overflow = Batch::encode_blocks(&[block(u64::MAX, vec![sigil(1)])], &roots);
        overflow
            .extend_from_slice(&Batch::encode_blocks(&[block(0, vec![sigil(2)])], &roots)[40..]);
        assert_eq!(Batch::decode(&overflow), None);
        // A logged block cut short inside a sigil, or with a byte after
        // its signature, is refused, not read.
        let logged = blocks[1].encode();
        assert_eq!(logged.len(), BLOCK_OVERHEAD + SIGIL_BYTES);
        for cut in [10 + SIGIL_BYTES - 1, logged.len() - 1] {
            assert_eq!(L2Block::decode(&logged[..cut]), None);
        }
        assert_eq!(L2Block::decode(&[&logged[..], &[0]].concat()), None);
        // Its sigil's tag widened to 32 bytes is refused.
        let tag_end = 10 + SIGIL_BYTES;
        let widened = [&logged[..tag_end], &[0; 16], &logged[tag_end..]].concat();
        assert_eq!(L2Block::decode(&widened), None);
        let mut empty = block(3, vec![sigil(1)]).encode();
        empty[8..8 + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(L2Block::decode(&empty), None);
    }

    /// The batch layout, rebuilt byte by byte: the first ordinal, the one
    /// aggregate, then each block's length-prefixed body (its anchor groups
    /// alone: no publisher, signature or response), root and validator
    /// signature.
    #[test]
    fn a_batch_is_laid_out_as_documented() {
        let blocks = [
            block(3, vec![anchored(1, 2), anchored(2, 3), anchored(3, 3)]),
            block(4, vec![anchored(4, 2)]),
        ];
        let entry = |sigil: &Sigil| {
            let sigil = sigil.published();
            [
                &sigil.pubkey.to_bytes()[..],
                &sigil.msg.0,
                &sigil.nonce,
                &sigil.t,
            ]
            .concat()
        };
        let carried = |block: &L2Block, body: Vec<u8>| {
            [
                &(body.len() as u32).to_le_bytes()[..],
                &body,
                &block.root.0,
                &block.signature.to_bytes(),
            ]
            .concat()
        };
        let [a, b, c] = &blocks[0].sigils[..] else {
            panic!("three sigils")
        };
        let first = carried(
            &blocks[0],
            [
                &2u64.to_le_bytes()[..],
                &[1],
                &entry(a),
                &3u64.to_le_bytes(),
                &[2],
                &entry(b),
                &entry(c),
            ]
            .concat(),
        );
        let second = carried(
            &blocks[1],
            [&2u64.to_le_bytes()[..], &[1], &entry(&blocks[1].sigils[0])].concat(),
        );
        let response =
            aggregate_response(blocks.iter().flat_map(|block| &block.sigils), &roots).unwrap();
        let expected = [&3u64.to_le_bytes()[..], &response, &first, &second].concat();
        assert_eq!(Batch::encode_blocks(&blocks, &roots), expected);
        assert_eq!(expected.len(), Batch::encoded_len(&blocks));
        // Two groups of a block of three and one of a block of one.
        assert_eq!(
            expected.len(),
            BATCH_OVERHEAD + 2 * CARRIED_BLOCK_OVERHEAD + 3 * GROUP_HEADER_BYTES + 4 * 112
        );
        // A sigil in an anchor group of its own costs the most.
        assert_eq!(
            blocks[1].carried_len(),
            CARRIED_BLOCK_OVERHEAD + CARRIED_SIGIL_BYTES
        );
        assert_eq!(BATCH_OVERHEAD, 40);
        // #318's 1,673 bytes a block besides its groups ("Sigil bundle").
        assert_eq!(CARRIED_BLOCK_OVERHEAD, 1673);
        assert_eq!(BLOCK_OVERHEAD, 1679);
        assert_eq!(blocks[0].encode().len(), BLOCK_OVERHEAD + 3 * SIGIL_BYTES);
        assert_eq!(CARRIED_SIGIL_BYTES, 121);
    }

    /// The aggregate is the batch's: the order its randomizers run in is
    /// every block's sigils in turn, and nothing short of the whole batch
    /// verifies against it.
    #[test]
    fn a_batch_aggregate_covers_every_sigil_of_every_block_in_order() {
        let blocks = [
            block(3, vec![sigil(1), sigil(2)]),
            block(4, vec![sigil(3), sigil(4)]),
            block(5, vec![sigil(5)]),
        ];
        let batch = Batch::from_blocks(&blocks, &roots);
        assert!(batch.verify_accounts(&roots));

        // An altered response.
        let mut altered = batch.clone();
        altered.response[31] ^= 1;
        assert!(!altered.verify_accounts(&roots));
        // Blocks regrouped into a shorter batch under the original
        // response, from the front, the back or the middle.
        for range in [0..2, 1..3, 1..2] {
            let regrouped = Batch {
                response: batch.response,
                blocks: batch.blocks[range.clone()].to_vec(),
            };
            assert!(!regrouped.verify_accounts(&roots), "blocks {range:?}");
            // Re-encoded, it is still a well-formed batch; only the
            // aggregate refuses it.
            let bytes = regrouped.encode();
            assert_eq!(Batch::decode(&bytes), Some(regrouped.clone()));
            // With its own aggregate, the same blocks do verify: regrouping
            // needs the full signatures.
            assert!(Batch::from_blocks(&blocks[range], &roots).verify_accounts(&roots));
        }
        // The blocks reordered.
        let mut swapped = batch.clone();
        swapped.blocks.swap(0, 1);
        assert!(!swapped.verify_accounts(&roots));
        // A sigil's nonce altered.
        let mut nonce = batch.clone();
        nonce.blocks[1].sigils[0].nonce = sigil(9).published().nonce;
        assert!(!nonce.verify_accounts(&roots));
    }

    /// A batch of one sigil is that sigil's own BIP340 signature, split
    /// into the block's nonce and the batch's response.
    #[test]
    fn a_batch_of_one_sigil_is_its_bip340_signature() {
        let one = block(1, vec![sigil(1)]);
        let batch = Batch::from_blocks(std::slice::from_ref(&one), &roots);
        assert_eq!(batch.response[..], one.sigils[0].sig.0.serialize()[32..]);
        assert!(batch.verify_accounts(&roots));
        let mut altered = batch.clone();
        altered.response = sigil(2).sig.0.serialize()[32..].try_into().unwrap();
        assert!(!altered.verify_accounts(&roots));
        // No sigils never verify, whatever the response.
        let empty = Batch {
            response: [0; 32],
            blocks: Vec::new(),
        };
        assert!(!empty.verify_accounts(&roots));
    }

    #[test]
    fn a_carried_block_counts_only_as_its_validator_signed_it() {
        let b = block(1, vec![sigil(1)]);
        let validator = validator_key(5).service_key();
        let carried = CarriedBlock::from(&b);
        let network = NetworkId::unbound();
        assert!(carried.signed_by(&validator, &network));
        assert!(!carried.signed_by(&validator_key(6).service_key(), &network));
        // The signature is for one network: it counts on no other.
        assert!(!carried.signed_by(&validator, &NetworkId([3; 32])));
        // Its root, its ordinal and its body are each part of what was
        // signed, and nothing else signs the block.
        let forged = CarriedBlock {
            root: StateRoot([9; 32]),
            ..carried.clone()
        };
        assert!(!forged.signed_by(&validator, &network));
        let relabelled = CarriedBlock {
            ordinal: 2,
            ..carried.clone()
        };
        assert!(!relabelled.signed_by(&validator, &network));
        let rebodied = CarriedBlock {
            sigils: vec![sigil(2).published()],
            ..carried.clone()
        };
        assert!(!rebodied.signed_by(&validator, &network));
        let mut grown = carried.clone();
        grown.sigils.push(sigil(2).published());
        assert!(!grown.signed_by(&validator, &network));
    }

    #[test]
    fn accepted_block_matching_binds_the_complete_order_and_header() {
        let mut ledger = Ledger::<Archival>::new(LedgerConfig {
            consensus: Consensus::new(1, 1).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(1)
        });
        let block = ledger
            .sequence_block(&[sigil(1), sigil(2)], &test_validator())
            .unwrap()
            .unwrap();
        let carried = CarriedBlock::from(&block);
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
        let mut changed = carried.clone();
        changed.sigils.pop();
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        changed.sigils.reverse();
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        changed.ordinal = u64::MAX;
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        // The record's sigil-tree leaf does not include the anchor directly;
        // validating the signature must still bind the supplied anchor.
        changed.sigils[0].anchor = 0x11;
        assert_eq!(ledger.carried_block_root(&changed), None);
        // The same block signed by another validator does not match.
        let mut changed = carried.clone();
        changed.signature = validator_key(9)
            .sign_block(
                &ledger.network(),
                carried.ordinal,
                &carried.sigils,
                &carried.root,
            )
            .unwrap();
        assert_eq!(ledger.carried_block_root(&changed), None);
        let later = sigil_anchored(3, ledger.tip());
        ledger
            .sequence_block(&[later], &test_validator())
            .unwrap()
            .unwrap();
        // An archival node can authenticate exact old block replays even
        // after their records leave the retained window.
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
    }

    /// A pruned node confirms a block it no longer keeps by its body digest
    /// alone, and refuses a copy with a sigil removed, added, reordered or
    /// changed, even one the validator signed. A signed copy differing only
    /// in a sigil's nonce is the block.
    #[test]
    fn a_dropped_block_is_confirmed_only_whole() {
        let mut ledger = Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(1, 1).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(1)
        });
        let block = ledger
            .sequence_block(&[sigil(1), sigil(2)], &test_validator())
            .unwrap()
            .unwrap();
        let later = sigil_anchored(3, ledger.tip());
        ledger
            .sequence_block(&[later], &test_validator())
            .unwrap()
            .unwrap();
        let carried = CarriedBlock::from(&block);
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
        let signed = |sigils: Vec<PublishedSigil>| {
            let signature = test_validator()
                .sign_block(&ledger.network(), block.ordinal, &sigils, &block.root)
                .unwrap();
            let copy = CarriedBlock {
                sigils,
                signature,
                ..carried.clone()
            };
            assert!(copy.signed_by(&test_validator().service_key(), &ledger.network()));
            copy
        };
        let removed = signed(carried.sigils[..1].to_vec());
        let mut added = carried.sigils.clone();
        added.push(sigil(4).published());
        let added = signed(added);
        let mut reordered = carried.sigils.clone();
        reordered.reverse();
        let reordered = signed(reordered);
        let mut changed = carried.sigils.clone();
        changed[1].t = [7; 16];
        let changed = signed(changed);
        for copy in [removed, added, reordered, changed] {
            assert_eq!(ledger.carried_block_root(&copy), None);
        }
        let mut renonced = carried.sigils.clone();
        renonced[0].nonce = [7; 32];
        assert_ne!(renonced, carried.sigils);
        let renonced = signed(renonced);
        assert_eq!(ledger.carried_block_root(&renonced), Some(block.root));
    }
}
