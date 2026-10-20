//! A CLI wallet over a real account: mint a balance, send coins (which debit
//! the balance and publish the account-state transition), and receive coins.
//!
//! ```text
//! wallet init                                  # create an account
//! wallet address [--new｜--index N]             # show a payment request
//!   (a bech32m `tscsv1…`/`rscsv1…` string naming a receiving address and,
//!    with --courier configured, the courier to deliver to; --amount and
//!    --memo add those. --new issues a fresh diversified address; addresses
//!    are unlinkable, so give each payer its own)
//! wallet mint --amount 10                       # bootstrap a balance (no bridge yet)
//! wallet send --to <request> [--amount 3]       # pay: debit, emit a coin (offline)
//!   (a payment request, or a bare 64-hex address; --amount is required
//!    unless the request names one)
//! wallet finalise                               # sign and publish one sigil over every payment since the last ratchet
//!   (with --vrpc/--validator/--validator-url, advances the anchor, checks
//!    the nullifier is unspent over the window B, and proves it unspent over
//!    the whole lifetime of the current key; --archive covers spans past the
//!    vRPC's retention)
//! wallet ratchet                                # ratchet on the publication
//!   (via a verified inclusion proof for its nullifier and a consistency
//!    proof from the wallet's ledger state to the publication root)
//! wallet coin-proof <code>                      # the coin proof to hand the payee
//!   (after the ratchet: the timed coin, this account's validity proof, and
//!    the chain from the coin's time to the account's anchor)
//! wallet receive <proof>                        # ingest a coin someone sent you
//!   (only a coin proof is accepted; the coin names its payee, and one
//!    addressed to another wallet is refused. The sender's anchor is checked
//!    against --vrpc's root as --validator-url attests it, and the coin's
//!    time placed in this wallet's history before it is credited)
//! wallet balance
//! wallet history                                # every payment sent and coin received
//! wallet mnemonic                               # the 12 backup words
//! wallet status                                 # query the publisher
//! ```
//!
//! `ratchet` delivers every confirmed payment's proof not yet delivered to the
//! courier its request named, and `coin-proof --deliver` retries a delivery;
//! a payment to a request without a courier, or to a bare address, is handed
//! over with `coin-proof`. The configured `--courier` is this wallet's own:
//! `address` names it in requests, and `receive` without a proof pulls every
//! issued address's mailbox from it.
//!
//! Proofs come unsigned from `--vrpc` and `--archive`, which anyone can run.
//! The root each one verifies under is attested at `--validator-url`, the
//! one service holding the key `--validator` pins.
//!
//! The account state (seed, balance, coins) is persisted to `--keyfile`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Args, Subcommand};

use secp256k1::XOnlyPublicKey;

use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{StateRoot, mmr::MmrConsistencyProof};
use glass_core::parameters::{B, check_window};
use glass_core::relations::exclusion::ExclusionEvidence;
use glass_core::resource::value::Value;
use glass_core::transaction::Transaction;
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse};
use glass_node::config::Config;
use glass_wallet::archive::ArchiveClient;
use glass_wallet::courier::CourierClient;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::validator::ValidatorClient;
use glass_wallet::vrpc::VrpcClient;
use glass_wallet::{CoinCode, CoinProof, Direction, PublisherClient, Transfer, Wallet};

