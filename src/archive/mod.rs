//! The archival node: a read-only service that "stores everything" (per the
//! spec: "maintains all sigils … since the history of time").
//!
//! Where a pruned vRPC only retains the last `B'` blocks, the archive runs a
//! [`Ledger<Archival>`] with *unbounded* retention, so it answers the
//! long-range questions no pruned node can:
//! - full-history **inclusion** — "was this nullifier *ever* accepted?" (a
//!   block-tree path plus a history-MMR path, however old the sigil), and
//! - **non-inclusion over any gap** — the client root-update path once an
//!   anchor is older than the vRPC's retention `B'`
//!   ([`Archive::range_non_inclusion`]).
//!
//! # Trust
//!
//! Same model as the vRPC: the archive is untrusted, so responses are
//! self-verifying — a proof verifies against a validator-signed root
//! ([`SignedRoot`]), and the client pins the validator's public key. See
//! [`InclusionResponse::verify`].

use std::io;
use std::path::PathBuf;

use secp256k1::XOnlyPublicKey;

use crate::claim::sigil::Nullifier;
use crate::ledger::{
    Archival, BlockOutcome, Cursor, Ledger, LedgerConfig, SignedRoot, StateRoot, ValidatorKey,
};
use crate::vrpc::{InclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse};

pub mod client;
pub mod server;

/// An archival node: a [`Ledger<Archival>`] run with *unbounded* retention,
/// so it "stores everything" — every block's sigil records **and** every
/// history checkpoint. That lets it answer the long-range questions no
/// pruned node can: full-history inclusion (was this nullifier *ever*
/// accepted?) and non-inclusion over an arbitrarily old gap (the client
/// root-update path once an anchor is older than the vRPC's retention `B'`).
pub struct Archive {
    ledger: Ledger<Archival>,
    validator: ValidatorKey,
}

impl Archive {
    /// An in-memory archive (loses its history on exit). `window_blocks` is
    /// the consensus window `B` — the archive runs the same `B` as every node
    /// (so its SMT root and replay behaviour match), but retains all history.
    pub fn new(window_blocks: u32, validator: ValidatorKey) -> Self {
        Self {
            ledger: Ledger::new(LedgerConfig::unbounded_retention(window_blocks)),
            validator,
        }
    }

    /// An archive whose state persists to (and reloads from) `dir`, keeping
    /// the full history on disk rather than in RAM. `persist_snapshots`
    /// additionally stores materialized grid window snapshots under `dir`
    /// (cheap historical/range serving; grows with the full nullifier
    /// history) — disable to save disk at the cost of O(window) snapshot
    /// rebuilds on cold queries.
    pub fn open(
        window_blocks: u32,
        validator: ValidatorKey,
        dir: PathBuf,
        persist_snapshots: bool,
    ) -> io::Result<Self> {
        let config = LedgerConfig {
            persist_snapshots,
            ..LedgerConfig::unbounded_retention(window_blocks)
        };
        Ok(Self {
            ledger: Ledger::open(config, dir)?,
            validator,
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

    /// The validator's public key — the identity clients pin roots against.
    pub fn validator_pubkey(&self) -> XOnlyPublicKey {
        self.validator.public()
    }

    /// The current state root, signed by the validator.
    pub fn signed_root(&self) -> SignedRoot {
        self.validator.sign(self.ledger.root())
    }

    /// A complete, self-verifying *range* non-inclusion response: `nullifier`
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
        self.range_non_inclusion_as_of(nullifier, anchor, &self.ledger.root())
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
        Some(RangeNonInclusionResponse {
            nullifier,
            range: self.ledger.range_non_inclusion(&nullifier, anchor, end)?,
            signed_root: self.validator.sign(*end),
            tip_height: self.ledger.last_height(),
        })
    }

    /// A history consistency proof between two roots this archive has had
    /// (see
    /// [`FullVrpc::root_consistency_between`](crate::vrpc::FullVrpc::root_consistency_between)).
    pub fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        Some(RootConsistencyResponse {
            proof: self
                .ledger
                .history_consistency_between_roots(&from.digest(), &to.digest())?,
        })
    }

    /// A complete, self-verifying inclusion response for `nullifier` against
    /// the full history, or `None` if it was never accepted.
    pub fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        let (record, block_proof, block) = self.ledger.prove_nullifier_inclusion(&nullifier)?;
        let signed_root = self.validator.sign(self.ledger.root_after(block.ordinal)?);
        Some(InclusionResponse {
            nullifier,
            commitment: record.commitment,
            signature: record.signature,
            publisher: record.publisher,
            block_proof,
            block,
            signed_root,
            tip_height: self.ledger.last_height(),
        })
    }
}

