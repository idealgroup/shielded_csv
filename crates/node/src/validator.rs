//! The validator's REST API: root attestation, and nothing else.
//!
//! The one service that holds the root-signing key. It signs a root a client
//! names only if this node's own ledger has had it
//! ([`ValidatorKey::attest`]), so a client can fetch proofs from any vRPC or
//! archive and have the root they verify under attested here.
//!
//! Routes:
//! - `GET /health`      — liveness probe.
//! - `GET /status`      — the validator's service key (JSON).
//! - `GET /root/{root}` — a [`RootAttestation`]: the
//!   [`SignedRoot`](glass_core::validator::SignedRoot) over the root given as
//!   64 hex chars, with this ledger's consensus and DA marker (bincode); 404
//!   if this ledger has not had it, 503 if the root signer cannot sign.
//!
//! The root signer's leaves are recorded in a [`FileLeafStore`] under the
//! validator's data directory: one leaf a root, never rewound.
//!
//! The vRPC and archive relay these signatures inside the proofs they serve
//! ([`Attestations`]), so a client usually has the root attested without a
//! round trip here.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;

use crate::archive::SharedArchive;
use crate::rpc::{OCTET_STREAM, parse_root, reading};
use glass_core::hash::Digest;
use glass_core::ledger::{Archival, Ledger, Pruned, SharedLedger, SigilStore, StateRoot};
use glass_core::parameters::{Consensus, NetworkId};
use glass_core::validator::{
    AttestedResponse, RootAttestation, RootError, SignedRoot, ValidatorKey,
};
use glass_core::xmss;

mod store;
pub use store::{
    FileLeafStore, duty_stores, keep_subtrees, key_file_stores, read_key_file, used_marker,
    write_key_file, write_subtree,
};

/// The ledger a validator attests from: whichever one the node runs.
#[derive(Clone)]
pub enum ValidatorLedger {
    Pruned(SharedLedger<Pruned>),
    Full(SharedLedger<Archival>),
    Archive(SharedArchive),
}

impl ValidatorLedger {
    async fn attest(
        &self,
        key: &Arc<ValidatorKey>,
        root: &StateRoot,
    ) -> Result<RootAttestation, RootError> {
        // The shared ledger is read off the async runtime
        // ([`crate::rpc::reading`]); a standalone archive's is behind the
        // archive's own async lock.
        let (key, root) = (Arc::clone(key), *root);
        match self.clone() {
            Self::Pruned(ledger) => {
                reading(move || attest(&key, &ledger.lock().unwrap(), &root)).await
            }
            Self::Full(ledger) => {
                reading(move || attest(&key, &ledger.lock().unwrap(), &root)).await
            }
            Self::Archive(archive) => attest(&key, archive.lock().await.ledger(), &root),
        }
    }
}

fn attest<S: SigilStore>(
    key: &ValidatorKey,
    ledger: &Ledger<S>,
    root: &StateRoot,
) -> Result<RootAttestation, RootError> {
    key.attest(ledger, root).map(|signed| RootAttestation {
        signed,
        consensus: ledger.config().consensus,
        marker: ledger.config().marker.into(),
    })
}

/// Where a proof service gets the validator's signature over the root a
/// proof names, to serve inside the proof's [`AttestedResponse`]. Serving goes on
/// without one: a proof whose root this node cannot get signed goes out
/// unsigned, and the client asks the validator itself.
#[derive(Clone, Default)]
pub enum Attestations {
    /// Proofs go out unsigned.
    #[default]
    None,
    /// This node runs the validator: sign in-process.
    Local {
        key: Arc<ValidatorKey>,
        ledger: ValidatorLedger,
    },
    /// Fetched from a validator elsewhere, once per root.
    Remote(Arc<RemoteValidator>),
}

impl Attestations {
    /// Sign in-process with `key`, the process's one [`ValidatorKey`].
    pub fn local(key: impl Into<Arc<ValidatorKey>>, ledger: ValidatorLedger) -> Self {
        Self::Local {
            key: key.into(),
            ledger,
        }
    }

