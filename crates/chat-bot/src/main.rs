//! `glass-bot`: the chat wallet bot as a command, for the demo and for
//! development. The desktop app runs the same bot through the library.

use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;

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
    /// and that contact becomes the one it takes orders from. Without it the
    /// bot prints its own invite and pairs with whoever joins it first.
    #[arg(long)]
    owner_invite: Option<String>,
    /// The mini-app to send into the owner chat (first run only). Without it,
    /// the one embedded at build time (feature `embed-xdc`).
    #[arg(long)]
    xdc: Option<PathBuf>,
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
    let network = glass_chat_bot::load_network(args.config.as_deref())?;
    let peers = args
        .peers
        .iter()
        .map(|p| {
            p.split_once('=')
                .map(|(name, link)| (name.trim().to_owned(), link.trim().to_owned()))
                .filter(|(name, link)| !name.is_empty() && link.starts_with("https://"))
                .with_context(|| format!("--peer {p}: expected Name=<invite link>"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let handle = glass_chat_bot::start(glass_chat_bot::Config {
        network,
        keyfile: args.keyfile,
        dc_dir: args.dc_dir,
        name: args.name,
        chatmail: args.chatmail,
        owner_invite: args.owner_invite,
        xdc: args.xdc,
        mint: args.mint,
        resend_app: args.resend_app,
        peers,
    })
    .await?;
    if let Some(link) = handle.pair_link()
        && handle.status().borrow().phase == glass_chat_bot::Phase::WaitingForOwner
    {
        eprintln!("chat: waiting for the owner to join; open this on their machine: {link}");
    }
    handle.wait().await;
    Ok(())
}
