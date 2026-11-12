//! The explorer API: what a block explorer for this network shows, and all
//! of it public. A sigil is an ephemeral key (its nullifier), a hiding
//! commitment to an account state, an anchor root and a signature, so no
//! amount, address, payee or account is ever served — only which sigils
//! landed in which DA block and transaction, and which the co-located
//! publisher has accepted that no scanned block holds yet.
//!
//! Routes (JSON):
//! - `GET /status` — `{ marker, scanned_height, shielded_blocks, publisher }`:
//!   the DA txid marker publications carry, the last DA height this node
//!   scanned, how many blocks `/blocks` lists in all, and whether it runs
//!   the publisher (and so serves its unconfirmed sigils).
//! - `GET /blocks?before={number}&limit={n}` — the DA blocks that carried
//!   accepted publications, newest first: numbered below `before` when
//!   given, at most `limit` (default 20, at most 100). `[{ number, height,
//!   block_hash, root, txs: [{ txid, nullifiers }] }]`, `number` the block's
//!   place among all the blocks listed, 1 the oldest. One DA block can be
//!   listed more than once, one entry per ledger root its bundles were
//!   accepted under, so pages go by `number`, not `height`.
//! - `GET /pending` — `{ queued, queued_count, in_flight }`: the first
//!   [`MAX_PENDING`] nullifiers the publisher accepted, each with a receipt,
//!   and has not bundled yet, how many it holds in all, and the bundle
//!   it sent and no scanned block holds yet as `{ txids, nullifiers }`
//!   (`txids` empty until it is broadcast), or `null`. Both empty without a
//!   co-located publisher.
//! - `GET /bundle/{txid}` — the publication a DA transaction carried,
//!   decoded: `{ carrier, framing, publisher, signature, groups: [{ anchor,
//!   count, sigils: [{ nullifier, commitment, signature }] }], bytes }`, hex
//!   throughout. `carrier` is `annex` or `witness`; `framing` the parts
//!   around the bundle in transaction order (see `da::annex::FramingPart`);
//!   `bytes` the annex's or the leaf script's length. On Mutinynet read from
//!   the chain, so `404` for a transaction without our marker or
//!   publication, `502` if the backend cannot be read; on the memory DA from
//!   the publisher's log, shown as an annex.
//! - `GET /publication/{nullifier}`, `GET /publications/{root}` — the
//!   publication index's lookups, as the vRPC and archive serve them.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};

use crate::da::NullifierDa;
use crate::da::annex::{AnnexDa, Carried, Carrier, FramingPart};
use crate::publications::PublicationIndex;
use crate::publisher::server::SharedPublisher;
use glass_core::claim::sigil::{anchor_groups, decode_bundle};
use glass_core::ledger::SigilStore;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
/// The most queued nullifiers `/pending` lists.
const MAX_PENDING: usize = 100;

/// An async read of node state the explorer serves.
pub type Source<T> = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = T> + Send>> + Send + Sync>;

/// What `GET /pending` answers.
#[derive(Debug, Default, Serialize)]
pub struct Pending {
    queued: Vec<String>,
    queued_count: usize,
    in_flight: Option<InFlightView>,
}

#[derive(Debug, Serialize)]
struct InFlightView {
    /// The DA backend's handles, serialised: transaction ids on Mutinynet.
    txids: Vec<serde_json::Value>,
    nullifiers: Vec<String>,
}

/// Where the explorer reads the publisher's unconfirmed sigils.
pub fn pending_from<D, S>(publisher: SharedPublisher<D, S>) -> Source<Pending>
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    S: SigilStore + Send + 'static,
{
    Arc::new(move || {
        let publisher = publisher.clone();
        Box::pin(async move {
            let unconfirmed = publisher.lock().await.unconfirmed();
            Pending {
                queued: unconfirmed
                    .queued
                    .iter()
                    .take(MAX_PENDING)
                    .map(ToString::to_string)
                    .collect(),
                queued_count: unconfirmed.queued.len(),
                in_flight: unconfirmed.in_flight.map(|bundle| InFlightView {
                    txids: bundle
                        .handles
                        .iter()
                        .filter_map(|h| serde_json::to_value(h).ok())
                        .collect(),
                    nullifiers: bundle
                        .nullifiers()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                }),
            }
        })
    })
}

/// Where the explorer reads the publication a transaction carried: `None`
/// when there is none, an error when the source could not be read.
pub type BundleSource = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Option<Carried>, String>> + Send>>
        + Send
        + Sync,
>;

/// The bundles in the publisher's log, by the id of a transaction that
/// carried one: the id is read as a DA handle, which on Mutinynet is its
/// transaction id. The log does not record the carrier, so each is shown as
/// an annex: for the memory DA, which has no transactions.
pub fn bundles_from<D, S>(publisher: SharedPublisher<D, S>) -> BundleSource
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    S: SigilStore + Send + 'static,
{
    Arc::new(move |txid| {
        let publisher = publisher.clone();
        Box::pin(async move {
            let Ok(handle) = serde_json::from_value::<D::Handle>(serde_json::Value::String(txid))
            else {
                return Ok(None);
            };
            let bytes = publisher.lock().await.bundle_carried_by(|h| *h == handle);
            Ok(bytes.map(|payload| Carried {
                carrier: Carrier::Annex,
                framing: vec![
                    FramingPart::AnnexPrefix {
                        hex: ANNEX_PREFIX.into(),
                    },
                    FramingPart::AnnexTag {
                        hex: ANNEX_DATA_TAG.into(),
                    },
                ],
                bytes: 2 + payload.len(),
                payload,
            }))
        })
    })
}

