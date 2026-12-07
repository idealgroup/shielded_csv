//! Write-ahead data for the gap between a ledger checkpoint and its index.
//!
//! Only public DA payloads are stored. A committed scan is re-indexed on
//! restart; an uncommitted one follows the saved scan boundary or configured
//! bootstrap policy.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const JOURNAL_FILE: &str = "publication-scan.json";

#[derive(Clone, Default)]
pub(crate) struct ScanJournal {
    dir: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PendingScan {
    pub height: u32,
    pub block_hash: [u8; 32],
    pub publications: Vec<(String, Vec<u8>)>,
    /// The block's median time past, on a backend that dates its blocks:
    /// what its index entries are dated by. Absent from a journal an older
    /// node wrote.
    #[serde(default)]
    pub median_time: Option<u64>,
}

impl ScanJournal {
    pub fn new(dir: Option<&Path>) -> Self {
        Self {
            dir: dir.map(Path::to_path_buf),
        }
    }

    /// Sync the scan's public inputs before the ledger can checkpoint past it.
    pub fn begin(&self, scan: &PendingScan) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if scan.publications.is_empty() {
            return Ok(());
        }
        let temporary = dir.join(format!("{JOURNAL_FILE}.tmp"));
        let mut file = File::create(&temporary)?;
        serde_json::to_writer(&mut file, scan)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(temporary, dir.join(JOURNAL_FILE))?;
        sync_dir(dir)
    }

    pub fn pending(&self) -> io::Result<Option<PendingScan>> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let file = match File::open(dir.join(JOURNAL_FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_reader(file)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Clear only after all index records have been durably appended.
    pub fn finish(&self) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        match fs::remove_file(dir.join(JOURNAL_FILE)) {
            Ok(()) => sync_dir(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
