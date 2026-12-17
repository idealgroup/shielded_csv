//! Bitcoin backend selection for the annex DA layer.
//!
//! [`BitcoinNetwork`] abstracts how [`AnnexDa`] reaches the chain:
//!
//! - [`BitcoinNetwork::MutinynetEsplora`]: the hosted esplora HTTP API
//!   (default <https://mutinynet.com/api>).
//! - [`BitcoinNetwork::MutinynetRpc`]: the JSON-RPC interface of an existing
//!   Mutinynet `bitcoind`. bitcoind binds RPC to localhost by default (and it
//!   should never be exposed publicly) — reach a remote node with an SSH
//!   tunnel and point the URL at the local end:
//!   `ssh -N -L 38332:localhost:38332 my-node`, then
//!   `RpcConfig::new("http://127.0.0.1:38332")`.
//! - [`BitcoinNetwork::Regtest`]: a local `bitcoind -regtest`.
//! - [`BitcoinNetwork::Mainnet`]: a Bitcoin mainnet `bitcoind`, pruned or
//!   not, over the same JSON-RPC interface. There is no mainnet esplora
//!   path: the node needs its own view of the chain, and a pruned node is
//!   enough because every lookup it makes is either through its watch-only
//!   wallet or qualified by the block hash (see [`transaction`]), so it needs
//!   no `txindex`. It must keep every block from the network's
//!   `scan_start_height` on, which a scan from that height (a fresh data
//!   directory, or one reset after a format change) reads again.
//!
//! # Watch-only wallet (RPC backends)
//!
//! Plain bitcoind has no address index, so the RPC backends maintain a
//! watch-only wallet: on first use the wallet named
//! [`RpcConfig::wallet`] is loaded (created if missing) and the publisher's
//! `tr(...)` descriptor imported. `listunspent` with `minconf=0` then yields
//! mempool-aware UTXOs — outputs spent by pending transactions are excluded
//! and unconfirmed change is included — the exact semantics the esplora path
//! implements manually, and what lets consecutive publishes chain off
//! in-flight change.
//!
//! By default the import does **not** rescan (`timestamp: "now"`), so only
//! funds received after the import are visible; set [`RpcConfig::rescan`]
//! ([`ImportRescan`]) when pointing at an address with existing history —
//! `Since(timestamp)` also works on pruned nodes as long as the range lies
//! within the retained blocks, while `Full` does not, and is refused on
//! mainnet.
//!
//! # Bitcoin Core release (RPC backends)
//!
//! An RPC backend talks only to the Bitcoin Core release it is pinned to
//! ([`PINNED_CORE_VERSION`], 31.3): it asks the node for its version when it
//! first connects, before any other call, and refuses another
//! ([`DaError::UnsupportedCore`]). A daemon replaced under a running backend
//! is not asked again until the next start.
//!
//! [`AnnexDa`]: super::annex::AnnexDa
//! [`transaction`]: BitcoinNetwork::transaction

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use ::bitcoin::{
    Address, Amount, BlockHash, CompactTarget, Network, OutPoint, ScriptBuf, Transaction,
    TxMerkleNode, TxOut, Txid, Wtxid, block, hashes::Hash,
};
pub use bitcoincore_rpc::Auth as RpcAuth;
use bitcoincore_rpc::{
    Client, RpcApi,
    json::{ImportDescriptors, Timestamp},
    jsonrpc,
};
use esplora_client::{AsyncClient, Builder as EsploraBuilder, api, r#async::DefaultSleeper};
use tokio::sync::OnceCell;

use super::annex::DaError;
use super::fees::{FeeRate, MempoolFees};

/// The hosted Mutinynet esplora endpoint.
pub const MUTINYNET_ESPLORA_URL: &str = "https://mutinynet.com/api";

/// Seconds an esplora request may take before it fails; without one a stalled
/// endpoint holds the publish lock for as long as it likes.
const ESPLORA_TIMEOUT_SECS: u64 = 30;

/// How long a bitcoind request may take before it fails, in place of the RPC
/// transport's 15 seconds. Bitcoin Core answers the wallet's listing of
/// outputs, and a broadcast, only after its wallets have taken in what the
/// mempool and the chain brought them, and a wallet syncs its database to
/// disk about four times for each output a transaction pays it, when the
/// transaction enters the mempool and again when a block confirms it: with
/// Bitcoin Core 31.3 on an NVMe disk, 12 ms an output either time. Anyone
/// can pay the funding address, so one standard transaction of 2 000 dust
/// outputs holds those calls for 23 seconds each time, and several in a
/// block for as long together. Two minutes waits that out instead of
/// failing the round; a longer wait still fails, and the publisher tries
/// again the next round. Past the timeout the transport sends a request
/// once more on a new connection and waits as long again before it fails.
const RPC_TIMEOUT: Duration = Duration::from_secs(120);

/// The one Bitcoin Core release an RPC backend's node may run, as
/// `getnetworkinfo` numbers it (31.3.0 is 310300). The RPC client's types
/// require every field that release answers with, and the node's bitcoind
/// tests run against it alone: Bitcoin Core 32 no longer returns
/// `bip125-replaceable` from `gettransaction` and `getmempoolentry`, without
/// which no pending or confirmed publication can be read. A node of another
/// release is refused when the backend connects to it
/// ([`DaError::UnsupportedCore`]). Moved together with `core_version` in
/// `deploy/install-mainnet-node.sh`, once the bitcoind tests pass against
/// the new release.
pub const PINNED_CORE_VERSION: u64 = 310300;

/// Default name of the watch-only wallet maintained on RPC backends.
pub const DEFAULT_WATCH_WALLET: &str = "glass-coins-watch";

/// How far back to rescan when the publisher descriptor is first imported.
/// A rescan is required to see funds the address received *before* the
/// import; afterwards the wallet tracks new funds by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ImportRescan {
    /// No rescan: only funds received after the import are visible.
    #[default]
    None,
    /// Rescan from a unix timestamp. Works on pruned nodes as long as the
    /// range lies within the retained blocks. `Since(0)` is a full rescan.
    Since(u64),
    /// Rescan the whole chain. Instant on a fresh regtest, expensive on a
    /// synced Mutinynet node, and **fails on pruned nodes**: refused by
    /// [`BitcoinNetwork::mainnet`].
    Full,
}

/// Connection settings for a bitcoind JSON-RPC backend.
#[derive(Clone, Debug)]
pub struct RpcConfig {
    /// JSON-RPC URL, e.g. `http://127.0.0.1:38332` (typically the local end
    /// of an SSH tunnel for remote nodes).
    pub url: String,
    /// RPC authentication (`RpcAuth::CookieFile` or `RpcAuth::UserPass`).
    pub auth: RpcAuth,
    /// Name of the watch-only wallet to create/load for UTXO discovery.
    pub wallet: String,
    /// Rescan behaviour when the publisher descriptor is first imported.
    pub rescan: ImportRescan,
}

impl RpcConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth: RpcAuth::None,
            wallet: DEFAULT_WATCH_WALLET.to_string(),
            rescan: ImportRescan::None,
        }
    }

    pub fn with_auth(mut self, auth: RpcAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_wallet(mut self, wallet: impl Into<String>) -> Self {
        self.wallet = wallet.into();
        self
    }

    pub fn with_rescan(mut self, rescan: ImportRescan) -> Self {
        self.rescan = rescan;
        self
    }
}

/// How the DA layer reaches the Bitcoin chain.
#[derive(Clone, Debug)]
pub enum BitcoinNetwork {
    /// Mutinynet via the esplora HTTP API.
    MutinynetEsplora(EsploraBackend),
    /// An existing Mutinynet node via bitcoind JSON-RPC (see the module docs
    /// for the SSH-tunnel pattern).
    MutinynetRpc(RpcBackend),
    /// A local `bitcoind -regtest` via JSON-RPC.
    Regtest(RpcBackend),
    /// A Bitcoin mainnet `bitcoind` via JSON-RPC, which may be pruned.
    Mainnet(RpcBackend),
}

/// What `getblockchaininfo` says of the chain a node follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainInfo {
    /// Bitcoin Core's name for its chain: `main`, `test`, `testnet4`,
    /// `signet` or `regtest`.
    pub chain: String,
    /// The lowest height whose block the node still has, when it prunes;
    /// `None` on a node that keeps every block.
    pub prune_height: Option<u32>,
}

/// One address-mempool snapshot shared by payout recovery and input selection.
pub struct PayoutMempool {
    txids: HashSet<Txid>,
    spent: HashSet<OutPoint>,
}

impl BitcoinNetwork {
    /// The hosted Mutinynet esplora endpoint.
    pub fn mutinynet_esplora() -> Result<Self, DaError> {
        Self::mutinynet_esplora_at(MUTINYNET_ESPLORA_URL)
    }

    /// A custom Mutinynet esplora endpoint; must use `https://`.
    pub fn mutinynet_esplora_at(url: &str) -> Result<Self, DaError> {
        let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
        if scheme.as_deref() != Some("https") {
            return Err(DaError::InsecureEsploraUrl);
        }
        let client = EsploraBuilder::new(url)
            .timeout(ESPLORA_TIMEOUT_SECS)
            .build_async()?;
        Ok(Self::MutinynetEsplora(EsploraBackend { client }))
    }

    /// The JSON-RPC interface of an existing Mutinynet node.
    pub fn mutinynet_rpc(config: RpcConfig) -> Self {
        Self::MutinynetRpc(RpcBackend::new(config))
    }

    /// A local `bitcoind -regtest`.
    pub fn regtest(config: RpcConfig) -> Self {
        Self::Regtest(RpcBackend::new(config))
    }

