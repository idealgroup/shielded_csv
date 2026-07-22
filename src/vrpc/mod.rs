//! The vRPC (verifiable RPC): a read-only service that serves clients real,
//! self-verifying non-inclusion proofs, plus a validator-signed
//! [`StateRoot`](crate::ledger::StateRoot) they can trust out-of-band.
//!
//! A wallet building a transaction must show its nullifier has not already
//! been spent — a non-inclusion proof against the ledger's sliding SMT
//! window. The vRPC runs a pruned [`Ledger<NonInclusionOnly>`]: it scans the
//! DA layer (like the publisher) but keeps only the non-inclusion side, so it
//! is cheap to run and can be replicated.
//!
//! # Consensus window `B` vs. retention `B'`
//!
//! There is ONE consensus window `B` ([`VrpcConfig::window_blocks`]) — every
//! node expires nullifiers from the SMT after `B` nullifier-bearing blocks,
//! so all nodes agree on the SMT root. What distinguishes a vRPC is
//! *retention* `B'` ([`VrpcConfig::retention_blocks`]): it keeps the last
//! `B'` per-block SMT roots (committed in the SMT-history MMR, part of the
//! signed root) plus enough block data to rebuild any of those historical
//! windows — so it can serve a non-inclusion proof *as of* any
//! nullifier-bearing block within `B'`, however long ago that window itself
//! expired. See [`HistoricalNonInclusionResponse`].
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

use crate::archive::{ArchiveApi, ArchiveInclusionResponse};
use crate::ledger::mmr::MmrConsistencyProof;
use crate::ledger::smt::{
    CompiledInclusionProof, CompiledNonInclusionProof, SmtAccumulator, key_of,
};
use crate::ledger::{
    BlockOutcome, Cursor, FullState, HistoricalNonInclusion, HistoryQueries, Ledger, LedgerConfig,
    LedgerState, NonInclusionOnly, SharedLedger, SignedRoot, ValidatorKey, WindowQueries, share,
};
use crate::poseidon::Digest;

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
pub struct VrpcService<S: LedgerState> {
    config: VrpcConfig,
    ledger: SharedLedger<S>,
    validator: ValidatorKey,
}

/// The pruned vRPC: non-inclusion window only (cheap to run, replicable).
pub type Vrpc = VrpcService<NonInclusionOnly>;

/// A vRPC over a full ledger: serves the same window queries *plus* — via
/// [`ArchiveApi`] — full-history inclusion
/// proofs, from one shared state.
pub type FullVrpc = VrpcService<FullState>;

