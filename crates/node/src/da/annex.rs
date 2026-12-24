//! Taproot-[annex] data-availability backend.
//!
//! Serves any Bitcoin backend selected by [`BitcoinNetwork`] — hosted Mutinynet
//! esplora, a bitcoind over JSON-RPC, local regtest, or a mainnet bitcoind —
//! so it is named for the annex framing it uses, not for Mutinynet
//! specifically. On mainnet only [`Carrier::Witness`] relays, and the node
//! refuses the annex there.
//!
//! [`BitcoinNetwork`]: super::network::BitcoinNetwork
//!
//! A publication is a single key-path spend whose input-0 annex carries the
//! payload, framed as:
//!
//! ```text
//! 0x50                annex prefix (BIP-341)
//! 0x00                non-consensus application tag
//! data                payload
//! ```
//!
//! The tx `nSequence` is mined so its txid starts with a marker prefix. That
//! prefix is how a scanner recognizes our publications — and how the protocol
//! is versioned: a breaking change picks a new marker prefix, so the annex
//! itself carries no magic or version.
//!
//! A non-empty annex is non-standard in Bitcoin Core; Mutinynet's node runs
//! `-acceptnonstdtxn`, so `https://mutinynet.com/api` relays these out of the
//! box. Where an annex does not relay, [`Carrier::Witness`] publishes in a
//! commit-reveal pair instead (see [`envelope`]): a commit paying to the
//! envelope's Taproot output, and a reveal spending it by script path whose
//! input-0 witness carries the payload. The reveal is what is mined to the
//! marker and what the handle names. The scanner reads either carrier,
//! whichever this node publishes in, and yields the same payload bytes; the
//! module and its types keep the annex's name.
//!
//! [annex]: https://github.com/bitcoin/bips/blob/master/bip-0341.mediawiki
//! [`envelope`]: super::envelope

use super::envelope;
use super::fees::{self, FeePolicy, FeeRate, MempoolFees, Package};
use super::network::{BitcoinNetwork, Spend};
use super::{FeeScope, NullifierDa, NullifierScanner, ScannedBlock};
use ::bitcoin::{
    Address, Amount, BlockHash, OutPoint, Script, ScriptBuf, Sequence, TapLeafHash, TapSighashType,
    Transaction, TxIn, TxOut, Txid, Weight, Witness,
    absolute::LockTime,
    hashes::{Hash, sha256},
    key::TapTweak,
    locktime::absolute::Height,
    secp256k1::{self, SECP256K1, SecretKey, XOnlyPublicKey},
    sighash::{Annex, Prevouts, SighashCache},
    taproot::{ControlBlock, LeafVersion, TaprootBuilder},
    transaction::Version,
};
use glass_core::parameters::DA_MARKER_MAX_BYTES;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Annex prefix byte (BIP-341).
const ANNEX_PREFIX: u8 = 0x50;

/// Non-consensus application-data tag (per Peter Todd), distinguishing our
/// payloads from future consensus-relevant annex fields.
const ANNEX_DATA_TAG: u8 = 0x00;

/// How many distinct transactions each ownership cache remembers, bounding
/// the unconfirmed ones it spends: more than a chain of
/// unconfirmed transactions can be (Bitcoin Core relays 25).
const OWN_TXIDS: usize = 64;

/// Max nonce values tried when mining the txid marker prefix.
const MAX_MINING_ATTEMPTS: u32 = 1_000_000;

/// Maximum payload size; keeps the tx well under the block weight limit, and
/// a reveal (whose pushes add 3 bytes per 520) under the 400 000 WU standard
/// transaction weight.
const MAX_DATA_LEN: usize = 360_000;

// A full bundle fits even when every sigil opens its own anchor group: a
// 128-byte header, then a group header and the sigil (`encode_bundle`).
const _: () = assert!(
    128 + glass_core::ledger::batch::CARRIED_SIGIL_BYTES * crate::publisher::MAX_BUNDLE_SIGILS
        <= MAX_DATA_LEN
);
const _: () = assert!(crate::publisher::MAX_BATCH_BYTES <= MAX_DATA_LEN);

/// Witness weight of a plain Taproot key-path spend input (stack count + sig).
pub(crate) const KEY_SPEND_WITNESS_WEIGHT: Weight = Weight::from_wu(66);

/// Weight one more key-path input adds to a transaction: its 41 non-witness
/// bytes (outpoint, empty scriptSig, sequence) and its witness.
const INPUT_WEIGHT: u64 = 41 * 4 + KEY_SPEND_WITNESS_WEIGHT.to_wu();

/// The virtual bytes one more key-path input adds, rounded up: what
/// spending an output costs at a publication's fee rate is that rate's fee
/// for these (see [`TxBuilder::input_cost`]). An output worth no more than
/// that would take from the transaction's funds, so it is never spent.
const INPUT_VSIZE: u64 = INPUT_WEIGHT.div_ceil(4);

/// Most outputs one publication spends. The publisher address is public and
/// anyone can pay it any number of small outputs, so the inputs are bounded
/// here and not by what the address holds: see [`select_inputs`].
const MAX_INPUTS: usize = 16;

/// Bitcoin Core's standard transaction weight (`MAX_STANDARD_TX_WEIGHT`): a
/// heavier transaction does not relay.
const MAX_STANDARD_TX_WEIGHT: u64 = 400_000;

// The largest payload in an annex, with every input the selection allows and
// 300 WU for the rest of the transaction, is still a standard weight.
const _: () =
    assert!(MAX_DATA_LEN as u64 + 300 + INPUT_WEIGHT * MAX_INPUTS as u64 <= MAX_STANDARD_TX_WEIGHT);

/// Most attempts one publication record signs (see [`Record`]): all spend
/// its anchor, so only one can confirm, and each is kept until it is settled.
const MAX_ATTEMPTS: usize = 8;

/// How deep the winning attempt of a record must be confirmed before the
/// record is forgotten. A reorganisation that disconnects a landing less deep
/// reopens the same record, with its anchor and every attempt it signed.
const PRUNE_DEPTH: u32 = 100;

/// The file, in the publisher's data directory, that keeps the records.
const STATE_FILE: &str = "da-publications.json";

/// Its format; another is refused, and the file must be set aside.
const STATE_VERSION: u32 = 1;

/// How many times a publication picks its inputs again after the backend
/// reported one of them spent, before it gives up for this attempt.
const MAX_RESELECTIONS: usize = 4;

/// Where a publication carries its payload: the `da_publish` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Carrier {
    /// In the input-0 annex of one transaction (`da_publish = "annex"`).
    #[default]
    Annex,
    /// In the input-0 witness of a reveal transaction spending a commit's
    /// envelope output (`da_publish = "witness"`), which Bitcoin Core relays.
    Witness,
}

/// Identifies a publication by the transaction that carries it: the annex
/// transaction, or the reveal.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnnexId(pub Txid);

impl core::fmt::Display for AnnexId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A publication discovered on-chain by a scan. The block it was confirmed in
/// is carried by the enclosing [`BlockPublications`], so it is not repeated
/// here.
#[derive(Clone, Debug)]
pub struct Publication {
    /// Handle locating the publication (its transaction).
    pub handle: AnnexId,
    /// The recovered payload (annex contents after the framing header, or the
    /// envelope's data pushes).
    pub data: Vec<u8>,
}

/// One scanned block and our publications in it, returned by
/// [`AnnexScanner::next_block`] for every height (`publications` may be
/// empty). The block height lives here rather than on each [`Publication`].
#[derive(Clone, Debug)]
pub struct BlockPublications {
    /// Height of the block.
    pub height: u32,
    /// Hash of the block.
    pub hash: BlockHash,
    /// Hash of its parent, for reorg detection by the caller.
    pub prev_hash: BlockHash,
    /// Its median time past, in Unix seconds, as the backend reports it.
    pub median_time: Option<u64>,
    /// Our publications in this block, in transaction order.
    pub publications: Vec<Publication>,
}

impl ScannedBlock for BlockPublications {
    fn height(&self) -> u32 {
        self.height
    }

    fn hash(&self) -> [u8; 32] {
        self.hash.to_byte_array()
    }

    fn prev_hash(&self) -> [u8; 32] {
        self.prev_hash.to_byte_array()
    }

    fn publications(&self) -> Vec<(String, Vec<u8>)> {
        self.publications
            .iter()
            .map(|publication| (publication.handle.0.to_string(), publication.data.clone()))
            .collect()
    }

    fn median_time(&self) -> Option<u64> {
        self.median_time
    }
}

/// How often [`AnnexScanner::next_block`] re-checks the tip while waiting
/// for the next block. Mutinynet targets ~30s blocks; this keeps tip-to-return
/// latency low without hammering the API.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How often [`AnnexDa::wait_until_ingested`] re-checks whether a broadcast
/// publication has been ingested.
const INGEST_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum ingestion checks before giving up, so a never-relayed tx cannot hold
/// the publish lock indefinitely (~3 minutes at the poll interval above).
const INGEST_MAX_ATTEMPTS: u32 = 180;

/// The Taproot-annex DA backend, over any [`BitcoinNetwork`].
#[derive(Debug)]
pub struct AnnexDa {
    /// Secret key used to sign transactions.
    secret_key: SecretKey,
    /// How the chain is reached (esplora or bitcoind JSON-RPC); see
    /// [`BitcoinNetwork`].
    backend: BitcoinNetwork,
    /// The publisher's `tr(...)` descriptor, used by RPC backends to set up
    /// their watch-only wallet.
    descriptor: String,
    /// Decoded prefix that publication txids must start with. Empty disables
    /// nSequence mining.
    marker_prefix: Vec<u8>,
    /// Where [`publish`](NullifierDa::publish) puts the payload; the scanner
    /// reads both.
    carrier: Carrier,
    /// Serializes [`publish`](NullifierDa::publish): concurrent calls on this
    /// instance would each spend the same UTXO and build conflicting
    /// double-spends, so publishing must happen one at a time.
    publish_lock: tokio::sync::Mutex<()>,
    /// Recent successful broadcasts and possibly delivered attempts: only
    /// their unconfirmed outputs at the publisher address may be spent.
    own_txids: std::sync::Mutex<OwnTxids>,
    /// Every publication this instance made and has not seen land
    /// [`PRUNE_DEPTH`] blocks deep, oldest first: see [`Record`].
    records: std::sync::Mutex<Vec<Record>>,
    /// The file `records` are kept in, written before every broadcast;
    /// `None` keeps them in memory only (see [`AnnexDa::with_state`]).
    state: Option<PathBuf>,
    /// Outputs the backend listed and reported spent while a publication
    /// picked its inputs, kept until one is built so that a later attempt
    /// does not ask about them again.
    stale: std::sync::Mutex<HashSet<OutPoint>>,
    /// Ingestion checks [`publish`](NullifierDa::publish) makes before it
    /// stops waiting for a broadcast transaction to show.
    ingest_attempts: u32,
    /// What a publication pays (see [`AnnexDa::with_fees`]).
    fees: FeePolicy,
    /// What the last choice of a fee rate had to say, if anything: said
    /// again only when it changes, not at every publication.
    fee_note: std::sync::Mutex<Option<String>>,
    /// What the last check of each record's pending reveal for a fee bump
    /// had to say, by anchor, if anything: said again only when it changes.
    bump_notes: std::sync::Mutex<HashMap<OutPoint, String>>,
    /// Hashes of the payloads the last [`bump_fees`](NullifierDa::bump_fees)
    /// call named dead: the caller's ledger would accept nothing they carry,
    /// so no new transaction is signed for them, by a fee bump or by a
    /// publication or its retry, until a later call no longer names them.
    /// Transactions already signed for them are still sent.
    dead: std::sync::Mutex<HashSet<sha256::Hash>>,
}

impl AnnexDa {
    /// `marker_prefix` is hex-encoded, at most a txid's
    /// [`DA_MARKER_MAX_BYTES`]; empty disables mining. The network
    /// (Signet, Regtest or Bitcoin) follows from the [`BitcoinNetwork`]
    /// variant.
    pub fn new(
        secret_key: SecretKey,
        backend: BitcoinNetwork,
        marker_prefix: &str,
        carrier: Carrier,
    ) -> Result<Self, DaError> {
        let marker_prefix = hex::decode(marker_prefix).map_err(DaError::InvalidMarkerPrefix)?;
        if marker_prefix.len() > DA_MARKER_MAX_BYTES {
            return Err(DaError::MarkerPrefixTooLong(marker_prefix.len()));
        }
        let kp = secp256k1::Keypair::from_secret_key(SECP256K1, &secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);
        Ok(Self {
            secret_key,
            backend,
            descriptor: format!("tr({})", hex::encode(xonly.serialize())),
            marker_prefix,
            carrier,
            publish_lock: tokio::sync::Mutex::new(()),
            own_txids: std::sync::Mutex::new(OwnTxids::default()),
            records: std::sync::Mutex::new(Vec::new()),
            state: None,
            stale: std::sync::Mutex::new(HashSet::new()),
            ingest_attempts: INGEST_MAX_ATTEMPTS,
            fees: FeePolicy::FIXED_MIN_RELAY,
            fee_note: std::sync::Mutex::new(None),
            bump_notes: std::sync::Mutex::new(HashMap::new()),
            dead: std::sync::Mutex::new(HashSet::new()),
        })
    }

    /// Pay fees as `fees` says rather than 1 sat/vB always: an estimate
    /// from an RPC backend, between the policy's floor and cap (see
    /// [`FeePolicy::choose`]).
    pub fn with_fees(mut self, fees: FeePolicy) -> Self {
        self.fees = fees;
        self
    }

    /// The fee rate the next publication pays (see [`FeePolicy::choose`]).
    /// A backend that cannot be asked leaves the floor, which is said; a
    /// mempool that takes nothing the cap allows is the error, and nothing
    /// is published until it does. An RPC backend's mempool minimum is
    /// asked for apart from its estimate, so a fixed policy, which asks for
    /// no estimate, and a failed estimate still meet it. Esplora is not
    /// asked: its publications pay the floor, and nothing is said.
    async fn fee_rate(&self) -> Result<FeeRate, DaError> {
        Ok(self.fee_rates().await?.0)
    }

    /// [`fee_rate`](Self::fee_rate), and the incremental relay rate the
    /// node reported beside it, if it did.
    async fn fee_rates(&self) -> Result<(FeeRate, Option<FeeRate>), DaError> {
        if matches!(self.backend, BitcoinNetwork::MutinynetEsplora(_)) {
            return Ok((self.fees.floor, None));
        }
        let pool = self.backend.mempool_fees().await;
        let estimate = match self.fees.fixed() {
            true => Ok(None),
            false => self.backend.fee_estimate(self.fees.target_blocks).await,
        };
        let incremental = pool.as_ref().ok().and_then(|pool| pool.incremental);
        Ok((self.rate_from(estimate, pool)?, incremental))
    }

    /// The fee rate [`fee_rate`](Self::fee_rate) chooses from what the
    /// backend answered when asked for an estimate (`Ok(None)` when it has
    /// none, or a fixed policy did not ask) and for its mempool's fees,
    /// saying what it says.
    fn rate_from(
        &self,
        estimate: Result<Option<FeeRate>, DaError>,
        pool: Result<MempoolFees, DaError>,
    ) -> Result<FeeRate, DaError> {
        let mempool_min = pool.as_ref().ok().and_then(|pool| pool.mempool_min);
        let asked = estimate.as_ref().ok().copied().flatten();
        let rate = match self.fees.choose(asked, mempool_min) {
            Ok(rate) => Ok(rate),
            Err(minimum) => Err(DaError::FeeAboveCap {
                minimum,
                cap: self.fees.cap,
            }),
        };
        let note = match (&rate, &estimate, &pool) {
            (Err(_), _, _) => None,
            (Ok(rate), _, Err(error)) => Some(format!(
                "the mempool minimum could not be read ({error}); publishing at {rate}"
            )),
            (Ok(rate), Err(error), Ok(_)) => Some(format!(
                "fee estimation failed ({error}); publishing at the floor or the mempool \
                 minimum, {rate}"
            )),
            (Ok(_), Ok(None), Ok(_)) if self.fees.fixed() => None,
            (Ok(rate), Ok(None), Ok(_)) => Some(format!(
                "the backend has no fee estimate; publishing at the floor or the mempool \
                 minimum, {rate}"
            )),
            (Ok(rate), Ok(Some(asked)), Ok(_)) if *asked > self.fees.cap => Some(format!(
                "the fee estimate, {asked}, is above the cap; publishing at {rate}"
            )),
            (Ok(_), Ok(Some(_)), Ok(_)) => None,
        };
        let mut last = self.fee_note.lock().unwrap();
        if *last != note {
            match &note {
                Some(note) => eprintln!("{note}"),
                None if last.is_some() => eprintln!("publishing at the fee estimate again"),
                None => {}
            }
            *last = note;
        }
        rate
    }

    /// Keep the publication records in `dir` (the publisher's data
    /// directory), reading back those a previous run left: a restart then
    /// knows every anchor it reserved and every attempt it signed, and sends
    /// those again rather than building another. Create an empty record file
    /// if none exists. A file of another format, or one that cannot be read,
    /// is an error.
    pub fn with_state(mut self, dir: &Path) -> Result<Self, DaError> {
        std::fs::create_dir_all(dir)
            .map_err(|e| DaError::State(format!("{}: {e}", dir.display())))?;
        let path = dir.join(STATE_FILE);
        let records = match load_records(&path)? {
            Some(records) => records,
            None => {
                save_records(&path, &[])?;
                Vec::new()
            }
        };
        {
            let mut own = self.own_txids.lock().unwrap();
            for record in &records {
                for tx in record.attempts.iter().flat_map(|attempt| attempt.iter()) {
                    own.accepted(tx.compute_txid());
                }
            }
        }
        self.state = Some(path);
        self.records = std::sync::Mutex::new(records);
        Ok(self)
    }

    /// Derive the publisher's P2TR address from the configured key.
    pub fn address(&self) -> Address {
        let kp = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);
        Address::p2tr(SECP256K1, xonly, None, self.backend.network())
    }

    /// The address `record` was funded from: the configured one, unless the
    /// record was saved under another funding key.
    fn funding_address(&self, record: &Record) -> Address {
        (record.funding_script())
            .and_then(|script| Address::from_script(script, self.backend.network()).ok())
            .unwrap_or_else(|| self.address())
    }

    /// The chain backend configured in [`new`](AnnexDa::new).
    pub fn backend(&self) -> &BitcoinNetwork {
        &self.backend
    }

    /// Have an RPC backend watch the funding address now (see
    /// [`BitcoinNetwork::watch`]): without a rescan, only what the address
    /// receives after this is seen.
    pub async fn watch(&self) -> Result<(), DaError> {
        self.backend.watch(&self.address(), &self.descriptor).await
    }

    /// Whether `txid` carries this network's marker, which every publication
    /// does: one without it is not fetched.
    pub fn has_marker(&self, txid: &Txid) -> bool {
        txid_matches_marker(txid, &self.marker_prefix)
    }

    /// The publication in transaction `txid`, read from the chain: which
    /// carrier it used and its bytes as mined, whatever this node's own
    /// carrier is. `None` unless the transaction exists, has our txid marker
    /// and carries a publication.
    ///
    /// An RPC backend without `txindex=1` finds a confirmed transaction
    /// only in its block: it is asked in each of `blocks`, those the caller
    /// knows it to be in, before its mempool (and index, if it has one). A
    /// block it cannot read leaves the next; the error is returned only if
    /// nothing else finds the transaction. Esplora finds it by txid alone
    /// and is not given them, which would fetch each whole block.
    pub async fn carried(
        &self,
        txid: Txid,
        blocks: &[BlockHash],
    ) -> Result<Option<Carried>, DaError> {
        if !self.has_marker(&txid) {
            return Ok(None);
        }
        let blocks = match self.backend {
            BitcoinNetwork::MutinynetEsplora(_) => &[][..],
            _ => blocks,
        };
        let mut failed = None;
        for hash in blocks {
            match self.backend.transaction(txid, Some(hash)).await {
                Ok(Some(tx)) => return Ok(carried(&tx)),
                Ok(None) => {}
                Err(error) => failed = Some(error),
            }
        }
        match (self.backend.transaction(txid, None).await, failed) {
            (Ok(Some(tx)), _) => Ok(carried(&tx)),
            (Ok(None), Some(error)) | (Err(_), Some(error)) => Err(error),
            (result, None) => Ok(result?.as_ref().and_then(carried)),
        }
    }

    /// The outputs a publication may spend at the publisher address, as
    /// `(outpoint, sats, confirmed)`: the confirmed ones, and the unconfirmed
    /// change of this instance's own transactions, so the next publish can
    /// chain off an in-flight one. An unconfirmed output anyone else sent to
    /// the address is not spent: its sender could replace it and take the
    /// publication down with it. See [`BitcoinNetwork::spendable_utxos`].
    ///
    /// Every output an attempt of a record spends is left out, whatever the
    /// backend lists, except for attempts of the record anchored on
    /// `except`: another publication spending one would at best make that
    /// attempt fail and at worst give it a txid of its own. Those of that
    /// record's are offered even when the backend's listing leaves them out,
    /// if its node has them confirmed, unspent and at the funding address
    /// ([`BitcoinNetwork::unspent_output`]), confirmed or, a commit's
    /// change, pending with its commit: a watch-only wallet keeps an
    /// output spent by an attempt the mempool evicted.
    ///
    /// An attempt keeps what it spends only while it can confirm: an output
    /// the backend lists that another record's attempt spends is offered
    /// once that record has confirmed a transaction the attempt conflicts
    /// with (see [`released`](Self::released)).
    async fn fetch_utxo_outpoints(
        &self,
        except: Option<OutPoint>,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        let utxos = self
            .backend
            .spendable_utxos(&self.address(), &self.descriptor)
            .await?;
        let mut utxos = confirmed_or_own(utxos, &self.own_txids.lock().unwrap());
        // A record signing again may use what its own attempts spent: they
        // all spend its anchor, so only one can confirm. An RPC backend's
        // wallet can count such an output spent by an attempt the mempool
        // evicted, and leave it out; its node, asked output by output, still
        // has it, confirmed and at the funding address.
        let own = (self.records.lock().unwrap().iter())
            .find(|record| Some(record.anchor.0) == except)
            .map(Record::recoverable);
        let funding = self.address().script_pubkey();
        let mut asked = HashSet::new();
        for (outpoint, change) in own.into_iter().flatten() {
            if Some(outpoint) == except
                || !asked.insert(outpoint)
                || utxos.iter().any(|(listed, _, _)| *listed == outpoint)
            {
                continue;
            }
            // A commit's change may be pending with its commit: a reveal of
            // that commit depends on it already.
            if let Some((out, confirmed)) = self.backend.unspent_output(outpoint).await?
                && out.script_pubkey == funding
                && (confirmed || change)
            {
                utxos.push((outpoint, out.value.to_sat(), confirmed));
            }
        }
        let others: Vec<Record> = (self.records.lock().unwrap().iter())
            .filter(|record| Some(record.anchor.0) != except)
            .cloned()
            .collect();
        let listed: HashSet<OutPoint> = utxos.iter().map(|(outpoint, _, _)| *outpoint).collect();
        let mut reserved = HashSet::new();
        for record in &others {
            let mut held: HashSet<OutPoint> = (record.inputs().into_iter())
                .filter(|outpoint| listed.contains(outpoint))
                .collect();
            // Listed and reserved: unless the listing is behind, the
            // backend has no transaction spending it, so an attempt that
            // does is in no mempool, or can no longer confirm. A record the
            // backend cannot be asked about keeps what it holds.
            if !held.is_empty() {
                match self.released(record, &held).await {
                    Ok(released) => held.retain(|outpoint| !released.contains(outpoint)),
                    Err(error) => eprintln!(
                        "the publication record anchored on {} keeps outputs the backend lists \
                         unspent, as it could not be checked: {error}",
                        record.anchor.0
                    ),
                }
            }
            reserved.extend(held);
        }
        utxos.retain(|(outpoint, _, _)| !reserved.contains(outpoint));
        Ok(utxos)
    }

    /// Whether `tx` is in a block of the best chain.
    async fn is_confirmed(&self, tx: &Transaction) -> Result<bool, DaError> {
        let depth = (self.backend)
            .confirmations(tx, &self.address(), &self.descriptor)
            .await?;
        Ok(depth > 0)
    }

    /// Those of `held`, outputs `record`'s attempts spend, that none of
    /// them can spend any more: the backend has them unspent, and only
    /// transactions of the record that conflict with one of its own the
    /// best chain has confirmed spend them. Every attempt spends the anchor
    /// first, so once one attempt's first transaction is confirmed, no
    /// other first transaction can confirm, nor a reveal of such a commit;
    /// and every reveal of a commit spends its envelope output, so once one
    /// is confirmed the others cannot. What only those spent is no longer
    /// held for the record (see
    /// [`fetch_utxo_outpoints`](Self::fetch_utxo_outpoints)): the backend
    /// lists it unspent, and held it would fund nothing until the record is
    /// pruned. Nothing while no attempt has confirmed: an attempt the
    /// mempool does not have may be in another, and can still be the one
    /// that lands.
    ///
    /// A reorganisation that takes the confirmed transaction out again can
    /// leave such an attempt in conflict with a publication that has spent
    /// the output since. Only one of the two confirms, and the one that
    /// does not is signed again on its own anchor (see
    /// [`advance`](Self::advance), which sends no older attempt whose
    /// inputs are spent): each record still lands at most once.
    async fn released(
        &self,
        record: &Record,
        held: &HashSet<OutPoint>,
    ) -> Result<HashSet<OutPoint>, DaError> {
        // A listing can be behind the mempool, and offer what a pending
        // attempt spends (see `BitcoinNetwork::spent_among`): that is the
        // usual reason for a reserved output to be listed, and settles it.
        let outpoints: Vec<OutPoint> = held.iter().copied().collect();
        let spent = self.backend.spent_among(&outpoints).await?;
        let unspent: HashSet<OutPoint> = (outpoints.into_iter())
            .filter(|outpoint| !spent.contains(outpoint))
            .collect();
        if unspent.is_empty() {
            return Ok(unspent);
        }
        let mut asked = HashSet::new();
        let mut won = None;
        for attempt in &record.attempts {
            let first = &attempt[0];
            if asked.insert(first.compute_txid()) && self.is_confirmed(first).await? {
                won = Some(first);
                break;
            }
        }
        let Some(won) = won else {
            return Ok(HashSet::new());
        };
        let first = won.compute_txid();
        let reveals: Vec<&Transaction> = (record.attempts.iter())
            .filter(|attempt| attempt[0].compute_txid() == first)
            .filter_map(|attempt| attempt.get(1))
            .collect();
        let mut landed = None;
        for reveal in &reveals {
            if self.is_confirmed(reveal).await? {
                landed = Some(*reveal);
                break;
            }
        }
        let live = match landed {
            Some(reveal) => vec![won, reveal],
            None => (std::iter::once(won).chain(reveals)).collect(),
        };
        let kept: HashSet<OutPoint> = (live.iter())
            .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
            .collect();
        Ok((unspent.into_iter())
            .filter(|outpoint| !kept.contains(outpoint))
            .collect())
    }

    /// Where `record`'s anchor stands (see [`BitcoinNetwork::spender`]).
    async fn anchor_state(&self, record: &Record) -> Result<AnchorState, DaError> {
        let spenders = record.spenders();
        let spend = (self.backend)
            .spender(
                record.anchor.0,
                &spenders,
                &self.address(),
                &self.descriptor,
            )
            .await?;
        Ok(match spend {
            // Attempts that share the spender differ only in their reveal
            // (see `AnnexDa::bump`): the newest is the one sent last.
            Spend::Ours(txid) => {
                let attempt = spenders.iter().rposition(|ours| *ours == txid);
                AnchorState::Spent(attempt.expect("one of ours"))
            }
            Spend::Unspent => AnchorState::Open,
            Spend::Other => AnchorState::Lost,
            Spend::Unknown => AnchorState::Waiting,
        })
    }

    /// Forget every record that is done with: its winning attempt is
    /// confirmed [`PRUNE_DEPTH`] blocks deep, and it is the carrier whose
    /// landing the caller recorded (see [`NullifierDa::recorded`]), so that
    /// the caller attributes it without this record and no retry of it will
    /// come. Depth alone is not enough: a caller that lost the broadcast's
    /// answer may not have scanned the landing yet, and would retry a record
    /// that was gone. Nor is a recorded landing of another attempt, which a
    /// reorganisation can have replaced. A record the backend cannot settle
    /// is kept, and so is every other.
    ///
    /// Only a record whose recorded carrier was scanned at least
    /// [`PRUNE_DEPTH`] confirmations back is checked. Esplora candidates
    /// whose reported landing is no lower than their scan then share a
    /// verified header walk from one revalidated tip.
    async fn prune(&self) {
        let tip = match NullifierDa::tip_height(self).await {
            Ok(Some(tip)) => tip,
            Ok(None) => return,
            Err(error) => {
                eprintln!("publication records could not be pruned: {error}");
                return;
            }
        };
        let records: Vec<Record> = self.records.lock().unwrap().clone();
        let esplora = match &self.backend {
            BitcoinNetwork::MutinynetEsplora(esplora) => Some(esplora),
            BitcoinNetwork::MutinynetRpc(_)
            | BitcoinNetwork::Regtest(_)
            | BitcoinNetwork::Mainnet(_) => None,
        };
        let mut landed = Vec::new();
        let mut candidates = Vec::new();
        for record in &records {
            let (Some(recorded), Some(scanned)) = (record.recorded, record.scanned) else {
                continue;
            };
            if u64::from(tip) + 1 < u64::from(scanned) + u64::from(PRUNE_DEPTH) {
                continue;
            }
            let checked: Result<(), DaError> = async {
                let AnchorState::Spent(attempt) = self.anchor_state(record).await? else {
                    return Ok(());
                };
                // The winning spender's publication: any of the reveals a
                // fee bump signed for it.
                let Some(tx) = (record.siblings(attempt))
                    .map(|attempt| attempt.last().expect("the publication"))
                    .find(|tx| tx.compute_txid() == recorded)
                else {
                    return Ok(());
                };
                let key = (record.anchor.0, recorded, scanned);
                if let Some(esplora) = esplora {
                    // The scan found the carrier in a block at `scanned`, so
                    // a landing reported below it is stale or wrong. It is
                    // kept, and does not send the walk down to that height.
                    if let Some((height, hash)) = esplora.landing(recorded).await?
                        && height >= scanned
                    {
                        candidates.push((key, tx, height, hash));
                    }
                } else if self
                    .backend
                    .confirmations(tx, &self.address(), &self.descriptor)
                    .await?
                    >= PRUNE_DEPTH
                {
                    landed.push(key);
                }
                Ok(())
            }
            .await;
            if let Err(error) = checked {
                eprintln!(
                    "publication record anchored on {} could not be checked: {error}",
                    record.anchor.0
                );
            }
        }
        if let Some(esplora) = esplora
            && !candidates.is_empty()
        {
            let heights = candidates.iter().map(|(_, _, height, _)| *height).collect();
            // A walk that failed partway still proves the landings it
            // verified above the failure; the rest are kept for a later pass.
            let (ancestry, failed) = esplora.verified_ancestry(&heights).await;
            if let Some(error) = failed {
                eprintln!("publication records could not all be checked: {error}");
            }
            for (key @ (anchor, recorded, _), tx, height, hash) in candidates {
                if ancestry.depth(height, hash) < PRUNE_DEPTH {
                    continue;
                }
                match esplora
                    .confirms_witness(recorded, tx.compute_wtxid(), &hash)
                    .await
                {
                    Ok(true) => landed.push(key),
                    Ok(false) => {}
                    Err(error) => eprintln!(
                        "publication record anchored on {anchor} could not be checked: {error}"
                    ),
                }
            }
        }
        if !landed.is_empty() {
            // Only while the word it was judged on stands: a revocation
            // that came in meanwhile keeps the record.
            let pruned = self.update(|records| {
                records.retain(|record| {
                    !(landed.iter()).any(|(anchor, recorded, scanned)| {
                        record.anchor.0 == *anchor
                            && record.recorded == Some(*recorded)
                            && record.scanned == Some(*scanned)
                    })
                });
            });
            if let Err(error) = pruned {
                eprintln!("publication records could not be saved: {error}");
            }
        }
    }

    /// Change the records by `change`, on a copy that is saved to the state
    /// file, if there is one, before it replaces them: whole, to a temporary
    /// file synced and then renamed over the old one, so a crash leaves
    /// either. A save that fails changes nothing, so no attempt is ever held
    /// here, and broadcast, that a restart would not find.
    fn update(&self, change: impl FnOnce(&mut Vec<Record>)) -> Result<(), DaError> {
        let mut records = self.records.lock().unwrap();
        let mut changed = records.clone();
        change(&mut changed);
        if let Some(path) = &self.state {
            save_records(path, &changed)?;
        }
        *records = changed;
        Ok(())
    }

    /// Add `record`, saved before anything of it is broadcast.
    fn add_record(&self, record: Record) -> Result<(), DaError> {
        self.update(|records| records.push(record))
    }

    /// Add `attempt` to the record anchored on `anchor`, saved before it is
    /// broadcast.
    fn add_attempt(&self, anchor: OutPoint, attempt: Arc<Vec<Transaction>>) -> Result<(), DaError> {
        self.update(|records| {
            let record = (records.iter_mut())
                .find(|record| record.anchor.0 == anchor)
                .expect("the record being advanced");
            record.attempts.push(attempt);
        })
    }

    /// The record of `payload`'s landing `generation`, if there is one.
    fn record(&self, payload: &sha256::Hash, generation: u64) -> Option<Record> {
        let records = self.records.lock().unwrap();
        (records.iter())
            .find(|record| record.payload == *payload && record.generation == generation)
            .cloned()
    }

    /// The key, address and marker a publication is built with, owned so the
    /// build can leave the async runtime's threads.
    fn builder(&self) -> TxBuilder {
        TxBuilder {
            secret_key: self.secret_key,
            address: self.address(),
            marker_prefix: self.marker_prefix.clone(),
            carrier: self.carrier,
            lock_time: 0,
            fee_rate: self.fees.floor,
        }
    }
}

