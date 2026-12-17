//! Floods and capacity runs against a node's HTTP services, for `load/`.
//!
//! An attack scenario runs `--conns` attackers for `--duration` seconds while
//! a canary acts as a legitimate wallet beside them (status reads, a proof
//! request, a sigil submission, a courier delivery and its signed pickup) and
//! measures what the flood did to it. `users` instead ramps simulated users
//! paying each other to find how many a node serves at once.
//!
//! ```sh
//! cargo run --release -p shielded-csv-cli --example flood -- <scenario> [options]
//! ```
//!
//! Prints a timeline every five seconds and a table per route at the end;
//! `--out` writes the table as JSON. Exits 1 when a canary route fails more
//! than `--canary-err` of its requests or its p99 exceeds `--canary-p99-ms`,
//! so a flood that harms legitimate clients fails the run, and when the
//! canary or the attack recorded nothing. Valid sigils come
//! from `load_data`'s `sigils.json` (`--data`); see `load/README.md`.

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};
use shielded_csv_core::backup::sign_backup;
use shielded_csv_core::courier::{
    PublicUrl, Purpose, authorization, envelope_info, mailbox_message, open, sign,
};
use shielded_csv_core::hash::ZERO_DIGEST;
use shielded_csv_core::resource::id::{IDSeed, MailboxOpening, PrivateKey};
use shielded_csv_core::transaction::Transaction;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Scenario {
    /// The canary alone: the numbers every attack is compared with.
    Baseline,
    /// Connections that send nothing, held and reopened (fd exhaustion).
    Idle,
    /// Request heads sent a header line every 5 s.
    Slowloris,
    /// A complete head announcing a 512 KiB body, then 64 bytes a second.
    SlowBody,
    /// 1 KiB posts to the canary's own mailbox: the victim cannot be paid.
    MailboxSpam,
    /// 512 KiB posts to fresh mailboxes until the store cap refuses everyone.
    StoreFill,
    /// 1 MiB first backups under fresh keys until the backup cap is reached.
    BackupFill,
    /// `POST /list` with 256 valid signed entries: 256 verifications and 256
    /// sealed lists per request.
    ListAmplify,
    /// Signed mailbox reads with a valid opening and a wrong signature.
    AuthJunk,
    /// `POST /tx` of random bytes, 1 KiB to 2 MiB.
    TxJunk,
    /// `POST /tx` of well-formed sigils whose signature is another sigil's.
    TxBadSig,
    /// `POST /tx` of valid sigils as fast as accepted, to fill the queue.
    TxQueue,
    /// Range and consistency proofs from the oldest root, on vRPC and archive.
    ProofFlood,
    /// The explorer's largest pages and the pending list.
    ExplorerFlood,
    /// GETs of `--url` (the web app, the faucet, a proxy).
    Get,
    /// Simulated users paying each other, at each of `--levels`.
    Users,
    /// Submit `--count` sigils from `--first-sigil` and wait until they are
    /// published: the chain the proof routes need.
    Seed,
}

#[derive(Parser)]
struct Args {
    #[arg(value_enum)]
    scenario: Scenario,
    /// Seconds an attack runs.
    #[arg(long, default_value_t = 30)]
    duration: u64,
    /// Attackers (each one connection or one request in flight).
    #[arg(long, default_value_t = 64)]
    conns: usize,
    /// Source addresses the attackers (or `users`) are spread over:
    /// 127.0.0.2 and up. Through a proxy on this host each is a client IP of
    /// its own; the canary, which stands for many legitimate wallets, spreads
    /// its requests over 127.0.1.1 to 127.0.1.32.
    #[arg(long, default_value_t = 1)]
    source_ips: usize,
    /// Reach every service through the proxy at this URL, under the paths
    /// `deploy/Caddyfile` gives them (`/publisher`, `/courier`, ...),
    /// instead of the per-service options.
    #[arg(long)]
    base: Option<String>,
    #[arg(long, default_value = "http://127.0.0.1:18080")]
    publisher: String,
    #[arg(long, default_value = "http://127.0.0.1:18090")]
    vrpc: String,
    #[arg(long, default_value = "http://127.0.0.1:18100")]
    archive: String,
    /// The courier's `[courier] url`, which signatures cover.
    #[arg(long, default_value = "http://127.0.0.1:18110")]
    courier: String,
    #[arg(long, default_value = "http://127.0.0.1:18120")]
    validator: String,
    #[arg(long, default_value = "http://127.0.0.1:18130")]
    explorer: String,
    /// The URL `get` floods, or the base URL `idle`, `slowloris` and
    /// `slow-body` connect to (default: the courier).
    #[arg(long)]
    url: Option<String>,
    /// `load_data`'s output, for valid sigils.
    #[arg(long, default_value = "load/runs/data")]
    data: PathBuf,
    /// The first sigil of sigils.json to use (`seed.js` takes the first 3000).
    #[arg(long, default_value_t = 5000)]
    first_sigil: usize,
    /// The network's request prefix: `rscsv` on the memory DA, else `tscsv`.
    #[arg(long, default_value = "rscsv")]
    hrp: String,
    #[arg(long, default_value_t = 250)]
    canary_p99_ms: u64,
    #[arg(long, default_value_t = 0.01)]
    canary_err: f64,
    /// Users at each level of `users`.
    #[arg(long, default_value = "10,50,100,250")]
    levels: String,
    /// Seconds each level of `users` starts payments for.
    #[arg(long, default_value_t = 30)]
    step_secs: u64,
    /// Pause between one user's payments, in milliseconds.
    #[arg(long, default_value_t = 1000)]
    think_ms: u64,
    /// Sigils `seed` submits.
    #[arg(long, default_value_t = 3000)]
    count: usize,
    /// Write the result table here as JSON.
    #[arg(long)]
    out: Option<PathBuf>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn random<const N: usize>() -> [u8; N] {
    rand::random()
}

/// Latencies and outcomes by route name.
#[derive(Default)]
struct Stats {
    routes: Mutex<BTreeMap<String, Route>>,
    /// Sockets the connection attacks hold open now.
    open_sockets: AtomicUsize,
    /// Whether an attack could not run (or stopped short), which fails the
    /// run: it measured nothing.
    unrun: AtomicBool,
}

#[derive(Default)]
struct Route {
    micros: Vec<u64>,
    /// Canary ticks missed while a check stalled, all failed.
    missed: u64,
    failed: u64,
    outcomes: BTreeMap<String, u64>,
    /// Since the last timeline line.
    window: Vec<u64>,
    window_failed: u64,
}

impl Stats {
    fn record(&self, name: &str, elapsed: Duration, outcome: &str, ok: bool) {
        let micros = elapsed.as_micros() as u64;
        let mut routes = self.routes.lock().unwrap();
        let route = routes.entry(name.to_string()).or_default();
        route.micros.push(micros);
        route.window.push(micros);
        *route.outcomes.entry(outcome.to_string()).or_default() += 1;
        if !ok {
            route.failed += 1;
            route.window_failed += 1;
        }
    }

