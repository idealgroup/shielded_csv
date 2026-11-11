//! The accepted-sigil log behind the history MMR's leaves, block by block.
//!
//! A history leaf commits to a block's sigils only through the block's sigil
//! tree root (see [`history_leaf`](super::history_leaf)), so a node that
//! serves inclusion proofs must keep the preimages: the records of block
//! ordinal `b` are the leaves of the sigil tree whose root that history leaf
//! binds, in accepted order. Alongside each block the log keeps the other two
//! leaf components — the block's DA height and post-block window SMT root —
//! so a served proof can open the leaf without rebuilding old windows.
//!
//! Only [`Archival`](super::Archival) keeps one — a pruned node keeps no
//! records at all. The log grows with the history MMR and is truncated with
//! it at the crash-consistency checkpoint (see
//! [`SigilStore::restore`](super::SigilStore::restore)), so the two can never
//! disagree about which blocks were accepted.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::store::FileStore;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::{AccountStateCommitment, Sigil, Signature, inclusion_leaf};
use crate::hash::Digest;
use crate::resource::id::PublicKey;

/// Bytes per sigil record: nullifier ‖ account-state commitment ‖ Schnorr
/// signature ‖ publisher x-only key — exactly the
/// inclusion-leaf preimage.
const RECORD_LEN: usize = 32 + 32 + 64 + 32;

/// Bytes per block-meta record: height ‖ post-block SMT root ‖ cumulative
/// record count after the block.
const BLOCK_LEN: usize = 4 + 32 + 8;

/// Filenames of the disk-backed log under a ledger's data directory.
const SIGILS_FILE: &str = "sigils";
const BLOCKS_FILE: &str = "sigil_blocks";

/// One accepted sigil, as recorded behind a block's sigil tree: everything the
/// tree leaf's preimage binds ([`inclusion_leaf`]).
///
/// This is the sigil minus its `pubkey`/`anchor` typing, plus the identity that
/// published it: the nullifier *is* the x-only pubkey's 32 bytes, and the anchor
/// is authenticated by the sigil's signature but not part of the leaf (see
/// [`inclusion_leaf`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigilRecord {
    pub nullifier: Nullifier,
    pub commitment: AccountStateCommitment,
    pub signature: Signature,
    /// The publisher whose signed bundle carried this sigil onto the DA layer
    /// — verified at ingest, so this attribution is cryptographic.
    pub publisher: PublicKey,
}

impl SigilRecord {
    pub fn of(sigil: &Sigil, publisher: PublicKey) -> Self {
        Self {
            nullifier: sigil.nullifier(),
            commitment: sigil.msg,
            signature: sigil.sig,
            publisher,
        }
    }

    /// The block-tree leaf this record hashes to.
    pub fn inclusion_leaf(&self) -> Digest {
        inclusion_leaf(
            &self.nullifier,
            &self.commitment,
            &self.signature,
            &self.publisher,
        )
    }

    /// Fixed-width serialisation (the on-disk record layout).
    fn to_bytes(self) -> [u8; RECORD_LEN] {
        let mut bytes = [0u8; RECORD_LEN];
        bytes[..32].copy_from_slice(&self.nullifier.0);
        bytes[32..64].copy_from_slice(&self.commitment.0);
        bytes[64..128].copy_from_slice(&self.signature.0.serialize());
        bytes[128..].copy_from_slice(&self.publisher.to_bytes());
        bytes
    }

    /// Parse a record; `None` if the publisher bytes are not a valid x-only
    /// key (a corrupt or foreign file).
    ///
    /// A BIP340 *signature*, by contrast, is 64 opaque bytes with no
    /// well-formedness check at parse time, so a corrupt signature yields a
    /// *wrong* record rather than a parse error — which is caught where it
    /// matters, because its [`Self::inclusion_leaf`] then fails to match the
    /// block's sigil root and the proof simply does not verify.
    fn from_bytes(bytes: &[u8; RECORD_LEN]) -> Option<Self> {
        let mut nullifier = [0u8; 32];
        nullifier.copy_from_slice(&bytes[..32]);
        let mut commitment = [0u8; 32];
        commitment.copy_from_slice(&bytes[32..64]);
        let mut publisher = [0u8; 32];
        publisher.copy_from_slice(&bytes[128..]);
        Some(Self {
            nullifier: Nullifier(nullifier),
            commitment: AccountStateCommitment(commitment),
            signature: Signature(
                secp256k1::schnorr::Signature::from_slice(&bytes[64..128])
                    .expect("64 bytes is a BIP340 signature"),
            ),
            publisher: PublicKey::from_bytes(publisher).ok()?,
        })
    }
}

