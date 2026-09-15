//! The vRPC (verifiable RPC): a read-only service that serves clients real,
//! self-verifying non-inclusion proofs, plus a validator-signed
//! [`StateRoot`] they can trust out-of-band.
//!
//! A wallet building a transaction must show its nullifier has not already
//! been spent — a non-inclusion proof against the ledger's sliding SMT
//! window, anchored at the tip leaf of the signed history MMR. The vRPC runs
//! a pruned [`Ledger<Pruned>`]: it scans the DA layer (like the publisher)
//! but keeps no sigil records, so it is cheap to run and can be replicated.
//!
//! # Consensus window `B` vs. retention `B'`
//!
//! There is ONE consensus window `B` ([`VrpcConfig::window_blocks`]) — every
//! node expires nullifiers from the SMT after `B` nullifier-bearing blocks,
//! so all nodes agree on the SMT root. What distinguishes a vRPC is
//! *retention* `B'` ([`VrpcConfig::retention_blocks`]): it keeps exactly the
//! last `B'` nullifier-bearing blocks. A proof is servable while its
//! ingredient blocks remain — sigil inclusion over the whole deque, and
//! lifetime-uniqueness range tiles for every grid window still fully
//! retained, however long ago those windows expired from the live SMT. See
//! [`RangeNonInclusionResponse`].
//!
//! # Trust
//!
//! Proofs and roots come from an *untrusted* RPC, so both are self-verifying:
//! the [`SignedRoot`] carries the validator's Schnorr signature, and the
//! non-inclusion proof verifies against that root. A client
//! ([`client::VrpcClient`]) checks the signature against the validator's
//! *known* public key — see [`NonInclusionResponse::verify`].

use std::io;
use std::path::PathBuf;

use secp256k1::XOnlyPublicKey;
use serde::{Deserialize, Serialize};

use crate::archive::ArchiveApi;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::{AccountStateCommitment, Signature, inclusion_leaf};
use crate::ledger::block_tree::{self, BlockTreeProof};
use crate::ledger::mmr::MmrConsistencyProof;
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::{
    Archival, BlockCommitment, BlockOutcome, Cursor, HistoricalNonInclusion, Ledger, LedgerConfig,
    Pruned, RangeNonInclusion, SharedLedger, SigilStore, SignedRoot, StateRoot, ValidatorKey,
    share,
};
use crate::resource::id::PublicKey;

pub mod client;
pub mod server;

/// Configuration for a [`Vrpc`] service.
#[derive(Debug, Clone, Copy)]
pub struct VrpcConfig {
    /// The *consensus* uniqueness window `B`, in nullifier-bearing DA blocks
    /// — the same value every node runs.
    pub window_blocks: u32,
    /// Retention `B'` (`>= B`): how many nullifier-bearing blocks back the
    /// vRPC can serve *historical* non-inclusion proofs for.
    pub retention_blocks: u32,
}

/// A verifiable-RPC service, generic over its ledger shape: pruned
/// ([`Vrpc`], the common standalone form) or full ([`FullVrpc`], sharing one
/// ledger with an archive — the MMR history rides along in the same state).
pub struct VrpcService<S: SigilStore> {
    config: VrpcConfig,
    ledger: SharedLedger<S>,
    validator: ValidatorKey,
}

/// The pruned vRPC: window/historical/range queries only (cheap to run,
/// replicable).
pub type Vrpc = VrpcService<Pruned>;

/// A vRPC over a full ledger: serves the same window queries *plus* — via
/// [`ArchiveApi`] — full-history inclusion
/// proofs, from one shared state.
pub type FullVrpc = VrpcService<Archival>;

impl<S: SigilStore> VrpcService<S> {
    /// An in-memory vRPC (loses its window on exit).
    pub fn new(config: VrpcConfig, validator: ValidatorKey) -> Self {
        Self::with_ledger(
            config,
            validator,
            share(Ledger::new(Self::ledger_config(config))),
        )
    }

