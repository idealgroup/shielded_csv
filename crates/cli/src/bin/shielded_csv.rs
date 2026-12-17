//! The Shielded CSV command line.
//!
//! ```text
//! shielded_csv node   --config shielded_csv.toml   # run the services
//! shielded_csv wallet --config shielded_csv.toml … # drive an account
//! shielded_csv faucet --config shielded_csv.toml   # pay new users
//! shielded_csv lightning   --config shielded_csv.toml   # pay Lightning for coins
//! shielded_csv morps keygen morps-keys.bin            # the MORPS key directory
//! ```

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

use shielded_csv_cli::faucet::FaucetArgs;
use shielded_csv_cli::lightning::LightningArgs;
use shielded_csv_cli::morps::MorpsArgs;
use shielded_csv_cli::wallet::WalletArgs;
use shielded_csv_node::cli::NodeArgs;

#[derive(Parser, Debug)]
#[command(
    name = "shielded_csv",
    version,
    about = "Shielded CSV: private payments on Bitcoin"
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
    /// Pay new users from a wallet of its own: once a day per social login
    /// during a campaign, for which the login signs in once.
    Faucet(FaucetArgs),
    /// Pay Lightning for Shielded CSV coins paid to a wallet of its own, and pay
    /// the coins back when Lightning fails.
    Lightning(LightningArgs),
    /// Write the MORPS key directory a network proving with MORPS runs on,
    /// or print a key directory's family key.
    Morps(MorpsArgs),
}

fn main() -> anyhow::Result<()> {
    // The matches go along to the wallet: `pay` reads its `--to` groups
    // from them, which the derived arguments flatten.
    let matches = Cli::command().get_matches();
    match Cli::from_arg_matches(&matches)?.command {
        Command::Node(args) => {
            // A panic in one of the node's tasks ends the node: see
            // `exit_on_panic` for what it would otherwise leave running.
            shielded_csv_node::cli::exit_on_panic();
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(shielded_csv_node::cli::run(args))
        }
        Command::Faucet(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(shielded_csv_cli::faucet::run(args)),
        Command::Lightning(args) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(shielded_csv_cli::lightning::run(args)),
        Command::Morps(args) => shielded_csv_cli::morps::run(args),
        Command::Wallet(args) => shielded_csv_cli::wallet::run(
            args,
            matches
                .subcommand_matches("wallet")
                .expect("the wallet subcommand"),
        ),
    }
}
