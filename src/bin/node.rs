//! The shielded_csv node: one process running any combination of the three
//! services, selected in the config (`enable = true` per section) —
//! bitcoind-style.
//!
//! ```text
//!               ┌── publisher (Ledger<FullState>,        [publisher] addr)
//! DA --scan--┬--┼── vRPC      (Ledger<NonInclusionOnly>, [vrpc] addr)
//!            │  └── archive   (Ledger<InclusionOnly>,    [archive] addr)
//!            └── ONE scan loop feeds every enabled service
//! ```
//!
//! Compared to one process per service this shares the DA scanner (one
//! esplora poll instead of three), the validator identity, and — with
//! `da = "memory"` — the in-process DA log itself, so the whole verified
//! payment loop works offline in a single process.
//!
//! Each service keeps its own ledger state and cursor (they run different
//! accumulators over different windows); a per-service guard skips blocks a
//! service already ingested, so mixed cursors after a partial restart resume
//! correctly.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use secp256k1::{SecretKey, XOnlyPublicKey};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use shielded_csv::archive::server as archive_server;
use shielded_csv::archive::{Archive, server::SharedArchive};

use shielded_csv::config::Config;
use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::{Cursor, ValidatorKey};
use shielded_csv::publisher::server as publisher_server;
use shielded_csv::publisher::{Publisher, PublisherConfig, server::SharedPublisher};
use shielded_csv::vrpc::server as vrpc_server;
use shielded_csv::vrpc::{FullVrpc, Vrpc, VrpcConfig};

#[derive(Parser, Debug)]
#[command(
    name = "node",
    about = "Run the shielded_csv node (services selected in the config)"
)]
struct Opts {
    /// The shared `shielded_csv.toml` config file (see the `config` module).
    /// Services are enabled per section (`enable = true`); CLI flags below
    /// override the shared top-level settings.
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// DA backend: `memory` (offline, default) or `mutinynet`.
    #[arg(long)]
    da: Option<String>,
    /// Consensus uniqueness window `B`, in nullifier-bearing blocks
    /// [default: 8]. A protocol parameter — identical on every node.
    #[arg(long)]
    window: Option<u32>,
    /// Funded secret key (hex) — required for `--da mutinynet`.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex); empty disables it.
    #[arg(long)]
    marker: Option<String>,
    /// Validator x-only pubkey (hex) the publisher pins uniqueness proofs
    /// to; unset disables proof enforcement.
    #[arg(long)]
    validator: Option<String>,
    /// The validator's root-signing key (hex) for the vRPC/archive services;
    /// unset uses the fixed demo key.
    #[arg(long)]
    validator_secret: Option<String>,
}

/// Everything resolved from CLI + config + defaults.
struct Settings {
    da: String,
    /// Consensus window `B`, shared by every service.
    window: u32,
    secret: Option<String>,
    marker: String,
    publisher: Option<PublisherSettings>,
    vrpc: Option<VrpcSettings>,
    archive: Option<ArchiveSettings>,
    validator_key: ValidatorKey,
    trusted_validator: Option<XOnlyPublicKey>,
}

struct PublisherSettings {
    addr: String,
    bundle: usize,
    interval: u64,
    data_dir: Option<std::path::PathBuf>,
}

struct VrpcSettings {
    addr: String,
    /// Retention `B'`: how far back historical proofs are served.
    retention: u32,
    data_dir: Option<std::path::PathBuf>,
}

struct ArchiveSettings {
    addr: String,
    data_dir: Option<std::path::PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = Opts::parse();
    // Precedence: CLI flag > config file > built-in default.
    let file = Config::load(opts.config.as_deref())?;

    let validator_secret = match opts.validator_secret.or(file.validator_secret) {
        Some(hex) => SecretKey::from_str(&hex).context("parsing validator_secret as a hex key")?,
        None => SecretKey::from_slice(&[0x11; 32]).expect("fixed demo key is valid"),
    };
    let validator_key = ValidatorKey::new(validator_secret);
    let trusted_validator = opts
        .validator
        .or(file.validator)
        .as_deref()
        .map(XOnlyPublicKey::from_str)
        .transpose()
        .context("parsing validator as a 32-byte hex x-only pubkey")?;