/// The archive's query API — what its HTTP server serves. Implemented by the
/// standalone [`Archive`] and by a `FullVrpc`: a full ledger carries the
/// same MMR the archive would maintain, so a node running both services
/// answers vRPC *and* archive queries from one shared ledger.
pub trait ArchiveApi {
    /// A complete, self-verifying inclusion response for `nullifier` against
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

    /// The current state root, signed by the validator.
    fn signed_root(&self) -> SignedRoot;

    /// The height of the last ingested DA block, or `None`.
    fn tip_height(&self) -> Option<u32>;

    /// The validator's public key — the identity clients pin roots against.
    fn validator_pubkey(&self) -> XOnlyPublicKey;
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

    fn signed_root(&self) -> SignedRoot {
        Archive::signed_root(self)
    }

    fn tip_height(&self) -> Option<u32> {
        Archive::tip_height(self)
    }

    fn validator_pubkey(&self) -> XOnlyPublicKey {
        Archive::validator_pubkey(self)
    }
}

#[cfg(test)]
mod tests {
    use secp256k1::SecretKey;

    use super::*;
    use crate::testing::{bundle, sigil};

    fn archive() -> Archive {
        Archive::new(
            4,
            ValidatorKey::new(SecretKey::from_slice(&[7u8; 32]).unwrap()),
        )
    }

    #[test]
    fn rejects_replays_within_the_window_like_a_full_node() {
        // A re-published sigil within the window B must not be appended a
        // second time, so the archive's root matches a full node's (the
        // archive IS a full-state node — it rejects via its own SMT).
        let mut archive = archive(); // B = 4
        let mut full = crate::ledger::Ledger::<crate::ledger::Archival>::new(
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

        // The archive's signed root equals the full node's.
        assert_eq!(
            archive.signed_root().root,
            full.root(),
            "archive history must not diverge on a replay"
        );
    }

    #[test]
    fn serves_verifiable_inclusion_over_the_full_history() {
        let mut archive = archive();
        let validator = archive.validator_pubkey();

        // Never accepted: no proof.
        assert!(archive.inclusion(sigil(1).nullifier()).is_none());

        // Accepted: the response self-verifies across a wire round-trip.
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &sigil(1).nullifier()));

        // A response is worthless against a different validator key...
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!wire.verify(&other.public(), &sigil(1).nullifier()));
        // ...or as an answer for a nullifier other than the one it proves.
        assert!(!wire.verify(&validator, &sigil(2).nullifier()));
    }

    #[test]
    fn inclusion_binds_the_sigil_not_just_the_nullifier() {
        let mut archive = archive();
        let validator = archive.validator_pubkey();
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert!(response.verify(&validator, &sigil(1).nullifier()));
        // The response opens the leaf the ledger actually appended.
        assert_eq!(
            response.record().inclusion_leaf(),
            sigil(1).inclusion_leaf(&crate::testing::test_publisher().public())
        );

        // A server cannot pair the genuine nullifier + Merkle path with a
        // different account-state commitment or signature: the leaf it
        // recomputes no longer matches the one under the signed root.
        let mut tampered = response.clone();
        tampered.commitment = sigil(2).msg;
        assert!(!tampered.verify(&validator, &sigil(1).nullifier()));

        let mut tampered = response.clone();
        tampered.signature = sigil(2).sig;
        assert!(!tampered.verify(&validator, &sigil(1).nullifier()));

        // The tampering survives a wire round-trip as a *failure*, not as a
        // decode error — the binding is what rejects it, not the codec.
        let wire = InclusionResponse::from_bytes(&tampered.to_bytes()).unwrap();
        assert!(!wire.verify(&validator, &sigil(1).nullifier()));
    }
}
