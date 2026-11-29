//! The accepted-sigil log behind the history tree's leaves, block by block.
//!
//! A history leaf commits to a block's sigils only through the block's sigil
//! tree root (see [`history_leaf`](super::history_leaf)), so a node that
//! serves inclusion proofs must keep the preimages: the records of block
//! ordinal `b` are the leaves of the sigil tree whose root that history leaf
//! binds, in accepted order. Alongside each block the log keeps the other two
//! leaf components — the block's DA height and post-block window root —
//! so a served proof can open the leaf without rebuilding old windows.
//!
//! Only [`Archival`](super::Archival) keeps one — a pruned node keeps no
//! records at all. The log grows with the history tree and is truncated with
//! it at the crash-consistency checkpoint (see
//! [`SigilStore::restore`](super::SigilStore::restore)), so the two can never
//! disagree about which blocks were accepted.
//!
//! Beside the records the log keeps, in memory, where each nullifier first
//! landed, so [`SigilLog::find`] reads one record however long the log is.
//! The index is derived from the records alone: built when the log is opened
//! and kept in step by every append and truncation, never written to disk.
//! It holds one entry per distinct nullifier, about 40 bytes and the map's
//! overhead each.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::store::FileStore;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::{
    AccountStateCommitment, PublishedSigil, Sigil, inclusion_leaf, sigil_digest,
};
use crate::hash::Digest;
use crate::ledger::{LedgerRef, StateRoot};
use crate::resource::id::PublicKey;

/// nullifier digest ‖ commitment ‖ anchor root ‖ anchor count ‖ public
/// nonce ‖ publisher, the publisher's bytes zero for the deposit sigil.
const RECORD_LEN: usize = 5 * 32 + 8;

/// Bytes per block-meta record: height ‖ post-block window root ‖ cumulative
/// record count after the block.
const BLOCK_LEN: usize = 4 + 32 + 8;

/// Filenames of the disk-backed log under a ledger's data directory.
const SIGILS_FILE: &str = "sigils";
const BLOCKS_FILE: &str = "sigil_blocks";

/// One accepted sigil, as recorded behind a block's sigil tree: everything the
/// tree leaf's preimage binds ([`inclusion_leaf`] over [`sigil_digest`]).
/// The deposit sigil, which consensus inserts itself, is a record too
/// ([`crate::claim::deposit::deposit_record`]): its nonce is zero and it has
/// no publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigilRecord {
    pub nullifier: Nullifier,
    pub commitment: AccountStateCommitment,
    /// The ledger the sigil's anchor root names: ingest opens the signed
    /// root to it ([`StateRoot::of`] it is the sigil's `anchor`).
    pub anchor: LedgerRef,
    pub nonce: Digest,
    /// The publisher whose signed bundle carried this sigil onto the DA layer
    /// — verified at ingest, so this attribution is cryptographic. `None`
    /// for the deposit sigil, whose leaf holds 32 zero bytes here.
    pub publisher: Option<PublicKey>,
}

impl SigilRecord {
    /// `sigil`'s record, `anchor` the ledger its anchor root names.
    pub fn of(sigil: &Sigil, anchor: LedgerRef, publisher: PublicKey) -> Self {
        Self::published(&sigil.published(), anchor, publisher)
    }

    /// As [`Self::of`], from the published fields.
    pub fn published(sigil: &PublishedSigil, anchor: LedgerRef, publisher: PublicKey) -> Self {
        debug_assert_eq!(
            StateRoot::of(&anchor).digest(),
            sigil.anchor,
            "a record's anchor is the ledger its sigil's anchor names"
        );
        Self {
            nullifier: sigil.nullifier(),
            commitment: sigil.msg,
            anchor,
            nonce: sigil.nonce,
            publisher: Some(publisher),
        }
    }

    /// The sigil digest `ξd` this record names ([`sigil_digest`]).
    pub fn digest(&self) -> Digest {
        sigil_digest(&self.nullifier.0, &self.commitment, &self.anchor)
    }

    /// The block-tree leaf this record hashes to.
    pub fn inclusion_leaf(&self) -> Digest {
        inclusion_leaf(&self.digest(), &self.nonce, self.publisher.as_ref())
    }

    /// Fixed-width serialisation (the on-disk record layout).
    fn to_bytes(self) -> [u8; RECORD_LEN] {
        let mut bytes = [0u8; RECORD_LEN];
        bytes[..32].copy_from_slice(&self.nullifier.0);
        bytes[32..64].copy_from_slice(&self.commitment.0);
        bytes[64..96].copy_from_slice(&self.anchor.root);
        bytes[96..104].copy_from_slice(&self.anchor.n.to_le_bytes());
        bytes[104..136].copy_from_slice(&self.nonce);
        if let Some(publisher) = self.publisher {
            bytes[136..].copy_from_slice(&publisher.to_bytes());
        }
        bytes
    }

