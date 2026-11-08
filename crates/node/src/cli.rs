//! The Glass Coins node: one process running any combination of the five
//! service roles, selected in the config (`enable = true` per section) —
//! bitcoind-style.
//!
//! ```text
//!                    ┌── publisher API  ([publisher] addr)
//! DA --scan--> ONE --┼── vRPC API       ([vrpc] addr)
//!            ledger  ├── archive API    ([archive] addr)
//!                    └── validator API  ([validator] addr)
//! courier mailbox ───── courier API    ([courier] addr)
//! ```
//!
//! Every enabled ledger role reads and commits to **one shared ledger** of the most
//! capable shape they require (`build_services` picks it): a publisher and/or
//! vRPC share a pruned non-inclusion ledger; adding the archive upgrades it to
//! a full ledger with unbounded retention (the archive needs the history MMR
//! and every SMT checkpoint). Exactly one committer (the publisher when
//! enabled, else the vRPC, else the archive) ingests each scanned block, so
//! there is a single cursor and no cross-service divergence. The validator
//! is the only role holding the root-signing key: it reads that same ledger
//! and signs the roots it has had.
//!
//! Compared to one process per role this shares the DA scanner (one esplora
//! poll instead of three), the ledger state, and —
//! with `da = "memory"` — the in-process DA log itself, so the whole verified
//! payment loop works offline in a single process.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use secp256k1::SecretKey;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::archive::{self as archive_server, SharedArchive};
use glass_core::archive::Archive;

use crate::config::Config;
use crate::courier::{self, CourierLimits, CourierStore};
use crate::da::memory::MemoryDa;
use crate::da::{NullifierDa, NullifierScanner, ScannedBlock};
use crate::explorer;
use crate::publications::{PublicationIndex, PublishedBlock};
use crate::publisher::MAX_BUNDLE_SIGILS;
use crate::publisher::server as publisher_server;
use crate::publisher::{Publisher, PublisherConfig, server::SharedPublisher};
use crate::validator::{self as validator_server, Attestations, ValidatorLedger};
use crate::vrpc as vrpc_server;
use glass_core::claim::sigil::PublisherKey;
use glass_core::ledger::sigil_log::SigilRecord;
use glass_core::ledger::{
    Archival, Cursor, Ledger, LedgerConfig, Pruned, SCAN_TRAIL_LEN, SharedLedger, SigilStore,
    StateRoot, share,
};
use glass_core::parameters::Consensus;
use glass_core::parameters::Sequencing;
use glass_core::resource::id::PublicKey;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{FullVrpc, Vrpc, VrpcConfig};

#[derive(Args, Debug)]
pub struct NodeArgs {
    /// The shared `glass_coins.toml` config file (see the `config` module).
    /// Services are enabled per section (`enable = true`); CLI flags below
    /// override the shared top-level settings.
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// DA backend: `memory` (offline, default) or `mutinynet`.
    #[arg(long)]
    da: Option<String>,
    /// Consensus uniqueness window `B`, in nullifier-bearing blocks
    /// [default: `B` = 10000]; at least the maximum anchor age `A`. A
    /// protocol parameter — identical on every node.
    #[arg(long)]
    uniqueness_window: Option<u32>,
    /// Consensus maximum anchor age `A`, in nullifier-bearing blocks
    /// [default: `A` = 100]; at most `B`. A protocol parameter — identical on
    /// every node.
    #[arg(long)]
    max_anchor_age: Option<u32>,
    /// Funded secret key (hex) — required for `--da mutinynet`.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex); empty disables it.
    #[arg(long)]
    marker: Option<String>,
    /// The root-signing key (hex) of the validator service; unset uses the
    /// fixed demo key.
    #[arg(long)]
    validator_secret: Option<String>,
    /// Sequencing mode: `l1` (default) or `validator`. A protocol parameter
    /// — identical on every node.
    #[arg(long)]
    sequencing: Option<String>,
}

/// Everything resolved from CLI + config + defaults.
struct Settings {
    da: String,
    /// The consensus every service runs, persisted with the ledger.
    consensus: Consensus,
    /// The one publisher whose bundles the ledger accepts.
    publisher_key: PublicKey,
    /// Under validator sequencing, the validator whose signed roots carried
    /// blocks must reproduce.
    validator_pubkey: Option<secp256k1::XOnlyPublicKey>,
    secret: Option<String>,
    /// The DA txid marker (hex), persisted with the ledger.
    marker: &'static str,
    publisher: Option<PublisherSettings>,
    vrpc: Option<VrpcSettings>,
    archive: Option<ArchiveSettings>,
    courier: Option<CourierSettings>,
    validator: Option<ValidatorSettings>,
    /// A validator elsewhere whose signatures the proof services relay, when
    /// this node does not run one.
    validator_url: Option<String>,
    /// The explorer API's address, when it runs.
    explorer: Option<String>,
}

struct PublisherSettings {
    addr: String,
    bundle: usize,
    interval: u64,
    data_dir: Option<std::path::PathBuf>,
    /// The identity this publisher signs its DA bundles with.
    key: PublisherKey,
    /// Under validator sequencing, the co-located validator's key, which
    /// signs receipts and blocks, and the minimum time between blocks.
    sequencing: Option<(ValidatorKey, Duration)>,
}

struct VrpcSettings {
    addr: String,
    /// Retention `B'`: how many recent nullifier-bearing blocks the vRPC keeps
    /// in full, which bounds how far back it can serve proofs.
    retention: u32,
    data_dir: Option<std::path::PathBuf>,
}

struct ArchiveSettings {
    addr: String,
    data_dir: Option<std::path::PathBuf>,
    persist_snapshots: bool,
}

struct ValidatorSettings {
    addr: String,
    /// The key this validator signs roots with.
    key: ValidatorKey,
}

struct CourierSettings {
    addr: String,
    data_dir: PathBuf,
    limits: CourierLimits,
}

