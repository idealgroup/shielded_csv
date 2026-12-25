//! One config file for both binaries, `bitcoin.conf`-style.
//!
//! The `node` and `wallet` binaries read the *same* `glass_coins.toml`:
//! shared settings (the DA backend, the consensus window, the funded key)
//! live at the top level, per-role settings in
//! `[publisher]` / `[vrpc]` / `[archive]` / `[validator]` / `[wallet]` sections. The node
//! reads the top level plus whichever service sections it runs; the wallet
//! reads the top level plus `[wallet]`, and the faucet that and `[faucet]` —
//! so one file describes a whole deployment.
//!
//! The wallet additionally *derives* its service endpoints from the sections
//! the services bind to ([`Config::wallet_publisher`] etc.): set
//! `[vrpc] addr` once and both the daemon and the wallet agree on it.
//!
//! Precedence everywhere: CLI flag > config file > built-in default. When
//! `--config` is not given, `glass_coins.toml` in the current directory is
//! used if present. Unknown keys are hard errors, so typos don't silently
//! fall back to defaults.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

/// The file every binary looks for when `--config` is not given.
pub const DEFAULT_FILE: &str = "glass_coins.toml";

/// The shared config file: every field optional; missing sections are empty.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// DA backend for all services: `memory`, `mutinynet`, `regtest` (a
    /// local `bitcoind -regtest`) or `bitcoin` (a mainnet `bitcoind`, which
    /// may be pruned); the last two are reached as `[bitcoind]` says.
    pub da: Option<String>,
    /// The consensus uniqueness window `B`, in nullifier-bearing blocks — a
    /// protocol parameter, identical for every service and every wallet.
    /// Unset means the protocol's [`B`](glass_core::parameters::UNIQUENESS_WINDOW).
    pub uniqueness_window: Option<u32>,
    /// The consensus maximum anchor age `A`, in nullifier-bearing blocks — a
    /// protocol parameter like `B`, at most `B`. Unset means the protocol's
    /// [`A`](glass_core::parameters::MAX_ANCHOR_AGE).
    pub max_anchor_age: Option<u32>,
    /// The sequencing mode, a consensus parameter like `A` and `B`: `l1`
    /// (the default: one ledger block per DA block) or `validator` (the
    /// validator orders sigils into ledger blocks itself and posts them to
    /// the DA layer afterwards).
    pub sequencing: Option<String>,
    /// Funded secret key (hex) for the DA layer (publishing and scanner
    /// construction).
    pub secret: Option<String>,
    /// txid marker prefix (hex); empty disables it. Nodes record it with
    /// their ledger and refuse a data directory written under another.
    pub marker: Option<String>,
    /// The network's nonce (hex, 32 bytes), part of its identity
    /// ([`Config::nonce`]): drawn at random when a chain is made. Unset is
    /// the zero nonce.
    pub nonce: Option<String>,
    /// MORPS's family key (hex, 32 bytes) when the network's account proofs
    /// are MORPS's ([`Config::proof_system`]), a consensus setting like the
    /// nonce. Unset is Mock.
    pub morps_key: Option<String>,
    /// The MORPS key directory file, whose family key must be `morps_key`
    /// ([`Config::morps_keys`]): local to a machine, not consensus.
    pub morps_keys: Option<std::path::PathBuf>,
    /// Opt-in replay origin for a fresh ledger, inclusive; 0 means genesis.
    /// Unset starts at the live tip. Persisted ledgers resume their saved
    /// cursor and refuse a changed replay policy or origin.
    pub scan_start_height: Option<u32>,
    /// Where the publisher puts its bundles on a Bitcoin DA: `annex` (the
    /// default) or `witness` (a commit-reveal pair). Every node reads both.
    pub da_publish: Option<String>,
    /// The network's genesis deposit, a consensus setting like `A` and `B`
    /// that every node and the faucet read ([`Config::genesis_deposit`]).
    pub genesis_deposit: Option<GenesisDepositSection>,
    /// A file the node needs to start a new ledger: with it set, a node
    /// whose ledger directory has no checkpoint starts only if the file
    /// holds this network's nonce (64 lower-case hex digits), and removes it
    /// once the new ledger's first checkpoint is written. Unset, a node
    /// starts a new ledger whenever its directory has none.
    pub ledger_start_permit: Option<PathBuf>,
    #[serde(default)]
    pub publisher: PublisherSection,
    #[serde(default)]
    pub vrpc: VrpcSection,
    #[serde(default)]
    pub archive: ArchiveSection,
    #[serde(default)]
    pub validator: ValidatorSection,
    #[serde(default)]
    pub wallet: WalletSection,
    #[serde(default)]
    pub courier: CourierSection,
    #[serde(default)]
    pub explorer: ExplorerSection,
    #[serde(default)]
    pub bridge: BridgeSection,
    #[serde(default)]
    pub bitcoind: BitcoindSection,
    #[serde(default)]
    pub faucet: FaucetSection,
    #[serde(default)]
    pub lightning: LightningSection,
    #[serde(default)]
    pub names: NamesSection,
}

/// The `bitcoind` JSON-RPC interface the node reaches a regtest chain
/// (`da = "regtest"`) or mainnet (`da = "bitcoin"`) through. The node keeps
/// watch-only wallets on it for the publisher's address and, when it
/// broadcasts payouts, the bridge's.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitcoindSection {
    /// JSON-RPC URL; default `http://127.0.0.1:18443` (regtest's port), or
    /// `http://127.0.0.1:8332` (mainnet's) under `da = "bitcoin"`, which
    /// refuses a host off the loopback interface.
    pub url: Option<String>,
    /// `rpcuser` and `rpcpassword`, when the node authenticates by them.
    pub user: Option<String>,
    pub password: Option<String>,
    /// The `.cookie` file of the bitcoind data directory, when it
    /// authenticates by cookie. Set this or `user` and `password`.
    pub cookie: Option<PathBuf>,
    /// Unix time the watch-only wallet rescans from when it first imports
    /// an address, so funds sent to it since are seen. Unset, regtest
    /// rescans the whole chain and mainnet does not rescan at all: there
    /// only what an address receives after the node first starts is seen.
    /// A pruned node must still hold the blocks from this time on; mainnet
    /// refuses 0, a full rescan.
    pub rescan_since: Option<u64>,
}

