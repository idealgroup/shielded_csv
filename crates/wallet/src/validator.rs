//! HTTP client for a validator's REST API (served by `shielded_csv_node::validator`).
//!
//! The one place a wallet handles a signed root. Proofs come hash-only from
//! any vRPC or archive; the root one verifies under is brought here, with
//! the signature the serving node relayed if it did, and what comes back is
//! an [`AttestedRoot`]: that root, signed by the validator this client pins
//! as a root of the wallet's own network.

use crate::rpc::HttpClient;
use crate::transport::SharedTransport;
use shielded_csv_core::ledger::StateRoot;
use shielded_csv_core::parameters::{Consensus, ConsensusMismatch, NetworkId};
use shielded_csv_core::validator::{AttestedRoot, RootAttestation, SignedRoot};
use shielded_csv_core::xmss;

pub use crate::rpc::ClientError;

/// A thin HTTP client for a validator endpoint, pinned to its service key
/// (the XMSS key its roots are signed under) and the wallet's network.
#[derive(Debug, Clone)]
pub struct ValidatorClient {
    http: HttpClient,
    service_key: xmss::PublicKey,
    /// The wallet's consensus, compared with the unsigned label an answer
    /// carries only so that a mismatch is reported as one.
    consensus: Consensus,
    /// The wallet's network identity: a signature counts only if it was
    /// made under it. This, not the label, is what keeps out a root signed
    /// for another network or for a history the validator has abandoned.
    network: NetworkId,
}

/// Why a root came back unattested.
#[derive(Debug)]
pub enum AttestError {
    Client(ClientError),
    /// The validator's ledger has not had the root: it is behind the node
    /// that served the proof, or that node's root is not the ledger's.
    Unknown,
    /// The answer is not the pinned validator's signature over that root,
    /// made for the wallet's network.
    Untrusted,
    /// The endpoint does not serve the validator API: it answered neither
    /// the root nor a validator's `/status`.
    NotAValidator,
    /// The endpoint is a validator, but its service key (`served`, hex) is
    /// not the pinned one.
    WrongValidator {
        served: String,
    },
    /// The validator runs another consensus than the wallet: its signature
    /// is over another network's roots.
    OtherConsensus(Box<ConsensusMismatch>),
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
                    "the validator returned a root not signed by the pinned key for this \
                     wallet's network — check that the wallet's consensus, DA marker and pinned keys are \
                     the network's"
                )
            }
            AttestError::NotAValidator => write!(
                f,
                "the validator endpoint does not serve the validator API — check that it \
                 points at a node's [validator] address, not its vRPC or archive"
            ),
            AttestError::WrongValidator { served } => write!(
                f,
                "the validator endpoint signs with service key {served}, not the pinned validator \
                 service key"
            ),
            AttestError::OtherConsensus(e) => write!(
                f,
                "this wallet runs {e}; point the wallet at its own network's services, fix its \
                 max_anchor_age and uniqueness_window, or upgrade the side on the older version"
            ),
        }
    }
}

impl std::error::Error for AttestError {}