    /// Parse a record; `None` if the publisher bytes are neither zero nor a
    /// valid x-only key (a corrupt or foreign file).
    fn from_bytes(bytes: &[u8; RECORD_LEN]) -> Option<Self> {
        let mut nullifier = [0u8; 32];
        nullifier.copy_from_slice(&bytes[..32]);
        let mut commitment = [0u8; 32];
        commitment.copy_from_slice(&bytes[32..64]);
        let mut publisher = [0u8; 32];
        publisher.copy_from_slice(&bytes[136..]);
        Some(Self {
            nullifier: Nullifier(nullifier),
            commitment: AccountStateCommitment(commitment),
            anchor: LedgerRef {
                root: bytes[64..96].try_into().expect("32-byte anchor root"),
                n: u64::from_le_bytes(bytes[96..104].try_into().expect("8-byte count")),
            },
            nonce: bytes[104..136].try_into().expect("32-byte nonce"),
            publisher: if publisher == [0; 32] {
                None
            } else {
                Some(PublicKey::from_bytes(publisher).ok()?)
            },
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

/// Block-structured log of accepted sigils, one entry per history tree leaf:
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

/// Records read at a time when a pass is made over the whole log.
const SCAN_CHUNK: usize = 4096;

/// See the module docs.
pub struct SigilLog {
    backing: Backing,
    /// The flat record index of each nullifier's first accepted sigil.
    first: HashMap<Nullifier, u64>,
    /// Sorted later landings, allocated only for nullifiers that recur.
    later: HashMap<Nullifier, Vec<u64>>,
    /// Records read one at a time, counted so a test can hold a lookup to
    /// its cost.
    #[cfg(test)]
    reads: std::cell::Cell<u64>,
}

fn index_occurrence(
    first: &mut HashMap<Nullifier, u64>,
    later: &mut HashMap<Nullifier, Vec<u64>>,
    nullifier: Nullifier,
    flat: u64,
) {
    use std::collections::hash_map::Entry;
    match first.entry(nullifier) {
        Entry::Vacant(entry) => {
            entry.insert(flat);
        }
        Entry::Occupied(_) => later.entry(nullifier).or_default().push(flat),
    }
}

impl Default for SigilLog {
    fn default() -> Self {
        Self::over(Backing::Mem {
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

    fn over(backing: Backing) -> Self {
        Self {
            backing,
            first: HashMap::new(),
            later: HashMap::new(),
            #[cfg(test)]
            reads: std::cell::Cell::new(0),
        }
    }

    /// Open (creating if absent) the disk-backed log under `dir`, indexing
    /// the records it holds: one pass over the file, here and not on the
    /// first lookup, which a node serves under its ledger's lock.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let records = FileStore::open(&dir.join(SIGILS_FILE))?;
        let mut first = HashMap::new();
        let mut later = HashMap::new();
        let mut next = 0u64;
        loop {
            let chunk = records.read_range(next, SCAN_CHUNK)?;
            for (flat, bytes) in (next..).zip(&chunk) {
                // A record that does not parse is no sigil's: `get` gives
                // nothing for it either.
                if let Some(record) = SigilRecord::from_bytes(bytes) {
                    index_occurrence(&mut first, &mut later, record.nullifier, flat);
                }
            }
            next += chunk.len() as u64;
            if chunk.len() < SCAN_CHUNK {
                break;
            }
        }
        Ok(Self {
            first,
            later,
            ..Self::over(Backing::File {
                records,
                blocks: FileStore::open(&dir.join(BLOCKS_FILE))?,
            })
        })
    }

    /// Number of sigils recorded, across all blocks.
    pub fn len(&self) -> u64 {
        match &self.backing {
            Backing::Mem { records, .. } => records.len() as u64,
            Backing::File { records, .. } => records.count(),
        }
    }

    /// Number of blocks recorded — equal to the history tree's leaf count.
    pub fn blocks(&self) -> u64 {
        match &self.backing {
            Backing::Mem { blocks, .. } => blocks.len() as u64,
            Backing::File { blocks, .. } => blocks.count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The sigil at flat record index `index`.
    pub fn get(&self, index: u64) -> Option<SigilRecord> {
        #[cfg(test)]
        self.reads.set(self.reads.get() + 1);
        match &self.backing {
            Backing::Mem { records, .. } => records.get(usize::try_from(index).ok()?).copied(),
            Backing::File { records, .. } => {
                SigilRecord::from_bytes(&records.read_at(index).ok().flatten()?)
            }
        }
    }

    fn meta(&self, ordinal: u64) -> Option<BlockMeta> {
        match &self.backing {
            Backing::Mem { blocks, .. } => blocks.get(usize::try_from(ordinal).ok()?).copied(),
            Backing::File { blocks, .. } => Some(BlockMeta::from_bytes(
                &blocks.read_at(ordinal).ok().flatten()?,
            )),
        }
    }

    /// The block's DA height and post-block window root — the history-leaf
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

    /// The block holding flat record index `flat`: the first whose records
    /// end past it, by bisection over the blocks' cumulative ends. `None`
    /// for a record no block accounts for.
    fn block_of(&self, flat: u64) -> Option<u64> {
        let (mut low, mut high) = (0, self.blocks());
        while low < high {
            let middle = low + (high - low) / 2;
            if self.meta(middle)?.end <= flat {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        (low < self.blocks()).then_some(low)
    }

    /// The *first* accepted sigil spending `nullifier`, with its block ordinal
    /// and its leaf index within that block. A nullifier can legitimately
    /// recur once it has aged out of the uniqueness window `B`, so the
    /// earliest occurrence is the one that answers "when did this first
    /// land?".
    ///
    /// Answered from the index of first landings: a nullifier never accepted
    /// reads nothing from the log, and one that was reads its record and the
    /// logarithm of the block count in block boundaries. A wallet waiting for
    /// its sigil asks for one that has not landed, over and over, so a miss
    /// must not cost a pass over the log.
    pub fn find(&self, nullifier: &Nullifier) -> Option<(u64, u32, SigilRecord)> {
        self.find_from(nullifier, 0)
    }

    /// First occurrence at or after the given history ordinal.
    pub fn find_from(
        &self,
        nullifier: &Nullifier,
        ordinal: u64,
    ) -> Option<(u64, u32, SigilRecord)> {
        let first = *self.first.get(nullifier)?;
        let lower = match ordinal.checked_sub(1) {
            Some(previous) => self.meta(previous)?.end,
            None => 0,
        };
        let flat = if first >= lower {
            first
        } else {
            let later = self.later.get(nullifier)?;
            *later.get(later.partition_point(|flat| *flat < lower))?
        };
        let record = self
            .get(flat)
            .filter(|record| &record.nullifier == nullifier)?;
        let ordinal = self.block_of(flat)?;
        let start = self.block_range(ordinal)?.start;
        let index = u32::try_from(flat.checked_sub(start)?).ok()?;
        Some((ordinal, index, record))
    }

    /// Append one nullifier-bearing block's accepted sigils, with the height
    /// and post-block window root its history leaf binds.
    pub fn push_block(&mut self, height: u32, smt_root: &Digest, records: &[SigilRecord]) {
        let start = self.len();
        let meta = BlockMeta {
            height,
            smt_root: *smt_root,
            end: start + records.len() as u64,
        };
        for (flat, record) in (start..).zip(records) {
            index_occurrence(&mut self.first, &mut self.later, record.nullifier, flat);
        }
        match &mut self.backing {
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
    /// rollback that keeps the log in step with the history tree.
    pub fn truncate(&mut self, records: u64, blocks: u64) -> io::Result<()> {
        if records > self.len() || blocks > self.blocks() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sigil checkpoint exceeds the stored records or metadata; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            ));
        }
        match &mut self.backing {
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
        // A first landing among the records cut is no landing any more, and
        // it was the first: no earlier record carries its nullifier.
        self.first.retain(|_, flat| *flat < records);
        self.later.retain(|_, occurrences| {
            occurrences.truncate(occurrences.partition_point(|flat| *flat < records));
            !occurrences.is_empty()
        });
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
        SigilRecord::of(&sigil(i), LedgerRef::genesis(), test_publisher().public())
    }

    fn smt(byte: u8) -> Digest {
        [byte; 32]
    }

    #[test]
    fn records_round_trip_through_their_fixed_width_encoding() {
        let first = record(1);
        assert_eq!(SigilRecord::from_bytes(&first.to_bytes()), Some(first));
        // Distinct sigils never share a record...
        assert_ne!(record(2), first);
        // ...nor do identical sigils from different publishers.
        assert_ne!(
            SigilRecord::of(&sigil(1), LedgerRef::genesis(), publisher_key(9).public()),
            first
        );
        // Bytes that are not a valid x-only publisher key are not a record.
        assert_eq!(SigilRecord::from_bytes(&[0xffu8; RECORD_LEN]), None);
    }

    /// Each field of a record moves its leaf on its own: a proof for one
    /// sigil can never be re-presented as a proof for another, nor
    /// re-attributed to a different publisher.
    #[test]
    fn the_inclusion_leaf_binds_every_field() {
        let a = record(1);
        let leaf = a.inclusion_leaf();
        let b = record(2);
        let mut anchor_n = a;
        anchor_n.anchor.n += 1;
        let mut anchor_root = a;
        anchor_root.anchor.root[0] ^= 1;
        for other in [
            SigilRecord {
                nullifier: b.nullifier,
                ..a
            },
            SigilRecord {
                commitment: b.commitment,
                ..a
            },
            SigilRecord {
                nonce: b.nonce,
                ..a
            },
            SigilRecord {
                publisher: Some(publisher_key(9).public()),
                ..a
            },
            anchor_n,
            anchor_root,
        ] {
            assert_ne!(other.inclusion_leaf(), leaf);
        }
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

    /// The record reads `lookup` makes.
    fn reads_of(log: &SigilLog, lookup: impl FnOnce(&SigilLog)) -> u64 {
        let before = log.reads.get();
        lookup(log);
        log.reads.get() - before
    }

    /// A lookup costs the same however long the log is: a nullifier never
    /// accepted reads no record at all, and one that was reads its own. A
    /// pass over the log here would be a pass under the ledger's lock, for
    /// every wallet asking whether its sigil has landed yet.
    #[test]
    fn a_lookup_reads_one_record_however_long_the_log() {
        let mut log = SigilLog::default();
        let blocks = 300u128;
        for block in 0..blocks {
            let records: Vec<_> = (0..3).map(|i| record(block * 3 + i + 1)).collect();
            log.push_block(block as u32, &smt(1), &records);
        }
        assert_eq!(
            reads_of(&log, |log| assert_eq!(
                log.find(&sigil(5_000).nullifier()),
                None
            )),
            0
        );
        for (i, at) in [(1, (0, 0)), (449, (149, 1)), (900, (299, 2))] {
            let found = (at.0, at.1, record(i));
            assert_eq!(
                reads_of(&log, |log| assert_eq!(
                    log.find(&sigil(i).nullifier()),
                    Some(found)
                )),
                1
            );
        }
    }

    /// The index answers as the scan did: the first landing of a nullifier
    /// that recurs, blocks without records passed over, and nothing for
    /// records a truncation cut, while an earlier landing of the same
    /// nullifier is still found.
    #[test]
    fn the_index_follows_appends_truncation_and_reopening() {
        let dir = std::env::temp_dir().join(format!("sigil-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fill = |log: &mut SigilLog| {
            log.push_block(0, &smt(0), &[]);
            log.push_block(1, &smt(1), &[record(1), record(2)]);
            log.push_block(2, &smt(2), &[]);
            log.push_block(3, &smt(3), &[record(3), record(1), record(4)]);
        };
        let check = |log: &SigilLog| {
            assert_eq!(log.find(&sigil(1).nullifier()), Some((1, 0, record(1))));
            assert_eq!(log.find(&sigil(2).nullifier()), Some((1, 1, record(2))));
            assert_eq!(log.find(&sigil(3).nullifier()), Some((3, 0, record(3))));
            assert_eq!(log.find(&sigil(4).nullifier()), Some((3, 2, record(4))));
            assert_eq!(
                log.find_from(&sigil(1).nullifier(), 2),
                Some((3, 1, record(1)))
            );
            assert_eq!(
                log.find_from(&sigil(1).nullifier(), 3),
                Some((3, 1, record(1)))
            );
            assert_eq!(log.find_from(&sigil(1).nullifier(), 4), None);
            assert_eq!(log.find(&sigil(5).nullifier()), None);
        };
        let mut mem = SigilLog::default();
        fill(&mut mem);
        check(&mem);
        let mut disk = SigilLog::open(&dir).unwrap();
        fill(&mut disk);
        check(&disk);
        // A reopened log indexes what its files hold.
        drop(disk);
        let mut disk = SigilLog::open(&dir).unwrap();
        check(&disk);
        for log in [&mut mem, &mut disk] {
            // Cut the last block: its first landings go, the recurrence of
            // sigil 1 with them, and sigil 1's first landing stays.
            log.truncate(2, 3).unwrap();
            assert_eq!(log.find(&sigil(1).nullifier()), Some((1, 0, record(1))));
            assert_eq!(log.find_from(&sigil(1).nullifier(), 2), None);
            assert_eq!(log.find(&sigil(3).nullifier()), None);
            assert_eq!(log.find(&sigil(4).nullifier()), None);
            // What lands after the cut is found where it lands now.
            log.push_block(7, &smt(7), &[record(4)]);
            assert_eq!(log.find(&sigil(4).nullifier()), Some((3, 0, record(4))));
        }
        drop(disk);
        let disk = SigilLog::open(&dir).unwrap();
        assert_eq!(disk.find(&sigil(4).nullifier()), Some((3, 0, record(4))));
        assert_eq!(disk.find(&sigil(3).nullifier()), None);
        std::fs::remove_dir_all(&dir).unwrap();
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
