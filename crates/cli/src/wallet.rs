//! A CLI wallet over the Glass Coins wallet SDK
//! ([`WalletService`](glass_wallet::WalletService)): every command opens the
//! keyfile, runs one SDK function and prints what it returned.
//!
//! ```text
//! wallet init                                  # create an account
//! wallet restore                               # restore it from the 12 words (stdin) and its backup
//! wallet address [--new｜--index N]             # show a payment request
//!   (a bech32m `tscsv1…`/`rscsv1…` string naming a receiving address and,
//!    with --courier configured, the courier to deliver to; --amount and
//!    --memo add those. --new issues a fresh diversified address; addresses
//!    are unlinkable, so give each payer its own)
//! wallet mint --amount 10                       # bootstrap a balance (no bridge yet)
//! wallet pay --to <request> [amount] [courier｜file] ...
//!   (the whole sender side for every --to on one sigil: coins, publish,
//!    wait up to --timeout for the block, ratchet, deliver)
//! wallet create-coin --to <request> [--amount 3] # one coin, offline
//! wallet publish                                # sign and publish one sigil over every coin since the last ratchet
//! wallet ratchet                                # take up the publication once it lands
//! wallet update-ledger-state                    # move the trusted root up to the attested tip
//! wallet deliver <id｜code> [courier｜file｜-]    # hand a confirmed payment's proof over
//! wallet receive [proof｜file]                   # credit a proof, or pull this wallet's courier
//! wallet balance
//! wallet history                                # every payment sent and coin received
//! wallet mnemonic                               # the 12 backup words
//! wallet status                                 # query the publisher
//! wallet tip @handle 5                          # tip an X handle (its wallet, or escrow)
//! wallet tips                                   # escrowed tips, after syncing them
//! wallet tip-take-back @handle [--escrow E]     # sweep a waiting tip (or every one) back
//! wallet tip-forget @handle                     # drop the address kept for a handle whose key changed
//! wallet name login-url                         # where to sign in with X
//! wallet name register --code C [--replace]     # bind the signed-in account, upload requests
//! wallet name top-up @handle                    # keep its payment requests topped up
//! wallet name status @handle                    # the name as the service holds it
//! wallet name tips @handle                      # tips waiting for the name
//! wallet name claim @handle                     # fetch earlier claims' payouts, claim the rest
//! ```
//!
//! Proofs come from `--vrpc` and `--archive`, which anyone can run. The root
//! each one verifies under is attested by the key `--validator` pins: from
//! the signature the serving node relays with the proof, else at
//! `--validator-url`, the one service holding that key.
//!
//! The account state (seed, balance, coins, the pending sigil) is persisted
//! to `--keyfile`, which a command holds locked while it runs. After a
//! command that changed it, the account is backed up, encrypted, at the
//! courier, from where `restore` brings it back from the words alone.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::{ArgAction, ArgMatches, Args, Subcommand};

use secp256k1::XOnlyPublicKey;

use glass_core::claim::withdrawal::{L1Network, script_of_address};
use glass_core::ledger::StateRoot;
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE, UNIQUENESS_WINDOW};
use glass_core::resource::value::Value;
use glass_node::config::Config;
use glass_wallet::WithdrawalOutcome;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{
    Binding, Delivered, Destination, Error, Handoff, Incoming, LedgerStateAdvance, Origin,
    PayoutState, RatchetOutcome, Recipient, TipChange, TipRoute, TipStatus,
};
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{CoinCode, Direction, Network, Status, Transfer, WalletService};