    fn miss(&self, name: &str, ticks: u64) {
        if ticks == 0 {
            return;
        }
        let mut routes = self.routes.lock().unwrap();
        let route = routes.entry(name.to_string()).or_default();
        route.missed += ticks;
        route.failed += ticks;
        route.window_failed += ticks;
        *route.outcomes.entry("missed tick".to_string()).or_default() += ticks;
    }
}

fn quantile(sorted: &[u64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0
}

/// Send `request`, record it under `name` as ok when its status is in `ok`,
/// and return the status and body.
async fn send(
    stats: &Stats,
    name: &str,
    request: reqwest::RequestBuilder,
    ok: &[u16],
) -> Option<(u16, Vec<u8>)> {
    let start = Instant::now();
    let response = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            let kind = if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connect"
            } else {
                "error"
            };
            stats.record(name, start.elapsed(), kind, false);
            return None;
        }
    };
    let status = response.status().as_u16();
    let body = response.bytes().await.map(|b| b.to_vec());
    let ok = ok.contains(&status) && body.is_ok();
    stats.record(name, start.elapsed(), &status.to_string(), ok);
    if !ok && name.starts_with("canary ") {
        let said = body
            .as_deref()
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        eprintln!("{name}: {status} {}", said.trim());
    }
    Some((status, body.ok()?))
}

/// Someone holding a mailbox: its key and opening.
struct Owner {
    key: PrivateKey,
    opening: MailboxOpening,
}

impl Owner {
    fn new(seed: [u8; 32]) -> Self {
        let key = IDSeed(seed).mailbox_key(0);
        Owner {
            opening: MailboxOpening {
                key: key.derive_pubkey(),
                binding: random(),
            },
            key,
        }
    }

    fn mailbox(&self) -> String {
        hex::encode(self.opening.mailbox().0)
    }

    /// The `Authorization` header for `method` on `route` of the courier.
    fn auth(&self, courier: &PublicUrl, method: &str, route: &str) -> String {
        let t = now();
        let target = format!("{}{route}", courier.prefix);
        let signature = sign(
            &self.key,
            &mailbox_message(&courier.origin, method, &target, t),
        );
        authorization(&self.opening.to_bytes(), t, &signature)
    }

    /// A post body: the opening, then `envelope`.
    fn post_body(&self, envelope: &[u8]) -> Vec<u8> {
        [&self.opening.to_bytes()[..], envelope].concat()
    }
}

struct Ctx {
    args: Args,
    stats: Stats,
    /// For attackers and users, one per source address; the canary has
    /// clients of its own.
    sources: Vec<reqwest::Client>,
    /// The canary's clients, one per address.
    canaries: Vec<reqwest::Client>,
    courier_url: PublicUrl,
    /// Valid signed transactions, handed out once each: the attackers' and
    /// users', and the canary's own, which an attack cannot use up.
    sigils: Vec<Vec<u8>>,
    next_sigil: AtomicUsize,
    canary_sigils: Vec<Vec<u8>>,
    next_canary_sigil: AtomicUsize,
    /// The legitimate wallet's mailbox, also the victim of `mailbox-spam`.
    canary: Owner,
    /// Oldest and newest root the explorer lists, when the chain has two.
    roots: Option<(String, String)>,
    attack_requests: AtomicU64,
}