    /// A Bitcoin mainnet `bitcoind`. A full rescan is refused: it fails on a
    /// pruned node, and on an unpruned one reads the whole chain for an
    /// address that held nothing before this network existed. So is a
    /// rescan from time 0, which the import asks for in the same words.
    pub fn mainnet(config: RpcConfig) -> Result<Self, DaError> {
        if matches!(config.rescan, ImportRescan::Full | ImportRescan::Since(0)) {
            return Err(DaError::WalletSetup(
                "a full rescan, or one from time 0, is refused on mainnet: it fails on a \
                 pruned node; fund the address after the node first imports it, or rescan \
                 from a later time"
                    .to_string(),
            ));
        }
        Ok(Self::Mainnet(RpcBackend::new(config)))
    }

    /// The same chain through a watch-only wallet of its own, named `wallet`
    /// on RPC backends (esplora has none). An RPC backend's wallet is set up
    /// once, for one descriptor, and `listunspent` on it is the outputs of
    /// that descriptor; a second key on the same node, the bridge's beside
    /// the publisher's, needs a second wallet.
    pub fn with_watch_wallet(&self, wallet: &str) -> Self {
        match self {
            Self::MutinynetEsplora(esplora) => Self::MutinynetEsplora(esplora.clone()),
            Self::MutinynetRpc(rpc) => {
                Self::MutinynetRpc(RpcBackend::new(rpc.config.clone().with_wallet(wallet)))
            }
            Self::Regtest(rpc) => {
                Self::Regtest(RpcBackend::new(rpc.config.clone().with_wallet(wallet)))
            }
            Self::Mainnet(rpc) => {
                Self::Mainnet(RpcBackend::new(rpc.config.clone().with_wallet(wallet)))
            }
        }
    }

    /// The bitcoin network of this backend (address encoding etc.).
    pub fn network(&self) -> Network {
        match self {
            Self::MutinynetEsplora(_) | Self::MutinynetRpc(_) => Network::Signet,
            Self::Regtest(_) => Network::Regtest,
            Self::Mainnet(_) => Network::Bitcoin,
        }
    }

