//! The explorer API: what a block explorer for this network shows, and all
//! of it public. A sigil is an ephemeral key (its nullifier), a hiding
//! commitment to an account state, an anchor root and a signature, so no
//! amount, address, payee or account is ever served — only which sigils
//! landed in which DA block and transaction, and which the co-located
//! publisher has accepted that no scanned block holds yet.
//!
//! Routes (JSON):
//! - `GET /status` — `{ marker, scanned_height, shielded_blocks, publisher,
//!   sequencing, publication }`: the DA txid marker publications carry, the
//!   last DA height this node scanned, how many blocks `/blocks` lists in
//!   all, whether it runs the publisher (and so serves its unconfirmed
//!   sigils), the network's sequencing mode (`"l1"` or `"validator"`), and,
//!   on the validator's own node (else `null`), where its blocks stand, read
//!   at once: `{ newest, open, oldest_open }`, the newest ordinal `/blocks`
//!   lists (0 when none), how many of its blocks are not `"l1_confirmed"`,
//!   and the lowest-ordinal of those as `{ ordinal, state }`, `state`
//!   `"sequenced"` or `"posted"` (`null` when none is open).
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
//! - `GET /pending` lists the first [`MAX_PENDING`] queued nullifiers and
//!   the total queue count. `in_flight` holds the oldest unconfirmed L1 bundle
//!   or `null`. `additional_in_flight` lists the next ones in publication
//!   order, [`MAX_PENDING_BUNDLES`] bundles in all, and `in_flight_count`
//!   counts every unconfirmed bundle.
//!   Each bundle has its own `id` (the digest of its signed bytes), `txids`
//!   and `nullifiers`, and `expired`, those of its nullifiers whose sigils'
//!   anchors have expired and so are no longer pending. `landed` gives,
//!   for a nullifier listed as expired, where its replacement landed once
//!   the index has it: a publication above its sigil's anchor block. Under validator
//!   sequencing, posted batches appear under `/blocks`.
//! - `GET /bundle/{txid}` — the publication a DA transaction carried,
//!   decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher,
//!   signature, response, groups: [{ anchor, count, sigils: [{ nullifier,
//!   pubkey, commitment, anchor, nonce, tag }] }], bytes }`, `response` the bundle's one
//!   BIP 458 aggregate and `nonce` each sigil's public nonce; a batch:
//!   `{ kind: "batch", carrier, framing, count, response, blocks: [<block>],
//!   bytes }`, `response` the batch's one BIP 458 aggregate over every sigil
//!   of every block, each block `{ ordinal, groups, root, signature }`: its
//!   body (its sigils' anchor groups, with no response), the root after it
//!   and the validator's signature, the only one over a block, since under
//!   validator sequencing the validator is the publisher. Hex
//!   throughout. `carrier` is `annex` or `witness`; `framing` the parts
//!   around the payload in transaction order (see `da::annex::FramingPart`);
//!   `bytes` the annex's or the leaf script's length. For Bitcoin transactions
//!   `witness_hex` is that element and `witness_index` its index in input 0.
//!   On Mutinynet read from
//!   the chain, so `404` for a transaction without our marker or
//!   publication, `502` if the backend cannot be read, and `429` once the
//!   node's budget of backend lookups is spent (answers are remembered for a
//!   while, so only txids without a recent one cost a lookup); on the memory
//!   DA `{txid}` is the block height the index gives a publication, read from
//!   the in-memory chain and shown as an annex.
//! - `GET /block/{ordinal}` — under validator sequencing, one ledger block
//!   as the validator signed it, whether or not a batch carries it yet:
//!   `{ kind: "block", state, ordinal, count, sigils, root, signature,
//!   txids, bytes }`, `signature` the validator's and `bytes` its encoded
//!   length inside a batch.
//!   `404` for an ordinal the validator has not sequenced, or under L1
//!   sequencing.
//! - `GET /publication/{nullifier}`, `GET /publications/{root}` — the
//!   publication index's lookups, as the vRPC and archive serve them.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ::bitcoin::{BlockHash, Txid, hashes::Hash};
use hex::FromHex;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};

use crate::da::NullifierDa;
use crate::da::annex::{AnnexDa, Carried, Carrier, FramingPart, WitnessElement};
use crate::da::memory::MemoryDa;
use crate::publications::PublicationIndex;
use crate::publisher::server::SharedPublisher;
use crate::publisher::{Posting, SequencedBlock, Summary};
use crate::rpc::reading;
use glass_core::claim::sigil::{Nullifier, PublishedSigil, Sigil, anchor_groups, decode_bundle};
use glass_core::ledger::batch::{Batch, CarriedBlock, L2Block};
use glass_core::ledger::{SigilStore, StateRoot};
use glass_core::parameters::Sequencing;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;
/// The most queued nullifiers `/pending` lists.
const MAX_PENDING: usize = 100;
/// The unconfirmed L1 bundles `/pending` lists. Each holds up to a full
/// bundle of nullifiers and is read under the publisher lock.
const MAX_PENDING_BUNDLES: usize = 8;

/// An async read of node state the explorer serves.
pub type Source<T> = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = T> + Send>> + Send + Sync>;

/// What `GET /pending` answers.
#[derive(Debug, Default, Serialize)]
pub struct Pending {
    queued: Vec<String>,
    queued_count: usize,
    /// Where the replacement of a sigil listed as `expired` in a bundle
    /// landed, by nullifier, when the publication index has it. Filled in
    /// for every reader alike, so that no wallet has to name such a key to
    /// the server to learn it.
    landed: std::collections::BTreeMap<String, crate::publications::PublicationLocation>,
    /// For each expired nullifier, the history ordinal from which a sigil
    /// under it is a replacement ([`replacements_from`](crate::publisher::replacements_from)), and the
    /// ledger to order the roots it was accepted under by.
    #[serde(skip)]
    replacements: Replacements,
    in_flight: Option<InFlightView>,
    additional_in_flight: Vec<InFlightView>,
    in_flight_count: usize,
}

