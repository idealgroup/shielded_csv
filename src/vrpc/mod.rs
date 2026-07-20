//! The vRPC (verifiable RPC): a read-only service that serves clients real,
//! self-verifying non-inclusion proofs over a *configurable* window of DA
//! blocks, plus a validator-signed [`StateRoot`](crate::ledger::StateRoot) they can trust out-of-band.
//!
//! A wallet building a transaction must show its nullifier has not already been
//! spent — a non-inclusion proof against the ledger's sliding SMT window. The
//! vRPC runs a pruned [`Ledger<NonInclusionOnly>`]: it scans the DA layer (like
//! the publisher) but keeps only the non-inclusion accumulator, so it is cheap
//! to run and can be replicated.
//!
//! # Configurable window
//!
//! The window the vRPC serves, [`VrpcConfig::window_blocks`] (`B'`), is
//! independent of the publisher's *consensus* window `B`. A vRPC typically runs
//! a **wider** window (e.g. `2 * B`): consensus only guarantees uniqueness over
//! the last `B` nullifier-bearing blocks, but a wallet wants to prove its
//! nullifier is fresh against a safer, deeper horizon before a sigil is final.
//! Because [`Ledger`] expiry counts nullifier-bearing blocks against its own
//! `window_blocks`, serving a wider window is just a larger config — the vRPC
//! retains (and can disprove membership over) more blocks than consensus does.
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

use crate::ledger::smt::{
    CompiledInclusionProof, CompiledNonInclusionProof, SmtAccumulator, key_of,
};
use crate::ledger::{
    BlockOutcome, Cursor, FullState, Ledger, LedgerConfig, LedgerState, NonInclusionOnly,
    SignedRoot, ValidatorKey, WindowQueries,
};
use crate::poseidon::Digest;

pub mod client;
pub mod server;

/// Configuration for a [`Vrpc`] service.
#[derive(Debug, Clone, Copy)]
pub struct VrpcConfig {
    /// The non-inclusion window `B'` this vRPC serves proofs over, in
    /// nullifier-bearing DA blocks. Independent of (and typically `>=`) the
    /// publisher's consensus window `B` — e.g. `2 * B`.
    pub window_blocks: u32,
}

/// A verifiable-RPC service, generic over its ledger shape: pruned
/// ([`Vrpc`], the common standalone form) or full ([`FullVrpc`], sharing one
/// ledger with an archive — the MMR history rides along in the same state).
pub struct VrpcService<S: LedgerState> {
    config: VrpcConfig,
    ledger: Ledger<S>,
    validator: ValidatorKey,
}

/// The pruned vRPC: non-inclusion window only (cheap to run, replicable).
pub type Vrpc = VrpcService<NonInclusionOnly>;

/// A vRPC over a full ledger: serves the same window queries *plus* — via
/// [`ArchiveApi`](crate::archive::ArchiveApi) — full-history inclusion
/// proofs, from one shared state.
pub type FullVrpc = VrpcService<FullState>;