impl Ctx {
    /// A canary client, at random.
    fn canary_http(&self) -> &reqwest::Client {
        &self.canaries[rand::random::<u32>() as usize % self.canaries.len()]
    }

    /// Attacker or user `n`'s client.
    fn http(&self, n: usize) -> &reqwest::Client {
        &self.sources[n % self.sources.len()]
    }

    fn sigil(&self) -> Option<&[u8]> {
        let n = self.next_sigil.fetch_add(1, Ordering::Relaxed);
        self.sigils.get(n).map(Vec::as_slice)
    }

    fn canary_sigil(&self) -> Option<&[u8]> {
        let n = self.next_canary_sigil.fetch_add(1, Ordering::Relaxed);
        self.canary_sigils.get(n).map(Vec::as_slice)
    }

    /// Mark the attack as not run, saying why.
    fn unrun(&self, why: &str) {
        eprintln!("{why}");
        self.stats.unrun.store(true, Ordering::Relaxed);
    }

    fn courier(&self, route: &str) -> String {
        format!("{}{route}", self.args.courier)
    }

    /// A signed list of `owner`'s mailbox, opened.
    async fn list(&self, http: &reqwest::Client, name: &str, owner: &Owner) -> Vec<String> {
        let route = format!("/{}", owner.mailbox());
        let request = http.get(self.courier(&route)).header(
            "authorization",
            owner.auth(&self.courier_url, "GET", &route),
        );
        let Some((200, body)) = send(&self.stats, name, request, &[200]).await else {
            return Vec::new();
        };
        let info = envelope_info(&self.args.hrp, Purpose::List, &owner.opening.mailbox());
        let Some(json) = open(&owner.key, None, &info, &body) else {
            return Vec::new();
        };
        let list: serde_json::Value = serde_json::from_slice(&json).unwrap_or_default();
        list["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["id"].as_str().map(String::from))
            .collect()
    }

    /// Fetch and delete each entry of `owner`'s mailbox.
    async fn drain(&self, http: &reqwest::Client, prefix: &str, owner: &Owner) {
        for id in self.list(http, &format!("{prefix} list"), owner).await {
            let route = format!("/{}/{id}", owner.mailbox());
            let auth = owner.auth(&self.courier_url, "GET", &route);
            let request = http.get(self.courier(&route)).header("authorization", auth);
            send(&self.stats, &format!("{prefix} fetch"), request, &[200]).await;
            let auth = owner.auth(&self.courier_url, "DELETE", &route);
            let request = http
                .delete(self.courier(&route))
                .header("authorization", auth);
            send(&self.stats, &format!("{prefix} delete"), request, &[204]).await;
        }
    }
}

/// What the canary asks.
#[derive(Clone, Copy)]
enum Check {
    Get(&'static str, fn(&Ctx) -> String),
    /// A proof a wallet asks for: a range from the oldest root when the chain
    /// has one, else non-inclusion at the tip.
    Proof,
    /// Its own wallet paying: a sigil submission.
    Submit,
    /// A delivery to its mailbox and the signed pickup.
    Courier,
}

impl Check {
    fn name(&self) -> &'static str {
        match self {
            Check::Get(name, _) => name,
            Check::Proof => "canary vrpc proof",
            Check::Submit => "canary submit",
            Check::Courier => "canary courier post",
        }
    }
}

/// Ask `check` every `period` until `until`. A check that stalls beyond
/// `--canary-p99-ms` also counts the ticks it missed past that as failed, so
/// a long stall is not one slow sample among many.
async fn check(ctx: Arc<Ctx>, check: Check, period: Duration, until: Instant) {
    while Instant::now() < until {
        let start = Instant::now();
        match check {
            Check::Get(name, url) => {
                send(&ctx.stats, name, ctx.canary_http().get(url(&ctx)), &[200]).await;
            }
            Check::Proof => {
                let nullifier = hex::encode(random::<32>());
                let url = match &ctx.roots {
                    Some((oldest, _)) => {
                        format!("{}/non-inclusion-range/{nullifier}/{oldest}", ctx.args.vrpc)
                    }
                    None => format!("{}/non-inclusion/{nullifier}", ctx.args.vrpc),
                };
                send(&ctx.stats, check.name(), ctx.canary_http().get(url), &[200]).await;
            }
            Check::Submit => match ctx.canary_sigil() {
                Some(tx) => {
                    let request = ctx
                        .canary_http()
                        .post(format!("{}/tx", ctx.args.publisher))
                        .body(tx.to_vec());
                    send(&ctx.stats, check.name(), request, &[200]).await;
                }
                None => ctx
                    .stats
                    .record(check.name(), Duration::ZERO, "no sigil", false),
            },
            Check::Courier => {
                let route = format!("/{}", ctx.canary.mailbox());
                let body = ctx.canary.post_body(&random::<1024>());
                let request = ctx.canary_http().post(ctx.courier(&route)).body(body);
                send(&ctx.stats, check.name(), request, &[201]).await;
                ctx.drain(ctx.canary_http(), "canary courier", &ctx.canary)
                    .await;
            }
        }
        let elapsed = start.elapsed();
        let stalled = elapsed.saturating_sub(Duration::from_millis(ctx.args.canary_p99_ms));
        ctx.stats.miss(
            check.name(),
            (stalled.as_micros() / period.as_micros()) as u64,
        );
        tokio::time::sleep(period.saturating_sub(elapsed)).await;
    }
}

/// The legitimate client: each check on its own clock, so a stalled service
/// does not slow the sampling of the others.
async fn canary(ctx: Arc<Ctx>, until: Instant) {
    let ms = Duration::from_millis;
    let checks = [
        (
            Check::Get("canary publisher status", |c| {
                format!("{}/status", c.args.publisher)
            }),
            ms(100),
        ),
        (
            Check::Get("canary validator status", |c| {
                format!("{}/status", c.args.validator)
            }),
            ms(100),
        ),
        (
            Check::Get("canary archive tip", |c| format!("{}/tip", c.args.archive)),
            ms(100),
        ),
        (
            Check::Get("canary explorer blocks", |c| {
                format!("{}/blocks?limit=5", c.args.explorer)
            }),
            ms(100),
        ),
        (
            Check::Get("canary courier health", |c| c.courier("/health")),
            ms(100),
        ),
        (Check::Proof, ms(100)),
        (Check::Submit, ms(500)),
        (Check::Courier, ms(200)),
    ];
    let tasks: Vec<_> = checks
        .into_iter()
        .map(|(c, period)| tokio::spawn(check(ctx.clone(), c, period, until)))
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}

/// One line every five seconds: the attack's rate and the canary's state.
async fn timeline(ctx: Arc<Ctx>, start: Instant, until: Instant) {
    let mut last = 0;
    while Instant::now() < until {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let total = ctx.attack_requests.load(Ordering::Relaxed);
        let mut line = format!(
            "t={:>3}s attack {:>6}/s",
            start.elapsed().as_secs(),
            (total - last) / 5
        );
        last = total;
        let sockets = ctx.stats.open_sockets.load(Ordering::Relaxed);
        if sockets > 0 {
            line += &format!(" sockets {sockets}");
        }
        let mut routes = ctx.stats.routes.lock().unwrap();
        for (name, route) in routes.iter_mut() {
            let Some(short) = name.strip_prefix("canary ") else {
                continue;
            };
            route.window.sort_unstable();
            line += &format!(" | {short} p99 {:.0}ms", quantile(&route.window, 0.99));
            if route.window_failed > 0 {
                line += &format!(" FAILED {}", route.window_failed);
            }
            route.window.clear();
            route.window_failed = 0;
        }
        eprintln!("{line}");
    }
}

/// The source address of attacker or user `n`: 127.0.0.2 and up, over
/// `--source-ips` addresses.
fn source(n: usize) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(
        u32::from(Ipv4Addr::new(127, 0, 0, 2)) + n as u32,
    ))
}