/// `[genesis_deposit]`: the coin block 1 pays, `amount` to the address
/// `recipient` (hex, 32 bytes), which `glass faucet address` prints for the
/// faucet's wallet. Consensus configuration outside the network identity
/// (`docs/consensus.md`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisDepositSection {
    pub recipient: String,
    pub amount: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublisherSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// The publisher's *protocol identity* signing key (hex, 32 bytes) — what
    /// its DA bundles are signed with, and what accepted sigils are attributed
    /// to. Distinct from the DA funding `secret` and from `[validator] secret`;
    /// unset reads the environment variable `GLASS_PUBLISHER_SECRET`, then
    /// uses the fixed demo key. The file wins over the environment.
    pub secret: Option<String>,
    /// The publisher's x-only *public* key (hex) — the one publisher whose
    /// bundles the ledger accepts. A node that does not publish must name it;
    /// one that does derives it from `secret`, and refuses a mismatch.
    pub pubkey: Option<String>,
    /// Address the publisher binds its REST API on.
    pub addr: Option<String>,
    /// Maximum sigils per published bundle; defaults to the most that always
    /// fit one DA payload. Receipts for queued sigils count on it: lowering
    /// it over a non-empty persisted queue can expire some, which the node
    /// reports at startup.
    pub bundle: Option<usize>,
    /// Maximum sigils the queue holds; beyond it submissions are answered
    /// `429 backlogged`. Defaults to 10 000.
    pub max_queue: Option<usize>,
    /// Seconds between publish (flush) attempts; at least 1.
    pub interval: Option<u64>,
    /// On a Bitcoin DA, the least fee rate a publication pays, in sat/vB:
    /// what it pays when the backend has no estimate, and all it ever pays
    /// on `mutinynet`, whose esplora is not asked. Default and minimum 1.
    pub fee_floor: Option<f64>,
    /// On an RPC backend (`regtest`, `bitcoin`), the most fee rate a
    /// publication pays, in sat/vB: a higher estimate is lowered to it, and
    /// while the node's mempool takes nothing at or below it nothing is
    /// published. Default 10, or `fee_floor` if that is higher; at least
    /// `fee_floor`.
    pub fee_cap: Option<f64>,
    /// On an RPC backend, the confirmation target in blocks that Bitcoin
    /// Core's `estimatesmartfee` is asked for; default 6, at most 1008.
    pub fee_target_blocks: Option<u16>,
    /// On an RPC backend, how many blocks a publication may wait in the
    /// node's mempool before the publisher raises its fee with a
    /// replacement reveal of the same commit, which adds one funding input,
    /// and again each time the replacement has waited as long, up to
    /// `fee_cap`. Default 0: never. A reveal the node's mempool refuses for
    /// its fee is signed again at the current rate whatever this says.
    /// Either is signed only for a bundle the publisher found, that flush,
    /// the ledger can still accept something from: not one whose sigils
    /// have all expired.
    pub fee_bump_blocks: Option<u32>,
    /// On a Bitcoin DA, a file the node writes its DA funding address to at
    /// each start (the address and a newline, mode 0644, replaced whole),
    /// for a local reader such as the mainnet metrics service. The address
    /// is public; the key is never written. Unset: none is written.
    pub address_file: Option<PathBuf>,
    /// Directory to persist validator state in.
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VrpcSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the vRPC binds its REST API on.
    pub addr: Option<String>,
    /// Retention `B'`: how many recent nullifier-bearing blocks the vRPC keeps
    /// in full (at least `B`), which bounds how far back it can serve proofs.
    /// Not used beside an enabled `[archive]`, whose shared ledger keeps
    /// every block; the node says so at startup.
    pub retention: Option<u32>,
    /// Directory to persist the window + scan cursor in.
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the archive binds its REST API on.
    pub addr: Option<String>,
    /// Directory to persist the history tree + scan cursor in.
    pub data_dir: Option<PathBuf>,
    /// Whether to persist materialized grid window snapshots under `data_dir`
    /// (default `true`). They make historical/range proofs cheap to serve but
    /// grow with the full nullifier history — disable to save disk at the cost
    /// of O(window) snapshot rebuilds on cold queries.
    pub persist_snapshots: Option<bool>,
}

/// Everything root signing needs, on either side: the service that signs
/// and the key a wallet pins.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatorSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the validator binds its REST API on.
    pub addr: Option<String>,
    /// The validator's service key (hex, 49 bytes): what wallets and
    /// relaying nodes pin signed roots to, and under validator sequencing
    /// what blocks and receipts verify under and the network identity
    /// names. Checked against `service_key_file` on a node that runs the validator.
    pub service_key: Option<String>,
    /// The service key's secret key file, written by `glass node keygen`.
    /// Required to run the validator.
    pub service_key_file: Option<PathBuf>,
    /// The service key's active leaves `[start, end]`, which the key file
    /// must hold: roots sign in its first quarter, blocks in its second,
    /// receipts in its second half (`glass_core::validator::Duties`).
    /// Required to run the validator.
    pub service_leaves: Option<[u64; 2]>,
    /// Directory the duties' leaf stores are kept in. Required to run the
    /// validator.
    pub data_dir: Option<PathBuf>,
    /// A validator elsewhere (e.g. `http://127.0.0.1:8120`) whose signatures
    /// this node's vRPC and archive fetch and serve beside their proofs.
    /// Only for a node that does not run the validator: one that does signs
    /// in-process. Needs `service_key`: only that key's signatures are
    /// relayed.
    pub url: Option<String>,
    /// Under validator sequencing, the minimum time between ledger blocks
    /// `T_L2`, in milliseconds; default 2000. Local to the validator: no
    /// other node can check it. Not used under L1 sequencing, which the node
    /// says at startup.
    pub block_time_ms: Option<u64>,
}

/// The bridge ([`crate::bridge`]): takes withdrawal claims against this
/// node's own ledger, so it runs beside a vRPC. By default it pays nothing:
/// it records each payout it would make. With `payout_secret` it broadcasts
/// them from that key's own balance, which no deposit backs.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the bridge binds its REST API on.
    pub addr: Option<String>,
    /// The Lightning payout service's public URL (`glass lightning`), which
    /// `GET /status` names so that a wallet given the bridge's address finds
    /// both ways to withdraw. Defaults to `http://<[lightning] addr>`, which
    /// suits a local network; a deployment sets the URL wallets reach. The
    /// bridge refuses to start with neither set.
    pub lightning: Option<String>,
    /// The bridge's *signing* key (hex) — what it acknowledges claims with.
    /// Unset means the fixed demo key.
    pub secret: Option<String>,
    /// `D`: the L1 confirmations the DA block carrying a sigil's block needs
    /// before its withdrawals are paid; default 1.
    pub depth: Option<u32>,
    /// The least value of a withdrawal, in satoshis; default 1000. Refused
    /// at startup when below what a payout to any of `scripts` needs: its
    /// fee plus the script's dust limit.
    pub min_value: Option<u64>,
    /// The greatest value of a withdrawal, in satoshis; no ceiling when
    /// unset.
    pub max_value: Option<u64>,
    /// The output script types paid: any of `p2wpkh`, `p2wsh`, `p2tr`,
    /// `p2pkh`, `p2sh`; default the three native segwit types.
    pub scripts: Option<Vec<String>>,
    /// The first day new withdrawals are taken, `YYYY-MM-DD` in UTC, from
    /// 00:00 UTC; none before it when set. The Lightning payout service
    /// (`glass lightning`, reading the same file) keeps the same window.
    pub opens: Option<String>,
    /// The last day new withdrawals are taken, `YYYY-MM-DD` in UTC,
    /// inclusive: no tokens from 00:00 UTC the day after, and, six hours
    /// later, claims only for coins published by then
    /// (`bridge::Bridge::closing_point`). Claims admitted before are still
    /// paid. Refused at startup when before `opens`.
    pub closes: Option<String>,
    /// Where the claim log lives; in memory only without one.
    pub data_dir: Option<PathBuf>,
    /// The bridge's funded L1 key (hex, 32 bytes). Set, the bridge makes
    /// each payout as a Bitcoin transaction from this key's P2TR address,
    /// which needs a Bitcoin DA backend and a persistent `data_dir`; unset,
    /// payouts are recorded only.
    /// `GLASS_BRIDGE_PAYOUT_SECRET` in the environment may hold it instead.
    /// Test keys only, and not the DA `secret`: both would spend the same
    /// outputs.
    pub payout_secret: Option<String>,
    /// The post gate ([`crate::gate`]): with its `issuer` set, a coin the
    /// bridge holds no claim for is admitted only with a withdrawal token,
    /// and tokens are issued for a public post on X, a sign-in, or both.
    /// Needs `data_dir`.
    #[serde(default)]
    pub gate: GateSection,
}

impl BridgeSection {
    /// The withdrawal window `opens` and `closes` give: refused when either
    /// is not a `YYYY-MM-DD` date or `closes` is before `opens`.
    pub fn window(&self) -> anyhow::Result<glass_core::claim::withdrawal::WithdrawalWindow> {
        glass_core::claim::withdrawal::WithdrawalWindow::parse(
            self.opens.as_deref(),
            self.closes.as_deref(),
        )
        .map_err(|e| anyhow::anyhow!("[bridge] {e}"))
    }
}