#[derive(Args, Debug)]
pub struct WalletArgs {
    /// The shared `glass_coins.toml` config file (see the `config` module):
    /// the wallet reads the top level plus `[wallet]`, and derives its
    /// service endpoints from the `[publisher]`/`[vrpc]`/`[archive]`
    /// sections. CLI flags win; `glass_coins.toml` in the current directory
    /// is used when `--config` is not given.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Publisher REST endpoint [default: http://127.0.0.1:8080].
    #[arg(long)]
    publisher: Option<String>,
    /// vRPC REST endpoint: where proofs are fetched. It is untrusted; the
    /// root a proof verifies under is attested at `--validator-url`.
    #[arg(long)]
    vrpc: Option<String>,
    /// The validator's x-only pubkey (hex, 32 bytes) to pin signed roots to.
    #[arg(long)]
    validator: Option<String>,
    /// Validator REST endpoint: where the roots proofs verify under are
    /// attested.
    #[arg(long)]
    validator_url: Option<String>,
    /// The uniqueness window `B`, overriding `window` in the config file. Only
    /// set this to talk to a network running a different `B`.
    #[arg(long)]
    window: Option<u32>,
    /// Archive REST endpoint. Optional fallback for inclusion lookups
    /// (`receive`, `ratchet`) when a nullifier has expired from the vRPC's
    /// window: the archive proves inclusion over the full history.
    #[arg(long)]
    archive: Option<String>,
    /// This wallet's courier: named in its payment requests, and where
    /// `receive` pulls from. Payments are delivered to the courier of the
    /// request they paid.
    #[arg(long)]
    courier: Option<String>,
    /// Path to the wallet keyfile [default: .data/wallet.bin].
    #[arg(long)]
    keyfile: Option<PathBuf>,
    /// The DA chain's block explorer (e.g. https://mutinynet.com): `history`,
    /// `ratchet` and `receive` link the transactions carrying the sigils.
    #[arg(long)]
    explorer: Option<String>,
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
    /// vRPC's current root when one is configured and reachable, else the
    /// ledger's genesis root. Binding a later root only shortens the
    /// lifetime-uniqueness range a first spend has to prove.
    Init,
    /// Print a payment request for a receiving address.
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
        /// Ask for this amount.
        #[arg(long)]
        amount: Option<u64>,
        /// A note for the payer.
        #[arg(long)]
        memo: Option<String>,
    },
    /// Print the account balance.
    Balance,
    /// Credit the balance out of thin air (bootstrap — no bridge yet).
    Mint {
        #[arg(long)]
        amount: u64,
    },
    /// Send a payment: debit the balance and emit a coin for the recipient.
    ///
    /// Offline. The coin is not transferable until the account transition
    /// carrying it is finalised (`finalise`) and ratcheted on (`ratchet`);
    /// any number of payments can be sent first and finalised together.
    /// Refused while a finalisation is still awaiting its ratchet.
    Send {
        /// The payee's payment request, or a bare address (64 hex chars).
        #[arg(long)]
        to: String,
        /// Required unless the request names an amount.
        #[arg(long)]
        amount: Option<u64>,
    },
    /// Finalise the account state: sign one sigil over every payment sent
    /// since the last `ratchet` and submit it to the publisher. The key does
    /// not rotate until `ratchet` takes up the publication.
    ///
    /// With `--vrpc`, `--validator` and `--validator-url` the wallet first
    /// advances its trusted root and checks the transition's nullifier unspent, over the consensus
    /// window and over the key's whole lifetime. Without them the sigil is
    /// anchored at whatever root the wallet last trusted — the genesis root
    /// for an account that has never anchored, which consensus accepts only
    /// in the ledger's first `A` blocks. Refused while an earlier
    /// finalisation is still awaiting its ratchet.
    Finalise,
    /// Receive a coin someone sent to this account.
    ///
    /// Takes the sender's coin proof, from their `coin-proof`. Nothing less
    /// is accepted: a coin is credited only against a proof that its sender's
    /// account is valid, and only that account can produce one.
    ///
    /// The proof's anchor — the sender's — is checked to be a root
    /// `--validator` signed, or one such a root extends (`--vrpc`,
    /// `--validator-url`, `--archive` past the vRPC's retention); this wallet moves its own ledger
    /// state up to that root, places the coin's time in its history, and
    /// credits the coin.
    Receive {
        /// The sender's coin proof — either the string itself or the path to
        /// a file holding it.
        proof: Option<String>,
    },
    /// Assemble the coin proof for a ratcheted payment: the coin code, the
    /// coin's time, and this account's validity proof. Built from the keyfile
    /// when the coin was timed by the latest `ratchet`; a coin from an
    /// earlier one also needs `--vrpc` (or `--archive`) for the consistency
    /// proof chaining its time to the account's current anchor. A coin whose
    /// publication has not been ratcheted on has no time yet and cannot be
    /// proven.
    ///
    /// The proof is the only thing on stdout — what it proves is reported on
    /// stderr — so `coin-proof <code> > coin.proof` leaves a file the recipient
    /// passes straight to `receive`.
    CoinProof {
        /// The coin code printed by `send` — either the string itself or the
        /// path to a file holding it. Defaults to the last payment sent.
        coin: Option<String>,
        /// Deliver the proof to the courier the payment's request named.
        #[arg(long)]
        deliver: bool,
    },
    /// Ratchet the account on its last publication: fetch the verified
    /// inclusion proof for its nullifier (vRPC window, falling back to the
    /// archive's full history with `--archive`), prove the publication root
    /// extends the wallet's ledger state, and finalise — the account anchors
    /// there and the coins it sent take that root as their time.
    Ratchet,
    /// List every payment sent and coin received.
    History,
    /// Print the 12 backup words the wallet's keys derive from.
    Mnemonic,
    /// Query the publisher's status.
    Status,
}

pub fn run(args: WalletArgs) -> anyhow::Result<()> {
    let WalletArgs {
        config,
        publisher,
        vrpc,
        validator,
        validator_url,
        window,
        archive,
        courier,
        keyfile,
        explorer,
        command,
    } = args;
    // Precedence: CLI flag > config file (endpoints derive from the service
    // sections; see the `config` module) > built-in default.
    let file = Config::load(config.as_deref())?;
    let publisher = publisher
        .or(file.wallet_publisher())
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let vrpc = vrpc.or(file.wallet_vrpc());
    let archive = archive.or(file.wallet_archive());
    let courier = courier.or(file.wallet_courier());
    let validator_url = validator_url.or(file.wallet_validator());
    let validator = match validator.or(file.validator.pubkey) {
        Some(key) => Some(Pinned {
            key: parse_validator(&key)?,
            url: validator_url,
        }),
        None => None,
    };
    let window = window.or(file.window).unwrap_or(B);
    check_window(window)?;
    let keyfile = keyfile
        .or(file.wallet.keyfile)
        .unwrap_or_else(|| PathBuf::from(".data/wallet.bin"));
    let explorer = explorer.or(file.wallet.explorer);
    let chain = match file.da.as_deref() {
        Some("mutinynet") => Chain::Test,
        _ => Chain::Local,
    };
    match command {
        Commands::Init => tokio_block_on(init(vrpc.as_deref(), validator.as_ref(), &keyfile)),
        Commands::Address {
            new,
            index,
            amount,
            memo,
        } => address(&keyfile, new, index, chain, courier, amount, memo),
        Commands::Balance => balance(&keyfile),
        Commands::Mint { amount } => mint(&keyfile, amount),
        Commands::Send { to, amount } => send(&keyfile, chain, &to, amount),
        Commands::Finalise => tokio_block_on(finalise(
            &publisher,
            vrpc.as_deref(),
            validator.as_ref(),
            archive.as_deref(),
            window,
            &keyfile,
        )),
        Commands::Receive { proof } => tokio_block_on(receive(
            vrpc.as_deref(),
            validator.as_ref(),
            archive.as_deref(),
            courier.as_deref(),
            explorer.as_deref(),
            &keyfile,
            proof.as_deref(),
        )),
        Commands::CoinProof { coin, deliver } => {
            tokio_block_on(coin_proof(&keyfile, coin.as_deref(), deliver))
        }
        Commands::Ratchet => tokio_block_on(ratchet(
            vrpc.as_deref(),
            validator.as_ref(),
            archive.as_deref(),
            explorer.as_deref(),
            window,
            &keyfile,
        )),
        Commands::History => history(&keyfile, explorer.as_deref()),
        Commands::Mnemonic => mnemonic(&keyfile),
        Commands::Status => tokio_block_on(status(&publisher)),
    }
}

