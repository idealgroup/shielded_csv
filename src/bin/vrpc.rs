//! The vRPC service: scans the DA layer into a pruned non-inclusion ledger and
//! serves wallets verifiable non-inclusion proofs over a configurable window,
//! plus a validator-signed state root.
//!
//! ```text
//! DA --scan--> vRPC (Ledger<NonInclusionOnly>) --GET /non-inclusion--> wallet
//! ```
//!
//! It publishes nothing — it is a read replica of the ledger's non-inclusion
//! side. The window it serves (`--window`, `B'`) is independent of the
//! publisher's consensus window `B` and is typically wider (e.g. `2 * B`), so
//! wallets can prove uniqueness against a deeper horizon than strict consensus.
//!
//! Two DA backends are selectable with `--da`:
//! - `memory` (default): an in-process log. A `MemoryDa` only shares data
//!   within one process, so this is for the in-process tests; a standalone
//!   vRPC talking to a separate publisher uses `mutinynet`.
//! - `mutinynet`: scans real Taproot-annex transactions on Mutinynet.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use secp256k1::SecretKey;
use tokio::sync::Mutex;

use shielded_csv::da::memory::MemoryDa;
use shielded_csv::da::{NullifierDa, NullifierScanner};
use shielded_csv::ledger::ValidatorKey;
use shielded_csv::vrpc::server::{self, SharedVrpc};
use shielded_csv::vrpc::{Vrpc, VrpcConfig};

#[derive(Parser, Debug)]
#[command(name = "vrpc", about = "Run the shielded_csv verifiable-RPC service")]
struct Opts {
    /// TOML config file providing defaults for the flags below (same names).
    /// CLI flags win over the file; `vrpc.toml` in the current directory is
    /// used when present and `--config` is not given.
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// Address to bind the REST API on [default: 127.0.0.1:8090].
    #[arg(long)]
    addr: Option<String>,
    /// DA backend: `memory` (offline, default) or `mutinynet`.
    #[arg(long)]
    da: Option<String>,
    /// The non-inclusion window `B'` to serve, in nullifier-bearing blocks.
    /// Independent of consensus `B`; typically wider (e.g. 2 * B)
    /// [default: 16].
    #[arg(long)]
    window: Option<u32>,
    /// The validator's signing key (hex, 32 bytes) for attesting roots. If
    /// unset, a fixed demo key is used and its pubkey is printed on startup.
    #[arg(long)]
    validator_secret: Option<String>,
    /// Directory to persist the window + scan cursor in; enables restart/resume.
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    /// Funded secret key (hex) — required to construct the `mutinynet` scanner.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex) used by the publisher; empty disables it.
    #[arg(long)]
    marker: Option<String>,
}

/// The `--config` file: every field optional, same names as the CLI flags.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    addr: Option<String>,
    da: Option<String>,
    window: Option<u32>,
    validator_secret: Option<String>,
    data_dir: Option<std::path::PathBuf>,
    secret: Option<String>,
    marker: Option<String>,
}

/// Flags with the file config and built-in defaults folded in.
struct Settings {
    addr: String,
    da: String,
    data_dir: Option<std::path::PathBuf>,
    secret: Option<String>,
    marker: String,
}