    /// The chain an RPC backend's node must report (`getblockchaininfo`'s
    /// `chain`); `None` for esplora, which is not asked.
    pub fn expected_chain(&self) -> Option<&'static str> {
        match self {
            Self::MutinynetEsplora(_) => None,
            Self::MutinynetRpc(_) => Some("signet"),
            Self::Regtest(_) => Some("regtest"),
            Self::Mainnet(_) => Some("main"),
        }
    }

    /// The chain an RPC backend's node follows and how far it has pruned
    /// (`getblockchaininfo`); `None` for esplora. Read as JSON, so a chain
    /// name this crate's types do not know (`testnet4`) is still reported.
    pub async fn chain_info(&self) -> Result<Option<ChainInfo>, DaError> {
        let rpc = match self {
            Self::MutinynetEsplora(_) => return Ok(None),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => rpc,
        };
        let node = rpc.node().await?;
        blocking(move || {
            let info: serde_json::Value = node.call("getblockchaininfo", &[])?;
            let chain = info["chain"].as_str().ok_or_else(|| {
                DaError::WalletSetup("getblockchaininfo named no chain".to_string())
            })?;
            let prune_height = match info["pruned"].as_bool() {
                Some(true) => Some(
                    (info["pruneheight"].as_u64())
                        .and_then(|height| u32::try_from(height).ok())
                        .unwrap_or(0),
                ),
                _ => None,
            };
            Ok(Some(ChainInfo {
                chain: chain.to_string(),
                prune_height,
            }))
        })
        .await
    }

    /// `estimatesmartfee`'s rate for `target_blocks`, read as JSON: `None`
    /// when it has none (as on a chain with too little history, such as a
    /// fresh regtest). Esplora is not asked and says nothing: its
    /// publications pay the floor (see [`super::fees`]).
    pub async fn fee_estimate(&self, target_blocks: u16) -> Result<Option<FeeRate>, DaError> {
        let rpc = match self {
            Self::MutinynetEsplora(_) => return Ok(None),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => rpc,
        };
        let node = rpc.node().await?;
        blocking(move || {
            let smart: serde_json::Value =
                node.call("estimatesmartfee", &[serde_json::json!(target_blocks)])?;
            // Without data Core answers with `errors` and no `feerate`.
            Ok(btc_per_kvb(&smart["feerate"]).filter(|rate| rate.sat_per_kvb() > 0))
        })
        .await
    }

    /// What the node's mempool takes now (`getmempoolinfo`, read as JSON),
    /// asked apart from [`fee_estimate`](Self::fee_estimate) so that a
    /// policy that asks for no estimate, or an estimate that fails, still
    /// learns it. Esplora is not asked and says nothing.
    pub async fn mempool_fees(&self) -> Result<MempoolFees, DaError> {
        let rpc = match self {
            Self::MutinynetEsplora(_) => return Ok(MempoolFees::default()),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => rpc,
        };
        let node = rpc.node().await?;
        blocking(move || {
            let pool: serde_json::Value = node.call("getmempoolinfo", &[])?;
            Ok(MempoolFees {
                mempool_min: btc_per_kvb(&pool["mempoolminfee"]),
                incremental: btc_per_kvb(&pool["incrementalrelayfee"]),
            })
        })
        .await
    }

    /// What an RPC backend's mempool has of `txid` (`getmempoolentry`, read
    /// as JSON): `None` when it does not have it, and always on esplora,
    /// whose publications are not fee-bumped.
    pub async fn mempool_entry(&self, txid: Txid) -> Result<Option<MempoolEntry>, DaError> {
        let rpc = match self {
            Self::MutinynetEsplora(_) => return Ok(None),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => rpc,
        };
        let node = rpc.node().await?;
        blocking(move || {
            let entry: serde_json::Value =
                match node.call("getmempoolentry", &[serde_json::json!(txid)]) {
                    Ok(entry) => entry,
                    Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                        return Ok(None);
                    }
                    Err(e) => return Err(e.into()),
                };
            let bad = || DaError::WalletSetup(format!("a malformed mempool entry for {txid}"));
            let number = |value: &serde_json::Value| value.as_u64().ok_or_else(bad);
            let sats = |value: &serde_json::Value| {
                (value.as_f64())
                    .and_then(|btc| Amount::from_btc(btc).ok())
                    .map(Amount::to_sat)
                    .ok_or_else(bad)
            };
            let spent_by = (entry["spentby"].as_array().ok_or_else(bad)?.iter())
                .map(|txid| {
                    txid.as_str()
                        .and_then(|txid| txid.parse().ok())
                        .ok_or_else(bad)
                })
                .collect::<Result<_, _>>()?;
            Ok(Some(MempoolEntry {
                vsize: number(&entry["vsize"])?,
                height: u32::try_from(number(&entry["height"])?).map_err(|_| bad())?,
                fee: sats(&entry["fees"]["base"])?,
                ancestor_vsize: number(&entry["ancestorsize"])?,
                ancestor_fees: sats(&entry["fees"]["ancestor"])?,
                descendant_count: number(&entry["descendantcount"])?,
                spent_by,
            }))
        })
        .await
    }

    /// Connect an RPC backend to its node now, rather than on its first
    /// call, so that a Bitcoin Core of another release than the pinned one
    /// is refused at a start ([`DaError::UnsupportedCore`]) and not at the
    /// first lookup. Nothing on esplora.
    pub async fn connect(&self) -> Result<(), DaError> {
        match self {
            Self::MutinynetEsplora(_) => Ok(()),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                rpc.node().await.map(|_| ())
            }
        }
    }

    /// Set up an RPC backend's watch-only wallet for `address` now, rather
    /// than on its first use: the import without a rescan sees only what the
    /// address receives from then on, so it must come before the address is
    /// funded. Nothing on esplora.
    pub async fn watch(&self, address: &Address, descriptor: &str) -> Result<(), DaError> {
        match self {
            Self::MutinynetEsplora(_) => Ok(()),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                rpc.wallet(descriptor, address).await.map(|_| ())
            }
        }
    }

    /// Current chain tip height.
    pub async fn tip_height(&self) -> Result<u32, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.get_height().await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                blocking(move || Ok(node.get_block_count()? as u32)).await
            }
        }
    }

    /// Outputs of `address` as `(outpoint, sats, confirmed)`. Unconfirmed
    /// outputs are included, marked so the caller can tell its own change
    /// from a payment a stranger sent to the address. An RPC backend's
    /// listing leaves out outputs a pending transaction spends; esplora's may
    /// not, so a caller checks what it spends with
    /// [`spent_among`](Self::spent_among). `descriptor` is the address's
    /// `tr(...)` descriptor, used by RPC backends to set up their watch-only
    /// wallet.
    pub async fn spendable_utxos(
        &self,
        address: &Address,
        descriptor: &str,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => esplora.spendable_utxos(address).await,
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let wallet = rpc.wallet(descriptor, address).await?;
                let address = address.clone();
                blocking(move || {
                    let utxos =
                        wallet.list_unspent(Some(0), None, Some(&[&address]), Some(true), None)?;
                    Ok(utxos
                        .into_iter()
                        .map(|u| {
                            (
                                OutPoint::new(u.txid, u.vout),
                                u.amount.to_sat(),
                                u.confirmations > 0,
                            )
                        })
                        .collect())
                })
                .await
            }
        }
    }

    /// Broadcast a signed transaction.
    pub async fn broadcast(&self, tx: &Transaction) -> Result<(), DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.broadcast(tx).await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let tx = tx.clone();
                blocking(move || {
                    node.send_raw_transaction(&tx)?;
                    Ok(())
                })
                .await
            }
        }
    }

    /// Whether `txid` has been ingested: it is in the mempool or already
    /// confirmed. `address`/`descriptor` identify the publisher for backends
    /// that answer via their wallet. On esplora a pending transaction is
    /// found whether or not the capped address-mempool page lists it, and one
    /// left behind by a reorganisation, in neither, is not ingested.
    pub async fn is_ingested(
        &self,
        txid: Txid,
        address: &Address,
        descriptor: &str,
    ) -> Result<bool, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                // Asked of the transaction itself, not the address page: the
                // page holds at most 50 transactions, which anyone can fill
                // by paying the address, and a cached page can list one that
                // has left the mempool. A spend found only in a block off the
                // best chain proves nothing.
                let _ = address;
                esplora_live(&esplora.client, txid).await
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let wallet = rpc.wallet(descriptor, address).await?;
                blocking(move || {
                    match node.get_mempool_entry(&txid) {
                        Ok(_) => return Ok(true),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {}
                        Err(e) => return Err(e.into()),
                    }
                    // Not in the mempool: confirmed iff the watch-only wallet
                    // has it with at least one confirmation.
                    match wallet.get_transaction(&txid, Some(true)) {
                        Ok(tx) => Ok(tx.info.confirmations > 0),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                            Ok(false)
                        }
                        Err(e) => Err(e.into()),
                    }
                })
                .await
            }
        }
    }

    /// Who spends `outpoint`, judged so that a cached or partial answer is
    /// never taken for another transaction having won it. `ours` are the
    /// transactions of ours that may spend it. [`Spend::Other`] needs
    /// evidence: a spender, not one of `ours`, confirmed on the best chain.
    /// Esplora names the spender and its confirmation is checked; Bitcoin
    /// Core names only a mempool spender (`gettxspendingprevout`), so an
    /// output it no longer has is spent on the chain by another only when
    /// none of `ours` is confirmed in its wallet and the output's own
    /// transaction is. A pending spender that is not ours, or anything the
    /// backend cannot settle, is [`Spend::Unknown`].
    pub async fn spender(
        &self,
        outpoint: OutPoint,
        ours: &[Txid],
        address: &Address,
        descriptor: &str,
    ) -> Result<Spend, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                let status = esplora
                    .client
                    .get_output_status(&outpoint.txid, u64::from(outpoint.vout))
                    .await?;
                let Some(status) = status else {
                    return Ok(Spend::Unknown);
                };
                if !status.spent {
                    // Esplora also answers so for an output of a transaction
                    // it does not have: the output is there only if that is.
                    return Ok(match esplora_live(&esplora.client, outpoint.txid).await? {
                        true => Spend::Unspent,
                        false => Spend::Unknown,
                    });
                }
                let Some(spender) = status.txid else {
                    return Ok(Spend::Unknown);
                };
                if ours.contains(&spender) {
                    // A cached answer can name an attempt a reorganisation
                    // took out, whose other inputs may be gone: it is the
                    // spender only while it is there.
                    return Ok(match esplora_live(&esplora.client, spender).await? {
                        true => Spend::Ours(spender),
                        false => Spend::Unknown,
                    });
                }
                match esplora_presence(&esplora.client, spender).await? {
                    Presence::Confirmed(_) => Ok(Spend::Other),
                    _ => Ok(Spend::Unknown),
                }
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let wallet = rpc.wallet(descriptor, address).await?;
                let ours = ours.to_vec();
                blocking(move || {
                    let spending: Result<serde_json::Value, _> = node.call(
                        "gettxspendingprevout",
                        &[serde_json::json!([{ "txid": outpoint.txid, "vout": outpoint.vout }])],
                    );
                    // A node without the call cannot name a mempool spender,
                    // but its wallet still finds an attempt of ours that
                    // confirmed, as a commit that won with its reveal never
                    // relayed: only a spender it cannot name is unknown.
                    let named = spending.is_ok();
                    if let Ok(spending) = spending
                        && let Some(spender) = spending[0]["spendingtxid"].as_str()
                    {
                        let spender: Txid = spender.parse().map_err(|_| {
                            DaError::WalletSetup(format!("bad spendingtxid {spender}"))
                        })?;
                        return Ok(match ours.contains(&spender) {
                            true => Spend::Ours(spender),
                            false => Spend::Unknown,
                        });
                    }
                    if (node.get_tx_out(&outpoint.txid, outpoint.vout, Some(true))?).is_some() {
                        return Ok(Spend::Unspent);
                    }
                    let confirmed = |txid: &Txid| match wallet.get_transaction(txid, Some(true)) {
                        Ok(held) => Ok(held.info.confirmations > 0),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                            Ok(false)
                        }
                        Err(e) => Err(DaError::from(e)),
                    };
                    for txid in &ours {
                        if confirmed(txid)? {
                            return Ok(Spend::Ours(*txid));
                        }
                    }
                    if !named {
                        return Ok(Spend::Unknown);
                    }
                    Ok(match confirmed(&outpoint.txid)? {
                        true => Spend::Other,
                        false => Spend::Unknown,
                    })
                })
                .await
            }
        }
    }

    /// Whether `outpoint` is there to be an anchor: the transaction making
    /// it is confirmed on the best chain, which a cached listing does not
    /// show, and no transaction pending or on the best chain spends it (see
    /// [`spent_among`](Self::spent_among)). An RPC backend answers both at
    /// once.
    pub async fn confirmed_unspent(&self, outpoint: OutPoint) -> Result<bool, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                Ok(matches!(
                    esplora_confirmation(&esplora.client, outpoint.txid).await?,
                    Confirmation::Active(_)
                ) && self.spent_among(&[outpoint]).await?.is_empty())
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                // With the mempool included, Core has no output a pending
                // transaction spends; a pending output has no confirmations.
                blocking(move || {
                    let out = node.get_tx_out(&outpoint.txid, outpoint.vout, Some(true))?;
                    Ok(out.is_some_and(|out| out.confirmations > 0))
                })
                .await
            }
        }
    }

    /// What `outpoint` holds, and whether it is confirmed on the best chain,
    /// if it is there, spendable (a coinbase output mature), and spent by
    /// nothing pending or confirmed, as an RPC backend's node itself answers
    /// (`gettxout` with its mempool): an output of a pending transaction is
    /// answered unconfirmed. Its watch-only wallet can keep counting an
    /// output spent by a transaction of ours the mempool evicted, and leave
    /// it out of [`spendable_utxos`](Self::spendable_utxos), where this
    /// still finds it. Esplora answers `None`: its listing is no wallet's.
    pub async fn unspent_output(
        &self,
        outpoint: OutPoint,
    ) -> Result<Option<(TxOut, bool)>, DaError> {
        match self {
            Self::MutinynetEsplora(_) => Ok(None),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                blocking(move || {
                    let out = node.get_tx_out(&outpoint.txid, outpoint.vout, Some(true))?;
                    Ok(out
                        .filter(|out| !out.coinbase || out.confirmations >= COINBASE_MATURITY)
                        .map(|out| {
                            let txout = TxOut {
                                value: out.value,
                                script_pubkey: ScriptBuf::from_bytes(out.script_pub_key.hex),
                            };
                            (txout, out.confirmations > 0)
                        }))
                })
                .await
            }
        }
    }

    /// How many blocks confirm `tx` on the best chain: 0 if none do.
    /// On Esplora the confirming block must also match its witness.
    pub async fn confirmations(
        &self,
        tx: &Transaction,
        address: &Address,
        descriptor: &str,
    ) -> Result<u32, DaError> {
        let txid = tx.compute_txid();
        match self {
            Self::MutinynetEsplora(esplora) => {
                esplora.confirmations(txid, tx.compute_wtxid()).await
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let wallet = rpc.wallet(descriptor, address).await?;
                blocking(move || match wallet.get_transaction(&txid, Some(true)) {
                    Ok(held) => Ok(held.info.confirmations.max(0) as u32),
                    Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => Ok(0),
                    Err(e) => Err(e.into()),
                })
                .await
            }
        }
    }

    /// Those of `outpoints` that cannot be spent now: a transaction on the
    /// chain or in the mempool already spends them, or the transaction that
    /// made them is in neither. Asked output by output, this is the check on
    /// what [`spendable_utxos`](Self::spendable_utxos) listed: esplora
    /// filters its listing through an address-mempool page capped at 50
    /// transactions, which anyone can fill by paying the address, so on an
    /// instance whose UTXO endpoint is not mempool-aware a listed output may
    /// be one a pending transaction of ours spends, and a cached listing can
    /// hold an output a reorganisation took out. The per-output answers have
    /// no such cap. An RPC backend is asked the node's own UTXO set and
    /// mempool, which also reports an output it does not have at all, where
    /// the watch-only wallet's listing could be behind.
    pub async fn spent_among(&self, outpoints: &[OutPoint]) -> Result<Vec<OutPoint>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                let mut spent = Vec::new();
                for outpoint in outpoints {
                    let status = esplora
                        .client
                        .get_output_status(&outpoint.txid, u64::from(outpoint.vout))
                        .await?;
                    let Some(status) = status.filter(|status| status.spent) else {
                        // Esplora answers unspent for an output of a
                        // transaction it does not have, too.
                        if !esplora_live(&esplora.client, outpoint.txid).await? {
                            spent.push(*outpoint);
                        }
                        continue;
                    };
                    // A spender counts only where it is now: the answer can
                    // be a cached one, from before a reorganisation that
                    // gave the output back. One that is gone leaves the
                    // output there only if its own transaction is: the same
                    // reorganisation can have taken out both.
                    let live = match status.txid {
                        Some(spender) => esplora_live(&esplora.client, spender).await?,
                        None => true,
                    };
                    if live || !esplora_live(&esplora.client, outpoint.txid).await? {
                        spent.push(*outpoint);
                    }
                }
                Ok(spent)
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let outpoints = outpoints.to_vec();
                blocking(move || {
                    let mut spent = Vec::new();
                    for outpoint in outpoints {
                        if node
                            .get_tx_out(&outpoint.txid, outpoint.vout, Some(true))?
                            .is_none()
                        {
                            spent.push(outpoint);
                        }
                    }
                    Ok(spent)
                })
                .await
            }
        }
    }

    /// Snapshot the address mempool once for a payout pass (RPC uses direct
    /// per-transaction lookups instead of an address index).
    pub async fn payout_mempool(
        &self,
        address: &Address,
    ) -> Result<Option<PayoutMempool>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                let transactions = esplora.client.get_mempool_address_txs(address).await?;
                Ok(Some(PayoutMempool {
                    txids: transactions.iter().map(|tx| tx.txid).collect(),
                    spent: transactions
                        .iter()
                        .flat_map(|tx| tx.vin.iter().map(|vin| OutPoint::new(vin.txid, vin.vout)))
                        .collect(),
                }))
            }
            _ => Ok(None),
        }
    }

    pub async fn payout_utxos(
        &self,
        address: &Address,
        descriptor: &str,
        mempool: Option<&PayoutMempool>,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        match self {
            // The listing is filtered through the pass's snapshot, or a page
            // of its own when the pass has none (its tip lookup failed): the
            // bridge spends what it lists, and an output a pending payout
            // spends would sign a payout that can never confirm.
            Self::MutinynetEsplora(esplora) => {
                let fetched;
                let pool = match mempool {
                    Some(pool) => pool,
                    None => {
                        fetched = self
                            .payout_mempool(address)
                            .await?
                            .expect("esplora snapshots its address mempool");
                        &fetched
                    }
                };
                Ok(esplora
                    .client
                    .get_address_utxos(address)
                    .await?
                    .into_iter()
                    .map(|u| {
                        (
                            OutPoint::new(u.txid, u.vout),
                            u.value.to_sat(),
                            u.status.confirmed,
                        )
                    })
                    .filter(|(outpoint, _, _)| !pool.spent.contains(outpoint))
                    .collect())
            }
            Self::MutinynetRpc(_) | Self::Regtest(_) | Self::Mainnet(_) => {
                self.spendable_utxos(address, descriptor).await
            }
        }
    }

    /// None means absent; Some(0) means unconfirmed, otherwise confirmation depth.
    pub async fn payout_depth(
        &self,
        txid: Txid,
        address: &Address,
        descriptor: &str,
        mempool: Option<&PayoutMempool>,
        tip: u32,
    ) -> Result<Option<u32>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                if mempool.is_some_and(|pool| pool.txids.contains(&txid)) {
                    return Ok(Some(0));
                }
                match esplora.client.get_tx_status(&txid).await {
                    Ok(status) => Ok(if status.confirmed {
                        Some(
                            status
                                .block_height
                                .map_or(1, |height| tip.saturating_sub(height) + 1),
                        )
                    } else {
                        // The address mempool page is capped at 50 transactions;
                        // absence from it does not establish eviction. Status alone
                        // also reports confirmed:false for unknown txids.
                        checked(txid, esplora.client.get_tx(&txid).await?)?.map(|_| 0)
                    }),
                    Err(esplora_client::Error::HttpResponse { status: 404, .. }) => Ok(None),
                    Err(error) => Err(error.into()),
                }
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let wallet = rpc.wallet(descriptor, address).await?;
                blocking(move || {
                    match wallet.get_transaction(&txid, Some(true)) {
                        Ok(tx) if tx.info.confirmations > 0 => {
                            return Ok(Some(tx.info.confirmations as u32));
                        }
                        Ok(_) => {}
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {}
                        Err(e) => return Err(e.into()),
                    }
                    match node.get_mempool_entry(&txid) {
                        Ok(_) => Ok(Some(0)),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                            Ok(None)
                        }
                        Err(e) => Err(e.into()),
                    }
                })
                .await
            }
        }
    }

    /// Hash of the block at `height`.
    pub async fn block_hash(&self, height: u32) -> Result<BlockHash, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.get_block_hash(height).await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                blocking(move || Ok(node.get_block_hash(height as u64)?)).await
            }
        }
    }

    /// Hash of the parent of the block with `hash` (all zero for the
    /// genesis block), and the block's median time past in Unix seconds,
    /// if the backend reports one (a bitcoind before 0.17 does not).
    pub async fn block_parent(
        &self,
        hash: &BlockHash,
    ) -> Result<(BlockHash, Option<u64>), DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                let info = esplora.client.get_block_info(hash).await?;
                Ok((
                    info.previousblockhash.unwrap_or(BlockHash::all_zeros()),
                    Some(info.mediantime),
                ))
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let hash = *hash;
                blocking(move || {
                    let header = node.get_block_header_info(&hash)?;
                    Ok((
                        header.previous_block_hash.unwrap_or(BlockHash::all_zeros()),
                        header.median_time.map(|time| time as u64),
                    ))
                })
                .await
            }
        }
    }

    /// Txids of the block with `hash`.
    pub async fn block_txids(&self, hash: &BlockHash) -> Result<Vec<Txid>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.get_block_txids(hash).await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let hash = *hash;
                blocking(move || Ok(node.get_block_info(&hash)?.tx)).await
            }
        }
    }

    /// Fetch a transaction. With `block_hash`, from that block: RPC backends
    /// then answer without `txindex=1`, and esplora reads it from the block
    /// itself, checked against its hash, merkle root and witness commitment,
    /// since its lookup by txid can answer with the witness of another block
    /// that held the same txid.
    pub async fn transaction(
        &self,
        txid: Txid,
        block_hash: Option<&BlockHash>,
    ) -> Result<Option<Transaction>, DaError> {
        let tx = match self {
            Self::MutinynetEsplora(esplora) => match block_hash {
                Some(hash) => esplora.block_transaction(txid, hash).await?,
                None => esplora.client.get_tx(&txid).await?,
            },
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let block_hash = block_hash.copied();
                blocking(
                    move || match node.get_raw_transaction(&txid, block_hash.as_ref()) {
                        Ok(tx) => Ok(Some(tx)),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                            Ok(None)
                        }
                        Err(e) => Err(e.into()),
                    },
                )
                .await?
            }
        };
        checked(txid, tx)
    }

    /// A transaction of the address's own, by txid, as the active chain or
    /// the mempool has it: pending, from the mempool; confirmed, from the
    /// block confirming it on the best chain. Neither esplora's nor Bitcoin
    /// Core's plain lookup by txid says which: electrs answers from the
    /// blocks it stored, orphaned ones included, before its mempool, and a
    /// wallet keeps the witness it first saw. A txid does not commit to the
    /// witness, so either can be another transaction's.
    ///
    /// `None` when the backend establishes that it has no such transaction:
    /// esplora knows of none, or names another spender of (or no spender
    /// for) its first input; Bitcoin Core has it neither in its mempool nor
    /// confirmed in its wallet. A confirmation esplora reports in a block
    /// that is not on the best chain is not taken for one: such a status
    /// can be a cached answer from before a reorganisation. Unreadable
    /// when it may have the transaction and cannot show it, as when it is
    /// pending past the address-mempool page, which holds 50 transactions.
    ///
    /// `paid_from` is the address whose esplora mempool page lists the
    /// transaction, the one it was funded from. `address` and `descriptor`
    /// are the configured publisher's, always together: Bitcoin Core's watch
    /// wallet is set up once from the pair, and one of them from another key
    /// would leave the configured descriptor unimported.
    pub async fn own_transaction(
        &self,
        txid: Txid,
        paid_from: &Address,
        address: &Address,
        descriptor: &str,
    ) -> Result<Option<Read>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                // A confirmation on the best chain first: the mempool page
                // can be a cached one, holding another witness for the txid.
                let stale = match esplora_confirmation(&esplora.client, txid).await? {
                    Confirmation::Active(hash) => {
                        // The block it is in cannot be read: unsettled.
                        let tx = esplora.block_transaction(txid, &hash).await?;
                        let tx = tx.ok_or(DaError::Unreadable(txid))?;
                        return Ok(Some(Read { tx, complete: true }));
                    }
                    Confirmation::Unsettled { stale } => stale,
                };
                // Then the page, before any lookup by txid can fail.
                if let Some(tx) = esplora.page_row(paid_from, txid).await? {
                    return Ok(Some(Read {
                        tx,
                        complete: false,
                    }));
                }
                match esplora_spend(&esplora.client, txid, stale).await? {
                    // Pending past the page.
                    Presence::Pending => Err(DaError::Unreadable(txid)),
                    Presence::Stale => Err(DaError::StaleSpend(txid)),
                    Presence::Absent => Ok(None),
                    // Confirmed in a block the status did not name: read it
                    // from there.
                    Presence::Confirmed(hash) => {
                        let tx = esplora.block_transaction(txid, &hash).await?;
                        let tx = tx.ok_or(DaError::Unreadable(txid))?;
                        Ok(Some(Read { tx, complete: true }))
                    }
                }
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) | Self::Mainnet(rpc) => {
                let node = rpc.node().await?;
                let pending = blocking(move || match node.get_mempool_entry(&txid) {
                    Ok(_) => Ok(true),
                    Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => Ok(false),
                    Err(e) => Err(e.into()),
                })
                .await?;
                // Bitcoin Core looks in its mempool before any block.
                let block = if pending {
                    None
                } else {
                    let wallet = rpc.wallet(descriptor, address).await?;
                    let block = blocking(move || match wallet.get_transaction(&txid, Some(true)) {
                        Ok(held) if held.info.confirmations > 0 => Ok(held.info.blockhash),
                        Ok(_) => Ok(None),
                        Err(e) if rpc_error_code(&e) == Some(RPC_INVALID_ADDRESS_OR_KEY) => {
                            Ok(None)
                        }
                        Err(e) => Err(e.into()),
                    })
                    .await?;
                    let Some(block) = block else {
                        return Ok(None);
                    };
                    Some(block)
                };
                let tx = self.transaction(txid, block.as_ref()).await?;
                Ok(tx.map(|tx| Read { tx, complete: true }))
            }
        }
    }

    /// Block `hash`, checked against its hash and committing to its
    /// transactions and their witnesses; `None` if the backend does not
    /// return it. Esplora only: an RPC backend is asked transaction by
    /// transaction.
    pub async fn verified_block(
        &self,
        hash: &BlockHash,
    ) -> Result<Option<::bitcoin::Block>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => esplora.verified_block(hash).await,
            Self::MutinynetRpc(_) | Self::Regtest(_) | Self::Mainnet(_) => Ok(None),
        }
    }
}

