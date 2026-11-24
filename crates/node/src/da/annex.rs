//! Taproot-[annex] data-availability backend.
//!
//! Serves any Bitcoin backend selected by [`BitcoinNetwork`] — hosted Mutinynet
//! esplora, a bitcoind over JSON-RPC, or local regtest — so it is named for the
//! annex framing it uses, not for Mutinynet specifically.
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
use super::network::BitcoinNetwork;
use super::{NullifierDa, NullifierScanner, ScannedBlock};
use ::bitcoin::{
    Address, Amount, BlockHash, OutPoint, ScriptBuf, Sequence, TapLeafHash, TapSighashType,
    Transaction, TxIn, TxOut, Txid, Weight, Witness,
    absolute::LockTime,
    hashes::Hash,
    key::TapTweak,
    locktime::absolute::Height,
    secp256k1::{self, SECP256K1, SecretKey, XOnlyPublicKey},
    sighash::{Annex, Prevouts, SighashCache},
    taproot::{ControlBlock, LeafVersion, TaprootBuilder},
    transaction::Version,
};
use glass_core::parameters::DA_MARKER_MAX_BYTES;
use std::collections::{HashSet, VecDeque};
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
// 128-byte header, then 129 bytes per sigil (`encode_bundle`).
const _: () = assert!(128 + 129 * crate::publisher::MAX_BUNDLE_SIGILS <= MAX_DATA_LEN);
const _: () = assert!(crate::publisher::MAX_BATCH_BYTES <= MAX_DATA_LEN);

/// Witness weight of a plain Taproot key-path spend input (stack count + sig).
pub(crate) const KEY_SPEND_WITNESS_WEIGHT: Weight = Weight::from_wu(66);

/// Weight one more key-path input adds to a transaction: its 41 non-witness
/// bytes (outpoint, empty scriptSig, sequence) and its witness.
const INPUT_WEIGHT: u64 = 41 * 4 + KEY_SPEND_WITNESS_WEIGHT.to_wu();

/// What spending an output costs at the 1 sat/vB every publication pays. An
/// output worth no more than this would take from the transaction's funds,
/// so it is never spent.
const INPUT_SPEND_COST: u64 = INPUT_WEIGHT.div_ceil(4);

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
    /// Outputs the backend listed and reported spent while a publication
    /// picked its inputs, kept until one is built so that a later attempt
    /// does not ask about them again.
    stale: std::sync::Mutex<HashSet<OutPoint>>,
    /// Ingestion checks [`publish`](NullifierDa::publish) makes before it
    /// stops waiting for a broadcast transaction to show.
    ingest_attempts: u32,
}