/// The validator a wallet pins: its key, and where it attests roots.
struct Pinned {
    key: XOnlyPublicKey,
    url: Option<String>,
}

impl Pinned {
    fn client(&self) -> anyhow::Result<ValidatorClient> {
        let url = self.url.as_deref().context(
            "--validator-url is required: a root has to be attested by the pinned validator",
        )?;
        Ok(ValidatorClient::new(url, self.key))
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

async fn init(
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    keyfile: &Path,
) -> anyhow::Result<()> {
    if keyfile.exists() {
        anyhow::bail!("keyfile already exists at {}", keyfile.display());
    }
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    // Best root the device can get, degrading quietly: a vRPC root the
    // validator attests, else the genesis root. An unreachable or unattested
    // vRPC is not fatal (see the `Init` doc comment); a validator pinned
    // without a URL is a configuration error.
    let bound = match (vrpc, validator) {
        (Some(vrpc), Some(validator)) => {
            let validator = validator.client()?;
            // The probe's attested root becomes the account's bound
            // accumulator and genesis anchor, where every later lifetime
            // range starts.
            match VrpcClient::new(vrpc)
                .non_inclusion(&Nullifier::RESERVED)
                .await
            {
                Ok(probe) => match validator.attest(&probe.root).await {
                    Ok(attested) => Some(attested.root()),
                    Err(e) => {
                        eprintln!("note: the vRPC's root is not attested ({e}); ignoring it");
                        None
                    }
                },
                Err(e) => {
                    eprintln!("note: could not reach the vRPC ({e}); creating the account offline");
                    None
                }
            }
        }
        _ => None,
    };
    let wallet = match bound {
        Some(root) => Wallet::generate_at(&mut rng, root),
        None => Wallet::generate(&mut rng),
    };
    write_keyfile(keyfile, &wallet.to_keyfile())?;
    println!("wallet created at {}", keyfile.display());
    println!("  address:  {}", hex::encode(wallet.address().to_bytes()));
    println!("  identity: {}", hex::encode(wallet.identity()));
    if let Some(mnemonic) = wallet.mnemonic() {
        println!("  mnemonic: {mnemonic}");
    }
    match bound {
        // A real root, but the ledger's first: bound with no history behind it.
        Some(root) if root == StateRoot::genesis() => println!(
            "  ledger:   bound at the genesis root — a first spend proves uniqueness over all \
             history"
        ),
        Some(root) => println!("  ledger:   bound at root {}", hex::encode(root.digest())),
        None => println!(
            "  ledger:   genesis root (created offline) — a first spend proves uniqueness over \
             all history"
        ),
    }
    Ok(())
}

/// Print a payment request for the receiving address chosen by
/// `new`/`index`, naming this wallet's courier.
fn address(
    keyfile: &Path,
    new: bool,
    index: Option<u32>,
    chain: Chain,
    courier: Option<String>,
    amount: Option<u64>,
    memo: Option<String>,
) -> anyhow::Result<()> {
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
    let request = PaymentRequest {
        courier,
        amount: amount.map(Value),
        memo,
        ..PaymentRequest::new(chain, address)
    };
    println!("{}", request.encode()?);
    Ok(())
}

fn balance(keyfile: &Path) -> anyhow::Result<()> {
    println!("{}", load_wallet(keyfile)?.balance().0);
    Ok(())
}

fn history(keyfile: &Path, explorer: Option<&str>) -> anyhow::Result<()> {
    let wallet = load_wallet(keyfile)?;
    if wallet.history().is_empty() {
        println!("no transfers yet");
    }
    for t in wallet.history() {
        let when = t.timestamp.map_or("-".to_string(), |ts| ts.to_string());
        let (dir, sign) = match t.direction {
            Direction::Sent => ("sent", "-"),
            Direction::Received => ("received", "+"),
        };
        println!(
            "{:>3}  {when:>10}  {dir:<8} {sign}{:<8} {:<9} {}",
            t.id,
            t.amount.0,
            format!("{:?}", t.status).to_lowercase(),
            hex::encode(t.counterparty.to_bytes()),
        );
        if let Some(link) = publication_link(t, explorer) {
            println!("{:>3}  {link}", "");
        }
    }
    Ok(())
}

/// A transfer's DA transaction: its explorer page when one is configured,
/// else the bare txid.
fn publication_link(t: &Transfer, explorer: Option<&str>) -> Option<String> {
    match explorer {
        Some(explorer) => t.explorer_url(explorer),
        None => t.txid.clone(),
    }
}

fn mnemonic(keyfile: &Path) -> anyhow::Result<()> {
    match load_wallet(keyfile)?.mnemonic() {
        Some(mnemonic) => println!("{mnemonic}"),
        None => anyhow::bail!("this wallet was built from a raw seed and has no mnemonic"),
    }
    Ok(())
}

/// Unix seconds now, for the history's timestamps.
fn unix_now() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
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

/// Send a payment: the outgoing-coin transition alone. The coin code it
/// prints is the sender's own handle on the coin, for `coin-proof` once the
/// payment has been finalised and ratcheted on.
fn send(keyfile: &Path, chain: Chain, to: &str, amount: Option<u64>) -> anyhow::Result<()> {
    let request = PaymentRequest::parse(to, chain)?;
    let amount = match (amount, request.amount) {
        (Some(amount), Some(asked)) if amount != asked.0 => {
            anyhow::bail!("the request asks for {}, not {amount}", asked.0)
        }
        (Some(amount), _) => amount,
        (None, Some(asked)) => asked.0,
        (None, None) => anyhow::bail!("--amount is required: the request names no amount"),
    };
    let mut wallet = load_wallet(keyfile)?;
    let coin = wallet
        .send(request.address, Value(amount))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    wallet.stamp_last_transfer(unix_now());
    wallet.route_last_transfer(request.courier.clone());
    write_keyfile(keyfile, &wallet.to_keyfile())?;

    println!("payment sent");
    println!("  to:        {}", hex::encode(request.address.to_bytes()));
    println!("  amount:    {amount}");
    match &request.courier {
        Some(courier) => println!("  courier:   {courier} (the ratchet delivers the proof there)"),
        None => println!("  courier:   none — hand the payee the `coin-proof` yourself"),
    }
    if let Some(memo) = &request.memo {
        println!("  memo:      {memo}");
    }
    println!("  balance:   {}", wallet.balance().0);
    println!(
        "  nullifier (on next finalise): {}",
        wallet.next_nullifier()
    );
    println!();
    let code = CoinCode::new(&coin);
    println!("coin code — keep it: once `finalise` and `ratchet` have run,");
    println!("`coin-proof <code>` produces the proof to hand the recipient:");
    println!("  {code}");
    Ok(())
}

/// Finalise the account state: one sigil over it, every pending payment
/// included, submitted to the publisher.
///
/// A state is signed once. A sigil still pending from an earlier attempt is
/// resent unchanged; only if the publisher answers that its anchor has gone
/// stale — no block will ever accept it — does the wallet prove it dead
/// against the validator's root, drop it, and sign afresh, all in this one
/// command.
async fn finalise(
    publisher: &str,
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    archive: Option<&str>,
    window: u32,
    keyfile: &Path,
) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;
    let client = PublisherClient::new(publisher);
    let mut resigned = false;
    let tx = loop {
        let tx = match wallet.pending_transaction() {
            // An earlier attempt signed this sigil and could not confirm the
            // publisher took it: send exactly that sigil again. Nothing else
            // can be signed while it is pending, so no second sigil is ever
            // alive under its key.
            Some(tx) => {
                println!("resubmitting the pending finalisation");
                tx
            }
            None => {
                let tx = sign_fresh(&mut wallet, vrpc, validator, archive, window).await?;
                // Persisted before it is submitted: whatever the publisher
                // answers, this is the one sigil this state ever signs, and a
                // retry resends it from the keyfile.
                write_keyfile(keyfile, &wallet.to_keyfile())?;
                tx
            }
        };
        match client.submit(&tx).await {
            Ok(()) => break tx,
            // The publisher already holds a sigil under this nullifier —
            // queued, or in a bundle it sent to the DA layer. The wallet's is
            // the only one it ever signed, so that is this sigil, taken on an
            // earlier attempt whose answer was lost.
            Err(e) if e.is_already_submitted() => {
                println!("note: the publisher already holds this finalisation");
                break tx;
            }
            // The publisher has not seen the root the sigil anchors at — it
            // is behind the vRPC that signed it. Nothing is wrong with the
            // sigil; it stays pending and is resent later.
            Err(e) if e.is_unknown_anchor() => {
                anyhow::bail!(
                    "the publisher has not yet scanned the block the sigil's anchor names; the \
                     finalisation stays pending — run `finalise` again once it has caught up"
                );
            }
            // The sigil's anchor is older than the ledger's last `A` roots:
            // no block will take it. Prove that for ourselves, drop it, and
            // sign the same state afresh — once.
            Err(e) if e.is_stale_anchor() && !resigned => {
                println!("the pending finalisation's anchor has gone stale; re-signing");
                abandon_dead_finalisation(&mut wallet, vrpc, validator, archive, window).await?;
                write_keyfile(keyfile, &wallet.to_keyfile())?;
                resigned = true;
            }
            // Anything else: the sigil stays pending in the keyfile, and the
            // next `finalise` resends it.
            Err(e) => return Err(e.into()),
        }
    };

    println!("state finalised and published");
    println!("  nullifier: {}", tx.sigil.nullifier());
    println!("  balance:   {}", wallet.balance().0);
    println!("run `ratchet` once it lands; the coins it carries are transferable after that");
    Ok(())
}

/// Sign the state as it stands, after proving the next nullifier unspent
/// over the key's lifetime and moving onto the root that range reaches, so
/// the sigil anchors where its exclusion evidence was checked; the range is
/// kept with the sigil for the ratchet relation. The range's last tile is the current window's own non-inclusion,
/// so it is the one uniqueness check made; the proof is NOT attached to the
/// transaction — in the real protocol its uniqueness is folded into the
/// client PCD, and the publisher enforces uniqueness from its own consensus
/// view.
async fn sign_fresh(
    wallet: &mut Wallet,
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    archive: Option<&str>,
    window: u32,
) -> anyhow::Result<Transaction> {
    let (Some(vrpc), Some(validator)) = (vrpc, validator) else {
        anyhow::bail!("--vrpc, --validator and --validator-url are required to finalise");
    };
    let validator = validator.client()?;
    let range = check_lifetime_uniqueness(wallet, vrpc, archive, &validator, window).await?;
    wallet.finalise(range).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Prove the pending sigil can never land and drop it
/// ([`Wallet::abandon_dead_finalisation`]): a lifetime range for its
/// nullifier from the sigil's own anchor to a root the validator attests
/// shows both that it has not landed and how far the anchor has fallen
/// behind. Tiles come from the vRPC within its retention, else the archive.
async fn abandon_dead_finalisation(
    wallet: &mut Wallet,
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    archive: Option<&str>,
    window: u32,
) -> anyhow::Result<()> {
    let (Some(vrpc), Some(validator)) = (vrpc, validator) else {
        anyhow::bail!(
            "the pending finalisation's anchor has gone stale; --vrpc and --validator are \
             required to prove it can no longer land before re-signing"
        );
    };
    let validator = validator.client()?;
    let sigil = *wallet
        .pending_sigil()
        .context("no finalisation is pending")?;
    let (nullifier, anchor) = (sigil.nullifier(), StateRoot(sigil.anchor));
    let range = match VrpcClient::new(vrpc)
        .range_non_inclusion(&nullifier, &anchor)
        .await?
    {
        Some(range) => range,
        None => ArchiveClient::new(archive.context(
            "the vRPC cannot range from the pending sigil's anchor; configure --archive",
        )?)
        .range_non_inclusion(&nullifier, &anchor)
        .await?
        .context("the archive could not range from the pending sigil's anchor")?,
    };
    let attested = validator.attest(&range.root).await?;
    wallet
        .abandon_dead_finalisation(&attested, &range, window)
        .map_err(|e| anyhow::anyhow!("{e} — not re-signing"))
}

/// The message for a command that would change the account while a
/// finalisation awaits `ratchet`.
fn glass_publication_pending() -> String {
    glass_wallet::WalletError::PublicationPending.to_string()
}

/// The spec's coin proof for a ratcheted payment: the coin code, the coin's
/// time, and this account's validity proof at its current anchor. A coin
/// timed by the latest `ratchet` needs the keyfile alone; one from an
/// earlier ratchet also needs the consistency proof from its time to
/// the current anchor, fetched from the vRPC (archive beyond its retention)
/// and checked by the wallet before it is carried.
async fn coin_proof(keyfile: &Path, coin: Option<&str>, deliver: bool) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;
    let code: CoinCode = match coin {
        Some(coin) => read_handoff(coin)?.parse().context("the coin code")?,
        None => wallet
            .history()
            .iter()
            .rev()
            .find(|t| t.direction == Direction::Sent)
            .context("no payment sent yet")?
            .coin_code(),
    };
    let client = if deliver {
        let courier = wallet
            .history()
            .iter()
            .find(|t| t.direction == Direction::Sent && t.coin == code.identifier)
            .and_then(|t| t.courier.clone())
            .context("this payment's request named no courier: hand the proof over yourself")?;
        Some(CourierClient::new(courier))
    } else {
        None
    };
    let proof = wallet.coin_proof(&code).map_err(|e| {
        anyhow::anyhow!("{e}: a coin proof needs the payment on the ledger — see `ratchet`")
    })?;
    eprintln!(
        "coin proof for {} to {}",
        code.amount,
        hex::encode(code.recipient)
    );
    eprintln!("  coin's time:    {}", hex::encode(proof.time().digest()));
    eprintln!(
        "  account anchor: {}",
        hex::encode(proof.account.anchor.digest())
    );
    // Only the proof goes to stdout: `coin-proof … > coin.proof` then leaves a
    // file that is exactly the handoff, which `receive` takes by path.
    eprintln!();
    eprintln!(
        "the proof itself is on stdout — hand the recipient that string, or the file you \
         redirected it into (they run `receive <proof|file>`)"
    );
    println!("{proof}");
    if let Some(client) = client {
        let delivered = client.deliver(&proof).await?;
        mark_delivered(&mut wallet, &proof.coin.identifier);
        write_keyfile(keyfile, &wallet.to_keyfile())?;
        eprintln!(
            "{}",
            if delivered.new {
                "delivered to the courier"
            } else {
                "the courier already holds this proof"
            }
        );
    }
    Ok(())
}

/// A handoff given literally or as the path of a file holding it — what
/// `send`/`coin-proof` leave behind when their output is redirected.
fn read_handoff(s: &str) -> anyhow::Result<String> {
    Ok(match Path::new(s).is_file() {
        true => fs::read_to_string(s)
            .with_context(|| format!("reading the handoff from {s}"))?
            .trim()
            .to_owned(),
        false => s.to_owned(),
    })
}

fn require_courier(courier: Option<&str>) -> anyhow::Result<&str> {
    courier.context("no courier configured: pass --courier or set [wallet] courier")
}

/// Record that the courier holds the proof of the sent coin `identifier`.
fn mark_delivered(wallet: &mut Wallet, identifier: &[u8; 32]) {
    if let Some(id) = wallet
        .history()
        .iter()
        .find(|t| t.direction == Direction::Sent && &t.coin == identifier)
        .map(|t| t.id)
    {
        wallet.mark_delivered(id);
    }
}

/// Receive a coin: verify the sender's coin proof, attest its anchor, place
/// the coin's time in this wallet's history, and credit it.
// Open question (maintainer): should the wallet own its service endpoints
// (vrpc/validator/archive), possibly persisted in the keyfile, instead of
// threading them per-call?
async fn receive(
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    archive: Option<&str>,
    courier: Option<&str>,
    explorer: Option<&str>,
    keyfile: &Path,
    proof: Option<&str>,
) -> anyhow::Result<()> {
    let client = if proof.is_none() {
        Some(CourierClient::new(require_courier(courier)?))
    } else {
        None
    };
    let mut wallet = load_wallet(keyfile)?;
    anyhow::ensure!(!wallet.ratchet_pending(), "{}", glass_publication_pending());
    let validator =
        validator.context("--validator is required: a coin is credited only against a proof")?;
    if let Some(proof) = proof {
        let proof: CoinProof = read_handoff(proof)?.parse().context(
            "the handoff is not a coin proof — ask the sender for their `coin-proof` output; a \
             bare coin code is not enough to credit a coin",
        )?;
        let amount = credit(&mut wallet, vrpc, archive, validator, &proof).await?;
        write_keyfile(keyfile, &wallet.to_keyfile())?;
        println!("received {amount}; balance is now {}", wallet.balance().0);
        print_sender_publication(&wallet, explorer);
        return Ok(());
    }
    let client = client.expect("courier resolved for a pull");
    let mut received = 0;
    for index in 0..wallet.addresses_issued() {
        let address = wallet.address_at(index);
        for entry in client.list(&address).await? {
            let proof = match client.fetch(&address, &entry.id).await {
                Ok(Some(proof)) => proof,
                Ok(None) => continue,
                Err(e) => {
                    eprintln!("skipped {}: {e}", hex::encode(entry.id));
                    continue;
                }
            };
            if wallet.has_received(&proof.coin.identifier) {
                continue;
            }
            let snapshot = wallet.clone();
            match credit(&mut wallet, vrpc, archive, validator, &proof).await {
                Ok(amount) => {
                    write_keyfile(keyfile, &wallet.to_keyfile())?;
                    received += 1;
                    println!(
                        "received {amount} from the courier; balance is now {}",
                        wallet.balance().0
                    );
                    print_sender_publication(&wallet, explorer);
                }
                Err(e) => {
                    wallet = snapshot;
                    eprintln!("skipped {}: {e}", hex::encode(entry.id));
                }
            }
        }
    }
    if received == 0 {
        println!("nothing new at the courier");
    }
    Ok(())
}

async fn credit(
    wallet: &mut Wallet,
    vrpc: Option<&str>,
    archive: Option<&str>,
    validator: &Pinned,
    proof: &CoinProof,
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        proof.verify(),
        "the sender's account validity proof failed verification — not crediting"
    );
    println!(
        "  verified: the sender's coin proof (coin's time {}, account anchor {})",
        hex::encode(proof.time().digest()),
        hex::encode(proof.account.anchor.digest())
    );