impl Pending {
    /// Fill in `landed` from the publication index. Of the roots it holds
    /// a nullifier accepted under, the replacement's is the one of the
    /// earliest block at or after its start, by ledger ordinal, whatever
    /// the DA heights; its carrier is the one the index has under that root.
    /// Only indexed acceptances of the listed keys need ordinal lookups.
    fn locate_expired(&mut self, index: &PublicationIndex) {
        let Some(ordinal) = &self.replacements.ordinal else {
            return;
        };
        for (nullifier, start) in &self.replacements.from {
            let Some(root) = index
                .accepted_under(&nullifier.0)
                .into_iter()
                .filter_map(|root| Some((ordinal(&root)?, root)))
                .filter(|(at, _)| at >= start)
                .min_by_key(|(at, _)| *at)
                .map(|(_, root)| root)
            else {
                continue;
            };
            if let Some(location) = index.publication_under_root(&root, &nullifier.0) {
                self.landed.insert(nullifier.to_string(), location);
            }
        }
    }
}

/// The ledger's history ordinal of a root, if it has the root.
type OrdinalOf = Arc<dyn Fn(&StateRoot) -> Option<u64> + Send + Sync>;

/// What [`Pending::locate_expired`] needs from the publisher: the starts
/// and a reading of the ledger's history ordinal of a root.
#[derive(Default)]
struct Replacements {
    from: Vec<(Nullifier, u64)>,
    ordinal: Option<OrdinalOf>,
}

impl std::fmt::Debug for Replacements {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replacements")
            .field("from", &self.from)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Serialize)]
struct InFlightView {
    /// The digest of the bundle's signed bytes, hex: what tells listed
    /// bundles apart, since two can hold the same nullifier.
    id: String,
    /// The DA backend's handles, serialised: transaction ids on Mutinynet.
    txids: Vec<serde_json::Value>,
    nullifiers: Vec<String>,
    /// Those of `nullifiers` whose sigils' anchors have expired: the bundle
    /// still has to land, but consensus will refuse them, so they are not
    /// pending, and a replacement under the same nullifier may have landed.
    expired: Vec<String>,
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
            let queued = publisher.queued_nullifiers(MAX_PENDING);
            let queued_count = publisher.pending();
            let (bundles, in_flight_count) = publisher.in_flight_page(MAX_PENDING_BUNDLES);
            let expired: Vec<_> = bundles
                .iter()
                .map(|bundle| publisher.dead_in_flight(&bundle.id()))
                .collect();
            let ledger = publisher.validator().clone();
            drop(publisher);
            let replacements = Replacements {
                from: crate::publisher::replacements_from(
                    &expired.iter().flatten().copied().collect::<Vec<_>>(),
                ),
                ordinal: Some(Arc::new(move |root: &StateRoot| {
                    ledger
                        .lock()
                        .unwrap()
                        .history_leaf_count_of(&root.0)?
                        .checked_sub(1)
                })),
            };
            let mut views =
                bundles
                    .into_iter()
                    .zip(expired)
                    .map(|(bundle, expired)| InFlightView {
                        expired: expired
                            .iter()
                            .map(|(nullifier, _)| nullifier.to_string())
                            .collect(),
                        id: hex::encode(bundle.id()),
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
                    });
            Pending {
                queued: queued.iter().map(ToString::to_string).collect(),
                queued_count,
                landed: Default::default(),
                replacements,
                in_flight: views.next(),
                additional_in_flight: views.collect(),
                in_flight_count,
            }
        })
    })
}

/// Why the publication a transaction carried could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleError {
    /// The node has spent its budget of DA backend lookups for now.
    Busy,
    /// The DA backend could not be read.
    Backend(String),
}

/// Where the explorer reads the publication a transaction carried: `None`
/// when there is none, an error when the source could not be read.
pub type BundleSource = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Option<Carried>, BundleError>> + Send>>
        + Send
        + Sync,
>;

/// DA backend lookups `/bundle/{txid}` may start at once: the burst.
const LOOKUP_BURST: u32 = 10;
/// How long one spent lookup takes to come back.
const LOOKUP_REFILL: Duration = Duration::from_secs(1);
/// How long "no such publication" is remembered: a transaction can appear
/// later, once it is broadcast or the backend has indexed it.
const ABSENT_TTL: Duration = Duration::from_secs(30);
/// How long a publication found is remembered. Not for good: a txid does not
/// commit to the witness, where the publication sits, so its signer can make
/// two valid transactions with one txid and different publications, and the
/// backend can come to hold the other (a replacement while pending, or a
/// reorganisation). The scanner reads what is mined; an answer this old is
/// read again, so the two disagree for no longer than this.
const FOUND_TTL: Duration = Duration::from_secs(300);
/// The most answers remembered, and the most bytes they hold between them
/// ([`held_bytes`]): a payload is at most 360 kB, but a reveal made of empty
/// pushes has megabytes of framing around no payload at all.
const LOOKUP_CACHE_ENTRIES: usize = 512;
const LOOKUP_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// The memory a remembered answer keeps allocated: its payload, its framing
/// parts (one per data push of a reveal, however short the push), and the
/// framing and witness hex strings. An absence holds none.
fn held_bytes(answer: &Option<Carried>) -> usize {
    let Some(carried) = answer else {
        return 0;
    };
    let strings: usize = carried
        .framing
        .iter()
        .map(|part| match part {
            FramingPart::AnnexPrefix { hex }
            | FramingPart::AnnexTag { hex }
            | FramingPart::Signature { hex }
            | FramingPart::Key { hex }
            | FramingPart::EnvelopeTag { hex }
            | FramingPart::ControlBlock { hex } => hex.capacity(),
            FramingPart::Op { .. } | FramingPart::Data { .. } => 0,
        })
        .sum();
    carried.payload.capacity()
        + carried
            .witness
            .as_ref()
            .map_or(0, |w| w.witness_hex.capacity())
        + carried.framing.capacity() * std::mem::size_of::<FramingPart>()
        + strings
}