impl<S: LedgerState> VrpcService<S>
where
    Ledger<S>: WindowQueries,
{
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
        // To rebuild the window as of any of the last B' checkpoints, the
        // deque must retain the B blocks *before* the oldest one too.
        LedgerConfig::with_retention(
            config.window_blocks,
            config.retention_blocks + config.window_blocks,
        )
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

    /// The retention `B'`: how far back historical proofs are served.
    pub fn retention_blocks(&self) -> u32 {
        self.config.retention_blocks
    }

    /// The height of the last ingested DA block, or `None`.
    pub fn tip_height(&self) -> Option<u32> {
        self.ledger.lock().unwrap().last_height()
    }

    /// The validator's public key — the identity clients pin roots against.
    pub fn validator_pubkey(&self) -> XOnlyPublicKey {
        self.validator.public()
    }

    /// The shared handle to the underlying ledger.
    pub fn ledger(&self) -> &SharedLedger<S> {
        &self.ledger
    }

    /// The current state root, signed by the validator.
    pub fn signed_root(&self) -> SignedRoot {
        self.validator.sign(self.ledger.lock().unwrap().root())
    }

    /// A complete, self-verifying non-inclusion response for `nullifier`.
    pub fn non_inclusion(&self, nullifier: Digest) -> NonInclusionResponse {
        let ledger = self.ledger.lock().unwrap();
        NonInclusionResponse {
            nullifier,
            proof: ledger.compiled_non_inclusion_proof(&nullifier),
            signed_root: self.validator.sign(ledger.root()),
            window_blocks: self.config.window_blocks,
            history_leaves: ledger.history_leaf_count(),
            tip_height: ledger.last_height(),
        }
    }

    /// A consistency proof that the current signed root extends the client's
    /// anchor at `from_leaves` SMT-history leaves — how a client refreshes its
    /// trusted root (see [`crate::wallet::Wallet::try_advance_anchor`]). `None`
    /// if `from_leaves` is not strictly in the past, or its history has been
    /// pruned beyond this vRPC's retention (the client must fall back to an
    /// archive). Pins the target to `to_leaves` so a concurrently advancing
    /// ledger cannot race the check.
    pub fn root_consistency(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<RootConsistencyResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(RootConsistencyResponse {
            proof: ledger.history_consistency_proof(from_leaves, to_leaves)?,
            to_history_leaves: to_leaves,
            signed_root: self.validator.sign(ledger.root()),
        })
    }

    /// A complete, self-verifying *historical* non-inclusion response:
    /// `nullifier` was absent from the consensus window as of
    /// nullifier-bearing block `height`. `None` if `height` bears no
    /// nullifiers or is beyond retention.
    pub fn historical_non_inclusion(
        &self,
        nullifier: Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(HistoricalNonInclusionResponse {
            nullifier,
            historical: ledger.historical_non_inclusion(&nullifier, height)?,
            signed_root: self.validator.sign(ledger.root()),
            tip_height: ledger.last_height(),
        })
    }

    /// A complete, self-verifying *inclusion* response for `nullifier`, or
    /// `None` if it is not in the retained window (never spent, or expired).
    /// This is what a payment recipient checks: the sender's transition landed.
    pub fn inclusion(&self, nullifier: Digest) -> Option<InclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(InclusionResponse {
            nullifier,
            proof: ledger.compiled_inclusion_proof(&nullifier)?,
            signed_root: self.validator.sign(ledger.root()),
            window_blocks: self.config.window_blocks,
            history_leaves: ledger.history_leaf_count(),
            tip_height: ledger.last_height(),
        })
    }
}

impl ArchiveApi for FullVrpc {
    fn inclusion(&self, nullifier: Digest) -> Option<ArchiveInclusionResponse> {
        let ledger = self.ledger.lock().unwrap();
        Some(ArchiveInclusionResponse {
            nullifier,
            proof: ledger.prove_nullifier(&nullifier)?,
            signed_root: self.validator.sign(ledger.root()),
            history_leaves: ledger.history_leaf_count(),
            tip_height: ledger.last_height(),
        })
    }

    fn historical_non_inclusion(
        &self,
        nullifier: Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusionResponse> {
        FullVrpc::historical_non_inclusion(self, nullifier, height)
    }

    fn root_consistency(&self, from: u64, to: u64) -> Option<RootConsistencyResponse> {
        FullVrpc::root_consistency(self, from, to)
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
/// wire (see [`Self::to_bytes`]); also the uniqueness proof a wallet attaches
/// to its [`Transaction`](crate::transaction::Transaction).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonInclusionResponse {
    /// The nullifier this proves is absent from the window.
    pub nullifier: Digest,
    /// The compiled, self-verifying non-inclusion proof.
    pub proof: CompiledNonInclusionProof,
    /// The validator-signed root the proof verifies against.
    pub signed_root: SignedRoot,
    /// The consensus uniqueness window `B`.
    pub window_blocks: u32,
    /// The SMT-history leaf count at `signed_root` — the target a client
    /// requests a root-consistency proof up to when advancing its anchor.
    pub history_leaves: u64,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

/// A [`RootConsistencyResponse`]'s verify result plus the trusted root it
/// establishes — the append-only successor a client can advance its anchor to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConsistencyResponse {
    /// The proof that `signed_root` extends the client's anchor.
    pub proof: MmrConsistencyProof,
    /// The SMT-history leaf count at `signed_root` (the client's new anchor
    /// count on success).
    pub to_history_leaves: u64,
    /// The validator-signed root the proof advances to.
    pub signed_root: SignedRoot,
}

impl RootConsistencyResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("response serialises")
    }

