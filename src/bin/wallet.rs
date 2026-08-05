//! A CLI wallet over a real account: mint a balance, send coins (which debit
//! the balance and publish the account-state transition), and receive coins.
//!
//! ```text
//! wallet init                                  # create an account
//! wallet address                               # show the receiving address
//! wallet mint --amount 10                       # bootstrap a balance (no bridge yet)
//! wallet send --to <addr-hex> --amount 3        # pay: debit, publish the sigil, emit a coin
//! wallet receive --coin <code>                  # ingest a coin someone sent you
//!   (with --vrpc/--validator, verifies the sender's spend landed first;
//!    --archive adds a full-history fallback once a spend has left the
//!    vRPC's window B)
//! wallet confirm                                # check the last payment landed
//!   (via a verified inclusion proof for its nullifier)
//! wallet balance
//! wallet status                                 # query the publisher
//! ```
//!
//! The account state (seed, balance, coins) is persisted to `--keyfile`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};

use secp256k1::XOnlyPublicKey;

use shielded_csv::archive::client::ArchiveClient;
use shielded_csv::claim::coin::Coin;
use shielded_csv::config::Config;
use shielded_csv::ledger::StateRoot;
use shielded_csv::resource::{id::Address, value::Value};
use shielded_csv::vrpc::client::VrpcClient;
use shielded_csv::wallet::{CoinCode, PublisherClient, Wallet};

#[derive(Parser, Debug)]
#[command(name = "wallet", about = "A CLI wallet for the shielded_csv protocol")]
struct Cli {
    /// The shared `shielded_csv.toml` config file (see the `config` module):
    /// the wallet reads the top level plus `[wallet]`, and derives its
    /// service endpoints from the `[publisher]`/`[vrpc]`/`[archive]`
    /// sections. CLI flags win; `shielded_csv.toml` in the current directory
    /// is used when `--config` is not given.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Publisher REST endpoint [default: http://127.0.0.1:8080].
    #[arg(long)]
    publisher: Option<String>,
    /// vRPC REST endpoint. When set (with `--validator`), `send` fetches and
    /// attaches a non-inclusion proof for the spent nullifier.
    #[arg(long)]
    vrpc: Option<String>,
    /// The vRPC validator's x-only pubkey (hex, 32 bytes) to pin proofs to.
    #[arg(long)]
    validator: Option<String>,
    /// Archive REST endpoint. Optional fallback for inclusion lookups
    /// (`receive`, `confirm`) when a nullifier has expired from the vRPC's
    /// window: the archive proves inclusion over the full history.
    #[arg(long)]
    archive: Option<String>,
    /// Path to the wallet keyfile [default: .data/wallet.bin].
    #[arg(long)]
    keyfile: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new account and store it.
    Init,
    /// Print the account's receiving address.
    Address,
    /// Print the account balance.
    Balance,
    /// Credit the balance out of thin air (bootstrap — no bridge yet).
    Mint {
        #[arg(long)]
        amount: u64,
    },
    /// Send a payment: debit the balance, publish the transition, emit a coin.
    Send {
        /// Recipient address (64 hex chars).
        #[arg(long)]
        to: String,
        #[arg(long)]
        amount: u64,
    },
    /// Receive a coin someone sent to this account. With `--vrpc` and
    /// `--validator` set, verifies the sender's transition landed on the
    /// ledger (an inclusion proof for their nullifier) before crediting.
    Receive {
        /// The coin code printed by the sender's `send` — carries the
        /// identifier, amount, and nullifier in one string.
        #[arg(long)]
        coin: Option<String>,
        /// The coin identifier (64 hex chars); alternative to `--coin`.
        #[arg(long)]
        identifier: Option<String>,
        /// The coin amount; alternative to `--coin`.
        #[arg(long)]
        amount: Option<u64>,
        /// The sender's nullifier (64 hex chars); alternative to `--coin`,
        /// required when verifying via `--vrpc`.
        #[arg(long)]
        nullifier: Option<String>,
    },
    /// Check the wallet's last published payment landed on the ledger: a
    /// verified inclusion proof for its nullifier (vRPC window, falling back
    /// to the archive's full history with `--archive`).
    Confirm,
    /// Query the publisher's status.
    Status,
}

