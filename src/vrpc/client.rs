//! HTTP client for a vRPC's REST API (see [`crate::vrpc::server`]).
//!
//! The vRPC is untrusted, so responses are self-verifying: [`VrpcClient::root`]
//! returns a validator-signed root and [`VrpcClient::non_inclusion`] a proof
//! that verifies against it. A caller pins the validator's public key and
//! checks it — see [`NonInclusionResponse::verify`].

use std::time::Duration;

use secp256k1::XOnlyPublicKey;

use crate::ledger::SignedRoot;
use crate::poseidon::Digest;
use crate::vrpc::{
    HistoricalNonInclusionResponse, InclusionResponse, NonInclusionResponse,
    RangeNonInclusionResponse, RootConsistencyResponse,
};

/// Overall deadline for a vRPC request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for establishing the TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A thin HTTP client for a vRPC endpoint.
#[derive(Debug, Clone)]
pub struct VrpcClient {
    base_url: String,
    http: reqwest::Client,
}

/// Errors talking to a vRPC.
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(reqwest::Error),
    /// The vRPC returned a non-success status.
    Status(u16),
    /// The response body was not a decodable vRPC response.
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "vRPC request failed: {e}"),
            ClientError::Status(code) => write!(f, "vRPC returned status {code}"),
            ClientError::Malformed => write!(f, "vRPC returned a malformed response"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        ClientError::Http(e)
    }
}