    /// Relay the signatures of the validator at `url`, e.g.
    /// `http://127.0.0.1:8120`, when it runs this node's `consensus` and DA
    /// `marker` and its signatures are `validator`'s under this node's
    /// `network` identity. `validator` is the key the node pins
    /// (`[validator] pubkey`): what `url` answers is relayed only if that
    /// key signed it.
    pub fn remote(
        url: &str,
        validator: xmss::PublicKey,
        consensus: Consensus,
        marker: &'static str,
        network: NetworkId,
    ) -> Self {
        Self::Remote(Arc::new(RemoteValidator {
            url: url.trim_end_matches('/').to_string(),
            validator,
            consensus,
            marker,
            network,
            http: reqwest::Client::builder()
                .timeout(REMOTE_TIMEOUT)
                .build()
                .expect("a default HTTP client"),
            cache: Mutex::new(HashMap::new()),
            warned: AtomicBool::new(false),
        }))
    }

    /// The validator's signature over `root`, if this node has or can get it.
    pub async fn attest(&self, root: &StateRoot) -> Option<SignedRoot> {
        match self {
            Self::None => None,
            Self::Local { key, ledger } => ledger.attest(key, root).await.ok().map(|a| a.signed),
            Self::Remote(validator) => validator.attest(root).await,
        }
    }

    /// `response`, which verifies under `root`, as a proof route's body: an
    /// [`AttestedResponse`] (bincode) carrying the `consensus` this node's
    /// ledger runs, and the signature over `root` when this node has it.
    pub async fn serve<T: Serialize>(
        &self,
        response: &T,
        root: &StateRoot,
        consensus: Consensus,
    ) -> Response {
        let attested = AttestedResponse {
            response,
            consensus,
            attestation: self.attest(root).await,
        };
        ([OCTET_STREAM], glass_core::wire::encode(&attested)).into_response()
    }
}

/// Deadline for a fetch from the remote validator, so a validator that hangs
/// delays a proof rather than stalling it.
const REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Signatures the cache keeps before it is emptied: enough for every root a
/// client asks about, and refilled one fetch per root after.
const CACHE_CAP: usize = 4096;

/// A validator reached over HTTP (`GET /root/{root}`), with the signatures
/// it has given. A root it has not had is not cached, so it is asked for
/// again once the validator may have caught up. Nor is a signature from a
/// validator on another consensus or DA marker than this node's: it is over
/// another network's roots, so nothing is relayed from it. Nor is a
/// signature by any key but the one this node pins, whatever `url` answers:
/// a wallet would refuse it, and the node must not hand out, as the
/// validator's, signatures it could tell were not.
pub struct RemoteValidator {
    url: String,
    /// The validator service key this node pins: the only one whose
    /// signatures it relays.
    validator: xmss::PublicKey,
    /// The consensus and DA marker this node's ledger runs, which the
    /// validator's must match.
    consensus: Consensus,
    marker: &'static str,
    /// This node's network identity, which the validator's signatures must
    /// be made under: a signature for another history is not relayed.
    network: NetworkId,
    http: reqwest::Client,
    cache: Mutex<HashMap<Digest, SignedRoot>>,
    /// Whether a failed fetch has been logged: the first one is, so a dead
    /// or misconfigured URL shows up without a line per proof served.
    warned: AtomicBool,
}

impl RemoteValidator {
    async fn attest(&self, root: &StateRoot) -> Option<SignedRoot> {
        if let Some(signed) = self.cache.lock().unwrap().get(&root.digest()) {
            return Some(signed.clone());
        }
        match self.fetch(root).await {
            // The validator has not had the root yet: expected while it is
            // behind the node, so not worth a line.
            Ok(None) => None,
            Ok(Some(signed)) => {
                let mut cache = self.cache.lock().unwrap();
                if cache.len() >= CACHE_CAP {
                    cache.clear();
                }
                cache.insert(root.digest(), signed.clone());
                Some(signed)
            }
            Err(reason) => {
                if !self.warned.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "warning: could not relay the validator's signature from {} ({reason}); \
                         proofs go out unsigned and wallets ask the validator themselves",
                        self.url
                    );
                }
                None
            }
        }
    }

    /// The validator's signature over `root`: `Ok(None)` if it has not had
    /// the root (404), `Err` with the reason for anything else that is not
    /// the pinned validator's signature over exactly `root`, made under this
    /// node's consensus, DA marker and network identity.
    async fn fetch(&self, root: &StateRoot) -> Result<Option<SignedRoot>, String> {
        let url = format!("{}/root/{}", self.url, hex::encode(root.digest()));
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let body = response.bytes().await.map_err(|e| e.to_string())?;
        let attestation: RootAttestation = glass_core::wire::decode_exact(&body)
            .ok_or("the response is not a root attestation")?;
        if attestation.consensus != self.consensus || attestation.marker != self.marker {
            return Err(format!(
                "it runs consensus {} with DA marker {:?}, this node {} with {:?}",
                attestation.consensus, attestation.marker, self.consensus, self.marker
            ));
        }
        let signed = attestation.signed;
        if signed.validator != self.validator {
            return Err(format!(
                "it signs with the key {}, and this node pins the validator {} ([validator] \
                 pubkey)",
                hex::encode(signed.validator.to_bytes()),
                hex::encode(self.validator.to_bytes())
            ));
        }
        if signed.root != *root || signed.attested(&self.validator, &self.network).is_none() {
            return Err(
                "the response is not a valid signature over the root asked for, made for this \
                 node's network (check the consensus settings, DA marker and pinned keys)"
                    .into(),
            );
        }
        Ok(Some(signed))
    }
}