pub async fn run(opts: NodeArgs) -> anyhow::Result<()> {
    // Precedence: CLI flag > config file > built-in default.
    let file = Config::load(opts.config.as_deref())?;

    let validator_secret = opts.validator_secret.or(file.validator.secret);
    if validator_secret.is_some() && !file.validator.enable.unwrap_or(false) {
        anyhow::bail!(
            "a validator secret is set but the validator is not enabled — set `enable = true` \
             in the [validator] section, or remove the secret"
        );
    }
    let validator_secret = match validator_secret {
        Some(hex) => {
            SecretKey::from_str(&hex).context("parsing [validator] secret as a hex key")?
        }
        None => {
            if file.validator.enable.unwrap_or(false) {
                eprintln!(
                    "warning: [validator] secret is not set, so the validator signs roots with \
                     the public demo key; anyone with the repository can sign roots that wallets \
                     pinning this validator accept. Set [validator] secret to a private key."
                );
            }
            SecretKey::from_slice(&[0x11; 32]).expect("fixed demo key is valid")
        }
    };
    if file.validator.url.is_some() && file.validator.enable.unwrap_or(false) {
        anyhow::bail!(
            "[validator] url names a validator elsewhere, but this node runs the validator \
             itself and signs its proofs' roots in-process — remove one of the two"
        );
    }

    // The publisher's protocol identity: what it signs bundles with, and what
    // ingest attributes accepted sigils to. Separate from both the DA funding
    // key (`secret`) and the root-signing `[validator] secret`.
    let publisher_secret = match file.publisher.secret.clone() {
        Some(hex) => {
            SecretKey::from_str(&hex).context("parsing [publisher] secret as a hex key")?
        }
        None => {
            if file.publisher.enable.unwrap_or(false) {
                eprintln!(
                    "warning: [publisher] secret is not set, so the publisher signs with the \
                     public demo key; anyone with the repository can sign bundles this node \
                     accepts, so the pinned publisher is not permissioned. Set [publisher] \
                     secret to a private key."
                );
            }
            SecretKey::from_slice(&[0x22; 32]).expect("fixed demo key is valid")
        }
    };
    // Every node role pins the publisher: a node that does not publish names
    // it by `[publisher] pubkey`; one that does derives it from its secret.
    let publisher_key = PublisherKey::new(publisher_secret).public();
    let publisher_key = match file.publisher.pubkey.as_deref() {
        Some(hex) => {
            let pinned = secp256k1::XOnlyPublicKey::from_str(hex)
                .map(PublicKey)
                .context("parsing [publisher] pubkey as an x-only key")?;
            if file.publisher.enable.unwrap_or(false) && pinned != publisher_key {
                anyhow::bail!("[publisher] pubkey does not match [publisher] secret");
            }
            pinned
        }
        None if file.publisher.enable.unwrap_or(false) => publisher_key,
        None => anyhow::bail!(
            "[publisher] pubkey is required on a node that does not publish: it names the one \
             publisher whose bundles the ledger accepts"
        ),
    };
    let bundle = file.publisher.bundle.unwrap_or(MAX_BUNDLE_SIGILS);
    if bundle == 0 || bundle > MAX_BUNDLE_SIGILS {
        anyhow::bail!(
            "[publisher] bundle must be between 1 and {MAX_BUNDLE_SIGILS}: a larger bundle may \
             not fit one DA payload"
        );
    }

    let courier = if file.courier.enable.unwrap_or(false) {
        let Some(data_dir) = file.courier.data_dir else {
            anyhow::bail!("[courier] data_dir is required");
        };
        let defaults = CourierLimits::default();
        Some(CourierSettings {
            addr: file.courier.addr.unwrap_or_else(|| "127.0.0.1:8110".into()),
            data_dir,
            limits: CourierLimits {
                mailbox_cap: file.courier.mailbox_cap.unwrap_or(defaults.mailbox_cap),
                store_cap_bytes: file
                    .courier
                    .store_cap_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
                    .unwrap_or(defaults.store_cap_bytes),
                ttl_secs: file
                    .courier
                    .ttl_hours
                    .map(|hours| hours.saturating_mul(3600))
                    .unwrap_or(defaults.ttl_secs),
                backup_cap_bytes: file
                    .courier
                    .backup_cap_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
                    .unwrap_or(defaults.backup_cap_bytes),
                backup_ttl_secs: file
                    .courier
                    .backup_ttl_days
                    .map(|days| days.saturating_mul(24 * 3600))
                    .unwrap_or(defaults.backup_ttl_secs),
            },
        })
    } else {
        None
    };

    let uniqueness_window = opts
        .uniqueness_window
        .or(file.uniqueness_window)
        .unwrap_or(glass_core::parameters::UNIQUENESS_WINDOW);
    let max_anchor_age = opts
        .max_anchor_age
        .or(file.max_anchor_age)
        .unwrap_or(glass_core::parameters::MAX_ANCHOR_AGE);
    let sequencing: Sequencing = match opts.sequencing.or(file.sequencing) {
        Some(name) => name.parse().map_err(|e: String| anyhow::anyhow!(e))?,
        None => Sequencing::L1,
    };
    let consensus = Consensus::new(max_anchor_age, uniqueness_window).with_sequencing(sequencing);
    consensus.check_bounds()?;
    let validator_enabled = file.validator.enable.unwrap_or(false);
    let validator_pubkey = match sequencing {
        Sequencing::L1 => None,
        Sequencing::Validator => {
            if file.publisher.enable.unwrap_or(false) && !validator_enabled {
                anyhow::bail!(
                    "under validator sequencing the validator orders the sigils the publisher \
                     admits and signs their receipts, so a node that publishes must also run the \
                     validator — set `enable = true` in the [validator] section"
                );
            }
            Some(if validator_enabled {
                ValidatorKey::new(validator_secret).public()
            } else {
                let hex = file.validator.pubkey.as_deref().context(
                    "[validator] pubkey is required under validator sequencing on a node that \
                     does not run the validator: carried blocks count only if it signed them",
                )?;
                secp256k1::XOnlyPublicKey::from_str(hex)
                    .context("parsing [validator] pubkey as an x-only key")?
            })
        }
    };
    let block_time = Duration::from_millis(file.validator.block_time_ms.unwrap_or(2000).max(1));

    let settings = Settings {
        da: opts.da.or(file.da).unwrap_or_else(|| "memory".into()),
        consensus,
        publisher_key,
        validator_pubkey,
        secret: opts.secret.or(file.secret),
        marker: opts.marker.or(file.marker).unwrap_or_default().leak(),
        publisher: file
            .publisher
            .enable
            .unwrap_or(false)
            .then(|| PublisherSettings {
                addr: file
                    .publisher
                    .addr
                    .unwrap_or_else(|| "127.0.0.1:8080".into()),
                bundle,
                interval: file.publisher.interval.unwrap_or(2),
                data_dir: file.publisher.data_dir,
                key: PublisherKey::new(publisher_secret),
                sequencing: (sequencing == Sequencing::Validator)
                    .then(|| (ValidatorKey::new(validator_secret), block_time)),
            }),
        vrpc: file.vrpc.enable.unwrap_or(false).then(|| VrpcSettings {
            addr: file.vrpc.addr.unwrap_or_else(|| "127.0.0.1:8090".into()),
            retention: file
                .vrpc
                .retention
                .unwrap_or(uniqueness_window.saturating_mul(2)),
            data_dir: file.vrpc.data_dir,
        }),
        archive: file
            .archive
            .enable
            .unwrap_or(false)
            .then(|| ArchiveSettings {
                addr: file.archive.addr.unwrap_or_else(|| "127.0.0.1:8100".into()),
                data_dir: file.archive.data_dir,
                persist_snapshots: file.archive.persist_snapshots.unwrap_or(true),
            }),
        validator: file
            .validator
            .enable
            .unwrap_or(false)
            .then(|| ValidatorSettings {
                addr: file
                    .validator
                    .addr
                    .unwrap_or_else(|| "127.0.0.1:8120".into()),
                key: ValidatorKey::new(validator_secret),
            }),
        validator_url: file.validator.url,
        courier,
        explorer: file.explorer.enable.unwrap_or(false).then(|| {
            file.explorer
                .addr
                .unwrap_or_else(|| "127.0.0.1:8130".into())
        }),
    };
    if let Some(vrpc) = &settings.vrpc {
        check_retention(vrpc.retention, uniqueness_window)?;
    }

    if settings.publisher.is_none() && settings.vrpc.is_none() && settings.archive.is_none() {
        if settings.explorer.is_some() {
            anyhow::bail!(
                "[explorer] serves the publications a ledger in this node indexed — enable \
                 [publisher], [vrpc], or [archive] with it"
            );
        }
        if settings.validator.is_some() {
            anyhow::bail!(
                "[validator] signs only roots a ledger in this node has had — enable [publisher], \
                 [vrpc], or [archive] with it"
            );
        }
        if settings.courier.is_some() {
            return run_courier_only(settings).await;
        }
        anyhow::bail!(
            "no services enabled — set `enable = true` in the [publisher], [vrpc], [courier], and/or \
             [archive] section of the config"
        );
    }
    if let Some(validator) = &settings.validator {
        println!(
            "node validator pubkey: {} (clients pin roots to this)",
            hex::encode(validator.key.public().serialize())
        );
    }

    match settings.da.clone().as_str() {
        "memory" => run_memory(settings).await,
        "mutinynet" => run_mutinynet(settings).await,
        other => anyhow::bail!("unknown da `{other}`, expected `memory` or `mutinynet`"),
    }
}

