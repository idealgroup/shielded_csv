//! The archival node: a read-only service that "stores everything" (per the
//! spec: "maintains all sigils … since the history of time").
//!
//! Where a pruned vRPC only retains the last `B'` blocks, the archive runs a
//! [`Ledger<Archival>`] with *unbounded* retention, so it answers the
//! long-range questions no pruned node can:
//! - full-history **inclusion** — "was this nullifier *ever* accepted?" (a
//!   block-tree path plus a history-tree path, however old the sigil), and
//! - **non-inclusion over any gap** — the client root-update path once an
//!   anchor is older than the vRPC's retention `B'`
//!   ([`Archive::range_non_inclusion`]).
//!
//! # Trust
//!
//! Same model as the vRPC: the archive is untrusted and holds no key. A
//! proof is hash-only under the root it names, and the client has that root
//! attested by the validator it pins — see [`crate::validator`].

use std::io;
use std::path::PathBuf;

use crate::claim::sigil::Nullifier;
use crate::ledger::serving::ConsistencyRefusal;
use crate::ledger::{Archival, BlockOutcome, Cursor, Ledger, LedgerConfig, StateRoot};
use crate::vrpc::{InclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse};

/// An archival node: a [`Ledger<Archival>`] run with *unbounded* retention,
/// so it "stores everything" — every block's sigil records **and** every
/// history checkpoint. That lets it answer the long-range questions no
/// pruned node can: full-history inclusion (was this nullifier *ever*
/// accepted?) and non-inclusion over an arbitrarily old gap (the client
/// root-update path once an anchor is older than the vRPC's retention `B'`).
pub struct Archive {
    ledger: Ledger<Archival>,
}

impl Archive {
    /// An in-memory archive (loses its history on exit). `uniqueness_window` is
    /// the consensus window `B` — the archive runs the same `B` as every node
    /// (so its window root and replay behaviour match), but retains all history.
    pub fn new(uniqueness_window: u32) -> Self {
        Self::with_config(LedgerConfig::unbounded_retention(uniqueness_window))
    }

    /// [`Self::new`] without the `A <= B` check, so the archive keeps the
    /// default `A` even when `uniqueness_window` is below it. For tests only;
    /// see [`Ledger::new_for_testing`].
    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_testing(uniqueness_window: u32) -> Self {
        Self {
            ledger: Ledger::new_for_testing(LedgerConfig::unbounded_retention(uniqueness_window)),
        }
    }

    /// An in-memory archive over `config`, which should retain all history
    /// ([`LedgerConfig::unbounded_retention`]).
    pub fn with_config(config: LedgerConfig) -> Self {
        Self {
            ledger: Ledger::new(config),
        }
    }

    /// An archive whose state persists to (and reloads from) `dir`, keeping
    /// the full history on disk rather than in RAM. `config` should retain
    /// all history; its `persist_snapshots` additionally stores materialized
    /// grid window snapshots under `dir` (cheap historical/range serving;
    /// grows with the full nullifier history) — disable to save disk at the
    /// cost of O(window) snapshot rebuilds on cold queries.
    pub fn open(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        Ok(Self {
            ledger: Ledger::open(config, dir)?,
        })
    }

    /// [`Self::open`] for a caller that decided to resume the archive in
    /// `dir`: as [`Ledger::open_resuming`], a directory without a checkpoint
    /// is refused before anything is created.
    pub fn open_resuming(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        Ok(Self {
            ledger: Ledger::open_resuming(config, dir)?,
        })
    }