    let settings = Settings {
        da: opts.da.or(file.da).unwrap_or_else(|| "memory".into()),
        window: opts.window.or(file.window).unwrap_or(8),
        secret: opts.secret.or(file.secret),
        marker: opts.marker.or(file.marker).unwrap_or_default(),
        publisher: file
            .publisher
            .enable
            .unwrap_or(false)
            .then(|| PublisherSettings {
                addr: file
                    .publisher
                    .addr
                    .unwrap_or_else(|| "127.0.0.1:8080".into()),
                bundle: file.publisher.bundle.unwrap_or(4),
                interval: file.publisher.interval.unwrap_or(2),
                data_dir: file.publisher.data_dir,
            }),
        vrpc: file.vrpc.enable.unwrap_or(false).then(|| VrpcSettings {
            addr: file.vrpc.addr.unwrap_or_else(|| "127.0.0.1:8090".into()),
            retention: file.vrpc.retention.unwrap_or(16),
            data_dir: file.vrpc.data_dir,
        }),
        archive: file
            .archive
            .enable
            .unwrap_or(false)
            .then(|| ArchiveSettings {
                addr: file.archive.addr.unwrap_or_else(|| "127.0.0.1:8100".into()),
                data_dir: file.archive.data_dir,
            }),
        validator_key,
        trusted_validator,
    };

    if settings.publisher.is_none() && settings.vrpc.is_none() && settings.archive.is_none() {
        anyhow::bail!(
            "no services enabled — set `enable = true` in the [publisher], [vrpc], and/or \
             [archive] section of the config"
        );
    }
    println!(
        "node validator pubkey: {} (clients pin roots to this)",
        hex::encode(settings.validator_key.public().serialize())
    );

    match settings.da.clone().as_str() {
        "memory" => run_memory(settings).await,
        "mutinynet" => run_mutinynet(settings).await,
        other => anyhow::bail!("unknown da `{other}`, expected `memory` or `mutinynet`"),
    }
}

/// The vRPC handle: pruned (non-inclusion only) when the archive service is
/// off, or over a full ledger shared with the archive when both are on.
#[derive(Clone)]
enum WindowHandle {
    Pruned(Arc<Mutex<Vrpc>>),
    Full(Arc<Mutex<FullVrpc>>),
}

/// The archive handle: its own inclusion-only ledger, or the vRPC's full
/// ledger (same MMR — no second copy, no second ingest).
#[derive(Clone)]
enum HistoryHandle {
    Own(SharedArchive),
    Shared(Arc<Mutex<FullVrpc>>),
}

/// The running (shared) service handles.
struct Services<D: NullifierDa> {
    publisher: Option<SharedPublisher<D>>,
    vrpc: Option<WindowHandle>,
    archive: Option<HistoryHandle>,
}

/// Build the enabled services over `da`, opening persistent state where a
/// `data_dir` is configured. The vRPC and archive share the node's one
/// validator identity.
fn build_services<D: NullifierDa>(settings: &Settings, da: D) -> anyhow::Result<Services<D>> {
    let publisher = settings
        .publisher
        .as_ref()
        .map(|p| {
            let config = PublisherConfig {
                max_bundle_size: p.bundle,
                window_blocks: settings.window,
                trusted_validator: settings.trusted_validator,
            };
            match &p.data_dir {
                Some(dir) => {
                    Publisher::open(da, config, dir.clone()).context("opening publisher state")
                }
                None => Ok(Publisher::new(da, config)),
            }
        })
        .transpose()?
        .map(|p| Arc::new(Mutex::new(p)));
    let key = settings.validator_key.clone();
    let (vrpc, archive) = match (&settings.vrpc, &settings.archive) {
        // Both services: ONE full ledger — the vRPC's window (SMT over B')
        // and the archive's history (MMR) live in the same state, ingested
        // once.
        (Some(v), Some(a)) => {
            let config = VrpcConfig {
                window_blocks: settings.window,
                retention_blocks: v.retention,
            };
            let data_dir = a.data_dir.clone().or_else(|| v.data_dir.clone());
            let full = match data_dir {
                Some(dir) => {
                    FullVrpc::open(config, key, dir).context("opening full-ledger state")?
                }
                None => FullVrpc::new(config, key),
            };
            let full = Arc::new(Mutex::new(full));
            println!(
                "vRPC + archive share one full ledger (B={}, retention B'={})",
                settings.window, v.retention
            );
            (
                Some(WindowHandle::Full(full.clone())),
                Some(HistoryHandle::Shared(full)),
            )
        }
        (Some(v), None) => {
            let config = VrpcConfig {
                window_blocks: settings.window,
                retention_blocks: v.retention,
            };
            let vrpc = match &v.data_dir {
                Some(dir) => Vrpc::open(config, key, dir.clone()).context("opening vRPC state")?,
                None => Vrpc::new(config, key),
            };
            (Some(WindowHandle::Pruned(Arc::new(Mutex::new(vrpc)))), None)
        }
        (None, Some(a)) => {
            let archive = match &a.data_dir {
                Some(dir) => Archive::open(key, dir.clone()).context("opening archive state")?,
                None => Archive::new(key),
            };
            (
                None,
                Some(HistoryHandle::Own(Arc::new(Mutex::new(archive)))),
            )
        }
        (None, None) => (None, None),
    };
    Ok(Services {
        publisher,
        vrpc,
        archive,
    })
}

