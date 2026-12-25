//! The Glass Coins node: one process running any combination of the five
//! service roles, selected in the config (`enable = true` per section) —
//! bitcoind-style.
//!
//! ```text
//!                    ┌── publisher API  ([publisher] addr)
//! DA --scan--> ONE --┼── vRPC API       ([vrpc] addr)
//!            ledger  ├── archive API    ([archive] addr)
//!                    └── validator API  ([validator] addr)
//! courier mailbox ───── courier API    ([courier] addr)
//! ```
//!
//! Every enabled ledger role reads and commits to **one shared ledger** of the most
//! capable shape they require (`build_services` picks it): a publisher and/or
//! vRPC share a pruned non-inclusion ledger; adding the archive upgrades it to
//! a full ledger with unbounded retention (the archive needs the history tree
//! and every window checkpoint). Exactly one committer (the publisher when
//! enabled, else the vRPC, else the archive) ingests each scanned block, so
//! there is a single cursor and no cross-service divergence. The validator
//! is the only role holding the root-signing key: it reads that same ledger
//! and signs the roots it has had.
//!
//! Compared to one process per role this shares the DA scanner (one esplora
//! poll instead of three), the ledger state, and —
//! with `da = "memory"` — the in-process DA log itself, so the whole verified
//! payment loop works offline in a single process.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use secp256k1::SecretKey;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::archive::{self as archive_server, SharedArchive};
use glass_core::archive::Archive;

use crate::bridge::{self, Bridge, BridgeConfig};
use crate::config::Config;
use crate::courier::{self, CourierLimits, CourierStore};
use crate::da::annex::Carrier;
use crate::da::memory::MemoryDa;
use crate::da::{NullifierDa, NullifierScanner, ScannedBlock};
use crate::explorer;
use crate::payout::Payer;
use crate::publications::{PublicationIndex, PublicationLedger, PublishedBlock};
use crate::publisher::server as publisher_server;
use crate::publisher::{LogOfAnotherVersion, Publisher, PublisherConfig, server::SharedPublisher};
use crate::publisher::{MAX_BUNDLE_SIGILS, MAX_QUEUE_SIGILS};
use crate::rpc::in_place;
use crate::scan_journal::{PendingScan, ScanJournal};
use crate::validator::{self as validator_server, Attestations, ValidatorLedger};
use crate::vrpc as vrpc_server;
use glass_core::claim::sigil::PublisherKey;
#[cfg(test)]
use glass_core::ledger::StateRoot;
use glass_core::ledger::{
    Archival, Cursor, Ledger, LedgerConfig, Pruned, SCAN_TRAIL_LEN, SharedLedger, SigilStore, share,
};
use glass_core::parameters::Consensus;
use glass_core::parameters::NetworkId;
use glass_core::parameters::Sequencing;
use glass_core::resource::id::PublicKey;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{FullVrpc, Vrpc, VrpcConfig};
use glass_morps::network::NetworkProver;

#[derive(Args, Debug)]
pub struct NodeArgs {
    /// The shared `glass_coins.toml` config file (see the `config` module).
    /// Services are enabled per section (`enable = true`); CLI flags below
    /// override the shared top-level settings.
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// DA backend: `memory` (offline, default), `mutinynet`, `regtest` (a
    /// local `bitcoind -regtest`) or `bitcoin` (a mainnet `bitcoind`, which
    /// may be pruned); see `[bitcoind]` in the config.
    #[arg(long)]
    da: Option<String>,
    /// Consensus uniqueness window `B`, in nullifier-bearing blocks
    /// [default: `B` = 10000]; at least the maximum anchor age `A`. A
    /// protocol parameter — identical on every node.
    #[arg(long)]
    uniqueness_window: Option<u32>,
    /// Consensus maximum anchor age `A`, in nullifier-bearing blocks
    /// [default: `A` = 100]; at most `B`. A protocol parameter — identical on
    /// every node.
    #[arg(long)]
    max_anchor_age: Option<u32>,
    /// Funded secret key (hex) — required for `--da mutinynet`. Falls back to
    /// `GLASS_DA_SECRET` in the environment, which keeps it off the command line.
    #[arg(long)]
    secret: Option<String>,
    /// txid marker prefix (hex); empty disables it.
    #[arg(long)]
    marker: Option<String>,
    /// Replay from this DA block, inclusive; 0 scans from genesis.
    /// Unset starts a fresh ledger at the tip. Changing this setting requires
    /// a fresh data directory; use the same origin to reconstruct a network.
    #[arg(long)]
    scan_start_height: Option<u32>,
    /// Where the publisher puts its bundles on a Bitcoin DA: `annex`
    /// (default) or `witness` (commit-reveal). The node reads both.
    #[arg(long)]
    da_publish: Option<String>,
    /// Sequencing mode: `l1` (default) or `validator`. A protocol parameter
    /// — identical on every node.
    #[arg(long)]
    sequencing: Option<String>,
    /// A task instead of running the services.
    #[command(subcommand)]
    command: Option<NodeCommand>,
}

/// The node's tasks besides running.
#[derive(clap::Subcommand, Debug)]
pub enum NodeCommand {
    /// Generate the validator's service key and write its secret key file
    /// (`[validator] service_key_file`), printing the 49-byte public key
    /// (`[validator] service_key`). Builds every active bottom subtree, about
    /// 82 s each in a release build, one after another.
    Keygen(KeygenArgs),
    /// Review the accounts the bridge's gate holds, and resume its rate
    /// brake. Works on the files under `[bridge] data_dir` of the node's
    /// `--config` (given before `gate`), on the bridge's host, while the
    /// bridge runs; it needs no restart. Run it as the bridge's user, so the
    /// bridge can read what it writes.
    #[command(subcommand)]
    Gate(GateCommand),
}

#[derive(clap::Subcommand, Debug)]
pub enum GateCommand {
    /// List the accounts held for review in this epoch, longest held first,
    /// and say whether the brake is tripped.
    Held {
        /// List the accounts already released or rejected too.
        #[arg(long)]
        all: bool,
    },
    /// Let held accounts have their tokens the next time they ask, flagged
    /// or not and whether or not the brake is tripped.
    Release {
        /// The accounts, as `gate held` lists them.
        #[arg(required = true)]
        accounts: Vec<String>,
    },
    /// Refuse held accounts for the rest of the epoch, or until released.
    Reject {
        /// The accounts, as `gate held` lists them.
        #[arg(required = true)]
        accounts: Vec<String>,
    },
    /// Issue new batches again after the rate brake tripped. Accounts held
    /// meanwhile stay held until released.
    Resume,
}

#[derive(Args, Debug)]
pub struct KeygenArgs {
    /// The secret key file to write; refused if it exists.
    #[arg(long)]
    out: PathBuf,
    /// The key's active leaves `START END` (`[validator] service_leaves`):
    /// whole bottom subtrees of 2^16 leaves, which roots, blocks and
    /// receipts split ([`glass_core::validator::Duties`]).
    #[arg(long, num_args = 2, value_names = ["START", "END"])]
    leaves: Vec<u64>,
    /// The key's 32-byte secret seed (hex); unset reads
    /// `GLASS_SERVICE_SEED`, which keeps it off the command line.
    #[arg(long)]
    seed: Option<String>,
    /// The validator's `[validator] data_dir`, to leave the bottom subtrees
    /// the duties sign in first cached there, so the node's first
    /// signatures need not build them.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// Everything resolved from CLI + config + defaults.
struct Settings {
    da: String,
    /// The consensus every service runs, persisted with the ledger.
    consensus: Consensus,
    /// Under L1 sequencing, the one publisher whose bundles count, which
    /// the ledger attributes sigils to and receipts verify under; `None`
    /// under validator sequencing, where the validator is the publisher.
    publisher_key: Option<PublicKey>,
    /// Under validator sequencing, the validator's service key: what
    /// carried blocks and receipts verify under, and whose service ID the
    /// ledger attributes sigils to.
    validator_pubkey: Option<glass_core::xmss::PublicKey>,
    secret: Option<String>,
    /// The DA txid marker (hex), persisted with the ledger.
    marker: &'static str,
    /// Use the unbound network identity in in-process test nodes.
    unbound_for_testing: bool,
    /// Inclusive network replay boundary, persisted with the ledger.
    scan_start_height: Option<u32>,
    /// The genesis deposit every ledger's block 1 carries, persisted with
    /// the ledger.
    genesis_deposit: Option<glass_core::claim::deposit::GenesisDeposit>,
    /// The file that must name the network's nonce for this node to start a
    /// new ledger ([`check_ledger_start`]); unset, no permit is needed.
    ledger_start_permit: Option<PathBuf>,
    /// Where the publisher puts its bundles on a Bitcoin DA.
    carrier: Carrier,
    publisher: Option<PublisherSettings>,
    vrpc: Option<VrpcSettings>,
    archive: Option<ArchiveSettings>,
    courier: Option<CourierSettings>,
    validator: Option<ValidatorSettings>,
    /// A validator elsewhere whose signatures the proof services relay, when
    /// this node does not run one, and the key the node pins it to: only
    /// that key's signatures are relayed.
    validator_relay: Option<(String, glass_core::xmss::PublicKey)>,
    /// The explorer API's address, when it runs.
    explorer: Option<String>,
    bridge: Option<BridgeSettings>,
    /// How `da = "regtest"` and `da = "bitcoin"` reach their bitcoind.
    bitcoind: crate::da::network::RpcConfig,
}

impl Settings {
    /// The identity of the network this node is one of: what its ledger's
    /// genesis leaf commits and its validator signs under.
    fn network(&self) -> NetworkId {
        if self.unbound_for_testing {
            NetworkId::unbound()
        } else {
            NetworkId::derive(
                &self.consensus,
                self.marker,
                self.publisher_key.as_ref(),
                self.validator_pubkey.as_ref(),
            )
        }
    }
}

struct GateSettings {
    config: crate::gate::GateConfig,
    signin: Option<crate::gate::Signin>,
    limits: crate::gate::Limits,
    /// What the Lightning payout service spends tokens with, if it may.
    spend_key: Option<crate::spend::SpendKey>,
}

struct BridgeSettings {
    addr: String,
    data_dir: Option<PathBuf>,
    key: glass_core::claim::withdrawal::BridgeKey,
    depth: u32,
    policy: glass_core::claim::withdrawal::WithdrawalPolicy,
    /// The funded L1 key payouts are broadcast from; recorded only without.
    payout_key: Option<SecretKey>,
    /// The post gate, when new coins need a withdrawal token.
    gate: Option<GateSettings>,
    /// The prover every claim is decided with, for this node's consensus.
    prover: NetworkProver,
    /// The Lightning payout service's URL, which the status names.
    lightning: String,
    /// The days new withdrawals are taken on.
    window: glass_core::claim::withdrawal::WithdrawalWindow,
}

struct PublisherSettings {
    addr: String,
    bundle: usize,
    max_queue: usize,
    interval: u64,
    /// What its publications pay on a Bitcoin DA.
    fees: crate::da::fees::FeePolicy,
    data_dir: Option<std::path::PathBuf>,
    /// Where the node writes its DA funding address at each start.
    address_file: Option<std::path::PathBuf>,
    /// Under L1 sequencing, the identity this publisher signs its DA
    /// bundles and receipts with; `None` under validator sequencing, where
    /// the validator is the publisher.
    key: Option<PublisherKey>,
    /// Under validator sequencing, the co-located validator's key, which
    /// signs receipts and blocks, and the minimum time between blocks.
    sequencing: Option<(Arc<ValidatorKey>, Duration)>,
}

struct VrpcSettings {
    addr: String,
    /// Retention `B'`: how many recent nullifier-bearing blocks the vRPC keeps
    /// in full, which bounds how far back it can serve proofs.
    retention: u32,
    data_dir: Option<std::path::PathBuf>,
}

struct ArchiveSettings {
    addr: String,
    data_dir: Option<std::path::PathBuf>,
    persist_snapshots: bool,
}

struct ValidatorSettings {
    addr: String,
    /// The process's one validator key, which signs roots.
    key: Arc<ValidatorKey>,
}

struct CourierSettings {
    addr: String,
    url: glass_core::courier::PublicUrl,
    data_dir: PathBuf,
    limits: CourierLimits,
}

/// The `da` value that selects Bitcoin mainnet.
const MAINNET_DA: &str = "bitcoin";

/// Secret keys anyone with the repository has: the fixed demo keys a role
/// falls back to without one of its own (publisher `0x22…`, bridge
/// `0x33…`), and the keys the shipped configs, examples and tests use
/// (`0x11…`, `0x44…`, `0x07…`, and the Mutinynet test wallet
/// `1234567890abcdef…`). Fine on a test chain; on mainnet a DA key among
/// them is a wallet anyone can drain, and a signing key among them lets
/// anyone sign for the network, so `da = "bitcoin"` refuses all of them.
const PUBLIC_TEST_SECRETS: [[u8; 32]; 6] = [
    [0x11; 32],
    [0x22; 32],
    [0x33; 32],
    [0x44; 32],
    [0x07; 32],
    [
        0x12, 0x34, 0x56, 0x78, 0x90, 0xab, 0xcd, 0xef, 0x12, 0x34, 0x56, 0x78, 0x90, 0xab, 0xcd,
        0xef, 0x12, 0x34, 0x56, 0x78, 0x90, 0xab, 0xcd, 0xef, 0x12, 0x34, 0x56, 0x78, 0x90, 0xab,
        0xcd, 0xef,
    ],
];

/// The keys of [`PUBLIC_TEST_SECRETS`], as `key` makes one from a secret.
fn public_test_keys<K>(key: impl Fn(SecretKey) -> K) -> impl Iterator<Item = K> {
    (PUBLIC_TEST_SECRETS.iter())
        .map(move |secret| key(SecretKey::from_slice(secret).expect("a valid test key")))
}

/// What `da = "bitcoin"` refuses before it reaches the chain, where its DA
/// key pays real fees:
///
/// - `da_publish = "annex"`: Bitcoin Core does not relay a non-empty annex,
///   so no publication would ever leave the node's own mempool.
/// - Any key of [`PUBLIC_TEST_SECRETS`], for any Schnorr role: the DA
///   funding key, the publisher's (including its demo default under L1
///   sequencing) and the bridge's (including its demo default), and the
///   public key of one pinned as the network's publisher by a node that
///   does not sign as it. Keys are compared by their x-only public keys,
///   which is all any role signs or pays to, so a key's negation, with the
///   same x-only key and funding address, is refused too.
/// - A public test service key ([`glass_core::xmss::PublicKey::is_public_test_key`]) as the
///   validator's `[validator] service_key`, signing or pinned. The key has
///   no demo default, and a build without `testing` reads no sparse test
///   key from its key file ([`glass_core::xmss::SecretKey::from_bytes`]).
/// - `[bridge] payout_secret`: the bridge would pay real bitcoin for coins
///   that are demo issuance, backed by nothing.
/// - A `[bitcoind] url` that is not on the loopback interface: JSON-RPC is
///   plain HTTP, and its credentials and the node's transactions would
///   cross the network in the clear. A remote node is reached through an
///   SSH tunnel's local end.
fn refuse_unsafe_mainnet(settings: &Settings) -> anyhow::Result<()> {
    let refuse = |what: &str| -> anyhow::Result<()> {
        anyhow::bail!("refusing to run on Bitcoin mainnet (da = \"{MAINNET_DA}\"): {what}")
    };
    if settings.carrier == Carrier::Annex {
        refuse(
            "da_publish is \"annex\" (the default), which Bitcoin Core does not relay; set \
             da_publish = \"witness\"",
        )?;
    }
    // By the x-only key the funding address is derived from: a key and its
    // negation have the same one, and so the same address.
    let funding = |key: SecretKey| key.x_only_public_key(secp256k1::SECP256K1).0;
    if let Some(secret) = settings.secret.as_deref()
        && let Ok(secret) = SecretKey::from_str(secret)
        && public_test_keys(funding).any(|key| key == funding(secret))
    {
        refuse("the DA funding key is a public demo or test key, which anyone can spend from")?;
    }
    if let Some(publisher) = &settings.publisher
        && let Some(key) = &publisher.key
        && public_test_keys(PublisherKey::new).any(|demo| demo.public() == key.public())
    {
        refuse("[publisher] secret is unset or a public demo or test key")?;
    }
    // A node that does not sign pins the network's publisher by its public
    // key; a demo key there makes a network anyone can sign for.
    if public_test_keys(PublisherKey::new).any(|demo| Some(demo.public()) == settings.publisher_key)
    {
        refuse("[publisher] pubkey is a public demo or test key")?;
    }
    // The validator's service key, pinned by every node of the network.
    if (settings.validator_pubkey.iter())
        .chain(settings.validator_relay.iter().map(|(_, key)| key))
        .any(|key| key.is_public_test_key())
    {
        refuse("[validator] service_key is a public test service key")?;
    }
    if let Some(bridge) = &settings.bridge {
        if bridge.payout_key.is_some() {
            refuse(
                "[bridge] payout_secret would pay real bitcoin for coins that are demo \
                 issuance; unset it, and the bridge records payouts only",
            )?;
        }
        let ours = bridge.key.public();
        if public_test_keys(glass_core::claim::withdrawal::BridgeKey::new)
            .any(|demo| demo.public() == ours)
        {
            refuse("[bridge] secret is unset or a public demo or test key")?;
        }
        // Anyone could sign themselves passes for any number of accounts.
        if let Some(signin) = bridge.gate.as_ref().and_then(|gate| gate.signin.as_ref())
            && public_test_keys(funding).any(|demo| demo == signin.key.0)
        {
            refuse("[bridge.gate.signin] key is a public demo or test key")?;
        }
    }
    let loopback = reqwest::Url::parse(&settings.bitcoind.url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            let ip = host.trim_start_matches('[').trim_end_matches(']');
            Some(
                host == "localhost"
                    || ip
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback()),
            )
        })
        .unwrap_or(false);
    if !loopback {
        refuse(
            "[bitcoind] url is not on the loopback interface (127.0.0.1, ::1 or localhost); \
             JSON-RPC is plain HTTP, so reach a remote node through an SSH tunnel",
        )?;
    }
    Ok(())
}

/// Where a node that does not keep its keys in the config file reads them:
/// the unit's `EnvironmentFile`, so they need not sit in a readable config
/// or on the command line.
const DA_SECRET_ENV: &str = "GLASS_DA_SECRET";
const PUBLISHER_SECRET_ENV: &str = "GLASS_PUBLISHER_SECRET";
const SERVICE_SEED_ENV: &str = "GLASS_SERVICE_SEED";
const BRIDGE_PAYOUT_SECRET_ENV: &str = "GLASS_BRIDGE_PAYOUT_SECRET";

/// The secret in environment variable `name`, for a service that is enabled.
fn secret_from_env(name: &str, enabled: Option<bool>) -> Option<String> {
    enabled
        .unwrap_or(false)
        .then(|| std::env::var(name).ok())
        .flatten()
}

// BIP340 normalizes key parity: k and -k have the same P2TR funding script.
fn validate_payout_funding_key(da_key: SecretKey, payout_key: SecretKey) -> anyhow::Result<()> {
    let script = |secret: SecretKey| {
        let pair = secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &secret);
        ::bitcoin::ScriptBuf::new_p2tr(secp256k1::SECP256K1, pair.x_only_public_key().0, None)
    };
    anyhow::ensure!(
        script(da_key) != script(payout_key),
        "[bridge] payout_secret shares the DA funding address: payouts and publications would spend the same outputs; give the bridge a key of its own"
    );
    Ok(())
}

/// The L1 publisher's protocol identity: what ingest attributes accepted
/// sigils to and what receipts verify under, a key of its own, which signs
/// bundles and receipts, separate from the DA funding key (`secret`) and
/// the validator's service key. Under validator sequencing the validator
/// is the publisher, and `[publisher]`'s keys are not read: `None`.
///
/// Returns the identity and the key that signs as it.
fn resolve_publisher(
    file: &Config,
    sequencing: Sequencing,
) -> anyhow::Result<Option<(PublicKey, PublisherKey)>> {
    match sequencing {
        Sequencing::L1 => {
            let publisher_secret = match file
                .publisher
                .secret
                .clone()
                .or_else(|| secret_from_env(PUBLISHER_SECRET_ENV, file.publisher.enable))
            {
                Some(hex) => {
                    SecretKey::from_str(&hex).context("parsing [publisher] secret as a hex key")?
                }
                None => {
                    if file.publisher.enable.unwrap_or(false) {
                        eprintln!(
                            "warning: [publisher] secret is not set, so the publisher signs with \
                             the public demo key; anyone with the repository can sign bundles \
                             this node accepts, so the pinned publisher is not permissioned. Set \
                             [publisher] secret to a private key."
                        );
                    }
                    SecretKey::from_slice(&[0x22; 32]).expect("fixed demo key is valid")
                }
            };
            // Every node role pins the publisher: a node that does not
            // publish names it by `[publisher] pubkey`; one that does derives
            // it from its secret.
            let signer = PublisherKey::new(publisher_secret);
            let publisher_key = match file.publisher.pubkey.as_deref() {
                Some(hex) => {
                    let pinned = parse_publisher_pubkey(hex)?;
                    if file.publisher.enable.unwrap_or(false) && pinned != signer.public() {
                        anyhow::bail!("[publisher] pubkey does not match [publisher] secret");
                    }
                    pinned
                }
                None if file.publisher.enable.unwrap_or(false) => signer.public(),
                None => anyhow::bail!(
                    "[publisher] pubkey is required on a node that does not publish: it names \
                     the one publisher whose bundles the ledger accepts"
                ),
            };
            Ok(Some((publisher_key, signer)))
        }
        Sequencing::Validator => Ok(None),
    }
}

fn parse_publisher_pubkey(hex: &str) -> anyhow::Result<PublicKey> {
    secp256k1::XOnlyPublicKey::from_str(hex)
        .map(PublicKey)
        .context("parsing [publisher] pubkey as an x-only key")
}

fn parse_service_key(hex: &str) -> anyhow::Result<glass_core::xmss::PublicKey> {
    let bytes = hex::decode(hex).context("parsing [validator] service_key as hex")?;
    glass_core::xmss::PublicKey::from_bytes(&bytes)
        .map_err(|e| anyhow::anyhow!("parsing [validator] service_key: {e}"))
}

/// The validator's one key: the service key `[validator] service_key_file` holds
/// (written by `glass node keygen`), which must be `[validator]
/// service_key` over `[validator] service_leaves`, signing each duty through
/// its leaf store in `[validator] data_dir`.
fn open_validator_key(
    section: &crate::config::ValidatorSection,
) -> anyhow::Result<Arc<ValidatorKey>> {
    use glass_core::validator::Duties;
    let path = section.service_key_file.as_ref().context(
        "[validator] service_key_file is required to run the validator: write it with `glass node keygen`",
    )?;
    let service = crate::validator::read_key_file(path)
        .with_context(|| format!("reading [validator] service_key_file {}", path.display()))?;
    let pinned = parse_service_key(section.service_key.as_deref().context(
        "[validator] service_key is required to run the validator: the key file is checked \
         against it",
    )?)?;
    anyhow::ensure!(
        service.public_key() == pinned,
        "[validator] service_key_file holds another key than [validator] service_key"
    );
    let [start, end] = section
        .service_leaves
        .context("[validator] service_leaves = [start, end] is required to run the validator")?;
    anyhow::ensure!(
        service.active() == (start..end),
        "[validator] service_key_file is active over leaves {:?}, not [validator] service_leaves {:?}",
        service.active(),
        start..end
    );
    let dir = section
        .data_dir
        .as_ref()
        .context("[validator] data_dir is required: it keeps the duties' leaf stores")?;
    let duties = Duties::of(start..end)
        .map_err(|_| anyhow::anyhow!("[validator] service_leaves is too small to split by duty"))?;
    let stores = crate::validator::key_file_stores(path, dir, &pinned, &duties)
        .context("opening the validator's leaf stores")?;
    let cache = service.share();
    let key = ValidatorKey::new(service, stores)
        .map(Arc::new)
        .map_err(|_| anyhow::anyhow!("[validator] service_leaves does not fit the key"))?;
    crate::validator::keep_subtrees(&key, cache, dir.clone());
    Ok(key)
}

/// `glass node keygen`: the service key of the seed over the leaves,
/// written to its secret key file; the public key printed.
fn keygen(args: KeygenArgs) -> anyhow::Result<()> {
    let seed: [u8; 32] = hex::decode(
        args.seed
            .or_else(|| std::env::var(SERVICE_SEED_ENV).ok())
            .context("a seed is required: --seed or GLASS_SERVICE_SEED")?,
    )
    .ok()
    .and_then(|bytes| bytes.try_into().ok())
    .context("the seed must be 32 bytes of hex")?;
    let [start, end] = args.leaves[..] else {
        anyhow::bail!("--leaves takes START END");
    };
    let duties = glass_core::validator::Duties::of(start..end)
        .map_err(|_| anyhow::anyhow!("--leaves is too small to split by duty"))?;
    let began = std::time::Instant::now();
    let key = glass_core::xmss::SecretKey::generate(&seed, start..end)
        .map_err(|_| anyhow::anyhow!("--leaves must be whole subtrees of 2^16 leaves"))?;
    crate::validator::write_key_file(&args.out, &key)
        .with_context(|| format!("writing {}", args.out.display()))?;
    if let Some(dir) = &args.data_dir {
        std::fs::create_dir_all(dir).context("creating --data-dir")?;
        // The subtree each duty signs in first.
        let firsts: std::collections::BTreeSet<u64> =
            [duties.roots, duties.blocks, duties.receipts]
                .into_iter()
                .map(|range| range.start >> (glass_core::xmss::GLASS_HEIGHT / 2))
                .collect();
        for index in firsts {
            let bytes = key.subtree(index).expect("an active subtree");
            crate::validator::write_subtree(dir, index, &bytes)
                .with_context(|| format!("caching bottom subtree {index} in {}", dir.display()))?;
        }
    }
    eprintln!(
        "wrote {} in {:.1} s; set [validator] service_key_file to it, service_leaves = [{start}, {end}], and",
        args.out.display(),
        began.elapsed().as_secs_f64()
    );
    println!(
        "service_key = \"{}\"",
        hex::encode(key.public_key().to_bytes())
    );
    Ok(())
}

