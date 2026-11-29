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
//! and the validator's signature is the only one over a block. The ledger
//! leaves attribute a block's sigils to the validator's key.
//!
//! [`Ledger::sequence_block`]: crate::ledger::Ledger::sequence_block
//! [`Ledger::ingest_block`]: crate::ledger::Ledger::ingest_block

use std::borrow::Borrow;

use secp256k1::{XOnlyPublicKey, schnorr};

use crate::claim::sigil::{
    AccountStateCommitment, PublishedSigil, SIGIL_BYTES, Sigil, Signature, aggregate_response,
    decode_block_body, encode_block_body, encoded_block_body_len, strictly_ordered,
    verify_aggregate,
};
use crate::hash::Digest;
use crate::ledger::accumulator::AppendOnlyAccumulator;
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::{NetworkId, Sequencing};
use crate::resource::id::PublicKey;
use crate::validator::verify_block;

/// Bytes a block's [`L2Block::encode`] takes besides its sigils: ordinal,
/// sigil count, root and the validator's signature.
pub const BLOCK_OVERHEAD: usize = 8 + 2 + 32 + 64;

/// Bytes a [`Batch`] takes besides its blocks: the first block's ordinal and
/// the batch's aggregate response.
pub const BATCH_OVERHEAD: usize = 8 + 32;

/// Bytes a block takes in a [`Batch`] besides its anchor groups and sigil
/// entries: its body's length, its root, and the validator's signature. No
/// publisher key or signature: the validator is the publisher. No response:
/// the batch holds the one aggregate.
pub const CARRIED_BLOCK_OVERHEAD: usize = 4 + 32 + 64;

/// The most bytes one sigil adds to a [`Batch`]: its entry (nullifier,
/// commitment, nonce), in an anchor group of its own (anchor, count).
pub const CARRIED_SIGIL_BYTES: usize = 32 + 1 + 32 + 32 + 32;

/// The most sigils one block holds: what its `u16` count can name.
pub const MAX_BLOCK_SIGILS: usize = u16::MAX as usize;

/// One validator-sequenced ledger block, as the validator signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L2Block {
    /// The block's leaf index in the history tree: the first block after
    /// genesis is ordinal 1. Under validator sequencing it is also the
    /// block's height, the height component of its history leaf.
    pub ordinal: u64,
    /// The block's sigils, in publication order (by anchor, then nullifier).
    pub sigils: Vec<Sigil>,
    /// The ledger root right after the block.
    pub root: StateRoot,
    /// The validator's signature over the block: its network, ordinal,
    /// body and root ([`verify_block`]).
    pub signature: schnorr::Signature,
}

impl L2Block {
    /// The block's record in the publisher's log:
    ///
    /// ```text
    /// ordinal u64 ‖ count u16 ‖ sigil ×count ‖ root 32 ‖ sig 64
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
        bytes.extend_from_slice(&self.signature.serialize());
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