#[derive(Serialize)]
struct StatusResponse {
    /// The validator's service key (hex, 49 bytes) — clients pin roots to
    /// this.
    validator: String,
}

type Shared = Arc<(Arc<ValidatorKey>, ValidatorLedger)>;

/// Build the validator API router over the node's ledger, signing with
/// `key`, the process's one [`ValidatorKey`].
pub fn router(key: impl Into<Arc<ValidatorKey>>, ledger: ValidatorLedger) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/root/{root}", get(root))
        .with_state(Arc::new((key.into(), ledger)))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the validator API until the process exits.
pub async fn serve(
    key: Arc<ValidatorKey>,
    ledger: ValidatorLedger,
    addr: &str,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(key, ledger)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status(State(shared): State<Shared>) -> impl IntoResponse {
    Json(StatusResponse {
        validator: hex::encode(shared.0.service_key().to_bytes()),
    })
}

async fn root(State(shared): State<Shared>, Path(root): Path<String>) -> impl IntoResponse {
    let root = match parse_root(&root) {
        Ok(root) => StateRoot(root),
        Err(response) => return response,
    };
    match shared.1.attest(&shared.0, &root).await {
        Ok(attestation) => ([OCTET_STREAM], glass_core::wire::encode(&attestation)).into_response(),
        Err(RootError::Unknown) => (
            StatusCode::NOT_FOUND,
            "the root is not in this validator's history; it may not have reached it yet",
        )
            .into_response(),
        Err(RootError::Forked) => {
            // Once a process: any client can ask again, and the line says it all.
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "validator: the ledger is not the history this key has signed; it signs no \
                     root until the node follows that history again (docs/consensus.md, \
                     \"The validator key\")"
                );
            }
            (StatusCode::CONFLICT, RootError::Forked.to_string()).into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_router;
    use axum::{extract::Request, middleware::Next};
    use glass_core::ledger::{LedgerConfig, share};
    use glass_core::testing::{bundle, sigil, validator_key};
    use glass_core::validator::AttestedResponse;
    use glass_core::vrpc::{NonInclusionResponse, Vrpc, VrpcConfig};
    use std::sync::atomic::AtomicUsize;

    const CONFIG: VrpcConfig = VrpcConfig {
        uniqueness_window: 4,
        max_anchor_age: 4,
        retention: 8,
    };

    /// `GET` a vRPC's non-inclusion proof for `sigil(n)`'s nullifier.
    async fn probe(base: &str, n: u128) -> AttestedResponse<NonInclusionResponse> {
        let url = format!(
            "{base}/non-inclusion/{}",
            hex::encode(sigil(n).nullifier().0)
        );
        let response = reqwest::get(url).await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        glass_core::wire::decode_exact(&response.bytes().await.unwrap())
            .expect("an attested response")
    }

    /// Serve a validator over `ledger`, counting the requests it gets.
    async fn spawn_counted(
        key: &Arc<ValidatorKey>,
        ledger: ValidatorLedger,
    ) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = {
            let hits = hits.clone();
            router(Arc::clone(key), ledger).layer(axum::middleware::from_fn(
                move |request: Request, next: Next| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::Relaxed);
                        next.run(request).await
                    }
                },
            ))
        };
        (spawn_router(counted).await, hits)
    }

    /// A node that runs the validator signs the root of every proof it
    /// serves itself.
    /// A root served twice through `GET /root` uses one leaf and is the
    /// same bytes; the next new root takes the next leaf. `/status` names
    /// the service key.
    #[tokio::test]
    async fn the_same_root_served_twice_is_one_leaf_and_the_same_bytes() {
        let key = Arc::new(validator_key(3));
        let ledger = share(Ledger::<Pruned>::new(Vrpc::ledger_config(CONFIG)));
        let genesis = ledger.lock().unwrap().root();
        ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let tip = ledger.lock().unwrap().root();
        let base = spawn_router(router(
            Arc::clone(&key),
            ValidatorLedger::Pruned(ledger.clone()),
        ))
        .await;
        let get = |root: StateRoot| {
            let url = format!("{base}/root/{}", hex::encode(root.digest()));
            async move { reqwest::get(url).await.unwrap().bytes().await.unwrap() }
        };
        let (first, again) = (get(tip).await, get(tip).await);
        assert_eq!(first, again);
        let attestation: RootAttestation = glass_core::wire::decode_exact(&first).unwrap();
        assert_eq!(attestation.signed.signature.leaf(), 0);
        let network = ledger.lock().unwrap().network();
        assert!(
            attestation
                .signed
                .attested(&key.service_key(), &network)
                .is_some()
        );
        let earlier: RootAttestation = glass_core::wire::decode_exact(&get(genesis).await).unwrap();
        assert_eq!(earlier.signed.signature.leaf(), 1);
        let status: serde_json::Value = reqwest::get(format!("{base}/status"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            status["validator"],
            hex::encode(key.service_key().to_bytes())
        );
        // The wire size of one attestation, consensus and marker included.
        assert!(first.len() > xmss::Signature::LEN + 49, "{}", first.len());
    }

    #[tokio::test]
    async fn a_validator_node_serves_its_proofs_with_the_root_signed() {
        let key = Arc::new(validator_key(3));
        let ledger = share(Ledger::<Pruned>::new(Vrpc::ledger_config(CONFIG)));
        let vrpc = Arc::new(tokio::sync::Mutex::new(Vrpc::with_ledger(
            CONFIG,
            ledger.clone(),
        )));
        vrpc.lock().await.ingest_block(1, [bundle(&[sigil(1)])]);
        let base = spawn_router(crate::vrpc::router(
            vrpc,
            Default::default(),
            Attestations::local(Arc::clone(&key), ValidatorLedger::Pruned(ledger)),
        ))
        .await;

        let served = probe(&base, 2).await;
        assert!(served.response.verify(&sigil(2).nullifier()));
        assert_eq!(served.consensus, Vrpc::ledger_config(CONFIG).consensus);
        let signed = served.attestation.expect("signed in-process");
        assert_eq!(
            signed
                .attested(&key.service_key(), &NetworkId::unbound())
                .map(|a| a.root()),
            Some(served.response.root)
        );
    }

    /// A keyless node fetches the signature from the validator it is pointed
    /// at, once per root. A root the validator has not had yet is served
    /// unsigned and asked for again next time.
    #[tokio::test]
    async fn a_keyless_node_relays_and_caches_the_validators_signature() {
        let key = Arc::new(validator_key(3));
        let validators_ledger = share(Ledger::<Pruned>::new(Vrpc::ledger_config(CONFIG)));
        validators_ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let (validator_url, hits) =
            spawn_counted(&key, ValidatorLedger::Pruned(validators_ledger.clone())).await;

        // The vRPC is a block ahead of the validator.
        let mut vrpc = Vrpc::new(CONFIG);
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        let ours = Vrpc::ledger_config(CONFIG);
        let base = spawn_router(crate::vrpc::router(
            Arc::new(tokio::sync::Mutex::new(vrpc)),
            Default::default(),
            Attestations::remote(
                &validator_url,
                key.service_key(),
                ours.consensus,
                ours.marker,
                ours.network(),
            ),
        ))
        .await;

        // Its tip is not in the validator's history: served unsigned.
        let served = probe(&base, 3).await;
        assert!(served.attestation.is_none());
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // The validator catches up: the next proof carries its signature...
        validators_ledger
            .lock()
            .unwrap()
            .ingest_block(2, [bundle(&[sigil(2)])]);
        let served = probe(&base, 3).await;
        let signed = served.attestation.expect("relayed from the validator");
        assert_eq!(
            signed
                .attested(&key.service_key(), &NetworkId::unbound())
                .map(|a| a.root()),
            Some(served.response.root)
        );
        assert_eq!(hits.load(Ordering::Relaxed), 2);

        // ...fetched once per root.
        assert!(probe(&base, 4).await.attestation.is_some());
        assert_eq!(hits.load(Ordering::Relaxed), 2);
    }

    /// A keyless node relays nothing from a validator on another consensus
    /// or DA marker, even over a root both share: each proof goes out
    /// unsigned and still verifies hash-only, the first refusal is logged,
    /// and nothing is cached, so each proof asks again.
    #[tokio::test]
    async fn a_keyless_node_relays_nothing_across_a_consensus_or_marker_mismatch() {
        let ours = Vrpc::ledger_config(CONFIG);
        let elsewhere = [
            LedgerConfig {
                consensus: Consensus {
                    version: ours.consensus.version + 1,
                    ..ours.consensus
                },
                ..ours
            },
            LedgerConfig {
                marker: "ab",
                ..ours
            },
        ];
        for theirs in elsewhere {
            let validators_ledger = share(Ledger::<Pruned>::new(theirs));
            validators_ledger
                .lock()
                .unwrap()
                .ingest_block(1, [bundle(&[sigil(1)])]);
            let (validator_url, hits) = spawn_counted(
                &Arc::new(validator_key(3)),
                ValidatorLedger::Pruned(validators_ledger),
            )
            .await;
            let mut vrpc = Vrpc::new(CONFIG);
            vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
            let attestations = Attestations::remote(
                &validator_url,
                validator_key(3).service_key(),
                ours.consensus,
                ours.marker,
                ours.network(),
            );
            let Attestations::Remote(remote) = attestations.clone() else {
                unreachable!("a remote validator")
            };
            let base = spawn_router(crate::vrpc::router(
                Arc::new(tokio::sync::Mutex::new(vrpc)),
                Default::default(),
                attestations,
            ))
            .await;

            for n in [2, 3] {
                let served = probe(&base, n).await;
                assert!(served.response.verify(&sigil(n).nullifier()));
                assert_eq!(served.consensus, ours.consensus);
                assert!(served.attestation.is_none());
            }
            assert_eq!(hits.load(Ordering::Relaxed), 2);
            assert!(remote.cache.lock().unwrap().is_empty());
            assert!(remote.warned.load(Ordering::Relaxed));
        }
    }

    /// A keyless node relays only its pinned validator's signatures. An
    /// upstream on the same network that signs the same roots with another
    /// key gets nothing relayed: each proof goes out unsigned, the refusal
    /// is logged once, and nothing is cached. The same upstream is relayed
    /// by a node that pins the key it signs with.
    #[tokio::test]
    async fn a_keyless_node_relays_nothing_signed_by_another_key() {
        let (pinned, other) = (validator_key(3), Arc::new(validator_key(4)));
        let ours = Vrpc::ledger_config(CONFIG);
        let validators_ledger = share(Ledger::<Pruned>::new(ours));
        validators_ledger
            .lock()
            .unwrap()
            .ingest_block(1, [bundle(&[sigil(1)])]);
        let (validator_url, hits) =
            spawn_counted(&other, ValidatorLedger::Pruned(validators_ledger)).await;
        let node = |validator: xmss::PublicKey| {
            let mut vrpc = Vrpc::new(CONFIG);
            vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
            let attestations = Attestations::remote(
                &validator_url,
                validator,
                ours.consensus,
                ours.marker,
                ours.network(),
            );
            let router = crate::vrpc::router(
                Arc::new(tokio::sync::Mutex::new(vrpc)),
                Default::default(),
                attestations.clone(),
            );
            let Attestations::Remote(remote) = attestations else {
                unreachable!("a remote validator")
            };
            (router, remote)
        };

        let (router, remote) = node(pinned.service_key());
        let base = spawn_router(router).await;
        for n in [2, 3] {
            let served = probe(&base, n).await;
            assert!(served.response.verify(&sigil(n).nullifier()));
            assert!(served.attestation.is_none());
        }
        assert_eq!(hits.load(Ordering::Relaxed), 2);
        assert!(remote.cache.lock().unwrap().is_empty());
        assert!(remote.warned.load(Ordering::Relaxed));
        // What it refused is a signature that verifies, under the other key.
        let root = probe(&base, 2).await.response.root;
        let reason = remote.fetch(&root).await.unwrap_err();
        assert!(
            reason.contains(&hex::encode(other.service_key().to_bytes())),
            "{reason}"
        );
        assert!(
            reason.contains(&hex::encode(pinned.service_key().to_bytes())),
            "{reason}"
        );

        let (router, remote) = node(other.service_key());
        let served = probe(&spawn_router(router).await, 2).await;
        let signed = served
            .attestation
            .expect("relayed from the pinned validator");
        assert!(
            signed
                .attested(&other.service_key(), &NetworkId::unbound())
                .is_some()
        );
        assert_eq!(remote.cache.lock().unwrap().len(), 1);
    }
}