/// `glass node gate …`: the operator's side of [`crate::gate_review`].
fn review_gate(command: GateCommand, bridge: &crate::config::BridgeSection) -> anyhow::Result<()> {
    use crate::gate_review::{Decision, decide, overview, resume};
    let (Some(epoch), Some(dir)) = (&bridge.gate.epoch, &bridge.data_dir) else {
        anyhow::bail!(
            "the config has no gate to review: it needs [bridge] data_dir and [bridge.gate] epoch"
        );
    };
    let decide = |accounts: Vec<String>, decision, done: &str| -> anyhow::Result<()> {
        decide(dir, epoch, &accounts, decision)?;
        for account in accounts {
            println!("{done} {account}");
        }
        Ok(())
    };
    match command {
        GateCommand::Held { all } => {
            let overview = overview(dir, epoch)?;
            println!("account\tprovider\thandle\trules\theld since\trequests\tdecision");
            for (account, held, decision) in &overview.accounts {
                let decision = match decision {
                    None => "-",
                    Some(_) if !all => continue,
                    Some(Decision::Released) => "released",
                    Some(Decision::Rejected) => "rejected",
                };
                println!(
                    "{account}\t{}\t{}\t{}\t{}\t{}\t{decision}",
                    held.provider,
                    held.handle,
                    held.rules.join(","),
                    held.since,
                    held.requests,
                );
            }
            if overview.tripped {
                println!("the rate brake is tripped: new accounts are held until `gate resume`");
            }
            Ok(())
        }
        GateCommand::Release { accounts } => decide(accounts, Decision::Released, "released"),
        GateCommand::Reject { accounts } => decide(accounts, Decision::Rejected, "rejected"),
        GateCommand::Resume => {
            println!(
                "{}",
                if resume(dir, epoch)? {
                    "resumed: new batches are issued again"
                } else {
                    "the rate brake is not tripped"
                }
            );
            Ok(())
        }
    }
}

/// The fee policy `[publisher]` sets (see [`crate::da::fees`]): a floor of
/// at least 1 sat/vB, a cap of at least the floor (default 10 sat/vB, or
/// the floor if higher), a confirmation target of 1 to 1008 blocks, and the
/// blocks a publication waits before its fee is raised (default 0, never).
fn publisher_fees(
    section: &crate::config::PublisherSection,
) -> anyhow::Result<crate::da::fees::FeePolicy> {
    use crate::da::fees::{DEFAULT_TARGET_BLOCKS, FeePolicy, FeeRate};
    let rate = |name: &str, sat_per_vb: f64| {
        FeeRate::from_sat_per_vb(sat_per_vb)
            .with_context(|| format!("[publisher] {name} must be a positive rate in sat/vB"))
    };
    let floor = match section.fee_floor {
        Some(floor) => rate("fee_floor", floor)?,
        None => FeeRate::MIN_RELAY,
    };
    anyhow::ensure!(
        floor >= FeeRate::MIN_RELAY,
        "[publisher] fee_floor must be at least 1 sat/vB, the least every Bitcoin node relays"
    );
    let cap = match section.fee_cap {
        Some(cap) => rate("fee_cap", cap)?,
        None => floor.max(FeeRate::from_sat_per_kvb(10_000)),
    };
    anyhow::ensure!(
        cap >= floor,
        "[publisher] fee_cap must be at least fee_floor"
    );
    let target_blocks = section.fee_target_blocks.unwrap_or(DEFAULT_TARGET_BLOCKS);
    anyhow::ensure!(
        (1..=1008).contains(&target_blocks),
        "[publisher] fee_target_blocks must be between 1 and 1008, the targets bitcoind estimates"
    );
    Ok(FeePolicy {
        floor,
        cap,
        target_blocks,
        bump_after: section.fee_bump_blocks.unwrap_or(0),
    })
}

/// Settings the config file sets that this node, as configured, never
/// reads: each is reported at startup, so an operator does not tune a value
/// that changes nothing.
fn ignored_settings(file: &Config, sequencing: Sequencing, da: &str) -> Vec<String> {
    let mut ignored = Vec::new();
    let estimates = matches!(da, "regtest" | MAINNET_DA);
    for (name, set) in [
        ("fee_cap", file.publisher.fee_cap.is_some()),
        (
            "fee_target_blocks",
            file.publisher.fee_target_blocks.is_some(),
        ),
        ("fee_bump_blocks", file.publisher.fee_bump_blocks.is_some()),
    ] {
        if set && !estimates {
            ignored.push(format!(
                "[publisher] {name} is not used on da = \"{da}\": only a bitcoind backend \
                 (regtest or bitcoin) is asked for a fee estimate or has its publications' fees \
                 raised, and publications here pay fee_floor"
            ));
        }
    }
    if file.publisher.fee_floor.is_some() && da == "memory" {
        ignored.push(
            "[publisher] fee_floor is not used on da = \"memory\", which pays no fees".to_string(),
        );
    }
    if let Some(ms) = file.validator.block_time_ms
        && sequencing == Sequencing::L1
    {
        ignored.push(format!(
            "[validator] block_time_ms = {ms} is not used under L1 sequencing: the validator \
             sequences no blocks, and bundles go out every [publisher] interval seconds"
        ));
    }
    if sequencing == Sequencing::Validator {
        for (set, name) in [
            (file.publisher.secret.is_some(), "secret"),
            (file.publisher.pubkey.is_some(), "pubkey"),
        ] {
            if set {
                ignored.push(format!(
                    "[publisher] {name} is not used under validator sequencing: the validator \
                     is the publisher, and its service key signs receipts and blocks"
                ));
            }
        }
    }
    if let Some(retention) = file.vrpc.retention
        && file.vrpc.enable.unwrap_or(false)
        && file.archive.enable.unwrap_or(false)
    {
        ignored.push(format!(
            "[vrpc] retention = {retention} is not used beside an enabled [archive]: the two \
             share one ledger that keeps every block, so the vRPC serves proofs over all history"
        ));
    }
    ignored
}

pub async fn run(opts: NodeArgs) -> anyhow::Result<()> {
    let gate_command = match opts.command {
        Some(NodeCommand::Keygen(args)) => return keygen(args),
        Some(NodeCommand::Gate(command)) => Some(command),
        None => None,
    };
    // Precedence: CLI flag > config file > built-in default.
    let file = Config::load(opts.config.as_deref())?;
    if let Some(command) = gate_command {
        return review_gate(command, &file.bridge);
    }
    let genesis_deposit = file.genesis_deposit()?;
    let nonce = file.nonce()?;
    let proof_system = file.proof_system()?;
    let morps_keys = file.morps_keys()?;
    let sequencing: Sequencing = opts
        .sequencing
        .clone()
        .or(file.sequencing.clone())
        .map(|name| name.parse().map_err(anyhow::Error::msg))
        .transpose()?
        .unwrap_or_default();
    let da = opts
        .da
        .or(file.da.clone())
        .unwrap_or_else(|| "memory".into());
    for ignored in ignored_settings(&file, sequencing, &da) {
        eprintln!("warning: {ignored}");
    }

    if file.validator.url.is_some() && file.validator.enable.unwrap_or(false) {
        anyhow::bail!(
            "[validator] url names a validator elsewhere, but this node runs the validator \
             itself and signs its proofs' roots in-process — remove one of the two"
        );
    }

    // A relay hands wallets what `[validator] url` answers as the
    // validator's signatures, so it needs the key to hold that answer to.
    // Under L1 sequencing nothing else names the validator: the network
    // identity signatures are made under does not commit its key.
    let validator_relay = match &file.validator.url {
        Some(url) => {
            let hex = file.validator.service_key.as_deref().context(
                "[validator] service_key is required with [validator] url: the node relays \
                 only signatures made by the validator key it pins",
            )?;
            Some((url.clone(), parse_service_key(hex)?))
        }
        None => None,
    };

    let validator_enabled = file.validator.enable.unwrap_or(false);
    let validator_pubkey = match sequencing {
        Sequencing::L1 => None,
        Sequencing::Validator => {
            if file.publisher.enable.unwrap_or(false) && !validator_enabled {
                anyhow::bail!(
                    "under validator sequencing the validator orders the sigils the publisher \
                     admits and signs their receipts, so a node that publishes must also run the \
                     validator — set `enable = true` in the [validator] section"
                );
            }
            let hex = file.validator.service_key.as_deref().context(
                "[validator] service_key is required under validator sequencing: carried \
                 blocks count only if it signed them, and the network identity names it",
            )?;
            Some(parse_service_key(hex)?)
        }
    };
    let (publisher_key, publisher_signer) = resolve_publisher(&file, sequencing)?.unzip();
    // Last of the validator's checks: it reads the key file.
    let validator_key = validator_enabled
        .then(|| open_validator_key(&file.validator))
        .transpose()?;
    let bundle = file.publisher.bundle.unwrap_or(MAX_BUNDLE_SIGILS);
    if bundle == 0 || bundle > MAX_BUNDLE_SIGILS {
        anyhow::bail!(
            "[publisher] bundle must be between 1 and {MAX_BUNDLE_SIGILS}: a larger bundle may \
             not fit one DA payload"
        );
    }

    let max_queue = file.publisher.max_queue.unwrap_or(MAX_QUEUE_SIGILS);
    if max_queue == 0 {
        anyhow::bail!("[publisher] max_queue must be at least 1");
    }
    // The flush loop sleeps this long between rounds: zero would make it a
    // busy loop against the DA backend.
    let interval = file.publisher.interval.unwrap_or(2);
    anyhow::ensure!(interval > 0, "[publisher] interval must be positive");
    let fees = publisher_fees(&file.publisher)?;

    let courier = if file.courier.enable.unwrap_or(false) {
        let Some(data_dir) = file.courier.data_dir else {
            anyhow::bail!("[courier] data_dir is required");
        };
        let defaults = CourierLimits::default();
        let addr = file.courier.addr.unwrap_or_else(|| "127.0.0.1:8110".into());
        let url = glass_core::courier::PublicUrl::parse(
            &file.courier.url.unwrap_or_else(|| format!("http://{addr}")),
        )
        .map_err(anyhow::Error::msg)?;
        Some(CourierSettings {
            addr,
            url,
            data_dir,
            limits: CourierLimits {
                mailbox_cap: file.courier.mailbox_cap.unwrap_or(defaults.mailbox_cap),
                store_cap_bytes: file
                    .courier
                    .store_cap_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
                    .unwrap_or(defaults.store_cap_bytes),
                ttl_secs: file
                    .courier
                    .ttl_hours
                    .map(|hours| hours.saturating_mul(3600))
                    .unwrap_or(defaults.ttl_secs),
                backup_cap_bytes: file
                    .courier
                    .backup_cap_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
                    .unwrap_or(defaults.backup_cap_bytes),
                backup_ttl_secs: file
                    .courier
                    .backup_ttl_days
                    .map(|days| days.saturating_mul(24 * 3600))
                    .unwrap_or(defaults.backup_ttl_secs),
            },
        })
    } else {
        None
    };

    let uniqueness_window = opts
        .uniqueness_window
        .or(file.uniqueness_window)
        .unwrap_or(glass_core::parameters::UNIQUENESS_WINDOW);
    let max_anchor_age = opts
        .max_anchor_age
        .or(file.max_anchor_age)
        .unwrap_or(glass_core::parameters::MAX_ANCHOR_AGE);
    let consensus = Consensus::new(max_anchor_age, uniqueness_window)
        .with_sequencing(sequencing)
        .with_nonce(nonce)
        .with_proof_system(proof_system);
    consensus.check_bounds()?;
    // Checked here for every DA backend, the in-memory one too: the marker
    // is in the network identity whichever carries the data, and a wallet
    // refuses one this rule does.
    let marker = opts.marker.or(file.marker.clone()).unwrap_or_default();
    glass_core::parameters::check_da_marker(&marker)?;
    let block_time_ms = file.validator.block_time_ms.unwrap_or(2000);
    anyhow::ensure!(
        block_time_ms > 0,
        "[validator] block_time_ms must be positive"
    );
    let block_time = Duration::from_millis(block_time_ms);

    let carrier = match opts.da_publish.or(file.da_publish).as_deref() {
        None | Some("annex") => Carrier::Annex,
        Some("witness") => Carrier::Witness,
        Some(other) => {
            anyhow::bail!("unknown da_publish `{other}`, expected `annex` or `witness`")
        }
    };

    let bridge = if file.bridge.enable.unwrap_or(false) {
        use glass_core::claim::withdrawal::{BridgeKey, ScriptType, WithdrawalPolicy};
        let secret = match file.bridge.secret.clone() {
            Some(hex) => {
                SecretKey::from_str(&hex).context("parsing [bridge] secret as a hex key")?
            }
            None => {
                eprintln!(
                    "warning: [bridge] secret is not set, so the bridge acknowledges claims with \
                     the public demo key; anyone with the repository can forge its \
                     acknowledgements. Set [bridge] secret to a private key."
                );
                SecretKey::from_slice(&[0x33; 32]).expect("fixed demo key is valid")
            }
        };
        let key = BridgeKey::new(secret);
        let defaults = WithdrawalPolicy::default();
        let scripts = match &file.bridge.scripts {
            Some(names) => names
                .iter()
                .map(|name| name.parse::<ScriptType>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| anyhow::anyhow!("[bridge] scripts: {e}"))?,
            None => defaults.scripts,
        };
        if scripts.is_empty() {
            anyhow::bail!("[bridge] scripts names no script type the bridge would pay");
        }
        if let (Some(min), Some(max)) = (file.bridge.min_value, file.bridge.max_value)
            && max < min
        {
            anyhow::bail!("[bridge] max_value is below min_value");
        }
        let policy = WithdrawalPolicy {
            scripts,
            min_value: file
                .bridge
                .min_value
                .map(glass_core::resource::value::Value)
                .unwrap_or(defaults.min_value),
            max_value: file
                .bridge
                .max_value
                .map(glass_core::resource::value::Value),
        };
        // The spec's `MIN_WITHDRAWAL` is above dust plus the bridge's fee.
        // A wallet checks an amount against `min_value` before it makes the
        // coin, so a minimum the payer cannot pay would have it spend a coin
        // the bridge then refuses.
        if let Err((kind, needed)) = Payer::covers_minimum(&policy) {
            anyhow::bail!(
                "[bridge] min_value {} is below the {needed} sats a {} payout needs (its 1 sat/vB \
                 fee plus the script's dust limit): raise min_value to at least {needed}, or drop \
                 {} from scripts",
                policy.min_value.0,
                kind.name(),
                kind.name()
            );
        }
        // A wallet is given the bridge's address alone and reads the
        // Lightning payout service's from its status, and withdrawing always
        // offers both, so a bridge with none to name does not start. The URL
        // is checked by the rule the wallet reads it with, so a bridge that
        // starts names one its wallets use.
        let lightning = file
            .bridge
            .lightning
            .clone()
            .or_else(|| {
                let addr = file.lightning.addr.as_ref()?;
                Some(format!("http://{addr}"))
            })
            .context(
                "[bridge] needs the Lightning payout service's URL, which its status names to \
             wallets: set [bridge] lightning, or [lightning] addr on a local network",
            )?;
        if !glass_core::service_url::is_service_url(&lightning) {
            anyhow::bail!(
                "[bridge] lightning must be an http or https base URL with a host, no query or \
                 fragment, and at most {} bytes",
                glass_core::service_url::MAX_SERVICE_URL_BYTES
            );
        }
        let window = file.bridge.window()?;
        let gate = match &file.bridge.gate.issuer {
            Some(issuer) => {
                let gate = &file.bridge.gate;
                let epoch = gate
                    .epoch
                    .clone()
                    .context("[bridge.gate] issuer needs an epoch")?;
                if file.bridge.data_dir.is_none() {
                    anyhow::bail!(
                        "[bridge.gate] needs [bridge] data_dir: spent tokens are kept in the claim log"
                    );
                }
                Some(GateSettings {
                    config: crate::gate::GateConfig {
                        issuer: issuer.clone(),
                        epoch,
                        tokens: gate.tokens.unwrap_or(crate::gate::DEFAULT_TOKENS),
                        require: gate.require.clone(),
                        oembed: gate
                            .oembed
                            .clone()
                            .unwrap_or_else(|| crate::gate::OEMBED.into()),
                    },
                    signin: gate.signin()?,
                    limits: gate.limits(),
                    spend_key: crate::spend::SpendKey::load(gate.spend_key_file.as_deref())
                        .context("[bridge.gate] spend_key_file")?,
                })
            }
            None if file.bridge.gate.spend_key_file.is_some() => {
                anyhow::bail!("[bridge.gate] spend_key_file needs issuer: the gate is off")
            }
            None if file.bridge.gate.signin()?.is_some() => {
                anyhow::bail!("[bridge.gate.signin] needs [bridge.gate] issuer: the gate is off")
            }
            None => None,
        };
        Some(BridgeSettings {
            addr: file
                .bridge
                .addr
                .clone()
                .unwrap_or_else(|| "127.0.0.1:8150".into()),
            data_dir: file.bridge.data_dir.clone(),
            key,
            depth: file.bridge.depth.unwrap_or(1).max(1),
            policy,
            payout_key: file
                .bridge
                .payout_secret
                .clone()
                .or_else(|| secret_from_env(BRIDGE_PAYOUT_SECRET_ENV, file.bridge.enable))
                .map(|hex| {
                    SecretKey::from_str(&hex).context("parsing [bridge] payout_secret as a hex key")
                })
                .transpose()?,
            gate,
            prover: NetworkProver::new(&consensus, morps_keys.as_deref())
                .context("loading the network's prover")?,
            lightning,
            window,
        })
    } else {
        None
    };

    let bitcoind = {
        use crate::da::network::{ImportRescan, RpcAuth, RpcConfig};
        let section = file.bitcoind;
        let auth = match (section.cookie, section.user, section.password) {
            (Some(cookie), None, None) => RpcAuth::CookieFile(cookie),
            (None, Some(user), Some(password)) => RpcAuth::UserPass(user, password),
            (None, None, None) => RpcAuth::None,
            _ => anyhow::bail!("[bitcoind] takes either `cookie`, or `user` and `password`"),
        };
        let mainnet = da == MAINNET_DA;
        // On regtest a full rescan, so funds sent before the node's first
        // start are seen: instant on a regtest chain. On mainnet none, which
        // a pruned node could not do: the address is funded after the node
        // first watches it, unless `rescan_since` reaches back to the funds.
        let rescan = match section.rescan_since {
            Some(time) => ImportRescan::Since(time),
            None if mainnet => ImportRescan::None,
            None => ImportRescan::Full,
        };
        let url = match mainnet {
            true => "http://127.0.0.1:8332",
            false => "http://127.0.0.1:18443",
        };
        RpcConfig::new(section.url.unwrap_or_else(|| url.into()))
            .with_auth(auth)
            .with_rescan(rescan)
    };

    let settings = Settings {
        da,
        consensus,
        publisher_key,
        validator_pubkey,
        secret: opts
            .secret
            .or(file.secret)
            .or_else(|| std::env::var(DA_SECRET_ENV).ok()),
        marker: marker.leak(),
        unbound_for_testing: false,
        scan_start_height: opts.scan_start_height.or(file.scan_start_height),
        genesis_deposit,
        ledger_start_permit: file.ledger_start_permit,
        carrier,
        publisher: file
            .publisher
            .enable
            .unwrap_or(false)
            .then(|| PublisherSettings {
                addr: file
                    .publisher
                    .addr
                    .unwrap_or_else(|| "127.0.0.1:8080".into()),
                bundle,
                max_queue,
                interval,
                fees,
                data_dir: file.publisher.data_dir,
                address_file: file.publisher.address_file,
                key: publisher_signer,
                sequencing: (sequencing == Sequencing::Validator)
                    .then(|| validator_key.clone().map(|key| (key, block_time)))
                    .flatten(),
            }),
        vrpc: file.vrpc.enable.unwrap_or(false).then(|| VrpcSettings {
            addr: file.vrpc.addr.unwrap_or_else(|| "127.0.0.1:8090".into()),
            retention: file
                .vrpc
                .retention
                .unwrap_or(uniqueness_window.saturating_mul(2)),
            data_dir: file.vrpc.data_dir,
        }),
        archive: file
            .archive
            .enable
            .unwrap_or(false)
            .then(|| ArchiveSettings {
                addr: file.archive.addr.unwrap_or_else(|| "127.0.0.1:8100".into()),
                data_dir: file.archive.data_dir,
                persist_snapshots: file.archive.persist_snapshots.unwrap_or(true),
            }),
        validator: file
            .validator
            .enable
            .unwrap_or(false)
            .then(|| ValidatorSettings {
                addr: file
                    .validator
                    .addr
                    .unwrap_or_else(|| "127.0.0.1:8120".into()),
                key: validator_key.clone().expect("built when enabled"),
            }),
        validator_relay,
        courier,
        explorer: file.explorer.enable.unwrap_or(false).then(|| {
            file.explorer
                .addr
                .unwrap_or_else(|| "127.0.0.1:8130".into())
        }),
        bridge,
        bitcoind,
    };
    if settings.da == MAINNET_DA {
        refuse_unsafe_mainnet(&settings)?;
    }
    if let Some(payout_key) = settings.bridge.as_ref().and_then(|b| b.payout_key) {
        if settings.bridge.as_ref().unwrap().data_dir.is_none() {
            anyhow::bail!("[bridge] payout_secret requires a persistent data_dir");
        }
        if settings.da == "memory" {
            anyhow::bail!(
                "[bridge] payout_secret broadcasts payouts on the DA chain, and da = \"memory\" \
                 has none: unset it to record payouts, or run on a Bitcoin DA"
            );
        }
        let da_key = settings
            .secret
            .as_deref()
            .and_then(|hex| SecretKey::from_str(hex).ok());
        if let Some(da_key) = da_key {
            validate_payout_funding_key(da_key, payout_key)?;
        }
    }
    if settings.bridge.is_some() && settings.vrpc.is_none() {
        anyhow::bail!(
            "[bridge] checks claims against this node's own ledger view and completes their \
             proofs from it — enable [vrpc] with it"
        );
    }
    if let Some(vrpc) = &settings.vrpc {
        check_retention(vrpc.retention, uniqueness_window)?;
    }
    // Before anything is written into the ledger's directory: a fresh
    // ledger needs the permit, and a refused start leaves the directory as
    // it found it.
    let ledger_start = finish_startup(check_ledger_start(&settings))?;

    if settings.publisher.is_none() && settings.vrpc.is_none() && settings.archive.is_none() {
        if settings.explorer.is_some() {
            anyhow::bail!(
                "[explorer] serves the publications a ledger in this node indexed — enable \
                 [publisher], [vrpc], or [archive] with it"
            );
        }
        if settings.validator.is_some() {
            anyhow::bail!(
                "[validator] signs only roots a ledger in this node has had — enable [publisher], \
                 [vrpc], or [archive] with it"
            );
        }
        if settings.courier.is_some() {
            return run_courier_only(settings).await;
        }
        anyhow::bail!(
            "no services enabled — set `enable = true` in the [publisher], [vrpc], [courier], and/or \
             [archive] section of the config"
        );
    }
    if let Some(validator) = &settings.validator {
        println!(
            "node validator service key: {} (clients pin roots to this)",
            hex::encode(validator.key.service_key().to_bytes())
        );
    }

    let result = match settings.da.clone().as_str() {
        "memory" => run_memory(settings, ledger_start).await,
        "mutinynet" => {
            let backend = crate::da::network::BitcoinNetwork::mutinynet_esplora()?;
            run_bitcoin(settings, backend, ledger_start).await
        }
        "regtest" => {
            let backend = crate::da::network::BitcoinNetwork::regtest(settings.bitcoind.clone());
            run_bitcoin(settings, backend, ledger_start).await
        }
        MAINNET_DA => {
            let backend = crate::da::network::BitcoinNetwork::mainnet(settings.bitcoind.clone())?;
            run_bitcoin(settings, backend, ledger_start).await
        }
        other => {
            anyhow::bail!(
                "unknown da `{other}`, expected `memory`, `mutinynet`, `regtest` or `{MAINNET_DA}`"
            )
        }
    };
    finish_startup(result)
}

/// The publisher handle, over whichever shared ledger shape the node runs.
enum PubHandle<D: NullifierDa> {
    Pruned(SharedPublisher<D, Pruned>),
    Full(SharedPublisher<D, Archival>),
}

impl<D: NullifierDa> Clone for PubHandle<D> {
    fn clone(&self) -> Self {
        match self {
            Self::Pruned(p) => Self::Pruned(p.clone()),
            Self::Full(p) => Self::Full(p.clone()),
        }
    }
}

/// The vRPC handle: over the shared pruned ledger, or the shared full one.
#[derive(Clone)]
enum WindowHandle {
    Pruned(Arc<Mutex<Vrpc>>),
    Full(Arc<Mutex<FullVrpc>>),
}

/// The archive handle: its own inclusion-only ledger (archive-only node), or
/// the shared full ledger served through the internal `FullVrpc`.
#[derive(Clone)]
enum HistoryHandle {
    Own(SharedArchive),
    Shared(Arc<Mutex<FullVrpc>>),
}

/// Exactly one service commits scanned blocks into the node's ledger; every
/// other enabled service reads the same instance. The publisher is preferred
/// (its commit also prunes the publication queue).
enum Committer<D: NullifierDa> {
    PublisherPruned(SharedPublisher<D, Pruned>),
    PublisherFull(SharedPublisher<D, Archival>),
    VrpcPruned(Arc<Mutex<Vrpc>>),
    VrpcFull(Arc<Mutex<FullVrpc>>),
    Archive(SharedArchive),
}

impl<D: NullifierDa> Clone for Committer<D> {
    fn clone(&self) -> Self {
        match self {
            Self::PublisherPruned(p) => Self::PublisherPruned(p.clone()),
            Self::PublisherFull(p) => Self::PublisherFull(p.clone()),
            Self::VrpcPruned(v) => Self::VrpcPruned(v.clone()),
            Self::VrpcFull(v) => Self::VrpcFull(v.clone()),
            Self::Archive(a) => Self::Archive(a.clone()),
        }
    }
}

/// What the scan loop reads and moves on a ledger of either shape: its scan
/// trail, and where it accepted a sigil.
trait ScanTrail: PublicationLedger {
    fn missing_bootstrap_block(&self) -> bool;
    fn holds_deferred_blocks(&self) -> bool;
    fn first_signed_ordinal(&self) -> u64;
    fn trail(&self) -> Vec<Cursor>;
    fn has_checkpoint(&self) -> bool;
    fn rewind_trail(&mut self, height: u32) -> std::io::Result<()>;
    fn start_trail(&mut self, start: &[Cursor]) -> std::io::Result<()>;
    fn scan_start_height(&self) -> Option<u32>;
    fn checkpoint(&mut self) -> std::io::Result<()>;
    fn has_replay(&self) -> bool;
    fn replay_height(&self) -> Option<u32>;
    fn replay_from(&mut self) -> std::io::Result<Option<u32>>;
    fn restore_scan_trail(&mut self, trail: &[Cursor]) -> std::io::Result<()>;
    fn replay_chain_trail(&self) -> Vec<Cursor>;
    fn reconcile_replay_reorg(&mut self, fork: Cursor, tip: u32) -> std::io::Result<u32>;
}