/// Builds and signs a publication's transactions for one [`AnnexDa`].
#[derive(Clone)]
struct TxBuilder {
    secret_key: SecretKey,
    address: Address,
    marker_prefix: Vec<u8>,
    carrier: Carrier,
    /// The block-height lock time of the transaction spending the
    /// publisher's outputs. It tells one attempt from another when both
    /// spend the same outputs (see [`Record::lock_base`]); it must not pass
    /// the chain's height, so it counts attempts and repeats of one payload,
    /// which stay few.
    lock_time: u32,
    /// The rate every transaction of the publication pays.
    fee_rate: FeeRate,
}

/// The envelope a commit pays to and its reveal opens, for one payload.
struct Envelope {
    script: ScriptBuf,
    control_block: ControlBlock,
    /// The reveal, unsigned, its previous output still to be filled in.
    reveal: Transaction,
    /// The commit's output 0: the reveal's output and fee.
    out: TxOut,
}

impl TxBuilder {
    fn address(&self) -> Address {
        self.address.clone()
    }

    fn height_lock(&self) -> LockTime {
        LockTime::Blocks(Height::from_consensus(self.lock_time).expect("a small block height"))
    }

    /// What one more key-path input costs at the publication's fee rate.
    fn input_cost(&self) -> u64 {
        self.fee_rate.fee(INPUT_VSIZE)
    }

    /// The outputs among `candidates` that a publication of `data` spends:
    /// [`select_inputs`] for the transaction that spends them, the annex
    /// transaction or the commit.
    fn select(
        &self,
        data: &[u8],
        candidates: Vec<(OutPoint, u64)>,
        required: Option<(OutPoint, u64)>,
    ) -> Result<Vec<(OutPoint, u64)>, DaError> {
        let publisher_spk = self.address.script_pubkey();
        let dust = publisher_spk.minimal_non_dust().to_sat();
        let change = TxOut {
            value: Amount::ZERO,
            script_pubkey: publisher_spk,
        };
        match self.carrier {
            Carrier::Annex => select_inputs(candidates, required, dust, self.fee_rate, |inputs| {
                let tx = key_spend(Version(1), inputs, vec![change.clone()]);
                annex_weight(&tx, 2 + data.len())
            }),
            Carrier::Witness => {
                let envelope = self.envelope(data);
                let outputs = envelope.out.value.to_sat() + dust;
                select_inputs(candidates, required, outputs, self.fee_rate, |inputs| {
                    let outputs = vec![envelope.out.clone(), change.clone()];
                    commit_weight(&key_spend(Version::TWO, inputs, outputs))
                })
            }
        }
    }

    /// Build and sign the transactions publishing `data` from exactly
    /// `inputs`, in broadcast order: the annex transaction, or the commit
    /// and its reveal. The last one is the publication.
    fn build(
        &self,
        data: &[u8],
        inputs: Vec<(OutPoint, u64)>,
    ) -> Result<Vec<Transaction>, DaError> {
        match self.carrier {
            Carrier::Annex => Ok(vec![self.build_annex_tx(data, inputs)?]),
            Carrier::Witness => {
                let (commit, reveal) = self.build_commit_reveal(data, inputs)?;
                Ok(vec![commit, reveal])
            }
        }
    }

    /// Build and sign the publication transaction: a single key-path spend of
    /// all of `utxos` back to the publisher address, carrying `data` in the
    /// annex of input 0. If `marker_prefix` is set, `nSequence` is mined until
    /// the txid starts with that prefix.
    fn build_annex_tx(
        &self,
        data: &[u8],
        utxos: Vec<(OutPoint, u64)>,
    ) -> Result<Transaction, DaError> {
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let publisher_address = self.address();
        let total_sats = total_sats(&utxos);

        // Version 1, to disable the BIP 68 relative-timelock semantics of the
        // nSequence number ground for the marker prefix.
        let mut tx = key_spend(
            Version(1),
            &utxos,
            vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: publisher_address.script_pubkey(),
            }],
        );
        tx.lock_time = self.height_lock();

        // Annex framing on input 0 (see module docs): prefix, tag, data.
        let mut annex_bytes = Vec::with_capacity(2 + data.len());
        annex_bytes.push(ANNEX_PREFIX);
        annex_bytes.push(ANNEX_DATA_TAG);
        annex_bytes.extend_from_slice(data);

        // The change must itself relay, so it is at least the dust limit.
        let fee = self
            .fee_rate
            .fee_for_weight(annex_weight(&tx, annex_bytes.len()));
        let dust = tx.output[0].script_pubkey.minimal_non_dust().to_sat();
        let output_value = total_sats
            .checked_sub(fee)
            .filter(|change| !utxos.is_empty() && *change >= dust)
            .ok_or_else(|| insufficient(fee + dust, &utxos))?;
        tx.output[0].value = Amount::from_sat(output_value);

        let prev_outs: Vec<TxOut> = utxos
            .iter()
            .map(|(_, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: publisher_address.script_pubkey(),
            })
            .collect();

        // Mine the marker prefix before signing (txid is witness-independent).
        if !mine_nsequence(&mut tx, &self.marker_prefix, MAX_MINING_ATTEMPTS) {
            return Err(DaError::MarkerNotFound);
        }
        sign_all_inputs(&mut tx, &prev_outs, &annex_bytes, &keypair);

        Ok(tx)
    }

    /// The envelope for `data`: its leaf script and control block, the reveal
    /// that opens it, and the output the commit pays to it.
    fn envelope(&self, data: &[u8]) -> Envelope {
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&keypair);
        let publisher_spk = self.address().script_pubkey();

        // The envelope is the only leaf; the internal key is the funding key,
        // which can also take the output back by key path.
        let script = envelope::script(&xonly, data);
        let spend_info = TaprootBuilder::new()
            .add_leaf(0, script.clone())
            .expect("a single leaf at depth 0")
            .finalize(SECP256K1, xonly)
            .expect("a single-leaf tree is complete");
        let control_block = spend_info
            .control_block(&(script.clone(), LeafVersion::TapScript))
            .expect("the leaf is in the tree");
        let envelope_spk = ScriptBuf::new_p2tr(SECP256K1, xonly, spend_info.merkle_root());

        // The reveal's previous output is filled in once the commit's txid is
        // known; its size does not depend on it.
        let reveal = Transaction {
            // Version 1, as for the annex transaction: the reveal's nSequence
            // is ground for the marker.
            version: Version(1),
            lock_time: LockTime::Blocks(Height::ZERO),
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: publisher_spk.minimal_non_dust(),
                script_pubkey: publisher_spk,
            }],
        };
        let out = TxOut {
            value: reveal.output[0].value
                + Amount::from_sat(self.fee_rate.fee_for_weight(reveal_weight(
                    &reveal,
                    &script,
                    &control_block,
                ))),
            script_pubkey: envelope_spk,
        };
        Envelope {
            script,
            control_block,
            reveal,
            out,
        }
    }

    /// Build and sign the commit-reveal pair carrying `data` in the reveal's
    /// input-0 witness (see [`envelope`]). The commit spends all of `utxos` to the
    /// envelope's Taproot output, holding just the reveal's fee and a dust
    /// output, and returns the rest to the publisher address as change. The
    /// reveal spends the envelope output by script path back to the publisher
    /// address; if `marker_prefix` is set, its `nSequence` is mined until its
    /// txid starts with that prefix. Both pay the builder's fee rate, each
    /// for its own size, so the reveal, which carries the payload and is
    /// most of the pair's weight, pays most of the fee. A reveal that never
    /// relays therefore strands only the envelope output, and the next
    /// publish spends the commit's change.
    fn build_commit_reveal(
        &self,
        data: &[u8],
        utxos: Vec<(OutPoint, u64)>,
    ) -> Result<(Transaction, Transaction), DaError> {
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let publisher_spk = self.address().script_pubkey();
        let total_sats = total_sats(&utxos);
        let Envelope {
            script,
            control_block,
            mut reveal,
            out: envelope_out,
        } = self.envelope(data);

        let mut commit = key_spend(
            Version::TWO,
            &utxos,
            vec![
                envelope_out.clone(),
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: publisher_spk.clone(),
                },
            ],
        );
        commit.lock_time = self.height_lock();
        // The change must itself relay, so it is at least the dust limit.
        let spent =
            self.fee_rate.fee_for_weight(commit_weight(&commit)) + envelope_out.value.to_sat();
        let dust = publisher_spk.minimal_non_dust().to_sat();
        let change = total_sats
            .checked_sub(spent)
            .filter(|change| !utxos.is_empty() && *change >= dust)
            .ok_or_else(|| insufficient(spent + dust, &utxos))?;
        commit.output[1].value = Amount::from_sat(change);

        let prev_outs: Vec<TxOut> = utxos
            .iter()
            .map(|(_, sats)| TxOut {
                value: Amount::from_sat(*sats),
                script_pubkey: publisher_spk.clone(),
            })
            .collect();
        for idx in 0..prev_outs.len() {
            taproot_key_spend_sign(&mut commit, idx, &prev_outs, None, &keypair);
        }

        reveal.input[0].previous_output = OutPoint::new(commit.compute_txid(), 0);
        if !mine_nsequence(&mut reveal, &self.marker_prefix, MAX_MINING_ATTEMPTS) {
            return Err(DaError::MarkerNotFound);
        }
        taproot_script_spend_sign(
            &mut reveal,
            std::slice::from_ref(&envelope_out),
            &script,
            &control_block,
            &keypair,
        );

        Ok((commit, reveal))
    }
}

impl AnnexDa {
    /// Poll until the backend has ingested `txid` — it is in the mempool or
    /// has already confirmed. [`publish`] holds its lock across this so the
    /// next publish's UTXO query already reflects the spend (and our
    /// unconfirmed change), instead of re-selecting the just-spent coin before
    /// the backend catches up and building a conflicting double-spend.
    ///
    /// [`publish`]: NullifierDa::publish
    async fn wait_until_ingested(&self, txid: Txid) -> Result<(), DaError> {
        let address = self.address();
        // Bounded so a never-relayed tx can't hold the publish lock forever.
        for attempt in 0..self.ingest_attempts {
            if attempt > 0 {
                tokio::time::sleep(INGEST_POLL_INTERVAL).await;
            }
            if self
                .backend
                .is_ingested(txid, &address, &self.descriptor)
                .await?
            {
                return Ok(());
            }
        }
        Err(DaError::IngestTimeout(txid))
    }

    /// Broadcast one transaction of ours, recording it as ours.
    async fn broadcast(&self, tx: &Transaction) -> Result<(), DaError> {
        let txid = tx.compute_txid();
        // A failed request may still have reached the backend. Keep these
        // attempts separately so failures cannot evict accepted change.
        self.own_txids.lock().unwrap().attempt(txid);
        match self.backend.broadcast(tx).await {
            Ok(()) => {}
            // Already in a block: nothing to send.
            Err(error) if error.already_confirmed() => {}
            Err(error) => return Err(error),
        }
        self.own_txids.lock().unwrap().accepted(txid);
        Ok(())
    }

    /// Send an attempt's transactions, byte for byte, in order: the annex
    /// transaction, or the commit and its reveal. Sent `again`, a commit the
    /// backend has is passed over, so that only its reveal goes out; a
    /// freshly signed attempt cannot be anywhere yet.
    async fn send_attempt(&self, txs: &[Transaction], again: bool) -> Result<(), DaError> {
        let address = self.address();
        for (position, tx) in txs.iter().enumerate() {
            let publication = position + 1 == txs.len();
            if again
                && !publication
                && (self.backend)
                    .is_ingested(tx.compute_txid(), &address, &self.descriptor)
                    .await?
            {
                continue;
            }
            self.broadcast(tx).await?;
        }
        Ok(())
    }

    /// What the backend has under `txid`, read back for `payload`. A txid
    /// does not commit to the witness, where an annex is: two payloads of
    /// one length published from the same outputs are transactions with the
    /// same txid, and the backend keeps whichever reached it first. Seeing
    /// the txid there is therefore not seeing the payload. Read from the
    /// backend each time, as its mempool or the block confirming it has it
    /// (see [`BitcoinNetwork::own_transaction`]): nothing kept here says
    /// what is on the chain after a reorganisation. Unreadable when the
    /// backend may have it and cannot show what it carries.
    ///
    /// Stale evidence, a spend only in a block off the best chain, is
    /// [`DaError::StaleSpend`]: it says neither that the transaction is gone
    /// nor where it is, however long it lasts.
    ///
    /// `paid_from` is the funding address the transaction was paid from,
    /// whose mempool page esplora lists it on: for a record saved before the
    /// funding key changed, the old one (see [`AnnexDa::funding_address`]).
    /// Bitcoin Core is still asked through the configured address and
    /// descriptor, which set up its watch wallet as a pair.
    async fn shows(
        &self,
        txid: Txid,
        payload: &[u8],
        paid_from: &Address,
    ) -> Result<Shown, DaError> {
        let read = (self.backend)
            .own_transaction(txid, paid_from, &self.address(), &self.descriptor)
            .await?;
        let Some(read) = read else {
            return Ok(Shown::Absent);
        };
        match extract_payload(&read.tx) {
            Some(carried) if carried == payload => Ok(Shown::Carries),
            Some(_) => Ok(Shown::Other),
            // As verified data has it: no publication at all.
            None if read.complete => Ok(Shown::Other),
            // Its witness may have been left out, which says nothing about
            // the payload.
            None => Err(DaError::Unreadable(txid)),
        }
    }

    /// The backend accepted every transaction of `txs`. Wait for the
    /// publication to show there, as
    /// [`wait_until_ingested`](Self::wait_until_ingested) explains, and
    /// return the handle whether or not it does: the transaction is out, and
    /// a caller left without its handle would take the payload for unsent.
    async fn accepted(&self, txs: &[Transaction]) -> AnnexId {
        let id = publication_id(txs);
        if let Err(error) = self.wait_until_ingested(id.0).await {
            eprintln!(
                "publication {id} was broadcast but the backend has not shown it yet: {error}"
            );
        }
        id
    }

    /// Carry `data` on through `record`, its newest record, for a retry.
    ///
    /// An attempt the backend shows carrying the payload answers. Otherwise
    /// the anchor says which attempt can still land: the one that spends it,
    /// if one does, is sent again (for a commit that won, its own reveal); if
    /// none does, or the backend cannot say which does, the newest attempt
    /// is sent again; and if the backend refuses that one once an input
    /// beside the anchor is gone, or for paying less than its mempool takes
    /// now, a new attempt is signed on the same anchor, at the current rate,
    /// and sent. Every attempt spends the anchor, so
    /// however stale the backend's answers, at most one can confirm. An
    /// anchor another transaction spent on the best chain is lost: the
    /// record stalls, with an error, and is never moved to other funding,
    /// which would give up that guarantee.
    async fn advance(&self, data: &[u8], record: &Record) -> Result<AnnexId, DaError> {
        let address = self.address();
        for attempt in record.attempts.iter().rev() {
            let id = publication_id(attempt);
            if !(self.backend)
                .is_ingested(id.0, &address, &self.descriptor)
                .await?
            {
                continue;
            }
            match self.shows(id.0, data, &self.funding_address(record)).await {
                // A read that fails settles nothing: the handle stands.
                Ok(Shown::Carries) | Err(_) => return Ok(id),
                Ok(Shown::Other | Shown::Absent) => {}
            }
        }
        let latest = record.attempts.last().expect("a record has an attempt");
        match self.anchor_state(record).await? {
            AnchorState::Spent(attempt) => {
                // The backend did not show its publication above, so it is
                // out only once this send is through: for a commit that won,
                // its reveal, the newest a fee bump signed first. One the
                // backend refuses, as when what a bump added to it is gone,
                // gives way to the one before it.
                let mut refused = None;
                for txs in record.siblings(attempt) {
                    match self.send_attempt(txs, true).await {
                        Ok(()) => return Ok(self.accepted(txs).await),
                        Err(error) if error.refused() => {
                            eprintln!("publication {} was refused: {error}", publication_id(txs));
                            refused = Some(error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(refused.expect("a spender's own attempt"))
            }
            AnchorState::Lost => Err(DaError::AnchorLost(record.anchor.0)),
            // A spender the backend cannot settle, as one of ours it names
            // from a cached answer after a reorganisation took it out, is
            // treated as none: another attempt on the anchor is as safe, and
            // may be what lands once an input beside the anchor is gone.
            AnchorState::Open | AnchorState::Waiting => match self.send_attempt(latest, true).await
            {
                Ok(()) => Ok(self.accepted(latest).await),
                Err(error) if error.refused() => {
                    // Another attempt has the same anchor and fee, so it
                    // helps only once an input beside the anchor is gone,
                    // or once the newest pays less than the mempool takes
                    // now (as after its minimum rose and evicted it), when
                    // another signed at the current rate does; a refusal
                    // for anything else keeps the slot.
                    let underpaid = error.underpaid();
                    let beside = |attempt: &[Transaction]| -> Vec<OutPoint> {
                        (attempt[0].input.iter().skip(1))
                            .map(|input| input.previous_output)
                            .collect()
                    };
                    if !underpaid && self.backend.spent_among(&beside(latest)).await?.is_empty() {
                        return Err(error);
                    }
                    // An anchor the backend cannot settle may be gone with
                    // the same reorganisation: an attempt on it could not
                    // relay, and would reserve the inputs beside it.
                    if !self.backend.confirmed_unspent(record.anchor.0).await? {
                        return Err(error);
                    }
                    // The same reorganisation can have given an older
                    // attempt its inputs back: one with all of them there
                    // is sent before another is signed. So is one when the
                    // newest is underpaid: rates can fall between attempts,
                    // so an older one may pay what the mempool takes now,
                    // and sending it costs nothing more.
                    let older = record.attempts.iter().rev().skip(1);
                    for attempt in older {
                        if !self.backend.spent_among(&beside(attempt)).await?.is_empty() {
                            continue;
                        }
                        match self.send_attempt(attempt, true).await {
                            Ok(()) => return Ok(self.accepted(attempt).await),
                            Err(older) => eprintln!(
                                "publication {} was refused too: {older}",
                                publication_id(attempt)
                            ),
                        }
                    }
                    if record.attempts.len() >= MAX_ATTEMPTS {
                        return Err(error);
                    }
                    // An anchor paid to another key, as one saved before the
                    // funding key was changed, cannot be spent by an attempt
                    // signed now: it would never relay, and would reserve the
                    // inputs beside it from the new key's funds.
                    if record.funding_script() != Some(address.script_pubkey().as_script()) {
                        eprintln!(
                            "publication {} was refused ({error}); its anchor {} is not at the \
                             configured funding address, so no other attempt is signed",
                            publication_id(latest),
                            record.anchor.0
                        );
                        return Err(error);
                    }
                    if self.is_dead(&record.payload) {
                        eprintln!(
                            "publication {} was refused ({error}); it carries nothing the ledger \
                             would accept, so no other attempt is signed",
                            publication_id(latest)
                        );
                        return Err(DaError::DeadPayload);
                    }
                    eprintln!(
                        "publication {} was refused ({error}); signing another on its anchor {}",
                        publication_id(latest),
                        record.anchor.0
                    );
                    let lock_time = record.lock_base + record.attempts.len() as u32;
                    let (txs, _) = self
                        .build_publication_txs(data, lock_time, Some(record.anchor))
                        .await?;
                    let txs = Arc::new(txs);
                    self.add_attempt(record.anchor.0, txs.clone())?;
                    self.send_attempt(&txs, false).await?;
                    Ok(self.accepted(&txs).await)
                }
                Err(error) => Err(error),
            },
        }
    }

    /// Raise the fee of every record's reveal still pending
    /// [`FeePolicy::bump_after`] blocks after it entered the mempool (see
    /// [`bump`](Self::bump)), and sign again at the rate a new publication
    /// pays the reveal of a record whose commit won its anchor and whose
    /// reveal the mempool refuses for its fee (see
    /// [`reissue`](Self::reissue)), under the publish lock: either adds an
    /// attempt and reserves what it spends, as a publication does. Only on
    /// an RPC backend, which says how long a transaction has waited and what
    /// it depends on, and only for commit-reveal publications. The second
    /// runs whatever `bump_after` says, 0 included: a reveal no mempool
    /// takes stalls the publisher, and sending it again does not help. A
    /// record whose landing the caller has recorded is not asked about: its
    /// carrier is in a block, and the record waits only to be pruned. What
    /// stands in the way is said once for each record, and again when it
    /// changes.
    ///
    /// Only a record in `scope.live`, a payload and generation the caller
    /// found its ledger can still accept something from this round, has
    /// anything new signed for it here; every other one, as a bundle whose
    /// sigils have all expired or one the caller did not look at, has its
    /// saved transactions sent again, which costs nothing more, and nothing
    /// signed. `scope.dead` is kept until the next call, so the round's
    /// publications and retries sign nothing for those payloads either: no
    /// new record, and no other attempt on an anchor
    /// ([`DaError::DeadPayload`]). A publication of a payload in neither, as
    /// a new bundle, is not held back.
    async fn bump_fees(&self, scope: &FeeScope) {
        // Kept for the publications and retries of the same round too, on
        // every backend and carrier.
        *self.dead.lock().unwrap() = (scope.dead.iter())
            .map(|data| sha256::Hash::hash(data))
            .collect();
        let live: HashSet<(sha256::Hash, u64)> = (scope.live.iter())
            .map(|(data, generation)| (sha256::Hash::hash(data), *generation))
            .collect();
        let rpc = !matches!(self.backend, BitcoinNetwork::MutinynetEsplora(_));
        if self.carrier != Carrier::Witness || !rpc {
            return;
        }
        let _guard = self.publish_lock.lock().await;
        let tip = match self.backend.tip_height().await {
            Ok(tip) => tip,
            Err(error) => {
                eprintln!("pending publications could not be checked for a fee bump: {error}");
                return;
            }
        };
        let records = self.records.lock().unwrap().clone();
        let mut notes = HashMap::new();
        for record in records
            .iter()
            .rev()
            .filter(|record| record.recorded.is_none())
        {
            let spend = live.contains(&(record.payload, record.generation));
            let note = match self.bump(record, tip, spend).await {
                Ok(note) => note,
                Err(error) => Some(format!(
                    "the fee of the publication anchored on {} could not be raised: {error}",
                    record.anchor.0
                )),
            };
            if let Some(note) = note {
                notes.insert(record.anchor.0, note);
            }
        }
        let mut said = self.bump_notes.lock().unwrap();
        for (anchor, note) in &notes {
            if said.get(anchor) != Some(note) {
                eprintln!("{note}");
            }
        }
        *said = notes;
    }

    /// Raise the fee of `record`'s pending reveal if it has waited
    /// [`FeePolicy::bump_after`] blocks at `tip`: sign another reveal of the
    /// same commit output, carrying the same payload under the same marker,
    /// with one more input, an output of the funding address, to pay a
    /// higher fee (see [`fees::bump`]). It replaces the pending reveal in
    /// the mempool, and lifts the commit and the commits whose change that
    /// one spends with it. A record none of whose reveals the mempool has
    /// is [`reissue`](Self::reissue)d instead.
    ///
    /// The replacement is another attempt of the record, sharing the
    /// commit, saved before it is broadcast: the anchor and what spends it
    /// stay as they are, so the record's guarantee that at most one attempt
    /// confirms holds, and a retry finds whichever reveal the backend has
    /// (see [`advance`](Self::advance)). A replacement an earlier bump saved
    /// and the backend does not have, as when the node stopped before its
    /// broadcast went through, is sent again before another is signed: it
    /// pays more than the pending reveal, and its input is reserved for it.
    /// The input a new one adds is, in order, the one an earlier bump of
    /// the reveal added, the commit's own change, or the smallest confirmed
    /// output that pays for it, one that another transaction of the record
    /// spends included, unless this commit does: none of them adds an
    /// unconfirmed transaction the reveal did not already depend on. A
    /// reveal that has descendants is not replaced, which would evict them:
    /// a later commit that spends its output lifts it when that one's
    /// reveal is raised. Nor is a reveal of a record saved under another
    /// funding key, whose envelope this key cannot open.
    ///
    /// `Some` when a reveal that waited long enough is not raised, saying
    /// why.
    ///
    /// Without `spend`, saved replacements are sent again but nothing new
    /// is signed.
    async fn bump(
        &self,
        record: &Record,
        tip: u32,
        spend: bool,
    ) -> Result<Option<String>, DaError> {
        let address = self.address();
        if record.funding_script() != Some(address.script_pubkey().as_script()) {
            return Ok(None);
        }
        let mut pending = None;
        for (index, attempt) in record.attempts.iter().enumerate().rev() {
            let [_, reveal] = &attempt[..] else {
                return Ok(None);
            };
            if let Some(entry) = self.backend.mempool_entry(reveal.compute_txid()).await? {
                pending = Some((index, entry));
                break;
            }
        }
        let Some((index, entry)) = pending else {
            return self.reissue(record, spend).await;
        };
        let waited = tip.saturating_sub(entry.height);
        if self.fees.bump_after == 0 || waited < self.fees.bump_after || entry.descendant_count > 1
        {
            return Ok(None);
        }
        let [commit, reveal] = &record.attempts[index][..] else {
            unreachable!("a pending reveal's attempt");
        };
        let id = reveal.compute_txid();
        let first = commit.compute_txid();
        let saved = (record.attempts[index + 1..].iter().rev())
            .filter(|attempt| attempt[0].compute_txid() == first);
        for attempt in saved {
            let replacement = attempt.last().expect("an attempt has a transaction");
            match self.broadcast(replacement).await {
                Ok(()) => {
                    println!(
                        "sent again {}, the replacement an earlier fee bump of publication {id} \
                         saved",
                        replacement.compute_txid()
                    );
                    return Ok(None);
                }
                Err(error) if error.refused() => eprintln!(
                    "the saved replacement {} of publication {id} was refused: {error}",
                    replacement.compute_txid()
                ),
                Err(error) => return Err(error),
            }
        }
        if !spend {
            return Ok(Some(format!(
                "publication {id} has waited {waited} blocks; its fee is raised only while \
                 the ledger is known to wait on it"
            )));
        }
        // One attempt is left for a record to sign on its anchor again.
        if record.attempts.len() + 1 >= MAX_ATTEMPTS {
            return Ok(Some(format!(
                "publication {id} has waited {waited} blocks; its record has no room for \
                 another attempt to raise its fee"
            )));
        }
        let Some(data) = extract_payload(reveal) else {
            return Ok(None);
        };
        // The rate a new publication would pay now, and the incremental
        // relay rate the node reported beside it.
        let (target, incremental) = self.fee_rates().await?;
        let incremental = incremental.unwrap_or(FeeRate::MIN_RELAY);
        let ancestors = Package {
            fees: entry.ancestor_fees.saturating_sub(entry.fee),
            vsize: entry.ancestor_vsize.saturating_sub(entry.vsize),
        };
        let replaced = Package {
            fees: entry.fee,
            vsize: entry.vsize,
        };
        // What the input it added holds is what it pays beyond the envelope
        // output.
        let envelope_sats = commit.output[0].value.to_sat();
        let added = (reveal.input.get(1)).map(|input| {
            let sats = (reveal.output[0].value.to_sat() + entry.fee).saturating_sub(envelope_sats);
            (input.previous_output, sats)
        });
        let plan = |vsize| fees::bump(&self.fees, target, incremental, ancestors, replaced, vsize);
        Ok(
            match self
                .resign_reveal(record, commit, &data, added, plan)
                .await?
            {
                Resigned::Sent(bumped, rate) => {
                    println!(
                        "raised the fee of publication {id}, pending {waited} blocks, to {rate} \
                         with what it depends on: its replacement is {bumped}"
                    );
                    None
                }
                Resigned::Stale => None,
                Resigned::Capped => Some(format!(
                    "publication {id} has waited {waited} blocks; the fee cap, {}, leaves no \
                     room to raise its fee",
                    self.fees.cap
                )),
                Resigned::Unfunded(needed, rate) => Some(format!(
                    "publication {id} has waited {waited} blocks; no output of the funding \
                     address holds the {needed} sats that raising its fee to {rate} takes"
                )),
            },
        )
    }

    /// Sign again the reveal of `record` when no mempool has any reveal of
    /// it and the node refuses the newest for its fee, as once the mempool
    /// minimum has risen past what it pays and evicted it: sending it again,
    /// as [`advance`](Self::advance) does, would fail every time. Only once
    /// the record's commit has won its anchor and is pending, or confirmed
    /// with the envelope output unspent: the new reveal spends the same
    /// output, so at most one reveal of the commit confirms, as for a
    /// replacement (see [`bump`](Self::bump)), with one more input to pay
    /// for it. It pays the rate a new publication pays now over its own
    /// size, and lifts a pending commit and what that chains on to it too
    /// (see [`fees::reissue`]). The reveals of the commit are sent again
    /// first, newest first, and one the node takes is left to land; only
    /// when none is taken and one is refused for its fee is another signed,
    /// funded by any output there is (not one a reorganisation took out
    /// from under a reveal). Refused for anything else, they are left to
    /// `advance`.
    ///
    /// Without `spend`, the saved reveals are sent again but nothing new is
    /// signed.
    async fn reissue(&self, record: &Record, spend: bool) -> Result<Option<String>, DaError> {
        let AnchorState::Spent(at) = self.anchor_state(record).await? else {
            return Ok(None);
        };
        let newest = record.siblings(at).next().expect("a spender's own attempt");
        let [commit, reveal] = &newest[..] else {
            return Ok(None);
        };
        let first = commit.compute_txid();
        let ancestors = match self.backend.mempool_entry(first).await? {
            Some(entry) => Package {
                fees: entry.ancestor_fees,
                vsize: entry.ancestor_vsize,
            },
            None if self
                .backend
                .confirmed_unspent(OutPoint::new(first, 0))
                .await? =>
            {
                Package { fees: 0, vsize: 0 }
            }
            // A reveal confirmed, or the commit is gone with a
            // reorganisation: nothing to sign again.
            None => return Ok(None),
        };
        let id = reveal.compute_txid();
        // Newest first: one whose added input a reorganisation took out is
        // refused for that, and an older one can still relay, or be
        // refused for its fee.
        let mut underpaid = false;
        for sibling in record.siblings(at) {
            let Some(sent) = sibling.get(1) else {
                continue;
            };
            match self.broadcast(sent).await {
                Ok(()) => return Ok(None),
                Err(error) if error.underpaid() => underpaid = true,
                Err(error) if error.refused() => {}
                Err(error) => return Err(error),
            }
        }
        if !underpaid {
            return Ok(None);
        }
        if !spend {
            return Ok(Some(format!(
                "publication {id} pays less than the mempool takes; it is signed again only \
                 while the ledger is known to wait on it"
            )));
        }
        if record.attempts.len() + 1 >= MAX_ATTEMPTS {
            return Ok(Some(format!(
                "publication {id} pays less than the mempool takes, and its record has no room \
                 for another attempt to sign it again"
            )));
        }
        let Some(data) = extract_payload(reveal) else {
            return Ok(None);
        };
        let (target, _) = self.fee_rates().await?;
        let plan = |vsize| Some(fees::reissue(target, ancestors, vsize));
        Ok(
            match self
                .resign_reveal(record, commit, &data, None, plan)
                .await?
            {
                Resigned::Sent(reissued, rate) => {
                    println!(
                        "publication {id} paid less than the mempool takes; signed it again at \
                         {rate} with what it depends on as {reissued}"
                    );
                    None
                }
                Resigned::Stale => None,
                Resigned::Capped => Some(format!(
                    "publication {id} pays less than the mempool takes, and the fee cap, {}, \
                     leaves no room to sign it again",
                    self.fees.cap
                )),
                Resigned::Unfunded(needed, rate) => Some(format!(
                    "publication {id} pays less than the mempool takes; no output of the \
                     funding address holds the {needed} sats that signing it again at {rate} \
                     takes"
                )),
            },
        )
    }

    /// Sign another reveal of `commit`, `record`'s, carrying `data`, with one
    /// more input from the funding address paying the fee `plan` sets for
    /// its virtual size; save it as an attempt of the record, then broadcast
    /// it. `added` is the input the reveal it stands in for added, and what
    /// it holds, tried first. A refused one this call added is dropped from
    /// the record again: it is in no mempool, and what it would spend is
    /// freed; any other failure may have reached the backend. The same
    /// reveal saved before, signed again from the same inputs and rate, is
    /// kept whatever the answer: an earlier broadcast of it may have
    /// reached peers.
    async fn resign_reveal(
        &self,
        record: &Record,
        commit: &Transaction,
        data: &[u8],
        added: Option<(OutPoint, u64)>,
        plan: impl FnOnce(u64) -> Option<fees::Bump>,
    ) -> Result<Resigned, DaError> {
        let spk = self.address().script_pubkey();
        let envelope = self.builder().envelope(data);
        let envelope_out = commit.output[0].clone();
        if envelope.out.script_pubkey != envelope_out.script_pubkey {
            return Ok(Resigned::Stale);
        }
        let first = commit.compute_txid();
        let mut tx = envelope.reveal;
        tx.input[0].previous_output = OutPoint::new(first, 0);
        tx.input.push(TxIn {
            previous_output: OutPoint::null(),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        });
        let vsize = reveal_weight(&tx, &envelope.script, &envelope.control_block).div_ceil(4);
        let Some(raised) = plan(vsize) else {
            return Ok(Resigned::Capped);
        };

        let envelope_sats = envelope_out.value.to_sat();
        let dust = spk.minimal_non_dust().to_sat();
        let needed = (raised.fee + dust).saturating_sub(envelope_sats);
        let mut funding: Vec<(OutPoint, u64)> = added.into_iter().collect();
        let change = OutPoint::new(first, 1);
        // What the record's other transactions spend is free for this
        // reveal, since none of them can confirm beside it: another reveal
        // of this commit conflicts with it on the envelope output, and an
        // attempt on another commit conflicts with this commit, which the
        // reveal needs, on the anchor. Only what this commit spends itself
        // is not.
        let spent: HashSet<OutPoint> = (commit.input.iter())
            .map(|input| input.previous_output)
            .collect();
        let mut listed: Vec<(OutPoint, u64)> = (self.fetch_utxo_outpoints(Some(record.anchor.0)))
            .await?
            .into_iter()
            .filter(|(outpoint, _, confirmed)| {
                *outpoint == change || (*confirmed && !spent.contains(outpoint))
            })
            .map(|(outpoint, sats, _)| (outpoint, sats))
            .collect();
        listed.sort_by_key(|(outpoint, sats)| (*outpoint != change, *sats, *outpoint));
        funding.extend(listed);
        let Some(&(input, sats)) = funding.iter().find(|(_, sats)| *sats >= needed) else {
            return Ok(Resigned::Unfunded(needed, raised.rate));
        };
        // A listing can be behind the mempool; the next round asks again.
        let known = added.map(|(outpoint, _)| outpoint);
        if Some(input) != known && !self.backend.spent_among(&[input]).await?.is_empty() {
            return Ok(Resigned::Stale);
        }
        tx.input[1].previous_output = input;
        tx.output[0].value = Amount::from_sat(envelope_sats + sats - raised.fee);
        let prev_outs = vec![
            envelope_out,
            TxOut {
                value: Amount::from_sat(sats),
                script_pubkey: spk,
            },
        ];
        let marker = self.marker_prefix.clone();
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (script, control_block) = (envelope.script, envelope.control_block);
        let tx = tokio::task::spawn_blocking(move || {
            if !mine_nsequence(&mut tx, &marker, MAX_MINING_ATTEMPTS) {
                return Err(DaError::MarkerNotFound);
            }
            taproot_script_spend_sign(&mut tx, &prev_outs, &script, &control_block, &keypair);
            taproot_key_spend_sign(&mut tx, 1, &prev_outs, None, &keypair);
            Ok(tx)
        })
        .await
        .expect("signing a reveal panicked")?;
        debug_assert_eq!(tx.weight().to_vbytes_ceil(), vsize);
        let signed = AnnexId(tx.compute_txid());
        // The same reveal signed again, as after a broadcast whose answer
        // was lost, is the same transaction: it is sent, not added twice.
        let new_attempt = !record.holds(&signed);
        if new_attempt {
            self.add_attempt(record.anchor.0, Arc::new(vec![commit.clone(), tx.clone()]))?;
        }
        if let Err(error) = self.broadcast(&tx).await {
            // Only an attempt this call added: one saved before may have
            // reached peers before a lost answer, and can still confirm.
            if new_attempt && error.refused() {
                let anchor = record.anchor.0;
                self.update(|records| {
                    if let Some(record) =
                        (records.iter_mut()).find(|record| record.anchor.0 == anchor)
                    {
                        (record.attempts).retain(|attempt| publication_id(attempt) != signed);
                    }
                })?;
            }
            return Err(error);
        }
        Ok(Resigned::Sent(signed, raised.rate))
    }

    /// Publish `data` for landing `generation`, under the publish lock.
    ///
    /// The record of that generation, if there is one, is carried on (see
    /// [`advance`](Self::advance)). Without one, the generation gets a record
    /// of its own, on an anchor of its own, with a lock time past every
    /// attempt any record of the payload signed: a repeated publication must
    /// land again, and a record of an earlier generation, which may still
    /// land, is never what answers for it. The record is saved before its
    /// first broadcast.
    async fn send(&self, data: &[u8], generation: u64) -> Result<AnnexId, DaError> {
        // Serialize publishing: hold the lock across the whole publish so two
        // concurrent calls can't select the same UTXO and double-spend it. Keep
        // it until esplora has ingested the tx, so the next publish sees the
        // spend (and our unconfirmed change) and chains off it.
        let _guard = self.publish_lock.lock().await;
        let payload = sha256::Hash::hash(data);
        if let Some(record) = self.record(&payload, generation) {
            return self.advance(data, &record).await;
        }
        if self.is_dead(&payload) {
            return Err(DaError::DeadPayload);
        }
        self.prune().await;
        let lock_base = (self.records.lock().unwrap().iter())
            .filter(|record| record.payload == payload)
            .map(|record| record.lock_base + record.attempts.len() as u32)
            .max()
            .unwrap_or(0);
        let (txs, anchor) = self.build_publication_txs(data, lock_base, None).await?;
        let txs = Arc::new(txs);
        self.add_record(Record {
            payload,
            anchor,
            generation,
            lock_base,
            attempts: vec![txs.clone()],
            recorded: None,
            scanned: None,
        })?;
        // A reveal is broadcast right after its commit, spending the
        // unconfirmed envelope output: an ordinary parent and child, which
        // needs no package relay.
        self.send_attempt(&txs, false).await?;
        Ok(self.accepted(&txs).await)
    }

    /// Whether the last [`bump_fees`](NullifierDa::bump_fees) call named this
    /// payload dead (see [`AnnexDa::dead`]).
    fn is_dead(&self, payload: &sha256::Hash) -> bool {
        self.dead.lock().unwrap().contains(payload)
    }

    /// Gather the publisher's UTXOs and build the signed publication
    /// transactions carrying `data`, in broadcast order, without broadcasting:
    /// the annex transaction, or the commit and its reveal, as the carrier
    /// says. The last one is the publication. [`publish`] is this followed by
    /// a broadcast of each.
    ///
    /// [`publish`]: NullifierDa::publish
    ///
    /// The first input of the transaction spending the publisher's outputs
    /// is the anchor: `anchor` for another attempt of a record, or else the
    /// largest confirmed output that may be spent, which is returned with
    /// the transactions. An anchor is a confirmed output so that nothing a
    /// later publication does can make it vanish; with none there is no new
    /// record. The other inputs may be unconfirmed change of our own.
    async fn build_publication_txs(
        &self,
        data: &[u8],
        lock_time: u32,
        anchor: Option<(OutPoint, u64)>,
    ) -> Result<(Vec<Transaction>, (OutPoint, u64)), DaError> {
        if data.len() > MAX_DATA_LEN {
            return Err(DaError::DataTooLarge {
                len: data.len(),
                limit: MAX_DATA_LEN,
            });
        }

        // The inputs are the anchor and as few as fund the transaction among
        // the confirmed outputs and the unconfirmed ones of our own (see
        // `select_inputs`). A funding wallet holding UTXOs meant for
        // anything else should not be used here.
        //
        // Assumes sequential publishing — a second publish before this
        // tx is visible would double-spend the same inputs.
        let fee_rate = self.fee_rate().await?;
        let mut candidates = self
            .fetch_utxo_outpoints(anchor.map(|anchor| anchor.0))
            .await?;
        let builder = TxBuilder {
            lock_time,
            fee_rate,
            ..self.builder()
        };
        // The listing can offer an output a pending transaction spends (see
        // `BitcoinNetwork::spent_among`); pick again without any such. What
        // an attempt learned is kept for the next, so a listing that does not
        // change is worked through and not asked about from the start.
        for _ in 0..MAX_RESELECTIONS {
            candidates.retain(|(outpoint, _, _)| {
                !self.stale.lock().unwrap().contains(outpoint)
                    && anchor.is_none_or(|anchor| anchor.0 != *outpoint)
            });
            let required = match anchor {
                Some(anchor) => anchor,
                None => {
                    let confirmed = (candidates.iter())
                        .filter(|(_, sats, confirmed)| *confirmed && *sats > builder.input_cost())
                        .map(|(outpoint, sats, _)| (*outpoint, *sats))
                        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)));
                    let Some(confirmed) = confirmed else {
                        self.stale.lock().unwrap().clear();
                        return Err(DaError::NoAnchor);
                    };
                    // A cached listing can call an output confirmed that a
                    // reorganisation took out; pinned as an anchor, it would
                    // stall the record for good.
                    if !self.backend.confirmed_unspent(confirmed.0).await? {
                        self.stale.lock().unwrap().insert(confirmed.0);
                        continue;
                    }
                    confirmed
                }
            };
            let others = (candidates.iter())
                .filter(|(outpoint, _, _)| *outpoint != required.0)
                .map(|(outpoint, sats, _)| (*outpoint, *sats))
                .collect();
            let inputs = match builder.select(data, others, Some(required)) {
                Ok(inputs) => inputs,
                Err(error) => {
                    self.stale.lock().unwrap().clear();
                    return Err(error);
                }
            };
            // A given anchor is the record's own; it is known to be there.
            let outpoints: Vec<OutPoint> = (inputs.iter())
                .map(|(outpoint, _)| *outpoint)
                .filter(|outpoint| anchor.is_none_or(|anchor| anchor.0 != *outpoint))
                .collect();
            let spent = self.backend.spent_among(&outpoints).await?;
            if spent.is_empty() {
                self.stale.lock().unwrap().clear();
                // The marker search hashes the transaction up to
                // `MAX_MINING_ATTEMPTS` times: seconds of CPU when it runs
                // long, which must not hold one of the runtime's threads.
                let data = data.to_vec();
                let txs = tokio::task::spawn_blocking(move || builder.build(&data, inputs))
                    .await
                    .expect("building a publication panicked")?;
                return Ok((txs, required));
            }
            self.stale.lock().unwrap().extend(spent);
        }
        Err(DaError::StaleUtxos)
    }
}

/// A long-running, pull-based block scanner. Each [`next_block`] call returns
/// the block at the next height with our publications in it (possibly none),
/// awaiting the chain if it has not been mined yet, so a consumer can simply
/// loop:
///
/// ```no_run
/// use glass_node::da::{NullifierDa, NullifierScanner};
/// # async fn run(da: glass_node::da::annex::AnnexDa) -> Result<(), Box<dyn std::error::Error>> {
/// let mut scanner = da.scanner(/* from_height */ 0);
/// loop {
///     let block = scanner.next_block().await?;
///     for publication in &block.publications {
///         // process this block's nullifiers / sigils
///         let _ = &publication.data;
///     }
/// }
/// # }
/// ```
///
/// The scanner owns its cursor and advances it only after a block is
/// successfully scanned, so a transient error surfaces as `Err` from
/// `next_block` while leaving the cursor in place — re-calling re-scans the same
/// height, never skipping a block. A robust loop therefore matches on the error
/// and retries instead of propagating with `?`. A marker transaction the block
/// lists and the backend cannot return is such an error
/// ([`DaError::MissingBlockTransaction`]), not an empty result. The one
/// exception is the genesis block's coinbase, which Bitcoin Core never
/// returns and which cannot carry a publication.
///
/// Note: blocks are returned as soon as they reach the tip, which can be
/// reorged; the caller compares [`BlockPublications::prev_hash`] with the
/// block it scanned before to notice.
///
/// [`next_block`]: AnnexScanner::next_block
pub struct AnnexScanner {
    backend: BitcoinNetwork,
    marker_prefix: Vec<u8>,
    next_height: u32,
    poll_interval: Duration,
}

impl NullifierScanner for AnnexScanner {
    type Error = DaError;
    type Block = BlockPublications;