fn main() -> anyhow::Result<()> {
    let Cli {
        config,
        publisher,
        vrpc,
        validator,
        archive,
        keyfile,
        command,
    } = Cli::parse();
    // Precedence: CLI flag > config file (endpoints derive from the service
    // sections; see the `config` module) > built-in default.
    let file = Config::load(config.as_deref())?;
    let publisher = publisher
        .or(file.wallet_publisher())
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let vrpc = vrpc.or(file.wallet_vrpc());
    let archive = archive.or(file.wallet_archive());
    let validator = validator.or(file.validator);
    let keyfile = keyfile
        .or(file.wallet.keyfile)
        .unwrap_or_else(|| PathBuf::from(".data/wallet.bin"));
    match command {
        Commands::Init => init(&keyfile),
        Commands::Address => address(&keyfile),
        Commands::Balance => balance(&keyfile),
        Commands::Mint { amount } => mint(&keyfile, amount),
        Commands::Send { to, amount } => tokio_block_on(send(
            &publisher,
            vrpc.as_deref(),
            validator.as_deref(),
            archive.as_deref(),
            &keyfile,
            &to,
            amount,
        )),
        Commands::Receive {
            coin,
            identifier,
            amount,
            nullifier,
        } => tokio_block_on(receive(
            vrpc.as_deref(),
            validator.as_deref(),
            archive.as_deref(),
            &keyfile,
            coin.as_deref(),
            identifier.as_deref(),
            amount,
            nullifier.as_deref(),
        )),
        Commands::Confirm => tokio_block_on(confirm(
            vrpc.as_deref(),
            validator.as_deref(),
            archive.as_deref(),
            &keyfile,
        )),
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
    println!("  address: {}", hex::encode(wallet.address().to_bytes()));
    Ok(())
}

fn address(keyfile: &Path) -> anyhow::Result<()> {
    println!(
        "{}",
        hex::encode(load_wallet(keyfile)?.address().to_bytes())
    );
    Ok(())
}

fn balance(keyfile: &Path) -> anyhow::Result<()> {
    println!("{}", load_wallet(keyfile)?.balance().0);
    Ok(())
}

fn mint(keyfile: &Path, amount: u64) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;
    wallet
        .mint(Value(amount))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    write_keyfile(keyfile, &wallet.to_keyfile())?;
    println!("minted {amount}; balance is now {}", wallet.balance().0);
    Ok(())
}