    /// Decode; `None` unless `bytes` is exactly one encoded response.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (r, read): (Self, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        (read == bytes.len()).then_some(r)
    }

    /// Verify the signed root is by `expected_validator`, and return its
    /// [`StateRoot`](crate::ledger::StateRoot) and history-leaf count so the
    /// caller can pass them to
    /// [`Wallet::try_advance_anchor`](crate::wallet::Wallet::try_advance_anchor)
    /// with `self.proof`. (The consistency proof itself is checked there,
    /// against the caller's own anchor.)
    pub fn verify_signature(&self, expected_validator: &XOnlyPublicKey) -> bool {
        &self.signed_root.validator == expected_validator && self.signed_root.verify()
    }
}

impl NonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("response serialises")
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (response, read): (Self, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        (read == bytes.len()).then_some(response)
    }

    /// Verify this response proves `expected_nullifier` is absent from the
    /// window, against a root signed by `expected_validator`. In order:
    ///
    /// 1. the response answers the nullifier the caller asked about (an
    ///    untrusted server must not be able to substitute a proof for a
    ///    *different* nullifier that happens to be absent),
    /// 2. the root is signed by *exactly* `expected_validator` (a valid
    ///    signature by any other key proves nothing),
    /// 3. that root carries a non-inclusion (SMT) commitment,
    /// 4. the compiled proof shows the nullifier's key maps to the zero value.
    pub fn verify(&self, expected_validator: &XOnlyPublicKey, expected_nullifier: &Digest) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        if &self.signed_root.validator != expected_validator || !self.signed_root.verify() {
            return false;
        }
        let Some(root) = self.signed_root.root.non_inclusion else {
            return false;
        };
        SmtAccumulator::verify_compiled_non_inclusion(&root, &key_of(&self.nullifier), &self.proof)
    }
}

/// A [`HistoricalNonInclusion`] bundled with the signed current root it
/// verifies against: `nullifier` was absent from the consensus window as of
/// block `historical.height` — provable long after that window expired,
/// because the historical SMT root is committed in the signed root's
/// SMT-history MMR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalNonInclusionResponse {
    /// The nullifier this proves was absent as of the historical block.
    pub nullifier: Digest,
    /// The historical window snapshot proof.
    pub historical: HistoricalNonInclusion,
    /// The validator-signed *current* root the proof verifies against.
    pub signed_root: SignedRoot,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl HistoricalNonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("response serialises")
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (response, read): (Self, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        (read == bytes.len()).then_some(response)
    }

    /// Verify against `expected_validator` (same pinning rules as
    /// [`NonInclusionResponse::verify`]): the response answers the
    /// `expected_nullifier` *and* the `expected_height` the caller asked
    /// about, the current root is signed, the historical root is committed in
    /// its SMT-history MMR, and the nullifier is absent from it.
    pub fn verify(
        &self,
        expected_validator: &XOnlyPublicKey,
        expected_nullifier: &Digest,
        expected_height: u32,
    ) -> bool {
        if &self.nullifier != expected_nullifier || self.historical.height != expected_height {
            return false;
        }
        if &self.signed_root.validator != expected_validator || !self.signed_root.verify() {
            return false;
        }
        let Some(history_root) = self.signed_root.root.smt_history else {
            return false;
        };
        self.historical.verify(&history_root, &self.nullifier)
    }
}