/// The DA height to resume scanning from: one past the *lowest* enabled
/// cursor (services behind others catch up; the per-service guard in
/// [`commit_all`] keeps the ones ahead from double-ingesting), or
/// `default_resume` when nothing has been ingested yet.
async fn resume_height<D: NullifierDa>(services: &Services<D>, default_resume: u32) -> u32 {
    let mut cursors: Vec<Option<Cursor>> = Vec::new();
    if let Some(p) = &services.publisher {
        cursors.push(p.lock().await.cursor());
    }
    match &services.vrpc {
        Some(WindowHandle::Pruned(v)) => cursors.push(v.lock().await.cursor()),
        Some(WindowHandle::Full(v)) => cursors.push(v.lock().await.cursor()),
        None => {}
    }
    // A shared archive rides on the vRPC's ledger — same cursor.
    if let Some(HistoryHandle::Own(a)) = &services.archive {
        cursors.push(a.lock().await.cursor());
    }
    cursors
        .into_iter()
        .map(|c| c.map_or(default_resume, |c| c.height + 1))
        .min()
        .unwrap_or(default_resume)
}

/// Commit a scanned block to every enabled service that has not ingested it
/// yet, taking the process down on a persistence failure (a node that stops
/// ingesting would serve stale proofs).
async fn commit_all<D: NullifierDa>(
    services: &Services<D>,
    height: u32,
    block_hash: [u8; 32],
    payloads: &[Vec<u8>],
) {
    let mut report = Vec::new();
    if let Some(p) = &services.publisher {
        let mut p = p.lock().await;
        if p.cursor().is_none_or(|c| height > c.height) {
            match p.commit_block(height, block_hash, payloads.iter()) {
                Ok(o) => report.push(format!("publisher {}/{}", o.accepted, o.rejected)),
                Err(e) => die(e),
            }
        }
    }
    match &services.vrpc {
        Some(WindowHandle::Pruned(v)) => {
            let mut v = v.lock().await;
            if v.cursor().is_none_or(|c| height > c.height) {
                match v.commit_block(height, block_hash, payloads.iter()) {
                    Ok(o) => report.push(format!("vrpc {}/{}", o.accepted, o.rejected)),
                    Err(e) => die(e),
                }
            }
        }
        // One ingest covers the vRPC window AND the archive history.
        Some(WindowHandle::Full(v)) => {
            let mut v = v.lock().await;
            if v.cursor().is_none_or(|c| height > c.height) {
                match v.commit_block(height, block_hash, payloads.iter()) {
                    Ok(o) => report.push(format!("vrpc+archive {}/{}", o.accepted, o.rejected)),
                    Err(e) => die(e),
                }
            }
        }
        None => {}
    }
    if let Some(HistoryHandle::Own(a)) = &services.archive {
        let mut a = a.lock().await;
        if a.cursor().is_none_or(|c| height > c.height) {
            match a.commit_block(height, block_hash, payloads.iter()) {
                Ok(o) => report.push(format!("archive {}/{}", o.accepted, o.rejected)),
                Err(e) => die(e),
            }
        }
    }
    println!("block {height} (accepted/rejected): {}", report.join(", "));
}

fn die(e: std::io::Error) -> ! {
    eprintln!("fatal: commit/persist error: {e:?}");
    std::process::exit(1);
}