async fn send(
    publisher: &str,
    vrpc: Option<&str>,
    validator: Option<&str>,
    archive: Option<&str>,
    keyfile: &Path,
    to: &str,
    amount: u64,
) -> anyhow::Result<()> {
    if amount == 0 {
        anyhow::bail!("--amount must be greater than 0");
    }
    let recipient = parse_address(to)?;
    let mut wallet = load_wallet(keyfile)?;

    // With a vRPC configured, fetch the uniqueness (non-inclusion) proof for
    // the upcoming nullifier *first* — its verified signed root is the one the
    // new account state will anchor to — then advance the wallet's trusted
    // anchor to it (verifying the append-only chain), so the sigil's
    // commitment binds a root proven to succeed the one we already trusted.
    let (coin, tx) = match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = parse_validator(validator)?;
            let nullifier = wallet.next_nullifier();
            // Consult the vRPC to (a) sanity-check the upcoming nullifier is
            // unspent and (b) advance the wallet's trusted anchor to the root
            // the proof is signed against. The proof itself is NOT attached to
            // the transaction — in the real protocol its uniqueness is folded
            // into the client PCD, and the publisher enforces uniqueness from
            // its own consensus view.
            let proof = VrpcClient::new(vrpc).non_inclusion(&nullifier).await?;
            if !proof.verify(&validator, &nullifier) {
                anyhow::bail!(
                    "vRPC returned an invalid or already-spent non-inclusion proof for this \
                     nullifier — not publishing"
                );
            }
            println!(
                "  uniqueness: nullifier unspent over the consensus window B={} (vRPC tip {})",
                proof.window_blocks,
                proof.tip_height.map_or("none".into(), |h| h.to_string()),
            );
            advance_anchor(
                &mut wallet,
                vrpc,
                archive,
                proof.signed_root.root,
                proof.history_leaves,
            )
            .await?;
            wallet
                .send(recipient, Value(amount))
                .map_err(|e| anyhow::anyhow!("{e}"))?
        }
        (Some(_), None) | (None, Some(_)) => {
            anyhow::bail!("--vrpc and --validator must be set together");
        }
        (None, None) => wallet
            .send(recipient, Value(amount))
            .map_err(|e| anyhow::anyhow!("{e}"))?,
    };

    match PublisherClient::new(publisher).submit(&tx).await {
        Ok(()) => {}
        // This exact sigil was already accepted (a prior attempt whose response
        // was lost): the transition already happened, so persist and continue.
        Err(e) if e.is_already_submitted() => {
            eprintln!("note: this transaction was already published; recovering wallet state");
        }
        // Any other failure (transient network, etc.): do NOT persist, so a
        // retry reuses the same ephemeral key against a publisher that has not
        // accepted this sigil yet — no lost key, no stuck wallet.
        Err(e) => return Err(e.into()),
    }
    // Persist only once the transition is known to have landed.
    write_keyfile(keyfile, &wallet.to_keyfile())?;

    println!("payment sent");
    println!("  to:        {to}");
    println!("  amount:    {amount}");
    println!("  balance:   {}", wallet.balance().0);
    println!("  nullifier: {}", hex::encode(tx.sigil.nullifier()));
    println!();
    let code = CoinCode {
        identifier: coin.identifier,
        amount: coin.amount.0,
        nullifier: tx.sigil.nullifier(),
    };
    println!("hand this coin code to the recipient (they run `receive --coin <code>`):");
    println!("  {code}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
// Open question (maintainer): should the wallet own its service endpoints
// (vrpc/validator/archive), possibly persisted in the keyfile, instead of
// threading them per-call? And should the `--coin` vs individual-flag handoff
// be resolved into one `CoinCode` before this function is called?
async fn receive(
    vrpc: Option<&str>,
    validator: Option<&str>,
    archive: Option<&str>,
    keyfile: &Path,
    coin: Option<&str>,
    identifier: Option<&str>,
    amount: Option<u64>,
    nullifier: Option<&str>,
) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;

    // The handoff arrives either as one coin code or as individual flags.
    let (identifier, amount, nullifier) = match coin {
        Some(code) => {
            let code: CoinCode = code.parse().context("--coin")?;
            (code.identifier, code.amount, Some(code.nullifier))
        }
        None => (
            parse_hash32(identifier.context("--coin or --identifier is required")?)
                .context("--identifier")?,
            amount.context("--coin or --amount is required")?,
            nullifier
                .map(|n| parse_hash32(n).context("--nullifier"))
                .transpose()?,
        ),
    };

    // Verify the sender's transition landed on the ledger before crediting,
    // when a vRPC and a validator key to pin its proofs to are configured.
    match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = parse_validator(validator)?;
            let nullifier = nullifier.context(
                "the sender's nullifier is required to verify their transaction \
                 (pass --coin or --nullifier; the sender's `send` prints both)",
            )?;
            let (root, leaves, provenance) =
                verified_inclusion(vrpc, archive, &validator, &nullifier)
                    .await?
                    .context(
                        "the sender's transaction is not on the ledger (not in the vRPC window, \
                         nor the archive if one is configured) — not crediting",
                    )?;
            println!("  verified: sender's nullifier is on the ledger ({provenance})");
            // Advance the account's trusted anchor to that root (the spec's
            // "update accumulator" relation), verifying the append-only chain —
            // the coin's inclusion was checked against this same root.
            advance_anchor(&mut wallet, vrpc, archive, root, leaves).await?;
        }
        (Some(_), None) | (None, Some(_)) => {
            anyhow::bail!("--vrpc and --validator must be set together");
        }
        (None, None) => {}
    }

    let coin = Coin {
        identifier,
        recipient: wallet.address(),
        amount: Value(amount),
    };
    wallet.receive(&coin).map_err(|e| anyhow::anyhow!("{e}"))?;
    write_keyfile(keyfile, &wallet.to_keyfile())?;
    println!("received {amount}; balance is now {}", wallet.balance().0);
    Ok(())
}

/// Advance the wallet's trusted anchor to `new_root` (at `new_leaves`
/// SMT-history leaves), verifying it is an append-only successor of the
/// wallet's current anchor. On the first anchor (or an unchanged root) no
/// proof is needed; otherwise a root-consistency proof is fetched — from the
/// vRPC while the gap is within its retention `B'`, else from the archive
/// (`--archive`), which retains everything. Persistence is the caller's.
async fn advance_anchor(
    wallet: &mut Wallet,
    vrpc: &str,
    archive: Option<&str>,
    new_root: StateRoot,
    new_leaves: u64,
) -> anyhow::Result<()> {
    let from = wallet.anchor_history_leaves();
    // No prior anchor (trust-on-first-use) or no new blocks: nothing to chain.
    if !wallet.is_anchored() || from >= new_leaves {
        return wallet
            .try_advance_anchor(new_root, new_leaves, None)
            .map_err(|e| anyhow::anyhow!("{e}"));
    }

    // Fetch the consistency proof: vRPC first, then the archive if the vRPC
    // has pruned the range.
    let consistency = match VrpcClient::new(vrpc)
        .root_consistency(from, new_leaves)
        .await?
    {
        Some(response) => {
            println!("  anchor: +{} blocks, chained via vRPC", new_leaves - from);
            response
        }
        None => {
            let archive = archive.context(
                "the vRPC has pruned the range needed to update the wallet's anchor; \
                 configure --archive for the full-history fallback",
            )?;
            let response = ArchiveClient::new(archive)
                .root_consistency(from, new_leaves)
                .await?
                .context("the archive could not produce a consistency proof for the anchor")?;
            println!(
                "  anchor: +{} blocks, chained via archive (beyond vRPC retention)",
                new_leaves - from
            );
            response
        }
    };
    wallet
        .try_advance_anchor(new_root, new_leaves, Some(&consistency.proof))
        .map_err(|e| {
            anyhow::anyhow!(
                "{e} — the server's root does not provably extend this wallet's last-trusted \
                 root; refusing to publish"
            )
        })
}