    /// A vRPC whose window + scan cursor persist to (and reload from) `dir`, so
    /// it resumes after a restart. The SMT itself is rebuilt from the retained
    /// window on open (a pruned node keeps no MMR).
    pub fn open(config: VrpcConfig, validator: ValidatorKey, dir: PathBuf) -> io::Result<Self> {
        Ok(Self::with_ledger(
            config,
            validator,
            share(Ledger::open(Self::ledger_config(config), dir)?),
        ))
    }

    /// A vRPC serving from an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// having configured the ledger's window/retention consistently.
    pub fn with_ledger(
        config: VrpcConfig,
        validator: ValidatorKey,
        ledger: SharedLedger<S>,
    ) -> Self {
        Self {
            config,
            ledger,
            validator,
        }
    }

    /// The ledger config a standalone vRPC runs.
    pub fn ledger_config(config: VrpcConfig) -> LedgerConfig {
        // `retention_blocks` is the deque bound, taken literally: the vRPC
        // keeps exactly the last B' nullifier-bearing blocks. A proof is
        // servable while its ingredient blocks remain — inclusion reaches the
        // whole deque; a range tile needs its full grid partition, so range
        // reach is B' - B + 1 in the worst grid alignment.
        LedgerConfig::with_retention(config.window_blocks, config.retention_blocks)
    }

    /// The resume cursor (last ingested DA block), or `None` if it has ingested
    /// nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.ledger.lock().unwrap().cursor()
    }

    /// Ingest a scanned DA block, recording its hash and checkpointing to disk
    /// (a no-op for an in-memory vRPC). This is what the scan loop drives.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        self.ledger
            .lock()
            .unwrap()
            .commit_block(height, block_hash, payloads)
    }

    /// Pure in-memory ingest (no persistence); used by tests.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        self.ledger.lock().unwrap().ingest_block(height, payloads)
    }

    /// The consensus uniqueness window `B`.
    pub fn window_blocks(&self) -> u32 {
        self.config.window_blocks
    }

    /// The height of the last ingested DA block, or `None`.
    pub fn tip_height(&self) -> Option<u32> {
        self.ledger.lock().unwrap().last_height()
    }

    /// The validator's public key — the identity clients pin roots against.
    pub fn validator_pubkey(&self) -> XOnlyPublicKey {
        self.validator.public()
    }

    /// The current state root, signed by the validator.
    pub fn signed_root(&self) -> SignedRoot {
        self.validator.sign(self.ledger.lock().unwrap().root())
    }

    /// A complete, self-verifying non-inclusion response for `nullifier`.
    pub fn non_inclusion(&self, nullifier: Nullifier) -> NonInclusionResponse {
        let ledger = self.ledger.lock().unwrap();
        NonInclusionResponse {
            nullifier,
            proof: ledger.tip_non_inclusion(&nullifier),
            signed_root: self.validator.sign(ledger.root()),
            tip_height: ledger.last_height(),
        }
    }

    /// A consistency proof between two roots this ledger has had — that `to`
    /// is an append-only extension of `from` — for a client that holds the
    /// two roots (see [`crate::wallet::Wallet::try_advance_anchor`]). `None`
    /// if either root is not in this ledger's history or `to` is earlier
    /// than `from`.
    pub fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(RootConsistencyResponse {
            proof: ledger.history_consistency_between_roots(&from.digest(), &to.digest())?,
        })
    }

    /// A complete, self-verifying *range* non-inclusion response: `nullifier`
    /// was absent from the consensus window across every nullifier-bearing
    /// block from the account anchor root `anchor` to the tip — the
    /// lifetime-uniqueness proof, tiled from window snapshots. `None` if
    /// `anchor` is not in this ledger's history or an older hop has been
    /// pruned beyond this vRPC's retention (the caller falls back to an
    /// archive).
    pub fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        let end = self.ledger.lock().unwrap().root();
        self.range_non_inclusion_as_of(nullifier, anchor, &end)
    }

    /// [`Self::range_non_inclusion`] ending at `end` rather than the tip: a
    /// root this ledger has had, under which every tile verifies and whose
    /// newest leaf the range reaches — what a prover fetches after its sigil
    /// landed, to range up to a root within `B` of the landing block. The
    /// signed root is `end`.
    pub fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(RangeNonInclusionResponse {
            nullifier,
            range: ledger.range_non_inclusion(&nullifier, anchor, end)?,
            signed_root: self.validator.sign(*end),
            tip_height: ledger.last_height(),
        })
    }

    /// A complete, self-verifying *inclusion* response for `nullifier`, or
    /// `None` if no retained block accepted it (never spent, or beyond `B'` —
    /// the caller falls back to an archive). What a payment recipient checks
    /// (the sender's transition landed), and what an account finalises with.
    pub fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        let (record, block_proof, block) = ledger.recent_nullifier_inclusion(&nullifier)?;
        let signed_root = self.validator.sign(ledger.root_after(block.ordinal)?);
        Some(InclusionResponse {
            nullifier,
            commitment: record.commitment,
            signature: record.signature,
            publisher: record.publisher,
            block_proof,
            block,
            signed_root,
            tip_height: ledger.last_height(),
        })
    }
}

