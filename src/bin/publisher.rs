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
    /// Address to bind the REST API on.
    #[arg(long, default_value = "127.0.0.1:8080")]
    addr: String,
    /// DA backend: `memory` (offline, default) or `mutinynet`.
    #[arg(long, default_value = "memory")]
    da: String,
    /// Uniqueness window `B`, in nullifier-bearing blocks.
    #[arg(long, default_value_t = 8)]
    window: u32,
    /// Maximum sigils per published bundle.
    #[arg(long, default_value_t = 4)]
    bundle: usize,
    /// Seconds between publish (flush) attempts.
    #[arg(long, default_value_t = 2)]
    interval: u64,
    /// Directory to persist validator state in; enables restart/resume. If
    /// unset, the validator runs in memory and loses state on exit.
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    /// Funded secret key (hex) — required for `--da mutinynet`.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex) for nSequence mining; empty disables it.
    #[arg(long, default_value = "")]
    marker: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = Opts::parse();
    let config = PublisherConfig {
        max_bundle_size: opts.bundle,
        window_blocks: opts.window,
    };

    match opts.da.as_str() {
        "memory" => run_memory(opts, config).await,
        "mutinynet" => run_mutinynet(opts, config).await,
        other => anyhow::bail!("unknown --da `{other}`, expected `memory` or `mutinynet`"),
    }
}

/// Spawn the periodic publish (flush) loop.
fn spawn_flush_loop<D>(publisher: SharedPublisher<D>, interval: u64)
where
    D: shielded_csv::da::NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            let mut publisher = publisher.lock().await;
            if publisher.pending() == 0 {
                continue;
            }
            match publisher.flush().await {
                Ok(handles) if !handles.is_empty() => {
                    println!("flushed {} bundle(s) to the DA layer", handles.len());
                }
                Ok(_) => {}
                Err(e) => eprintln!("flush error: {e:?}"),
            }
        }
    });
}

async fn run_memory(opts: Opts, config: PublisherConfig) -> anyhow::Result<()> {
    let da = MemoryDa::default();
    let scan_da = da.clone();
    let publisher = match &opts.data_dir {
        Some(dir) => Publisher::open(da, config, dir.clone()).context("opening validator state")?,
        None => Publisher::new(da, config),
    };
    // Resume from the persisted cursor, else from the start of the log.
    let resume = publisher.cursor().map_or(0, |c| c.height + 1);
    let publisher: SharedPublisher<MemoryDa> = Arc::new(Mutex::new(publisher));

    spawn_flush_loop(publisher.clone(), opts.interval);

    // Scan our own publications back and feed them to the validator.
    {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            let mut scanner = scan_da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        eprintln!("scan error: {e:?}");
                        break;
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
                        eprintln!("commit error: {e:?}");
                        break;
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

async fn run_mutinynet(opts: Opts, config: PublisherConfig) -> anyhow::Result<()> {
    use std::str::FromStr;

    use bitcoin::hashes::Hash;
    use secp256k1::SecretKey;
    use shielded_csv::da::mutinynet::MutinynetDa;
    use shielded_csv::da::network::BitcoinNetwork;

    let secret = opts
        .secret
        .as_deref()
        .context("--secret <hex> is required for --da mutinynet")?;
    let secret_key = SecretKey::from_str(secret).context("parsing --secret as a hex key")?;
    let backend = BitcoinNetwork::mutinynet_esplora()?;
    // Leak the backend to `'static` so it can be shared, `Copy`, between the
    // publisher and the scanner (mirrors the `&'static MutinynetDa` the
    // integration tests use).
    let da: &'static MutinynetDa = Box::leak(Box::new(MutinynetDa::new(
        secret_key,
        backend,
        &opts.marker,
    )?));

    let start_tip = da.backend().tip_height().await?;
    let publisher = match &opts.data_dir {
        Some(dir) => Publisher::open(da, config, dir.clone()).context("opening validator state")?,
        None => Publisher::new(da, config),
    };
    // Resume from the persisted cursor, else from the current tip.
    let resume = publisher.cursor().map_or(start_tip + 1, |c| c.height + 1);
    let publisher: SharedPublisher<&'static MutinynetDa> = Arc::new(Mutex::new(publisher));

    spawn_flush_loop(publisher.clone(), opts.interval);

    {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            let mut scanner = da.scanner(resume);
            loop {
                let block = match scanner.next_block().await {
                    Ok(block) => block,
                    Err(e) => {
                        eprintln!("scan error: {e:?}");
                        break;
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
                        eprintln!("commit error: {e:?}");
                        break;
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