impl ValidatorClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8120`, that
    /// accepts only `service_key`'s signatures made for `network`, whose
    /// consensus is `consensus`.
    pub fn new(
        base_url: impl Into<String>,
        service_key: xmss::PublicKey,
        consensus: Consensus,
        network: NetworkId,
    ) -> Self {
        Self {
            http: HttpClient::new(base_url),
            service_key,
            consensus,
            network,
        }
    }

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(
        base_url: impl Into<String>,
        service_key: xmss::PublicKey,
        consensus: Consensus,
        network: NetworkId,
        transport: SharedTransport,
    ) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
            service_key,
            consensus,
            network,
        }
    }

    /// Have the validator attest exactly `root` (`GET /root/{hex}`) as a
    /// root of the wallet's network.
    pub async fn attest(&self, root: &StateRoot) -> Result<AttestedRoot, AttestError> {
        let attestation: Option<RootAttestation> = self
            .http
            .get_optional(&format!("root/{}", hex::encode(root.digest())))
            .await
            .map_err(AttestError::Client)?;
        let Some(attestation) = attestation else {
            return Err(self.why_unknown().await);
        };
        self.consensus
            .same_as(&attestation.consensus)
            .map_err(AttestError::OtherConsensus)?;
        attestation
            .signed
            .attested(&self.service_key, &self.network)
            .filter(|attested| attested.root() == *root)
            .ok_or(AttestError::Untrusted)
    }

    /// `root` attested: by `relayed` when it is the pinned validator's
    /// signature over exactly `root`, made for the wallet's network — what a proof service serves beside
    /// its proof (an [`AttestedResponse`](shielded_csv_core::validator::AttestedResponse)), sparing
    /// the round trip — else by asking the validator ([`Self::attest`]).
    pub async fn attest_relayed(
        &self,
        root: &StateRoot,
        relayed: Option<&SignedRoot>,
    ) -> Result<AttestedRoot, AttestError> {
        if let Some(attested) = relayed
            .and_then(|signed| signed.attested(&self.service_key, &self.network))
            .filter(|attested| attested.root() == *root)
        {
            return Ok(attested);
        }
        self.attest(root).await
    }

    /// What a `404` for a root means, read off the endpoint's `/status`: a
    /// validator with the pinned service key has simply not had the root; anything
    /// else is a misconfigured endpoint, which no retry fixes.
    async fn why_unknown(&self) -> AttestError {
        #[derive(serde::Deserialize)]
        struct Status {
            validator: String,
        }
        match self.http.get_json_optional::<Status>("status").await {
            Ok(Some(status)) if status.validator == hex::encode(self.service_key.to_bytes()) => {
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
    use shielded_csv_core::ledger::{Ledger, LedgerConfig, Pruned, share};
    use shielded_csv_core::testing::{bundle, sigil, validator_key};
    use shielded_csv_node::testing::spawn_router;
    use shielded_csv_node::validator::{ValidatorLedger, router};

    /// A wallet rejects genuine root signatures under a different DA marker,
    /// even when the validator key and consensus match. Check signatures
    /// fetched from the validator and signatures relayed by a proof server.
    #[tokio::test]
    async fn a_root_signed_for_an_abandoned_history_is_not_attested() {
        use shielded_csv_core::testing::sigil_anchored;
        let key = std::sync::Arc::new(validator_key(3));
        let config = |marker| LedgerConfig {
            marker,
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let live = config("5c06");
        let dead = Ledger::<Pruned>::new_for_testing(config("5c05"));
        let dead_network = dead.network();
        let dead_genesis = dead.root();
        let dead = share(dead);
        dead.lock().unwrap().ingest_block(
            1,
            [bundle(&[sigil_anchored(
                1,
                shielded_csv_core::ledger::LedgerRef::genesis_of(&dead_network),
            )])],
        );
        let dead_tip = dead.lock().unwrap().root();
        assert_ne!(dead_tip, dead_genesis);
        let relayed = |root: &StateRoot| key.attest(&dead.lock().unwrap(), root).unwrap();
        let relayed = [relayed(&dead_genesis), relayed(&dead_tip)];
        let base = spawn_router(router(key.clone(), ValidatorLedger::Pruned(dead))).await;

        // A wallet still configured for the abandoned network takes them.
        let there = ValidatorClient::new(&base, key.service_key(), live.consensus, dead_network);
        // A wallet on the live network pins the same key and consensus.
        let here = ValidatorClient::new(&base, key.service_key(), live.consensus, live.network());
        for (root, relayed) in [dead_genesis, dead_tip].iter().zip(&relayed) {
            assert_eq!(there.attest(root).await.unwrap().root(), *root);
            assert_eq!(
                there
                    .attest_relayed(root, Some(relayed))
                    .await
                    .unwrap()
                    .root(),
                *root
            );
            assert!(matches!(
                here.attest(root).await,
                Err(AttestError::Untrusted)
            ));
            assert!(matches!(
                here.attest_relayed(root, Some(relayed)).await,
                Err(AttestError::Untrusted)
            ));
        }
        // The live network starts from another root than the abandoned one.
        assert_ne!(StateRoot::genesis_of(&live.network()), dead_genesis);
    }

    #[tokio::test]
    async fn attests_a_root_from_the_validators_history_under_the_pinned_key() {
        let key = std::sync::Arc::new(validator_key(3));
        let ledger = share(Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4)));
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
        let consensus = LedgerConfig::new(4).consensus;
        let client =
            ValidatorClient::new(&base, key.service_key(), consensus, NetworkId::unbound());
        assert_eq!(client.attest(&earlier).await.unwrap().root(), earlier);
        assert_eq!(client.attest(&tip).await.unwrap().root(), tip);

        // A root the validator never had is not signed.
        assert!(matches!(
            client.attest(&StateRoot([0xab; 32])).await,
            Err(AttestError::Unknown)
        ));

        // A genuine signature is worthless pinned to another key.
        let stranger = ValidatorClient::new(
            &base,
            validator_key(4).service_key(),
            consensus,
            NetworkId::unbound(),
        );
        assert!(matches!(
            stranger.attest(&tip).await,
            Err(AttestError::Untrusted)
        ));
        // And for a root it has not had, that validator is named as the
        // wrong one rather than as one that is behind.
        assert!(matches!(
            stranger.attest(&StateRoot([0xab; 32])).await,
            Err(AttestError::WrongValidator { served })
                if served == hex::encode(key.service_key().to_bytes())
        ));

        // The pinned validator's signature is refused under another
        // consensus.
        let elsewhere = Consensus {
            version: consensus.version + 1,
            ..consensus
        };
        assert!(matches!(
            ValidatorClient::new(&base, key.service_key(), elsewhere, NetworkId::unbound())
                .attest(&tip)
                .await,
            Err(AttestError::OtherConsensus(mismatch))
                if *mismatch == ConsensusMismatch { ours: elsewhere, theirs: consensus }
        ));
    }

    /// A signature the serving node relayed spares the round trip: the
    /// pinned key's over the proof's root is taken as is, and no validator
    /// is contacted. Anything else is ignored and the validator asked.
    #[tokio::test]
    async fn a_relayed_signature_by_the_pinned_key_spares_the_validator() {
        let key = std::sync::Arc::new(validator_key(3));
        let ledger = share(Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4)));
        ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let root = ledger.lock().unwrap().root();
        let relayed = key.attest(&ledger.lock().unwrap(), &root).unwrap();
        let strangers = validator_key(4)
            .attest(&ledger.lock().unwrap(), &root)
            .unwrap();
        let consensus = LedgerConfig::new(4).consensus;

        // Nothing listens here: the relayed signature is all the client has.
        let unreachable = ValidatorClient::new(
            "http://127.0.0.1:1",
            key.service_key(),
            consensus,
            NetworkId::unbound(),
        );
        assert_eq!(
            unreachable
                .attest_relayed(&root, Some(&relayed))
                .await
                .unwrap()
                .root(),
            root
        );
        // Another key's signature, or the right key's over another root, is
        // not it: the validator is asked, and here cannot be reached.
        assert!(matches!(
            unreachable.attest_relayed(&root, Some(&strangers)).await,
            Err(AttestError::Client(_))
        ));
        assert!(matches!(
            unreachable
                .attest_relayed(&StateRoot::genesis(), Some(&relayed))
                .await,
            Err(AttestError::Client(_))
        ));

        // With a validator to ask, those fall back to it.
        let base = spawn_router(router(key.clone(), ValidatorLedger::Pruned(ledger))).await;
        let client =
            ValidatorClient::new(&base, key.service_key(), consensus, NetworkId::unbound());
        assert_eq!(
            client
                .attest_relayed(&root, Some(&strangers))
                .await
                .unwrap()
                .root(),
            root
        );
        assert_eq!(
            client
                .attest_relayed(&StateRoot::genesis(), Some(&relayed))
                .await
                .unwrap()
                .root(),
            StateRoot::genesis()
        );
        assert_eq!(
            client.attest_relayed(&root, None).await.unwrap().root(),
            root
        );

        // Falling back keeps the validator's consensus check.
        let elsewhere = Consensus {
            version: consensus.version + 1,
            ..consensus
        };
        assert!(matches!(
            ValidatorClient::new(&base, key.service_key(), elsewhere, NetworkId::unbound())
                .attest_relayed(&root, None)
                .await,
            Err(AttestError::OtherConsensus(_))
        ));
    }

    /// A root a validator serving under another service key signs is
    /// refused, fetched or relayed, though its signature is genuine; and
    /// the endpoint is named as that other validator.
    #[tokio::test]
    async fn a_root_signed_under_another_service_key_is_refused() {
        let pinned = validator_key(3).service_key();
        let other = std::sync::Arc::new(validator_key(4));
        let ledger = share(Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4)));
        ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let root = ledger.lock().unwrap().root();
        let signed = other.attest(&ledger.lock().unwrap(), &root).unwrap();
        assert!(signed.verify(&NetworkId::unbound()));
        let consensus = LedgerConfig::new(4).consensus;
        let base = spawn_router(router(other.clone(), ValidatorLedger::Pruned(ledger))).await;
        let client = ValidatorClient::new(&base, pinned, consensus, NetworkId::unbound());
        assert!(matches!(
            client.attest(&root).await,
            Err(AttestError::Untrusted)
        ));
        assert!(matches!(
            client.attest_relayed(&root, Some(&signed)).await,
            Err(AttestError::Untrusted)
        ));
        assert!(matches!(
            client.attest(&StateRoot([0xab; 32])).await,
            Err(AttestError::WrongValidator { served })
                if served == hex::encode(other.service_key().to_bytes())
        ));
    }

    /// A relayed root whose signature, root or named key was altered is not
    /// taken: with no validator to ask, nothing is attested.
    #[tokio::test]
    async fn a_tampered_root_signature_is_refused() {
        let key = validator_key(3);
        let ledger = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        let root = ledger.root();
        let signed = key.attest(&ledger, &root).unwrap();
        let client = ValidatorClient::new(
            "http://127.0.0.1:1",
            key.service_key(),
            LedgerConfig::new(4).consensus,
            NetworkId::unbound(),
        );
        assert_eq!(
            client
                .attest_relayed(&root, Some(&signed))
                .await
                .unwrap()
                .root(),
            root
        );
        let bytes = signed.signature.to_bytes();
        let mut tampered: Vec<SignedRoot> = (0..bytes.len())
            .step_by(97)
            .filter_map(|at| {
                let mut bytes = bytes.clone();
                bytes[at] ^= 1;
                let signature = shielded_csv_core::xmss::Signature::from_bytes(&bytes).ok()?;
                Some(SignedRoot {
                    signature,
                    ..signed.clone()
                })
            })
            .collect();
        assert!(tampered.len() > 10);
        tampered.push(SignedRoot {
            root: StateRoot([0xab; 32]),
            ..signed.clone()
        });
        tampered.push(SignedRoot {
            validator: validator_key(4).service_key(),
            ..signed.clone()
        });
        for tampered in &tampered {
            assert!(matches!(
                client.attest_relayed(&root, Some(tampered)).await,
                Err(AttestError::Client(_))
            ));
        }
    }

    /// A vRPC has no `/root/{root}` route, so pointing the validator
    /// endpoint at one must not read as a validator that is behind.
    #[tokio::test]
    async fn an_endpoint_that_is_not_a_validator_is_told_apart() {
        use shielded_csv_core::vrpc::{Vrpc, VrpcConfig};

        let vrpc = Vrpc::new_for_testing(VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        let base = spawn_router(shielded_csv_node::vrpc::router(
            std::sync::Arc::new(tokio::sync::Mutex::new(vrpc)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let client = ValidatorClient::new(
            &base,
            validator_key(3).service_key(),
            shielded_csv_core::parameters::Consensus::DEFAULT,
            NetworkId::unbound(),
        );
        assert!(matches!(
            client.attest(&StateRoot::genesis()).await,
            Err(AttestError::NotAValidator)
        ));
    }
}