/// A base URL's `host:port`.
fn authority(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap();
    if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    }
}

/// Hold a socket that sends `head` and then `drip` every `period`, reopening
/// it whenever the server closes it, until `until`.
async fn hold(
    ctx: &Ctx,
    n: usize,
    name: &str,
    head: &[u8],
    drip: &[u8],
    period: Duration,
    until: Instant,
) {
    let authority = authority(ctx.args.url.as_deref().unwrap_or(&ctx.args.courier));
    let target = tokio::net::lookup_host(&authority)
        .await
        .unwrap()
        .next()
        .unwrap();
    while Instant::now() < until {
        let start = Instant::now();
        let socket = TcpSocket::new_v4().unwrap();
        let address = source(n % ctx.args.source_ips.max(1));
        let connected = match socket.bind(SocketAddr::new(address, 0)) {
            Ok(()) => socket.connect(target).await,
            Err(e) => Err(e),
        };
        let Ok(mut socket) = connected else {
            ctx.stats.record(name, start.elapsed(), "connect", false);
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        ctx.stats.open_sockets.fetch_add(1, Ordering::Relaxed);
        ctx.attack_requests.fetch_add(1, Ordering::Relaxed);
        let _ = socket.write_all(head).await;
        let mut buf = [0u8; 1024];
        let outcome = loop {
            let wait = period.min(until.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                break "held to the end";
            }
            match tokio::time::timeout(wait, socket.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => break "closed by server",
                Ok(Ok(_)) => break "answered",
                Err(_) if drip.is_empty() => {}
                Err(_) => {
                    if socket.write_all(drip).await.is_err() {
                        break "closed by server";
                    }
                }
            }
        };
        ctx.stats.open_sockets.fetch_sub(1, Ordering::Relaxed);
        ctx.stats.record(name, start.elapsed(), outcome, true);
    }
}

/// 256 openings with signatures over `POST /list` at one time: valid for the
/// courier's five-minute window.
fn list_body(ctx: &Ctx, owners: &[Owner]) -> Vec<u8> {
    let t = now();
    let target = format!("{}/list", ctx.courier_url.prefix);
    let message = mailbox_message(&ctx.courier_url.origin, "POST", &target, t);
    let mut body = t.to_be_bytes().to_vec();
    for owner in owners {
        body.extend_from_slice(&owner.opening.to_bytes());
        body.extend_from_slice(&sign(&owner.key, &message).0.serialize());
    }
    body
}

/// One attacker's loop for `scenario` until `until`.
async fn attack(ctx: Arc<Ctx>, n: usize, until: Instant) {
    let a = &ctx.args;
    let mailbox = ctx.canary.mailbox();
    let prefix = &ctx.courier_url.prefix;
    let http = ctx.http(n);
    let count = || ctx.attack_requests.fetch_add(1, Ordering::Relaxed);
    match a.scenario {
        Scenario::Baseline | Scenario::Users | Scenario::Seed => {}
        Scenario::Idle => {
            hold(
                &ctx,
                n,
                "attack idle",
                b"",
                b"",
                Duration::from_secs(5),
                until,
            )
            .await
        }
        Scenario::Slowloris => {
            let head = format!("GET {prefix}/health HTTP/1.1\r\nHost: flood\r\n");
            hold(
                &ctx,
                n,
                "attack slowloris",
                head.as_bytes(),
                b"X-a: b\r\n",
                Duration::from_secs(5),
                until,
            )
            .await
        }
        Scenario::SlowBody => {
            let head = format!(
                "POST {prefix}/{mailbox} HTTP/1.1\r\nHost: flood\r\nContent-Length: 524288\r\n\r\n"
            );
            let mut start = ctx.canary.opening.to_bytes().to_vec();
            start.extend_from_slice(&[0; 64]);
            let head = [head.as_bytes(), &start].concat();
            hold(
                &ctx,
                n,
                "attack slow-body",
                &head,
                &[0; 64],
                Duration::from_secs(1),
                until,
            )
            .await
        }
        Scenario::MailboxSpam => {
            while Instant::now() < until {
                count();
                let body = ctx.canary.post_body(&random::<1024>());
                let request = http.post(ctx.courier(&format!("/{mailbox}"))).body(body);
                send(
                    &ctx.stats,
                    "attack POST victim mailbox",
                    request,
                    &[201, 507],
                )
                .await;
            }
        }
        Scenario::StoreFill => {
            // Halved on each `store full` down to one byte (charged 4 KiB),
            // so the slack a large post leaves is filled too.
            let mut size = 512 * 1024 - 64;
            'mailboxes: while Instant::now() < until {
                let owner = Owner::new(random());
                let route = format!("/{}", owner.mailbox());
                for i in 0..64u32 {
                    if Instant::now() >= until {
                        break 'mailboxes;
                    }
                    count();
                    let mut envelope = vec![0x5a; size.max(4)];
                    envelope[..4].copy_from_slice(&i.to_be_bytes());
                    envelope.truncate(size);
                    let request = http
                        .post(ctx.courier(&route))
                        .body(owner.post_body(&envelope));
                    let name = "attack POST store fill";
                    if let Some((507, body)) = send(&ctx.stats, name, request, &[201, 507]).await {
                        if body.starts_with(b"store full") {
                            size = (size / 2).max(1);
                        }
                        continue 'mailboxes;
                    }
                }
            }
        }
        Scenario::BackupFill => {
            let backup = vec![0xb0; 1024 * 1024];
            while Instant::now() < until {
                count();
                let key = IDSeed(random()).backup_key();
                let route = format!("/backup/{}", hex::encode(key.derive_pubkey().to_bytes()));
                let signature = sign_backup(&key, &ctx.courier_url.origin, &ZERO_DIGEST, &backup);
                let body = [&ZERO_DIGEST[..], &signature.0.serialize(), &backup].concat();
                let request = http.put(ctx.courier(&route)).body(body);
                send(&ctx.stats, "attack PUT 1 MiB backup", request, &[204, 507]).await;
            }
        }
        Scenario::ListAmplify => {
            let owners: Vec<Owner> = (0..256).map(|_| Owner::new(random())).collect();
            let mut body = list_body(&ctx, &owners);
            let mut signed_at = Instant::now();
            while Instant::now() < until {
                if signed_at.elapsed() > Duration::from_secs(200) {
                    body = list_body(&ctx, &owners);
                    signed_at = Instant::now();
                }
                count();
                let request = http.post(ctx.courier("/list")).body(body.clone());
                send(&ctx.stats, "attack POST /list x256", request, &[200]).await;
            }
        }
        Scenario::AuthJunk => {
            let route = format!("/{mailbox}");
            while Instant::now() < until {
                count();
                let header = [
                    &ctx.canary.opening.to_bytes()[..],
                    &now().to_be_bytes(),
                    &random::<64>(),
                ]
                .concat();
                let request = http
                    .get(ctx.courier(&route))
                    .header("authorization", format!("Mailbox {}", hex::encode(header)));
                send(&ctx.stats, "attack GET bad signature", request, &[401]).await;
            }
        }
        Scenario::TxJunk => {
            let mut size = 1024 << (n % 12);
            while Instant::now() < until {
                count();
                let body: Vec<u8> = (0..size).map(|_| rand::random()).collect();
                let request = http.post(format!("{}/tx", a.publisher)).body(body);
                send(&ctx.stats, "attack POST /tx junk", request, &[400, 413]).await;
                size = (size * 2).min(2 << 20);
            }
        }
        Scenario::TxBadSig => {
            // Refused sigils stay unspent, so the last thousand of the pool
            // serve again and again, leaving the rest to the canary.
            let pool = &ctx.sigils[ctx.sigils.len().saturating_sub(1000)..];
            if pool.len() < 2 {
                return ctx.unrun("tx-bad-sig needs two sigils or more: run load_data");
            }
            let mut i = n;
            while Instant::now() < until {
                let mut tx = Transaction::from_bytes(&pool[i % pool.len()]).unwrap();
                tx.sigil.sig = Transaction::from_bytes(&pool[(i + 1) % pool.len()])
                    .unwrap()
                    .sigil
                    .sig;
                i += 1;
                count();
                let request = http.post(format!("{}/tx", a.publisher)).body(tx.to_bytes());
                send(&ctx.stats, "attack POST /tx bad signature", request, &[400]).await;
            }
        }
        Scenario::TxQueue => {
            // A refused sigil is sent again: a refusal does not spend it.
            let mut tx = ctx.sigil();
            while Instant::now() < until {
                let Some(body) = tx else {
                    return ctx.unrun("tx-queue ran out of sigils: run load_data with more");
                };
                count();
                let request = http.post(format!("{}/tx", a.publisher)).body(body.to_vec());
                let name = "attack POST /tx valid";
                if let Some((200, _)) = send(&ctx.stats, name, request, &[200, 429]).await {
                    tx = ctx.sigil();
                }
            }
        }
        Scenario::ProofFlood => {
            let Some((oldest, tip)) = &ctx.roots else {
                return ctx.unrun("proof-flood needs a chain of two blocks or more: seed the node");
            };
            let mut i = n;
            while Instant::now() < until {
                count();
                let nullifier = hex::encode(random::<32>());
                let (name, url) = match i % 3 {
                    0 => (
                        "attack vrpc consistency",
                        format!("{}/consistency-roots/{oldest}/{tip}", a.vrpc),
                    ),
                    1 => (
                        "attack archive consistency",
                        format!("{}/consistency-roots/{oldest}/{tip}", a.archive),
                    ),
                    _ => (
                        "attack archive range",
                        format!("{}/non-inclusion-range/{nullifier}/{oldest}", a.archive),
                    ),
                };
                send(&ctx.stats, name, http.get(url), &[200]).await;
                i += 1;
            }
        }
        Scenario::ExplorerFlood => {
            let mut i = n;
            while Instant::now() < until {
                count();
                let (name, url) = match i % 2 {
                    0 => (
                        "attack explorer blocks 100",
                        format!("{}/blocks?limit=100", a.explorer),
                    ),
                    _ => ("attack explorer pending", format!("{}/pending", a.explorer)),
                };
                send(&ctx.stats, name, http.get(url), &[200]).await;
                i += 1;
            }
        }
        Scenario::Get => {
            let url = a.url.clone().expect("`get` needs --url");
            while Instant::now() < until {
                count();
                send(&ctx.stats, "attack GET", http.get(&url), &[200]).await;
            }
        }
    }
}