/// Load `--config` (or `vrpc.toml` in the current directory, if present).
/// Unknown keys are errors, so typos don't silently fall back to defaults.
fn load_file_config(explicit: Option<&std::path::Path>) -> anyhow::Result<FileConfig> {
    let path = match explicit {
        Some(path) => Some(path.to_path_buf()),
        None => std::path::Path::new("vrpc.toml")
            .exists()
            .then(|| std::path::PathBuf::from("vrpc.toml")),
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
    let opts = Opts::parse();
    // Precedence: CLI flag > config file > built-in default.
    let file = load_file_config(opts.config.as_deref())?;
    let config = VrpcConfig {
        window_blocks: opts.window.or(file.window).unwrap_or(16),
    };
    let validator = validator_key(opts.validator_secret.or(file.validator_secret).as_deref())?;
    let settings = Settings {
        addr: opts
            .addr
            .or(file.addr)
            .unwrap_or_else(|| "127.0.0.1:8090".into()),
        da: opts.da.or(file.da).unwrap_or_else(|| "memory".into()),
        data_dir: opts.data_dir.or(file.data_dir),
        secret: opts.secret.or(file.secret),
        marker: opts.marker.or(file.marker).unwrap_or_default(),
    };
    println!(
        "vRPC validator pubkey: {} (clients pin roots to this)",
        hex::encode(validator.public().serialize())
    );

    match settings.da.as_str() {
        "memory" => run_memory(settings, config, validator).await,
        "mutinynet" => run_mutinynet(settings, config, validator).await,
        other => anyhow::bail!("unknown --da `{other}`, expected `memory` or `mutinynet`"),
    }
}

/// The validator signing key, from `--validator-secret` or a fixed demo key.
fn validator_key(secret: Option<&str>) -> anyhow::Result<ValidatorKey> {
    let secret = match secret {
        Some(hex) => SecretKey::from_str(hex).context("parsing --validator-secret as a hex key")?,
        None => SecretKey::from_slice(&[0x11; 32]).expect("fixed demo key is valid"),
    };
    Ok(ValidatorKey::new(secret))
}

/// Open (or create) the vRPC, resuming from a persisted cursor if `--data-dir`
/// is set, and return it with the DA height to resume scanning from.
fn open_vrpc(
    config: VrpcConfig,
    validator: ValidatorKey,
    data_dir: Option<&std::path::PathBuf>,
    default_resume: u32,
) -> anyhow::Result<(Vrpc, u32)> {
    let vrpc = match data_dir {
        Some(dir) => Vrpc::open(config, validator, dir.clone()).context("opening vRPC state")?,
        None => Vrpc::new(config, validator),
    };
    let resume = vrpc.cursor().map_or(default_resume, |c| c.height + 1);
    Ok((vrpc, resume))
}

async fn run_memory(
    opts: Settings,
    config: VrpcConfig,
    validator: ValidatorKey,
) -> anyhow::Result<()> {
    let da = MemoryDa::default();
    let scan_da = da.clone();
    let (vrpc, resume) = open_vrpc(config, validator, opts.data_dir.as_ref(), 0)?;
    let vrpc: SharedVrpc = Arc::new(Mutex::new(vrpc));

    spawn_memory_scan(vrpc.clone(), scan_da, resume);

    println!("vRPC (memory DA) listening on http://{}", opts.addr);
    server::serve(vrpc, &opts.addr)
        .await
        .context("serving the vRPC API")
}

/// Scan the in-memory DA and feed blocks to the vRPC. `MemoryBlock` carries no
/// real block hash.
fn spawn_memory_scan(vrpc: SharedVrpc, da: MemoryDa, resume: u32) {
    tokio::spawn(async move {
        let mut scanner = da.scanner(resume);
        loop {
            let block = match scanner.next_block().await {
                Ok(block) => block,
                Err(e) => {
                    eprintln!("scan error (retrying): {e:?}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            commit_or_die(&vrpc, block.height, [0u8; 32], block.payloads).await;
        }
    });
}

async fn run_mutinynet(
    opts: Settings,
    config: VrpcConfig,
    validator: ValidatorKey,
) -> anyhow::Result<()> {
    use bitcoin::hashes::Hash;
    use shielded_csv::da::annex::AnnexDa;
    use shielded_csv::da::network::BitcoinNetwork;

    let secret = opts
        .secret
        .as_deref()
        .context("--secret <hex> is required to construct the mutinynet scanner")?;
    let secret_key = SecretKey::from_str(secret).context("parsing --secret as a hex key")?;
    let backend = BitcoinNetwork::mutinynet_esplora()?;
    let da: &'static AnnexDa =
        Box::leak(Box::new(AnnexDa::new(secret_key, backend, &opts.marker)?));

    let start_tip = da.backend().tip_height().await?;
    let (vrpc, resume) = open_vrpc(config, validator, opts.data_dir.as_ref(), start_tip + 1)?;
    let vrpc: SharedVrpc = Arc::new(Mutex::new(vrpc));

    {
        let vrpc = vrpc.clone();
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
                commit_or_die(&vrpc, block.height, block.hash.to_byte_array(), payloads).await;
            }
        });
    }

    println!("vRPC (mutinynet) listening on http://{}", opts.addr);
    server::serve(vrpc, &opts.addr)
        .await
        .context("serving the vRPC API")
}

/// Commit a scanned block to the vRPC, taking the process down on a persistence
/// failure: a live server that stops ingesting would serve stale proofs.
async fn commit_or_die(
    vrpc: &SharedVrpc,
    height: u32,
    block_hash: [u8; 32],
    payloads: Vec<Vec<u8>>,
) {
    let outcome = match vrpc.lock().await.commit_block(height, block_hash, payloads) {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("fatal: commit/persist error: {e:?}");
            std::process::exit(1);
        }
    };
    println!(
        "block {}: accepted {}, rejected {}",
        height, outcome.accepted, outcome.rejected
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_example_config_parses() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/vrpc-mutinynet.toml");
        let file = load_file_config(Some(&path)).unwrap();
        assert_eq!(file.da.as_deref(), Some("mutinynet"));
        assert_eq!(file.window, Some(16));
    }
}
