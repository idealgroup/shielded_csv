//! A CLI wallet over a real account: mint a balance, send coins (which debit
//! the balance and publish the account-state transition), and receive coins.
//!
//! ```text
//! wallet init                                  # create an account
//! wallet address [--new｜--index N]             # show a receiving address
//!   (--new issues a fresh diversified one; addresses are unlinkable, so give
//!    each payer its own)
//! wallet mint --amount 10                       # bootstrap a balance (no bridge yet)
//! wallet send --to <addr-hex> --amount 3        # pay: debit, publish the sigil, emit a coin
//!   (with --vrpc/--validator, advances the anchor, checks the nullifier is
//!    unspent over the window B, and proves it unspent over the whole lifetime
//!    of the current key; --archive covers spans past the vRPC's retention)
//! wallet receive --coin <code>                  # ingest a coin someone sent you
//!   (the code names its payee; a coin addressed to another wallet is refused.
//!    With --vrpc/--validator, verifies the sender's spend landed first;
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
use shielded_csv::config::Config;
use shielded_csv::ledger::{HistoryPoint, StateRoot};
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
    /// The consensus uniqueness window `B` — the protocol parameter every node
    /// runs, from `window` in the config file unless given here. `send` needs
    /// it to check a lifetime-uniqueness range: a range's tile spacing is only
    /// gap-free for the *true* `B`, so it must never be taken from a server.
    #[arg(long)]
    window: Option<u32>,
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
    ///
    /// The account's ID commits to a ledger accumulator (the spec's
    /// `(seed, ledgerAccumulator)`), which fixes both its identity and its
    /// genesis key. That accumulator is a *creation lower bound*, not a
    /// freshness requirement, so this never needs connectivity: it uses the
    /// vRPC's current root when one is configured and reachable, else the empty
    /// root. Binding a real root only shortens the lifetime-uniqueness range a
    /// first spend has to prove.
    Init,
    /// Print a receiving address.
    Address {
        /// Issue a *fresh* diversified address instead of printing the first
        /// one. Hand a different address to every payer: they are mutually
        /// unlinkable, so no payer can tell which others were paid to the same
        /// account.
        #[arg(long)]
        new: bool,
        /// Print the address at this blind index (already-issued indices only).
        #[arg(long, conflicts_with = "new")]
        index: Option<u32>,
    },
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
        /// identifier, recipient, amount, and nullifier in one string.
        #[arg(long)]
        coin: Option<String>,
        /// The coin identifier (64 hex chars); alternative to `--coin`.
        #[arg(long)]
        identifier: Option<String>,
        /// The address the sender made the coin payable to (64 hex chars);
        /// alternative to `--coin`. Required — it is the sender's statement of
        /// the payee, checked against this wallet's own address, so it cannot
        /// be defaulted to "me".
        #[arg(long)]
        recipient: Option<String>,
        /// The coin amount; alternative to `--coin`.
        #[arg(long)]
        amount: Option<u64>,
        /// The sender's nullifier (64 hex chars); alternative to `--coin`.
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
        window,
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
    let window = window.or(file.window);
    let keyfile = keyfile
        .or(file.wallet.keyfile)
        .unwrap_or_else(|| PathBuf::from(".data/wallet.bin"));
    match command {
        Commands::Init => tokio_block_on(init(vrpc.as_deref(), validator.as_deref(), &keyfile)),
        Commands::Address { new, index } => address(&keyfile, new, index),
        Commands::Balance => balance(&keyfile),
        Commands::Mint { amount } => mint(&keyfile, amount),
        Commands::Send { to, amount } => tokio_block_on(send(
            &publisher,
            vrpc.as_deref(),
            validator.as_deref(),
            archive.as_deref(),
            window,
            &keyfile,
            &to,
            amount,
        )),
        Commands::Receive {
            coin,
            identifier,
            recipient,
            amount,
            nullifier,
        } => tokio_block_on(receive(
            vrpc.as_deref(),
            validator.as_deref(),
            archive.as_deref(),
            &keyfile,
            coin.as_deref(),
            identifier.as_deref(),
            recipient.as_deref(),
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

async fn init(vrpc: Option<&str>, validator: Option<&str>, keyfile: &Path) -> anyhow::Result<()> {
    if keyfile.exists() {
        anyhow::bail!("keyfile already exists at {}", keyfile.display());
    }
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    // Best root the device can get, degrading quietly: a verified vRPC root,
    // else the empty accumulator. Never fatal — see the `Init` doc comment.
    let bound = match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = parse_validator(validator)?;
            match VrpcClient::new(vrpc).non_inclusion(&[0u8; 32]).await {
                Ok(probe) if probe.signed_root.checked_root(&validator).is_some() => {
                    Some((probe.signed_root.root, probe.history_leaves))
                }
                Ok(_) => {
                    eprintln!("note: vRPC root is not signed by the pinned validator; ignoring it");
                    None
                }
                Err(e) => {
                    eprintln!("note: could not reach the vRPC ({e}); creating the account offline");
                    None
                }
            }
        }
        _ => None,
    };
    let wallet = match bound {
        Some((root, leaves)) => {
            Wallet::generate_at(&mut rng, root, HistoryPoint::at_leaf_count(leaves))
        }
        None => Wallet::generate(&mut rng),
    };
    write_keyfile(keyfile, &wallet.to_keyfile())?;
    println!("wallet created at {}", keyfile.display());
    println!("  address:  {}", hex::encode(wallet.address().to_bytes()));
    println!("  identity: {}", hex::encode(wallet.identity()));
    match bound {
        // A real root, but an empty ledger: bound, yet with no history behind it.
        Some((_, 0)) => println!(
            "  ledger:   bound at the empty ledger — a first spend proves uniqueness over all \
             history"
        ),
        Some((_, leaves)) => println!("  ledger:   bound at {leaves} history leaves"),
        None => println!(
            "  ledger:   none (created offline) — a first spend proves uniqueness over all history"
        ),
    }
    Ok(())
}

fn address(keyfile: &Path, new: bool, index: Option<u32>) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;
    let address = match (new, index) {
        (true, _) => {
            let address = wallet.new_address();
            // The issued counter is what makes this address recoverable from the
            // seed alone, so it has to be persisted before we hand it out.
            write_keyfile(keyfile, &wallet.to_keyfile())?;
            address
        }
        (false, Some(index)) => {
            if index >= wallet.addresses_issued() {
                anyhow::bail!(
                    "index {index} has not been issued (issued: 0..{}); use `address --new`",
                    wallet.addresses_issued()
                );
            }
            wallet.address_at(index)
        }
        (false, None) => wallet.address(),
    };
    println!("{}", hex::encode(address.to_bytes()));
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

#[allow(clippy::too_many_arguments)]
async fn send(
    publisher: &str,
    vrpc: Option<&str>,
    validator: Option<&str>,
    archive: Option<&str>,
    window: Option<u32>,
    keyfile: &Path,
    to: &str,
    amount: u64,
) -> anyhow::Result<()> {
    if amount == 0 {
        anyhow::bail!("--amount must be greater than 0");
    }
    let recipient = parse_address(to)?;
    let mut wallet = load_wallet(keyfile)?;

    // With a vRPC configured, advance the wallet's trusted anchor first — that
    // both binds a genesis account's ephemeral key (which is a function of the
    // ledger accumulator, so the nullifier does not exist before it) and gives
    // the sigil a root proven to succeed the one we already trusted — then
    // check the resulting nullifier's uniqueness against that same root.
    let (coin, tx) = match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = parse_validator(validator)?;
            let client = VrpcClient::new(vrpc);

            // Any non-inclusion query serves as the root/leaf-count source; the
            // upcoming nullifier is the natural one to ask about, and stays
            // correct unless binding the genesis anchor rotates it below.
            let root_probe = client.non_inclusion(&wallet.next_nullifier()).await?;
            if root_probe.signed_root.checked_root(&validator).is_none() {
                anyhow::bail!("vRPC returned a root not signed by the pinned validator");
            }
            let (root, history_leaves) = (root_probe.signed_root.root, root_probe.history_leaves);
            advance_anchor(&mut wallet, vrpc, archive, root, history_leaves).await?;

            // Consult the vRPC to sanity-check the (now final) nullifier is
            // unspent. The proof is NOT attached to the transaction — in the
            // real protocol its uniqueness is folded into the client PCD, and
            // the publisher enforces uniqueness from its own consensus view.
            let nullifier = wallet.next_nullifier();
            let proof = if nullifier == root_probe.nullifier {
                root_probe
            } else {
                // The genesis anchor bound just now, rotating the key.
                client.non_inclusion(&nullifier).await?
            };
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
            // `window` is the wallet's own copy of the protocol constant `B`.
            // `proof.window_blocks` is wire data: a larger value there would
            // make a *gapped* tiling look contiguous.
            check_lifetime_uniqueness(&wallet, vrpc, archive, &validator, history_leaves, window)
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
    let code = CoinCode::new(&coin, tx.sigil.nullifier());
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
    recipient: Option<&str>,
    amount: Option<u64>,
    nullifier: Option<&str>,
) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;

    // The handoff arrives either as one coin code or as individual flags. The
    // recipient is part of it either way — it is the sender's statement of who
    // the coin is for, and `wallet.receive` below checks it against this
    // wallet's own address. Never substitute our own address here: that would
    // make any leaked code claimable by whoever holds it.
    let code = match coin {
        Some(code) => code.parse::<CoinCode>().context("--coin")?,
        None => CoinCode {
            identifier: parse_hash32(identifier.context("--coin or --identifier is required")?)
                .context("--identifier")?,
            recipient: parse_hash32(recipient.context(
                "--coin or --recipient is required: the coin's payee is the sender's to state, \
                 not the receiver's — ask the sender for the `--coin` code their `send` printed",
            )?)
            .context("--recipient")?,
            amount: amount.context("--coin or --amount is required")?,
            nullifier: parse_hash32(nullifier.context("--coin or --nullifier is required")?)
                .context("--nullifier")?,
        },
    };
    let (amount, nullifier) = (code.amount, code.nullifier);

    // Verify the sender's transition landed on the ledger before crediting,
    // when a vRPC and a validator key to pin its proofs to are configured.
    match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = parse_validator(validator)?;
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

    // The coin as the *sender* addressed it. `receive` rejects it with
    // `WrongRecipient` unless it is payable to this wallet.
    wallet
        .receive(&code.coin())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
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

/// Prove the upcoming nullifier has never been spent over the *whole lifetime*
/// of the wallet's current ephemeral key, not just over the consensus window
/// `B` the publisher enforces.
///
/// The range runs from [`Wallet::range_anchor_leaves`] — the point that key came
/// into existence, which the wallet knows from its own verified anchor history,
/// widened to the first leaf for a cold-generated account — to `tip_leaves`. The
/// anchor is never taken from a server: that is what stops the range being
/// shrunk to nothing (see [`Wallet::verify_lifetime_uniqueness`]). Tiles come
/// from the vRPC while the span is inside its retention `B'`, else from the
/// archive, which retains everything.
///
/// `window_blocks` is the caller's **own** copy of the protocol constant `B`
/// (`--window` / the config's `window`), never the width echoed in a response:
/// tiles are only gap-free at the true `B`, so a larger value would accept a
/// range with holes in it. Without it configured the check is skipped rather
/// than run unsoundly.
///
/// Only a genuinely empty ledger has no lifetime to range over; that is
/// reported, not treated as a failure. Note the guard is on the *ledger*, not on
/// the wallet's anchor: a cold-generated account ranges over all history rather
/// than skipping the check.
async fn check_lifetime_uniqueness(
    wallet: &Wallet,
    vrpc: &str,
    archive: Option<&str>,
    validator: &XOnlyPublicKey,
    tip_leaves: u64,
    window_blocks: Option<u32>,
) -> anyhow::Result<()> {
    let tip = HistoryPoint::at_leaf_count(tip_leaves);
    let Some(window_blocks) = window_blocks else {
        println!(
            "  lifetime:   skipped — set `window` (the consensus B) in the config or --window \
             to check uniqueness beyond the window"
        );
        return Ok(());
    };
    let from = wallet.range_anchor();
    if tip < from {
        println!(
            "  lifetime:   skipped — the ledger has no history to range over yet \
             (window B={window_blocks} uniqueness only)"
        );
        return Ok(());
    }
    let nullifier = wallet.next_nullifier();
    let (range, source) = match VrpcClient::new(vrpc)
        .range_non_inclusion(&nullifier, from, tip)
        .await?
    {
        Some(range) => (range, "vRPC"),
        None => {
            let archive = archive.context(
                "the vRPC has pruned the range needed to prove lifetime uniqueness; configure \
                 --archive for the full-history fallback",
            )?;
            let range = ArchiveClient::new(archive)
                .range_non_inclusion(&nullifier, from, tip)
                .await?
                .context("the archive could not tile the lifetime range for this nullifier")?;
            (range, "archive")
        }
    };
    wallet
        .verify_lifetime_uniqueness(&range, validator, tip, window_blocks)
        .map_err(|e| anyhow::anyhow!("{e} — not publishing"))?;
    println!(
        "  lifetime:   nullifier unspent across leaves {from}..={tip} \
         ({} tiles, via {source})",
        range.range.tiles.len(),
    );
    Ok(())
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
