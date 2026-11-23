//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the ledger is driven separately (by the
//! `node` binary), so the API layer only needs shared read access to the
//! [`VrpcService`].
//!
//! The proofs that search the retained blocks or are as long as the history
//! they span (inclusion, range non-inclusion, consistency) are made off the
//! async runtime ([`crate::rpc::reading`], [`crate::rpc::proving`]), from
//! the service's ledger and not under the service's own lock, which the scan
//! loop also takes.
//!
//! Each proof that names a root is served inside an
//! [`AttestedResponse`](glass_core::validator::AttestedResponse) carrying the validator's
//! signature over that root when the node has it ([`Attestations`]); a
//! consistency proof names no root and is served bare.
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — consensus, DA marker and tip height (JSON).
//! - `GET /non-inclusion/{hex}`    — an `AttestedResponse<`[`NonInclusionResponse`](glass_core::vrpc::NonInclusionResponse)`>`
//!   for a nullifier given as 64 hex chars (bincode).
//! - `GET /non-inclusion-range/{hex}/{anchor}` — an
//!   `AttestedResponse<`[`RangeNonInclusionResponse`](glass_core::vrpc::RangeNonInclusionResponse)`>`
//!   tiling history from the account anchor root `anchor` (hex) to the tip
//!   (bincode); 404 if the anchor is unknown or an older hop is pruned.
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /non-inclusion-range/{hex}/{anchor}/deadline` — an
//!   `AttestedResponse<`[`CandidateExpiryResponse`](glass_core::vrpc::CandidateExpiryResponse)`>`:
//!   absence from the blocks after `anchor` through the last one a candidate
//!   anchored there could be published in, or the tip while that is earlier.
//! - `GET /inclusion/{hex}`        — an `AttestedResponse<`[`InclusionResponse`](glass_core::vrpc::InclusionResponse)`>`
//!   proving the nullifier's sigil was accepted, within the retained blocks
//!   (bincode); 404 past them (fall back to an archive).
//! - `GET /consistency-roots/{from}/{to}` — a
//!   [`RootConsistencyResponse`](glass_core::vrpc::RootConsistencyResponse) proving
//!   root `to` an append-only extension of root `from` (both hex; bincode);
//!   404 if either is not in this vRPC's history, 422 if they are further
//!   apart than `?max_leaves=`.
//! - `GET /publication/{hex}`, `GET /publications/{root}` — where a sigil
//!   and a root's block sit on the DA layer (JSON); see
//!   [`PublicationIndex`].

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::publications::PublicationIndex;
use crate::rpc::{ConsistencyQuery, parse_nullifier, proving, reading};
use crate::validator::Attestations;
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SharedLedger, SigilStore, StateRoot};
use glass_core::vrpc::{self, VrpcService};

#[derive(Serialize)]
struct StatusResponse {
    /// The consensus rules' version.
    consensus_version: u32,
    /// The consensus uniqueness window `B`, in nullifier-bearing blocks.
    uniqueness_window: u32,
    /// The consensus maximum anchor age `A`, in nullifier-bearing blocks.
    max_anchor_age: u32,
    /// The sequencing mode: `"l1"` or `"validator"`.
    sequencing: &'static str,
    /// The DA txid marker the node scans for (hex).
    marker: &'static str,
    /// First DA height configured for a fresh ledger, inclusive.
    scan_start_height: Option<u32>,
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
}

/// The router's state: the service, and where it gets roots signed.
struct VrpcState<S: SigilStore> {
    vrpc: Arc<Mutex<VrpcService<S>>>,
    attestations: Attestations,
}

impl<S: SigilStore> Clone for VrpcState<S> {
    fn clone(&self) -> Self {
        Self {
            vrpc: self.vrpc.clone(),
            attestations: self.attestations.clone(),
        }
    }
}

impl<S: SigilStore> VrpcState<S> {
    /// The ledger the service serves from, to make a proof from without
    /// holding the service.
    async fn ledger(&self) -> SharedLedger<S> {
        self.vrpc.lock().await.ledger().clone()
    }

    /// `response`, which verifies under `root`, as a proof route's body,
    /// carrying the consensus the ledger runs ([`Attestations::serve`]).
    async fn serve<T: Serialize>(&self, response: &T, root: &StateRoot) -> Response {
        let consensus = self
            .vrpc
            .lock()
            .await
            .ledger()
            .lock()
            .unwrap()
            .config()
            .consensus;
        self.attestations.serve(response, root, consensus).await
    }
}

/// Build the vRPC API router over a shared [`VrpcService`] of either ledger
/// shape (pruned `Vrpc` or `FullVrpc`), the node's publication index, and
/// where it gets the roots its proofs name signed.
pub fn router<S>(
    vrpc: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    attestations: Attestations,
) -> Router
where
    S: SigilStore + Send + 'static,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<S>))
        .route("/non-inclusion/{nullifier}", get(non_inclusion::<S>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/{end}",
            get(range_non_inclusion_as_of::<S>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}",
            get(range_non_inclusion::<S>),
        )
        .route("/inclusion/{nullifier}", get(inclusion::<S>))
        .route("/inclusion/{nullifier}/{anchor}", get(inclusion_from::<S>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/deadline",
            get(candidate_expiry::<S>),
        )
        .route(
            "/consistency-roots/{from}/{to}",
            get(consistency_roots::<S>),
        )
        .with_state(VrpcState { vrpc, attestations })
        .merge(index.router())
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the vRPC API until the process exits.
pub async fn serve<S>(
    vrpc: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    attestations: Attestations,
    addr: &str,
) -> std::io::Result<()>
where
    S: SigilStore + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(vrpc, index, attestations)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<S>(State(state): State<VrpcState<S>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let vrpc = state.vrpc.lock().await;
    let config = *vrpc.ledger().lock().unwrap().config();
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        tip_height: vrpc.tip_height(),
    })
}

async fn non_inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let response = state.vrpc.lock().await.non_inclusion(nullifier);
    state.serve(&response, &response.root).await
}

async fn range_non_inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response =
        proving(move || vrpc::range_non_inclusion(&ledger, nullifier, &anchor, None)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "the anchor is not in this ledger's history, there is no block to range over, or an \
             older hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

async fn range_non_inclusion_as_of<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor, end)): Path<(String, String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor, end) = match (
        parse_nullifier(&nullifier),
        parse_nullifier(&anchor),
        parse_nullifier(&end),
    ) {
        (Ok(nullifier), Ok(anchor), Ok(end)) => {
            (Nullifier(nullifier), StateRoot(anchor), StateRoot(end))
        }
        (Err(response), _, _) | (_, Err(response), _) | (_, _, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response =
        proving(move || vrpc::range_non_inclusion(&ledger, nullifier, &anchor, Some(&end))).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "a root is not in this ledger's history, the end precedes the anchor, or an older \
             hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct InclusionQuery {
    #[serde(default)]
    inclusive: bool,
}

async fn inclusion_from<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
    Query(query): Query<InclusionQuery>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let start = if query.inclusive {
        vrpc::InclusionStart::At(anchor)
    } else {
        vrpc::InclusionStart::After(anchor)
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::recent_inclusion_from(&ledger, nullifier, start)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "no publication available from that root",
        )
            .into_response(),
    }
}

async fn candidate_expiry<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response = proving(move || vrpc::candidate_expiry(&ledger, nullifier, &anchor)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "no exclusion proof available through the deadline",
        )
            .into_response(),
    }
}

async fn inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::recent_inclusion(&ledger, nullifier)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the retained window",
        )
            .into_response(),
    }
}

async fn consistency_roots<S>(
    State(state): State<VrpcState<S>>,
    Path((from, to)): Path<(String, String)>,
    Query(query): Query<ConsistencyQuery>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let max_leaves = query.max_leaves();
    let proof = proving(move || vrpc::root_consistency(&ledger, &from, &to, max_leaves)).await;
    crate::rpc::consistency(proof, " (try an archive)")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use glass_core::testing::{bundle, sigil, test_vrpc};

    /// `GET /health` over a plain socket, or `None` if no answer comes in
    /// five seconds.
    fn health(base: &str) -> Option<String> {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(base.strip_prefix("http://")?).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        stream
            .write_all(b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        Some(answer)
    }

    /// A proof route waits for the ledger, and hashes, off the runtime's
    /// threads. With the ledger held, as it is while a block is committed,
    /// and a single runtime thread, every proof route of the vRPC and the
    /// archive is asked; `/health` is still answered, where a handler that
    /// locked the ledger itself would have the only thread stopped until the
    /// ledger came free. Once it does, every proof is served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn proof_routes_do_not_stop_the_runtime_while_the_ledger_is_held() {
        // Twelve blocks: more than one window of 8, and all within the 16
        // the fixture retains, so each route has a proof to serve.
        let mut service = test_vrpc();
        for i in 1..=12u128 {
            service.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let ledger = service.ledger().clone();
        let tip = hex::encode(ledger.lock().unwrap().root().digest());
        let genesis = hex::encode(StateRoot::genesis().digest());
        let landed = hex::encode(sigil(1).nullifier().0);
        let fresh = hex::encode(sigil(999).nullifier().0);
        let service = Arc::new(Mutex::new(service));
        let serve = |router: Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(crate::rpc::serve(listener, router));
            url
        };
        let vrpc = serve(router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let archive = serve(crate::archive::router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;

        // Another service holds the ledger until told to let go.
        let (let_go, held_until) = std::sync::mpsc::channel::<()>();
        let (holding, held) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let _ledger = ledger.lock().unwrap();
            holding.send(()).unwrap();
            let _ = held_until.recv();
        });
        held.await.unwrap();

        let client = reqwest::Client::new();
        let get = |url: String| {
            let client = client.clone();
            tokio::spawn(async move { client.get(url).send().await.unwrap().status().as_u16() })
        };
        let proofs: Vec<_> = [&vrpc, &archive]
            .into_iter()
            .flat_map(|base| {
                [
                    format!("{base}/inclusion/{landed}"),
                    format!("{base}/non-inclusion-range/{fresh}/{genesis}"),
                    format!("{base}/non-inclusion-range/{fresh}/{genesis}/{tip}"),
                    format!("{base}/consistency-roots/{genesis}/{tip}"),
                ]
            })
            .map(get)
            .collect();
        // Long enough for every request to have reached its handler. This
        // thread is not one of the runtime's, and neither it nor the plain
        // socket below needs the runtime to be free to give up waiting: a
        // stopped runtime stops its timers too.
        std::thread::sleep(Duration::from_millis(300));
        assert!(proofs.iter().all(|proof| !proof.is_finished()));
        for base in [&vrpc, &archive] {
            let answer = health(base).expect("answered while the ledger is held");
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        }

        let_go.send(()).unwrap();
        holder.join().unwrap();
        for proof in proofs {
            assert_eq!(proof.await.unwrap(), 200);
        }
    }
}