    /// Return the block at the next height with our publications in it,
    /// polling the tip until it is mined. The cursor advances only past
    /// successfully scanned blocks, so a transient error leaves it in place.
    async fn next_block(&mut self) -> Result<BlockPublications, DaError> {
        loop {
            if let Some(block) = self.try_next_block().await? {
                return Ok(block);
            }
            tokio::time::sleep(self.poll_interval).await;
        }
    }

    async fn try_next_block(&mut self) -> Result<Option<BlockPublications>, DaError> {
        if self.next_height > self.backend.tip_height().await? {
            return Ok(None);
        }
        let block = scan_block(&self.backend, self.next_height, &self.marker_prefix).await?;
        self.next_height += 1;
        Ok(Some(block))
    }
}

/// Scan a single block by height for our publications.
async fn scan_block(
    backend: &BitcoinNetwork,
    height: u32,
    marker_prefix: &[u8],
) -> Result<BlockPublications, DaError> {
    let hash = backend.block_hash(height).await?;
    let (prev_hash, median_time) = backend.block_parent(&hash).await?;
    let txids = (backend.block_txids(&hash).await).map_err(|error| match pruned(&error) {
        true => DaError::BlockPruned {
            height,
            block: hash,
        },
        false => error,
    })?;

    let mut publications = Vec::new();
    // Read once, when the first marker transaction needs it.
    let mut block = BlockReader::default();
    for (position, txid) in txids.into_iter().enumerate() {
        if !txid_matches_marker(&txid, marker_prefix) {
            continue;
        }
        // Bitcoin Core never returns the genesis block's coinbase: it is not
        // in the UTXO set or any index, and `getrawtransaction` refuses it
        // for good. With an empty marker it would be a transaction the scan
        // waits for and never gets. It spends nothing, so it has neither an
        // annex nor a leaf script to carry a publication: pass over it.
        if height == 0 && position == 0 {
            continue;
        }
        // The block just listed this transaction, so a backend without it is
        // behind its own listing (esplora answers 404 until its index catches
        // up) or replacing the block. Passing over it would complete the
        // block without a publication it holds, and the cursor never returns.
        let Some(tx) = block.transaction(backend, txid, &hash).await? else {
            return Err(DaError::MissingBlockTransaction { txid, block: hash });
        };
        if let Some(data) = extract_payload(&tx) {
            publications.push(Publication {
                handle: AnnexId(txid),
                data,
            });
        }
    }

    Ok(BlockPublications {
        height,
        hash,
        prev_hash,
        median_time,
        publications,
    })
}

/// `RPC_MISC_ERROR`, Bitcoin Core's answer for a block it has pruned.
const RPC_MISC_ERROR: i32 = -1;

/// Whether Bitcoin Core answered that it has pruned the block asked for
/// (`Block not available (pruned data)`), as opposed to one it has not
/// downloaded yet, which it may still get.
fn pruned(error: &DaError) -> bool {
    matches!(
        error,
        DaError::Rpc(bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(rpc)))
            if rpc.code == RPC_MISC_ERROR && rpc.message.contains("pruned data")
    )
}

impl NullifierDa for AnnexDa {
    type Handle = AnnexId;
    type Error = DaError;
    type Scanner = AnnexScanner;

    /// A networked esplora or bitcoind can fail over to a replica that is
    /// behind, or reindex.
    const MAY_LAG: bool = true;

    /// A block a pruned bitcoind no longer has ([`DaError::BlockPruned`]).
    fn pruned_height(error: &DaError) -> Option<u32> {
        match error {
            DaError::BlockPruned { height, .. } => Some(*height),
            _ => None,
        }
    }

    /// Every block is read with its median time past (esplora's
    /// `mediantime`, bitcoind's `getblockheader`): a block bitcoind reports
    /// none for (before 0.17) is indexed undated, and a bridge puts off the
    /// claims it carries after its withdrawal window's deadline.
    fn dates_blocks(&self) -> bool {
        true
    }

    /// From the block's header info alone (esplora's `/block/{hash}`,
    /// bitcoind's `getblockheader`), not its transactions.
    async fn median_time_of(&self, hash: [u8; 32]) -> Result<Option<u64>, DaError> {
        let (_, median_time) = self
            .backend
            .block_parent(&BlockHash::from_byte_array(hash))
            .await?;
        Ok(median_time)
    }

    /// Returns the handle once the backend has accepted the transaction,
    /// whether or not it then showed it, and always that of a transaction of
    /// the record of `generation`: see [`AnnexDa::send`].
    async fn publish(&self, data: &[u8], generation: u64) -> Result<AnnexId, DaError> {
        self.send(data, generation).await
    }

    /// See [`AnnexDa::bump_fees`]: a reveal that is replaced is no longer
    /// known by its old handle, and the retry that follows answers with
    /// the replacement's (see [`AnnexDa::advance`]).
    async fn bump_fees(&self, scope: &FeeScope) {
        AnnexDa::bump_fees(self, scope).await
    }

    /// Known while a record of `data` holds the handle (see
    /// [`AnnexDa::prune`]): a txid does not commit to the witness, so a
    /// carrier of other bytes under it is not that record's.
    fn generation(&self, handle: &str, data: &[u8]) -> Option<u64> {
        let handle = AnnexId(handle.parse().ok()?);
        let payload = sha256::Hash::hash(data);
        (self.records.lock().unwrap().iter())
            .find(|record| record.payload == payload && record.holds(&handle))
            .map(|record| record.generation)
    }

    /// Lets the record of `data` holding `handle` be pruned once that
    /// attempt's landing, scanned at `height`, is deep enough (see
    /// [`AnnexDa::prune`]); the latest call for a record names its carrier. A record of other bytes under
    /// the same txid is left alone. A failed save is reported and changes
    /// nothing: the record is kept, which is the safe side, and the caller
    /// says it again (see [`unrecorded`](NullifierDa::unrecorded)).
    fn recorded(&self, handle: &str, data: &[u8], height: u32) {
        let Ok(txid) = handle.parse() else {
            return;
        };
        let handle = AnnexId(txid);
        let payload = sha256::Hash::hash(data);
        let held = |record: &Record| {
            record.payload == payload
                && record.holds(&handle)
                && (record.recorded, record.scanned) != (Some(txid), Some(height))
        };
        if !self.records.lock().unwrap().iter().any(held) {
            return;
        }
        let marked = self.update(|records| {
            for record in records.iter_mut().filter(|record| held(record)) {
                record.recorded = Some(txid);
                record.scanned = Some(height);
            }
        });
        if let Err(error) = marked {
            eprintln!("the landing of {handle} could not be noted: {error}");
        }
    }

    /// The record of `data` whose recorded carrier is `handle` is no longer
    /// prunable on its account. A failed save is reported: the caller's
    /// retry then finds the carrier among the bundle's own handles instead.
    fn revoked(&self, handle: &str, data: &[u8]) {
        let Ok(txid) = handle.parse::<Txid>() else {
            return;
        };
        let payload = sha256::Hash::hash(data);
        let held = |record: &Record| record.payload == payload && record.recorded == Some(txid);
        if !self.records.lock().unwrap().iter().any(held) {
            return;
        }
        let revoked = self.update(|records| {
            for record in records.iter_mut().filter(|record| held(record)) {
                record.recorded = None;
                record.scanned = None;
            }
        });
        if let Err(error) = revoked {
            eprintln!("the scan of {txid} a reorganisation dropped could not be noted: {error}");
        }
    }

    /// A scanned block names a carrier by its txid, which is the handle.
    fn handle_of(&self, scanned: &str) -> Option<AnnexId> {
        scanned.parse().ok().map(AnnexId)
    }

    /// Each record's recorded carrier, with the payload its attempts carry
    /// and the height it was scanned at.
    fn recorded_handles(&self) -> Vec<(String, Vec<u8>, u32)> {
        let records = self.records.lock().unwrap();
        (records.iter())
            .filter_map(|record| {
                Some((
                    record.recorded?.to_string(),
                    record.data()?,
                    record.scanned?,
                ))
            })
            .collect()
    }

    /// Every attempt of a record other than the carrier last recorded for
    /// it, with the payload it carries.
    fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
        let records = self.records.lock().unwrap();
        (records.iter())
            .flat_map(|record| {
                let data = record.data();
                (record.attempts.iter())
                    .map(|attempt| publication_id(attempt).0)
                    .filter(|id| record.recorded != Some(*id))
                    .filter_map(move |id| Some((id.to_string(), data.clone()?)))
            })
            .collect()
    }

    /// The transaction is read back from the backend each time and must
    /// carry `data` (see [`AnnexDa::shows`]): a txid the backend has with
    /// another payload is not this publication.
    ///
    /// Stale evidence (see [`AnnexDa::shows`]) settles nothing. While a
    /// record of this instance holds the handle for `data`, it is not known,
    /// so the caller retries and the record carries on, which never builds a
    /// second independently funded transaction (see [`AnnexDa::advance`]).
    /// Without one the answer is the error, and the bundle waits for better
    /// evidence.
    async fn known(&self, handle: &AnnexId, data: &[u8]) -> Result<bool, DaError> {
        let payload = sha256::Hash::hash(data);
        let record = (self.records.lock().unwrap().iter())
            .find(|record| record.payload == payload && record.holds(handle))
            .cloned();
        let address = match &record {
            Some(record) => self.funding_address(record),
            None => self.address(),
        };
        match self.shows(handle.0, data, &address).await {
            Ok(shown) => Ok(shown == Shown::Carries),
            Err(DaError::StaleSpend(txid)) => {
                if record.is_some() {
                    Ok(false)
                } else {
                    Err(DaError::StaleSpend(txid))
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn tip_height(&self) -> Result<Option<u32>, DaError> {
        Ok(Some(self.backend.tip_height().await?))
    }

    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, DaError> {
        if height > self.backend.tip_height().await? {
            return Ok(None);
        }
        Ok(Some(self.backend.block_hash(height).await?.to_byte_array()))
    }

    /// Build a stateful, pull-based scanner that yields one complete block at a
    /// time starting from `from_height`. See [`AnnexScanner`].
    fn scanner(&self, from_height: u32) -> AnnexScanner {
        AnnexScanner {
            backend: self.backend.clone(),
            marker_prefix: self.marker_prefix.clone(),
            next_height: from_height,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }
}

#[derive(Debug)]
pub enum DaError {
    /// The outputs a publication may spend do not cover it. `inputs` of them,
    /// the largest, hold `available` sats and the publication needs `needed`
    /// for its fee and change; `left_out` more are at the address and are not
    /// spent, each either worth no more than its own input costs or beyond
    /// the [`MAX_INPUTS`] a publication takes.
    InsufficientFunds {
        needed: u64,
        available: u64,
        inputs: usize,
        left_out: usize,
    },
    /// The backend kept listing outputs it also reported as spent.
    StaleUtxos,
    /// The backend shows this transaction and did not return it.
    Unreadable(Txid),
    /// No confirmed output to anchor a new publication on (see
    /// [`Record::anchor`]): it waits for one, as for a block confirming
    /// the change of an earlier one.
    NoAnchor,
    /// Another transaction spent this record's anchor on the best chain, so
    /// none of its attempts can land. It is not moved to other funding.
    AnchorLost(OutPoint),
    /// The publication records could not be read or written.
    State(String),
    /// What the backend has on this transaction is a spend in a block off
    /// the best chain, which may be cached and settles nothing.
    StaleSpend(Txid),
    /// The block the backend returned under this hash does not have it, or
    /// does not commit to its transactions or their witnesses.
    BadBlock(BlockHash),
    /// The transaction the backend has under this txid carries another
    /// payload than the one published in it.
    OtherPayload(Txid),
    InvalidMarkerPrefix(hex::FromHexError),
    /// The marker prefix has this many bytes, more than a txid: none could
    /// start with it.
    MarkerPrefixTooLong(usize),
    MarkerNotFound,
    /// Esplora URL is not `https://`.
    InsecureEsploraUrl,
    /// The backend's mempool takes nothing below `minimum`, above the
    /// policy's `cap`: no publication the policy allows would enter it, so
    /// none is signed until it falls.
    FeeAboveCap {
        minimum: FeeRate,
        cap: FeeRate,
    },
    /// The caller named this payload dead (see
    /// [`NullifierDa::bump_fees`]): its ledger would accept nothing it
    /// carries, so no new transaction is signed for it. One already signed
    /// is still sent.
    DeadPayload,
    /// Payload exceeds the annex size cap.
    DataTooLarge {
        len: usize,
        limit: usize,
    },
    Esplora(esplora_client::Error),
    Rpc(bitcoincore_rpc::Error),
    /// Setting up the watch-only wallet on an RPC backend failed.
    WalletSetup(String),
    /// A broadcast publication was not ingested within the timeout.
    IngestTimeout(Txid),
    /// The backend answered a request for a transaction with another one.
    TxidMismatch(Txid),
    /// The backend listed a transaction in a block and then had no such
    /// transaction: an index behind its own block listing, or a block being
    /// replaced. The scan of that block must be repeated, not completed
    /// without it.
    MissingBlockTransaction {
        txid: Txid,
        block: BlockHash,
    },
    /// A pruned bitcoind no longer has the block at `height`, which the
    /// scan needs: asking again never gets it.
    BlockPruned {
        height: u32,
        block: BlockHash,
    },
}

impl core::fmt::Display for DaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InsufficientFunds {
                needed,
                available,
                inputs,
                left_out,
            } => write!(
                f,
                "insufficient funds: the publication needs {needed} sats and the {inputs} largest \
                 spendable outputs at the publisher address hold {available}; {left_out} more are \
                 not spent (worth no more than an input costs at the publication's fee rate, or \
                 beyond the {MAX_INPUTS} inputs a publication takes)"
            ),
            Self::StaleUtxos => write!(
                f,
                "the backend kept listing outputs that it reports as spent"
            ),
            Self::BadBlock(hash) => {
                write!(f, "the backend's block {hash} does not match its hash")
            }
            Self::NoAnchor => write!(
                f,
                "no confirmed output at the publisher address to anchor a publication on"
            ),

            Self::AnchorLost(anchor) => write!(
                f,
                "the anchor {anchor} of a publication was spent by another transaction"
            ),
            Self::State(error) => write!(f, "publication records: {error}"),
            Self::StaleSpend(txid) => write!(
                f,
                "the backend has {txid} only in a block off the best chain"
            ),
            Self::Unreadable(txid) => {
                write!(f, "the backend shows {txid} but did not return it")
            }
            Self::OtherPayload(txid) => write!(
                f,
                "transaction {txid} is on the backend carrying another payload"
            ),
            Self::InvalidMarkerPrefix(e) => write!(f, "invalid marker prefix hex: {e}"),
            Self::MarkerPrefixTooLong(len) => write!(
                f,
                "marker prefix is {len} bytes; a txid has {DA_MARKER_MAX_BYTES}"
            ),
            Self::DeadPayload => write!(
                f,
                "the ledger would accept nothing this payload carries, so no new transaction is \
                 signed for it"
            ),
            Self::FeeAboveCap { minimum, cap } => write!(
                f,
                "the backend's mempool takes nothing below {minimum}, above the fee cap of {cap}"
            ),
            Self::MarkerNotFound => write!(
                f,
                "exhausted nSequence search without finding a txid matching marker prefix"
            ),
            Self::InsecureEsploraUrl => {
                write!(f, "esplora URL must use https://")
            }
            Self::DataTooLarge { len, limit } => {
                write!(f, "payload is {len} bytes but the limit is {limit}")
            }
            Self::Esplora(e) => write!(f, "esplora: {e}"),
            Self::Rpc(e) => write!(f, "bitcoind rpc: {e}"),
            Self::WalletSetup(e) => write!(f, "watch-only wallet setup: {e}"),
            Self::IngestTimeout(txid) => {
                write!(f, "publication {txid} was not ingested within the timeout")
            }
            Self::TxidMismatch(txid) => {
                write!(
                    f,
                    "the backend answered a request for {txid} with another transaction"
                )
            }
            Self::MissingBlockTransaction { txid, block } => {
                write!(
                    f,
                    "the backend listed {txid} in block {block} but could not return it"
                )
            }
            Self::BlockPruned { height, block } => write!(
                f,
                "bitcoind has pruned block {block} at height {height}, which the scan needs"
            ),
        }
    }
}

impl std::error::Error for DaError {}

/// `RPC_VERIFY_ALREADY_IN_UTXO_SET`: Bitcoin Core has the transaction in a
/// block already.
const RPC_ALREADY_IN_CHAIN: i32 = -27;

/// `RPC_VERIFY_REJECTED`: Bitcoin Core's mempool did not take the
/// transaction.
const RPC_VERIFY_REJECTED: i32 = -26;

impl DaError {
    /// Whether the backend answered a broadcast and did not take the
    /// transaction, as opposed to not being reached. Not that the
    /// transaction is beyond sending: see [`AnnexDa::advance`].
    fn refused(&self) -> bool {
        match self {
            // A rate limit is no answer about the transaction.
            Self::Esplora(esplora_client::Error::HttpResponse { status, .. }) => {
                (400..500).contains(status) && *status != 429
            }
            Self::Rpc(bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(
                error,
            ))) => error.code != RPC_ALREADY_IN_CHAIN,
            _ => false,
        }
    }
}

impl DaError {
    /// Whether Bitcoin Core refused a broadcast for paying less than its
    /// mempool takes now: below its minimum relay or mempool minimum fee
    /// rate (`RPC_VERIFY_REJECTED`, said in words).
    fn underpaid(&self) -> bool {
        match self {
            Self::Rpc(bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(
                error,
            ))) => {
                error.code == RPC_VERIFY_REJECTED
                    && (error.message.contains("min relay fee not met")
                        || error.message.contains("mempool min fee not met"))
            }
            _ => false,
        }
    }

    /// Whether this answer to a broadcast says the transaction is already in
    /// a block.
    fn already_confirmed(&self) -> bool {
        match self {
            Self::Esplora(esplora_client::Error::HttpResponse {
                status: 400,
                message,
            }) => message.contains("already in block chain"),
            Self::Rpc(bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(
                error,
            ))) => error.code == RPC_ALREADY_IN_CHAIN,
            _ => false,
        }
    }
}

impl From<esplora_client::Error> for DaError {
    fn from(e: esplora_client::Error) -> Self {
        Self::Esplora(e)
    }
}

impl From<bitcoincore_rpc::Error> for DaError {
    fn from(e: bitcoincore_rpc::Error) -> Self {
        Self::Rpc(e)
    }
}

/// Successful broadcasts and possibly delivered requests have separate bounds:
/// repeated failures must not displace the change funding the next retry.
#[derive(Debug, Default)]
struct OwnTxids {
    broadcast: VecDeque<Txid>,
    attempted: VecDeque<Txid>,
}

impl OwnTxids {
    fn insert(queue: &mut VecDeque<Txid>, txid: Txid) {
        queue.retain(|held| *held != txid);
        if queue.len() == OWN_TXIDS {
            queue.pop_front();
        }
        queue.push_back(txid);
    }

    fn attempt(&mut self, txid: Txid) {
        Self::insert(&mut self.attempted, txid);
    }

    fn accepted(&mut self, txid: Txid) {
        self.attempted.retain(|held| *held != txid);
        Self::insert(&mut self.broadcast, txid);
    }

    fn contains(&self, txid: &Txid) -> bool {
        self.broadcast.contains(txid) || self.attempted.contains(txid)
    }
}

