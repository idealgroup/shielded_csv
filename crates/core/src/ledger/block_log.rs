//! The retained blocks on disk: an append-only file of bincode
//! [`BlockEntry`]s, oldest first, the last of them the newest history leaf.
//!
//! It follows the crash-consistency pattern of the history MMR and the sigil
//! log: a new block's entry is appended and synced before the sidecar
//! checkpoint that covers it, and [`BlockLog::open`] truncates the file back
//! to the checkpointed length, so an append a crash left uncovered is dropped
//! and the block re-ingested. The sidecar therefore never holds the blocks
//! themselves, and a checkpoint costs O(trail) rather than O(retention).
//!
//! Blocks that fall out of retention stay in the file as a dropped prefix
//! the checkpoint counts. Once that prefix outweighs the retained blocks, the
//! retained blocks are written to a new file, the next *generation*; the
//! sidecar names the generation, so it switches files atomically, and the
//! superseded file is removed only after the sidecar naming its successor is
//! saved. An unbounded-retention archive drops nothing and never rewrites.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{BlockEntry, sync_dir};

/// The block log's crash-consistency checkpoint, saved in the sidecar.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct BlockLogCheckpoint {
    /// Which file holds the log: `blocks.<generation>.log`.
    generation: u64,
    /// Entries in the file. A checkpoint is written only once every retained
    /// block is logged, so the last entry is the newest history leaf.
    entries: u64,
    /// Bytes those entries take; anything past them is uncovered.
    bytes: u64,
    /// Leading entries no longer retained.
    dropped: u64,
}

/// See the module docs.
pub(super) struct BlockLog {
    dir: PathBuf,
    file: File,
    generation: u64,
    /// History ordinal of the file's first entry.
    first: u64,
    entries: u64,
    bytes: u64,
}

fn path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("blocks.{generation}.log"))
}

fn encode<'a>(entries: impl Iterator<Item = &'a BlockEntry>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for entry in entries {
        bytes.extend(
            bincode::serde::encode_to_vec(entry, bincode::config::standard())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        );
    }
    Ok(bytes)
}

fn decode(mut bytes: &[u8]) -> Option<VecDeque<BlockEntry>> {
    let mut entries = VecDeque::new();
    while !bytes.is_empty() {
        let (entry, read) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        entries.push_back(entry);
        bytes = &bytes[read..];
    }
    Some(entries)
}

impl BlockLog {
    /// Open the log under `dir` at `checkpoint`, for a history restored to
    /// `history_leaves` leaves, and return it with the retained blocks.
    pub(super) fn open(
        dir: &Path,
        checkpoint: BlockLogCheckpoint,
        history_leaves: u64,
    ) -> io::Result<(Self, VecDeque<BlockEntry>)> {
        let BlockLogCheckpoint {
            generation,
            entries,
            bytes,
            dropped,
        } = checkpoint;
        // A crash can leave the file a rewrite superseded (after the sidecar
        // moved on) or the one it was writing (before the sidecar did).
        for stale in [generation.checked_sub(1), generation.checked_add(1)]
            .into_iter()
            .flatten()
        {
            match std::fs::remove_file(path(dir, stale)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let path = path(dir, generation);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let contents = std::fs::read(&path)?;
        let blocks = usize::try_from(bytes)
            .ok()
            .and_then(|bytes| decode(contents.get(..bytes)?))
            .filter(|blocks| blocks.len() as u64 == entries && dropped <= entries);
        let (Some(mut blocks), Some(first)) = (blocks, history_leaves.checked_sub(entries)) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "block log {} does not hold the {entries} checkpointed entries over \
                     {history_leaves} history leaves; this data directory cannot be resumed — \
                     re-sync into a fresh directory",
                    path.display(),
                ),
            ));
        };
        file.set_len(bytes)?;
        file.sync_data()?;
        blocks.drain(..dropped as usize);
        Ok((
            Self {
                dir: dir.to_path_buf(),
                file,
                generation,
                first,
                entries,
                bytes,
            },
            blocks,
        ))
    }

    /// Bring the file in step with the retained `blocks`, the first of them
    /// at history ordinal `start`: append the entries it lacks, or, once the
    /// dropped prefix outweighs the retained blocks, write them as the next
    /// generation. Returns the superseded file, which the caller removes only
    /// after saving the sidecar that names its successor.
    pub(super) fn sync(
        &mut self,
        blocks: &VecDeque<BlockEntry>,
        start: u64,
    ) -> io::Result<Option<PathBuf>> {
        let end = self.first + self.entries;
        // `start > end` only if blocks left retention before they were ever
        // logged, which a rewrite also repairs.
        if start <= end && start - self.first <= blocks.len() as u64 {
            let new = blocks.range((end - start) as usize..);
            if new.len() == 0 {
                return Ok(None);
            }
            let count = new.len() as u64;
            let bytes = encode(new)?;
            self.file.seek(SeekFrom::Start(self.bytes))?;
            self.file.write_all(&bytes)?;
            self.file.sync_data()?;
            self.entries += count;
            self.bytes += bytes.len() as u64;
            return Ok(None);
        }
        let bytes = encode(blocks.iter())?;
        let generation = self.generation.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "block log generation overflows")
        })?;
        let mut file = File::create(path(&self.dir, generation))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        sync_dir(&self.dir)?;
        let superseded = path(&self.dir, self.generation);
        self.file = file;
        self.generation = generation;
        self.first = start;
        self.entries = blocks.len() as u64;
        self.bytes = bytes.len() as u64;
        Ok(Some(superseded))
    }

    /// The checkpoint of a synced log whose retained blocks start at history
    /// ordinal `start`.
    pub(super) fn checkpoint(&self, start: u64) -> BlockLogCheckpoint {
        BlockLogCheckpoint {
            generation: self.generation,
            entries: self.entries,
            bytes: self.bytes,
            dropped: start - self.first,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_maximum_generation_is_refused_without_overflowing() {
        let dir = std::env::temp_dir().join("scsv_block_generation_bounds_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let checkpoint = BlockLogCheckpoint {
            generation: u64::MAX,
            entries: 1,
            bytes: 1,
            dropped: 0,
        };
        let Err(error) = BlockLog::open(&dir, checkpoint, 1) else {
            panic!("a missing checkpointed generation must be refused");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let (mut log, _) = BlockLog::open(
            &dir,
            BlockLogCheckpoint {
                generation: u64::MAX,
                ..BlockLogCheckpoint::default()
            },
            0,
        )
        .unwrap();
        let error = log.sync(&VecDeque::new(), 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("generation overflows"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