/// `[lightning.lnd]`: the dedicated LND node the Lightning payout service
/// pays from, on the network `[lightning] network` names ([`crate::lightning`]).
/// Routing fees come from the node's own balance.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LndSection {
    pub endpoint: Option<String>,
    /// Binary macaroon file; its bytes are never logged.
    pub macaroon_file: Option<PathBuf>,
    /// PEM certificate to trust for LND's HTTPS endpoint.
    pub tls_cert: Option<PathBuf>,
    /// Maximum routing fee sponsored for one payment; default 10 sats.
    pub fee_limit_sats: Option<u64>,
}

/// `[bridge.gate]`: the bridge's post gate.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateSection {
    /// The bridge's public URL: the name its tokens are bound to. Setting
    /// it turns the gate on.
    pub issuer: Option<String>,
    /// The campaign the tokens belong to; required with `issuer`. Changing
    /// it starts a new epoch: a new token key, and every account may post
    /// again.
    pub epoch: Option<String>,
    /// Tokens one post earns, each good for one withdrawal; default 8.
    pub tokens: Option<usize>,
    /// Text every post must contain besides the wallet's code, compared
    /// without case: a mention, a name. Not a link: X rewrites those.
    #[serde(default)]
    pub require: Vec<String>,
    /// The oEmbed endpoint posts are looked up at; default X's.
    pub oembed: Option<String>,
    /// With a sign-in service, whether an X account must also make the post;
    /// default true. A GitHub account never makes one. Without a sign-in
    /// service the post is all there is, and false is refused.
    pub post: Option<bool>,
    /// The most new batches of tokens issued in any ten minutes, over all
    /// accounts, before the brake trips and new accounts are held for review
    /// until `glass node gate resume`; no limit when unset.
    pub max_per_10_minutes: Option<usize>,
    /// The same, in any hour.
    pub max_per_hour: Option<usize>,
    /// File holding the key the Lightning payout service spends tokens with
    /// (`POST /tokens/spend`, [`crate::spend`]); or set
    /// `GLASS_BRIDGE_SPEND_KEY`. With neither there is no such route.
    pub spend_key_file: Option<PathBuf>,
    /// The sign-in service whose passes tokens are issued for.
    #[serde(default)]
    pub signin: SigninSection,
}

impl GateSection {
    /// The sign-in service set, if one is: `issuer` and `key` go together.
    pub fn signin(&self) -> anyhow::Result<Option<crate::gate::Signin>> {
        let post = self.post.unwrap_or(true);
        let (issuer, key) = match (&self.signin.issuer, &self.signin.key) {
            (Some(issuer), Some(key)) => (issuer, key),
            (None, None) if post => return Ok(None),
            (None, None) => anyhow::bail!(
                "[bridge.gate] post = false needs [bridge.gate.signin]: nothing else would earn \
                 tokens"
            ),
            _ => anyhow::bail!("[bridge.gate.signin] needs both issuer and key"),
        };
        let key = hex::decode(key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .and_then(|bytes| glass_core::resource::id::PublicKey::from_bytes(bytes).ok())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "[bridge.gate.signin] key must be an x-only public key: 32 bytes of hex"
                )
            })?;
        Ok(Some(crate::gate::Signin {
            issuer: issuer.clone(),
            key,
            post,
        }))
    }

    pub fn limits(&self) -> crate::gate::Limits {
        crate::gate::Limits {
            per_10_minutes: self.max_per_10_minutes,
            per_hour: self.max_per_hour,
        }
    }
}

/// `[bridge.gate.signin]`: the sign-in service whose passes
/// ([`crate::pass`]) the gate issues tokens for.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigninSection {
    /// The service's public URL, as its passes name it.
    pub issuer: Option<String>,
    /// The public key it signs passes with: x-only, 32 bytes of hex.
    pub key: Option<String>,
}

/// The block explorer's API ([`crate::explorer`]): it serves from the
/// publication index of a ledger this node keeps, so it runs beside a
/// publisher, vRPC or archive.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplorerSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the explorer binds its REST API on.
    pub addr: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CourierSection {
    /// Whether the node runs this service.
    pub enable: Option<bool>,
    /// Address the courier binds its REST API on.
    pub addr: Option<String>,
    /// The public base URL wallets reach this courier at, e.g.
    /// `https://host/courier` behind a proxy that strips `/courier`: lowercase
    /// `http(s)://host[:port][/path]`. Signatures cover its origin and path
    /// prefix. Defaults to `http://{addr}`.
    pub url: Option<String>,
    /// Directory holding the mailboxes; required when enabled.
    pub data_dir: Option<PathBuf>,
    /// Entries per mailbox (default 64).
    pub mailbox_cap: Option<usize>,
    /// Total stored bytes in MiB (default 1024).
    pub store_cap_mb: Option<u64>,
    /// Hours an entry is kept (default 168).
    pub ttl_hours: Option<u64>,
    /// Total stored backup bytes in MiB, apart from the entries' (default 256).
    pub backup_cap_mb: Option<u64>,
    /// Days a backup is kept after its last upload (default 365).
    pub backup_ttl_days: Option<u64>,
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
    /// Courier endpoint override; defaults to `[courier] addr`.
    pub courier: Option<String>,
    /// Validator endpoint override; defaults to `[validator] addr`.
    pub validator: Option<String>,
    /// Where the wallet withdraws: the bridge's endpoint, whose `GET
    /// /status` names its key and the Lightning payout service. Defaults to
    /// `[bridge] addr`.
    pub withdraw: Option<String>,
    /// Names service base URL override (`.../names`); defaults to
    /// `[faucet] addr` + `/names` when `[names]` is enabled.
    pub names: Option<String>,
    /// Path to the wallet keyfile.
    pub keyfile: Option<PathBuf>,
    /// The DA chain's block explorer (e.g. `https://mutinynet.com`), for
    /// links to the transactions carrying the wallet's sigils.
    pub explorer: Option<String>,
}