/// The publisher handle, over whichever shared ledger shape the node runs.
enum PubHandle<D: NullifierDa> {
    Pruned(SharedPublisher<D, Pruned>),
    Full(SharedPublisher<D, Archival>),
}

impl<D: NullifierDa> Clone for PubHandle<D> {
    fn clone(&self) -> Self {
        match self {
            Self::Pruned(p) => Self::Pruned(p.clone()),
            Self::Full(p) => Self::Full(p.clone()),
        }
    }
}

/// The vRPC handle: over the shared pruned ledger, or the shared full one.
#[derive(Clone)]
enum WindowHandle {
    Pruned(Arc<Mutex<Vrpc>>),
    Full(Arc<Mutex<FullVrpc>>),
}

/// The archive handle: its own inclusion-only ledger (archive-only node), or
/// the shared full ledger served through the internal `FullVrpc`.
#[derive(Clone)]
enum HistoryHandle {
    Own(SharedArchive),
    Shared(Arc<Mutex<FullVrpc>>),
}

/// Exactly one service commits scanned blocks into the node's ledger; every
/// other enabled service reads the same instance. The publisher is preferred
/// (its commit also prunes the publication queue).
enum Committer<D: NullifierDa> {
    PublisherPruned(SharedPublisher<D, Pruned>),
    PublisherFull(SharedPublisher<D, Archival>),
    VrpcPruned(Arc<Mutex<Vrpc>>),
    VrpcFull(Arc<Mutex<FullVrpc>>),
    Archive(SharedArchive),
}

impl<D: NullifierDa> Clone for Committer<D> {
    fn clone(&self) -> Self {
        match self {
            Self::PublisherPruned(p) => Self::PublisherPruned(p.clone()),
            Self::PublisherFull(p) => Self::PublisherFull(p.clone()),
            Self::VrpcPruned(v) => Self::VrpcPruned(v.clone()),
            Self::VrpcFull(v) => Self::VrpcFull(v.clone()),
            Self::Archive(a) => Self::Archive(a.clone()),
        }
    }
}

/// What the scan loop reads and moves on a ledger of either shape: its scan
/// trail, and where it accepted a sigil.
trait ScanTrail {
    fn trail(&self) -> Vec<Cursor>;
    fn rewind_trail(&mut self, height: u32) -> std::io::Result<()>;
    fn start_trail(&mut self, start: &[Cursor]) -> std::io::Result<()>;
    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot>;
}

impl<I: SigilStore> ScanTrail for Ledger<I> {
    fn trail(&self) -> Vec<Cursor> {
        Ledger::trail(self).iter().copied().collect()
    }

    fn rewind_trail(&mut self, height: u32) -> std::io::Result<()> {
        Ledger::rewind_trail(self, height)
    }

    fn start_trail(&mut self, start: &[Cursor]) -> std::io::Result<()> {
        Ledger::start_trail(self, start)
    }

    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot> {
        Ledger::accepted_root(self, record)
    }
}

impl<D: NullifierDa> Committer<D> {
    async fn cursor(&self) -> Option<Cursor> {
        match self {
            Self::PublisherPruned(p) => p.lock().await.cursor(),
            Self::PublisherFull(p) => p.lock().await.cursor(),
            Self::VrpcPruned(v) => v.lock().await.cursor(),
            Self::VrpcFull(v) => v.lock().await.cursor(),
            Self::Archive(a) => a.lock().await.cursor(),
        }
    }

    /// Run `f` on the shared ledger's scan trail.
    async fn with_trail<R>(&self, f: impl FnOnce(&mut dyn ScanTrail) -> R) -> R {
        match self {
            Self::PublisherPruned(p) => f(&mut *p.lock().await.validator().lock().unwrap()),
            Self::PublisherFull(p) => f(&mut *p.lock().await.validator().lock().unwrap()),
            Self::VrpcPruned(v) => f(&mut *v.lock().await.ledger().lock().unwrap()),
            Self::VrpcFull(v) => f(&mut *v.lock().await.ledger().lock().unwrap()),
            Self::Archive(a) => f(a.lock().await.ledger_mut()),
        }
    }

    async fn commit(
        &self,
        height: u32,
        block_hash: [u8; 32],
        payloads: &[Vec<u8>],
    ) -> std::io::Result<glass_core::ledger::BlockOutcome> {
        match self {
            Self::PublisherPruned(p) => {
                p.lock()
                    .await
                    .commit_block(height, block_hash, payloads.iter())
            }
            Self::PublisherFull(p) => {
                p.lock()
                    .await
                    .commit_block(height, block_hash, payloads.iter())
            }
            Self::VrpcPruned(v) => v
                .lock()
                .await
                .commit_block(height, block_hash, payloads.iter()),
            Self::VrpcFull(v) => v
                .lock()
                .await
                .commit_block(height, block_hash, payloads.iter()),
            Self::Archive(a) => a
                .lock()
                .await
                .commit_block(height, block_hash, payloads.iter()),
        }
    }
}

/// The running (shared) service handles: one ledger, several views, one
/// committer.
struct Services<D: NullifierDa> {
    publisher: Option<PubHandle<D>>,
    vrpc: Option<WindowHandle>,
    archive: Option<HistoryHandle>,
    /// The ledger the validator attests from, when that role is enabled.
    validator: Option<ValidatorLedger>,
    committer: Committer<D>,
    /// Where each committed block's publications sit on the DA layer.
    index: PublicationIndex,
    /// Enabled service names, for the block log.
    label: String,
}

impl<D: NullifierDa> Clone for Services<D> {
    fn clone(&self) -> Self {
        Self {
            publisher: self.publisher.clone(),
            vrpc: self.vrpc.clone(),
            archive: self.archive.clone(),
            validator: self.validator.clone(),
            committer: self.committer.clone(),
            index: self.index.clone(),
            label: self.label.clone(),
        }
    }
}

/// Build the enabled services over ONE shared ledger of the most capable
/// shape they require: `Archival` when the archive runs (it needs the sigil
/// records behind the history leaves), `Pruned` otherwise. An archive-only
/// node runs a standalone [`Archive`] (itself an `Archival` ledger with
/// unbounded retention). Persistent state goes to the first configured
/// `data_dir` (`[archive]` > `[vrpc]` > `[publisher]`).
// Later (maintainer): one node-level shared data dir for all services, so an
// enabled-later role can reuse existing state and resync only what it lacks.
/// Require the vRPC's retention `B'` to cover the uniqueness window `B`. A
/// ledger expires each block from the window by reading it back from the
/// retained blocks, so it never keeps fewer than `B`; a smaller configured
/// `B'` would only be raised to `B` behind the operator's back.
fn check_retention(retention: u32, uniqueness_window: u32) -> anyhow::Result<()> {
    if retention < uniqueness_window {
        anyhow::bail!(
            "[vrpc] retention {retention} is below the uniqueness window {uniqueness_window}: a \
             node keeps at least the window's blocks, so retention must be >= uniqueness_window"
        );
    }
    Ok(())
}