impl<I: SigilStore> ScanTrail for Ledger<I> {
    fn replay_chain_trail(&self) -> Vec<Cursor> {
        Ledger::replay_chain_trail(self)
    }
    fn reconcile_replay_reorg(&mut self, fork: Cursor, tip: u32) -> std::io::Result<u32> {
        Ledger::reconcile_replay_reorg(self, fork, tip)
    }

    fn missing_bootstrap_block(&self) -> bool {
        self.missing_bootstrap_block()
    }
    fn holds_deferred_blocks(&self) -> bool {
        Ledger::holds_deferred_blocks(self)
    }
    fn first_signed_ordinal(&self) -> u64 {
        Ledger::first_signed_ordinal(self)
    }
    fn restore_scan_trail(&mut self, trail: &[Cursor]) -> std::io::Result<()> {
        Ledger::restore_scan_trail(self, trail)
    }

    fn has_checkpoint(&self) -> bool {
        Ledger::has_checkpoint(self)
    }

    fn trail(&self) -> Vec<Cursor> {
        Ledger::trail(self).iter().copied().collect()
    }

    fn rewind_trail(&mut self, height: u32) -> std::io::Result<()> {
        Ledger::rewind_trail(self, height)
    }

    fn start_trail(&mut self, start: &[Cursor]) -> std::io::Result<()> {
        Ledger::start_trail(self, start)
    }

    fn scan_start_height(&self) -> Option<u32> {
        self.config().scan_start_height
    }

    fn checkpoint(&mut self) -> std::io::Result<()> {
        Ledger::checkpoint(self)
    }

    fn has_replay(&self) -> bool {
        Ledger::has_replay(self)
    }

    fn replay_height(&self) -> Option<u32> {
        Ledger::replay_height(self)
    }

    fn replay_from(&mut self) -> std::io::Result<Option<u32>> {
        Ledger::replay_from(self)
    }
}

impl<D: NullifierDa> Committer<D> {
    // Each of these waits for the service as a task, then for the ledger
    // and the disk as blocking work ([`in_place`]): the scan loop and the
    // explorer's handlers call them on the runtime's threads.
    async fn cursor(&self) -> Option<Cursor> {
        match self {
            Self::PublisherPruned(p) => {
                let p = p.lock().await;
                in_place(|| p.cursor())
            }
            Self::PublisherFull(p) => {
                let p = p.lock().await;
                in_place(|| p.cursor())
            }
            Self::VrpcPruned(v) => {
                let v = v.lock().await;
                in_place(|| v.cursor())
            }
            Self::VrpcFull(v) => {
                let v = v.lock().await;
                in_place(|| v.cursor())
            }
            Self::Archive(a) => a.lock().await.cursor(),
        }
    }

    /// Run `f` on the shared ledger's scan trail.
    async fn with_trail<R>(&self, f: impl FnOnce(&mut dyn ScanTrail) -> R) -> R {
        match self {
            Self::PublisherPruned(p) => {
                let p = p.lock().await;
                in_place(|| f(&mut *p.validator().lock().unwrap()))
            }
            Self::PublisherFull(p) => {
                let p = p.lock().await;
                in_place(|| f(&mut *p.validator().lock().unwrap()))
            }
            Self::VrpcPruned(v) => {
                let v = v.lock().await;
                in_place(|| f(&mut *v.ledger().lock().unwrap()))
            }
            Self::VrpcFull(v) => {
                let v = v.lock().await;
                in_place(|| f(&mut *v.ledger().lock().unwrap()))
            }
            Self::Archive(a) => {
                let mut a = a.lock().await;
                in_place(|| f(a.ledger_mut()))
            }
        }
    }

    async fn commit(
        &self,
        height: u32,
        block_hash: [u8; 32],
        publications: &[(String, Vec<u8>)],
    ) -> std::io::Result<glass_core::ledger::BlockOutcome> {
        // The publisher is told which carrier each payload came in.
        let payloads = || publications.iter().map(|(_, payload)| payload);
        match self {
            Self::PublisherPruned(p) => {
                let mut p = p.lock().await;
                in_place(|| p.commit_scanned(height, block_hash, publications))
            }
            Self::PublisherFull(p) => {
                let mut p = p.lock().await;
                in_place(|| p.commit_scanned(height, block_hash, publications))
            }
            Self::VrpcPruned(v) => {
                let mut v = v.lock().await;
                in_place(|| v.commit_block(height, block_hash, payloads()))
            }
            Self::VrpcFull(v) => {
                let mut v = v.lock().await;
                in_place(|| v.commit_block(height, block_hash, payloads()))
            }
            Self::Archive(a) => {
                let mut a = a.lock().await;
                in_place(|| a.commit_block(height, block_hash, payloads()))
            }
        }
    }
}

/// The running (shared) service handles: one ledger, several views, one
/// committer.
struct Services<D: NullifierDa> {
    publisher: Option<PubHandle<D>>,
    vrpc: Option<WindowHandle>,
    archive: Option<HistoryHandle>,
    /// The ledger the validator attests from, when that role is enabled.
    validator: Option<ValidatorLedger>,
    committer: Committer<D>,
    /// Where each committed block's publications sit on the DA layer.
    index: PublicationIndex,
    journal: ScanJournal,
    /// Enabled service names, for the block log.
    label: String,
}

impl<D: NullifierDa> Clone for Services<D> {
    fn clone(&self) -> Self {
        Self {
            publisher: self.publisher.clone(),
            vrpc: self.vrpc.clone(),
            archive: self.archive.clone(),
            validator: self.validator.clone(),
            committer: self.committer.clone(),
            index: self.index.clone(),
            journal: self.journal.clone(),
            label: self.label.clone(),
        }
    }
}

/// Build the enabled services over ONE shared ledger of the most capable
/// shape they require: `Archival` when the archive runs (it needs the sigil
/// records behind the history leaves), `Pruned` otherwise. An archive-only
/// node runs a standalone [`Archive`] (itself an `Archival` ledger with
/// unbounded retention). Persistent state goes to the first configured
/// `data_dir` (`[archive]` > `[vrpc]` > `[publisher]`).
// Later (maintainer): one node-level shared data dir for all services, so an
// enabled-later role can reuse existing state and resync only what it lacks.
/// Require the vRPC's retention `B'` to cover the uniqueness window `B`. A
/// ledger expires each block from the window by reading it back from the
/// retained blocks, so it never keeps fewer than `B`; a smaller configured
/// `B'` would only be raised to `B` behind the operator's back.
fn check_retention(retention: u32, uniqueness_window: u32) -> anyhow::Result<()> {
    if retention < uniqueness_window {
        anyhow::bail!(
            "[vrpc] retention {retention} is below the uniqueness window {uniqueness_window}: a \
             node keeps at least the window's blocks, so retention must be >= uniqueness_window"
        );
    }
    Ok(())
}

/// Open the node's services over its ledger. `ledger_start` is the decision
/// [`check_ledger_start`] made before anything was written: under
/// [`LedgerStart::Resumes`] the on-disk ledger is opened with
/// [`Ledger::open_resuming`], so a ledger lost since that decision fails
/// with [`LedgerLost`] (status 77) instead of starting a new one. The ledger
/// is opened before any other file is created in its directory.
fn build_services<D: NullifierDa>(
    settings: &Settings,
    da: D,
    ledger_start: &LedgerStart,
) -> anyhow::Result<Services<D>> {
    let attests = settings.validator.is_some();
    let (p_cfg, v_cfg, a_cfg) = (
        settings.publisher.as_ref(),
        settings.vrpc.as_ref(),
        settings.archive.as_ref(),
    );
    let label = [
        p_cfg.map(|_| "publisher"),
        v_cfg.map(|_| "vrpc"),
        a_cfg.map(|_| "archive"),
        attests.then_some("validator"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("+");

    // Archive-only: a standalone Archive (full history, unbounded retention),
    // serving history without a live uniqueness window to publish/attest.
    if p_cfg.is_none() && v_cfg.is_none() {
        let a = a_cfg.expect("at least one service is enabled");
        let archive = match &a.data_dir {
            Some(dir) => opened_ledger(
                dir,
                match ledger_start {
                    LedgerStart::Resumes => {
                        Archive::open_resuming(archive_config(settings, a), dir.clone())
                    }
                    LedgerStart::Unguarded | LedgerStart::Permitted(_) => {
                        Archive::open(archive_config(settings, a), dir.clone())
                    }
                },
                "opening archive state",
            )?,
            None => Archive::with_config(archive_config(settings, a)),
        };
        let archive = Arc::new(Mutex::new(archive));
        println!("services [{label}] use one standalone archive ledger");
        return Ok(Services {
            publisher: None,
            vrpc: None,
            archive: Some(HistoryHandle::Own(archive.clone())),
            validator: attests.then(|| ValidatorLedger::Archive(archive.clone())),
            committer: Committer::Archive(archive),
            index: open_index(a.data_dir.as_deref())?,
            journal: ScanJournal::new(a.data_dir.as_deref()),
            label,
        });
    }

    // Every other combination: ONE shared ledger. The vRPC's advertised
    // retention `B'` sets the deque size, EXCEPT when the archive is also on —
    // then the shared ledger retains everything (the archive "stores
    // everything"), and the vRPC served from it can prove over any gap too.
    let vrpc_config = VrpcConfig {
        uniqueness_window: settings.consensus.uniqueness_window,
        max_anchor_age: settings.consensus.max_anchor_age,
        retention: v_cfg.map_or(settings.consensus.uniqueness_window, |v| v.retention),
    };
    let ledger_config = match a_cfg {
        Some(a) => archive_config(settings, a),
        None => LedgerConfig {
            consensus: settings.consensus,
            marker: settings.marker,
            unbound_for_testing: settings.unbound_for_testing,
            scan_start_height: settings.scan_start_height,
            publisher: settings.publisher_key,
            validator: settings.validator_pubkey,
            genesis_deposit: settings.genesis_deposit,
            ..Vrpc::ledger_config(vrpc_config)
        },
    };
    let data_dir = shared_data_dir(settings);
    let publisher_config = |p: &PublisherSettings| PublisherConfig {
        max_bundle_size: p.bundle,
        max_queue: p.max_queue,
        uniqueness_window: settings.consensus.uniqueness_window,
        max_anchor_age: settings.consensus.max_anchor_age,
    };
    println!("network identity {}", settings.network());
    println!(
        "services [{label}] share one {} ledger under consensus {} (retention {})",
        if a_cfg.is_some() { "full" } else { "pruned" },
        settings.consensus,
        if a_cfg.is_some() {
            "unbounded".to_string()
        } else {
            format!("B'={}", vrpc_config.retention)
        },
    );

    if a_cfg.is_some() {
        // The archive needs the history tree + all history: the shared ledger is
        // Archival with unbounded retention.
        let ledger: SharedLedger<Archival> = share(match &data_dir {
            Some(dir) => open_shared_ledger(ledger_config, dir, ledger_start)?,
            None => Ledger::new(ledger_config),
        });
        let index = open_index(data_dir.as_deref())?;
        let service = Arc::new(Mutex::new(FullVrpc::with_ledger(
            vrpc_config,
            ledger.clone(),
        )));
        let publisher = p_cfg
            .map(|p| open_publisher(da, publisher_config(p), p, ledger.clone(), &data_dir))
            .transpose()?;
        let committer = match &publisher {
            Some(p) => Committer::PublisherFull(p.clone()),
            None => Committer::VrpcFull(service.clone()),
        };
        Ok(Services {
            publisher: publisher.map(PubHandle::Full),
            vrpc: v_cfg.map(|_| WindowHandle::Full(service.clone())),
            archive: Some(HistoryHandle::Shared(service)),
            validator: attests.then(|| ValidatorLedger::Full(ledger)),
            committer,
            index,
            journal: ScanJournal::new(data_dir.as_deref()),
            label,
        })
    } else {
        // No archive: the pruned non-inclusion shape carries everything.
        let ledger: SharedLedger<Pruned> = share(match &data_dir {
            Some(dir) => open_shared_ledger(ledger_config, dir, ledger_start)?,
            None => Ledger::new(ledger_config),
        });
        let index = open_index(data_dir.as_deref())?;
        let service = Arc::new(Mutex::new(Vrpc::with_ledger(vrpc_config, ledger.clone())));
        let publisher = p_cfg
            .map(|p| open_publisher(da, publisher_config(p), p, ledger.clone(), &data_dir))
            .transpose()?;
        let committer = match &publisher {
            Some(p) => Committer::PublisherPruned(p.clone()),
            None => Committer::VrpcPruned(service.clone()),
        };
        Ok(Services {
            publisher: publisher.map(PubHandle::Pruned),
            vrpc: v_cfg.map(|_| WindowHandle::Pruned(service)),
            archive: None,
            validator: attests.then(|| ValidatorLedger::Pruned(ledger)),
            committer,
            index,
            journal: ScanJournal::new(data_dir.as_deref()),
            label,
        })
    }
}

/// Open the node's shared on-disk ledger in `dir` as `ledger_start`
/// decided: resuming it ([`Ledger::open_resuming`]) under
/// [`LedgerStart::Resumes`], otherwise opening or starting it.
fn open_shared_ledger<S: SigilStore>(
    config: LedgerConfig,
    dir: &std::path::Path,
    ledger_start: &LedgerStart,
) -> anyhow::Result<Ledger<S>> {
    let opened = match ledger_start {
        LedgerStart::Resumes => Ledger::open_resuming(config, dir.to_path_buf()),
        LedgerStart::Unguarded | LedgerStart::Permitted(_) => {
            Ledger::open(config, dir.to_path_buf())
        }
    };
    opened_ledger(dir, opened, "opening shared ledger state")
}

/// The result of opening the ledger in `dir`: a resuming open that found no
/// checkpoint is [`LedgerLost`], and any other failure is handled as
/// [`resume`] handles a data store's.
fn opened_ledger<T>(
    dir: &std::path::Path,
    opened: std::io::Result<T>,
    what: &'static str,
) -> anyhow::Result<T> {
    match opened {
        Err(error) if glass_core::ledger::MissingCheckpoint::is(&error) => Err(LedgerLost {
            dir: dir.to_path_buf(),
        }
        .into()),
        opened => resume(opened, what),
    }
}

/// The publisher over the node's shared ledger, keeping its queue and
/// publication log in the node's data directory when there is one.
fn open_publisher<D: NullifierDa, S: SigilStore>(
    da: D,
    config: PublisherConfig,
    settings: &PublisherSettings,
    ledger: SharedLedger<S>,
    data_dir: &Option<PathBuf>,
) -> anyhow::Result<SharedPublisher<D, S>> {
    let mut publisher = Publisher::with_ledger(da, config, settings.key.clone(), ledger);
    if let Some((key, _)) = &settings.sequencing {
        publisher = publisher.sequencing_with(Arc::clone(key));
    }
    if let Some(dir) = data_dir {
        if let Err(error) = publisher.persist(dir) {
            let what = "opening the publisher's queue and publication log";
            if let Some(status) = publisher_open_exit_status(&error) {
                eprintln!("fatal: {what}: {error}");
                std::process::exit(status);
            }
            return Err(error).context(what);
        }
        let at_risk = publisher.queued_past_admission_bound();
        if at_risk > 0 {
            eprintln!(
                "warning: {at_risk} of the {} queued sigils were admitted, and given receipts, \
                 under a bound that [publisher] bundle = {} no longer meets: with fewer sigils \
                 per bundle they wait behind more blocks than their anchors stay fresh for, and \
                 would be dropped. Restore the previous, larger [publisher] bundle.",
                publisher.pending(),
                config.max_bundle_size,
            );
        }
    }
    Ok(Arc::new(Mutex::new(publisher)))
}

/// The ledger an archive runs: all history retained, the node's publisher
/// pinned.
fn archive_config(settings: &Settings, archive: &ArchiveSettings) -> LedgerConfig {
    LedgerConfig {
        persist_snapshots: archive.persist_snapshots,
        consensus: settings.consensus,
        marker: settings.marker,
        unbound_for_testing: settings.unbound_for_testing,
        scan_start_height: settings.scan_start_height,
        publisher: settings.publisher_key,
        validator: settings.validator_pubkey,
        genesis_deposit: settings.genesis_deposit,
        ..LedgerConfig::unbounded_retention(settings.consensus.uniqueness_window)
    }
}

/// The directory the services over the shared ledger keep their state in:
/// the first configured `data_dir` (`[archive]` > `[vrpc]` > `[publisher]`).
/// The publisher's log and the DA backend's publication records are both
/// kept there, so that one never outlives the other.
fn shared_data_dir(settings: &Settings) -> Option<PathBuf> {
    (settings.archive.as_ref().and_then(|a| a.data_dir.clone()))
        .or_else(|| settings.vrpc.as_ref().and_then(|v| v.data_dir.clone()))
        .or_else(|| (settings.publisher.as_ref()).and_then(|p| p.data_dir.clone()))
}

/// The publication index persisted under `dir`, or an in-memory one.
fn open_index(dir: Option<&std::path::Path>) -> anyhow::Result<PublicationIndex> {
    Ok(match dir {
        Some(dir) => PublicationIndex::open(dir).context("opening the publication index")?,
        None => PublicationIndex::default(),
    })
}

/// How long the scan loop waits, when no new block is mined, before looking
/// again — after checking that the block it scanned last is still on the best
/// chain, which notices a reorganisation onto a chain no longer than the old
/// one.
const SCAN_POLL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};

/// The DA tip, if the scan is about to read the chain from height 0 through
/// it without having been asked to: the ledger is checkpointed, so the scan
/// resumes instead of seeding at the tip, but it never recorded a block and
/// no `scan_start_height` says where to begin. A node first started on an
/// empty chain is in this state, with nothing to read. So is a validator
/// whose ledger was rebuilt around its kept signed-block log: the publisher
/// replays the log into the fresh ledger and checkpoints it before the scan
/// starts. `None` when the scan has a cursor, an origin or a replay, when the
/// ledger is fresh, and while the chain is shorter than a scan trail.
async fn unrequested_genesis_scan<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
) -> anyhow::Result<Option<u32>> {
    if services.committer.cursor().await.is_some()
        || services
            .committer
            .with_trail(|ledger| {
                !ledger.has_checkpoint()
                    || ledger.has_replay()
                    || ledger.scan_start_height().is_some()
            })
            .await
    {
        return Ok(None);
    }
    let tip = da
        .tip_height()
        .await
        .map_err(|e| anyhow::anyhow!("reading the DA tip: {e:?}"))?;
    Ok(tip.filter(|tip| *tip >= SCAN_TRAIL_LEN as u32))
}

/// Checkpoint the replay policy and starting cursor before any service answers.
/// Explicit origins keep only their immediate predecessor as a reorg anchor;
/// an unset origin preserves tip-seeding with the usual bounded scan trail.
async fn start_scan<D: NullifierDa>(services: &Services<D>, da: &D) -> anyhow::Result<()> {
    recover_publications(services)
        .await
        .context("recovering the interrupted publication index write")?;
    if let Some(tip) = unrequested_genesis_scan(services, da).await? {
        eprintln!(
            "warning: the ledger has no scan cursor and scan_start_height is not set, so the \
             scan starts at DA height 0 and services wait until it reaches the tip ({tip}). A \
             validator ledger rebuilt around its signed-block log starts this way: rebuild it \
             with scan_start_height at or before its first batch to bound the scan."
        );
    }
    if services.committer.cursor().await.is_some()
        || services
            .committer
            .with_trail(|ledger| ledger.has_checkpoint() || ledger.has_replay())
            .await
    {
        return Ok(());
    }
    if services.publisher.is_none()
        && services
            .committer
            .with_trail(|ledger| {
                ledger.sequencing() == Sequencing::Validator && ledger.scan_start_height().is_none()
            })
            .await
    {
        anyhow::bail!(
            "a fresh validator-sequenced follower requires scan_start_height at or before the first batch"
        );
    }
    let tip = da
        .tip_height()
        .await
        .map_err(|e| anyhow::anyhow!("reading the DA tip: {e:?}"))?;
    let from = services
        .committer
        .with_trail(|ledger| ledger.scan_start_height())
        .await;
    let mut start = Vec::new();
    let heights = match from {
        Some(from) => {
            let next_height = tip.map_or(0, |height| u64::from(height) + 1);
            anyhow::ensure!(
                u64::from(from) <= next_height,
                "scan_start_height {from} is beyond the next DA block {next_height}"
            );
            from.checked_sub(1).into_iter().collect::<Vec<_>>()
        }
        None => tip.map_or_else(Vec::new, |height| {
            (height.saturating_sub(SCAN_TRAIL_LEN as u32 - 1)..=height).collect()
        }),
    };
    for height in heights {
        let block_hash = da
            .block_hash(height)
            .await
            .map_err(|e| anyhow::anyhow!("reading the hash of DA block {height}: {e:?}"))?
            .with_context(|| format!("DA starting block {height} vanished while starting"))?;
        start.push(Cursor { height, block_hash });
    }
    services
        .committer
        .with_trail(|trail| trail.start_trail(&start))
        .await
        .context("recording where scanning starts")
}

/// What a node's start found about its ledger under `ledger_start_permit`.
#[derive(Debug, PartialEq, Eq)]
enum LedgerStart {
    /// No permit is configured: a ledger directory without a checkpoint
    /// starts a new ledger, as on a development or test node.
    Unguarded,
    /// The ledger directory has its checkpoint, and the ledger resumes:
    /// [`build_services`] opens it with [`Ledger::open_resuming`], which
    /// requires the checkpoint again from the sidecar it resumes from.
    Resumes,
    /// The ledger directory has no checkpoint and the permit at this path
    /// names the network's nonce: the node starts a new ledger and removes
    /// the permit once that ledger's first checkpoint is durable
    /// ([`start_ledger`]). A checkpoint that appears before the open is
    /// resumed instead, and the permit is removed all the same.
    Permitted(PathBuf),
}

/// A start refused because it would begin a new ledger without a permit
/// naming the network's nonce.
#[derive(Debug)]
struct LedgerStartRefused {
    dir: PathBuf,
    permit: PathBuf,
    /// What is wrong with the permit.
    problem: &'static str,
}

impl std::fmt::Display for LedgerStartRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the ledger directory {} has no checkpoint, and ledger_start_permit ({}) {}, so the \
             node did not start a new ledger. A started network is never started over: its \
             ledger data is lost, or was never written. A new network is started by its deploy \
             under a new nonce.",
            self.dir.display(),
            self.permit.display(),
            self.problem,
        )
    }
}

impl std::error::Error for LedgerStartRefused {}

/// A start refused because the ledger directory lost its checkpoint after
/// [`check_ledger_start`] found it ([`LedgerStart::Resumes`]): the open that
/// was to resume it found none, and created nothing.
#[derive(Debug)]
struct LedgerLost {
    dir: PathBuf,
}

impl std::fmt::Display for LedgerLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the ledger directory {} has no checkpoint. It had one when the node decided to \
             resume it, so the ledger was lost during start-up, and the node did not start a new \
             ledger. A started network is never started over. A new network is started by its \
             deploy under a new nonce.",
            self.dir.display(),
        )
    }
}

impl std::error::Error for LedgerLost {}

/// Decide, before anything is written into the ledger's directory, whether
/// this start may go on. Without `ledger_start_permit` every start may. With
/// it, a directory holding a checkpoint resumes, and a stale permit beside
/// it (left by a crash between the first checkpoint and the permit's
/// removal) is removed; a directory without one starts a new ledger only
/// under a permit naming the network's nonce, and is otherwise refused with
/// [`LedgerStartRefused`], which exits [`EXIT_NO_LEDGER`].
///
/// This read only decides; the open enforces. A directory found
/// checkpointed is opened to resume ([`LedgerStart::Resumes`]), and that
/// open requires the checkpoint from its own read of the sidecar, so a
/// ledger lost between the two is refused ([`LedgerLost`]), not started
/// over.
///
/// A ledger started fresh under a nonce wallets already hold passes their
/// network check while holding none of their coins: the genesis deposit and
/// block 1's DA height are outside the network identity, and a fresh ledger
/// starts at the DA tip. The node, which knows which directory holds its
/// ledger and whether that ledger is checkpointed, is the one place this
/// check cannot disagree with what is opened.
fn check_ledger_start(settings: &Settings) -> anyhow::Result<LedgerStart> {
    let Some(permit) = &settings.ledger_start_permit else {
        return Ok(LedgerStart::Unguarded);
    };
    let Some(dir) = shared_data_dir(settings) else {
        anyhow::bail!(
            "ledger_start_permit is set, but this node keeps no ledger on disk: set data_dir in \
             [archive], [vrpc] or [publisher], or unset ledger_start_permit"
        );
    };
    // The one ledger the node opens is in this directory (build_services).
    if resume(
        glass_core::ledger::checkpoint_exists(&dir),
        "reading the ledger checkpoint",
    )? {
        if remove_permit(permit)? {
            println!(
                "removed ledger_start_permit ({}): the ledger at {} already has its checkpoint",
                permit.display(),
                dir.display()
            );
        }
        return Ok(LedgerStart::Resumes);
    }
    let refused = |problem| LedgerStartRefused {
        dir: dir.clone(),
        permit: permit.clone(),
        problem,
    };
    let content = match std::fs::read(permit) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(refused("is missing").into());
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("reading ledger_start_permit ({})", permit.display()));
        }
    };
    let named = std::str::from_utf8(&content).map(str::trim).ok();
    let nonce = hex::encode(settings.consensus.nonce);
    match named {
        Some(named) if named == nonce => Ok(LedgerStart::Permitted(permit.clone())),
        Some(named)
            if named.len() == 64
                && named
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Err(refused("names another nonce").into())
        }
        _ => Err(refused("does not hold a nonce (64 lower-case hex digits)").into()),
    }
}

/// Remove the permit at `path` and sync its directory, so the removal
/// survives a crash. Whether there was one to remove.
fn remove_permit(path: &std::path::Path) -> anyhow::Result<bool> {
    let what = || format!("removing ledger_start_permit ({})", path.display());
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(what),
    }
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        std::fs::File::open(parent)
            .and_then(|parent| parent.sync_all())
            .with_context(what)?;
    }
    Ok(true)
}

