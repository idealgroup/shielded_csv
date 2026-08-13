//! The accepted-sigil log behind the inclusion MMR's leaves.
//!
//! The MMR leaf is a *hash* of the sigil (see
//! [`Sigil::inclusion_leaf`](crate::claim::sigil::Sigil::inclusion_leaf)), so
//! the leaf alone cannot be opened back into the sigil it commits to. A node
//! that serves inclusion proofs therefore keeps the preimages: record `i` of
//! this log is the sigil whose leaf sits at MMR leaf index `i`. That is what
//! makes the archive able to "maintain all sigils … since the history of time"
//! (the spec) rather than just their hashes, and what lets
//! `GET /inclusion/{nullifier}` answer with the account-state commitment and
//! signature a verifier needs to recompute the leaf.
//!
//! Only [`Archival`](super::Archival) keeps one — a pruned node keeps the
//! inclusion MMR's peaks, which commit to a root but open no leaf. It grows
//! with the MMR and is truncated with it at the crash-consistency checkpoint
//! (see [`InclusionState::restore`](super::InclusionState::restore)), so the
//! two can never disagree about how many sigils were accepted.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::store::FileStore;
use crate::claim::sigil::{AccountStateCommitment, Sigil, Signature, inclusion_leaf};
use crate::hash::Digest;
use crate::resource::id::PublicKey;

/// Bytes per record: nullifier ‖ account-state commitment ‖ Schnorr signature ‖
/// publisher x-only key — exactly the inclusion-leaf preimage.
const RECORD_LEN: usize = 32 + 32 + 64 + 32;

/// Filename of the disk-backed log under a ledger's data directory.
const SIGILS_FILE: &str = "sigils";

/// One accepted sigil, as stored behind an inclusion-MMR leaf: everything the
/// leaf's preimage binds ([`inclusion_leaf`]).
///
/// This is the sigil minus its `pubkey`/`anchor` typing, plus the identity that
/// published it: the nullifier *is* the x-only pubkey's 32 bytes, and the anchor
/// is authenticated by the sigil's signature but not part of the leaf (see
/// [`inclusion_leaf`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigilRecord {
    pub nullifier: Digest,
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

    /// The inclusion-MMR leaf this record hashes to.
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
        bytes[..32].copy_from_slice(&self.nullifier);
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
    /// MMR leaf at that index and the proof simply does not verify.
    fn from_bytes(bytes: &[u8; RECORD_LEN]) -> Option<Self> {
        let mut nullifier = [0u8; 32];
        nullifier.copy_from_slice(&bytes[..32]);
        let mut commitment = [0u8; 32];
        commitment.copy_from_slice(&bytes[32..64]);
        let mut publisher = [0u8; 32];
        publisher.copy_from_slice(&bytes[128..]);
        Some(Self {
            nullifier,
            commitment: AccountStateCommitment(commitment),
            signature: Signature(
                secp256k1::schnorr::Signature::from_slice(&bytes[64..128])
                    .expect("64 bytes is a BIP340 signature"),
            ),
            publisher: PublicKey::from_bytes(publisher).ok()?,
        })
    }
}

/// Append-only log of accepted sigils, indexed by inclusion-MMR leaf index:
/// in memory (the default) or a flat file (disk-backed nodes).
enum Backing {
    Mem(Vec<SigilRecord>),
    File(FileStore<RECORD_LEN>),
}

/// See the module docs.
pub struct SigilLog(Backing);

impl Default for SigilLog {
    fn default() -> Self {
        Self(Backing::Mem(Vec::new()))
    }
}

impl SigilLog {
    /// Open (creating if absent) the disk-backed log under `dir`.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self(Backing::File(FileStore::open(
            &dir.join(SIGILS_FILE),
        )?)))
    }

    /// Number of sigils recorded — equal to the inclusion MMR's leaf count.
    pub fn len(&self) -> u64 {
        match &self.0 {
            Backing::Mem(v) => v.len() as u64,
            Backing::File(s) => s.count(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The sigil at MMR leaf index `index`.
    pub fn get(&self, index: u64) -> Option<SigilRecord> {
        match &self.0 {
            Backing::Mem(v) => v.get(usize::try_from(index).ok()?).copied(),
            Backing::File(s) => SigilRecord::from_bytes(&s.read_at(index).ok().flatten()?),
        }
    }

    /// The *first* accepted sigil spending `nullifier`, with its leaf index.
    /// Linear scan over the log — demo grade, matching the MMR's own leaf scan;
    /// a real node would index it. A nullifier can legitimately recur once it
    /// has aged out of the uniqueness window `B`, so the earliest occurrence is
    /// the one that answers "when did this first land?".
    pub fn find(&self, nullifier: &Digest) -> Option<(u64, SigilRecord)> {
        (0..self.len()).find_map(|index| {
            self.get(index)
                .filter(|record| &record.nullifier == nullifier)
                .map(|record| (index, record))
        })
    }

    /// Append a block's accepted sigils, in MMR-append order.
    pub fn extend(&mut self, records: &[SigilRecord]) {
        match &mut self.0 {
            Backing::Mem(v) => v.extend_from_slice(records),
            Backing::File(s) => {
                let bytes: Vec<[u8; RECORD_LEN]> = records.iter().map(|r| r.to_bytes()).collect();
                s.write_at(s.count(), &bytes).expect("sigil log append");
            }
        }
    }

    /// Truncate to `sigils` records — the crash-consistency rollback that keeps
    /// the log in step with the MMR's leaf count.
    pub fn truncate(&mut self, sigils: u64) {
        match &mut self.0 {
            Backing::Mem(v) => v.truncate(sigils as usize),
            Backing::File(s) => s.truncate(sigils).expect("truncate sigil log"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{publisher_key, sigil, test_publisher};

    fn record(i: u128) -> SigilRecord {
        SigilRecord::of(&sigil(i), test_publisher().public())
    }

    #[test]
    fn records_round_trip_through_their_fixed_width_encoding() {
        let first = record(1);
        assert_eq!(SigilRecord::from_bytes(&first.to_bytes()), Some(first));
        // The record opens exactly the MMR leaf the ledger appended.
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
    fn find_locates_the_first_occurrence_and_truncate_rolls_back() {
        let mut log = SigilLog::default();
        assert!(log.is_empty());
        log.extend(&[record(1), record(2), record(1)]);
        assert_eq!(log.len(), 3);
        assert_eq!(log.find(&sigil(1).nullifier()).map(|(i, _)| i), Some(0));
        assert_eq!(log.find(&sigil(2).nullifier()).map(|(i, _)| i), Some(1));
        assert_eq!(log.find(&sigil(3).nullifier()), None);
        assert_eq!(log.get(1), Some(record(2)));

        log.truncate(1);
        assert_eq!(log.len(), 1);
        assert_eq!(log.find(&sigil(2).nullifier()), None);
    }

    #[test]
    fn the_disk_backing_matches_the_in_memory_one() {
        let dir = std::env::temp_dir().join(format!("sigil-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let records = [record(7), record(8)];

        let mut disk = SigilLog::open(&dir).unwrap();
        disk.extend(&records);
        // Reopening sees the same records...
        let reopened = SigilLog::open(&dir).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.get(1), Some(record(8)));
        // ...and they agree with the in-memory backing, record for record.
        let mut mem = SigilLog::default();
        mem.extend(&records);
        for index in 0..2 {
            assert_eq!(reopened.get(index), mem.get(index));
        }

        let mut reopened = reopened;
        reopened.truncate(1);
        assert_eq!(SigilLog::open(&dir).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
