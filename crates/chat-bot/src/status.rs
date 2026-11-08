//! What a frontend (the desktop app's tray, the CLI's log) can show about the
//! bot: one struct, replaced whole on every change, watched through a
//! `tokio::sync::watch` channel.

use std::sync::Arc;

use serde::Serialize;
use tokio::sync::watch;

/// Where the bot is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Opening the account and the wallet.
    #[default]
    Starting,
    /// Running, but no owner yet: waiting for someone to join the invite.
    WaitingForOwner,
    /// Paired with the owner; the mini-app is in their chat.
    Connected,
    /// Stopped on request or on a fatal error (`last_error` says which).
    Stopped,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BotStatus {
    pub phase: Phase,
    /// The owner's display name once paired.
    pub owner: Option<String>,
    /// The bot's Delta Chat address.
    pub address: Option<String>,
    /// The bot's invite link (the `https://i.delta.chat/#…` form).
    pub invite: Option<String>,
    /// The proof services answered the last time they were asked.
    pub node_ok: bool,
    pub balance: Option<u64>,
    pub last_error: Option<String>,
}

/// The writing end, shared by the chat side and the wallet task.
#[derive(Debug, Clone)]
pub struct StatusTx(Arc<watch::Sender<BotStatus>>);

impl StatusTx {
    pub fn new() -> (Self, watch::Receiver<BotStatus>) {
        let (tx, rx) = watch::channel(BotStatus::default());
        (Self(Arc::new(tx)), rx)
    }

    /// Change the status in place; watchers see the new value.
    pub fn set(&self, f: impl FnOnce(&mut BotStatus)) {
        self.0.send_modify(f);
    }
}