/// Start the scan ([`start_scan`]), which writes a new ledger's first
/// checkpoint, then consume a [`LedgerStart::Permitted`] permit: the
/// checkpoint is durable first, then the permit is removed, both before the
/// node publishes or serves. A permit that cannot be removed stops the node
/// (status 1) rather than stay valid under a serving node; the next start
/// finds the checkpoint and removes it then. A new ledger that has no
/// checkpoint here is not served either, and keeps its permit for the next
/// start.
async fn start_ledger<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
    ledger_start: &LedgerStart,
) -> anyhow::Result<()> {
    start_scan(services, da).await?;
    let LedgerStart::Permitted(permit) = ledger_start else {
        return Ok(());
    };
    // `has_checkpoint` of a disk-backed ledger turns true only once its
    // sidecar is written, synced and renamed into place.
    let checkpointed = services
        .committer
        .with_trail(|ledger| ledger.has_checkpoint())
        .await;
    anyhow::ensure!(
        checkpointed,
        "the new ledger has no checkpoint after start-up, so the node does not serve under \
         ledger_start_permit ({}), which stays for the next start",
        permit.display()
    );
    remove_permit(permit)?;
    println!(
        "started a new ledger under ledger_start_permit ({}), now removed",
        permit.display()
    );
    Ok(())
}

/// Finish historical replay through a fixed DA tip before enabling publishing
/// or serving validator roots. The background scan starts from this checkpoint.
async fn catch_up<D: NullifierDa + Clone>(services: &Services<D>, da: &D) -> anyhow::Result<()> {
    // Read before the tip: every block the DA chain carried then is at or
    // below it.
    let (height, asked) = loop {
        let asked = unix_now();
        let tip = da
            .tip_height()
            .await
            .map_err(|e| anyhow::anyhow!("reading the DA tip: {e:?}"))?;
        if let Some(height) = tip {
            break (height, asked);
        }
        if services.committer.cursor().await.is_none() {
            services.index.mark_caught_up(asked);
            return check_block_store(services).await;
        }
        if !D::MAY_LAG {
            return Err(StaleScan(
                "the DA chain is empty but the ledger has a saved scan cursor".into(),
            )
            .into());
        }
        eprintln!(
            "scan error (retrying): the DA backend is empty and behind the saved scan cursor"
        );
        tokio::time::sleep(SCAN_POLL).await;
    };
    let block_hash = da
        .block_hash(height)
        .await
        .map_err(|e| anyhow::anyhow!("reading the startup DA tip: {e:?}"))?
        .context("the startup DA tip vanished")?;
    scan_loop(
        services.clone(),
        da.clone(),
        Some(Cursor { height, block_hash }),
    )
    .await?;
    mark_caught_up(services, asked).await;
    check_block_store(services).await
}

/// `Publisher::check_block_store` against the ledger as the DA rebuilt it
/// ([`catch_up`]), before the sequencing loop signs a block.
async fn check_block_store<D: NullifierDa>(services: &Services<D>) -> anyhow::Result<()> {
    let checked = match &services.publisher {
        Some(PubHandle::Pruned(p)) => p.lock().await.check_block_store(),
        Some(PubHandle::Full(p)) => p.lock().await.check_block_store(),
        None => Ok(()),
    };
    checked.map_err(|why| anyhow::anyhow!("refusing to sequence: {why}"))
}

/// Record that the history holds every block the DA chain carried at
/// `asked`, unless scanned DA data is still held back (a future validator
/// block waiting for its predecessor, or a replay of deferred data): the
/// bridge resolves its withdrawal window's close only on this mark, and on
/// a backend that dates its blocks only once a block scanned is dated late
/// enough ([`PublicationIndex::caught_up_by`]).
async fn mark_caught_up<D: NullifierDa>(services: &Services<D>, asked: u64) {
    let held_back = services
        .committer
        .with_trail(|ledger| ledger.holds_deferred_blocks())
        .await;
    if !held_back {
        services.index.mark_caught_up(asked);
    }
}

/// Longest [`date_cursor`] waits for each of its two DA reads, the saved
/// cursor's header and then the best chain's block at the cursor's height:
/// it runs on the scan's own path, before the scan marks itself caught up
/// or looks for the next block, so a backend slow to serve either must not
/// hold up ledger ingestion. A date not learnt is tried again at the next
/// look, and once the scan puts a block on the ledger that block's own
/// date stands in for it.
const CURSOR_DATING_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(20)
};

/// Learn the median time past of `cursor`'s block, the last one on the
/// ledger, if the backend dates its blocks and no scan this run has dated
/// it: after a restart the scan may find the saved cursor already at the DA
/// tip and scan nothing, and a bridge waiting for evidence that the ledger
/// holds every block dated before its deadline
/// ([`PublicationIndex::caught_up_by`]) would wait for the next block. Read
/// from the block's header alone ([`NullifierDa::median_time_of`]), so a
/// backend that serves headers but not yet that block's transactions still
/// dates it.
///
/// The caller checked, just before, that the best chain's block at the
/// cursor's height is the cursor's ([`NullifierDa::block_hash`]); the
/// lookup is time in which the chain may move. So whenever a lookup was
/// made, whatever it answered (a date, none, an error or no answer within
/// [`CURSOR_DATING_TIMEOUT`]), that block is asked again after it, and
/// the outcome says what was seen: a block of another hash there means the
/// chain moved under the cursor ([`CursorDate::Moved`]), and a recheck
/// that fails or times out leaves the caller's check unconfirmed
/// ([`CursorDate::Unconfirmed`]). Either way the caller takes the path it
/// would have taken had its own check not passed. The date is written only
/// if the lookup gave one and the recheck found the cursor's block still
/// there: a header lookup by hash also answers for a block off the best
/// chain. A lookup that gave no date is reported and tried again at the
/// next look. With no lookup made (a backend that does not date its
/// blocks, or a block dated already) nothing is asked and the caller's
/// check stands.
///
/// It stays on the scan's path, bounded, rather than in a task of its own:
/// the date it gives is evidence about the branch the scan follows (the
/// cursor's block is on the ledger), which only holds while no rewind has
/// moved the cursor, and the scan is what orders the two.
async fn date_cursor<D: NullifierDa>(services: &Services<D>, da: &D, cursor: Cursor) -> CursorDate {
    if !da.dates_blocks() || services.index.dated_at(cursor.height) {
        return CursorDate::Undated;
    }
    let lookup = tokio::time::timeout(CURSOR_DATING_TIMEOUT, da.median_time_of(cursor.block_hash));
    let time = match lookup.await {
        Ok(Ok(time)) => time,
        Ok(Err(e)) => {
            eprintln!("scan error (retrying): dating the last scanned DA block: {e:?}");
            None
        }
        Err(_) => {
            eprintln!("scan error (retrying): dating the last scanned DA block timed out");
            None
        }
    };
    let recheck = tokio::time::timeout(CURSOR_DATING_TIMEOUT, da.block_hash(cursor.height));
    match recheck.await {
        Ok(Ok(hash)) if hash == Some(cursor.block_hash) => match time {
            Some(time) => {
                services.index.scanned_median_time(cursor.height, time);
                CursorDate::Dated
            }
            None => CursorDate::Undated,
        },
        Ok(Ok(_)) => CursorDate::Moved,
        Ok(Err(e)) => {
            eprintln!("scan error (retrying): rechecking the last scanned DA block: {e:?}");
            CursorDate::Unconfirmed
        }
        Err(_) => {
            eprintln!("scan error (retrying): rechecking the last scanned DA block timed out");
            CursorDate::Unconfirmed
        }
    }
}

/// What [`date_cursor`] learnt about the saved cursor's block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorDate {
    /// Dated, and still on the best chain once dated.
    Dated,
    /// Not dated this time: the backend does not date its blocks, the
    /// block is dated already, or the lookup gave no date, failed or timed
    /// out (tried again at the next look). The cursor's block, if a lookup
    /// was made, was still on the best chain after it.
    Undated,
    /// The best chain's block at the cursor's height is no longer the
    /// cursor's: the DA chain reorganised under it during the lookup.
    Moved,
    /// A lookup was made, and the recheck after it failed or timed out:
    /// whether the cursor's block is still on the best chain is not known.
    Unconfirmed,
}

/// Most undated index entries [`date_carriers`] tries to date in one look.
const CARRIERS_DATED_PER_LOOK: usize = 16;

/// How often [`spawn_carrier_dating`] looks for entries to date.
const CARRIER_DATING_POLL: Duration = SCAN_POLL;

/// Longest one header lookup of [`date_carriers`] is waited for before it
/// goes to the back of the queue.
const HEADER_LOOKUP_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(20)
};

/// Date, in a task of its own, the index entries left without a median
/// time past ([`date_carriers`]), looking every [`CARRIER_DATING_POLL`]
/// until none is left. Kept off the scan's path: a historical header
/// lookup the backend is slow to answer holds up only this task, never
/// ledger ingestion or the scan's catch-up mark. It shares nothing with the
/// scan but the index, whose lock it never holds across an await, and it
/// takes no rewind guard: a date is fixed by its block's hash, and the
/// index dates an entry only if one of that height and hash is still
/// indexed undated when the date is written ([`PublicationIndex::date_block`]),
/// under the same lock a rewind takes.
fn spawn_carrier_dating<D>(index: PublicationIndex, da: D) -> tokio::task::JoinHandle<()>
where
    D: NullifierDa + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut undated = None;
        loop {
            date_carriers(&index, &da, &mut undated).await;
            if undated.as_ref().is_some_and(|left| left.is_empty()) {
                return;
            }
            tokio::time::sleep(CARRIER_DATING_POLL).await;
        }
    })
}

/// Date the index entries left without a median time past (written by an
/// older node, or recovered from a scan journal it wrote), on a backend
/// that dates its blocks, once a bridge asks for dated carriers
/// ([`PublicationIndex::want_dates`]): a bridge judging a claim after its
/// withdrawal window's deadline never admits a coin by an undated carrier
/// ([`PublicationIndex::carrier_time`]). `undated` holds those left, as
/// [`PublicationIndex::undated_carriers`] listed them at the first look
/// after the bridge asked. Each look up to [`CARRIERS_DATED_PER_LOOK`] are
/// tried, each by its header's median time past
/// ([`NullifierDa::median_time_of`]), and dated in the index, which keeps
/// the date. Each is tried on its own: one the backend cannot date now (a
/// failure, a block it does not know, or no answer within
/// [`HEADER_LOOKUP_TIMEOUT`]) goes to the back of the queue, to be tried
/// again at a later look, and the others go on being dated. One no longer
/// undated in the index (rewound meanwhile) is dropped.
async fn date_carriers<D: NullifierDa>(
    index: &PublicationIndex,
    da: &D,
    undated: &mut Option<std::collections::VecDeque<(u32, String)>>,
) {
    if !da.dates_blocks() || !index.wants_dates() {
        return;
    }
    let undated = undated.get_or_insert_with(|| index.undated_carriers().into());
    for _ in 0..CARRIERS_DATED_PER_LOOK.min(undated.len()) {
        let Some((height, hash)) = undated.pop_back() else {
            return;
        };
        if !index.is_undated(height, &hash) {
            continue;
        }
        let Ok(bytes) = <[u8; 32] as hex::FromHex>::from_hex(&hash) else {
            continue;
        };
        match tokio::time::timeout(HEADER_LOOKUP_TIMEOUT, da.median_time_of(bytes)).await {
            Ok(Ok(Some(time))) => {
                if let Err(e) = index.date_block(height, &hash, time) {
                    eprintln!("scan error (retrying): dating an indexed DA block: {e}");
                    undated.push_front((height, hash));
                }
            }
            Ok(Ok(None)) => undated.push_front((height, hash)),
            Ok(Err(e)) => {
                eprintln!("scan error (retrying): dating the indexed DA block at {height}: {e:?}");
                undated.push_front((height, hash));
            }
            Err(_) => {
                eprintln!(
                    "scan error (retrying): dating the indexed DA block at {height} timed out"
                );
                undated.push_front((height, hash));
            }
        }
    }
}

/// Unix seconds now, by the system's clock.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Scan the DA chain into the node's ledger, block by block, from after the
/// last block scanned. A block whose parent is not the block scanned before
/// it — or, while waiting, a last-scanned block no longer on the best chain —
/// is a reorganisation: the scanner finds the newest trail entry still on the
/// chain and rescans from there. The ledger itself is never rolled back;
/// blocks scanned again only re-present bundles it already holds.
///
/// Returns only when no block of the trail is on the chain any more: a
/// reorganisation deeper than the trail, which cannot be resumed.
async fn scan<D: NullifierDa>(services: Services<D>, da: D) -> anyhow::Error {
    match scan_loop(services, da, None).await {
        Err(error) => error,
        Ok(()) => anyhow::anyhow!("the live DA scan stopped unexpectedly"),
    }
}

async fn scan_loop<D: NullifierDa>(
    services: Services<D>,
    da: D,
    until: Option<Cursor>,
) -> anyhow::Result<()> {
    let replay = services
        .committer
        .with_trail(|ledger| ledger.replay_from())
        .await
        .context("recovering deferred DA publications")?;
    if replay.is_some() {
        restore_replay_trail(&services, &da).await?;
    }
    // The bridge waits for this scan before it resolves a window's close
    // ([`PublicationIndex::caught_up_by`]), and on a backend that dates its
    // blocks for one dated late enough; there entries left undated are
    // dated by a task of their own, if a bridge asks
    // ([`spawn_carrier_dating`]).
    services.index.track_scan(da.dates_blocks());
    let mut scanner = da.scanner(match (replay, services.committer.cursor().await) {
        (Some(from), _) => from,
        (None, Some(last)) => last
            .height
            .checked_add(1)
            .context("the DA height is exhausted")?,
        (None, None) => {
            services
                .committer
                .with_trail(|ledger| ledger.scan_start_height().unwrap_or(0))
                .await
        }
    });
    loop {
        if let Some(from) = reconcile_replay_chain(&services, &da).await? {
            scanner = da.scanner(from);
            continue;
        }
        if let Some(target) = until {
            let current = da
                .block_hash(target.height)
                .await
                .map_err(|e| anyhow::anyhow!("checking the startup DA tip: {e:?}"))?;
            anyhow::ensure!(
                current == Some(target.block_hash),
                "the DA chain changed during initial catch-up; restart before serving or publishing"
            );
        }
        let last = services.committer.cursor().await;
        if let Some(target) = until
            && let Some(cursor) = last.filter(|cursor| cursor.height >= target.height)
        {
            let current = if cursor.height == target.height {
                Some(target.block_hash)
            } else {
                da.block_hash(cursor.height)
                    .await
                    .map_err(|e| anyhow::anyhow!("checking the saved DA cursor: {e:?}"))?
            };
            if current == Some(cursor.block_hash) {
                // Nothing was scanned: the cursor's block, on the chain as
                // just checked, is the evidence of how far it reaches. If
                // the chain moved under it during the lookup, look again
                // from the top, as if the check above had seen the move:
                // the startup tip's check refuses a changed tip, and a
                // cursor past that tip is handled as a reorganisation by
                // the scan below. If the recheck after the lookup could
                // not tell, look again too, after a pause: the checks
                // above ask again, and a DA error there refuses the start.
                // Dated first, so a move leaves no checkpoint behind.
                match date_cursor(&services, &da, cursor).await {
                    CursorDate::Moved => continue,
                    CursorDate::Unconfirmed => {
                        tokio::time::sleep(SCAN_POLL).await;
                        continue;
                    }
                    CursorDate::Dated | CursorDate::Undated => {}
                }
                services
                    .committer
                    .with_trail(|ledger| ledger.checkpoint())
                    .await
                    .context("checkpointing historical catch-up")?;
                check_bootstrap_gap(&services).await?;
                return Ok(());
            }
        }
        // Read before asking: a block the DA chain carried then is returned.
        let asked = unix_now();
        let block = match scanner.try_next_block().await {
            Ok(block) => block,
            // Asked again, a pruned node never has it: on a reorganisation
            // below a saved cursor, or a replay, as much as at a start.
            Err(e) if let Some(height) = D::pruned_height(&e) => {
                anyhow::bail!(
                    "the DA backend no longer has the block at height {height}, which the scan \
                     needs ({e:?}): bitcoind has pruned it. Keep every block the ledger may \
                     read (a larger prune target, or no pruning) and let bitcoind fetch it \
                     again, as by a -reindex"
                );
            }
            Err(e) => {
                eprintln!("scan error (retrying): {e:?}");
                tokio::time::sleep(SCAN_POLL).await;
                continue;
            }
        };
        let on_chain = match (&block, last) {
            (_, None) => true,
            (Some(block), Some(last)) => block.prev_hash() == last.block_hash,
            (None, Some(last)) => match da.block_hash(last.height).await {
                Ok(hash) => hash == Some(last.block_hash),
                Err(e) => {
                    eprintln!("scan error (retrying): {e:?}");
                    tokio::time::sleep(SCAN_POLL).await;
                    continue;
                }
            },
        };
        if !on_chain {
            let anchors = services.committer.with_trail(|ledger| ledger.trail()).await;
            let fork = match classify_chain(&da, &anchors).await {
                Ok(ChainView::SameChain) => last.expect("a mismatched parent has a cursor").height,
                Ok(ChainView::Fork { point, .. }) => point.height,
                Ok(ChainView::Behind) => {
                    eprintln!("scan error (retrying): the DA backend is behind every saved anchor");
                    tokio::time::sleep(SCAN_POLL).await;
                    continue;
                }
                Ok(ChainView::Stale) => {
                    return Err(StaleScan(format!(
                        "none of the last {SCAN_TRAIL_LEN} scanned blocks is on the DA chain any \
                         more — a reorganisation deeper than the scan trail, or a different chain \
                         (e.g. a restarted in-memory DA behind a persisted data directory)"
                    ))
                    .into());
                }
                Err(e) => {
                    eprintln!("scan error (retrying): {e:?}");
                    tokio::time::sleep(SCAN_POLL).await;
                    continue;
                }
            };
            // The publisher logs the fork before the trail forgets it, so a
            // restart in between still knows which bundles to watch.
            // The log entry is synced to disk before the call returns.
            // The index and trail rewinds below are one step to a reader
            // counting depth. Released before anything waits on the DA.
            let rewinding = services.index.hold_rewinds().await;
            match &services.publisher {
                Some(PubHandle::Pruned(p)) => {
                    let mut p = p.lock().await;
                    in_place(|| p.reorganised(fork));
                }
                Some(PubHandle::Full(p)) => {
                    let mut p = p.lock().await;
                    in_place(|| p.reorganised(fork));
                }
                None => {}
            }
            if let Err(e) = in_place(|| services.index.rewind_after(fork)) {
                die(e);
            }
            if let Err(e) = services
                .committer
                .with_trail(|trail| trail.rewind_trail(fork))
                .await
            {
                die(e);
            }
            // What follows only moves the cursor back (a replay) or fills in
            // predecessors behind the same cursor (restore_replay_trail,
            // which retries DA reads until they succeed): neither can add
            // depth, so a reader need not wait for it.
            drop(rewinding);
            // A fork may end at the current tip: do not wait for another DA
            // block before servicing retained deferred sources made ready by
            // the rewind (or by concurrent validator sequencing).
            let replay = services
                .committer
                .with_trail(|ledger| ledger.replay_from())
                .await
                .context("recovering deferred publications after reorg")?;
            let from = match replay {
                Some(from) => {
                    restore_replay_trail(&services, &da).await?;
                    from
                }
                None => fork.checked_add(1).context("the DA height is exhausted")?,
            };
            println!("DA reorganisation: rescanning from height {from}");
            scanner = da.scanner(from);
            continue;
        }
        let Some(block) = block else {
            // At the tip as it stood when asked, unless scanned data is
            // still held back (this includes a missing first validator block).
            // The last block scanned, on the chain as just checked, is dated
            // first if no scan this run has dated it (one saved before a
            // restart). If the chain moved under it meanwhile, this look
            // is not caught up: the next one finds the move and runs the
            // reorganisation handling above. If the recheck after the
            // lookup could not tell, this look is not caught up either:
            // the next one, after a pause, asks again.
            if let Some(last) = last {
                match date_cursor(&services, &da, last).await {
                    CursorDate::Moved => continue,
                    CursorDate::Unconfirmed => {
                        tokio::time::sleep(SCAN_POLL).await;
                        continue;
                    }
                    CursorDate::Dated | CursorDate::Undated => {}
                }
            }
            mark_caught_up(&services, asked).await;
            check_bootstrap_gap(&services).await?;
            tokio::time::sleep(SCAN_POLL).await;
            continue;
        };
        let pending = PendingScan {
            height: block.height(),
            block_hash: block.hash(),
            publications: block.publications(),
            median_time: block.median_time(),
        };
        if let Err(e) = commit_scanned(&services, &pending).await {
            die(e);
        }
        if let Some(time) = pending.median_time {
            services.index.scanned_median_time(pending.height, time);
        }
        if let Some(from) = reconcile_replay_chain(&services, &da).await? {
            scanner = da.scanner(from);
            continue;
        }
        match services
            .committer
            .with_trail(|ledger| ledger.replay_from())
            .await
        {
            Ok(Some(from)) => {
                restore_replay_trail(&services, &da).await?;
                scanner = da.scanner(from);
            }
            Ok(None) => {}
            Err(e) => return Err(anyhow::anyhow!("recovering deferred DA publications: {e}")),
        }
    }
}

/// Validate the original live chain while scanning an older replay source.
/// These checks retry before another payload is considered: transport timing
/// must never change whether replay runs before the next forward DA block.
async fn reconcile_replay_chain<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
) -> anyhow::Result<Option<u32>> {
    loop {
        let trail = services
            .committer
            .with_trail(|ledger| ledger.replay_chain_trail())
            .await;
        let (fork, chain_tip) = match classify_chain(da, &trail).await {
            Ok(ChainView::SameChain) => return Ok(None),
            Ok(ChainView::Fork { point, tip }) => (point, tip),
            Ok(ChainView::Behind) => {
                eprintln!("replay scan (retrying): DA backend is behind every saved anchor");
                tokio::time::sleep(SCAN_POLL).await;
                continue;
            }
            Ok(ChainView::Stale) => {
                return Err(StaleScan(
                    "the DA reorganisation replaced every saved replay-chain anchor".into(),
                )
                .into());
            }
            Err(error) => {
                eprintln!("checking replay chain (retrying): {error:?}");
                tokio::time::sleep(SCAN_POLL).await;
                continue;
            }
        };
        let chain_tip = chain_tip.context("the DA chain vanished while reconciling replay")?;
        // Keep the same durable ordering as the normal reorg path: publisher
        // log, publication index, then ledger scan checkpoint. A crash retries.
        // As there, the rewinds are one step to a reader counting depth,
        // and the guard is released before anything waits on the DA.
        let rewinding = services.index.hold_rewinds().await;
        match &services.publisher {
            Some(PubHandle::Pruned(p)) => {
                let mut p = p.lock().await;
                in_place(|| p.reorganised(fork.height));
            }
            Some(PubHandle::Full(p)) => {
                let mut p = p.lock().await;
                in_place(|| p.reorganised(fork.height));
            }
            None => {}
        }
        in_place(|| services.index.rewind_after(fork.height))
            .context("rewinding replay publications")?;
        let from = services
            .committer
            .with_trail(|ledger| ledger.reconcile_replay_reorg(fork, chain_tip))
            .await
            .context("reconciling replay scan boundary")?;
        drop(rewinding);
        restore_replay_trail(services, da).await?;
        // A shorter replacement may end exactly at the retained cursor. Finish
        // that pass and start any now-ready deferred pass without awaiting a
        // nonexistent next DA block.
        let replay = services
            .committer
            .with_trail(|ledger| ledger.replay_from())
            .await
            .context("continuing deferred publications after replay reorg")?;
        let from = replay.unwrap_or(from);
        if replay.is_some() {
            restore_replay_trail(services, da).await?;
        }
        println!("DA reorganisation during replay: rescanning from height {from}");
        return Ok(Some(from));
    }
}

// A replay can reach farther back than the bounded live trail. Rebuild
// its predecessor context before scanning, anchored to the saved block hash.
async fn restore_replay_trail<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
) -> anyhow::Result<()> {
    let Some(last) = services.committer.cursor().await else {
        return Ok(());
    };
    // The explicit origin's predecessor is the oldest permitted reorg
    // anchor. Rebuilding context must not authorize scanning below it.
    let oldest = services
        .committer
        .with_trail(|ledger| {
            ledger
                .scan_start_height()
                .map_or(0, |from| from.saturating_sub(1))
        })
        .await;
    let from = last
        .height
        .saturating_sub(SCAN_TRAIL_LEN as u32 - 1)
        .max(oldest);
    let mut trail = Vec::new();
    for height in from..=last.height {
        let block_hash = loop {
            match da.block_hash(height).await {
                Ok(hash) => break hash,
                Err(error) => {
                    eprintln!("reading replay predecessor (retrying): {error:?}");
                    tokio::time::sleep(SCAN_POLL).await;
                }
            }
        };
        let Some(block_hash) = block_hash else {
            return Ok(());
        };
        trail.push(Cursor { height, block_hash });
    }
    // A changed predecessor belongs to the regular reorg path. Never
    // silently replace the saved chain identity with the new best chain.
    if trail.last() == Some(&last) {
        services
            .committer
            .with_trail(|ledger| ledger.restore_scan_trail(&trail))
            .await?;
    }
    Ok(())
}

/// Recover the index when a crash followed the ledger checkpoint. If the
/// checkpoint did not advance, the saved scan boundary determines replay.
/// A journal alone does not choose the bootstrap policy for a fresh ledger.
async fn recover_publications<D: NullifierDa>(services: &Services<D>) -> std::io::Result<()> {
    let cursor = services.committer.cursor().await;
    // Empty/replayed blocks may not checkpoint the trail. Their index writes
    // can be ahead of the durable cursor and must be replayed too: the DA
    // chain could have changed beyond that cursor while the node was down.
    in_place(|| services.index.rewind_to(cursor.map(|cursor| cursor.height)))?;
    let Some(pending) = in_place(|| services.journal.pending())? else {
        return Ok(());
    };
    if cursor
        == Some(Cursor {
            height: pending.height,
            block_hash: pending.block_hash,
        })
    {
        index_scanned(services, &pending).await?;
    }
    in_place(|| services.journal.finish())
}

async fn index_scanned<D: NullifierDa>(
    services: &Services<D>,
    pending: &PendingScan,
) -> std::io::Result<()> {
    let mut indexed = services
        .committer
        .with_trail(|ledger| {
            PublishedBlock::scanned(
                pending.height,
                pending.block_hash,
                pending
                    .publications
                    .iter()
                    .map(|(handle, data)| (handle.clone(), data.as_slice())),
                ledger,
            )
        })
        .await;
    for block in &mut indexed {
        block.median_time = pending.median_time;
    }
    // Each record is appended and synced under the index's lock.
    in_place(|| {
        for indexed in indexed {
            services.index.record(indexed)?;
        }
        Ok(())
    })
}