    /// The resume cursor (last ingested DA block), or `None` if it has
    /// ingested nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.ledger.cursor()
    }

    /// Ingest a scanned DA block, recording its hash and checkpointing to disk
    /// (a no-op for an in-memory archive). This is what the scan loop drives.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        self.ledger.commit_block(height, block_hash, payloads)
    }

    /// Pure in-memory ingest (no persistence); used by tests.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        self.ledger.ingest_block(height, payloads)
    }

    /// The height of the last ingested DA block, or `None`.
    pub fn tip_height(&self) -> Option<u32> {
        self.ledger.last_height()
    }

    /// The ledger this archive serves from.
    pub fn ledger(&self) -> &Ledger<Archival> {
        &self.ledger
    }

    /// The underlying ledger, mutably — for the scan loop's trail.
    pub fn ledger_mut(&mut self) -> &mut Ledger<Archival> {
        &mut self.ledger
    }

    /// A complete *range* non-inclusion response: `nullifier`
    /// was absent from the consensus window across every nullifier-bearing
    /// block from the account anchor root `anchor` to the tip. Because the
    /// archive retains all history, it tiles a range over *any* gap — the
    /// fallback when a client has been dormant longer than a vRPC's retention
    /// `B'`. `None` only if `anchor` is not in this history or there is no
    /// block to range over.
    pub fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        crate::vrpc::range_non_inclusion(&self.ledger, nullifier, anchor, None)
    }

    /// [`Self::range_non_inclusion`] of at most `max_tiles` tiles (see
    /// [`FullVrpc::range_non_inclusion_capped`](crate::vrpc::FullVrpc::range_non_inclusion_capped)).
    pub fn range_non_inclusion_capped(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        max_tiles: std::num::NonZeroUsize,
    ) -> Option<RangeNonInclusionResponse> {
        crate::vrpc::range_non_inclusion_to_tip(&self.ledger, nullifier, anchor, Some(max_tiles))
    }

    /// [`Self::range_non_inclusion`] ending at, and verifying under, the
    /// root `end` (see
    /// [`FullVrpc::range_non_inclusion_as_of`](crate::vrpc::FullVrpc::range_non_inclusion_as_of)).
    pub fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        crate::vrpc::range_non_inclusion(&self.ledger, nullifier, anchor, Some(end))
    }

    /// A history consistency proof between two roots this archive has had
    /// (see
    /// [`FullVrpc::root_consistency_between`](crate::vrpc::FullVrpc::root_consistency_between)).
    pub fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        self.root_consistency_within(from, to, u64::MAX).ok()
    }

    /// [`Self::root_consistency_between`] over at most `max_leaves` blocks,
    /// saying why not when there is no proof (see
    /// [`FullVrpc::root_consistency_within`](crate::vrpc::FullVrpc::root_consistency_within)).
    pub fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<RootConsistencyResponse, ConsistencyRefusal> {
        crate::vrpc::root_consistency(&self.ledger, from, to, max_leaves)
    }

    /// A complete inclusion response for `nullifier` against
    /// the full history, or `None` if it was never accepted.
    pub fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        crate::vrpc::full_inclusion(&self.ledger, nullifier)
    }
}

/// The archive's query API — what its HTTP server serves. Implemented by the
/// standalone [`Archive`] and by a `FullVrpc`: a full ledger carries the
/// same history tree the archive would maintain, so a node running both services
/// answers vRPC *and* archive queries from one shared ledger.
pub trait ArchiveApi {
    /// A complete inclusion response for `nullifier` against
    /// the full history, or `None` if it was never accepted.
    fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse>;

    /// Range non-inclusion over any gap (see
    /// [`Archive::range_non_inclusion`]).
    fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse>;

    /// Range non-inclusion ending at a given root (see
    /// [`Archive::range_non_inclusion_as_of`]).
    fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse>;

    /// A root-consistency proof between two roots (see
    /// [`Archive::root_consistency_between`]).
    fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse>;

    /// A root-consistency proof over at most `max_leaves` blocks, or why
    /// there is none (see [`Archive::root_consistency_within`]).
    fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<RootConsistencyResponse, ConsistencyRefusal>;

    /// The height of the last ingested DA block, or `None`.
    fn tip_height(&self) -> Option<u32>;

