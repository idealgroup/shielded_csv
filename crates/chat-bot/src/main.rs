//! `glass-bot`: a Delta Chat bot holding a Glass Coins wallet. The owner
//! drives it from the webxdc mini-app the bot sends into their chat; bots
//! hand each other coin proofs as files. See `docs/chat-wallet.md`.

mod chat;
mod state;
mod view;
mod wallet;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use clap::Parser;
use glass_cli::wallet::{NetworkOverrides, network_from};
use glass_node::config::Config;
use tokio::sync::mpsc;

use crate::chat::{ChatArgs, ChatSide};
use crate::state::Store;
use crate::wallet::{WalletTask, open_or_create};

#[derive(Parser, Debug)]
#[command(
    name = "glass-bot",
    about = "A Delta Chat bot holding a Glass Coins wallet"
)]
struct Args {
    /// The shared `glass_coins.toml`: the wallet's endpoints come from its
    /// service sections, as for `glass wallet`. `glass_coins.toml` in the
    /// current directory when not given.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The wallet keyfile. The bot's own state lives beside it
    /// (`<keyfile>.bot.json`).
    #[arg(long, default_value = ".data/bot-wallet.bin")]
    keyfile: PathBuf,
    /// The bot's Delta Chat account directory.
    #[arg(long, default_value = ".data/bot-chat")]
    dc_dir: PathBuf,
    /// The bot's display name in Delta Chat.
    #[arg(long, default_value = "Glass wallet")]
    name: String,
    /// A `dcaccount:` URL of a chatmail relay, used on the first run to create
    /// the bot's account.
    #[arg(long, default_value = "dcaccount:https://nine.testrun.org/new")]
    chatmail: String,
    /// The owner's Delta Chat invite link (first run only): the bot joins it,
    /// and that contact becomes the one it takes orders from.
    #[arg(long)]
    owner_invite: Option<String>,
    /// The mini-app to send into the owner chat (first run only).
    #[arg(long, default_value = "web/dist-xdc/glass-wallet.xdc")]
    xdc: PathBuf,
    /// Demo issuance credited when the wallet is created (there is no bridge).
    #[arg(long, default_value_t = 100)]
    mint: u64,
    /// Send the mini-app into the owner chat again (after rebuilding it): the
    /// new message becomes the instance the bot listens to.
    #[arg(long)]
    resend_app: bool,
    /// Another bot to pair with, as `Name=<its invite link>`: the bot joins
    /// the invite once, and the name is what the owner's app shows.
    /// Repeatable.
    #[arg(long = "peer", value_name = "NAME=LINK")]
    peers: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let file = Config::load(args.config.as_deref())?;
    let network = WalletTask::network_for_chat(network_from(&file, NetworkOverrides::default())?);

    let state_path = {
        let mut p = args.keyfile.clone().into_os_string();
        p.push(".bot.json");
        PathBuf::from(p)
    };
    let store = Arc::new(Mutex::new(Store::open(state_path)?));

    let (chat_side, invite) = ChatSide::setup(
        ChatArgs {
            dc_dir: args.dc_dir,
            name: args.name,
            chatmail: args.chatmail,
            owner_invite: args.owner_invite,
            xdc: args.xdc,
            resend_app: args.resend_app,
            peers: args
                .peers
                .iter()
                .map(|p| {
                    p.split_once('=')
                        .map(|(name, link)| (name.trim().to_owned(), link.trim().to_owned()))
                        .filter(|(name, link)| !name.is_empty() && link.starts_with("https://"))
                        .with_context(|| format!("--peer {p}: expected Name=<invite link>"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        },
        store.clone(),
    )
    .await?;

    let wallet = open_or_create(network, &args.keyfile, args.mint)
        .await
        .with_context(|| format!("opening the wallet {}", args.keyfile.display()))?;
    eprintln!("wallet: balance {}", wallet.balance().0);

    let (calls_tx, calls_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let task = WalletTask::new(wallet, store, invite, calls_rx, out_tx);
    tokio::spawn(task.run());
    chat_side.run(calls_tx, out_rx).await;
    Ok(())
}