impl ArchiveApi for FullVrpc {
    fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        let (record, block_proof, block) = ledger.prove_nullifier_inclusion(&nullifier)?;
        let signed_root = self.validator.sign(ledger.root_after(block.ordinal)?);
        Some(InclusionResponse {
            nullifier,
            commitment: record.commitment,
            signature: record.signature,
            publisher: record.publisher,
            block_proof,
            block,
            signed_root,
            tip_height: ledger.last_height(),
        })
    }

    fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        FullVrpc::range_non_inclusion(self, nullifier, anchor)
    }

    fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        FullVrpc::range_non_inclusion_as_of(self, nullifier, anchor, end)
    }

    fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        FullVrpc::root_consistency_between(self, from, to)
    }

    fn signed_root(&self) -> SignedRoot {
        FullVrpc::signed_root(self)
    }

    fn tip_height(&self) -> Option<u32> {
        FullVrpc::tip_height(self)
    }

    fn validator_pubkey(&self) -> XOnlyPublicKey {
        FullVrpc::validator_pubkey(self)
    }
}

/// A non-inclusion proof for a nullifier, bundled with the signed root it
/// verifies against and the window it covers. Serialised with bincode over the
/// wire (see [`Self::to_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonInclusionResponse {
    /// The nullifier this proves is absent from the window.
    pub nullifier: Nullifier,
    /// The tip-anchored window tile.
    pub proof: HistoricalNonInclusion,
    /// The validator-signed root the proof verifies against.
    pub signed_root: SignedRoot,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

/// A consistency proof between two roots the client named — hash-only, and
/// checked by the client against roots it already holds and has verified by
/// other means ([`Wallet::try_advance_anchor`](crate::wallet::Wallet::try_advance_anchor)),
/// so it carries no signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConsistencyResponse {
    /// The proof that the later root extends the earlier.
    pub proof: MmrConsistencyProof,
}

impl From<RootConsistencyResponse> for MmrConsistencyProof {
    fn from(response: RootConsistencyResponse) -> Self {
        response.proof
    }
}

impl From<&RootConsistencyResponse> for MmrConsistencyProof {
    fn from(response: &RootConsistencyResponse) -> Self {
        response.proof.clone()
    }
}

impl RootConsistencyResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode; `None` unless `bytes` is exactly one encoded response.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }
}

impl NonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify this response proves `expected_nullifier` is absent from the
    /// current window, against a root signed by `expected_validator`. In
    /// order:
    ///
    /// 1. the response answers the nullifier the caller asked about (an
    ///    untrusted server must not be able to substitute a proof for a
    ///    *different* nullifier that happens to be absent),
    /// 2. the root is signed by *exactly* `expected_validator` (a valid
    ///    signature by any other key proves nothing),
    /// 3. the tile is anchored at the signed root's **tip** leaf (a stale
    ///    snapshot from before a recent spend must not pass as current) and
    ///    shows the nullifier absent from its window.
    pub fn verify(
        &self,
        expected_validator: &XOnlyPublicKey,
        expected_nullifier: &Nullifier,
    ) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        let Some(state_root) = self.signed_root.checked_root(expected_validator) else {
            return false;
        };
        self.proof.verify_tip(&state_root.digest(), &self.nullifier)
    }
}