/// The publication in a transaction, read from the DA chain: its carrier and
/// bytes are what was mined, whoever published it and whatever this node's
/// `da_publish` is.
pub fn bundles_from_chain(da: &'static AnnexDa) -> BundleSource {
    Arc::new(move |txid| {
        Box::pin(async move {
            let Ok(txid) = txid.parse() else {
                return Ok(None);
            };
            da.carried(txid).await.map_err(|e| e.to_string())
        })
    })
}

#[derive(Clone)]
struct ExplorerState {
    index: PublicationIndex,
    marker: String,
    scanned: Source<Option<u32>>,
    pending: Option<Source<Pending>>,
    bundles: Option<BundleSource>,
}

/// The explorer router over the node's publication index, its last scanned
/// height (`scanned`) and, when the node runs the publisher, its
/// unconfirmed sigils (`pending`).
pub fn router(
    index: PublicationIndex,
    marker: String,
    scanned: Source<Option<u32>>,
    pending: Option<Source<Pending>>,
    bundles: Option<BundleSource>,
) -> Router {
    let lookups = index.router();
    Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/status", get(status))
        .route("/blocks", get(blocks))
        .route("/pending", get(pending_sigils))
        .route("/bundle/{txid}", get(bundle))
        .with_state(ExplorerState {
            index,
            marker,
            scanned,
            pending,
            bundles,
        })
        .merge(lookups)
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve `router` until the process exits.
pub async fn serve(router: Router, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router).await
}

#[derive(Serialize)]
struct StatusResponse {
    marker: String,
    scanned_height: Option<u32>,
    shielded_blocks: usize,
    publisher: bool,
}

async fn status(State(state): State<ExplorerState>) -> impl IntoResponse {
    Json(StatusResponse {
        marker: state.marker.clone(),
        scanned_height: (state.scanned)().await,
        shielded_blocks: state.index.landed_blocks(),
        publisher: state.pending.is_some(),
    })
}

#[derive(Deserialize)]
struct BlocksQuery {
    before: Option<usize>,
    limit: Option<usize>,
}

async fn blocks(
    State(state): State<ExplorerState>,
    Query(q): Query<BlocksQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    Json(
        state
            .index
            .recent_numbered(q.before, limit)
            .into_iter()
            .map(|(number, block)| NumberedBlock { number, block })
            .collect::<Vec<_>>(),
    )
}

#[derive(Serialize)]
struct NumberedBlock {
    number: usize,
    #[serde(flatten)]
    block: crate::publications::PublishedBlock,
}

/// The annex framing a bundle is published in (see `da::annex`), for a
/// bundle read from the publisher's log.
const ANNEX_PREFIX: &str = "50";
const ANNEX_DATA_TAG: &str = "00";

#[derive(Serialize)]
struct SigilView {
    nullifier: String,
    commitment: String,
    signature: String,
}

#[derive(Serialize)]
struct GroupView {
    anchor: String,
    count: usize,
    sigils: Vec<SigilView>,
}

#[derive(Serialize)]
struct BundleView {
    carrier: Carrier,
    framing: Vec<FramingPart>,
    publisher: String,
    signature: String,
    groups: Vec<GroupView>,
    bytes: usize,
}

async fn bundle(State(state): State<ExplorerState>, Path(txid): Path<String>) -> Response {
    let Some(bundles) = &state.bundles else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let carried = match bundles(txid).await {
        Ok(Some(carried)) => carried,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let Some(bundle) = decode_bundle(&carried.payload) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    Json(BundleView {
        carrier: carried.carrier,
        framing: carried.framing,
        publisher: hex::encode(bundle.publisher.to_bytes()),
        signature: hex::encode(bundle.sig.0.serialize()),
        groups: anchor_groups(&bundle.sigils)
            .map(|group| GroupView {
                anchor: hex::encode(group[0].anchor),
                count: group.len(),
                sigils: group
                    .iter()
                    .map(|s| SigilView {
                        nullifier: s.nullifier().to_string(),
                        commitment: hex::encode(s.msg.0),
                        signature: hex::encode(s.sig.0.serialize()),
                    })
                    .collect(),
            })
            .collect(),
        bytes: carried.bytes,
    })
    .into_response()
}

async fn pending_sigils(State(state): State<ExplorerState>) -> impl IntoResponse {
    match &state.pending {
        Some(pending) => Json(pending().await),
        None => Json(Pending::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryDa;
    use crate::publisher::{Publisher, PublisherConfig};
    use glass_core::parameters::MAX_ANCHOR_AGE;
    use glass_core::testing::{sigil, test_publisher};

    /// `/pending` lists the first `MAX_PENDING` queued nullifiers and counts
    /// them all.
    #[tokio::test]
    async fn pending_lists_a_bounded_queue_and_counts_it() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            PublisherConfig {
                max_bundle_size: 8,
                max_queue: 10_000,
                uniqueness_window: 200,
                max_anchor_age: MAX_ANCHOR_AGE,
            },
            test_publisher(),
        );
        let total = MAX_PENDING + 50;
        for i in 0..total {
            publisher.submit(sigil(i as u128)).unwrap();
        }

        let pending = pending_from(Arc::new(tokio::sync::Mutex::new(publisher)))().await;

        assert_eq!(pending.queued.len(), MAX_PENDING);
        assert_eq!(pending.queued_count, total);
        assert!(pending.in_flight.is_none());
    }
}
