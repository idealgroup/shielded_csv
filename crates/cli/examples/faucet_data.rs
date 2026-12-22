//! Request data for `load/faucet.js` that k6 cannot make: payment requests,
//! which a wallet signs, and faucet tokens, which a wallet blinds and
//! unblinds under the day keys a running faucet publishes.
//!
//! ```sh
//! cargo run --release -p glass-cli --example faucet_data -- --config node.toml --faucet http://127.0.0.1:18140 <out-dir>
//! ```
//!
//! Run it once the faucet is up (`load/profile.sh` does with `FAUCET=1`):
//! it reads `/status` for the faucet's issuer name, today and day keys. Each
//! row is a wallet of its own, made offline at the network's genesis root
//! as a new browser wallet is, its requests naming the faucet's courier.
//! Writes, as JSON arrays:
//!
//! - `welcomes.json`: `--welcomes` encoded payment requests, one per new
//!   wallet, for `POST /welcome`;
//! - `signins.json`: `--signins` rows `[login, all]`, a wallet's token
//!   requests in hex: for the keys a sign-in today asks for
//!   (`/login/github?tokens=`) and for every key published (`POST /tokens`);
//! - `redeems.json`: `--redeems` rows `[token, request]`: accounts this
//!   signs in itself, at the mock provider as users `--first-user` and up,
//!   each with its unblinded first token and its own request to pay;
//! - `welcome-mailboxes.json` and `redeem-mailboxes.json`: the courier
//!   mailbox (hex) each welcome and redeem request is paid at, row by row,
//!   where `load/profile.sh` looks for each accepted row's delivery.
//!
//! None of this is written into a dataset to reuse: the faucet's day keys
//! are new with every faucet.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use clap::Parser;
use glass_cli::wallet::NetworkArgs;
use glass_node::config::Config;
use glass_wallet::Wallet;
use glass_wallet::faucet_tokens::{self, DayKey};
use glass_wallet::request::PaymentRequest;
use rand::SeedableRng;
use rand::rngs::StdRng;
use reqwest::header;

/// The login the tokens are asked for: the mock provider stands in for it.
const SLOT: &str = "github";
/// Sign-ins under way at once while making `redeems.json`.
const PARALLEL: usize = 16;

#[derive(Parser)]
struct Args {
    out: PathBuf,
    /// The node and faucet config: the network, and `[faucet] courier`.
    #[arg(long, default_value = "load/node.toml")]
    config: PathBuf,
    /// The faucet's public API.
    #[arg(long)]
    faucet: String,
    #[arg(long, default_value_t = 20_000)]
    welcomes: u64,
    #[arg(long, default_value_t = 2_000)]
    signins: u64,
    #[arg(long, default_value_t = 200)]
    redeems: u64,
    /// The mock provider's user id of the first account signed in here;
    /// k6 signs in others.
    #[arg(long, default_value_t = 1_000_000)]
    first_user: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

/// What the faucet's `/status` says a wallet needs.
struct Keys {
    issuer: String,
    today: u32,
    /// Every day key published, and those a sign-in today asks for: the
    /// first token's (day 0) and the days after today.
    published: Vec<DayKey>,
    mine: Vec<DayKey>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let file = Config::load(Some(&args.config))?;
    let network = NetworkArgs::default().network(&file)?;
    let courier = file
        .faucet
        .courier
        .clone()
        .or(network.courier.clone())
        .context("no courier: set [faucet] courier")?;
    let window = network.consensus.uniqueness_window;
    let genesis = network.genesis();
    let chain = network.chain;
    let network_id = network.id();
    // A new wallet's request on its first address, as the app makes one,
    // and the courier mailbox (hex) it is paid at.
    let wallet = move |n: u64| {
        let mut rng = StdRng::seed_from_u64(args.seed << 40 | n);
        let mut wallet =
            Wallet::generate_at_with_window(&mut rng, genesis, window).on_network(network_id);
        wallet.new_address();
        // Read back as the faucet reads it, so a request it would refuse
        // fails here rather than as `400 request` under load.
        let request = wallet
            .signed_request(chain, 0, Some(courier.clone()), None, None)
            .and_then(|r| r.encode())
            .and_then(|r| {
                PaymentRequest::parse(&r, chain, network_id)
                    .map(|parsed| (r, hex::encode(parsed.mailbox().0)))
            })
            .map_err(|e| anyhow::anyhow!("{e:?}"));
        (wallet, request)
    };
    fs::create_dir_all(&args.out)?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let faucet = args.faucet.trim_end_matches('/').to_owned();

    // Rows are independent: spread them over the cores.
    let started = Instant::now();
    let rows = |count: u64, base: u64, row: &(dyn Fn(u64) -> anyhow::Result<String> + Sync)| {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()) as u64;
        std::thread::scope(|scope| {
            let parts: Vec<_> = (0..threads)
                .map(|t| {
                    scope.spawn(move || {
                        (t..count)
                            .step_by(threads as usize)
                            .map(|n| Ok((n, row(base + n)?)))
                            .collect::<anyhow::Result<Vec<_>>>()
                    })
                })
                .collect();
            let mut all = Vec::with_capacity(count as usize);
            for part in parts {
                all.extend(part.join().expect("a generator thread panicked")?);
            }
            all.sort_by_key(|(n, _)| *n);
            anyhow::Ok(format!(
                "[{}]",
                all.into_iter()
                    .map(|(_, row)| row)
                    .collect::<Vec<_>>()
                    .join(",")
            ))
        })
    };
    let welcomes = rows(args.welcomes, 0, &|n| {
        Ok(serde_json::to_string(&wallet(n).1?)?)
    })?;
    let (welcomes, mailboxes): (Vec<String>, Vec<String>) =
        serde_json::from_str::<Vec<(String, String)>>(&welcomes)?
            .into_iter()
            .unzip();
    fs::write(
        args.out.join("welcomes.json"),
        serde_json::to_string(&welcomes)?,
    )?;
    fs::write(
        args.out.join("welcome-mailboxes.json"),
        serde_json::to_string(&mailboxes)?,
    )?;
    let made_welcomes = started.elapsed();

