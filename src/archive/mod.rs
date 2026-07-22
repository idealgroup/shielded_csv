//! The archival node: a read-only service over the *entire* nullifier history.
//!
//! Where the vRPC ([`crate::vrpc`]) answers "is this nullifier absent from the
//! recent window?", the archive answers the complementary long-range question:
//! "was this nullifier ever accepted?" — an MMR inclusion proof against the
//! full history, however old the sigil. It runs a [`Ledger<InclusionOnly>`]
//! (per the spec: "maintains all sigils … since the history of time"), which
//! keeps its history on disk when opened with a data dir.
//!
//! # Trust
//!
//! Same model as the vRPC: the archive is untrusted, so responses are
//! self-verifying — the MMR proof verifies against a validator-signed root
//! ([`SignedRoot`], inclusion side), and the client pins the validator's
//! public key. See [`ArchiveInclusionResponse::verify`].

use std::io;
use std::path::PathBuf;

use secp256k1::XOnlyPublicKey;
use serde::{Deserialize, Serialize};

use crate::ledger::mmr::{MmrAccumulator, MmrInclusionProof};
use crate::ledger::{
    BlockOutcome, Cursor, HistoryQueries, InclusionOnly, Ledger, LedgerConfig, SignedRoot,
    ValidatorKey, accumulator::InclusionAccumulator,
};
use crate::poseidon::Digest;

pub mod client;
pub mod server;

/// An archival-node service over the append-only inclusion ledger.
pub struct Archive {
    ledger: Ledger<InclusionOnly>,
    validator: ValidatorKey,
}

impl Archive {
    /// An in-memory archive (loses its history on exit). `window_blocks` is
    /// the consensus window `B`: the archive keeps the full MMR but must run
    /// the same `B` as every node so it rejects replays within the window and
    /// its inclusion root matches a full node's (retention beyond `B` is
    /// pointless — the archive never prunes the MMR).
    pub fn new(window_blocks: u32, validator: ValidatorKey) -> Self {
        Self {
            ledger: Ledger::new(LedgerConfig::new(window_blocks)),
            validator,
        }
    }

    /// An archive whose MMR + scan cursor persist to (and reload from) `dir`,
    /// keeping the full history on disk rather than in RAM.
    pub fn open(window_blocks: u32, validator: ValidatorKey, dir: PathBuf) -> io::Result<Self> {
        Ok(Self {
            ledger: Ledger::open(LedgerConfig::new(window_blocks), dir)?,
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

    /// A complete, self-verifying inclusion response for `nullifier` against
    /// the full history, or `None` if it was never accepted.
    pub fn inclusion(&self, nullifier: Digest) -> Option<ArchiveInclusionResponse> {
        Some(ArchiveInclusionResponse {
            nullifier,
            proof: self.ledger.prove_nullifier(&nullifier)?,
            signed_root: self.signed_root(),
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
    fn inclusion(&self, nullifier: Digest) -> Option<ArchiveInclusionResponse>;

    /// The current state root, signed by the validator.
    fn signed_root(&self) -> SignedRoot;

    /// The height of the last ingested DA block, or `None`.
    fn tip_height(&self) -> Option<u32>;

    /// The validator's public key — the identity clients pin roots against.
    fn validator_pubkey(&self) -> XOnlyPublicKey;
}

impl ArchiveApi for Archive {
    fn inclusion(&self, nullifier: Digest) -> Option<ArchiveInclusionResponse> {
        Archive::inclusion(self, nullifier)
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

/// An MMR inclusion proof that a nullifier is in the full history, bundled
/// with the validator-signed root it verifies against. Unlike the vRPC's
/// window-bound proofs, this never expires — only the root advances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveInclusionResponse {
    /// The nullifier this proves was accepted.
    pub nullifier: Digest,
    /// The MMR inclusion proof (Merkle path to the bagged root).
    pub proof: MmrInclusionProof,
    /// The validator-signed root the proof verifies against.
    pub signed_root: SignedRoot,
    /// The archive's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl ArchiveInclusionResponse {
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

    /// Verify this response proves `expected_nullifier` is in the archived
    /// history, against a root signed by *exactly* `expected_validator` (same
    /// pinning rules as the vRPC responses, including the request-binding
    /// check that the response answers the nullifier asked about).
    pub fn verify(&self, expected_validator: &XOnlyPublicKey, expected_nullifier: &Digest) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        if &self.signed_root.validator != expected_validator || !self.signed_root.verify() {
            return false;
        }
        let Some(root) = self.signed_root.root.inclusion else {
            return false;
        };
        MmrAccumulator::verify_inclusion(&root, &self.nullifier, &self.proof)
    }
}

#[cfg(test)]
mod tests {
    use secp256k1::SecretKey;

    use super::*;
    use crate::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
    use crate::resource::id::IDSeed;

    /// A distinct, validly-signed sigil per `i`.
    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    fn archive() -> Archive {
        Archive::new(
            4,
            ValidatorKey::new(SecretKey::from_slice(&[7u8; 32]).unwrap()),
        )
    }

    #[test]
    fn rejects_replays_within_the_window_like_a_full_node() {
        // A re-published sigil within the window B must not be appended a
        // second time, so the archive-only inclusion root matches a full
        // node's (which rejects the replay via its SMT).
        let mut archive = archive(); // B = 4
        let mut full = crate::ledger::Ledger::<crate::ledger::FullState>::new(
            crate::ledger::LedgerConfig::new(4),
        );

        let block = |i: u128| encode_bundle(&[sigil(i)]);
        for i in 1..=3u128 {
            archive.ingest_block(i as u32, [block(i)]);
            full.ingest_block(i as u32, [block(i)]);
        }
        // Replay sigil(1) in a later block, still inside B=4.
        let replay = archive.ingest_block(4, [block(1)]);
        assert_eq!(replay.accepted, 0, "replay within the window is rejected");
        full.ingest_block(4, [block(1)]);

        // The archive's inclusion root equals the full node's.
        assert_eq!(
            archive.signed_root().root.inclusion,
            full.root().inclusion,
            "archive MMR must not diverge on a replay"
        );
    }

    #[test]
    fn serves_verifiable_inclusion_over_the_full_history() {
        let mut archive = archive();
        let validator = archive.validator_pubkey();

        // Never accepted: no proof.
        assert!(archive.inclusion(sigil(1).nullifier()).is_none());

        // Accepted: the response self-verifies across a wire round-trip.
        archive.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        let wire = ArchiveInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&validator, &sigil(1).nullifier()));

        // A response is worthless against a different validator key...
        let other = ValidatorKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
        assert!(!wire.verify(&other.public(), &sigil(1).nullifier()));
        // ...or as an answer for a nullifier other than the one it proves.
        assert!(!wire.verify(&validator, &sigil(2).nullifier()));
    }

    #[test]
    fn history_never_expires() {
        // Unlike the vRPC's sliding window, the archive proves inclusion for
        // sigils arbitrarily many blocks in the past.
        let mut archive = archive();
        let validator = archive.validator_pubkey();
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }
        // The very first sigil is still provable against the *current* root.
        let response = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert!(response.verify(&validator, &sigil(1).nullifier()));
        // A proof for one nullifier does not verify as an answer for another.
        assert!(!response.verify(&validator, &sigil(2).nullifier()));
    }
}