    /// The config the ledger runs, whose consensus and DA marker the
    /// archive reports.
    fn ledger_config(&self) -> LedgerConfig;
}

impl ArchiveApi for Archive {
    fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        Archive::inclusion(self, nullifier)
    }

    fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        Archive::range_non_inclusion(self, nullifier, anchor)
    }

    fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        Archive::range_non_inclusion_as_of(self, nullifier, anchor, end)
    }

    fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        Archive::root_consistency_between(self, from, to)
    }

    fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<RootConsistencyResponse, ConsistencyRefusal> {
        Archive::root_consistency_within(self, from, to, max_leaves)
    }

    fn tip_height(&self) -> Option<u32> {
        Archive::tip_height(self)
    }

    fn ledger_config(&self) -> LedgerConfig {
        *self.ledger.config()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{bundle, sigil};

    fn archive() -> Archive {
        Archive::new_for_testing(4)
    }

    #[test]
    fn rejects_replays_within_the_window_like_a_full_node() {
        // A re-published sigil within the window B must not be appended a
        // second time, so the archive's root matches a full node's (the
        // archive IS a full-state node — it rejects via its own window).
        let mut archive = archive(); // B = 4
        let mut full = crate::ledger::Ledger::<crate::ledger::Archival>::new_for_testing(
            crate::ledger::LedgerConfig::new(4),
        );

        let block = |i: u128| bundle(&[sigil(i)]);
        for i in 1..=3u128 {
            archive.ingest_block(i as u32, [block(i)]);
            full.ingest_block(i as u32, [block(i)]);
        }
        // Replay sigil(1) in a later block, still inside B=4.
        let replay = archive.ingest_block(4, [block(1)]);
        assert_eq!(replay.accepted, 0, "replay within the window is rejected");
        full.ingest_block(4, [block(1)]);

        // The archive's root equals the full node's.
        assert_eq!(
            archive.ledger().root(),
            full.root(),
            "archive history must not diverge on a replay"
        );
    }

    #[test]
    fn serves_verifiable_inclusion_over_the_full_history() {
        let mut archive = archive();
        // Never accepted: no proof.
        assert!(archive.inclusion(sigil(1).nullifier()).is_none());

        // Accepted: the response verifies across a wire round-trip.
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&sigil(1).nullifier()));

        // A response is worthless as an answer for a nullifier other than
        // the one it proves.
        assert!(!wire.verify(&sigil(2).nullifier()));
    }

    #[test]
    fn inclusion_binds_the_sigil_not_just_the_nullifier() {
        let mut archive = archive();
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert!(response.verify(&sigil(1).nullifier()));
        // The response opens the record of the sigil the ledger accepted.
        assert!(
            response
                .inclusion
                .record
                .same_sigil(&crate::ledger::sigil_log::SigilRecord::of(
                    &sigil(1),
                    crate::ledger::LedgerRef::genesis(),
                    crate::testing::test_publisher().public()
                ))
        );

        // A server cannot pair the genuine nullifier + Merkle path with a
        // different commitment, anchor, tag or head: the leaf it recomputes
        // no longer matches the one under the root.
        let mut tampered = response.clone();
        tampered.inclusion.record.commitment = sigil(2).msg;
        assert!(!tampered.verify(&sigil(1).nullifier()));

        let mut tampered = response.clone();
        tampered.inclusion.record.head = [7; 32];
        assert!(!tampered.verify(&sigil(1).nullifier()));

        let mut tampered = response.clone();
        tampered.inclusion.record.t = [7; 16];
        assert!(!tampered.verify(&sigil(1).nullifier()));

        // The tampering survives a wire round-trip as a *failure*, not as a
        // decode error — the binding is what rejects it, not the codec.
        let wire = InclusionResponse::from_bytes(&tampered.to_bytes()).unwrap();
        assert!(!wire.verify(&sigil(1).nullifier()));
    }
}