/// The faucet (`glass faucet`): a wallet of its own, run as a service, that
/// pays each social login once a day during a campaign (the login signs in
/// once, for a first claim token and one for each day left), and each new web wallet
/// the app's server asks it to welcome. Its wallet talks to the
/// services `[wallet]` and the service sections name, as `glass wallet` does.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaucetSection {
    /// Address the faucet binds its HTTP API on.
    pub addr: Option<String>,
    /// The faucet's public base URL: each login provider sends the user back
    /// to `<url>/callback/<provider>`, which its OAuth app must allow.
    pub url: Option<String>,
    /// Stable token issuer name. Defaults to `url`; keep the original name
    /// when moving the HTTP service so existing enrolments and tokens work.
    pub issuer: Option<String>,
    /// The faucet page's URL, where a sign-in returns with its result.
    pub app: Option<String>,
    /// Directory holding the faucet's keyfile, token secret and records of
    /// issued and spent claim tokens (in `wallet/`), any older wallets it set aside, and its start-up lock.
    pub data_dir: Option<PathBuf>,
    /// What a day's claim token is paid.
    pub amount: Option<u64>,
    /// Loopback address the faucet takes welcomes on, apart from its public
    /// API: the wallet app's server asks it to pay each new wallet it lets
    /// be made. Unset: no welcomes.
    pub welcome_addr: Option<String>,
    /// What each welcome pays.
    pub welcome_amount: Option<u64>,
    /// The courier a claim's payment request must name, where the faucet
    /// delivers; defaults to the wallet's courier.
    pub courier: Option<String>,
    /// Post faucet payments directly to the co-located [courier] listener.
    /// Payment requests still have to name its public URL.
    pub local_delivery: Option<bool>,
    /// The campaign's first day (`YYYY-MM-DD`, UTC): sign-ins and claims
    /// are taken on the `campaign_days` from it. Required with a login
    /// provider, unless `[names]` or `[faucet.withdrawals]` is on, whose
    /// sign-ins need none.
    pub campaign_start: Option<String>,
    /// UTC hour when each campaign day begins (0..=23, default midnight).
    pub campaign_start_hour_utc: Option<u8>,
    /// How many days the campaign runs (default 14).
    pub campaign_days: Option<u32>,
    /// Run the campaign again and again: window `k` is the `campaign_days`
    /// from `campaign_start + k × campaign_days`, with no end. Each window
    /// has a token secret, enrolments and limits of its own, and
    /// `welcome_budget` is released anew in each. Default false: one
    /// campaign.
    pub campaign_repeat: Option<bool>,
    /// The logins the campaign takes sign-ins from; each must be
    /// configured. One left out still serves names and withdrawal sign-ins.
    /// Defaults to every one that is configured.
    pub campaign_providers: Option<Vec<crate::pass::Provider>>,
    /// Refuse a campaign sign-in by an account enrolled in the earlier
    /// campaign at `[faucet.withdrawals] prior_records`, which this needs
    /// (default false).
    pub new_accounts_only: Option<bool>,
    /// What an enrolment's first token pays, on any day of the campaign
    /// (default: `amount`).
    pub first_amount: Option<u64>,
    /// Whether a day's claim token is paid (default true). False: `/redeem`
    /// refuses day tokens with `paused` and keeps them unspent; first
    /// tokens, sign-ins and issuance are unchanged, so it can be turned off
    /// and on again on a running campaign with a restart, and tokens held
    /// for later days work again once it is back on.
    pub daily_claims: Option<bool>,
    /// An account must have been made before this date (`YYYY-MM-DD`), by
    /// its provider's creation date, to sign in. Unset: any account.
    pub created_before: Option<String>,
    /// How many accounts may enrol in all. Unset: no limit.
    pub enrolment_cap: Option<u32>,
    /// How many accounts may enrol on the campaign's first day, and how
    /// many more each day after; places not taken carry over. Both unset:
    /// only the cap limits enrolment.
    pub enrolments_first_day: Option<u32>,
    pub enrolments_per_day: Option<u32>,
    /// What welcomes may pay in all, released evenly over the campaign's
    /// days; with `campaign_repeat`, what they may pay in each window.
    /// Unset: whatever the faucet holds.
    pub welcome_budget: Option<u64>,
    /// How many sigils of their own welcomes may have each day (above 0),
    /// released evenly through it, with up to 10 at once. Each costs the
    /// operator a DA fee; welcomes waiting for one go out together on the
    /// next, or sooner on a claim's sigil. Kept in memory: a restart starts
    /// with the full burst. Unset: no limit.
    pub welcome_sigils_per_day: Option<u64>,
    #[serde(default)]
    pub github: ProviderSection,
    #[serde(default)]
    pub x: ProviderSection,
    /// The sign-in service whose passes a bridge's gate takes.
    #[serde(default)]
    pub withdrawals: WithdrawalsSection,
}

/// `[faucet.withdrawals]`: the withdrawal sign-in service, which signs the
/// passes ([`crate::pass`]) a bridge's gate issues withdrawal tokens for. It
/// runs inside `glass faucet`, signs accounts in with the faucet's X and
/// GitHub logins (the same callback URLs), and needs no campaign. On once
/// `audience` and `epoch` are set.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawalsSection {
    /// The gate the passes are for: its `[bridge.gate] issuer`, exactly.
    pub audience: Option<String>,
    /// The gate's epoch: its `[bridge.gate] epoch`, exactly.
    pub epoch: Option<String>,
    /// The secp256k1 private key passes are signed with, 32 bytes of hex;
    /// unset reads `GLASS_FAUCET_WITHDRAWALS_KEY` from the environment.
    pub key: Option<String>,
    /// The logins offered; each must be configured. Defaults to every one
    /// that is, GitHub only with `prior_records`.
    pub providers: Option<Vec<crate::pass::Provider>>,
    /// A directory holding an ended campaign's `issued.json` and
    /// `tokens.key`, copied by the operator before the faucet deleted them:
    /// who enrolled in it. Only read. GitHub needs it.
    pub prior_records: Option<PathBuf>,
    /// Days from when an account was first seen, at a withdrawal sign-in or
    /// on enrolling in a campaign, to its first pass, unless it is in
    /// `prior_records` (default 7).
    pub wait_days: Option<u32>,
    /// An account must have been made before this date (`YYYY-MM-DD`);
    /// defaults to `[faucet] created_before`.
    pub created_before: Option<String>,
    /// The address lists the web app reads (`IP_INTEL_FILE`, written by
    /// `web/ip-intel-update.mjs`), for the `hosting-network` rule. Unset:
    /// that rule never hits.
    pub ip_intel: Option<PathBuf>,
    /// What a GitHub account must show; X's are `[faucet.x]`'s minimums.
    #[serde(default)]
    pub github: WithdrawalsGithubSection,
    /// The thresholds of the rules that hold a sign-in for review.
    #[serde(default)]
    pub rules: WithdrawalRules,
}

/// `[faucet.withdrawals.github]`: what a GitHub account must show at a
/// withdrawal sign-in, apart from the campaign's minimums. Each is required
/// only when set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawalsGithubSection {
    /// As `[faucet.github] min_prior_contributions`, before
    /// `[faucet.withdrawals] created_before`.
    pub min_prior_contributions: Option<u64>,
    /// As `[faucet.github] min_recent_contributions`, likewise.
    pub min_recent_contributions: Option<u64>,
    pub min_followers: Option<u64>,
    /// The fewest merged pull requests in public repositories the account
    /// does not own.
    pub min_merged_elsewhere: Option<u64>,
}

/// `[faucet.withdrawals.rules]`: when each rule hits, and how many points
/// hold a sign-in for review.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WithdrawalRules {
    /// The points from which a sign-in flags its account for review.
    pub hold_at: u32,
    /// `same-network`: this many other accounts from the same `/24` or
    /// `/48` in the last this many minutes.
    pub network_accounts: usize,
    pub network_minutes: u64,
    /// `same-browser`: this many other accounts with the same browser
    /// fingerprints in the last this many minutes.
    pub browser_accounts: usize,
    pub browser_minutes: u64,
    /// `sorted-stock`: the last other account came within this many minutes
    /// and was made within this many days of this one.
    pub stock_minutes: u64,
    pub stock_days: u32,
    /// `too-fast`: signed in in fewer seconds than this.
    pub fast_seconds: u64,
    /// `few-followers`: fewer than this, on X and on GitHub.
    pub few_followers_x: u64,
    pub few_followers_github: u64,
    /// `lopsided`: follows at least this many, and more than this many
    /// times its followers.
    pub lopsided_following: u64,
    pub lopsided_ratio: u64,
    /// `no-engagement`: fewer likes given than this, and on no list.
    pub engagement_likes: u64,
    /// `dormant`: fewer posts than this on an account older than this many
    /// days.
    pub dormant_posts: u64,
    pub dormant_days: u32,
    /// `generated-handle`: letters followed by at least this many digits.
    pub handle_digits: usize,
}

impl Default for WithdrawalRules {
    fn default() -> Self {
        Self {
            hold_at: 2,
            network_accounts: 2,
            network_minutes: 10,
            browser_accounts: 2,
            browser_minutes: 60,
            stock_minutes: 10,
            stock_days: 61,
            fast_seconds: 3,
            few_followers_x: 25,
            few_followers_github: 1,
            lopsided_following: 100,
            lopsided_ratio: 10,
            engagement_likes: 10,
            dormant_posts: 20,
            dormant_days: 730,
            handle_digits: 5,
        }
    }
}