/// One requested landing of a payload and every transaction signed for it.
///
/// Every attempt's transaction spending the publisher's outputs (the annex
/// transaction, or the commit) spends `anchor` as its first input, so at
/// most one attempt can confirm on any chain. That is what lets a retry send
/// any of them again, or sign another, without risk of paying for a second
/// landing, whatever the backend says. Each attempt keeps all its
/// transactions, so a commit that wins is followed by its own reveal.
#[derive(Clone, Debug)]
struct Record {
    /// Hash of the payload.
    payload: sha256::Hash,
    /// The confirmed output every attempt spends first, and its value.
    anchor: (OutPoint, u64),
    /// Which requested landing of the payload this is (see
    /// [`NullifierDa::publish`]). A record of an earlier one is not carried
    /// on, and keeps what it spends reserved, since one of its attempts may
    /// still land.
    generation: u64,
    /// The lock time of the first attempt; attempt `k` has `lock_base + k`,
    /// so two attempts on the same outputs are two transactions.
    lock_base: u32,
    /// Oldest first, each in broadcast order; the last is the publication.
    attempts: Vec<Arc<Vec<Transaction>>>,
    /// The attempt whose landing the caller last recorded (see
    /// [`NullifierDa::recorded`]), which lets it be pruned once that attempt
    /// is the one that won.
    recorded: Option<Txid>,
    /// The DA height the caller scanned `recorded` at: a record is not
    /// asked about for pruning until that is deep enough.
    scanned: Option<u32>,
}

impl Record {
    /// The txids of the transactions that spend the anchor, by attempt.
    fn spenders(&self) -> Vec<Txid> {
        (self.attempts.iter())
            .map(|attempt| attempt[0].compute_txid())
            .collect()
    }

    /// The attempts whose first transaction is attempt `attempt`'s, newest
    /// first: a commit and the reveals a fee bump signed for it (see
    /// [`AnnexDa::bump`]), or the one attempt otherwise.
    fn siblings(&self, attempt: usize) -> impl Iterator<Item = &Arc<Vec<Transaction>>> {
        let first = self.attempts[attempt][0].compute_txid();
        (self.attempts.iter().rev()).filter(move |attempt| attempt[0].compute_txid() == first)
    }

    /// What its attempts spent that it may spend again, and whether each is
    /// a commit's change: every input but those an attempt's own commit
    /// envelope makes, so the commit change a fee bump's reveal spent (see
    /// [`AnnexDa::bump`]) is one, and the envelope outputs are not.
    fn recoverable(&self) -> Vec<(OutPoint, bool)> {
        let commits: HashSet<Txid> = (self.attempts.iter())
            .filter(|attempt| attempt.len() > 1)
            .map(|attempt| attempt[0].compute_txid())
            .collect();
        let made: HashSet<Txid> = (self.attempts.iter())
            .flat_map(|attempt| attempt.iter().map(Transaction::compute_txid))
            .collect();
        (self.inputs().into_iter())
            .filter_map(|outpoint| {
                let change = commits.contains(&outpoint.txid) && outpoint.vout == 1;
                (change || !made.contains(&outpoint.txid)).then_some((outpoint, change))
            })
            .collect()
    }

    /// Every output an attempt spends.
    fn inputs(&self) -> Vec<OutPoint> {
        (self.attempts.iter())
            .flat_map(|attempt| attempt.iter())
            .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
            .collect()
    }

    /// Whether `handle` names one of its attempts.
    fn holds(&self, handle: &AnnexId) -> bool {
        (self.attempts.iter()).any(|attempt| publication_id(attempt) == *handle)
    }

    /// The funding address's output script when the record was made, as
    /// its first attempt pays it: the annex transaction's change, or the
    /// reveal's output, output 0 of the publication either way. The anchor
    /// and every input beside it were paid to it.
    fn funding_script(&self) -> Option<&::bitcoin::Script> {
        let publication = self.attempts.first()?.last()?;
        Some(publication.output.first()?.script_pubkey.as_script())
    }

    /// The payload the attempts carry: every attempt carries the same.
    fn data(&self) -> Option<Vec<u8>> {
        let attempt = self.attempts.first()?;
        extract_payload(attempt.last()?)
    }
}

/// What became of a reveal [`AnnexDa::resign_reveal`] was to sign.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Resigned {
    /// Signed, saved and sent, under this handle, lifting what it depends
    /// on to this rate.
    Sent(AnnexId, FeeRate),
    /// What it was to spend has changed, or is not this key's: the next
    /// round looks again.
    Stale,
    /// The fee cap leaves no room for it.
    Capped,
    /// No output of the funding address holds these sats, which paying
    /// this rate takes.
    Unfunded(u64, FeeRate),
}

/// Where a record's anchor stands (see [`AnnexDa::advance`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnchorState {
    /// This attempt spends it, pending or confirmed.
    Spent(usize),
    /// Unspent and there: another attempt may be signed on it.
    Open,
    /// Another transaction spent it on the best chain: no attempt can land.
    Lost,
    /// The backend cannot say: handled as [`AnchorState::Open`].
    Waiting,
}

/// The state file's contents.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredRecords {
    version: u32,
    records: Vec<StoredRecord>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredRecord {
    payload: String,
    anchor: String,
    anchor_value: u64,
    generation: u64,
    lock_base: u32,
    /// Each attempt's transactions, consensus-encoded in hex.
    attempts: Vec<Vec<String>>,
    recorded: Option<String>,
    scanned: Option<u32>,
}

fn load_records(path: &Path) -> Result<Option<Vec<Record>>, DaError> {
    let bad = |what: String| DaError::State(format!("{}: {what}", path.display()));
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(bad(error.to_string())),
    };
    let stored: StoredRecords = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if stored.version != STATE_VERSION {
        return Err(bad(format!(
            "format {} where {STATE_VERSION} is read; set the file aside",
            stored.version
        )));
    }
    let records = (stored.records.into_iter())
        .map(|record| {
            let attempts = (record.attempts.iter())
                .map(|attempt| {
                    (attempt.iter())
                        .map(|hex| ::bitcoin::consensus::encode::deserialize_hex(hex))
                        .collect::<Result<Vec<Transaction>, _>>()
                        .map(Arc::new)
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| bad(e.to_string()))?;
            let anchor: OutPoint = record.anchor.parse().map_err(|_| bad("anchor".into()))?;
            if attempts.is_empty() {
                return Err(bad(format!(
                    "the record anchored on {anchor} has no attempts"
                )));
            }
            if let Some(what) = (attempts.iter()).find_map(|attempt| malformed(attempt, anchor)) {
                return Err(bad(format!("an attempt anchored on {anchor} {what}")));
            }
            // The record is found by its payload, and answers for it: every
            // signed attempt must carry those bytes.
            let payload: sha256::Hash = record.payload.parse().map_err(|_| bad("payload".into()))?;
            if !(attempts.iter()).all(|attempt| {
                (attempt.last().and_then(extract_payload))
                    .is_some_and(|data| sha256::Hash::hash(&data) == payload)
            }) {
                return Err(bad(format!(
                    "an attempt anchored on {anchor} does not carry the record's payload"
                )));
            }
            if record.recorded.is_some() != record.scanned.is_some() {
                return Err(bad(format!(
                    "the record anchored on {anchor} has a recorded carrier without its scan height, or the other way round"
                )));
            }
            let recorded = match record.recorded {
                Some(txid) => {
                    let txid: Txid = txid.parse().map_err(|_| bad("recorded".into()))?;
                    if !(attempts.iter()).any(|attempt| publication_id(attempt).0 == txid) {
                        return Err(bad(format!(
                            "the record anchored on {anchor} recorded {txid}, not one of its attempts"
                        )));
                    }
                    Some(txid)
                }
                None => None,
            };
            Ok(Record {
                payload,
                anchor: (anchor, record.anchor_value),
                generation: record.generation,
                lock_base: record.lock_base,
                attempts,
                recorded,
                scanned: record.scanned,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Records are found by anchor and by payload and generation: two with
    // the same would let an attempt be added to the wrong one.
    let mut anchors = HashSet::new();
    let mut landings = HashSet::new();
    for record in &records {
        if !anchors.insert(record.anchor.0) {
            return Err(bad(format!(
                "two records are anchored on {}",
                record.anchor.0
            )));
        }
        if !landings.insert((record.payload, record.generation)) {
            return Err(bad(format!(
                "two records are of payload {} generation {}",
                record.payload, record.generation
            )));
        }
    }
    Ok(Some(records))
}

/// What makes `attempt` other than one [`AnnexDa`] signs on `anchor`, if
/// anything: an annex transaction, or a commit and the reveal of its output
/// 0, the first spending `anchor` as its first input.
fn malformed(attempt: &[Transaction], anchor: OutPoint) -> Option<&'static str> {
    let Some(first) = attempt.first() else {
        return Some("has no transactions");
    };
    if attempt.len() > 2 {
        return Some("has more than a commit and its reveal");
    }
    if first.input.first().map(|input| input.previous_output) != Some(anchor) {
        return Some("does not spend its anchor first");
    }
    if let [commit, reveal] = attempt
        && (reveal.input.first()).map(|input| input.previous_output)
            != Some(OutPoint::new(commit.compute_txid(), 0))
    {
        return Some("has a reveal of another commit");
    }
    None
}

fn save_records(path: &Path, records: &[Record]) -> Result<(), DaError> {
    use std::io::Write;
    let stored = StoredRecords {
        version: STATE_VERSION,
        records: (records.iter())
            .map(|record| StoredRecord {
                payload: record.payload.to_string(),
                anchor: record.anchor.0.to_string(),
                anchor_value: record.anchor.1,
                generation: record.generation,
                lock_base: record.lock_base,
                attempts: (record.attempts.iter())
                    .map(|attempt| {
                        (attempt.iter())
                            .map(::bitcoin::consensus::encode::serialize_hex)
                            .collect()
                    })
                    .collect(),
                recorded: record.recorded.map(|txid| txid.to_string()),
                scanned: record.scanned,
            })
            .collect(),
    };
    let io = |e: std::io::Error| DaError::State(format!("{}: {e}", path.display()));
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temporary).map_err(io)?;
    file.write_all(&serde_json::to_vec(&stored).expect("records serialise"))
        .map_err(io)?;
    file.sync_all().map_err(io)?;
    std::fs::rename(&temporary, path).map_err(io)?;
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(io)?;
    }
    Ok(())
}

/// What the backend has under a publication's txid (see
/// [`AnnexDa::shows`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// A transaction carrying the payload.
    Carries,
    /// A transaction carrying another payload, or none.
    Other,
    /// Nothing: the backend establishes it has no such transaction.
    Absent,
}

/// Reads the transactions of one block for a scan: on esplora the whole
/// block, once, checked against its hash and commitments (see
/// [`BitcoinNetwork::verified_block`]); on an RPC backend each transaction
/// by itself, by the block's hash.
#[derive(Default)]
struct BlockReader {
    /// The block's transactions by txid, once read; `None` until then.
    transactions: Option<HashMap<Txid, Transaction>>,
}

impl BlockReader {
    async fn transaction(
        &mut self,
        backend: &BitcoinNetwork,
        txid: Txid,
        hash: &BlockHash,
    ) -> Result<Option<Transaction>, DaError> {
        if !matches!(backend, BitcoinNetwork::MutinynetEsplora(_)) {
            return backend.transaction(txid, Some(hash)).await;
        }
        if self.transactions.is_none() {
            // A block the backend does not return yet is read again next
            // time: nothing is kept.
            let Some(block) = backend.verified_block(hash).await? else {
                return Ok(None);
            };
            self.transactions = Some(
                (block.txdata.into_iter())
                    .map(|tx| (tx.compute_txid(), tx))
                    .collect(),
            );
        }
        let transactions = self.transactions.as_ref().expect("read above");
        Ok(transactions.get(&txid).cloned())
    }
}

/// The handle of a publication: its last transaction.
fn publication_id(txs: &[Transaction]) -> AnnexId {
    AnnexId(txs.last().expect("at least one transaction").compute_txid())
}

/// Choose the outputs a publication spends from `candidates`, each
/// `(outpoint, sats)`: `required`, if given, first whatever its value, then
/// the largest of those worth more than an input costs at `fee_rate`, as
/// few as fund the transaction at that rate, at most [`MAX_INPUTS`] and
/// fewer if the transaction would pass [`MAX_STANDARD_TX_WEIGHT`]. `weight`
/// is the signed transaction's weight with the given inputs, and `outputs`
/// what its outputs other than the fee must hold.
///
/// Taking only what it needs leaves the other confirmed outputs to the
/// publications after it: each new record needs a confirmed anchor of its
/// own (see [`Record`]), so one that swept them all would hold up the rest
/// of a flush until its change confirmed. Small outputs are therefore left
/// where they are rather than swept up.
///
/// The publisher address is public, so the choice must hold up against
/// outputs a stranger sends it. Their number cannot push the transaction
/// past a standard weight, or make the marker search hash a larger one: the
/// bound is on inputs, not on what the address holds. Nor can they displace
/// the publisher's funds, which only larger outputs would, and those add to
/// what a publication can spend. Each output taken pays for more than its own
/// input, so the largest are also the most a publication can raise, and one
/// they do not fund cannot be funded: the error says so and no oversized
/// transaction is built.
///
/// The order is a total one, by value and then outpoint, so the same outputs
/// give the same inputs: a publication built again from an unchanged listing
/// is the same transaction, not a second one in conflict with the first.
fn select_inputs(
    mut candidates: Vec<(OutPoint, u64)>,
    required: Option<(OutPoint, u64)>,
    outputs: u64,
    fee_rate: FeeRate,
    weight: impl Fn(&[(OutPoint, u64)]) -> u64,
) -> Result<Vec<(OutPoint, u64)>, DaError> {
    let listed = candidates.len() + usize::from(required.is_some());
    let input_cost = fee_rate.fee(INPUT_VSIZE);
    candidates.retain(|(outpoint, sats)| {
        *sats > input_cost && required.is_none_or(|required| required.0 != *outpoint)
    });
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    // A required input (an anchor) comes first and is never dropped.
    let mut inputs: Vec<(OutPoint, u64)> = required.into_iter().collect();
    let mut rest = candidates.into_iter();
    let needed = |inputs: &[(OutPoint, u64)]| fee_rate.fee_for_weight(weight(inputs)) + outputs;
    loop {
        if !inputs.is_empty() && total_sats(&inputs) >= needed(&inputs) {
            return Ok(inputs);
        }
        let Some(next) = rest.next() else { break };
        inputs.push(next);
        if inputs.len() > MAX_INPUTS || weight(&inputs) > MAX_STANDARD_TX_WEIGHT {
            inputs.pop();
            break;
        }
    }
    // With nothing to spend, report what one input would have to hold.
    let needed = match inputs.is_empty() {
        true => fee_rate.fee_for_weight(weight(&inputs) + INPUT_WEIGHT) + outputs,
        false => needed(&inputs),
    };
    Err(DaError::InsufficientFunds {
        needed,
        available: total_sats(&inputs),
        inputs: inputs.len(),
        left_out: listed - inputs.len(),
    })
}

/// The value of `utxos` together.
fn total_sats(utxos: &[(OutPoint, u64)]) -> u64 {
    utxos
        .iter()
        .fold(0u64, |total, (_, sats)| total.saturating_add(*sats))
}

/// [`DaError::InsufficientFunds`] for a transaction spending all of `utxos`
/// that needs `needed` sats.
fn insufficient(needed: u64, utxos: &[(OutPoint, u64)]) -> DaError {
    DaError::InsufficientFunds {
        needed,
        available: total_sats(utxos),
        inputs: utxos.len(),
        left_out: 0,
    }
}

/// An unsigned transaction spending `utxos` by key path into `output`.
fn key_spend(version: Version, utxos: &[(OutPoint, u64)], output: Vec<TxOut>) -> Transaction {
    Transaction {
        version,
        lock_time: LockTime::Blocks(Height::ZERO),
        input: utxos
            .iter()
            .map(|(outpoint, _)| TxIn {
                previous_output: *outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            })
            .collect(),
        output,
    }
}

/// The outputs a publication may spend: the confirmed ones, and the
/// unconfirmed ones whose transaction is in `own`. Anyone can pay to the
/// publisher address, and a payment still in the mempool can be replaced by
/// its sender, which would evict a publication built on it.
fn confirmed_or_own(
    utxos: Vec<(OutPoint, u64, bool)>,
    own: &OwnTxids,
) -> Vec<(OutPoint, u64, bool)> {
    utxos
        .into_iter()
        .filter(|(outpoint, _, confirmed)| *confirmed || own.contains(&outpoint.txid))
        .collect()
}

/// Whether `txid`'s displayed (big-endian) form starts with `marker`. An empty
/// marker matches everything. Mirrors the byte order used by `mine_nsequence`.
fn txid_matches_marker(txid: &Txid, marker: &[u8]) -> bool {
    if marker.is_empty() {
        return true;
    }
    let mut bytes = txid.to_byte_array();
    bytes.reverse();
    bytes.starts_with(marker)
}

/// A publication read back from its transaction: which carrier held it, the
/// framing around the payload in order, and the payload itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Carried {
    pub carrier: Carrier,
    /// Present only when a Bitcoin transaction supplied these bytes.
    pub witness: Option<WitnessElement>,
    pub framing: Vec<FramingPart>,
    pub payload: Vec<u8>,
    /// The carrying element's length: the annex, or the envelope leaf script.
    pub bytes: usize,
}

/// The carrying element of input 0's witness, exactly as read from Bitcoin.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WitnessElement {
    pub witness_index: usize,
    pub witness_hex: String,
}

/// One element of what surrounds a payload on-chain, in transaction order.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FramingPart {
    /// The annex prefix byte.
    AnnexPrefix { hex: String },
    /// The annex data tag; the payload follows it.
    AnnexTag { hex: String },
    /// The script's signature operand, directly before the leaf script.
    Signature { hex: String },
    /// The envelope leaf script's key.
    Key { hex: String },
    /// One of the leaf script's opcodes.
    Op { name: &'static str },
    /// The envelope's protocol tag push.
    EnvelopeTag { hex: String },
    /// The contents of a push, measured in bytes from the start of the script.
    Data { bytes: usize, offset: usize },
    /// The control block, directly after the leaf script.
    ControlBlock { hex: String },
}

fn data_annex(witness: &Witness) -> Option<&[u8]> {
    witness
        .taproot_annex()
        .filter(|annex| annex.starts_with(&[ANNEX_PREFIX, ANNEX_DATA_TAG]))
}

fn leaf_script(witness: &Witness) -> Option<&Script> {
    witness
        .taproot_leaf_script()
        .filter(|leaf| leaf.version == LeafVersion::TapScript)
        .map(|leaf| leaf.script)
}

/// Read our publication from a transaction's input 0: its annex, if it
/// carries our framing (`ANNEX_PREFIX || ANNEX_DATA_TAG || data`), else its
/// leaf script, if that is our [`envelope`]. Returns `None` for anything
/// else. Publications are identified by their txid marker prefix (see the
/// scanner); neither carrier is versioned itself.
fn carried(tx: &Transaction) -> Option<Carried> {
    let witness = &tx.input.first()?.witness;
    if let Some(annex) = data_annex(witness) {
        return Some(Carried {
            carrier: Carrier::Annex,
            witness: Some(WitnessElement {
                witness_index: witness.len() - 1,
                witness_hex: hex::encode(annex),
            }),
            framing: vec![
                FramingPart::AnnexPrefix {
                    hex: hex::encode([annex[0]]),
                },
                FramingPart::AnnexTag {
                    hex: hex::encode([annex[1]]),
                },
            ],
            payload: annex[2..].to_vec(),
            bytes: annex.len(),
        });
    }
    let script = leaf_script(witness)?;
    let envelope = envelope::parse(script)?;
    let witness_index = witness.len() - 2 - usize::from(witness.taproot_annex().is_some());
    let op = |name| FramingPart::Op { name };
    let mut framing = Vec::new();
    if let Some(signature_index) = witness_index.checked_sub(1) {
        framing.push(FramingPart::Signature {
            hex: hex::encode(witness.nth(signature_index)?),
        });
    }
    framing.extend([
        FramingPart::Key {
            hex: hex::encode(envelope.key),
        },
        op("OP_CHECKSIG"),
        op("OP_FALSE"),
        op("OP_IF"),
        FramingPart::EnvelopeTag {
            hex: hex::encode(envelope::TAG),
        },
    ]);
    framing.extend(envelope.pushes.iter().map(|push| FramingPart::Data {
        bytes: push.len(),
        offset: push.start,
    }));
    framing.push(op("OP_ENDIF"));
    framing.push(FramingPart::ControlBlock {
        hex: hex::encode(witness.taproot_control_block()?),
    });
    Some(Carried {
        carrier: Carrier::Witness,
        witness: Some(WitnessElement {
            witness_index,
            witness_hex: hex::encode(script.as_bytes()),
        }),
        framing,
        payload: envelope.payload(),
        bytes: script.len(),
    })
}

/// Recover our payload from a transaction, from either carrier.
fn extract_payload(tx: &Transaction) -> Option<Vec<u8>> {
    let witness = &tx.input.first()?.witness;
    if let Some(annex) = data_annex(witness) {
        return Some(annex[2..].to_vec());
    }
    envelope::parse(leaf_script(witness)?).map(|envelope| envelope.payload())
}

/// Sign every input of `tx` as a Taproot key-path spend. Input 0 carries the
/// data annex (`annex_bytes`); the rest are plain key-path spends.
fn sign_all_inputs(
    tx: &mut Transaction,
    prev_outs: &[TxOut],
    annex_bytes: &[u8],
    keypair: &secp256k1::Keypair,
) {
    taproot_key_spend_sign(tx, 0, prev_outs, Some(annex_bytes), keypair);
    for idx in 1..prev_outs.len() {
        taproot_key_spend_sign(tx, idx, prev_outs, None, keypair);
    }
}

/// Sign a key-path Taproot spend on input `idx` of `tx`, populating its witness
/// with the Schnorr signature and, if `annex_bytes` is given, the annex. The
/// signature commits to the annex per BIP-341, so it must be included in the
/// sighash here.
pub(crate) fn taproot_key_spend_sign(
    tx: &mut Transaction,
    idx: usize,
    prev_outs: &[TxOut],
    annex_bytes: Option<&[u8]>,
    keypair: &secp256k1::Keypair,
) {
    let annex = annex_bytes.map(|b| Annex::new(b).expect("annex begins with 0x50"));
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_signature_hash(
            idx,
            &Prevouts::All(prev_outs),
            annex,
            None,
            TapSighashType::Default,
        )
        .unwrap();
    let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
    let tweaked = keypair.tap_tweak(SECP256K1, None).to_keypair();
    let sig = SECP256K1.sign_schnorr(&msg, &tweaked);
    let witness = cache.witness_mut(idx).unwrap();
    witness.clear();
    witness.push(sig.as_ref());
    if let Some(b) = annex_bytes {
        witness.push(b);
    }
}

/// Sign input 0 of `tx` as a script-path spend through the envelope leaf
/// `script`, populating its witness with the Schnorr signature, the script
/// and its control block. The leaf checks the untweaked key. `prev_outs` are
/// what every input of `tx` spends, input 0's first.
fn taproot_script_spend_sign(
    tx: &mut Transaction,
    prev_outs: &[TxOut],
    script: &ScriptBuf,
    control_block: &ControlBlock,
    keypair: &secp256k1::Keypair,
) {
    let leaf_hash = TapLeafHash::from_script(script, LeafVersion::TapScript);
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(prev_outs),
            leaf_hash,
            TapSighashType::Default,
        )
        .unwrap();
    let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
    let sig = SECP256K1.sign_schnorr(&msg, keypair);
    let witness = cache.witness_mut(0).unwrap();
    witness.clear();
    witness.push(sig.as_ref());
    witness.push(script.as_bytes());
    witness.push(control_block.serialize());
}

/// Mine `tx`'s `nSequence` (input 0) until its txid begins with
/// `target_prefix`, leaving the matching sequence in place. If `target_prefix`
/// is empty, returns immediately with `nSequence` untouched.
///
/// The caller signs afterwards: `compute_txid` does not depend on the witness,
/// so we can search nonces without signing, then sign once over the chosen
/// sequence.
///
/// Returns `true` on success, `false` if `max_attempts` was exhausted without
/// finding a matching txid.
fn mine_nsequence(tx: &mut Transaction, target_prefix: &[u8], max_attempts: u32) -> bool {
    if target_prefix.is_empty() {
        return true;
    }
    for nonce in 0..max_attempts {
        tx.input[0].sequence = Sequence(nonce);
        // Match the *displayed* txid (big-endian). `Txid` stores its bytes in
        // reverse of the hex shown by explorers, so reverse before comparing —
        // otherwise the marker would land at the end of the displayed txid.
        let mut txid = tx.compute_txid().to_byte_array();
        txid.reverse();
        if txid.starts_with(target_prefix) {
            return true;
        }
    }
    false
}

/// Weight of the publication transaction once signed. The transaction is
/// passed with empty witnesses, so `tx.weight()` is the non-witness weight (no
/// segwit marker/flag). We add: the 2-WU segwit marker+flag, input 0's
/// key-spend-with-annex witness, and a plain key-spend witness for every
/// other input.
fn annex_weight(tx: &Transaction, annex_len: usize) -> u64 {
    let annex_len = annex_len as u64;
    let mut weight = tx.weight().to_wu();
    weight += 2; // segwit marker + flag, 1 WU each
    // input 0: 1 (stack count=2) + 1 (sig len) + 64 (sig)
    //          + compact_size(annex_len) + annex_len
    weight += 1 + 1 + 64 + compact_size_len(annex_len) + annex_len;
    // remaining inputs: plain key-spend witness
    weight += KEY_SPEND_WITNESS_WEIGHT.to_wu() * (tx.input.len() as u64).saturating_sub(1);
    weight
}

/// Weight of the commit transaction once signed, passed with empty witnesses
/// like [`annex_weight`]: every input a plain key-path spend.
fn commit_weight(tx: &Transaction) -> u64 {
    tx.weight().to_wu()
        + 2 // segwit marker + flag
        + KEY_SPEND_WITNESS_WEIGHT.to_wu() * tx.input.len() as u64
}

/// Weight of the reveal transaction once signed, passed with empty
/// witnesses: input 0 spends the envelope leaf `script` by script path, and
/// any other input, which a fee bump adds, is a plain key-path spend.
fn reveal_weight(tx: &Transaction, script: &ScriptBuf, control_block: &ControlBlock) -> u64 {
    let script_len = script.len() as u64;
    let control_len = control_block.size() as u64;
    let mut weight = tx.weight().to_wu();
    weight += 2; // segwit marker + flag, 1 WU each
    // 1 (stack count=3) + 1 (sig len) + 64 (sig)
    //   + compact_size(script_len) + script_len
    //   + compact_size(control_len) + control_len
    weight += 1 + 1 + 64;
    weight += compact_size_len(script_len) + script_len;
    weight += compact_size_len(control_len) + control_len;
    weight += KEY_SPEND_WITNESS_WEIGHT.to_wu() * (tx.input.len() as u64).saturating_sub(1);
    weight
}

/// Byte length of a Bitcoin compact-size (varint) encoding of `n`.
fn compact_size_len(n: u64) -> u64 {
    if n < 253 {
        1
    } else if n <= 0xffff {
        3
    } else if n <= 0xffff_ffff {
        5
    } else {
        9
    }
}

/// Test-only support shared by every network test in the crate (the DA-layer
/// tests below and the publisher's integration tests).
#[cfg(test)]
pub(crate) mod test_support {
    use std::str::FromStr;
    use std::sync::LazyLock;

    use super::*;

    /// Shared publisher wallet for the ignored network tests. cargo runs tests
    /// in parallel, so all network tests must share one [`AnnexDa`] — its
    /// `publish_lock` then serializes their publishes, preventing them from
    /// double-spending the same wallet. (Test-only key — anyone with this hex
    /// can spend the publisher's funds; only ever fund it on Mutinynet.)
    /// The shared test wallet key (see [`shared_da`]).
    pub(crate) fn shared_test_key() -> SecretKey {
        SecretKey::from_str("1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef")
            .expect("hardcoded test key parses")
    }

    pub(crate) fn shared_da() -> &'static AnnexDa {
        static DA: LazyLock<AnnexDa> = LazyLock::new(|| {
            AnnexDa::new(
                shared_test_key(),
                BitcoinNetwork::mutinynet_esplora().expect("hosted esplora URL validates"),
                "4242",
                Carrier::Annex,
            )
            .expect("config validates")
        });
        &DA
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::shared_da;
    use super::*;
    use std::str::FromStr;

    /// On esplora a publication pays the floor, whatever the cap, and the
    /// backend, which has no estimate, is neither asked nor said to lack
    /// one.
    #[tokio::test]
    async fn esplora_pays_the_floor_silently() {
        let policy = FeePolicy {
            floor: FeeRate::from_sat_per_kvb(2_000),
            cap: FeeRate::from_sat_per_kvb(10_000),
            ..FeePolicy::FIXED_MIN_RELAY
        };
        assert!(!policy.fixed());
        let da = AnnexDa::new(
            test_key(),
            BitcoinNetwork::mutinynet_esplora_at("https://127.0.0.1:1").unwrap(),
            "",
            Carrier::Annex,
        )
        .unwrap()
        .with_fees(policy);
        assert_eq!(da.fee_rate().await.unwrap(), policy.floor);
        assert_eq!(*da.fee_note.lock().unwrap(), None);
    }

    /// The mempool minimum is met, and one above the cap refused, whether
    /// or not an estimate was asked for or answered: a fixed policy asks for
    /// none, and a failed estimate leaves the floor or the minimum.
    #[test]
    fn the_mempool_minimum_binds_without_an_estimate() {
        let rate = |sat_per_vb: u64| FeeRate::from_sat_per_kvb(sat_per_vb * 1000);
        let pool = |min: u64| {
            Ok(MempoolFees {
                mempool_min: Some(rate(min)),
                incremental: Some(FeeRate::MIN_RELAY),
            })
        };
        fn failed<T>() -> Result<T, DaError> {
            Err(DaError::WalletSetup("unanswered".to_string()))
        }
        let fixed = offline_da("").with_fees(FeePolicy::FIXED_MIN_RELAY);
        assert_eq!(fixed.rate_from(Ok(None), pool(1)).unwrap(), rate(1));
        assert!(matches!(
            fixed.rate_from(Ok(None), pool(5)),
            Err(DaError::FeeAboveCap { minimum, cap })
                if minimum == rate(5) && cap == FeeRate::MIN_RELAY
        ));
        let ranged = offline_da("").with_fees(FeePolicy {
            floor: rate(1),
            cap: rate(10),
            ..FeePolicy::FIXED_MIN_RELAY
        });
        assert_eq!(ranged.rate_from(failed(), pool(5)).unwrap(), rate(5));
        assert!(matches!(
            ranged.rate_from(failed(), pool(11)),
            Err(DaError::FeeAboveCap { .. })
        ));
        assert_eq!(
            ranged.rate_from(Ok(Some(rate(3))), failed()).unwrap(),
            rate(3)
        );
        assert_eq!(ranged.rate_from(failed(), failed()).unwrap(), rate(1));
    }

    fn test_key() -> SecretKey {
        SecretKey::from_str("1111111111111111111111111111111111111111111111111111111111111111")
            .unwrap()
    }

    /// A regtest-network `AnnexDa` for offline tests (tx building,
    /// framing, fee estimation); no backend calls are ever made.
    fn offline_da(marker_prefix: &str) -> AnnexDa {
        AnnexDa::new(
            test_key(),
            BitcoinNetwork::regtest(crate::da::network::RpcConfig::new("http://127.0.0.1:18443")),
            marker_prefix,
            Carrier::Annex,
        )
        .unwrap()
    }

    fn fake_utxos(n: usize) -> Vec<(OutPoint, u64)> {
        (0..n)
            .map(|i| (OutPoint::new(Txid::all_zeros(), i as u32), 100_000_000))
            .collect()
    }