/// What a node's mempool has of one transaction (see
/// [`BitcoinNetwork::mempool_entry`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MempoolEntry {
    /// Its virtual size.
    pub vsize: u64,
    /// The chain's height when it entered the mempool: it has waited the
    /// blocks since. A restart of `bitcoind` reloads its mempool at the
    /// tip, so the count starts again there.
    pub height: u32,
    /// Its own fee, in sats.
    pub fee: u64,
    /// The virtual size of it and every unconfirmed transaction it depends
    /// on.
    pub ancestor_vsize: u64,
    /// The fees of it and every unconfirmed transaction it depends on.
    pub ancestor_fees: u64,
    /// It and every pending transaction that depends on it.
    pub descendant_count: u64,
    /// The pending transactions that spend its outputs.
    pub spent_by: Vec<Txid>,
}

/// A transaction as the backend has it, and whether its witnesses are
/// there as mined: a block checked against its witness commitment, or a
/// node's full serialization, has them; an esplora address page, which may
/// leave them out, does not establish it.
pub struct Read {
    pub tx: Transaction,
    pub complete: bool,
}

/// Who spends an output: see [`BitcoinNetwork::spender`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spend {
    /// Nothing the backend has, and the output is there.
    Unspent,
    /// This one of ours, pending or confirmed.
    Ours(Txid),
    /// Another transaction, confirmed on the best chain.
    Other,
    /// The backend cannot settle it.
    Unknown,
}