    /// Whether every sigil's own BIP340 signature verifies: what stands in
    /// for a batch aggregate when a block is replayed from a record that
    /// holds the full signatures (see [`Ledger::apply_block`]).
    pub fn verify_accounts(&self) -> bool {
        self.sigils.iter().all(|sigil| sigil.verify(&sigil.sig))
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
            let (pubkey, entry) = entry.split_first_chunk::<32>()?;
            let (msg, entry) = entry.split_first_chunk::<32>()?;
            let (anchor, sig) = entry.split_first_chunk::<32>()?;
            secp256k1::Scalar::from_be_bytes(sig[32..].try_into().ok()?).ok()?;
            sigils.push(Sigil {
                pubkey: PublicKey::from_bytes(*pubkey).ok()?,
                msg: AccountStateCommitment(*msg),
                anchor: *anchor,
                sig: Signature(schnorr::Signature::from_slice(sig).ok()?),
            });
        }
        let (root, rest) = rest.split_first_chunk::<32>()?;
        let (signature, rest) = rest.split_first_chunk::<64>()?;
        Some((
            Self {
                ordinal: u64::from_le_bytes(*ordinal),
                sigils,
                root: StateRoot(*root),
                signature: schnorr::Signature::from_slice(signature).ok()?,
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
    pub signature: schnorr::Signature,
}

impl CarriedBlock {
    /// Whether `validator` signed this block for `network`: these sigils,
    /// reaching this root, at this ordinal.
    pub fn signed_by(&self, validator: &XOnlyPublicKey, network: &NetworkId) -> bool {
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
            signature: block.signature,
        }
    }
}

impl<I: SigilStore> Ledger<I> {
    /// The root a carried block reached, if the block matches this node's
    /// canonical accepted history: the root at its ordinal, in a block the
    /// pinned validator signed, over exactly its records. This also checks old
    /// blocks, so an exact replay can update its L1 location after a
    /// reorganisation without applying it again.
    ///
    /// The account signatures are not checked here: a block carries no
    /// aggregate of its own. A caller asking whether a DA payload carries the
    /// block also checks the batch it came in ([`Batch::verify_accounts`]),
    /// since ingest takes nothing from a batch whose aggregate fails.
    pub fn carried_block_root(&self, block: &CarriedBlock) -> Option<StateRoot> {
        if self.config.consensus.sequencing != Sequencing::Validator || block.ordinal == 0 {
            return None;
        }
        let root = StateRoot(
            self.window
                .history()
                .get_root_as_of(block.ordinal.checked_add(1)?)?,
        );
        let validator = self.config.validator?;
        if block.root != root
            || !block.signed_by(&validator, &self.network)
            || !strictly_ordered(&block.sigils)
        {
            return None;
        }
        let publisher = PublicKey(validator);
        let records = block
            .sigils
            .iter()
            .map(|sigil| {
                let anchor = self.ledger_ref_of(&StateRoot(sigil.anchor))?;
                Some(SigilRecord::published(sigil, anchor, publisher))
            })
            .collect::<Option<Vec<_>>>()?;
        self.complete_block_records(&root, &records).then_some(root)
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
    /// signatures.
    ///
    /// # Panics
    /// If a signature's response is not a canonical scalar, which no block
    /// a ledger sequenced holds (it checks every signature first).
    pub fn from_blocks<B: Borrow<L2Block>>(blocks: &[B]) -> Self {
        Self {
            response: aggregate_response(
                blocks.iter().flat_map(|block| block.borrow().sigils.iter()),
            )
            .expect("canonical responses in signed blocks"),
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
    /// signatures by every sigil of the batch, in order. A batch of exactly
    /// one sigil is checked as that sigil's ordinary BIP340 signature. This
    /// is the only check of the batch's account signatures: ingest takes no
    /// block from a batch that fails it, and a block's sigils can be checked
    /// only with every other sigil of its batch.
    pub fn verify_accounts(&self) -> bool {
        verify_aggregate(self.sigils(), &self.response)
    }

    /// The batch's DA payload:
    ///
    /// ```text
    /// batch = first_ordinal u64 ‖ response 32 ‖ (len u32 ‖ group+ ‖ root 32 ‖ validator_sig 64)+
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
            bytes.extend_from_slice(&block.signature.serialize());
        }
        bytes
    }

    /// [`Self::encode`] for the batch carrying `blocks`
    /// ([`Self::from_blocks`]).
    pub fn encode_blocks<B: Borrow<L2Block>>(blocks: &[B]) -> Vec<u8> {
        Self::from_blocks(blocks).encode()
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
            let (signature, tail) = tail.split_first_chunk::<64>()?;
            blocks.push(CarriedBlock {
                ordinal: first.checked_add(blocks.len() as u64)?,
                sigils: decode_block_body(body)?,
                root: StateRoot(*root),
                signature: schnorr::Signature::from_slice(signature).ok()?,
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
    use crate::ledger::{Archival, LedgerConfig};
    use crate::parameters::Consensus;
    use crate::testing::{sigil, sigil_anchored, test_validator, validator_key};

    fn block(ordinal: u64, sigils: Vec<Sigil>) -> L2Block {
        let key = validator_key(5);
        let root = StateRoot([ordinal as u8; 32]);
        let mut sigils = sigils;
        sigils.sort_by_key(crate::claim::sigil::publication_order);
        let published: Vec<_> = sigils.iter().map(Sigil::published).collect();
        let signature = key.sign_block(&NetworkId::unbound(), ordinal, &published, &root);
        L2Block {
            ordinal,
            sigils,
            root,
            signature,
        }
    }

    fn anchored(i: u128, anchor: u8) -> Sigil {
        sigil_anchored(i, StateRoot([anchor; 32]))
    }

    #[test]
    fn a_batch_round_trips_and_its_encoding_is_unique() {
        let blocks = [block(3, vec![sigil(1), sigil(2)]), block(4, vec![sigil(3)])];
        let bytes = Batch::encode_blocks(&blocks);
        assert_eq!(bytes.len(), Batch::encoded_len(&blocks));
        let batch = Batch::decode(&bytes).unwrap();
        assert_eq!(
            batch.blocks,
            blocks.iter().map(CarriedBlock::from).collect::<Vec<_>>()
        );
        assert_eq!(
            Some(batch.response),
            aggregate_response(blocks.iter().flat_map(|block| &block.sigils))
        );
        assert!(batch.verify_accounts());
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
        assert_eq!(Batch::decode(&Batch::encode_blocks(&[unordered])), None);
        // The block count after the first ordinal must not overflow.
        assert_eq!(
            Batch::decode(&Batch::encode_blocks(&[block(u64::MAX, vec![sigil(1)])]))
                .map(|batch| batch.blocks.len()),
            Some(1)
        );
        let mut overflow = Batch::encode_blocks(&[block(u64::MAX, vec![sigil(1)])]);
        overflow.extend_from_slice(&Batch::encode_blocks(&[block(0, vec![sigil(2)])])[40..]);
        assert_eq!(Batch::decode(&overflow), None);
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
            block(3, vec![anchored(1, 1), anchored(2, 2), anchored(3, 2)]),
            block(4, vec![anchored(4, 1)]),
        ];
        let entry = |sigil: &Sigil| {
            let sigil = sigil.published();
            [&sigil.pubkey.to_bytes()[..], &sigil.msg.0, &sigil.nonce].concat()
        };
        let carried = |block: &L2Block, body: Vec<u8>| {
            [
                &(body.len() as u32).to_le_bytes()[..],
                &body,
                &block.root.0,
                &block.signature.serialize(),
            ]
            .concat()
        };
        let [a, b, c] = &blocks[0].sigils[..] else {
            panic!("three sigils")
        };
        let first = carried(
            &blocks[0],
            [
                &[1; 32][..],
                &[1],
                &entry(a),
                &[2; 32],
                &[2],
                &entry(b),
                &entry(c),
            ]
            .concat(),
        );
        let second = carried(
            &blocks[1],
            [&[1; 32][..], &[1], &entry(&blocks[1].sigils[0])].concat(),
        );
        let response = aggregate_response(blocks.iter().flat_map(|block| &block.sigils)).unwrap();
        let expected = [&3u64.to_le_bytes()[..], &response, &first, &second].concat();
        assert_eq!(Batch::encode_blocks(&blocks), expected);
        assert_eq!(expected.len(), Batch::encoded_len(&blocks));
        // Two groups of a block of three and one of a block of one.
        assert_eq!(
            expected.len(),
            BATCH_OVERHEAD + 2 * CARRIED_BLOCK_OVERHEAD + 3 * 33 + 4 * 96
        );
        // A sigil in an anchor group of its own costs the most.
        assert_eq!(
            blocks[1].carried_len(),
            CARRIED_BLOCK_OVERHEAD + CARRIED_SIGIL_BYTES
        );
        assert_eq!(BATCH_OVERHEAD, 40);
        assert_eq!(CARRIED_BLOCK_OVERHEAD, 100);
        assert_eq!(BLOCK_OVERHEAD, 106);
        assert_eq!(blocks[0].encode().len(), BLOCK_OVERHEAD + 3 * SIGIL_BYTES);
        assert_eq!(CARRIED_SIGIL_BYTES, 129);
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
        let batch = Batch::from_blocks(&blocks);
        assert!(batch.verify_accounts());

        // An altered response.
        let mut altered = batch.clone();
        altered.response[31] ^= 1;
        assert!(!altered.verify_accounts());
        // Blocks regrouped into a shorter batch under the original
        // response, from the front, the back or the middle.
        for range in [0..2, 1..3, 1..2] {
            let regrouped = Batch {
                response: batch.response,
                blocks: batch.blocks[range.clone()].to_vec(),
            };
            assert!(!regrouped.verify_accounts(), "blocks {range:?}");
            // Re-encoded, it is still a well-formed batch; only the
            // aggregate refuses it.
            let bytes = regrouped.encode();
            assert_eq!(Batch::decode(&bytes), Some(regrouped.clone()));
            // With its own aggregate, the same blocks do verify: regrouping
            // needs the full signatures.
            assert!(Batch::from_blocks(&blocks[range]).verify_accounts());
        }
        // The blocks reordered.
        let mut swapped = batch.clone();
        swapped.blocks.swap(0, 1);
        assert!(!swapped.verify_accounts());
        // A sigil's nonce altered.
        let mut nonce = batch.clone();
        nonce.blocks[1].sigils[0].nonce = sigil(9).published().nonce;
        assert!(!nonce.verify_accounts());
    }

    /// A batch of one sigil is that sigil's own BIP340 signature, split
    /// into the block's nonce and the batch's response.
    #[test]
    fn a_batch_of_one_sigil_is_its_bip340_signature() {
        let one = block(1, vec![sigil(1)]);
        let batch = Batch::from_blocks(std::slice::from_ref(&one));
        assert_eq!(batch.response[..], one.sigils[0].sig.0.serialize()[32..]);
        assert!(batch.verify_accounts());
        let mut altered = batch.clone();
        altered.response = sigil(2).sig.0.serialize()[32..].try_into().unwrap();
        assert!(!altered.verify_accounts());
        // No sigils never verify, whatever the response.
        let empty = Batch {
            response: [0; 32],
            blocks: Vec::new(),
        };
        assert!(!empty.verify_accounts());
    }

    #[test]
    fn a_carried_block_counts_only_as_its_validator_signed_it() {
        let b = block(1, vec![sigil(1)]);
        let validator = validator_key(5).public();
        let carried = CarriedBlock::from(&b);
        let network = NetworkId::unbound();
        assert!(carried.signed_by(&validator, &network));
        assert!(!carried.signed_by(&validator_key(6).public(), &network));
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
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(1)
        });
        let block = ledger
            .sequence_block(&[sigil(1), sigil(2)], &test_validator())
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
        changed.sigils[0].anchor = [0x11; 32];
        assert_eq!(ledger.carried_block_root(&changed), None);
        // The same block signed by another validator does not match.
        let mut changed = carried.clone();
        changed.signature = validator_key(9).sign_block(
            &ledger.network(),
            carried.ordinal,
            &carried.sigils,
            &carried.root,
        );
        assert_eq!(ledger.carried_block_root(&changed), None);
        let later = sigil_anchored(3, ledger.root());
        ledger.sequence_block(&[later], &test_validator()).unwrap();
        // An archival node can authenticate exact old block replays even
        // after their records leave the retained window.
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
    }
}
