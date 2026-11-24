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
//! within the retained blocks, while `Full` does not.
//!
//! [`AnnexDa`]: super::annex::AnnexDa

use std::collections::HashSet;
use std::sync::Arc;

use ::bitcoin::{Address, BlockHash, Network, OutPoint, Transaction, Txid};
pub use bitcoincore_rpc::Auth as RpcAuth;
use bitcoincore_rpc::{
    Client, RpcApi,
    json::{ImportDescriptors, Timestamp},
};
use esplora_client::{AsyncClient, Builder as EsploraBuilder, r#async::DefaultSleeper};
use tokio::sync::OnceCell;

use super::annex::DaError;

/// The hosted Mutinynet esplora endpoint.
pub const MUTINYNET_ESPLORA_URL: &str = "https://mutinynet.com/api";

/// Seconds an esplora request may take before it fails; without one a stalled
/// endpoint holds the publish lock for as long as it likes.
const ESPLORA_TIMEOUT_SECS: u64 = 30;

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
    /// range lies within the retained blocks.
    Since(u64),
    /// Rescan the whole chain. Instant on a fresh regtest, expensive on a
    /// synced Mutinynet node, and **fails on pruned nodes**.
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
        }
    }

    /// The bitcoin network of this backend (address encoding etc.).
    pub fn network(&self) -> Network {
        match self {
            Self::MutinynetEsplora(_) | Self::MutinynetRpc(_) => Network::Signet,
            Self::Regtest(_) => Network::Regtest,
        }
    }

    /// Current chain tip height.
    pub async fn tip_height(&self) -> Result<u32, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.get_height().await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
                let node = rpc.node().await?;
                blocking(move || Ok(node.get_block_count()? as u32)).await
            }
        }
    }

    /// Outputs of `address` as `(outpoint, sats, confirmed)`, mempool-aware:
    /// outputs spent by a pending tx are excluded and unconfirmed outputs are
    /// included, marked so the caller can tell its own change from a payment
    /// a stranger sent to the address. `descriptor` is the address's
    /// `tr(...)` descriptor, used by RPC backends to set up their watch-only
    /// wallet.
    pub async fn spendable_utxos(
        &self,
        address: &Address,
        descriptor: &str,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => esplora.spendable_utxos(address).await,
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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
                let in_mempool = esplora
                    .client
                    .get_mempool_address_txs(address)
                    .await?
                    .iter()
                    .any(|tx| tx.txid == txid);
                if in_mempool {
                    return Ok(true);
                }
                // The page above is capped at 50 transactions, which anyone
                // can fill by paying the address: absence from it does not
                // establish that our transaction is not pending.
                esplora_ingested(&esplora.client, txid).await
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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

    /// Those of `outpoints` that a transaction on the chain or in the mempool
    /// already spends, asked output by output. This is the check on what
    /// [`spendable_utxos`](Self::spendable_utxos) listed: esplora filters its
    /// listing through an address-mempool page capped at 50 transactions,
    /// which anyone can fill by paying the address, so on an instance whose
    /// UTXO endpoint is not mempool-aware a listed output may be one a pending
    /// transaction of ours spends. The per-output answer has no such cap. An
    /// RPC backend is asked the node's own UTXO set and mempool, which also
    /// reports an output it does not have at all, where the watch-only
    /// wallet's listing could be behind.
    pub async fn spent_among(&self, outpoints: &[OutPoint]) -> Result<Vec<OutPoint>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => {
                let mut spent = Vec::new();
                for outpoint in outpoints {
                    let status = esplora
                        .client
                        .get_output_status(&outpoint.txid, u64::from(outpoint.vout))
                        .await?;
                    if status.is_some_and(|status| status.spent) {
                        spent.push(*outpoint);
                    }
                }
                Ok(spent)
            }
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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
        match (self, mempool) {
            (Self::MutinynetEsplora(esplora), Some(pool)) => Ok(esplora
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
                .collect()),
            _ => self.spendable_utxos(address, descriptor).await,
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
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
                let node = rpc.node().await?;
                blocking(move || Ok(node.get_block_hash(height as u64)?)).await
            }
        }
    }

    /// Hash of the parent of the block with `hash`.
    pub async fn prev_block_hash(&self, hash: &BlockHash) -> Result<BlockHash, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora
                .client
                .get_header_by_hash(hash)
                .await?
                .prev_blockhash),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
                let node = rpc.node().await?;
                let hash = *hash;
                blocking(move || Ok(node.get_block_header(&hash)?.prev_blockhash)).await
            }
        }
    }

    /// Txids of the block with `hash`.
    pub async fn block_txids(&self, hash: &BlockHash) -> Result<Vec<Txid>, DaError> {
        match self {
            Self::MutinynetEsplora(esplora) => Ok(esplora.client.get_block_txids(hash).await?),
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
                let node = rpc.node().await?;
                let hash = *hash;
                blocking(move || Ok(node.get_block_info(&hash)?.tx)).await
            }
        }
    }

    /// Fetch a transaction. `block_hash` (when known) lets RPC backends
    /// answer without `txindex=1`.
    pub async fn transaction(
        &self,
        txid: Txid,
        block_hash: Option<&BlockHash>,
    ) -> Result<Option<Transaction>, DaError> {
        let tx = match self {
            Self::MutinynetEsplora(esplora) => esplora.client.get_tx(&txid).await?,
            Self::MutinynetRpc(rpc) | Self::Regtest(rpc) => {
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

impl EsploraBackend {
    /// Esplora's UTXO endpoint is not reliably mempool-aware on every
    /// instance: it can still list outputs that an unconfirmed tx already
    /// spends. Spending one would double-spend our own in-flight publication
    /// and get rejected as an equal-fee RBF replacement. So drop any outpoint
    /// consumed by a pending tx on this address; unconfirmed outputs are kept
    /// and marked. The address-mempool page holds at most 50 transactions, so
    /// this filter can miss a spend: a publication checks the outputs it
    /// picked with [`BitcoinNetwork::spent_among`] before it signs.
    async fn spendable_utxos(
        &self,
        address: &Address,
    ) -> Result<Vec<(OutPoint, u64, bool)>, DaError> {
        let spent_in_mempool: HashSet<OutPoint> = self
            .client
            .get_mempool_address_txs(address)
            .await?
            .into_iter()
            .flat_map(|tx| {
                tx.vin
                    .into_iter()
                    .map(|vin| OutPoint::new(vin.txid, vin.vout))
            })
            .collect();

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
            .filter(|(outpoint, _, _)| !spent_in_mempool.contains(outpoint))
            .collect())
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

    /// The node-level client, built on first use.
    async fn node(&self) -> Result<Arc<Client>, DaError> {
        let config = self.config.clone();
        self.node
            .get_or_try_init(|| async move {
                blocking(move || Ok(Arc::new(Client::new(&config.url, config.auth.clone())?))).await
            })
            .await
            .cloned()
    }

    /// The wallet-scoped client; runs the watch-only wallet setup on first
    /// use (load/create wallet, import the publisher descriptor).
    async fn wallet(&self, descriptor: &str, address: &Address) -> Result<Arc<Client>, DaError> {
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

/// Load (or create) the watch-only wallet and make sure the publisher's
/// descriptor is imported. Runs on the blocking pool; with a rescan
/// configured the import blocks until bitcoind finishes rescanning.
fn setup_watch_wallet(
    config: &RpcConfig,
    descriptor: &str,
    address: &Address,
) -> Result<Client, DaError> {
    let node = Client::new(&config.url, config.auth.clone())?;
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
    let wallet = Client::new(&wallet_url, config.auth.clone())?;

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

/// Whether esplora has `txid` on the chain or in the mempool, asked by txid
/// and not through an address page. An unknown transaction is absent; other
/// HTTP failures are errors.
///
/// Neither the status nor the transaction itself settles an unconfirmed one.
/// Status reports `confirmed: false` for unknown txids too, and esplora keeps
/// returning a transaction whose block was reorganised out, whether or not it
/// went back to the mempool. What tells a pending transaction from such a
/// leftover is the output it spends: esplora names the spender of an output
/// from the chain and the mempool only, so the transaction is pending iff its
/// first input's output is spent by it.
async fn esplora_ingested(
    client: &AsyncClient<DefaultSleeper>,
    txid: Txid,
) -> Result<bool, DaError> {
    match client.get_tx_status(&txid).await {
        Ok(status) if status.confirmed => return Ok(true),
        Ok(_) => {}
        Err(esplora_client::Error::HttpResponse { status: 404, .. }) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let Some(tx) = checked(txid, client.get_tx(&txid).await?)? else {
        return Ok(false);
    };
    // A transaction without inputs cannot be in a mempool.
    let Some(spent) = tx.input.first().map(|input| input.previous_output) else {
        return Ok(false);
    };
    let spender = client
        .get_output_status(&spent.txid, u64::from(spent.vout))
        .await?;
    Ok(spender.is_some_and(|spender| spender.spent && spender.txid == Some(txid)))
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