#[derive(Args, Debug)]
pub struct WalletArgs {
    /// The shared `glass_coins.toml` config file (see the `config` module):
    /// the wallet reads the top level plus `[wallet]`, and derives its
    /// service endpoints from the `[publisher]`/`[vrpc]`/`[archive]`
    /// sections. CLI flags win; `glass_coins.toml` in the current directory
    /// is used when `--config` is not given.
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    network: NetworkArgs,
    /// Path to the wallet keyfile [default: .data/wallet.bin].
    #[arg(long)]
    keyfile: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

/// The services a wallet talks to, over what the config file says.
#[derive(Args, Debug)]
pub struct NetworkArgs {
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
    /// The publisher's x-only pubkey (hex, 32 bytes): `publish` checks the
    /// publisher's receipt against it. Defaults to `[publisher] pubkey`.
    #[arg(long)]
    publisher_key: Option<String>,
    /// The uniqueness window `B`, overriding `uniqueness_window` in the config
    /// file. Only set this to talk to a network running a different `B`.
    #[arg(long)]
    uniqueness_window: Option<u32>,
    /// The maximum anchor age `A`, overriding `max_anchor_age` in the config
    /// file. Only set this to talk to a network running a different `A`.
    #[arg(long)]
    max_anchor_age: Option<u32>,
    /// The sequencing mode (`l1` or `validator`), overriding `sequencing` in
    /// the config file. Under `validator`, `publish` checks receipts against
    /// `--validator`.
    #[arg(long)]
    sequencing: Option<String>,
    /// Archive REST endpoint. Optional fallback for proofs the vRPC has
    /// pruned: the archive serves the full history.
    #[arg(long)]
    archive: Option<String>,
    /// This wallet's courier: named in its payment requests, and where
    /// `receive` pulls from. Payments are delivered to the courier of the
    /// request they paid. The account's encrypted backup is kept there too.
    #[arg(long)]
    courier: Option<String>,
    /// The DA chain's block explorer (e.g. https://mutinynet.com): `history`
    /// links the transactions carrying the sigils.
    #[arg(long)]
    explorer: Option<String>,
    /// Bridge REST endpoint: where `withdraw` sends its claim. Defaults to
    /// `[bridge] addr`.
    #[arg(long)]
    bridge: Option<String>,
    /// The bridge's x-only pubkey (hex, 32 bytes): `withdraw` checks the
    /// bridge's acknowledgement against it. Defaults to `[bridge] pubkey`.
    #[arg(long)]
    bridge_key: Option<String>,
    /// The names service's base URL, where `tip` looks X handles up.
    /// Defaults to `[wallet] names`, else `[faucet] url` + `/names` when
    /// `[names]` is enabled.
    #[arg(long)]
    names: Option<String>,
}

impl NetworkArgs {
    /// The network: each flag, else the config file (endpoints derive from
    /// the service sections; see the `config` module), else the built-in
    /// default.
    pub fn network(self, file: &Config) -> anyhow::Result<Network> {
        let courier = self.courier.or(file.wallet_courier());
        Ok(Network {
            publisher: self
                .publisher
                .or(file.wallet_publisher())
                .unwrap_or_else(|| "http://127.0.0.1:8080".into()),
            vrpc: self.vrpc.or(file.wallet_vrpc()),
            archive: self.archive.or(file.wallet_archive()),
            backup: courier.clone(),
            courier,
            chain: match file.da.as_deref() {
                Some("mutinynet" | "regtest") => Chain::Test,
                _ => Chain::Local,
            },
            validator: self
                .validator
                .or(file.validator.pubkey.clone())
                .map(|key| parse_validator(&key))
                .transpose()?,
            publisher_key: self
                .publisher_key
                .or(file.publisher.pubkey.clone())
                .map(|key| parse_key("--publisher-key", &key))
                .transpose()?,
            validator_url: self.validator_url.or(file.wallet_validator()),
            consensus: Consensus::new(
                self.max_anchor_age
                    .or(file.max_anchor_age)
                    .unwrap_or(MAX_ANCHOR_AGE),
                self.uniqueness_window
                    .or(file.uniqueness_window)
                    .unwrap_or(UNIQUENESS_WINDOW),
            )
            .with_sequencing(match self.sequencing.or(file.sequencing.clone()) {
                Some(name) => name.parse().map_err(|e: String| anyhow::anyhow!(e))?,
                None => glass_core::parameters::Sequencing::L1,
            }),
            explorer: self.explorer.or(file.wallet.explorer.clone()),
            bridge: self.bridge.or(file.wallet_bridge()),
            bridge_key: self
                .bridge_key
                .or(file.bridge.pubkey.clone())
                .map(|key| parse_key("--bridge-key", &key))
                .transpose()?,
            names: self.names.or(file.wallet_names()),
        })
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new account and store it.
    ///
    /// The account's ID commits to a ledger accumulator (the spec's
    /// `(seed, ledgerAccumulator)`), which fixes both its identity and its
    /// genesis key. That accumulator is a *creation lower bound*, not a
    /// freshness requirement, so this never needs connectivity: it uses the
    /// vRPC's current root when one is configured and attested, else the
    /// ledger's genesis root. Binding a later root only shortens the
    /// lifetime-uniqueness range a first spend has to prove.
    Init,
    /// Restore an account from its 12 backup words, read from stdin, and
    /// its encrypted backup at the courier.
    Restore,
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
    /// Pay every `--to` on one sigil: make the coins, publish, wait for the
    /// block, ratchet, and deliver each proof.
    ///
    /// Each `--to` is a payment request or a bare address (64 hex chars),
    /// followed by up to two values, told apart by their form: an amount
    /// (digits; required when the request names none, and equal to it when
    /// it does), and where the proof goes — a courier (`http(s)://…`; the
    /// request's own by default), a file to hand over yourself, or stdout
    /// (`-`, for one `--to` at most; the rest of the output then goes to
    /// stderr). Everything is checked before any coin is made. A sigil not on
    /// the ledger by `--timeout` stays published: `ratchet` then `deliver`
    /// finish it. The next `pay` ratchets it too, but redelivers only proofs
    /// bound for a courier; a file or stdout needs `deliver <id> <file|->`.
    Pay {
        /// `<request|address> [amount] [courier|file|-]`, repeatable.
        #[arg(long = "to", num_args = 1..=3, action = ArgAction::Append, required = true)]
        to: Vec<String>,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Make one coin for a payee, offline: the spec's Send. The coin is not
    /// transferable until `publish` and `ratchet` have run; any number of
    /// coins can be made first and published together. Refused while a
    /// publication awaits its ratchet.
    CreateCoin {
        /// The payee's payment request, or a bare address (64 hex chars).
        #[arg(long)]
        to: String,
        /// Required unless the request names an amount.
        #[arg(long)]
        amount: Option<u64>,
    },
    /// Prove the next key unspent over its lifetime, sign one sigil over
    /// every coin made since the last `ratchet`, and submit it. A sigil still
    /// pending from an earlier attempt is resent unchanged, or — once its
    /// anchor has gone stale — proven dead and signed afresh.
    Publish,
    /// Take up the pending sigil's publication once it lands: the spec's
    /// Ratchet. The account anchors at the publication's root, and the
    /// payments it finalised are confirmed, ready for `deliver`.
    Ratchet,
    /// Move the trusted ledger state up to the vRPC's root, as the validator
    /// attests it: the spec's Update ledger state.
    UpdateLedgerState,
    /// Hand a confirmed payment's coin proof over: to a courier
    /// (`http(s)://…`), into a file, or to stdout (`-`). Without a
    /// destination, to the courier its request named.
    Deliver {
        /// The payment's history id, or its coin code.
        payment: String,
        destination: Option<String>,
    },
    /// Withdraw to an L1 address or a BOLT11 Lightning invoice (amountless, or naming exactly `--amount`).
    /// Pay a coin to a commitment to its destination,
    /// script, publish, and hand the bridge the claim — the coin's handoff
    /// and the opening — as soon as the receipt is held. The bridge completes
    /// the proof once the sigil lands and records the payout once the block
    /// has its depth, using the configured payout backend. The destination
    /// and amount are checked against the bridge's policy before the coin
    /// is made. `withdrawals` shows where each claim stands.
    Withdraw {
        /// A Bitcoin address of the DA chain's network, a `scriptPubKey`
        /// as hex, or a BOLT11 Lightning invoice, amountless or naming exactly `--amount`.
        #[arg(long)]
        to: String,
        #[arg(long)]
        amount: u64,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// A withdrawal token (hex), which a bridge with a post gate needs
        /// for each new withdrawal: `withdrawal-tokens` gets them.
        #[arg(long)]
        token: Option<String>,
    },
    /// Show what a post on X must say to unlock withdrawals at a bridge with
    /// a post gate: this wallet's code and the text the bridge requires.
    WithdrawalCode,
    /// Claim a post on X for the bridge's withdrawal tokens and print them,
    /// one a line, each good for one `withdraw --token`. The post must carry
    /// what `withdrawal-code` shows. Asking again prints the same tokens,
    /// spent ones included.
    WithdrawalTokens {
        /// The post's address: `https://x.com/<handle>/status/<number>`.
        post: String,
    },
    /// List every withdrawal and ask the bridge where each claim stands; a
    /// withdrawal whose claim never reached the bridge is claimed now.
    Withdrawals {
        /// A withdrawal token (hex) for a withdrawal the bridge has not
        /// acknowledged, replacing the one it was made with: for a claim a
        /// gated bridge refused because its token was spent or not its own.
        /// The coin is already made, so this is how it gets claimed;
        /// `withdraw --token` would make another coin.
        #[arg(long)]
        token: Option<String>,
        /// The withdrawal `--token` is for, by its payment's history id.
        /// Without it the token goes to the oldest unacknowledged one.
        #[arg(long, requires = "token")]
        payment: Option<u64>,
    },
    /// Credit a coin someone sent to this account: from their coin proof —
    /// the string itself or a file holding it — or, without one, every new
    /// proof in this wallet's courier mailboxes.
    ///
    /// The proof's anchor — the sender's — is checked to be a root
    /// `--validator` signed, or one such a root extends; this wallet moves
    /// its own ledger state up to that root, places the coin's time in its
    /// history, and credits the coin.
    Receive { proof: Option<String> },
    /// List every payment sent and coin received.
    History,
    /// Print the 12 backup words the wallet's keys derive from.
    Mnemonic,
    /// Query the publisher's status.
    Status,
    /// Tip an X account: to its wallet when one has registered the handle at
    /// the names service (`--names`), else into an escrow account of this
    /// wallet's, one per tip, that the service holds — once the tip is final
    /// and `tips` hands it over — until the handle's owner signs in and
    /// claims it. A tip in escrow can be taken back (`tip-take-back`) until
    /// it is claimed, and is taken back by `tips` once past its expiry.
    Tip {
        /// The handle, with or without `@`.
        handle: String,
        amount: u64,
        /// Seconds to wait for the sigil's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Bring the escrowed tips up to date (hand the service each tip that
    /// is final, with its coin proof, see which were claimed, take back
    /// those past their expiry) and list them.
    Tips {
        /// Seconds to wait for a take-back's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Take back a tip to a handle still in escrow, once final: sweep it
    /// back to this wallet and credit it. `--escrow` names the one tip (its
    /// escrow, as `tips` lists it); without it, every tip to the handle
    /// still in escrow is taken back.
    TipTakeBack {
        handle: String,
        /// The tip's escrow address, hex, as `tips` lists it.
        #[arg(long)]
        escrow: Option<String>,
        /// Seconds to wait for the sweep's block.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Forget the address kept for a registered handle: a tip to a handle
    /// pays the bundle its first lookup gave this wallet, again and again,
    /// and refuses when the service names another key for it since. Once
    /// you trust the new key, forget the old address and tip again.
    TipForget { handle: String },
    /// This wallet's name at the names service: an X account bound to the
    /// wallet's name key, and the tips waiting for it.
    Name {
        #[command(subcommand)]
        command: NameCommand,
    },
}

#[derive(Subcommand, Debug)]
enum NameCommand {
    /// Print the address to open in a browser to sign in with X. It names
    /// no key: the address the sign-in ends at carries a one-time code
    /// after its `#` (`code=`), which `name register --code` binds to this
    /// wallet.
    LoginUrl,
    /// Bind the account a sign-in's code names to this wallet's name key,
    /// then upload payment requests on fresh addresses, signed by that key,
    /// for senders to be handed one each, and a reusable last-resort one.
    Register {
        /// The one-time code the sign-in ended with (ten minutes).
        #[arg(long)]
        code: String,
        /// Replace the key the account is bound to, dropping its requests.
        #[arg(long)]
        replace: bool,
    },
    /// Top the name's payment requests up to the service's maximum.
    TopUp { handle: String },
    /// Take up the highest address this wallet's uploads named, under any
    /// handle, from the hint the service keeps for its name key, pull from
    /// each courier those uploads named other than this wallet's own, then
    /// collect every payout the service keeps for that key, whatever handle
    /// its tip was claimed under: what a wallet restored from a keyfile or
    /// backup saved before an upload or a claim runs, so that it receives
    /// tips paid to those addresses and the payouts of its claims.
    /// `restore` does it once.
    Recover,
    /// The name as the service holds it: its X id and unused requests.
    Status { handle: String },
    /// The tips the service holds in escrow for the name, and the payouts
    /// of this wallet's claims it still keeps.
    Tips { handle: String },
    /// Fetch and credit the payouts of this wallet's earlier claims, then
    /// claim every tip waiting for the name. The service sweeps each to a
    /// fresh address of this wallet's and keeps the payout for this wallet
    /// until it is credited: run `name claim` again to collect one still
    /// arriving.
    Claim { handle: String },
}

/// Run a wallet command. `matches` are the wallet subcommand's own: `pay`
/// reads each `--to` group from them, since the derived `to` is flattened.
pub fn run(args: WalletArgs, matches: &ArgMatches) -> anyhow::Result<()> {
    let to_groups = matches
        .subcommand_matches("pay")
        .and_then(|pay| pay.get_occurrences::<String>("to"))
        .map(|groups| groups.map(|group| group.cloned().collect()).collect())
        .unwrap_or_default();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run_async(args, to_groups))
}

async fn run_async(args: WalletArgs, to_groups: Vec<Vec<String>>) -> anyhow::Result<()> {
    let WalletArgs {
        config,
        network,
        keyfile,
        command,
    } = args;
    let file = Config::load(config.as_deref())?;
    let network = network.network(&file)?;
    let withdrawal_network = withdrawal_network(file.da.as_deref(), network.chain);
    let keyfile = keyfile
        .or(file.wallet.keyfile)
        .unwrap_or_else(|| PathBuf::from(".data/wallet.bin"));

    if let Commands::Status = command {
        let status = WalletService::publisher_status(&network, ReqwestTransport::shared()).await?;
        println!("publisher status");
        println!("  consensus version: {}", status.consensus_version);
        println!("  pending:           {}", status.pending);
        println!("  uniqueness window: {}", status.uniqueness_window);
        println!("  max anchor age:    {}", status.max_anchor_age);
        println!("  sequencing:        {}", status.sequencing);
        return Ok(());
    }
    let storage = Box::new(FileStorage::open(&keyfile)?);
    let mut wallet = match command {
        Commands::Init => init(network, storage, &keyfile).await?,
        Commands::Restore => restore(network, storage, &keyfile).await?,
        _ => WalletService::open(network, ReqwestTransport::shared(), storage).await?,
    };
    let done = match command {
        Commands::Init | Commands::Restore => Ok(()),
        Commands::Status => unreachable!("handled above"),
        Commands::Address {
            new,
            index,
            amount,
            memo,
        } => address(&mut wallet, new, index, amount, memo).await,
        Commands::Balance => {
            println!("{}", wallet.balance().0);
            Ok(())
        }
        Commands::Mint { amount } => {
            let balance = wallet.mint(Value(amount)).await?;
            println!("minted {amount}; balance is now {}", balance.0);
            Ok(())
        }
        Commands::Pay { timeout, .. } => pay(&mut wallet, to_groups, timeout).await,
        Commands::CreateCoin { to, amount } => create_coin(&mut wallet, &to, amount).await,
        Commands::Publish => publish(&mut wallet).await,
        Commands::Ratchet => ratchet(&mut wallet).await,
        Commands::UpdateLedgerState => {
            match wallet.update_ledger_state().await? {
                LedgerStateAdvance::Unchanged => println!("ledger state unchanged"),
                LedgerStateAdvance::Advanced { to, via } => println!(
                    "ledger state advanced to root {} (consistency via {via})",
                    hex::encode(to.digest())
                ),
            }
            Ok(())
        }
        Commands::Deliver {
            payment,
            destination,
        } => deliver(&mut wallet, &payment, destination.as_deref()).await,
        Commands::Receive { proof } => receive(&mut wallet, proof.as_deref()).await,
        Commands::Withdraw {
            to,
            amount,
            timeout,
            token,
        } => {
            let token = token
                .map(|token| hex::decode(token).context("--token is not hex"))
                .transpose()?;
            withdraw(&mut wallet, &to, amount, timeout, token, withdrawal_network).await
        }
        Commands::WithdrawalCode => {
            match wallet.withdrawal_gate().await? {
                Some(gate) => {
                    println!(
                        "post on X with this code: {}",
                        wallet.withdrawal_post_code(&gate)
                    );
                    for text in &gate.require {
                        println!("the post must also contain: {text}");
                    }
                    println!(
                        "then `wallet withdrawal-tokens <post address>` for {} tokens",
                        gate.tokens
                    );
                }
                None => println!("this bridge has no post gate: withdraw needs no token"),
            }
            Ok(())
        }
        Commands::WithdrawalTokens { post } => {
            let gate = wallet
                .withdrawal_gate()
                .await?
                .context("this bridge has no post gate: withdraw needs no token")?;
            for token in wallet.withdrawal_tokens(&gate, &post).await? {
                println!("{}", hex::encode(token));
            }
            Ok(())
        }
        Commands::Withdrawals { token, payment } => {
            let token = token
                .map(|token| hex::decode(token).context("--token is not hex"))
                .transpose()?;
            withdrawals(&mut wallet, token, payment).await
        }
        Commands::History => {
            history(&wallet);
            Ok(())
        }
        Commands::Tip {
            handle,
            amount,
            timeout,
        } => tip(&mut wallet, &handle, amount, timeout).await,
        Commands::Tips { timeout } => tips(&mut wallet, timeout).await,
        Commands::TipTakeBack {
            handle,
            escrow,
            timeout,
        } => {
            let escrow = escrow
                .map(|hex| {
                    hex::decode(hex.trim())
                        .ok()
                        .and_then(|b| <[u8; 32]>::try_from(b).ok())
                        .map(glass_core::resource::id::Address)
                        .ok_or_else(|| {
                            anyhow::anyhow!("--escrow is an escrow address: 64 hex digits")
                        })
                })
                .transpose()?;
            let taken = wallet
                .take_back(
                    &handle,
                    escrow,
                    Duration::from_secs(timeout),
                    tokio::time::sleep,
                )
                .await?;
            for taken in taken {
                println!(
                    "took back {} from @{}'s escrow {}{}",
                    taken.amount.0,
                    taken.handle,
                    hex::encode(taken.escrow.to_bytes()),
                    if taken.credited {
                        "; credited"
                    } else {
                        "; not landed yet: `tips` credits it once it has"
                    }
                );
            }
            Ok(())
        }
        Commands::TipForget { handle } => {
            let forgot = wallet.forget_handle(&handle).await?;
            // As the wallet read it: `@carol` is printed `@carol`.
            let handle = glass_wallet::names::normalise_handle(&handle).unwrap_or(handle);
            if forgot {
                println!("forgot the address kept for @{handle}: the next tip looks it up afresh");
            } else {
                println!("no address was kept for @{handle}");
            }
            Ok(())
        }
        Commands::Name { command } => name(&mut wallet, command).await,
        Commands::Mnemonic => match wallet.wallet().mnemonic() {
            Some(mnemonic) => {
                println!("{mnemonic}");
                Ok(())
            }
            None => Err(anyhow::anyhow!(
                "this wallet was built from a raw seed and has no mnemonic"
            )),
        },
    };
    if let Err(e) = wallet.back_up().await {
        eprintln!("warning: the wallet's backup was not updated: {e}");
    }
    done
}

async fn tip(
    wallet: &mut WalletService,
    handle: &str,
    amount: u64,
    timeout: u64,
) -> anyhow::Result<()> {
    let tipped = wallet
        .tip(
            handle,
            Value(amount),
            // Nothing was shown before: where it went is printed after.
            None,
            Duration::from_secs(timeout),
            tokio::time::sleep,
        )
        .await
        .map_err(|e| match e {
            Error::NameKeyChanged { handle } => anyhow::anyhow!(
                "@{handle}'s key changed since this wallet last paid it: the names service now \
                 names another wallet for the handle. Check with them; `tip-forget @{handle}` \
                 then tips the new one"
            ),
            e => e.into(),
        })?;
    match &tipped.route {
        TipRoute::Registered {
            user_id,
            key,
            address,
            last_resort,
        } => {
            println!(
                "tipped @{} {amount}: their wallet (X id {user_id}, name key {}) at {}{}",
                tipped.handle,
                hex::encode(key.to_bytes()),
                hex::encode(address.to_bytes()),
                if *last_resort {
                    " (their last-resort request: other senders may pay it too)"
                } else {
                    ""
                }
            );
        }
        TipRoute::Escrow {
            address,
            uploaded,
            upload_error,
            ..
        } => {
            println!(
                "tipped @{} {amount} into escrow {}: @{} has no wallet yet, and can claim it \
                 once they sign in; until then `tip-take-back @{}` takes it back",
                tipped.handle,
                hex::encode(address.to_bytes()),
                tipped.handle,
                tipped.handle
            );
            if !uploaded {
                eprintln!(
                    "the escrow is not with the names service yet ({}); `tips` hands it over",
                    upload_error.as_deref().unwrap_or("unknown")
                );
            }
        }
    }
    for (id, delivered) in &tipped.paid.deliveries {
        if let Err(e) = delivered {
            eprintln!("payment {id}: delivery failed ({e}); `deliver {id}` to retry");
        }
    }
    if tipped.paid.ratcheted.is_none() {
        println!("published, not on the ledger after {timeout}s: run `ratchet` once it lands");
    }
    println!("  balance:   {}", wallet.balance().0);
    Ok(())
}

async fn tips(wallet: &mut WalletService, timeout: u64) -> anyhow::Result<()> {
    for change in wallet
        .refresh_tips(Duration::from_secs(timeout), tokio::time::sleep)
        .await
    {
        match change {
            TipChange::Uploaded { handle, .. } => {
                println!("handed the names service the escrow for @{handle}")
            }
            TipChange::Spent { handle, .. } => println!(
                "your tip to @{handle} was claimed, or taken back by another copy of this wallet"
            ),
            TipChange::TakenBack(taken) => println!(
                "took back {} from @{}'s escrow{}",
                taken.amount.0,
                taken.handle,
                if taken.expired { " (expired)" } else { "" }
            ),
            TipChange::Failed { handle, error, .. } => {
                eprintln!("tip to @{handle}: {error}; tried again next time")
            }
        }
    }
    let tips = wallet.tips();
    if tips.is_empty() {
        println!("no escrowed tips");
    }
    for tip in tips {
        let status = match tip.status {
            TipStatus::Landing => "landing (not with the names service yet)",
            TipStatus::Waiting => "waiting",
            TipStatus::Spent => "claimed, or taken back elsewhere",
            TipStatus::TakenBack => "taken back",
            TipStatus::Refunded => "expired, refunded",
        };
        print!(
            "{:>4}  @{:<15} {:>10}  {status}",
            tip.payment, tip.handle, tip.amount.0
        );
        match (tip.timestamp, tip.expires_at) {
            (Some(at), Some(expires)) => print!("  (sent {at}, taken back at {expires})"),
            (Some(at), None) => print!("  (sent {at})"),
            _ => {}
        }
        println!("  escrow {}", hex::encode(tip.escrow.to_bytes()));
    }
    Ok(())
}

async fn name(wallet: &mut WalletService, command: NameCommand) -> anyhow::Result<()> {
    match command {
        NameCommand::LoginUrl => {
            println!("{}", wallet.name_login_url().await?);
            println!(
                "then `name register --code <code>`, the `code=` after `#` in the address the \
                 sign-in ends at"
            );
        }
        NameCommand::Register { code, replace } => {
            let registration = wallet
                .register_name(&code, replace)
                .await
                .map_err(|e| match e {
                    Error::Names(glass_wallet::names::ClientError::Refused {
                        status: 409, ..
                    }) => anyhow::anyhow!(
                        "the account is bound to another wallet's key; `--replace` to bind it \
                         to this one instead"
                    ),
                    e => e.into(),
                })?;
            println!("{} @{}", registration.outcome, registration.account.handle);
            let status = wallet.names_status().await?;
            let account = wallet
                .top_up_bundles(&registration.account.handle, status.max_bundles)
                .await?;
            print_account(&account);
        }
        NameCommand::TopUp { handle } => {
            let status = wallet.names_status().await?;
            print_account(&wallet.top_up_bundles(&handle, status.max_bundles).await?);
        }
        NameCommand::Recover => {
            let recovered = wallet.recover_issued().await?;
            if recovered.moved {
                println!("took up the addresses this wallet's uploads named");
            } else {
                println!("no addresses to take up");
            }
            pull_recovered(wallet, &recovered.couriers).await;
            print_payouts(&wallet.collect_owed().await?);
            println!("  balance:   {}", wallet.balance().0);
        }
        NameCommand::Status { handle } => print_account(&wallet.name_account(&handle).await?),
        NameCommand::Tips { handle } => {
            let tips = wallet.waiting_tips(&handle).await?;
            if tips.is_empty() {
                println!("no tips held for this name");
            }
            for tip in tips {
                println!(
                    "{}  {:>10}  {:?}  tipped {}  expires {}",
                    tip.escrow, tip.amount, tip.state, tip.tipped_at, tip.expires_at
                );
                if let Some(payout) = tip.payout {
                    println!(
                        "    payout to {}: {}",
                        payout.to,
                        if payout.handoff.is_some() {
                            "ready to collect (`name claim`)"
                        } else {
                            "not signed yet"
                        }
                    );
                }
            }
        }
        NameCommand::Claim { handle } => {
            let claims = wallet.claim_tips(&handle).await?;
            print_payouts(&claims.payouts);
            if claims.attempts.is_empty() {
                println!("no tips waiting");
            }
            for attempt in claims.attempts {
                match attempt.result {
                    Ok(claimed) => println!(
                        "claimed {} from {}: `name claim` again collects it once it lands",
                        claimed.amount, attempt.escrow
                    ),
                    Err(e) => eprintln!("could not claim {}: {e}", attempt.escrow),
                }
            }
            println!("  balance:   {}", wallet.balance().0);
        }
    }
    Ok(())
}

/// Pull from each courier this wallet's uploads named
/// ([`WalletService::recover_issued`], each once), the one it names now
/// included: tips paid to those uploads' addresses were delivered there,
/// and the addresses just taken up were not pulled from yet, wherever they
/// pointed. The wallet's own courier is put back after.
async fn pull_recovered(wallet: &mut WalletService, couriers: &[String]) {
    let own = wallet.network().courier.clone();
    let mut pulled: Vec<&String> = Vec::new();
    for courier in couriers {
        if pulled.contains(&courier) {
            continue;
        }
        pulled.push(courier);
        wallet.set_courier(Some(courier.clone()));
        match wallet.receive(Origin::Courier).await {
            Ok(_) => println!(
                "pulled from {courier}, a courier this wallet's uploads named: `name recover` \
                 pulls from it again"
            ),
            Err(e) => eprintln!(
                "could not pull from {courier}, a courier this wallet's uploads named ({e}); run \
                 `name recover`"
            ),
        }
    }
    wallet.set_courier(own);
}

/// What collecting payouts did, one line each.
fn print_payouts(payouts: &[glass_wallet::service::Payout]) {
    for payout in payouts {
        match &payout.state {
            PayoutState::Credited { acknowledged: true } => println!(
                "received {} from {} (@{})",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Credited {
                acknowledged: false,
            } => println!(
                "received {} from {} (@{}); the names service has not confirmed it was told: \
                 `name recover` tells it again",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Arriving => println!(
                "{} from {} (@{}) is arriving: `name recover` collects it",
                payout.amount.0, payout.escrow, payout.handle
            ),
            PayoutState::Failed(e) => eprintln!("could not collect {}: {e}", payout.escrow),
        }
    }
}

fn print_account(account: &glass_wallet::names::Account) {
    println!("@{} (X id {})", account.handle, account.user_id);
    println!(
        "  requests:    {} unused of {}",
        account.unused, account.max_bundles
    );
    println!(
        "  last resort: {}",
        if account.last_resort { "held" } else { "none" }
    );
}

async fn init(
    network: Network,
    storage: Box<FileStorage>,
    keyfile: &std::path::Path,
) -> anyhow::Result<WalletService> {
    let (wallet, created) = WalletService::create(network, ReqwestTransport::shared(), storage)
        .await
        .map_err(|e| match e {
            Error::WalletExists(_) => {
                anyhow::anyhow!("keyfile already exists at {}", keyfile.display())
            }
            e => e.into(),
        })?;
    println!("wallet created at {}", keyfile.display());
    println!("  address:  {}", hex::encode(created.address.to_bytes()));
    println!("  identity: {}", hex::encode(created.identity));
    if let Some(mnemonic) = created.mnemonic {
        println!("  mnemonic: {mnemonic}");
    }
    match created.binding {
        // A real root, but the ledger's first: bound with no history behind it.
        Binding::Root { root } if root == StateRoot::genesis() => println!(
            "  ledger:   bound at the genesis root — a first spend proves uniqueness over all \
             history"
        ),
        Binding::Root { root } => {
            println!("  ledger:   bound at root {}", hex::encode(root.digest()))
        }
        Binding::Offline { reason } => {
            if let Some(reason) = reason {
                eprintln!("note: {reason}");
            }
            println!(
                "  ledger:   genesis root (created offline) — a first spend proves uniqueness \
                 over all history"
            )
        }
    }
    Ok(wallet)
}

/// Restore the account whose 12 words are on stdin from its backup.
async fn restore(
    network: Network,
    storage: Box<FileStorage>,
    keyfile: &std::path::Path,
) -> anyhow::Result<WalletService> {
    let mut words = String::new();
    std::io::stdin().read_line(&mut words)?;
    let mut wallet = WalletService::restore(network, ReqwestTransport::shared(), storage, &words)
        .await
        .map_err(|e| match e {
            Error::WalletExists(_) => {
                anyhow::anyhow!("keyfile already exists at {}", keyfile.display())
            }
            e => e.into(),
        })?;
    println!("wallet restored at {}", keyfile.display());
    println!("  identity: {}", hex::encode(wallet.wallet().identity()));
    // The backup may predate an upload of bundles, or a claim: take up the
    // addresses senders may have been given for this wallet, and collect
    // the payouts the service keeps for its name key.
    if wallet.network().names.is_some() {
        match wallet.recover_issued().await {
            Ok(recovered) => {
                pull_recovered(&mut wallet, &recovered.couriers).await;
                match wallet.collect_owed().await {
                    Ok(payouts) => print_payouts(&payouts),
                    Err(e) => eprintln!(
                        "could not collect this wallet's payouts from the names service ({e}); \
                         run `name recover`"
                    ),
                }
            }
            Err(e) => eprintln!(
                "could not ask the names service for this wallet's addresses ({e}); run `name \
                 recover`"
            ),
        }
    }
    // After the pulls above, so it counts the tips they brought in.
    println!("  balance:  {}", wallet.balance().0);
    Ok(wallet)
}

/// Print a payment request for the receiving address chosen by
/// `new`/`index`, naming this wallet's courier.
async fn address(
    wallet: &mut WalletService,
    new: bool,
    index: Option<u32>,
    amount: Option<u64>,
    memo: Option<String>,
) -> anyhow::Result<()> {
    let amount = amount.map(Value);
    let request = match (new, index) {
        (true, _) => wallet.new_request(amount, memo).await?,
        (false, index) => PaymentRequest {
            courier: wallet.network().courier.clone(),
            amount,
            memo,
            ..PaymentRequest::new(
                wallet.network().chain,
                wallet.address_at(index.unwrap_or(0))?,
            )
        },
    };
    println!("{}", request.encode()?);
    Ok(())
}

fn history(wallet: &WalletService) {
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
            match t.status {
                // Accepted by the publisher, whose receipt promises it lands.
                Status::Published if wallet.holds_receipt() => "preconfirmed".to_string(),
                // In a validator-signed root, not ratcheted on yet.
                Status::L2Confirmed => "l2-confirmed".to_string(),
                status => format!("{status:?}").to_lowercase(),
            },
            hex::encode(t.counterparty.to_bytes()),
        );
        if let Some(link) = wallet.explorer_url(t).or_else(|| t.txid.clone()) {
            println!("{:>3}  {link}", "");
        }
        if let Some(courier) = t.courier.as_ref().or(t.request_courier.as_ref()) {
            println!("{:>3}  courier {courier}", "");
        }
    }
}

/// Parse each `--to` group into a [`Recipient`]: the request, then an amount
/// (digits) and a destination (a courier URL, `-` for stdout, else a file),
/// each at most once. A file, or stdout, may be named by one group only: a
/// second proof would overwrite it or run into it.
fn recipients(wallet: &WalletService, groups: Vec<Vec<String>>) -> anyhow::Result<Vec<Recipient>> {
    let recipients = groups
        .into_iter()
        .map(|group| {
            let mut values = group.into_iter();
            let to = wallet.parse_request(&values.next().context("--to needs a payee")?)?;
            let (mut amount, mut destination) = (None, None);
            for value in values {
                if value.chars().all(|c| c.is_ascii_digit()) {
                    anyhow::ensure!(amount.is_none(), "two amounts for one --to: {value}");
                    amount = Some(Value(value.parse()?));
                    continue;
                }
                anyhow::ensure!(
                    destination.is_none(),
                    "two destinations for one --to: {value}"
                );
                destination = Some(if value.starts_with("http://") || value.starts_with("https://")
                {
                    Destination::Courier(value)
                } else if value == "-" {
                    Destination::FileDownload
                } else if wallet.parse_request(&value).is_ok() {
                    anyhow::bail!(
                        "{value} is a payee, not an amount, a courier URL or a file: did you mean \
                         another --to?"
                    );
                } else {
                    Destination::File(value.into())
                });
            }
            Ok(Recipient {
                to,
                amount,
                destination,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut files = Vec::new();
    let mut stdout = false;
    for recipient in &recipients {
        match &recipient.destination {
            Some(Destination::File(path)) => {
                anyhow::ensure!(
                    !files.contains(&path),
                    "two --to groups write their proof to {}",
                    path.display()
                );
                files.push(path);
            }
            Some(Destination::FileDownload) => {
                anyhow::ensure!(!stdout, "two --to groups write their proof to stdout");
                stdout = true;
            }
            _ => {}
        }
    }
    Ok(recipients)
}

async fn pay(wallet: &mut WalletService, to: Vec<Vec<String>>, timeout: u64) -> anyhow::Result<()> {
    let recipients = recipients(wallet, to)?;
    // A handoff on stdout stays alone there, as with `deliver <id> -`.
    let to_stdout = recipients
        .iter()
        .any(|r| matches!(r.destination, Some(Destination::FileDownload)));
    let mut out: Box<dyn Write> = if to_stdout {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    };
    let paid = wallet
        .pay(recipients, Duration::from_secs(timeout), tokio::time::sleep)
        .await?;
    print_published(&mut out, &paid.published)?;
    for (id, delivered) in &paid.deliveries {
        match delivered {
            Ok(delivered) => print_delivered(*id, delivered),
            Err(e) => eprintln!("payment {id}: delivery failed ({e}); `deliver {id}` to retry"),
        }
    }
    match &paid.ratcheted {
        Some(ratcheted) => writeln!(
            out,
            "paid: ratcheted on {} at root {}",
            ratcheted.nullifier,
            hex::encode(ratcheted.anchored_at.digest())
        )?,
        None => writeln!(
            out,
            "published, not on the ledger after {timeout}s: payments {:?} are handed over \
             pending the sigil, and their payees complete them once it lands; run `ratchet` \
             once it lands to pay again (a later `pay` ratchets first)",
            paid.ids
        )?,
    }
    writeln!(out, "  balance:   {}", wallet.balance().0)?;
    // A script reading the handoff from stdout must not take an empty one
    // for success.
    anyhow::ensure!(
        !to_stdout
            || paid
                .deliveries
                .iter()
                .any(|(_, d)| matches!(d, Ok(Delivered::Download(_)))),
        "no handoff was written to stdout: no receipt was held; `deliver <id> -` once the \
         payment is ratcheted"
    );
    Ok(())
}

/// Make one coin. The coin code it prints is the sender's own handle on the
/// coin, for `deliver` once the payment is ratcheted on.
async fn create_coin(
    wallet: &mut WalletService,
    to: &str,
    amount: Option<u64>,
) -> anyhow::Result<()> {
    let request = wallet.parse_request(to)?;
    let amount = request.amount_to_pay(amount.map(Value))?;
    let sent = wallet.create_outgoing_coin(&request, amount).await?;
    println!("coin created");
    println!("  to:        {}", hex::encode(request.address.to_bytes()));
    println!("  amount:    {}", amount.0);
    match &request.courier {
        Some(courier) => println!("  courier:   {courier} (`deliver` sends the proof there)"),
        None => println!("  courier:   none — `deliver` it into a file and hand it over yourself"),
    }
    if let Some(memo) = &request.memo {
        println!("  memo:      {memo}");
    }
    println!("  balance:   {}", sent.balance.0);
    println!("  nullifier (on next publish): {}", sent.nullifier);
    println!();
    println!("coin code — once `publish` has run, `deliver <code>` hands the recipient");
    println!("its coin, pending the sigil; after `ratchet`, its proof:");
    println!("  {}", sent.code);
    Ok(())
}

async fn publish(wallet: &mut WalletService) -> anyhow::Result<()> {
    let published = wallet.publish().await?;
    wallet.deliver_pending().await;
    print_published(&mut std::io::stdout(), &published)?;
    println!(
        "its payees hold their coins pending and complete them once it lands; run `ratchet` \
         once it lands to pay again"
    );
    Ok(())
}

fn print_published(
    out: &mut dyn Write,
    published: &glass_wallet::service::Finalised,
) -> std::io::Result<()> {
    if let Some(checks) = &published.checks {
        writeln!(
            out,
            "  lifetime:  nullifier unspent from the account's anchor to the tip ({} tiles, via \
             {})",
            checks.tiles, checks.via
        )?;
    }
    if published.resigned {
        writeln!(
            out,
            "the pending sigil's anchor had gone stale: proven dead and signed again"
        )?;
    }
    if published.resubmitted {
        writeln!(out, "resubmitted the pending sigil")?;
    }
    if published.already_published {
        writeln!(out, "note: this sigil is already in the ledger")?;
        writeln!(out, "state published")?;
    } else {
        writeln!(
            out,
            "state published (preconfirmed: the receipt promises it lands)"
        )?;
    }
    writeln!(out, "  nullifier: {}", published.nullifier)
}

async fn ratchet(wallet: &mut WalletService) -> anyhow::Result<()> {
    match wallet.ratchet().await? {
        RatchetOutcome::Landed(ratcheted) => {
            println!("ratcheted on nullifier {}", ratcheted.nullifier);
            println!("  publication: {}", ratcheted.publication);
            println!(
                "  anchored at: {}",
                hex::encode(ratcheted.anchored_at.digest())
            );
            for t in &ratcheted.confirmed {
                println!(
                    "  confirmed:   payment {} ({} to {}){}",
                    t.id,
                    t.amount.0,
                    hex::encode(t.counterparty.to_bytes()),
                    match t.courier.as_ref().or(t.request_courier.as_ref()) {
                        Some(_) => format!(" — `deliver {}` sends its proof", t.id),
                        None => format!(" — `deliver {} <file>` for a manual handoff", t.id),
                    }
                );
            }
        }
        RatchetOutcome::NotLanded { blocks_until_stale } => println!(
            "not on the ledger yet; the sigil can still land in {blocks_until_stale} blocks"
        ),
    }
    for (id, delivered) in wallet.deliver_completed().await {
        match delivered {
            Ok(delivered) => print_delivered(id, &delivered),
            Err(error) => {
                eprintln!("payment {id}: proof delivery failed: {error}; retry `deliver {id}`")
            }
        }
    }
    Ok(())
}

/// The sent payment `payment` names: a history id or a coin code.
fn sent_payment(wallet: &WalletService, payment: &str) -> anyhow::Result<Transfer> {
    let sent = |t: &&Transfer| t.direction == Direction::Sent;
    let found = match payment.parse::<u64>() {
        Ok(id) => wallet.history().iter().filter(sent).find(|t| t.id == id),
        Err(_) => {
            let code: CoinCode = payment.trim().parse()?;
            wallet
                .history()
                .iter()
                .filter(sent)
                .find(|t| t.coin == code.identifier)
        }
    };
    found
        .cloned()
        .with_context(|| format!("no sent payment {payment}"))
}

async fn deliver(
    wallet: &mut WalletService,
    payment: &str,
    destination: Option<&str>,
) -> anyhow::Result<()> {
    let transfer = sent_payment(wallet, payment)?;
    let destination = match destination {
        Some("-") => Destination::FileDownload,
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
            Destination::Courier(url.to_string())
        }
        Some(path) => Destination::File(path.into()),
        None => Destination::Courier(
            transfer
                .request_courier
                .clone()
                .or(transfer.courier.clone())
                .context(
                    "the payee names no courier: give a courier URL, a file, or `-` for stdout",
                )?,
        ),
    };
    let delivered = wallet.deliver(transfer.id, destination).await?;
    print_delivered(transfer.id, &delivered);
    Ok(())
}

/// The L1 network addresses are checked against: Mutinynet is a signet;
/// a local ledger has none, so any network's address is taken.
fn l1_network(chain: Chain) -> Option<L1Network> {
    match chain {
        Chain::Main => Some(L1Network::Bitcoin),
        Chain::Test => Some(L1Network::Signet),
        Chain::Local => None,
    }
}

fn withdrawal_network(da: Option<&str>, chain: Chain) -> Option<L1Network> {
    if da == Some("regtest") {
        Some(L1Network::Regtest)
    } else {
        l1_network(chain)
    }
}

async fn withdraw(
    wallet: &mut WalletService,
    to: &str,
    amount: u64,
    timeout: u64,
    token: Option<Vec<u8>>,
    address_network: Option<L1Network>,
) -> anyhow::Result<()> {
    let destination = to.trim();
    let invoice = if destination
        .get(..10)
        .is_some_and(|s| s.eq_ignore_ascii_case("lightning:"))
    {
        destination[10..].trim()
    } else {
        destination
    };
    let withdrawn = if invoice.to_ascii_lowercase().starts_with("ln") {
        wallet
            .withdraw_lightning_with(
                invoice.to_string(),
                Value(amount),
                token,
                Duration::from_secs(timeout),
                tokio::time::sleep,
            )
            .await?
    } else {
        let script = script_of_address(destination, address_network)
            .context("--to must be a Bitcoin address, output script or Lightning invoice")?;
        wallet
            .withdraw_with(
                script,
                Value(amount),
                token,
                Duration::from_secs(timeout),
                tokio::time::sleep,
            )
            .await?
    };
    let mut out = std::io::stdout();
    print_published(&mut out, &withdrawn.published)?;
    println!(
        "withdrawal {} of {amount} to {}",
        withdrawn.id,
        if withdrawn.invoice.is_some() {
            "Lightning".to_string()
        } else {
            hex::encode(&withdrawn.script)
        }
    );
    println!("  key:       {}", hex::encode(withdrawn.key));
    match &withdrawn.acknowledged {
        Some(acknowledged) => println!(
            "  claim:     acknowledged by the bridge ({}); it pays once the sigil's block has \
             its depth — `withdrawals` to check",
            state_name(&acknowledged.state)
        ),
        None => println!(
            "  claim:     not with the bridge yet — `withdrawals` claims it once the payment is \
             published or ratcheted"
        ),
    }
    if let Some(error) = &withdrawn.claim_error {
        eprintln!(
            "withdrawal {} is already created and published: {error}; do not repeat withdraw; run `wallet withdrawals` to retry this claim{}",
            withdrawn.id,
            if withdrawn.claim_token_refused {
                format!(
                    ", with `--token <hex> --payment {}` for another token",
                    withdrawn.id
                )
            } else {
                String::new()
            }
        );
    }
    match &withdrawn.ratcheted {
        Some(ratcheted) => println!(
            "ratcheted on {} at root {}",
            ratcheted.nullifier,
            hex::encode(ratcheted.anchored_at.digest())
        ),
        None => println!(
            "published, not on the ledger after {timeout}s; run `ratchet` once it lands, \
             and `withdrawals` to retry or check the claim"
        ),
    }
    println!("  balance:   {}", wallet.balance().0);
    Ok(())
}

fn state_name(state: &glass_wallet::bridge::ClaimState) -> &'static str {
    match state {
        glass_wallet::bridge::ClaimState::Acknowledged => "acknowledged",
        glass_wallet::bridge::ClaimState::LightningPending { .. } => "lightning_pending",
        glass_wallet::bridge::ClaimState::Paid { .. } => "paid",
        glass_wallet::bridge::ClaimState::Expired => "expired",
        glass_wallet::bridge::ClaimState::Rejected { .. } => "rejected",
    }
}

async fn withdrawals(
    wallet: &mut WalletService,
    mut token: Option<Vec<u8>>,
    payment: Option<u64>,
) -> anyhow::Result<()> {
    // Learn expiry before choosing retries. The service proves a pending
    // candidate dead and re-signs before claiming its replacement.
    wallet.refresh_withdrawals().await?;
    // The replacement token goes to one unacknowledged withdrawal: the one
    // named, or the oldest. Say so before any claim if there is none.
    let replace = match &token {
        Some(_) => Some(
            wallet
                .withdrawals()
                .iter()
                .filter(|w| !w.claimed())
                .map(|w| w.payment)
                .find(|id| payment.is_none_or(|named| named == *id))
                .with_context(|| match payment {
                    Some(id) => format!(
                        "withdrawal {id} is not waiting for the bridge's acknowledgement: --token replaces the token of one that is"
                    ),
                    None => "no withdrawal is waiting for the bridge's acknowledgement: --token has nothing to replace".into(),
                })?,
        ),
        None => None,
    };
    let unclaimed: Vec<u64> = wallet
        .withdrawals()
        .iter()
        .filter(|w| {
            !matches!(
                w.outcome,
                Some(
                    glass_wallet::WithdrawalOutcome::Paid { .. }
                        | glass_wallet::WithdrawalOutcome::LightningPending { .. }
                )
            )
        })
        .map(|w| w.payment)
        .collect();
    for payment in unclaimed {
        let claimed = match token.take_if(|_| replace == Some(payment)) {
            Some(token) => wallet.claim_withdrawal_with(payment, token).await,
            None => wallet.claim_withdrawal(payment).await,
        };
        match claimed {
            Ok(_) => eprintln!("withdrawal {payment}: claim handed to the bridge"),
            Err(e) => eprintln!(
                "withdrawal {payment}: not claimed ({e}){}",
                // A gated bridge that will not take this withdrawal's token
                // names the token in its refusal.
                if matches!(
                    e,
                    glass_wallet::service::Error::Bridge(glass_wallet::bridge::ClientError::Token(
                        _
                    ))
                ) {
                    format!("; retry with `wallet withdrawals --token <hex> --payment {payment}`")
                } else {
                    String::new()
                }
            ),
        }
    }
    let withdrawals = wallet.refresh_withdrawals().await?;
    if withdrawals.is_empty() {
        println!("no withdrawals yet");
    }
    for w in withdrawals {
        let transfer = wallet
            .history()
            .iter()
            .find(|t| t.id == w.payment)
            .cloned()
            .context("a withdrawal's payment is in the history")?;
        let standing = match (&w.outcome, w.claimed()) {
            (Some(WithdrawalOutcome::Paid { recorded_at }), _) => {
                format!("paid (payout recorded at Unix time {recorded_at})")
            }
            (Some(WithdrawalOutcome::Expired), _) => {
                "expired: no retained inclusion; retry with a later handoff or completed proof"
                    .to_string()
            }
            (Some(WithdrawalOutcome::Rejected(reason)), _) => format!("rejected: {reason}"),
            (Some(WithdrawalOutcome::LightningPending { reason }), _) => format!(
                "Lightning unpaid: {}",
                reason.as_deref().unwrap_or("payment pending")
            ),
            (None, true) => "claimed, awaiting the sigil's depth".to_string(),
            (None, false) => "unclaimed".to_string(),
        };
        println!(
            "{:>3}  {:<8} to {}  {standing}",
            w.payment,
            transfer.amount.0,
            w.opening
                .onchain_script()
                .map(hex::encode)
                .unwrap_or_else(|| "Lightning".to_string())
        );
        if let Some(key) = wallet.wallet().withdrawal_key(w.payment) {
            println!("{:>3}  key {}", "", hex::encode(key));
        }
    }
    Ok(())
}

fn print_delivered(id: u64, delivered: &Delivered) {
    match delivered {
        Delivered::Courier { new: true } => {
            eprintln!("payment {id}: handed over to the courier")
        }
        Delivered::Courier { new: false } => {
            eprintln!("payment {id}: the courier already holds it")
        }
        Delivered::File(path) => {
            eprintln!("payment {id}: written to {}", path.display())
        }
        // The handoff alone on stdout, so `deliver <id> - > coin.proof` leaves
        // a file the recipient passes straight to `receive`.
        Delivered::Download(handoff) => println!("{handoff}"),
    }
}

async fn receive(wallet: &mut WalletService, proof: Option<&str>) -> anyhow::Result<()> {
    let origin = match proof {
        None => Origin::Courier,
        Some(proof) if std::path::Path::new(proof).is_file() => Origin::File(proof.into()),
        Some(proof) => Origin::Handoff(proof.parse::<Handoff>().map_err(|_| Error::BadHandoff)?),
    };
    let pulled = matches!(origin, Origin::Courier);
    let receipts = wallet.receive(origin).await?;
    for received in &receipts.received {
        println!(
            "received {}; balance is now {}",
            received.amount.0, received.balance.0
        );
        if let LedgerStateAdvance::Advanced { to, via } = received.ledger_state {
            println!(
                "  ledger state: advanced to root {} (via {via})",
                hex::encode(to.digest())
            );
        }
        if let Some(link) = wallet
            .explorer_url(&received.transfer)
            .or_else(|| received.transfer.txid.clone())
        {
            println!("  sender's publication: {link}");
        }
    }
    print_incoming(&mut std::io::stdout(), wallet.incoming())?;
    if pulled {
        if wallet.ratchet_pending() {
            eprintln!(
                "incoming credits are waiting for this wallet's pending sigil to be ratcheted; \
                 run `glass wallet ratchet`"
            );
        }
        if receipts.received.is_empty()
            && wallet.incoming().next().is_none()
            && receipts.deferred == 0
        {
            println!("nothing new at the courier");
        }
        if receipts.rejected > 0 {
            eprintln!(
                "skipped {} entries that can never be credited",
                receipts.rejected
            );
        }
        if receipts.deferred > 0 {
            eprintln!("deferred {} entries for a later pull", receipts.deferred);
        }
    }
    Ok(())
}

fn print_incoming(
    out: &mut impl Write,
    incoming: impl IntoIterator<Item = Incoming>,
) -> std::io::Result<()> {
    let mut seen = std::collections::HashSet::new();
    for candidate in incoming {
        if seen.insert(candidate.code.identifier) {
            writeln!(
                out,
                "incoming {} pending its sender's publication (preconfirmed, not in the balance)",
                candidate.code.amount,
            )?;
        }
    }
    Ok(())
}

fn parse_validator(s: &str) -> anyhow::Result<XOnlyPublicKey> {
    parse_key("--validator", s)
}

fn parse_key(flag: &str, s: &str) -> anyhow::Result<XOnlyPublicKey> {
    let bytes: [u8; 32] = hex::decode(s.trim())
        .with_context(|| format!("{flag} must be hex"))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("{flag} must be 32 bytes (64 hex chars)"))?;
    XOnlyPublicKey::from_slice(&bytes)
        .with_context(|| format!("{flag} is not a valid x-only public key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regtest_uses_test_requests_and_checks_regtest_addresses() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            network: NetworkArgs,
        }
        let args = <Args as clap::Parser>::try_parse_from(["wallet"]).unwrap();
        let file = Config {
            da: Some("regtest".into()),
            ..Config::default()
        };
        let network = args.network.network(&file).unwrap();
        assert_eq!(network.chain, Chain::Test);
        assert!(
            PaymentRequest::new(network.chain, glass_core::resource::id::Address([0x11; 32]))
                .encode()
                .unwrap()
                .starts_with("tscsv1")
        );
        let expected = withdrawal_network(file.da.as_deref(), network.chain);
        assert_eq!(expected, Some(L1Network::Regtest));
        let pair = bitcoin::secp256k1::Keypair::from_secret_key(
            bitcoin::secp256k1::SECP256K1,
            &bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
        );
        for chain in [L1Network::Bitcoin, L1Network::Signet, L1Network::Regtest] {
            let address = bitcoin::Address::p2tr(
                bitcoin::secp256k1::SECP256K1,
                pair.x_only_public_key().0,
                None,
                chain,
            );
            assert_eq!(
                script_of_address(&address.to_string(), expected).is_ok(),
                chain == L1Network::Regtest
            );
        }
    }

    #[test]
    fn incoming_output_shows_one_payment_per_coin_identifier() {
        let candidate = |identifier, amount| Incoming {
            code: CoinCode {
                identifier: [identifier; 32],
                recipient: [9; 32],
                amount,
            },
            nullifier: glass_core::claim::sigil::Nullifier::RESERVED,
            posted_at: None,
        };
        let mut out = Vec::new();
        print_incoming(
            &mut out,
            [
                candidate(1, 3),
                candidate(1, 3),
                candidate(2, 3),
                candidate(3, 5),
            ],
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 3);
        assert_eq!(
            out.lines()
                .filter(|line| line.starts_with("incoming 3 "))
                .count(),
            2
        );
        assert_eq!(
            out.lines()
                .filter(|line| line.starts_with("incoming 5 "))
                .count(),
            1
        );
    }
}