    // The sender's anchor has to be a root the validator stands behind. That
    // is settled here, outside the relations, by its attestation — and this
    // wallet moves up to the attested root that settled it.
    attest_anchor(wallet, vrpc, archive, validator, proof).await?;

    // Then the coin's own time has to sit in this wallet's history — the
    // incoming-coin relation's tie, which `receive_proof` makes hash-only
    // from the consistency proof fetched here.
    let tie = place_coin_time(wallet, vrpc, archive, proof).await?;

    let amount = proof.coin.amount.0;
    // The coin as the *sender* addressed it. `receive_proof` rejects it with
    // `WrongRecipient` unless it is payable to this wallet.
    wallet.receive_proof(proof, &tie)?;
    wallet.stamp_last_transfer(unix_now());
    // The sender's publication at the coin's time: the block that root came
    // out of, when it carries one transaction. A link only, so a node that
    // cannot answer leaves it out.
    if let Some(vrpc) = vrpc {
        let block = match VrpcClient::new(vrpc).publications_at(&proof.time()).await {
            Ok(Some(block)) => Some(block),
            _ => match archive {
                Some(archive) => ArchiveClient::new(archive)
                    .publications_at(&proof.time())
                    .await
                    .ok()
                    .flatten(),
                None => None,
            },
        };
        if let Some([txid]) = block.as_ref().map(|b| b.txids.as_slice()) {
            wallet.link_last_transfer(txid.clone());
        }
    }
    Ok(amount)
}