    /// A mock esplora whose chain is one block, at every height, listing
    /// `listed`. It returns that block, holding `tx`, only once `indexed` is
    /// set, and no other transaction at all. Returns the backend, the block's hash and the
    /// server task.
    async fn one_block_esplora(
        listed: Vec<Txid>,
        tx: &Transaction,
        indexed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (
        BitcoinNetwork,
        BlockHash,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use axum::{Router, extract::Path, http::StatusCode, routing::get};
        use std::sync::atomic::Ordering;
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();

        // The block holds `tx` beside a coinbase of its own; `listed` is
        // what the backend says it holds.
        let block = block_of(tx);
        let header = block.header;
        let hash = block.block_hash();
        let raw = ::bitcoin::consensus::encode::serialize(&block);
        let listed = serde_json::to_string(&listed).unwrap();
        let app = Router::new()
            .route("/blocks/tip/height", get(|| async { "7" }))
            .route(
                "/block-height/{height}",
                get(move || async move { hash.to_string() }),
            )
            .route(
                "/block/{hash}",
                get(move || async move {
                    axum::Json(serde_json::json!({
                        "id": hash,
                        "height": 7,
                        "version": header.version.to_consensus(),
                        "timestamp": header.time,
                        "tx_count": 2,
                        "size": 0,
                        "weight": 0,
                        "merkle_root": header.merkle_root,
                        "previousblockhash": header.prev_blockhash,
                        "mediantime": header.time,
                        "nonce": header.nonce,
                        "bits": header.bits.to_consensus(),
                        "difficulty": 1.0,
                    }))
                }),
            )
            .route(
                "/block/{hash}/txids",
                get(move || {
                    let listed = listed.clone();
                    async move { listed }
                }),
            )
            .route(
                "/block/{asked}/raw",
                get(move |Path(asked): Path<BlockHash>| {
                    let (indexed, raw) = (indexed.clone(), raw.clone());
                    counted.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if asked == hash && indexed.load(Ordering::SeqCst) {
                            (StatusCode::OK, raw)
                        } else {
                            (StatusCode::NOT_FOUND, b"Block not found".to_vec())
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend =
            crate::da::network::test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (backend, hash, server, reads)
    }

    /// A block lists a marker transaction that the backend then answers 404
    /// for (esplora's block listing ahead of its transaction index). Skipping
    /// it would complete the block without its publication, for good: the
    /// scan fails instead, the cursor stays, and the retry reads it.
    #[tokio::test]
    async fn a_listed_transaction_the_backend_cannot_return_is_retried() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tx = offline_da("")
            .builder()
            .build_annex_tx(b"payload", fake_utxos(1))
            .unwrap();
        let txid = tx.compute_txid();
        let indexed = Arc::new(AtomicBool::new(false));
        let (backend, hash, server, _) = one_block_esplora(vec![txid], &tx, indexed.clone()).await;
        let mut scanner = AnnexScanner {
            backend,
            marker_prefix: Vec::new(),
            next_height: 7,
            poll_interval: Duration::from_millis(1),
        };

        let missing = scanner.try_next_block().await;
        assert!(
            matches!(
                missing,
                Err(DaError::MissingBlockTransaction { txid: t, block }) if t == txid && block == hash
            ),
            "a listed transaction the backend lacks must fail the scan, got {missing:?}"
        );
        assert_eq!(scanner.next_height, 7, "the cursor must not pass the block");

        indexed.store(true, Ordering::SeqCst);
        let block = scanner.try_next_block().await.unwrap().unwrap();
        assert_eq!(block.height, 7);
        assert_eq!(block.publications.len(), 1);
        assert_eq!(block.publications[0].handle, AnnexId(txid));
        assert_eq!(block.publications[0].data, b"payload");
        assert_eq!(scanner.next_height, 8);
        server.abort();
    }

    /// Bitcoin Core never returns the genesis block's coinbase
    /// (`getrawtransaction` answers -5 for it for good), and with an empty
    /// marker every txid matches. A scan from height 0 must get past it: the
    /// coinbase is not fetched, since it cannot carry a publication. Any
    /// other transaction listed there is still one the scan waits for.
    #[tokio::test]
    async fn a_scan_from_genesis_does_not_wait_for_its_coinbase() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tx = offline_da("")
            .builder()
            .build_annex_tx(b"payload", fake_utxos(1))
            .unwrap();
        let coinbase = Txid::from_byte_array([0xc0; 32]);
        let scanner = |backend| AnnexScanner {
            backend,
            marker_prefix: Vec::new(),
            next_height: 0,
            poll_interval: Duration::from_millis(1),
        };

        // The genesis block as it is: its coinbase alone, never returned.
        let never = Arc::new(AtomicBool::new(false));
        let (backend, _, server, _) = one_block_esplora(vec![coinbase], &tx, never).await;
        let mut genesis = scanner(backend);
        let block = genesis.try_next_block().await.unwrap().unwrap();
        assert_eq!((block.height, block.publications.len()), (0, 0));
        assert_eq!(genesis.next_height, 1);
        // The same listing at any other height is a missing transaction.
        assert!(matches!(
            genesis.try_next_block().await,
            Err(DaError::MissingBlockTransaction { txid, .. }) if txid == coinbase
        ));
        assert_eq!(genesis.next_height, 1);
        server.abort();

        // Only the coinbase is excused: a later transaction in block 0 is
        // waited for like any other.
        let indexed = Arc::new(AtomicBool::new(false));
        let listed = vec![coinbase, tx.compute_txid()];
        let (backend, _, server, _) = one_block_esplora(listed, &tx, indexed.clone()).await;
        let mut genesis = scanner(backend);
        assert!(matches!(
            genesis.try_next_block().await,
            Err(DaError::MissingBlockTransaction { txid, .. }) if txid == tx.compute_txid()
        ));
        assert_eq!(genesis.next_height, 0);
        indexed.store(true, Ordering::SeqCst);
        let block = genesis.try_next_block().await.unwrap().unwrap();
        assert_eq!(block.publications.len(), 1);
        assert_eq!(genesis.next_height, 1);
        server.abort();
    }

    /// Only Bitcoin Core's answer for a pruned block is one that asking
    /// again never changes; one it has not downloaded yet may come.
    #[test]
    fn a_pruned_block_is_told_from_one_not_yet_there() {
        let answer = |code, message: &str| {
            DaError::Rpc(bitcoincore_rpc::Error::JsonRpc(
                bitcoincore_rpc::jsonrpc::Error::Rpc(bitcoincore_rpc::jsonrpc::error::RpcError {
                    code,
                    message: message.into(),
                    data: None,
                }),
            ))
        };
        assert!(pruned(&answer(-1, "Block not available (pruned data)")));
        assert!(!pruned(&answer(
            -1,
            "Block not available (not fully downloaded)"
        )));
        assert!(!pruned(&answer(-5, "Block not found")));
        let block = BlockHash::from_byte_array([1; 32]);
        let error = DaError::BlockPruned { height: 7, block };
        assert_eq!(<AnnexDa as NullifierDa>::pruned_height(&error), Some(7));
        assert_eq!(
            <AnnexDa as NullifierDa>::pruned_height(&DaError::NoAnchor),
            None
        );
    }

    #[test]
    fn failed_broadcasts_preserve_accepted_change_and_ambiguous_attempts() {
        let txid = |n: u8| Txid::from_byte_array([n; 32]);
        let mut own = OwnTxids::default();
        own.accepted(txid(0));
        for _ in 0..OWN_TXIDS * 2 {
            own.attempt(txid(1));
        }
        assert_eq!(own.attempted.len(), 1);
        for n in 2..=OWN_TXIDS as u8 + 2 {
            own.attempt(txid(n));
        }
        assert_eq!(own.attempted.len(), OWN_TXIDS);
        let change = OutPoint::new(txid(0), 0);
        let ambiguous = OutPoint::new(txid(OWN_TXIDS as u8 + 2), 0);
        assert_eq!(
            confirmed_or_own(
                vec![(change, 100_000, false), (ambiguous, 50_000, false)],
                &own
            ),
            vec![(change, 100_000, false), (ambiguous, 50_000, false)]
        );
        own.accepted(ambiguous.txid);
        assert!(!own.attempted.contains(&ambiguous.txid));
        assert!(own.broadcast.contains(&ambiguous.txid));
    }

    /// Attempts that share a commit, as a fee bump's do, are one spender of
    /// the anchor: the newest answers for it, then the older ones, and an
    /// attempt on another commit is not among them.
    #[test]
    fn a_fee_bump_shares_its_commit_with_the_attempt_it_raises() {
        let tx = |lock: u32, spends: OutPoint| Transaction {
            version: Version::TWO,
            lock_time: LockTime::Blocks(Height::from_consensus(lock).unwrap()),
            input: vec![TxIn {
                previous_output: spends,
                ..TxIn::default()
            }],
            output: vec![],
        };
        let anchor = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let (first, other) = (tx(0, anchor), tx(1, anchor));
        let reveal =
            |commit: &Transaction, lock: u32| tx(lock, OutPoint::new(commit.compute_txid(), 0));
        let attempts = vec![
            Arc::new(vec![first.clone(), reveal(&first, 0)]),
            Arc::new(vec![other.clone(), reveal(&other, 0)]),
            Arc::new(vec![first.clone(), reveal(&first, 1)]),
        ];
        let record = Record {
            payload: sha256::Hash::hash(b"batch"),
            anchor: (anchor, 1_000),
            generation: 0,
            lock_base: 0,
            attempts: attempts.clone(),
            recorded: None,
            scanned: None,
        };
        let spenders = record.spenders();
        let newest = spenders
            .iter()
            .rposition(|txid| *txid == first.compute_txid());
        assert_eq!(newest, Some(2));
        let siblings: Vec<_> = record.siblings(2).cloned().collect();
        assert_eq!(siblings, vec![attempts[2].clone(), attempts[0].clone()]);
        assert_eq!(record.siblings(0).count(), 2);
        let alone: Vec<_> = record.siblings(1).cloned().collect();
        assert_eq!(alone, vec![attempts[1].clone()]);
        for attempt in &attempts {
            assert_eq!(malformed(attempt, anchor), None);
        }
    }

    /// What a record's attempts spent and it may offer again once a
    /// wallet stops listing it: the inputs beside its anchors, and the
    /// commit change a fee bump's reveal spent, which may be pending with
    /// its commit; never a commit's envelope output.
    #[test]
    fn the_change_a_bump_spent_is_recoverable() {
        let tx = |lock: u32, spends: &[OutPoint]| Transaction {
            version: Version::TWO,
            lock_time: LockTime::Blocks(Height::from_consensus(lock).unwrap()),
            input: (spends.iter())
                .map(|spends| TxIn {
                    previous_output: *spends,
                    ..TxIn::default()
                })
                .collect(),
            output: vec![],
        };
        let outpoint = |n: u8| OutPoint::new(Txid::from_byte_array([n; 32]), 0);
        let (anchor, beside, other) = (outpoint(7), outpoint(8), outpoint(9));
        let commit = tx(0, &[anchor, beside]);
        let envelope = OutPoint::new(commit.compute_txid(), 0);
        let change = OutPoint::new(commit.compute_txid(), 1);
        let again = tx(1, &[anchor, other]);
        let record = Record {
            payload: sha256::Hash::hash(b"batch"),
            anchor: (anchor, 1_000),
            generation: 0,
            lock_base: 0,
            attempts: vec![
                Arc::new(vec![commit.clone(), tx(0, &[envelope])]),
                Arc::new(vec![commit.clone(), tx(1, &[envelope, change])]),
                Arc::new(vec![
                    again.clone(),
                    tx(0, &[OutPoint::new(again.compute_txid(), 0)]),
                ]),
            ],
            recorded: None,
            scanned: None,
        };
        let recoverable: HashSet<_> = record.recoverable().into_iter().collect();
        let expected: HashSet<_> = [
            (anchor, false),
            (beside, false),
            (change, true),
            (other, false),
        ]
        .into_iter()
        .collect();
        assert_eq!(recoverable, expected);
    }

    #[test]
    fn successful_broadcast_cache_is_bounded_and_deduplicated() {
        let mut own = OwnTxids::default();
        for n in 0..=OWN_TXIDS as u8 {
            own.accepted(Txid::from_byte_array([n; 32]));
        }
        let newest = Txid::from_byte_array([OWN_TXIDS as u8; 32]);
        for _ in 0..OWN_TXIDS * 2 {
            own.accepted(newest);
        }
        assert_eq!(own.broadcast.len(), OWN_TXIDS);
        assert!(!own.contains(&Txid::from_byte_array([0; 32])));
        assert!(own.contains(&Txid::from_byte_array([1; 32])));
    }

    /// A stranger's unconfirmed payment to the publisher address is not
    /// spent; confirmed outputs and the unconfirmed change of our own
    /// transactions are.
    #[test]
    fn confirmed_or_own_skips_strangers_unconfirmed_outputs() {
        let txid = |n: u8| Txid::from_byte_array([n; 32]);
        let utxo = |n: u8, confirmed| (OutPoint::new(txid(n), 0), u64::from(n), confirmed);
        let mut own = OwnTxids::default();
        own.accepted(txid(2));

        let spendable = confirmed_or_own(vec![utxo(1, true), utxo(2, false), utxo(3, false)], &own);

        assert_eq!(
            spendable,
            vec![
                (OutPoint::new(txid(1), 0), 1, true),
                (OutPoint::new(txid(2), 0), 2, false)
            ]
        );
    }

    /// `count` outputs of `sats` each, of a transaction named by `tag`.
    fn outputs_of(tag: u8, count: usize, sats: u64) -> Vec<(OutPoint, u64)> {
        (0..count)
            .map(|i| {
                (
                    OutPoint::new(Txid::from_byte_array([tag; 32]), i as u32),
                    sats,
                )
            })
            .collect()
    }

    fn witness_da() -> AnnexDa {
        let mut da = offline_da("");
        da.carrier = Carrier::Witness;
        da
    }

    /// Anyone can send the publisher address thousands of small confirmed
    /// outputs. Spending them all, as a publication once did, is a
    /// transaction of well over the standard 400 000 WU that no node relays.
    /// The selection takes the publisher's own funds first and only as many
    /// as pay for it, and the transaction is standard and pays its fee, on
    /// either carrier.
    #[test]
    fn dusting_the_address_leaves_the_publication_standard_and_funded() {
        const DUST: usize = 5_000;
        // Every one of them as an input would not relay.
        const { assert!(DUST as u64 * INPUT_WEIGHT > MAX_STANDARD_TX_WEIGHT) };
        let funds = (OutPoint::new(Txid::from_byte_array([9; 32]), 0), 2_000_000);
        // The publisher's funds listed last, behind all the dust.
        let mut candidates = outputs_of(1, DUST, 330);
        candidates.push(funds);

        for da in [offline_da(""), witness_da()] {
            let builder = da.builder();
            for size in [0, 5_000, MAX_DATA_LEN] {
                let data = vec![0x42; size];
                let inputs = builder.select(&data, candidates.clone(), None).unwrap();
                assert_eq!(inputs, [funds], "the largest output alone pays");
                let spent: u64 = inputs.iter().map(|(_, sats)| sats).sum();

                let txs = builder.build(&data, inputs.clone()).unwrap();
                let spender = &txs[0];
                assert_eq!(spender.input.len(), inputs.len());
                let mut paid = spent;
                for tx in &txs {
                    assert!(
                        tx.weight().to_wu() <= MAX_STANDARD_TX_WEIGHT,
                        "{} WU for {size} bytes in the {:?} carrier",
                        tx.weight(),
                        da.carrier
                    );
                    assert!(
                        tx.output
                            .iter()
                            .all(|out| out.value >= out.script_pubkey.minimal_non_dust())
                    );
                    paid -= tx.weight().to_vbytes_ceil();
                }
                // Every transaction paid 1 sat/vB out of the inputs, and the
                // rest came back to the publisher.
                let returned: u64 = txs
                    .iter()
                    .flat_map(|tx| &tx.output)
                    .filter(|out| out.script_pubkey == da.address().script_pubkey())
                    .map(|out| out.value.to_sat())
                    .sum();
                assert_eq!(returned, paid);
                assert_eq!(extract_payload(txs.last().unwrap()), Some(data));
            }
        }
    }

    /// When the outputs worth spending do not fund the publication, it fails
    /// with what it needed and what it had. It does not reach for more inputs
    /// than the limit, and an output that costs more than it holds is not an
    /// input at all.
    #[test]
    fn dust_alone_does_not_fund_a_publication_and_says_so() {
        let data = vec![0x42; 100_000];
        for da in [offline_da(""), witness_da()] {
            let builder = da.builder();
            let dust = outputs_of(1, 5_000, 330);
            let error = builder.select(&data, dust, None).unwrap_err();
            let DaError::InsufficientFunds {
                needed,
                available,
                inputs,
                left_out,
            } = error
            else {
                panic!("expected insufficient funds, got {error:?}");
            };
            assert_eq!((inputs, left_out), (MAX_INPUTS, 5_000 - MAX_INPUTS));
            assert_eq!(available, 330 * MAX_INPUTS as u64);
            assert!(needed > 25_000, "100 kB at 1 sat/vB, got {needed}");
            let text = error.to_string();
            assert!(text.contains(&needed.to_string()) && text.contains("5280"));

            // Outputs worth what an input costs, or less, fund nothing.
            let worthless = outputs_of(2, 100, builder.input_cost());
            assert!(matches!(
                builder.select(b"x", worthless, None),
                Err(DaError::InsufficientFunds {
                    available: 0,
                    inputs: 0,
                    left_out: 100,
                    ..
                })
            ));
            assert!(matches!(
                builder.select(b"x", Vec::new(), None),
                Err(DaError::InsufficientFunds {
                    inputs: 0,
                    left_out: 0,
                    ..
                })
            ));
        }
    }

    /// The same outputs give the same inputs in whatever order the backend
    /// lists them, so a publication built again is the same transaction; and
    /// a transaction is not built on change it could not relay.
    #[test]
    fn selection_is_independent_of_listing_order_and_keeps_relayable_change() {
        let builder = offline_da("").builder();
        // A payload that takes several of the outputs to pay for.
        let data = vec![0x42; 4_000];
        let mut candidates = outputs_of(1, 40, 1_000);
        candidates.extend(outputs_of(3, 1, 20));
        let chosen = builder.select(&data, candidates.clone(), None).unwrap();
        candidates.reverse();
        assert_eq!(builder.select(&data, candidates, None).unwrap(), chosen);
        assert!((2..MAX_INPUTS).contains(&chosen.len()), "{chosen:?}");
        assert_eq!(chosen, outputs_of(1, chosen.len(), 1_000));
        let first = builder.build(&data, chosen.clone()).unwrap();
        let again = builder.build(&data, chosen.clone()).unwrap();
        assert_eq!(first[0].compute_txid(), again[0].compute_txid());
        // One fewer does not pay for it.
        assert!(builder.build(&data, chosen[1..].to_vec()).is_err());

        // One input holding the fee and 329 sats of change, one short of the
        // dust limit: with 330 it is spent.
        let fee = |sats| {
            let one = outputs_of(4, 1, sats);
            builder.select(b"payload", one.clone(), None)?;
            builder.build(b"payload", one)
        };
        let vsize = fee(100_000).unwrap()[0].weight().to_vbytes_ceil();
        assert!(matches!(
            fee(vsize + 329),
            Err(DaError::InsufficientFunds { needed, .. }) if needed == vsize + 330
        ));
        assert_eq!(fee(vsize + 330).unwrap()[0].output[0].value.to_sat(), 330);
    }

    /// What the mock esplora of the publish tests holds; the tests change it
    /// between calls.
    #[derive(Default)]
    struct MockChain {
        /// The UTXO listing, as esplora's JSON.
        utxos: Vec<serde_json::Value>,
        /// Every transaction posted, in order, with the status answered.
        posted: Vec<(Transaction, u16)>,
        /// Statuses for the next posts; 200 once it is empty.
        post_statuses: VecDeque<u16>,
        /// Transactions the backend shows as pending or confirmed.
        visible: std::collections::HashSet<Txid>,
        confirmed: std::collections::HashSet<Txid>,
        /// A posted transaction shows at once.
        show_posted: bool,
        /// A posted transaction is confirmed at once.
        confirm_posted: bool,
        /// Raw transactions answer 500.
        raw_down: bool,
        /// Transactions the backend no longer has: every other one that was
        /// never posted is a confirmed parent.
        lost: std::collections::HashSet<Txid>,
        /// The tip height the backend reports.
        tip: u32,
        /// The published transaction and its block at each height, starting
        /// at one. Header pages extend this chain to the tip.
        prune_blocks: Vec<(Txid, ::bitcoin::Block)>,
        /// Header page requests in order. None is the fresh tip page.
        header_requests: Vec<Option<u32>>,
        /// The tip page returns a header whose nonce no longer matches its ID.
        corrupt_tip: bool,
        /// The header page starting at this height fails.
        failing_page: Option<u32>,
        /// Blocks a reorganisation left behind, which a cached status may
        /// still name.
        orphaned: std::collections::HashSet<BlockHash>,
        /// Transactions whose status lookup fails.
        failing: std::collections::HashSet<Txid>,
        /// A posted transaction's status lookup fails from then on.
        fail_posted: bool,
        /// The mempool page leaves witnesses out.
        strip_witness: bool,
        /// Transactions whose status lookup answers 404.
        no_status: std::collections::HashSet<Txid>,
        /// Rows the mempool page lists besides what is pending, as a cached
        /// page does.
        page_extra: Vec<Transaction>,
        /// Rows the mempool page lists under another transaction's txid.
        page_alias: std::collections::HashMap<Txid, Transaction>,
        /// The one address whose mempool page lists anything, when set.
        page_address: Option<String>,
        /// What a status names as the confirming block, where it differs
        /// from the block that holds the transaction.
        status_block: std::collections::HashMap<Txid, BlockHash>,
        /// What a lookup by txid answers first, as electrs answers from the
        /// blocks it stored, orphaned ones included, before its mempool.
        stored: std::collections::HashMap<Txid, Transaction>,
        /// Outputs reported spent though the listing offers them.
        spent: std::collections::HashSet<OutPoint>,
        /// Outputs reported spent by this transaction, as a cached answer
        /// can still say after a reorganisation.
        spent_by: std::collections::HashMap<OutPoint, Txid>,
    }

    type Mock = std::sync::Arc<std::sync::Mutex<MockChain>>;

    impl MockChain {
        /// The transactions the backend shows: for each visible txid, the
        /// first posted under it.
        fn shown(&self) -> impl Iterator<Item = &Transaction> {
            let mut seen = HashSet::new();
            self.posted.iter().map(|(tx, _)| tx).filter(move |tx| {
                let txid = tx.compute_txid();
                self.visible.contains(&txid) && seen.insert(txid)
            })
        }

        fn prune_on(&mut self, txid: Txid) {
            self.prune_on_chain(&[txid]);
        }

        fn prune_on_chain(&mut self, txids: &[Txid]) {
            let mut parent = BlockHash::all_zeros();
            self.prune_blocks = txids
                .iter()
                .map(|&txid| {
                    let tx = self.shown().find(|tx| tx.compute_txid() == txid).unwrap();
                    let mut block = block_of(tx);
                    block.header.prev_blockhash = parent;
                    parent = block.block_hash();
                    (txid, block)
                })
                .collect();
        }

        fn confirmed_block(&self, tx: &Transaction) -> ::bitcoin::Block {
            let txid = tx.compute_txid();
            self.prune_blocks
                .iter()
                .find(|(mined, _)| *mined == txid)
                .map_or_else(|| block_of(tx), |(_, block)| block.clone())
        }

        fn header_page(&mut self, start: Option<u32>) -> Option<Vec<serde_json::Value>> {
            self.header_requests.push(start);
            if start.is_some() && start == self.failing_page {
                return None;
            }
            let headers: Vec<_> = self
                .prune_blocks
                .iter()
                .map(|(_, block)| block.header)
                .collect();
            let mut page =
                crate::da::network::test_header_page(&headers, start.unwrap_or(self.tip));
            if start.is_none() && self.corrupt_tip {
                page[0]["nonce"] = serde_json::json!(1);
            }
            Some(page)
        }

        /// Mine `txid` with another witness, in the block that takes its
        /// place on the chain: the txid stays the same, the block's witness
        /// commitment, and so its hash, do not.
        fn malleate(&mut self, txid: Txid) {
            let index = (self.prune_blocks.iter())
                .position(|(mined, _)| *mined == txid)
                .unwrap();
            let block = &self.prune_blocks[index].1;
            let mut other = (block.txdata.iter())
                .find(|tx| tx.compute_txid() == txid)
                .unwrap()
                .clone();
            other.input[0].witness.push([1]);
            assert_eq!(other.compute_txid(), txid);
            let mut mined = block_of(&other);
            mined.header.prev_blockhash = block.header.prev_blockhash;
            self.prune_blocks[index].1 = mined;
        }
    }

    /// `tx` in esplora's JSON, as its address pages list transactions.
    fn esplora_json(tx: &Transaction) -> serde_json::Value {
        serde_json::json!({
            "txid": tx.compute_txid(),
            "version": tx.version.0,
            "locktime": tx.lock_time.to_consensus_u32(),
            "vin": tx.input.iter().map(|input| serde_json::json!({
                "txid": input.previous_output.txid,
                "vout": input.previous_output.vout,
                "prevout": null,
                "scriptsig": hex::encode(input.script_sig.as_bytes()),
                "witness": input.witness.iter().map(hex::encode).collect::<Vec<_>>(),
                "sequence": input.sequence.0,
                "is_coinbase": false,
            })).collect::<Vec<_>>(),
            "vout": tx.output.iter().map(|output| serde_json::json!({
                "value": output.value.to_sat(),
                "scriptpubkey": hex::encode(output.script_pubkey.as_bytes()),
            })).collect::<Vec<_>>(),
            "size": tx.total_size(),
            "weight": tx.weight().to_wu(),
            "status": { "confirmed": false },
            "fee": 0,
        })
    }

    /// A block confirming `tx`, committing to it and its witness.
    fn block_of(tx: &Transaction) -> ::bitcoin::Block {
        use ::bitcoin::block::{Header, Version as BlockVersion};
        use ::bitcoin::{CompactTarget, TxMerkleNode};
        let coinbase = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(vec![1, 1]),
                sequence: Sequence::MAX,
                witness: Witness::from_slice(&[[0u8; 32]]),
            }],
            output: vec![],
        };
        let mut block = ::bitcoin::Block {
            header: Header {
                version: BlockVersion::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 0,
                bits: CompactTarget::from_consensus(0),
                nonce: 0,
            },
            txdata: vec![coinbase, tx.clone()],
        };
        let root = block.witness_root().expect("transactions");
        let commitment = ::bitcoin::Block::compute_witness_commitment(&root, &[0; 32]);
        let mut script = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        script.extend_from_slice(commitment.as_byte_array());
        block.txdata[0].output.push(TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(script),
        });
        block.header.merkle_root = block.compute_merkle_root().expect("transactions");
        block
    }

    fn listed(outpoint: OutPoint, sats: u64) -> serde_json::Value {
        serde_json::json!({
            "txid": outpoint.txid,
            "vout": outpoint.vout,
            "value": sats,
            "status": { "confirmed": true, "block_height": 1 },
        })
    }

    /// An `AnnexDa` over a mock esplora serving `chain`, giving up on a
    /// broadcast transaction after one ingestion check.
    async fn mock_da(carrier: Carrier) -> (AnnexDa, Mock, tokio::task::JoinHandle<()>) {
        use axum::{
            Json, Router,
            extract::{Path, State},
            http::StatusCode,
            routing::{get, post},
        };

        let chain = Mock::default();
        let app =
            Router::new()
                .route(
                    "/address/{address}/txs/mempool",
                    get(|Path(address): Path<String>, State(chain): State<Mock>| async move {
                        let chain = chain.lock().unwrap();
                        if chain.page_address.as_ref().is_some_and(|only| *only != address) {
                            return Json(serde_json::Value::Array(Vec::new()));
                        }
                        let page: Vec<serde_json::Value> = (chain.shown())
                            .filter(|tx| !chain.confirmed.contains(&tx.compute_txid()))
                            .chain(chain.page_extra.iter())
                            .map(|tx| {
                                let mut json = match chain.page_alias.get(&tx.compute_txid()) {
                                Some(alias) => {
                                    let mut json = esplora_json(alias);
                                    json["txid"] = serde_json::json!(tx.compute_txid());
                                    json
                                }
                                None => esplora_json(tx),
                            };
                                if chain.strip_witness {
                                    for input in json["vin"].as_array_mut().unwrap() {
                                        input.as_object_mut().unwrap().remove("witness");
                                    }
                                }
                                json
                            })
                            .collect();
                        Json(serde_json::Value::Array(page))
                    }),
                )
                .route(
                    "/address/{address}/utxo",
                    get(|State(chain): State<Mock>| async move {
                        Json(chain.lock().unwrap().utxos.clone())
                    }),
                )
                .route(
                    "/tx",
                    post(|State(chain): State<Mock>, body: String| async move {
                        let tx: Transaction =
                            ::bitcoin::consensus::encode::deserialize_hex(&body).unwrap();
                        let mut chain = chain.lock().unwrap();
                        let status = chain.post_statuses.pop_front().unwrap_or(200);
                        if chain.fail_posted {
                            chain.failing.insert(tx.compute_txid());
                        }
                        let txid = tx.compute_txid();
                        if chain.show_posted {
                            chain.visible.insert(txid);
                        }
                        if chain.confirm_posted {
                            chain.confirmed.insert(txid);
                        }
                        chain.posted.push((tx, status));
                        (StatusCode::from_u16(status).unwrap(), txid.to_string())
                    }),
                )
                .route(
                    "/tx/{txid}/status",
                    get(
                        |State(chain): State<Mock>, Path(txid): Path<Txid>| async move {
                            let chain = chain.lock().unwrap();
                            if chain.failing.contains(&txid) {
                                return Err(StatusCode::INTERNAL_SERVER_ERROR);
                            }
                            if chain.no_status.contains(&txid) {
                                return Err(StatusCode::NOT_FOUND);
                            }
                            let posted =
                                chain.posted.iter().any(|(tx, _)| tx.compute_txid() == txid);
                            let confirmed = chain.confirmed.contains(&txid)
                                || !(posted || chain.lost.contains(&txid));
                            // As a cached status does, it still names the
                            // block once the transaction has left it.
                            let block = (chain.posted.iter())
                                .map(|(tx, _)| tx)
                                .find(|tx| {
                                    tx.compute_txid() == txid && chain.confirmed.contains(&txid)
                                })
                                .map(|tx| {
                                    (chain.status_block.get(&txid).copied())
                                        .unwrap_or_else(|| chain.confirmed_block(tx).block_hash())
                                })
                                // A confirmed parent from before the test,
                                // in a block of its own.
                                .or(confirmed.then(|| BlockHash::from_byte_array([1; 32])));
                            Ok(Json(
                                serde_json::json!({ "confirmed": confirmed, "block_hash": block }),
                            ))
                        },
                    ),
                )
                .route(
                    "/tx/{txid}/raw",
                    get(
                        |State(chain): State<Mock>, Path(txid): Path<Txid>| async move {
                            let chain = chain.lock().unwrap();
                            if chain.raw_down {
                                return Err(StatusCode::INTERNAL_SERVER_ERROR);
                            }
                            if let Some(tx) = chain.stored.get(&txid) {
                                return Ok(::bitcoin::consensus::encode::serialize(tx));
                            }
                            chain
                                .posted
                                .iter()
                                .find(|(tx, _)| {
                                    tx.compute_txid() == txid && chain.visible.contains(&txid)
                                })
                                .map(|(tx, _)| ::bitcoin::consensus::encode::serialize(tx))
                                .ok_or(StatusCode::NOT_FOUND)
                        },
                    ),
                )
                .route(
                    "/block/{hash}/raw",
                    get(
                        |State(chain): State<Mock>, Path(hash): Path<BlockHash>| async move {
                            let chain = chain.lock().unwrap();
                            if chain.raw_down {
                                return Err(StatusCode::INTERNAL_SERVER_ERROR);
                            }
                            (chain.shown())
                                .map(|tx| chain.confirmed_block(tx))
                                .find(|block| block.block_hash() == hash)
                                .map(|block| ::bitcoin::consensus::encode::serialize(&block))
                                .ok_or(StatusCode::NOT_FOUND)
                        },
                    ),
                )
                .route(
                    "/block/{hash}/status",
                    get(
                        |State(chain): State<Mock>, Path(hash): Path<BlockHash>| async move {
                            let chain = chain.lock().unwrap();
                            if chain.orphaned.contains(&hash) {
                                return Json(serde_json::json!({ "in_best_chain": false }));
                            }
                            let height = chain
                                .prune_blocks
                                .iter()
                                .position(|(_, block)| block.block_hash() == hash)
                                .map_or(1, |index| index + 1);
                            Json(serde_json::json!({ "in_best_chain": true, "height": height }))
                        },
                    ),
                )
                .route(
                    "/blocks/tip/height",
                    get(|State(chain): State<Mock>| async move {
                        chain.lock().unwrap().tip.to_string()
                    }),
                )
                .route(
                    "/blocks",
                    get(|State(chain): State<Mock>| async move {
                        (chain.lock().unwrap().header_page(None))
                            .map(Json)
                            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
                    }),
                )
                .route(
                    "/blocks/{start}",
                    get(|State(chain): State<Mock>, Path(start): Path<u32>| async move {
                        (chain.lock().unwrap().header_page(Some(start)))
                            .map(Json)
                            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
                    }),
                )
                .route(
                    "/tx/{txid}/outspend/{vout}",
                    get(
                        |State(chain): State<Mock>, Path(outpoint): Path<(Txid, u32)>| async move {
                            let outpoint = OutPoint::new(outpoint.0, outpoint.1);
                            let chain = chain.lock().unwrap();
                            let spender = chain.posted.iter().map(|(tx, _)| tx).find(|tx| {
                                chain.visible.contains(&tx.compute_txid())
                                    && tx.input.iter().any(|i| i.previous_output == outpoint)
                            });
                            Json(match spender {
                                Some(tx) => {
                                    let txid = tx.compute_txid();
                                    let status = match chain.confirmed.contains(&txid) {
                                        true => serde_json::json!({
                                            "confirmed": true,
                                            "block_hash": chain.confirmed_block(tx).block_hash(),
                                        }),
                                        false => serde_json::json!({ "confirmed": false }),
                                    };
                                    serde_json::json!({ "spent": true, "txid": txid, "status": status })
                                }
                                None if chain.spent_by.contains_key(&outpoint) => {
                                    serde_json::json!({ "spent": true, "txid": chain.spent_by[&outpoint] })
                                }
                                None => {
                                    serde_json::json!({ "spent": chain.spent.contains(&outpoint) })
                                }
                            })
                        },
                    ),
                )
                .with_state(chain.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend =
            crate::da::network::test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut da = AnnexDa::new(test_key(), backend, "", carrier).unwrap();
        da.ingest_attempts = 1;
        (da, chain, server)
    }

    /// The poll after a successful broadcast fails. The transaction is out,
    /// so `publish` still answers with its handle, and a caller that asks for
    /// the same payload again gets that transaction: answered from the
    /// backend when it shows it, sent again byte for byte when it does not,
    /// and never a second transaction beside it. Until the backend shows the
    /// first, another payload cannot spend what it spent.
    #[tokio::test]
    async fn a_failed_poll_after_broadcast_does_not_build_a_second_transaction() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.fail_posted = true;
        }
        let posted = || chain.lock().unwrap().posted.clone();

        // Broadcast, then the ingestion check errors: the handle comes back.
        let id = da
            .publish(b"payload", 0)
            .await
            .expect("the handle of a broadcast");
        assert_eq!(posted().len(), 1);
        assert_eq!(posted()[0].0.compute_txid(), id.0);

        // While the backend cannot say whether it has the transaction,
        // nothing is sent and nothing is built.
        assert!(matches!(
            da.publish(b"payload", 0).await,
            Err(DaError::Esplora(_))
        ));
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::Esplora(_))
        ));
        assert_eq!(posted().len(), 1);

        // The backend answers and does not have it (it never relayed, or the
        // caller found its handle unknown): the same bytes go out again, and
        // this time the wait for it runs out. Still the same handle.
        {
            let mut chain = chain.lock().unwrap();
            chain.failing.clear();
            chain.fail_posted = false;
        }
        assert!(!da.known(&id, b"payload").await.unwrap());
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(posted().len(), 2);
        assert_eq!(posted()[1].0, posted()[0].0);
        assert_eq!(
            posted()[1].0.input[0].witness,
            posted()[0].0.input[0].witness
        );

        // The backend's listing still offers the output that transaction
        // spends, its anchor. Another payload does not take it.
        let other = da.publish(b"another payload", 0).await;
        assert!(matches!(other, Err(DaError::NoAnchor)), "{other:?}");
        assert_eq!(posted().len(), 2);

        // Once the backend shows it pending, asking again is answered with
        // its handle and no request to broadcast.
        chain.lock().unwrap().visible.insert(id.0);
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert!(da.known(&id, b"payload").await.unwrap());
        assert!(!da.known(&id, b"another payload").await.unwrap());
        assert_eq!(posted().len(), 2);

        // Confirmed, it still answers a retry: a caller whose check of the
        // handle fell in a moment the backend did not show it pays for no
        // second transaction.
        chain.lock().unwrap().confirmed.insert(id.0);
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(posted().len(), 2);

        // Published anew, the same bytes travel in a new transaction, in a
        // record of their own, anchored on the first one's change once that
        // is confirmed.
        let change = posted()[0].0.output[0].value.to_sat();
        {
            let mut chain = chain.lock().unwrap();
            chain.confirmed.insert(id.0);
            chain.utxos = vec![listed(OutPoint::new(id.0, 0), change)];
        }
        let next = da.publish(b"payload", 1).await.unwrap();
        assert_ne!(next, id);
        assert_eq!(posted().len(), 3);
        assert_eq!(
            posted()[2].0.input[0].previous_output,
            OutPoint::new(id.0, 0)
        );
        server.abort();
    }

    /// The answer to a broadcast is lost and the transaction confirms before
    /// the next attempt. The caller never had its handle, so the next attempt
    /// answers with it and sends nothing. Asked once more, by a caller that
    /// now has the handle, the same bytes travel in a new transaction.
    #[tokio::test]
    async fn a_lost_broadcast_answer_recovers_the_confirmed_transaction() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.post_statuses = VecDeque::from([502]);
        }
        assert!(matches!(
            da.publish(b"payload", 0).await,
            Err(DaError::Esplora(_))
        ));
        let sent = chain.lock().unwrap().posted[0].0.clone();
        let txid = sent.compute_txid();
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.insert(txid);
            chain.confirmed.insert(txid);
            let change = sent.output[0].value.to_sat();
            chain.utxos = vec![listed(OutPoint::new(txid, 0), change)];
        }

        assert_eq!(da.publish(b"payload", 0).await.unwrap(), AnnexId(txid));
        assert_eq!(chain.lock().unwrap().posted.len(), 1);

        let listing = std::mem::take(&mut chain.lock().unwrap().utxos);
        assert!(matches!(
            da.publish(b"payload", 1).await,
            Err(DaError::NoAnchor)
        ));
        chain.lock().unwrap().utxos = listing;
        assert_ne!(da.publish(b"payload", 1).await.unwrap(), AnnexId(txid));
        assert_eq!(chain.lock().unwrap().posted.len(), 2);
        server.abort();
    }

    /// The backend accepts a transaction and shows it, and the request that
    /// reads it back fails. The transaction is out: its handle is returned,
    /// and what it carries is read back when the handle is asked about.
    #[tokio::test]
    async fn a_failed_read_back_does_not_withhold_the_handle() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.raw_down = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        assert_eq!(chain.lock().unwrap().posted[0].0.compute_txid(), id.0);
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::Esplora(_))
        ));

        chain.lock().unwrap().raw_down = false;
        assert!(da.known(&id, b"payload").await.unwrap());
        server.abort();
    }

    /// Esplora answers a lookup by txid from the blocks it stored, orphaned
    /// ones included, before its mempool, and a txid does not commit to the
    /// witness. What a pending publication carries is read from the mempool
    /// instead, so another payload stored under the same txid is not taken
    /// for it, nor it for that payload.
    #[tokio::test]
    async fn a_witness_stored_under_the_txid_is_not_the_pending_one() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        let orphaned = da
            .builder()
            .build(b"PAYLOAD", vec![(funds, 100_000)])
            .unwrap();
        assert_eq!(orphaned[0].compute_txid(), id.0);
        chain
            .lock()
            .unwrap()
            .stored
            .insert(id.0, orphaned[0].clone());

        assert!(da.known(&id, b"payload").await.unwrap());
        assert!(!da.known(&id, b"PAYLOAD").await.unwrap());
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(chain.lock().unwrap().posted.len(), 1);
        server.abort();
    }

    /// A handle the backend cannot answer for does not keep a later one that
    /// it knows from settling whether the bundle is on its way; with none
    /// known, the failure is the answer, and the flush defers that bundle.
    #[tokio::test]
    async fn an_unreadable_handle_does_not_hide_a_known_one() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let good = da.publish(b"payload", 0).await.unwrap();
        // Shown as confirmed, in no block the backend returns.
        let bad = AnnexId(Txid::from_byte_array([9; 32]));
        assert!(matches!(
            da.known(&bad, b"payload").await,
            Err(DaError::Unreadable(_))
        ));
        let known = |handles: Vec<AnnexId>| {
            let da = &da;
            async move { crate::publisher::known(da, b"payload", &handles).await }
        };
        assert!(known(vec![bad.clone(), good]).await.unwrap());
        assert!(matches!(
            known(vec![bad]).await,
            Err(DaError::Unreadable(_))
        ));
        server.abort();
    }

    /// A confirmation status can name a block a reorganisation has left
    /// behind. What that block holds is not read as the publication.
    #[tokio::test]
    async fn a_status_naming_an_orphaned_block_is_not_read_from() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        assert!(da.known(&id, b"payload").await.unwrap());
        let tx = chain.lock().unwrap().posted[0].0.clone();
        chain
            .lock()
            .unwrap()
            .orphaned
            .insert(block_of(&tx).block_hash());
        // The spend of its first input names the same orphaned block, as a
        // cached answer would: it may have dropped, or be back in the
        // mempool past the page. That settles nothing. Holding the signed
        // transaction, the node reports it not known, so the flush retries,
        // and the retry sends the same bytes again, which costs nothing if
        // it is still out. However long that lasts, nothing new is built.
        for _ in 0..2 {
            assert!(!da.known(&id, b"payload").await.unwrap());
            assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
            chain.lock().unwrap().tip += 100;
        }
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 3);
        assert!(posted.iter().all(|(tx, _)| *tx == posted[0].0));
        // Without a record of it, it is not taken for unknown: a retry would
        // have to build another on evidence that proves nothing.
        da.records.lock().unwrap().clear();
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::StaleSpend(_))
        ));
        server.abort();
    }

    /// Transactions read without their witnesses say nothing about the
    /// payload. A block whose coinbase commits to witnesses it then lacks is
    /// refused, though the commitment check alone accepts it, and a pending
    /// transaction listed without one is unreadable, not another payload.
    #[tokio::test]
    async fn a_read_without_witnesses_is_unreadable() {
        let tx = offline_da("")
            .builder()
            .build(b"payload", fake_utxos(1))
            .unwrap();
        let block = block_of(&tx[0]);
        assert!(crate::da::network::witnesses_committed(&block));
        let mut stripped = block.clone();
        for tx in &mut stripped.txdata {
            for input in &mut tx.input {
                input.witness = Witness::new();
            }
        }
        assert!(stripped.check_merkle_root() && stripped.check_witness_commitment());
        assert!(!crate::da::network::witnesses_committed(&stripped));

        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        chain.lock().unwrap().strip_witness = true;
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::Unreadable(_))
        ));
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(chain.lock().unwrap().posted.len(), 1);
        server.abort();
    }

    /// A scan that finds several marker transactions in one block reads the
    /// block from esplora once.
    #[tokio::test]
    async fn a_scanned_block_is_read_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tx = offline_da("")
            .builder()
            .build_annex_tx(b"payload", fake_utxos(1))
            .unwrap();
        let coinbase = block_of(&tx).txdata[0].compute_txid();
        let indexed = Arc::new(AtomicBool::new(true));
        let (backend, _, server, reads) =
            one_block_esplora(vec![coinbase, tx.compute_txid()], &tx, indexed).await;
        let mut scanner = AnnexScanner {
            backend,
            marker_prefix: Vec::new(),
            next_height: 7,
            poll_interval: Duration::from_millis(1),
        };
        let block = scanner.try_next_block().await.unwrap().unwrap();
        assert_eq!(block.publications.len(), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// BIP 141's commitment is an output script of at least 38 bytes. A
    /// witness-free block whose coinbase has a shorter script with the same
    /// start commits to nothing and is not taken for one stripped of its
    /// witnesses.
    #[test]
    fn a_short_script_like_a_commitment_is_not_one() {
        let mut block = block_of(&Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![],
        });
        block.txdata[0].input[0].witness = Witness::new();
        block.txdata[0].output = vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed]),
        }];
        block.header.merkle_root = block.compute_merkle_root().unwrap();
        assert!(crate::da::network::witnesses_committed(&block));
    }

    /// A transaction read from a verified block with no publication in it
    /// does not carry the payload: a definite no, not an unreadable one.
    #[tokio::test]
    async fn a_verified_transaction_without_a_carrier_is_not_the_publication() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let mut plain = da
            .builder()
            .build(b"payload", fake_utxos(1))
            .unwrap()
            .remove(0);
        let signature = plain.input[0].witness.nth(0).unwrap().to_vec();
        plain.input[0].witness = Witness::from_slice(&[signature]);
        assert_eq!(extract_payload(&plain), None);
        let txid = plain.compute_txid();
        {
            let mut chain = chain.lock().unwrap();
            chain.posted.push((plain, 200));
            chain.visible.insert(txid);
            chain.confirmed.insert(txid);
        }
        assert!(!da.known(&AnnexId(txid), b"payload").await.unwrap());
        server.abort();
    }

    /// A status naming a block on the best chain that the backend then
    /// cannot return leaves the publication unsettled: its handle stands and
    /// nothing is sent again, though the transaction is not on the page.
    #[tokio::test]
    async fn an_unreadable_confirming_block_is_not_absence() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        // The status names a block on the best chain that the backend does
        // not return.
        (chain.lock().unwrap().status_block).insert(id.0, BlockHash::from_byte_array([5; 32]));
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::Unreadable(_))
        ));
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(chain.lock().unwrap().posted.len(), 1);
        server.abort();
    }

    /// A mempool page row is taken for the transaction it names only if it
    /// is that transaction.
    #[tokio::test]
    async fn a_page_row_must_be_the_transaction_it_names() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        let other = da
            .builder()
            .build(
                b"payload",
                vec![(OutPoint::new(Txid::from_byte_array([8; 32]), 0), 100_000)],
            )
            .unwrap()
            .remove(0);
        chain.lock().unwrap().page_alias.insert(id.0, other);
        assert!(matches!(
            da.known(&id, b"payload").await,
            Err(DaError::TxidMismatch(_))
        ));
        // The ingestion check does not go by the page at all.
        assert!(
            (da.backend())
                .is_ingested(id.0, &da.address(), &da.descriptor)
                .await
                .unwrap()
        );
        server.abort();
    }

    /// A cached status names an orphaned block, and the spend of the
    /// transaction's first input names the block that confirms it now: the
    /// transaction is read from that block.
    #[tokio::test]
    async fn a_spender_status_recovers_a_stale_confirmation() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        let stale = BlockHash::from_byte_array([5; 32]);
        {
            let mut chain = chain.lock().unwrap();
            chain.status_block.insert(id.0, stale);
            chain.orphaned.insert(stale);
        }
        assert!(da.known(&id, b"payload").await.unwrap());
        assert!(!da.known(&id, b"another payload").await.unwrap());
        server.abort();
    }

    /// A commit whose confirmation the backend reports in an orphaned block
    /// is not on the chain: a retry sends it again before its reveal, which
    /// would otherwise be refused for want of its input.
    #[tokio::test]
    async fn an_orphaned_commit_is_sent_again_with_its_reveal() {
        let (da, chain, server) = mock_da(Carrier::Witness).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.post_statuses = VecDeque::from([200, 502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let (commit, reveal) = {
            let chain = chain.lock().unwrap();
            (chain.posted[0].0.clone(), chain.posted[1].0.clone())
        };
        let orphan = BlockHash::from_byte_array([5; 32]);
        {
            let mut chain = chain.lock().unwrap();
            chain.confirmed.insert(commit.compute_txid());
            chain.status_block.insert(commit.compute_txid(), orphan);
            chain.orphaned.insert(orphan);
        }
        assert_eq!(
            da.publish(b"payload", 0).await.unwrap().0,
            reveal.compute_txid()
        );
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted[2..], [(commit, 200), (reveal, 200)]);
        server.abort();
    }

    /// A status lookup that answers 404 does not make a transaction the
    /// mempool page lists absent.
    #[tokio::test]
    async fn a_missing_status_does_not_hide_a_listed_transaction() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        chain.lock().unwrap().no_status.insert(id.0);
        assert!(da.known(&id, b"payload").await.unwrap());
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), id);
        assert_eq!(chain.lock().unwrap().posted.len(), 1);
        server.abort();
    }

    /// A mempool page may still hold a row for a txid whose transaction has
    /// since confirmed with another witness: the confirming block on the
    /// best chain is what the publication is read from.
    #[tokio::test]
    async fn a_confirmation_outranks_a_cached_mempool_row() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        let cached = da
            .builder()
            .build(b"PAYLOAD", vec![(funds, 100_000)])
            .unwrap()
            .remove(0);
        assert_eq!(cached.compute_txid(), id.0);
        chain.lock().unwrap().page_extra.push(cached);
        assert!(da.known(&id, b"payload").await.unwrap());
        assert!(!da.known(&id, b"PAYLOAD").await.unwrap());
        server.abort();
    }

    /// An output a cached outspend answer names as spent, by a transaction
    /// the backend no longer has anywhere, is spendable: a reorganisation
    /// gave it back.
    #[tokio::test]
    async fn an_output_a_dropped_spender_spent_is_funding() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let gone = Txid::from_byte_array([9; 32]);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.spent_by.insert(funds, gone);
            chain.lost.insert(gone);
        }
        da.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted[0].0.input[0].previous_output, funds);
        server.abort();
    }

    /// A commit the mempool page still lists after it has left the mempool
    /// is not taken for there: a retry sends it again before its reveal.
    #[tokio::test]
    async fn a_cached_page_row_does_not_stand_for_a_commit() {
        let (da, chain, server) = mock_da(Carrier::Witness).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.post_statuses = VecDeque::from([200, 502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let (commit, reveal) = {
            let chain = chain.lock().unwrap();
            (chain.posted[0].0.clone(), chain.posted[1].0.clone())
        };
        chain.lock().unwrap().page_extra.push(commit.clone());
        assert_eq!(
            da.publish(b"payload", 0).await.unwrap().0,
            reveal.compute_txid()
        );
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted[2..], [(commit, 200), (reveal, 200)]);
        server.abort();
    }

    /// A pending transaction on the mempool page is read from there before
    /// any lookup by txid, which failing would hide it.
    #[tokio::test]
    async fn a_failing_raw_lookup_does_not_hide_a_listed_transaction() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        chain.lock().unwrap().raw_down = true;
        assert!(da.known(&id, b"payload").await.unwrap());
        server.abort();
    }

    /// A txid does not commit to the annex, so two payloads of one length
    /// built on the same outputs would be one txid. A record reserves every
    /// output its attempts spend, so while the first payload's record is
    /// open the second cannot be built on them, not even when the answer to
    /// the first broadcast was lost; on an output of its own it is a
    /// transaction of its own.
    #[tokio::test]
    async fn two_payloads_cannot_share_a_txid() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.post_statuses = VecDeque::from([502]);
        }
        assert!(matches!(
            da.publish(b"payload one", 0).await,
            Err(DaError::Esplora(_))
        ));
        assert!(matches!(
            da.publish(b"payload two", 0).await,
            Err(DaError::NoAnchor)
        ));
        let fresh = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        chain.lock().unwrap().utxos.push(listed(fresh, 100_000));
        let two = da.publish(b"payload two", 1).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 2);
        assert_ne!(posted[0].0.compute_txid(), two.0);
        assert_eq!(posted[1].0.input[0].previous_output, fresh);
        assert_eq!(posted[1].0.input.len(), 1);
        server.abort();
    }

    /// Every attempt of a record spends its anchor first. When the backend
    /// refuses the newest attempt, the anchor is there, unspent, and an
    /// input beside it is gone, another is signed on the same anchor with
    /// the next lock time: whichever of them lands, only one can.
    #[tokio::test]
    async fn every_attempt_spends_the_anchor() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 3);
        assert_eq!(posted[1], (posted[0].0.clone(), 400));
        assert_eq!(posted[2].0.compute_txid(), second.0);
        for (tx, _) in &posted {
            assert_eq!(tx.input[0].previous_output, funds);
        }
        assert_eq!(posted[0].0.input[1].previous_output, extra);
        assert_eq!(posted[2].0.input[1].previous_output, more);
        assert_eq!(posted[0].0.lock_time.to_consensus_u32(), 0);
        assert_eq!(posted[2].0.lock_time.to_consensus_u32(), 1);
        let records = da.records.lock().unwrap().clone();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].attempts.len(), 2);
        assert_eq!(records[0].anchor, (funds, 400));
        server.abort();
    }

    /// A payload the caller names dead gets no new transaction: no record
    /// on a first publication, and, once its newest attempt is refused with
    /// an input beside the anchor gone, only that attempt sent again rather
    /// than another signed. A later call that no longer names it lifts that.
    fn dead(data: &[u8]) -> FeeScope {
        FeeScope {
            live: Vec::new(),
            dead: vec![data.to_vec()],
        }
    }

    #[tokio::test]
    async fn nothing_new_is_signed_for_a_dead_payload() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let posted = || chain.lock().unwrap().posted.clone();

        da.bump_fees(&dead(b"payload")).await;
        let first = da.publish(b"payload", 0).await;
        assert!(matches!(first, Err(DaError::DeadPayload)), "{first:?}");
        assert!(posted().is_empty());
        assert!(da.records.lock().unwrap().is_empty());

        da.bump_fees(&FeeScope::default()).await;
        da.publish(b"payload", 0).await.unwrap();
        assert_eq!(posted().len(), 1);
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        da.bump_fees(&dead(b"payload")).await;
        let retry = da.publish(b"payload", 0).await;
        assert!(matches!(retry, Err(DaError::DeadPayload)), "{retry:?}");
        assert_eq!(posted().len(), 2, "only the resend");
        assert_eq!(posted()[1].0, posted()[0].0);
        assert_eq!(da.records.lock().unwrap()[0].attempts.len(), 1);

        chain.lock().unwrap().post_statuses = VecDeque::from([400]);
        da.bump_fees(&FeeScope::default()).await;
        let second = da.publish(b"payload", 0).await.unwrap();
        assert_eq!(posted().len(), 4);
        assert_eq!(posted()[3].0.compute_txid(), second.0);
        assert_eq!(posted()[3].0.input[1].previous_output, more);
        assert_eq!(da.records.lock().unwrap()[0].attempts.len(), 2);
        server.abort();
    }

    /// A record saved under another funding key, as before the key was
    /// changed: its pending attempt is looked up on the old address's
    /// mempool page, where it is, and no attempt is signed under the new key
    /// on its anchor, which that key could never spend and which would hold
    /// the new key's outputs reserved.
    #[tokio::test]
    async fn a_record_of_another_funding_key_is_carried_on_as_it_was() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let sent = da.publish(b"payload", 0).await.unwrap();
        let rotated = AnnexDa::new(
            SecretKey::from_slice(&[2; 32]).unwrap(),
            da.backend().clone(),
            "",
            Carrier::Annex,
        )
        .unwrap();
        assert_ne!(rotated.address(), da.address());
        *rotated.records.lock().unwrap() = da.records.lock().unwrap().clone();
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.insert(sent.0);
            chain.page_address = Some(da.address().to_string());
        }
        assert!(
            rotated.known(&sent, b"payload").await.unwrap(),
            "found on the old page"
        );
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.clear();
            chain.page_address = None;
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        assert!(rotated.publish(b"payload", 0).await.is_err());
        assert_eq!(chain.lock().unwrap().posted.len(), 2, "only the resend");
        assert_eq!(rotated.records.lock().unwrap()[0].attempts.len(), 1);
        server.abort();
    }

    /// Another attempt has the same anchor and fee as the newest, so it is
    /// signed only when it changes something: a refusal while every input is
    /// there, or a rate limit, keeps the record's attempt slots.
    #[tokio::test]
    async fn a_refusal_that_another_attempt_cannot_answer_keeps_the_slot() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 100_000)];
        da.publish(b"payload", 0).await.unwrap();
        for status in [400, 429] {
            chain.lock().unwrap().post_statuses = VecDeque::from([status]);
            assert!(da.publish(b"payload", 0).await.is_err());
        }
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 3);
        assert!(posted.iter().all(|(tx, _)| *tx == posted[0].0));
        assert_eq!(da.records.lock().unwrap()[0].attempts.len(), 1);
        server.abort();
    }

    /// Two commits of one record spend the same anchor. When the first wins
    /// and its reveal is missing, a retry sends that commit's own reveal, not
    /// the newer attempt's, and builds nothing.
    #[tokio::test]
    async fn a_commit_that_won_gets_its_own_reveal() {
        let (da, chain, server) = mock_da(Carrier::Witness).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 600), listed(extra, 500)];
            chain.post_statuses = VecDeque::from([200, 502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let (commit, reveal) = {
            let chain = chain.lock().unwrap();
            (chain.posted[0].0.clone(), chain.posted[1].0.clone())
        };
        assert_eq!(commit.input[1].previous_output, extra);
        // Sent again, the commit is refused, and an input beside the anchor
        // is gone: a second attempt on the anchor.
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400, 200, 502]);
            chain.spent.insert(extra);
            chain.utxos.push(listed(more, 500));
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let second = chain.lock().unwrap().posted[3].0.clone();
        assert_eq!(second.input[0].previous_output, funds);
        assert_ne!(second.compute_txid(), commit.compute_txid());
        // The first commit is the one the backend has. Its reveal is the
        // handle only once it is sent.
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.insert(commit.compute_txid());
            chain.post_statuses = VecDeque::from([502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let id = da.publish(b"payload", 0).await.unwrap();
        assert_eq!(id.0, reveal.compute_txid());
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 7);
        assert_eq!(posted[5], (reveal.clone(), 502));
        assert_eq!(posted[6], (reveal, 200));
        server.abort();
    }

    /// An anchor another transaction spent on the best chain leaves the
    /// record's attempts nothing to land on. The record stalls with an
    /// error; it is never moved to other funding, which would give up the
    /// rule that at most one attempt lands.
    #[tokio::test]
    async fn a_lost_anchor_stalls_rather_than_moving() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let other = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 100_000)];
        da.publish(b"payload", 0).await.unwrap();
        let rival = (da.builder())
            .build(b"rival", vec![(funds, 100_000)])
            .unwrap()
            .remove(0);
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.insert(rival.compute_txid());
            chain.confirmed.insert(rival.compute_txid());
            chain.posted.push((rival, 200));
            chain.utxos = vec![listed(other, 100_000)];
        }
        let posts = chain.lock().unwrap().posted.len();
        assert!(matches!(
            da.publish(b"payload", 0).await,
            Err(DaError::AnchorLost(anchor)) if anchor == funds
        ));
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), posts, "nothing is sent or built");
        assert!(
            posted
                .iter()
                .all(|(tx, _)| tx.input[0].previous_output != other)
        );
        server.abort();
    }

    /// A landing the caller recorded lets its record go only while that
    /// carrier is the winner: after a reorganisation another attempt can
    /// confirm in its place, whose landing the caller has not seen, and the
    /// record is kept until the caller records that one.
    #[tokio::test]
    async fn a_record_is_pruned_for_the_carrier_that_won() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        let others = outputs_of(6, 2, 100_000);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let first = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        assert_ne!(first, second);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = others.iter().map(|(o, sats)| listed(*o, *sats)).collect();
            chain.visible.insert(second.0);
            chain.confirmed.insert(second.0);
            chain.tip = PRUNE_DEPTH;
            chain.prune_on(second.0);
        }
        let holds = |handle: &AnnexId| da.records.lock().unwrap().iter().any(|r| r.holds(handle));
        da.recorded(&first.to_string(), b"payload", 1);
        da.publish(b"other", 0).await.unwrap();
        assert!(
            holds(&second),
            "the recorded carrier is not the one that won"
        );
        da.recorded(&second.to_string(), b"payload", 1);
        da.publish(b"third", 0).await.unwrap();
        assert!(!holds(&second));
        server.abort();
    }

    /// A cached outspend answer can name an attempt of ours a
    /// reorganisation took out, which says nothing about the anchor, and the
    /// same reorganisation can take out the transaction that made an input
    /// beside it. The record is not left resending an attempt that cannot
    /// confirm: another is signed on the anchor, without that input.
    #[tokio::test]
    async fn an_orphaned_spender_and_input_do_not_stall_the_record() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        let gone = Txid::from_byte_array([4; 32]);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let first = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent_by.insert(funds, first.0);
            chain.spent_by.insert(extra, gone);
            chain.lost.extend([gone, extra.txid]);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 3);
        assert_eq!(posted[2].0.compute_txid(), second.0);
        assert_eq!(posted[2].0.input[0].previous_output, funds);
        assert_eq!(posted[2].0.input[1].previous_output, more);
        server.abort();
    }

    /// A reorganisation can take out the newest attempt's input beside the
    /// anchor and give an older attempt its own back: that older attempt is
    /// sent again before another is signed.
    #[tokio::test]
    async fn an_older_attempt_whose_inputs_are_back_is_sent_again() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let first = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        assert_ne!(first, second);
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.clear();
            chain.lost.insert(more.txid);
        }
        assert_eq!(da.publish(b"payload", 0).await.unwrap(), first);
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.last().unwrap().0.compute_txid(), first.0);
        assert_eq!(da.records.lock().unwrap()[0].attempts.len(), 2);
        server.abort();
    }

    /// An attempt the mempool does not have keeps what it spends beside the
    /// anchor reserved while it may still confirm. Once another attempt of
    /// its record has confirmed on the anchor they share, it never can, and
    /// what only it spent funds other publications again: otherwise the
    /// backend lists a confirmed output that nothing here would spend until
    /// the record is pruned, [`PRUNE_DEPTH`] blocks on.
    #[tokio::test]
    async fn an_attempt_that_lost_its_anchor_releases_what_it_spent_beside_it() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        let other = OutPoint::new(Txid::from_byte_array([6; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let first = da.publish(b"payload", 0).await.unwrap();
        // The first attempt never shows; sent again it is refused, and a
        // second is signed on the anchor, beside another output.
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos = vec![listed(funds, 400), listed(extra, 350), listed(more, 300)];
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        assert_ne!(first, second);
        // The second is pending. The first could still be what confirms, so
        // what it spends is not another publication's.
        {
            let mut chain = chain.lock().unwrap();
            chain.spent.clear();
            chain.visible.insert(second.0);
            chain.utxos = vec![listed(extra, 350), listed(other, 400)];
        }
        assert!(matches!(
            da.publish(b"other", 0).await,
            Err(DaError::InsufficientFunds { .. })
        ));
        // The second confirms: the first cannot any more.
        {
            let mut chain = chain.lock().unwrap();
            chain.confirmed.insert(second.0);
            chain.tip = 1;
            chain.prune_on(second.0);
        }
        let third = da.publish(b"other", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        let (spending, _) = posted.last().unwrap();
        assert_eq!(spending.compute_txid(), third.0);
        let inputs: Vec<OutPoint> = (spending.input.iter())
            .map(|input| input.previous_output)
            .collect();
        assert_eq!(inputs, [other, extra]);
        server.abort();
    }

    /// A reveal signed to raise a fee adds an output of the funding address.
    /// When the reveal it was to replace confirms instead, the replacement
    /// never can, and the output it added, often the commit's own change,
    /// the largest there is, funds other publications again.
    #[tokio::test]
    async fn a_replacement_that_lost_to_its_reveal_releases_what_it_added() {
        let (da, chain, server) = mock_da(Carrier::Witness).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
        }
        let first = da.publish(b"payload", 0).await.unwrap();
        let record = da.records.lock().unwrap()[0].clone();
        let commit = record.attempts[0][0].clone();
        chain.lock().unwrap().utxos = vec![listed(extra, 50_000)];
        let fee = commit.output[0].value.to_sat() + 100;
        let plan = |_| {
            let rate = FeeRate::from_sat_per_kvb(3_000);
            Some(fees::Bump { fee, rate })
        };
        let raised = da
            .resign_reveal(&record, &commit, b"payload", None, plan)
            .await
            .unwrap();
        let Resigned::Sent(replacement, _) = raised else {
            panic!("{raised:?}");
        };
        assert_ne!(replacement, first);
        // Both reveals are pending: either may confirm.
        assert!(matches!(
            da.publish(b"other", 0).await,
            Err(DaError::NoAnchor)
        ));
        // The commit and the first reveal confirm.
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.remove(&replacement.0);
            chain.confirmed.extend([commit.compute_txid(), first.0]);
            chain.tip = 2;
            chain.prune_on_chain(&[commit.compute_txid(), first.0]);
        }
        da.publish(b"other", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        let spending = &posted[posted.len() - 2].0;
        assert_eq!(spending.input[0].previous_output, extra);
        server.abort();
    }

    /// A record whose first commit the mempool lost signed a second on the
    /// anchor, beside another output, and that one is pending. Raising its
    /// reveal's fee may spend what the first commit spent beside the anchor:
    /// the two commits conflict on the anchor, so the first and a reveal of
    /// the second cannot both confirm. Without it a record could not raise
    /// its fee from funds only it may touch.
    #[tokio::test]
    async fn a_fee_raise_spends_what_a_lost_commit_of_its_record_spent() {
        let (da, chain, server) = mock_da(Carrier::Witness).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 600), listed(extra, 500)];
            chain.post_statuses = VecDeque::from([200, 502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent.insert(extra);
            chain.utxos.push(listed(more, 500));
        }
        let second = da.publish(b"payload", 0).await.unwrap();
        let record = da.records.lock().unwrap()[0].clone();
        let commit = record.attempts[1][0].clone();
        assert_eq!(commit.input[1].previous_output, more);
        {
            let mut chain = chain.lock().unwrap();
            chain.spent.clear();
            chain.visible.extend([commit.compute_txid(), second.0]);
            chain.utxos = vec![listed(extra, 500)];
        }
        let fee = commit.output[0].value.to_sat() + 100;
        let plan = |_| {
            let rate = FeeRate::from_sat_per_kvb(3_000);
            Some(fees::Bump { fee, rate })
        };
        let raised = da
            .resign_reveal(&record, &commit, b"payload", None, plan)
            .await
            .unwrap();
        let Resigned::Sent(replacement, _) = raised else {
            panic!("{raised:?}");
        };
        let (reveal, _) = chain.lock().unwrap().posted.last().unwrap().clone();
        assert_eq!(reveal.compute_txid(), replacement.0);
        assert_eq!(
            reveal.input[0].previous_output,
            OutPoint::new(commit.compute_txid(), 0)
        );
        assert_eq!(reveal.input[1].previous_output, extra);
        server.abort();
    }

    /// The same reorganisation can take out the anchor too. No attempt is
    /// signed on an anchor that is gone: it could not relay, and would
    /// reserve the inputs beside it.
    #[tokio::test]
    async fn no_attempt_is_signed_on_an_anchor_that_is_gone() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // The anchor alone does not pay for it.
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let extra = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        let more = OutPoint::new(Txid::from_byte_array([9; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 400), listed(extra, 350)];
        let first = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.post_statuses = VecDeque::from([400]);
            chain.spent_by.insert(funds, first.0);
            chain.lost.extend([funds.txid, extra.txid]);
            chain.utxos = vec![listed(more, 300)];
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        assert_eq!(chain.lock().unwrap().posted.len(), 2);
        assert_eq!(da.records.lock().unwrap()[0].attempts.len(), 1);
        server.abort();
    }

    /// Opening a directory with an existing publisher log initializes the
    /// sidecar without changing the log.
    #[tokio::test]
    async fn an_existing_publisher_log_gets_a_sidecar() {
        let (da, _chain, server) = mock_da(Carrier::Annex).await;
        let dir = std::env::temp_dir().join(format!("glass-da-before-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("bundles.jsonl");
        std::fs::write(&log, b"existing publisher log").unwrap();
        let da = da.with_state(&dir).unwrap();
        assert!(da.records.lock().unwrap().is_empty());
        let recorded = load_records(&dir.join(STATE_FILE)).unwrap().unwrap();
        assert!(recorded.is_empty());
        assert_eq!(std::fs::read(log).unwrap(), b"existing publisher log");
        let _ = std::fs::remove_dir_all(&dir);
        server.abort();
    }

    /// The records outlive the process: a node started again on the same
    /// data directory sends the same bytes again, rather than building a
    /// second transaction for a payload whose broadcast answer was lost.
    #[tokio::test]
    async fn records_survive_a_restart() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let dir = std::env::temp_dir().join(format!("glass-da-records-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let da = da.with_state(&dir).unwrap();
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.post_statuses = VecDeque::from([502]);
        }
        assert!(da.publish(b"payload", 0).await.is_err());
        let restarted = AnnexDa::new(test_key(), da.backend().clone(), "", Carrier::Annex)
            .unwrap()
            .with_state(&dir)
            .unwrap();
        let mut restarted = restarted;
        restarted.ingest_attempts = 1;
        let id = restarted.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[1].0, posted[0].0);
        assert_eq!(id.0, posted[0].0.compute_txid());
        // A damaged file is refused, not taken for none, and so is one with
        // an attempt that is empty or does not spend its anchor.
        let saved = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        let mut stored: StoredRecords = serde_json::from_str(&saved).unwrap();
        let spends_other = {
            let mut tx = posted[0].0.clone();
            tx.input[0].previous_output.vout = 1;
            ::bitcoin::consensus::encode::serialize_hex(&tx)
        };
        let reopen = |contents: &[u8]| {
            std::fs::write(dir.join(STATE_FILE), contents).unwrap();
            AnnexDa::new(test_key(), da.backend().clone(), "", Carrier::Annex)
                .unwrap()
                .with_state(&dir)
                .map(|_| ())
        };
        for attempt in [vec![], vec![spends_other]] {
            stored.records[0].attempts = vec![attempt];
            let error = reopen(&serde_json::to_vec(&stored).unwrap()).unwrap_err();
            assert!(matches!(error, DaError::State(_)), "{error:?}");
        }
        assert!(matches!(reopen(b"{"), Err(DaError::State(_))));
        // Nor are two records found the same way, by anchor or by payload
        // and generation, or one whose recorded carrier is none of its own.
        let original = || serde_json::from_str::<StoredRecords>(&saved).unwrap();
        let elsewhere = |mut stored: StoredRecords| {
            let mut other: StoredRecord =
                serde_json::from_value(serde_json::to_value(&stored.records[0]).unwrap()).unwrap();
            let mut tx: Transaction =
                ::bitcoin::consensus::encode::deserialize_hex(&other.attempts[0][0]).unwrap();
            tx.input[0].previous_output.vout = 1;
            other.anchor = tx.input[0].previous_output.to_string();
            other.attempts = vec![vec![::bitcoin::consensus::encode::serialize_hex(&tx)]];
            stored.records.push(other);
            stored
        };
        let mut same_anchor = original();
        let mut repeat: StoredRecord =
            serde_json::from_value(serde_json::to_value(&same_anchor.records[0]).unwrap()).unwrap();
        repeat.generation += 1;
        same_anchor.records.push(repeat);
        let mut stray = original();
        stray.records[0].recorded = Some(Txid::from_byte_array([3; 32]).to_string());
        stray.records[0].scanned = Some(1);
        // Nor is a record whose payload is not what its attempts carry, nor
        // a recorded carrier without its scan height.
        let mut other_bytes = original();
        other_bytes.records[0].payload = sha256::Hash::hash(b"other").to_string();
        let mut unplaced = original();
        unplaced.records[0].recorded = Some(posted[0].0.compute_txid().to_string());
        let repeat_generation = elsewhere(original());
        let mut separate = elsewhere(original());
        separate.records[1].generation += 1;
        for bad in [
            &same_anchor,
            &repeat_generation,
            &stray,
            &other_bytes,
            &unplaced,
        ] {
            let error = reopen(&serde_json::to_vec(bad).unwrap()).unwrap_err();
            assert!(matches!(error, DaError::State(_)), "{error:?}");
        }
        reopen(&serde_json::to_vec(&separate).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        server.abort();
    }

    /// A payload asked to land again, under a new generation, gets a record
    /// of its own on another anchor, even when the earlier attempt is the
    /// one confirmed, and a retry of that generation after a repeat that
    /// could not be built does not fall back on the earlier record.
    #[tokio::test]
    async fn a_repeat_gets_a_record_and_anchor_of_its_own() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let first = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let second = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(first, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        assert!(matches!(
            da.publish(b"payload", 1).await,
            Err(DaError::NoAnchor)
        ));
        assert!(matches!(
            da.publish(b"payload", 1).await,
            Err(DaError::NoAnchor)
        ));
        chain.lock().unwrap().utxos.push(listed(second, 100_000));
        let again = da.publish(b"payload", 1).await.unwrap();
        assert_ne!(again, id);
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 2);
        assert_eq!(posted[1].0.input[0].previous_output, second);
        assert_eq!(posted[1].0.lock_time.to_consensus_u32(), 1);
        let records = da.records.lock().unwrap().clone();
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].generation, records[1].generation), (0, 1));
        assert_eq!(da.generation(&id.to_string(), b"payload"), Some(0));
        assert_eq!(da.generation(&again.to_string(), b"payload"), Some(1));
        // A carrier of other bytes under the same txid is not the record's.
        assert_eq!(da.generation(&id.to_string(), b"other"), None);
        server.abort();
    }

    /// Another spender of an anchor counts only where it is now: one the
    /// outspend answer names in a block a reorganisation left behind is no
    /// evidence the anchor is lost.
    #[tokio::test]
    async fn an_orphaned_spender_does_not_lose_an_anchor() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let rival = (da.builder())
            .build(b"rival", vec![(funds, 100_000)])
            .unwrap()
            .remove(0);
        {
            let mut chain = chain.lock().unwrap();
            chain.visible.insert(rival.compute_txid());
            chain.confirmed.insert(rival.compute_txid());
            chain.posted.push((rival.clone(), 200));
        }
        let spender = |ours: Vec<Txid>| {
            let da = &da;
            async move {
                (da.backend())
                    .spender(funds, &ours, &da.address(), &da.descriptor)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(spender(vec![]).await, Spend::Other);
        assert_eq!(
            spender(vec![rival.compute_txid()]).await,
            Spend::Ours(rival.compute_txid())
        );
        chain
            .lock()
            .unwrap()
            .orphaned
            .insert(block_of(&rival).block_hash());
        assert_eq!(spender(vec![]).await, Spend::Unknown);
        server.abort();
    }

    /// A cached outspend answer can name an attempt of ours that a
    /// reorganisation took out: it is the spender only while the backend has
    /// it, and otherwise nothing is settled.
    #[tokio::test]
    async fn an_attempt_of_ours_spends_the_anchor_only_while_it_is_there() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let ours = Txid::from_byte_array([5; 32]);
        chain.lock().unwrap().spent_by.insert(funds, ours);
        let spender = || async {
            (da.backend())
                .spender(funds, &[ours], &da.address(), &da.descriptor)
                .await
                .unwrap()
        };
        chain.lock().unwrap().lost.insert(ours);
        assert_eq!(spender().await, Spend::Unknown);
        chain.lock().unwrap().lost.clear();
        assert_eq!(spender().await, Spend::Ours(ours));
        server.abort();
    }

    /// A listing can call an output confirmed that a reorganisation took
    /// out. It is not pinned as an anchor, which would stall the record:
    /// the publication is anchored on an output that is there.
    #[tokio::test]
    async fn an_anchor_is_confirmed_on_the_best_chain() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let gone = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let there = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(gone, 200_000), listed(there, 100_000)];
            chain.lost.insert(gone.txid);
        }
        da.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].0.input[0].previous_output, there);
        assert!(posted[0].0.input.iter().all(|i| i.previous_output != gone));
        server.abort();
    }

    /// A record whose save fails is not kept, and nothing of it is sent: a
    /// later retry cannot broadcast what a restart would not find.
    #[tokio::test]
    async fn nothing_is_sent_that_is_not_saved() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let dir = std::env::temp_dir().join(format!("glass-da-unsaved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = da.with_state(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        chain.lock().unwrap().utxos = vec![listed(funds, 100_000)];
        for _ in 0..2 {
            assert!(matches!(
                da.publish(b"payload", 0).await,
                Err(DaError::State(_))
            ));
        }
        assert!(da.records.lock().unwrap().is_empty());
        assert!(chain.lock().unwrap().posted.is_empty());
        server.abort();
    }

    /// A landing deep enough is forgotten only once the caller recorded it:
    /// until then a retry may still come, and must find the record's anchor.
    #[tokio::test]
    async fn a_record_is_kept_until_its_landing_is_recorded() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let outputs = outputs_of(7, 4, 100_000);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = outputs.iter().map(|(o, sats)| listed(*o, *sats)).collect();
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH;
        }
        let first = da.publish(b"first", 0).await.unwrap();
        chain.lock().unwrap().prune_on(first.0);
        da.publish(b"second", 0).await.unwrap();
        assert_eq!(da.records.lock().unwrap().len(), 2);
        // The word is for one payload: a scan of other bytes under the same
        // txid does not let this record go.
        da.recorded(&first.to_string(), b"second", 1);
        assert!(
            da.records
                .lock()
                .unwrap()
                .iter()
                .all(|r| r.recorded.is_none())
        );
        assert_eq!(da.unrecorded()[0], (first.to_string(), b"first".to_vec()));
        // Scanned at the tip, its landing is not deep enough to be asked
        // about, however deep the backend would say it is.
        da.recorded(&first.to_string(), b"first", PRUNE_DEPTH);
        assert_eq!(
            da.recorded_handles(),
            [(first.to_string(), b"first".to_vec(), PRUNE_DEPTH)]
        );
        da.revoked(&first.to_string(), b"second");
        assert_eq!(da.recorded_handles().len(), 1, "revoked for other bytes");
        da.publish(b"third", 0).await.unwrap();
        assert_eq!(da.records.lock().unwrap().len(), 3, "scanned too recently");
        da.recorded(&first.to_string(), b"first", 1);
        da.publish(b"fourth", 0).await.unwrap();
        let records = da.records.lock().unwrap().clone();
        assert_eq!(records.len(), 3);
        assert!(!records.iter().any(|record| record.holds(&first)));
        assert_eq!(da.generation(&first.to_string(), b"first"), None);
        server.abort();
    }

    #[tokio::test]
    async fn recorded_landings_at_different_heights_share_one_header_walk() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = outputs_of(7, 2, 100_000)
                .into_iter()
                .map(|(output, sats)| listed(output, sats))
                .collect();
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let first = da.publish(b"first", 0).await.unwrap();
        let second = da.publish(b"second", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.tip = PRUNE_DEPTH + 1;
            // The first record landed later. Only the second needs the page
            // starting at height one.
            chain.prune_on_chain(&[second.0, first.0]);
        }
        da.recorded(&first.to_string(), b"first", 2);
        da.recorded(&second.to_string(), b"second", 1);

        da.prune().await;

        assert!(da.records.lock().unwrap().is_empty());
        let expected: Vec<_> = std::iter::once(None)
            .chain((1..=10).map(|page| Some(PRUNE_DEPTH + 1 - 10 * page)))
            .collect();
        assert_eq!(chain.lock().unwrap().header_requests, expected);
        server.abort();
    }

    #[tokio::test]
    async fn a_record_is_kept_when_its_landing_is_off_the_tip_chain() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = outputs_of(7, 2, 100_000)
                .into_iter()
                .map(|(output, sats)| listed(output, sats))
                .collect();
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH;
        }
        let stale = da.publish(b"stale", 0).await.unwrap();
        let active = da.publish(b"active", 0).await.unwrap();
        // The cached spend and status still report the recorded carrier as
        // confirmed at height one, while the headers lead to another block.
        chain.lock().unwrap().prune_on(active.0);
        da.recorded(&stale.to_string(), b"stale", 1);

        da.prune().await;

        assert_eq!(da.generation(&stale.to_string(), b"stale"), Some(0));
        assert_eq!(chain.lock().unwrap().header_requests.len(), 10);
        // With the same spend and status, putting its block on the tip's
        // chain makes the record eligible for removal.
        chain.lock().unwrap().prune_on(stale.0);
        da.prune().await;
        assert_eq!(da.generation(&stale.to_string(), b"stale"), None);
        server.abort();
    }

    #[tokio::test]
    async fn a_record_is_kept_when_a_header_does_not_match_its_hash() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.prune_on(id.0);
            chain.corrupt_tip = true;
        }
        da.recorded(&id.to_string(), b"payload", 1);

        da.prune().await;

        assert_eq!(da.generation(&id.to_string(), b"payload"), Some(0));
        assert_eq!(chain.lock().unwrap().header_requests, [None]);
        chain.lock().unwrap().corrupt_tip = false;
        da.prune().await;
        assert_eq!(da.generation(&id.to_string(), b"payload"), None);
        server.abort();
    }

    /// A reorganisation mined the carrier again lower down, and the writes
    /// of both the revocation and the rescan failed: the record still names
    /// the carrier at the dropped height, so the landing below it is not
    /// walked to. Once the caller's reconciliation gives the height again
    /// (see `Publisher::acknowledge_scanned`) and the save works, the record
    /// goes.
    #[tokio::test]
    async fn a_relanding_whose_writes_failed_recovers() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let dir = std::env::temp_dir().join(format!("glass-da-relanded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = da.with_state(&dir).unwrap();
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH + 4;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        // First scanned at height five; the block now holding it is at one.
        chain.lock().unwrap().prune_on(id.0);
        da.recorded(&id.to_string(), b"payload", 5);
        std::fs::remove_dir_all(&dir).unwrap();
        da.revoked(&id.to_string(), b"payload");
        da.recorded(&id.to_string(), b"payload", 1);
        let held = |da: &AnnexDa| {
            let records = da.records.lock().unwrap();
            (records[0].recorded, records[0].scanned)
        };
        assert_eq!(held(&da), (Some(id.0), Some(5)));

        da.prune().await;

        assert_eq!(da.generation(&id.to_string(), b"payload"), Some(0));
        assert!(chain.lock().unwrap().header_requests.is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        da.recorded(&id.to_string(), b"payload", 1);
        assert_eq!(held(&da), (Some(id.0), Some(1)));
        da.prune().await;
        assert_eq!(da.generation(&id.to_string(), b"payload"), None);
        let _ = std::fs::remove_dir_all(&dir);
        server.abort();
    }

    /// A header page that fails below one landing still lets a newer
    /// landing, whose ancestry the walk had verified above the failure, go.
    #[tokio::test]
    async fn a_failed_older_page_does_not_keep_a_verified_landing() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = outputs_of(7, 2, 100_000)
                .into_iter()
                .map(|(output, sats)| listed(output, sats))
                .collect();
            chain.show_posted = true;
            chain.confirm_posted = true;
        }
        let older = da.publish(b"older", 0).await.unwrap();
        let newer = da.publish(b"newer", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.tip = PRUNE_DEPTH + 1;
            chain.prune_on_chain(&[older.0, newer.0]);
            // Only the older landing needs the page starting at height one.
            chain.failing_page = Some(1);
        }
        da.recorded(&older.to_string(), b"older", 1);
        da.recorded(&newer.to_string(), b"newer", 2);

        da.prune().await;

        assert_eq!(da.generation(&older.to_string(), b"older"), Some(0));
        assert_eq!(da.generation(&newer.to_string(), b"newer"), None);
        chain.lock().unwrap().failing_page = None;
        da.prune().await;
        assert!(da.records.lock().unwrap().is_empty());
        server.abort();
    }

    /// The block at full depth on the tip's chain holds the carrier's txid
    /// with another witness than the attempt stored: that is not the
    /// publication's landing, and the record is kept.
    #[tokio::test]
    async fn a_landing_with_another_witness_is_kept() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.prune_on(id.0);
            chain.malleate(id.0);
        }
        da.recorded(&id.to_string(), b"payload", 1);

        da.prune().await;

        assert_eq!(da.generation(&id.to_string(), b"payload"), Some(0));
        // The walk did reach it: only the witness kept the record.
        assert_eq!(chain.lock().unwrap().header_requests.len(), 10);
        chain.lock().unwrap().prune_on(id.0);
        da.prune().await;
        assert_eq!(da.generation(&id.to_string(), b"payload"), None);
        server.abort();
    }

    /// A landing reported below the height its carrier was scanned at
    /// cannot be the one the scan found. The record is kept, and no header
    /// walk is sent down to that height.
    #[tokio::test]
    async fn a_landing_below_its_scan_is_not_walked_to() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let funds = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(funds, 100_000)];
            chain.show_posted = true;
            chain.confirm_posted = true;
            chain.tip = PRUNE_DEPTH + 1;
        }
        let id = da.publish(b"payload", 0).await.unwrap();
        // Its block is at height one.
        chain.lock().unwrap().prune_on(id.0);
        da.recorded(&id.to_string(), b"payload", 2);

        da.prune().await;

        assert_eq!(da.generation(&id.to_string(), b"payload"), Some(0));
        assert!(chain.lock().unwrap().header_requests.is_empty());
        // Scanned where it landed, the same answers let it go.
        da.recorded(&id.to_string(), b"payload", 1);
        da.prune().await;
        assert_eq!(da.generation(&id.to_string(), b"payload"), None);
        server.abort();
    }

    /// An anchor is a confirmed output. With only unconfirmed change of our
    /// own to spend, no new record is made: it waits for a block.
    #[tokio::test]
    async fn no_anchor_without_a_confirmed_output() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let change = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        da.own_txids.lock().unwrap().accepted(change.txid);
        chain.lock().unwrap().utxos = vec![serde_json::json!({
            "txid": change.txid,
            "vout": change.vout,
            "value": 100_000,
            "status": { "confirmed": false },
        })];
        assert!(matches!(
            da.publish(b"payload", 0).await,
            Err(DaError::NoAnchor)
        ));
        assert!(chain.lock().unwrap().posted.is_empty());
        server.abort();
    }

    /// A listing that keeps offering spent outputs is worked through across
    /// attempts: each picks again a bounded number of times, and the next
    /// starts from what the last one learned.
    #[tokio::test]
    async fn spent_outputs_found_in_one_attempt_are_not_asked_about_in_the_next() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        // Any one of them pays for the publication, so each pick asks about one.
        let spent = outputs_of(7, MAX_RESELECTIONS + 1, 500_000);
        let unspent = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = spent.iter().map(|(o, sats)| listed(*o, *sats)).collect();
            chain.utxos.push(listed(unspent, 100_000));
            chain.spent = spent.iter().map(|(outpoint, _)| *outpoint).collect();
            chain.show_posted = true;
        }
        assert!(matches!(
            da.publish(b"payload", 0).await,
            Err(DaError::StaleUtxos)
        ));
        da.publish(b"payload", 1).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].0.input[0].previous_output, unspent);
        server.abort();
    }

    /// Esplora's listing can offer an output that a pending transaction
    /// spends: its mempool filter reads one page of 50 transactions, which a
    /// stranger can fill. Each chosen input is asked about by itself, and one
    /// reported spent is not used.
    #[tokio::test]
    async fn an_input_the_backend_reports_spent_is_not_spent_again() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let spent = OutPoint::new(Txid::from_byte_array([7; 32]), 0);
        let unspent = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = vec![listed(spent, 500_000), listed(unspent, 100_000)];
            chain.spent.insert(spent);
            chain.show_posted = true;
        }
        da.publish(b"payload", 0).await.unwrap();
        let posted = chain.lock().unwrap().posted.clone();
        let inputs: Vec<OutPoint> = posted[0]
            .0
            .input
            .iter()
            .map(|i| i.previous_output)
            .collect();
        assert_eq!(inputs, [unspent]);

        // With nothing else to spend the publication fails; it does not
        // double-spend.
        chain.lock().unwrap().utxos = vec![listed(spent, 500_000)];
        assert!(matches!(
            da.publish(b"more", 0).await,
            Err(DaError::NoAnchor)
        ));
        assert_eq!(chain.lock().unwrap().posted.len(), 1);
        server.abort();
    }

    /// The payload must round-trip through the annex of input 0: the witness's
    /// taproot annex is `0x50 || 0x00 || payload`.
    #[test]
    fn build_annex_tx_roundtrips_payload() {
        let da = offline_da(""); // no mining → one signing pass

        let cases: &[&[u8]] = &[b"", b"hello", &[0x42; 520], &[0x42; 1500], &[0x42; 5000]];

        for &payload in cases {
            let tx = da
                .builder()
                .build_annex_tx(payload, fake_utxos(1))
                .expect("build");
            let annex = tx.input[0]
                .witness
                .taproot_annex()
                .expect("input 0 carries an annex");

            assert_eq!(annex[0], ANNEX_PREFIX, "annex must start with ANNEX_PREFIX");
            assert_eq!(annex[1], ANNEX_DATA_TAG, "annex tag must be ANNEX_DATA_TAG");
            assert_eq!(
                &annex[2..],
                payload,
                "payload roundtrip failed for {} bytes",
                payload.len()
            );
        }
    }

    /// The fee estimate must match the actual signed transaction exactly: at
    /// 1 sat/vB the deducted fee equals the signed tx's vsize. An under-estimate
    /// would under-fee the tx (relay rejection); an over-estimate would
    /// silently overpay. Exercised across payload sizes and input counts (the
    /// extra inputs are plain key-spends without an annex).
    #[test]
    fn fee_estimate_matches_actual_signed_size() {
        let da = offline_da("");

        for &size in &[0usize, 100, 252, 253, 1500, 5000] {
            for &n_inputs in &[1usize, 3] {
                let data = vec![0x42u8; size];
                let utxos = fake_utxos(n_inputs);
                let total: u64 = utxos.iter().map(|(_, s)| *s).sum();

                let tx = da.builder().build_annex_tx(&data, utxos).expect("build");
                let fee = total - tx.output[0].value.to_sat();

                assert_eq!(
                    fee,
                    tx.weight().to_vbytes_ceil(),
                    "fee {fee} vs actual vsize {} (size {size}, {n_inputs} inputs)",
                    tx.weight().to_vbytes_ceil(),
                );

                // Only input 0 carries the annex.
                assert!(tx.input[0].witness.taproot_annex().is_some());
                for input in &tx.input[1..] {
                    assert!(input.witness.taproot_annex().is_none());
                }
            }
        }
    }

    /// `extract_payload` recovers exactly what `build_annex_tx` framed, and
    /// returns `None` for a transaction without our annex.
    #[test]
    fn extract_payload_roundtrips() {
        let da = offline_da("");

        for &payload in &[&b""[..], b"hello", &[0x42; 1000]] {
            let tx = da
                .builder()
                .build_annex_tx(payload, fake_utxos(1))
                .expect("build");
            assert_eq!(extract_payload(&tx).as_deref(), Some(payload));
        }

        // A transaction with no annex (empty witness) is not ours.
        let mut bare = da
            .builder()
            .build_annex_tx(b"x", fake_utxos(1))
            .expect("build");
        bare.input[0].witness = Witness::new();
        assert_eq!(extract_payload(&bare), None);
    }

    /// A marker is at most a txid long: a longer one matches no transaction.
    #[test]
    fn a_marker_longer_than_a_txid_is_refused() {
        let da = |marker: &str| {
            AnnexDa::new(
                test_key(),
                BitcoinNetwork::regtest(crate::da::network::RpcConfig::new(
                    "http://127.0.0.1:18443",
                )),
                marker,
                Carrier::Annex,
            )
        };
        assert!(da(&"ab".repeat(32)).is_ok());
        assert!(matches!(
            da(&"ab".repeat(33)),
            Err(DaError::MarkerPrefixTooLong(33))
        ));
    }

    /// Mining yields a txid whose *displayed* hex starts with the marker, and
    /// `txid_matches_marker` agrees with that displayed order.
    #[test]
    fn mined_txid_matches_displayed_marker() {
        let da = offline_da("ab"); // 1 byte → ~256 attempts on average

        let tx = da
            .builder()
            .build_annex_tx(b"hello", fake_utxos(1))
            .expect("build");
        let txid = tx.compute_txid();
        assert!(txid.to_string().starts_with("ab"), "displayed txid: {txid}");
        assert!(txid_matches_marker(&txid, &[0xab]));
        assert!(!txid_matches_marker(&txid, &[0xff]));
    }

    /// The commit-reveal pair: the reveal spends the commit's envelope output
    /// by script path, under a valid signature and control block, and carries
    /// the payload byte for byte; each fee estimate equals its signed
    /// transaction's vsize, as for the annex transaction.
    #[test]
    fn commit_reveal_roundtrips_payload_and_fees() {
        use ::bitcoin::taproot::ControlBlock;

        let da = offline_da("");
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &test_key());
        let (xonly, _) = XOnlyPublicKey::from_keypair(&keypair);

        for &size in &[0usize, 100, 520, 521, 1500, 5000] {
            for &n_inputs in &[1usize, 3] {
                let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
                let utxos = fake_utxos(n_inputs);
                let total: u64 = utxos.iter().map(|(_, s)| *s).sum();
                let (commit, reveal) = da
                    .builder()
                    .build_commit_reveal(&data, utxos)
                    .expect("build");

                let envelope_out = &commit.output[0];
                let commit_fee =
                    total - envelope_out.value.to_sat() - commit.output[1].value.to_sat();
                assert_eq!(
                    commit_fee,
                    commit.weight().to_vbytes_ceil(),
                    "commit, {size} B"
                );
                assert!(commit.input.iter().all(|i| i.witness.len() == 1));
                let reveal_fee = envelope_out.value.to_sat() - reveal.output[0].value.to_sat();
                assert_eq!(
                    reveal_fee,
                    reveal.weight().to_vbytes_ceil(),
                    "reveal, {size} B"
                );
                assert_eq!(reveal.output[0].script_pubkey, da.address().script_pubkey());

                assert_eq!(
                    reveal.input[0].previous_output,
                    OutPoint::new(commit.compute_txid(), 0)
                );
                assert_eq!(extract_payload(&reveal), Some(data.clone()));
                assert_eq!(extract_payload(&commit), None);

                // The script path opens the commit's output, and the leaf's
                // key signed the reveal.
                let witness = &reveal.input[0].witness;
                let script = witness
                    .taproot_leaf_script()
                    .expect("a script-path spend")
                    .script;
                let control_block = ControlBlock::decode(&witness[2]).expect("control block");
                let output_key =
                    XOnlyPublicKey::from_slice(&envelope_out.script_pubkey.as_bytes()[2..])
                        .expect("P2TR output key");
                assert!(control_block.verify_taproot_commitment(SECP256K1, output_key, script));
                let sighash = SighashCache::new(&reveal)
                    .taproot_script_spend_signature_hash(
                        0,
                        &Prevouts::All(std::slice::from_ref(envelope_out)),
                        TapLeafHash::from_script(script, LeafVersion::TapScript),
                        TapSighashType::Default,
                    )
                    .unwrap();
                let msg = secp256k1::Message::from_digest_slice(&sighash[..]).unwrap();
                let sig = secp256k1::schnorr::Signature::from_slice(&witness[0]).unwrap();
                SECP256K1
                    .verify_schnorr(&sig, &msg, &xonly)
                    .expect("reveal signature verifies");
            }
        }
    }

    /// At any fee rate each transaction pays exactly that rate's fee for its
    /// signed virtual size, rounded up as Bitcoin Core rounds what it
    /// requires; an output worth no more than an input costs at the rate is
    /// not spent; and the reveal of a payload of any size pays most.
    #[test]
    fn every_transaction_pays_the_rate_for_its_signed_size() {
        for sat_per_kvb in [1_000, 2_500, 7_777, 50_000] {
            let fee_rate = FeeRate::from_sat_per_kvb(sat_per_kvb);
            for carrier in [Carrier::Annex, Carrier::Witness] {
                let builder = TxBuilder {
                    fee_rate,
                    carrier,
                    ..offline_da("").builder()
                };
                for size in [0usize, 253, 5_000] {
                    let data = vec![0x42; size];
                    let utxos = fake_utxos(2);
                    let txs = builder.build(&data, utxos.clone()).expect("build");
                    let mut value_in: HashMap<OutPoint, u64> = utxos.into_iter().collect();
                    for tx in &txs {
                        for (vout, out) in tx.output.iter().enumerate() {
                            let outpoint = OutPoint::new(tx.compute_txid(), vout as u32);
                            value_in.insert(outpoint, out.value.to_sat());
                        }
                    }
                    let fees: Vec<u64> = (txs.iter())
                        .map(|tx| {
                            let spent: u64 = (tx.input.iter())
                                .map(|input| value_in[&input.previous_output])
                                .sum();
                            let paid =
                                spent - tx.output.iter().map(|o| o.value.to_sat()).sum::<u64>();
                            let vsize = tx.weight().to_vbytes_ceil();
                            assert_eq!(paid, fee_rate.fee(vsize), "{carrier:?} {size} B");
                            paid
                        })
                        .collect();
                    if let [commit, reveal] = fees[..]
                        && size >= 1_000
                    {
                        assert!(reveal > commit, "{commit} {reveal}");
                    }
                }
                let worthless = outputs_of(2, 10, builder.input_cost());
                assert!(matches!(
                    builder.select(b"x", worthless, None),
                    Err(DaError::InsufficientFunds { inputs: 0, .. })
                ));
                assert_eq!(builder.input_cost(), fee_rate.fee(58));
            }
        }
    }

    /// Validator sequencing and the witness carrier compose: a batch of
    /// complete L2 blocks survives the commit-reveal envelope unchanged and
    /// replays to the validator's signed root.
    #[test]
    fn validator_batch_roundtrips_through_commit_reveal() {
        use glass_core::ledger::{Archival, Ledger, LedgerConfig, batch::Batch};
        use glass_core::parameters::{Consensus, Sequencing};
        use glass_core::testing::{sigil, test_validator};

        let config = LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        };
        let mut validator = Ledger::<Archival>::new(config);
        let blocks = [vec![sigil(1), sigil(2)], vec![sigil(3)]]
            .into_iter()
            .map(|sigils| {
                validator
                    .sequence_block(&sigils, &test_validator())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let payload = Batch::encode_blocks(&blocks, &validator);
        let (commit, reveal) = offline_da("")
            .builder()
            .build_commit_reveal(&payload, fake_utxos(1))
            .unwrap();
        assert_eq!(extract_payload(&commit), None);
        let recovered = extract_payload(&reveal).unwrap();
        assert_eq!(recovered, payload);
        assert_eq!(Batch::decode(&recovered).unwrap().encode(), payload);
        let mut follower = Ledger::<Archival>::new(config);
        assert_eq!(follower.ingest_block(10, [recovered]).accepted, 3);
        assert_eq!(follower.root(), validator.root());
    }

    /// Mining grinds the reveal's txid, the one a scanner fetches, to the
    /// marker.
    #[test]
    fn reveal_txid_is_mined_to_marker() {
        let da = offline_da("ab");

        let (_, reveal) = da
            .builder()
            .build_commit_reveal(b"hello", fake_utxos(1))
            .expect("build");
        let txid = reveal.compute_txid();
        assert!(txid.to_string().starts_with("ab"), "displayed txid: {txid}");
        assert!(txid_matches_marker(&txid, &[0xab]));
    }

    /// The scanner's extraction reads the same bytes from either carrier, and
    /// nothing from a script-path spend of any other leaf.
    #[test]
    fn extract_payload_reads_both_carriers() {
        let da = offline_da("");
        let payload = [0x42u8; 1500];

        let annex = da
            .builder()
            .build_annex_tx(&payload, fake_utxos(1))
            .expect("build");
        let (_, reveal) = da
            .builder()
            .build_commit_reveal(&payload, fake_utxos(1))
            .expect("build");
        assert_eq!(extract_payload(&annex).as_deref(), Some(&payload[..]));
        assert_eq!(extract_payload(&reveal).as_deref(), Some(&payload[..]));

        // The same spend with another leaf script in place of the envelope.
        let mut other = reveal.clone();
        let parts: Vec<Vec<u8>> = other.input[0].witness.iter().map(<[u8]>::to_vec).collect();
        let plain = ::bitcoin::script::Builder::new()
            .push_opcode(::bitcoin::opcodes::OP_TRUE)
            .into_script();
        other.input[0].witness =
            Witness::from_slice(&[&parts[0][..], plain.as_bytes(), &parts[2][..]]);
        assert_eq!(extract_payload(&other), None);
    }

    /// The carrier and framing come from the transaction, in order: the annex
    /// as its two bytes, the witness as signature, leaf script tokens (the
    /// data in pushes of at most 520 bytes) and control block.
    #[test]
    fn carried_names_the_carrier_and_lays_out_its_framing() {
        let da = offline_da("");
        let payload = [0x42u8; 1100];

        let annex = carried(
            &da.builder()
                .build_annex_tx(&payload, fake_utxos(1))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(annex.carrier, Carrier::Annex);
        assert_eq!(
            annex.framing,
            [
                FramingPart::AnnexPrefix { hex: "50".into() },
                FramingPart::AnnexTag { hex: "00".into() },
            ]
        );
        assert_eq!((annex.payload.len(), annex.bytes), (1100, 1102));
        assert_eq!(
            annex.witness.unwrap(),
            WitnessElement {
                witness_index: 1,
                witness_hex: format!("5000{}", hex::encode(payload)),
            }
        );

        let (_, reveal) = da
            .builder()
            .build_commit_reveal(&payload, fake_utxos(1))
            .expect("build");
        let witness = carried(&reveal).unwrap();
        assert_eq!(witness.carrier, Carrier::Witness);
        assert_eq!(witness.payload, payload);
        let kinds: Vec<&str> = witness
            .framing
            .iter()
            .map(|part| match part {
                FramingPart::Signature { .. } => "sig",
                FramingPart::Key { .. } => "key",
                FramingPart::Op { name } => name,
                FramingPart::EnvelopeTag { .. } => "tag",
                FramingPart::Data { .. } => "data",
                FramingPart::ControlBlock { .. } => "control",
                _ => "annex",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "sig",
                "key",
                "OP_CHECKSIG",
                "OP_FALSE",
                "OP_IF",
                "tag",
                "data",
                "data",
                "data",
                "OP_ENDIF",
                "control"
            ]
        );
        let script = reveal.input[0].witness.nth(1).unwrap();
        assert_eq!(
            witness.witness.unwrap(),
            WitnessElement {
                witness_index: 1,
                witness_hex: hex::encode(script),
            }
        );
        let pushes: Vec<_> = witness
            .framing
            .iter()
            .filter_map(|part| match part {
                FramingPart::Data { bytes, offset } => Some(&script[*offset..*offset + *bytes]),
                _ => None,
            })
            .collect();
        assert_eq!(pushes, payload.chunks(520).collect::<Vec<_>>());

        // A non-minimal push in a script, an extra stack item and an unrelated
        // annex must preserve both the original bytes and their locations.
        let mut modified = reveal.clone();
        let mut changed_script = script.to_vec();
        let push = pushes.last().unwrap();
        let start = script.len() - 1 - push.len();
        changed_script.splice(start - 1..start, [0x4c, push.len() as u8]); // OP_PUSHDATA1
        let stack = &reveal.input[0].witness;
        modified.input[0].witness = Witness::from_slice(&[
            &[][..],
            stack.nth(0).unwrap(),
            &changed_script,
            stack.nth(2).unwrap(),
            &[ANNEX_PREFIX, 0xff],
        ]);
        let modified = carried(&modified).unwrap();
        assert_eq!(modified.payload, payload);
        assert_eq!(
            modified.framing[0],
            FramingPart::Signature {
                hex: hex::encode(stack.nth(0).unwrap())
            }
        );
        assert_eq!(
            modified.framing.last(),
            Some(&FramingPart::ControlBlock {
                hex: hex::encode(stack.nth(2).unwrap())
            })
        );
        assert_eq!(
            modified.witness.unwrap(),
            WitnessElement {
                witness_index: 2,
                witness_hex: hex::encode(&changed_script),
            }
        );
        assert!(modified.framing.contains(&FramingPart::Data {
            bytes: 60,
            offset: start + 1,
        }));

        let mut unsigned = reveal.clone();
        unsigned.input[0].witness = Witness::from_slice(&[script, stack.nth(2).unwrap()]);
        let view = carried(&unsigned).unwrap();
        assert_eq!(view.witness.unwrap().witness_index, 0);
        assert!(
            !view
                .framing
                .iter()
                .any(|part| matches!(part, FramingPart::Signature { .. }))
        );
        assert_eq!(extract_payload(&unsigned), Some(view.payload));
    }

    /// Full round-trip against Mutinynet: publish a payload, wait for it to be
    /// confirmed in a block, then scan that block back and check the payload
    /// matches. Exercises the real publish and pull-based scan paths together.
    ///
    /// `#[ignore]` — needs network access and a funded publisher address. If it
    /// fails with InsufficientFunds, fund the printed address from a faucet
    /// (<https://faucet.mutinynet.com/>) and re-run.
    ///
    /// Run with `cargo test publish_and_scan_mutinynet -- --ignored --nocapture`.
    /// Takes ~30-60s while it waits for the next block(s).
    #[tokio::test]
    #[ignore]
    async fn publish_and_scan_mutinynet() {
        let da = shared_da();

        println!("Publisher address: {}", da.address());

        // Bound the whole publish+scan so the test fails fast instead of hanging
        // forever if the tx never gets mined (or the chain stalls). ~4 min is
        // several Mutinynet blocks (~30s each).
        const TEST_TIMEOUT: Duration = Duration::from_secs(240);
        let payload = b"round-trip from glass_coins";

        let found = tokio::time::timeout(TEST_TIMEOUT, async {
            let start_tip = da.backend().tip_height().await.expect("height");

            let id = da
                .publish(payload, 0)
                .await
                .expect("publish (fund the address above if this is InsufficientFunds)");
            println!("published {id}; waiting for confirmation…");

            // The scanner waits for the next block carrying our data, skipping
            // empty ones — i.e. it blocks until the chain tip advances to a block
            // with our publication. Loop in case an unrelated marker-matching
            // publication confirms first; stop once we see our txid.
            let mut scanner = da.scanner(start_tip + 1);
            loop {
                let block = scanner.next_block().await.expect("scan");
                println!(
                    "scanned block {} ({}): {} publication(s)",
                    block.height,
                    block.hash,
                    block.publications.len()
                );
                if let Some(p) = block.publications.into_iter().find(|p| p.handle.0 == id.0) {
                    break p;
                }
            }
        })
        .await
        .expect("publication did not confirm within the timeout");

        assert_eq!(
            found.data, payload,
            "scanned payload matches what we published"
        );
    }

    /// Publish + scan against a real Mutinynet node's bitcoind JSON-RPC
    /// (the [`BitcoinNetwork::MutinynetRpc`] backend), typically reached
    /// through an SSH tunnel:
    ///
    /// ```text
    /// ssh -N -L 38332:localhost:38332 my-mutinynet-node &
    /// SCSV_RPC_USER=... SCSV_RPC_PASS=... \
    ///   cargo test mutinynet_rpc_publish_and_scan -- --ignored --nocapture
    /// ```
    ///
    /// Env: `SCSV_RPC_URL` (default `http://127.0.0.1:38332`),
    /// `SCSV_RPC_USER`, `SCSV_RPC_PASS`.
    ///
    /// Uses the shared test wallet key. The watch-only wallet import rescans
    /// the last ~4 days so existing change UTXOs are found — bounded, so it
    /// also works on pruned nodes (as long as the range is retained).
    #[tokio::test]
    #[ignore]
    async fn mutinynet_rpc_publish_and_scan() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use std::time::{SystemTime, UNIX_EPOCH};

        let url =
            std::env::var("SCSV_RPC_URL").unwrap_or_else(|_| "http://127.0.0.1:38332".to_string());
        let user = std::env::var("SCSV_RPC_USER").expect("set SCSV_RPC_USER");
        let pass = std::env::var("SCSV_RPC_PASS").expect("set SCSV_RPC_PASS");

        let four_days_ago = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs()
            - 4 * 24 * 3600;
        let config = RpcConfig::new(url)
            .with_auth(RpcAuth::UserPass(user, pass))
            .with_rescan(ImportRescan::Since(four_days_ago));

        let da = AnnexDa::new(
            super::test_support::shared_test_key(),
            BitcoinNetwork::mutinynet_rpc(config),
            "4242",
            Carrier::Annex,
        )
        .expect("config validates");
        println!("publisher address: {}", da.address());

        const TEST_TIMEOUT: Duration = Duration::from_secs(300);
        let payload = b"rpc round-trip from glass_coins";

        let found = tokio::time::timeout(TEST_TIMEOUT, async {
            let start_tip = da.backend().tip_height().await.expect("tip height");

            let id = da
                .publish(payload, 0)
                .await
                .expect("publish (fund the address above if this is InsufficientFunds)");
            println!("published {id}; waiting for confirmation…");

            let mut scanner = da.scanner(start_tip + 1);
            loop {
                let block = scanner.next_block().await.expect("scan");
                println!(
                    "scanned block {} ({}): {} publication(s)",
                    block.height,
                    block.hash,
                    block.publications.len()
                );
                if let Some(p) = block.publications.into_iter().find(|p| p.handle.0 == id.0) {
                    break p;
                }
            }
        })
        .await
        .expect("publication did not confirm within the timeout");

        assert_eq!(
            found.data, payload,
            "scanned payload matches what we published"
        );
    }

    /// End-to-end publish + scan against a local `bitcoind -regtest` via the
    /// [`BitcoinNetwork::Regtest`] RPC backend: mine funds to the publisher,
    /// publish one payload in an annex and another in a commit-reveal witness,
    /// mine a block, and scan both back from it.
    ///
    /// Also exercises the watch-only wallet setup with a full rescan
    /// (`ImportRescan::Full`): the coinbase funds land *before* the wallet
    /// exists, so without the rescan the publisher would see no UTXOs.
    ///
    /// `#[ignore]` — needs a local regtest node. The annex is non-standard,
    /// so it must run with `-acceptnonstdtxn=1` (the same policy Mutinynet
    /// runs):
    ///
    /// ```text
    /// bitcoind -regtest -daemon -acceptnonstdtxn=1 -rpcuser=scsv -rpcpassword=scsv
    /// cargo test regtest_rpc_round_trip -- --ignored --nocapture
    /// ```
    ///
    /// (On NixOS: `nix-shell -p bitcoind` first.)
    #[tokio::test]
    #[ignore]
    async fn regtest_rpc_round_trip() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());

        let config = RpcConfig::new(RPC_URL)
            .with_auth(auth())
            .with_rescan(ImportRescan::Full);
        let da = |carrier| {
            AnnexDa::new(
                test_key(),
                BitcoinNetwork::regtest(config.clone()),
                "4242",
                carrier,
            )
            .expect("config validates")
        };
        let mut annex_da = da(Carrier::Annex);
        let address = annex_da.address();
        println!("regtest publisher address: {address}");

        // Fund the publisher: 120 blocks so that 20 coinbases mature. The
        // first publication anchors on one of them, and the second on
        // another: an anchor is a confirmed output, and the first one's
        // change is not.
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        miner
            .generate_to_address(120, &address)
            .expect("mine funding blocks (is bitcoind -regtest running?)");

        let start_tip = annex_da.backend().tip_height().await.expect("tip height");

        let in_annex = b"regtest round-trip from glass_coins".to_vec();
        let in_witness = vec![0x5c; 1500];
        let annex_id = annex_da.publish(&in_annex, 0).await.expect("publish annex");
        println!("published {annex_id} in an annex");
        // Anchored on another confirmed output: the annex transaction's
        // change is not confirmed yet, and its own inputs are reserved.
        annex_da.carrier = Carrier::Witness;
        let reveal_id = annex_da
            .publish(&in_witness, 0)
            .await
            .expect("publish commit-reveal");
        println!("published {reveal_id} in a reveal");

        // Confirm both publications in one block and scan them back.
        miner
            .generate_to_address(1, &address)
            .expect("mine confirmation block");

        let block = tokio::time::timeout(Duration::from_secs(60), async {
            let mut scanner = annex_da.scanner(start_tip + 1);
            loop {
                let block = scanner.next_block().await.expect("scan");
                println!(
                    "scanned block {} ({}): {} publication(s)",
                    block.height,
                    block.hash,
                    block.publications.len()
                );
                if !block.publications.is_empty() {
                    break block;
                }
            }
        })
        .await
        .expect("publications did not appear within the timeout");

        // On anchors of their own, neither spends the other's outputs, so
        // the block may hold them in either order.
        let mut scanned: Vec<_> = block
            .publications
            .iter()
            .map(|p| (p.handle.0, p.data.clone()))
            .collect();
        scanned.sort();
        let mut published = vec![(annex_id.0, in_annex), (reveal_id.0, in_witness)];
        published.sort();
        assert_eq!(scanned, published, "one block carries both publications");
    }

    /// After the funding key changes, a lookup of an attempt the old key
    /// published, confirmed so that Bitcoin Core answers from its wallet,
    /// sets the watch wallet up with the configured address and descriptor
    /// as a pair: the new key's outputs are then listed and fund the next
    /// publication. Asked with the old address, Core would take it for
    /// already watched and never import the new descriptor.
    ///
    /// `#[ignore]`: needs the node [`regtest_rpc_round_trip`] describes.
    #[tokio::test]
    #[ignore]
    async fn regtest_a_key_change_keeps_the_watch_wallet_paired() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());
        let wallet = format!("glass-coins-key-change-{}", std::process::id());
        let backend = || {
            BitcoinNetwork::regtest(
                RpcConfig::new(RPC_URL)
                    .with_auth(auth())
                    .with_wallet(&wallet)
                    .with_rescan(ImportRescan::Full),
            )
        };
        let key = |byte: &str| SecretKey::from_str(&byte.repeat(64)).unwrap();
        let old = AnnexDa::new(key("3"), backend(), "", Carrier::Annex).expect("config");
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        miner
            .generate_to_address(101, &old.address())
            .expect("mine funding blocks (is bitcoind -regtest running?)");
        let payload = b"published under the old key";
        let id = old.publish(payload, 0).await.expect("publish");
        miner
            .generate_to_address(1, &old.address())
            .expect("confirm");

        let new = AnnexDa::new(key("4"), backend(), "", Carrier::Annex).expect("config");
        *new.records.lock().unwrap() = old.records.lock().unwrap().clone();
        miner
            .generate_to_address(101, &new.address())
            .expect("fund the new key");
        // The first wallet use of this instance: the confirmed old attempt.
        assert!(new.known(&id, payload).await.expect("known"));
        let listed = new.fetch_utxo_outpoints(None).await.expect("utxos");
        assert!(!listed.is_empty(), "the new key's outputs are watched");
        new.publish(b"published under the new key", 0)
            .await
            .expect("funded by the new key");
    }

    /// A publication on a local `bitcoind -regtest` pays its policy's rate:
    /// with no estimate above the floor, the floor, on both the commit and
    /// the reveal, each for its own size, which the node's mempool takes.
    ///
    /// `#[ignore]`: needs the node [`regtest_rpc_round_trip`] describes.
    #[tokio::test]
    #[ignore]
    async fn regtest_publishes_at_its_fee_rate() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());
        let config = RpcConfig::new(RPC_URL)
            .with_auth(auth())
            .with_wallet("glass-coins-fee-rate-test")
            .with_rescan(ImportRescan::Full);
        let floor = FeeRate::from_sat_per_kvb(3_000);
        let key = SecretKey::from_str(&"5e".repeat(32)).unwrap();
        let da = AnnexDa::new(key, BitcoinNetwork::regtest(config), "", Carrier::Witness)
            .expect("config validates")
            .with_fees(FeePolicy {
                floor,
                cap: FeeRate::from_sat_per_kvb(10_000),
                target_blocks: 2,
                bump_after: 0,
            });
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        miner
            .generate_to_address(101, &da.address())
            .expect("mine funding blocks (is bitcoind -regtest running?)");
        // A young regtest chain has no estimate, or one below the floor.
        let estimate = da.backend().fee_estimate(2).await.expect("estimate");
        assert!(estimate.is_none_or(|rate| rate <= floor));

        let id = da.publish(&[0x5c; 2_000], 0).await.expect("publish");
        let reveal = da.backend().transaction(id.0, None).await.unwrap().unwrap();
        let commit = reveal.input[0].previous_output.txid;
        for txid in [commit, id.0] {
            let entry = miner.get_mempool_entry(&txid).expect("in the mempool");
            assert_eq!(entry.fees.base.to_sat(), floor.fee(entry.vsize), "{txid}");
        }
        miner
            .generate_to_address(1, &da.address())
            .expect("confirm");
    }

    /// A reveal pending on a local `bitcoind -regtest` for the policy's
    /// blocks is replaced by one paying more, from the commit's change, and
    /// again from the same input; the old handle is no longer known, a
    /// retry answers with the newest, and the block that confirms the
    /// commit carries that reveal alone, with the same payload. A reveal
    /// that has not waited long enough is left alone.
    ///
    /// `#[ignore]`: needs the node [`regtest_rpc_round_trip`] describes, and
    /// `--test-threads=1`: another test mining meanwhile would age the
    /// reveal.
    #[tokio::test]
    #[ignore]
    async fn regtest_bumps_a_stuck_reveal() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());
        let config = RpcConfig::new(RPC_URL)
            .with_auth(auth())
            .with_wallet("glass-coins-fee-bump-test")
            .with_rescan(ImportRescan::Full);
        let key = SecretKey::from_str(&"6b".repeat(32)).unwrap();
        let policy = FeePolicy {
            floor: FeeRate::MIN_RELAY,
            cap: FeeRate::from_sat_per_kvb(50_000),
            target_blocks: 2,
            bump_after: 2,
        };
        let da = AnnexDa::new(key, BitcoinNetwork::regtest(config), "5c", Carrier::Witness)
            .expect("config validates")
            .with_fees(policy);
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        let address = da.address();
        miner
            .generate_to_address(101, &address)
            .expect("mine funding blocks (is bitcoind -regtest running?)");
        // Blocks that confirm nothing: the reveal waits through them.
        let empty_blocks = |n: usize| {
            for _ in 0..n {
                let _: serde_json::Value = miner
                    .call(
                        "generateblock",
                        &[
                            serde_json::json!(address.to_string()),
                            serde_json::json!([]),
                        ],
                    )
                    .expect("mine an empty block");
            }
        };
        let entry = |txid: Txid| miner.get_mempool_entry(&txid).ok();

        let data = vec![0x6b; 3_000];
        let live = FeeScope {
            live: vec![(data.clone(), 0)],
            dead: Vec::new(),
        };
        let first = da.publish(&data, 0).await.expect("publish");
        let reveal = da
            .backend()
            .transaction(first.0, None)
            .await
            .unwrap()
            .unwrap();
        let commit = reveal.input[0].previous_output.txid;
        let rate = |txid: Txid| {
            let entry = entry(txid).expect("pending");
            FeeRate::of(entry.fees.ancestor.to_sat(), entry.ancestor_size)
        };
        let before = rate(first.0);

        // Not yet waited long enough.
        empty_blocks(1);
        da.bump_fees(&live).await;
        assert!(da.known(&first, &data).await.unwrap());

        empty_blocks(1);
        // Waited long enough, but the caller's ledger would accept nothing
        // from the payload: no new fee is signed.
        da.bump_fees(&dead(&data)).await;
        assert!(entry(first.0).is_some(), "a dead payload is not replaced");
        // Nor is one the caller did not find live this round.
        da.bump_fees(&FeeScope::default()).await;
        assert!(
            entry(first.0).is_some(),
            "an unlooked-at payload is not replaced"
        );
        assert!(da.known(&first, &data).await.unwrap());
        da.bump_fees(&live).await;
        assert!(entry(first.0).is_none(), "the reveal was replaced");
        assert!(!da.known(&first, &data).await.unwrap());
        let second = da
            .publish(&data, 0)
            .await
            .expect("the retry finds the replacement");
        assert_ne!(second, first);
        assert!(da.known(&second, &data).await.unwrap());
        let bumped = da
            .backend()
            .transaction(second.0, None)
            .await
            .unwrap()
            .unwrap();
        assert!(txid_matches_marker(&second.0, &[0x5c]));
        assert_eq!(bumped.input[0].previous_output, OutPoint::new(commit, 0));
        assert_eq!(bumped.input[1].previous_output, OutPoint::new(commit, 1));
        assert_eq!(extract_payload(&bumped), Some(data.clone()));
        let after = rate(second.0);
        assert!(
            after.sat_per_kvb() * 2 >= before.sat_per_kvb() * 3,
            "{before} to {after}"
        );
        let paid = entry(second.0).unwrap();
        assert_eq!(paid.vsize, bumped.weight().to_vbytes_ceil());

        // Again, from the same input.
        empty_blocks(2);
        da.bump_fees(&live).await;
        let third = da
            .publish(&data, 0)
            .await
            .expect("the retry finds the replacement");
        assert_ne!(third, second);
        let again = da
            .backend()
            .transaction(third.0, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            again.input[1].previous_output,
            bumped.input[1].previous_output
        );
        assert!(rate(third.0) > after);

        // The commit and the newest reveal confirm together.
        let start = miner.get_block_count().unwrap() as u32 + 1;
        miner.generate_to_address(1, &address).expect("confirm");
        let block = da.scanner(start).next_block().await.expect("scan");
        let found: Vec<_> = (block.publications.iter())
            .map(|publication| (publication.handle.clone(), publication.data.clone()))
            .collect();
        assert_eq!(found, vec![(third.clone(), data.clone())]);
        assert!(!da.known(&first, &data).await.unwrap());
        assert!(!da.known(&second, &data).await.unwrap());
        assert!(da.known(&third, &data).await.unwrap());
        assert_eq!(da.publish(&data, 0).await.unwrap(), third);
        // Nothing pending: nothing to raise.
        empty_blocks(2);
        da.bump_fees(&live).await;
        assert!(da.known(&third, &data).await.unwrap());
    }

    /// On a local `bitcoind -regtest`, as the mainnet publisher runs: a
    /// record's first attempt spends its anchor and a second output, at a
    /// rate the mempool then outgrows, and a second attempt on the anchor
    /// alone, paying more, replaces it there. Bitcoin Core lists the second
    /// output as unspent again, and it stays the record's while either
    /// attempt may confirm; once the second attempt is in a block it funds
    /// other publications again.
    ///
    /// `#[ignore]`: needs the node [`regtest_rpc_round_trip`] describes.
    #[tokio::test]
    #[ignore]
    async fn regtest_a_replaced_attempt_releases_its_input_once_its_record_confirms() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());
        let config = RpcConfig::new(RPC_URL)
            .with_auth(auth())
            .with_wallet("glass-coins-release-test")
            .with_rescan(ImportRescan::Full);
        let key = SecretKey::from_str(&"6d".repeat(32)).unwrap();
        let da = AnnexDa::new(key, BitcoinNetwork::regtest(config), "", Carrier::Witness)
            .expect("config validates");
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        let address = da.address();
        miner
            .generate_to_address(102, &address)
            .expect("mine funding blocks (is bitcoind -regtest running?)");

        let mut funds = da.fetch_utxo_outpoints(None).await.unwrap();
        funds.sort();
        let (anchor, beside) = ((funds[0].0, funds[0].1), (funds[1].0, funds[1].1));
        let data = vec![0x6d; 3_000];
        let build = |lock_time, sat_per_kvb, inputs| {
            let builder = TxBuilder {
                lock_time,
                fee_rate: FeeRate::from_sat_per_kvb(sat_per_kvb),
                ..da.builder()
            };
            Arc::new(builder.build(&data, inputs).unwrap())
        };
        let first = build(0, 1_000, vec![anchor, beside]);
        da.add_record(Record {
            payload: sha256::Hash::hash(&data),
            anchor,
            generation: 0,
            lock_base: 0,
            attempts: vec![first.clone()],
            recorded: None,
            scanned: None,
        })
        .unwrap();
        da.send_attempt(&first, false).await.unwrap();
        let second = build(1, 20_000, vec![anchor]);
        da.add_attempt(anchor.0, second.clone()).unwrap();
        da.send_attempt(&second, false).await.unwrap();
        assert!(
            miner.get_mempool_entry(&first[0].compute_txid()).is_err(),
            "the second attempt replaced the first"
        );

        let listed = (da.backend())
            .spendable_utxos(&address, &da.descriptor)
            .await
            .unwrap();
        assert!(
            listed.iter().any(|(outpoint, _, _)| *outpoint == beside.0),
            "Bitcoin Core lists what the replaced attempt spent"
        );
        let offered = |utxos: Vec<(OutPoint, u64, bool)>| {
            utxos.iter().any(|(outpoint, _, _)| *outpoint == beside.0)
        };
        assert!(
            !offered(da.fetch_utxo_outpoints(None).await.unwrap()),
            "either attempt may still confirm"
        );
        miner.generate_to_address(1, &address).expect("confirm");
        assert!(
            offered(da.fetch_utxo_outpoints(None).await.unwrap()),
            "the first attempt cannot confirm any more"
        );
    }

    /// A dusted publisher address on a local `bitcoind -regtest`: the
    /// publisher's key pays its own address 2 000 outputs of 330 sats, as a
    /// stranger could, and once they confirm a publication in each carrier is
    /// still accepted by the node's mempool, spends a bounded number of
    /// inputs and is scanned back from the next block.
    ///
    /// `#[ignore]`: needs the node [`regtest_rpc_round_trip`] describes.
    #[tokio::test]
    #[ignore]
    async fn regtest_publishes_from_a_dusted_address() {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        use bitcoincore_rpc::RpcApi;

        const RPC_URL: &str = "http://127.0.0.1:18443";
        const DUST: usize = 2_000;
        let auth = || RpcAuth::UserPass("scsv".to_string(), "scsv".to_string());
        let key =
            SecretKey::from_str("2222222222222222222222222222222222222222222222222222222222222222")
                .unwrap();
        let config = RpcConfig::new(RPC_URL)
            .with_auth(auth())
            .with_wallet("glass-coins-dust-test")
            .with_rescan(ImportRescan::Full);
        let mut da = AnnexDa::new(key, BitcoinNetwork::regtest(config), "4242", Carrier::Annex)
            .expect("config validates");
        let address = da.address();
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        miner
            .generate_to_address(101, &address)
            .expect("mine funding blocks (is bitcoind -regtest running?)");

        // Dust the address from its own largest output.
        let funds = da.fetch_utxo_outpoints(None).await.expect("utxos");
        let (outpoint, sats, _) = *funds
            .iter()
            .max_by_key(|(_, sats, _)| *sats)
            .expect("funds");
        let funding = (outpoint, sats);
        let spk = address.script_pubkey();
        let mut outputs = vec![
            TxOut {
                value: Amount::from_sat(330),
                script_pubkey: spk.clone(),
            };
            DUST
        ];
        outputs.push(TxOut {
            value: Amount::from_sat(funding.1 - 330 * DUST as u64 - 100_000),
            script_pubkey: spk.clone(),
        });
        let mut dusting = key_spend(Version::TWO, &[funding], outputs);
        let prev_out = TxOut {
            value: Amount::from_sat(funding.1),
            script_pubkey: spk,
        };
        let keypair = secp256k1::Keypair::from_secret_key(SECP256K1, &key);
        taproot_key_spend_sign(&mut dusting, 0, &[prev_out], None, &keypair);
        da.backend().broadcast(&dusting).await.expect("dust");
        miner
            .generate_to_address(1, &address)
            .expect("confirm dust");
        let listed = da.fetch_utxo_outpoints(None).await.expect("utxos");
        assert!(listed.len() > DUST, "{} outputs listed", listed.len());

        let start_tip = da.backend().tip_height().await.expect("tip height");
        let in_annex = vec![0xa5; 3_000];
        let in_witness = vec![0x5c; 3_000];
        let annex_id = da.publish(&in_annex, 0).await.expect("publish annex");
        da.carrier = Carrier::Witness;
        let reveal_id = da.publish(&in_witness, 0).await.expect("publish reveal");

        let backend = da.backend();
        let fetch = |txid| async move {
            let tx = backend.transaction(txid, None).await.expect("fetch");
            tx.expect("in the mempool")
        };
        let annex_tx = fetch(annex_id.0).await;
        let commit = fetch(fetch(reveal_id.0).await.input[0].previous_output.txid).await;
        // Pending, each is read back from the mempool.
        assert!(da.known(&annex_id, &in_annex).await.expect("known"));
        assert!(da.known(&reveal_id, &in_witness).await.expect("known"));
        // The node names the spender of an anchor in its mempool: the annex
        // transaction is ours, and taken for nobody else's.
        let anchor = annex_tx.input[0].previous_output;
        let annex_txid = annex_tx.compute_txid();
        let spender = |ours: Vec<Txid>| {
            let da = &da;
            async move {
                (da.backend())
                    .spender(anchor, &ours, &da.address(), &da.descriptor)
                    .await
                    .expect("spender")
            }
        };
        assert_eq!(spender(vec![annex_txid]).await, Spend::Ours(annex_txid));
        assert_eq!(spender(vec![]).await, Spend::Unknown);
        // Each anchors on a confirmed output of its own.
        assert_ne!(commit.input[0].previous_output, anchor);
        assert!((listed.iter()).any(|(outpoint, _, confirmed)| *outpoint
            == commit.input[0].previous_output
            && *confirmed));
        for tx in [&annex_tx, &commit] {
            assert!(tx.input.len() <= MAX_INPUTS, "{} inputs", tx.input.len());
            assert!(tx.weight().to_wu() <= MAX_STANDARD_TX_WEIGHT);
        }
        // Each takes only what pays for it: a coinbase output alone does.
        assert_eq!((annex_tx.input.len(), commit.input.len()), (1, 1));

        miner.generate_to_address(1, &address).expect("confirm");
        let mut scanner = da.scanner(start_tip + 1);
        let block = tokio::time::timeout(Duration::from_secs(60), scanner.next_block())
            .await
            .expect("the block is scanned")
            .expect("scan");
        let mut scanned: Vec<_> = block
            .publications
            .iter()
            .map(|p| (p.handle.0, p.data.clone()))
            .collect();
        // A block orders its transactions by fee and dependency, not by
        // when they were sent.
        scanned.sort();
        let mut published = vec![
            (annex_id.0, in_annex.clone()),
            (reveal_id.0, in_witness.clone()),
        ];
        published.sort();
        // Confirmed, each is read back from its block (this node has no
        // transaction index) and answers a retry of its payload.
        assert_eq!(da.publish(&in_annex, 0).await.expect("retry"), annex_id);
        assert_eq!(da.publish(&in_witness, 0).await.expect("retry"), reveal_id);
        assert!(da.known(&annex_id, &in_annex).await.expect("known"));
        assert!(!da.known(&annex_id, &in_witness).await.expect("known"));
        assert_eq!(scanned, published);
    }
}
