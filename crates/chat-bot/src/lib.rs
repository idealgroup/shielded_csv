//! A Delta Chat bot holding a Glass Coins wallet. The owner drives it from
//! the webxdc mini-app the bot sends into their chat; bots hand each other
//! payment requests and coin proofs as messages. See `docs/chat-wallet.md`.
//!
//! The library runs the bot in-process for a frontend (the desktop app's
//! tray, the `glass-bot` CLI): [`start`] spawns it, [`Handle`] watches and
//! stops it.

mod chat;
mod state;
mod status;
mod view;
mod wallet;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use glass_cli::wallet::{NetworkOverrides, network_from};
use glass_wallet::Network;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

pub use status::{BotStatus, Phase};

use crate::chat::{ChatArgs, ChatSide};
use crate::state::Store;
use crate::status::StatusTx;
use crate::wallet::{Call, WalletTask, open_or_create};

/// A `glass_coins.toml` for a wallet on the demo node on Mutinynet
/// (`config/mutinynet-wallet.toml`): what a frontend writes when the user
/// has not chosen a node.
pub const DEMO_NODE_TOML: &str = include_str!("../../../config/mutinynet-wallet.toml");

/// Everything a bot needs to run.
#[derive(Debug, Clone)]
pub struct Config {
    /// The wallet's network: see [`load_network`].
    pub network: Network,
    /// The wallet keyfile; the bot's own state lives beside it
    /// (`<keyfile>.bot.json`).
    pub keyfile: PathBuf,
    /// The bot's Delta Chat account directory.
    pub dc_dir: PathBuf,
    /// The bot's display name in Delta Chat.
    pub name: String,
    /// A `dcaccount:` URL of a chatmail relay, used on the first run to create
    /// the bot's account.
    pub chatmail: String,
    /// The owner's invite link to join on the first run. Without one the bot
    /// waits for the owner to join *its* invite ([`Handle::pair_link`]).
    pub owner_invite: Option<String>,
    /// The mini-app to send into the owner chat. `None` uses the embedded
    /// one (feature `embed-xdc`).
    pub xdc: Option<PathBuf>,
    /// Demo issuance credited when the wallet is created (there is no
    /// bridge).
    pub mint: u64,
    /// Send the mini-app again (after rebuilding it).
    pub resend_app: bool,
    /// Other bots to pair with at start: `(name, invite link)`.
    pub peers: Vec<(String, String)>,
}

/// The wallet's [`Network`] from a `glass_coins.toml`, read as `glass wallet`
/// reads it, with the courier dropped: a chat wallet's requests say "reply in
/// chat", and nothing is pulled from a courier.
pub fn load_network(config: Option<&Path>) -> anyhow::Result<Network> {
    let file = glass_node::config::Config::load(config)?;
    Ok(WalletTask::network_for_chat(network_from(
        &file,
        NetworkOverrides::default(),
    )?))
}

/// A running bot.
pub struct Handle {
    status: watch::Receiver<BotStatus>,
    calls: mpsc::Sender<Call>,
    stop: Option<oneshot::Sender<()>>,
    done: JoinHandle<()>,
    invite: String,
}

impl Handle {
    /// The status, watched: `changed().await` then `borrow()`.
    pub fn status(&self) -> watch::Receiver<BotStatus> {
        self.status.clone()
    }

    /// The bot's invite link, `https://i.delta.chat/#…`.
    pub fn invite_link(&self) -> &str {
        &self.invite
    }

    /// The same invite as an `openpgp4fpr:` link, which Delta Chat Desktop
    /// registers a handler for: opening it on the owner's machine brings
    /// Desktop up with "start a chat with this wallet?".
    pub fn pair_link(&self) -> Option<String> {
        state::openpgp4fpr_of(&self.invite)
    }

    /// The wallet's 12 backup words. For the owner's eyes, once; never logged
    /// or sent anywhere by this crate. The future owns what it needs, so a
    /// caller can drop its lock on the handle before awaiting.
    pub fn mnemonic(&self) -> impl Future<Output = Option<String>> + Send + 'static {
        let calls = self.calls.clone();
        async move {
            let (tx, rx) = oneshot::channel();
            calls.send(Call::Mnemonic(tx)).await.ok()?;
            rx.await.ok().flatten()
        }
    }

    /// Stop the bot: the chat loop ends, the account's connections close, the
    /// wallet task finishes. Returns once everything is down.
    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = self.done.await;
    }

    /// Run until the bot stops on its own (the CLI's way to wait).
    pub async fn wait(mut self) {
        self.stop.take();
        let _ = self.done.await;
    }
}

/// Start a bot: open or create the account and the wallet, pair with the
/// owner if an invite was given, send the mini-app, and run.
pub async fn start(config: Config) -> anyhow::Result<Handle> {
    let state_path = {
        let mut p = config.keyfile.clone().into_os_string();
        p.push(".bot.json");
        PathBuf::from(p)
    };
    let store = Arc::new(Mutex::new(Store::open(state_path)?));
    let (status, status_rx) = StatusTx::new();

    let (chat_side, invite) = ChatSide::setup(
        ChatArgs {
            dc_dir: config.dc_dir,
            name: config.name,
            chatmail: config.chatmail,
            owner_invite: config.owner_invite,
            xdc: config.xdc,
            resend_app: config.resend_app,
            peers: config.peers,
            status: status.clone(),
        },
        store.clone(),
    )
    .await?;

    let wallet = open_or_create(config.network, &config.keyfile, config.mint)
        .await
        .with_context(|| format!("opening the wallet {}", config.keyfile.display()))?;
    eprintln!("wallet: balance {}", wallet.balance().0);

    let (calls_tx, calls_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (stop_tx, stop_rx) = oneshot::channel();
    let task = WalletTask::new(
        wallet,
        store,
        invite.clone(),
        calls_rx,
        out_tx,
        status.clone(),
    );
    let wallet_done = tokio::spawn(task.run());
    let chat_calls = calls_tx.clone();
    let done = tokio::spawn(async move {
        chat_side.run(chat_calls, out_rx, stop_rx).await;
        // The chat side held the last sender once the handle drops its
        // clone; the wallet task ends when the channel closes.
        let _ = wallet_done.await;
        status.set(|s| s.phase = Phase::Stopped);
    });
    Ok(Handle {
        status: status_rx,
        calls: calls_tx,
        stop: Some(stop_tx),
        done,
        invite,
    })
}