fn print_sender_publication(wallet: &Wallet, explorer: Option<&str>) {
    if let Some(link) = wallet
        .last_transfer()
        .and_then(|t| publication_link(t, explorer))
    {
        println!("  sender's publication: {link}");
    }
}

/// Check the coin's anchor is a root the validator stands behind, and bring
/// the wallet's ledger state up to a root that contains it.
///
/// Nothing to do when the anchor is the very root this wallet already
/// trusts. Otherwise the vRPC's current root, attested by the validator,
/// must be the anchor or provably extend it ([`AccountValidityProof::anchor_is_attested`]), and the
/// wallet then advances onto that same root by its own consistency proof, so
/// the receiving relation's tie between the coin's anchor and the account's
/// ledger state holds in whichever direction.
///
/// [`AccountValidityProof::anchor_is_attested`]: glass_core::relations::state_transition::AccountValidityProof::anchor_is_attested
async fn attest_anchor(
    wallet: &mut Wallet,
    vrpc: Option<&str>,
    archive: Option<&str>,
    validator: &Pinned,
    proof: &CoinProof,
) -> anyhow::Result<()> {
    let anchor = proof.account.anchor;
    if wallet.ledger_state() == anchor {
        println!("  anchor: the root this wallet already trusts");
        return Ok(());
    }
    let vrpc = vrpc.context(
        "--vrpc is required: the coin's anchor is not the root this wallet trusts, so it has \
         to be checked against a validator-signed root that extends it",
    )?;
    let client = VrpcClient::new(vrpc);
    // Any non-inclusion query serves as a root probe; the reserved all-zero
    // nullifier asks nothing about this wallet's keys.
    let probe = client.non_inclusion(&Nullifier::RESERVED).await?;
    let tip = validator.client()?.attest(&probe.root).await?;
    let tip_root = tip.root();
    let consistency = match tip_root == proof.account.anchor {
        true => MmrConsistencyProof::identity(),
        false => {
            fetch_consistency(vrpc, archive, &proof.account.anchor, &tip_root)
                .await?
                .proof
        }
    };
    anyhow::ensure!(
        proof.account.anchor_is_attested(&tip, &consistency),
        "the sender's anchor is neither a root the validator attested nor one it extends — not \
         crediting"
    );
    println!(
        "  anchor: attested by the validator's root {}",
        hex::encode(tip_root.digest())
    );
    advance_anchor(wallet, vrpc, archive, tip_root).await
}