/// Look up a *verified* inclusion proof for `nullifier`: the vRPC's window
/// first, then the archive's full history if one is configured. Returns the
/// verified signed root plus a human-readable provenance line, or `None` if
/// neither service holds the nullifier. Bails if either returns a proof that
/// fails verification against the pinned validator.
async fn verified_inclusion(
    vrpc: &str,
    archive: Option<&str>,
    validator: &XOnlyPublicKey,
    nullifier: &[u8; 32],
) -> anyhow::Result<Option<(StateRoot, u64, String)>> {
    if let Some(proof) = VrpcClient::new(vrpc).inclusion(nullifier).await? {
        if !proof.verify(validator, nullifier) {
            anyhow::bail!("vRPC returned an invalid inclusion proof");
        }
        return Ok(Some((
            proof.signed_root.root,
            proof.history_leaves,
            format!(
                "vRPC window B={}, tip {}",
                proof.window_blocks,
                proof.tip_height.map_or("none".into(), |h| h.to_string()),
            ),
        )));
    }
    let Some(archive) = archive else {
        return Ok(None);
    };
    let Some(proof) = ArchiveClient::new(archive).inclusion(nullifier).await? else {
        return Ok(None);
    };
    if !proof.verify(validator, nullifier) {
        anyhow::bail!("archive returned an invalid inclusion proof");
    }
    Ok(Some((
        proof.signed_root.root,
        proof.history_leaves,
        format!(
            "archive full history, tip {}",
            proof.tip_height.map_or("none".into(), |h| h.to_string()),
        ),
    )))
}

async fn confirm(
    vrpc: Option<&str>,
    validator: Option<&str>,
    archive: Option<&str>,
    keyfile: &Path,
) -> anyhow::Result<()> {
    let wallet = load_wallet(keyfile)?;
    let Some(nullifier) = wallet.last_nullifier() else {
        anyhow::bail!("nothing to confirm: this wallet has not published a payment yet");
    };
    let (Some(vrpc), Some(validator)) = (vrpc, validator) else {
        anyhow::bail!("--vrpc and --validator are required to confirm");
    };
    let validator = parse_validator(validator)?;
    println!("confirming nullifier {}", hex::encode(nullifier));
    match verified_inclusion(vrpc, archive, &validator, &nullifier).await? {
        Some((_, _, provenance)) => {
            println!("confirmed: the last payment is on the ledger ({provenance})");
            Ok(())
        }
        None => anyhow::bail!(
            "not (yet) on the ledger — the publisher may still be flushing, the block may not \
             be scanned yet, or the nullifier expired from the vRPC window (try --archive)"
        ),
    }
}

async fn status(publisher: &str) -> anyhow::Result<()> {
    let status = PublisherClient::new(publisher).status().await?;
    println!("publisher status");
    println!("  pending:       {}", status.pending);
    println!("  window blocks: {}", status.window_blocks);
    Ok(())
}

fn parse_address(s: &str) -> anyhow::Result<Address> {
    Ok(Address(parse_hash32(s).context("recipient address")?))
}

fn parse_validator(s: &str) -> anyhow::Result<XOnlyPublicKey> {
    XOnlyPublicKey::from_slice(&parse_hash32(s).context("--validator")?)
        .context("--validator is not a valid x-only public key")
}

fn parse_hash32(s: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = hex::decode(s.trim()).context("must be hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("must be 32 bytes (64 hex chars)"))
}

fn load_wallet(keyfile: &Path) -> anyhow::Result<Wallet> {
    let bytes = fs::read(keyfile)
        .with_context(|| format!("reading {} (run `init` first)", keyfile.display()))?;
    Ok(Wallet::from_keyfile(&bytes)?)
}

/// Write the wallet keyfile with owner-only permissions (0600), creating the
/// parent directory (0700) if needed. The seed is sensitive.
///
/// Note (maintainer): the latest `AccountState` is equally sensitive and must
/// stay persisted here too — the next pubkey and the balance feed the next
/// (currently stubbed) PCD call.
fn write_keyfile(keyfile: &Path, contents: &[u8]) -> anyhow::Result<()> {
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
        file.write_all(contents).context("writing keyfile")?;
    }
    #[cfg(not(unix))]
    {
        fs::write(keyfile, contents).context("writing keyfile")?;
    }
    Ok(())
}