fn build_services<D: NullifierDa>(settings: &Settings, da: D) -> anyhow::Result<Services<D>> {
    let attests = settings.validator.is_some();
    let (p_cfg, v_cfg, a_cfg) = (
        settings.publisher.as_ref(),
        settings.vrpc.as_ref(),
        settings.archive.as_ref(),
    );
    let label = [
        p_cfg.map(|_| "publisher"),
        v_cfg.map(|_| "vrpc"),
        a_cfg.map(|_| "archive"),
        attests.then_some("validator"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("+");

    // Archive-only: a standalone Archive (full history, unbounded retention),
    // serving history without a live uniqueness window to publish/attest.
    if p_cfg.is_none() && v_cfg.is_none() {
        let a = a_cfg.expect("at least one service is enabled");
        let archive = match &a.data_dir {
            Some(dir) => resume(
                Archive::open(archive_config(settings, a), dir.clone()),
                "opening archive state",
            )?,
            None => Archive::with_config(archive_config(settings, a)),
        };
        let archive = Arc::new(Mutex::new(archive));
        println!("services [{label}] use one standalone archive ledger");
        return Ok(Services {
            publisher: None,
            vrpc: None,
            archive: Some(HistoryHandle::Own(archive.clone())),
            validator: attests.then(|| ValidatorLedger::Archive(archive.clone())),
            committer: Committer::Archive(archive),
            index: open_index(a.data_dir.as_deref())?,
            label,
        });
    }

    // Every other combination: ONE shared ledger. The vRPC's advertised
    // retention `B'` sets the deque size, EXCEPT when the archive is also on —
    // then the shared ledger retains everything (the archive "stores
    // everything"), and the vRPC served from it can prove over any gap too.
    let vrpc_config = VrpcConfig {
        uniqueness_window: settings.consensus.uniqueness_window,
        max_anchor_age: settings.consensus.max_anchor_age,
        retention: v_cfg.map_or(settings.consensus.uniqueness_window, |v| v.retention),
    };
    let ledger_config = match a_cfg {
        Some(a) => archive_config(settings, a),
        None => LedgerConfig {
            consensus: settings.consensus,
            marker: settings.marker,
            publisher: Some(settings.publisher_key),
            validator: settings.validator_pubkey,
            ..Vrpc::ledger_config(vrpc_config)
        },
    };
    let data_dir = a_cfg
        .and_then(|a| a.data_dir.clone())
        .or_else(|| v_cfg.and_then(|v| v.data_dir.clone()))
        .or_else(|| p_cfg.and_then(|p| p.data_dir.clone()));
    let index = open_index(data_dir.as_deref())?;
    let publisher_config = |p: &PublisherSettings| PublisherConfig {
        max_bundle_size: p.bundle,
        uniqueness_window: settings.consensus.uniqueness_window,
        max_anchor_age: settings.consensus.max_anchor_age,
    };
    println!(
        "services [{label}] share one {} ledger under consensus {} (retention {})",
        if a_cfg.is_some() { "full" } else { "pruned" },
        settings.consensus,
        if a_cfg.is_some() {
            "unbounded".to_string()
        } else {
            format!("B'={}", vrpc_config.retention)
        },
    );

    if a_cfg.is_some() {
        // The archive needs the MMR + all history: the shared ledger is
        // Archival with unbounded retention.
        let ledger: SharedLedger<Archival> = share(match &data_dir {
            Some(dir) => resume(
                Ledger::open(ledger_config, dir.clone()),
                "opening shared ledger state",
            )?,
            None => Ledger::new(ledger_config),
        });
        let service = Arc::new(Mutex::new(FullVrpc::with_ledger(
            vrpc_config,
            ledger.clone(),
        )));
        let publisher = p_cfg
            .map(|p| open_publisher(da, publisher_config(p), p, ledger.clone(), &data_dir))
            .transpose()?;
        let committer = match &publisher {
            Some(p) => Committer::PublisherFull(p.clone()),
            None => Committer::VrpcFull(service.clone()),
        };
        Ok(Services {
            publisher: publisher.map(PubHandle::Full),
            vrpc: v_cfg.map(|_| WindowHandle::Full(service.clone())),
            archive: Some(HistoryHandle::Shared(service)),
            validator: attests.then(|| ValidatorLedger::Full(ledger)),
            committer,
            index,
            label,
        })
    } else {
        // No archive: the pruned non-inclusion shape carries everything.
        let ledger: SharedLedger<Pruned> = share(match &data_dir {
            Some(dir) => resume(
                Ledger::open(ledger_config, dir.clone()),
                "opening shared ledger state",
            )?,
            None => Ledger::new(ledger_config),
        });
        let service = Arc::new(Mutex::new(Vrpc::with_ledger(vrpc_config, ledger.clone())));
        let publisher = p_cfg
            .map(|p| open_publisher(da, publisher_config(p), p, ledger.clone(), &data_dir))
            .transpose()?;
        let committer = match &publisher {
            Some(p) => Committer::PublisherPruned(p.clone()),
            None => Committer::VrpcPruned(service.clone()),
        };
        Ok(Services {
            publisher: publisher.map(PubHandle::Pruned),
            vrpc: v_cfg.map(|_| WindowHandle::Pruned(service)),
            archive: None,
            validator: attests.then(|| ValidatorLedger::Pruned(ledger)),
            committer,
            index,
            label,
        })
    }
}

/// The publisher over the node's shared ledger, keeping its queue and
/// publication log in the node's data directory when there is one.
fn open_publisher<D: NullifierDa, S: SigilStore>(
    da: D,
    config: PublisherConfig,
    settings: &PublisherSettings,
    ledger: SharedLedger<S>,
    data_dir: &Option<PathBuf>,
) -> anyhow::Result<SharedPublisher<D, S>> {
    let mut publisher = Publisher::with_ledger(da, config, settings.key.clone(), ledger);
    if let Some((key, _)) = &settings.sequencing {
        publisher = publisher.sequencing_with(key.clone());
    }
    if let Some(dir) = data_dir {
        publisher
            .persist(dir)
            .context("opening the publisher's queue and publication log")?;
    }
    Ok(Arc::new(Mutex::new(publisher)))
}

/// The ledger an archive runs: all history retained, the node's publisher
/// pinned.
fn archive_config(settings: &Settings, archive: &ArchiveSettings) -> LedgerConfig {
    LedgerConfig {
        persist_snapshots: archive.persist_snapshots,
        consensus: settings.consensus,
        marker: settings.marker,
        publisher: Some(settings.publisher_key),
        validator: settings.validator_pubkey,
        ..LedgerConfig::unbounded_retention(settings.consensus.uniqueness_window)
    }
}

/// The publication index persisted under `dir`, or an in-memory one.
fn open_index(dir: Option<&std::path::Path>) -> anyhow::Result<PublicationIndex> {
    Ok(match dir {
        Some(dir) => PublicationIndex::open(dir).context("opening the publication index")?,
        None => PublicationIndex::default(),
    })
}

/// How long the scan loop waits, when no new block is mined, before looking
/// again — after checking that the block it scanned last is still on the best
/// chain, which notices a reorganisation onto a chain no longer than the old
/// one.
const SCAN_POLL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};

/// On a ledger that has scanned nothing yet, record the DA tip as where
/// scanning starts, before any service answers: a restart then resumes after
/// it, never at whatever the tip is by then, so a bundle that landed in
/// between is still scanned. The trail starts with the tip's last
/// `SCAN_TRAIL_LEN` blocks, not the tip alone, so a reorganisation of the
/// first blocks scanned still has a fork point.
async fn start_scan<D: NullifierDa>(services: &Services<D>, da: &D) -> anyhow::Result<()> {
    if services.committer.cursor().await.is_some() {
        return Ok(());
    }
    let tip = da
        .tip_height()
        .await
        .map_err(|e| anyhow::anyhow!("reading the DA tip: {e:?}"))?;
    let Some(height) = tip else {
        return Ok(());
    };
    let mut start = Vec::new();
    for height in height.saturating_sub(SCAN_TRAIL_LEN as u32 - 1)..=height {
        let block_hash = da
            .block_hash(height)
            .await
            .map_err(|e| anyhow::anyhow!("reading the hash of DA block {height}: {e:?}"))?
            .with_context(|| format!("DA block {height} vanished while starting"))?;
        start.push(Cursor { height, block_hash });
    }
    services
        .committer
        .with_trail(|trail| trail.start_trail(&start))
        .await
        .context("recording where scanning starts")
}

/// Scan the DA chain into the node's ledger, block by block, from after the
/// last block scanned. A block whose parent is not the block scanned before
/// it — or, while waiting, a last-scanned block no longer on the best chain —
/// is a reorganisation: the scanner finds the newest trail entry still on the
/// chain and rescans from there. The ledger itself is never rolled back;
/// blocks scanned again only re-present bundles it already holds.
///
/// Returns only when no block of the trail is on the chain any more: a
/// reorganisation deeper than the trail, which cannot be resumed.
async fn scan<D: NullifierDa>(services: Services<D>, da: D) -> anyhow::Error {
    let mut scanner = da.scanner(
        services
            .committer
            .cursor()
            .await
            .map_or(0, |last| last.height + 1),
    );
    loop {
        let last = services.committer.cursor().await;
        let block = match scanner.try_next_block().await {
            Ok(block) => block,
            Err(e) => {
                eprintln!("scan error (retrying): {e:?}");
                tokio::time::sleep(SCAN_POLL).await;
                continue;
            }
        };
        let on_chain = match (&block, last) {
            (_, None) => true,
            (Some(block), Some(last)) => block.prev_hash() == last.block_hash,
            (None, Some(last)) => match da.block_hash(last.height).await {
                Ok(hash) => hash == Some(last.block_hash),
                Err(e) => {
                    eprintln!("scan error (retrying): {e:?}");
                    tokio::time::sleep(SCAN_POLL).await;
                    continue;
                }
            },
        };
        if !on_chain {
            let fork = match fork_point(&services, &da).await {
                Ok(Some(fork)) => fork,
                Ok(None) => {
                    // Only a backend that can lag is behind the trail and
                    // catching up; any other is on a different chain.
                    if D::MAY_LAG {
                        match behind_trail(&services, &da).await {
                            Ok(true) => {
                                eprintln!(
                                    "scan error (retrying): the DA backend is behind the scan \
                                     trail"
                                );
                                tokio::time::sleep(SCAN_POLL).await;
                                continue;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                eprintln!("scan error (retrying): {e:?}");
                                tokio::time::sleep(SCAN_POLL).await;
                                continue;
                            }
                        }
                    }
                    return anyhow::anyhow!(
                        "none of the last {SCAN_TRAIL_LEN} scanned blocks is on the DA chain any \
                         more — a reorganisation deeper than the scan trail, or a different chain \
                         (e.g. a restarted in-memory DA behind a persisted data directory)"
                    );
                }
                Err(e) => {
                    eprintln!("scan error (retrying): {e:?}");
                    tokio::time::sleep(SCAN_POLL).await;
                    continue;
                }
            };
            // The publisher logs the fork before the trail forgets it, so a
            // restart in between still knows which bundles to watch.
            match &services.publisher {
                Some(PubHandle::Pruned(p)) => p.lock().await.reorganised(fork),
                Some(PubHandle::Full(p)) => p.lock().await.reorganised(fork),
                None => {}
            }
            if let Err(e) = services
                .committer
                .with_trail(|trail| trail.rewind_trail(fork))
                .await
            {
                die(e);
            }
            println!("DA reorganisation: rescanning from height {}", fork + 1);
            scanner = da.scanner(fork + 1);
            continue;
        }
        let Some(block) = block else {
            tokio::time::sleep(SCAN_POLL).await;
            continue;
        };
        let (height, block_hash) = (block.height(), block.hash());
        let publications = block.publications();
        let payloads: Vec<Vec<u8>> = publications.iter().map(|(_, data)| data.clone()).collect();
        commit_all(&services, height, block_hash, &payloads).await;
        // The bundles of the ledger's own in this block, under the root their
        // sigils were accepted at: this block's for what it accepted, an older
        // one for what a reorganisation re-landed here, which the index
        // follows to this block.
        let indexed = services
            .committer
            .with_trail(|ledger| {
                PublishedBlock::scanned(
                    height,
                    block_hash,
                    publications
                        .iter()
                        .map(|(handle, data)| (handle.clone(), data.as_slice())),
                    |record| ledger.accepted_root(record),
                )
            })
            .await;
        for indexed in indexed {
            if let Err(e) = services.index.record(indexed) {
                die(e);
            }
        }
    }
}

/// Run [`scan`] in the background; the node stops if it gives up, with the
/// status of a data directory that cannot be resumed ([`EXIT_STALE_DATA`]).
fn spawn_scan<D>(services: Services<D>, da: D)
where
    D: NullifierDa + Send + Sync + 'static,
    D::Handle: Send + Sync,
    D::Error: Send,
    D::Scanner: Send,
    <D::Scanner as NullifierScanner>::Block: Send,
{
    tokio::spawn(async move {
        let e = scan(services, da).await;
        eprintln!("fatal: {e}");
        std::process::exit(EXIT_STALE_DATA);
    });
}

/// The newest block of the scan trail still on the DA chain; `None` if none
/// is.
async fn fork_point<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
) -> Result<Option<u32>, D::Error> {
    let trail = services.committer.with_trail(|trail| trail.trail()).await;
    for scanned in trail.iter().rev() {
        if da.block_hash(scanned.height).await? == Some(scanned.block_hash) {
            return Ok(Some(scanned.height));
        }
    }
    Ok(None)
}