/// The consistency proof [`Wallet::receive_proof`] needs to place the coin's
/// time in this wallet's history: from the coin's time up to the wallet's
/// own ledger state, or the identity when the wallet already sits at the
/// coin's time. [`Wallet::receive_proof`] also takes a proof the other way,
/// for a wallet behind the coin's time, but [`attest_anchor`] has just moved
/// this one to a root that extends the sender's anchor, which extends the
/// coin's, so the fetch is the only direction the tie can need here.
async fn place_coin_time(
    wallet: &Wallet,
    vrpc: Option<&str>,
    archive: Option<&str>,
    proof: &CoinProof,
) -> anyhow::Result<MmrConsistencyProof> {
    if wallet.ledger_state() == proof.time() {
        println!("  coin's time: the root this wallet already trusts");
        return Ok(MmrConsistencyProof::identity());
    }
    let vrpc = vrpc.context(
        "--vrpc is required: the coin's time is not the root this wallet trusts, so it has to \
         be placed in this wallet's history by a consistency proof",
    )?;
    let consistency =
        fetch_consistency(vrpc, archive, &proof.time(), &wallet.ledger_state()).await?;
    println!("  coin's time: placed within this wallet's history");
    Ok(consistency.proof)
}

/// A root-consistency proof from root `from` to root `to`, addressed by the
/// roots themselves: from the vRPC while both are within its retention
/// `B'`, else from the archive (`--archive`), which retains everything. The
/// server looks the roots' points up; the wallet never needs them.
async fn fetch_consistency(
    vrpc: &str,
    archive: Option<&str>,
    from: &StateRoot,
    to: &StateRoot,
) -> anyhow::Result<RootConsistencyResponse> {
    if let Some(response) = VrpcClient::new(vrpc)
        .root_consistency_between(from, to)
        .await?
    {
        eprintln!("  consistency: chained via vRPC");
        return Ok(response);
    }
    let archive = archive.context(
        "the vRPC does not have both roots in its history; configure --archive for the \
         full-history fallback",
    )?;
    let response = ArchiveClient::new(archive)
        .root_consistency_between(from, to)
        .await?
        .context(
            "the archive could not chain the two roots: one is not in its history, or they are \
             not in order",
        )?;
    eprintln!("  consistency: chained via archive (beyond vRPC retention)");
    Ok(response)
}