/// What `/bundle/{txid}` may cost the DA backend. Anyone can ask for any
/// 64-hex string with the marker, and each miss is one request on the client
/// the scanner reads the chain with, so answers are remembered (a
/// transaction's publication for [`FOUND_TTL`], an absence for [`ABSENT_TTL`])
/// and lookups that reach the backend are rationed for all callers together.
/// What is remembered is bounded by count and by the bytes it holds.
#[derive(Debug)]
struct ChainLookups {
    answers: HashMap<Txid, (Instant, Option<Carried>)>,
    /// Insertion order, the oldest first: what eviction drops.
    order: VecDeque<Txid>,
    /// [`held_bytes`] of every remembered answer, summed.
    bytes: usize,
    tokens: u32,
    refilled: Instant,
}

impl ChainLookups {
    fn new(now: Instant) -> Self {
        Self {
            answers: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            tokens: LOOKUP_BURST,
            refilled: now,
        }
    }

    /// The remembered answer for `txid`, if one still stands.
    fn known(&self, txid: &Txid, now: Instant) -> Option<Option<Carried>> {
        let (at, answer) = self.answers.get(txid)?;
        let ttl = if answer.is_some() {
            FOUND_TTL
        } else {
            ABSENT_TTL
        };
        (now.duration_since(*at) < ttl).then(|| answer.clone())
    }

    /// Take one backend lookup from the budget, if any is left.
    fn spend(&mut self, now: Instant) -> bool {
        let back = (now.duration_since(self.refilled).as_millis() / LOOKUP_REFILL.as_millis())
            .min(u128::from(LOOKUP_BURST)) as u32;
        if back > 0 {
            self.tokens = (self.tokens + back).min(LOOKUP_BURST);
            self.refilled = if self.tokens == LOOKUP_BURST {
                now
            } else {
                self.refilled + LOOKUP_REFILL * back
            };
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }

    fn remember(&mut self, txid: Txid, answer: Option<Carried>, now: Instant) {
        let size = held_bytes(&answer);
        // An answer the bound cannot hold is not kept, and must not push
        // every other answer out on its way through; what was remembered
        // for the txid before no longer stands either.
        if size > LOOKUP_CACHE_BYTES {
            if let Some((_, old)) = self.answers.remove(&txid) {
                self.bytes -= held_bytes(&old);
                self.order.retain(|held| *held != txid);
            }
            return;
        }
        self.bytes += size;
        match self.answers.insert(txid, (now, answer)) {
            Some((_, old)) => self.bytes -= held_bytes(&old),
            None => self.order.push_back(txid),
        }
        while self.order.len() > LOOKUP_CACHE_ENTRIES || self.bytes > LOOKUP_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old)) = self.answers.remove(&oldest) {
                self.bytes -= held_bytes(&old);
            }
        }
    }
}

/// Answer for `txid` from what `lookups` remembers, else through `fetch`
/// when the budget allows, remembering what it finds. A failed fetch is not
/// remembered, and still costs its lookup.
async fn rationed<F>(
    lookups: &Mutex<ChainLookups>,
    txid: Txid,
    fetch: F,
) -> Result<Option<Carried>, BundleError>
where
    F: Future<Output = Result<Option<Carried>, String>>,
{
    {
        let mut lookups = lookups.lock().unwrap();
        let now = Instant::now();
        if let Some(answer) = lookups.known(&txid, now) {
            return Ok(answer);
        }
        if !lookups.spend(now) {
            return Err(BundleError::Busy);
        }
    }
    let answer = fetch.await.map_err(BundleError::Backend)?;
    lookups
        .lock()
        .unwrap()
        .remember(txid, answer.clone(), Instant::now());
    Ok(answer)
}