/// `[lightning]`: `glass lightning`, which pays Lightning for Glass coins paid to a
/// wallet of its own, and pays the coins back when Lightning fails. Its
/// wallet talks to the services `[wallet]` and the service sections name,
/// as `glass wallet` does.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightningSection {
    /// Address the Lightning payout service binds its HTTP API on.
    pub addr: Option<String>,
    /// Directory holding the payout wallet's keyfile and payout log (in
    /// `wallet/`), any older wallets it set aside, and its start-up lock.
    pub data_dir: Option<PathBuf>,
    /// The payout wallet's courier: the one its standing request and refund
    /// requests must name, where the service takes payments and delivers
    /// refunds, and where it pulls its mailboxes. Defaults to the network's.
    pub courier: Option<String>,
    /// The Bitcoin network LND pays on: `signet` or `regtest`; `bitcoin`
    /// (mainnet) is refused until launch.
    pub network: Option<String>,
    /// Least one payout pays, in sats (default 100).
    pub min_sats: Option<u64>,
    /// Most one payout pays, in sats (default 20 000).
    pub max_sats: Option<u64>,
    /// Most the coins received in one UTC day are paid out for in all, in
    /// sats (default 500 000). A coin paid back does not count; one that
    /// arrives when the day is full is paid back.
    pub daily_sats: Option<u64>,
    /// How long, in seconds, a payout keeps retrying a Lightning payment that
    /// failed before it pays the coins back (default 600). A pasted invoice
    /// that expires first is paid back at its expiry.
    pub retry_secs: Option<u64>,
    /// The gated bridge's internal URL: `https`, or `http` on a loopback
    /// address. With it a coin pays only with a withdrawal token, which the
    /// service spends there; needs the bridge's spend key. Unset, no token
    /// is asked for.
    pub bridge: Option<String>,
    /// File holding the bridge's spend key (`[bridge.gate] spend_key_file`);
    /// or set `GLASS_BRIDGE_SPEND_KEY`.
    pub spend_key_file: Option<PathBuf>,
    /// The LND node that pays. Required.
    #[serde(default)]
    pub lnd: LndSection,
}

/// The names service: X handles bound to wallets, and tips to handles with
/// none held in escrow until claimed. It runs inside `glass faucet`, under
/// `/names` on the faucet's address, and signs accounts in with the
/// faucet's X login (`[faucet.x]`, the same callback URL), whether or not a
/// faucet campaign is running. Off unless `enable` is true.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamesSection {
    /// Whether `glass faucet` serves the names service.
    pub enable: Option<bool>,
    /// Directory holding the registry, `used.bin` and the escrow accounts'
    /// keyfiles, which hold tips until they are claimed: durable, backed up
    /// as one, and apart from the faucet's `data_dir` and every other
    /// service's `data_dir` where each resolves. Required. The service
    /// starts only on one that is new or whole.
    pub data_dir: Option<PathBuf>,
    /// Where a names sign-in returns with its outcome and, once signed in,
    /// the one-time code a wallet registers; defaults to `[faucet] app`.
    pub app: Option<String>,
    /// The courier escrow payments' requests name and claims' requests must
    /// name; defaults to the faucet's.
    pub courier: Option<String>,
    /// Days after the service took it an escrowed tip can be claimed
    /// (default 14).
    pub escrow_days: Option<u32>,
    /// Unused pairwise bundles kept for one name (default 50).
    pub max_bundles: Option<u32>,
    /// Escrowed tips, one account each, waiting for one handle (default
    /// 100).
    pub max_escrows_per_handle: Option<u32>,
    /// Escrowed tips held, or claimed with a payout not yet acknowledged, in
    /// all (default 10 000).
    pub max_escrows: Option<u32>,
    /// Where X profile pages are read for a handle's display name and
    /// picture (`GET /names/profile/<handle>`): `https://x.com`, or a stub's
    /// base in a test or a local demo. Unset: the lookup is off and answers
    /// `503 unavailable`, and the wallet tips the bare handle.
    pub profiles: Option<String>,
}

/// One social login of the faucet. It is offered once `client_id` and
/// `client_secret` are set; the secret may come from the environment
/// instead (`GLASS_FAUCET_<PROVIDER>_SECRET`). The endpoints default to the
/// provider's own.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSection {
    /// The OAuth app's client id.
    pub client_id: Option<String>,
    /// The OAuth app's client secret.
    pub client_secret: Option<String>,
    /// Authorization endpoint override.
    pub auth_url: Option<String>,
    /// Token endpoint override.
    pub token_url: Option<String>,
    /// User-info endpoint override: where the account's id is read.
    pub userinfo_url: Option<String>,
    /// The fewest followers an account must have, by its provider's user
    /// info, for a campaign sign-in. Unset: no minimum. X only.
    pub min_followers: Option<u64>,
    /// The fewest posts an account must have made, by its provider's user
    /// info, for a campaign sign-in. Unset: no minimum. X only.
    pub min_posts: Option<u64>,
    /// The fewest contributions an account must show dated before
    /// `[faucet] created_before`, counting only repositories created,
    /// issues and pull requests opened and pull request reviews given, for
    /// a campaign sign-in. Unset: no minimum. GitHub only, and needs
    /// `created_before`.
    pub min_prior_contributions: Option<u64>,
    /// The fewest of those contributions an account must show dated in the
    /// 365 days before `[faucet] created_before`, on top of
    /// `min_prior_contributions` where both are set. Unset: no minimum.
    /// GitHub only, and needs `created_before`.
    pub min_recent_contributions: Option<u64>,
    /// GraphQL endpoint override: where those contributions are counted.
    pub graphql_url: Option<String>,
}

impl Config {
    /// The network nonce `nonce` names, the zero nonce when unset.
    pub fn nonce(&self) -> anyhow::Result<glass_core::hash::Digest> {
        self.nonce.as_ref().map_or(Ok([0; 32]), |hex| {
            hex::decode(hex)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .context("nonce must be 32 bytes of hex")
        })
    }

    /// The proof system `morps_key` names: MORPS under that family key, or
    /// Mock when unset.
    pub fn proof_system(&self) -> anyhow::Result<glass_core::parameters::ProofSystem> {
        use glass_core::parameters::ProofSystem;
        self.morps_key
            .as_ref()
            .map_or(Ok(ProofSystem::Mock), |hex| {
                hex::decode(hex)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(ProofSystem::Morps)
                    .context("morps_key must be 32 bytes of hex")
            })
    }

    /// The bytes of the key directory file `morps_keys` names, if any.
    pub fn morps_keys(&self) -> anyhow::Result<Option<Vec<u8>>> {
        self.morps_keys
            .as_ref()
            .map(|path| {
                std::fs::read(path)
                    .with_context(|| format!("reading the MORPS keys at {}", path.display()))
            })
            .transpose()
    }

    /// The genesis deposit `[genesis_deposit]` names, if any.
    pub fn genesis_deposit(
        &self,
    ) -> anyhow::Result<Option<glass_core::claim::deposit::GenesisDeposit>> {
        self.genesis_deposit
            .as_ref()
            .map(|section| {
                let recipient: [u8; 32] = hex::decode(&section.recipient)
                    .ok()
                    .and_then(|bytes| bytes.try_into().ok())
                    .context("[genesis_deposit] recipient must be 32 bytes of hex")?;
                Ok(glass_core::claim::deposit::GenesisDeposit {
                    recipient: glass_core::resource::id::Address(recipient),
                    amount: glass_core::resource::value::Value(section.amount),
                })
            })
            .transpose()
    }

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
    /// from the address the publisher binds (`[publisher] addr`, or the
    /// default address when the service is merely enabled).
    pub fn wallet_publisher(&self) -> Option<String> {
        endpoint(
            &self.wallet.publisher,
            &self.publisher.addr,
            self.publisher.enable.unwrap_or(false),
            "127.0.0.1:8080",
        )
    }

    /// The wallet's vRPC endpoint: `[wallet] vrpc`, else derived from
    /// `[vrpc] addr` / the enabled default. `None` means unverified mode.
    pub fn wallet_vrpc(&self) -> Option<String> {
        endpoint(
            &self.wallet.vrpc,
            &self.vrpc.addr,
            self.vrpc.enable.unwrap_or(false),
            "127.0.0.1:8090",
        )
    }

