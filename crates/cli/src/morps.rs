//! `shielded_csv morps`: the MORPS key directory a network that proves with MORPS
//! runs on (`docs/morps.md` §8). `keygen` writes it and prints its family
//! key, the config's `morps_key`; `key` prints the family key of a file.
//! Keygen draws nothing, so every build of one MORPS revision writes the
//! same file, and the file is built rather than kept in the repository.

use std::path::PathBuf;

use anyhow::Context;
use clap::{Args, Subcommand};

#[derive(Args, Debug)]
pub struct MorpsArgs {
    #[command(subcommand)]
    command: MorpsCommand,
}

#[derive(Subcommand, Debug)]
enum MorpsCommand {
    /// Write the key directory, every network's, to `file` and print its
    /// family key.
    Keygen { file: PathBuf },
    /// Print the family key of the key directory in `file`.
    Key { file: PathBuf },
}

pub fn run(args: MorpsArgs) -> anyhow::Result<()> {
    let key = match args.command {
        MorpsCommand::Keygen { file } => {
            let (bytes, key) = shielded_csv_morps::keygen().context("MORPS keygen")?;
            std::fs::write(&file, bytes).with_context(|| format!("writing {}", file.display()))?;
            key
        }
        MorpsCommand::Key { file } => {
            let bytes =
                std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
            shielded_csv_morps::family_key(&bytes)
                .with_context(|| format!("{} is not a MORPS key directory", file.display()))?
        }
    };
    println!("{}", hex::encode(key));
    Ok(())
}
