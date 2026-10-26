//! HTTP client for a validator's REST API (served by `glass_node::validator`).
//!
//! The one place a wallet handles a signed root. Proofs come hash-only from
//! any vRPC or archive; the root one verifies under is brought here, and
//! what comes back is an [`AttestedRoot`]: that root, signed by the
//! validator this client pins.

use crate::rpc::HttpClient;
use crate::transport::SharedTransport;
use glass_core::ledger::StateRoot;
use glass_core::validator::{AttestedRoot, SignedRoot};
use secp256k1::XOnlyPublicKey;

pub use crate::rpc::ClientError;

/// A thin HTTP client for a validator endpoint, pinned to its key.
#[derive(Debug, Clone)]
pub struct ValidatorClient {
    http: HttpClient,
    pubkey: XOnlyPublicKey,
}

/// Why a root came back unattested.
#[derive(Debug)]
pub enum AttestError {
    Client(ClientError),
    /// The validator's ledger has not had the root: it is behind the node
    /// that served the proof, or that node's root is not the ledger's.
    Unknown,
    /// The answer is not the pinned validator's signature over that root.
    Untrusted,
    /// The endpoint does not serve the validator API: it answered neither
    /// the root nor a validator's `/status`.
    NotAValidator,
    /// The endpoint is a validator, but its key (`served`, hex) is not the
    /// pinned one.
    WrongValidator {
        served: String,
    },
}

impl std::fmt::Display for AttestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttestError::Client(e) => write!(f, "{e}"),
            AttestError::Unknown => write!(
                f,
                "the validator has not had the root this proof verifies under — it may be a \
                 block behind the node that served it; try again"
            ),
            AttestError::Untrusted => {
                write!(
                    f,
                    "the validator returned a root not signed by the pinned key"
                )
            }
            AttestError::NotAValidator => write!(
                f,
                "the validator endpoint does not serve the validator API — check that it \
                 points at a node's [validator] address, not its vRPC or archive"
            ),
            AttestError::WrongValidator { served } => write!(
                f,
                "the validator endpoint signs with key {served}, not the pinned validator key"
            ),
        }
    }
}

impl std::error::Error for AttestError {}

impl ValidatorClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8120`, that
    /// accepts only `pubkey`'s signatures.
    pub fn new(base_url: impl Into<String>, pubkey: XOnlyPublicKey) -> Self {
        Self {
            http: HttpClient::new(base_url),
            pubkey,
        }
    }

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(
        base_url: impl Into<String>,
        pubkey: XOnlyPublicKey,
        transport: SharedTransport,
    ) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
            pubkey,
        }
    }

    /// Have the validator attest exactly `root` (`GET /root/{hex}`).
    pub async fn attest(&self, root: &StateRoot) -> Result<AttestedRoot, AttestError> {
        let signed: Option<SignedRoot> = self
            .http
            .get_optional(&format!("root/{}", hex::encode(root.digest())))
            .await
            .map_err(AttestError::Client)?;
        let Some(signed) = signed else {
            return Err(self.why_unknown().await);
        };
        signed
            .attested(&self.pubkey)
            .filter(|attested| attested.root() == *root)
            .ok_or(AttestError::Untrusted)
    }

    /// What a `404` for a root means, read off the endpoint's `/status`: a
    /// validator with the pinned key has simply not had the root; anything
    /// else is a misconfigured endpoint, which no retry fixes.
    async fn why_unknown(&self) -> AttestError {
        #[derive(serde::Deserialize)]
        struct Status {
            validator: String,
        }
        match self.http.get_json_optional::<Status>("status").await {
            Ok(Some(status)) if status.validator == hex::encode(self.pubkey.serialize()) => {
                AttestError::Unknown
            }
            Ok(Some(status)) => AttestError::WrongValidator {
                served: status.validator,
            },
            Ok(None) | Err(ClientError::Malformed) => AttestError::NotAValidator,
            Err(e) => AttestError::Client(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::ledger::{Ledger, LedgerConfig, Pruned, share};
    use glass_core::testing::{bundle, sigil, validator_key};
    use glass_node::testing::spawn_router;
    use glass_node::validator::{ValidatorLedger, router};

    #[tokio::test]
    async fn attests_a_root_from_the_validators_history_under_the_pinned_key() {
        let key = validator_key(3);
        let ledger = share(Ledger::<Pruned>::new(LedgerConfig::new(4)));
        ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let earlier = ledger.lock().unwrap().root();
        ledger
            .lock()
            .unwrap()
            .ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = ledger.lock().unwrap().root();
        let base = spawn_router(router(key.clone(), ValidatorLedger::Pruned(ledger))).await;

        // The tip and an earlier root are both attested, each as itself.
        let client = ValidatorClient::new(&base, key.public());
        assert_eq!(client.attest(&earlier).await.unwrap().root(), earlier);
        assert_eq!(client.attest(&tip).await.unwrap().root(), tip);

        // A root the validator never had is not signed.
        assert!(matches!(
            client.attest(&StateRoot([0xab; 32])).await,
            Err(AttestError::Unknown)
        ));

        // A genuine signature is worthless pinned to another key.
        let stranger = ValidatorClient::new(&base, validator_key(4).public());
        assert!(matches!(
            stranger.attest(&tip).await,
            Err(AttestError::Untrusted)
        ));
        // And for a root it has not had, that validator is named as the
        // wrong one rather than as one that is behind.
        assert!(matches!(
            stranger.attest(&StateRoot([0xab; 32])).await,
            Err(AttestError::WrongValidator { served })
                if served == hex::encode(key.public().serialize())
        ));
    }

    /// A vRPC has no `/root/{root}` route, so pointing the validator
    /// endpoint at one must not read as a validator that is behind.
    #[tokio::test]
    async fn an_endpoint_that_is_not_a_validator_is_told_apart() {
        use glass_core::vrpc::{Vrpc, VrpcConfig};

        let vrpc = Vrpc::new(VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        let base = spawn_router(glass_node::vrpc::router(
            std::sync::Arc::new(tokio::sync::Mutex::new(vrpc)),
            Default::default(),
        ))
        .await;
        let client = ValidatorClient::new(&base, validator_key(3).public());
        assert!(matches!(
            client.attest(&StateRoot::genesis()).await,
            Err(AttestError::NotAValidator)
        ));
    }
}