    // The rest are for the faucet's keys of today.
    let keys = Arc::new(keys(&http, &faucet).await?);

    let started = Instant::now();
    let signins = rows(args.signins, 1 << 32, &|n| {
        let (wallet, _) = wallet(n);
        let key = wallet.faucet_token_key();
        let login = faucet_tokens::requests(&key, &keys.issuer, SLOT, &keys.mine)?;
        let all = faucet_tokens::requests(&key, &keys.issuer, SLOT, &keys.published)?;
        Ok(serde_json::to_string(&[
            hex::encode(login),
            hex::encode(all),
        ])?)
    })?;
    fs::write(args.out.join("signins.json"), signins)?;
    let made_signins = started.elapsed();

    // Signed in here, through the faucet and the mock provider, as k6 does.
    let started = Instant::now();
    let mut redeems = Vec::with_capacity(args.redeems as usize);
    let mut set = tokio::task::JoinSet::new();
    for n in 0..args.redeems {
        if set.len() >= PARALLEL
            && let Some(done) = set.join_next().await
        {
            redeems.push(done??);
        }
        let (wallet, request) = wallet(2 << 32 | n);
        let (request, mailbox) = request?;
        let (http, faucet, keys) = (http.clone(), faucet.clone(), keys.clone());
        let user = args.first_user + n;
        set.spawn(async move {
            let token = sign_in(&http, &faucet, &keys, &wallet, user).await?;
            anyhow::Ok((n, serde_json::to_string(&[token, request])?, mailbox))
        });
    }
    while let Some(done) = set.join_next().await {
        redeems.push(done??);
    }
    redeems.sort_by_key(|(n, _, _)| *n);
    let (redeems, mailboxes): (Vec<_>, Vec<_>) = redeems
        .into_iter()
        .map(|(_, row, mailbox)| (row, mailbox))
        .unzip();
    fs::write(
        args.out.join("redeems.json"),
        format!("[{}]", redeems.join(",")),
    )?;
    fs::write(
        args.out.join("redeem-mailboxes.json"),
        serde_json::to_string(&mailboxes)?,
    )?;
    println!(
        "faucet data: {} welcome requests in {:.1} s, {} sign-ins' token requests in {:.1} s, \
         {} accounts signed in and their first tokens in {:.1} s",
        args.welcomes,
        made_welcomes.as_secs_f64(),
        args.signins,
        made_signins.as_secs_f64(),
        args.redeems,
        started.elapsed().as_secs_f64(),
    );
    Ok(())
}

async fn keys(http: &reqwest::Client, faucet: &str) -> anyhow::Result<Keys> {
    let status: serde_json::Value = serde_json::from_slice(
        &http
            .get(format!("{faucet}/status"))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?,
    )?;
    let issuer = status["issuer"].as_str().context("no issuer")?.to_owned();
    let today = status["today"].as_u64().context("no day")? as u32;
    let published: Vec<DayKey> = serde_json::from_value(status["token_keys"].clone())?;
    if published.is_empty() {
        bail!("the faucet publishes no token keys: is its campaign running?");
    }
    let mine = published
        .iter()
        .filter(|key| key.day == 0 || key.day > today)
        .cloned()
        .collect();
    Ok(Keys {
        issuer,
        today,
        published,
        mine,
    })
}

/// Sign `wallet` in as the mock provider's `user`; its first token.
async fn sign_in(
    http: &reqwest::Client,
    faucet: &str,
    keys: &Keys,
    wallet: &Wallet,
    user: u64,
) -> anyhow::Result<String> {
    let key = wallet.faucet_token_key();
    let login = faucet_tokens::requests(&key, &keys.issuer, SLOT, &keys.mine)?;
    let all = faucet_tokens::requests(&key, &keys.issuer, SLOT, &keys.published)?;
    let location = |response: &reqwest::Response| -> anyhow::Result<String> {
        if !response.status().is_redirection() {
            bail!("expected a redirect, got {}", response.status());
        }
        Ok(response.headers()[header::LOCATION].to_str()?.to_owned())
    };
    let response = http
        .get(format!(
            "{faucet}/login/{SLOT}?tokens={}&first={}",
            hex::encode(login),
            keys.today
        ))
        .header("sec-fetch-site", "same-origin")
        .send()
        .await?;
    let authorize = location(&response)?;
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned();
    let callback = location(&http.get(format!("{authorize}&user={user}")).send().await?)?;
    let back = location(
        &http
            .get(callback)
            .header(header::COOKIE, cookie)
            .send()
            .await?,
    )?;
    if !back.contains("faucet=issued") {
        bail!("user {user} was not signed in: {back}");
    }
    let body: serde_json::Value = serde_json::from_slice(
        &http
            .post(format!("{faucet}/tokens"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "tokens": hex::encode(all) }).to_string())
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?,
    )?;
    // A record renewed at a raised day-key epoch, after its first token was
    // signed, has its day tokens signed and not its first again: there is
    // no first token to give.
    if body["first"] == false {
        bail!("user {user}'s first token was signed before a new day-key epoch: it is not again");
    }
    let responses = hex::decode(body["tokens"].as_str().context("no tokens")?)?;
    let tokens = faucet_tokens::tokens(&key, &keys.issuer, SLOT, &keys.mine, &responses)?;
    tokens
        .into_iter()
        .find(|token| token.day == 0)
        .map(|token| token.token)
        .context("no first token")
}