impl VrpcClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8090`.
    pub fn new(base_url: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("reqwest client builds with valid timeouts");
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        }
    }

    /// Fetch the current validator-signed state root (`GET /root`). The caller
    /// should check [`SignedRoot::verify`] and that the validator is expected.
    pub async fn root(&self) -> Result<SignedRoot, ClientError> {
        let bytes = self.get_bytes("root").await?;
        let (signed, read): (SignedRoot, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                .map_err(|_| ClientError::Malformed)?;
        if read != bytes.len() {
            return Err(ClientError::Malformed);
        }
        Ok(signed)
    }

    /// Fetch a non-inclusion proof for `nullifier`
    /// (`GET /non-inclusion/{hex}`). The response self-verifies against its
    /// signed root via [`NonInclusionResponse::verify`].
    pub async fn non_inclusion(
        &self,
        nullifier: &Digest,
    ) -> Result<NonInclusionResponse, ClientError> {
        let bytes = self
            .get_bytes(&format!("non-inclusion/{}", hex::encode(nullifier)))
            .await?;
        NonInclusionResponse::from_bytes(&bytes).ok_or(ClientError::Malformed)
    }

    /// Fetch a historical non-inclusion proof: `nullifier` was absent from
    /// the consensus window as of nullifier-bearing block `height`
    /// (`GET /non-inclusion/{hex}/{height}`). `Ok(None)` if that height bears
    /// no nullifiers or is beyond the vRPC's retention (HTTP 404).
    pub async fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Result<Option<HistoricalNonInclusionResponse>, ClientError> {
        match self
            .get_bytes(&format!(
                "non-inclusion/{}/{height}",
                hex::encode(nullifier)
            ))
            .await
        {
            Ok(bytes) => HistoricalNonInclusionResponse::from_bytes(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch a range non-inclusion proof: `nullifier` was absent across every
    /// nullifier-bearing block from SMT-history leaf `from_leaves` to
    /// `to_leaves` (`GET /non-inclusion-range/{hex}/{from}/{to}`). `Ok(None)`
    /// if the range is empty or an older hop is pruned beyond the vRPC's
    /// retention (HTTP 404) — the caller falls back to an archive. The response
    /// self-verifies via [`RangeNonInclusionResponse::verify`].
    pub async fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Result<Option<RangeNonInclusionResponse>, ClientError> {
        match self
            .get_bytes(&format!(
                "non-inclusion-range/{}/{from_leaves}/{to_leaves}",
                hex::encode(nullifier)
            ))
            .await
        {
            Ok(bytes) => RangeNonInclusionResponse::from_bytes(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch a membership proof that `nullifier` IS in the window
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the vRPC does not hold the
    /// nullifier (HTTP 404) — never spent, or expired from the window. The
    /// response self-verifies via [`InclusionResponse::verify`].
    pub async fn inclusion(
        &self,
        nullifier: &Digest,
    ) -> Result<Option<InclusionResponse>, ClientError> {
        match self
            .get_bytes(&format!("inclusion/{}", hex::encode(nullifier)))
            .await
        {
            Ok(bytes) => InclusionResponse::from_bytes(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch a root-consistency proof advancing the client's anchor from
    /// `from_leaves` to `to_leaves` SMT-history leaves
    /// (`GET /consistency/{from}/{to}`). `Ok(None)` if the range is out of the
    /// vRPC's retention (HTTP 404) — the caller falls back to an archive.
    pub async fn root_consistency(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Result<Option<RootConsistencyResponse>, ClientError> {
        match self
            .get_bytes(&format!("consistency/{from_leaves}/{to_leaves}"))
            .await
        {
            Ok(bytes) => RootConsistencyResponse::from_bytes(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch a verified non-inclusion proof: like [`Self::non_inclusion`], but
    /// returns `Ok(true)` only if the proof verifies against `validator`.
    pub async fn verify_non_inclusion(
        &self,
        nullifier: &Digest,
        validator: &XOnlyPublicKey,
    ) -> Result<bool, ClientError> {
        Ok(self
            .non_inclusion(nullifier)
            .await?
            .verify(validator, nullifier))
    }

    async fn get_bytes(&self, path: &str) -> Result<Vec<u8>, ClientError> {
        let res = self
            .http
            .get(format!("{}/{}", self.base_url, path))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(ClientError::Status(res.status().as_u16()));
        }
        Ok(res.bytes().await?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
    use crate::ledger::ValidatorKey;
    use crate::resource::id::IDSeed;
    use crate::vrpc::server;
    use crate::vrpc::{Vrpc, VrpcConfig};
    use secp256k1::SecretKey;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    /// Spin up a real vRPC server on an ephemeral port and return its base URL
    /// and validator key.
    async fn spawn_vrpc() -> (String, XOnlyPublicKey) {
        let validator = ValidatorKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let pubkey = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 4,
                retention_blocks: 8,
            },
            validator,
        );
        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(vrpc));
        tokio::spawn(async move {
            axum::serve(listener, server::router(shared)).await.unwrap();
        });
        (format!("http://{addr}"), pubkey)
    }

    #[tokio::test]
    async fn round_trips_root_and_non_inclusion_over_http() {
        let (base, validator) = spawn_vrpc().await;
        let client = VrpcClient::new(base);

        // The signed root round-trips and binds to the validator.
        let root = client.root().await.unwrap();
        assert!(root.verify());
        assert_eq!(root.validator, validator);

        // An unseen nullifier verifies; a spent one does not.
        assert!(
            client
                .verify_non_inclusion(&sigil(2).nullifier(), &validator)
                .await
                .unwrap()
        );
        assert!(
            !client
                .verify_non_inclusion(&sigil(1).nullifier(), &validator)
                .await
                .unwrap()
        );

        // A proof is worthless pinned to the wrong validator key.
        let other = ValidatorKey::new(SecretKey::from_slice(&[4u8; 32]).unwrap()).public();
        assert!(
            !client
                .verify_non_inclusion(&sigil(2).nullifier(), &other)
                .await
                .unwrap()
        );

        // Historical: block 1's window proves an unseen nullifier absent as
        // of that block; a height with no nullifiers 404s.
        let historical = client
            .historical_non_inclusion(&sigil(2).nullifier(), 1)
            .await
            .unwrap()
            .unwrap();
        assert!(historical.verify(&validator, &sigil(2).nullifier(), 1));
        assert!(
            client
                .historical_non_inclusion(&sigil(2).nullifier(), 42)
                .await
                .unwrap()
                .is_none()
        );

        // Inclusion: the spent nullifier proves membership; an unseen one 404s.
        let included = client.inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(included.unwrap().verify(&validator, &sigil(1).nullifier()));
        assert!(
            client
                .inclusion(&sigil(2).nullifier())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn range_non_inclusion_round_trips_over_http() {
        // A vRPC at several nullifier-bearing blocks (B = 4, ample retention).
        let validator = ValidatorKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let vpub = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 4,
                retention_blocks: 64,
            },
            validator,
        );
        for i in 1..=6u128 {
            vrpc.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let leaves = vrpc.non_inclusion(fresh).history_leaves;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(vrpc));
        tokio::spawn(async move {
            axum::serve(listener, server::router(shared)).await.unwrap();
        });
        let client = VrpcClient::new(format!("http://{addr}"));

        // The range over [anchor=1, tip] round-trips and self-verifies for the
        // caller's known window B = 4.
        let response = client
            .range_non_inclusion(&fresh, 1, leaves)
            .await
            .unwrap()
            .unwrap();
        assert!(response.verify(&vpub, &fresh, 1, 4));
        // A range whose target runs past the tip is out of range → 404 (None).
        assert!(
            client
                .range_non_inclusion(&fresh, 1, leaves + 1)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn root_consistency_round_trips_and_advances_a_wallet_anchor() {
        use crate::wallet::Wallet;

        // A vRPC at 3 nullifier-bearing blocks, and a wallet anchored to the
        // root as of block 1.
        let validator = ValidatorKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let vpub = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 2,
                retention_blocks: 8,
            },
            validator,
        );
        vrpc.ingest_block(1, [encode_bundle(&[sigil(1)])]);
        let root1 = vrpc.non_inclusion(sigil(99).nullifier());
        let (root_at_1, leaves_at_1) = (root1.signed_root.root, root1.history_leaves);
        vrpc.ingest_block(2, [encode_bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [encode_bundle(&[sigil(3)])]);
        let root3 = vrpc.non_inclusion(sigil(99).nullifier());
        let (root_at_3, leaves_at_3) = (root3.signed_root.root, root3.history_leaves);

        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let mut wallet = Wallet::generate(&mut rng);
        wallet
            .try_advance_anchor(root_at_1, leaves_at_1, None)
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(vrpc));
        tokio::spawn(async move {
            axum::serve(listener, server::router(shared)).await.unwrap();
        });
        let client = VrpcClient::new(format!("http://{addr}"));

        // Fetch the consistency proof over HTTP and advance the wallet's anchor
        // to the block-3 root — a genuine append-only successor.
        let consistency = client
            .root_consistency(leaves_at_1, leaves_at_3)
            .await
            .unwrap()
            .unwrap();
        assert!(consistency.verify_signature(&vpub));
        wallet
            .try_advance_anchor(root_at_3, leaves_at_3, Some(&consistency.proof))
            .unwrap();
        assert_eq!(wallet.anchor_history_leaves(), leaves_at_3);

        // A forged target root the proof does not attest is refused.
        let mut forged = root_at_3;
        forged.smt_history = Some([9u8; 32]);
        assert!(
            wallet
                .clone()
                .try_advance_anchor(forged, leaves_at_3, Some(&consistency.proof))
                .is_err()
        );
    }
}