/// Whether `block` commits to its transactions' witnesses as it came. A
/// block with no witness data needs no commitment, so
/// [`Block::check_witness_commitment`] accepts any block stripped of all its
/// witnesses; a coinbase committing to witnesses the block then lacks is
/// such a block, and is refused here.
///
/// [`Block::check_witness_commitment`]: ::bitcoin::Block::check_witness_commitment
pub(crate) fn witnesses_committed(block: &::bitcoin::Block) -> bool {
    const MAGIC: [u8; 6] = [0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    // BIP 141: an output script of at least 38 bytes starting so.
    let commits = block.txdata.first().is_some_and(|coinbase| {
        (coinbase.output.iter()).any(|output| {
            let script = output.script_pubkey.as_bytes();
            script.len() >= 38 && script.starts_with(&MAGIC)
        })
    });
    let stripped =
        (block.txdata.iter()).all(|tx| tx.input.iter().all(|input| input.witness.is_empty()));
    block.check_witness_commitment() && !(commits && stripped)
}

/// `tx` if it is the transaction `txid` names. The txid does not commit to
/// the witness, which carries a publication's payload, so this rejects a
/// backend that answers with another transaction, not one that alters the
/// witness.
fn checked(txid: Txid, tx: Option<Transaction>) -> Result<Option<Transaction>, DaError> {
    match tx {
        Some(tx) if tx.compute_txid() != txid => Err(DaError::TxidMismatch(txid)),
        tx => Ok(tx),
    }
}

/// Esplora HTTP backend.
#[derive(Clone)]
pub struct EsploraBackend {
    client: AsyncClient<DefaultSleeper>,
}

impl std::fmt::Debug for EsploraBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EsploraBackend").finish_non_exhaustive()
    }
}

/// Verified depths at the landing heights a pruning pass needs.
#[derive(Default)]
pub(super) struct VerifiedAncestry {
    depths: HashMap<(u32, BlockHash), u32>,
}

impl VerifiedAncestry {
    pub(super) fn depth(&self, height: u32, hash: BlockHash) -> u32 {
        self.depths.get(&(height, hash)).copied().unwrap_or(0)
    }
}

impl EsploraBackend {
    /// How many blocks confirm `txid` with witness `wtxid`, counted along a
    /// verified header walk from a revalidated tip: 0 if the landing is off
    /// that chain or holds another witness. This is the one-transaction form
    /// behind [`BitcoinNetwork::confirmations`]; pruning batches its records
    /// through [`verified_ancestry`](Self::verified_ancestry) instead.
    async fn confirmations(&self, txid: Txid, wtxid: Wtxid) -> Result<u32, DaError> {
        let Some((height, hash)) = self.landing(txid).await? else {
            return Ok(0);
        };
        let (ancestry, failed) = self.verified_ancestry(&HashSet::from([height])).await;
        let depth = ancestry.depth(height, hash);
        if let (0, Some(error)) = (depth, failed) {
            return Err(error);
        }
        if depth == 0 || !self.confirms_witness(txid, wtxid, &hash).await? {
            return Ok(0);
        }
        Ok(depth)
    }

    /// Whether the verified block contains the transaction with its signed witness.
    pub(super) async fn confirms_witness(
        &self,
        txid: Txid,
        wtxid: Wtxid,
        hash: &BlockHash,
    ) -> Result<bool, DaError> {
        let mined = self.block_transaction(txid, hash).await?;
        Ok(mined.is_some_and(|tx| tx.compute_wtxid() == wtxid))
    }

    /// Status answers can outlive a reorganisation in HTTP caches, so they
    /// only identify a candidate landing.
    pub(super) async fn landing(&self, txid: Txid) -> Result<Option<(u32, BlockHash)>, DaError> {
        let Presence::Confirmed(hash) = esplora_presence(&self.client, txid).await? else {
            return Ok(None);
        };
        let status = self.client.get_block_status(&hash).await?;
        Ok(status.height.map(|height| (height, hash)))
    }

    /// Walk back from one revalidated tip, checking each header's hash and
    /// its link from the child. Retain only the requested heights. A page
    /// from another branch or a missing continuation ends the verified prefix.
    /// So does an error, which is returned beside that prefix: the headers
    /// verified above the failure still prove the landings among them.
    pub(super) async fn verified_ancestry(
        &self,
        landing_heights: &HashSet<u32>,
    ) -> (VerifiedAncestry, Option<DaError>) {
        let mut ancestry = VerifiedAncestry::default();
        let failed = (self.walk_ancestry(landing_heights, &mut ancestry).await).err();
        (ancestry, failed)
    }

    /// The walk of [`verified_ancestry`](Self::verified_ancestry), adding
    /// each requested landing to `ancestry` as its header is verified.
    async fn walk_ancestry(
        &self,
        landing_heights: &HashSet<u32>,
        ancestry: &mut VerifiedAncestry,
    ) -> Result<(), DaError> {
        let Some(lowest_height) = landing_heights.iter().min().copied() else {
            return Ok(());
        };
        let mut page = self.header_page(None).await?;
        let Some(tip) = page.first() else {
            return Ok(());
        };
        let tip_height = tip.height;
        if tip_height < lowest_height {
            return Ok(());
        }
        let mut expected = (tip_height, tip.id);
        while !page.is_empty() {
            for block in page {
                if (block.height, block.id) != expected {
                    return Ok(());
                }
                let header = block.header();
                if header.block_hash() != expected.1 {
                    return Err(DaError::BadBlock(block.id));
                }
                if landing_heights.contains(&block.height) {
                    let depth = (tip_height - block.height).saturating_add(1);
                    ancestry.depths.insert((block.height, block.id), depth);
                }
                if block.height == lowest_height {
                    return Ok(());
                }
                expected = (block.height - 1, header.prev_blockhash);
            }
            page = self.header_page(Some(expected.0)).await?;
        }
        Ok(())
    }

    /// The `/blocks` endpoint starts at the tip. Its result and the pages
    /// by height are mutable, so have intermediaries revalidate them.
    async fn header_page(&self, start: Option<u32>) -> Result<Vec<HeaderSummary>, DaError> {
        let url = match start {
            Some(height) => format!("{}/blocks/{height}", self.client.url()),
            None => format!("{}/blocks", self.client.url()),
        };
        let page = self
            .client
            .client()
            .get(url)
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(esplora_client::Error::from)?
            .json()
            .await
            .map_err(esplora_client::Error::from)?;
        Ok(page)
    }

    /// The row for `txid` on the address-mempool page, once its contents are
    /// checked to be that transaction.
    async fn page_row(
        &self,
        address: &Address,
        txid: Txid,
    ) -> Result<Option<Transaction>, DaError> {
        let page = self.client.get_mempool_address_txs(address).await?;
        match page.iter().find(|tx| tx.txid == txid) {
            Some(row) => checked(txid, Some(row.to_tx())),
            None => Ok(None),
        }
    }

