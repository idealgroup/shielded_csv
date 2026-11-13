//! The explorer API: what a block explorer for this network shows, and all
//! of it public. A sigil is an ephemeral key (its nullifier), a hiding
//! commitment to an account state, an anchor root and a signature, so no
//! amount, address, payee or account is ever served — only which sigils
//! landed in which DA block and transaction, and which the co-located
//! publisher has accepted that no scanned block holds yet.
//!
//! Routes (JSON):
//! - `GET /status` — `{ marker, scanned_height, shielded_blocks, publisher,
//!   sequencing }`: the DA txid marker publications carry, the last DA
//!   height this node scanned, how many blocks `/blocks` lists in all,
//!   whether it runs the publisher (and so serves its unconfirmed sigils),
//!   and the network's sequencing mode (`"l1"` or `"validator"`).
//! - `GET /blocks?before={number}&limit={n}` — the blocks, newest first:
//!   numbered below `before` when given, at most `limit` (default 20, at
//!   most 100). `[{ number, height, block_hash, root, txs: [{ txid,
//!   nullifiers }] }]`. Under L1 sequencing these are the DA blocks that
//!   carried accepted publications, `number` the block's place among all the
//!   blocks listed, 1 the oldest; one DA block can be listed more than once,
//!   one entry per ledger root its bundles were accepted under, so pages go
//!   by `number`, not `height`. Under validator sequencing they are the
//!   ledger's own blocks, read from the validator's record, `number` the
//!   block's ordinal, each with `nullifiers`, its sigils', and `state`:
//!   `"sequenced"` (signed, in no batch yet; `height`, `block_hash` and
//!   `txs` are then `null` or empty),
//!   `"posted"` (its batch is in the mempool: `txs` names the transactions
//!   sent, with no `height` yet) or `"l1_confirmed"` (its batch landed in the
//!   DA block `height`, with `confirmations`, how many DA blocks since).
//! - `GET /pending` — `{ queued, queued_count, in_flight }`: the first
//!   [`MAX_PENDING`] nullifiers the publisher accepted, each with a receipt,
//!   and has not bundled yet, how many it holds in all, and the bundle
//!   it sent and no scanned block holds yet as `{ txids, nullifiers }`
//!   (`txids` empty until it is broadcast), or `null`. Both empty without a
//!   co-located publisher. Under validator sequencing `in_flight` is always
//!   `null`: a posted batch's blocks are listed by `/blocks` as `posted`.
//! - `GET /bundle/{txid}` — the publication a DA transaction carried,
//!   decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher,
//!   signature, groups: [{ anchor, count, sigils: [{ nullifier, commitment,
//!   anchor, signature }] }], bytes }`; a batch: `{ kind: "batch", carrier,
//!   framing, count, blocks: [<block>], bytes }`, each block
//!   `{ ordinal, publisher, bundle_signature, groups, signature }`. Hex
//!   throughout. `carrier` is `annex` or `witness`; `framing` the parts
//!   around the payload in transaction order (see `da::annex::FramingPart`);
//!   `bytes` the annex's or the leaf script's length. On Mutinynet read from
//!   the chain, so `404` for a transaction without our marker or
//!   publication, `502` if the backend cannot be read; on the memory DA from
//!   the publisher's log, shown as an annex.
//! - `GET /block/{ordinal}` — under validator sequencing, one ledger block
//!   as the validator signed it, whether or not a batch carries it yet:
//!   `{ kind: "block", state, ordinal, publisher, count, sigils, root,
//!   signature, txids, bytes }`, `bytes` its encoded length inside a batch.
//!   `404` for an ordinal the validator has not sequenced, or under L1
//!   sequencing.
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
use crate::publisher::{Posting, SequencedBlock};
use glass_core::claim::sigil::{Sigil, anchor_groups, decode_bundle};
use glass_core::ledger::SigilStore;
use glass_core::ledger::batch::{Batch, CarriedBlock, L2Block};
use glass_core::parameters::Sequencing;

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
            let publisher = publisher.lock().await;
            // A validator's batches have already been sequenced, including
            // orphaned historical carriers. Read only bounded queue metadata;
            // loading those bodies here would serve no part of this response.
            let in_flight = publisher.in_flight_bundle();
            Pending {
                queued: publisher
                    .queued_nullifiers(MAX_PENDING)
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                queued_count: publisher.pending(),
                in_flight: in_flight.map(|bundle| InFlightView {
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
            let bytes = publisher.lock().await.bundle_carried_by(&handle);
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

/// Where a validator-sequenced block stands, as `/blocks` and `/block`
/// report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum L2State {
    Sequenced,
    Posted,
    L1Confirmed,
}

/// A validator-sequenced block with where its batch stands, its DA handles
/// as transaction ids where the DA layer has them.
#[derive(Debug, Clone)]
pub struct L2Entry {
    pub block: L2Block,
    pub state: L2State,
    pub txids: Vec<String>,
    /// The DA height its batch landed at, once it has.
    pub height: Option<u32>,
}

impl L2Entry {
    fn from_posting<H: Serialize>(sequenced: SequencedBlock<H>) -> Self {
        // A handle that is a string is a transaction id (Mutinynet's); the
        // memory DA's is a block, which the publication index names once
        // the batch is scanned.
        let txids = |handles: &[H]| {
            handles
                .iter()
                .filter_map(|h| match serde_json::to_value(h).ok()? {
                    serde_json::Value::String(txid) => Some(txid),
                    _ => None,
                })
                .collect()
        };
        let (state, txids, height) = match &sequenced.posting {
            Posting::Sequenced => (L2State::Sequenced, Vec::new(), None),
            Posting::Posted { handles } => (L2State::Posted, txids(handles), None),
            Posting::Landed { handles, height } => {
                (L2State::L1Confirmed, txids(handles), Some(*height))
            }
        };
        Self {
            block: sequenced.block,
            state,
            txids,
            height,
        }
    }
}

/// A page of the validator's blocks, newest first, with how many there are.
#[derive(Debug, Clone, Default)]
pub struct L2Listing {
    pub count: u64,
    pub blocks: Vec<L2Entry>,
}

/// Where the explorer reads the validator's blocks: those with an ordinal
/// below `before` when given, at most `limit`.
pub type L2Source = Arc<
    dyn Fn(Option<u64>, usize) -> Pin<Box<dyn Future<Output = L2Listing> + Send>> + Send + Sync,
>;

/// The blocks the co-located validator sequenced, from the publisher's
/// record ([`crate::publisher::Publisher::sequenced_blocks`]).
pub fn l2_blocks_from<D, S>(publisher: SharedPublisher<D, S>) -> L2Source
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send + Serialize,
    S: SigilStore + Send + 'static,
{
    Arc::new(move |before, limit| {
        let publisher = publisher.clone();
        Box::pin(async move {
            let publisher = publisher.lock().await;
            L2Listing {
                count: publisher.sequenced_count(),
                blocks: publisher
                    .sequenced_blocks(before, limit)
                    .into_iter()
                    .map(L2Entry::from_posting)
                    .collect(),
            }
        })
    })
}

#[derive(Clone)]
struct ExplorerState {
    index: PublicationIndex,
    marker: String,
    sequencing: Sequencing,
    scanned: Source<Option<u32>>,
    pending: Option<Source<Pending>>,
    bundles: Option<BundleSource>,
    /// Under validator sequencing on the validator's node, its blocks.
    l2: Option<L2Source>,
}

/// The explorer router over the node's publication index, its last scanned
/// height (`scanned`) and, when the node runs the publisher, its
/// unconfirmed sigils (`pending`), the payloads it published (`bundles`)
/// and, under validator sequencing, the blocks it sequenced (`l2`).
pub fn router(
    index: PublicationIndex,
    marker: String,
    sequencing: Sequencing,
    scanned: Source<Option<u32>>,
    pending: Option<Source<Pending>>,
    bundles: Option<BundleSource>,
    l2: Option<L2Source>,
) -> Router {
    let lookups = index.router();
    Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/status", get(status))
        .route("/blocks", get(blocks))
        .route("/block/{ordinal}", get(block))
        .route("/pending", get(pending_sigils))
        .route("/bundle/{txid}", get(bundle))
        .with_state(ExplorerState {
            index,
            marker,
            sequencing,
            scanned,
            pending,
            bundles,
            l2,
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
    shielded_blocks: u64,
    publisher: bool,
    sequencing: Sequencing,
}

async fn status(State(state): State<ExplorerState>) -> impl IntoResponse {
    let (shielded_blocks, sequencing) = match &state.l2 {
        Some(l2) => (l2(None, 0).await.count, Sequencing::Validator),
        None if state.sequencing == Sequencing::Validator => {
            (state.index.l2_block_count() as u64, state.sequencing)
        }
        None => (state.index.landed_blocks() as u64, state.sequencing),
    };
    Json(StatusResponse {
        marker: state.marker.clone(),
        scanned_height: (state.scanned)().await,
        shielded_blocks,
        publisher: state.pending.is_some(),
        sequencing,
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
    if let Some(l2) = &state.l2 {
        let scanned = (state.scanned)().await;
        let listing = l2(q.before.map(|before| before as u64), limit).await;
        return Json(
            listing
                .blocks
                .into_iter()
                .map(|entry| l2_block_view(&state.index, scanned, entry))
                .collect::<Vec<_>>(),
        )
        .into_response();
    }
    if state.sequencing == Sequencing::Validator {
        let scanned = (state.scanned)().await;
        return Json(
            state
                .index
                .recent_l2(q.before.map(|n| n as u64), limit)
                .into_iter()
                .map(|(ordinal, block)| {
                    let nullifiers = block
                        .txs
                        .iter()
                        .flat_map(|tx| tx.nullifiers.iter().cloned())
                        .collect();
                    L2BlockView {
                        number: ordinal,
                        height: Some(block.height),
                        block_hash: Some(block.block_hash),
                        root: block.root,
                        txs: block
                            .txs
                            .into_iter()
                            .map(|tx| TxView {
                                txid: tx.txid,
                                nullifiers: tx.nullifiers,
                            })
                            .collect(),
                        nullifiers,
                        state: L2State::L1Confirmed,
                        confirmations: scanned.map(|tip| tip.saturating_sub(block.height) + 1),
                    }
                })
                .collect::<Vec<_>>(),
        )
        .into_response();
    }
    Json(
        state
            .index
            .recent_numbered(q.before, limit)
            .into_iter()
            .map(|(number, block)| NumberedBlock { number, block })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

#[derive(Serialize)]
struct NumberedBlock {
    number: usize,
    #[serde(flatten)]
    block: crate::publications::PublishedBlock,
}

/// One validator-sequenced block in `/blocks`: the shape of a DA block's
/// entry, with its state and, once its batch landed, its L1 confirmations.
#[derive(Serialize)]
struct L2BlockView {
    number: u64,
    height: Option<u32>,
    block_hash: Option<String>,
    root: String,
    txs: Vec<TxView>,
    /// The block's sigils, there before any transaction carries them.
    nullifiers: Vec<String>,
    state: L2State,
    confirmations: Option<u32>,
}

#[derive(Serialize)]
struct TxView {
    txid: String,
    nullifiers: Vec<String>,
}

fn l2_block_view(index: &PublicationIndex, scanned: Option<u32>, entry: L2Entry) -> L2BlockView {
    let nullifiers: Vec<String> = entry
        .block
        .sigils
        .iter()
        .map(|sigil| sigil.nullifier().to_string())
        .collect();
    // Once the batch is scanned, the publication index has the block it
    // landed in and the transactions that carried it under the ledger root
    // the block made; until then only the publisher's handles name them.
    let indexed = match entry.state {
        L2State::L1Confirmed => index.publications_at(&entry.block.root),
        _ => None,
    };
    let (height, block_hash, txids) = match indexed {
        Some(landed) => (Some(landed.height), Some(landed.block_hash), landed.txids),
        None => (entry.height, None, entry.txids),
    };
    let confirmations = match (entry.state, height, scanned) {
        (L2State::L1Confirmed, Some(height), Some(scanned)) => {
            Some(scanned.saturating_sub(height) + 1)
        }
        _ => None,
    };
    L2BlockView {
        number: entry.block.ordinal,
        height,
        block_hash,
        root: hex::encode(entry.block.root.0),
        txs: txids
            .into_iter()
            .map(|txid| TxView {
                txid,
                nullifiers: nullifiers.clone(),
            })
            .collect(),
        nullifiers,
        state: entry.state,
        confirmations,
    }
}

/// The annex framing a payload is published in (see `da::annex`), for a
/// payload read from the publisher's log.
const ANNEX_PREFIX: &str = "50";
const ANNEX_DATA_TAG: &str = "00";

#[derive(Serialize)]
struct SigilView {
    nullifier: String,
    commitment: String,
    /// The root the sigil was made against: its group's in a bundle, its
    /// own field in a batch's block.
    anchor: String,
    signature: String,
}

impl From<&Sigil> for SigilView {
    fn from(s: &Sigil) -> Self {
        Self {
            nullifier: s.nullifier().to_string(),
            commitment: hex::encode(s.msg.0),
            anchor: hex::encode(s.anchor),
            signature: hex::encode(s.sig.0.serialize()),
        }
    }
}

#[derive(Serialize)]
struct GroupView {
    anchor: String,
    count: usize,
    sigils: Vec<SigilView>,
}

#[derive(Serialize)]
struct BundleView {
    verification: &'static str,
    kind: &'static str,
    carrier: Carrier,
    framing: Vec<FramingPart>,
    publisher: String,
    signature: String,
    groups: Vec<GroupView>,
    bytes: usize,
}

/// A sequenced block, with the root its signature is over.
#[derive(Serialize)]
struct BlockView {
    ordinal: u64,
    publisher: String,
    count: usize,
    sigils: Vec<SigilView>,
    root: String,
    signature: String,
}

impl From<&L2Block> for BlockView {
    fn from(block: &L2Block) -> Self {
        Self {
            ordinal: block.ordinal,
            publisher: hex::encode(block.publisher.to_bytes()),
            count: block.sigils.len(),
            sigils: block.sigils.iter().map(SigilView::from).collect(),
            root: hex::encode(block.root.0),
            signature: hex::encode(block.signature.serialize()),
        }
    }
}

/// One block inside a batch, laid out as it is encoded there: a bundle and
/// the validator's signature. The root is not carried.
#[derive(Serialize)]
struct CarriedBlockView {
    ordinal: u64,
    publisher: String,
    bundle_signature: String,
    groups: Vec<GroupView>,
    signature: String,
}

impl From<&CarriedBlock> for CarriedBlockView {
    fn from(block: &CarriedBlock) -> Self {
        Self {
            ordinal: block.ordinal,
            publisher: hex::encode(block.bundle.publisher.to_bytes()),
            bundle_signature: hex::encode(block.bundle.sig.0.serialize()),
            groups: group_views(&block.bundle.sigils),
            signature: hex::encode(block.signature.serialize()),
        }
    }
}

fn group_views(sigils: &[Sigil]) -> Vec<GroupView> {
    anchor_groups(sigils)
        .map(|group| GroupView {
            anchor: hex::encode(group[0].anchor),
            count: group.len(),
            sigils: group.iter().map(SigilView::from).collect(),
        })
        .collect()
}

#[derive(Serialize)]
struct BatchView {
    verification: &'static str,
    kind: &'static str,
    carrier: Carrier,
    framing: Vec<FramingPart>,
    count: usize,
    blocks: Vec<CarriedBlockView>,
    bytes: usize,
}

/// `GET /block/{ordinal}`: a sequenced block on its own.
#[derive(Serialize)]
struct SequencedBlockView {
    kind: &'static str,
    state: L2State,
    #[serde(flatten)]
    block: BlockView,
    txids: Vec<String>,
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
    if state.sequencing == Sequencing::L1
        && let Some(bundle) = decode_bundle(&carried.payload)
    {
        return Json(BundleView {
            verification: "not_checked",
            kind: "bundle",
            carrier: carried.carrier,
            framing: carried.framing,
            publisher: hex::encode(bundle.publisher.to_bytes()),
            signature: hex::encode(bundle.sig.0.serialize()),
            groups: group_views(&bundle.sigils),
            bytes: carried.bytes,
        })
        .into_response();
    }
    if state.sequencing == Sequencing::Validator
        && let Some(batch) = Batch::decode(&carried.payload)
    {
        return Json(BatchView {
            verification: "not_checked",
            kind: "batch",
            carrier: carried.carrier,
            framing: carried.framing,
            count: batch.blocks.len(),
            blocks: batch.blocks.iter().map(CarriedBlockView::from).collect(),
            bytes: carried.bytes,
        })
        .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn block(State(state): State<ExplorerState>, Path(ordinal): Path<u64>) -> Response {
    let Some(l2) = &state.l2 else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let listing = l2(ordinal.checked_add(1), 1).await;
    let Some(entry) = listing
        .blocks
        .into_iter()
        .find(|entry| entry.block.ordinal == ordinal)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let txids = match entry.state {
        L2State::L1Confirmed => state
            .index
            .publications_at(&entry.block.root)
            .map(|landed| landed.txids)
            .unwrap_or(entry.txids),
        _ => entry.txids,
    };
    Json(SequencedBlockView {
        kind: "block",
        state: entry.state,
        block: BlockView::from(&entry.block),
        txids,
        bytes: entry.block.carried_len(),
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
    #[tokio::test]
    async fn scan_only_status_reports_the_configured_sequencing_mode() {
        let state = ExplorerState {
            index: PublicationIndex::default(),
            marker: String::new(),
            sequencing: Sequencing::Validator,
            scanned: Arc::new(|| Box::pin(async { Some(10) })),
            pending: None,
            bundles: None,
            l2: None,
        };
        let response = status(State(state)).await.into_response();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["sequencing"], "validator");
        assert_eq!(value["publisher"], false);
    }
    #[tokio::test]
    async fn follower_pages_keep_ordinals_after_relanding_and_bound_large_pages() {
        use crate::publications::PublishedBlock;
        use glass_core::ledger::{Ledger, LedgerConfig, Pruned, batch::Batch};
        use glass_core::parameters::Consensus;
        use glass_core::testing::{sigil_anchored, test_validator};
        let cfg = LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            publisher: Some(test_publisher().public()),
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(8)
        };
        let mut ledger = Ledger::<Pruned>::new(cfg);
        let first = ledger
            .sequence_block(&test_publisher(), &[sigil(1)], &test_validator())
            .unwrap();
        let second = ledger
            .sequence_block(
                &test_publisher(),
                &[sigil_anchored(2, ledger.root())],
                &test_validator(),
            )
            .unwrap();
        let dir = std::env::temp_dir().join(format!("glass-follower-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        for (height, block) in [(1, &first), (2, &second), (3, &first)] {
            let bytes = Batch::encode_blocks(std::slice::from_ref(block));
            for entry in PublishedBlock::scanned(
                height,
                [height as u8; 32],
                [(format!("{height}"), bytes.as_slice())],
                &ledger,
            ) {
                index.record(entry).unwrap();
            }
        }
        let state = ExplorerState {
            index: index.clone(),
            marker: String::new(),
            sequencing: Sequencing::Validator,
            scanned: Arc::new(|| Box::pin(async { Some(3) })),
            pending: None,
            bundles: None,
            l2: None,
        };
        let response = blocks(
            State(state),
            Query(BlocksQuery {
                before: None,
                limit: Some(100),
            }),
        )
        .await
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), 100_000)
            .await
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows[0]["number"], 2);
        assert_eq!(rows[0]["root"], hex::encode(second.root.0));
        assert_eq!(rows[1]["number"], 1);
        assert_eq!(rows[1]["height"], 3);
        assert_eq!(rows[1]["state"], "l1_confirmed");
        index.rewind_after(2).unwrap();
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        let restored = index.recent_l2(None, 100);
        assert_eq!(
            restored.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(restored[1].1.root, hex::encode(first.root.0));
        assert_eq!(
            restored[1].1.height, 1,
            "rewind restores the older canonical carrier"
        );
        // Oversized historical pages must be bounded before cloning records,
        // including the scan-only fallback (no publisher L2 source).
        let template = index.recent_l2(None, 1)[0].1.clone();
        for ordinal in 3..13u64 {
            let mut block = template.clone();
            block.ordinal = Some(ordinal);
            block.root = format!("{ordinal:064x}");
            block.txs[0].txid = format!("{ordinal:064x}");
            block.txs[0].nullifiers = (0..2000)
                .map(|i| format!("{:064x}", ordinal * 10000 + i))
                .collect();
            index.record(block).unwrap();
        }
        let page = index.recent_l2(None, 100);
        assert_eq!(
            page.len(),
            1,
            "one 2000-sigil block fits the byte budget; two do not"
        );
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn raw_bundle_and_batch_routes_explicitly_report_unverified_bytes() {
        use glass_core::ledger::{Ledger, LedgerConfig, Pruned, batch::Batch};
        use glass_core::parameters::Consensus;
        use glass_core::testing::test_validator;
        let mut ledger = Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            publisher: Some(test_publisher().public()),
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(8)
        });
        let mut block = ledger
            .sequence_block(&test_publisher(), &[sigil(1)], &test_validator())
            .unwrap();
        // A genuine signature over another block's root: the route does not
        // check it.
        block.signature = ledger
            .sequence_block(&test_publisher(), &[sigil(2)], &test_validator())
            .unwrap()
            .signature;
        let payload = Batch::encode_blocks(&[block]);
        let raw_bundle =
            glass_core::claim::sigil::encode_bundle(&test_publisher().sign(vec![sigil(1)]));
        for (payload, sequencing, kind) in [
            (payload, Sequencing::Validator, Some("batch")),
            (raw_bundle.clone(), Sequencing::L1, Some("bundle")),
            (raw_bundle, Sequencing::Validator, None),
            (vec![0xff; 3], Sequencing::Validator, None),
        ] {
            let state = ExplorerState {
                index: PublicationIndex::default(),
                marker: String::new(),
                sequencing,
                scanned: Arc::new(|| Box::pin(async { None })),
                pending: None,
                l2: None,
                bundles: Some(Arc::new(move |_| {
                    let payload = payload.clone();
                    Box::pin(async move {
                        Ok(Some(Carried {
                            bytes: payload.len(),
                            payload,
                            carrier: Carrier::Annex,
                            framing: Vec::new(),
                        }))
                    })
                })),
            };
            let response = bundle(State(state), Path("tx".into())).await;
            if kind.is_none() {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                continue;
            }
            let body = axum::body::to_bytes(response.into_body(), 100_000)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["kind"], kind.unwrap());
            assert_eq!(value["verification"], "not_checked");
            assert!(value.get("state").is_none());
        }
    }
}
