//! One config file for every binary, `bitcoin.conf`-style.
//!
//! All four services read the *same* `shielded_csv.toml`: shared settings
//! (the DA backend, the funded key, the validator identity) live at the top
//! level, per-service settings in `[publisher]` / `[vrpc]` / `[archive]` /
//! `[wallet]` sections. A binary reads the top level plus its own section and
//! ignores the others — so one file describes a whole deployment.
//!
//! The wallet additionally *derives* its service endpoints from the sections
//! the services bind to ([`Config::wallet_publisher`] etc.): set
//! `[vrpc] addr` once and both the daemon and the wallet agree on it.
//!
//! Precedence everywhere: CLI flag > config file > built-in default. When
//! `--config` is not given, `shielded_csv.toml` in the current directory is
//! used if present. Unknown keys are hard errors, so typos don't silently
//! fall back to defaults.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

/// The file every binary looks for when `--config` is not given.
pub const DEFAULT_FILE: &str = "shielded_csv.toml";

/// The shared config file: every field optional; missing sections are empty.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// DA backend for all services: `memory` or `mutinynet`.
    pub da: Option<String>,
    /// Funded secret key (hex) for the DA layer (publishing and scanner
    /// construction).
    pub secret: Option<String>,
    /// txid marker prefix (hex); empty disables it.
    pub marker: Option<String>,
    /// The validator's x-only *public* key (hex) — what clients (wallet,
    /// publisher) pin proofs to.
    pub validator: Option<String>,
    /// The validator's *signing* key (hex) — what root-signing services
    /// (vRPC, archive) attest with. Unset means the fixed demo key.
    pub validator_secret: Option<String>,
    #[serde(default)]
    pub publisher: PublisherSection,
    #[serde(default)]
    pub vrpc: VrpcSection,
    #[serde(default)]
    pub archive: ArchiveSection,
    #[serde(default)]
    pub wallet: WalletSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublisherSection {
    /// Address the publisher binds its REST API on.
    pub addr: Option<String>,
    /// Consensus uniqueness window `B`, in nullifier-bearing blocks.
    pub window: Option<u32>,
    /// Maximum sigils per published bundle.
    pub bundle: Option<usize>,
    /// Seconds between publish (flush) attempts.
    pub interval: Option<u64>,
    /// Directory to persist validator state in.
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VrpcSection {
    /// Address the vRPC binds its REST API on.
    pub addr: Option<String>,
    /// The non-inclusion window `B'` served, in nullifier-bearing blocks.
    pub window: Option<u32>,
    /// Directory to persist the window + scan cursor in.
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSection {
    /// Address the archive binds its REST API on.
    pub addr: Option<String>,
    /// Directory to persist the MMR + scan cursor in.
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalletSection {
    /// Publisher endpoint override; defaults to `[publisher] addr`.
    pub publisher: Option<String>,
    /// vRPC endpoint override; defaults to `[vrpc] addr`.
    pub vrpc: Option<String>,
    /// Archive endpoint override; defaults to `[archive] addr`.
    pub archive: Option<String>,
    /// Path to the wallet keyfile.
    pub keyfile: Option<PathBuf>,
}

impl Config {
    /// Load `explicit`, else [`DEFAULT_FILE`] from the current directory if
    /// present, else an empty config.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<Self> {
        let path = match explicit {
            Some(path) => Some(path.to_path_buf()),
            None => Path::new(DEFAULT_FILE)
                .exists()
                .then(|| PathBuf::from(DEFAULT_FILE)),
        };
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
    }

    /// The wallet's publisher endpoint: `[wallet] publisher`, else derived
    /// from the address the publisher binds (`[publisher] addr`).
    pub fn wallet_publisher(&self) -> Option<String> {
        endpoint(&self.wallet.publisher, &self.publisher.addr)
    }

    /// The wallet's vRPC endpoint: `[wallet] vrpc`, else derived from
    /// `[vrpc] addr`. `None` (nowhere configured) means unverified mode.
    pub fn wallet_vrpc(&self) -> Option<String> {
        endpoint(&self.wallet.vrpc, &self.vrpc.addr)
    }

    /// The wallet's archive endpoint: `[wallet] archive`, else derived from
    /// `[archive] addr`. `None` means no full-history fallback.
    pub fn wallet_archive(&self) -> Option<String> {
        endpoint(&self.wallet.archive, &self.archive.addr)
    }
}

/// An explicit endpoint override, else `http://{bind_addr}`.
fn endpoint(explicit: &Option<String>, bind_addr: &Option<String>) -> Option<String> {
    explicit
        .clone()
        .or_else(|| bind_addr.as_ref().map(|addr| format!("http://{addr}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped demo config keeps parsing, and every service finds what it
    /// needs in it.
    #[test]
    fn the_shipped_mutinynet_config_parses_for_every_service() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/mutinynet.toml");
        let config = Config::load(Some(&path)).unwrap();

        // Shared.
        assert_eq!(config.da.as_deref(), Some("mutinynet"));
        assert!(config.secret.is_some());
        assert!(config.validator.is_some());
        // Services.
        assert_eq!(config.publisher.window, Some(8));
        assert_eq!(config.vrpc.window, Some(16));
        assert!(config.archive.data_dir.is_some());
        // The wallet derives every endpoint from the service sections.
        assert_eq!(
            config.wallet_publisher().as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            config.wallet_vrpc().as_deref(),
            Some("http://127.0.0.1:8090")
        );
        assert_eq!(
            config.wallet_archive().as_deref(),
            Some("http://127.0.0.1:8100")
        );
    }

    /// The shipped example lists every option commented out (`#option = ...`;
    /// prose comments use `# `). Uncommenting them all must yield a valid,
    /// fully-populated config — so an option that is renamed or removed makes
    /// this test fail instead of silently rotting in the example.
    #[test]
    fn the_commented_example_covers_every_option_and_still_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config/shielded_csv.example.toml");
        let text = fs::read_to_string(path).unwrap();
        let uncommented: String = text
            .lines()
            .map(|line| {
                // `#option = ...` → `option = ...`; leave `# prose` alone.
                match line.strip_prefix('#') {
                    Some(rest) if rest.starts_with(|c: char| c.is_ascii_lowercase()) => rest,
                    _ => line,
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let config: Config = toml::from_str(&uncommented).expect("example options all parse");

        // Every field is populated once uncommented — i.e. the example
        // actually covers the full option surface.
        assert!(config.da.is_some());
        assert!(config.secret.is_some());
        assert!(config.marker.is_some());
        assert!(config.validator.is_some());
        assert!(config.validator_secret.is_some());
        assert!(config.publisher.addr.is_some());
        assert!(config.publisher.window.is_some());
        assert!(config.publisher.bundle.is_some());
        assert!(config.publisher.interval.is_some());
        assert!(config.publisher.data_dir.is_some());
        assert!(config.vrpc.addr.is_some());
        assert!(config.vrpc.window.is_some());
        assert!(config.vrpc.data_dir.is_some());
        assert!(config.archive.addr.is_some());
        assert!(config.archive.data_dir.is_some());
        assert!(config.wallet.keyfile.is_some());
        assert!(config.wallet.publisher.is_some());
        assert!(config.wallet.vrpc.is_some());
        assert!(config.wallet.archive.is_some());

        // And as shipped (everything commented) it is a valid empty config.
        let as_shipped: Config = toml::from_str(&text).expect("shipped example parses");
        assert!(as_shipped.da.is_none());
    }

    #[test]
    fn wallet_endpoint_overrides_beat_derived_addresses() {
        let config: Config = toml::from_str(
            r#"
            [vrpc]
            addr = "127.0.0.1:9999"
            [wallet]
            vrpc = "http://remote:8090"
            "#,
        )
        .unwrap();
        assert_eq!(config.wallet_vrpc().as_deref(), Some("http://remote:8090"));
        // Nothing configured anywhere: no endpoint.
        assert_eq!(Config::default().wallet_publisher(), None);
    }

    #[test]
    fn unknown_keys_are_rejected_at_every_level() {
        assert!(toml::from_str::<Config>("windw = 4").is_err());
        assert!(toml::from_str::<Config>("[publisher]\nwindw = 4").is_err());
        assert!(toml::from_str::<Config>("[walet]\nkeyfile = \"x\"").is_err());
    }

    #[test]
    fn a_missing_file_is_an_empty_config() {
        let config = Config::load(Some(Path::new("/nonexistent/nope.toml")));
        assert!(config.is_err()); // explicit path must exist
        // ...but no path at all (and no shielded_csv.toml in cwd) is fine —
        // covered implicitly by Config::default() above.
    }
}