    /// Block `hash`, `None` if the backend does not return it. It must
    /// match its hash and commit to its transactions and their witnesses.
    async fn verified_block(&self, hash: &BlockHash) -> Result<Option<::bitcoin::Block>, DaError> {
        let Some(block) = self.client.get_block_by_hash(hash).await? else {
            return Ok(None);
        };
        if block.block_hash() != *hash || !block.check_merkle_root() || !witnesses_committed(&block)
        {
            return Err(DaError::BadBlock(*hash));
        }
        Ok(Some(block))
    }

    /// Transaction `txid` as block `hash` holds it (see
    /// [`verified_block`](Self::verified_block)), `None` if the backend has
    /// no such block or the block no such transaction.
    async fn block_transaction(
        &self,
        txid: Txid,
        hash: &BlockHash,
    ) -> Result<Option<Transaction>, DaError> {
        let Some(block) = self.verified_block(hash).await? else {
            return Ok(None);
        };
        Ok(block
            .txdata
            .into_iter()
            .find(|tx| tx.compute_txid() == txid))
    }

    /// The address's outputs as esplora's UTXO endpoint lists them. That
    /// endpoint is not reliably mempool-aware on every instance, and the
    /// address-mempool page that could correct it holds 50 transactions and
    /// can be a cached one: neither is trusted to drop an output. The inputs
    /// a publication picks are each checked instead, with the spender's own
    /// presence (see [`BitcoinNetwork::spent_among`]).
    async fn spendable_utxos(
        &self,
        address: &Address,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        let utxos = self.client.get_address_utxos(address).await?;

        Ok(utxos
            .into_iter()
            .map(|u| {
                (
                    OutPoint::new(u.txid, u.vout),
                    u.value.to_sat(),
                    u.status.confirmed,
                )
            })
            .collect())
    }
}

/// The header fields returned by Esplora's block-list endpoints.
#[derive(serde::Deserialize)]
struct HeaderSummary {
    id: BlockHash,
    height: u32,
    version: block::Version,
    previousblockhash: Option<BlockHash>,
    merkle_root: TxMerkleNode,
    timestamp: u32,
    bits: CompactTarget,
    nonce: u32,
}

impl HeaderSummary {
    fn header(&self) -> block::Header {
        block::Header {
            version: self.version,
            prev_blockhash: self.previousblockhash.unwrap_or_else(BlockHash::all_zeros),
            merkle_root: self.merkle_root,
            time: self.timestamp,
            bits: self.bits,
            nonce: self.nonce,
        }
    }
}

/// bitcoind JSON-RPC backend. Clients are built lazily and shared; the
/// wallet-scoped client is created after the watch-only wallet setup ran
/// once.
#[derive(Clone)]
pub struct RpcBackend {
    config: RpcConfig,
    node: Arc<OnceCell<Arc<Client>>>,
    wallet: Arc<OnceCell<Arc<Client>>>,
}

impl std::fmt::Debug for RpcBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcBackend")
            .field("url", &self.config.url)
            .field("wallet", &self.config.wallet)
            .finish_non_exhaustive()
    }
}

/// `RPC_WALLET_NOT_FOUND`: `loadwallet` on a wallet that does not exist.
/// Confirmations a coinbase output needs before it may be spent.
const COINBASE_MATURITY: u32 = 100;

const RPC_WALLET_NOT_FOUND: i32 = -18;
/// `RPC_WALLET_ALREADY_LOADED` (and `-4` on some versions): `loadwallet` on
/// an already-loaded wallet.
const RPC_WALLET_ALREADY_LOADED: i32 = -35;

/// `RPC_INVALID_ADDRESS_OR_KEY`: also "no such mempool or blockchain tx".
const RPC_INVALID_ADDRESS_OR_KEY: i32 = -5;

impl RpcBackend {
    fn new(config: RpcConfig) -> Self {
        Self {
            config,
            node: Arc::new(OnceCell::new()),
            wallet: Arc::new(OnceCell::new()),
        }
    }

    /// The node-level client, built on first use, once its Bitcoin Core has
    /// answered with the pinned release ([`PINNED_CORE_VERSION`]): every
    /// call of the backend goes through it, or through the wallet client,
    /// which is set up only after it.
    async fn node(&self) -> Result<Arc<Client>, DaError> {
        let config = self.config.clone();
        self.node
            .get_or_try_init(|| async move {
                blocking(move || {
                    let node = rpc_client(&config.url, &config.auth)?;
                    check_core_version(core_version(&node)?)?;
                    Ok(Arc::new(node))
                })
                .await
            })
            .await
            .cloned()
    }

    /// The wallet-scoped client; runs the watch-only wallet setup on first
    /// use (load/create wallet, import the publisher descriptor).
    async fn wallet(&self, descriptor: &str, address: &Address) -> Result<Arc<Client>, DaError> {
        // Connected first: a Bitcoin Core of another release is refused
        // before a wallet is loaded or created on it.
        self.node().await?;
        let config = self.config.clone();
        let descriptor = descriptor.to_string();
        let address = address.clone();
        self.wallet
            .get_or_try_init(|| async move {
                blocking(move || setup_watch_wallet(&config, &descriptor, &address).map(Arc::new))
                    .await
            })
            .await
            .cloned()
    }
}

/// A client for bitcoind's JSON-RPC at `url`: the one `Client::new` builds,
/// but for its timeout ([`RPC_TIMEOUT`]).
fn rpc_client(url: &str, auth: &RpcAuth) -> Result<Client, DaError> {
    let (user, pass) = auth.clone().get_user_pass()?;
    let mut transport = jsonrpc::simple_http::Builder::new()
        .timeout(RPC_TIMEOUT)
        .url(url)
        .map_err(|e| bitcoincore_rpc::Error::JsonRpc(e.into()))?;
    if let Some(user) = user {
        transport = transport.auth(user, pass);
    }
    Ok(Client::from_jsonrpc(jsonrpc::Client::with_transport(
        transport.build(),
    )))
}

/// The version of the Bitcoin Core behind `node` (`getnetworkinfo`, read as
/// JSON: no field another release adds or drops fails the question).
fn core_version(node: &Client) -> Result<u64, DaError> {
    let info: serde_json::Value = node.call("getnetworkinfo", &[])?;
    info["version"]
        .as_u64()
        .ok_or_else(|| DaError::WalletSetup("getnetworkinfo named no version".to_string()))
}

/// Refuse a Bitcoin Core reporting `version` unless it is the pinned
/// release ([`PINNED_CORE_VERSION`]).
fn check_core_version(version: u64) -> Result<(), DaError> {
    if version == PINNED_CORE_VERSION {
        Ok(())
    } else {
        Err(DaError::UnsupportedCore(version))
    }
}

/// Load (or create) the watch-only wallet and make sure the publisher's
/// descriptor is imported. Runs on the blocking pool; with a rescan
/// configured the import blocks until bitcoind finishes rescanning.
fn setup_watch_wallet(
    config: &RpcConfig,
    descriptor: &str,
    address: &Address,
) -> Result<Client, DaError> {
    let node = rpc_client(&config.url, &config.auth)?;
    match node.load_wallet(&config.wallet) {
        Ok(_) => {}
        Err(e) if rpc_error_code(&e) == Some(RPC_WALLET_ALREADY_LOADED) => {}
        Err(e) if rpc_error_code(&e) == Some(RPC_WALLET_NOT_FOUND) => {
            node.create_wallet(&config.wallet, Some(true), Some(true), None, None)?;
        }
        Err(e) => return Err(e.into()),
    }

    let wallet_url = format!(
        "{}/wallet/{}",
        config.url.trim_end_matches('/'),
        config.wallet
    );
    let wallet = rpc_client(&wallet_url, &config.auth)?;

    let info = wallet.get_address_info(address)?;
    // Descriptor wallets report imported watch-only descriptors as "mine";
    // legacy wallets as watch-only.
    let already_imported = info.is_mine.unwrap_or(false) || info.is_watchonly.unwrap_or(false);
    if !already_imported {
        let checksum = wallet
            .get_descriptor_info(descriptor)?
            .checksum
            .ok_or_else(|| {
                DaError::WalletSetup("getdescriptorinfo returned no checksum".to_string())
            })?;
        let results = wallet.import_descriptors(ImportDescriptors {
            descriptor: format!("{descriptor}#{checksum}"),
            timestamp: match config.rescan {
                ImportRescan::None => Timestamp::Now,
                ImportRescan::Since(time) => Timestamp::Time(time),
                ImportRescan::Full => Timestamp::Time(0),
            },
            ..Default::default()
        })?;
        if let Some(failure) = results.iter().find(|r| !r.success) {
            return Err(DaError::WalletSetup(format!(
                "importdescriptors failed: {:?}",
                failure.error
            )));
        }
    }
    Ok(wallet)
}

/// Where esplora has a transaction, asked by txid and not through an
/// address page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    /// In this block, which is on the best chain.
    Confirmed(BlockHash),
    /// In the mempool.
    Pending,
    /// Neither.
    Absent,
    /// Its first input is spent by it only in a block off the best chain:
    /// an answer esplora may have cached from before a reorganisation, which
    /// says neither that it is gone nor where it is.
    Stale,
}

/// Where esplora has `txid`, judged on the active chain. Every answer
/// electrs gives about one transaction can be stale: a status, cached,
/// can name a block a reorganisation has left behind, a lookup by txid
/// keeps returning a transaction whose block was reorganised out, and a
/// status reports `confirmed: false` for an unknown txid. So a confirmation
/// counts only in a block the backend reports on the best chain. Otherwise
/// what settles it is the output it spends first: a transaction that spends
/// it is pending or confirmed by the block the spend names, if that block is
/// on the best chain and not the one the status named. A spend in a block
/// off the best chain settles nothing, and is [`Presence::Stale`]; a spend
/// by another transaction or none leaves it absent.
/// A status of 404 is no answer either way: the spend is asked about too.
/// Other HTTP failures are errors.
async fn esplora_presence(
    client: &AsyncClient<DefaultSleeper>,
    txid: Txid,
) -> Result<Presence, DaError> {
    match esplora_confirmation(client, txid).await? {
        Confirmation::Active(hash) => Ok(Presence::Confirmed(hash)),
        Confirmation::Unsettled { stale } => esplora_spend(client, txid, stale).await,
    }
}

