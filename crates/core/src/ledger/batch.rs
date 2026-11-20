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
//! [`Ledger::sequence_block`]: crate::ledger::Ledger::sequence_block
//! [`Ledger::ingest_block`]: crate::ledger::Ledger::ingest_block

use std::borrow::Borrow;

use secp256k1::{XOnlyPublicKey, schnorr};

use crate::claim::sigil::{
    AccountStateCommitment, Bundle, SIGIL_BYTES, Sigil, Signature, aggregate_response,
    decode_bundle, encode_bundle, encoded_bundle_len,
};
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::{NetworkId, Sequencing};
use crate::resource::id::PublicKey;
use crate::validator::verify_block;

/// Bytes a block's [`L2Block::encode`] takes besides its sigils: ordinal,
/// publisher, sigil count, the publisher's bundle signature, root and the
/// validator's signature.
pub const BLOCK_OVERHEAD: usize = 8 + 32 + 2 + 64 + 32 + 64;

/// Bytes a block takes in a [`Batch`] besides its anchor groups and sigil
/// entries: its bundle's length, publisher and signature, its root, and the
/// validator's signature.
pub const CARRIED_BLOCK_OVERHEAD: usize = 4 + 32 + 64 + 32 + 32 + 64;

/// The most bytes one sigil adds to a [`Batch`]: its entry, in an anchor
/// group of its own.
pub const CARRIED_SIGIL_BYTES: usize = 32 + 1 + 32 + 32 + 32;

/// The most sigils one block holds: what its `u16` count can name.
pub const MAX_BLOCK_SIGILS: usize = u16::MAX as usize;

/// One validator-sequenced ledger block, as the validator signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L2Block {
    /// The block's leaf index in the history MMR: the first block after
    /// genesis is ordinal 1. Under validator sequencing it is also the
    /// block's height, the height component of its history leaf.
    pub ordinal: u64,
    /// The publisher that submitted the block's sigils, which the ledger
    /// leaves attribute them to.
    pub publisher: PublicKey,
    /// The block's sigils, in publication order (by anchor, then nullifier).
    pub sigils: Vec<Sigil>,
    /// The publisher's signature over the sigils as a [`Bundle`].
    pub bundle_sig: Signature,
    /// The ledger root right after the block.
    pub root: StateRoot,
    /// The validator's signature over the block: its network, ordinal,
    /// bundle and root ([`verify_block`]).
    pub signature: schnorr::Signature,
}

impl L2Block {
    /// The block's record in the publisher's log:
    ///
    /// ```text
    /// ordinal u64 ‖ publisher 32 ‖ count u16 ‖ sigil ×count ‖ bundle_sig 64 ‖ root 32 ‖ sig 64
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
        bytes.extend_from_slice(&self.publisher.to_bytes());
        bytes.extend_from_slice(&(self.sigils.len() as u16).to_le_bytes());
        for sigil in &self.sigils {
            bytes.extend_from_slice(&sigil.canonical_bytes());
        }
        bytes.extend_from_slice(&self.bundle_sig.0.serialize());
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

    /// The bytes the block takes inside a [`Batch`].
    pub fn carried_len(&self) -> usize {
        4 + encoded_bundle_len(&self.sigils) + 32 + 64
    }

