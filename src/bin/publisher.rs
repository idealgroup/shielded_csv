//! The publisher service: accepts wallet transactions over HTTP, bundles them
//! onto a data-availability layer, and scans them back into its validator.
//!
//! ```text
//! wallet --POST /tx--> publisher --flush--> DA --scan--> validator
//! ```
//!
//! Two DA backends are selectable with `--da`:
//! - `memory` (default): an in-process log, so the whole loop runs offline
//!   with no Bitcoin node or funded wallet.
//! - `mutinynet`: publishes real Taproot-annex transactions on Mutinynet;
//!   needs `--secret <hex>` for a funded key.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use tokio::sync::Mutex;

use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::publisher::server::{self, SharedPublisher};
use shielded_csv::publisher::{Publisher, PublisherConfig};

#[derive(Parser, Debug)]
#[command(name = "publisher", about = "Run the shielded_csv publisher service")]
struct Opts {
    /// TOML config file providing defaults for the flags below (same names).
    /// CLI flags win over the file; `publisher.toml` in the current directory
    /// is used when present and `--config` is not given.
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// Address to bind the REST API on [default: 127.0.0.1:8080].
    #[arg(long)]
    addr: Option<String>,
    /// DA backend: `memory` (offline, default) or `mutinynet`.
    #[arg(long)]
    da: Option<String>,
    /// Uniqueness window `B`, in nullifier-bearing blocks [default: 8].
    #[arg(long)]
    window: Option<u32>,
    /// Maximum sigils per published bundle [default: 4].
    #[arg(long)]
    bundle: Option<usize>,
    /// Seconds between publish (flush) attempts [default: 2].
    #[arg(long)]
    interval: Option<u64>,
    /// Directory to persist validator state in; enables restart/resume. If
    /// unset, the validator runs in memory and loses state on exit.
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    /// Funded secret key (hex) — required for `--da mutinynet`.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex) for nSequence mining; empty disables it.
    #[arg(long)]
    marker: Option<String>,
    /// Validator x-only pubkey (hex, 32 bytes). When set, every submission
    /// must carry a vRPC non-inclusion proof signed by this validator.
    #[arg(long)]
    validator: Option<String>,
}

/// The `--config` file: every field optional, same names as the CLI flags.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    addr: Option<String>,
    da: Option<String>,
    window: Option<u32>,
    bundle: Option<usize>,
    interval: Option<u64>,
    data_dir: Option<std::path::PathBuf>,
    secret: Option<String>,
    marker: Option<String>,
    validator: Option<String>,
}

/// Flags with the file config and built-in defaults folded in.
struct Settings {
    addr: String,
    da: String,
    interval: u64,
    data_dir: Option<std::path::PathBuf>,
    secret: Option<String>,
    marker: String,
}

/// Load `--config` (or `publisher.toml` in the current directory, if
/// present). Unknown keys are errors, so typos don't silently fall back to
/// defaults.
fn load_file_config(explicit: Option<&std::path::Path>) -> anyhow::Result<FileConfig> {
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => std::path::Path::new("publisher.toml")
            .exists()
            .then(|| std::path::PathBuf::from("publisher.toml")),
    };
    let Some(path) = path else {
        return Ok(FileConfig::default());
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading config {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use std::str::FromStr;

    let opts = Opts::parse();
    // Precedence: CLI flag > config file > built-in default.
    let file = load_file_config(opts.config.as_deref())?;
    let trusted_validator = opts
        .validator
        .or(file.validator)
        .as_deref()
        .map(secp256k1::XOnlyPublicKey::from_str)
        .transpose()
        .context("parsing --validator as a 32-byte hex x-only pubkey")?;
    let config = PublisherConfig {
        max_bundle_size: opts.bundle.or(file.bundle).unwrap_or(4),
        window_blocks: opts.window.or(file.window).unwrap_or(8),
        trusted_validator,
    };
    let settings = Settings {
        addr: opts
            .addr
            .or(file.addr)
            .unwrap_or_else(|| "127.0.0.1:8080".into()),
        da: opts.da.or(file.da).unwrap_or_else(|| "memory".into()),
        interval: opts.interval.or(file.interval).unwrap_or(2),
        data_dir: opts.data_dir.or(file.data_dir),
        secret: opts.secret.or(file.secret),
        marker: opts.marker.or(file.marker).unwrap_or_default(),
    };

    match settings.da.as_str() {
        "memory" => run_memory(settings, config).await,
        "mutinynet" => run_mutinynet(settings, config).await,
        other => anyhow::bail!("unknown --da `{other}`, expected `memory` or `mutinynet`"),
    }
}

/// Spawn the periodic publish (flush) loop.
///
/// Publishing awaits the (slow) DA layer, so it happens **outside** the
/// publisher lock: each iteration drains one bundle under a brief lock, releases
/// it, then publishes. This keeps `POST /tx` and `GET /status` responsive while
/// a publication is in flight. `da` is a handle to the same DA layer the
/// publisher holds.
fn spawn_flush_loop<D>(publisher: SharedPublisher<D>, da: D, interval: u64)
where
    D: shielded_csv::da::NullifierDa + Clone + Send + 'static,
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
                        // Return the unpublished bundle and back off until the
                        // next interval.
                        publisher.lock().await.requeue(sigils);
                        eprintln!("flush error: {e:?}");
                        break;
                    }
                }
            }
        }
    });
}