impl<S: LedgerState> VrpcService<S>
where
    Ledger<S>: WindowQueries,
{
    /// An in-memory vRPC (loses its window on exit).
    pub fn new(config: VrpcConfig, validator: ValidatorKey) -> Self {
        Self {
            config,
            ledger: Ledger::new(Self::ledger_config(config)),
            validator,
        }
    }

    /// A vRPC whose window + scan cursor persist to (and reload from) `dir`, so
    /// it resumes after a restart. The SMT itself is rebuilt from the retained
    /// window on open (a pruned node keeps no MMR).
    pub fn open(config: VrpcConfig, validator: ValidatorKey, dir: PathBuf) -> io::Result<Self> {
        Ok(Self {
            config,
            ledger: Ledger::open(Self::ledger_config(config), dir)?,
            validator,
        })
    }

    fn ledger_config(config: VrpcConfig) -> LedgerConfig {
        LedgerConfig {
            window_blocks: config.window_blocks,
        }
    }

    /// The resume cursor (last ingested DA block), or `None` if it has ingested
    /// nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.ledger.cursor()
    }

    /// Ingest a scanned DA block, recording its hash and checkpointing to disk
    /// (a no-op for an in-memory vRPC). This is what the scan loop drives.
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

    /// The window `B'` this vRPC serves.
    pub fn window_blocks(&self) -> u32 {
        self.config.window_blocks
    }

    /// The height of the last ingested DA block, or `None`.
    pub fn tip_height(&self) -> Option<u32> {
        self.ledger.last_height()
    }

    /// The validator's public key — the identity clients pin roots against.
    pub fn validator_pubkey(&self) -> XOnlyPublicKey {
        self.validator.public()
    }

    /// Read access to the underlying ledger (e.g. for history queries on a
    /// [`FullVrpc`]).
    pub fn ledger(&self) -> &Ledger<S> {
        &self.ledger
    }

    /// The current state root, signed by the validator.
    pub fn signed_root(&self) -> SignedRoot {
        self.validator.sign(self.ledger.root())
    }

    /// A complete, self-verifying non-inclusion response for `nullifier`.
    pub fn non_inclusion(&self, nullifier: Digest) -> NonInclusionResponse {
        NonInclusionResponse {
            nullifier,
            proof: self.ledger.compiled_non_inclusion_proof(&nullifier),
            signed_root: self.signed_root(),
            window_blocks: self.config.window_blocks,
            tip_height: self.ledger.last_height(),
        }
    }

    /// A complete, self-verifying *inclusion* response for `nullifier`, or
    /// `None` if it is not in the retained window (never spent, or expired).
    /// This is what a payment recipient checks: the sender's transition landed.
    pub fn inclusion(&self, nullifier: Digest) -> Option<InclusionResponse> {
        Some(InclusionResponse {
            nullifier,
            proof: self.ledger.compiled_inclusion_proof(&nullifier)?,
            signed_root: self.signed_root(),
            window_blocks: self.config.window_blocks,
            tip_height: self.ledger.last_height(),
        })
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
    /// The window `B'` the serving vRPC covers.
    pub window_blocks: u32,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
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

    /// Verify this response proves `nullifier` is absent from the window,
    /// against a root signed by `expected_validator`. In order:
    ///
    /// 1. the root is signed by *exactly* `expected_validator` (a valid
    ///    signature by any other key proves nothing),
    /// 2. that root carries a non-inclusion (SMT) commitment,
    /// 3. the compiled proof shows the nullifier's key maps to the zero value.
    pub fn verify(&self, expected_validator: &XOnlyPublicKey) -> bool {
        if &self.signed_root.validator != expected_validator || !self.signed_root.verify() {
            return false;
        }
        let Some(root) = self.signed_root.root.non_inclusion else {
            return false;
        };
        SmtAccumulator::verify_compiled_non_inclusion(&root, &key_of(&self.nullifier), &self.proof)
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
    /// The window `B'` the serving vRPC covers.
    pub window_blocks: u32,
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

    /// Verify this response proves `nullifier` is present in the window,
    /// against a root signed by `expected_validator` (same pinning rules as
    /// [`NonInclusionResponse::verify`]).
    pub fn verify(&self, expected_validator: &XOnlyPublicKey) -> bool {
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

    fn vrpc(window_blocks: u32) -> Vrpc {
        Vrpc::new(VrpcConfig { window_blocks }, validator_key())
    }

    #[test]
    fn serves_verifiable_non_inclusion_over_the_configured_window() {
        let mut vrpc = vrpc(4);
        let validator = vrpc.validator_pubkey();

        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);

        // An unseen nullifier proves non-inclusion, and the response
        // self-verifies against the validator's key across a wire round-trip.
        let response = vrpc.non_inclusion(sigil(2).nullifier());
        let wire = NonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator));

        // A nullifier in the window must NOT prove non-inclusion.
        let spent = vrpc.non_inclusion(sigil(1).nullifier());
        assert!(!spent.verify(&validator));

        // A response is worthless against a different validator key.
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!response.verify(&other.public()));
    }

    #[test]
    fn wider_window_disproves_membership_consensus_already_expired() {
        // The vRPC runs a wide window B' = 4. A B = 2 consensus window would
        // expire sigil(1) after two later nullifier-bearing blocks, but the
        // vRPC still retains it, so it can still prove sigil(1) *is* present
        // (non-inclusion fails) where consensus no longer could.
        let mut vrpc = vrpc(4);
        let validator = vrpc.validator_pubkey();
        // Four nullifier-bearing blocks: the B'=4 window holds sigils 1..=4.
        for i in 1..=4u128 {
            vrpc.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }
        // sigil(1) is the oldest of four retained blocks — still inside B'=4.
        assert!(!vrpc.non_inclusion(sigil(1).nullifier()).verify(&validator));

        // A fifth nullifier-bearing block expires block 1 from the B'=4 window.
        vrpc.ingest_block(5, [encode_bundle(&[sigil(5)])]);
        assert!(vrpc.non_inclusion(sigil(1).nullifier()).verify(&validator));
    }

    #[test]
    fn serves_verifiable_inclusion_for_spent_nullifiers() {
        let mut vrpc = vrpc(2);
        let validator = vrpc.validator_pubkey();

        // Unspent: no membership proof exists.
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());

        // Spent: the response self-verifies across a wire round-trip...
        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        let response = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator));

        // ...but is worthless against a different validator key.
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!wire.verify(&other.public()));

        // Expired out of the window: membership is no longer provable.
        vrpc.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [encode_bundle(&[sigil(3)])]);
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());
    }

    #[test]
    fn full_vrpc_serves_window_and_history_from_one_ledger() {
        use crate::archive::ArchiveApi;

        let mut vrpc: FullVrpc = FullVrpc::new(VrpcConfig { window_blocks: 2 }, validator_key());
        let validator = vrpc.validator_pubkey();
        let nullifier = sigil(1).nullifier();

        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);

        // Window side (SMT): spent, so no non-inclusion, and membership holds.
        assert!(!vrpc.non_inclusion(nullifier).verify(&validator));
        assert!(vrpc.inclusion(nullifier).unwrap().verify(&validator));
        // History side (MMR, via the archive API) — same ledger, same ingest.
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&validator)
        );

        // Two more blocks expire the spend from the B'=2 window: the window
        // truthfully forgets it...
        vrpc.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [encode_bundle(&[sigil(3)])]);
        assert!(vrpc.non_inclusion(nullifier).verify(&validator));
        assert!(vrpc.inclusion(nullifier).is_none());
        // ...while the SAME service still proves the full history.
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&validator)
        );
    }

    #[test]
    fn signed_root_binds_to_the_validator() {
        let vrpc = vrpc(4);
        let signed = vrpc.signed_root();
        assert!(signed.verify());
        assert_eq!(signed.validator, vrpc.validator_pubkey());
    }
}