/// Whether the DA chain ends below the oldest block of the scan trail: on a
/// backend that can lag ([`NullifierDa::MAY_LAG`]), one behind the node's
/// cursor (a fail-over replica, a reindex) that will catch up, not a
/// reorganisation deeper than the trail.
async fn behind_trail<D: NullifierDa>(services: &Services<D>, da: &D) -> Result<bool, D::Error> {
    let trail = services.committer.with_trail(|trail| trail.trail()).await;
    let tip = da.tip_height().await?;
    Ok(trail
        .first()
        .is_some_and(|oldest| tip.is_none_or(|tip| tip < oldest.height)))
}

/// Commit a scanned block ONCE into the shared ledger (via the committer —
/// every service sees it), taking the process down on a persistence failure.
async fn commit_all<D: NullifierDa>(
    services: &Services<D>,
    height: u32,
    block_hash: [u8; 32],
    payloads: &[Vec<u8>],
) -> glass_core::ledger::BlockOutcome {
    match services
        .committer
        .commit(height, block_hash, payloads)
        .await
    {
        Ok(o) => {
            println!(
                "block {height}: accepted {}, rejected {} ({})",
                o.accepted, o.rejected, services.label
            );
            o
        }
        Err(e) => die(e),
    }
}

/// Exit status (sysexits' `EX_DATAERR`) for a data directory this binary
/// cannot resume: an older on-disk format, a changed consensus or DA marker, a
/// switch between archival and pruned, a corrupt file, or a DA reorganisation
/// deeper than the scan trail. Every such error says the remedy is a re-sync
/// into a fresh directory, so a supervisor can act on this status without
/// parsing the message; the deploy workflow moves the directory aside and
/// starts over.
const EXIT_STALE_DATA: i32 = 65;

fn resume<T>(opened: std::io::Result<T>, what: &'static str) -> anyhow::Result<T> {
    match opened {
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            eprintln!("fatal: {what}: {e}");
            std::process::exit(EXIT_STALE_DATA);
        }
        opened => opened.context(what),
    }
}

