//! The Glass Coins command line.
//!
//! ```text
//! glass node   --config glass_coins.toml   # run the services
//! glass wallet --config glass_coins.toml … # drive an account
//! ```

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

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
    // The matches go along to the wallet: `pay` reads its `--to` groups
    // from them, which the derived arguments flatten.
    let matches = Cli::command().get_matches();
    match Cli::from_arg_matches(&matches)?.command {
        Command::Node(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(glass_node::cli::run(args)),
        Command::Wallet(args) => glass_cli::wallet::run(
            args,
            matches
                .subcommand_matches("wallet")
                .expect("the wallet subcommand"),
        ),
    }
}
