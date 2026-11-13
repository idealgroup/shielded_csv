//! Validator-sequenced ledger blocks and the batches that post them to the
//! DA layer.
//!
//! Under [`Sequencing::Validator`](crate::parameters::Sequencing) the
//! validator orders admitted sigils into ledger (L2) blocks itself and signs
//! each block's root at once ([`Ledger::sequence_block`]). Only afterwards
//! does it post the blocks to the DA layer, several at a time, in a
//! [`Batch`]. Every other node, and the validator re-syncing, rebuilds the
//! ledger from batches ([`Ledger::ingest_block`] under that mode): a batched
//! block counts only if it reproduces the root the pinned validator signed.
//!
//! [`Ledger::sequence_block`]: crate::ledger::Ledger::sequence_block
//! [`Ledger::ingest_block`]: crate::ledger::Ledger::ingest_block

use secp256k1::{XOnlyPublicKey, schnorr};

use crate::claim::sigil::{AccountStateCommitment, SIGIL_BYTES, Sigil, Signature};
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::Sequencing;
use crate::resource::id::PublicKey;
use crate::validator::SignedRoot;

/// The first byte of every batch: the payload format, so a batch can
/// never be read as anything else.
pub const BATCH_TAG: u8 = 0xc2;

/// Bytes a block takes besides its sigils: ordinal, publisher, sigil count,
/// root and the validator's signature.
pub const BLOCK_OVERHEAD: usize = 8 + 32 + 2 + 32 + 64;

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
    /// The block's sigils, in the order the validator put them.
    pub sigils: Vec<Sigil>,
    /// The ledger root right after the block, signed by the validator.
    pub root: StateRoot,
    /// The validator's root signature over `root`.
    pub signature: schnorr::Signature,
}

impl L2Block {
    /// The block's root as `validator` signed it, or `None` if the signature
    /// is not `validator`'s.
    pub fn signed_root(&self, validator: &XOnlyPublicKey) -> Option<StateRoot> {
        SignedRoot {
            root: self.root,
            validator: *validator,
            signature: self.signature,
        }
        .checked_root(validator)
    }

    /// This block's encoding inside a batch:
    ///
    /// ```text
    /// ordinal u64 ‖ publisher 32 ‖ count u16 ‖ sigil ×count ‖ root 32 ‖ sig 64
    /// ```
    ///
    /// with integers little-endian and each sigil in its
    /// [`canonical_bytes`](Sigil::canonical_bytes) form. **Protocol format.**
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
                publisher: PublicKey::from_bytes(*publisher).ok()?,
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

impl<I: SigilStore> Ledger<I> {
    /// Whether a complete carried L2 block matches this node's canonical
    /// accepted history. This also checks old blocks, so an exact replay can
    /// update its L1 location after a reorganisation without applying it again.
    pub fn contains_l2_block(&self, block: &L2Block) -> bool {
        if self.config.consensus.sequencing != Sequencing::Validator
            || block.ordinal == 0
            || block.ordinal.checked_add(1) != self.window.leaf_count_of(&block.root.0)
            || self
                .config
                .publisher
                .is_some_and(|key| key != block.publisher)
            || self
                .config
                .validator
                .is_none_or(|key| block.signed_root(&key).is_none())
            || !block.sigils.iter().all(|sigil| sigil.verify(&sigil.sig))
        {
            return false;
        }
        let records: Vec<_> = block
            .sigils
            .iter()
            .map(|sigil| SigilRecord::of(sigil, block.publisher))
            .collect();
        self.complete_block_records(&block.root, &records)
    }
}

/// Consecutive validator-sequenced blocks, posted to the DA layer in one
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub blocks: Vec<L2Block>,
}

impl Batch {
    /// The batch's DA payload:
    ///
    /// ```text
    /// 0xc2 ‖ count u16 ‖ block ×count
    /// ```
    ///
    /// **Protocol format.** The encoding is unique, which [`Self::decode`]
    /// enforces: at least one block, ordinals consecutive, nothing after the
    /// last block.
    pub fn encode(&self) -> Vec<u8> {
        assert!(
            (1..=u16::MAX as usize).contains(&self.blocks.len()),
            "a batch holds 1 to {} blocks",
            u16::MAX
        );
        let mut bytes =
            Vec::with_capacity(3 + self.blocks.iter().map(L2Block::encoded_len).sum::<usize>());
        bytes.push(BATCH_TAG);
        bytes.extend_from_slice(&(self.blocks.len() as u16).to_le_bytes());
        for block in &self.blocks {
            block.encode_into(&mut bytes);
        }
        bytes
    }