/// Spawn every enabled service's HTTP server into `set`; the node exits when
/// any of them stops.
fn spawn_servers<D>(set: &mut JoinSet<std::io::Result<()>>, services: &Services<D>, s: &Settings)
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    if let (Some(p), Some(cfg)) = (&services.publisher, &s.publisher) {
        let (p, addr) = (p.clone(), cfg.addr.clone());
        println!("publisher listening on http://{addr}");
        set.spawn(async move { publisher_server::serve(p, &addr).await });
    }
    if let (Some(handle), Some(cfg)) = (&services.vrpc, &s.vrpc) {
        let addr = cfg.addr.clone();
        println!("vRPC listening on http://{addr}");
        match handle.clone() {
            WindowHandle::Pruned(v) => {
                set.spawn(async move { vrpc_server::serve(v, &addr).await });
            }
            WindowHandle::Full(v) => {
                set.spawn(async move { vrpc_server::serve(v, &addr).await });
            }
        }
    }
    if let (Some(handle), Some(cfg)) = (&services.archive, &s.archive) {
        let addr = cfg.addr.clone();
        println!("archive listening on http://{addr}");
        match handle.clone() {
            HistoryHandle::Own(a) => {
                set.spawn(async move { archive_server::serve(a, &addr).await });
            }
            HistoryHandle::Shared(v) => {
                set.spawn(async move { archive_server::serve(v, &addr).await });
            }
        }
    }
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

/// Spawn the publisher's periodic flush loop (publishing happens outside the
/// publisher lock; see the publisher module docs).
fn spawn_flush_loop<D>(publisher: SharedPublisher<D>, da: D, interval: u64)
where
    D: NullifierDa + Clone + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            loop {
                let sigils = {
                    let mut publisher = publisher.lock().await;
                    publisher.next_bundle()
                };
                let Some(sigils) = sigils else { break };
                let bundle = Publisher::<D>::encode_bundle(&sigils);
                match da.publish(&bundle).await {
                    Ok(_) => println!("flushed 1 bundle to the DA layer"),
                    Err(e) => {
                        publisher.lock().await.requeue(sigils);
                        eprintln!("flush error: {e:?}");
                        break;
                    }
                }
            }
        }
    });
}

async fn run_memory(settings: Settings) -> anyhow::Result<()> {
    // ONE shared in-memory DA: what the publisher flushes is what the
    // vRPC/archive scan — the full verified loop works offline in-process.
    let da = MemoryDa::default();
    let services = build_services(&settings, da.clone())?;
    let resume = resume_height(&services, 0).await;

    if let (Some(p), Some(cfg)) = (&services.publisher, &settings.publisher) {
        spawn_flush_loop(p.clone(), da.clone(), cfg.interval);
    }

    {
        let scan_da = da.clone();
        let services = Services {
            publisher: services.publisher.clone(),
            vrpc: services.vrpc.clone(),
            archive: services.archive.clone(),
        };
        tokio::spawn(async move {
            let mut scanner = scan_da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        eprintln!("scan error (retrying): {e:?}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                // The in-memory DA has no real block hash.
                commit_all(&services, block.height, [0u8; 32], &block.payloads).await;
            }
        });
    }

    let mut set = JoinSet::new();
    spawn_servers(&mut set, &services, &settings);
    join_servers(set).await
}

async fn run_mutinynet(settings: Settings) -> anyhow::Result<()> {
    use bitcoin::hashes::Hash;
    use shielded_csv::da::annex::AnnexDa;
    use shielded_csv::da::network::BitcoinNetwork;

    let secret = settings
        .secret
        .as_deref()
        .context("`secret` (hex) is required for da = \"mutinynet\"")?;
    let secret_key = SecretKey::from_str(secret).context("parsing secret as a hex key")?;
    let backend = BitcoinNetwork::mutinynet_esplora()?;
    let da: &'static AnnexDa = Box::leak(Box::new(AnnexDa::new(
        secret_key,
        backend,
        &settings.marker,
    )?));

    let start_tip = da.backend().tip_height().await?;
    let services = build_services(&settings, da)?;
    let resume = resume_height(&services, start_tip + 1).await;

    if services.publisher.is_some() {
        println!("publisher address: {}", da.address());
    }
    if let (Some(p), Some(cfg)) = (&services.publisher, &settings.publisher) {
        spawn_flush_loop(p.clone(), da, cfg.interval);
    }

    {
        let services = Services {
            publisher: services.publisher.clone(),
            vrpc: services.vrpc.clone(),
            archive: services.archive.clone(),
        };
        tokio::spawn(async move {
            let mut scanner = da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        eprintln!("scan error (retrying): {e:?}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                };
                let payloads: Vec<Vec<u8>> =
                    block.publications.iter().map(|p| p.data.clone()).collect();
                commit_all(
                    &services,
                    block.height,
                    block.hash.to_byte_array(),
                    &payloads,
                )
                .await;
            }
        });
    }

    let mut set = JoinSet::new();
    spawn_servers(&mut set, &services, &settings);
    join_servers(set).await
}