/// Per-block metadata: the non-sigil components of the block's history leaf,
/// plus where the block's records end in the flat record stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockMeta {
    height: u32,
    smt_root: Digest,
    /// Cumulative record count after this block; the block's records are
    /// `[previous end, end)`.
    end: u64,
}

impl BlockMeta {
    fn to_bytes(self) -> [u8; BLOCK_LEN] {
        let mut bytes = [0u8; BLOCK_LEN];
        bytes[..4].copy_from_slice(&self.height.to_le_bytes());
        bytes[4..36].copy_from_slice(&self.smt_root);
        bytes[36..].copy_from_slice(&self.end.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8; BLOCK_LEN]) -> Self {
        let mut smt_root = [0u8; 32];
        smt_root.copy_from_slice(&bytes[4..36]);
        Self {
            height: u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")),
            smt_root,
            end: u64::from_le_bytes(bytes[36..].try_into().expect("8 bytes")),
        }
    }
}

/// Block-structured log of accepted sigils, one entry per history MMR leaf:
/// in memory (the default) or flat files (disk-backed nodes).
enum Backing {
    Mem {
        records: Vec<SigilRecord>,
        blocks: Vec<BlockMeta>,
    },
    File {
        records: FileStore<RECORD_LEN>,
        blocks: FileStore<BLOCK_LEN>,
    },
}

/// See the module docs.
pub struct SigilLog(Backing);

impl Default for SigilLog {
    fn default() -> Self {
        Self(Backing::Mem {
            records: Vec::new(),
            blocks: Vec::new(),
        })
    }
}

impl SigilLog {
    pub(crate) fn check_files(dir: &Path, records: u64, blocks: u64) -> io::Result<()> {
        FileStore::<RECORD_LEN>::check_file_prefix(&dir.join(SIGILS_FILE), records)?;
        FileStore::<BLOCK_LEN>::check_file_prefix(&dir.join(BLOCKS_FILE), blocks)
    }