/// A [`RangeNonInclusion`] bundled with the signed current root it verifies
/// against: `nullifier` was absent from the consensus window across every
/// nullifier-bearing block from the account's anchor to the tip — provable
/// however long ago the anchor was, because each tile's historical SMT root is
/// committed in the signed root's history MMR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusionResponse {
    /// The nullifier this proves was absent across the range.
    pub nullifier: Nullifier,
    /// The tiled range non-inclusion proof.
    pub range: RangeNonInclusion,
    /// The validator-signed root the proof verifies against: the tip when
    /// the range was served, or the `end` root a caller asked for.
    pub signed_root: SignedRoot,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl RangeNonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify the range proves `expected_nullifier` absent from the caller's
    /// own anchor root `anchor` up to a root signed by *exactly*
    /// `expected_validator`, for the caller's own consensus window
    /// `window_blocks` (see the soundness precondition on
    /// [`RangeNonInclusion::verify`]). In order: the response answers the
    /// nullifier asked about; the root is signed; and the tiles cover the
    /// range from the anchor's newest leaf to that root's — so a server can
    /// shrink the range at neither end.
    pub fn verify(
        &self,
        expected_validator: &XOnlyPublicKey,
        expected_nullifier: &Nullifier,
        anchor: &StateRoot,
        window_blocks: u32,
    ) -> bool {
        let Some(state_root) = self.signed_root.checked_root(expected_validator) else {
            return false;
        };
        self.verify_against_root(&state_root, expected_nullifier, anchor, window_blocks)
    }

    /// The hash-only half of [`Self::verify`]: the same request bindings and
    /// tile coverage, against a `root` the caller has pinned by other means
    /// instead of one this response's own signature attests.
    pub fn verify_against_root(
        &self,
        root: &StateRoot,
        expected_nullifier: &Nullifier,
        anchor: &StateRoot,
        window_blocks: u32,
    ) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        self.range
            .verify(&root.digest(), &self.nullifier, anchor, window_blocks)
    }
}

