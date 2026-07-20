//! A CLI wallet: create an account, then send transactions (sigil +
//! placeholder proof) to a publisher over HTTP.
//!
//! ```text
//! wallet init                          # create and store a secret
//! wallet send --to alice --amount 5    # sign a tx and POST it to the publisher
//! wallet status                        # query the publisher
//! ```
//!
//! The secret is stored as hex in `--keyfile`. Each `send` advances the
//! account state (rotates the ephemeral key) and rewrites the keyfile, so the
//! next send nullifies a fresh key — no separate nonce to track.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};

use shielded_csv::wallet::{PublisherClient, Wallet};

#[derive(Parser, Debug)]
#[command(name = "wallet", about = "A CLI wallet for the shielded_csv protocol")]
struct Cli {
    /// Publisher REST endpoint.
    #[arg(long, default_value = "http://127.0.0.1:8080")]
    publisher: String,
    /// Path to the wallet secret (hex).
    #[arg(long, default_value = ".data/wallet.hex")]
    keyfile: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new wallet secret and store it.
    Init,
    /// Send a payment to a recipient.
    Send {
        /// Recipient identifier (any string; decimal/0x-hex are parsed as a
        /// number, otherwise hashed).
        #[arg(long)]
        to: String,
        /// Amount to send.
        #[arg(long)]
        amount: u64,
    },
    /// Query the publisher's status.
    Status,
}

fn main() -> anyhow::Result<()> {
    let Cli {
        publisher,
        keyfile,
        command,
    } = Cli::parse();
    match command {
        Commands::Init => init(&keyfile),
        Commands::Send { to, amount } => tokio_block_on(send(&publisher, &keyfile, &to, amount)),
        Commands::Status => tokio_block_on(status(&publisher)),
    }
}

/// Run an async op on a current-thread runtime (the CLI is otherwise sync).
fn tokio_block_on<F: std::future::Future<Output = anyhow::Result<()>>>(
    fut: F,
) -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(fut)
}

fn init(keyfile: &Path) -> anyhow::Result<()> {
    if keyfile.exists() {
        anyhow::bail!("keyfile already exists at {}", keyfile.display());
    }
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let wallet = Wallet::generate(&mut rng);
    write_keyfile(keyfile, &wallet.to_keyfile())?;
    println!("wallet created at {}", keyfile.display());
    Ok(())
}

/// Write the wallet secret to `keyfile` with owner-only permissions (0600),
/// creating the parent directory (0700) if needed. The seed is sensitive, so
/// it must not be world-readable.
fn write_keyfile(keyfile: &Path, contents: &str) -> anyhow::Result<()> {
    if let Some(parent) = keyfile.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).context("creating keyfile directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(keyfile)
            .context("writing keyfile")?;
        file.write_all(contents.as_bytes())
            .context("writing keyfile")?;
    }
    #[cfg(not(unix))]
    {
        fs::write(keyfile, contents).context("writing keyfile")?;
    }
    Ok(())
}

fn load_wallet(keyfile: &Path) -> anyhow::Result<Wallet> {
    let contents = fs::read_to_string(keyfile)
        .with_context(|| format!("reading {} (run `init` first)", keyfile.display()))?;
    Ok(Wallet::from_keyfile(&contents)?)
}

async fn send(publisher: &str, keyfile: &Path, to: &str, amount: u64) -> anyhow::Result<()> {
    if to.trim().is_empty() {
        anyhow::bail!("--to must not be empty");
    }
    if amount == 0 {
        anyhow::bail!("--amount must be greater than 0");
    }
    let wallet = load_wallet(keyfile)?;
    let recipient = recipient_to_u128(to);
    let tx = wallet.build_payment(recipient, amount);

    PublisherClient::new(publisher).submit(&tx).await?;

    // Advance the account state (bump the rotation index) and persist it, so
    // the next send nullifies a fresh key.
    write_keyfile(keyfile, &wallet.advance().to_keyfile()).context("saving advanced wallet")?;

    println!("transaction submitted");
    println!("  to:        {to}");
    println!("  amount:    {amount}");
    println!("  nullifier: {}", hex::encode(tx.sigil.nullifier()));
    Ok(())
}

async fn status(publisher: &str) -> anyhow::Result<()> {
    let status = PublisherClient::new(publisher).status().await?;
    println!("publisher status");
    println!("  pending:       {}", status.pending);
    println!("  window blocks: {}", status.window_blocks);
    Ok(())
}

/// Interpret a recipient string as a number, falling back to a hash so that
/// arbitrary labels (e.g. "alice") still map to a stable account value.
fn recipient_to_u128(s: &str) -> u128 {
    if let Some(hex) = s.strip_prefix("0x")
        && let Ok(n) = u128::from_str_radix(hex, 16)
    {
        return n;
    }
    if let Ok(n) = s.parse::<u128>() {
        return n;
    }
    // FNV-1a over the bytes: stable, dependency-free label hashing.
    let mut hash: u128 = 0x0100_0000_01b3;
    for byte in s.bytes() {
        hash ^= byte as u128;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
