//! The archive's read-only REST API.
//!
//! Ingesting scanned DA blocks into the archival ledger is driven separately
//! (by the `node` binary), so the API layer only needs shared read access to
//! an [`ArchiveApi`] provider.
//!
//! Proofs are made off the async runtime ([`crate::rpc::reading`],
//! [`crate::rpc::proving`]) and take
//! the archive's ledger only to read ([`ServedArchive`]): a range or a
//! consistency proof is as long as the history it spans, and the ledger is
//! the one the node's scan, and on a shared ledger its publisher and
//! validator, are waiting to write to.
//!
//! Each proof that names a root is served inside an
//! [`AttestedResponse`](shielded_csv_core::validator::AttestedResponse) carrying the validator's
//! signature over that root when the node has it ([`Attestations`]); a
//! consistency proof names no root and is served bare.
//!
//! Routes:
//! - `GET /health`          — liveness probe.
//! - `GET /status`          — consensus, DA marker and tip height (JSON).
//! - `GET /tip`             — an `AttestedResponse<`[`TipResponse`](shielded_csv_core::vrpc::TipResponse)`>`:
//!   the ledger's current root (bincode).
//! - `GET /inclusion/{hex}` — an `AttestedResponse<`[`InclusionResponse`](shielded_csv_core::vrpc::InclusionResponse)`>`
//!   for a nullifier given as 64 hex chars (bincode); 404 if never accepted.
//! - `GET /non-inclusion-range/{hex}/{anchor}` — an
//!   `AttestedResponse<`[`RangeNonInclusionResponse`](shielded_csv_core::vrpc::RangeNonInclusionResponse)`>`
//!   tiling history from the account anchor root `anchor` (hex) to the tip
//!   (bincode); with `?max_tiles=N`, ending at the ledger right after the
//!   block of its `N`-th tile when the tip is further (400 for `0` or a
//!   malformed value).
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /window/{hex}/{ordinal}/{end}`, `GET /list/{hex}/{first}` — the
//!   vRPC's routes, by its handlers (`rpc::window_sighting`,
//!   `rpc::list`), over the whole history: a window leaf as of any
//!   block, and a nullifier's entries in every block from any `first`. A
//!   window not in the snapshot cache or store is rebuilt from its `B`
//!   blocks; a list reads every block from `first` to the tip.
//! - `GET /landing/{hex}/{d}/{t}/{after}` — the vRPC's route, by its
//!   handler (`rpc::landing`), from the sigil log over the whole history;
//!   404 while the pair has not landed after `after`.
//! - `GET /consistency-roots/{from}/{to}` — a root-consistency proof between
//!   two roots (hex), over any gap, or at most `?max_leaves=` (else 422).
//! - `GET /publication/{hex}`, `GET /publications/{root}` — where a sigil
//!   and a root's block sit on the DA layer (JSON); see
//!   [`PublicationIndex`].

use std::sync::{Arc, OnceLock};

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
use crate::rpc::{
    self, ConsistencyQuery, ProofState, RangeQuery, parse_nullifier, proving, reading,
};
use crate::validator::Attestations;
use shielded_csv_core::archive::{Archive, ArchiveApi};
use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::ledger::serving::WithLedger;
use shielded_csv_core::ledger::{Archival, Ledger, StateRoot};
use shielded_csv_core::parameters::Consensus;
use shielded_csv_core::vrpc::{self, FullVrpc};

/// Shared handle to the (standalone) archive backing the API.
pub type SharedArchive = Arc<Mutex<Archive>>;

/// An archive this router serves: how a thread making a proof gets at its
/// ledger, one brief hold at a time.
pub trait ServedArchive: ArchiveApi + Send + Sized + 'static {
    /// Read from the ledger behind `archive`, holding it for `read` alone.
    /// Blocks, so never call it on the async runtime.
    fn read<R>(archive: &Mutex<Self>, read: impl FnOnce(&Ledger<Archival>) -> R) -> R;
}

/// A standalone archive owns its ledger: its own lock is the ledger's, which
/// its scan takes to commit a block.
impl ServedArchive for Archive {
    fn read<R>(archive: &Mutex<Self>, read: impl FnOnce(&Ledger<Archival>) -> R) -> R {
        read(archive.blocking_lock().ledger())
    }
}

/// A full vRPC serves from the node's shared ledger, which has its own
/// lock: the service is held only to reach it.
impl ServedArchive for FullVrpc {
    fn read<R>(archive: &Mutex<Self>, read: impl FnOnce(&Ledger<Archival>) -> R) -> R {
        let ledger = archive.blocking_lock().ledger().clone();
        ledger.with_ledger(read)
    }
}

/// The ledger of a served archive, as the proofs take one.
struct Reader<A>(Arc<Mutex<A>>);

impl<A: ServedArchive> WithLedger<Archival> for Reader<A> {
    fn with_ledger<R>(&self, read: impl FnOnce(&Ledger<Archival>) -> R) -> R {
        A::read(&self.0, read)
    }
}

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

/// The router's state: the archive, and where it gets roots signed.
struct ArchiveState<A> {
    archive: Arc<Mutex<A>>,
    attestations: Attestations,
    /// The consensus the ledger runs, once read: it never changes.
    consensus: Arc<OnceLock<Consensus>>,
}

impl<A> Clone for ArchiveState<A> {
    fn clone(&self) -> Self {
        Self {
            archive: self.archive.clone(),
            attestations: self.attestations.clone(),
            consensus: self.consensus.clone(),
        }
    }
}

impl<A: ServedArchive> ArchiveState<A> {
    /// The archive's ledger, to make a proof from on another thread.
    fn reader(&self) -> Reader<A> {
        Reader(self.archive.clone())
    }
}

impl<A: ServedArchive> ProofState for ArchiveState<A> {
    type Store = Archival;
    type Ledger = Reader<A>;

    async fn ledger(&self) -> Reader<A> {
        self.reader()
    }

    /// The response, carrying the consensus the ledger runs.
    async fn serve<T: Serialize + Sync>(&self, response: &T, root: &StateRoot) -> Response {
        let consensus = match self.consensus.get() {
            Some(consensus) => *consensus,
            None => {
                let ledger = self.reader();
                let read =
                    reading(move || ledger.with_ledger(|ledger| ledger.config().consensus)).await;
                *self.consensus.get_or_init(|| read)
            }
        };
        self.attestations.serve(response, root, consensus).await
    }
}

/// Build the archive API router over any shared [`ArchiveApi`] provider —
/// a standalone [`Archive`] or a [`FullVrpc`](shielded_csv_core::vrpc::FullVrpc) —
/// the node's publication index, and where it gets the roots its proofs
/// name signed.
pub fn router<A: ServedArchive>(
    archive: Arc<Mutex<A>>,
    index: PublicationIndex,
    attestations: Attestations,
) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<A>))
        .route("/tip", get(tip::<A>))
        .route("/inclusion/{nullifier}", get(inclusion::<A>))
        .route("/inclusion/{nullifier}/{anchor}", get(inclusion_from::<A>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/deadline",
            get(candidate_expiry::<A>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/{end}",
            get(range_non_inclusion_as_of::<A>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}",
            get(range_non_inclusion::<A>),
        )
        .route(
            "/window/{nullifier}/{ordinal}/{end}",
            get(rpc::window_sighting::<ArchiveState<A>>),
        )
        .route(
            "/list/{nullifier}/{first}",
            get(rpc::list::<ArchiveState<A>>),
        )
        .route(
            "/landing/{nullifier}/{d}/{t}/{after}",
            get(rpc::landing::<ArchiveState<A>>),
        )
        .route(
            "/consistency-roots/{from}/{to}",
            get(consistency_roots::<A>),
        )
        .with_state(ArchiveState {
            archive,
            attestations,
            consensus: Arc::default(),
        })
        .merge(index.router())
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the archive API until the process exits.
pub async fn serve<A: ServedArchive>(
    archive: Arc<Mutex<A>>,
    index: PublicationIndex,
    attestations: Attestations,
    addr: &str,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(archive, index, attestations)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<A: ServedArchive>(State(state): State<ArchiveState<A>>) -> impl IntoResponse {
    let ledger = state.reader();
    let (config, tip_height) =
        reading(move || ledger.with_ledger(|ledger| (*ledger.config(), ledger.last_height())))
            .await;
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        tip_height,
    })
}

/// The ledger's current root, with the validator's signature over it when
/// the node has one. A wallet whose vRPC cannot name a root it can use asks
/// here for one; the response is the same size whatever the history.
async fn tip<A: ServedArchive>(State(state): State<ArchiveState<A>>) -> impl IntoResponse {
    let ledger = state.reader();
    let response = reading(move || {
        ledger.with_ledger(|ledger| vrpc::TipResponse {
            root: ledger.root(),
            tip_height: ledger.last_height(),
        })
    })
    .await;
    state.serve(&response, &response.root).await
}

#[derive(Deserialize)]
struct InclusionQuery {
    #[serde(default)]
    inclusive: bool,
}

async fn inclusion_from<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor)): Path<(String, String)>,
    Query(query): Query<InclusionQuery>,
) -> impl IntoResponse {
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let start = if query.inclusive {
        vrpc::InclusionStart::At(anchor)
    } else {
        vrpc::InclusionStart::After(anchor)
    };
    let ledger = state.reader();
    let response = reading(move || vrpc::canonical_inclusion_from(&ledger, nullifier, start)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "no publication available from that root",
        )
            .into_response(),
    }
}

async fn candidate_expiry<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse {
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.reader();
    let response = proving(move || vrpc::candidate_expiry(&ledger, nullifier, &anchor)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (StatusCode::NOT_FOUND, "no expiry evidence available").into_response(),
    }
}

async fn inclusion<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let ledger = state.reader();
    let response = reading(move || vrpc::full_inclusion(&ledger, nullifier)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the archived history",
        )
            .into_response(),
    }
}

async fn range_non_inclusion<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor)): Path<(String, String)>,
    Query(query): Query<RangeQuery>,
) -> impl IntoResponse {
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.reader();
    let max_tiles = query.max_tiles;
    let response =
        proving(move || vrpc::range_non_inclusion_to_tip(&ledger, nullifier, &anchor, max_tiles))
            .await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "the anchor is not in this ledger's history, or there is no block to range over",
        )
            .into_response(),
    }
}

async fn range_non_inclusion_as_of<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor, end)): Path<(String, String, String)>,
) -> impl IntoResponse {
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
    let ledger = state.reader();
    let response =
        proving(move || vrpc::range_non_inclusion(&ledger, nullifier, &anchor, Some(&end))).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "a root is not in this ledger's history, or the end precedes the anchor",
        )
            .into_response(),
    }
}

async fn consistency_roots<A: ServedArchive>(
    State(state): State<ArchiveState<A>>,
    Path((from, to)): Path<(String, String)>,
    Query(query): Query<ConsistencyQuery>,
) -> impl IntoResponse {
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.reader();
    let max_leaves = query.max_leaves();
    let proof = proving(move || vrpc::root_consistency(&ledger, &from, &to, max_leaves)).await;
    crate::rpc::consistency(proof, "")
}