    /// The length of [`Self::encode`] for `blocks`.
    pub fn encoded_len(blocks: &[L2Block]) -> usize {
        3 + blocks.iter().map(L2Block::encoded_len).sum::<usize>()
    }

    /// A DA payload back into a batch; `None` unless `bytes` is exactly one
    /// batch in its unique [`Self::encode`] form. **Does not check the
    /// signatures or the blocks' contents** — ingest does.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&tag, rest) = bytes.split_first()?;
        if tag != BATCH_TAG {
            return None;
        }
        let (count, mut rest) = rest.split_first_chunk::<2>()?;
        let count = u16::from_le_bytes(*count) as usize;
        // Every nonempty block requires its fixed fields and at least one
        // sigil. Reject an impossible count before reserving attacker-sized RAM.
        if count == 0 || count > rest.len() / (BLOCK_OVERHEAD + SIGIL_BYTES) {
            return None;
        }
        let mut blocks: Vec<L2Block> = Vec::with_capacity(count);
        for _ in 0..count {
            let (block, tail) = L2Block::decode_from(rest)?;
            if blocks
                .last()
                .is_some_and(|last| last.ordinal.checked_add(1) != Some(block.ordinal))
            {
                return None;
            }
            blocks.push(block);
            rest = tail;
        }
        rest.is_empty().then_some(Self { blocks })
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
        L2Block {
            ordinal,
            publisher: test_publisher().public(),
            sigils,
            root,
            signature: key.sign(root).signature,
        }
    }

    #[test]
    fn a_batch_round_trips_and_its_encoding_is_unique() {
        let batch = Batch {
            blocks: vec![block(3, vec![sigil(1), sigil(2)]), block(4, vec![sigil(3)])],
        };
        let bytes = batch.encode();
        assert_eq!(bytes.len(), Batch::encoded_len(&batch.blocks));
        assert_eq!(Batch::decode(&bytes), Some(batch.clone()));
        assert_eq!(bytes[0], BATCH_TAG);

        // Trailing bytes, a wrong tag, a gap between ordinals, an empty
        // batch and an empty block are all refused.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(Batch::decode(&trailing), None);
        let mut tagged = bytes.clone();
        tagged[0] ^= 1;
        assert_eq!(Batch::decode(&tagged), None);
        let gap = Batch {
            blocks: vec![block(3, vec![sigil(1)]), block(5, vec![sigil(2)])],
        };
        assert_eq!(Batch::decode(&gap.encode()), None);
        assert_eq!(Batch::decode(&[BATCH_TAG, 0, 0]), None);
        let mut empty = block(3, vec![sigil(1)]).encode();
        empty[8 + 32..8 + 32 + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(L2Block::decode(&empty), None);
    }

    #[test]
    fn a_block_s_root_counts_only_under_its_validator() {
        let b = block(1, vec![sigil(1)]);
        let validator = validator_key(5).public();
        assert_eq!(b.signed_root(&validator), Some(b.root));
        assert_eq!(b.signed_root(&validator_key(6).public()), None);
        let mut forged = b.clone();
        forged.root = StateRoot([9; 32]);
        assert_eq!(forged.signed_root(&validator), None);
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
            .sequence_block(
                test_publisher().public(),
                &[sigil(1), sigil(2)],
                &test_validator(),
            )
            .unwrap();
        assert!(ledger.contains_l2_block(&block));
        let mut changed = block.clone();
        changed.sigils.pop();
        assert!(!ledger.contains_l2_block(&changed));
        let mut changed = block.clone();
        changed.sigils.reverse();
        assert!(!ledger.contains_l2_block(&changed));
        let mut changed = block.clone();
        changed.ordinal = u64::MAX;
        assert!(!ledger.contains_l2_block(&changed));
        let mut changed = block.clone();
        // The record's sigil-tree leaf does not include the anchor directly;
        // validating the signature must still bind the supplied anchor.
        changed.sigils[0].anchor = [0x11; 32];
        assert!(!ledger.contains_l2_block(&changed));
        let later = sigil_anchored(3, ledger.root());
        ledger
            .sequence_block(test_publisher().public(), &[later], &test_validator())
            .unwrap();
        // An archival node can authenticate exact old block replays even
        // after their records leave the retained window.
        assert!(ledger.contains_l2_block(&block));
    }
}