/// The journal is durable before the ledger advances; the index is durable
/// before the journal is cleared. Either crash boundary can therefore retry.
/// The journal and the index sync to disk as the ledger does, so each write
/// is blocking work too ([`in_place`]).
async fn commit_scanned<D: NullifierDa>(
    services: &Services<D>,
    pending: &PendingScan,
) -> std::io::Result<()> {
    in_place(|| services.journal.begin(pending))?;
    commit_all(
        services,
        pending.height,
        pending.block_hash,
        &pending.publications,
    )
    .await;
    index_scanned(services, pending).await?;
    in_place(|| services.journal.finish())
}

/// Run [`scan`] in the background; the node stops if it gives up, with the
/// status of a data directory that cannot be resumed ([`EXIT_STALE_DATA`]).
/// Index entries left undated are dated beside it
/// ([`spawn_carrier_dating`]).
fn spawn_scan<D>(services: Services<D>, da: D)
where
    D: NullifierDa + Clone + Send + Sync + 'static,
    D::Handle: Send + Sync,
    D::Error: Send,
    D::Scanner: Send,
    <D::Scanner as NullifierScanner>::Block: Send,
{
    spawn_carrier_dating(services.index.clone(), da.clone());
    tokio::spawn(async move {
        let e = scan(services, da).await;
        eprintln!("fatal: {e}");
        std::process::exit(scan_exit_status(&e));
    });
}

// Transport and local I/O failures do not justify discarding ledger data.
fn scan_exit_status(error: &anyhow::Error) -> i32 {
    if error.is::<StaleScan>() {
        EXIT_STALE_DATA
    } else {
        1
    }
}

async fn check_bootstrap_gap<D: NullifierDa>(services: &Services<D>) -> anyhow::Result<()> {
    let missing = services
        .committer
        .with_trail(|ledger| {
            ledger
                .missing_bootstrap_block()
                .then(|| ledger.first_signed_ordinal())
        })
        .await;
    if let Some(first) = missing {
        eprintln!(
            "waiting for validator block {first}: a future candidate is visible at the DA tip; verify scan_start_height if its predecessor does not arrive"
        );
    }
    Ok(())
}

/// Classification is shared by forward scanning and deferred replay. Each
/// caller retains its own cursor transitions and durable rewind ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainView {
    SameChain,
    Fork { point: Cursor, tip: Option<u32> },
    Behind,
    Stale,
}

fn below_anchors(tip: Option<u32>, anchors: &[Cursor]) -> bool {
    anchors
        .first()
        .is_some_and(|oldest| tip.is_none_or(|height| height < oldest.height))
}

/// `anchors` are ordered by DA height. A matching tip needs no further reads;
/// otherwise a source below all anchors may lag, while overlapping sources
/// must establish a surviving fork point or be refused as stale.
async fn classify_chain<D: NullifierDa>(da: &D, anchors: &[Cursor]) -> Result<ChainView, D::Error> {
    let Some(last) = anchors.last() else {
        return Ok(ChainView::SameChain);
    };
    if da.block_hash(last.height).await? == Some(last.block_hash) {
        return Ok(ChainView::SameChain);
    }
    let tip = da.tip_height().await?;
    if D::MAY_LAG && below_anchors(tip, anchors) {
        return Ok(ChainView::Behind);
    }
    for point in anchors.iter().rev() {
        if da.block_hash(point.height).await? == Some(point.block_hash) {
            return Ok(if point == last {
                ChainView::SameChain
            } else {
                ChainView::Fork { point: *point, tip }
            });
        }
    }
    Ok(ChainView::Stale)
}

// Existing trail fixtures exercise the same classifier as both production
// scan paths; these adapters only expose its result in the fixtures' shape.
#[cfg(test)]
async fn fork_point<D: NullifierDa>(
    services: &Services<D>,
    da: &D,
) -> Result<Option<u32>, D::Error> {
    let anchors = services.committer.with_trail(|ledger| ledger.trail()).await;
    Ok(match classify_chain(da, &anchors).await? {
        ChainView::SameChain => anchors.last().map(|point| point.height),
        ChainView::Fork { point, .. } => Some(point.height),
        ChainView::Behind | ChainView::Stale => None,
    })
}

#[cfg(test)]
async fn behind_trail<D: NullifierDa>(services: &Services<D>, da: &D) -> Result<bool, D::Error> {
    let anchors = services.committer.with_trail(|ledger| ledger.trail()).await;
    Ok(below_anchors(da.tip_height().await?, &anchors))
}

/// Commit a scanned block ONCE into the shared ledger (via the committer —
/// every service sees it), taking the process down on a persistence failure.
async fn commit_all<D: NullifierDa>(
    services: &Services<D>,
    height: u32,
    block_hash: [u8; 32],
    publications: &[(String, Vec<u8>)],
) -> glass_core::ledger::BlockOutcome {
    match services
        .committer
        .commit(height, block_hash, publications)
        .await
    {
        Ok(o) => {
            println!(
                "block {height}: accepted {}, rejected {} ({})",
                o.accepted, o.rejected, services.label
            );
            o
        }
        Err(e) => die(e),
    }
}

/// Exit status (sysexits' `EX_DATAERR`) for a data directory this binary
/// cannot resume: an older on-disk format, a changed consensus or DA marker, a
/// switch between archival and pruned, a corrupt file, or a DA reorganisation
/// deeper than the scan trail. Every such error says the remedy is a re-sync
/// into a fresh directory, so a supervisor can act on this status without
/// parsing the message.
const EXIT_STALE_DATA: i32 = 65;

/// Exit status (sysexits' `EX_NOPERM`) for a start that would begin a new
/// ledger without a permit ([`LedgerStartRefused`]) or found its ledger lost
/// during start-up ([`LedgerLost`]). Unlike [`EXIT_STALE_DATA`], a re-sync
/// into a fresh directory does not help: it has no checkpoint either. Only
/// a deploy starting a new network writes a permit.
const EXIT_NO_LEDGER: i32 = 77;

/// Exit status (sysexits' `EX_NOINPUT`) for a publisher log written under
/// another consensus version ([`LogOfAnotherVersion`]): the network it
/// records cannot be continued by this binary. A supervisor that keeps the
/// log through a status-65 rebuild, as the validator-sequenced deploys do,
/// can act on this status alone: set the log and the queue aside with the
/// ledger and start a new network. No damaged or unreadable log exits with
/// it; those exit 1 and are left for an operator.
const EXIT_LOG_OF_ANOTHER_VERSION: i32 = 66;

/// Exit status (sysexits' `EX_CONFIG`) for a bridge claim log that holds a
/// claim, or a pending coin's completed proof, this node's prover cannot
/// decode or does not decide under its consensus window
/// ([`bridge::ClaimLogOfAnotherVerifier`]): either the node is configured with
/// another verifier than the one that wrote the log, or the log's bytes are
/// corrupt, and one such record prevents startup. A ledger rebuild cannot
/// repair it and a supervisor must not try: the log records payouts, so an
/// operator restores the log or its verifier, or sets the log aside. A claim log of an older store format exits 65 instead,
/// with every other stale data directory.
const EXIT_CLAIM_LOG_OF_ANOTHER_VERIFIER: i32 = 78;

/// The status to exit with when the publisher's log does not open, if the
/// failure has one of its own. Every other failure, a damaged log among
/// them, is an ordinary error (status 1).
fn publisher_open_exit_status(error: &std::io::Error) -> Option<i32> {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LogOfAnotherVersion>())
        .then_some(EXIT_LOG_OF_ANOTHER_VERSION)
}

/// A scan failure that restarting with the same directory cannot repair.
#[derive(Debug)]
struct StaleScan(String);

impl std::fmt::Display for StaleScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StaleScan {}

fn finish_startup<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    if let Err(error) = &result
        && let Some(status) = startup_exit_status(error)
    {
        eprintln!("fatal: {error:#}");
        std::process::exit(status);
    }
    result
}

/// The status a start-up failure exits with, if it has one of its own: a
/// scan that cannot be resumed exits with the stale-data status, and a new
/// ledger refused for want of its permit or a ledger lost during start-up
/// with [`EXIT_NO_LEDGER`]. Every other failure is an ordinary error
/// (status 1).
fn startup_exit_status(error: &anyhow::Error) -> Option<i32> {
    if error.is::<StaleScan>() {
        Some(EXIT_STALE_DATA)
    } else if error.is::<LedgerStartRefused>() || error.is::<LedgerLost>() {
        Some(EXIT_NO_LEDGER)
    } else {
        None
    }
}

/// The status a data store that does not open exits with, if its failure
/// has one: a claim log its verifier cannot decode or decide (another
/// verifier's, or corrupt) its own, any other unreadable
/// or older-format store the stale-data status.
fn resume_exit_status(error: &std::io::Error) -> Option<i32> {
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<bridge::ClaimLogOfAnotherVerifier>())
    {
        Some(EXIT_CLAIM_LOG_OF_ANOTHER_VERIFIER)
    } else if error.kind() == std::io::ErrorKind::InvalidData {
        Some(EXIT_STALE_DATA)
    } else {
        None
    }
}

fn resume<T>(opened: std::io::Result<T>, what: &'static str) -> anyhow::Result<T> {
    match opened {
        Err(e) => match resume_exit_status(&e) {
            Some(status) => {
                eprintln!("fatal: {what}: {e}");
                std::process::exit(status);
            }
            None => Err(e).context(what),
        },
        opened => opened.context(what),
    }
}

fn die(e: std::io::Error) -> ! {
    eprintln!("fatal: commit/persist error: {e:?}");
    std::process::exit(1);
}

/// Exit status of a node that stopped because some thread panicked
/// ([`exit_on_panic`]): the status a Rust program whose main thread panics
/// exits with. A supervisor restarts on it.
pub const EXIT_PANIC: i32 = 101;

/// Make a panic on any thread end the process with [`EXIT_PANIC`], after the
/// usual panic message. The `glass node` binary calls this before it starts
/// the runtime.
///
/// A node's scan, flush and sequencing loops and its request handlers run
/// as tasks, and the runtime contains a task's panic: the task ends and
/// everything else carries on. For a node that is the wrong outcome. A
/// ledger or publisher-index write that fails (a full disk, an I/O error)
/// panics inside the loop that made it, with the shared ledger's lock held:
/// the loop is gone, the lock is poisoned so every later use of the ledger
/// panics too, and the HTTP servers keep listening and answering `/health`
/// while nothing is scanned, published or sequenced. Ending the process
/// hands the failure to the supervisor like every other persistence
/// failure ([`die`], the publisher's `fatal`), and the restarted node's
/// `Ledger::open` cuts the files back to the last checkpoint.
///
/// A hook covers what the alternatives leave open. Returning errors from
/// the ledger's appends would reach only the failures that are I/O errors
/// today, through the consensus code of `glass-core`. Watching the three
/// loops' tasks would miss a panic under the ledger lock in a request
/// handler, which poisons the lock just the same, and acts only after the
/// unwinding. The hook runs before any unwinding, on whichever thread
/// panicked. It is installed by the binary and not by [`run`], so
/// `glass-core` and the wallets (wasm included) behave as before and tests
/// that drive a node in-process keep their panics.
pub fn exit_on_panic() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        report(panic);
        eprintln!(
            "fatal: a node thread panicked; exiting with status {EXIT_PANIC} so the node is \
             restarted from its last checkpoint"
        );
        std::process::exit(EXIT_PANIC);
    }));
}

/// Spawn every enabled service's HTTP server into `set`; the node exits when
/// any of them stops.
async fn spawn_servers<D>(
    set: &mut JoinSet<std::io::Result<()>>,
    services: &Services<D>,
    s: &Settings,
    chain_bundles: Option<explorer::BundleSource>,
    payer: Option<Payer>,
) -> anyhow::Result<()>
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    if let (Some(handle), Some(cfg)) = (&services.publisher, &s.publisher) {
        let addr = cfg.addr.clone();
        println!("publisher listening on http://{addr}");
        match handle.clone() {
            PubHandle::Pruned(p) => {
                set.spawn(async move { publisher_server::serve(p, &addr).await });
            }
            PubHandle::Full(p) => {
                set.spawn(async move { publisher_server::serve(p, &addr).await });
            }
        }
    }
    // The proofs the vRPC and archive serve carry the validator's signature
    // over their root: this node's own when it runs the validator, else the
    // one at `[validator] url`, if any.
    let attestations = match (&services.validator, &s.validator) {
        (Some(ledger), Some(cfg)) => Attestations::local(Arc::clone(&cfg.key), ledger.clone()),
        _ => match &s.validator_relay {
            Some((url, validator)) => {
                println!(
                    "proofs relay the signatures of the validator {} at {url}",
                    hex::encode(validator.to_bytes())
                );
                Attestations::remote(url, *validator, s.consensus, s.marker, s.network())
            }
            None => Attestations::None,
        },
    };
    if let (Some(handle), Some(cfg)) = (&services.vrpc, &s.vrpc) {
        let addr = cfg.addr.clone();
        let index = services.index.clone();
        let attestations = attestations.clone();
        println!("vRPC listening on http://{addr}");
        match handle.clone() {
            WindowHandle::Pruned(v) => {
                set.spawn(async move { vrpc_server::serve(v, index, attestations, &addr).await });
            }
            WindowHandle::Full(v) => {
                set.spawn(async move { vrpc_server::serve(v, index, attestations, &addr).await });
            }
        }
    }
    if let (Some(handle), Some(cfg)) = (&services.archive, &s.archive) {
        let addr = cfg.addr.clone();
        let index = services.index.clone();
        println!("archive listening on http://{addr}");
        match handle.clone() {
            HistoryHandle::Own(a) => {
                set.spawn(
                    async move { archive_server::serve(a, index, attestations, &addr).await },
                );
            }
            HistoryHandle::Shared(v) => {
                set.spawn(
                    async move { archive_server::serve(v, index, attestations, &addr).await },
                );
            }
        }
    }
    if let (Some(ledger), Some(cfg)) = (&services.validator, &s.validator) {
        let (key, ledger, addr) = (Arc::clone(&cfg.key), ledger.clone(), cfg.addr.clone());
        println!("validator listening on http://{addr}");
        set.spawn(async move { validator_server::serve(key, ledger, &addr).await });
    }
    if let Some(cfg) = &s.courier {
        spawn_courier(set, cfg, &s.da)?;
    }
    if let (Some(handle), Some(cfg)) = (&services.vrpc, &s.bridge) {
        // The publisher signs receipts: under validator sequencing that is
        // the validator.
        let receipt_key = match (s.validator_pubkey, s.publisher_key) {
            (Some(validator), _) => glass_core::claim::sigil::ReceiptKey::Validator(validator),
            (None, Some(publisher)) => glass_core::claim::sigil::ReceiptKey::L1(publisher),
            (None, None) => unreachable!("L1 sequencing pins a publisher"),
        };
        let config = BridgeConfig {
            key: cfg.key.clone(),
            receipt_key,
            depth: cfg.depth,
            policy: cfg.policy.clone(),
            lightning: cfg.lightning.clone(),
        };
        let addr = cfg.addr.clone();
        println!(
            "bridge listening on http://{addr} (pubkey {}, depth {}, {})",
            hex::encode(cfg.key.public().to_bytes()),
            cfg.depth,
            match &payer {
                Some(payer) => format!(
                    "payouts broadcast from {}: fund it; nothing backs it",
                    payer.address()
                ),
                None => "payouts recorded, not broadcast".into(),
            }
        );
        let gate = match (&cfg.gate, cfg.data_dir.as_deref()) {
            (Some(gate), Some(dir)) => {
                let settings = gate;
                let mut gate = crate::gate::Gate::open(settings.config.clone(), dir)?
                    .with_limits(settings.limits.clone())?;
                if let Some(signin) = &settings.signin {
                    gate = gate.with_signin(signin.clone())?;
                }
                let earner = match gate.signin() {
                    None => "a post on X".to_owned(),
                    Some(s) if s.post => {
                        format!("a sign-in at {} (with a post for X accounts)", s.issuer)
                    }
                    Some(s) => format!("a sign-in at {}", s.issuer),
                };
                println!(
                    "bridge: new withdrawals need a token; {earner} earns {} (epoch {})",
                    gate.config().tokens,
                    gate.config().epoch
                );
                Some(gate)
            }
            _ => None,
        };
        if let Some(opens) = cfg.window.opens() {
            println!("bridge: new withdrawals are taken from {opens} (UTC)");
        }
        if let Some(closes) = cfg.window.closes() {
            println!("bridge: new withdrawals are taken until the end of {closes} (UTC)");
        }
        let window = cfg.window;
        let spend_key = cfg.gate.as_ref().and_then(|gate| gate.spend_key.clone());
        if spend_key.is_some() {
            println!("bridge: the Lightning payout service may spend tokens (POST /tokens/spend)");
        }
        fn paying<S: glass_core::ledger::SigilStore>(
            bridge: Bridge<S, NetworkProver>,
            payer: Option<Payer>,
            gate: Option<crate::gate::Gate>,
            spend_key: Option<crate::spend::SpendKey>,
            window: glass_core::claim::withdrawal::WithdrawalWindow,
        ) -> std::io::Result<Arc<Bridge<S, NetworkProver>>> {
            let bridge = bridge.with_window(window);
            let bridge = match payer {
                Some(payer) => bridge.with_payer(payer)?,
                None => bridge,
            };
            let bridge = match gate {
                Some(gate) => bridge.with_gate(gate)?,
                None => bridge,
            };
            Ok(Arc::new(match spend_key {
                Some(key) => bridge.with_spend_key(key)?,
                None => bridge,
            }))
        }
        match handle.clone() {
            WindowHandle::Pruned(v) => {
                let bridge = paying(
                    resume(
                        Bridge::open_with_prover(
                            config,
                            cfg.prover.clone(),
                            v,
                            services.index.clone(),
                            cfg.data_dir.as_deref(),
                        )
                        .await,
                        "opening bridge claim log",
                    )?,
                    payer,
                    gate,
                    spend_key,
                    window,
                )?;
                bridge::spawn_settler(bridge.clone());
                set.spawn(async move { bridge::serve(bridge, &addr).await });
            }
            WindowHandle::Full(v) => {
                let bridge = paying(
                    resume(
                        Bridge::open_with_prover(
                            config,
                            cfg.prover.clone(),
                            v,
                            services.index.clone(),
                            cfg.data_dir.as_deref(),
                        )
                        .await,
                        "opening bridge claim log",
                    )?,
                    payer,
                    gate,
                    spend_key,
                    window,
                )?;
                bridge::spawn_settler(bridge.clone());
                set.spawn(async move { bridge::serve(bridge, &addr).await });
            }
        }
    }
    if let Some(addr) = &s.explorer {
        let committer = services.committer.clone();
        let scanned: explorer::Source<Option<u32>> = Arc::new(move || {
            let committer = committer.clone();
            Box::pin(async move { committer.cursor().await.map(|c| c.height) })
        });
        let pending = services
            .publisher
            .as_ref()
            .map(|handle| match handle.clone() {
                PubHandle::Pruned(p) => explorer::pending_from(p),
                PubHandle::Full(p) => explorer::pending_from(p),
            });
        let bundles = chain_bundles;
        // The validator's own blocks, on the node that sequences them.
        let l2 = services
            .publisher
            .as_ref()
            .filter(|_| s.consensus.sequencing == Sequencing::Validator)
            .map(|handle| match handle.clone() {
                PubHandle::Pruned(p) => explorer::l2_blocks_from(p),
                PubHandle::Full(p) => explorer::l2_blocks_from(p),
            });
        let router = explorer::router(
            services.index.clone(),
            s.marker.to_string(),
            s.consensus.sequencing,
            scanned,
            pending,
            bundles,
            l2,
        );
        let addr = addr.clone();
        println!("explorer listening on http://{addr}");
        set.spawn(async move { explorer::serve(router, &addr).await });
    }
    Ok(())
}

fn spawn_courier(
    set: &mut JoinSet<std::io::Result<()>>,
    cfg: &CourierSettings,
    da: &str,
) -> std::io::Result<()> {
    let store = Arc::new(CourierStore::open(cfg.data_dir.clone(), cfg.limits)?);
    courier::spawn_sweeper(store.clone());
    let addr = cfg.addr.clone();
    println!("courier listening on http://{addr}");
    let (url, hrp) = (cfg.url.clone(), courier::hrp_for_da(da));
    set.spawn(async move { courier::serve(store, &addr, url, hrp).await });
    Ok(())
}

async fn run_courier_only(settings: Settings) -> anyhow::Result<()> {
    let mut set = JoinSet::new();
    spawn_courier(
        &mut set,
        settings.courier.as_ref().expect("courier is enabled"),
        &settings.da,
    )?;
    join_servers(set).await
}

/// Await the servers; the first to stop (e.g. a bind failure) ends the node.
async fn join_servers(mut set: JoinSet<std::io::Result<()>>) -> anyhow::Result<()> {
    match set.join_next().await {
        Some(result) => {
            result.context("server task panicked")??;
            anyhow::bail!("a service's HTTP server stopped unexpectedly");
        }
        None => Ok(()),
    }
}

/// Under validator sequencing, spawn the loop that sequences the
/// publisher's queue into a ledger block every minimum block time; a no-op
/// under L1 sequencing. Like the flush and scan loops it never returns, and
/// a panic in it ends the node ([`exit_on_panic`]).
fn spawn_sequencing_loop<D, S>(publisher: SharedPublisher<D, S>, settings: &PublisherSettings)
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send + Sync,
    S: glass_core::ledger::SigilStore + Send + 'static,
{
    let Some((_, block_time)) = settings.sequencing else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(block_time).await;
            // Sequencing appends to the ledger and writes the block to disk.
            let block = {
                let mut publisher = publisher.lock().await;
                in_place(|| publisher.sequence())
            };
            if let Some(block) = block {
                println!(
                    "sequenced block {} with {} sigils",
                    block.ordinal,
                    block.sigils.len()
                );
            }
        }
    });
}

/// Spawn the publisher's periodic flush loop.
fn spawn_flush_loop<D, S>(publisher: SharedPublisher<D, S>, da: D, interval: u64)
where
    D: NullifierDa + Clone + Send + Sync + 'static,
    D::Handle: Send + Sync,
    D::Error: Send,
    D::Scanner: Send,
    S: glass_core::ledger::SigilStore + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if let Err(e) = flush_round(&publisher, &da).await {
                eprintln!("flush error: {e:?}");
            }
        }
    });
}

/// One round of [`Publisher::flush`](crate::publisher::Publisher::flush),
/// releasing the publisher around the (slow) DA calls so submissions are not
/// held up behind them.
async fn flush_round<D, S>(publisher: &SharedPublisher<D, S>, da: &D) -> Result<(), D::Error>
where
    D: NullifierDa,
    S: glass_core::ledger::SigilStore,
{
    let (watched, scope) = {
        let publisher = publisher.lock().await;
        publisher.acknowledge_scanned();
        let watched: Vec<_> = (publisher.watched().into_iter())
            .map(|(bid, bytes, handles)| (bid, publisher.generation(bid), bytes, handles))
            .collect();
        let scope =
            publisher.fee_scope(watched.iter().map(|(bid, _, bytes, _)| (*bid, &bytes[..])));
        (watched, scope)
    };
    // Before the watched payloads are looked for, so that one whose fee was
    // raised is answered for by its new carrier in the same round. Only a
    // watched bundle the ledger can still accept something from gets a new
    // fee; a dead one's retry below signs nothing new: what was signed is
    // sent again.
    da.bump_fees(&scope).await;
    for (bid, generation, bytes, handles) in watched {
        let republished = match crate::publisher::known(da, &bytes, &handles).await {
            Ok(true) => continue,
            Ok(false) => da.publish(&bytes, generation).await,
            Err(error) => Err(error),
        };
        let handle = match republished {
            Ok(handle) => handle,
            // Nothing a dead bundle carries can be accepted, so no receipt
            // waits on it: the bundles behind it, which may hold its sigils'
            // replacements, still go out, whether the backend could not say
            // if it has the bundle or refused it. It is kept as it is and
            // tried again next round.
            Err(error) => {
                if !publisher.lock().await.is_dead_payload(&bytes) {
                    return Err(error);
                }
                eprintln!(
                    "flush error: looking for or republishing a bundle whose sigils have all \
                     expired: {error:?}"
                );
                continue;
            }
        };
        // Also how a payload whose carrier a fee bump replaced gets the new
        // handle: nothing is built then (see `AnnexDa::advance`).
        println!("republished a payload the DA layer lost, or whose fee it raised: {handle:?}");
        publisher.lock().await.broadcast(bid, handle);
    }
    let mut remaining = publisher.lock().await.ready_items();
    while remaining > 0 {
        let (bid, generation, bytes, items) = {
            let mut publisher = publisher.lock().await;
            let Some((bid, bytes, items)) = publisher.next_flush_payload() else {
                break;
            };
            (bid, publisher.generation(bid), bytes, items)
        };
        let handle = da.publish(&bytes, generation).await?;
        println!("published to the DA layer: {handle:?}");
        publisher.lock().await.broadcast(bid, handle);
        remaining = remaining.saturating_sub(items);
    }
    Ok(())
}

async fn run_memory(settings: Settings, ledger_start: LedgerStart) -> anyhow::Result<()> {
    // ONE shared in-memory DA: what the publisher flushes is what the
    // vRPC/archive scan — the full verified loop works offline in-process.
    let da = MemoryDa::default();
    let services = build_services(&settings, da.clone(), &ledger_start)?;
    start_ledger(&services, &da, &ledger_start).await?;
    catch_up(&services, &da).await?;

    if let (Some(handle), Some(cfg)) = (&services.publisher, &settings.publisher) {
        match handle {
            PubHandle::Pruned(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da.clone(), cfg.interval)
            }
            PubHandle::Full(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da.clone(), cfg.interval)
            }
        }
    }
    spawn_scan(services.clone(), da.clone());

    let mut set = JoinSet::new();
    spawn_servers(
        &mut set,
        &services,
        &settings,
        Some(explorer::bundles_from_memory(da)),
        None,
    )
    .await?;
    join_servers(set).await
}