/// The publication in a memory-DA block, by the id the scan gives it: the
/// memory DA has no transactions, so the publication index names a
/// publication by the height of the block that carried it, and that is what
/// a client holds as its `txid`. Read from the in-memory chain and shown as
/// an annex, the carrier the framing constants below describe. `None` for
/// anything but a height in canonical decimal, a height above the tip, and a
/// block that does not carry exactly one payload: the node's own publisher
/// mines one per block, and with several the id does not say which.
pub fn bundles_from_memory(da: MemoryDa) -> BundleSource {
    Arc::new(move |id| {
        let da = da.clone();
        Box::pin(async move {
            let Some(height) = id.parse::<u32>().ok().filter(|h| h.to_string() == id) else {
                return Ok(None);
            };
            let Some(Ok([payload])) = da.payloads(height).map(<[Vec<u8>; 1]>::try_from) else {
                return Ok(None);
            };
            Ok(Some(Carried {
                carrier: Carrier::Annex,
                witness: None,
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
/// `da_publish` is. A txid without the marker is answered without a lookup;
/// the rest go through [`ChainLookups`]. A transaction `index` holds is
/// looked for in the blocks it was scanned in, which a node without a
/// transaction index needs to find it once confirmed (see
/// [`AnnexDa::carried`]).
pub fn bundles_from_chain(da: &'static AnnexDa, index: PublicationIndex) -> BundleSource {
    let lookups = Arc::new(Mutex::new(ChainLookups::new(Instant::now())));
    Arc::new(move |txid| {
        let (lookups, index) = (lookups.clone(), index.clone());
        Box::pin(async move {
            let Ok(txid) = txid.parse::<Txid>() else {
                return Ok(None);
            };
            if !da.has_marker(&txid) {
                return Ok(None);
            }
            let fetch = async {
                let held = reading(move || index.carrier_blocks(&txid.to_string())).await;
                // The index keeps a block hash's bytes as the scan gave them,
                // in internal order.
                let blocks: Vec<BlockHash> = (held.iter())
                    .filter_map(|hash| <[u8; 32]>::from_hex(hash).ok())
                    .map(BlockHash::from_byte_array)
                    .collect();
                da.carried(txid, &blocks).await.map_err(|e| e.to_string())
            };
            rationed(&lookups, txid, fetch).await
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

/// A page of the validator's blocks, newest first, with how many there are,
/// and, for a count-only read (`limit` 0, as `/status` makes), where they
/// all stand, read under the same lock.
#[derive(Debug, Clone, Default)]
pub struct L2Listing {
    pub count: u64,
    pub blocks: Vec<L2Entry>,
    pub publication: Option<Summary>,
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
                // Only `/status` wants the summary; a page or one block's
                // lookup does not pay for it.
                publication: (limit == 0)
                    .then(|| publisher.publication_summary())
                    .flatten(),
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
    publication: Option<PublicationView>,
}

/// `/status`'s `publication`: see the module documentation.
#[derive(Debug, Serialize, PartialEq, Eq)]
struct PublicationView {
    newest: u64,
    open: u64,
    oldest_open: Option<OpenBlock>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct OpenBlock {
    ordinal: u64,
    state: L2State,
}

impl From<Summary> for PublicationView {
    fn from(summary: Summary) -> Self {
        Self {
            newest: summary.newest,
            open: summary.open,
            oldest_open: summary.oldest_open.map(|(ordinal, sequenced)| OpenBlock {
                ordinal,
                state: if sequenced {
                    L2State::Sequenced
                } else {
                    L2State::Posted
                },
            }),
        }
    }
}

async fn status(State(state): State<ExplorerState>) -> impl IntoResponse {
    let (shielded_blocks, sequencing, publication) = match &state.l2 {
        Some(l2) => {
            let listing = l2(None, 0).await;
            let publication = listing.publication.map(PublicationView::from);
            (listing.count, Sequencing::Validator, publication)
        }
        None => {
            let (index, sequencing) = (state.index.clone(), state.sequencing);
            let count = reading(move || match sequencing {
                Sequencing::Validator => index.l2_block_count(),
                _ => index.landed_blocks(),
            })
            .await;
            (count as u64, sequencing, None)
        }
    };
    Json(StatusResponse {
        marker: state.marker.clone(),
        scanned_height: (state.scanned)().await,
        shielded_blocks,
        publisher: state.pending.is_some(),
        sequencing,
        publication,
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
        if limit == 0 {
            // An empty page; a count-only read would also compute the
            // publication summary, which only `/status` wants.
            return Json(Vec::<L2BlockView>::new()).into_response();
        }
        let scanned = (state.scanned)().await;
        let listing = l2(q.before.map(|before| before as u64), limit).await;
        let index = state.index.clone();
        let views = reading(move || {
            listing
                .blocks
                .into_iter()
                .map(|entry| l2_block_view(&index, scanned, entry))
                .collect::<Vec<_>>()
        })
        .await;
        return Json(views).into_response();
    }
    if state.sequencing == Sequencing::Validator {
        let scanned = (state.scanned)().await;
        let index = state.index.clone();
        let recent = reading(move || index.recent_l2(q.before.map(|n| n as u64), limit)).await;
        return Json(
            recent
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
    let index = state.index.clone();
    let recent = reading(move || index.recent_numbered(q.before, limit)).await;
    Json(
        recent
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
/// payload read from the memory DA.
const ANNEX_PREFIX: &str = "50";
const ANNEX_DATA_TAG: &str = "00";

#[derive(Serialize)]
struct SigilView {
    nullifier: String,
    commitment: String,
    /// The leaf count of the root the sigil was made against, as its wire
    /// bytes (8, little-endian): its group's in a bundle, its own field in
    /// a batch's block.
    anchor: String,
    signature: String,
}

impl From<&Sigil> for SigilView {
    fn from(s: &Sigil) -> Self {
        Self {
            nullifier: s.nullifier().to_string(),
            commitment: hex::encode(s.msg.0),
            anchor: hex::encode(s.anchor.to_le_bytes()),
            signature: hex::encode(s.sig.0.serialize()),
        }
    }
}

#[derive(Serialize)]
struct GroupView {
    anchor: String,
    count: usize,
    sigils: Vec<CompactSigilView>,
}

#[derive(Serialize)]
struct CompactSigilView {
    nullifier: String,
    pubkey: String,
    commitment: String,
    anchor: String,
    nonce: String,
    tag: String,
}

#[derive(Serialize)]
struct BundleView {
    verification: &'static str,
    kind: &'static str,
    carrier: Carrier,
    #[serde(flatten)]
    witness: Option<WitnessElement>,
    framing: Vec<FramingPart>,
    publisher: String,
    signature: String,
    response: String,
    groups: Vec<GroupView>,
    bytes: usize,
}

/// A sequenced block, with the root the validator's signature is over.
/// No publisher field: the validator is the publisher.
#[derive(Serialize)]
struct BlockView {
    ordinal: u64,
    count: usize,
    sigils: Vec<SigilView>,
    root: String,
    signature: String,
}

impl From<&L2Block> for BlockView {
    fn from(block: &L2Block) -> Self {
        Self {
            ordinal: block.ordinal,
            count: block.sigils.len(),
            sigils: block.sigils.iter().map(SigilView::from).collect(),
            root: hex::encode(block.root.0),
            signature: hex::encode(block.signature.to_bytes()),
        }
    }
}

/// One block inside a batch, laid out as it is encoded there: its body
/// (its anchor groups, no response: the batch holds the one aggregate), the
/// root after the block, and the validator's signature over the block.
#[derive(Serialize)]
struct CarriedBlockView {
    ordinal: u64,
    groups: Vec<GroupView>,
    root: String,
    signature: String,
}

impl From<&CarriedBlock> for CarriedBlockView {
    fn from(block: &CarriedBlock) -> Self {
        Self {
            ordinal: block.ordinal,
            groups: group_views(&block.sigils),
            root: hex::encode(block.root.0),
            signature: hex::encode(block.signature.to_bytes()),
        }
    }
}

fn group_views(sigils: &[PublishedSigil]) -> Vec<GroupView> {
    anchor_groups(sigils)
        .map(|group| GroupView {
            anchor: hex::encode(group[0].anchor.to_le_bytes()),
            count: group.len(),
            sigils: group
                .iter()
                .map(|s| CompactSigilView {
                    nullifier: s.nullifier().to_string(),
                    pubkey: hex::encode(s.pubkey.to_bytes()),
                    commitment: hex::encode(s.msg.0),
                    anchor: hex::encode(s.anchor.to_le_bytes()),
                    nonce: hex::encode(s.nonce),
                    tag: hex::encode(s.t),
                })
                .collect(),
        })
        .collect()
}

#[derive(Serialize)]
struct BatchView {
    verification: &'static str,
    kind: &'static str,
    carrier: Carrier,
    #[serde(flatten)]
    witness: Option<WitnessElement>,
    framing: Vec<FramingPart>,
    count: usize,
    /// The batch's BIP 458 aggregate response over all its sigils.
    response: String,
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
        Err(BundleError::Busy) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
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
            witness: carried.witness,
            framing: carried.framing,
            publisher: hex::encode(bundle.publisher.to_bytes()),
            signature: hex::encode(bundle.sig.0.serialize()),
            response: hex::encode(bundle.response),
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
            witness: carried.witness,
            framing: carried.framing,
            count: batch.blocks.len(),
            response: hex::encode(batch.response),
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
        L2State::L1Confirmed => {
            let (index, root) = (state.index.clone(), entry.block.root);
            reading(move || index.publications_at(&root))
                .await
                .map(|landed| landed.txids)
                .unwrap_or(entry.txids)
        }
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
        Some(pending) => {
            let mut pending = pending().await;
            pending.locate_expired(&state.index);
            Json(pending)
        }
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

    fn txid(i: u8) -> Txid {
        use ::bitcoin::hashes::Hash;
        Txid::from_byte_array([i; 32])
    }

    fn carried(len: usize) -> Carried {
        Carried {
            carrier: Carrier::Annex,
            witness: None,
            framing: Vec::new(),
            payload: vec![0; len],
            bytes: len + 2,
        }
    }

    /// Backend lookups are rationed for all callers together: a burst, then
    /// one more per refill interval.
    #[test]
    fn chain_lookups_are_budgeted() {
        let start = Instant::now();
        let mut lookups = ChainLookups::new(start);
        for _ in 0..LOOKUP_BURST {
            assert!(lookups.spend(start));
        }
        assert!(!lookups.spend(start), "the burst is spent");
        assert!(!lookups.spend(start + LOOKUP_REFILL / 2));
        assert!(lookups.spend(start + LOOKUP_REFILL));
        assert!(!lookups.spend(start + LOOKUP_REFILL));
        // The half interval left over when a token comes back is not lost.
        assert!(lookups.spend(start + LOOKUP_REFILL * 5 / 2));
        assert!(!lookups.spend(start + LOOKUP_REFILL * 5 / 2));
        assert!(lookups.spend(start + LOOKUP_REFILL * 3));
        assert!(!lookups.spend(start + LOOKUP_REFILL * 3));
        // An idle node has the burst again, never more.
        let later = start + LOOKUP_REFILL * 1000;
        for _ in 0..LOOKUP_BURST {
            assert!(lookups.spend(later));
        }
        assert!(!lookups.spend(later));
    }

    /// A publication is remembered for a while and an absence for a shorter
    /// one, and the cache stays within its entry and byte bounds. Neither is
    /// kept for good: a txid does not fix the witness the publication is in.
    #[test]
    fn chain_answers_are_remembered_within_bounds() {
        let start = Instant::now();
        let mut lookups = ChainLookups::new(start);
        assert_eq!(lookups.known(&txid(1), start), None);
        lookups.remember(txid(1), None, start);
        lookups.remember(txid(2), Some(carried(10)), start);
        let soon = start + ABSENT_TTL - Duration::from_millis(1);
        assert_eq!(lookups.known(&txid(1), soon), Some(None));
        assert_eq!(lookups.known(&txid(1), start + ABSENT_TTL), None);
        let late = start + FOUND_TTL - Duration::from_millis(1);
        assert_eq!(lookups.known(&txid(2), late), Some(Some(carried(10))));
        assert_eq!(lookups.known(&txid(2), start + FOUND_TTL), None);
        // Read again, the backend holds the same txid with another witness:
        // that publication replaces the old one, in place.
        lookups.remember(txid(2), Some(carried(4)), start + FOUND_TTL);
        assert_eq!(
            lookups.known(&txid(2), start + FOUND_TTL),
            Some(Some(carried(4)))
        );
        // A later answer replaces an absence in place.
        lookups.remember(txid(1), Some(carried(7)), start + ABSENT_TTL);
        assert_eq!((lookups.order.len(), lookups.bytes), (2, 11));

        // Full-size payloads: the oldest answers go once the bytes are over.
        let full = crate::publisher::MAX_BATCH_BYTES;
        for i in 10..40 {
            lookups.remember(txid(i), Some(carried(full)), start);
        }
        assert!(lookups.bytes <= LOOKUP_CACHE_BYTES);
        assert_eq!(lookups.bytes, lookups.order.len() * full);
        assert_eq!(lookups.answers.len(), lookups.order.len());
        assert_eq!(lookups.known(&txid(2), start), None, "evicted");
        assert!(lookups.known(&txid(39), start).is_some());

        // Absences are small, so they are bounded by count.
        let mut lookups = ChainLookups::new(start);
        for i in 0..(LOOKUP_CACHE_ENTRIES as u32 + 50) {
            use ::bitcoin::hashes::Hash;
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            lookups.remember(Txid::from_byte_array(bytes), None, start);
        }
        assert_eq!(lookups.answers.len(), LOOKUP_CACHE_ENTRIES);
    }

    /// A reveal whose leaf script is all empty pushes carries no payload
    /// bytes and one framing part per push: the framing is what a remembered
    /// answer holds, so it counts against the byte bound, and an answer
    /// larger than the whole bound is not remembered at all.
    #[test]
    fn remembered_framing_counts_against_the_cache_bound() {
        let start = Instant::now();
        // A standard-size reveal: about 400 000 one-byte empty pushes.
        let empty_pushes = |pushes: usize| Carried {
            carrier: Carrier::Witness,
            witness: None,
            framing: vec![
                FramingPart::Data {
                    bytes: 0,
                    offset: 0
                };
                pushes
            ],
            payload: Vec::new(),
            bytes: pushes,
        };
        let held = |carried: &Carried| {
            carried.framing.len() * std::mem::size_of::<FramingPart>() + carried.payload.len()
        };
        let reveal = empty_pushes(100_000);
        assert!(held(&reveal) > 2 * 1024 * 1024, "megabytes of framing");

        let mut lookups = ChainLookups::new(start);
        for i in 0..40 {
            lookups.remember(txid(i), Some(reveal.clone()), start);
        }
        assert!(lookups.bytes >= held(&reveal), "the framing is counted");
        assert!(lookups.bytes <= LOOKUP_CACHE_BYTES);
        let kept: usize = lookups
            .answers
            .values()
            .filter_map(|(_, answer)| answer.as_ref().map(held))
            .sum();
        assert!(
            kept <= LOOKUP_CACHE_BYTES,
            "what is held is within the bound"
        );
        assert!(lookups.answers.len() < 40, "older answers were evicted");

        // Framing strings count too.
        let mut lookups = ChainLookups::new(start);
        let mut with_hex = carried(0);
        with_hex.framing = vec![FramingPart::ControlBlock {
            hex: "ab".repeat(500),
        }];
        with_hex.witness = Some(WitnessElement {
            witness_index: 1,
            witness_hex: "ff".repeat(4000),
        });
        lookups.remember(txid(1), Some(with_hex), start);
        assert!(lookups.bytes >= 9000);

        // A non-standard reveal can be larger than the whole bound: it is
        // served, not kept, and evicts nothing.
        let oversized = empty_pushes(LOOKUP_CACHE_BYTES / std::mem::size_of::<FramingPart>() + 1);
        let before = lookups.bytes;
        lookups.remember(txid(2), Some(oversized), start);
        assert_eq!(lookups.known(&txid(2), start), None);
        assert!(lookups.known(&txid(1), start).is_some());
        assert_eq!((lookups.bytes, lookups.order.len()), (before, 1));
    }

    /// Asking for the same transaction again, present or absent, does not
    /// reach the backend again; new txids stop reaching it once the budget
    /// is spent, and a failed read is neither remembered nor free.
    #[tokio::test]
    async fn repeated_and_excess_bundle_lookups_do_not_reach_the_backend() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let lookups = Mutex::new(ChainLookups::new(Instant::now()));
        let fetched = AtomicUsize::new(0);
        let fetch = |answer: Result<Option<Carried>, String>| {
            let fetched = &fetched;
            async move {
                fetched.fetch_add(1, Ordering::SeqCst);
                answer
            }
        };
        for _ in 0..3 {
            let found = rationed(&lookups, txid(1), fetch(Ok(Some(carried(3))))).await;
            assert_eq!(found, Ok(Some(carried(3))));
            let absent = rationed(&lookups, txid(2), fetch(Ok(None))).await;
            assert_eq!(absent, Ok(None));
        }
        assert_eq!(fetched.load(Ordering::SeqCst), 2);

        let failed = rationed(&lookups, txid(3), fetch(Err("down".into()))).await;
        assert_eq!(failed, Err(BundleError::Backend("down".into())));
        let retried = rationed(&lookups, txid(3), fetch(Ok(None))).await;
        assert_eq!(retried, Ok(None));
        assert_eq!(fetched.load(Ordering::SeqCst), 4);

        // Distinct txids: the rest of the burst, then refusals that fetch
        // nothing, while remembered answers are still served.
        let mut busy = 0;
        for i in 10..(10 + LOOKUP_BURST as u8) {
            match rationed(&lookups, txid(i), fetch(Ok(None))).await {
                Ok(None) => {}
                Err(BundleError::Busy) => busy += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(busy, 4, "four lookups of the burst were already spent");
        assert_eq!(fetched.load(Ordering::SeqCst), LOOKUP_BURST as usize);
        assert_eq!(
            rationed(&lookups, txid(1), fetch(Ok(None))).await,
            Ok(Some(carried(3)))
        );
    }

    /// A spent lookup budget is `429`, apart from a backend failure's `502`.
    #[tokio::test]
    async fn a_spent_lookup_budget_answers_429() {
        let state = |answer: Result<Option<Carried>, BundleError>| ExplorerState {
            index: PublicationIndex::default(),
            marker: String::new(),
            sequencing: Sequencing::L1,
            scanned: Arc::new(|| Box::pin(async { None })),
            pending: None,
            bundles: Some(Arc::new(move |_| {
                let answer = answer.clone();
                Box::pin(async move { answer })
            })),
            l2: None,
        };
        let status = |answer| async {
            bundle(State(state(answer)), Path("00".repeat(32)))
                .await
                .status()
        };
        assert_eq!(
            status(Err(BundleError::Busy)).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status(Err(BundleError::Backend("down".into()))).await,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(status(Ok(None)).await, StatusCode::NOT_FOUND);
    }

    /// On the memory DA the index names a publication by its block's
    /// height, and `/bundle/{that}` serves it: the route used to read the id
    /// as a memory handle, which no string is, and never answered.
    #[tokio::test]
    async fn the_memory_da_serves_a_bundle_by_the_id_the_index_gives_it() {
        use crate::da::ScannedBlock;
        use crate::da::{NullifierDa, NullifierScanner};
        let da = MemoryDa::default();
        let mut publisher = Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 8,
                max_queue: 100,
                uniqueness_window: 200,
                max_anchor_age: MAX_ANCHOR_AGE,
            },
            test_publisher(),
        );
        da.mine(vec![]);
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        da.mine(vec![vec![1], vec![2]]);

        // The id a scan, and so the index and `/blocks`, gives the bundle.
        let mut scanner = da.scanner(1);
        let scanned = scanner.next_block().await.unwrap().publications();
        let [(id, payload)] = scanned.as_slice() else {
            panic!("one publication, got {scanned:?}");
        };
        assert_eq!(id, "1");

        let state = ExplorerState {
            index: PublicationIndex::default(),
            marker: String::new(),
            sequencing: Sequencing::L1,
            scanned: Arc::new(|| Box::pin(async { None })),
            pending: None,
            bundles: Some(bundles_from_memory(da.clone())),
            l2: None,
        };
        let response = bundle(State(state.clone()), Path(id.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 100_000)
            .await
            .unwrap();
        let view: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(view["kind"], "bundle");
        assert_eq!(view["carrier"], "annex");
        assert!(view.get("witness_hex").is_none());
        assert!(view.get("witness_index").is_none());
        assert_eq!(view["bytes"], payload.len() + 2);
        assert_eq!(
            view["groups"][0]["sigils"][0]["nullifier"],
            sigil(1).nullifier().to_string()
        );

        // No publication, two payloads under one id, no such block, and ids
        // that are not a height as the index writes it.
        for absent in ["0", "2", "3", "01", "+1", "1 ", "", &"11".repeat(32)] {
            let response = bundle(State(state.clone()), Path(absent.to_string())).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{absent:?}");
        }
    }

    /// `/pending` says which of the sigils in a listed bundle have expired
    /// and where a replacement of one landed, so a reader neither counts
    /// them as pending nor has to ask about one by name. The replacement is
    /// told by ledger ordinal, not DA height: one rescanned at a height no
    /// greater than the expired anchor's block is found, and still found
    /// once it has left the uniqueness window, while an earlier use of the
    /// key, even carried again later, is not a replacement. A queued sigil
    /// that expires is dropped, not listed.
    #[tokio::test]
    async fn pending_names_expired_sigils_and_locates_their_replacements() {
        use crate::publications::PublishedBlock;
        use glass_core::testing::{bundle, sigil_anchored};
        let da = MemoryDa::default();
        let mut publisher = Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 8,
                max_queue: 8,
                uniqueness_window: 4,
                max_anchor_age: 4,
            },
            test_publisher(),
        );
        let root = |publisher: &Publisher<MemoryDa>| publisher.validator().lock().unwrap().tip();
        let index = PublicationIndex::default();
        let record = |publisher: &Publisher<MemoryDa>, height: u32, payload: &[u8]| {
            for block in PublishedBlock::scanned(
                height,
                [height as u8; 32],
                [(format!("tx{height}"), payload)],
                &*publisher.validator().lock().unwrap(),
            ) {
                index.record(block).unwrap();
            }
        };
        // The second key is used once, long before: four blocks later the
        // window lets it be used again.
        let earlier = bundle(&[sigil(2)]);
        assert_eq!(publisher.ingest_block(1, [earlier.clone()]).accepted, 1);
        record(&publisher, 1, &earlier);
        for height in 2..=5 {
            let filler = sigil_anchored(1_000 + height, root(&publisher));
            publisher.ingest_block(height as u32, [bundle(&[filler])]);
            // A later copy of that publication, at a DA height above the
            // expired sigils' anchor block.
            if height == 2 {
                record(&publisher, 7, &earlier);
            }
        }
        // Two sigils go out in a bundle that never lands, and one waits.
        publisher
            .submit(sigil_anchored(1, root(&publisher)))
            .unwrap();
        publisher
            .submit(sigil_anchored(2, root(&publisher)))
            .unwrap();
        publisher.flush().await.unwrap();
        publisher
            .submit(sigil_anchored(3, root(&publisher)))
            .unwrap();
        for height in 6..=9 {
            let filler = sigil_anchored(1_000 + height, root(&publisher));
            publisher.ingest_block(height as u32, [bundle(&[filler])]);
        }
        // The replacement of the first lands, rescanned after a DA
        // reorganisation at the height of the expired sigils' anchor block.
        let payload = bundle(&[sigil_anchored(1, root(&publisher))]);
        assert_eq!(publisher.ingest_block(5, [payload.clone()]).accepted, 1);
        record(&publisher, 5, &payload);
        // It is still found after it leaves the uniqueness window, and the
        // pruned ledger no longer holds its block.
        for height in 11..=16 {
            let filler = sigil_anchored(1_000 + height, root(&publisher));
            publisher.ingest_block(height as u32, [bundle(&[filler])]);
        }
        assert!(
            !publisher
                .validator()
                .lock()
                .unwrap()
                .window()
                .is_spent(&sigil(1).nullifier())
        );

        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        let read_pending = pending_from(publisher.clone());
        let mut pending = read_pending().await;
        pending.locate_expired(&index);

        let hex = |i| sigil(i).nullifier().to_string();
        assert!(pending.queued.is_empty(), "dropped as it expired");
        assert_eq!(pending.queued_count, 0);
        let carrier = pending.in_flight.unwrap();
        assert_eq!(carrier.nullifiers.len(), 2);
        assert_eq!(carrier.expired, carrier.nullifiers);
        assert_eq!(pending.landed.len(), 1);
        assert_eq!(pending.landed[&hex(1)].txid, "tx5");
        assert_eq!(pending.landed[&hex(1)].height, 5);
        assert_eq!(
            index.publication(&sigil(2).nullifier().0).unwrap().txid,
            "tx7"
        );
        assert!(!pending.landed.contains_key(&hex(2)), "an earlier use");

        // Remove the replacement's only carrier. Its ledger block still
        // exists, even if a later spend under the same key gets a carrier.
        index.rewind_after(4).unwrap();
        {
            let mut publisher = publisher.lock().await;
            publisher.reorganised(4);
            let reuse = bundle(&[sigil_anchored(1, root(&publisher))]);
            assert_eq!(publisher.ingest_block(6, [&reuse]).accepted, 1);
            record(&publisher, 6, &reuse);
        }
        let mut pending = read_pending().await;
        pending.locate_expired(&index);
        assert_eq!(
            index.publication(&sigil(1).nullifier().0).unwrap().txid,
            "tx6"
        );
        assert!(!pending.landed.contains_key(&hex(1)));
    }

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
        assert_eq!(pending.in_flight_count, 0);
    }

    /// `/pending` lists the oldest `MAX_PENDING_BUNDLES` unconfirmed L1
    /// bundles and counts them all.
    #[tokio::test]
    async fn pending_caps_the_bundles_it_lists_and_counts_them_all() {
        use crate::da::memory::MemoryDa;
        use crate::publisher::{Publisher, PublisherConfig};
        use glass_core::parameters::MAX_ANCHOR_AGE;
        use glass_core::testing::{sigil, test_publisher};

        let mut publisher = Publisher::new(
            MemoryDa::default(),
            PublisherConfig {
                max_bundle_size: 1,
                max_queue: 10_000,
                uniqueness_window: 200,
                max_anchor_age: MAX_ANCHOR_AGE,
            },
            test_publisher(),
        );
        let total = MAX_PENDING_BUNDLES + 3;
        for i in 0..total {
            publisher.submit(sigil(i as u128)).unwrap();
        }
        assert_eq!(publisher.flush().await.unwrap().len(), total);

        let pending = pending_from(Arc::new(tokio::sync::Mutex::new(publisher)))().await;

        assert_eq!(
            pending.in_flight.unwrap().nullifiers,
            [sigil(0).nullifier().to_string()],
            "oldest first"
        );
        assert_eq!(pending.additional_in_flight.len(), MAX_PENDING_BUNDLES - 1);
        assert_eq!(pending.in_flight_count, total);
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
        assert!(value["publication"].is_null(), "no publisher, no summary");
    }

    /// An empty page of the validator's blocks does not read the publisher:
    /// only `/status` makes the count-only read that computes the summary.
    #[tokio::test]
    async fn empty_validator_page_does_not_read_the_publisher() {
        let state = ExplorerState {
            index: PublicationIndex::default(),
            marker: String::new(),
            sequencing: Sequencing::Validator,
            scanned: Arc::new(|| Box::pin(async { Some(10) })),
            pending: None,
            bundles: None,
            l2: Some(Arc::new(|_, _| {
                Box::pin(async { panic!("an empty page reads no listing") })
            })),
        };
        let query = BlocksQuery {
            before: None,
            limit: Some(0),
        };
        let response = blocks(State(state), Query(query)).await.into_response();
        let bytes = axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"[]");
    }

    /// On the validator's node `/status` carries the publication summary
    /// read with the count.
    #[tokio::test]
    async fn validator_status_reports_where_its_blocks_stand() {
        for (summary, expected) in [
            (
                Summary {
                    newest: 9,
                    open: 3,
                    oldest_open: Some((4, false)),
                },
                serde_json::json!({
                    "newest": 9,
                    "open": 3,
                    "oldest_open": { "ordinal": 4, "state": "posted" }
                }),
            ),
            (
                Summary {
                    newest: 9,
                    open: 1,
                    oldest_open: Some((9, true)),
                },
                serde_json::json!({
                    "newest": 9,
                    "open": 1,
                    "oldest_open": { "ordinal": 9, "state": "sequenced" }
                }),
            ),
            (
                Summary {
                    newest: 0,
                    open: 0,
                    oldest_open: None,
                },
                serde_json::json!({ "newest": 0, "open": 0, "oldest_open": null }),
            ),
        ] {
            let state = ExplorerState {
                index: PublicationIndex::default(),
                marker: String::new(),
                sequencing: Sequencing::Validator,
                scanned: Arc::new(|| Box::pin(async { Some(10) })),
                pending: None,
                bundles: None,
                l2: Some(Arc::new(move |_, _| {
                    Box::pin(async move {
                        L2Listing {
                            count: summary.newest,
                            blocks: Vec::new(),
                            publication: Some(summary),
                        }
                    })
                })),
            };
            let response = status(State(state)).await.into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["shielded_blocks"], summary.newest);
            assert_eq!(value["publication"], expected);
        }
    }
    #[tokio::test]
    async fn follower_pages_keep_ordinals_after_relanding_and_bound_large_pages() {
        use crate::publications::PublishedBlock;
        use glass_core::ledger::{Ledger, LedgerConfig, Pruned, batch::Batch};
        use glass_core::parameters::Consensus;
        use glass_core::testing::{sigil_anchored, test_validator};
        let cfg = LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        };
        let mut ledger = Ledger::<Pruned>::new(cfg);
        let first = ledger
            .sequence_block(&[sigil(1)], &test_validator())
            .unwrap()
            .unwrap();
        let second = ledger
            .sequence_block(&[sigil_anchored(2, ledger.tip())], &test_validator())
            .unwrap()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("glass-follower-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        for (height, block) in [(1, &first), (2, &second), (3, &first)] {
            let bytes = Batch::encode_blocks(std::slice::from_ref(block), &ledger);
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
        assert_eq!(
            rows[1]["height"], 1,
            "a copy of the batch at height 3 does not move the block"
        );
        assert_eq!(rows[1]["confirmations"], 3);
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
            "the rewind orphans the copy, not the canonical carrier"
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
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        });
        let mut block = ledger
            .sequence_block(&[sigil(1)], &test_validator())
            .unwrap()
            .unwrap();
        // A genuine signature over another block's root: the route does not
        // check it.
        block.signature = ledger
            .sequence_block(&[sigil(2)], &test_validator())
            .unwrap()
            .unwrap()
            .signature;
        let payload = Batch::encode_blocks(&[block], &ledger);
        let raw_bundle = glass_core::claim::sigil::encode_bundle(
            &test_publisher().sign(vec![sigil(1)], &ledger),
        );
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
                            bytes: 2 + payload.len(),
                            witness: Some(WitnessElement {
                                witness_index: 1,
                                witness_hex: format!("5000{}", hex::encode(&payload)),
                            }),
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
            assert_eq!(value["witness_index"], 1);
            let groups = if kind == Some("batch") {
                &value["blocks"][0]["groups"]
            } else {
                &value["groups"]
            };
            let sigil = &groups[0]["sigils"][0];
            let entry: String = ["pubkey", "commitment", "nonce", "tag"]
                .iter()
                .map(|field| sigil[*field].as_str().unwrap())
                .collect();
            assert_eq!(entry.len(), 2 * 112);
            assert!(value["witness_hex"].as_str().unwrap().contains(&entry));
            assert!(value.get("state").is_none());
            // The aggregate is the bundle's under L1 sequencing and the
            // batch's under validator sequencing, never a carried block's.
            assert_eq!(value["response"].as_str().map(str::len), Some(64));
            if kind == Some("batch") {
                assert!(value["blocks"][0].get("response").is_none());
                // The validator's signature is the only one over a block.
                assert!(value["blocks"][0]["signature"].is_string());
                assert!(value["blocks"][0].get("publisher").is_none());
                assert!(value["blocks"][0].get("bundle_signature").is_none());
            }
        }
    }
}