/// An SMT membership proof that a nullifier IS in the window — the recipient's
/// counterpart to [`NonInclusionResponse`]: it shows the sender's transition
/// landed on the ledger before the recipient credits the coin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionResponse {
    /// The nullifier this proves is present in the window.
    pub nullifier: Digest,
    /// The compiled, self-verifying membership proof.
    pub proof: CompiledInclusionProof,
    /// The validator-signed root the proof verifies against.
    pub signed_root: SignedRoot,
    /// The consensus uniqueness window `B`.
    pub window_blocks: u32,
    /// The SMT-history leaf count at `signed_root` — the target a recipient
    /// requests a consistency proof up to when advancing its anchor.
    pub history_leaves: u64,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl InclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("response serialises")
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (response, read): (Self, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        (read == bytes.len()).then_some(response)
    }

    /// Verify this response proves `expected_nullifier` is present in the
    /// window, against a root signed by `expected_validator` (same pinning
    /// rules as [`NonInclusionResponse::verify`], including the request-binding
    /// check that the response answers the nullifier asked about).
    pub fn verify(&self, expected_validator: &XOnlyPublicKey, expected_nullifier: &Digest) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        if &self.signed_root.validator != expected_validator || !self.signed_root.verify() {
            return false;
        }
        let Some(root) = self.signed_root.root.non_inclusion else {
            return false;
        };
        SmtAccumulator::verify_compiled_inclusion(&root, &self.nullifier, &self.proof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
    use crate::resource::id::IDSeed;
    use secp256k1::SecretKey;

    /// A distinct, validly-signed sigil per `i`.
    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    fn validator_key() -> ValidatorKey {
        ValidatorKey::new(SecretKey::from_slice(&[7u8; 32]).unwrap())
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

        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);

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
    fn serves_historical_non_inclusion_after_consensus_expiry() {
        // Consensus window B = 2, retention B' = 4: the SMT expires like
        // every node's, but historical windows stay provable.
        let mut vrpc = vrpc(2, 4);
        let validator = vrpc.validator_pubkey();
        for i in 1..=4u128 {
            vrpc.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }

        // Consensus-honest: sigil(1) has expired from the B=2 window, so its
        // CURRENT non-inclusion verifies (that is what consensus says).
        assert!(
            vrpc.non_inclusion(sigil(1).nullifier())
                .verify(&validator, &sigil(1).nullifier())
        );

        // The historical window as of block 1 still proves what mattered at
        // publication time: a fresh nullifier was absent...
        let fresh = sigil(9).nullifier();
        let response = vrpc.historical_non_inclusion(fresh, 1).unwrap();
        let wire = HistoricalNonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &fresh, 1));
        // ...bound to the height asked about: the same proof must not pass as
        // an answer for a different height.
        assert!(!wire.verify(&validator, &fresh, 2));

        // ...while sigil(1) itself was PRESENT at block 1, so its historical
        // "non-inclusion" must not verify.
        let spent = vrpc
            .historical_non_inclusion(sigil(1).nullifier(), 1)
            .unwrap();
        assert!(!spent.verify(&validator, &sigil(1).nullifier(), 1));

        // A height bearing no nullifiers is not provable, and neither is one
        // beyond retention.
        assert!(vrpc.historical_non_inclusion(fresh, 99).is_none());
        for i in 5..=9u128 {
            vrpc.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }
        assert!(vrpc.historical_non_inclusion(fresh, 1).is_none());
    }
    #[test]
    fn serves_verifiable_inclusion_for_spent_nullifiers() {
        let mut vrpc = vrpc(2, 8);
        let validator = vrpc.validator_pubkey();

        // Unspent: no membership proof exists.
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());

        // Spent: the response self-verifies across a wire round-trip...
        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        let response = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &sigil(1).nullifier()));

        // ...but is worthless against a different validator key.
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!wire.verify(&other.public(), &sigil(1).nullifier()));

        // Expired out of the window: membership is no longer provable.
        vrpc.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [encode_bundle(&[sigil(3)])]);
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

        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);

        // Window side (SMT): spent, so no non-inclusion, and membership holds.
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
        // truthfully forgets it...
        vrpc.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [encode_bundle(&[sigil(3)])]);
        assert!(vrpc.non_inclusion(nullifier).verify(&validator, &nullifier));
        assert!(vrpc.inclusion(nullifier).is_none());
        // ...while the SAME service still proves the full history.
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&validator, &nullifier)
        );
    }

    #[test]
    fn signed_root_binds_to_the_validator() {
        let vrpc = vrpc(4, 8);
        let signed = vrpc.signed_root();
        assert!(signed.verify());
        assert_eq!(signed.validator, vrpc.validator_pubkey());
    }
}
