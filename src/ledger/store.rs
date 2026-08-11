//! A flat file of fixed-size records at dense `u64` indices: the record at
//! index `i` is the `N` bytes at byte offset `i * N`. Reads past the end return
//! `None`; the file length divided by `N` is the record count.
//!
//! Two disk-backed structures share it — the inclusion MMR's node/leaf files
//! (`N = 32`, see [`MmrAccumulator::open`](super::mmr::MmrAccumulator::open))
//! and the sigil log behind those leaves (`N = 128`, see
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
        let file = self.file.borrow();
        file.set_len(records * N as u64)?;
        file.sync_data()
    }
}