fn die(e: std::io::Error) -> ! {
    eprintln!("fatal: commit/persist error: {e:?}");
    std::process::exit(1);
}

/// Spawn every enabled service's HTTP server into `set`; the node exits when
/// any of them stops.
fn spawn_servers<D>(
    set: &mut JoinSet<std::io::Result<()>>,
    services: &Services<D>,
    s: &Settings,
) -> std::io::Result<()>
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    if let (Some(handle), Some(cfg)) = (&services.publisher, &s.publisher) {
        let addr = cfg.addr.clone();
        println!("publisher listening on http://{addr}");
        match handle.clone() {
            PubHandle::Pruned(p) => {
                set.spawn(async move { publisher_server::serve(p, &addr).await });
            }
            PubHandle::Full(p) => {
                set.spawn(async move { publisher_server::serve(p, &addr).await });
            }
        }
    }
    // The proofs the vRPC and archive serve carry the validator's signature
    // over their root: this node's own when it runs the validator, else the
    // one at `[validator] url`, if any.
    let attestations = match (&services.validator, &s.validator) {
        (Some(ledger), Some(cfg)) => Attestations::local(cfg.key.clone(), ledger.clone()),
        _ => match &s.validator_url {
            Some(url) => {
                println!("proofs relay the signatures of the validator at {url}");
                Attestations::remote(url, s.consensus, s.marker)
            }
            None => Attestations::None,
        },
    };
    if let (Some(handle), Some(cfg)) = (&services.vrpc, &s.vrpc) {
        let addr = cfg.addr.clone();
        let index = services.index.clone();
        let attestations = attestations.clone();
        println!("vRPC listening on http://{addr}");
        match handle.clone() {
            WindowHandle::Pruned(v) => {
                set.spawn(async move { vrpc_server::serve(v, index, attestations, &addr).await });
            }
            WindowHandle::Full(v) => {
                set.spawn(async move { vrpc_server::serve(v, index, attestations, &addr).await });
            }
        }
    }
    if let (Some(handle), Some(cfg)) = (&services.archive, &s.archive) {
        let addr = cfg.addr.clone();
        let index = services.index.clone();
        println!("archive listening on http://{addr}");
        match handle.clone() {
            HistoryHandle::Own(a) => {
                set.spawn(
                    async move { archive_server::serve(a, index, attestations, &addr).await },
                );
            }
            HistoryHandle::Shared(v) => {
                set.spawn(
                    async move { archive_server::serve(v, index, attestations, &addr).await },
                );
            }
        }
    }
    if let (Some(ledger), Some(cfg)) = (&services.validator, &s.validator) {
        let (key, ledger, addr) = (cfg.key.clone(), ledger.clone(), cfg.addr.clone());
        println!("validator listening on http://{addr}");
        set.spawn(async move { validator_server::serve(key, ledger, &addr).await });
    }
    if let Some(cfg) = &s.courier {
        spawn_courier(set, cfg)?;
    }
    if let Some(addr) = &s.explorer {
        let committer = services.committer.clone();
        let scanned: explorer::Source<Option<u32>> = Arc::new(move || {
            let committer = committer.clone();
            Box::pin(async move { committer.cursor().await.map(|c| c.height) })
        });
        let pending = services
            .publisher
            .as_ref()
            .map(|handle| match handle.clone() {
                PubHandle::Pruned(p) => explorer::pending_from(p),
                PubHandle::Full(p) => explorer::pending_from(p),
            });
        let bundles = services
            .publisher
            .as_ref()
            .map(|handle| match handle.clone() {
                PubHandle::Pruned(p) => explorer::bundles_from(p),
                PubHandle::Full(p) => explorer::bundles_from(p),
            });
        // The validator's own blocks, on the node that sequences them.
        let l2 = services
            .publisher
            .as_ref()
            .filter(|_| s.consensus.sequencing == Sequencing::Validator)
            .map(|handle| match handle.clone() {
                PubHandle::Pruned(p) => explorer::l2_blocks_from(p),
                PubHandle::Full(p) => explorer::l2_blocks_from(p),
            });
        let router = explorer::router(
            services.index.clone(),
            s.marker.to_string(),
            scanned,
            pending,
            bundles,
            l2,
        );
        let addr = addr.clone();
        println!("explorer listening on http://{addr}");
        set.spawn(async move { explorer::serve(router, &addr).await });
    }
    Ok(())
}

fn spawn_courier(
    set: &mut JoinSet<std::io::Result<()>>,
    cfg: &CourierSettings,
) -> std::io::Result<()> {
    let store = Arc::new(CourierStore::open(cfg.data_dir.clone(), cfg.limits)?);
    courier::spawn_sweeper(store.clone());
    let addr = cfg.addr.clone();
    println!("courier listening on http://{addr}");
    set.spawn(async move { courier::serve(store, &addr).await });
    Ok(())
}

async fn run_courier_only(settings: Settings) -> anyhow::Result<()> {
    let mut set = JoinSet::new();
    spawn_courier(
        &mut set,
        settings.courier.as_ref().expect("courier is enabled"),
    )?;
    join_servers(set).await
}

/// Await the servers; the first to stop (e.g. a bind failure) ends the node.
async fn join_servers(mut set: JoinSet<std::io::Result<()>>) -> anyhow::Result<()> {
    match set.join_next().await {
        Some(result) => {
            result.context("server task panicked")??;
            anyhow::bail!("a service's HTTP server stopped unexpectedly");
        }
        None => Ok(()),
    }
}

/// Under validator sequencing, spawn the loop that sequences the
/// publisher's queue into a ledger block every minimum block time; a no-op
/// under L1 sequencing.
fn spawn_sequencing_loop<D, S>(publisher: SharedPublisher<D, S>, settings: &PublisherSettings)
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send + Sync,
    S: glass_core::ledger::SigilStore + Send + 'static,
{
    let Some((_, block_time)) = settings.sequencing else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(block_time).await;
            if let Some(block) = publisher.lock().await.sequence() {
                println!(
                    "sequenced block {} with {} sigils",
                    block.ordinal,
                    block.sigils.len()
                );
            }
        }
    });
}

/// Spawn the publisher's periodic flush loop.
fn spawn_flush_loop<D, S>(publisher: SharedPublisher<D, S>, da: D, interval: u64)
where
    D: NullifierDa + Clone + Send + Sync + 'static,
    D::Handle: Send + Sync,
    D::Error: Send,
    D::Scanner: Send,
    S: glass_core::ledger::SigilStore + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if let Err(e) = flush_round(&publisher, &da).await {
                eprintln!("flush error: {e:?}");
            }
        }
    });
}

/// One round of [`Publisher::flush`](crate::publisher::Publisher::flush),
/// releasing the publisher around the (slow) DA calls so submissions are not
/// held up behind them.
async fn flush_round<D, S>(publisher: &SharedPublisher<D, S>, da: &D) -> Result<(), D::Error>
where
    D: NullifierDa,
    S: glass_core::ledger::SigilStore,
{
    let watched = publisher.lock().await.watched();
    for (bid, bytes, handles) in watched {
        if !crate::publisher::known(da, &handles).await? {
            let handle = da.publish(&bytes).await?;
            println!("republished a payload the DA layer lost: {handle:?}");
            publisher.lock().await.broadcast(bid, handle);
        }
    }
    let next = publisher.lock().await.next_bundle();
    if let Some((bid, bytes)) = next {
        let handle = da.publish(&bytes).await?;
        println!("published to the DA layer: {handle:?}");
        publisher.lock().await.broadcast(bid, handle);
    }
    Ok(())
}