impl AnnexDa {
    /// `marker_prefix` is hex-encoded, at most a txid's
    /// [`DA_MARKER_MAX_BYTES`]; empty disables mining. The network
    /// (Signet or Regtest) follows from the [`BitcoinNetwork`] variant.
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
            stale: std::sync::Mutex::new(HashSet::new()),
            ingest_attempts: INGEST_MAX_ATTEMPTS,
        })
    }

    /// Derive the publisher's P2TR address from the configured key.
    pub fn address(&self) -> Address {
        let kp = secp256k1::Keypair::from_secret_key(SECP256K1, &self.secret_key);
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);
        Address::p2tr(SECP256K1, xonly, None, self.backend.network())
    }

    /// The chain backend configured in [`new`](AnnexDa::new).
    pub fn backend(&self) -> &BitcoinNetwork {
        &self.backend
    }

    /// Whether `txid` carries this network's marker, which every publication
    /// does: one without it is not fetched.
    pub fn has_marker(&self, txid: &Txid) -> bool {
        txid_matches_marker(txid, &self.marker_prefix)
    }

    /// The publication in transaction `txid`, read from the chain: which
    /// carrier it used and its bytes as mined, whatever this node's own
    /// carrier is. `None` unless the transaction exists, has our txid marker
    /// and carries a publication. An RPC backend needs the block hash (or
    /// `txindex=1`) to find a confirmed transaction, which this does not pass.
    pub async fn carried(&self, txid: Txid) -> Result<Option<Carried>, DaError> {
        if !self.has_marker(&txid) {
            return Ok(None);
        }
        let tx = self.backend.transaction(txid, None).await?;
        Ok(tx.as_ref().and_then(carried))
    }

    /// Fetch spendable outputs for the publisher address, mempool-aware:
    /// outputs spent by pending txs are excluded and unconfirmed change of
    /// this instance's own transactions is kept, so the next publish chains
    /// off an in-flight tx instead of conflicting with it. An unconfirmed
    /// output anyone else sent to the address is not spent: its sender could
    /// replace it and take the publication down with it. See
    /// [`BitcoinNetwork::spendable_utxos`].
    async fn fetch_utxo_outpoints(&self) -> Result<Vec<(OutPoint, u64)>, DaError> {
        let utxos = self
            .backend
            .spendable_utxos(&self.address(), &self.descriptor)
            .await?;
        Ok(confirmed_or_own(utxos, &self.own_txids.lock().unwrap()))
    }

    /// The key, address and marker a publication is built with, owned so the
    /// build can leave the async runtime's threads.
    fn builder(&self) -> TxBuilder {
        TxBuilder {
            secret_key: self.secret_key,
            address: self.address(),
            marker_prefix: self.marker_prefix.clone(),
            carrier: self.carrier,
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

    /// The outputs among `candidates` that a publication of `data` spends:
    /// [`select_inputs`] for the transaction that spends them, the annex
    /// transaction or the commit.
    fn select(
        &self,
        data: &[u8],
        candidates: Vec<(OutPoint, u64)>,
    ) -> Result<Vec<(OutPoint, u64)>, DaError> {
        let publisher_spk = self.address.script_pubkey();
        let dust = publisher_spk.minimal_non_dust().to_sat();
        let change = TxOut {
            value: Amount::ZERO,
            script_pubkey: publisher_spk,
        };
        match self.carrier {
            Carrier::Annex => select_inputs(candidates, dust, |inputs| {
                let tx = key_spend(Version(1), inputs, vec![change.clone()]);
                annex_weight(&tx, 2 + data.len())
            }),
            Carrier::Witness => {
                let envelope = self.envelope(data);
                let outputs = envelope.out.value.to_sat() + dust;
                select_inputs(candidates, outputs, |inputs| {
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

        // Annex framing on input 0 (see module docs): prefix, tag, data.
        let mut annex_bytes = Vec::with_capacity(2 + data.len());
        annex_bytes.push(ANNEX_PREFIX);
        annex_bytes.push(ANNEX_DATA_TAG);
        annex_bytes.extend_from_slice(data);

        // The change must itself relay, so it is at least the dust limit.
        let fee = annex_min_fee(&tx, annex_bytes.len());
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
                + Amount::from_sat(reveal_min_fee(&reveal, &script, &control_block)),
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
    /// txid starts with that prefix. Both pay 1 sat/vB. A reveal that never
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
        // The change must itself relay, so it is at least the dust limit.
        let spent = commit_min_fee(&commit) + envelope_out.value.to_sat();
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
            &envelope_out,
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

    /// Gather the publisher's UTXOs and build the signed publication
    /// transactions carrying `data`, in broadcast order, without broadcasting:
    /// the annex transaction, or the commit and its reveal, as the carrier
    /// says. The last one is the publication. [`publish`] is this followed by
    /// a broadcast of each.
    ///
    /// [`publish`]: NullifierDa::publish
    async fn build_publication_txs(&self, data: &[u8]) -> Result<Vec<Transaction>, DaError> {
        if data.len() > MAX_DATA_LEN {
            return Err(DaError::DataTooLarge {
                len: data.len(),
                limit: MAX_DATA_LEN,
            });
        }

        // The inputs are a bounded choice among the confirmed outputs and
        // the unconfirmed ones of our own (see `select_inputs`), all of them
        // when there are few: each publish then consolidates the publisher
        // wallet down to its change output, which the next one reuses. A
        // funding wallet holding UTXOs meant for anything else should not be
        // used here.
        //
        // Assumes sequential publishing — a second publish before this
        // tx is visible would double-spend the same inputs.
        let mut candidates = self.fetch_utxo_outpoints().await?;
        let builder = self.builder();
        // The listing can offer an output a pending transaction spends (see
        // `BitcoinNetwork::spent_among`); pick again without any such. What
        // an attempt learned is kept for the next, so a listing that does not
        // change is worked through and not asked about from the start.
        for _ in 0..MAX_RESELECTIONS {
            candidates.retain(|(outpoint, _)| !self.stale.lock().unwrap().contains(outpoint));
            let selected = builder.select(data, candidates.clone());
            let inputs = match selected {
                Ok(inputs) => inputs,
                Err(error) => {
                    self.stale.lock().unwrap().clear();
                    return Err(error);
                }
            };
            let outpoints: Vec<OutPoint> = inputs.iter().map(|(outpoint, _)| *outpoint).collect();
            let spent = self.backend.spent_among(&outpoints).await?;
            if spent.is_empty() {
                self.stale.lock().unwrap().clear();
                // The marker search hashes the transaction up to
                // `MAX_MINING_ATTEMPTS` times: seconds of CPU when it runs
                // long, which must not hold one of the runtime's threads.
                let data = data.to_vec();
                return tokio::task::spawn_blocking(move || builder.build(&data, inputs))
                    .await
                    .expect("building a publication panicked");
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
    let prev_hash = backend.prev_block_hash(&hash).await?;
    let txids = backend.block_txids(&hash).await?;

    let mut publications = Vec::new();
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
        let Some(tx) = backend.transaction(txid, Some(&hash)).await? else {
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
        publications,
    })
}

impl NullifierDa for AnnexDa {
    type Handle = AnnexId;
    type Error = DaError;
    type Scanner = AnnexScanner;

    /// A networked esplora or bitcoind can fail over to a replica that is
    /// behind, or reindex.
    const MAY_LAG: bool = true;

    async fn publish(&self, data: &[u8]) -> Result<AnnexId, DaError> {
        // Serialize publishing: hold the lock across the whole publish so two
        // concurrent calls can't select the same UTXO and double-spend it. Keep
        // it until esplora has ingested the tx, so the next publish sees the
        // spend (and our unconfirmed change) and chains off it.
        let _guard = self.publish_lock.lock().await;
        let txs = self.build_publication_txs(data).await?;
        // A reveal is broadcast right after its commit, spending the
        // unconfirmed envelope output: an ordinary parent and child, which
        // needs no package relay.
        for tx in &txs {
            let txid = tx.compute_txid();
            // A failed request may still have reached the backend. Keep these
            // attempts separately so failures cannot evict accepted change.
            self.own_txids.lock().unwrap().attempt(txid);
            self.backend.broadcast(tx).await?;
            self.own_txids.lock().unwrap().accepted(txid);
        }
        let id = AnnexId(txs.last().expect("at least one transaction").compute_txid());
        self.wait_until_ingested(id.0).await?;
        Ok(id)
    }

    async fn known(&self, handle: &AnnexId) -> Result<bool, DaError> {
        self.backend
            .is_ingested(handle.0, &self.address(), &self.descriptor)
            .await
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
    InvalidMarkerPrefix(hex::FromHexError),
    /// The marker prefix has this many bytes, more than a txid: none could
    /// start with it.
    MarkerPrefixTooLong(usize),
    MarkerNotFound,
    /// Esplora URL is not `https://`.
    InsecureEsploraUrl,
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
                 not spent (worth no more than the {INPUT_SPEND_COST} sats an input costs, or \
                 beyond the {MAX_INPUTS} inputs a publication takes)"
            ),
            Self::StaleUtxos => write!(
                f,
                "the backend kept listing outputs that it reports as spent"
            ),
            Self::InvalidMarkerPrefix(e) => write!(f, "invalid marker prefix hex: {e}"),
            Self::MarkerPrefixTooLong(len) => write!(
                f,
                "marker prefix is {len} bytes; a txid has {DA_MARKER_MAX_BYTES}"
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
        }
    }
}

impl std::error::Error for DaError {}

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

/// Choose the outputs a publication spends from `candidates`, each
/// `(outpoint, sats)`: the [`MAX_INPUTS`] largest of those worth more than
/// [`INPUT_SPEND_COST`], fewer if the transaction would pass
/// [`MAX_STANDARD_TX_WEIGHT`]. `weight` is the signed transaction's weight
/// with the given inputs, and `outputs` what its outputs other than the fee
/// must hold.
///
/// The publisher address is public, so the choice must hold up against
/// outputs a stranger sends it. Their number cannot push the transaction
/// past a standard weight, or make the marker search hash a larger one: the
/// bound is on inputs, not on what the address holds. Nor can they displace
/// the publisher's funds, which only larger outputs would, and those add to
/// what a publication can spend. Each output taken pays for more than its own
/// input, so the largest are also the most a publication can raise, and one
/// they do not fund cannot be funded: the error says so and no oversized
/// transaction is built. With few outputs at the address all are spent, as
/// before; with many, each publication sweeps a few of them into its change.
///
/// The order is a total one, by value and then outpoint, so the same outputs
/// give the same inputs: a publication built again from an unchanged listing
/// is the same transaction, not a second one in conflict with the first.
fn select_inputs(
    mut candidates: Vec<(OutPoint, u64)>,
    outputs: u64,
    weight: impl Fn(&[(OutPoint, u64)]) -> u64,
) -> Result<Vec<(OutPoint, u64)>, DaError> {
    let listed = candidates.len();
    candidates.retain(|(_, sats)| *sats > INPUT_SPEND_COST);
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    candidates.truncate(MAX_INPUTS);
    while candidates.len() > 1 && weight(&candidates) > MAX_STANDARD_TX_WEIGHT {
        candidates.pop();
    }
    // With nothing to spend, report what one input would have to hold.
    let weight = match candidates.is_empty() {
        true => weight(&candidates) + INPUT_WEIGHT,
        false => weight(&candidates),
    };
    let needed = weight.div_ceil(4) + outputs;
    let available = total_sats(&candidates);
    if candidates.is_empty() || available < needed {
        return Err(DaError::InsufficientFunds {
            needed,
            available,
            inputs: candidates.len(),
            left_out: listed - candidates.len(),
        });
    }
    Ok(candidates)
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
fn confirmed_or_own(utxos: Vec<(OutPoint, u64, bool)>, own: &OwnTxids) -> Vec<(OutPoint, u64)> {
    utxos
        .into_iter()
        .filter(|(outpoint, _, confirmed)| *confirmed || own.contains(&outpoint.txid))
        .map(|(outpoint, sats, _)| (outpoint, sats))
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
    pub framing: Vec<FramingPart>,
    pub payload: Vec<u8>,
    /// The carrying element's length: the annex, or the envelope leaf script.
    pub bytes: usize,
}

/// One element of what surrounds a payload on-chain, in transaction order.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FramingPart {
    /// The annex prefix byte.
    AnnexPrefix { hex: String },
    /// The annex data tag; the payload follows it.
    AnnexTag { hex: String },
    /// The script-path signature, the witness's first element.
    Signature { hex: String },
    /// The envelope leaf script's key.
    Key { hex: String },
    /// One of the leaf script's opcodes.
    Op { name: &'static str },
    /// The envelope's protocol tag push.
    EnvelopeTag { hex: String },
    /// One data push: `bytes` of the payload, whose bytes are not repeated.
    Data { bytes: usize },
    /// The control block, the witness's last element.
    ControlBlock { hex: String },
}

/// Read our publication from a transaction's input 0: its annex, if it
/// carries our framing (`ANNEX_PREFIX || ANNEX_DATA_TAG || data`), else its
/// leaf script, if that is our [`envelope`]. Returns `None` for anything
/// else. Publications are identified by their txid marker prefix (see the
/// scanner); neither carrier is versioned itself.
fn carried(tx: &Transaction) -> Option<Carried> {
    let witness = &tx.input.first()?.witness;
    let annex = witness.taproot_annex().and_then(|annex| {
        let (header, payload) = annex.split_at_checked(2)?;
        (header[0] == ANNEX_PREFIX && header[1] == ANNEX_DATA_TAG).then(|| Carried {
            carrier: Carrier::Annex,
            framing: vec![
                FramingPart::AnnexPrefix {
                    hex: hex::encode([header[0]]),
                },
                FramingPart::AnnexTag {
                    hex: hex::encode([header[1]]),
                },
            ],
            payload: payload.to_vec(),
            bytes: annex.len(),
        })
    });
    annex.or_else(|| {
        let leaf = witness
            .taproot_leaf_script()
            .filter(|leaf| leaf.version == LeafVersion::TapScript)?;
        let envelope = envelope::parse(leaf.script)?;
        let op = |name| FramingPart::Op { name };
        let mut framing = vec![
            FramingPart::Signature {
                hex: hex::encode(witness.nth(0)?),
            },
            FramingPart::Key {
                hex: hex::encode(envelope.key),
            },
            op("OP_CHECKSIG"),
            op("OP_FALSE"),
            op("OP_IF"),
            FramingPart::EnvelopeTag {
                hex: hex::encode(envelope::TAG),
            },
        ];
        framing.extend(
            envelope
                .pushes
                .iter()
                .map(|push| FramingPart::Data { bytes: push.len() }),
        );
        framing.push(op("OP_ENDIF"));
        framing.push(FramingPart::ControlBlock {
            hex: hex::encode(witness.last()?),
        });
        Some(Carried {
            carrier: Carrier::Witness,
            framing,
            payload: envelope.pushes.concat(),
            bytes: leaf.script.len(),
        })
    })
}

/// Recover our payload from a transaction, from either carrier.
fn extract_payload(tx: &Transaction) -> Option<Vec<u8>> {
    carried(tx).map(|carried| carried.payload)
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

/// Sign input 0 of `tx` as a script-path spend of `prev_out` through the
/// envelope leaf `script`, populating its witness with the Schnorr signature,
/// the script and its control block. The leaf checks the untweaked key.
fn taproot_script_spend_sign(
    tx: &mut Transaction,
    prev_out: &TxOut,
    script: &ScriptBuf,
    control_block: &ControlBlock,
    keypair: &secp256k1::Keypair,
) {
    let leaf_hash = TapLeafHash::from_script(script, LeafVersion::TapScript);
    let mut cache = SighashCache::new(tx);
    let sighash = cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(std::slice::from_ref(prev_out)),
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

/// Minimum fee (at 1 sat/vB) for the publication transaction, passed with
/// empty witnesses: see [`annex_weight`].
fn annex_min_fee(tx: &Transaction, annex_len: usize) -> u64 {
    annex_weight(tx, annex_len).div_ceil(4)
}

/// Weight of the commit transaction once signed, passed with empty witnesses
/// like [`annex_weight`]: every input a plain key-path spend.
fn commit_weight(tx: &Transaction) -> u64 {
    tx.weight().to_wu()
        + 2 // segwit marker + flag
        + KEY_SPEND_WITNESS_WEIGHT.to_wu() * tx.input.len() as u64
}

/// Minimum fee (at 1 sat/vB) for the commit transaction: see
/// [`commit_weight`].
fn commit_min_fee(tx: &Transaction) -> u64 {
    commit_weight(tx).div_ceil(4)
}

/// Minimum fee (at 1 sat/vB) for the reveal transaction, passed with an empty
/// witness: its single input spends the envelope leaf `script` by script path.
fn reveal_min_fee(tx: &Transaction, script: &ScriptBuf, control_block: &ControlBlock) -> u64 {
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
    weight.div_ceil(4)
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
    /// `listed`. It returns `tx` only once `indexed` is set, and no other
    /// transaction at all. Returns the backend, the block's hash and the
    /// server task.
    async fn one_block_esplora(
        listed: Vec<Txid>,
        tx: &Transaction,
        indexed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (BitcoinNetwork, BlockHash, tokio::task::JoinHandle<()>) {
        use ::bitcoin::block::{Header, Version as BlockVersion};
        use ::bitcoin::{CompactTarget, TxMerkleNode};
        use axum::{Router, extract::Path, http::StatusCode, routing::get};
        use std::sync::atomic::Ordering;

        let txid = tx.compute_txid();
        let raw = ::bitcoin::consensus::encode::serialize(tx);
        let header = Header {
            version: BlockVersion::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 0,
            bits: CompactTarget::from_consensus(0),
            nonce: 0,
        };
        let hash = header.block_hash();
        let listed = serde_json::to_string(&listed).unwrap();
        let app = Router::new()
            .route("/blocks/tip/height", get(|| async { "7" }))
            .route(
                "/block-height/{height}",
                get(move || async move { hash.to_string() }),
            )
            .route(
                "/block/{hash}/header",
                get(move || async move { ::bitcoin::consensus::encode::serialize_hex(&header) }),
            )
            .route(
                "/block/{hash}/txids",
                get(move || {
                    let listed = listed.clone();
                    async move { listed }
                }),
            )
            .route(
                "/tx/{txid}/raw",
                get(move |Path(asked): Path<Txid>| {
                    let (indexed, raw) = (indexed.clone(), raw.clone());
                    async move {
                        if asked == txid && indexed.load(Ordering::SeqCst) {
                            (StatusCode::OK, raw)
                        } else {
                            (StatusCode::NOT_FOUND, b"Transaction not found".to_vec())
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend =
            crate::da::network::test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (backend, hash, server)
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
        let (backend, hash, server) = one_block_esplora(vec![txid], &tx, indexed.clone()).await;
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
        let (backend, _, server) = one_block_esplora(vec![coinbase], &tx, never).await;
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
        let (backend, _, server) = one_block_esplora(listed, &tx, indexed.clone()).await;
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
            vec![(change, 100_000), (ambiguous, 50_000)]
        );
        own.accepted(ambiguous.txid);
        assert!(!own.attempted.contains(&ambiguous.txid));
        assert!(own.broadcast.contains(&ambiguous.txid));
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
                (OutPoint::new(txid(1), 0), 1),
                (OutPoint::new(txid(2), 0), 2)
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
    /// The selection takes a bounded number, the publisher's own funds first,
    /// and the transaction is standard and pays its fee, on either carrier.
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
                let inputs = builder.select(&data, candidates.clone()).unwrap();
                assert_eq!(inputs[0], funds, "the largest output is spent first");
                assert_eq!(inputs.len(), MAX_INPUTS);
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
            let error = builder.select(&data, dust).unwrap_err();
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
            let worthless = outputs_of(2, 100, INPUT_SPEND_COST);
            assert!(matches!(
                builder.select(b"x", worthless),
                Err(DaError::InsufficientFunds {
                    available: 0,
                    inputs: 0,
                    left_out: 100,
                    ..
                })
            ));
            assert!(matches!(
                builder.select(b"x", Vec::new()),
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
        let mut candidates = outputs_of(1, 40, 1_000);
        candidates.extend(outputs_of(2, 3, 50_000));
        candidates.extend(outputs_of(3, 1, 20));
        let chosen = builder.select(b"payload", candidates.clone()).unwrap();
        candidates.reverse();
        assert_eq!(builder.select(b"payload", candidates).unwrap(), chosen);
        assert_eq!(chosen[..3], outputs_of(2, 3, 50_000)[..]);
        assert_eq!(chosen[3..], outputs_of(1, 13, 1_000)[..]);
        let first = builder.build(b"payload", chosen.clone()).unwrap();
        let again = builder.build(b"payload", chosen).unwrap();
        assert_eq!(first[0].compute_txid(), again[0].compute_txid());

        // One input holding the fee and 329 sats of change, one short of the
        // dust limit: with 330 it is spent.
        let fee = |sats| {
            let one = outputs_of(4, 1, sats);
            builder.select(b"payload", one.clone())?;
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
        /// Outputs reported spent though the listing offers them.
        spent: std::collections::HashSet<OutPoint>,
        /// The address-mempool page answers 500.
        page_down: bool,
        /// A post takes the page down: the poll after a broadcast fails.
        page_down_after_post: bool,
    }

    type Mock = std::sync::Arc<std::sync::Mutex<MockChain>>;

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
        let app = Router::new()
            .route(
                "/address/{address}/txs/mempool",
                get(|State(chain): State<Mock>| async move {
                    match chain.lock().unwrap().page_down {
                        true => Err(StatusCode::INTERNAL_SERVER_ERROR),
                        false => Ok(Json(serde_json::json!([]))),
                    }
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
                    chain.page_down |= chain.page_down_after_post;
                    let txid = tx.compute_txid();
                    if chain.show_posted {
                        chain.visible.insert(txid);
                    }
                    chain.posted.push((tx, status));
                    (StatusCode::from_u16(status).unwrap(), txid.to_string())
                }),
            )
            .route(
                "/tx/{txid}/status",
                get(
                    |State(chain): State<Mock>, Path(txid): Path<Txid>| async move {
                        let confirmed = chain.lock().unwrap().confirmed.contains(&txid);
                        Json(serde_json::json!({ "confirmed": confirmed }))
                    },
                ),
            )
            .route(
                "/tx/{txid}/raw",
                get(
                    |State(chain): State<Mock>, Path(txid): Path<Txid>| async move {
                        let chain = chain.lock().unwrap();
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
                                serde_json::json!({ "spent": true, "txid": tx.compute_txid() })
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

    /// A listing that keeps offering spent outputs is worked through across
    /// attempts: each asks about a bounded number, and the next starts from
    /// what the last one learned.
    #[tokio::test]
    async fn spent_outputs_found_in_one_attempt_are_not_asked_about_in_the_next() {
        let (da, chain, server) = mock_da(Carrier::Annex).await;
        let spent = outputs_of(7, MAX_INPUTS * (MAX_RESELECTIONS + 1), 500_000);
        let unspent = OutPoint::new(Txid::from_byte_array([8; 32]), 0);
        {
            let mut chain = chain.lock().unwrap();
            chain.utxos = spent.iter().map(|(o, sats)| listed(*o, *sats)).collect();
            chain.utxos.push(listed(unspent, 100_000));
            chain.spent = spent.iter().map(|(outpoint, _)| *outpoint).collect();
            chain.show_posted = true;
        }
        assert!(matches!(
            da.publish(b"payload").await,
            Err(DaError::StaleUtxos)
        ));
        da.publish(b"payload").await.unwrap();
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
        da.publish(b"payload").await.unwrap();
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
            da.publish(b"more").await,
            Err(DaError::InsufficientFunds { inputs: 0, .. })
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
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(8)
        };
        let mut validator = Ledger::<Archival>::new(config);
        let blocks = [vec![sigil(1), sigil(2)], vec![sigil(3)]]
            .into_iter()
            .map(|sigils| {
                validator
                    .sequence_block(&sigils, &test_validator())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let payload = Batch::encode_blocks(&blocks);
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
        let sizes: Vec<usize> = witness
            .framing
            .iter()
            .filter_map(|part| match part {
                FramingPart::Data { bytes } => Some(*bytes),
                _ => None,
            })
            .collect();
        assert_eq!(sizes, [520, 520, 60]);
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
                .publish(payload)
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
                .publish(payload)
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

        // Fund the publisher: 101 blocks so the first coinbase matures.
        let miner = bitcoincore_rpc::Client::new(RPC_URL, auth()).expect("rpc client");
        miner
            .generate_to_address(101, &address)
            .expect("mine funding blocks (is bitcoind -regtest running?)");

        let start_tip = annex_da.backend().tip_height().await.expect("tip height");

        let in_annex = b"regtest round-trip from glass_coins".to_vec();
        let in_witness = vec![0x5c; 1500];
        let annex_id = annex_da.publish(&in_annex).await.expect("publish annex");
        println!("published {annex_id} in an annex");
        // Chains off the annex transaction's unconfirmed change.
        annex_da.carrier = Carrier::Witness;
        let reveal_id = annex_da
            .publish(&in_witness)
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

        let scanned: Vec<_> = block
            .publications
            .iter()
            .map(|p| (p.handle.0, p.data.clone()))
            .collect();
        assert_eq!(
            scanned,
            [(annex_id.0, in_annex), (reveal_id.0, in_witness)],
            "one block carries both publications, in transaction order"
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
        let funds = da.fetch_utxo_outpoints().await.expect("utxos");
        let funding = *funds.iter().max_by_key(|(_, sats)| *sats).expect("funds");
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
        let listed = da.fetch_utxo_outpoints().await.expect("utxos");
        assert!(listed.len() > DUST, "{} outputs listed", listed.len());

        let start_tip = da.backend().tip_height().await.expect("tip height");
        let in_annex = vec![0xa5; 3_000];
        let in_witness = vec![0x5c; 3_000];
        let annex_id = da.publish(&in_annex).await.expect("publish annex");
        da.carrier = Carrier::Witness;
        let reveal_id = da.publish(&in_witness).await.expect("publish reveal");

        let backend = da.backend();
        let fetch = |txid| async move {
            let tx = backend.transaction(txid, None).await.expect("fetch");
            tx.expect("in the mempool")
        };
        let annex_tx = fetch(annex_id.0).await;
        let commit = fetch(fetch(reveal_id.0).await.input[0].previous_output.txid).await;
        for tx in [&annex_tx, &commit] {
            assert!(tx.input.len() <= MAX_INPUTS, "{} inputs", tx.input.len());
            assert!(tx.weight().to_wu() <= MAX_STANDARD_TX_WEIGHT);
        }
        // The first spends the largest outputs and the dust beside them; the
        // second chains on its change.
        assert_eq!(annex_tx.input.len(), MAX_INPUTS);
        assert!(
            commit
                .input
                .iter()
                .any(|input| input.previous_output == OutPoint::new(annex_id.0, 0))
        );

        miner.generate_to_address(1, &address).expect("confirm");
        let mut scanner = da.scanner(start_tip + 1);
        let block = tokio::time::timeout(Duration::from_secs(60), scanner.next_block())
            .await
            .expect("the block is scanned")
            .expect("scan");
        let scanned: Vec<_> = block
            .publications
            .iter()
            .map(|p| (p.handle.0, p.data.clone()))
            .collect();
        assert_eq!(scanned, [(annex_id.0, in_annex), (reveal_id.0, in_witness)]);
    }
}