    /// Open (creating if absent) the disk-backed log under `dir`.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self(Backing::File {
            records: FileStore::open(&dir.join(SIGILS_FILE))?,
            blocks: FileStore::open(&dir.join(BLOCKS_FILE))?,
        }))
    }

    /// Number of sigils recorded, across all blocks.
    pub fn len(&self) -> u64 {
        match &self.0 {
            Backing::Mem { records, .. } => records.len() as u64,
            Backing::File { records, .. } => records.count(),
        }
    }

    /// Number of blocks recorded — equal to the history MMR's leaf count.
    pub fn blocks(&self) -> u64 {
        match &self.0 {
            Backing::Mem { blocks, .. } => blocks.len() as u64,
            Backing::File { blocks, .. } => blocks.count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The sigil at flat record index `index`.
    pub fn get(&self, index: u64) -> Option<SigilRecord> {
        match &self.0 {
            Backing::Mem { records, .. } => records.get(usize::try_from(index).ok()?).copied(),
            Backing::File { records, .. } => {
                SigilRecord::from_bytes(&records.read_at(index).ok().flatten()?)
            }
        }
    }

    fn meta(&self, ordinal: u64) -> Option<BlockMeta> {
        match &self.0 {
            Backing::Mem { blocks, .. } => blocks.get(usize::try_from(ordinal).ok()?).copied(),
            Backing::File { blocks, .. } => Some(BlockMeta::from_bytes(
                &blocks.read_at(ordinal).ok().flatten()?,
            )),
        }
    }

    /// The block's DA height and post-block window SMT root — the history-leaf
    /// components the records themselves do not carry.
    pub fn block_meta(&self, ordinal: u64) -> Option<(u32, Digest)> {
        self.meta(ordinal).map(|meta| (meta.height, meta.smt_root))
    }

    /// The flat record range of block `ordinal`.
    fn block_range(&self, ordinal: u64) -> Option<std::ops::Range<u64>> {
        let end = self.meta(ordinal)?.end;
        let start = match ordinal.checked_sub(1) {
            Some(prev) => self.meta(prev)?.end,
            None => 0,
        };
        (start <= end).then_some(start..end)
    }

    /// The records of block `ordinal`, in accepted (sigil-tree leaf) order.
    /// `None` on an unknown block or a corrupt boundary.
    pub fn block_records(&self, ordinal: u64) -> Option<Vec<SigilRecord>> {
        self.block_range(ordinal)?.map(|i| self.get(i)).collect()
    }

    /// The *first* accepted sigil spending `nullifier`, with its block ordinal
    /// and its leaf index within that block. Linear scan — demo grade; a real
    /// node would index it. A nullifier can legitimately recur once it has
    /// aged out of the uniqueness window `B`, so the earliest occurrence is
    /// the one that answers "when did this first land?".
    pub fn find(&self, nullifier: &Nullifier) -> Option<(u64, u32, SigilRecord)> {
        (0..self.blocks()).find_map(|ordinal| {
            self.block_range(ordinal)?
                .enumerate()
                .find_map(|(index, record_index)| {
                    self.get(record_index)
                        .filter(|record| &record.nullifier == nullifier)
                        .map(|record| (ordinal, index as u32, record))
                })
        })
    }

    /// Append one nullifier-bearing block's accepted sigils, with the height
    /// and post-block SMT root its history leaf binds.
    pub fn push_block(&mut self, height: u32, smt_root: &Digest, records: &[SigilRecord]) {
        let meta = BlockMeta {
            height,
            smt_root: *smt_root,
            end: self.len() + records.len() as u64,
        };
        match &mut self.0 {
            Backing::Mem { records: r, blocks } => {
                r.extend_from_slice(records);
                blocks.push(meta);
            }
            Backing::File { records: r, blocks } => {
                let bytes: Vec<[u8; RECORD_LEN]> = records.iter().map(|x| x.to_bytes()).collect();
                r.write_at(r.count(), &bytes).expect("sigil log append");
                blocks
                    .write_at(blocks.count(), &[meta.to_bytes()])
                    .expect("sigil block append");
            }
        }
    }

    /// Truncate to `records` sigils in `blocks` blocks — the crash-consistency
    /// rollback that keeps the log in step with the history MMR.
    pub fn truncate(&mut self, records: u64, blocks: u64) -> io::Result<()> {
        if records > self.len() || blocks > self.blocks() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sigil checkpoint exceeds the stored records or metadata; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            ));
        }
        match &mut self.0 {
            Backing::Mem {
                records: r,
                blocks: b,
            } => {
                r.truncate(records as usize);
                b.truncate(blocks as usize);
            }
            Backing::File {
                records: r,
                blocks: b,
            } => {
                // Validate both prefixes before trimming either file.
                r.check_prefix(records)?;
                b.check_prefix(blocks)?;
                r.truncate(records)?;
                b.truncate(blocks)?;
            }
        }
        Ok(())
    }

    /// Validate the saved boundaries before discarding any uncheckpointed
    /// tail. Every block must name a monotone prefix of the saved records.
    pub(crate) fn validate_checkpoint(&self, records: u64, blocks: u64) -> io::Result<()> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "sigil checkpoint has missing records or inconsistent block boundaries; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            )
        };
        if records > self.len() || blocks > self.blocks() {
            return Err(invalid());
        }
        let mut end = 0;
        for ordinal in 0..blocks {
            let meta = self.meta(ordinal).ok_or_else(invalid)?;
            if meta.end < end || meta.end > records {
                return Err(invalid());
            }
            end = meta.end;
        }
        if end != records {
            return Err(invalid());
        }
        Ok(())
    }

    /// Whether the block boundaries account for exactly the recorded sigils:
    /// the last block's cumulative end equals the record count. `false` marks
    /// a corrupt or foreign pair of files.
    pub fn is_consistent(&self) -> bool {
        match self.blocks().checked_sub(1) {
            Some(last) => self.meta(last).is_some_and(|meta| meta.end == self.len()),
            None => self.is_empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::testing::{publisher_key, sigil, test_publisher};

    fn record(i: u128) -> SigilRecord {
        SigilRecord::of(&sigil(i), test_publisher().public())
    }

    fn smt(byte: u8) -> Digest {
        [byte; 32]
    }

    #[test]
    fn records_round_trip_through_their_fixed_width_encoding() {
        let first = record(1);
        assert_eq!(SigilRecord::from_bytes(&first.to_bytes()), Some(first));
        // The record opens exactly the block-tree leaf the ledger folded.
        assert_eq!(
            first.inclusion_leaf(),
            sigil(1).inclusion_leaf(&test_publisher().public())
        );
        // Distinct sigils never share a record...
        assert_ne!(record(2), first);
        // ...nor do identical sigils from different publishers.
        assert_ne!(SigilRecord::of(&sigil(1), publisher_key(9).public()), first);
        // Bytes that are not a valid x-only publisher key are not a record.
        assert_eq!(SigilRecord::from_bytes(&[0xffu8; RECORD_LEN]), None);
    }

    #[test]
    fn blocks_keep_their_boundaries_metadata_and_first_occurrence() {
        let mut log = SigilLog::default();
        assert!(log.is_empty());
        assert!(log.is_consistent());
        log.push_block(5, &smt(1), &[record(1), record(2)]);
        log.push_block(9, &smt(2), &[record(3), record(1)]);
        assert_eq!((log.len(), log.blocks()), (4, 2));
        assert!(log.is_consistent());

        assert_eq!(log.block_meta(0), Some((5, smt(1))));
        assert_eq!(log.block_meta(1), Some((9, smt(2))));
        assert_eq!(log.block_meta(2), None);
        assert_eq!(log.block_records(0), Some(vec![record(1), record(2)]));
        assert_eq!(log.block_records(1), Some(vec![record(3), record(1)]));

        // `find` locates the first occurrence, addressed by block + in-block
        // leaf index.
        assert_eq!(log.find(&sigil(1).nullifier()), Some((0, 0, record(1))));
        assert_eq!(log.find(&sigil(3).nullifier()), Some((1, 0, record(3))));
        assert_eq!(log.find(&sigil(9).nullifier()), None);

        log.truncate(2, 1).unwrap();
        assert_eq!((log.len(), log.blocks()), (2, 1));
        assert!(log.is_consistent());
        assert_eq!(log.find(&sigil(3).nullifier()), None);
    }

    #[test]
    fn inconsistent_boundaries_are_detected() {
        let mut log = SigilLog::default();
        log.push_block(1, &ZERO_DIGEST, &[record(1), record(2)]);
        // Records cut without their block: the boundary no longer matches.
        log.truncate(1, 1).unwrap();
        assert!(!log.is_consistent());
        assert_eq!(log.block_records(0), None);
    }

    #[test]
    fn the_disk_backing_matches_the_in_memory_one() {
        let dir = std::env::temp_dir().join(format!("sigil-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut disk = SigilLog::open(&dir).unwrap();
        disk.push_block(3, &smt(7), &[record(7)]);
        disk.push_block(4, &smt(8), &[record(8), record(9)]);
        // Reopening sees the same blocks...
        let reopened = SigilLog::open(&dir).unwrap();
        assert_eq!((reopened.len(), reopened.blocks()), (3, 2));
        assert!(reopened.is_consistent());
        // ...and they agree with the in-memory backing, block for block.
        let mut mem = SigilLog::default();
        mem.push_block(3, &smt(7), &[record(7)]);
        mem.push_block(4, &smt(8), &[record(8), record(9)]);
        for ordinal in 0..2 {
            assert_eq!(reopened.block_meta(ordinal), mem.block_meta(ordinal));
            assert_eq!(reopened.block_records(ordinal), mem.block_records(ordinal));
        }
        assert_eq!(
            reopened.find(&sigil(8).nullifier()),
            mem.find(&sigil(8).nullifier())
        );

        let mut reopened = reopened;
        reopened.truncate(1, 1).unwrap();
        let after = SigilLog::open(&dir).unwrap();
        assert_eq!((after.len(), after.blocks()), (1, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