    /// Read one block off the front of `bytes`, returning it and the rest.
    pub fn decode_from(bytes: &[u8]) -> Option<(Self, &[u8])> {
        let (ordinal, rest) = bytes.split_first_chunk::<8>()?;
        let (publisher, rest) = rest.split_first_chunk::<32>()?;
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
        let (bundle_sig, rest) = rest.split_first_chunk::<64>()?;
        let (root, rest) = rest.split_first_chunk::<32>()?;
        let (signature, rest) = rest.split_first_chunk::<64>()?;
        Some((
            Self {
                ordinal: u64::from_le_bytes(*ordinal),
                publisher: PublicKey::from_bytes(*publisher).ok()?,
                sigils,
                bundle_sig: Signature(schnorr::Signature::from_slice(bundle_sig).ok()?),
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

/// A block as a [`Batch`] carries it: its sigils as the publisher's signed
/// bundle, the root right after it, and the validator's signature over all
/// of it. A follower takes the ordinal from the block's place in the batch.
/// Everything the validator signed is here, so the signature is checked as
/// the block is read ([`Self::signed_by`]); that the root is the one the
/// block produces is checked by applying it.
#[derive(Debug, Clone, PartialEq)]
pub struct CarriedBlock {
    pub ordinal: u64,
    pub bundle: Bundle,
    /// The ledger root right after the block, as the validator signed it.
    pub root: StateRoot,
    /// The validator's signature over the block ([`verify_block`]).
    pub signature: schnorr::Signature,
}

impl CarriedBlock {
    /// Whether `validator` signed this block for `network`: this bundle,
    /// reaching this root, at this ordinal.
    pub fn signed_by(&self, validator: &XOnlyPublicKey, network: &NetworkId) -> bool {
        verify_block(
            validator,
            network,
            self.ordinal,
            &self.bundle,
            &self.root,
            &self.signature,
        )
    }
}

impl From<&L2Block> for CarriedBlock {
    fn from(block: &L2Block) -> Self {
        Self {
            ordinal: block.ordinal,
            bundle: Bundle {
                publisher: block.publisher,
                sigils: block.sigils.iter().map(Sigil::published).collect(),
                response: aggregate_response(&block.sigils)
                    .expect("canonical responses in a signed block"),
                sig: block.bundle_sig,
            },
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
    pub fn carried_block_root(&self, block: &CarriedBlock) -> Option<StateRoot> {
        if self.config.consensus.sequencing != Sequencing::Validator || block.ordinal == 0 {
            return None;
        }
        let root = StateRoot(
            self.window
                .history()
                .root_at_leaf_count(block.ordinal.checked_add(1)?)?,
        );
        let bundle = &block.bundle;
        if block.root != root
            || self
                .config
                .validator
                .is_none_or(|key| !block.signed_by(&key, &self.network))
            || self
                .config
                .publisher
                .is_some_and(|key| key != bundle.publisher)
            || !bundle.verify()
        {
            return None;
        }
        let records: Vec<_> = bundle
            .sigils
            .iter()
            .map(|sigil| SigilRecord::published(sigil, bundle.publisher))
            .collect();
        self.complete_block_records(&root, &records).then_some(root)
    }
}

/// Consecutive validator-sequenced blocks, posted to the DA layer in one
/// payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub blocks: Vec<CarriedBlock>,
}

impl Batch {
    /// The batch's DA payload:
    ///
    /// ```text
    /// batch = first_ordinal u64 ‖ (len u32 ‖ bundle ‖ root 32 ‖ validator_sig 64)+
    /// ```
    ///
    /// with integers little-endian, each `bundle` in its [`encode_bundle`]
    /// form, `len` its length, and `root` the ledger root right after the
    /// block. Block `i` has ordinal `first_ordinal + i`.
    /// **Protocol format.** The encoding is unique, which [`Self::decode`]
    /// enforces: at least one block, ordinals consecutive, each bundle in its
    /// unique form, nothing after the last block.
    pub fn encode(&self) -> Vec<u8> {
        let first = self.blocks.first().expect("a batch holds a block");
        let mut bytes = first.ordinal.to_le_bytes().to_vec();
        for (i, block) in self.blocks.iter().enumerate() {
            assert_eq!(
                Some(block.ordinal),
                first.ordinal.checked_add(i as u64),
                "a batch's ordinals are consecutive"
            );
            let bundle = encode_bundle(&block.bundle);
            bytes.extend_from_slice(&(bundle.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&bundle);
            bytes.extend_from_slice(&block.root.0);
            bytes.extend_from_slice(&block.signature.serialize());
        }
        bytes
    }

    /// [`Self::encode`] for the batch carrying `blocks`.
    pub fn encode_blocks<B: Borrow<L2Block>>(blocks: &[B]) -> Vec<u8> {
        Self {
            blocks: blocks
                .iter()
                .map(|block| CarriedBlock::from(block.borrow()))
                .collect(),
        }
        .encode()
    }

    /// The length of [`Self::encode_blocks`] for `blocks`.
    pub fn encoded_len<B: Borrow<L2Block>>(blocks: &[B]) -> usize {
        8 + blocks
            .iter()
            .map(|block| block.borrow().carried_len())
            .sum::<usize>()
    }

    /// A DA payload back into a batch; `None` unless `bytes` is exactly one
    /// batch in its unique [`Self::encode`] form. **Does not check the
    /// signatures or the blocks' contents** — ingest does.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (first, mut rest) = bytes.split_first_chunk::<8>()?;
        let first = u64::from_le_bytes(*first);
        let mut blocks = Vec::new();
        while !rest.is_empty() {
            let (len, tail) = rest.split_first_chunk::<4>()?;
            let (bundle, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
            let (root, tail) = tail.split_first_chunk::<32>()?;
            let (signature, tail) = tail.split_first_chunk::<64>()?;
            blocks.push(CarriedBlock {
                ordinal: first.checked_add(blocks.len() as u64)?,
                bundle: decode_bundle(bundle)?,
                root: StateRoot(*root),
                signature: schnorr::Signature::from_slice(signature).ok()?,
            });
            rest = tail;
        }
        (!blocks.is_empty()).then_some(Self { blocks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Archival, LedgerConfig};
    use crate::parameters::Consensus;
    use crate::testing::{sigil, sigil_anchored, test_publisher, test_validator, validator_key};

    fn block(ordinal: u64, sigils: Vec<Sigil>) -> L2Block {
        let key = validator_key(5);
        let root = StateRoot([ordinal as u8; 32]);
        let mut sigils = sigils;
        sigils.sort_by_key(crate::claim::sigil::publication_order);
        let bundle = test_publisher().sign(sigils.clone());
        let signature = key.sign_block(&NetworkId::unbound(), ordinal, &bundle, &root);
        L2Block {
            ordinal,
            publisher: bundle.publisher,
            sigils,
            bundle_sig: bundle.sig,
            root,
            signature,
        }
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
        assert_eq!(batch.encode(), bytes);
        assert_eq!(
            L2Block::decode(&blocks[0].encode()),
            Some(blocks[0].clone())
        );

        // Trailing bytes, an empty batch, a length past the payload and a
        // bundle out of its unique order are all refused.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(Batch::decode(&trailing), None);
        assert_eq!(Batch::decode(&3u64.to_le_bytes()), None);
        let mut long = bytes.clone();
        long[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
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
        overflow.extend_from_slice(&Batch::encode_blocks(&[block(0, vec![sigil(2)])])[8..]);
        assert_eq!(Batch::decode(&overflow), None);
        let mut empty = block(3, vec![sigil(1)]).encode();
        empty[8 + 32..8 + 32 + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(L2Block::decode(&empty), None);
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
        // Its root, its ordinal and its bundle are each part of what was
        // signed.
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
        let rebundled = CarriedBlock {
            bundle: test_publisher().sign(vec![sigil(2)]),
            ..carried.clone()
        };
        assert!(!rebundled.signed_by(&validator, &network));
    }

    #[test]
    fn accepted_block_matching_binds_the_complete_order_and_header() {
        let mut ledger = Ledger::<Archival>::new(LedgerConfig {
            consensus: Consensus::new(1, 1).with_sequencing(Sequencing::Validator),
            publisher: Some(test_publisher().public()),
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(1)
        });
        let block = ledger
            .sequence_block(&test_publisher(), &[sigil(1), sigil(2)], &test_validator())
            .unwrap();
        let carried = CarriedBlock::from(&block);
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
        let mut changed = carried.clone();
        changed.bundle.sigils.pop();
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        changed.bundle.sigils.reverse();
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        changed.ordinal = u64::MAX;
        assert_eq!(ledger.carried_block_root(&changed), None);
        let mut changed = carried.clone();
        // The record's sigil-tree leaf does not include the anchor directly;
        // validating the signature must still bind the supplied anchor.
        changed.bundle.sigils[0].anchor = [0x11; 32];
        assert_eq!(ledger.carried_block_root(&changed), None);
        // The same sigils re-signed by another publisher do not match.
        let mut changed = carried.clone();
        changed.bundle = crate::testing::publisher_key(9).sign(block.sigils.clone());
        assert_eq!(ledger.carried_block_root(&changed), None);
        let later = sigil_anchored(3, ledger.root());
        ledger
            .sequence_block(&test_publisher(), &[later], &test_validator())
            .unwrap();
        // An archival node can authenticate exact old block replays even
        // after their records leave the retained window.
        assert_eq!(ledger.carried_block_root(&carried), Some(block.root));
    }
}
