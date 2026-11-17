//! A flat file of fixed-size records at dense `u64` indices: the record at
//! index `i` is the `N` bytes at byte offset `i * N`. Reads past the end return
//! `None`; the file length divided by `N` is the record count.
//!
//! Three disk-backed structures share it — the history MMR's node/leaf files
//! (`N = 32`, see [`MmrAccumulator::open`](super::mmr::MmrAccumulator::open))
//! and the sigil log's record and block-meta files (see
//! [`SigilLog`](super::sigil_log::SigilLog)) — so the seek/append/truncate
//! logic has one home.
//!
//! Interior mutability (like ckb's `MemStore`) so the ckb store ops, which
//! take `&Store`, can read and append.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

#[derive(Debug)]
pub(super) struct FileStore<const N: usize> {
    file: RefCell<File>,
}

impl<const N: usize> FileStore<N> {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self {
            file: RefCell::new(file),
        })
    }

    /// Number of `N`-byte records currently stored.
    pub(super) fn count(&self) -> u64 {
        self.file
            .borrow()
            .metadata()
            .map(|m| m.len() / N as u64)
            .unwrap_or(0)
    }

    pub(super) fn read_at(&self, index: u64) -> io::Result<Option<[u8; N]>> {
        let mut file = self.file.borrow_mut();
        let offset = index * N as u64;
        if offset + N as u64 > file.metadata()?.len() {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = [0u8; N];
        file.read_exact(&mut buf)?;
        Ok(Some(buf))
    }

    /// The records from index `start` on, `count` of them or as many as the
    /// file holds, in one read: what a pass over many records costs one
    /// system call for, where [`Self::read_at`] costs several for each.
    pub(super) fn read_range(&self, start: u64, count: usize) -> io::Result<Vec<[u8; N]>> {
        let mut file = self.file.borrow_mut();
        let stored = file.metadata()?.len() / N as u64;
        let count = usize::try_from(stored.saturating_sub(start)).map_or(count, |n| n.min(count));
        let mut bytes = vec![0u8; count * N];
        if count > 0 {
            file.seek(SeekFrom::Start(start * N as u64))?;
            file.read_exact(&mut bytes)?;
        }
        Ok(bytes.as_chunks::<N>().0.to_vec())
    }

    pub(super) fn write_at(&self, index: u64, records: &[[u8; N]]) -> io::Result<()> {
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(index * N as u64))?;
        for record in records {
            file.write_all(record)?;
        }
        // Durability: the sidecar checkpoint's crash-consistency guarantee
        // relies on appended bytes actually reaching disk.
        file.sync_data()?;
        Ok(())
    }

    /// Truncate to `records` `N`-byte records.
    pub(super) fn truncate(&self, records: u64) -> io::Result<()> {
        self.check_prefix(records)?;
        let file = self.file.borrow();
        let bytes = records.checked_mul(N as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint file length overflows",
            )
        })?;
        file.set_len(bytes)?;
        file.sync_data()
    }

    /// A checkpoint may discard an uncommitted tail, but must never grow a
    /// short file into fabricated zero records.
    pub(super) fn check_prefix(&self, records: u64) -> io::Result<()> {
        let bytes = records.checked_mul(N as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint file length overflows",
            )
        })?;
        let actual = self.file.borrow().metadata()?.len();
        if bytes > actual {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "checkpoint requires {bytes} bytes but the file contains {actual}; \
                     this data directory cannot be resumed — re-sync into a fresh directory"
                ),
            ));
        }
        Ok(())
    }

    /// Preflight a checkpointed file before opening any backing stores, so a
    /// missing committed file is not recreated as an empty one on failure.
    pub(super) fn check_file_prefix(path: &Path, records: u64) -> io::Result<()> {
        let required = records.checked_mul(N as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint file length overflows",
            )
        })?;
        let actual = match std::fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && required == 0 => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        if actual < required {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "checkpointed file {} needs {required} bytes but contains {actual}; \
                     this data directory cannot be resumed — re-sync into a fresh directory",
                    path.display(),
                ),
            ));
        }
        Ok(())
    }
}