/// What a mainnet node checks of its bitcoind before it opens its ledger:
/// that the node follows mainnet. Returns the height below which it has
/// pruned every block, if it prunes, for [`check_pruned_blocks`].
/// Write `address` and a newline to `path` whole, mode 0644: to a new file
/// beside it, then renamed over it. A rename replaces a link at `path`
/// rather than following it, and fails on a directory there.
fn write_address_file(path: &std::path::Path, address: &str) -> std::io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(temporary_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
    // Only a file this call created is removed on failure: one already at
    // the temporary name (create_new refuses it) is not this call's.
    let mut file = options.open(&temporary)?;
    let written = (|| {
        // The mode given at creation is masked by the umask (0077 under the
        // mainnet unit): set it outright.
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
        file.write_all(format!("{address}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

async fn check_mainnet_bitcoind(
    backend: &crate::da::network::BitcoinNetwork,
    settings: &Settings,
) -> anyhow::Result<Option<u32>> {
    let info = backend
        .chain_info()
        .await
        .map_err(|e| anyhow::anyhow!("asking bitcoind which chain it follows: {e}"))?
        .context("an RPC backend reports its chain")?;
    let expected = backend.expected_chain().unwrap_or("main");
    anyhow::ensure!(
        info.chain == expected,
        "bitcoind at {} follows the `{}` chain, not `{expected}`: da = \"{MAINNET_DA}\" needs a \
         mainnet node",
        settings.bitcoind.url,
        info.chain
    );
    Ok(info.prune_height)
}

/// The lowest DA height the scan reads from here on, as [`start_scan`] and
/// [`scan_loop`] choose it, read before [`start_ledger`]: the block after
/// the saved cursor; with none, `scan_start_height` (0 unset) for a ledger
/// that has started its scan, and for a fresh one its explicit origin; a
/// replay of deferred data from lower down. `None` when nothing below the
/// tip is read: a fresh ledger without an origin seeds its scan from the
/// tip's headers.
async fn next_scan_height<D>(services: &Services<D>) -> Option<u32>
where
    D: NullifierDa + Send + 'static,
{
    let cursor = services.committer.cursor().await;
    let (started, origin, replay) = services
        .committer
        .with_trail(|ledger| {
            (
                ledger.has_checkpoint() || ledger.has_replay(),
                ledger.scan_start_height(),
                ledger.replay_height(),
            )
        })
        .await;
    let next = match (cursor, started) {
        (Some(cursor), _) => Some(cursor.height.saturating_add(1)),
        (None, true) => Some(origin.unwrap_or(0)),
        (None, false) => origin,
    };
    next.into_iter().chain(replay).min()
}

/// Refuse to scan on a bitcoind that has pruned the block the scan reads
/// next ([`next_scan_height`]): it would ask for it again and again and
/// never get it. Checked before [`start_ledger`], so a refused new ledger
/// keeps its `ledger_start_permit`. A node that has pruned past
/// `scan_start_height` but not past where its ledger reads is only warned:
/// a data directory reset would stall. This takes the saved cursor as it
/// is: a reorganisation below it while the node was down, or a later
/// replay, can still send the scan to a pruned block, which then stops it
/// ([`NullifierDa::pruned_height`]).
async fn check_pruned_blocks<D>(
    services: &Services<D>,
    settings: &Settings,
    pruned: u32,
) -> anyhow::Result<()>
where
    D: NullifierDa + Send + 'static,
{
    if let Some(next) = next_scan_height(services).await {
        anyhow::ensure!(
            next >= pruned,
            "bitcoind has pruned every block below {pruned}, and the scan reads DA height {next} \
             next: it would never get that block. Keep every block from scan_start_height on (a \
             larger prune target, or no pruning)"
        );
    }
    if let Some(start) = settings.scan_start_height.filter(|start| *start < pruned) {
        eprintln!(
            "warning: bitcoind has pruned every block below {pruned}, and this network's scan \
             starts at {start}: a data directory reset would never catch up. Keep every block \
             from scan_start_height on (a larger prune target, or no pruning)"
        );
    }
    Ok(())
}

/// Run on a Bitcoin chain reached through `backend`: Mutinynet, regtest or
/// mainnet.
async fn run_bitcoin(
    settings: Settings,
    backend: crate::da::network::BitcoinNetwork,
    ledger_start: LedgerStart,
) -> anyhow::Result<()> {
    use crate::da::annex::AnnexDa;

    let secret = settings
        .secret
        .as_deref()
        .with_context(|| format!("`secret` (hex) is required for da = \"{}\"", settings.da))?;
    let secret_key = SecretKey::from_str(secret).context("parsing secret as a hex key")?;
    let payer = settings
        .bridge
        .as_ref()
        .and_then(|bridge| bridge.payout_key)
        .map(|key| Payer::new(key, &backend));
    let pruned = match backend {
        crate::da::network::BitcoinNetwork::Mainnet(_) => {
            check_mainnet_bitcoind(&backend, &settings).await?
        }
        _ => None,
    };
    let mut annex = AnnexDa::new(secret_key, backend, settings.marker, settings.carrier)?;
    // A publisher keeps the records of what it published beside its log, so
    // a restart carries on with the same anchors and signed attempts.
    if settings.publisher.is_some()
        && let Some(dir) = shared_data_dir(&settings)
    {
        annex = annex.with_state(&dir)?;
    }
    if let Some(publisher) = &settings.publisher {
        annex = annex.with_fees(publisher.fees);
    }
    let da: &'static AnnexDa = Box::leak(Box::new(annex));
    if settings.publisher.is_some() {
        // On mainnet the watch-only wallet is set up before the address is
        // shown, and without a rescan: what is sent to it after this line
        // is seen, what was sent before it is not, unless `[bitcoind]
        // rescan_since` reaches back to it.
        if matches!(da.backend(), crate::da::network::BitcoinNetwork::Mainnet(_)) {
            da.watch()
                .await
                .map_err(|e| anyhow::anyhow!("watching the publisher address in bitcoind: {e}"))?;
        }
        println!("publisher address: {}", da.address());
        // For a local monitor; never worth refusing a start over.
        if let Some(path) = settings
            .publisher
            .as_ref()
            .and_then(|p| p.address_file.as_ref())
            && let Err(e) = write_address_file(path, &da.address().to_string())
        {
            eprintln!(
                "warning: writing the publisher address to {}: {e}",
                path.display()
            );
        }
    }

    let services = build_services(&settings, da, &ledger_start)?;
    if let Some(pruned) = pruned {
        check_pruned_blocks(&services, &settings, pruned).await?;
    }
    start_ledger(&services, &da, &ledger_start).await?;
    catch_up(&services, &da).await?;
    if let (Some(handle), Some(cfg)) = (&services.publisher, &settings.publisher) {
        match handle {
            PubHandle::Pruned(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da, cfg.interval)
            }
            PubHandle::Full(p) => {
                spawn_sequencing_loop(p.clone(), cfg);
                spawn_flush_loop(p.clone(), da, cfg.interval)
            }
        }
    }
    spawn_scan(services.clone(), da);

    let mut set = JoinSet::new();
    spawn_servers(
        &mut set,
        &services,
        &settings,
        Some(explorer::bundles_from_chain(da, services.index.clone())),
        payer,
    )
    .await?;
    join_servers(set).await
}

#[cfg(test)]
#[path = "publication_recovery_tests.rs"]
mod publication_recovery_tests;

#[cfg(test)]
#[path = "ledger_start_tests.rs"]
mod ledger_start_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::ledger::LedgerRef;
    use glass_core::testing::{bundle, sigil, sigil_anchored, test_publisher};

    #[cfg(unix)]
    #[test]
    fn the_address_file_is_written_whole_and_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("glass-address-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("publisher-address");
        // 0644 whatever the umask: the writer sets the mode outright.
        write_address_file(&path, "bc1pexample").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bc1pexample\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        // Replaced at the next start, a link there replaced rather than
        // followed, and no temporary file left behind.
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, "private").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        write_address_file(&path, "bc1pnext").unwrap();
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "private");
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bc1pnext\n");
        // A directory there is an error, and it keeps what it holds.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "kept").unwrap();
        assert!(write_address_file(&path, "bc1pnext").is_err());
        assert_eq!(std::fs::read_to_string(path.join("keep")).unwrap(), "kept");
        std::fs::remove_dir_all(&path).unwrap();
        // A file already at the temporary name is not this call's: the
        // write fails and leaves it.
        let taken = dir.join(format!(".publisher-address.{}.tmp", std::process::id()));
        std::fs::write(&taken, "another's").unwrap();
        assert!(write_address_file(&path, "bc1pnext").is_err());
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "another's");
        std::fs::remove_file(&taken).unwrap();
        std::fs::create_dir(&path).unwrap();
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_claim_log_of_another_verifier_is_not_a_stale_data_directory() {
        // A rebuild answers 65; it cannot change the verifier a claim log
        // was written under, so that refusal has a status of its own.
        let other = std::io::Error::other(bridge::ClaimLogOfAnotherVerifier);
        assert_eq!(resume_exit_status(&other), Some(78));
        let stale = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "older bridge store format; use a fresh data directory",
        );
        assert_eq!(resume_exit_status(&stale), Some(65));
        let busy = std::io::Error::new(std::io::ErrorKind::WouldBlock, "busy");
        assert_eq!(resume_exit_status(&busy), None);
    }

    #[test]
    fn payout_funding_key_rejects_both_parities_of_the_da_key() {
        let da = SecretKey::from_slice(&[7; 32]).unwrap();
        let negated = da.negate();
        assert_ne!(da, negated);
        assert!(validate_payout_funding_key(da, da).is_err());
        assert!(validate_payout_funding_key(da, negated).is_err());
        assert!(validate_payout_funding_key(da, SecretKey::from_slice(&[8; 32]).unwrap()).is_ok());
    }

    #[test]
    fn service_secrets_are_not_read_when_disabled() {
        assert_eq!(secret_from_env("PATH", Some(false)), None);
        assert_eq!(secret_from_env("PATH", None), None);
        assert_eq!(
            secret_from_env("PATH", Some(true)),
            std::env::var("PATH").ok()
        );
    }

    /// Regression: `min_value = 400` clears P2WPKH's dust limit but not the
    /// payout's fee on top of it, so a 400-sat withdrawal would be recorded
    /// as paid and never paid. The node refuses to start with it.
    #[tokio::test]
    async fn a_bridge_minimum_no_payout_could_carry_is_refused_at_startup() {
        let start = |name: &str, bridge: &str| {
            let path = std::env::temp_dir().join(format!(
                "glass-bridge-minimum-{name}-{}.toml",
                std::process::id()
            ));
            std::fs::write(
                &path,
                format!(
                    "[publisher]\nenable = true\n[bridge]\nenable = true\n\
                     lightning = \"http://127.0.0.1:8160\"\n{bridge}\n"
                ),
            )
            .unwrap();
            async move {
                let result = run(NodeArgs {
                    command: None,
                    config: Some(path.clone()),
                    da: None,
                    da_publish: None,
                    uniqueness_window: None,
                    max_anchor_age: None,
                    secret: None,
                    marker: None,
                    scan_start_height: None,
                    sequencing: None,
                })
                .await;
                std::fs::remove_file(path).unwrap();
                result.unwrap_err().to_string()
            }
        };
        let needed = Payer::minimum_value_of(glass_core::claim::withdrawal::ScriptType::P2wpkh);
        assert_eq!(
            start("low", "min_value = 400").await,
            format!(
                "[bridge] min_value 400 is below the {needed} sats a p2wpkh payout needs (its 1 \
                 sat/vB fee plus the script's dust limit): raise min_value to at least {needed}, \
                 or drop p2wpkh from scripts"
            )
        );
        // The same minimum is enough once it covers every type paid: the
        // node gets past the policy to the next thing a bridge needs.
        assert!(
            start(
                "enough",
                &format!("min_value = {needed}\nscripts = [\"p2wpkh\"]")
            )
            .await
            .starts_with("[bridge] checks claims against this node's own ledger view")
        );
        // A type with a larger output needs more than the default pays for.
        assert!(
            start(
                "legacy",
                &format!("min_value = {needed}\nscripts = [\"p2wpkh\", \"p2pkh\"]")
            )
            .await
            .contains("a p2pkh payout needs")
        );
    }

    /// A wallet reads the Lightning payout service's URL from the bridge's
    /// status and withdraws only where both are named, so a bridge with no
    /// service to name does not start. `[lightning] addr` names a local one.
    #[tokio::test]
    async fn a_bridge_without_a_lightning_payout_service_is_refused_at_startup() {
        let start = |name: &str, config: &str| {
            let path = std::env::temp_dir().join(format!(
                "glass-bridge-lightning-{name}-{}.toml",
                std::process::id()
            ));
            std::fs::write(&path, format!("[publisher]\nenable = true\n{config}\n")).unwrap();
            async move {
                let result = run(NodeArgs {
                    command: None,
                    config: Some(path.clone()),
                    da: None,
                    da_publish: None,
                    uniqueness_window: None,
                    max_anchor_age: None,
                    secret: None,
                    marker: None,
                    scan_start_height: None,
                    sequencing: None,
                })
                .await;
                std::fs::remove_file(path).unwrap();
                result.unwrap_err().to_string()
            }
        };
        assert!(
            start("none", "[bridge]\nenable = true")
                .await
                .starts_with("[bridge] needs the Lightning payout service's URL")
        );
        let too_long = format!(
            "https://example.com/{}",
            "x".repeat(glass_core::service_url::MAX_SERVICE_URL_BYTES)
        );
        for (name, url) in [
            ("not-a-url", "127.0.0.1:8160"),
            ("fragment-only", "https://#payout"),
            ("no-host", "https:///lightning"),
            ("query", "https://example.com/lightning?fee=1"),
            ("fragment", "https://example.com/lightning#payout"),
            ("too-long", too_long.as_str()),
        ] {
            assert_eq!(
                start(
                    name,
                    &format!("[bridge]\nenable = true\nlightning = \"{url}\"")
                )
                .await,
                format!(
                    "[bridge] lightning must be an http or https base URL with a host, no \
                     query or fragment, and at most {} bytes",
                    glass_core::service_url::MAX_SERVICE_URL_BYTES
                ),
                "{name}"
            );
        }
        // Named either way, the node gets past it to the next thing a
        // bridge needs.
        for (name, config) in [
            (
                "named",
                "[bridge]\nenable = true\nlightning = \"https://example.com/lightning\"",
            ),
            (
                "local",
                "[bridge]\nenable = true\n[lightning]\naddr = \"127.0.0.1:8160\"",
            ),
        ] {
            assert!(
                start(name, config)
                    .await
                    .starts_with("[bridge] checks claims against this node's own ledger view"),
                "{name}"
            );
        }
    }

    /// `da = "bitcoin"` refuses, before it reaches the chain, what would
    /// publish nothing or put real bitcoin at risk: the annex, every public
    /// demo or test key, bridge payouts, and an RPC URL off the loopback
    /// interface. A config without any of them gets as far as asking its
    /// bitcoind which chain it follows.
    #[tokio::test]
    async fn mainnet_refuses_what_is_unsafe_there() {
        const BASE: &str = r#"
da = "bitcoin"
da_publish = "witness"
secret = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a"
sequencing = "validator"
[bitcoind]
url = "http://127.0.0.1:1"
[publisher]
enable = true
"#;
        // The validator's service key: a key file of a key no test key is,
        // read without building its bottom subtree, so its root there is
        // not the PRF's (it gets no further than the chain question).
        let dir = std::env::temp_dir().join(format!("glass-node-mainnet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key_file = dir.join("service.key");
        let parameter: Vec<u8> = (1..=18).collect();
        let bytes = [
            &b"GLXSKEY1\0"[..],
            &[0x5e; 32],
            &parameter,
            &0u64.to_le_bytes(),
            &65536u64.to_le_bytes(),
            &[7; 31],
        ]
        .concat();
        std::fs::write(&key_file, bytes).unwrap();
        let service_key = crate::validator::read_key_file(&key_file).unwrap();
        let validator_with =
            |key: &glass_core::xmss::SecretKey, file: &std::path::Path, leaves: &str| {
                format!(
                    "[validator]\nenable = true\nservice_key = \"{}\"\nservice_key_file = \"{}\"\n\
                 service_leaves = {leaves}\ndata_dir = \"{}\"\n",
                    hex::encode(key.public_key().to_bytes()),
                    file.display(),
                    file.with_extension("leaves").display(),
                )
            };
        let ok = format!(
            "{BASE}{}",
            validator_with(&service_key, &key_file, "[0, 65536]")
        );
        // A public test service key, signing (this test build reads its key
        // file) or pinned by a node that does not sign.
        let test_key = glass_core::xmss::SecretKey::sparse_for_testing(5, 0..4).unwrap();
        let test_key_file = dir.join("test-service.key");
        crate::validator::write_key_file(&test_key_file, &test_key).unwrap();
        let test_service_key = format!(
            "{BASE}{}",
            validator_with(&test_key, &test_key_file, "[0, 4]")
        );
        let pinned_test_service_key = format!(
            "{}[validator]\nservice_key = \"{}\"\n[vrpc]\nenable = true\n",
            BASE.replace("[publisher]\nenable = true\n", ""),
            hex::encode(test_key.public_key().to_bytes()),
        );
        let run_with = |config: String, name: &str| {
            let path = std::env::temp_dir().join(format!(
                "glass-node-mainnet-{name}-{}.toml",
                std::process::id()
            ));
            std::fs::write(&path, config).unwrap();
            let args = NodeArgs {
                command: None,
                config: Some(path.clone()),
                da: None,
                da_publish: None,
                uniqueness_window: None,
                max_anchor_age: None,
                secret: None,
                marker: None,
                scan_start_height: None,
                sequencing: None,
            };
            async move {
                let refused = run(args).await.unwrap_err().to_string();
                std::fs::remove_file(&path).unwrap();
                refused
            }
        };
        let test_key = "1234567890abcdef".repeat(4);
        // A key's negation: the same x-only key, the same funding address.
        let negated = |hex: &str| {
            let key = SecretKey::from_str(hex).unwrap();
            assert_eq!(
                key.x_only_public_key(secp256k1::SECP256K1).0,
                key.negate().x_only_public_key(secp256k1::SECP256K1).0
            );
            hex::encode(key.negate().secret_bytes())
        };
        let demo = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let demo_publisher = hex::encode(PublisherKey::new(demo).public().to_bytes());
        // Under L1 sequencing, with no validator.
        let l1 = BASE.replace("sequencing = \"validator\"\n", "");
        for (name, config, refusal) in [
            (
                "annex",
                ok.replace("da_publish = \"witness\"\n", ""),
                "da_publish is \"annex\"",
            ),
            (
                "test-da-key",
                ok.replace(&"5a".repeat(32), &test_key),
                "the DA funding key is a public demo or test key",
            ),
            (
                "negated-test-da-key",
                ok.replace(&"5a".repeat(32), &negated(&test_key)),
                "the DA funding key is a public demo or test key",
            ),
            (
                "demo-publisher-key",
                l1.clone(),
                "[publisher] secret is unset or a public demo or test key",
            ),
            (
                "demo-publisher-pubkey",
                format!(
                    "{}[vrpc]\nenable = true\n",
                    l1.replace(
                        "[publisher]\nenable = true\n",
                        &format!("[publisher]\npubkey = \"{demo_publisher}\"\n"),
                    )
                ),
                "[publisher] pubkey is a public demo or test key",
            ),
            (
                "bridge-payouts",
                format!(
                    "{ok}[vrpc]\nenable = true\n[bridge]\nenable = true\nlightning = \
                     \"http://127.0.0.1:8160\"\nsecret = \"{}\"\npayout_secret = \"{}\"\n",
                    "5c".repeat(32),
                    "5d".repeat(32)
                ),
                "[bridge] payout_secret would pay real bitcoin",
            ),
            (
                "demo-bridge-key",
                format!(
                    "{ok}[vrpc]\nenable = true\n[bridge]\nenable = true\nlightning = \
                     \"http://127.0.0.1:8160\"\n"
                ),
                "[bridge] secret is unset or a public demo or test key",
            ),
            (
                "remote-rpc",
                ok.replace("127.0.0.1:1", "10.1.2.3:8332"),
                "[bitcoind] url is not on the loopback interface",
            ),
            (
                "test-service-key",
                test_service_key,
                "[validator] service_key is a public test service key",
            ),
            (
                "pinned-test-service-key",
                pinned_test_service_key,
                "[validator] service_key is a public test service key",
            ),
        ] {
            let refused = run_with(config, name).await;
            assert!(
                refused.starts_with("refusing to run on Bitcoin mainnet")
                    && refused.contains(refusal),
                "{name}: {refused}"
            );
        }
        let reached = run_with(ok, "ok").await;
        assert!(
            reached.starts_with("asking bitcoind which chain it follows"),
            "{reached}"
        );

        // The deployed config, with its DA key and the test service key in
        // place of the host's and an unreachable bitcoind, passes every
        // refusal and the fee settings' checks, and stops at the chain
        // question.
        let node = dir.join("node");
        // The node reads its MORPS key file at start and decodes it only for
        // the bridge, which the deployed config leaves off.
        let morps_keys = dir.join("morps-keys.bin");
        std::fs::write(&morps_keys, b"").unwrap();
        let rendered = include_str!("../../../deploy/glass_coins_mainnet.toml")
            .replace(
                "/etc/glasscoins/morps-keys.bin",
                morps_keys.to_str().unwrap(),
            )
            .replace(
                "da = \"bitcoin\"\n",
                &format!("da = \"bitcoin\"\nsecret = \"{}\"\n", "5a".repeat(32)),
            )
            .replace(
                "/var/lib/glasscoins/mainnet-validator-key/validator.key",
                key_file.to_str().unwrap(),
            )
            .replace(
                "/var/lib/glasscoins/validator-mainnet",
                key_file.with_extension("leaves").to_str().unwrap(),
            )
            // The test key file's one subtree, not the deployed range.
            .replace(
                "service_leaves = [0, 5242880]",
                "service_leaves = [0, 65536]",
            )
            .replace("FAUCET_ADDRESS", &"ab".repeat(32))
            .replace("DEPLOY_HOST", "wallet.example")
            .replace("127.0.0.1:8332", "127.0.0.1:1")
            .replace(
                "cookie = \"/var/lib/bitcoind/.cookie\"",
                "user = \"u\"\npassword = \"p\"",
            )
            .replace("/var/lib/glasscoins/node-mainnet", node.to_str().unwrap());
        // Its service key placeholder, left in place, is no key.
        let placeholder = run_with(rendered.clone(), "placeholder").await;
        assert!(
            placeholder.starts_with("parsing [validator] service_key"),
            "{placeholder}"
        );
        let deployed = rendered.replace(
            "service_key = \"L2_VALIDATOR_SERVICE_KEY\"",
            &format!(
                "service_key = \"{}\"",
                hex::encode(service_key.public_key().to_bytes())
            ),
        );
        // Give the candidate the same one-use permit as an authorized
        // first install. It must reach the chain check without any reset.
        std::fs::create_dir_all(&node).unwrap();
        let candidate: Config = toml::from_str(&deployed).unwrap();
        std::fs::write(node.join("first-start"), candidate.nonce.unwrap()).unwrap();
        let reached = run_with(deployed, "deployed").await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            reached.starts_with("asking bitcoind which chain it follows"),
            "{reached}"
        );
    }

    /// Every public test service key is recognised by its parameter: the
    /// sparse test keys the tests sign with (`test_service_key(n)` is one
    /// over another range, with the same parameter), the spec's vector keys and the
    /// repeated-byte pins of the configs and deploy tests; a key whose
    /// parameter is not one byte repeated is not.
    #[test]
    fn public_test_service_keys_are_recognised() {
        for byte in [1, 2, 3, 4, 5, 6, 7, 9, 0x60, 0x62, 0x63, 0x79] {
            let key = glass_core::xmss::SecretKey::sparse_for_testing(byte, 0..4)
                .unwrap()
                .public_key();
            assert!(key.is_public_test_key(), "{byte}");
        }
        for byte in [
            "02", "11", "a1", "aa", "ab", "b0", "b1", "c3", "d0", "d3", "dd",
        ] {
            let key = parse_service_key(&byte.repeat(49)).unwrap();
            assert!(key.is_public_test_key(), "{byte}");
        }
        let parameter: String = (1..=18u8).map(|byte| format!("{byte:02x}")).collect();
        let generated = parse_service_key(&format!("{}{parameter}", "07".repeat(31))).unwrap();
        assert!(!generated.is_public_test_key());
    }

    /// The fee settings default to 1 sat/vB up to 10, estimated for six
    /// blocks; a floor below 1 sat/vB, a cap below the floor and a target
    /// bitcoind does not estimate are refused.
    #[test]
    fn publisher_fee_settings() {
        use crate::da::fees::{FeePolicy, FeeRate};
        let fees = |config: &str| {
            let file: Config = toml::from_str(&format!("[publisher]\n{config}")).unwrap();
            publisher_fees(&file.publisher).map_err(|e| e.to_string())
        };
        let rate = FeeRate::from_sat_per_kvb;
        assert_eq!(
            fees(""),
            Ok(FeePolicy {
                floor: rate(1_000),
                cap: rate(10_000),
                target_blocks: 6,
                bump_after: 0,
            })
        );
        assert_eq!(
            fees("fee_floor = 2.5\nfee_cap = 50\nfee_target_blocks = 3\nfee_bump_blocks = 3\n"),
            Ok(FeePolicy {
                floor: rate(2_500),
                cap: rate(50_000),
                target_blocks: 3,
                bump_after: 3,
            })
        );
        assert_eq!(fees("fee_floor = 20\n").unwrap().cap, rate(20_000));
        for (bad, refusal) in [
            ("fee_floor = 0.5", "fee_floor must be at least 1 sat/vB"),
            ("fee_floor = -1", "fee_floor must be a positive rate"),
            ("fee_cap = 0.5", "fee_cap must be at least fee_floor"),
            (
                "fee_floor = 5\nfee_cap = 4",
                "fee_cap must be at least fee_floor",
            ),
            ("fee_target_blocks = 0", "between 1 and 1008"),
            ("fee_target_blocks = 1009", "between 1 and 1008"),
        ] {
            let refused = fees(bad).unwrap_err();
            assert!(refused.contains(refusal), "{bad}: {refused}");
        }
    }

    #[tokio::test]
    async fn a_payout_key_without_storage_is_refused_before_backend_startup() {
        let path = std::env::temp_dir().join(format!(
            "glass-payout-no-storage-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            format!(
                r#"
da = "regtest"
[bitcoind]
url = "http://127.0.0.1:1"
[publisher]
enable = true
[bridge]
enable = true
lightning = "http://127.0.0.1:8160"
payout_secret = "{}"
"#,
                "07".repeat(32)
            ),
        )
        .unwrap();
        let error = run(NodeArgs {
            command: None,
            config: Some(path.clone()),
            da: None,
            da_publish: None,
            uniqueness_window: None,
            max_anchor_age: None,
            secret: None,
            marker: None,
            scan_start_height: None,
            sequencing: None,
        })
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "[bridge] payout_secret requires a persistent data_dir"
        );
        std::fs::remove_file(path).unwrap();
    }

    /// A node refuses a DA marker its wallets would, on the in-memory DA
    /// too, which reads no transaction for it: the marker is in the network
    /// identity either way.
    #[tokio::test]
    async fn a_marker_no_wallet_would_take_is_refused_on_every_da() {
        for (name, da, marker) in [
            ("memory-odd", "memory", "5c0".to_string()),
            ("memory-long", "memory", "5c".repeat(33)),
            ("regtest-odd", "regtest", "5c0".to_string()),
        ] {
            let path = std::env::temp_dir().join(format!(
                "glass-node-marker-{name}-{}.toml",
                std::process::id()
            ));
            std::fs::write(
                &path,
                format!("da = \"{da}\"\nmarker = \"{marker}\"\n[publisher]\nenable = true\n"),
            )
            .unwrap();
            let refused = run(NodeArgs {
                command: None,
                config: Some(path.clone()),
                da: None,
                da_publish: None,
                uniqueness_window: None,
                max_anchor_age: None,
                secret: None,
                marker: None,
                scan_start_height: None,
                sequencing: None,
            })
            .await
            .unwrap_err()
            .to_string();
            std::fs::remove_file(path).unwrap();
            assert!(
                refused.starts_with("marker must be the network's DA txid marker"),
                "{name}: {refused}"
            );
        }
    }

    /// Under validator sequencing the validator orders what the publisher
    /// admits, so a node that publishes must run it; and a node that does
    /// not run it must name it, to check carried blocks against.
    #[tokio::test]
    async fn validator_sequencing_needs_the_validator_named_or_running() {
        let run_with = |config: &str, name: &str| {
            let path =
                std::env::temp_dir().join(format!("glass-node-{name}-{}.toml", std::process::id()));
            std::fs::write(&path, config).unwrap();
            let args = NodeArgs {
                command: None,
                config: Some(path.clone()),
                da: None,
                da_publish: None,
                uniqueness_window: None,
                max_anchor_age: None,
                secret: None,
                marker: None,
                scan_start_height: None,
                sequencing: None,
            };
            async move {
                let refused = run(args).await.unwrap_err().to_string();
                std::fs::remove_file(&path).unwrap();
                refused
            }
        };
        let no_service_key = run_with(
            "sequencing = \"validator\"\n[publisher]\nenable = true\n[validator]\nenable = true\n",
            "no-service-key",
        )
        .await;
        assert!(
            no_service_key.contains("service_key is required"),
            "{no_service_key}"
        );
        let no_key_file = run_with(
            "[publisher]\nenable = true\n[validator]\nenable = true\n",
            "no-key-file",
        )
        .await;
        assert!(
            no_key_file.contains("service_key_file is required"),
            "{no_key_file}"
        );
        let zero_time = run_with(
            "[publisher]\nenable = true\n[validator]\nblock_time_ms = 0\n",
            "zero-block-time",
        )
        .await;
        assert!(
            zero_time.contains("block_time_ms must be positive"),
            "{zero_time}"
        );
        // A zero flush interval would spin the publish loop.
        let zero_interval = run_with(
            "[publisher]\nenable = true\ninterval = 0\n",
            "zero-interval",
        )
        .await;
        assert!(
            zero_interval.contains("[publisher] interval must be positive"),
            "{zero_interval}"
        );
        let publisher_alone = run_with(
            "sequencing = \"validator\"\n[publisher]\nenable = true\n",
            "publisher-alone",
        )
        .await;
        assert!(
            publisher_alone.contains("must also run the validator"),
            "{publisher_alone}"
        );
        let unnamed = run_with(
            "sequencing = \"validator\"\n[publisher]\npubkey = \"466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27\"\n[vrpc]\nenable = true\n",
            "vrpc-unnamed",
        )
        .await;
        assert!(
            unnamed.contains("[validator] service_key is required"),
            "{unnamed}"
        );
        // A relay with no pinned key would hand wallets whatever key its
        // upstream signs with: refused under either sequencing mode.
        let unpinned_relay = run_with(
            "[vrpc]\nenable = true\n[validator]\nurl = \"http://127.0.0.1:8120\"\n",
            "unpinned-relay",
        )
        .await;
        assert!(
            unpinned_relay.contains("[validator] service_key is required with [validator] url"),
            "{unpinned_relay}"
        );
        let unknown = run_with(
            "sequencing = \"l2\"\n[publisher]\nenable = true\n",
            "unknown-mode",
        )
        .await;
        assert!(unknown.contains("sequencing must be"), "{unknown}");
    }

    /// The publisher identity each mode resolves. Under L1 sequencing it is
    /// the `[publisher]` key, which signs. Under validator sequencing there
    /// is none: the validator's service key is the publisher, and
    /// `[publisher]`'s keys are not read.
    #[test]
    fn the_publisher_identity_is_the_validator_under_validator_sequencing() {
        let other = PublisherKey::new(SecretKey::from_slice(&[0x22; 32]).unwrap()).public();
        let pinned = PublisherKey::new(SecretKey::from_slice(&[0x11; 32]).unwrap()).public();
        let config = |section: &str| -> Config { toml::from_str(section).unwrap() };
        let hex = |key: &PublicKey| hex::encode(key.to_bytes());

        for section in [
            "[publisher]\nenable = true\n".to_string(),
            format!("[publisher]\nenable = true\npubkey = \"{}\"\n", hex(&other)),
            // Not a key at all: a secret that is never read is never parsed.
            "[publisher]\nenable = true\nsecret = \"not a key\"\n".to_string(),
            "[vrpc]\nenable = true\n".to_string(),
        ] {
            let resolved = resolve_publisher(&config(&section), Sequencing::Validator)
                .unwrap_or_else(|e| panic!("{section}: {e}"));
            assert!(resolved.is_none(), "{section}");
        }

        // Under L1 sequencing the publisher has a key of its own.
        let (identity, signer) =
            resolve_publisher(&config("[publisher]\nenable = true\n"), Sequencing::L1)
                .unwrap()
                .unwrap();
        assert_eq!(identity, other, "the demo key when no secret is set");
        assert_eq!(signer.public(), other);
        let (identity, _) = resolve_publisher(
            &config(&format!("[publisher]\npubkey = \"{}\"\n", hex(&pinned))),
            Sequencing::L1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(identity, pinned);
        assert!(resolve_publisher(&config("[vrpc]\nenable = true\n"), Sequencing::L1).is_err());
    }

    /// Startup opens the validator from its key file, and refuses a file
    /// holding another key than `[validator] service_key`, or another range
    /// than `[validator] service_leaves`.
    #[test]
    fn startup_refuses_a_key_file_for_another_key_or_range() {
        // A small sparse key: reading a key file builds its listed leaves.
        let test_service_key =
            |byte| glass_core::xmss::SecretKey::sparse_for_testing(byte, 0..4).unwrap();
        let dir = std::env::temp_dir().join(format!("glass-key-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("service.key");
        crate::validator::write_key_file(&file, &test_service_key(5)).unwrap();
        let section = |key: u8, leaves: [u64; 2]| -> crate::config::ValidatorSection {
            toml::from_str(&format!(
                "service_key = \"{}\"\nservice_key_file = \"{}\"\nservice_leaves = {leaves:?}\n\
                 data_dir = \"{}\"\n",
                hex::encode(test_service_key(key).public_key().to_bytes()),
                file.display(),
                dir.join("leaves").display(),
            ))
            .unwrap()
        };
        let whole = [0, 4];
        let key = open_validator_key(&section(5, whole)).unwrap();
        assert_eq!(key.service_key(), test_service_key(5).public_key());
        drop(key);
        let other = open_validator_key(&section(6, whole))
            .err()
            .unwrap()
            .to_string();
        assert!(other.contains("another key"), "{other}");
        let range = open_validator_key(&section(5, [0, 8]))
            .err()
            .unwrap()
            .to_string();
        assert!(range.contains("service_leaves"), "{range}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn flush_round_resumes_an_interrupted_l1_flush_and_drains_the_queue() {
        use crate::publisher::{Publisher, PublisherConfig};
        let da = MemoryDa::default();
        let mut publisher = Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 1,
                max_queue: 8,
                uniqueness_window: 8,
                max_anchor_age: 8,
            },
            test_publisher(),
        );
        for i in 1..=4 {
            publisher.submit(sigil(i)).unwrap();
        }
        let (bid, first) = publisher.next_bundle().unwrap();
        let generation = publisher.generation(bid);
        publisher.broadcast(bid, da.publish(&first, generation).await.unwrap());
        // The second payload is durable, but the broadcast failed.
        let (_, second) = publisher.next_bundle().unwrap();
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        flush_round(&publisher, &da).await.unwrap();
        assert_eq!(da.payloads(1).unwrap(), [second]);
        assert_eq!(da.tip_height().await.unwrap(), Some(3));
        let pending = publisher.lock().await.in_flight_bundles();
        for (i, bundle) in pending.iter().enumerate() {
            assert_eq!(bundle.handles[0].height, i as u32);
            assert_eq!(bundle.nullifiers(), [sigil(i as u128 + 1).nullifier()]);
        }
        assert_eq!(pending.len(), 4);
        flush_round(&publisher, &da).await.unwrap();
        assert_eq!(da.tip_height().await.unwrap(), Some(3));
    }

    /// A DA backend that refuses payloads longer than `cap` bytes.
    #[derive(Clone)]
    struct CappedDa {
        inner: MemoryDa,
        cap: Arc<std::sync::atomic::AtomicUsize>,
        /// Whether `known` fails, as a backend that cannot be reached.
        deaf: Arc<std::sync::atomic::AtomicBool>,
        /// Every scope a fee pass was given, in order.
        scopes: Arc<std::sync::Mutex<Vec<crate::da::FeeScope>>>,
    }
    struct CappedScanner(crate::da::memory::MemoryScanner);
    impl crate::da::NullifierScanner for CappedScanner {
        type Error = &'static str;
        type Block = crate::da::memory::MemoryBlock;
        async fn next_block(&mut self) -> Result<Self::Block, Self::Error> {
            Ok(self.0.next_block().await.unwrap())
        }
        async fn try_next_block(&mut self) -> Result<Option<Self::Block>, Self::Error> {
            Ok(self.0.try_next_block().await.unwrap())
        }
    }
    impl NullifierDa for CappedDa {
        type Error = &'static str;
        type Handle = crate::da::memory::MemoryHandle;
        type Scanner = CappedScanner;
        const MAY_LAG: bool = false;
        async fn publish(
            &self,
            bytes: &[u8],
            generation: u64,
        ) -> Result<Self::Handle, Self::Error> {
            if bytes.len() > self.cap.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("payload too large");
            }
            Ok(self.inner.publish(bytes, generation).await.unwrap())
        }
        async fn known(&self, handle: &Self::Handle, data: &[u8]) -> Result<bool, Self::Error> {
            if self.deaf.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("status unavailable");
            }
            Ok(self.inner.known(handle, data).await.unwrap())
        }
        async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
            Ok(self.inner.tip_height().await.unwrap())
        }
        async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
            Ok(self.inner.block_hash(height).await.unwrap())
        }
        fn scanner(&self, from: u32) -> Self::Scanner {
            CappedScanner(self.inner.scanner(from))
        }
        async fn bump_fees(&self, scope: &crate::da::FeeScope) {
            self.scopes.lock().unwrap().push(scope.clone());
        }
    }

    /// A fee pass may spend only on bundles the round found live: with more
    /// expired bundles in flight than a round looks at, the one past the
    /// page is in neither list, so it gets no new fee either. A live bundle
    /// is named with the generation it is published for. Both flush paths
    /// behave the same.
    #[tokio::test]
    async fn a_fee_pass_spends_only_on_bundles_found_live() {
        use crate::publisher::{Publisher, PublisherConfig};
        const BUNDLES: u32 = 33;
        for through_node_loop in [true, false] {
            let da = CappedDa {
                inner: MemoryDa::default(),
                cap: Arc::new(usize::MAX.into()),
                deaf: Arc::new(false.into()),
                scopes: Arc::default(),
            };
            let mut publisher = Publisher::new(
                da.clone(),
                PublisherConfig {
                    max_bundle_size: 1,
                    max_queue: 64,
                    uniqueness_window: 64,
                    max_anchor_age: 40,
                },
                test_publisher(),
            );
            for i in 1..=u128::from(BUNDLES) {
                publisher.submit(sigil(i)).unwrap();
            }
            assert_eq!(publisher.flush().await.unwrap().len(), BUNDLES as usize);
            let sent: Vec<Vec<u8>> = (0..BUNDLES)
                .flat_map(|height| da.inner.payloads(height).unwrap())
                .collect();
            assert_eq!(sent.len(), BUNDLES as usize);
            let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
            let flush = async |publisher: &SharedPublisher<CappedDa, Pruned>| {
                if through_node_loop {
                    flush_round(publisher, &da).await
                } else {
                    publisher.lock().await.flush().await.map(|_| ())
                }
            };

            // Live: those the round looks at are named, each with its
            // generation; the one past the page is not.
            flush(&publisher).await.unwrap();
            let scope = da.scopes.lock().unwrap().pop().unwrap();
            assert!(scope.dead.is_empty());
            assert!(scope.live.len() < sent.len(), "one is past the page");
            let held = publisher.lock().await;
            for (bytes, generation) in &scope.live {
                assert!(sent.contains(bytes));
                let bid = glass_core::hash::hash(glass_core::hash::Untagged, &[bytes]);
                assert_eq!(*generation, held.generation(bid));
            }
            drop(held);

            // Expired: none is live, and the one past the page is not
            // named dead either, nor spent on.
            {
                let mut held = publisher.lock().await;
                for height in 1..=41 {
                    let root = held.validator().lock().unwrap().tip();
                    let filler = sigil_anchored(1_000 + height, root);
                    held.ingest_block(height as u32, [bundle(&[filler])]);
                }
                assert_eq!(held.in_flight_bundles().len(), BUNDLES as usize);
                assert!(sent.iter().all(|bytes| held.is_dead_payload(bytes)));
            }
            flush(&publisher).await.unwrap();
            let scope = da.scopes.lock().unwrap().pop().unwrap();
            assert!(scope.live.is_empty(), "{} live", scope.live.len());
            assert!(scope.dead.len() < sent.len(), "one is past the page");
            assert!(scope.dead.iter().all(|bytes| sent.contains(bytes)));
        }
    }

    /// A bundle whose sigils have all expired is still retried, but a DA
    /// backend refusing it does not stop the bundles behind it, which carry
    /// its sigils' replacements. A refused bundle with a live sigil does
    /// stop the round. Both flush paths behave the same.
    #[tokio::test]
    async fn a_refused_retry_of_an_expired_bundle_does_not_hold_back_fresh_bundles() {
        use crate::publisher::{Publisher, PublisherConfig};
        use std::sync::atomic::Ordering;
        for through_node_loop in [true, false] {
            let da = CappedDa {
                inner: MemoryDa::default(),
                cap: Arc::new(usize::MAX.into()),
                deaf: Arc::new(false.into()),
                scopes: Arc::default(),
            };
            let mut publisher = Publisher::new(
                da.clone(),
                PublisherConfig {
                    max_bundle_size: 8,
                    max_queue: 8,
                    uniqueness_window: 8,
                    max_anchor_age: 4,
                },
                test_publisher(),
            );
            // Signed and logged, never broadcast: two sigils, so the larger.
            publisher.submit(sigil(1)).unwrap();
            publisher.submit(sigil(2)).unwrap();
            let (expired, expired_bytes) = publisher.next_bundle().unwrap();
            for height in 1..=4 {
                let root = publisher.validator().lock().unwrap().tip();
                let filler = sigil_anchored(1_000 + height, root);
                publisher.ingest_block(height as u32, [bundle(&[filler])]);
            }
            assert!(publisher.is_dead_payload(&expired_bytes));
            let root = publisher.validator().lock().unwrap().tip();
            let replacement = sigil_anchored(1, root);
            publisher.submit(replacement).unwrap();
            da.cap.store(expired_bytes.len() - 1, Ordering::SeqCst);

            let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
            let flush = async |publisher: &SharedPublisher<CappedDa, Pruned>| {
                if through_node_loop {
                    flush_round(publisher, &da).await
                } else {
                    publisher.lock().await.flush().await.map(|_| ())
                }
            };
            flush(&publisher).await.unwrap();
            let sent = da.inner.payloads(0).unwrap();
            assert_eq!(sent.len(), 1);
            assert_ne!(sent[0], expired_bytes, "the replacement's bundle");
            assert!(da.inner.payloads(1).is_none());
            // The expired bundle is kept, byte for byte, for the next round.
            flush(&publisher).await.unwrap();
            assert!(da.inner.payloads(1).is_none());
            assert_eq!(publisher.lock().await.in_flight_bundles().len(), 2);
            da.cap.store(usize::MAX, Ordering::SeqCst);
            flush(&publisher).await.unwrap();
            assert_eq!(
                da.inner.payloads(1).unwrap(),
                std::slice::from_ref(&expired_bytes)
            );

            // It lands, with its sigils refused, and is then disconnected:
            // watched again, though no longer in flight, and still expired.
            // Neither a status check that fails nor a refused rebroadcast
            // holds back the next sigil's bundle.
            let mut held = publisher.lock().await;
            let landed = da.inner.payloads(0).unwrap();
            assert_eq!(held.ingest_block(5, landed).accepted, 1);
            assert_eq!(held.ingest_block(6, [expired_bytes.clone()]).accepted, 0);
            assert!(held.in_flight_bundles().is_empty());
            held.reorganised(5);
            assert!(held.watched().iter().any(|(bid, ..)| *bid == expired));
            let root = held.validator().lock().unwrap().tip();
            let next = sigil_anchored(6, root);
            held.submit(next).unwrap();
            drop(held);
            da.deaf.store(true, Ordering::SeqCst);
            flush(&publisher).await.unwrap();
            assert_eq!(da.inner.payloads(2).unwrap().len(), 1, "the next bundle");
            da.deaf.store(false, Ordering::SeqCst);
            // The DA chain loses the expired bundle's block and the next.
            da.inner.reorg(0);
            da.cap.store(expired_bytes.len() - 1, Ordering::SeqCst);
            let root = publisher.lock().await.validator().lock().unwrap().tip();
            publisher
                .lock()
                .await
                .submit(sigil_anchored(7, root))
                .unwrap();
            flush(&publisher).await.unwrap();
            assert_eq!(publisher.lock().await.pending(), 0);
            // The lost live bundle went out again and the new one after it;
            // the expired one, refused, did not.
            assert_eq!(da.inner.tip_height().await.unwrap(), Some(2));
            for height in 1..=2 {
                assert_ne!(
                    da.inner.payloads(height).unwrap(),
                    std::slice::from_ref(&expired_bytes)
                );
            }
            da.cap.store(usize::MAX, Ordering::SeqCst);
            da.deaf.store(false, Ordering::SeqCst);

            // A refused bundle that holds a live sigil ends the round.
            let mut held = publisher.lock().await;
            let root = held.validator().lock().unwrap().tip();
            held.submit(sigil_anchored(3, root)).unwrap();
            held.submit(sigil_anchored(4, root)).unwrap();
            held.next_bundle().unwrap();
            held.submit(sigil_anchored(5, root)).unwrap();
            drop(held);
            let tip = da.inner.tip_height().await.unwrap();
            da.cap.store(0, Ordering::SeqCst);
            assert_eq!(flush(&publisher).await, Err("payload too large"));
            assert_eq!(da.inner.tip_height().await.unwrap(), tip);
            // So does a status check that fails while a live bundle waits.
            da.cap.store(usize::MAX, Ordering::SeqCst);
            da.deaf.store(true, Ordering::SeqCst);
            assert_eq!(flush(&publisher).await, Err("status unavailable"));
        }
    }

    /// A bundle the ledger accepted a sigil of keeps its place when a DA
    /// reorganisation disconnects it, however old its anchors: a node
    /// rebuilding the ledger needs it back ahead of the bundles that build
    /// on it, so a refused repost ends the round and nothing overtakes it.
    #[tokio::test]
    async fn a_refused_retry_of_an_orphaned_bundle_the_ledger_accepted_ends_the_round() {
        use crate::publisher::{Publisher, PublisherConfig};
        use std::sync::atomic::Ordering;
        let da = CappedDa {
            inner: MemoryDa::default(),
            cap: Arc::new(usize::MAX.into()),
            deaf: Arc::new(false.into()),
            scopes: Arc::default(),
        };
        da.inner.mine(vec![]);
        let mut publisher = Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 8,
                max_queue: 8,
                uniqueness_window: 32,
                max_anchor_age: 4,
            },
            test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        let (accepted, bytes) = publisher.next_bundle().unwrap();
        let generation = publisher.generation(accepted);
        publisher.broadcast(accepted, da.publish(&bytes, generation).await.unwrap());
        assert_eq!(publisher.ingest_block(1, [bytes.clone()]).accepted, 1);
        for height in 2..=5 {
            let root = publisher.validator().lock().unwrap().tip();
            let filler = sigil_anchored(1_000 + height, root);
            publisher.ingest_block(height as u32, [bundle(&[filler])]);
        }
        // Its block is orphaned, and the backend will not take it back.
        publisher.reorganised(0);
        da.inner.reorg(0);
        da.cap.store(bytes.len() - 1, Ordering::SeqCst);
        assert!(!publisher.is_dead_payload(&bytes));
        let root = publisher.validator().lock().unwrap().tip();
        publisher.submit(sigil_anchored(2, root)).unwrap();
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        assert_eq!(flush_round(&publisher, &da).await, Err("payload too large"));
        assert_eq!(
            publisher.lock().await.flush().await.map(|_| ()),
            Err("payload too large")
        );
        assert_eq!(da.inner.tip_height().await.unwrap(), Some(0));
        assert_eq!(publisher.lock().await.pending(), 1);
    }

    /// Under validator sequencing, a block is in the validator's ledger and
    /// signable the moment it is sequenced, before any DA block; a node that
    /// only scans rebuilds the same root once the batch lands.
    #[tokio::test]
    async fn a_scanning_node_replays_the_validator_s_batches() {
        use crate::publisher::{Publisher, PublisherConfig};
        use glass_core::testing::test_validator;
        let consensus = Consensus::new(100, 200).with_sequencing(Sequencing::Validator);
        let validator = std::sync::Arc::new(test_validator());
        let da = MemoryDa::default();
        let follower = scanning_node_under(&da, consensus, Some(validator.service_key())).await;

        let ledger =
            glass_core::ledger::share(Ledger::<glass_core::ledger::Pruned>::new(LedgerConfig {
                consensus,
                publisher: Some(test_publisher().public()),
                validator: Some(validator.service_key()),
                ..LedgerConfig::new(200)
            }));
        let mut publisher = Publisher::with_ledger(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 8,
                uniqueness_window: 200,
                max_anchor_age: 100,
                max_queue: MAX_QUEUE_SIGILS,
            },
            None,
            ledger.clone(),
        )
        .sequencing_with(std::sync::Arc::clone(&validator));
        let receipt = publisher.submit(sigil(1)).unwrap();
        let anchor = ledger.lock().unwrap().ledger_ref_at(sigil(1).anchor);
        assert!(
            glass_core::claim::sigil::ReceiptKey::Validator(validator.service_key()).verify(
                &sigil(1),
                &anchor.unwrap(),
                &receipt
            )
        );
        publisher.submit(sigil(2)).unwrap();
        let block = publisher.sequence().expect("a block");
        assert_eq!(block.sigils.len(), 2);
        let signed = ledger.lock().unwrap().root();
        assert_eq!(block.root, signed);
        assert!(validator.attest(&ledger.lock().unwrap(), &signed).is_ok());
        let before = da.tip_height().await.unwrap();
        assert_eq!(before, None, "nothing posted yet");

        publisher.submit(sigil(3)).unwrap();
        publisher.sequence().expect("a second block");
        let sent = publisher.flush().await.unwrap();
        assert_eq!(sent.len(), 1, "one batch holds both blocks");
        assert_eq!(
            publisher.flush().await.unwrap().len(),
            0,
            "all blocks already posted"
        );
        let height = da.tip_height().await.unwrap().expect("the batch's block");
        scanned(&follower, &da, height).await;
        assert_eq!(root(&follower), ledger.lock().unwrap().root());
    }

    /// Deferred DA payloads are replayed after their predecessor lands, so
    /// an invalid first copy cannot hide the genuine block or its L1 source.
    #[tokio::test]
    async fn scanning_replays_future_alternatives_and_indexes_the_genuine_source() {
        use glass_core::ledger::batch::Batch;
        use glass_core::testing::test_validator;
        let da = MemoryDa::default();
        let validator = std::sync::Arc::new(test_validator());
        let consensus = Consensus::new(100, 200).with_sequencing(Sequencing::Validator);
        let follower = scanning_node_under(&da, consensus, Some(validator.service_key())).await;
        let mut source = Ledger::<glass_core::ledger::Archival>::new(LedgerConfig {
            consensus,
            validator: Some(validator.service_key()),
            ..LedgerConfig::new(200)
        });
        let first = source
            .sequence_block(&[sigil(1)], &validator)
            .unwrap()
            .unwrap();
        let second = source
            .sequence_block(&[sigil(2)], &validator)
            .unwrap()
            .unwrap();
        // A validly bundled body the validator signed under the second
        // block's root, which it does not produce.
        let bad = glass_core::testing::rebodied(&second, vec![sigil(99)]);
        da.mine(vec![Batch::encode_blocks(&[bad], &source)]);
        da.mine(vec![Batch::encode_blocks(
            std::slice::from_ref(&second),
            &source,
        )]);
        da.mine(vec![Batch::encode_blocks(&[first], &source)]);
        for _ in 0..200 {
            if let Some(landed) = follower.index.publications_at(&second.root)
                && landed.height == 1
                && root(&follower) == second.root
                && follower
                    .committer
                    .cursor()
                    .await
                    .is_some_and(|cursor| cursor.height == 2)
            {
                assert_eq!(landed.txids, vec!["1"]);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the genuine deferred block and its DA location were not recovered");
    }

    /// A setting the node's configuration never reads is named at startup:
    /// the block time without validator sequencing, and the vRPC's retention
    /// on a ledger the archive makes unbounded.
    #[test]
    fn settings_the_configuration_ignores_are_reported() {
        let ignored = |config: &str, sequencing| {
            ignored_settings(&toml::from_str(config).unwrap(), sequencing, "regtest")
        };
        let both = "[vrpc]\nenable = true\nretention = 400\n[archive]\nenable = true\n\
                    [validator]\nenable = true\nblock_time_ms = 500\n";
        let reported = ignored(both, Sequencing::L1);
        assert_eq!(reported.len(), 2, "{reported:?}");
        assert!(reported[0].contains("[validator] block_time_ms = 500"));
        assert!(reported[1].contains("[vrpc] retention = 400"));

        // Under validator sequencing the block time is the sequencing loop's.
        let reported = ignored(both, Sequencing::Validator);
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert!(reported[0].contains("[vrpc] retention"));

        // The validator is the publisher there, so a publisher secret signs
        // nothing.
        let secret = "[publisher]\nenable = true\nsecret = \"00\"\n";
        let reported = ignored(secret, Sequencing::Validator);
        assert_eq!(reported.len(), 1, "{reported:?}");
        assert!(reported[0].contains("[publisher] secret is not used"));
        assert!(ignored(secret, Sequencing::L1).is_empty());

        // Without the archive the vRPC's retention sizes the ledger; unset
        // values and a disabled vRPC have nothing to report.
        for used in [
            "[vrpc]\nenable = true\nretention = 400\n",
            "[vrpc]\nenable = true\n[archive]\nenable = true\n",
            "[vrpc]\nretention = 400\n[archive]\nenable = true\n",
            "",
        ] {
            assert!(ignored(used, Sequencing::L1).is_empty(), "{used}");
        }

        // Only a bitcoind backend estimates fees; the floor is paid on
        // Mutinynet too, and nothing on the in-memory DA.
        let fees = "[publisher]\nfee_floor = 2\nfee_cap = 50\nfee_target_blocks = 3\n\
                    fee_bump_blocks = 3\n";
        assert!(ignored(fees, Sequencing::L1).is_empty());
        let on = |da| ignored_settings(&toml::from_str(fees).unwrap(), Sequencing::L1, da);
        assert!(on(MAINNET_DA).is_empty());
        let reported = on("mutinynet");
        assert_eq!(reported.len(), 3, "{reported:?}");
        assert!(reported[0].contains("[publisher] fee_cap is not used on da = \"mutinynet\""));
        assert!(reported[1].contains("[publisher] fee_target_blocks"));
        assert!(reported[2].contains("[publisher] fee_bump_blocks"));
        assert_eq!(on("memory").len(), 4);
    }

    #[test]
    fn retention_may_reach_but_not_fall_below_the_window() {
        assert!(check_retention(200, 200).is_ok());
        assert!(check_retention(400, 200).is_ok());
        let refused = check_retention(199, 200).unwrap_err().to_string();
        assert!(refused.contains("retention 199 is below the uniqueness window 200"));
    }

    /// The DA backend's publication records go where the publisher's log
    /// does: the first configured `data_dir`, `[archive]` before `[vrpc]`
    /// before `[publisher]`.
    #[test]
    fn publication_records_share_the_publisher_logs_directory() {
        let dir = |name: &str| Some(std::path::PathBuf::from(name));
        let mut settings = Settings {
            da: "memory".into(),
            consensus: Consensus::new(100, 200),
            publisher_key: Some(test_publisher().public()),
            validator_pubkey: None,
            secret: None,
            unbound_for_testing: true,
            marker: "",
            scan_start_height: Some(0),
            genesis_deposit: None,
            ledger_start_permit: None,
            carrier: Carrier::Annex,
            publisher: Some(PublisherSettings {
                addr: String::new(),
                bundle: 8,
                max_queue: 8,
                interval: 1,
                fees: crate::da::fees::FeePolicy::FIXED_MIN_RELAY,
                data_dir: dir("publisher"),
                address_file: None,
                key: Some(test_publisher()),
                sequencing: None,
            }),
            vrpc: None,
            archive: None,
            courier: None,
            validator: None,
            validator_relay: None,
            explorer: None,
            bridge: None,
            bitcoind: crate::da::network::RpcConfig::new("http://127.0.0.1:18443"),
        };
        assert_eq!(shared_data_dir(&settings), dir("publisher"));
        settings.vrpc = Some(VrpcSettings {
            addr: String::new(),
            retention: 400,
            data_dir: dir("vrpc"),
        });
        assert_eq!(shared_data_dir(&settings), dir("vrpc"));
        settings.archive = Some(ArchiveSettings {
            addr: String::new(),
            data_dir: dir("archive"),
            persist_snapshots: false,
        });
        assert_eq!(shared_data_dir(&settings), dir("archive"));
        settings.publisher.as_mut().unwrap().data_dir = None;
        assert_eq!(shared_data_dir(&settings), dir("archive"));
    }

    /// The height a pruned node's check compares is where the scan reads
    /// next: a fresh ledger's explicit origin, nothing below the tip for
    /// one seeded from it, and once started the block after its cursor.
    #[tokio::test]
    async fn the_next_scan_height_is_where_the_scan_reads() {
        let da = MemoryDa::default();
        for _ in 0..12 {
            da.mine(vec![]);
        }
        let tip = da.tip_height().await.unwrap().unwrap();
        for (origin, fresh, started) in [(Some(3), Some(3), Some(3)), (None, None, Some(tip + 1))] {
            let mut settings = vrpc_only_settings(Consensus::new(100, 200), None);
            settings.scan_start_height = origin;
            let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
            assert_eq!(next_scan_height(&services).await, fresh, "{origin:?}");
            start_scan(&services, &da).await.unwrap();
            assert_eq!(next_scan_height(&services).await, started, "{origin:?}");
            catch_up(&services, &da).await.unwrap();
            assert_eq!(
                next_scan_height(&services).await,
                Some(tip + 1),
                "{origin:?}"
            );
        }
    }

    /// A vRPC-only node over an in-memory DA, scanning in the background.
    async fn scanning_node(da: &MemoryDa) -> Services<MemoryDa> {
        scanning_node_under(da, Consensus::new(100, 200), None).await
    }

    /// [`scanning_node`] under `consensus`, pinning `validator`.
    async fn scanning_node_under(
        da: &MemoryDa,
        consensus: Consensus,
        validator: Option<glass_core::xmss::PublicKey>,
    ) -> Services<MemoryDa> {
        let settings = vrpc_only_settings(consensus, validator);
        let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&services, da).await.unwrap();
        catch_up(&services, da).await.unwrap();
        tokio::spawn(scan(services.clone(), da.clone()));
        services
    }

    /// The settings of a vRPC-only node, kept in memory, under `consensus`,
    /// pinning `validator`.
    fn vrpc_only_settings(
        consensus: Consensus,
        validator: Option<glass_core::xmss::PublicKey>,
    ) -> Settings {
        Settings {
            da: "memory".into(),
            consensus,
            publisher_key: validator.is_none().then(|| test_publisher().public()),
            validator_pubkey: validator,
            secret: None,
            unbound_for_testing: true,
            marker: "",
            scan_start_height: Some(0),
            genesis_deposit: None,
            ledger_start_permit: None,
            carrier: Carrier::Annex,
            publisher: None,
            vrpc: Some(VrpcSettings {
                addr: String::new(),
                retention: 400,
                data_dir: None,
            }),
            archive: None,
            courier: None,
            validator: None,
            validator_relay: None,
            explorer: None,
            bridge: None,
            bitcoind: crate::da::network::RpcConfig::new("http://127.0.0.1:18443"),
        }
    }

    /// How [`ReorgingHeaderDa`]'s next header lookup behaves.
    const DISARMED: u8 = 0;
    /// Reorganise the chain, then answer with the old block's date.
    const REORG_DATED: u8 = 1;
    /// Reorganise the chain, then answer that the old block has no date.
    const REORG_UNDATED: u8 = 2;
    /// Reorganise the chain, then fail.
    const REORG_FAILS: u8 = 3;
    /// Leave the chain alone and answer with a date, but fail the next
    /// best-chain lookup (the recheck after it).
    const RECHECK_FAILS: u8 = 4;

    /// A dated DA backend whose header lookup, once armed, may reorganise
    /// the chain under the block it was asked about (that block's height
    /// then carries another block) and answers as its mode says. Unarmed,
    /// it answers that the block has no date.
    #[derive(Clone)]
    struct ReorgingHeaderDa {
        inner: MemoryDa,
        mode: Arc<std::sync::atomic::AtomicU8>,
        fail_block_hash: Arc<std::sync::atomic::AtomicBool>,
        /// Its scanner answers every block pruned.
        pruned: Arc<std::sync::atomic::AtomicBool>,
    }
    impl ReorgingHeaderDa {
        fn new() -> Self {
            Self {
                inner: MemoryDa::default(),
                mode: Arc::new(DISARMED.into()),
                fail_block_hash: Arc::new(false.into()),
                pruned: Arc::new(false.into()),
            }
        }
    }
    /// [`ReorgingHeaderDa`]'s scanner: a [`MemoryDa`] scanner under its
    /// error type.
    struct ReorgingHeaderScanner(
        crate::da::memory::MemoryScanner,
        Arc<std::sync::atomic::AtomicBool>,
    );
    impl NullifierScanner for ReorgingHeaderScanner {
        type Error = &'static str;
        type Block = crate::da::memory::MemoryBlock;
        async fn next_block(&mut self) -> Result<Self::Block, Self::Error> {
            Ok(self.0.next_block().await.unwrap())
        }
        async fn try_next_block(&mut self) -> Result<Option<Self::Block>, Self::Error> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("pruned");
            }
            Ok(self.0.try_next_block().await.unwrap())
        }
    }
    impl NullifierDa for ReorgingHeaderDa {
        type Error = &'static str;
        type Handle = crate::da::memory::MemoryHandle;
        type Scanner = ReorgingHeaderScanner;
        const MAY_LAG: bool = false;
        fn dates_blocks(&self) -> bool {
            true
        }
        async fn median_time_of(&self, hash: [u8; 32]) -> Result<Option<u64>, Self::Error> {
            let mode = self
                .mode
                .swap(DISARMED, std::sync::atomic::Ordering::SeqCst);
            if mode == DISARMED {
                return Ok(None);
            }
            if mode == RECHECK_FAILS {
                self.fail_block_hash
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(Some(1_000));
            }
            let tip = self.tip_height().await?.expect("a scanned chain");
            assert_eq!(self.block_hash(tip).await?, Some(hash));
            self.inner.reorg(tip - 1);
            self.inner.mine(vec![]);
            match mode {
                REORG_DATED => Ok(Some(1_000)),
                REORG_UNDATED => Ok(None),
                _ => Err("header lookup failed"),
            }
        }
        async fn publish(&self, data: &[u8], generation: u64) -> Result<Self::Handle, Self::Error> {
            Ok(self.inner.publish(data, generation).await.unwrap())
        }
        async fn known(&self, handle: &Self::Handle, data: &[u8]) -> Result<bool, Self::Error> {
            Ok(self.inner.known(handle, data).await.unwrap())
        }
        async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
            Ok(self.inner.tip_height().await.unwrap())
        }
        async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
            if self
                .fail_block_hash
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err("best-chain lookup failed");
            }
            Ok(self.inner.block_hash(height).await.unwrap())
        }
        fn scanner(&self, from: u32) -> Self::Scanner {
            ReorgingHeaderScanner(self.inner.scanner(from), self.pruned.clone())
        }
        fn pruned_height(error: &Self::Error) -> Option<u32> {
            (*error == "pruned").then_some(7)
        }
    }

    /// A node over [`ReorgingHeaderDa`] whose first start scanned a chain
    /// of three undated blocks, so a restart finds its cursor at the tip.
    async fn restarted_at_the_tip() -> (ReorgingHeaderDa, Services<ReorgingHeaderDa>) {
        let da = ReorgingHeaderDa::new();
        for _ in 0..3 {
            da.inner.mine(vec![]);
        }
        let settings = vrpc_only_settings(Consensus::new(100, 200), None);
        let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&services, &da).await.unwrap();
        // The first start scans the chain; its blocks carry no dates.
        catch_up(&services, &da).await.unwrap();
        let cursor = services.committer.cursor().await.unwrap();
        assert_eq!(cursor.height, 2);
        assert!(!services.index.dated_at(2));
        (da, services)
    }

    /// The next start of [`restarted_at_the_tip`]'s node finds the cursor
    /// at the tip and looks up its date, during which the chain moves and
    /// the lookup answers as `mode` says: whatever the answer, catch-up
    /// takes the path a change seen a moment earlier takes, and refuses to
    /// start on the changed tip.
    async fn refuses_a_reorg_during_the_startup_cursor_lookup(mode: u8) {
        let (da, services) = restarted_at_the_tip().await;
        da.mode.store(mode, std::sync::atomic::Ordering::SeqCst);
        let error = catch_up(&services, &da).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the DA chain changed during initial catch-up"),
            "{error:#}"
        );
        assert_eq!(da.mode.load(std::sync::atomic::Ordering::SeqCst), DISARMED);
        assert!(!services.index.dated_at(2));
    }

    /// A block the backend has pruned stops the scan with the reason, rather
    /// than asking for it again and again: here a reorganisation under the
    /// saved cursor sends the scan back below it.
    #[tokio::test]
    async fn a_pruned_block_stops_the_scan() {
        let (da, services) = restarted_at_the_tip().await;
        da.inner.reorg(1);
        da.inner.mine(vec![]);
        da.inner.mine(vec![]);
        da.pruned.store(true, std::sync::atomic::Ordering::SeqCst);
        let error = tokio::time::timeout(Duration::from_secs(30), catch_up(&services, &da))
            .await
            .expect("the scan stops")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no longer has the block at height 7"),
            "{error:#}"
        );
    }

    /// A restart whose saved cursor is the DA tip dates it by its header
    /// alone; a reorganisation under the cursor during that lookup is not
    /// caught up.
    #[tokio::test]
    async fn a_reorg_during_the_startup_cursor_lookup_refuses_catch_up() {
        refuses_a_reorg_during_the_startup_cursor_lookup(REORG_DATED).await;
    }

    /// A lookup that answers no date for the old block still leaves time
    /// for the chain to move: the start is refused all the same.
    #[tokio::test]
    async fn a_reorg_during_an_undated_startup_cursor_lookup_refuses_catch_up() {
        refuses_a_reorg_during_the_startup_cursor_lookup(REORG_UNDATED).await;
    }

    /// So does a lookup that fails.
    #[tokio::test]
    async fn a_reorg_during_a_failed_startup_cursor_lookup_refuses_catch_up() {
        refuses_a_reorg_during_the_startup_cursor_lookup(REORG_FAILS).await;
    }

    /// A recheck after the lookup that fails leaves the start unconfirmed,
    /// not refused: catch-up asks again and, the chain unchanged, starts,
    /// without the date the unconfirmed lookup gave.
    #[tokio::test]
    async fn a_failed_recheck_after_the_startup_cursor_lookup_asks_again() {
        let (da, services) = restarted_at_the_tip().await;
        da.mode
            .store(RECHECK_FAILS, std::sync::atomic::Ordering::SeqCst);
        catch_up(&services, &da).await.unwrap();
        assert_eq!(da.mode.load(std::sync::atomic::Ordering::SeqCst), DISARMED);
        assert!(!da.fail_block_hash.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!services.index.dated_at(2));
    }

    fn root(services: &Services<MemoryDa>) -> StateRoot {
        StateRoot::of(&tip(services))
    }

    fn tip(services: &Services<MemoryDa>) -> LedgerRef {
        let Some(WindowHandle::Pruned(vrpc)) = &services.vrpc else {
            unreachable!("a pruned vRPC")
        };
        vrpc.try_lock().unwrap().ledger().lock().unwrap().tip()
    }

    /// Wait until the node has scanned up to `height` on the current chain.
    async fn scanned(services: &Services<MemoryDa>, da: &MemoryDa, height: u32) {
        for _ in 0..200 {
            if let Some(last) = services.committer.cursor().await
                && last.height == height
                && da.block_hash(height).await.unwrap() == Some(last.block_hash)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the node did not scan height {height}");
    }

    /// A reorganisation that orphans an ingested block leaves the ledger as it
    /// is: the node rescans from the fork point, the bundle re-landed on the
    /// new chain appends nothing, and a new bundle lands normally on top.
    #[tokio::test]
    async fn a_reorg_rescans_from_the_fork_and_keeps_the_ledger() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
        let after = root(&services);
        let anchor = tip(&services);
        assert_ne!(after, StateRoot::genesis());

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed]);
        da.mine(vec![]);
        scanned(&services, &da, 3).await;
        assert_eq!(
            root(&services),
            after,
            "the re-landed bundle appends nothing"
        );

        let next = bundle(&[sigil_anchored(2, anchor)]);
        da.mine(vec![next]);
        scanned(&services, &da, 4).await;
        assert_ne!(root(&services), after);
    }

    /// A shorter chain replacing the scanned one is noticed while waiting
    /// for the next block, and scanning resumes after the fork point.
    #[tokio::test]
    async fn a_shorter_chain_is_noticed_while_waiting() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..4 {
            da.mine(vec![]);
        }
        scanned(&services, &da, 3).await;

        da.reorg(1);
        for _ in 0..200 {
            if services.committer.cursor().await.map(|last| last.height) == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
    }

    /// The trail keeps the last `SCAN_TRAIL_LEN` blocks; a reorganisation
    /// below all of them has no fork point the node can repair from.
    #[tokio::test]
    async fn a_reorg_deeper_than_the_trail_has_no_fork_point() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..SCAN_TRAIL_LEN + 5 {
            da.mine(vec![]);
        }
        scanned(&services, &da, SCAN_TRAIL_LEN as u32 + 4).await;
        assert_eq!(
            fork_point(&services, &da).await.unwrap(),
            Some(SCAN_TRAIL_LEN as u32 + 4)
        );

        da.reorg(2);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
    }

    /// A backend whose tip is below the whole trail has not caught up yet,
    /// if it can lag; one that reaches the trail and still matches nothing
    /// is a different chain.
    #[tokio::test]
    async fn a_backend_behind_the_trail_is_not_a_stale_one() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..SCAN_TRAIL_LEN + 5 {
            da.mine(vec![]);
        }
        scanned(&services, &da, SCAN_TRAIL_LEN as u32 + 4).await;
        assert!(!behind_trail(&services, &da).await.unwrap());

        // The trail spans heights 5..=29.
        da.reorg(2);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
        assert!(behind_trail(&services, &da).await.unwrap());

        for _ in 0..2 {
            da.mine(vec![]);
        }
        assert_eq!(fork_point(&services, &da).await.unwrap(), None);
        assert!(!behind_trail(&services, &da).await.unwrap());
    }

    /// A memory DA cannot lag, so one restarted behind a node's scanned
    /// blocks is a different chain: the scan gives up instead of waiting for
    /// blocks only the node's own publisher would mine.
    #[tokio::test]
    async fn a_restarted_memory_da_is_stale_data() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        for _ in 0..3 {
            da.mine(vec![]);
        }
        scanned(&services, &da, 2).await;

        let restarted = MemoryDa::default();
        let e = tokio::time::timeout(Duration::from_secs(5), scan(services, restarted))
            .await
            .expect("the scan gives up");
        assert!(e.to_string().contains("different chain"), "{e}");
    }

    /// A fresh node finishes historical replay through the startup tip before
    /// serving; the live scan then includes blocks mined afterwards.
    #[tokio::test]
    async fn a_fresh_node_catches_up_through_the_startup_tip() {
        let da = MemoryDa::default();
        da.mine(vec![]);
        da.mine(vec![]);
        let services = scanning_node(&da).await;
        let start = services.committer.cursor().await.unwrap();
        assert_eq!(start.height, 1);
        da.mine(vec![]);
        scanned(&services, &da, 2).await;
    }

    /// Historical catch-up builds a real scan trail, so orphaning its newest
    /// block is repaired like any other reorganisation within the trail.
    #[tokio::test]
    async fn a_reorg_of_the_start_tip_has_a_fork_point() {
        let da = MemoryDa::default();
        da.mine(vec![]);
        da.mine(vec![]);
        let services = scanning_node(&da).await;
        let trail = services.committer.with_trail(|trail| trail.trail()).await;
        assert_eq!(
            trail
                .iter()
                .map(|scanned| scanned.height)
                .collect::<Vec<_>>(),
            [0, 1]
        );

        da.reorg(0);
        da.mine(vec![]);
        assert_eq!(fork_point(&services, &da).await.unwrap(), Some(0));
        scanned(&services, &da, 1).await;
    }

    /// A bundle re-landed by a reorganisation moves its publication receipt to
    /// the block carrying it now. Another pair under its nullifier lands as
    /// its own publication.
    #[tokio::test]
    async fn a_relanded_bundle_moves_its_publication_receipt() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        scanned(&services, &da, 1).await;
        let after = root(&services);
        let nullifier = sigil(1).nullifier().0;
        let first = services.index.publication(&nullifier).unwrap();
        assert_eq!(first.height, 1);

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed]);
        scanned(&services, &da, 2).await;
        let now = services.index.publication(&nullifier).unwrap();
        assert_eq!(now.height, 2);
        assert_eq!(
            now.block_hash,
            hex::encode(da.block_hash(2).await.unwrap().unwrap())
        );
        let at_root = services.index.publications_at(&after).unwrap();
        assert_eq!(at_root.block_hash, now.block_hash);
        assert_eq!(
            at_root.txids,
            vec![now.txid.clone()],
            "replaced, not appended"
        );

        // Another pair under the same nullifier is the ledger's too: the
        // nullifier's latest publication is its, and the first stays the
        // one under its own root.
        da.mine(vec![bundle(&[sigil_anchored(1, tip(&services))])]);
        scanned(&services, &da, 3).await;
        assert_ne!(root(&services), after);
        assert_eq!(services.index.publication(&nullifier).unwrap().height, 3);
        let under = services
            .index
            .publication_under_root(&after, &nullifier)
            .unwrap();
        assert_eq!((under.txid, under.height), (now.txid, now.height));
    }

    /// A re-landed bundle moves the root's publications even when its block
    /// also accepts a new bundle.
    #[tokio::test]
    async fn a_relanded_bundle_in_an_accepting_block_moves_its_receipt() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        let landed = bundle(&[sigil(1)]);
        da.mine(vec![landed.clone()]);
        scanned(&services, &da, 1).await;
        let after = root(&services);

        da.reorg(0);
        da.mine(vec![]);
        da.mine(vec![landed, bundle(&[sigil(2)])]);
        scanned(&services, &da, 2).await;
        assert_ne!(root(&services), after);
        let hash = hex::encode(da.block_hash(2).await.unwrap().unwrap());
        assert_eq!(
            services
                .index
                .publication(&sigil(1).nullifier().0)
                .unwrap()
                .block_hash,
            hash
        );
        assert_eq!(
            services.index.publications_at(&after).unwrap().block_hash,
            hash
        );
    }

    /// A block lists the bundles it accepted under its root, another pair
    /// under an accepted nullifier among them: the nullifier's latest
    /// publication is that one, and the first stays under its own root.
    #[tokio::test]
    async fn an_accepting_block_indexes_only_what_the_ledger_accepted() {
        let da = MemoryDa::default();
        let services = scanning_node(&da).await;
        da.mine(vec![]);
        da.mine(vec![bundle(&[sigil(1)])]);
        scanned(&services, &da, 1).await;
        let after = root(&services);
        let anchor = tip(&services);
        let nullifier = sigil(1).nullifier().0;
        let first = services.index.publication(&nullifier).unwrap();

        da.mine(vec![]);
        da.mine(vec![
            bundle(&[sigil_anchored(2, anchor)]),
            bundle(&[sigil_anchored(1, anchor)]),
        ]);
        scanned(&services, &da, 3).await;
        assert_eq!(services.index.publication(&nullifier).unwrap().height, 3);
        let under = services
            .index
            .publication_under_root(&after, &nullifier)
            .unwrap();
        assert_eq!((under.txid, under.height), (first.txid, first.height));
        let at_root = services.index.publications_at(&root(&services)).unwrap();
        assert_eq!(at_root.height, 3);
        // One handle: the memory DA's names the block it was mined in.
        assert_eq!(at_root.txids.len(), 1);
    }

    /// A panic in a background loop, with the shared ledger's lock held,
    /// brings the node down: no listening process is left behind with a
    /// dead loop and a poisoned ledger. This test runs itself as a child
    /// process that installs [`exit_on_panic`] as the `glass node` binary
    /// does, serves `/health`, and runs a loop that panics under the ledger
    /// lock; the child must exit with [`EXIT_PANIC`] and say why. The loop
    /// panics when this test tells it to, on the child's standard input,
    /// once `/health` has answered: no timer decides whether the probe
    /// comes first. Either side gives the other thirty seconds.
    #[test]
    fn a_panicking_loop_brings_the_node_down() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::process::{Command, Stdio};

        const ROLE: &str = "GLASS_TEST_PANICKING_NODE";
        const PATIENCE: Duration = Duration::from_secs(30);
        if std::env::var_os(ROLE).is_some() {
            exit_on_panic();
            let node = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            node.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let app =
                    axum::Router::new().route("/health", axum::routing::get(|| async { "OK" }));
                let mut set = JoinSet::new();
                set.spawn(crate::rpc::serve(listener, app));
                let ledger = glass_core::ledger::share(glass_core::ledger::Ledger::<
                    glass_core::ledger::Pruned,
                >::new(
                    glass_core::ledger::LedgerConfig::new(200),
                ));
                // The parent says when to fail: a line on standard input.
                let (told, tell) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    if matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) {
                        let _ = told.send(());
                    }
                });
                // The loop: one round that works, then one that fails as a
                // ledger append does, mid-write and holding the ledger.
                tokio::spawn(async move {
                    println!("listening {base}");
                    if !matches!(tokio::time::timeout(PATIENCE, tell).await, Ok(Ok(()))) {
                        // The parent went away or never asked.
                        std::process::exit(2);
                    }
                    let _ledger = ledger.lock().unwrap();
                    let failed = std::io::Error::other("no space left on device");
                    panic!("persist history opening: {failed:?}");
                });
                // What `run` does from here on: wait for the servers.
                let _ = join_servers(set).await;
            });
            unreachable!("the servers do not stop");
        }

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::tests::a_panicking_loop_brings_the_node_down",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ROLE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // While the loop is alive the node answers. The child's output is
        // read on a thread, so a child that never starts cannot hold the
        // test past its patience.
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (found, listening) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                if !matches!(stdout.read_line(&mut line), Ok(n) if n > 0) {
                    return;
                }
                if let Some((_, base)) = line.split_once("listening ") {
                    let _ = found.send(base.trim().to_string());
                    return;
                }
            }
        });
        let Ok(base) = listening.recv_timeout(PATIENCE) else {
            child.kill().unwrap();
            panic!("the child did not start listening");
        };
        let answer = crate::testing::health(&base).expect("answered before the panic");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        child.stdin.take().unwrap().write_all(b"panic\n").unwrap();

        let deadline = std::time::Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("the node kept running after its loop panicked");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status.code(), Some(EXIT_PANIC), "{stderr}");
        assert!(stderr.contains("persist history opening"), "{stderr}");
        assert!(stderr.contains("fatal: a node thread panicked"), "{stderr}");
        assert!(
            crate::testing::health(&base).is_none(),
            "nothing listens any more"
        );
    }
}

#[cfg(test)]
#[path = "bootstrap_tests.rs"]
mod bootstrap_tests;