/// Advance the wallet's trusted ledger state to `new_root`, verifying it is
/// an append-only successor of the one held. An unchanged root needs no
/// proof; otherwise a root-consistency proof is fetched
/// ([`fetch_consistency`]). Persistence is the caller's.
async fn advance_anchor(
    wallet: &mut Wallet,
    vrpc: &str,
    archive: Option<&str>,
    new_root: StateRoot,
) -> anyhow::Result<()> {
    let consistency = if wallet.ledger_state() == new_root {
        MmrConsistencyProof::identity()
    } else {
        fetch_consistency(vrpc, archive, &wallet.ledger_state(), &new_root)
            .await?
            .proof
    };
    wallet
        .update_ledger_state(new_root, &consistency)
        .map_err(|e| {
            anyhow::anyhow!(
                "{e} — the server's root does not provably extend this wallet's last-trusted root; \
             not trusting it"
            )
        })
}

/// Prove the upcoming nullifier unspent over the whole lifetime of the
/// wallet's current ephemeral key — from the account's anchor
/// ([`Wallet::anchor`]) to the tip — and move the wallet onto the attested
/// root the range reaches, so the sigil it is about to sign anchors at the
/// root its exclusion evidence was checked under. The range's last tile is
/// the current window's own non-inclusion, so this is also the window check.
///
/// Tiles come from the vRPC while the span is within its retention `B'`,
/// else from the archive.
///
/// Every ledger has at least its genesis leaf to range over, so a range
/// always exists; a vRPC that cannot serve it has pruned past the anchor.
async fn check_lifetime_uniqueness(
    wallet: &mut Wallet,
    vrpc: &str,
    archive: Option<&str>,
    validator: &ValidatorClient,
    window_blocks: u32,
) -> anyhow::Result<RangeNonInclusionResponse> {
    let nullifier = wallet.next_nullifier();
    let anchor = wallet.anchor();
    let client = VrpcClient::new(vrpc);
    let (range, source) = match client.range_non_inclusion(&nullifier, &anchor).await? {
        Some(range) => (range, "vRPC"),
        None => {
            let archive = archive.context(
                "the vRPC has pruned the range needed to prove lifetime uniqueness; configure \
                 --archive for the full-history fallback",
            )?;
            let range = ArchiveClient::new(archive)
                .range_non_inclusion(&nullifier, &anchor)
                .await?
                .context("the archive could not tile the lifetime range for this nullifier")?;
            (range, "archive")
        }
    };
    let attested = validator.attest(&range.root).await?;
    wallet
        .verify_lifetime_uniqueness(&range, &attested, window_blocks)
        .map_err(|e| anyhow::anyhow!("{e} — not publishing"))?;
    // The range ends at the root the validator attested; the sigil anchors there.
    advance_anchor(wallet, vrpc, archive, attested.root()).await?;
    println!(
        "  lifetime:   nullifier unspent from the account's anchor to root {} ({} tiles, via \
         {source})",
        hex::encode(range.root.digest()),
        range.range.tiles.len(),
    );
    Ok(range)
}