/// What esplora's status says of a confirmation: one in a block on the best
/// chain, or none that counts, naming the block off it that a cached status
/// named, if any. See [`esplora_presence`].
enum Confirmation {
    Active(BlockHash),
    Unsettled { stale: Option<BlockHash> },
}

async fn esplora_confirmation(
    client: &AsyncClient<DefaultSleeper>,
    txid: Txid,
) -> Result<Confirmation, DaError> {
    let status = match client.get_tx_status(&txid).await {
        Ok(status) => Some(status),
        Err(esplora_client::Error::HttpResponse { status: 404, .. }) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(api::TxStatus {
        confirmed: true,
        block_hash: Some(hash),
        ..
    }) = status
    {
        if client.get_block_status(&hash).await?.in_best_chain {
            return Ok(Confirmation::Active(hash));
        }
        return Ok(Confirmation::Unsettled { stale: Some(hash) });
    }
    Ok(Confirmation::Unsettled { stale: None })
}

/// Where `txid` is by the spend of its first input, once its status has not
/// shown an active confirmation (`stale` names the off-chain block it named
/// instead). See [`esplora_presence`].
async fn esplora_spend(
    client: &AsyncClient<DefaultSleeper>,
    txid: Txid,
    stale: Option<BlockHash>,
) -> Result<Presence, DaError> {
    let Some(tx) = checked(txid, client.get_tx(&txid).await?)? else {
        return Ok(Presence::Absent);
    };
    // A transaction without inputs cannot be in a mempool.
    let Some(spent) = tx.input.first().map(|input| input.previous_output) else {
        return Ok(Presence::Absent);
    };
    let spender = client
        .get_output_status(&spent.txid, u64::from(spent.vout))
        .await?;
    let Some(spender) = spender.filter(|spender| spender.spent && spender.txid == Some(txid))
    else {
        return Ok(Presence::Absent);
    };
    match spender.status {
        Some(api::TxStatus {
            confirmed: true,
            block_hash: Some(hash),
            ..
        }) => {
            if Some(hash) != stale && client.get_block_status(&hash).await?.in_best_chain {
                Ok(Presence::Confirmed(hash))
            } else {
                Ok(Presence::Stale)
            }
        }
        _ => Ok(Presence::Pending),
    }
}

/// Whether esplora has `txid` now: pending, or confirmed on the best chain.
async fn esplora_live(client: &AsyncClient<DefaultSleeper>, txid: Txid) -> Result<bool, DaError> {
    let presence = esplora_presence(client, txid).await?;
    Ok(matches!(
        presence,
        Presence::Confirmed(_) | Presence::Pending
    ))
}

#[cfg(test)]
pub(crate) fn test_esplora(url: &str) -> BitcoinNetwork {
    BitcoinNetwork::MutinynetEsplora(EsploraBackend {
        client: EsploraBuilder::new(url)
            .max_retries(0)
            .build_async()
            .unwrap(),
    })
}

#[cfg(test)]
pub(super) fn test_header_page(headers: &[block::Header], start: u32) -> Vec<serde_json::Value> {
    let descendants = std::iter::successors(headers.last().copied(), |header| {
        Some(block::Header {
            prev_blockhash: header.block_hash(),
            ..*header
        })
    });
    (1..=start)
        .zip(headers.iter().copied().chain(descendants.skip(1)))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .take(10)
        .map(|(height, header)| {
            serde_json::json!({
                "id": header.block_hash(),
                "height": height,
                "version": header.version.to_consensus(),
                "previousblockhash": header.prev_blockhash,
                "merkle_root": header.merkle_root,
                "timestamp": header.time,
                "bits": header.bits.to_consensus(),
                "nonce": header.nonce,
            })
        })
        .collect()
}

/// A rate Bitcoin Core reports in BTC/kvB, as JSON.
fn btc_per_kvb(value: &serde_json::Value) -> Option<FeeRate> {
    value.as_f64().and_then(FeeRate::from_btc_per_kvb)
}

/// Run a blocking bitcoincore-rpc call on tokio's blocking pool.
async fn blocking<T, F>(f: F) -> Result<T, DaError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, DaError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .expect("blocking rpc task panicked")
}

