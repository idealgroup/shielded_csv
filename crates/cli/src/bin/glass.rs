//! The Glass Coins command line.
//!
//! ```text
//! glass node   --config glass_coins.toml   # run the services
//! glass wallet --config glass_coins.toml … # drive an account
//! ```

use clap::{Parser, Subcommand};

use glass_cli::wallet::WalletArgs;
use glass_node::cli::NodeArgs;

#[derive(Parser, Debug)]
#[command(
    name = "glass",
    version,
    about = "Glass Coins: private payments on Bitcoin"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run a node: publisher, vRPC, and archive services, selected in the config.
    Node(NodeArgs),
    /// Drive an account: create it, receive an address, pay, and be paid.
    Wallet(WalletArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Node(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(glass_node::cli::run(args)),
        Command::Wallet(args) => glass_cli::wallet::run(args),
    }
}