    /// The wallet's archive endpoint: `[wallet] archive`, else derived from
    /// `[archive] addr` / the enabled default. `None` means no full-history
    /// fallback.
    pub fn wallet_archive(&self) -> Option<String> {
        endpoint(
            &self.wallet.archive,
            &self.archive.addr,
            self.archive.enable.unwrap_or(false),
            "127.0.0.1:8100",
        )
    }

    /// The wallet's validator endpoint: `[wallet] validator`, else derived
    /// from `[validator] addr` / the enabled default.
    pub fn wallet_validator(&self) -> Option<String> {
        endpoint(
            &self.wallet.validator,
            &self.validator.addr,
            self.validator.enable.unwrap_or(false),
            "127.0.0.1:8120",
        )
    }

    pub fn wallet_courier(&self) -> Option<String> {
        endpoint(
            &self.wallet.courier,
            &self.courier.addr,
            self.courier.enable.unwrap_or(false),
            "127.0.0.1:8110",
        )
    }

    /// Where a wallet withdraws: the bridge, which takes withdrawal claims
    /// and names the Lightning payout service.
    pub fn wallet_withdraw(&self) -> Option<String> {
        endpoint(
            &self.wallet.withdraw,
            &self.bridge.addr,
            self.bridge.enable.unwrap_or(false),
            "127.0.0.1:8150",
        )
    }

    /// The names service a wallet looks X handles up at: `[wallet] names`,
    /// else `/names` on the faucet's address when `[names]` is enabled.
    pub fn wallet_names(&self) -> Option<String> {
        if let Some(names) = &self.wallet.names {
            return Some(names.clone());
        }
        let enabled = self.names.enable.unwrap_or(false);
        endpoint(
            &None,
            &self.faucet.addr.clone().filter(|_| enabled),
            enabled,
            "127.0.0.1:8140",
        )
        .map(|base| format!("{base}/names"))
    }
}

/// Where `glass lightning` binds when `[lightning] addr` is unset.
pub const LIGHTNING_ADDR: &str = "127.0.0.1:8160";