/// Inclusion of the `(sigil, publisher)` tuple that spent a nullifier — the
/// recipient's counterpart to [`NonInclusionResponse`], and the proof an
/// account finalises against: the sender's transition landed on the ledger.
/// Served by a vRPC from its retained blocks (`B'` reach) and by an archive
/// over any gap; one response type, one verification path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionResponse {
    /// The nullifier this proves was accepted.
    pub nullifier: Nullifier,
    /// The account-state commitment the accepted sigil produced.
    pub commitment: AccountStateCommitment,
    /// The signature that authorised it.
    pub signature: Signature,
    /// The publisher whose signed bundle carried it onto the DA layer.
    pub publisher: PublicKey,
    /// Path from the sigil's leaf to `block.sigil_root`.
    pub block_proof: BlockTreeProof,
    /// The accepting block, authenticated at its history ordinal.
    pub block: BlockCommitment,
    /// The validator-signed root the proof verifies against: the root the
    /// ledger had right after `block`, of which the block is the newest
    /// leaf ([`Self::verify_against_root`] checks exactly that). An account
    /// anchoring at this root is anchored at the block its sigil landed in.
    pub signed_root: SignedRoot,
    /// The server's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl InclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify this response proves `expected_nullifier` was accepted, against
    /// a root signed by *exactly* `expected_validator` (same pinning rules as
    /// [`NonInclusionResponse::verify`], including the request binding).
    ///
    /// The block-tree path is checked against the leaf recomputed from all
    /// three components, so a server cannot pair a genuine path with a
    /// different account-state commitment or signature; the block's history
    /// leaf is checked as the newest leaf at its claimed ordinal, so it
    /// cannot relocate the block in history or serve the proof under a
    /// later root either.
    pub fn verify(
        &self,
        expected_validator: &XOnlyPublicKey,
        expected_nullifier: &Nullifier,
    ) -> bool {
        let Some(state_root) = self.signed_root.checked_root(expected_validator) else {
            return false;
        };
        self.verify_against_root(&state_root, expected_nullifier)
    }

    /// The hash-only half of [`Self::verify`]: the same request binding,
    /// block-tree path and history-leaf check, against a `root` the caller has
    /// pinned by other means instead of one this response's own signature
    /// attests.
    pub fn verify_against_root(&self, root: &StateRoot, expected_nullifier: &Nullifier) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        let leaf = inclusion_leaf(
            &self.nullifier,
            &self.commitment,
            &self.signature,
            &self.publisher,
        );
        block_tree::verify(&self.block.sigil_root, &leaf, &self.block_proof)
            && self.block.verify_tip(&root.digest())
    }

    /// The accepted transition as a [`SigilRecord`] — the leaf preimage, for a
    /// caller that wants to chain it (what the account-chain PCD consumes).
    pub fn record(&self) -> SigilRecord {
        SigilRecord {
            nullifier: self.nullifier,
            commitment: self.commitment,
            signature: self.signature,
            publisher: self.publisher,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{bundle, sigil};
    use secp256k1::SecretKey;

    fn validator_key() -> ValidatorKey {
        crate::testing::validator_key(7)
    }

    fn vrpc(window_blocks: u32, retention_blocks: u32) -> Vrpc {
        Vrpc::new(
            VrpcConfig {
                window_blocks,
                retention_blocks,
            },
            validator_key(),
        )
    }

    #[test]
    fn serves_verifiable_non_inclusion_over_the_configured_window() {
        let mut vrpc = vrpc(4, 8);
        let validator = vrpc.validator_pubkey();

        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        // An unseen nullifier proves non-inclusion, and the response
        // self-verifies against the validator's key across a wire round-trip.
        let response = vrpc.non_inclusion(sigil(2).nullifier());
        let wire = NonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &sigil(2).nullifier()));

        // A nullifier in the window must NOT prove non-inclusion.
        let spent = vrpc.non_inclusion(sigil(1).nullifier());
        assert!(!spent.verify(&validator, &sigil(1).nullifier()));

        // A response is worthless against a different validator key...
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!response.verify(&other.public(), &sigil(2).nullifier()));
        // ...or when re-purposed as an answer for a different nullifier (an
        // untrusted server must not substitute a proof for another nullifier).
        assert!(!response.verify(&validator, &sigil(3).nullifier()));
    }

    #[test]
    fn serves_range_non_inclusion_and_binds_its_terms() {
        // B = 2, generous retention. Six nullifier-bearing blocks.
        let mut vrpc = vrpc(2, 100);
        let validator = vrpc.validator_pubkey();
        for i in 1..=6u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        // A fresh nullifier's range from the start of history to the tip
        // self-verifies across a wire round-trip, for the caller's own known
        // window B = 2.
        let response = vrpc.range_non_inclusion(fresh, &empty).unwrap();
        let wire = RangeNonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &fresh, &empty, 2));

        // It is bound to every term the caller holds: the nullifier, the
        // anchor root (a range served for another anchor fails under this
        // one), and the validator; the window B is the caller's own, never
        // read off the wire. The tip is the signed root's own newest leaf,
        // so a range stopping short fails too.
        assert!(!wire.verify(&validator, &sigil(98).nullifier(), &empty, 2));
        assert!(!wire.verify(&validator, &fresh, &StateRoot([5u8; 32]), 2));
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap()).public();
        assert!(!wire.verify(&other, &fresh, &empty, 2));
        let mut short = wire.clone();
        short.range.tiles.pop();
        assert!(!short.verify(&validator, &fresh, &empty, 2));

        // A nullifier spent within the range does not get a valid range proof.
        let spent = sigil(3).nullifier();
        let spent_range = vrpc.range_non_inclusion(spent, &empty).unwrap();
        assert!(!spent_range.verify(&validator, &spent, &empty, 2));
    }

    #[test]
    fn range_non_inclusion_falls_back_to_the_archive_beyond_retention() {
        use crate::archive::Archive;

        // A vRPC (B = 2, retention B' = 4) and an archive share the validator
        // and the same blocks, so a client can use either.
        let validator = validator_key();
        let vpub = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 2,
                retention_blocks: 4,
            },
            validator.clone(),
        );
        let mut archive = Archive::new(2, validator);
        for i in 1..=10u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        // The anchor is older than the vRPC retains, so the vRPC cannot tile it…
        assert!(vrpc.range_non_inclusion(fresh, &empty).is_none());
        // …but the archive tiles the whole gap, and it self-verifies.
        let response = archive.range_non_inclusion(fresh, &empty).unwrap();
        assert!(response.verify(&vpub, &fresh, &empty, 2));
    }

    #[test]
    fn serves_verifiable_inclusion_for_spent_nullifiers() {
        let mut vrpc = vrpc(2, 4);
        let validator = vrpc.validator_pubkey();

        // Unspent: nothing to prove.
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());

        // Spent: the response self-verifies across a wire round-trip...
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let response = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &sigil(1).nullifier()));

        // ...but is worthless against a different validator key.
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!wire.verify(&other.public(), &sigil(1).nullifier()));

        // Expiring out of the B=2 window changes nothing: the retained
        // blocks still hold the record, so inclusion serves through B'.
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let later = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        assert!(later.verify(&validator, &sigil(1).nullifier()));
        // However far the tip has moved, the proof is served under the root
        // the ledger had right after the sigil's block — the block is that
        // root's newest leaf — and the same proof re-signed at the tip fails.
        assert_eq!(later.signed_root.root, wire.signed_root.root);
        let mut at_tip = later.clone();
        at_tip.signed_root = vrpc.non_inclusion(Nullifier::RESERVED).signed_root;
        assert_ne!(at_tip.signed_root.root, wire.signed_root.root);
        assert!(!at_tip.verify(&validator, &sigil(1).nullifier()));

        // Past retention B' = 4 the record is gone: the caller falls back
        // to an archive.
        vrpc.ingest_block(4, [bundle(&[sigil(4)])]);
        vrpc.ingest_block(5, [bundle(&[sigil(5)])]);
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());
    }

    #[test]
    fn full_vrpc_serves_window_and_history_from_one_ledger() {
        use crate::archive::ArchiveApi;

        let mut vrpc: FullVrpc = FullVrpc::new(
            VrpcConfig {
                window_blocks: 2,
                retention_blocks: 4,
            },
            validator_key(),
        );
        let validator = vrpc.validator_pubkey();
        let nullifier = sigil(1).nullifier();

        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        // Window side: spent, so no non-inclusion, and inclusion serves.
        assert!(!vrpc.non_inclusion(nullifier).verify(&validator, &nullifier));
        assert!(
            vrpc.inclusion(nullifier)
                .unwrap()
                .verify(&validator, &nullifier)
        );
        // History side (MMR, via the archive API) — same ledger, same ingest.
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&validator, &nullifier)
        );

        // Two more blocks expire the spend from the B=2 window: the window
        // truthfully forgets it (non-inclusion verifies), while the retained
        // blocks keep serving its inclusion.
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        assert!(vrpc.non_inclusion(nullifier).verify(&validator, &nullifier));
        assert!(
            vrpc.inclusion(nullifier)
                .unwrap()
                .verify(&validator, &nullifier)
        );

        // Past retention B' = 4 the vRPC's reach ends; the SAME service
        // still proves the full history through its sigil log.
        vrpc.ingest_block(4, [bundle(&[sigil(4)])]);
        vrpc.ingest_block(5, [bundle(&[sigil(5)])]);
        assert!(vrpc.inclusion(nullifier).is_none());
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&validator, &nullifier)
        );
    }
}