async fn run_memory(settings: Settings) -> anyhow::Result<()> {
    // ONE shared in-memory DA: what the publisher flushes is what the
    // vRPC/archive scan — the full verified loop works offline in-process.
    let da = MemoryDa::default();
    let services = build_services(&settings, da.clone())?;
    start_scan(&services, &da).await?;

    if let (Some(handle), Some(cfg)) = (&services.publisher, &settings.publisher) {
        match handle {
            PubHandle::Pruned(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da.clone(), cfg.interval)
            }
            PubHandle::Full(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da.clone(), cfg.interval)
            }
        }
    }
    spawn_scan(services.clone(), da);

    let mut set = JoinSet::new();
    spawn_servers(&mut set, &services, &settings)?;
    join_servers(set).await
}

async fn run_mutinynet(settings: Settings) -> anyhow::Result<()> {
    use crate::da::annex::AnnexDa;
    use crate::da::network::BitcoinNetwork;

    let secret = settings
        .secret
        .as_deref()
        .context("`secret` (hex) is required for da = \"mutinynet\"")?;
    let secret_key = SecretKey::from_str(secret).context("parsing secret as a hex key")?;
    let backend = BitcoinNetwork::mutinynet_esplora()?;
    let da: &'static AnnexDa = Box::leak(Box::new(AnnexDa::new(
        secret_key,
        backend,
        settings.marker,
    )?));

    let services = build_services(&settings, da)?;
    start_scan(&services, &da).await?;

    if services.publisher.is_some() {
        println!("publisher address: {}", da.address());
    }
    if let (Some(handle), Some(cfg)) = (&services.publisher, &settings.publisher) {
        match handle {
            PubHandle::Pruned(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da, cfg.interval)
            }
            PubHandle::Full(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da, cfg.interval)
            }
        }
    }
    spawn_scan(services.clone(), da);

    let mut set = JoinSet::new();
    spawn_servers(&mut set, &services, &settings)?;
    join_servers(set).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::testing::{bundle, sigil, sigil_anchored, test_publisher};

    /// Under validator sequencing the validator orders what the publisher
    /// admits, so a node that publishes must run it; and a node that does
    /// not run it must name it, to check carried blocks against.
    #[tokio::test]
    async fn validator_sequencing_needs_the_validator_named_or_running() {
        let run_with = |config: &str, name: &str| {
            let path =
                std::env::temp_dir().join(format!("glass-node-{name}-{}.toml", std::process::id()));
            std::fs::write(&path, config).unwrap();
            let args = NodeArgs {
                config: Some(path.clone()),
                da: None,
                uniqueness_window: None,
                max_anchor_age: None,
                secret: None,
                marker: None,
                validator_secret: None,
                sequencing: None,
            };
            async move {
                let refused = run(args).await.unwrap_err().to_string();
                std::fs::remove_file(&path).unwrap();
                refused
            }
        };
        let publisher_alone = run_with(
            "sequencing = \"validator\"\n[publisher]\nenable = true\n",
            "publisher-alone",
        )
        .await;
        assert!(
            publisher_alone.contains("must also run the validator"),
            "{publisher_alone}"
        );
        let unnamed = run_with(
            "sequencing = \"validator\"\n[publisher]\npubkey = \"466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27\"\n[vrpc]\nenable = true\n",
            "vrpc-unnamed",
        )
        .await;
        assert!(
            unnamed.contains("[validator] pubkey is required"),
            "{unnamed}"
        );
        let unknown = run_with(
            "sequencing = \"l2\"\n[publisher]\nenable = true\n",
            "unknown-mode",
        )
        .await;
        assert!(unknown.contains("sequencing must be"), "{unknown}");
    }

    /// Under validator sequencing, a block is in the validator's ledger and
    /// signable the moment it is sequenced, before any DA block; a node that
    /// only scans rebuilds the same root once the batch lands.
    #[tokio::test]
    async fn a_scanning_node_replays_the_validator_s_batches() {
        use crate::publisher::{Publisher, PublisherConfig};
        use glass_core::testing::test_validator;
        let consensus = Consensus::new(100, 200).with_sequencing(Sequencing::Validator);
        let validator = test_validator();
        let da = MemoryDa::default();
        let follower = scanning_node_under(&da, consensus, Some(validator.public())).await;

        let ledger =
            glass_core::ledger::share(Ledger::<glass_core::ledger::Pruned>::new(LedgerConfig {
                consensus,
                publisher: Some(test_publisher().public()),
                validator: Some(validator.public()),
                ..LedgerConfig::new(200)
            }));
        let mut publisher = Publisher::with_ledger(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 8,
                uniqueness_window: 200,
                max_anchor_age: 100,
            },
            test_publisher(),
            ledger.clone(),
        )
        .sequencing_with(validator.clone());
        let receipt = publisher.submit(sigil(1)).unwrap();
        assert!(glass_core::claim::sigil::verify_receipt(
            &glass_core::resource::id::PublicKey(validator.public()),
            &sigil(1),
            &receipt
        ));
        publisher.submit(sigil(2)).unwrap();
        let block = publisher.sequence().expect("a block");
        assert_eq!(block.sigils.len(), 2);
        let signed = ledger.lock().unwrap().root();
        assert_eq!(block.root, signed);
        assert!(validator.attest(&ledger.lock().unwrap(), &signed).is_some());
        let before = da.tip_height().await.unwrap();
        assert_eq!(before, None, "nothing posted yet");

        publisher.submit(sigil(3)).unwrap();
        publisher.sequence().expect("a second block");
        let sent = publisher.flush().await.unwrap();
        assert_eq!(sent.len(), 1, "one batch holds both blocks");
        assert_eq!(publisher.flush().await.unwrap().len(), 0, "one in flight");
        let height = da.tip_height().await.unwrap().expect("the batch's block");
        scanned(&follower, &da, height).await;
        assert_eq!(root(&follower), ledger.lock().unwrap().root());
    }

    #[test]
    fn retention_may_reach_but_not_fall_below_the_window() {
        assert!(check_retention(200, 200).is_ok());
        assert!(check_retention(400, 200).is_ok());
        let refused = check_retention(199, 200).unwrap_err().to_string();
        assert!(refused.contains("retention 199 is below the uniqueness window 200"));
    }

    /// A vRPC-only node over an in-memory DA, scanning in the background.
    async fn scanning_node(da: &MemoryDa) -> Services<MemoryDa> {
        scanning_node_under(da, Consensus::new(100, 200), None).await
    }

    /// [`scanning_node`] under `consensus`, pinning `validator`.
    async fn scanning_node_under(
        da: &MemoryDa,
        consensus: Consensus,
        validator: Option<secp256k1::XOnlyPublicKey>,
    ) -> Services<MemoryDa> {
        let settings = Settings {
            da: "memory".into(),
            consensus,
            publisher_key: test_publisher().public(),
            validator_pubkey: validator,
            secret: None,
            marker: "",
            publisher: None,
            vrpc: Some(VrpcSettings {
                addr: String::new(),
                retention: 400,
                data_dir: None,
            }),
            archive: None,
            courier: None,
            validator: None,
            validator_url: None,
            explorer: None,
        };
        let services = build_services(&settings, da.clone()).unwrap();
        start_scan(&services, da).await.unwrap();
        tokio::spawn(scan(services.clone(), da.clone()));
        services
    }

    fn root(services: &Services<MemoryDa>) -> StateRoot {
        let Some(WindowHandle::Pruned(vrpc)) = &services.vrpc else {
            unreachable!("a pruned vRPC")
        };
        vrpc.try_lock().unwrap().ledger().lock().unwrap().root()
    }

    /// Wait until the node has scanned up to `height` on the current chain.
    async fn scanned(services: &Services<MemoryDa>, da: &MemoryDa, height: u32) {
        for _ in 0..200 {
            if let Some(last) = services.committer.cursor().await
                && last.height == height
                && da.block_hash(height).await.unwrap() == Some(last.block_hash)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the node did not scan height {height}");
    }

    /// A reorganisation that orphans an ingested block leaves the ledger as it
    /// is: the node rescans from the fork point, the bundle re-landed on the
    /// new chain appends nothing, and a new bundle lands normally on top.
    #[tokio::test]
    async fn a_reorg_rescans_from_the_fork_and_keeps_the_ledger() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
        let after = root(&services);
        assert_ne!(after, StateRoot::genesis());

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed]);
        da.mine(vec![]);
        scanned(&services, &da, 3).await;
        assert_eq!(
            root(&services),
            after,
            "the re-landed bundle appends nothing"
        );

        let next = bundle(&[sigil_anchored(2, after)]);
        da.mine(vec![next]);
        scanned(&services, &da, 4).await;
        assert_ne!(root(&services), after);
    }

    /// A shorter chain replacing the scanned one is noticed while waiting
    /// for the next block, and scanning resumes after the fork point.
    #[tokio::test]
    async fn a_shorter_chain_is_noticed_while_waiting() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..4 {
            da.mine(vec![]);
        }
        scanned(&services, &da, 3).await;

        da.reorg(1);
        for _ in 0..200 {
            if services.committer.cursor().await.map(|last| last.height) == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
    }

    /// The trail keeps the last `SCAN_TRAIL_LEN` blocks; a reorganisation
    /// below all of them has no fork point the node can repair from.
    #[tokio::test]
    async fn a_reorg_deeper_than_the_trail_has_no_fork_point() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..SCAN_TRAIL_LEN + 5 {
            da.mine(vec![]);
        }
        scanned(&services, &da, SCAN_TRAIL_LEN as u32 + 4).await;
        assert_eq!(
            fork_point(&services, &da).await.unwrap(),
            Some(SCAN_TRAIL_LEN as u32 + 4)
        );

        da.reorg(2);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
    }

    /// A backend whose tip is below the whole trail has not caught up yet,
    /// if it can lag; one that reaches the trail and still matches nothing
    /// is a different chain.
    #[tokio::test]
    async fn a_backend_behind_the_trail_is_not_a_stale_one() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..SCAN_TRAIL_LEN + 5 {
            da.mine(vec![]);
        }
        scanned(&services, &da, SCAN_TRAIL_LEN as u32 + 4).await;
        assert!(!behind_trail(&services, &da).await.unwrap());

        // The trail spans heights 5..=29.
        da.reorg(2);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
        assert!(behind_trail(&services, &da).await.unwrap());

        for _ in 0..2 {
            da.mine(vec![]);
        }
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
        assert!(!behind_trail(&services, &da).await.unwrap());
    }

    /// A memory DA cannot lag, so one restarted behind a node's scanned
    /// blocks is a different chain: the scan gives up instead of waiting for
    /// blocks only the node's own publisher would mine.
    #[tokio::test]
    async fn a_restarted_memory_da_is_stale_data() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..3 {
            da.mine(vec![]);
        }
        scanned(&services, &da, 2).await;

        let restarted = MemoryDa::default();
        let e = tokio::time::timeout(Duration::from_secs(5), scan(services, restarted))
            .await
            .expect("the scan gives up");
        assert!(e.to_string().contains("different chain"), "{e}");
    }

    /// A fresh node records the DA tip as where scanning starts, before it
    /// serves anything, so blocks mined meanwhile are scanned from there.
    #[tokio::test]
    async fn a_fresh_node_starts_at_the_tip() {
        let da = MemoryDa::default();
        da.mine(vec![]);
        da.mine(vec![]);
        let services = scanning_node(&da).await;
        let start = services.committer.cursor().await.unwrap();
        assert_eq!(start.height, 1);
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
    }

    /// The trail of a fresh node is the DA's last blocks, not the tip alone,
    /// so orphaning the tip it started at is repaired like any other reorg.
    #[tokio::test]
    async fn a_reorg_of_the_start_tip_has_a_fork_point() {
        let da = MemoryDa::default();
        da.mine(vec![]);
        da.mine(vec![]);
        let services = scanning_node(&da).await;
        let trail = services.committer.with_trail(|trail| trail.trail()).await;
        assert_eq!(
            trail
                .iter()
                .map(|scanned| scanned.height)
                .collect::<Vec<_>>(),
            [0, 1]
        );

        da.reorg(0);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), Some(0));
        scanned(&services, &da, 1).await;
    }

    /// A bundle re-landed by a reorganisation moves its publication receipt to
    /// the block carrying it now, but a bundle that only reuses its nullifier
    /// does not.
    #[tokio::test]
    async fn a_relanded_bundle_moves_its_publication_receipt() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        scanned(&services, &da, 1).await;
        let after = root(&services);
        let nullifier = sigil(1).nullifier().0;
        let first = services.index.publication(&nullifier).unwrap();
        assert_eq!(first.height, 1);

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed]);
        scanned(&services, &da, 2).await;
        let now = services.index.publication(&nullifier).unwrap();
        assert_eq!(now.height, 2);
        assert_eq!(
            now.block_hash,
            hex::encode(da.block_hash(2).await.unwrap().unwrap())
        );
        let at_root = services.index.publications_at(&after).unwrap();
        assert_eq!(at_root.block_hash, now.block_hash);
        assert_eq!(
            at_root.txids,
            vec![now.txid.clone()],
            "replaced, not appended"
        );

        // The same nullifier under a different sigil is rejected, and not
        // the ledger's: the receipt stays.
        da.mine(vec![bundle(&[sigil_anchored(1, after)])]);
        scanned(&services, &da, 3).await;
        assert_eq!(root(&services), after);
        assert_eq!(services.index.publication(&nullifier), Some(now));
    }

    /// A re-landed bundle moves the root's publications even when its block
    /// also accepts a new bundle.
    #[tokio::test]
    async fn a_relanded_bundle_in_an_accepting_block_moves_its_receipt() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        scanned(&services, &da, 1).await;
        let after = root(&services);

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed, bundle(&[sigil(2)])]);
        scanned(&services, &da, 2).await;
        assert_ne!(root(&services), after);
        let hash = hex::encode(da.block_hash(2).await.unwrap().unwrap());
        assert_eq!(
            services
                .index
                .publication(&sigil(1).nullifier().0)
                .unwrap()
                .block_hash,
            hash
        );
        assert_eq!(
            services.index.publications_at(&after).unwrap().block_hash,
            hash
        );
    }

    /// A block that accepts a new bundle lists only that bundle under its
    /// root: one reusing an accepted nullifier is rejected and leaves the
    /// receipt where it was.
    #[tokio::test]
    async fn an_accepting_block_indexes_only_what_the_ledger_accepted() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        da.mine(vec![bundle(&[sigil(1)])]);
        scanned(&services, &da, 1).await;
        let after = root(&services);
        let nullifier = sigil(1).nullifier().0;
        let first = services.index.publication(&nullifier).unwrap();

        da.mine(vec![]);
        da.mine(vec![
            bundle(&[sigil_anchored(2, after)]),
            bundle(&[sigil_anchored(1, after)]),
        ]);
        scanned(&services, &da, 3).await;
        assert_eq!(services.index.publication(&nullifier), Some(first));
        let at_root = services.index.publications_at(&root(&services)).unwrap();
        assert_eq!(at_root.height, 3);
        assert_eq!(at_root.txids.len(), 1);
    }
}