/// One user at `level`: submit a sigil, hand the payee a pending coin, wait
/// for the sigil to land, hand over the coin proof, then pick up and delete
/// what was delivered to it; repeat until `until`.
async fn user(
    ctx: Arc<Ctx>,
    level: usize,
    index: usize,
    me: Arc<Owner>,
    payee: Arc<Owner>,
    until: Instant,
) {
    let http = ctx.http(index);
    let name = |route: &str| format!("users={level:<4} {route}");
    let payee_route = format!("/{}", payee.mailbox());
    while Instant::now() < until {
        let start = Instant::now();
        let Some(tx) = ctx.sigil() else { return };
        let nullifier = hex::encode(Transaction::from_bytes(tx).unwrap().sigil.nullifier().0);
        let request = http
            .post(format!("{}/tx", ctx.args.publisher))
            .body(tx.to_vec());
        if !matches!(
            send(&ctx.stats, &name("submit"), request, &[200]).await,
            Some((200, _))
        ) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let request = http
            .post(ctx.courier(&payee_route))
            .body(payee.post_body(&random::<4096>()));
        send(&ctx.stats, &name("post pending coin"), request, &[201]).await;

        let waiting = Instant::now();
        let landed = loop {
            let url = format!("{}/publication/{nullifier}", ctx.args.vrpc);
            if let Some((200, _)) =
                send(&ctx.stats, &name("poll landed"), http.get(url), &[200, 404]).await
            {
                break true;
            }
            if waiting.elapsed() > Duration::from_secs(120) {
                break false;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        ctx.stats.record(
            &name("time to land"),
            waiting.elapsed(),
            if landed { "landed" } else { "not in 120 s" },
            landed,
        );
        let proof: Vec<u8> = (0..32 * 1024).map(|_| rand::random()).collect();
        let request = http
            .post(ctx.courier(&payee_route))
            .body(payee.post_body(&proof));
        send(&ctx.stats, &name("post coin proof"), request, &[201]).await;
        ctx.drain(http, &name("courier"), &me).await;
        ctx.stats
            .record(&name("payment"), start.elapsed(), "done", landed);
        tokio::time::sleep(Duration::from_millis(ctx.args.think_ms)).await;
    }
}

async fn seed(ctx: Arc<Ctx>) -> anyhow::Result<()> {
    let count = ctx.args.count.min(ctx.sigils.len());
    let workers: Vec<_> = (0..ctx.args.conns.min(8))
        .map(|_| {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                while ctx.next_sigil.load(Ordering::Relaxed) < count {
                    let Some(tx) = ctx.sigil() else { return };
                    let request = ctx
                        .http(0)
                        .post(format!("{}/tx", ctx.args.publisher))
                        .body(tx.to_vec());
                    send(&ctx.stats, "seed submit", request, &[200]).await;
                }
            })
        })
        .collect();
    for worker in workers {
        worker.await?;
    }
    for _ in 0..600 {
        let pending: serde_json::Value = ctx
            .http(0)
            .get(format!("{}/pending", ctx.args.explorer))
            .send()
            .await?
            .json()
            .await?;
        let idle = pending["queued_count"] == 0 && pending["in_flight"].is_null();
        if idle && roots(&ctx.args, ctx.http(0)).await.is_some() {
            report(&ctx.stats, &ctx.args);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    anyhow::bail!("the publisher did not publish the seeded sigils within 600 s")
}

/// The explorer's oldest and newest roots, if it lists two blocks.
async fn roots(args: &Args, http: &reqwest::Client) -> Option<(String, String)> {
    let blocks: serde_json::Value = http
        .get(format!("{}/blocks?limit=100", args.explorer))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let roots: Vec<&str> = blocks
        .as_array()?
        .iter()
        .filter_map(|b| b["root"].as_str())
        .collect();
    (roots.len() >= 2).then(|| (roots[roots.len() - 1].to_string(), roots[0].to_string()))
}

/// The canary's first rounds before the flood, so its baseline is in the table.
const CANARY_LEAD: Duration = Duration::from_secs(2);

fn report(stats: &Stats, args: &Args) -> bool {
    let routes = stats.routes.lock().unwrap();
    let mut healthy = true;
    let mut json = serde_json::Map::new();
    println!(
        "{:<40} {:>8} {:>7} {:>9} {:>9} {:>9} {:>9}  outcomes",
        "route", "n", "failed", "p50 ms", "p95 ms", "p99 ms", "max ms"
    );
    for (name, route) in routes.iter() {
        let mut sorted = route.micros.clone();
        sorted.sort_unstable();
        let n = sorted.len() as u64 + route.missed;
        let fail_rate = route.failed as f64 / n.max(1) as f64;
        let (p50, p95, p99, max) = (
            quantile(&sorted, 0.5),
            quantile(&sorted, 0.95),
            quantile(&sorted, 0.99),
            quantile(&sorted, 1.0),
        );
        let degraded = name.starts_with("canary ")
            && (fail_rate > args.canary_err || p99 > args.canary_p99_ms as f64);
        healthy &= !degraded;
        let outcomes: Vec<String> = route
            .outcomes
            .iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect();
        println!(
            "{name:<40} {n:>8} {:>6.1}% {p50:>9.1} {p95:>9.1} {p99:>9.1} {max:>9.1}  {}{}",
            fail_rate * 100.0,
            outcomes.join(" "),
            if degraded { "  << DEGRADED" } else { "" }
        );
        json.insert(
            name.clone(),
            serde_json::json!({
                "n": n, "failed": route.failed, "p50_ms": p50, "p95_ms": p95, "p99_ms": p99,
                "max_ms": max, "outcomes": route.outcomes, "degraded": degraded,
            }),
        );
    }
    if let Some(out) = &args.out {
        fs::write(out, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }
    // An attack none of whose connections opened measured nothing.
    let unreached = routes.iter().any(|(name, route)| {
        name.starts_with("attack ") && route.outcomes.keys().all(|k| k == "connect")
    });
    if unreached {
        eprintln!("the attack reached no server: check --base and the service URLs");
    }
    // A run that recorded nothing measured nothing: the canary must have
    // sampled the services, and an attack must have sent something.
    let recorded = |prefix: &str| {
        routes
            .iter()
            .any(|(name, route)| name.starts_with(prefix) && !route.outcomes.is_empty())
    };
    let unsampled = runs_canary(args.scenario) && !recorded("canary ");
    if unsampled {
        eprintln!("the canary recorded no samples: check --duration");
    }
    let idle = is_attack(args.scenario) && !recorded("attack ");
    if idle {
        eprintln!("the attack recorded no requests: check --conns and --duration");
    }
    healthy && !unreached && !unsampled && !idle && !stats.unrun.load(Ordering::Relaxed)
}

/// Whether `scenario` runs the canary: every one but `seed` and `users`.
fn runs_canary(scenario: Scenario) -> bool {
    !matches!(scenario, Scenario::Seed | Scenario::Users)
}

/// Whether `scenario` runs attackers beside the canary.
fn is_attack(scenario: Scenario) -> bool {
    runs_canary(scenario) && scenario != Scenario::Baseline
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = Args::parse();
    // Past 127.0.0.255 the attackers would send as the canary.
    anyhow::ensure!(args.source_ips <= 254, "--source-ips is at most 254");
    // Five posts a second over 32 addresses spend each address's 32 a day
    // to the canary's mailbox in 204 s, and the canary then fails on its own.
    anyhow::ensure!(
        matches!(args.scenario, Scenario::Seed | Scenario::Users) || args.duration <= 200,
        "--duration is at most 200 s: the canary's courier posts would spend their daily budget"
    );
    // Attackers start after the canary's lead, so a shorter run sends nothing.
    anyhow::ensure!(
        !is_attack(args.scenario) || (args.conns > 0 && args.duration > CANARY_LEAD.as_secs()),
        "an attack needs --conns of 1 or more and --duration over {} s",
        CANARY_LEAD.as_secs()
    );
    anyhow::ensure!(
        !runs_canary(args.scenario) || args.duration > 0,
        "--duration must be 1 s or more"
    );
    if let Some(base) = args.base.clone() {
        let base = base.trim_end_matches('/');
        args.publisher = format!("{base}/publisher");
        args.vrpc = format!("{base}/vrpc");
        args.archive = format!("{base}/archive");
        args.courier = format!("{base}/courier");
        args.validator = format!("{base}/validator");
        args.explorer = format!("{base}/explorer-api");
    }
    let mut sigils: Vec<Vec<u8>> = match fs::read(args.data.join("sigils.json")) {
        Ok(json) => serde_json::from_slice::<Vec<[String; 2]>>(&json)?
            .into_iter()
            .skip(args.first_sigil)
            .map(|[_, tx]| hex::decode(tx))
            .collect::<Result<_, _>>()?,
        Err(e) => {
            eprintln!("no sigils ({e}): the canary's submissions fail; run load_data first");
            Vec::new()
        }
    };
    let client = |ip: IpAddr, timeout: u64| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout))
            .local_address(ip)
            .build()
    };
    let sources = (0..args.source_ips.max(1))
        .map(|n| client(source(n), 70))
        .collect::<Result<_, _>>()?;
    let canaries: Vec<_> = (0..32)
        .map(|n| client(Ipv4Addr::new(127, 0, 1, 1 + n).into(), 10))
        .collect::<Result<_, _>>()?;
    let roots = roots(&args, &canaries[0]).await;
    // Two a second for the canary, with room to spare.
    let canary_sigils = match args.scenario {
        Scenario::Seed | Scenario::Users => Vec::new(),
        _ => sigils
            .drain(..sigils.len().min(4 * args.duration as usize + 100))
            .collect(),
    };
    let ctx = Arc::new(Ctx {
        courier_url: PublicUrl::parse(&args.courier).map_err(anyhow::Error::msg)?,
        stats: Stats::default(),
        sources,
        canaries,
        sigils,
        next_sigil: AtomicUsize::new(0),
        canary_sigils,
        next_canary_sigil: AtomicUsize::new(0),
        canary: Owner::new(random()),
        roots,
        attack_requests: AtomicU64::new(0),
        args,
    });

    if ctx.args.scenario == Scenario::Seed {
        return seed(ctx).await;
    }
    if ctx.args.scenario == Scenario::Users {
        let levels: Vec<usize> = ctx
            .args
            .levels
            .split(',')
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        for level in levels {
            eprintln!(
                "users={level}: starting payments for {} s",
                ctx.args.step_secs
            );
            let owners: Vec<Arc<Owner>> =
                (0..level).map(|_| Arc::new(Owner::new(random()))).collect();
            let start = Instant::now();
            let until = start + Duration::from_secs(ctx.args.step_secs);
            let tasks: Vec<_> = (0..level)
                .map(|i| {
                    tokio::spawn(user(
                        ctx.clone(),
                        level,
                        i,
                        owners[i].clone(),
                        owners[(i + 1) % level].clone(),
                        until,
                    ))
                })
                .collect();
            for task in tasks {
                task.await?;
            }
            let routes = ctx.stats.routes.lock().unwrap();
            let payments = routes
                .get(&format!("users={level:<4} payment"))
                .map_or(0, |r| r.micros.len());
            let secs = start.elapsed().as_secs_f64();
            eprintln!(
                "users={level}: {payments} payments in {secs:.0} s, {:.1}/s",
                payments as f64 / secs
            );
        }
        report(&ctx.stats, &ctx.args);
        return Ok(());
    }

    let start = Instant::now();
    let until = start + Duration::from_secs(ctx.args.duration);
    let mut tasks = vec![
        tokio::spawn(canary(ctx.clone(), until)),
        tokio::spawn(timeline(ctx.clone(), start, until)),
    ];
    tokio::time::sleep(CANARY_LEAD).await;
    for n in 0..ctx.args.conns {
        tasks.push(tokio::spawn(attack(ctx.clone(), n, until)));
    }
    for task in tasks {
        task.await?;
    }
    let healthy = report(&ctx.stats, &ctx.args);
    if !healthy {
        eprintln!(
            "a canary route degraded beyond --canary-p99-ms / --canary-err, \
             or the run could not measure the attack"
        );
        std::process::exit(1);
    }
    Ok(())
}