/// Look up an inclusion proof for `nullifier`: the vRPC's window first,
/// then the archive's full history if one is configured. Returns the
/// response plus a human-readable provenance line, or `None` if neither
/// service holds the nullifier. Verification is the wallet's
/// ([`Wallet::ratchet`]).
async fn fetch_inclusion(
    vrpc: &str,
    archive: Option<&str>,
    nullifier: &Nullifier,
) -> anyhow::Result<Option<(InclusionResponse, String)>> {
    if let Some(proof) = VrpcClient::new(vrpc).inclusion(nullifier).await? {
        let provenance = format!(
            "vRPC retained block {}, served at tip {}",
            proof.block.height,
            proof.tip_height.map_or("none".into(), |h| h.to_string()),
        );
        return Ok(Some((proof, provenance)));
    }
    let Some(archive) = archive else {
        return Ok(None);
    };
    let Some(proof) = ArchiveClient::new(archive).inclusion(nullifier).await? else {
        return Ok(None);
    };
    let provenance = format!(
        "archive full history, served at tip {}",
        proof.tip_height.map_or("none".into(), |h| h.to_string()),
    );
    Ok(Some((proof, provenance)))
}

/// Ratchet on the last publication: the wallet-side counterpart of the
/// ratchet relation. The wallet
/// verifies the publication under the root the pinned validator attests —
/// that signature is the root of trust — and the consistency proof fetched here is what the
/// relation checks on top of it, that the publication root extends the
/// ledger state the wallet holds.
async fn ratchet(
    vrpc: Option<&str>,
    validator: Option<&Pinned>,
    archive: Option<&str>,
    explorer: Option<&str>,
    window: u32,
    keyfile: &Path,
) -> anyhow::Result<()> {
    let mut wallet = load_wallet(keyfile)?;
    let Some(nullifier) = wallet.last_nullifier() else {
        anyhow::bail!("nothing to ratchet on: this wallet has no finalisation pending");
    };
    let (Some(vrpc), Some(validator)) = (vrpc, validator) else {
        anyhow::bail!("--vrpc, --validator and --validator-url are required to ratchet");
    };
    let validator = validator.client()?;
    println!("ratcheting on nullifier {nullifier}");
    match fetch_inclusion(vrpc, archive, &nullifier).await? {
        Some((publication, provenance)) => {
            // The wallet holds the root its sigil was signed against, which
            // is before the sigil's block, so the advance onto the block's
            // root is a real gap and its consistency proof is fetched.
            let attested = validator.attest(&publication.root).await?;
            let published_at = attested.root();
            let consistency =
                fetch_consistency(vrpc, archive, &wallet.ledger_state(), &published_at)
                    .await?
                    .proof;
            // Finalisation is a state change: the account is anchored in the
            // root this proof is verified against, and its sent coins take that
            // root as their time. Persist it, or the next transition would be
            // built on a state no relation accepts.
            // The pending range ends at the ledger state held, so the same
            // proof chains it onto the publication root. With nothing
            // pending, the publication found is of a key already rotated out.
            let Some(range) = wallet.pending_exclusion().cloned() else {
                anyhow::bail!("{}", glass_wallet::WalletError::AlreadyRatcheted);
            };
            let exclusion = ExclusionEvidence {
                range,
                chain: consistency.clone(),
            };
            wallet.ratchet(&publication, &attested, &consistency, exclusion, window)?;
            // The transaction that carried the sigil, for the payments it
            // finalised. A link only, so a node that cannot answer leaves
            // it out.
            let location = match VrpcClient::new(vrpc).publication(&nullifier).await {
                Ok(Some(location)) => Some(location),
                _ => match archive {
                    Some(archive) => ArchiveClient::new(archive)
                        .publication(&nullifier)
                        .await
                        .ok()
                        .flatten(),
                    None => None,
                },
            };
            if let Some(location) = &location {
                wallet.link_publication(&nullifier, &location.txid);
            }
            write_keyfile(keyfile, &wallet.to_keyfile())?;
            let pending: Vec<_> = wallet
                .undelivered_payments()
                .filter(|t| t.courier.is_some())
                .cloned()
                .collect();
            if !pending.is_empty() {
                let mut delivered = 0;
                for transfer in pending {
                    let code = transfer.coin_code();
                    let result = async {
                        let proof = wallet.coin_proof(&code)?;
                        let courier = transfer.courier.as_deref().expect("filtered on a courier");
                        CourierClient::new(courier).deliver(&proof).await?;
                        Ok::<_, anyhow::Error>(())
                    }
                    .await;
                    match result {
                        Ok(()) => {
                            wallet.mark_delivered(transfer.id);
                            write_keyfile(keyfile, &wallet.to_keyfile())?;
                            delivered += 1;
                        }
                        Err(e) => eprintln!(
                            "warning: courier delivery failed ({e}); \
                             run `coin-proof {code} --deliver` later"
                        ),
                    }
                }
                println!("delivered {delivered} coin proof(s) to the courier");
            }
            println!("ratcheted: the last publication is on the ledger ({provenance})");
            println!("  anchored at {}", hex::encode(published_at.digest()));
            if let Some(link) = wallet
                .history()
                .iter()
                .rev()
                .find(|t| t.nullifier == Some(nullifier))
                .and_then(|t| publication_link(t, explorer))
            {
                println!("  published in {link}");
            }
            Ok(())
        }
        None => anyhow::bail!(
            "not (yet) on the ledger — the publisher may still be flushing, the block may not \
             be scanned yet, or the nullifier expired from the vRPC window (try --archive); if \
             the sigil's anchor went stale before it landed, `finalise` re-signs it"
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
