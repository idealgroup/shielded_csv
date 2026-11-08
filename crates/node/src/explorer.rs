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
//! - `GET /pending` — `{ queued, in_flight }`: the nullifiers the publisher
//!   accepted, each with a receipt, and has not bundled yet, and the bundle
//!   it sent and no scanned block holds yet as `{ txids, nullifiers }`
//!   (`txids` empty until it is broadcast), or `null`. Both empty without a
//!   co-located publisher. Under validator sequencing `in_flight` is always
//!   `null`: a posted batch's blocks are listed by `/blocks` as `posted`.
//! - `GET /bundle/{txid}` — the Taproot annex a transaction of this
//!   publisher's carried, decoded. A bundle: `{ kind: "bundle", annex:
//!   { prefix, tag }, publisher, signature, groups: [{ anchor, count,
//!   sigils: [{ nullifier, commitment, anchor, signature }] }], bytes }`; a batch:
//!   `{ kind: "batch", annex, tag, count, blocks: [<block>], bytes }`, each
//!   block `{ ordinal, publisher, count, sigils, root, signature }`. Hex
//!   throughout, `bytes` the annex length. `annex.prefix` and `annex.tag`
//!   are the constant framing this node publishes with, not read back from
//!   the transaction. From the co-located publisher's log, so `404` for a
//!   transaction it did not send, or without a publisher.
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
use crate::publications::PublicationIndex;
use crate::publisher::server::SharedPublisher;
use crate::publisher::{Posting, SequencedBlock};
use glass_core::claim::sigil::{Sigil, anchor_groups, decode_bundle};
use glass_core::ledger::SigilStore;
use glass_core::ledger::batch::{BATCH_TAG, Batch, L2Block};
use glass_core::parameters::Sequencing;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;

/// An async read of node state the explorer serves.
pub type Source<T> = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = T> + Send>> + Send + Sync>;

/// What `GET /pending` answers.
#[derive(Debug, Default, Serialize)]
pub struct Pending {
    queued: Vec<String>,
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
            let unconfirmed = publisher.unconfirmed();
            // Under validator sequencing what is in flight is a batch of
            // blocks the ledger already holds: `/blocks` lists them as
            // posted, and nothing here is still to be sequenced.
            let in_flight = match publisher.sequencing() {
                Sequencing::L1 => unconfirmed.in_flight,
                Sequencing::Validator => None,
            };
            Pending {
                queued: unconfirmed.queued.iter().map(ToString::to_string).collect(),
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

/// Where the explorer reads the bundle bytes a transaction carried.
pub type BundleSource =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send>> + Send + Sync>;

/// The bundles in the publisher's log, by the id of a transaction that
/// carried one: the id is read as a DA handle, which on Mutinynet is its
/// transaction id.
pub fn bundles_from<D, S>(publisher: SharedPublisher<D, S>) -> BundleSource
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    S: SigilStore + Send + 'static,
{
    Arc::new(move |txid| {
        let publisher = publisher.clone();
        Box::pin(async move {
            let handle: D::Handle = serde_json::from_value(serde_json::Value::String(txid)).ok()?;
            publisher.lock().await.bundle_carried_by(|h| *h == handle)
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
            scanned,
            pending,
            bundles,
            l2,
        })
        .merge(lookups)
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve `router` until the process exits.
pub async fn serve(router: Router, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router).await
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
        None => (state.index.landed_blocks() as u64, Sequencing::L1),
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

/// The annex framing a payload is published in (see `da::annex`).
const ANNEX_PREFIX: &str = "50";
const ANNEX_DATA_TAG: &str = "00";

#[derive(Serialize)]
struct AnnexView {
    prefix: &'static str,
    tag: &'static str,
}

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
    kind: &'static str,
    annex: AnnexView,
    publisher: String,
    signature: String,
    groups: Vec<GroupView>,
    bytes: usize,
}

/// One block inside a batch, laid out as it is encoded there.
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

#[derive(Serialize)]
struct BatchView {
    kind: &'static str,
    annex: AnnexView,
    /// The batch tag, hex.
    tag: String,
    count: usize,
    blocks: Vec<BlockView>,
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
    let Some(bytes) = bundles(txid).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let annex = AnnexView {
        prefix: ANNEX_PREFIX,
        tag: ANNEX_DATA_TAG,
    };
    if let Some(bundle) = decode_bundle(&bytes) {
        return Json(BundleView {
            kind: "bundle",
            annex,
            publisher: hex::encode(bundle.publisher.to_bytes()),
            signature: hex::encode(bundle.sig.0.serialize()),
            groups: anchor_groups(&bundle.sigils)
                .map(|group| GroupView {
                    anchor: hex::encode(group[0].anchor),
                    count: group.len(),
                    sigils: group.iter().map(SigilView::from).collect(),
                })
                .collect(),
            bytes: 2 + bytes.len(),
        })
        .into_response();
    }
    if let Some(batch) = Batch::decode(&bytes) {
        return Json(BatchView {
            kind: "batch",
            annex,
            tag: hex::encode([BATCH_TAG]),
            count: batch.blocks.len(),
            blocks: batch.blocks.iter().map(BlockView::from).collect(),
            bytes: 2 + bytes.len(),
        })
        .into_response();
    }
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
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
        bytes: entry.block.encoded_len(),
    })
    .into_response()
}

async fn pending_sigils(State(state): State<ExplorerState>) -> impl IntoResponse {
    match &state.pending {
        Some(pending) => Json(pending().await),
        None => Json(Pending::default()),
    }
}