/// The JSON-RPC error code of `e`, if it is a server-side RPC error.
fn rpc_error_code(e: &bitcoincore_rpc::Error) -> Option<i32> {
    match e {
        bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(rpc)) => {
            Some(rpc.code)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::bitcoin::{absolute::LockTime, transaction::Version};

    fn empty_tx(lock_time: u32) -> Transaction {
        Transaction {
            version: Version(1),
            lock_time: LockTime::from_consensus(lock_time),
            input: vec![],
            output: vec![],
        }
    }

    #[tokio::test]
    async fn confirmation_depth_requires_ancestry_from_the_current_tip() {
        use ::bitcoin::{TxIn, TxOut};
        use axum::{Json, Router, extract::Path, http::HeaderMap, routing::get};

        let tx = Transaction {
            input: vec![TxIn::default()],
            output: vec![TxOut::NULL],
            ..empty_tx(0)
        };
        let txid = tx.compute_txid();
        let wtxid = tx.compute_wtxid();
        let mut other = tx.clone();
        other.input[0].witness.push([1]);
        assert_eq!(other.compute_txid(), txid);
        let block = ::bitcoin::Block {
            header: block::Header {
                version: block::Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::from_byte_array(txid.to_byte_array()),
                time: 0,
                bits: CompactTarget::from_consensus(0),
                nonce: 0,
            },
            txdata: vec![tx],
        };
        let landing = block.block_hash();
        let raw = ::bitcoin::consensus::serialize(&block);
        let tip_branch = Arc::new(std::sync::Mutex::new(block.header));
        // The older page and both status endpoints keep reporting the old
        // landing even when the freshly requested tip is on another fork.
        let app = Router::new()
            .route(
                "/tx/{txid}/status",
                get(move || async move {
                    Json(serde_json::json!({
                        "confirmed": true, "block_hash": landing, "block_height": 1,
                    }))
                }),
            )
            .route(
                "/block/{hash}/status",
                get(|| async { Json(serde_json::json!({"in_best_chain": true, "height": 1})) }),
            )
            .route("/block/{hash}/raw", get(move || async move { raw }))
            .route(
                "/blocks",
                get({
                    let tip_branch = tip_branch.clone();
                    move |headers: HeaderMap| async move {
                        assert_eq!(headers[reqwest::header::CACHE_CONTROL], "no-cache");
                        Json(test_header_page(&[*tip_branch.lock().unwrap()], 12))
                    }
                }),
            )
            .route(
                "/blocks/{start}",
                get(
                    move |Path(start): Path<u32>, headers: HeaderMap| async move {
                        assert_eq!(headers[reqwest::header::CACHE_CONTROL], "no-cache");
                        Json(test_header_page(&[block.header], start))
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let BitcoinNetwork::MutinynetEsplora(backend) =
            test_esplora(&format!("http://{}", listener.local_addr().unwrap()))
        else {
            unreachable!()
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(backend.confirmations(txid, wtxid).await.unwrap(), 12);
        assert_eq!(
            backend
                .confirmations(txid, other.compute_wtxid())
                .await
                .unwrap(),
            0
        );
        tip_branch.lock().unwrap().nonce += 1;
        assert_eq!(backend.confirmations(txid, wtxid).await.unwrap(), 0);
        server.abort();
    }

    /// A payout pass whose tip lookup failed has no mempool snapshot; its
    /// listing still leaves out an output a pending payout spends, which a
    /// payout signed against could never confirm.
    #[tokio::test]
    async fn a_payout_listing_without_a_snapshot_leaves_out_pending_spends() {
        use ::bitcoin::hashes::Hash;
        use axum::{Router, routing::get};
        let spent = OutPoint::new(Txid::from_byte_array([1; 32]), 0);
        let kept = OutPoint::new(Txid::from_byte_array([2; 32]), 0);
        let utxo = |outpoint: OutPoint| {
            serde_json::json!({
                "txid": outpoint.txid,
                "vout": outpoint.vout,
                "value": 1_000,
                "status": { "confirmed": true, "block_height": 1 },
            })
        };
        let listing = serde_json::json!([utxo(spent), utxo(kept)]).to_string();
        let page = serde_json::json!([{
            "txid": Txid::from_byte_array([3; 32]),
            "version": 2,
            "locktime": 0,
            "vin": [{
                "txid": spent.txid,
                "vout": spent.vout,
                "prevout": null,
                "scriptsig": "",
                "witness": [],
                "sequence": 0,
                "is_coinbase": false,
            }],
            "vout": [],
            "size": 0,
            "weight": 0,
            "status": { "confirmed": false },
            "fee": 0,
        }])
        .to_string();
        let app = Router::new()
            .route(
                "/address/{address}/utxo",
                get(move || async move { listing }),
            )
            .route(
                "/address/{address}/txs/mempool",
                get(move || async move { page }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = ::bitcoin::secp256k1::Keypair::from_secret_key(
            ::bitcoin::secp256k1::SECP256K1,
            &::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
        );
        let address = Address::p2tr(
            ::bitcoin::secp256k1::SECP256K1,
            key.x_only_public_key().0,
            None,
            Network::Signet,
        );
        let listed = backend.payout_utxos(&address, "", None).await.unwrap();
        assert_eq!(listed, [(kept, 1_000, true)]);
        server.abort();
    }

    #[tokio::test]
    async fn unconfirmed_status_alone_does_not_establish_transaction_presence() {
        use ::bitcoin::hashes::Hash;
        use ::bitcoin::{TxIn, TxOut};
        use axum::{Router, http::StatusCode, routing::get};
        let tx = Transaction {
            input: vec![TxIn::default()],
            output: vec![TxOut::NULL],
            ..empty_tx(0)
        };
        let txid = tx.compute_txid();
        let raw = ::bitcoin::consensus::encode::serialize(&tx);
        let app = Router::new()
            .route(
                "/tx/{txid}/status",
                get(|| async { r#"{"confirmed":false}"# }),
            )
            .route(
                "/tx/{txid}/raw",
                get(
                    move |axum::extract::Path(asked): axum::extract::Path<Txid>| {
                        let raw = raw.clone();
                        async move {
                            if asked == txid {
                                (StatusCode::OK, raw)
                            } else {
                                (StatusCode::NOT_FOUND, b"unknown".to_vec())
                            }
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = ::bitcoin::secp256k1::Keypair::from_secret_key(
            ::bitcoin::secp256k1::SECP256K1,
            &::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
        );
        let address = Address::p2tr(
            ::bitcoin::secp256k1::SECP256K1,
            key.x_only_public_key().0,
            None,
            Network::Signet,
        );
        let missing = empty_tx(1).compute_txid();
        assert_eq!(
            backend
                .payout_depth(missing, &address, "", None, 1)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            backend
                .payout_depth(txid, &address, "", None, 1)
                .await
                .unwrap(),
            Some(0)
        );
        let pool = PayoutMempool {
            txids: HashSet::from([txid]),
            spent: HashSet::new(),
        };
        assert_eq!(
            backend
                .payout_depth(missing, &address, "", Some(&pool), 1)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            backend
                .payout_depth(txid, &address, "", Some(&pool), 1)
                .await
                .unwrap(),
            Some(0)
        );
        let truncated = PayoutMempool {
            txids: (0..50).map(|i| Txid::from_byte_array([i; 32])).collect(),
            spent: HashSet::new(),
        };
        assert!(!truncated.txids.contains(&txid));
        assert_eq!(
            backend
                .payout_depth(txid, &address, "", Some(&truncated), 1)
                .await
                .unwrap(),
            Some(0),
            "a transaction omitted from the 50-entry page remains ingested"
        );
        let payer = crate::payout::Payer::new(
            ::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
            &backend,
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(30),
                payer.wait_until_ingested(missing)
            )
            .await
            .is_err(),
            "a missing transaction must not be accepted as ingested"
        );
        payer.wait_until_ingested(txid).await.unwrap();
        server.abort();
    }

    /// Esplora's address-mempool page holds at most 50 transactions, and
    /// anyone can fill it by paying the publisher's address. A pending
    /// transaction left off the page is still ingested: `known` and the wait
    /// after a broadcast must see it, or a published bundle looks lost and is
    /// broadcast again every round.
    ///
    /// Esplora also keeps returning a transaction whose block was
    /// reorganised out, unconfirmed, whether or not it went back to the
    /// mempool. Such a leftover is not ingested, or the bundle it carried
    /// would never be published again: what counts is that esplora names the
    /// transaction as the spender of its input.
    #[tokio::test]
    async fn a_pending_transaction_past_the_mempool_page_is_ingested() {
        use ::bitcoin::hashes::Hash;
        use ::bitcoin::{OutPoint, TxIn, TxOut};
        use axum::{Router, extract::Path, http::StatusCode, routing::get};
        use std::collections::HashMap;

        let spending = |funding: u8| Transaction {
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([funding; 32]), 1),
                ..TxIn::default()
            }],
            output: vec![TxOut::NULL],
            ..empty_tx(0)
        };
        // In the mempool; reorganised out and dropped; reorganised out and
        // its input spent by another transaction since.
        let [pending, orphaned, replaced] = [1, 2, 3].map(spending);
        let other = empty_tx(9).compute_txid();
        let raw: HashMap<Txid, Vec<u8>> = [&pending, &orphaned, &replaced]
            .into_iter()
            .map(|tx| {
                (
                    tx.compute_txid(),
                    ::bitcoin::consensus::encode::serialize(tx),
                )
            })
            .collect();
        let spent_by = |txid: Txid| {
            format!(r#"{{"spent":true,"txid":"{txid}","vin":0,"status":{{"confirmed":false}}}}"#)
        };
        let spenders: HashMap<Txid, String> = [
            (
                Txid::from_byte_array([1; 32]),
                spent_by(pending.compute_txid()),
            ),
            (Txid::from_byte_array([2; 32]), r#"{"spent":false}"#.into()),
            (Txid::from_byte_array([3; 32]), spent_by(other)),
        ]
        .into();
        let app = Router::new()
            // A full page of other people's payments: ours is not on it.
            .route("/address/{address}/txs/mempool", get(|| async { "[]" }))
            .route(
                "/tx/{txid}/status",
                get(|| async { r#"{"confirmed":false}"# }),
            )
            .route(
                "/tx/{txid}/raw",
                get(move |Path(asked): Path<Txid>| {
                    let raw = raw.get(&asked).cloned();
                    async move {
                        match raw {
                            Some(raw) => (StatusCode::OK, raw),
                            None => (StatusCode::NOT_FOUND, b"unknown".to_vec()),
                        }
                    }
                }),
            )
            .route(
                "/tx/{txid}/outspend/{index}",
                get(move |Path((funding, index)): Path<(Txid, u32)>| {
                    let spender = spenders.get(&funding).filter(|_| index == 1).cloned();
                    async move {
                        match spender {
                            Some(spender) => (StatusCode::OK, spender),
                            None => (StatusCode::NOT_FOUND, "unknown".into()),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = ::bitcoin::secp256k1::Keypair::from_secret_key(
            ::bitcoin::secp256k1::SECP256K1,
            &::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
        );
        let address = Address::p2tr(
            ::bitcoin::secp256k1::SECP256K1,
            key.x_only_public_key().0,
            None,
            Network::Signet,
        );
        let ingested = |tx: &Transaction| {
            let (backend, address, txid) = (&backend, &address, tx.compute_txid());
            async move { backend.is_ingested(txid, address, "").await.unwrap() }
        };
        assert!(
            ingested(&pending).await,
            "a pending transaction omitted from the address page is ingested"
        );
        assert!(
            !ingested(&orphaned).await,
            "a transaction esplora still returns but no longer shows spending its input is lost"
        );
        assert!(
            !ingested(&replaced).await,
            "so is one whose input another transaction spent"
        );
        assert!(
            !ingested(&spending(4)).await,
            "an unconfirmed status alone does not make an unknown transaction ingested"
        );
        server.abort();
    }

    /// A mainnet backend encodes mainnet addresses and asks its node to be
    /// on the `main` chain; it refuses a full rescan, which a pruned node
    /// cannot do, also when asked as one from time 0, and takes one from a
    /// later time.
    #[test]
    fn mainnet_addresses_and_rescans() {
        let config = || RpcConfig::new("http://127.0.0.1:8332");
        for full in [ImportRescan::Full, ImportRescan::Since(0)] {
            let refused = BitcoinNetwork::mainnet(config().with_rescan(full));
            assert!(matches!(refused, Err(DaError::WalletSetup(_))), "{full:?}");
        }
        let since = BitcoinNetwork::mainnet(config().with_rescan(ImportRescan::Since(1))).unwrap();
        let backend = BitcoinNetwork::mainnet(config()).unwrap();
        for backend in [since, backend.with_watch_wallet("other")] {
            assert_eq!(backend.network(), Network::Bitcoin);
            assert_eq!(backend.expected_chain(), Some("main"));
            assert!(matches!(backend, BitcoinNetwork::Mainnet(_)));
        }
    }

    /// Only the pinned Bitcoin Core release passes; any other, earlier or
    /// later, is refused, naming the version found, the release the node is
    /// pinned to and what to do.
    #[test]
    fn only_the_pinned_bitcoin_core_release_is_accepted() {
        assert_eq!(PINNED_CORE_VERSION, 310300);
        assert!(check_core_version(PINNED_CORE_VERSION).is_ok());
        for other in [0, 280000, 310000, 310200, 310301, 310400, 320100] {
            let refused = check_core_version(other);
            assert!(
                matches!(refused, Err(DaError::UnsupportedCore(found)) if found == other),
                "{other}"
            );
        }
        assert_eq!(
            check_core_version(320100).unwrap_err().to_string(),
            "Bitcoin Core 32.1.0 is not supported: this node is pinned to 31.3 (install that \
             release from bitcoincore.org)"
        );
        assert_eq!(
            check_core_version(280000).unwrap_err().to_string(),
            "Bitcoin Core 28.0.0 is not supported: this node is pinned to 31.3 (install that \
             release from bitcoincore.org)"
        );
    }

    /// A transaction other than the one asked for is refused; the one asked
    /// for, and no transaction, pass.
    #[test]
    fn a_transaction_must_be_the_one_asked_for() {
        let (asked, other) = (empty_tx(0), empty_tx(1));
        let txid = asked.compute_txid();

        assert!(matches!(
            checked(txid, Some(other)),
            Err(DaError::TxidMismatch(t)) if t == txid
        ));
        assert_eq!(checked(txid, Some(asked.clone())).unwrap(), Some(asked));
        assert_eq!(checked(txid, None).unwrap(), None);
    }
}