async fn run_memory(opts: Settings, config: PublisherConfig) -> anyhow::Result<()> {
    let da = MemoryDa::default();
    let scan_da = da.clone();
    let flush_da = da.clone();
    let publisher = match &opts.data_dir {
        Some(dir) => Publisher::open(da, config, dir.clone()).context("opening validator state")?,
        None => Publisher::new(da, config),
    };
    // Resume from the persisted cursor, else from the start of the log.
    let resume = publisher.cursor().map_or(0, |c| c.height + 1);
    let publisher: SharedPublisher<MemoryDa> = Arc::new(Mutex::new(publisher));

    spawn_flush_loop(publisher.clone(), flush_da, opts.interval);

    // Scan our own publications back and feed them to the validator.
    {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            let mut scanner = scan_da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        // Transient scan errors must not kill the loop; the
                        // cursor only advances on success, so retry.
                        eprintln!("scan error (retrying): {e:?}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                // The in-memory DA has no real block hash.
                let outcome = match publisher.lock().await.commit_block(
                    block.height,
                    [0u8; 32],
                    block.payloads,
                ) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        // A persistence failure is unrecoverable: keeping the
                        // HTTP server up would accept transactions the validator
                        // never ingests (stale proofs). Take the process down.
                        eprintln!("fatal: commit/persist error: {e:?}");
                        std::process::exit(1);
                    }
                };
                println!(
                    "block {}: accepted {}, rejected {}",
                    block.height, outcome.accepted, outcome.rejected
                );
            }
        });
    }

    println!("publisher (memory DA) listening on http://{}", opts.addr);
    server::serve(publisher, &opts.addr)
        .await
        .context("serving the publisher API")
}

async fn run_mutinynet(opts: Settings, config: PublisherConfig) -> anyhow::Result<()> {
    use std::str::FromStr;

    use bitcoin::hashes::Hash;
    use secp256k1::SecretKey;
    use shielded_csv::da::annex::AnnexDa;
    use shielded_csv::da::network::BitcoinNetwork;

    let secret = opts
        .secret
        .as_deref()
        .context("--secret <hex> is required for --da mutinynet")?;
    let secret_key = SecretKey::from_str(secret).context("parsing --secret as a hex key")?;
    let backend = BitcoinNetwork::mutinynet_esplora()?;
    // Leak the backend to `'static` so it can be shared, `Copy`, between the
    // publisher and the scanner (mirrors the `&'static AnnexDa` the
    // integration tests use).
    let da: &'static AnnexDa =
        Box::leak(Box::new(AnnexDa::new(secret_key, backend, &opts.marker)?));

    let start_tip = da.backend().tip_height().await?;
    let publisher = match &opts.data_dir {
        Some(dir) => Publisher::open(da, config, dir.clone()).context("opening validator state")?,
        None => Publisher::new(da, config),
    };
    // Reorg detection on resume: if the chain's block at the cursor height no
    // longer has the hash we persisted, the ledger was built on a block that
    // was reorged out. Rollback is not implemented yet, so we warn loudly.
    if let Some(cursor) = publisher.cursor()
        && cursor.block_hash != [0u8; 32]
    {
        let chain_hash = da
            .backend()
            .block_hash(cursor.height)
            .await?
            .to_byte_array();
        if chain_hash != cursor.block_hash {
            eprintln!(
                "WARNING: reorg detected at resume height {} — the persisted block hash \
                 no longer matches the chain. Ledger rollback is not yet implemented; \
                 state may be inconsistent.",
                cursor.height
            );
        }
    }
    // Resume from the persisted cursor, else from the current tip.
    let resume = publisher.cursor().map_or(start_tip + 1, |c| c.height + 1);
    let publisher: SharedPublisher<&'static AnnexDa> = Arc::new(Mutex::new(publisher));

    spawn_flush_loop(publisher.clone(), da, opts.interval);

    {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            let mut scanner = da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        // Transient esplora/RPC errors must not kill the loop;
                        // the cursor only advances on success, so retry.
                        eprintln!("scan error (retrying): {e:?}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                };
                let payloads: Vec<Vec<u8>> =
                    block.publications.iter().map(|p| p.data.clone()).collect();
                let outcome = match publisher.lock().await.commit_block(
                    block.height,
                    block.hash.to_byte_array(),
                    payloads,
                ) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        // A persistence failure is unrecoverable: keeping the
                        // HTTP server up would accept transactions the validator
                        // never ingests (stale proofs). Take the process down.
                        eprintln!("fatal: commit/persist error: {e:?}");
                        std::process::exit(1);
                    }
                };
                println!(
                    "block {}: accepted {}, rejected {}",
                    block.height, outcome.accepted, outcome.rejected
                );
            }
        });
    }

    println!("publisher address: {}", da.address());
    println!("publisher (mutinynet) listening on http://{}", opts.addr);
    server::serve(publisher, &opts.addr)
        .await
        .context("serving the publisher API")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_example_config_parses() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config/publisher-mutinynet.toml");
        let file = load_file_config(Some(&path)).unwrap();
        assert_eq!(file.da.as_deref(), Some("mutinynet"));
        assert!(file.secret.is_some());
        assert!(file.validator.is_some());
    }

    #[test]
    fn unknown_config_keys_are_rejected() {
        assert!(toml::from_str::<FileConfig>("windw = 4").is_err());
    }
}