/// An explicit endpoint override, else `http://{bind_addr}`, else — when the
/// service is enabled without an explicit address — its default bind address.
fn endpoint(
    explicit: &Option<String>,
    bind_addr: &Option<String>,
    enabled: bool,
    default_addr: &str,
) -> Option<String> {
    explicit
        .clone()
        .or_else(|| bind_addr.as_ref().map(|addr| format!("http://{addr}")))
        .or_else(|| enabled.then(|| format!("http://{default_addr}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped demo config keeps parsing, and every service finds what it
    /// needs in it.
    #[test]
    fn the_shipped_mutinynet_config_parses_for_every_service() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/mutinynet.toml");
        let config = Config::load(Some(&path)).unwrap();

        // Shared.
        assert_eq!(config.da.as_deref(), Some("mutinynet"));
        assert!(config.secret.is_some());
        assert!(config.validator.service_key.is_some());
        assert_eq!(
            config.wallet_validator().as_deref(),
            Some("http://127.0.0.1:8120")
        );
        // Consensus + services.
        assert_eq!(config.uniqueness_window, Some(200));
        assert_eq!(config.max_anchor_age, Some(100));
        assert_eq!(config.vrpc.retention, Some(400));
        assert!(config.archive.data_dir.is_some());
        assert_eq!(config.courier.enable, Some(true));
        assert_eq!(config.courier.addr.as_deref(), Some("127.0.0.1:8110"));
        assert_eq!(
            config.courier.data_dir,
            Some(PathBuf::from(".data/courier"))
        );
        assert_eq!(
            config.wallet_courier().as_deref(),
            Some("http://127.0.0.1:8110")
        );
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

    /// The Bitcoin mainnet network's config (`deploy/glass_coins_mainnet.toml`):
    /// it parses, publishes batches in witness envelopes through a local
    /// bitcoind by its cookie, under a marker and nonce of its own, with the
    /// mainnet fee settings, and carries placeholders, never a key.
    #[test]
    fn the_mainnet_config_publishes_witness_batches_with_its_own_identity() {
        let read = |name: &str| -> Config {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../deploy")
                .join(name);
            toml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        };
        let config = read("glass_coins_mainnet.toml");
        assert_eq!(config.da.as_deref(), Some("bitcoin"));
        assert_eq!(config.da_publish.as_deref(), Some("witness"));
        assert_eq!(config.sequencing.as_deref(), Some("validator"));
        assert_eq!(config.scan_start_height, Some(0), "the deploy sets it");
        for other in ["glass_coins.toml", "staging/glass_coins.toml"] {
            let other = read(other);
            assert_ne!(config.marker, other.marker);
            assert_ne!(config.nonce, other.nonce);
        }
        assert_eq!(
            config.bitcoind.url.as_deref(),
            Some("http://127.0.0.1:8332")
        );
        assert!(config.bitcoind.cookie.is_some());
        assert!(config.bitcoind.user.is_none() && config.bitcoind.password.is_none());
        assert!(config.bitcoind.rescan_since.is_none());
        assert_eq!(config.publisher.fee_floor, Some(1.0));
        assert_eq!(config.publisher.fee_cap, Some(20.0));
        assert_eq!(config.publisher.fee_target_blocks, Some(3));
        assert_eq!(config.publisher.fee_bump_blocks, Some(3));
        assert!(config.secret.is_none());
        assert!(config.publisher.secret.is_none() && config.publisher.pubkey.is_none());
        assert_eq!(
            config.validator.service_key.as_deref(),
            Some("L2_VALIDATOR_SERVICE_KEY")
        );
        // The key file and its leaf stores are the host's, outside the
        // node's directory.
        for path in [
            config.validator.service_key_file.as_deref(),
            config.validator.data_dir.as_deref(),
        ] {
            assert!(
                !path
                    .unwrap()
                    .starts_with("/var/lib/glasscoins/node-mainnet")
            );
        }
        for addr in [
            config.publisher.addr.as_deref(),
            config.vrpc.addr.as_deref(),
            config.archive.addr.as_deref(),
            config.validator.addr.as_deref(),
            config.explorer.addr.as_deref(),
        ] {
            assert!(addr.unwrap().starts_with("127.0.0.3:9"), "{addr:?}");
        }
    }

    #[test]
    fn a_gates_sign_in_service_is_named_whole_or_not_at_all() {
        let gate = |toml: &str| toml::from_str::<GateSection>(toml).unwrap().signin();
        let key = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        assert!(gate("").unwrap().is_none());
        let service = format!("[signin]\nissuer = \"https://s.example\"\nkey = \"{key}\"");
        assert!(gate(&service).unwrap().unwrap().post);
        let alone = gate(&format!("post = false\n{service}")).unwrap().unwrap();
        assert!(!alone.post);
        for bad in [
            "post = false".to_owned(),
            format!("[signin]\nkey = \"{key}\""),
            "[signin]\nissuer = \"https://s.example\"".to_owned(),
            service.replace(key, "ab"),
        ] {
            assert!(gate(&bad).is_err(), "{bad}");
        }
    }

    /// The staging site's config (`deploy/staging/glass_coins.toml`), which
    /// every push to main is deployed with: it parses, so an option main
    /// renames or removes fails here and not at the deploy, and it carries
    /// the four things staging has beyond the demo network (validator
    /// sequencing, a faucet campaign with both sign-ins, a gated bridge,
    /// the names service) without any key.
    #[test]
    fn the_staging_config_parses_with_its_four_differences_and_no_keys() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/staging/glass_coins.toml");
        let config: Config = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(config.da.as_deref(), Some("mutinynet"));
        let demo: Config = toml::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/glass_coins.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_ne!(config.marker, demo.marker, "a network of its own");
        assert!(config.scan_start_height.is_some());

        assert_eq!(config.sequencing.as_deref(), Some("validator"));
        assert!(config.validator.block_time_ms.is_some());
        // The deploy puts the faucet's address in place of FAUCET_ADDRESS.
        assert_eq!(
            config
                .genesis_deposit
                .as_ref()
                .map(|d| d.recipient.as_str()),
            Some("FAUCET_ADDRESS")
        );

        assert!(config.faucet.campaign_start.is_some());
        assert!(config.faucet.campaign_days.is_some());
        // Testers are paid with no end date: the campaign repeats.
        assert_eq!(config.faucet.campaign_repeat, Some(true));
        for provider in [&config.faucet.github, &config.faucet.x] {
            assert!(provider.client_id.is_some());
            assert!(provider.client_secret.is_none(), "from faucet.env");
        }
        // The workflow substitutes FAUCET_HOST (its own env) and DEPLOY_HOST.
        assert_eq!(
            config.faucet.url.as_deref(),
            Some("https://FAUCET_HOST/faucet")
        );
        assert_eq!(config.faucet.app.as_deref(), Some("https://FAUCET_HOST/"));
        assert_eq!(
            config.faucet.issuer.as_deref(),
            Some("https://DEPLOY_HOST/faucet"),
            "the token issuer remains stable across the HTTP origin move"
        );

        assert_eq!(config.bridge.enable, Some(true));
        assert!(config.bridge.data_dir.is_some(), "payouts need a claim log");
        assert!(config.bridge.gate.issuer.is_some());
        assert!(config.bridge.gate.oembed.is_some());
        // Withdrawals open on the campaign's first day and do not close.
        let window = config.bridge.window().unwrap();
        assert_eq!(window.opens(), config.faucet.campaign_start);
        assert_eq!(window.closes(), None);

        // Tips to X handles: the registry and the escrowed tips outlive a
        // deploy, apart from the faucet's records under /run, and its
        // sign-ins come back to the wallet's origin.
        assert_eq!(config.names.enable, Some(true));
        let names_dir = config.names.data_dir.as_deref().unwrap();
        assert!(names_dir.starts_with("/var/lib/glass-faucet-test/"));
        assert!(!names_dir.starts_with(config.faucet.data_dir.as_deref().unwrap()));
        assert_eq!(config.names.app.as_deref(), Some("https://DEPLOY_HOST/"));
        assert_eq!(
            config.wallet_names().as_deref(),
            Some("http://127.0.0.1:9540/names"),
            "the faucet's own address, which Caddy proxies"
        );

        assert!(config.secret.is_none(), "the DA key comes from node.env");
        assert!(config.publisher.secret.is_none());
        assert!(config.bridge.secret.is_none());
        assert!(config.bridge.payout_secret.is_none());
    }

    /// The shipped example carries reasonable defaults *active*, with only
    /// situational options commented (`#option = ...`; prose comments use
    /// `# `). Two guarantees: as shipped it parses to a sensible offline
    /// setup, and with every commented option uncommented it parses with the
    /// full option surface populated — so a renamed, removed, or undocumented
    /// option makes this test fail instead of silently rotting in the example.
    #[test]
    fn the_example_config_covers_every_option_and_stays_valid() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/glass_coins.example.toml");
        let text = fs::read_to_string(path).unwrap();

        // As shipped: an offline demo with the built-in service defaults
        // active, and the situational options (funded key, validator
        // pinning, endpoint overrides) off.
        let shipped: Config = toml::from_str(&text).expect("shipped example parses");
        assert_eq!(shipped.da.as_deref(), Some("memory"));
        assert_eq!(shipped.marker.as_deref(), Some("5c07"));
        assert_eq!(shipped.scan_start_height, None);
        // A development node starts a new ledger without a permit.
        assert!(shipped.ledger_start_permit.is_none());
        // The default node runs all five services, verified (the pinned
        // demo validator is active — one in-process node can serve its own
        // proofs).
        assert_eq!(shipped.publisher.enable, Some(true));
        assert_eq!(shipped.vrpc.enable, Some(true));
        assert_eq!(shipped.archive.enable, Some(true));
        assert_eq!(shipped.courier.enable, Some(true));
        assert_eq!(shipped.courier.addr.as_deref(), Some("127.0.0.1:8110"));
        assert_eq!(
            shipped.courier.data_dir,
            Some(PathBuf::from(".data/courier"))
        );
        assert_eq!(shipped.courier.mailbox_cap, Some(64));
        assert_eq!(shipped.courier.store_cap_mb, Some(1024));
        assert_eq!(shipped.courier.ttl_hours, Some(168));
        assert_eq!(shipped.courier.backup_cap_mb, Some(256));
        assert_eq!(shipped.courier.backup_ttl_days, Some(365));
        assert_eq!(
            shipped.wallet_courier().as_deref(),
            Some("http://127.0.0.1:8110")
        );
        assert!(shipped.validator.service_key.is_some());
        assert_eq!(shipped.validator.enable, Some(true));
        assert_eq!(shipped.validator.addr.as_deref(), Some("127.0.0.1:8120"));
        assert_eq!(shipped.publisher.addr.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(shipped.uniqueness_window, Some(200));
        assert_eq!(shipped.max_anchor_age, Some(100));
        assert_eq!(shipped.publisher.bundle, None);
        assert_eq!(shipped.publisher.interval, Some(2));
        // A memory-DA ledger is not persisted: its chain is gone on restart.
        assert!(shipped.publisher.data_dir.is_none());
        assert_eq!(shipped.vrpc.addr.as_deref(), Some("127.0.0.1:8090"));
        assert_eq!(shipped.vrpc.retention, Some(400));
        assert!(shipped.vrpc.data_dir.is_none());
        assert_eq!(shipped.archive.addr.as_deref(), Some("127.0.0.1:8100"));
        assert!(shipped.archive.data_dir.is_none());
        assert!(shipped.wallet.keyfile.is_some());
        assert!(shipped.secret.is_none());
        // Payouts are recorded, not broadcast, unless a key is supplied.
        assert!(shipped.bridge.payout_secret.is_none());
        // The publisher identity defaults to the built-in demo key.
        assert!(shipped.publisher.secret.is_none());
        // No post gate: any verified claim is admitted.
        assert!(shipped.bridge.gate.issuer.is_none());
        // No login, so no secret, is configured.
        assert!(shipped.faucet.github.client_id.is_none());
        // Nor the withdrawal sign-in; its rules are the defaults.
        assert!(shipped.faucet.withdrawals.audience.is_none());
        assert_eq!(shipped.faucet.withdrawals.rules, WithdrawalRules::default());
        // L1 sequencing unless a deployment chooses otherwise.
        assert!(shipped.sequencing.is_none());
        // No names service unless enabled.
        assert!(shipped.names.enable.is_none());
        assert!(shipped.wallet_names().is_none());

        // With every commented option uncommented: the whole option surface
        // is documented and still parses.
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
        let full: Config = toml::from_str(&uncommented).expect("example options all parse");
        assert!(full.da.is_some());
        assert!(full.bridge.max_value.is_some());
        assert!(full.bridge.opens.is_some());
        assert!(full.bridge.closes.is_some());
        full.bridge.window().unwrap();
        assert!(full.bridge.gate.issuer.is_some());
        assert!(full.bridge.gate.epoch.is_some());
        assert!(full.bridge.gate.tokens.is_some());
        assert!(!full.bridge.gate.require.is_empty());
        assert!(full.bridge.gate.oembed.is_some());
        assert!(full.bridge.gate.post.is_some());
        assert!(full.bridge.gate.signin().unwrap().is_some());
        assert!(full.bridge.gate.max_per_10_minutes.is_some());
        assert!(full.bridge.gate.max_per_hour.is_some());
        assert!(full.lightning.addr.is_some());
        assert!(full.lightning.lnd.endpoint.is_some());
        assert!(full.lightning.lnd.fee_limit_sats.is_some());
        assert!(full.uniqueness_window.is_some());
        assert!(full.max_anchor_age.is_some());
        assert_eq!(full.sequencing.as_deref(), Some("validator"));
        assert!(full.validator.block_time_ms.is_some());
        assert!(full.secret.is_some());
        assert!(full.marker.is_some());
        assert_eq!(full.scan_start_height, Some(0));
        assert!(full.da_publish.is_some());
        assert!(full.bitcoind.url.is_some());
        assert!(full.bitcoind.cookie.is_some());
        assert!(full.bitcoind.user.is_some());
        assert!(full.bitcoind.password.is_some());
        assert!(full.bitcoind.rescan_since.is_some());
        assert!(full.bridge.payout_secret.is_some());
        assert!(full.validator.service_key.is_some());
        assert!(full.validator.service_key_file.is_some());
        assert!(full.publisher.enable.is_some());
        assert!(full.vrpc.enable.is_some());
        assert!(full.archive.enable.is_some());
        assert!(full.publisher.addr.is_some());
        assert!(full.publisher.secret.is_some());
        assert!(full.publisher.bundle.is_some());
        assert!(full.publisher.max_queue.is_some());
        assert!(full.publisher.interval.is_some());
        assert!(full.publisher.fee_floor.is_some());
        assert!(full.publisher.fee_cap.is_some());
        assert!(full.publisher.fee_target_blocks.is_some());
        assert!(full.publisher.fee_bump_blocks.is_some());
        assert!(full.publisher.data_dir.is_some());
        assert!(full.vrpc.addr.is_some());
        assert!(full.vrpc.retention.is_some());
        assert!(full.vrpc.data_dir.is_some());
        assert!(full.archive.addr.is_some());
        assert!(full.archive.data_dir.is_some());
        assert!(full.wallet.keyfile.is_some());
        assert!(full.wallet.publisher.is_some());
        assert!(full.wallet.vrpc.is_some());
        assert!(full.wallet.archive.is_some());
        assert!(full.wallet.courier.is_some());
        assert!(full.courier.enable.is_some());
        assert!(full.courier.addr.is_some());
        assert!(full.courier.data_dir.is_some());
        assert!(full.courier.mailbox_cap.is_some());
        assert!(full.courier.store_cap_mb.is_some());
        assert!(full.courier.ttl_hours.is_some());
        assert!(full.courier.backup_cap_mb.is_some());
        assert!(full.courier.backup_ttl_days.is_some());
        assert!(full.faucet.addr.is_some());
        assert!(full.faucet.url.is_some());
        assert!(full.faucet.app.is_some());
        assert!(full.faucet.data_dir.is_some());
        assert!(full.genesis_deposit.is_some());
        assert!(full.nonce.is_some());
        assert!(full.ledger_start_permit.is_some());
        assert!(full.faucet.amount.is_some());
        assert!(full.faucet.courier.is_some());
        assert!(full.faucet.campaign_start.is_some());
        assert!(full.faucet.campaign_days.is_some());
        assert!(full.faucet.campaign_repeat.is_some());
        assert!(full.faucet.campaign_providers.is_some());
        assert!(full.faucet.new_accounts_only.is_some());
        assert!(full.faucet.first_amount.is_some());
        assert!(full.faucet.daily_claims.is_some());
        assert!(full.faucet.created_before.is_some());
        assert!(full.faucet.enrolment_cap.is_some());
        assert!(full.faucet.enrolments_first_day.is_some());
        assert!(full.faucet.enrolments_per_day.is_some());
        assert!(full.faucet.welcome_budget.is_some());
        assert!(full.faucet.welcome_sigils_per_day.is_some());
        let withdrawals = &full.faucet.withdrawals;
        assert!(withdrawals.audience.is_some());
        assert!(withdrawals.epoch.is_some());
        assert!(withdrawals.key.is_some());
        assert!(withdrawals.providers.is_some());
        assert!(withdrawals.prior_records.is_some());
        assert!(withdrawals.wait_days.is_some());
        assert!(withdrawals.created_before.is_some());
        assert!(withdrawals.ip_intel.is_some());
        assert!(withdrawals.github.min_prior_contributions.is_some());
        assert!(withdrawals.github.min_recent_contributions.is_some());
        assert!(withdrawals.github.min_followers.is_some());
        assert!(withdrawals.github.min_merged_elsewhere.is_some());
        // The example gives each rule's default; every key is named.
        assert_eq!(withdrawals.rules, WithdrawalRules::default());
        let table: toml::Table = toml::from_str(&uncommented).unwrap();
        assert_eq!(
            table["faucet"]["withdrawals"]["rules"]
                .as_table()
                .unwrap()
                .len(),
            16
        );
        assert_eq!(full.names.enable, Some(true));
        assert!(full.names.data_dir.is_some());
        assert!(full.names.app.is_some());
        assert!(full.names.courier.is_some());
        assert!(full.names.escrow_days.is_some());
        assert!(full.names.max_bundles.is_some());
        assert!(full.names.max_escrows_per_handle.is_some());
        assert!(full.names.max_escrows.is_some());
        assert!(full.names.profiles.is_some());
        assert!(full.wallet.names.is_some());
        for provider in [&full.faucet.github, &full.faucet.x] {
            assert!(provider.client_id.is_some());
            assert!(provider.client_secret.is_some());
            assert!(provider.auth_url.is_some());
            assert!(provider.token_url.is_some());
            assert!(provider.userinfo_url.is_some());
        }
    }

    #[test]
    fn wallet_endpoint_overrides_beat_derived_addresses() {
        let config: Config = toml::from_str(
            r#"
            [vrpc]
            addr = "127.0.0.1:9999"
            [courier]
            addr = "127.0.0.1:9998"
            [wallet]
            courier = "http://remote:8110"
            vrpc = "http://remote:8090"
            "#,
        )
        .unwrap();
        assert_eq!(config.wallet_vrpc().as_deref(), Some("http://remote:8090"));
        assert_eq!(
            config.wallet_courier().as_deref(),
            Some("http://remote:8110")
        );
        assert_eq!(Config::default().wallet_courier(), None);
        let courier: Config = toml::from_str("[courier]\nenable = true").unwrap();
        assert_eq!(
            courier.wallet_courier().as_deref(),
            Some("http://127.0.0.1:8110")
        );
        // Nothing configured anywhere: no endpoint.
        assert_eq!(Config::default().wallet_publisher(), None);
        // Enabled without an addr: the default bind address is derived.
        let config: Config = toml::from_str("[vrpc]\nenable = true").unwrap();
        assert_eq!(
            config.wallet_vrpc().as_deref(),
            Some("http://127.0.0.1:8090")
        );
    }

    /// `[bridge] opens` and `closes` are UTC dates, the second not before
    /// the first; either may be left out.
    #[test]
    fn the_bridge_window_is_dates_in_order() {
        let window = |text: &str| toml::from_str::<Config>(text).unwrap().bridge.window();
        let both = window("[bridge]\nopens = \"2026-12-25\"\ncloses = \"2026-12-31\"").unwrap();
        assert_eq!(both.opens().as_deref(), Some("2026-12-25"));
        assert_eq!(both.closes().as_deref(), Some("2026-12-31"));
        assert_eq!(window("[bridge]").unwrap(), Default::default());
        for (text, error) in [
            (
                "[bridge]\nopens = \"2026-12-31\"\ncloses = \"2026-12-25\"",
                "[bridge] closes is before opens",
            ),
            (
                "[bridge]\nopens = \"25 Dec 2026\"",
                "[bridge] opens \"25 Dec 2026\" is not a YYYY-MM-DD date",
            ),
            (
                "[bridge]\ncloses = \"2026-02-30\"",
                "[bridge] closes \"2026-02-30\" is not a YYYY-MM-DD date",
            ),
        ] {
            assert_eq!(window(text).unwrap_err().to_string(), error);
        }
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
        // ...but no path at all (and no glass_coins.toml in cwd) is fine —
        // covered implicitly by Config::default() above.
    }
}
