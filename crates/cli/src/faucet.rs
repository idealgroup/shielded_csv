//! `glass faucet`: a wallet run as a service that pays new users.
//!
//! The faucet's wallet is funded once by the network's genesis deposit
//! (`[genesis_deposit]`, `docs/consensus.md`): block 1 pays it, and the
//! faucet credits it with ReceiveDeposit when it first starts, once block 1
//! is served. That amount is all it can pay. The deposit names the faucet's
//! address, so the faucet's wallet is made before the network is configured:
//! `glass faucet address` makes it, bound to the genesis ledger, and prints
//! the address `[genesis_deposit] recipient` takes; then the network starts
//! (`docs/wallet.md`, "Faucet"). The faucet's address and its deposit are
//! public. It pays social logins during one campaign, a fixed
//! run of days (`[faucet] campaign_start`, `campaign_days`), or, with
//! `campaign_repeat`, during one such window after another with no end. An
//! account signs in once and is enrolled for the rest of the campaign (or
//! window): it gets a
//! first token, paid `first_amount` on any day, and a token for each day
//! after the sign-in, paid `amount` on its day. The tokens are issued blind
//! ([`tokens`]), so the faucet cannot tell which login a claim is, and a
//! claim redeems a token with no sign-in. The limit is on the login, the
//! provider and the account's id there, not on the wallet paid. With
//! `[faucet] daily_claims = false`, day tokens are refused as `paused` and
//! kept unspent while first tokens, sign-ins and issuance go on, so daily
//! claims can be stopped and resumed on a running campaign with a restart.
//!
//! ```text
//! GET /status                         { amount, first_amount, daily_claims, balance,
//!                                       providers, issuer, today, campaign, token_keys,
//!                                       places, request, .. }
//! GET /login/{provider}?tokens=T&first=D  to the provider's login, with PKCE and a state
//! GET /callback/{provider}?code&state the provider's answer: put the token requests T, of
//!                                     a sign-in on day D, on record for the account, back
//!                                     to the app with ?faucet=<outcome>
//! POST /tokens { tokens }             the token responses to requests on record
//! POST /redeem { token, request }     spend a token: pay the request
//! ```
//!
//! A login is the OAuth 2.0 authorization-code flow with PKCE (the `oauth2`
//! crate). It starts only from a page of the faucet's own site, as far as
//! the browser's `Sec-Fetch-Site` tells, so a link elsewhere cannot start
//! one for token requests of its choice. The `state` names the login in
//! memory, for ten minutes, and is also set as a cookie, so a callback in
//! another browser than the one that started the login is refused (login
//! CSRF). With `[faucet] created_before`, an account must have been made
//! before that date, by the creation date its provider reports, so an
//! account made for the campaign is not paid. With `min_followers` or
//! `min_posts` in `[faucet.x]`, an account must also show that many
//! followers and posts in X's user info, checked once it has passed the
//! age cutoff, so an empty account made in bulk is turned away
//! (`inactive`, counted in `/status`); user info without a count a set
//! minimum needs fails the sign-in, counted as failed rather than verified.
//! With `min_prior_contributions` in `[faucet.github]` (which needs
//! `created_before`), a GitHub account must show that many contributions
//! dated before the cutoff, counted in one GraphQL query with the user's own
//! token: repositories created, issues and pull requests opened, and pull
//! request reviews given. Commits never count, since GitHub dates a commit
//! by its author date, which can be backdated. With
//! `min_recent_contributions` (which needs `created_before` too), it must
//! also show that many in the 365 days before the cutoff, so an aged
//! account that lay dormant is turned away; that year is over before the
//! campaign, so no later activity counts. Either minimum has the one query
//! read both counts. The query is made only when its answer can matter: not
//! for an account the cutoff turns away, nor outside a campaign window, nor
//! for one already enrolled. Too few of either is `inactive` too; a count GitHub will not give fails the sign-in, counted
//! as failed. Each campaign sign-in the gate answered is logged as one
//! `sign-in record` line ([`SignInRecord`]): the account's creation day, the
//! numbers the gate read and the other counts its user info gave, and where
//! the sign-in came from, by client address, network and a fingerprint of
//! the browser, so an operator can tell a farm from real users, block its
//! network and judge a stricter gate against past sign-ins. It names the
//! account by its numeric id at the provider, so a farm's accounts can be
//! looked up there, and holds the client's address; both are in the log
//! only, and it has no handle, display name, token or wallet. `/status`
//! buckets the gate's numbers alone (`activity`). Enrolment can be limited
//! (`enrolment_cap`, `enrolments_first_day`, `enrolments_per_day`), which
//! bounds what the campaign can pay. When the campaign is over the token
//! secret and the records of who enrolled are deleted. When a repeating
//! campaign's window ends the same happens, and the next window gets a new
//! secret, so its keys, enrolments and limits start afresh and every account
//! signs in again; `<data_dir>/wallet/window.json` names the window (its
//! first day and length) the secret and records on disk are for, so a
//! restart in a later window, or after `campaign_days` changed, or one that
//! finds none named, deletes them first. Windows only move forward: a
//! request that read the day just before midnight, answered once the next
//! window is open, gets no window rather than closing the new one. The payment is the wallet's
//! own `pay`, to the courier the request names, which must be the faucet's
//! courier; it returns once the publisher has accepted the sigil, and a
//! background loop ratchets on it and delivers the proof once it lands.
//! Since a wallet signs one sigil at a time, a claim made while the last
//! payout is still landing waits for it. `/status` also gives the faucet's
//! own `request`, for any amount, on its wallet's first address and its
//! courier, which the same loop pulls from, so coins sent back are paid out
//! again.
//!
//! With `[names] enable`, the faucet also serves the names service under
//! `/names` ([`crate::names`]), whose sign-ins go through the faucet's X
//! login and its callback, kept apart from campaign sign-ins: they take no
//! enrolment and are not held to the campaign's rules.
//!
//! With `[faucet.withdrawals]`, it also serves `GET
//! /withdraw/login/{provider}?code=C`, the sign-in service whose passes a
//! bridge's gate issues withdrawal tokens for ([`withdraw`]), through the
//! same logins and callbacks and with rules and records of its own.
//!
//! With `[faucet] welcome_addr`, the faucet also welcomes new wallets, on a
//! listener of its own that binds only a loopback address, for the wallet
//! app's server on the same host (web/server.js) and nothing public:
//!
//! ```text
//! POST /welcome { request, level }    202 once queued, to be paid welcome_amount
//! POST /welcome-status { request }    exact existing payout identities and
//!                                      whether it is queued; read-only
//! ```
//!
//! The server asks only for a wallet its captcha let be made; the faucet
//! cannot tell who made it, and is told only the proof-of-work level the
//! captcha asked for it. With `[faucet] welcome_budget`, welcomes are
//! paid from that much and no more, released evenly over the campaign's
//! days (with `campaign_repeat`, that much again in each window, with
//! nothing carried over from one window to the next), so they
//! cannot eat into what claims are owed. It pays at most one welcome per recipient
//! address (a previous claim's payout to that address also counts), and bounds
//! the queue's length. Welcomes are paid in batches, many payees on one sigil, each
//! time the wallet can publish. Each sigil costs the operator a fee on
//! Bitcoin, and while the faucet is idle a welcome would go out alone on one
//! of its own. With `[faucet] welcome_sigils_per_day` the standalone welcome
//! sigils are bounded by a token bucket (`SigilBucket`): up to
//! [`WELCOME_SIGIL_BURST`] at once, then that many a day, released evenly.
//! While none is to spare, welcomes wait in the queue, and the next sigil
//! carries all of them (up to [`WELCOME_BATCH`]), whether the bucket's next
//! token or a claim's sigil, which is published anyway and spends none. A
//! batch that makes no coin gives its token back. The bucket is kept in
//! memory only, so a restart starts with the full burst. It bounds sigils,
//! not welcomes: the queue still holds at most [`MAX_WELCOMES`], and a flood
//! faster than the sigils carry it is refused as full once that many wait.
//! A claim takes the first slot when present;
//! the balance reserved for other waiting claims stays available. Welcomes at
//! lower levels go first, with levels 1 to 3 treated equally. Within each
//! rank, earlier arrivals go first. A welcome passed over moves up one level, down to 0,
//! so it reaches level 0 after at most as many batches as its level (10 at
//! most), and from then on waits only behind welcomes that came before it:
//! with at most 1,000 queued and 100 a batch, about 10 more batches. The
//! level does not decide which welcomes are queued: queueing one reserves
//! its share of the budget and balance, first come first served. Once
//! queued, if a claim leaves less than the queue needs, the queue's order
//! decides which are paid first; the rest wait, and are dropped once the
//! faucet can pay none.

pub mod tokens;
mod withdraw;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::extract::{ConnectInfo, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Args;
use oauth2::basic::BasicClient;
use oauth2::url::Url;
use oauth2::{
    AccessToken, AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointNotSet, EndpointSet, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant as RecoveryInstant;

use glass_core::account::BalanceError;
use glass_core::claim::deposit::GenesisDeposit;
use glass_core::date::{date_of_day, day_of_date};
use glass_core::hash::Digest as MailboxDigest;
use glass_core::parameters::NetworkId;
use glass_core::resource::id::Address;
use glass_core::resource::value::Value;
use glass_morps::network::NetworkProver;
use glass_node::config::{Config, FaucetSection, NamesSection, ProviderSection};
use glass_node::rpc::Caller;
use glass_wallet::faucet_tokens::{DAY, DayKey, MAX_TOKENS};
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{DeliveryBatch, Error, Origin, RatchetOutcome, Recipient};
use glass_wallet::storage::{FileStorage, Storage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, Transfer, WalletError, WalletService};

use crate::names::{Names, NamesOutcome};
use crate::wallet::NetworkArgs;
use privacypass::Nonce;
use tokens::{Campaign, Enrolment, Issuer, Kind, Redeemer, Refused, Rejected, Schedule, Secret};

#[derive(Args, Debug)]
pub struct FaucetArgs {
    /// The shared `glass_coins.toml` config file: the faucet reads
    /// `[faucet]` and `[genesis_deposit]`, and its wallet the same as
    /// `glass wallet` does.
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    network: NetworkArgs,
    #[command(subcommand)]
    command: Option<FaucetCommand>,
}

#[derive(clap::Subcommand, Debug)]
enum FaucetCommand {
    /// Make the faucet's wallet in `[faucet] data_dir` if it has none, and
    /// print its address (hex), the `[genesis_deposit] recipient` of the
    /// network it is made for. Run it before that network first starts: the
    /// wallet binds the genesis ledger. A keyfile there that cannot be opened
    /// as this network's current-format wallet is refused and left as it is,
    /// never set aside: it is the wallet the deposit pays.
    Address,
    /// Print the identity (hex) of the network the config names, the one its
    /// wallets check ([`Network::id`]), without opening a wallet. A deploy
    /// compares it with the network a host runs.
    Network,
}

/// How long a claim may wait for the faucet's last payout to land.
const WAIT: Duration = Duration::from_secs(120);
/// How long `POST /redeem` may take before it is answered `503`: the wait
/// for the last payout, and a minute for the payment itself. The claim is
/// not cancelled by it, and its retry finds the token being paid or spent.
const REDEEM_TIMEOUT: Duration = Duration::from_secs(WAIT.as_secs() + 60);
/// How often the faucet asks after its payouts.
const POLL: Duration = Duration::from_secs(5);
/// How long a started login stays valid.
const LOGIN_TTL: Duration = Duration::from_secs(600);
/// How long after the campaign day changes a sign-in may still name the day before as
/// its first: as long as one begun before midnight can be under way.
const FIRST_GRACE: Duration = LOGIN_TTL;
/// The most logins under way at once; a new one beyond it drops the oldest.
const MAX_LOGINS: usize = 10_000;
/// The most welcomes queued; beyond them the faucet refuses more.
pub const MAX_WELCOMES: usize = 1_000;
/// The most welcomes paid on one sigil.
pub const WELCOME_BATCH: usize = 100;
/// With `[faucet] welcome_sigils_per_day`, how many standalone welcome
/// sigils the faucet may publish back to back (`SigilBucket`): enough that
/// a few wallets made close together are each welcomed at once, while a
/// steady stream soon waits for the daily rate and shares a sigil.
pub const WELCOME_SIGIL_BURST: u64 = 10;
/// Bound optional recovery metadata without ever returning a partial target set.
const MAX_PAYMENT_COINS: usize = 10_000;
const COOKIE: &str = "glass_faucet_state";
/// What a names sign-in's OAuth state starts with, ahead of its random
/// part: a campaign sign-in's never does (its state is base64url, which has
/// no `.`). It tells a callback that finds no login for its state (the
/// cookie expired, or another browser's) which app to send the browser
/// back to, the wallet's or the faucet's, and nothing else: both are
/// configured, and the state chooses between them only.
const NAMES_STATE: &str = "names.";
/// What the state of a names sign-in the CLI started
/// ([`NamesLoginQuery::cli`]) starts with instead: so that one whose login is
/// gone still ends at a result page, not at the wallet app. Like
/// [`NAMES_STATE`], it chooses only how a sign-in that issues no code says
/// so; whether a code is shown on a page is the login's own record.
const NAMES_CLI_STATE: &str = "names.cli.";
/// The days a campaign runs, unless the config says.
const CAMPAIGN_DAYS: u32 = 14;

/// A provider's own endpoints and what the faucet asks of it: `user_id` is
/// where its user-info answer holds the account's stable id (a JSON
/// pointer).
struct Defaults {
    name: &'static str,
    auth_url: &'static str,
    token_url: &'static str,
    userinfo_url: &'static str,
    scopes: &'static [&'static str],
    user_id: &'static str,
    /// Where it holds the day the account was made (RFC 3339).
    created: &'static str,
    /// Where it holds the account's current handle.
    handle: &'static str,
    /// Where it holds the account's display name.
    display_name: &'static str,
    /// Where it holds how many followers the account has, if it says:
    /// what `min_followers` is checked against.
    followers: Option<&'static str>,
    /// Where it holds how many posts the account has made, if it says:
    /// what `min_posts` is checked against.
    posts: Option<&'static str>,
    /// What else its user info says of the account, for the sign-in record.
    seen: Seen,
    /// Its GraphQL endpoint, if the faucet counts the account's
    /// contributions there: what `min_prior_contributions` and
    /// `min_recent_contributions` are checked against.
    graphql_url: Option<&'static str>,
    /// The numbers its campaign gate reads, as `/status` buckets them
    /// ([`SignInCount::activity`]) and the sign-in record logs them.
    gate: &'static [Scale],
    /// X takes a confidential client's credentials only in a Basic header;
    /// GitHub only in the body.
    auth_type: AuthType,
    /// Further query parameters its authorization page is sent.
    authorize_params: &'static [(&'static str, &'static str)],
}

/// What a provider's user info says of an account besides what the gate
/// reads, by JSON pointer: put in the sign-in record ([`SignInRecord`]) and
/// used for nothing else. No minimum can be set on it, and an answer without
/// it does not fail the sign-in.
#[derive(Clone, Copy)]
struct Seen {
    /// The day the account last changed (RFC 3339), if the provider says:
    /// the record's `updated`.
    updated: Option<&'static str>,
    /// Counts, each under its key in the record.
    counts: &'static [(&'static str, &'static str)],
    /// The public profile fields, each with the letter that stands for it in
    /// the record's `profile` when it is filled. Empty: no `profile`.
    profile: &'static [(char, &'static str)],
}

const PROVIDERS: [Defaults; 2] = [
    Defaults {
        name: "github",
        auth_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        userinfo_url: "https://api.github.com/user",
        scopes: &[],
        user_id: "/id",
        created: "/created_at",
        handle: "/login",
        display_name: "/name",
        // GitHub's user info has no count of posts, and its followers are
        // only recorded (`seen`): neither can be a minimum.
        followers: None,
        posts: None,
        seen: Seen {
            updated: Some("/updated_at"),
            counts: &[
                ("followers", "/followers"),
                ("following", "/following"),
                ("repos", "/public_repos"),
                ("gists", "/public_gists"),
            ],
            profile: &[
                ('n', "/name"),
                ('c', "/company"),
                ('w', "/blog"),
                ('l', "/location"),
                ('e', "/email"),
                ('b', "/bio"),
                ('t', "/twitter_username"),
            ],
        },
        // Its contributions are counted with the user's own token, under no
        // scope: public activity only.
        graphql_url: Some("https://api.github.com/graphql"),
        gate: &[PRIOR_CONTRIBUTIONS, RECENT_CONTRIBUTIONS],
        auth_type: AuthType::RequestBody,
        // GitHub otherwise passes a browser signed in to an account that
        // already authorised the app straight back with that account, so
        // signing in with another would mean signing out at GitHub first.
        authorize_params: &[("prompt", "select_account")],
    },
    Defaults {
        name: "x",
        auth_url: "https://x.com/i/oauth2/authorize",
        token_url: "https://api.x.com/2/oauth2/token",
        userinfo_url: "https://api.x.com/2/users/me?user.fields=created_at,public_metrics,description,profile_image_url",
        scopes: &["users.read", "tweet.read"],
        user_id: "/data/id",
        created: "/data/created_at",
        handle: "/data/username",
        display_name: "/data/name",
        followers: Some("/data/public_metrics/followers_count"),
        posts: Some("/data/public_metrics/tweet_count"),
        seen: Seen {
            updated: None,
            counts: &[
                ("following", "/data/public_metrics/following_count"),
                ("listed", "/data/public_metrics/listed_count"),
                ("likes", "/data/public_metrics/like_count"),
            ],
            profile: &[],
        },
        graphql_url: None,
        gate: &[FOLLOWERS, POSTS],
        auth_type: AuthType::BasicAuth,
        // X's authorization page documents no account-picker parameter.
        authorize_params: &[],
    },
];

type Client = BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

struct Provider {
    name: &'static str,
    client: Client,
    userinfo_url: String,
    scopes: &'static [&'static str],
    authorize_params: &'static [(&'static str, &'static str)],
    user_id: &'static str,
    created: &'static str,
    handle: &'static str,
    display_name: &'static str,
    /// Where its user info holds the account's follower and post counts,
    /// if it says: read for every campaign sign-in, minimums set or not, so
    /// that the sign-in record has them.
    followers: Option<&'static str>,
    posts: Option<&'static str>,
    /// What else of its user info the sign-in record has.
    seen: Seen,
    /// The numbers its campaign gate reads ([`Defaults::gate`]).
    gate: &'static [Scale],
    /// The followers a campaign sign-in's account must have, if a minimum
    /// is set.
    min_followers: Option<Minimum>,
    /// The posts a campaign sign-in's account must have made, if a
    /// minimum is set.
    min_posts: Option<Minimum>,
    /// The contributions dated before `[faucet] created_before` a campaign
    /// sign-in's account must show, if a minimum is set.
    min_contributions: Option<ContributionMinimums>,
}

/// The contributions an account must show before the faucet's cutoff
/// date, counted at the GraphQL endpoint `url` ([`contributions_query`]).
/// At least one of the minimums is set.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ContributionMinimums {
    url: String,
    /// The fewest since the account was made (`min_prior_contributions`).
    prior: Option<u64>,
    /// The fewest in the year before the cutoff
    /// (`min_recent_contributions`).
    recent: Option<u64>,
}

/// An account's contributions dated before the faucet's cutoff date, both
/// read in one query ([`Faucet::prior_contributions`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Contributed {
    /// All of them since the account was made.
    prior: u64,
    /// Those of the [`CONTRIBUTION_SPAN_DAYS`] days before the cutoff.
    recent: u64,
}

/// A count a provider's user info must show at least `least` of, at the
/// JSON pointer `at`.
#[derive(Debug, Clone, Copy)]
struct Minimum {
    at: &'static str,
    least: u64,
}

impl Provider {
    /// Its authorization page for a login with the PKCE `challenge`, and the
    /// login's `state`: random, after `prefix` ([`NAMES_STATE`] for a names
    /// sign-in, none for a campaign's).
    fn authorize_url(&self, challenge: PkceCodeChallenge, prefix: &str) -> (Url, CsrfToken) {
        let state = || CsrfToken::new(format!("{prefix}{}", CsrfToken::new_random().secret()));
        let mut request = self
            .client
            .authorize_url(state)
            .add_scopes(self.scopes.iter().map(|s| Scope::new(s.to_string())))
            .set_pkce_challenge(challenge);
        for (name, value) in self.authorize_params {
            request = request.add_extra_param(*name, *value);
        }
        request.url()
    }

    /// The account its user-info answer `info` describes: an error only
    /// without an id. Anything else missing, or not of its kind, is not
    /// known.
    fn read_account(&self, info: &serde_json::Value) -> anyhow::Result<Account> {
        let id = match info.pointer(self.user_id) {
            Some(serde_json::Value::String(id)) => id.clone(),
            Some(serde_json::Value::Number(id)) => id.to_string(),
            _ => anyhow::bail!("the user info has no id at {}", self.user_id),
        };
        let text = |at: &str| info.pointer(at).and_then(serde_json::Value::as_str);
        let day = |at: &str| text(at).and_then(day_of_date);
        let count = |at: &str| info.pointer(at).and_then(serde_json::Value::as_u64);
        // Only a date, numbers and fixed letters: none of the provider's own
        // text reaches the record.
        let mut seen = Vec::new();
        if let Some(at) = self.seen.updated {
            seen.push(("updated", day(at).map(date_of_day)));
        }
        for (key, at) in self.seen.counts {
            seen.push((*key, count(at).map(|count| count.to_string())));
        }
        let mut blank = withdraw::blank_x_profile(info);
        if !self.seen.profile.is_empty() {
            let filled: String = self
                .seen
                .profile
                .iter()
                .filter(|(_, at)| text(at).is_some_and(|text| !text.trim().is_empty()))
                .map(|(letter, _)| letter)
                .collect();
            let said = |(_, at): &(char, &str)| info.pointer(at).is_some();
            blank = (self.seen.profile.iter().any(said)).then_some(filled.is_empty());
            let filled = if filled.is_empty() {
                "none".into()
            } else {
                filled
            };
            seen.push(("profile", Some(filled)));
        }
        Ok(Account {
            id,
            created: day(self.created),
            handle: text(self.handle).map(str::to_owned),
            name: text(self.display_name).map(str::to_owned),
            followers: self.followers.and_then(count),
            posts: self.posts.and_then(count),
            seen,
            blank,
        })
    }

    /// Whether `account` shows the activity this provider's minimums ask
    /// of a campaign sign-in (true with none set), or, as `Err`, the count
    /// a set minimum needs that its user info lacks, and where it was
    /// looked for.
    fn active(&self, account: &Account) -> Result<bool, (&'static str, &'static str)> {
        let activity = [
            ("follower count", self.min_followers, account.followers),
            ("post count", self.min_posts, account.posts),
        ];
        let mut active = true;
        for (what, minimum, count) in activity {
            let Some(minimum) = minimum else { continue };
            let count = count.ok_or((what, minimum.at))?;
            active &= count >= minimum.least;
        }
        Ok(active)
    }

    /// Whether `prior`, an account's contributions before the cutoff if
    /// they were counted ([`Faucet::prior_activity`]), meets each of
    /// `min_prior_contributions` and `min_recent_contributions` that is
    /// set: true when they were not counted.
    fn prior_active(&self, prior: Option<Contributed>) -> bool {
        match (&self.min_contributions, prior) {
            (Some(minimums), Some(count)) => {
                minimums.prior.is_none_or(|least| count.prior >= least)
                    && minimums.recent.is_none_or(|least| count.recent >= least)
            }
            _ => true,
        }
    }

    /// The numbers its gate reads, of `account` and its contributions
    /// before the cutoff `prior`, each `None` where it was not read.
    fn gate_numbers(
        &self,
        account: &Account,
        prior: Option<Contributed>,
    ) -> Vec<(&'static Scale, Option<u64>)> {
        self.gate
            .iter()
            .map(|scale| {
                let value = match scale.number {
                    GateNumber::PriorContributions => prior.map(|count| count.prior),
                    GateNumber::RecentContributions => prior.map(|count| count.recent),
                    GateNumber::Followers => account.followers,
                    GateNumber::Posts => account.posts,
                };
                (scale, value)
            })
            .collect()
    }
}

/// A signed-in account, as its provider describes it.
struct Account {
    /// Its stable id there.
    id: String,
    /// The day (since the Unix epoch) it was made, if the provider said.
    created: Option<u32>,
    /// Its current handle, if the provider said.
    handle: Option<String>,
    /// Its display name, if the provider said.
    name: Option<String>,
    /// How many followers it has, if the provider said.
    followers: Option<u64>,
    /// How many posts it has made, if the provider said.
    posts: Option<u64>,
    /// What else its user info says ([`Seen`]), by its key in the sign-in
    /// record and as written there, in the record's order; `None` where the
    /// provider did not say.
    seen: Vec<(&'static str, Option<String>)>,
    /// Whether its public profile looks never filled in, if the provider
    /// said: on X the default picture or no bio, on GitHub no field at all.
    /// For a withdrawal sign-in's rules alone.
    blank: Option<bool>,
}

/// A login under way, by its `state`.
struct Login {
    provider: &'static str,
    kind: LoginKind,
    verifier: PkceCodeVerifier,
    expires: Instant,
}

/// What a login was started for, which its callback finishes.
enum LoginKind {
    /// A campaign sign-in: the wallet's token requests, of a sign-in on
    /// `first`. `names`: a wallet launched it and offers to link the X
    /// account for tips ([`LoginQuery::names`]). `start`: where it was
    /// started from, for the sign-in record.
    Faucet {
        requests: Vec<u8>,
        first: u32,
        names: bool,
        start: SignInStart,
    },
    /// A names sign-in, verifying the account for a one-time code. `cli`:
    /// the CLI started it ([`NamesLoginQuery::cli`]), and it ends at a page
    /// showing the code ([`crate::names::cli_page`]), not at the app.
    Names { cli: bool },
    /// A withdrawal sign-in ([`withdraw`]), for a pass bound to the wallet's
    /// post `code`.
    Withdraw { code: String, start: SignInStart },
}

/// What `GET /login/{provider}` learns of the browser starting a campaign
/// or withdrawal sign-in, held in memory with the login until its callback.
#[derive(Debug, Clone, Copy)]
struct SignInStart {
    addr: Option<IpAddr>,
    /// Fingerprints ([`fingerprint`]) of its `User-Agent` and
    /// `Accept-Language`; the headers themselves are not kept.
    agent: Option<[u8; 4]>,
    lang: Option<[u8; 4]>,
    at: Instant,
}

impl SignInStart {
    fn new(addr: Option<IpAddr>, headers: &HeaderMap, at: Instant) -> Self {
        Self {
            addr,
            agent: fingerprint("agent:", headers, header::USER_AGENT),
            lang: fingerprint("lang:", headers, header::ACCEPT_LANGUAGE),
            at,
        }
    }

    /// The origin of the sign-in whose callback came from `addr` at `now`.
    fn finished(self, addr: Option<IpAddr>, now: Instant) -> SignInOrigin {
        SignInOrigin {
            addr,
            start_addr: self.addr,
            agent: self.agent,
            lang: self.lang,
            secs: now.saturating_duration_since(self.at).as_secs(),
        }
    }
}

/// Where a campaign or withdrawal sign-in came from, as its record has it
/// ([`SignInRecord`]).
#[derive(Debug, Clone, Copy)]
struct SignInOrigin {
    /// The client's address at the callback, if the request had one.
    addr: Option<IpAddr>,
    /// Its address when it started the login.
    start_addr: Option<IpAddr>,
    agent: Option<[u8; 4]>,
    lang: Option<[u8; 4]>,
    /// Whole seconds from the login's start to its callback.
    secs: u64,
}

impl SignInOrigin {
    /// How a sign-in's record ends: the origin, and the account's `id`.
    fn pairs(&self, id: &str) -> [(&'static str, String); 7] {
        [
            ("addr", known(self.addr.map(|addr| addr.to_string()))),
            ("net", known(self.addr.map(network_of))),
            ("start_net", known(self.start_addr.map(network_of))),
            ("agent", known(self.agent.map(hex::encode))),
            ("lang", known(self.lang.map(hex::encode))),
            ("secs", self.secs.to_string()),
            ("id", known(numeric_id(id).map(str::to_owned))),
        ]
    }
}

/// A coarse fingerprint of the request header `name`: the first 4 bytes of
/// the SHA-256 of `tag` immediately followed by the header's value; `None`
/// without the header. It has no key, so that it compares across restarts
/// and an operator can compute it for a header they suspect:
/// `printf 'agent:%s' "$USER_AGENT" | sha256sum | cut -c1-8`.
fn fingerprint(tag: &str, headers: &HeaderMap, name: HeaderName) -> Option<[u8; 4]> {
    let value = headers.get(name)?;
    let digest = Sha256::new()
        .chain_update(tag)
        .chain_update(value.as_bytes())
        .finalize();
    digest.first_chunk().copied()
}

/// The network `addr` is in, as a firewall rule takes it: the `/24` of an
/// IPv4 address (also one mapped into IPv6), the `/48` of an IPv6 one.
fn network_of(addr: IpAddr) -> String {
    match addr.to_canonical() {
        IpAddr::V4(v4) => {
            let net = Ipv4Addr::from(u32::from(v4) & (u32::MAX << 8));
            format!("{net}/24")
        }
        IpAddr::V6(v6) => {
            let net = Ipv6Addr::from(u128::from(v6) & (u128::MAX << 80));
            format!("{net}/48")
        }
    }
}

/// The peer address [`serve`] gives a request; none on a router served
/// without one.
type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

/// The client address of a request from `peer` with `headers`
/// ([`Caller::address`]), if it was served with one.
fn client_address(peer: Peer, headers: &HeaderMap) -> Option<IpAddr> {
    peer.map(|Extension(ConnectInfo(peer))| Caller::address(peer, headers))
}

/// The logins under way, at most [`MAX_LOGINS`], each until it expires.
#[derive(Default)]
struct Logins(HashMap<String, Login>);

impl Logins {
    /// Keep `login` under `state`, dropping the oldest login when too many
    /// are under way: whoever starts many logins only cuts the others
    /// short, and does not lock them out.
    fn insert(&mut self, state: String, login: Login, now: Instant) {
        self.0.retain(|_, login| login.expires > now);
        if self.0.len() >= MAX_LOGINS
            && let Some(oldest) = self
                .0
                .iter()
                .min_by_key(|(_, login)| login.expires)
                .map(|(state, _)| state.clone())
        {
            self.0.remove(&oldest);
        }
        self.0.insert(state, login);
    }

    /// The login under `state`, once, if it has not expired.
    fn take(&mut self, state: &str, now: Instant) -> Option<Login> {
        self.0.remove(state).filter(|login| login.expires > now)
    }
}

/// Which sign-in a callback's state says started it ([`NAMES_STATE`]),
/// for choosing the app to go back to when no login is on record for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Started {
    Names {
        cli: bool,
    },
    /// With the login the state names.
    Withdraw {
        provider: Option<&'static str>,
    },
    Faucet,
}

impl Started {
    fn of(state: Option<&str>) -> Self {
        if state.is_some_and(|state| state.starts_with(NAMES_STATE)) {
            Started::Names {
                cli: state.is_some_and(|state| state.starts_with(NAMES_CLI_STATE)),
            }
        } else if let Some(rest) = state.and_then(|state| state.strip_prefix(withdraw::STATE)) {
            Started::Withdraw {
                provider: PROVIDERS
                    .iter()
                    .map(|p| p.name)
                    .find(|name| rest.split('.').next() == Some(name)),
            }
        } else {
            Started::Faucet
        }
    }
}

/// How a login ended, as the app reads it back: `?faucet=<code>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The account's token requests are on record: `POST /tokens` answers
    /// them. `provider` is the login's, which the app's requests depend on;
    /// `new` whether this sign-in enrolled the account, not one already
    /// enrolled with the same requests.
    Issued { provider: &'static str, new: bool },
    /// This account is enrolled with another wallet.
    Claimed,
    /// Every place in the campaign is taken.
    Full,
    /// Today's places are taken; there are more tomorrow.
    Later,
    /// No campaign is running: not started, or over.
    Closed,
    /// No such login under way here: expired, used, cut short by newer
    /// ones, or started in another browser.
    Expired,
    /// The provider did not sign the user in.
    Denied,
    /// The account enrolled in an earlier campaign, and this one is for new
    /// accounts only.
    EnrolledBefore,
    /// The account was made on or after the faucet's cutoff date.
    Young,
    /// The account has fewer followers or posts than X's `min_followers`
    /// or `min_posts`, or fewer contributions before the cutoff date than
    /// GitHub's `min_prior_contributions`, or in the year before it than
    /// `min_recent_contributions`. `provider` is the login's, for the app's
    /// wording.
    Inactive { provider: &'static str },
    /// Not token requests for a sign-in today.
    Request,
    /// The provider failed, or the record could not be written.
    Failed,
}

impl Outcome {
    fn code(self) -> &'static str {
        match self {
            Outcome::Issued { .. } => "issued",
            Outcome::Claimed => "claimed",
            Outcome::Full => "full",
            Outcome::Later => "later",
            Outcome::Closed => "closed",
            Outcome::Expired => "expired",
            Outcome::Denied => "denied",
            Outcome::EnrolledBefore => "enrolled_before",
            Outcome::Young => "young",
            Outcome::Inactive { .. } => "inactive",
            Outcome::Request => "request",
            Outcome::Failed => "failed",
        }
    }
}

/// How redeeming a token ended: the `outcome` of `POST /redeem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redeemed {
    /// Paid: the coins arrive once the payout lands.
    Paid,
    /// The token was redeemed already: paid.
    Spent,
    /// Another claim holds the token and is still being paid: it spends it
    /// if it pays and releases it if not.
    Pending,
    /// Not a token of this faucet's for today.
    Token,
    /// Not a payment request for this network, naming the faucet's courier
    /// and no other amount.
    Request,
    /// The faucet holds less than a claim.
    Empty,
    /// A day's token while daily claims are off: the token is not spent.
    Paused,
    /// The last payout did not land in time.
    Busy,
    /// The network failed, or the token could not be put on record:
    /// nothing was paid.
    Failed,
}

impl Redeemed {
    fn code(self) -> &'static str {
        match self {
            Redeemed::Paid => "paid",
            Redeemed::Spent => "spent",
            Redeemed::Pending => "pending",
            Redeemed::Token => "token",
            Redeemed::Request => "request",
            Redeemed::Empty => "empty",
            Redeemed::Paused => "paused",
            Redeemed::Busy => "busy",
            Redeemed::Failed => "failed",
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Redeemed::Paid => StatusCode::OK,
            Redeemed::Spent | Redeemed::Pending => StatusCode::CONFLICT,
            Redeemed::Token | Redeemed::Request => StatusCode::BAD_REQUEST,
            Redeemed::Empty | Redeemed::Busy => StatusCode::SERVICE_UNAVAILABLE,
            Redeemed::Failed => StatusCode::BAD_GATEWAY,
            Redeemed::Paused => StatusCode::FORBIDDEN,
        }
    }
}

/// Why a welcome was not queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unwelcome {
    /// Not a payment request for this network, naming the faucet's courier
    /// and no other amount than a welcome's.
    Request,
    /// The faucet holds less than a welcome.
    Empty,
    /// [`MAX_WELCOMES`] welcomes are queued already.
    Full,
    /// [`MAX_WELCOMES`] proof-recovery addresses are queued already: the
    /// welcome queue may be short, so the app's server does not read this as
    /// a backlog of new welcomes.
    RecoveryFull,
}

/// Whether `request` names exactly `courier`, the one this process is
/// configured with. A payment's coin goes to the courier its request names,
/// from this process and again from its retries, so a request a stranger
/// supplies is paid only through the configured courier: the faucet's
/// claims and welcomes, and the names service's claims ([`crate::names`]).
/// No other host is ever contacted on a request's word.
pub(crate) fn delivers_to(request: &PaymentRequest, courier: &str) -> bool {
    request.courier.as_deref() == Some(courier)
}

/// Retry state belonging to one explicit recovery request. Preparation
/// failures have their own bound and never consume the HTTP-upload budget.
struct RecoveryProgress {
    batch: DeliveryBatch<NetworkProver>,
    upload_rounds: u8,
    preparation_failures: u8,
    preparation_failed_at: Option<RecoveryInstant>,
}

impl RecoveryProgress {
    fn new(batch: DeliveryBatch<NetworkProver>) -> Self {
        Self {
            batch,
            upload_rounds: 0,
            preparation_failures: 0,
            preparation_failed_at: None,
        }
    }

    fn preparation_expired(&self) -> bool {
        self.preparation_failures >= 12
            || self
                .preparation_failed_at
                .is_some_and(|first| first.elapsed() >= WAIT)
    }
}

/// The faucet's admission state for an accepted welcome. It describes the
/// sender only: none of these establishes that the recipient credited it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WelcomeStatus {
    /// Newly queued.
    New,
    /// Already queued, or paid with a proof not yet delivered.
    Pending,
    /// Paid and delivered; proof re-delivery was scheduled.
    Redelivering,
}

/// An accepted welcome and the exact existing payouts its recovery covers.
/// Coin identities describe sender history, never proof receipt by the payee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WelcomeReceipt {
    pub queued: usize,
    pub payment_status: WelcomeStatus,
    /// Missing only when the complete target set is too large to report.
    /// An empty list means admission preceded creation of any payout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_coins: Option<Vec<String>>,
}

/// Existing sender payouts for one request, without admitting a welcome or
/// scheduling delivery. These identities do not establish recipient credit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WelcomeTargets {
    /// Missing when the complete target set is too large to report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_coins: Option<Vec<String>>,
    /// The request's welcome is in the queue now, waiting for a batch
    /// (or in one being paid). Memory only, as the queue is: false after a
    /// restart until the request is welcomed again.
    pub queued: bool,
}

/// The welcome queue and the addresses the faucet's wallet has paid: its
/// sent history, kept as a set so a welcome checks it without the wallet.
/// Every map is keyed by an address's mailbox ([`sent_mailbox`]).
/// One lock covers both, so a payout moves a payee from the queue to `paid`
/// at once and a retry crossing it sees one or the other.
#[derive(Default)]
struct Welcomes {
    /// Each with its [`welcome_rank`] and when it came, the lowest rank
    /// first, and in the order they came within one. A batch that passes an
    /// entry over moves it up one rank ([`Self::age_passed_over`]). Memory
    /// only.
    queue: VecDeque<(u8, u64, PaymentRequest)>,
    /// Counts the welcomes queued, to say when each came.
    arrivals: u64,
    queued: HashSet<MailboxDigest>,
    /// A claim has first call on both its amount and its mailbox, even
    /// when another claim is about to publish a mixed batch.
    claims: HashMap<MailboxDigest, usize>,
    claim_value: u128,
    paid: HashSet<MailboxDigest>,
    /// All sent coin identities per paid address, rebuilt from saved history.
    payment_coins: HashMap<MailboxDigest, HashSet<[u8; 32]>>,
    /// Paid addresses with a sent transfer not yet Delivered: their first
    /// delivery is still under way, so a retry reports it as pending.
    undelivered: HashSet<MailboxDigest>,
    /// Explicit recovery requests for already-made payments. Bounded and
    /// coalesced by address; each transfer completes independently.
    redeliver: HashMap<MailboxDigest, u64>,
    recovery_sequence: u64,
    recovery_started: HashMap<MailboxDigest, RecoveryInstant>,
    recovery_due: HashMap<MailboxDigest, RecoveryInstant>,
    recovery_progress: HashMap<MailboxDigest, RecoveryProgress>,
}

/// Keeps the claim's share unavailable to welcomes until this payment
/// returns, including if its future is dropped while waiting for a lock.
struct ClaimReservation<'a> {
    welcomes: &'a std::sync::Mutex<Welcomes>,
    address: MailboxDigest,
    amount: Value,
}

impl<'a> ClaimReservation<'a> {
    fn new(
        welcomes: &'a std::sync::Mutex<Welcomes>,
        address: MailboxDigest,
        amount: Value,
    ) -> Self {
        let mut queue = welcomes.lock().unwrap();
        *queue.claims.entry(address).or_default() += 1;
        queue.claim_value += u128::from(amount.0);
        Self {
            welcomes,
            address,
            amount,
        }
    }
}

impl Drop for ClaimReservation<'_> {
    fn drop(&mut self) {
        let mut queue = self.welcomes.lock().unwrap();
        queue.claim_value -= u128::from(self.amount.0);
        let count = queue
            .claims
            .get_mut(&self.address)
            .expect("registered claim");
        *count -= 1;
        if *count == 0 {
            queue.claims.remove(&self.address);
        }
    }
}

/// One sigil's worth in a [`SigilBucket`]: a token in units of nanoseconds
/// times sigils per day, so a refill at any whole rate is exact.
const SIGIL: u128 = 86_400 * 1_000_000_000;

/// The token bucket that bounds the standalone welcome sigils the faucet
/// publishes, and so the Bitcoin fees welcomes alone cost, under `[faucet]
/// welcome_sigils_per_day`. It starts full, at [`WELCOME_SIGIL_BURST`]
/// tokens, and refills evenly at `per_day` tokens a day, never above the
/// burst. A standalone welcome batch takes one token, and gives it back if
/// it made no coin; with none, the welcomes stay queued for the next try,
/// and all those queued meanwhile go out together on the next sigil. A
/// claim's batch is published anyway and takes none. Kept in memory only:
/// a restart starts full again.
#[derive(Debug)]
struct SigilBucket {
    per_day: u64,
    /// The tokens held, in [`SIGIL`]s.
    held: u128,
    /// When `held` was last brought up to date (tokio's clock, so tests
    /// can advance it).
    at: RecoveryInstant,
}

impl SigilBucket {
    fn new(per_day: u64, now: RecoveryInstant) -> Self {
        Self {
            per_day,
            held: Self::full(),
            at: now,
        }
    }

    fn full() -> u128 {
        u128::from(WELCOME_SIGIL_BURST) * SIGIL
    }

    /// Add what has accrued since it was last brought up to date.
    fn refill(&mut self, now: RecoveryInstant) {
        let elapsed = now.saturating_duration_since(self.at).as_nanos();
        self.at = self.at.max(now);
        let accrued = elapsed.saturating_mul(u128::from(self.per_day));
        self.held = self.held.saturating_add(accrued).min(Self::full());
    }

    /// Take a token for a standalone welcome sigil, if one is held at `now`.
    fn take(&mut self, now: RecoveryInstant) -> bool {
        self.refill(now);
        let taken = self.held >= SIGIL;
        if taken {
            self.held -= SIGIL;
        }
        taken
    }

    /// Give back a token taken for a batch that made no coin.
    fn give_back(&mut self) {
        self.held = self.held.saturating_add(SIGIL).min(Self::full());
    }

    /// The whole tokens held at `now`.
    #[cfg(test)]
    fn tokens(&mut self, now: RecoveryInstant) -> u64 {
        self.refill(now);
        u64::try_from(self.held / SIGIL).unwrap_or(u64::MAX)
    }
}

/// What a welcome is first paid by, the lowest first: the proof-of-work
/// level the app's server asked for it (`web/create-handler.js`), with
/// levels 1 to 3 counted as one. Each batch that passes it over moves it up
/// one rank, down to 0, so it reaches rank 0 after at most as many batches
/// as its rank, and from then on waits only behind welcomes that came
/// before it: at most [`MAX_WELCOMES`] less one, so with full batches of
/// [`WELCOME_BATCH`] about 10 more batches.
fn welcome_rank(level: u8) -> u8 {
    match level {
        1..=3 => 1,
        level => level,
    }
}

impl Welcomes {
    /// Queue `request`, asked `level`, behind every welcome of its rank or
    /// a lower one.
    fn enqueue(&mut self, request: PaymentRequest, level: u8) {
        let rank = welcome_rank(level);
        let came = self.arrivals;
        self.arrivals += 1;
        let at = self.queue.partition_point(|(queued, _, _)| *queued <= rank);
        self.queued.insert(request.mailbox().0);
        self.queue.insert(at, (rank, came, request));
    }

    /// The first `count` welcomes queued, for a batch, and how many had
    /// come by then (for [`Self::age_passed_over`]). Changes nothing: those
    /// taken stay queued until their payment is done.
    fn take_batch(&self, count: usize) -> (Vec<PaymentRequest>, u64) {
        let batch = self
            .queue
            .iter()
            .filter(|(_, _, to)| !self.claims.contains_key(&to.mailbox().0))
            .take(count)
            .map(|(_, _, to)| to.clone())
            .collect();
        (batch, self.arrivals)
    }

    /// Once a batch of `payees` is counted against the budget, move every
    /// welcome it passed over (queued when it was taken, `came` before
    /// `before`, and not in it) up one rank, down to 0, keeping the queue
    /// ordered by rank and then by when each came. So a welcome asked a
    /// high level is not passed over for ever by lower ones that keep
    /// coming: it reaches rank 0 after at most as many batches as its rank,
    /// and then waits only behind welcomes that came before it, none of
    /// which a later welcome can pass.
    fn age_passed_over(&mut self, payees: &HashSet<MailboxDigest>, before: u64) {
        for (rank, came, to) in self.queue.iter_mut() {
            if *came < before && !payees.contains(&to.mailbox().0) {
                *rank = rank.saturating_sub(1);
            }
        }
        self.queue
            .make_contiguous()
            .sort_by_key(|(rank, came, _)| (*rank, *came));
    }

    fn targets(&self, address: MailboxDigest) -> WelcomeTargets {
        let coins = self.payment_coins.get(&address);
        let payment_coins = if coins.is_some_and(|coins| coins.len() > MAX_PAYMENT_COINS) {
            None
        } else {
            let mut coins: Vec<_> = coins.into_iter().flatten().map(hex::encode).collect();
            coins.sort_unstable();
            Some(coins)
        };
        WelcomeTargets {
            payment_coins,
            queued: self.queued.contains(&address),
        }
    }

    fn receipt(
        &self,
        address: MailboxDigest,
        queued: usize,
        payment_status: WelcomeStatus,
    ) -> WelcomeReceipt {
        WelcomeReceipt {
            queued,
            payment_status,
            payment_coins: self.targets(address).payment_coins,
        }
    }

    fn request_recovery(&mut self, address: MailboxDigest) -> Result<(), Unwelcome> {
        self.expire_recovery();
        // An active request already covers this address. Do not restart its
        // completed transfers or reset its attempt budget during an upload.
        if self.redeliver.contains_key(&address) {
            return Ok(());
        }
        if self.redeliver.len() >= MAX_WELCOMES {
            return Err(Unwelcome::RecoveryFull);
        }
        // Queueing spends neither an attempt nor the execution deadline.
        self.recovery_due.insert(address, RecoveryInstant::now());
        self.recovery_sequence = self.recovery_sequence.wrapping_add(1);
        self.redeliver.insert(address, self.recovery_sequence);
        Ok(())
    }

    fn expire_recovery(&mut self) {
        self.redeliver.retain(|address, _| {
            self.recovery_started
                .get(address)
                .is_none_or(|start| start.elapsed() < WAIT)
                && !self
                    .recovery_progress
                    .get(address)
                    .is_some_and(RecoveryProgress::preparation_expired)
        });
        self.recovery_started
            .retain(|address, _| self.redeliver.contains_key(address));
        self.recovery_progress
            .retain(|address, _| self.redeliver.contains_key(address));
        self.recovery_due
            .retain(|address, _| self.redeliver.contains_key(address));
    }

    /// Preparation-only backoff must not slow normal delivery. A due request
    /// without a known preparation failure can need an HTTP-upload turn.
    fn has_ready_recovery(&mut self) -> bool {
        self.expire_recovery();
        self.redeliver.keys().any(|address| {
            self.recovery_due
                .get(address)
                .is_some_and(|due| *due <= RecoveryInstant::now())
                && self
                    .recovery_progress
                    .get(address)
                    .is_none_or(|progress| progress.preparation_failed_at.is_none())
        })
    }

    fn finish_recovery(
        &mut self,
        requested: &HashMap<MailboxDigest, u64>,
        completed: &HashSet<MailboxDigest>,
    ) {
        // A new request may arrive after this upload completed but before
        // other addresses in the batch finish. Its newer generation survives.
        self.redeliver.retain(|address, generation| {
            !completed.contains(address) || requested.get(address) != Some(generation)
        });
    }

    /// Record the payees of `wallet`'s sent transfers from position `from`.
    /// Only that range is read: a payment made since cannot be Delivered
    /// yet, and older ones change status only through [`undelivered`].
    fn record_paid(&mut self, wallet: &WalletService<NetworkProver>, from: usize) {
        for t in &wallet.history()[from..] {
            if let Some(mailbox) = sent_mailbox(t) {
                self.paid.insert(mailbox);
                self.payment_coins
                    .entry(mailbox)
                    .or_default()
                    .insert(t.coin);
                if t.status != Status::Delivered {
                    self.undelivered.insert(mailbox);
                }
            }
        }
    }
}

/// The mailbox a sent transfer paid, which keys the welcomes: a request
/// names its mailbox under its own key, while the address a coin pays is
/// open to anyone to name. `None` for a received coin, and for a payment
/// made to no request, which no welcome or claim makes.
fn sent_mailbox(t: &Transfer) -> Option<MailboxDigest> {
    t.recipient_opening
        .filter(|_| t.direction == Direction::Sent)
        .map(|opening| opening.mailbox().0)
}

/// The payees of `wallet` still awaiting a first delivery. Built before the
/// welcome queue's lock is taken, so admission never waits on this scan; the
/// caller holds the wallet, so no payment is recorded in between.
fn undelivered(wallet: &WalletService<NetworkProver>) -> HashSet<MailboxDigest> {
    wallet
        .history()
        .iter()
        .filter(|t| t.status != Status::Delivered)
        .filter_map(sent_mailbox)
        .collect()
}

pub struct Faucet {
    wallet: Mutex<WalletService<NetworkProver>>,
    /// The balance the wallet has committed to its keyfile, as of its last
    /// payout or background cycle ([`Self::note_balance`]), for `/status`
    /// and welcome admission to read without waiting for a payout under way.
    balance: AtomicU64,
    /// The days claims are paid on, if a campaign is configured: one
    /// campaign, or windows of it repeating.
    schedule: Option<Schedule>,
    clock: CampaignClock,
    /// The campaign or window under way, or about to start: its token
    /// secret, the keys it publishes and its records of issued and spent
    /// tokens, for requests to read without waiting. Emptied at once when
    /// its window ends or the campaign is over.
    live: std::sync::RwLock<Option<Arc<Live>>>,
    /// The window whose secret and records are open, as on disk, and the
    /// latest window asked for. Apart from `live`: a request cancelled
    /// while the deletion waited leaves this as it was, and the next call
    /// finishes it.
    open: Mutex<Opened>,
    /// The token secret and the records of issued and spent tokens, deleted
    /// when the campaign or its window is over.
    token_files: [PathBuf; 3],
    /// With a repeating schedule, which window those files are for: written
    /// before a window's secret is made, so a restart never takes another
    /// window's secret or records for its own.
    window_file: PathBuf,
    /// How many accounts may enrol, and how fast.
    enrolment: Enrolment,
    /// The faucet's stable name as a token issuer, independent of HTTP routing.
    issuer_name: String,
    /// The origin of `[faucet] url`, under which the faucet serves its names
    /// service (`/names`): what a names sign-in code it issues with a
    /// campaign sign-in's return is labelled with ([`Self::back_faucet`]).
    names_origin: Option<String>,
    logins: std::sync::Mutex<Logins>,
    providers: Vec<Provider>,
    /// Those of `providers` the campaign takes sign-ins from.
    campaign_providers: Vec<&'static str>,
    /// Whether an account the earlier campaign enrolled is turned away.
    new_accounts_only: bool,
    /// How sign-ins at `providers` have ended since the faucet started.
    sign_ins: SignIns,
    /// The day an account must have been made before to sign in, and that
    /// date as the config gives it.
    cutoff: Option<(u32, String)>,
    http: reqwest::Client,
    chain: Chain,
    network_id: NetworkId,
    /// What a day's token pays, and what an enrolment's first token pays.
    amount: Value,
    first_amount: Value,
    /// Whether a day's token is paid; first tokens are paid either way.
    daily_claims: bool,
    /// What welcomes may pay in all, and what they have paid, kept in
    /// `welcomed`.
    welcome_budget: Option<u64>,
    welcome_spent: AtomicU64,
    /// What welcomes have paid, leaving out a batch counted and not yet
    /// settled (paid, or given back): what a window opening records as
    /// paid before it ([`Live::welcomed`]), and nothing else reads. A batch under way when it opens
    /// then counts against the new window, never adding to its budget if
    /// it fails.
    welcome_settled: AtomicU64,
    /// With `welcome_sigils_per_day`, what bounds the standalone welcome
    /// sigils published ([`SigilBucket`]); `None`, no bound.
    welcome_sigils: Option<std::sync::Mutex<SigilBucket>>,
    welcomed_file: FileStorage,
    /// Welcomes queued, to be paid `welcome_amount` each by
    /// [`Self::pay_welcomes`], which `welcomed` wakes, and the addresses
    /// already paid. Never held across an await, so a welcome is answered
    /// at once even while a payout holds the wallet.
    welcomes: std::sync::Mutex<Welcomes>,
    welcomed: Notify,
    delivery_due: Notify,
    recovery_generation: AtomicU64,
    /// Serialises delivery passes, and keeps normal delivery's batch from
    /// one pass to the next ([`Self::deliver_pending`]): a pass told to yield
    /// before uploading what it prepared leaves those handoffs to the next,
    /// which posts them first, without proving again while the wallet still
    /// reuses their proofs. Only handoffs never uploaded are kept, at most
    /// one group ([`DeliveryBatch::carry_over`]); a payment whose upload was
    /// attempted keeps only its id once its group is recorded, and is
    /// prepared again. Only in memory: a restart proves them afresh.
    delivering: Mutex<DeliveryBatch<NetworkProver>>,
    /// Batches currently owned by a proof worker, each with the payments it
    /// has yet to record: the worker removes a group's payments once that
    /// group's save result is handled, and the batch keeps its worker slot
    /// until the job exits. Dropping the job on any exit makes its
    /// unacknowledged transfers eligible for the retry pass.
    fresh_deliveries: std::sync::Mutex<Vec<Weak<std::sync::Mutex<Vec<u64>>>>>,
    /// This faucet, set once local delivery is enabled
    /// ([`Self::enable_local_delivery`]): every ratchet that lands a sigil,
    /// the background settlement's or a claim's, then starts a worker for
    /// its confirmed payouts ([`Self::start_confirmed_delivery`]).
    confirmed_worker: std::sync::OnceLock<Weak<Faucet>>,
    welcome_amount: Value,
    welcome_addr: Option<SocketAddr>,
    /// Wakes claims waiting for the previously signed payout to land.
    payout_landed: Notify,
    courier: String,
    /// The faucet's own request, for `/status`.
    request: String,
    app: Url,
    /// Whether the faucet is served over https, so its cookie is `Secure`.
    secure: bool,
    /// The names service, when `[names]` is enabled.
    names: Option<Arc<Names>>,
    /// The withdrawal sign-in, when `[faucet.withdrawals]` is on.
    withdrawals: Option<withdraw::Withdrawals>,
}

/// One campaign or window: its token secret, the keys published, and its
/// records of who enrolled and which tokens are spent. A sign-in or claim
/// holds the one it began in, whose records are closed when that window
/// ends, so it writes nothing into the next.
struct Live {
    window: Campaign,
    /// With a repeating schedule, what welcomes had paid in all when the
    /// window opened: it may pay up to that and its own share of
    /// `welcome_budget` ([`welcome_allowed`]).
    welcomed: u64,
    secret: Secret,
    keys: Vec<DayKey>,
    issuer: Issuer,
    redeemer: Redeemer,
}

/// The window whose secret and records are open, and how far the faucet
/// has gone: windows only ever follow one another, so a request that read
/// the day before midnight, and asks for a window after a later one has
/// opened, neither closes the later one nor opens its own again.
struct Opened {
    /// `None` once its files are closed and deleted, with none opened in
    /// their place.
    live: Option<Arc<Live>>,
    /// The latest window asked for, by [`order`].
    reached: u64,
}

/// Where `window` (of [`Schedule::window`]) comes among the windows: by its
/// first day, and the campaign's end (`None`) after all of them.
fn order(window: Option<Campaign>) -> u64 {
    window.map_or(u64::MAX, |window| u64::from(window.start))
}

/// What `window.json` holds: the window the token secret and records on
/// disk are for, and what welcomes had paid in all when it opened.
#[derive(Serialize, Deserialize)]
struct WindowRecord {
    #[serde(flatten)]
    window: Campaign,
    /// Absent in a record written before it was kept: then what welcomes
    /// have paid at the next start stands in for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    welcomed: Option<u64>,
}

/// Open `window`'s token secret and records in `files`, making what is
/// missing (the records before the secret), and refusing records with
/// entries and no secret. With a repeating schedule `window_file` is written
/// first, naming the window and `welcomed`, what welcomes had paid when it
/// opened, so a secret made after it is known to be this window's.
async fn open_window(
    files: &[PathBuf; 3],
    window_file: Option<&std::path::Path>,
    issuer_name: &str,
    window: Campaign,
    welcomed: u64,
) -> anyhow::Result<Live> {
    if let Some(window_file) = window_file {
        let record = WindowRecord {
            window,
            welcomed: Some(welcomed),
        };
        FileStorage::open(window_file)?
            .save(&serde_json::to_vec(&record)?)
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("recording the campaign window")?;
    }
    // The records are made before the secret they are keyed by, so a stop
    // between the two leaves them empty with no secret, and the next start
    // goes on. Records with entries and no secret are a restore that lost
    // it: a new secret would let every account enrol again. (Deleting a
    // window's files can leave that too, but they are deleted again before
    // any window opens.) A secret without a record is opened with an empty
    // one, as earlier releases left a window until its first sign-in or
    // claim; the mainnet faucet's unit refuses that layout before it starts
    // (deploy/mainnet/check-faucet-records.py).
    let [key, issued, spent] = files;
    let made_before = key
        .try_exists()
        .with_context(|| format!("reading {}", key.display()))?;
    let issuer = Issuer::open(FileStorage::open(issued)?).await?;
    let redeemer = Redeemer::open(FileStorage::open(spent)?, issuer_name).await?;
    anyhow::ensure!(
        made_before || (issuer.is_empty().await && redeemer.is_empty()),
        "the faucet's records of issuance and spent tokens hold entries without the token \
         secret {} they were made under, so a restore lost it: restore tokens.key, issued.json \
         and spent.json together",
        key.display()
    );
    let secret = Secret::open(&FileStorage::open(key)?).await?;
    Ok(Live {
        keys: tokens::keys(&secret, &window),
        window,
        welcomed,
        secret,
        issuer,
        redeemer,
    })
}

#[derive(Deserialize)]
struct LoginQuery {
    /// The wallet's token requests, in hex.
    tokens: String,
    /// The day of the sign-in.
    first: u32,
    /// `1` when a wallet launched this visit and offers, once the sign-in
    /// is admitted, to link the X account at the names service
    /// ([`LoginKind::Faucet`]'s `names`). It grants nothing: it only has
    /// the callback issue a names sign-in code, as the names service's own
    /// sign-in would, which binds nothing until the wallet registers it.
    #[serde(default)]
    names: Option<String>,
}

/// `GET /names/login/x`'s query.
#[derive(Deserialize)]
struct NamesLoginQuery {
    /// `1` when the CLI started the sign-in (`glass wallet name
    /// login-url`): its callback answers with a result page of the names
    /// service's own, which shows the command that registers the code
    /// ([`crate::names::cli_page`]), instead of sending the browser to the
    /// app. It grants nothing: the page is shown only to the browser that
    /// started the sign-in and finished it at X, as the app would be.
    #[serde(default)]
    cli: Option<String>,
}

/// Where a login's callback leaves the browser.
enum Back {
    /// Sent on to this address, an app's.
    To(String),
    /// A names sign-in's result page ([`crate::names::cli_page`]).
    Page(String),
}

#[derive(Deserialize)]
struct TokensBody {
    tokens: String,
}

/// What `/status` says of the campaign.
#[derive(Serialize)]
struct CampaignStatus {
    /// Its first day, and how many it runs: of the window under way, when
    /// it repeats.
    start: u32,
    days: u32,
    /// Present, and true, when the campaign repeats: another window starts
    /// on the day this one ends.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    repeat: bool,
}

#[derive(Deserialize)]
struct RedeemBody {
    token: String,
    request: String,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct WelcomeBody {
    request: String,
    /// The proof-of-work level the app's server asked for this welcome; 0
    /// when it says none.
    #[serde(default)]
    level: u8,
}

#[derive(Serialize)]
struct StatusBody {
    amount: u64,
    balance: u64,
    /// The logins the campaign takes sign-ins from.
    providers: Vec<&'static str>,
    /// The name this faucet's tokens are issued under.
    issuer: String,
    /// The day a claim made now spends a token of.
    today: u32,
    /// The campaign, or `null` when none is configured or it is over.
    campaign: Option<CampaignStatus>,
    /// What an enrolment's first token pays.
    first_amount: u64,
    /// False when day tokens are not being paid (`/redeem` answers
    /// `paused`); `amount` still gives the configured daily amount.
    daily_claims: bool,
    /// The keys tokens are signed with: the first tokens' under day 0, then
    /// one for each day a daily token can be for. Empty with no campaign.
    token_keys: Vec<DayKey>,
    /// How many more accounts may enrol today; `null` with no limit.
    places: Option<u32>,
    /// The date an account must have been made before to sign in.
    created_before: Option<String>,
    welcome_amount: Option<u64>,
    welcome_available: bool,
    /// What welcomes have paid in all, settled batches only: welcomes
    /// made so far are this over `welcome_amount`, while it is unchanged.
    /// A faucet restored without its `welcomed.json` counts every payout
    /// its wallet made, claims included, so it can only be too high.
    welcomed: u64,
    /// How many accounts have enrolled in the campaign or window under
    /// way; `null` when none is open.
    enrolled: Option<u64>,
    /// A request for any amount that pays the faucet.
    request: String,
    /// How sign-ins have fared at each provider since the faucet started.
    sign_ins: SignInsStatus,
    /// The withdrawal sign-in, when it is offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    withdrawals: Option<withdraw::WithdrawalsStatus>,
}

/// How sign-ins have ended at one provider, counted at the callback of
/// a campaign's, a names service's and a withdrawal sign-in.
#[derive(Clone, Default, Serialize)]
struct SignInCount {
    /// The provider verified the account, whatever the campaign or names
    /// service then answered.
    verified: u64,
    /// The code exchange or the user-info lookup failed, or, for a
    /// campaign's sign-in, the user info lacked a count one of the
    /// provider's activity minimums needs, or GitHub's contributions could
    /// not be counted (nor, for a withdrawal sign-in, what its own minimums
    /// need).
    failed: u64,
    /// The provider sent the user back without a code: cancelled there.
    denied: u64,
    /// Campaign sign-ins turned away for too little activity
    /// (`inactive`); each is also `verified`.
    inactive: u64,
    /// Campaign sign-ins turned away as made on or after the cutoff date
    /// (`young`); each is also `verified`.
    young: u64,
    /// When the latest `verified` was, in Unix seconds.
    last_verified: Option<u64>,
    /// Campaign sign-ins by bucket of each number the provider's gate
    /// reads, as the sign-in record logs them: those past the gate and
    /// those turned away as `inactive`, each where the number was read.
    #[serde(skip_serializing_if = "Activity::is_empty")]
    activity: Activity,
}

/// A number a campaign's activity gate reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateNumber {
    /// GitHub contributions dated before the cutoff (`min_prior_contributions`).
    PriorContributions,
    /// Those of them dated in the year before the cutoff
    /// (`min_recent_contributions`).
    RecentContributions,
    /// X followers (`min_followers`).
    Followers,
    /// X posts (`min_posts`).
    Posts,
}

/// The buckets a [`GateNumber`] is counted in: each by its lowest value
/// and its label, ascending from 0, the last open-ended.
#[derive(Debug)]
struct Scale {
    number: GateNumber,
    /// Its key in the sign-in record and in `/status`.
    name: &'static str,
    buckets: &'static [(u64, &'static str)],
}

impl Scale {
    /// The index of the bucket `value` falls in.
    fn bucket(&self, value: u64) -> usize {
        self.buckets
            .iter()
            .rposition(|(lowest, _)| value >= *lowest)
            .unwrap_or(0)
    }
}

const PRIOR_CONTRIBUTIONS: Scale = Scale {
    number: GateNumber::PriorContributions,
    name: "prior_contributions",
    buckets: &[
        (0, "0"),
        (1, "1"),
        (2, "2-4"),
        (5, "5-9"),
        (10, "10-19"),
        (20, "20-29"),
        (30, "30-49"),
        (50, "50-99"),
        (100, "100+"),
    ],
};

const RECENT_CONTRIBUTIONS: Scale = Scale {
    number: GateNumber::RecentContributions,
    name: "recent_contributions",
    buckets: &[
        (0, "0"),
        (1, "1"),
        (2, "2-4"),
        (5, "5-9"),
        (10, "10-19"),
        (20, "20-49"),
        (50, "50+"),
    ],
};

const FOLLOWERS: Scale = Scale {
    number: GateNumber::Followers,
    name: "followers",
    buckets: &[
        (0, "0-9"),
        (10, "10-19"),
        (20, "20-49"),
        (50, "50-99"),
        (100, "100-199"),
        (200, "200-499"),
        (500, "500+"),
    ],
};

const POSTS: Scale = Scale {
    number: GateNumber::Posts,
    name: "posts",
    buckets: &[
        (0, "0-4"),
        (5, "5-9"),
        (10, "10-19"),
        (20, "20-49"),
        (50, "50-99"),
        (100, "100+"),
    ],
};

/// How a campaign sign-in the provider verified fared at the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Old and active enough: the campaign then answered, or failed to
    /// write the enrolment record.
    Passed,
    /// Turned away as `inactive`.
    Inactive,
    /// Turned away as `young`.
    Young,
    /// Turned away as `enrolled_before`.
    EnrolledBefore,
}

/// Sign-ins counted in the buckets of one [`Scale`]; serialized as
/// `{ label: count }` in the scale's order.
#[derive(Clone)]
struct Tally {
    scale: &'static Scale,
    counts: Vec<u64>,
}

impl Tally {
    fn new(scale: &'static Scale) -> Self {
        Self {
            scale,
            counts: vec![0; scale.buckets.len()],
        }
    }
}

impl Serialize for Tally {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.counts.len()))?;
        for ((_, label), count) in self.scale.buckets.iter().zip(&self.counts) {
            map.serialize_entry(label, count)?;
        }
        map.end()
    }
}

/// [`SignInCount::activity`]: for sign-ins past the gate (`passed`, also
/// those whose enrolment record then could not be written) and turned away
/// as `inactive`, a [`Tally`] by the name of each number the gate reads.
/// Those turned away as `young` or `enrolled_before` are not counted: not
/// activity turned them away. Together the two show where a minimum lies to
/// within a bucket.
#[derive(Clone, Default, Serialize)]
struct Activity {
    passed: BTreeMap<&'static str, Tally>,
    inactive: BTreeMap<&'static str, Tally>,
}

impl Activity {
    fn new(gate: &'static [Scale]) -> Self {
        let tallies = || {
            gate.iter()
                .map(|scale| (scale.name, Tally::new(scale)))
                .collect()
        };
        Self {
            passed: tallies(),
            inactive: tallies(),
        }
    }

    fn is_empty(&self) -> bool {
        self.passed.is_empty() && self.inactive.is_empty()
    }

    /// Count a sign-in the `gate` answered, in the bucket of each of
    /// `numbers` that was read.
    fn add(&mut self, gate: Gate, numbers: &[(&'static Scale, Option<u64>)]) {
        let tallies = match gate {
            Gate::Passed => &mut self.passed,
            Gate::Inactive => &mut self.inactive,
            Gate::Young | Gate::EnrolledBefore => return,
        };
        for (scale, value) in numbers {
            if let (Some(value), Some(tally)) = (value, tallies.get_mut(scale.name)) {
                tally.counts[scale.bucket(*value)] += 1;
            }
        }
    }
}

/// The record of a campaign sign-in the gate answered
/// ([`Faucet::record_sign_in`]). It names the account by its id alone: its
/// handle and display name are left out.
struct SignInRecord {
    provider: &'static str,
    /// The account's id at the provider, logged only when it is a number
    /// ([`numeric_id`]), as GitHub's and X's are.
    id: String,
    gate: Gate,
    /// Whether the sign-in enrolled the account.
    new: Option<bool>,
    /// The day the account was made. Never the time of day, which would all
    /// but name the account.
    created: Option<u32>,
    /// The numbers the provider's gate reads.
    numbers: Vec<(&'static Scale, Option<u64>)>,
    /// [`Account::seen`].
    seen: Vec<(&'static str, Option<String>)>,
    origin: SignInOrigin,
}

impl SignInRecord {
    /// The record as one line of `key=value` pairs: `sign-in record
    /// provider=<name> outcome=<verified|inactive|young|enrolled_before>
    /// new=<true|false|-> created=<YYYY-MM-DD|->`, `<number>=<count|->` for
    /// each number the gate reads, the provider's [`Seen`], then
    /// `addr=<address|-> net=<network|-> start_net=<network|->
    /// agent=<8 hex|-> lang=<8 hex|-> secs=<seconds> id=<account id|->`;
    /// `-` where a value is not known. Every value is a number, a date, an address, hex or one
    /// of a few fixed words or letters, so the line is bounded and holds no
    /// text a client or provider chose.
    fn line(&self) -> String {
        let outcome = match self.gate {
            Gate::Passed => "verified",
            Gate::Inactive => "inactive",
            Gate::Young => "young",
            Gate::EnrolledBefore => "enrolled_before",
        };
        let mut pairs = vec![
            ("provider", self.provider.to_owned()),
            ("outcome", outcome.to_owned()),
            ("new", known(self.new.map(|new| new.to_string()))),
            ("created", known(self.created.map(date_of_day))),
        ];
        for (scale, value) in &self.numbers {
            pairs.push((scale.name, known(value.map(|value| value.to_string()))));
        }
        for (key, value) in &self.seen {
            pairs.push((key, known(value.clone())));
        }
        pairs.extend(self.origin.pairs(&self.id));
        format!("sign-in record {}", key_values(&pairs))
    }
}

/// A record's value, or `-` where it is not known.
fn known(value: Option<String>) -> String {
    value.unwrap_or_else(|| "-".into())
}

/// `pairs` as a record's line has them.
fn key_values(pairs: &[(&str, String)]) -> String {
    let pairs: Vec<_> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.join(" ")
}

/// An account's `id` as the sign-in record has it: only if it is at most 20
/// decimal digits, so that no text a provider chose reaches the log.
fn numeric_id(id: &str) -> Option<&str> {
    let digits = !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit());
    digits.then_some(id)
}

/// Sign-ins by provider, kept in memory only, so that a monitor reading
/// `/status` sees a provider failing: they start at zero when the faucet
/// does, at `since`.
struct SignIns {
    since: u64,
    counts: std::sync::Mutex<BTreeMap<&'static str, SignInCount>>,
}

impl SignIns {
    /// Counters for each of `providers`, by name, with the numbers its
    /// campaign gate reads.
    fn new(providers: impl IntoIterator<Item = (&'static str, &'static [Scale])>) -> Self {
        Self {
            since: now(),
            counts: std::sync::Mutex::new(
                providers
                    .into_iter()
                    .map(|(name, gate)| {
                        let count = SignInCount {
                            activity: Activity::new(gate),
                            ..SignInCount::default()
                        };
                        (name, count)
                    })
                    .collect(),
            ),
        }
    }

    fn count(&self, provider: &'static str, count: impl FnOnce(&mut SignInCount)) {
        count(self.counts.lock().unwrap().entry(provider).or_default());
    }

    fn status(&self) -> SignInsStatus {
        SignInsStatus {
            since: self.since,
            providers: self.counts.lock().unwrap().clone(),
        }
    }
}

/// What `/status` says of sign-ins: [`SignIns`] as it stands.
#[derive(Serialize)]
struct SignInsStatus {
    /// When counting started, in Unix seconds: the faucet's start.
    since: u64,
    providers: BTreeMap<&'static str, SignInCount>,
}

/// Wait from the end of the last pass, so slow uploads never accumulate
/// missed timer ticks. Explicit recovery requests still wake immediately.
async fn wait_for_delivery(delivery_due: &Notify) {
    tokio::select! {
        () = tokio::time::sleep(POLL) => {},
        () = delivery_due.notified() => {},
    }
}

fn local_delivery(file: &Config) -> anyhow::Result<Option<SocketAddr>> {
    if !file.faucet.local_delivery.unwrap_or(false) {
        return Ok(None);
    }
    let courier = &file.courier;
    anyhow::ensure!(
        courier.enable == Some(true) && courier.url.is_some() && courier.url == file.faucet.courier,
        "[faucet] local_delivery requires an enabled [courier] with the same explicit public URL"
    );
    let addr: SocketAddr = courier
        .addr
        .as_deref()
        .context("[faucet] local_delivery requires [courier] addr")?
        .parse()
        .context("parsing [courier] addr for local delivery")?;
    anyhow::ensure!(
        addr.ip().is_loopback() && addr.port() != 0,
        "[faucet] local_delivery requires a loopback courier listener"
    );
    Ok(Some(addr))
}

pub async fn run(args: FaucetArgs) -> anyhow::Result<()> {
    let file = Config::load(args.config.as_deref())?;
    let local = local_delivery(&file)?;
    let network = args.network.network(&file)?;
    let prover = NetworkProver::new(&network.consensus, file.morps_keys()?.as_deref())?;
    match args.command {
        Some(FaucetCommand::Address) => {
            println!(
                "{}",
                hex::encode(address(network, prover, &file.faucet).await?.0)
            );
            return Ok(());
        }
        Some(FaucetCommand::Network) => {
            println!("{}", network.id());
            return Ok(());
        }
        None => {}
    }
    let names = file.names.enable.unwrap_or(false).then_some(&file.names);
    // Directories other services may move or wipe: the names service's
    // escrows must not be inside one, nor hold one.
    let reserved: Vec<(&str, &std::path::Path)> = [
        ("[publisher] data_dir", &file.publisher.data_dir),
        ("[vrpc] data_dir", &file.vrpc.data_dir),
        ("[archive] data_dir", &file.archive.data_dir),
        ("[bridge] data_dir", &file.bridge.data_dir),
        ("[courier] data_dir", &file.courier.data_dir),
        ("[lightning] data_dir", &file.lightning.data_dir),
    ]
    .into_iter()
    .filter_map(|(what, dir)| Some((what, dir.as_deref()?)))
    .collect();
    let faucet = Arc::new(
        Faucet::open_with_names(
            network,
            prover,
            &file.faucet,
            file.genesis_deposit()?,
            names,
            &reserved,
        )
        .await?,
    );
    if let Some(addr) = local {
        faucet.enable_local_delivery(addr).await?;
    }
    if let Some(names) = faucet.names() {
        let names = names.clone();
        tokio::spawn(async move {
            loop {
                names.poll().await;
                tokio::time::sleep(crate::names::POLL).await;
            }
        });
    }
    let settling = faucet.clone();
    tokio::spawn(async move {
        let mut next_poll = tokio::time::Instant::now();
        let mut drain_until = next_poll;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(next_poll) => {},
                () = settling.welcomed.notified() => {
                    if local.is_some() {
                        // Arrivals normally wake each other's payout. Keep checking
                        // for confirmations briefly while the last few batches drain.
                        drain_until = tokio::time::Instant::now() + 3 * POLL;
                    }
                }
            }
            settling.live(settling.clock.today()).await;
            settling.settle_account().await;
            settling.pay_welcomes().await;
            let now = tokio::time::Instant::now();
            next_poll = now
                + if now < drain_until {
                    Duration::from_secs(1)
                } else {
                    POLL
                };
        }
    });
    let delivering = faucet.clone();
    tokio::spawn(async move {
        loop {
            delivering.deliver_pending().await;
            wait_for_delivery(&delivering.delivery_due).await;
        }
    });
    if let Some(addr) = faucet.welcome_addr {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding the faucet's welcomes to {addr}"))?;
        println!("faucet welcomes on http://{addr}");
        let welcoming = faucet.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_welcomes(listener, welcoming).await {
                eprintln!("faucet: the welcome listener stopped: {e}");
            }
        });
    }
    let addr = file.faucet.addr.as_deref().unwrap_or("127.0.0.1:8140");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding the faucet to {addr}"))?;
    println!("faucet listening on http://{addr}");
    serve(listener, faucet).await?;
    Ok(())
}

/// Serve the public API ([`router`]) on `listener` until the process exits,
/// as the node's services are served: a connection slow to send a request
/// is closed.
pub async fn serve(listener: TcpListener, faucet: Arc<Faucet>) -> std::io::Result<()> {
    glass_node::rpc::serve(listener, router(faucet)).await
}

/// Serve the welcomes ([`welcome_router`]) on `listener` until the process
/// exits, as [`serve`] does.
pub async fn serve_welcomes(listener: TcpListener, faucet: Arc<Faucet>) -> std::io::Result<()> {
    glass_node::rpc::serve(listener, welcome_router(faucet)).await
}

/// The public API's routes. Each request is answered `503` once it has
/// taken as long as the node's services allow, but a claim, which may wait
/// for a payout to land: [`REDEEM_TIMEOUT`].
pub fn router(faucet: Arc<Faucet>) -> Router {
    let mut router = Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/status", get(status))
        .route("/login/{provider}", get(login))
        .route("/callback/{provider}", get(callback))
        .route("/tokens", post(issue));
    if faucet.names.is_some() {
        router = router.route("/names/login/{provider}", get(names_login));
    }
    if faucet.withdrawals.is_some() {
        router = router.route("/withdraw/login/{provider}", get(withdraw::login));
    }
    let mut router = router
        // The routes above; the claim's own limit is on its route.
        .layer(glass_node::rpc::timeout())
        .route(
            "/redeem",
            post(redeem).layer(glass_node::rpc::timeout_after(REDEEM_TIMEOUT)),
        )
        .with_state(faucet.clone());
    if let Some(names) = &faucet.names {
        router = router.merge(crate::names::routes(names.clone()));
    }
    router.layer(glass_node::rpc::cors())
}

/// Credit the genesis deposit, waiting while no proof service holds block 1.
async fn credit_genesis_deposit(
    wallet: &mut WalletService<NetworkProver>,
    deposit: &GenesisDeposit,
) -> anyhow::Result<()> {
    loop {
        match wallet.receive_genesis_deposit(deposit).await {
            Ok(balance) => {
                println!("faucet: credited the genesis deposit, {}", balance.0);
                return Ok(());
            }
            Err(Error::NotOnLedger) => {
                println!("faucet: waiting for block 1, which pays the genesis deposit");
                tokio::time::sleep(POLL).await;
            }
            Err(e) => return Err(e).context("crediting the genesis deposit"),
        }
    }
}

/// The welcome listener's routes, apart from [`router`]'s, which a proxy
/// serves publicly.
pub fn welcome_router(faucet: Arc<Faucet>) -> Router {
    Router::new()
        .route("/welcome", post(welcome))
        .route("/welcome-status", post(welcome_status))
        .layer(glass_node::rpc::timeout())
        .with_state(faucet)
}

/// The faucet's wallet directory under `[faucet] data_dir`.
fn data_dir(section: &FaucetSection) -> PathBuf {
    section
        .data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(".data/faucet"))
}

/// The address of the faucet's wallet in `[faucet] data_dir`, made there if
/// it has none: what the network's genesis deposit pays (`glass faucet
/// address`). A wallet made here asks no service for a root, so it binds
/// the genesis ledger: the network it is made for need not exist yet.
///
/// The address is consensus configuration (`[genesis_deposit] recipient`).
/// This leaves unreadable wallets in place and never rewrites an existing
/// keyfile. It takes the faucet's data-directory lock, so it fails while
/// the faucet runs.
pub async fn address(
    network: Network,
    prover: NetworkProver,
    section: &FaucetSection,
) -> anyhow::Result<Address> {
    let offline = Network {
        vrpc: None,
        archive: None,
        validator_url: None,
        ..network
    };
    let wallet = crate::own_wallet::open_faucet(offline, prover, &data_dir(section), None).await?;
    Ok(wallet.wallet.address())
}

/// Shift only campaign time. Token day numbers still label the date on
/// which each day starts. Provider account dates and OAuth TTLs are unchanged.
#[derive(Clone, Copy)]
struct CampaignClock {
    offset: u64,
}

impl CampaignClock {
    fn new(section: &FaucetSection) -> anyhow::Result<Self> {
        let hour = section.campaign_start_hour_utc.unwrap_or(0);
        anyhow::ensure!(
            hour < 24,
            "[faucet] campaign_start_hour_utc must be 0 to 23"
        );
        anyhow::ensure!(
            hour == 0 || section.campaign_start.is_some(),
            "[faucet] campaign_start_hour_utc needs campaign_start"
        );
        Ok(Self {
            offset: u64::from(hour) * 3600,
        })
    }

    fn at(self, unix_seconds: u64) -> u64 {
        unix_seconds.saturating_sub(self.offset)
    }

    fn today(self) -> u32 {
        tokens::day_of(self.at(now()))
    }
}

impl Faucet {
    /// Open the faucet's wallet in `[faucet] data_dir` and the providers
    /// whose client id and secret are set. When configured, the genesis
    /// deposit must pay the existing wallet. A wallet that never held coins
    /// waits for block 1 and credits that deposit. A faucet without a deposit
    /// can create a wallet and start empty.
    pub async fn open(
        network: Network,
        prover: NetworkProver,
        section: &FaucetSection,
        genesis_deposit: Option<GenesisDeposit>,
    ) -> anyhow::Result<Self> {
        Self::open_with_names(network, prover, section, genesis_deposit, None, &[]).await
    }

    /// [`Self::open`], serving the names service `names` too.
    pub async fn open_with_names(
        network: Network,
        prover: NetworkProver,
        section: &FaucetSection,
        genesis_deposit: Option<GenesisDeposit>,
        names: Option<&NamesSection>,
        reserved: &[(&str, &std::path::Path)],
    ) -> anyhow::Result<Self> {
        let clock = CampaignClock::new(section)?;
        let url = section
            .url
            .as_deref()
            .context("[faucet] url is required: the providers send users back to it")?
            .trim_end_matches('/');
        let issuer_name = section
            .issuer
            .as_deref()
            .unwrap_or(url)
            .trim_end_matches('/');
        let app = Url::parse(
            section
                .app
                .as_deref()
                .context("[faucet] app is required: claims return to it")?,
        )
        .context("parsing [faucet] app")?;
        let courier = section
            .courier
            .clone()
            .or(network.courier.clone())
            .context("the faucet delivers through a courier: set [faucet] courier")?;
        let sections = [&section.github, &section.x];
        let has_cutoff = section.created_before.is_some();
        let mut providers = Vec::new();
        for (defaults, section) in PROVIDERS.iter().zip(sections) {
            if let Some(provider) = provider(defaults, section, url, has_cutoff)? {
                providers.push(provider);
            }
        }
        let welcome_addr = match &section.welcome_addr {
            Some(addr) => {
                let addr: SocketAddr = addr.parse().context("parsing [faucet] welcome_addr")?;
                anyhow::ensure!(
                    addr.ip().is_loopback(),
                    "[faucet] welcome_addr must be a loopback address: anyone who reaches it \
                     is paid"
                );
                Some(addr)
            }
            None => None,
        };
        anyhow::ensure!(
            !providers.is_empty() || welcome_addr.is_some(),
            "no login provider is configured: set client_id and client_secret in [faucet.github] \
             or [faucet.x], or welcome_addr"
        );
        anyhow::ensure!(
            names.is_none() || providers.iter().any(|p| p.name == "x"),
            "[names] signs accounts in with X: set client_id and client_secret in [faucet.x]"
        );

        let campaign_providers: Vec<_> = match &section.campaign_providers {
            Some(chosen) => {
                let chosen: Vec<_> = chosen.iter().map(|p| p.to_string()).collect();
                for name in &chosen {
                    anyhow::ensure!(
                        providers.iter().any(|p| p.name == name),
                        "[faucet] campaign_providers names {name}, whose login is not configured \
                         in [faucet.{name}]"
                    );
                }
                anyhow::ensure!(
                    !chosen.is_empty() || section.campaign_start.is_none(),
                    "[faucet] campaign_providers is empty: the campaign needs a login"
                );
                let names = providers.iter().map(|p| p.name);
                names
                    .filter(|name| chosen.iter().any(|chosen| chosen == name))
                    .collect()
            }
            None => providers.iter().map(|p| p.name).collect(),
        };

        let data_dir = data_dir(section);
        let withdrawals = withdraw::Prepared::read(section, url, &providers, &data_dir)?;
        let new_accounts_only = section.new_accounts_only.unwrap_or(false);
        anyhow::ensure!(
            !new_accounts_only || withdrawals.as_ref().is_some_and(|w| w.has_prior()),
            "[faucet] new_accounts_only needs [faucet.withdrawals] on, with prior_records: they \
             say who enrolled before"
        );
        // The names service's configuration is checked, its data directory
        // against the faucet's own and every other service's, before the
        // faucet creates, locks or sets aside anything: a refused
        // configuration leaves every directory as it was.
        let names = match names {
            Some(names) => Some(Names::prepare(
                names,
                &[&[("the faucet's data_dir", data_dir.as_path())], reserved].concat(),
                &app,
                &courier,
            )?),
            None => None,
        };
        // The wallet and its claims live below `data_dir`. The lock is
        // held for the rest of this function, over the token records too.
        let chain = network.chain;
        let network_id = network.id();
        let crate::own_wallet::OwnWallet {
            mut wallet,
            dir,
            dir_lock: _dir_lock,
            ..
        } = match genesis_deposit {
            Some(deposit) => {
                crate::own_wallet::open_faucet(network, prover, &data_dir, Some(deposit.recipient))
                    .await?
            }
            None => crate::own_wallet::open(network, prover, &data_dir, "faucet").await?,
        };
        // Once, into a wallet that never held coins: a crash between its
        // creation and the credit leaves one.
        if let Some(deposit) = genesis_deposit
            && wallet.balance() == Value(0)
            && wallet.history().is_empty()
        {
            credit_genesis_deposit(&mut wallet, &deposit).await?;
        }
        let schedule = match &section.campaign_start {
            Some(date) => {
                let start = day_of_date(date)
                    .with_context(|| format!("[faucet] campaign_start {date:?} is not a date"))?;
                let days = section.campaign_days.unwrap_or(CAMPAIGN_DAYS);
                anyhow::ensure!(
                    (1..MAX_TOKENS as u32).contains(&days),
                    "[faucet] campaign_days must be from 1 to {}",
                    MAX_TOKENS - 1
                );
                Some(Schedule {
                    first: Campaign { start, days },
                    repeat: section.campaign_repeat.unwrap_or(false),
                })
            }
            None => {
                anyhow::ensure!(
                    section.campaign_repeat != Some(true),
                    "[faucet] campaign_repeat needs campaign_start: it repeats a campaign"
                );
                None
            }
        };
        anyhow::ensure!(
            providers.is_empty() || schedule.is_some() || names.is_some() || withdrawals.is_some(),
            "[faucet] campaign_start is required with a login provider: claims are paid during \
             a campaign"
        );
        let names = match names {
            Some(prepared) => Some(Arc::new(
                Names::open_prepared(
                    wallet.network().clone(),
                    ReqwestTransport::shared(),
                    wallet.wallet().prover().clone(),
                    prepared,
                )
                .await?,
            )),
            None => None,
        };
        let withdrawals = match withdrawals {
            Some(prepared) => Some(prepared.open(&data_dir).await?),
            None => None,
        };
        let cutoff = match &section.created_before {
            Some(date) => Some((
                day_of_date(date)
                    .with_context(|| format!("[faucet] created_before {date:?} is not a date"))?,
                date.clone(),
            )),
            None => None,
        };
        let token_files = ["tokens.key", "issued.json", "spent.json"].map(|name| dir.join(name));
        let window_file = dir.join("window.json");
        let today = clock.today();
        let window = schedule.and_then(|schedule| schedule.window(today));
        let welcomed_file = FileStorage::open(dir.join("welcomed.json"))?;
        // Written at the first start, so a restore that lost it can be
        // told from a faucet that has paid no welcome. Without it the
        // count starts from everything the wallet has paid, welcomes and
        // claims: never less than the welcomes paid, so a lost record
        // holds welcomes back rather than paying their budget again. A
        // new wallet has paid nothing and starts from 0.
        let welcome_spent = match welcomed_file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => serde_json::from_slice::<u64>(&bytes)
                .context("reading what the faucet's welcomes have paid")?,
            None => {
                let paid = wallet
                    .history()
                    .iter()
                    .filter(|t| t.direction == Direction::Sent)
                    .fold(0u64, |paid, t| paid.saturating_add(t.amount.0));
                if paid != 0 {
                    println!(
                        "faucet: welcomed.json is missing; welcomes count as having paid all \
                         {paid} the wallet has paid"
                    );
                }
                welcomed_file
                    .save(paid.to_string().as_bytes())
                    .await
                    .map_err(|e| anyhow::anyhow!(e))
                    .context("recording what the faucet's welcomes have paid")?;
                paid
            }
        };
        // What welcomes had paid when the window under way opened: as its
        // record says when the files on disk are its own, and otherwise
        // what they have paid now, as it opens.
        let mut welcomed = welcome_spent;
        if let Some(schedule) = schedule {
            // The window the files on disk are for, if they say: its first
            // day and its length, since keys are made for both. A record
            // that cannot be read names no window this one could be.
            let recorded = FileStorage::open(&window_file)?
                .load()
                .await
                .map_err(|e| anyhow::anyhow!(e))?
                .map(|bytes| serde_json::from_slice::<WindowRecord>(&bytes).ok());
            if schedule.repeat {
                // Files of another window (another first day, or as many
                // days from the same one after `campaign_days` changed),
                // or of no window they name (a campaign before it
                // repeated), are not this window's: they are deleted, and
                // its own made afresh, so every account enrols again under
                // the new keys.
                let recorded = recorded.flatten();
                let ours = recorded.as_ref().map(|record| record.window) == window;
                if ours && let Some(before) = recorded.and_then(|record| record.welcomed) {
                    welcomed = before;
                }
                if let Some(window) = window
                    && !ours
                    && token_files.iter().any(|file| file.exists())
                {
                    println!(
                        "faucet: the token secret and records on disk are not for the campaign \
                         window of {} days from day {}; they are deleted",
                        window.days, window.start
                    );
                }
                anyhow::ensure!(
                    ours || remove_token_files(&token_files),
                    "could not delete the token secret and records of an earlier campaign window"
                );
            } else if window.is_none() || recorded.is_some() {
                // A campaign that is over leaves no secret and no record of
                // who enrolled, and none is made again. Nor are a repeating
                // window's files taken for a campaign's.
                remove_token_files(&token_files);
                remove_token_files(std::slice::from_ref(&window_file));
            }
        }
        let live = match window {
            Some(window) => Some(Arc::new(
                open_window(
                    &token_files,
                    schedule
                        .is_some_and(|schedule| schedule.repeat)
                        .then_some(window_file.as_path()),
                    issuer_name,
                    window,
                    welcomed,
                )
                .await?,
            )),
            None => None,
        };
        // A stop between a claim's coin and the record of its token: the
        // wallet's history says which of the two it was. Before anything
        // is paid, and a record that cannot be settled stops the faucet,
        // since a later payment could take the id of one never made.
        let (paid, freed) = match &live {
            Some(live) => live
                .redeemer
                .recover(|transfer, to| {
                    wallet
                        .history()
                        .iter()
                        .any(|t| t.id == transfer && sent_mailbox(t) == Some(*to))
                })
                .await
                .context("settling the claims a restart cut short")?,
            None => (0, 0),
        };
        if (paid, freed) != (0, 0) {
            println!(
                "faucet: a restart cut {} claims short: {paid} had made their coin and spent \
                 their token, {freed} had not and keep it",
                paid + freed
            );
        }
        let amount = Value(section.amount.unwrap_or(100));
        let first_amount = Value(section.first_amount.unwrap_or(amount.0));
        let welcome_amount = Value(section.welcome_amount.unwrap_or(5));
        anyhow::ensure!(
            welcome_amount.0 > 0,
            "[faucet] welcome_amount must be above 0"
        );
        anyhow::ensure!(
            section.welcome_sigils_per_day != Some(0),
            "[faucet] welcome_sigils_per_day must be above 0"
        );
        let logins: Vec<_> = providers.iter().map(|p| p.name).collect();
        println!(
            "faucet: balance {}, {} a claim, logins {}, {}",
            wallet.balance().0,
            amount.0,
            if logins.is_empty() {
                "none".into()
            } else {
                logins.join(", ")
            },
            match welcome_addr {
                Some(_) => format!("{} a welcome", welcome_amount.0),
                None => "no welcomes".into(),
            }
        );
        // Pulled from as the request names.
        wallet.set_courier(Some(courier.clone()))?;
        let request = wallet.request_at(0, None, None)?.encode()?;
        let mut welcomes = Welcomes::default();
        welcomes.record_paid(&wallet, 0);
        Ok(Self {
            balance: AtomicU64::new(wallet.committed_balance().map_or(0, |balance| balance.0)),
            wallet: Mutex::new(wallet),
            schedule,
            clock,
            live: std::sync::RwLock::new(live.clone()),
            open: Mutex::new(Opened {
                live,
                reached: order(window),
            }),
            token_files,
            window_file,
            enrolment: Enrolment {
                cap: section.enrolment_cap,
                first_day: section.enrolments_first_day,
                per_day: section.enrolments_per_day,
            },
            issuer_name: issuer_name.to_owned(),
            names_origin: glass_wallet::names::service_origin(url),
            logins: Default::default(),
            sign_ins: SignIns::new(providers.iter().map(|p| (p.name, p.gate))),
            providers,
            campaign_providers,
            new_accounts_only,
            cutoff,
            // The token and user-info calls follow no redirect, as the
            // oauth2 crate asks of its HTTP client.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("glass-faucet")
                .timeout(Duration::from_secs(15))
                .build()?,
            chain,
            network_id,
            amount,
            first_amount,
            daily_claims: section.daily_claims.unwrap_or(true),
            welcome_budget: section.welcome_budget,
            welcome_spent: AtomicU64::new(welcome_spent),
            welcome_settled: AtomicU64::new(welcome_spent),
            welcome_sigils: section.welcome_sigils_per_day.map(|per_day| {
                std::sync::Mutex::new(SigilBucket::new(per_day, RecoveryInstant::now()))
            }),
            welcomed_file,
            welcomes: std::sync::Mutex::new(welcomes),
            welcomed: Notify::new(),
            delivery_due: Notify::new(),
            recovery_generation: AtomicU64::new(0),
            delivering: Mutex::new(DeliveryBatch::default()),
            fresh_deliveries: Default::default(),
            confirmed_worker: Default::default(),
            welcome_amount,
            welcome_addr,
            payout_landed: Notify::new(),
            courier,
            request,
            app,
            secure: url.starts_with("https://"),
            names,
            withdrawals,
        })
    }

    /// The names service, when it is served.
    pub fn names(&self) -> Option<&Arc<Names>> {
        self.names.as_ref()
    }

    fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// The login `name`, if the campaign takes sign-ins from it.
    fn campaign_provider(&self, name: &str) -> Option<&Provider> {
        self.provider(name)
            .filter(|p| self.campaign_providers.contains(&p.name))
    }

    /// Whether the campaign is not for the account `id` of `provider`,
    /// enrolled in the earlier one.
    fn enrolled_before(&self, provider: &str, id: &str) -> bool {
        let service = self.withdrawals.as_ref().filter(|_| self.new_accounts_only);
        service.is_some_and(|service| service.enrolled_before(provider, id))
    }

    /// The login cookie, `Secure` when the faucet is served over https.
    fn cookie(&self, state: &str, max_age: u64) -> String {
        let secure = if self.secure { " Secure;" } else { "" };
        format!("{COOKIE}={state}; Path=/; Max-Age={max_age}; HttpOnly;{secure} SameSite=Lax")
    }

    /// The app, with the login's outcome.
    fn back(&self, outcome: Outcome) -> Redirect {
        let mut url = self.app.clone();
        url.query_pairs_mut().append_pair("faucet", outcome.code());
        match outcome {
            Outcome::Issued { provider, .. } => {
                url.query_pairs_mut().append_pair("provider", provider);
            }
            Outcome::Young => {
                if let Some((_, date)) = &self.cutoff {
                    url.query_pairs_mut().append_pair("before", date);
                }
            }
            // The app words GitHub's rule and X's differently.
            Outcome::Inactive { provider } => {
                url.query_pairs_mut().append_pair("provider", provider);
            }
            _ => {}
        }
        Redirect::to(url.as_str())
    }

    /// The campaign or window of `today`, while the campaign is not over:
    /// its token secret, keys and records. When the campaign is over, or a
    /// window ends, the secret and the records of issued and spent tokens
    /// are deleted, here and on disk, and the keyed hashes of who enrolled
    /// can no longer be tested against an account; with a repeating
    /// schedule the next window's are then made, under a new secret.
    /// `None` too for a day whose window a later one has followed: a
    /// request that read the day just before midnight is answered as after
    /// a campaign's end, and the later window is left as it is.
    async fn live(&self, today: u32) -> Option<Arc<Live>> {
        let window = self.schedule?.window(today);
        {
            let live = self.live.read().unwrap();
            if let Some(live) = live.as_ref() {
                if Some(live.window) == window {
                    return Some(live.clone());
                }
                if order(window) < order(Some(live.window)) {
                    return None;
                }
            }
        }
        {
            // The secret is out of use at once.
            let mut live = self.live.write().unwrap();
            if live
                .as_ref()
                .is_some_and(|live| order(Some(live.window)) < order(window))
            {
                *live = None;
            }
        }
        // The deletion can wait on a record being written, and whoever
        // asked may leave meanwhile (a request cancelled, say), so the
        // window is let go of only at its end and any later call takes it
        // up again.
        let mut open = self.open.lock().await;
        if order(window) < open.reached {
            return None;
        }
        open.reached = order(window);
        if let Some(current) = open.live.as_ref() {
            if Some(current.window) == window {
                *self.live.write().unwrap() = Some(current.clone());
                return Some(current.clone());
            }
            // The records are closed first, which waits for any being
            // written: a sign-in or claim that began before midnight then
            // writes nothing after the files are gone.
            current.issuer.clear().await;
            current.redeemer.clear().await;
            // A file left behind would be taken for the next window's.
            if !remove_token_files(&self.token_files) && window.is_some() {
                return None;
            }
            let ended = current.window.start;
            open.live = None;
            if window.is_some() {
                println!(
                    "faucet: the campaign window from day {ended} is over; its token secret and \
                     records are deleted"
                );
            } else {
                println!("faucet: the campaign is over; its token secret and records are deleted");
            }
        }
        let window = window?;
        // Only a repeating schedule gets here: a campaign's own window is
        // opened at start.
        let window_file = self
            .schedule
            .is_some_and(|schedule| schedule.repeat)
            .then_some(self.window_file.as_path());
        let welcomed = self.welcome_settled.load(Ordering::Relaxed);
        match open_window(
            &self.token_files,
            window_file,
            &self.issuer_name,
            window,
            welcomed,
        )
        .await
        {
            Ok(live) => {
                let live = Arc::new(live);
                open.live = Some(live.clone());
                *self.live.write().unwrap() = Some(live.clone());
                println!(
                    "faucet: the campaign window from day {} is open",
                    window.start
                );
                Some(live)
            }
            Err(e) => {
                eprintln!("faucet: could not open the campaign window: {e:#}");
                None
            }
        }
    }

    /// [`Self::live`] now, and the day it is for: read again if the day
    /// turned while the first read waited and found a later window open.
    async fn live_now(&self) -> (u32, Option<Arc<Live>>) {
        let today = self.clock.today();
        let live = self.live(today).await;
        let again = self.clock.today();
        if live.is_none() && again != today {
            return (again, self.live(again).await);
        }
        (today, live)
    }

    /// The campaign or window, if `today` is one of its days.
    fn running(&self, today: u32) -> Option<Campaign> {
        self.schedule
            .and_then(|schedule| schedule.window(today))
            .filter(|window| window.runs(today))
    }

    /// The token requests `tokens` (hex) of a sign-in on `first`, begun at
    /// `now` (campaign-adjusted seconds): the first token's and one for each campaign
    /// day after it, and `first` today, or yesterday within [`FIRST_GRACE`]
    /// of the day boundary, for a sign-in whose requests were made just before
    /// it. Later in the day, naming yesterday would have today's token
    /// signed along with the first: a day's amount more than a sign-in
    /// today is owed.
    fn sign_in(tokens: &str, first: u32, now: u64, campaign: &Campaign) -> Option<Vec<u8>> {
        let today = tokens::day_of(now);
        let just_past_midnight = now % DAY < FIRST_GRACE.as_secs();
        if first != today && !(just_past_midnight && first.checked_add(1) == Some(today)) {
            return None;
        }
        hex::decode(tokens)
            .ok()
            .filter(|requests| tokens::well_formed(requests, campaign, first))
    }

    /// What welcomes may have paid by the end of `today`
    /// ([`welcome_allowed`]).
    /// With a repeating schedule welcomes pay only from a window that is
    /// open, its record written: from what welcomes had paid when it
    /// opened. Before today's window has opened (no request or tick has
    /// asked for it since midnight), or when it could not be, nothing:
    /// whoever asks opens it first ([`Self::live`]), as the welcome
    /// handler and the payout worker do.
    fn welcome_allowed(&self, today: u32) -> Option<u64> {
        let repeat = self.schedule.is_some_and(|schedule| schedule.repeat);
        let mut welcomed = 0;
        if repeat && self.welcome_budget.is_some() {
            let window = self.schedule.and_then(|schedule| schedule.window(today));
            match self.live.read().unwrap().as_ref() {
                Some(live) if Some(live.window) == window => welcomed = live.welcomed,
                _ => return Some(0),
            }
        }
        welcome_allowed(self.welcome_budget, self.schedule, today, welcomed)
    }

    /// Write out what welcomes have paid. Only [`Self::pay_batch`]
    /// calls it, under the wallet's lock, so writes do not cross.
    async fn save_welcomed(&self, spent: u64) -> Result<(), glass_wallet::storage::StorageError> {
        self.welcomed_file
            .save(&serde_json::to_vec(&spent).expect("a number"))
            .await
    }

    /// How many more welcomes `today`'s allowance has room for, counting
    /// those paid and a batch counted and not yet settled.
    fn welcome_room(&self, today: u32) -> usize {
        self.welcome_allowed(today).map_or(usize::MAX, |allowed| {
            let left = allowed.saturating_sub(self.welcome_spent.load(Ordering::Relaxed));
            usize::try_from(left / self.welcome_amount.0).unwrap_or(usize::MAX)
        })
    }

    /// Whether `count` more welcomes fit the budget today.
    fn welcomes_fit(&self, count: u64) -> bool {
        self.welcome_allowed(self.clock.today())
            .is_none_or(|allowed| {
                self.welcome_spent
                    .load(Ordering::Relaxed)
                    .saturating_add(self.welcome_amount.0.saturating_mul(count))
                    <= allowed
            })
    }

    /// The payment request a claim or welcome pays, if the faucet can pay
    /// it `amount`.
    fn payable(&self, request: &str, amount: Value) -> Option<PaymentRequest> {
        let request = PaymentRequest::parse(request, self.chain, self.network_id).ok()?;
        (delivers_to(&request, &self.courier) && request.amount_to_pay(Some(amount)).is_ok())
            .then_some(request)
    }

    /// Finish a login: the provider's answer to `state`, checked against the
    /// browser's `cookie`, then the account's token requests put on record.
    /// The account's id is used for its nullifier and stored nowhere; a
    /// campaign sign-in's record logs it.
    ///
    /// A login whose record is gone (expired, used, or another browser's)
    /// goes back to the app the state says started it
    /// ([`Self::back_unknown`]). `addr` is the client address the callback
    /// came from, for a campaign sign-in's record.
    async fn finish(
        &self,
        provider: &str,
        cookie: Option<&str>,
        query: CallbackQuery,
        addr: Option<IpAddr>,
    ) -> Back {
        let now = Instant::now();
        let started = Started::of(query.state.as_deref());
        let Some(state) = query
            .state
            .clone()
            .filter(|state| Some(state.as_str()) == cookie)
        else {
            return self.back_unknown(started, NamesOutcome::Expired, Outcome::Expired);
        };
        let Some(login) = self.logins.lock().unwrap().take(&state, now) else {
            return self.back_unknown(started, NamesOutcome::Expired, Outcome::Expired);
        };
        let Some(provider) = self.provider(provider).filter(|p| p.name == login.provider) else {
            return match login.kind {
                LoginKind::Names { cli } => self.back_names_for(cli, NamesOutcome::Expired, None),
                LoginKind::Withdraw { .. } => {
                    Back::To(self.back_withdraw(Some(login.provider), &withdraw::Outcome::Expired))
                }
                LoginKind::Faucet { .. } => Back::To(self.back_url(Outcome::Expired)),
            };
        };
        match login.kind {
            LoginKind::Faucet {
                requests,
                first,
                names,
                start,
            } => {
                let origin = start.finished(addr, now);
                let (outcome, signed_in) = self
                    .finish_faucet(
                        provider,
                        login.verifier,
                        query,
                        &requests,
                        first,
                        names,
                        origin,
                    )
                    .await;
                Back::To(self.back_faucet(outcome, signed_in.as_ref()))
            }
            LoginKind::Names { cli } => {
                let (outcome, signed_in) = self.finish_names(provider, login.verifier, query).await;
                self.back_names_for(cli, outcome, signed_in.as_ref())
            }
            LoginKind::Withdraw { code, start } => {
                let origin = start.finished(addr, now);
                let outcome = self
                    .finish_withdraw(provider, login.verifier, query, code, origin)
                    .await;
                Back::To(self.back_withdraw(Some(provider.name), &outcome))
            }
        }
    }

    fn back_url(&self, outcome: Outcome) -> String {
        self.back(outcome)
            .into_response()
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    /// [`Self::back_url`], with a names sign-in's return in the fragment
    /// ([`crate::names::signed_in_fragment`]) when the sign-in issued one: the
    /// faucet's page, which a wallet launched, offers it to that wallet.
    /// In the fragment, so the one-time code never reaches the app's
    /// server. With it, `service`: the origin of the names service that
    /// issued the code, this faucet's own ([`Self::names_origin`]), which
    /// the faucet page and the wallet compare with the names service they
    /// are configured with before offering or sending the code. It is a
    /// label to compare, never where anything is sent.
    fn back_faucet(&self, outcome: Outcome, signed_in: Option<&crate::names::SignedIn>) -> String {
        let back = self.back_url(outcome);
        match (signed_in, Url::parse(&back)) {
            (Some(signed_in), Ok(mut url)) => {
                let mut fragment = crate::names::signed_in_fragment(signed_in);
                if let Some(origin) = &self.names_origin {
                    fragment.push('&');
                    fragment.push_str(
                        &oauth2::url::form_urlencoded::Serializer::new(String::new())
                            .append_pair("service", origin)
                            .finish(),
                    );
                }
                url.set_fragment(Some(&fragment));
                url.to_string()
            }
            _ => back,
        }
    }

    /// Back from a login with no record to say what it was: to the wallet
    /// app with `names` where its state says a names sign-in started it (a
    /// result page saying so where it says the CLI started it), with the
    /// withdrawal sign-in's own answer where it says that did, else to the
    /// faucet's with `faucet`. Only the choice between the configured apps
    /// and a page with no code is the state's.
    fn back_unknown(&self, started: Started, names: NamesOutcome, faucet: Outcome) -> Back {
        match started {
            Started::Names { cli } => self.back_names_for(cli, names, None),
            Started::Withdraw { provider } => {
                let outcome = match faucet {
                    Outcome::Expired => withdraw::Outcome::Expired,
                    _ => withdraw::Outcome::Failed,
                };
                Back::To(self.back_withdraw(provider, &outcome))
            }
            Started::Faucet => Back::To(self.back_url(faucet)),
        }
    }

    /// Back from a names sign-in: to the app ([`Self::back_names`]), or,
    /// for one the CLI started (`cli`), a result page of the names
    /// service's own, which shows the command that registers the code
    /// with this faucet's [`Self::names_origin`] as the issuing service
    /// ([`crate::names::cli_page`]).
    fn back_names_for(
        &self,
        cli: bool,
        outcome: NamesOutcome,
        signed_in: Option<&crate::names::SignedIn>,
    ) -> Back {
        match cli && self.names.is_some() {
            true => Back::Page(crate::names::cli_page(
                outcome,
                signed_in,
                self.names_origin.as_deref(),
            )),
            false => Back::To(self.back_names(outcome, signed_in)),
        }
    }

    fn back_names(
        &self,
        outcome: NamesOutcome,
        signed_in: Option<&crate::names::SignedIn>,
    ) -> String {
        match &self.names {
            Some(names) => names.back(outcome, signed_in),
            None => self.back_url(Outcome::Expired),
        }
    }

    /// Finish a names sign-in: a one-time code for the verified X account
    /// and its handle, which bind nothing until a wallet registers with the
    /// code. No campaign rule applies and no enrolment is made or spent.
    async fn finish_names(
        &self,
        provider: &Provider,
        verifier: PkceCodeVerifier,
        query: CallbackQuery,
    ) -> (NamesOutcome, Option<crate::names::SignedIn>) {
        let Some(code) = self.callback_code(provider, query) else {
            return (NamesOutcome::Denied, None);
        };
        let Some(names) = &self.names else {
            return (NamesOutcome::Expired, None);
        };
        let account = self.account(provider, code, verifier).await;
        self.count_sign_in(provider, account.is_ok());
        let account = match account {
            Ok((account, _)) => account,
            Err(e) => {
                eprintln!("names: {} login failed: {e:#}", provider.name);
                return (NamesOutcome::Failed, None);
            }
        };
        let Some(handle) = account.handle else {
            eprintln!(
                "names: the {} user info has no handle at {}",
                provider.name, provider.handle
            );
            return (NamesOutcome::Failed, None);
        };
        let name = account.name.unwrap_or_default();
        match names.signed_in(&account.id, &handle, &name).await {
            Some(signed_in) => (NamesOutcome::SignedIn, Some(signed_in)),
            None => (NamesOutcome::Failed, None),
        }
    }

    /// Finish a campaign sign-in for the token `requests` of a sign-in on
    /// `first`. With `names` (a wallet launched it, [`LoginQuery::names`]),
    /// an X sign-in is X's word on who holds the account's handle, whatever
    /// the campaign answers: as soon as X has verified the account it is
    /// recorded, once, by [`Names::signed_in`], exactly as the names
    /// service's own sign-in records it, so stale bindings are suspended
    /// and superseded codes dropped even for a sign-in the campaign
    /// declines. A suspension that cannot be saved is refused from memory
    /// by the names service and changes nothing of the campaign's outcome;
    /// it issues no code. The code issued is held back until the campaign
    /// answers ([`Names::release`]): a sign-in the campaign admits gets it,
    /// for the wallet to register with its own signature if its user says
    /// yes, only if it is still current, as it is not once a newer sign-in
    /// for the account or the handle has been recorded meanwhile; any other
    /// outcome withdraws it. Nothing else of the campaign changes: the code
    /// is no enrolment, and no enrolment is a code. None for any other
    /// provider, without `[names]`, without `names`, or for a sign-in not
    /// admitted. `origin` is for the sign-in record.
    #[allow(clippy::too_many_arguments)]
    async fn finish_faucet(
        &self,
        provider: &Provider,
        verifier: PkceCodeVerifier,
        query: CallbackQuery,
        requests: &[u8],
        first: u32,
        names: bool,
        origin: SignInOrigin,
    ) -> (Outcome, Option<crate::names::SignedIn>) {
        let Some(code) = self.callback_code(provider, query) else {
            return (Outcome::Denied, None);
        };
        let account = self.account(provider, code, verifier).await;
        // The campaign's activity minimums read counts from the user info:
        // without one a set minimum needs, the provider has not given what
        // the sign-in needs, so it fails and counts as failed, not verified.
        // An account turned away for having enrolled before needs none, and
        // GitHub is not asked for its contributions.
        let active = match &account {
            Ok((account, _)) if self.enrolled_before(provider.name, &account.id) => Some(false),
            Ok((account, _)) => provider
                .active(account)
                .inspect_err(|(what, at)| {
                    eprintln!(
                        "faucet: the {} user info has no {what} at {at}",
                        provider.name
                    )
                })
                .ok(),
            Err(_) => None,
        };
        // GitHub's contributions before the cutoff are read with the user's
        // own token, after the user info; a count the faucet cannot read
        // fails the sign-in alike. `prior` is what was counted, when it was.
        let (active, prior) = match (&account, active) {
            (Ok((account, token)), Some(true)) => {
                match self.prior_activity(provider, account, token, first).await {
                    Ok(prior) => (Some(provider.prior_active(prior)), prior),
                    Err(e) => {
                        eprintln!("faucet: {} login failed: {e:#}", provider.name);
                        (None, None)
                    }
                }
            }
            _ => (active, None),
        };
        self.count_sign_in(provider, active.is_some());
        // The token is dropped here: it is never kept.
        let account = match account {
            Ok((account, _)) => account,
            Err(e) => {
                eprintln!("faucet: {} login failed: {e:#}", provider.name);
                return (Outcome::Failed, None);
            }
        };
        let Some(active) = active else {
            return (Outcome::Failed, None);
        };
        self.finish_faucet_for(
            provider, account, active, prior, requests, first, names, origin,
        )
        .await
    }

    /// [`Self::finish_faucet`] once `provider` has verified `account`,
    /// `active` if it shows the activity the provider's minimums ask
    /// ([`Provider::active`], [`Self::prior_activity`]), `prior` its
    /// contributions before the cutoff if they were counted.
    #[allow(clippy::too_many_arguments)]
    async fn finish_faucet_for(
        &self,
        provider: &Provider,
        account: Account,
        active: bool,
        prior: Option<Contributed>,
        requests: &[u8],
        first: u32,
        names: bool,
        origin: SignInOrigin,
    ) -> (Outcome, Option<crate::names::SignedIn>) {
        let service = self
            .names
            .as_deref()
            .filter(|_| names && provider.name == "x");
        // X's word on the handle, recorded once, before the campaign
        // answers. The campaign's outcome does not depend on it: a
        // suspension that cannot be saved is refused from memory all the
        // same, and only issues no code.
        let signed_in = match (service, &account.handle) {
            (Some(service), Some(handle)) => {
                service
                    .signed_in(
                        &account.id,
                        handle,
                        account.name.as_deref().unwrap_or_default(),
                    )
                    .await
            }
            _ => None,
        };
        let outcome = self
            .admit_account(provider, &account, active, prior, requests, first, origin)
            .await;
        let signed_in = match (service, signed_in) {
            (Some(service), Some(signed_in)) => {
                service.release(signed_in, matches!(outcome, Outcome::Issued { .. }))
            }
            _ => None,
        };
        (outcome, signed_in)
    }

    /// The campaign's answer to a sign-in `provider` verified for
    /// `account`: enrolled in the earlier campaign, when this one is for new
    /// accounts only; else too young for the campaign's cutoff, counted as
    /// `young`; then, past it, too little activity for the provider's
    /// minimums (not `active`), counted as `inactive`; or [`Self::admit`]. Nothing is put on record for an
    /// account turned away, and user info without a creation date the
    /// cutoff needs fails the sign-in. Every other answer is put in the
    /// sign-in record ([`Self::record_sign_in`]), with `prior`, the
    /// account's contributions before the cutoff if they were counted, and
    /// `origin`, where the sign-in came from.
    #[allow(clippy::too_many_arguments)]
    async fn admit_account(
        &self,
        provider: &Provider,
        account: &Account,
        active: bool,
        prior: Option<Contributed>,
        requests: &[u8],
        first: u32,
        origin: SignInOrigin,
    ) -> Outcome {
        if self.enrolled_before(provider.name, &account.id) {
            self.record_sign_in(provider, account, prior, Gate::EnrolledBefore, None, origin);
            return Outcome::EnrolledBefore;
        }
        if let Some((cutoff, _)) = &self.cutoff {
            let Some(created) = account.created else {
                eprintln!(
                    "faucet: the {} user info has no creation date at {}",
                    provider.name, provider.created
                );
                return Outcome::Failed;
            };
            if created >= *cutoff {
                self.sign_ins.count(provider.name, |count| count.young += 1);
                self.record_sign_in(provider, account, prior, Gate::Young, None, origin);
                return Outcome::Young;
            }
        }
        if !active {
            self.sign_ins
                .count(provider.name, |count| count.inactive += 1);
            self.record_sign_in(provider, account, prior, Gate::Inactive, None, origin);
            return Outcome::Inactive {
                provider: provider.name,
            };
        }
        let outcome = self
            .admit(provider.name, &account.id, requests, first)
            .await;
        let new = match outcome {
            Outcome::Issued { new, .. } => Some(new),
            Outcome::Claimed => Some(false),
            _ => None,
        };
        self.record_sign_in(provider, account, prior, Gate::Passed, new, origin);
        outcome
    }

    /// Log the sign-in record of a campaign sign-in `provider` verified
    /// for `account`, past or turned away by the `gate`, and count it in
    /// `/status`'s buckets of the gate's numbers
    /// ([`SignInCount::activity`]): what the account looked like at the
    /// gate, so that the effect of a stricter gate on past sign-ins can be
    /// told. `new` is whether the sign-in enrolled the account (`false`
    /// for one enrolled already, with this wallet or another), `None`
    /// when the campaign enrolled nothing, including when the gate passed
    /// the account but its enrolment record could not be written. `origin`
    /// is where the sign-in came from, logged and not counted. One line,
    /// `faucet: ` then [`SignInRecord::line`].
    fn record_sign_in(
        &self,
        provider: &Provider,
        account: &Account,
        prior: Option<Contributed>,
        gate: Gate,
        new: Option<bool>,
        origin: SignInOrigin,
    ) {
        let record = SignInRecord {
            provider: provider.name,
            id: account.id.clone(),
            gate,
            new,
            created: account.created,
            numbers: provider.gate_numbers(account, prior),
            seen: account.seen.clone(),
            origin,
        };
        println!("faucet: {}", record.line());
        self.sign_ins.count(provider.name, |count| {
            count.activity.add(gate, &record.numbers);
        });
    }

    /// What every way to join ends in: `requests`, of a sign-in on
    /// `first`, put on record for the account `user` of `provider`, if
    /// there is a place for it.
    async fn admit(
        &self,
        provider: &'static str,
        user: &str,
        requests: &[u8],
        first: u32,
    ) -> Outcome {
        self.admit_on(self.clock.today(), provider, user, requests, first)
            .await
    }

    /// [`Self::admit`] on `today`. A sign-in whose requests were made in
    /// a window since ended (begun just before midnight) is for keys that
    /// window had, and is turned away as one after a campaign's end is. With
    /// the withdrawal sign-in on, a new enrolment is also when it first saw
    /// the account, put on record there before the enrolment is, or the
    /// sign-in fails.
    async fn admit_on(
        &self,
        today: u32,
        provider: &'static str,
        user: &str,
        requests: &[u8],
        first: u32,
    ) -> Outcome {
        let Some(live) = self.live(today).await else {
            return Outcome::Closed;
        };
        let campaign = live.window;
        if !campaign.runs(today) || !campaign.runs(first) {
            return Outcome::Closed;
        }
        let nullifier = tokens::nullifier(&live.secret, provider, user);
        let allowed = self.enrolment.allowed(&campaign, today);
        let cap = self.enrolment.cap.unwrap_or(u32::MAX);
        let seen = async {
            if let Some(service) = &self.withdrawals {
                service.mark_seen(provider, user, now()).await?;
            }
            Ok(())
        };
        match live
            .issuer
            .admit_after(seen, &nullifier, requests, first, allowed, cap)
            .await
        {
            Ok(Ok(new)) => Outcome::Issued { provider, new },
            Ok(Err(Refused::Issued)) => Outcome::Claimed,
            Ok(Err(Refused::Full)) => Outcome::Full,
            Ok(Err(Refused::Later)) => Outcome::Later,
            Ok(Err(Refused::Closed)) => Outcome::Closed,
            Err(e) => {
                eprintln!("faucet: {e:#}");
                Outcome::Failed
            }
        }
    }

    /// The code a login's callback brings, or `None` when `provider` sent
    /// the user back without one (cancelled there), counted as denied.
    fn callback_code(&self, provider: &Provider, query: CallbackQuery) -> Option<String> {
        let (None, Some(code)) = (query.error, query.code) else {
            self.sign_ins
                .count(provider.name, |count| count.denied += 1);
            return None;
        };
        Some(code)
    }

    /// Count a sign-in whose callback brought a code: `verified` when the
    /// provider gave an account with all the sign-in needs, else failed.
    fn count_sign_in(&self, provider: &Provider, verified: bool) {
        self.sign_ins.count(provider.name, |count| match verified {
            true => {
                count.verified += 1;
                count.last_verified = Some(now());
            }
            false => count.failed += 1,
        });
    }

    /// What `account`, which `provider` verified for a campaign sign-in on
    /// `first`, shows of the contributions before the cutoff date that
    /// `min_prior_contributions` and `min_recent_contributions` ask,
    /// counted at GitHub with the user's own `token`
    /// ([`Self::prior_contributions`]): the counts, both read when either
    /// minimum is set, which [`Provider::prior_active`] holds to the
    /// minimums. `None`, with no request made, when the answer cannot
    /// matter: with neither minimum set, for an account with no creation
    /// date or too young (the cutoff answers those), with no campaign window
    /// open for the sign-in (`closed`), and for an account already enrolled,
    /// which is not checked again. `Err` when a count cannot be read.
    async fn prior_activity(
        &self,
        provider: &Provider,
        account: &Account,
        token: &AccessToken,
        first: u32,
    ) -> anyhow::Result<Option<Contributed>> {
        let (Some(minimums), Some((cutoff, _))) = (&provider.min_contributions, &self.cutoff)
        else {
            return Ok(None);
        };
        let Some(created) = account.created.filter(|created| created < cutoff) else {
            return Ok(None);
        };
        let today = self.clock.today();
        let Some(live) = self
            .live(today)
            .await
            .filter(|live| live.window.runs(today) && live.window.runs(first))
        else {
            return Ok(None);
        };
        let nullifier = tokens::nullifier(&live.secret, provider.name, &account.id);
        if live.issuer.enrolled_as(&nullifier).await {
            return Ok(None);
        }
        self.prior_contributions(&minimums.url, token, created, *cutoff)
            .await
            .map(Some)
    }

    /// How many repositories the account of `token`, made on the day
    /// `created`, created, and issues, pull requests and pull request
    /// reviews it opened or gave, dated before the day `cutoff`, by
    /// GitHub's GraphQL API at `url`: one query, each of whose collections
    /// spans at most a year ([`contribution_spans`]); and how many of them
    /// in the year before `cutoff`, one more collection of that query
    /// ([`recent_span`]). `created` is before `cutoff`. Commits are not
    /// counted: GitHub dates them by their author date, which whoever makes
    /// them chooses. An answer with `errors`, or without one of the counts,
    /// is an error, as is a refusal, logged by its bounded excerpt.
    async fn prior_contributions(
        &self,
        url: &str,
        token: &AccessToken,
        created: u32,
        cutoff: u32,
    ) -> anyhow::Result<Contributed> {
        let spans = contribution_spans(created, cutoff);
        let recent = recent_span(created, cutoff);
        let query = serde_json::json!({ "query": contributions_query(&spans, &recent) });
        let answer = self
            .graphql(url, token, &query, "the contributions")
            .await?;
        let counted = |alias: &str| -> anyhow::Result<u64> {
            let mut total = 0u64;
            for field in CONTRIBUTIONS {
                let at = format!("/data/viewer/{alias}/{field}");
                let count = answer
                    .pointer(&at)
                    .and_then(serde_json::Value::as_u64)
                    .with_context(|| format!("the contributions have no count at {at}"))?;
                total = total.saturating_add(count);
            }
            Ok(total)
        };
        let mut prior = 0u64;
        for span in 0..spans.len() {
            prior = prior.saturating_add(counted(&format!("c{span}"))?);
        }
        Ok(Contributed {
            prior,
            recent: counted("recent")?,
        })
    }

    /// The answer of the GraphQL API at `url` to `query`, asked with the
    /// user's `token` for `what`. An answer with `errors` is an error, as is
    /// a refusal, logged by its bounded excerpt.
    async fn graphql(
        &self,
        url: &str,
        token: &AccessToken,
        query: &serde_json::Value,
        what: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let response = self
            .http
            .post(url)
            .bearer_auth(token.secret())
            .header(header::ACCEPT, "application/json")
            .json(query)
            .send()
            .await
            .with_context(|| format!("counting {what}"))?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!(
                "{what} answered {status}: {}",
                error_excerpt(response).await
            );
        }
        let answer: serde_json::Value = response
            .json()
            .await
            .with_context(|| format!("reading {what}"))?;
        if let Some(errors) = answer.get("errors").filter(|errors| !errors.is_null()) {
            anyhow::bail!(
                "{what} answered errors: {}",
                excerpt(errors.to_string().as_bytes())
            );
        }
        Ok(answer)
    }

    /// The signed-in account, and the token it was read with: the code
    /// exchanged for a token, which reads the provider's user info. The
    /// token is for counting what GitHub's minimums need; it is
    /// never kept or logged.
    async fn account(
        &self,
        provider: &Provider,
        code: String,
        verifier: PkceCodeVerifier,
    ) -> anyhow::Result<(Account, AccessToken)> {
        let token = provider
            .client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(verifier)
            .request_async(&self.http)
            .await
            .context("exchanging the code")?;
        let response = self
            .http
            .get(&provider.userinfo_url)
            .bearer_auth(token.access_token().secret())
            .header(header::ACCEPT, "application/json")
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            // The provider's own error text says why it refused (an
            // account's state, a missing scope); it never holds the token.
            anyhow::bail!(
                "the user info answered {status}: {}",
                error_excerpt(response).await
            );
        }
        let info: serde_json::Value = response.json().await.context("reading the user info")?;
        let account = provider.read_account(&info)?;
        Ok((account, token.access_token().clone()))
    }

    /// Spend `token` on a claim paying `request`: a first token pays
    /// `first_amount` on any day of the campaign, a day's token `amount` on
    /// its day, unless daily claims are off, when a day's token is
    /// [`Redeemed::Paused`] and released unspent, with nothing written and
    /// no coin made. The token is held in memory first, so two at once pay once;
    /// written out as being paid before its coin is made, so a restart
    /// between the two does not pay it again; and recorded as spent once
    /// the coin is made, or released if none was.
    pub async fn redeem(&self, token: &str, request: &str) -> Redeemed {
        if self.payable(request, self.amount).is_none()
            && self.payable(request, self.first_amount).is_none()
        {
            return Redeemed::Request;
        }
        let Ok(token) = hex::decode(token) else {
            return Redeemed::Token;
        };
        let today = self.clock.today();
        let Some(live) = self.live(today).await else {
            return Redeemed::Token;
        };
        let redeemer = &live.redeemer;
        let (nonce, kind) = match redeemer
            .reserve(&live.secret, &token, &live.window, today)
            .await
        {
            Ok(reserved) => reserved,
            Err(Rejected::Token) => return Redeemed::Token,
            Err(Rejected::Spent) => return Redeemed::Spent,
            Err(Rejected::Paying) => return Redeemed::Pending,
        };
        if kind == Kind::Day && !self.daily_claims {
            redeemer.release(&nonce);
            return Redeemed::Paused;
        }
        let amount = match kind {
            Kind::First => self.first_amount,
            Kind::Day => self.amount,
        };
        let Some(request) = self.payable(request, amount) else {
            redeemer.release(&nonce);
            return Redeemed::Request;
        };
        let outcome = self.pay(request, amount, &nonce, kind, redeemer).await;
        if outcome != Redeemed::Paid {
            redeemer.release(&nonce);
        }
        outcome
    }

    /// Pay one claim with the token `nonce`, waiting up to [`WAIT`] for the
    /// last payout to land. [`Redeemed::Paid`] once a coin is made, which
    /// the wallet then publishes, now or later ([`Self::settle`]), and the
    /// token is spent; any other outcome made no coin, and the caller
    /// releases the token. `redeemer` keeps the records of the window the
    /// token was checked in.
    async fn pay(
        &self,
        request: PaymentRequest,
        amount: Value,
        nonce: &Nonce,
        kind: Kind,
        redeemer: &Redeemer,
    ) -> Redeemed {
        let _reservation = ClaimReservation::new(&self.welcomes, request.mailbox().0, amount);
        let deadline = Instant::now() + WAIT;
        loop {
            // Register before trying the wallet so a landing between the
            // attempt and the wait cannot cost a whole poll interval.
            let landed = self.payout_landed.notified();
            let mut wallet = self.wallet.lock().await;
            let outcome = self
                .try_claim(&mut wallet, &request, amount, nonce, kind, redeemer)
                .await;
            self.note_balance(&wallet);
            match outcome {
                Some(outcome) => return outcome,
                None if Instant::now() >= deadline => return Redeemed::Busy,
                None => {}
            }
            drop(wallet);
            tokio::select! {
                () = landed => {},
                () = tokio::time::sleep(POLL) => {},
            }
        }
    }

    /// One try at paying a claim, holding the wallet throughout: `None`
    /// while the last payout has not landed, to be tried again.
    async fn try_claim(
        &self,
        wallet: &mut WalletService<NetworkProver>,
        request: &PaymentRequest,
        amount: Value,
        nonce: &Nonce,
        kind: Kind,
        redeemer: &Redeemer,
    ) -> Option<Redeemed> {
        // Ratchet on the last payout first, as the payment itself would: no
        // coin can be made until it lands, and a claim that waits for it
        // writes nothing meanwhile.
        if wallet.ratchet_pending() {
            match wallet.ratchet().await {
                Ok(RatchetOutcome::Landed(batch)) => {
                    self.start_confirmed_delivery(wallet, &batch.confirmed);
                    self.delivery_due.notify_one();
                }
                Ok(RatchetOutcome::NotLanded { .. } | RatchetOutcome::Replaced { .. })
                | Err(Error::Unattested) => return None,
                Err(e) => {
                    eprintln!("faucet: a payout failed: {e}");
                    return Some(Redeemed::Failed);
                }
            }
        }
        // The coin is saved before it is published, and the faucet may be
        // stopped at any point after. So the token is written out first,
        // with the payment the coin will be: the next in the wallet's
        // history, which nothing else adds to while this claim holds the
        // wallet. A restart then finds the token spent if that payment is
        // there ([`Redeemer::recover`]). A token that cannot be written out
        // is not paid.
        let made = wallet.history().len();
        if let Err(e) = redeemer
            .paying(nonce, kind, made as u64, &request.mailbox().0)
            .await
        {
            eprintln!("faucet: could not record a claim being paid; not paid: {e:#}");
            return Some(Redeemed::Failed);
        }
        let recipient = Recipient {
            to: request.clone(),
            amount: Some(amount),
            destination: None,
            tell_sender: false,
            intent: None,
            attach_card: None,
            expect: None,
            require_unpaid: false,
            listed: None,
            note: None,
        };
        let result = self
            .pay_batch(wallet, self.clock.today(), Some(recipient))
            .await;
        let paid = wallet.history().len() > made;
        // Settled before the wallet is released, so the record never names
        // a payment for this claim that another could make.
        if paid {
            // The token is spent in memory either way, and a restart reads
            // it as spent from what `paying` wrote.
            if let Err(e) = redeemer.paid(nonce, kind).await {
                eprintln!("faucet: could not record a spent token: {e:#}");
            }
        } else if let Err(e) = redeemer.unpaid(nonce).await {
            // The record names the payment until its next write. Only
            // another payment to this payee taking that id before then,
            // and a restart, would read as this claim's.
            eprintln!("faucet: could not record a claim not paid: {e:#}");
        }
        match result {
            Ok(_) => Some(Redeemed::Paid),
            Err(Error::Wallet(WalletError::PublicationPending)) => None,
            Err(Error::Balance(BalanceError::InsufficientBalance)) => Some(Redeemed::Empty),
            Err(e) => {
                eprintln!("faucet: a payout failed: {e}");
                Some(if paid {
                    Redeemed::Paid
                } else {
                    Redeemed::Failed
                })
            }
        }
    }

    /// Queue a welcome paying `request`, if the faucet holds enough for it
    /// and every welcome queued before it; how many are queued with it.
    /// Retries for an address already queued or paid are accepted without
    /// another payment. A paid address schedules re-delivery of its existing
    /// proofs, including delivered ones that may have expired at the courier.
    /// Sent history persists the payment decision across restarts.
    /// Never waits for the wallet: a payout under way does not delay it.
    /// Queued at level 0; [`Self::queue_welcome_receipt`] takes the level.
    pub fn queue_welcome(&self, request: &str) -> Result<usize, Unwelcome> {
        self.queue_welcome_status(request).map(|(queued, _)| queued)
    }

    /// Admission status describes sender state, never recipient receipt.
    pub fn queue_welcome_status(&self, request: &str) -> Result<(usize, WelcomeStatus), Unwelcome> {
        self.queue_welcome_receipt(request, 0)
            .map(|receipt| (receipt.queued, receipt.payment_status))
    }

    /// Read exact existing payouts without queueing a welcome, reserving
    /// funds, or starting proof recovery. Admission and this snapshot share
    /// the same lock, so no partial target set escapes during a payout.
    pub fn welcome_targets(&self, request: &str) -> Result<WelcomeTargets, Unwelcome> {
        let request = self
            .payable(request, self.welcome_amount)
            .ok_or(Unwelcome::Request)?;
        Ok(self.welcomes.lock().unwrap().targets(request.mailbox().0))
    }

    /// Snapshot recovery targets under the admission lock, without waiting
    /// for the wallet or disclosing any other recipient's payouts. `level`
    /// is the proof-of-work level the app's server asked for the welcome: a
    /// new one is paid after those asked a lower level, levels 1 to 3
    /// counting as one, and moves up one level each time a batch passes it
    /// over. One already queued keeps its place. The level does not decide
    /// admission: the budget and balance checks below reserve funds in the
    /// order welcomes come. If a claim later leaves less than the queue
    /// needs, the queue's order decides which are paid first.
    pub fn queue_welcome_receipt(
        &self,
        request: &str,
        level: u8,
    ) -> Result<WelcomeReceipt, Unwelcome> {
        let request = self
            .payable(request, self.welcome_amount)
            .ok_or(Unwelcome::Request)?;
        // Under the queue's lock, which a batch paid holds while it takes
        // its welcomes off the queue into `paid`.
        let mut welcomes = self.welcomes.lock().unwrap();
        if welcomes.paid.contains(&request.mailbox().0) {
            welcomes.request_recovery(request.mailbox().0)?;
            // Publish while holding the queue lock so concurrent admissions
            // cannot overwrite a newer generation with an older one.
            self.recovery_generation
                .store(welcomes.recovery_sequence, Ordering::Relaxed);
            // A payment whose first delivery is under way is still pending:
            // recovery only replays proofs already Delivered.
            let status = if welcomes.undelivered.contains(&request.mailbox().0) {
                WelcomeStatus::Pending
            } else {
                WelcomeStatus::Redelivering
            };
            let receipt = welcomes.receipt(request.mailbox().0, 0, status);
            drop(welcomes);
            self.delivery_due.notify_one();
            return Ok(receipt);
        }
        if welcomes.queued.contains(&request.mailbox().0) {
            return Ok(welcomes.receipt(
                request.mailbox().0,
                welcomes.queue.len(),
                WelcomeStatus::Pending,
            ));
        }
        if welcomes.queue.len() >= MAX_WELCOMES {
            return Err(Unwelcome::Full);
        }
        if !self.welcomes_fit(welcomes.queue.len() as u64 + 1) {
            return Err(Unwelcome::Empty);
        }
        let reserved = self
            .welcome_amount
            .0
            .saturating_mul(welcomes.queue.len() as u64 + 1);
        if self.balance.load(Ordering::Relaxed) < reserved {
            return Err(Unwelcome::Empty);
        }
        welcomes.enqueue(request, level);
        let queued = welcomes.queue.len();
        let receipt = WelcomeReceipt {
            queued,
            payment_status: WelcomeStatus::New,
            payment_coins: Some(Vec::new()),
        };
        drop(welcomes);
        self.welcomed.notify_one();
        Ok(receipt)
    }

    /// Pay a standalone welcome batch, up to [`WELCOME_BATCH`] on one sigil and no
    /// more than the faucet holds or today's share of `welcome_budget` has
    /// room for, unless the last payout is still landing or a claim waits to
    /// pay, or, with `welcome_sigils_per_day`, no standalone welcome sigil
    /// is to spare (`SigilBucket`). A claim can include eligible welcomes
    /// in its own batch, spending no sigil of that budget. Those paid
    /// leave the queue, as do those that made no coin (the payment failed
    /// before any coin was made), and all of them once the faucet cannot pay
    /// one (claims took what they had reserved).
    pub async fn pay_welcomes(&self) {
        self.pay_welcomes_by(|| self.clock.today()).await;
    }

    /// [`Self::pay_welcomes`], reading the day from `day`.
    async fn pay_welcomes_by(&self, day: impl Fn() -> u32) {
        // Today's window open first, outside the wallet's lock: its budget
        // is what welcomes pay from ([`Self::welcome_allowed`]).
        let today = day();
        self.live(today).await;
        let mut wallet = self.wallet.lock().await;
        // A wait for the wallet across midnight pays nothing against the
        // day before's allowance: the next tick opens the new day's window
        // and pays from it.
        if day() != today {
            return;
        }
        if wallet.ratchet_pending() {
            return;
        }
        let _ = self.pay_batch(&mut wallet, today, None).await;
    }

    /// The claim is always first: its write-ahead token record names the
    /// next transfer in wallet history. Only the spare slots and balance
    /// can pay welcomes, under their own daily budget.
    async fn pay_batch(
        &self,
        wallet: &mut WalletService<NetworkProver>,
        today: u32,
        claim: Option<Recipient>,
    ) -> Result<(), Error> {
        let room = self.welcome_room(today);
        let (mut recipients, before): (Vec<_>, _) = {
            let mut guard = self.welcomes.lock().unwrap();
            if claim.is_none() && !guard.claims.is_empty() {
                // The claim worker will include the waiting welcomes.
                return Ok(());
            }
            let available = u128::from(wallet.balance().0).saturating_sub(guard.claim_value);
            let affordable = usize::try_from(available / u128::from(self.welcome_amount.0))
                .unwrap_or(usize::MAX);
            let Welcomes {
                queue,
                queued,
                paid,
                ..
            } = &mut *guard;
            // A claim may have paid a payee since it was queued.
            queue.retain(|(_, _, to)| !paid.contains(&to.mailbox().0));
            queued.retain(|address| !paid.contains(address));
            if claim.is_none() && room > 0 && affordable == 0 && !queue.is_empty() {
                eprintln!(
                    "faucet: too few coins left; {} welcomes dropped",
                    queue.len()
                );
                queue.clear();
                queued.clear();
            }
            let slots = WELCOME_BATCH - usize::from(claim.is_some());
            let (batch, before) = guard.take_batch(slots.min(affordable).min(room));
            // A standalone batch publishes a sigil of its own, under the
            // sigil budget; one on a claim's sigil costs nothing more.
            if claim.is_none()
                && !batch.is_empty()
                && let Some(bucket) = &self.welcome_sigils
                && !bucket.lock().unwrap().take(RecoveryInstant::now())
            {
                return Ok(());
            }
            let recipients = batch
                .into_iter()
                .map(|to| Recipient {
                    to,
                    amount: Some(self.welcome_amount),
                    destination: None,
                    tell_sender: false,
                    intent: None,
                    attach_card: None,
                    expect: None,
                    require_unpaid: false,
                    listed: None,
                    note: None,
                })
                .collect();
            (recipients, before)
        };
        if recipients.is_empty() {
            return self.pay_claim_alone(wallet, claim).await;
        }
        let count = recipients.len();
        // By mailbox: a welcome of a lower rank queued while these are paid
        // goes ahead of them, so they are then no longer the queue's front.
        let payees: HashSet<_> = recipients.iter().map(|r| r.to.mailbox().0).collect();
        // Counted against the budget, and written out, before anything is
        // paid: a payout made and not counted would let a restart pay the
        // budget twice, so a count that cannot be written pays nothing.
        let batch = self.welcome_amount.0.saturating_mul(count as u64);
        let counted = self.welcome_spent.load(Ordering::Relaxed);
        if let Err(e) = self.save_welcomed(counted.saturating_add(batch)).await {
            eprintln!("faucet: could not record what welcomes pay; {count} welcomes wait: {e}");
            self.give_back_sigil(claim.is_none());
            return self.pay_claim_alone(wallet, claim).await;
        }
        self.welcome_spent
            .store(counted.saturating_add(batch), Ordering::Relaxed);
        // Only a batch counted passes the others over: one that could not
        // be written leaves the queue as it was.
        self.welcomes
            .lock()
            .unwrap()
            .age_passed_over(&payees, before);
        let made = wallet.history().len();
        if let Some(claim) = &claim {
            recipients.insert(0, claim.clone());
        }
        let result = wallet.pay_deferred(recipients).await;
        let coins_made = wallet.history().len() > made;
        {
            let mut welcomes = self.welcomes.lock().unwrap();
            if coins_made || claim.is_none() {
                welcomes
                    .queue
                    .retain(|(_, _, to)| !payees.contains(&to.mailbox().0));
                welcomes.queued.retain(|address| !payees.contains(address));
            }
            welcomes.record_paid(wallet, made);
            self.note_balance(wallet);
        }
        if !coins_made {
            // No coin was made: give the batch back, and the sigil it took.
            // If that cannot be written the count stays too high, which
            // only pays less.
            self.give_back_sigil(claim.is_none());
            self.welcome_spent.store(counted, Ordering::Relaxed);
            self.welcome_settled.store(counted, Ordering::Relaxed);
            if let Err(e) = self.save_welcomed(counted).await {
                eprintln!("faucet: could not record that {count} welcomes were not paid: {e}");
            }
        } else {
            self.welcome_settled
                .store(counted.saturating_add(batch), Ordering::Relaxed);
        }
        match &result {
            Ok(_) => println!("faucet: welcomed {count} on one sigil"),
            Err(e) if coins_made => eprintln!("faucet: publishing {count} welcomes: {e}"),
            Err(e) => eprintln!("faucet: {count} welcomes not paid: {e}"),
        }
        if !coins_made && claim.is_some() {
            // A bad welcome must not prevent a valid claim. No transfer
            // consumed the id reserved by the claim's write-ahead record.
            return self.pay_claim_alone(wallet, claim).await;
        }
        result.map(|_| ())
    }

    /// Give back the token a `standalone` welcome batch took from the sigil
    /// budget, when it made no coin; a claim's batch took none.
    fn give_back_sigil(&self, standalone: bool) {
        if standalone && let Some(bucket) = &self.welcome_sigils {
            bucket.lock().unwrap().give_back();
        }
    }

    async fn pay_claim_alone(
        &self,
        wallet: &mut WalletService<NetworkProver>,
        claim: Option<Recipient>,
    ) -> Result<(), Error> {
        if let Some(claim) = claim {
            let made = wallet.history().len();
            let result = wallet.pay_deferred(vec![claim]).await;
            self.welcomes.lock().unwrap().record_paid(wallet, made);
            result?;
        }
        Ok(())
    }

    /// Carry the payouts on: publish what was made and not accepted, ratchet
    /// on the sigil once it lands, and deliver every proof not yet taken.
    pub async fn settle(&self) {
        self.settle_account().await;
        self.deliver_pending().await;
    }

    async fn settle_account(&self) {
        let mut wallet = self.wallet.lock().await;
        let unpublished = wallet
            .history()
            .iter()
            .any(|t| t.direction == Direction::Sent && t.status == Status::Pending);
        if (unpublished || (wallet.ratchet_pending() && !wallet.holds_receipt()))
            && let Err(e) = wallet.publish().await
        {
            eprintln!("faucet: publishing payouts: {e}");
        }
        if wallet.ratchet_pending() {
            match wallet.ratchet().await {
                Ok(RatchetOutcome::Landed(batch)) => {
                    self.start_confirmed_delivery(&wallet, &batch.confirmed);
                    self.payout_landed.notify_waiters();
                }
                Ok(_) => {}
                Err(e) => eprintln!("faucet: ratcheting: {e}"),
            }
        }
        // Coins sent to the faucet's request.
        if !wallet.ratchet_pending()
            && let Err(e) = wallet.receive(Origin::Courier).await
        {
            eprintln!("faucet: receiving: {e}");
        }
        // Each step can save and still return an error (a pull that saves a
        // coin and then fails on a later entry), or save while a ratchet is
        // pending (a publish of a payout kept in memory): the balance is read
        // back once the cycle is over, whatever each step did.
        self.note_balance(&wallet);
    }

    /// Deliver through the faucet's own courier at `addr`, a loopback
    /// listener, and from then on start a worker for the confirmed payouts
    /// of every sigil a ratchet lands ([`Self::start_confirmed_delivery`]).
    pub async fn enable_local_delivery(self: &Arc<Self>, addr: SocketAddr) -> Result<(), Error> {
        self.wallet
            .lock()
            .await
            .set_local_delivery(&self.courier, addr)?;
        let _ = self.confirmed_worker.set(Arc::downgrade(self));
        Ok(())
    }

    /// With local delivery enabled, start first delivery of a newly landed
    /// sigil's payouts to the faucet's courier, called by whichever ratchet
    /// landed it with the wallet still held: while the confirmed witness is
    /// available and before another welcome batch acquires the wallet. The
    /// worker proves once for the batch off the lock, then posts the
    /// handoffs in groups of up to 16, recording each group's outcomes in
    /// one revision before posting the next. Once a group is recorded its
    /// payments are no longer reserved, so the ordinary retry pass takes any
    /// it failed to deliver; the worker keeps its slot until it exits. A busy
    /// worker may be waiting to record a group when the next ratchet lands.
    fn start_confirmed_delivery(
        &self,
        wallet: &WalletService<NetworkProver>,
        confirmed: &[Transfer],
    ) {
        let Some(faucet) = self.confirmed_worker.get().and_then(Weak::upgrade) else {
            return;
        };
        let mut active = self.fresh_deliveries.lock().unwrap();
        active.retain(|batch| batch.strong_count() > 0);
        if active.len() >= 2 {
            return;
        }
        let ids: Vec<_> = confirmed
            .iter()
            .filter(|t| {
                t.status == Status::Confirmed
                    && t.courier.as_deref() == Some(self.courier.as_str())
                    && wallet.delivery_due(t.id)
            })
            .map(|t| t.id)
            .take(WELCOME_BATCH)
            .collect();
        if ids.is_empty() {
            return;
        }
        let job = match wallet.confirmed_delivery_job(&ids) {
            Ok(job) => job,
            Err(e) => {
                eprintln!("faucet: preparing confirmed payouts: {e}");
                return;
            }
        };
        let ids = Arc::new(std::sync::Mutex::new(ids));
        active.push(Arc::downgrade(&ids));
        drop(active);
        tokio::spawn(async move {
            match tokio::task::spawn_blocking(job).await {
                Ok(Ok(mut batch)) => {
                    // A group whose save fails stays for the retry pass,
                    // ranked as failed; later groups are still posted.
                    while let Some(mut outcomes) = batch.post_next().await {
                        let mut wallet = faucet.wallet.lock().await;
                        match wallet.record_courier_outcomes(&mut outcomes).await {
                            Ok(rejected) => {
                                for (id, e) in rejected {
                                    eprintln!("faucet: recording payout {id}: {e}");
                                }
                            }
                            Err(e) => eprintln!("faucet: recording confirmed payouts: {e}"),
                        }
                        for (id, error) in outcomes.failures() {
                            eprintln!("faucet: delivering payout {id}: {error}");
                        }
                        let pending = undelivered(&wallet);
                        faucet.welcomes.lock().unwrap().undelivered = pending;
                        // The group's payments go back to the retry pass.
                        let posted: HashSet<_> = outcomes.ids().collect();
                        ids.lock().unwrap().retain(|id| !posted.contains(id));
                    }
                }
                Ok(Err(e)) => eprintln!("faucet: preparing confirmed payouts: {e}"),
                Err(e) => eprintln!("faucet: confirmed payout worker stopped: {e}"),
            }
            drop(ids);
        });
    }

    /// Keep for `/status` the balance `wallet` has committed to its keyfile
    /// ([`WalletService::committed_balance`]), not one only its memory holds,
    /// or the copy as it was while nothing is known committed: called at the
    /// end of every background cycle and after every payout, whatever they
    /// returned, with the wallet held.
    fn note_balance(&self, wallet: &WalletService<NetworkProver>) {
        if let Some(balance) = wallet.committed_balance() {
            self.balance.store(balance.0, Ordering::Relaxed);
        }
    }

    async fn deliver_pending(&self) {
        // Serialize upload workers, not wallet operations. Neither proof
        // preparation nor recording a result holds the wallet during HTTP.
        let mut normal = self.delivering.lock().await;
        let requested = {
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.expire_recovery();
            welcomes.redeliver.clone()
        };
        {
            let wallet = self.wallet.lock().await;
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.expire_recovery();
            // Freeze recovery membership once, retaining only transfer IDs.
            // Payments created later for the same address use normal delivery.
            let mut new_batches: HashMap<_, Vec<u64>> = requested
                .iter()
                .filter(|(address, generation)| {
                    welcomes.redeliver.get(*address) == Some(*generation)
                        && !welcomes.recovery_progress.contains_key(*address)
                })
                .map(|(address, _)| (*address, Vec::new()))
                .collect();
            for transfer in wallet
                .history()
                .iter()
                .filter(|t| t.direction == Direction::Sent)
            {
                // First deliveries remain ordinary work even if their
                // recipient has requested recovery. Only acknowledged payouts
                // need this explicit replay path.
                if transfer.status == Status::Delivered
                    && let Some(ids) =
                        sent_mailbox(transfer).and_then(|mailbox| new_batches.get_mut(&mailbox))
                {
                    ids.push(transfer.id);
                }
            }
            for (address, ids) in new_batches {
                welcomes
                    .recovery_progress
                    .insert(address, RecoveryProgress::new(DeliveryBatch::new(ids)));
            }
            drop(welcomes);
            let mut in_flight = HashSet::new();
            for ids in self
                .fresh_deliveries
                .lock()
                .unwrap()
                .iter()
                .filter_map(Weak::upgrade)
            {
                in_flight.extend(ids.lock().unwrap().iter().copied());
            }
            // Normal delivery's batch is kept across passes: brought up to
            // date with the payments still waiting, it keeps only handoffs
            // prepared and not yet uploaded, at most one group; the pass
            // checks each against the wallet when it reaches it.
            normal.carry_over(
                wallet
                    .history()
                    .iter()
                    .filter(|t| {
                        t.direction == Direction::Sent
                            && matches!(t.status, Status::Confirmed | Status::DeliveryFailed)
                    })
                    .filter(|t| {
                        t.confirmation == glass_wallet::Confirmation::Confirmed
                            && !in_flight.contains(&t.id)
                    })
                    .map(|t| t.id),
            );
        }
        let mut completed = HashSet::new();
        let mut scheduled: Vec<_> = requested.keys().copied().collect();
        {
            let welcomes = self.welcomes.lock().unwrap();
            // Old queued work precedes later requests and newly scheduled retries.
            scheduled.sort_by_key(|address| {
                (
                    welcomes.recovery_due.get(address).copied(),
                    requested[address],
                )
            });
        }
        let recovery_turn = RecoveryInstant::now();
        for address in &scheduled {
            if recovery_turn.elapsed() >= POLL {
                break;
            }
            // Earlier uploads may have used up this request's entire budget.
            // Recheck the live generation too: admission can expire and
            // replace requests while the worker is uploading other proofs.
            let started = {
                let mut welcomes = self.welcomes.lock().unwrap();
                welcomes.expire_recovery();
                if welcomes.redeliver.get(address) != requested.get(address) {
                    continue;
                }
                if welcomes.recovery_due[address] > RecoveryInstant::now() {
                    continue;
                }
                welcomes.recovery_started.get(address).copied()
            };
            let Some(mut progress) = self
                .welcomes
                .lock()
                .unwrap()
                .recovery_progress
                .remove(address)
            else {
                continue;
            };
            let upload_state = std::sync::Mutex::new((started, false));
            let failures = WalletService::<NetworkProver>::deliver_shared_observed(
                || self.wallet.lock(),
                &mut progress.batch,
                || {
                    upload_state
                        .lock()
                        .unwrap()
                        .0
                        .is_none_or(|start| start.elapsed() < WAIT)
                        && recovery_turn.elapsed() < POLL
                },
                || {
                    // Start the budget only when an HTTP upload actually starts,
                    // after proof preparation and all wallet-lock waits.
                    let mut welcomes = self.welcomes.lock().unwrap();
                    let first = *welcomes
                        .recovery_started
                        .entry(*address)
                        .or_insert_with(RecoveryInstant::now);
                    *upload_state.lock().unwrap() = (Some(first), true);
                },
            )
            .await;
            let preparation_failed = !upload_state.lock().unwrap().1 && !failures.is_empty();
            for (id, e) in failures {
                eprintln!("faucet: recovering payout {id}: {e}");
            }
            let (started, uploaded) = *upload_state.lock().unwrap();
            // Twelve attempts or two minutes, whichever comes first. A later
            // explicit request can start a new recovery without another coin.
            let mut welcomes = self.welcomes.lock().unwrap();
            // Coalesced requests share progress; a request admitted after
            // expiry has its own budget and must not inherit this old batch.
            if welcomes.redeliver.get(address) != requested.get(address) {
                continue;
            }
            progress.upload_rounds += u8::from(uploaded);
            if uploaded {
                progress.preparation_failures = 0;
                progress.preparation_failed_at = None;
            } else if preparation_failed {
                progress.preparation_failures += 1;
                progress
                    .preparation_failed_at
                    .get_or_insert_with(RecoveryInstant::now);
            }
            if progress.batch.is_empty()
                || progress.upload_rounds >= 12
                || progress.preparation_expired()
                || started.is_some_and(|start| start.elapsed() >= WAIT)
            {
                completed.insert(*address);
            } else {
                welcomes
                    .recovery_due
                    .insert(*address, RecoveryInstant::now() + POLL);
                welcomes.recovery_progress.insert(*address, progress);
            }
        }
        {
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.finish_recovery(&requested, &completed);
            welcomes.expire_recovery();
        }
        // Decide once, when this turn first reaches its time budget. A long
        // uncontended batch must not rescan the recovery maps under the
        // welcome-queue lock before every remaining upload. A cheap generation
        // check lets newly admitted work end the turn without another scan.
        // Existing retry deadlines are due by this first scan: retry backoff
        // and the normal-turn budget both use POLL. In-flight uploads still
        // finish before yielding.
        let normal_turn = RecoveryInstant::now();
        let recovery_generation = self.recovery_generation.load(Ordering::Relaxed);
        let yield_to_recovery = std::sync::OnceLock::new();
        for (id, e) in WalletService::<NetworkProver>::deliver_grouped_while(
            || self.wallet.lock(),
            &mut *normal,
            || {
                normal_turn.elapsed() < POLL
                    || (!*yield_to_recovery
                        .get_or_init(|| self.welcomes.lock().unwrap().has_ready_recovery())
                        && self.recovery_generation.load(Ordering::Relaxed) == recovery_generation)
            },
        )
        .await
        {
            eprintln!("faucet: delivering payout {id}: {e}");
        }
        let wallet = self.wallet.lock().await;
        let undelivered = undelivered(&wallet);
        self.welcomes.lock().unwrap().undelivered = undelivered;
    }
}

/// How much of a failed response's body [`error_excerpt`] reads.
const ERROR_BODY_READ: usize = 4096;
/// How many characters of it [`excerpt`] keeps.
const ERROR_EXCERPT: usize = 300;

/// The start of a failed `response`'s body, for one log line: at most
/// about [`ERROR_BODY_READ`] bytes are read, however long the body is.
async fn error_excerpt(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < ERROR_BODY_READ {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    body.truncate(ERROR_BODY_READ);
    excerpt(&body)
}

/// `body` as text fit for one log line: control characters (newlines
/// among them) and runs of whitespace become one space, so it can neither
/// break the line nor forge another, and at most [`ERROR_EXCERPT`]
/// characters are kept, `…` marking a cut.
fn excerpt(body: &[u8]) -> String {
    let text: String = String::from_utf8_lossy(body)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.is_empty() {
        return "no body".into();
    }
    match words.char_indices().nth(ERROR_EXCERPT) {
        Some((cut, _)) => format!("{}…", &words[..cut]),
        None => words,
    }
}

/// The counts of contributions `min_prior_contributions` and
/// `min_recent_contributions` add up, in each of GitHub's
/// `contributionsCollection`s: repositories created, issues opened, pull
/// requests opened and pull request reviews given. Not
/// `totalCommitContributions`: GitHub dates a commit by its author date,
/// which can be set to any day, so commits pushed today could pass as old.
const CONTRIBUTIONS: [&str; 4] = [
    "totalRepositoryContributions",
    "totalIssueContributions",
    "totalPullRequestContributions",
    "totalPullRequestReviewContributions",
];

/// The most days one of GitHub's `contributionsCollection`s is asked to
/// span: GitHub refuses a span longer than a year. Also the days before the
/// cutoff that `min_recent_contributions` counts ([`recent_span`]).
const CONTRIBUTION_SPAN_DAYS: u32 = 365;

/// The spans contributions are counted over for an account made on the day
/// `created`, before the day `cutoff`: from the start of `created` to the
/// end of the day before `cutoff`, each of at most
/// [`CONTRIBUTION_SPAN_DAYS`] days (`from` 00:00:00Z on its first day, `to`
/// 23:59:59Z on its last), in order. None when `created` is not before
/// `cutoff`.
fn contribution_spans(created: u32, cutoff: u32) -> Vec<(String, String)> {
    (created..cutoff)
        .step_by(CONTRIBUTION_SPAN_DAYS as usize)
        .map(|start| {
            let end = (start + CONTRIBUTION_SPAN_DAYS - 1).min(cutoff - 1);
            span_of_days(start, end)
        })
        .collect()
}

/// The span `min_recent_contributions` counts over for an account made on
/// the day `created`, before the day `cutoff`: the
/// [`CONTRIBUTION_SPAN_DAYS`] days that end the day before `cutoff`, or from
/// `created` when that is later.
fn recent_span(created: u32, cutoff: u32) -> (String, String) {
    let start = created.max(cutoff.saturating_sub(CONTRIBUTION_SPAN_DAYS));
    span_of_days(start, cutoff - 1)
}

/// The `from` and `to` of a `contributionsCollection` over the days `first`
/// to `last`, both included.
fn span_of_days(first: u32, last: u32) -> (String, String) {
    (
        format!("{}T00:00:00Z", date_of_day(first)),
        format!("{}T23:59:59Z", date_of_day(last)),
    )
}

/// The GraphQL query that counts the signed-in user's [`CONTRIBUTIONS`]
/// over `spans`, one aliased collection (`c0`, `c1`, …) for each, and over
/// `recent` (aliased `recent`), in one request.
fn contributions_query(spans: &[(String, String)], recent: &(String, String)) -> String {
    let fields = CONTRIBUTIONS.join(" ");
    let collection = |alias: &str, (from, to): &(String, String)| {
        format!("{alias}: contributionsCollection(from: \"{from}\", to: \"{to}\") {{ {fields} }}")
    };
    let mut collections: Vec<String> = spans
        .iter()
        .enumerate()
        .map(|(i, span)| collection(&format!("c{i}"), span))
        .collect();
    collections.push(collection("recent", recent));
    format!("query {{ viewer {{ {} }} }}", collections.join(" "))
}

/// The provider `section` configures, if its client id is set. A
/// `min_prior_contributions` or `min_recent_contributions` needs
/// `has_cutoff`, `[faucet] created_before`, before which the contributions
/// are counted.
fn provider(
    defaults: &Defaults,
    section: &ProviderSection,
    url: &str,
    has_cutoff: bool,
) -> anyhow::Result<Option<Provider>> {
    let name = defaults.name;
    let minimum = |key: &str, at: Option<&'static str>, least: Option<u64>| match (at, least) {
        (_, None) => Ok(None),
        (Some(at), Some(least)) => Ok(Some(Minimum { at, least })),
        (None, Some(_)) => Err(anyhow::anyhow!(
            "[faucet.{name}] {key} is not supported: the faucet does not read that count from \
             {name}'s user info"
        )),
    };
    let min_followers = minimum("min_followers", defaults.followers, section.min_followers)?;
    let min_posts = minimum("min_posts", defaults.posts, section.min_posts)?;
    for (key, least) in [
        ("min_prior_contributions", section.min_prior_contributions),
        ("min_recent_contributions", section.min_recent_contributions),
    ] {
        if least.is_none() {
            continue;
        }
        if defaults.graphql_url.is_none() {
            anyhow::bail!(
                "[faucet.{name}] {key} is not supported: the faucet does not count {name}'s \
                 contributions"
            );
        }
        if !has_cutoff {
            anyhow::bail!(
                "[faucet.{name}] {key} needs [faucet] created_before: it counts contributions \
                 dated before that day"
            );
        }
    }
    let (prior, recent) = (
        section.min_prior_contributions,
        section.min_recent_contributions,
    );
    let min_contributions = defaults
        .graphql_url
        .filter(|_| prior.is_some() || recent.is_some())
        .map(|default| ContributionMinimums {
            url: section.graphql_url.clone().unwrap_or(default.into()),
            prior,
            recent,
        });
    let Some(id) = section.client_id.clone() else {
        return Ok(None);
    };
    let env = format!("GLASS_FAUCET_{}_SECRET", name.to_uppercase());
    let secret = section
        .client_secret
        .clone()
        .or_else(|| std::env::var(&env).ok())
        .with_context(|| format!("[faucet.{name}] client_secret, or {env}, is required"))?;
    let endpoint = |set: &Option<String>, default: &str| set.clone().unwrap_or(default.into());
    let client = BasicClient::new(ClientId::new(id))
        .set_client_secret(ClientSecret::new(secret))
        .set_auth_uri(AuthUrl::new(endpoint(
            &section.auth_url,
            defaults.auth_url,
        ))?)
        .set_token_uri(TokenUrl::new(endpoint(
            &section.token_url,
            defaults.token_url,
        ))?)
        .set_redirect_uri(RedirectUrl::new(format!("{url}/callback/{name}"))?)
        .set_auth_type(defaults.auth_type.clone());
    Ok(Some(Provider {
        name,
        client,
        userinfo_url: endpoint(&section.userinfo_url, defaults.userinfo_url),
        scopes: defaults.scopes,
        authorize_params: defaults.authorize_params,
        user_id: defaults.user_id,
        created: defaults.created,
        handle: defaults.handle,
        display_name: defaults.display_name,
        followers: defaults.followers,
        posts: defaults.posts,
        seen: defaults.seen,
        gate: defaults.gate,
        min_followers,
        min_posts,
        min_contributions,
    }))
}

/// What welcomes may have paid by the end of `today`, of `budget`: all of it
/// with no campaign or once one that does not repeat is over, and during
/// the campaign an even share for each day so far. A repeating campaign
/// releases the whole budget anew in each window, with no carry-over: up
/// to `welcomed`, what welcomes had paid in all when the window under way
/// opened (the count of what they paid is never reset), and the window's
/// own share. What one day leaves is there the next within a window, and
/// what a window leaves is not there in the next; nor does a change of
/// `campaign_days` touch what earlier windows had.
fn welcome_allowed(
    budget: Option<u64>,
    schedule: Option<Schedule>,
    today: u32,
    welcomed: u64,
) -> Option<u64> {
    let budget = budget?;
    let Some(schedule) = schedule else {
        return Some(budget);
    };
    let share = |window: Campaign| {
        let so_far = u128::from(today - window.start + 1);
        u128::from(budget) * so_far / u128::from(window.days)
    };
    let allowed = match schedule.window(today) {
        _ if today < schedule.first.start => 0,
        Some(window) if schedule.repeat => u128::from(welcomed) + share(window),
        Some(window) => share(window),
        None => u128::from(budget),
    };
    Some(u64::try_from(allowed).unwrap_or(u64::MAX))
}

/// Delete the token secret and the records of issued and spent tokens.
/// Whether every one is gone.
fn remove_token_files(files: &[PathBuf]) -> bool {
    let mut gone = true;
    for file in files {
        match std::fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("faucet: could not delete {}: {e}", file.display());
                gone = false;
            }
        }
    }
    gone
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

async fn status(State(faucet): State<Arc<Faucet>>) -> Json<StatusBody> {
    // Before the welcome queue's lock, which is never held across an await.
    let (today, live) = faucet.live_now().await;
    let token_keys = match &live {
        Some(live) => live.keys.clone(),
        None => Vec::new(),
    };
    // Read once, so `places` and `enrolled` agree.
    let enrolled = match &live {
        Some(live) => Some(live.issuer.enrolled().await as u64),
        None => None,
    };
    let places = match (&live, enrolled) {
        (Some(live), Some(enrolled))
            if live.window.runs(today) && faucet.enrolment != Enrolment::default() =>
        {
            Some(
                faucet
                    .enrolment
                    .allowed(&live.window, today)
                    .saturating_sub(enrolled as u32),
            )
        }
        _ => None,
    };
    let repeat = faucet.schedule.is_some_and(|schedule| schedule.repeat);
    let welcomes = faucet.welcomes.lock().unwrap();
    let reserved = faucet
        .welcome_amount
        .0
        .saturating_mul(welcomes.queue.len() as u64 + 1);
    Json(StatusBody {
        issuer: faucet.issuer_name.clone(),
        today,
        campaign: live.map(|live| CampaignStatus {
            start: live.window.start,
            days: live.window.days,
            repeat,
        }),
        first_amount: faucet.first_amount.0,
        daily_claims: faucet.daily_claims,
        token_keys,
        places,
        created_before: faucet.cutoff.as_ref().map(|(_, date)| date.clone()),
        welcome_available: faucet.welcome_addr.is_some()
            && welcomes.queue.len() < MAX_WELCOMES
            && faucet.welcomes_fit(welcomes.queue.len() as u64 + 1)
            && faucet.balance.load(Ordering::Relaxed) >= reserved,
        amount: faucet.amount.0,
        balance: faucet.balance.load(Ordering::Relaxed),
        providers: faucet.campaign_providers.clone(),
        welcome_amount: faucet.welcome_addr.map(|_| faucet.welcome_amount.0),
        welcomed: faucet.welcome_settled.load(Ordering::Relaxed),
        enrolled,
        request: faucet.request.clone(),
        sign_ins: faucet.sign_ins.status(),
        withdrawals: faucet.withdrawals.as_ref().map(|w| w.status()),
    })
}

/// The answer to a login another site started. A user already signed in at
/// the provider may pass its login at once, so a link on another site would
/// spend their enrolment on its own requests. A browser too old to send the
/// header is let through.
fn refuse_other_site(headers: &HeaderMap) -> Option<Response> {
    headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin" && site != "same-site")
        .then(|| {
            (
                StatusCode::FORBIDDEN,
                "a login starts from the wallet or faucet page",
            )
                .into_response()
        })
}

/// Start a login with `provider` for the wallet's token requests.
async fn login(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    peer: Peer,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    if let Some(refused) = refuse_other_site(&headers) {
        return refused;
    }
    let Some(provider) = faucet.campaign_provider(&provider) else {
        return (StatusCode::NOT_FOUND, "no such login").into_response();
    };
    let now = faucet.clock.at(now());
    let Some(campaign) = faucet.running(tokens::day_of(now)) else {
        return faucet.back(Outcome::Closed).into_response();
    };
    let Some(requests) = Faucet::sign_in(&query.tokens, query.first, now, &campaign) else {
        return faucet.back(Outcome::Request).into_response();
    };
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = provider.authorize_url(challenge, "");
    let started = Instant::now();
    let login = Login {
        provider: provider.name,
        kind: LoginKind::Faucet {
            requests,
            first: query.first,
            names: query.names.as_deref() == Some("1"),
            start: SignInStart::new(client_address(peer, &headers), &headers, started),
        },
        verifier,
        expires: started + LOGIN_TTL,
    };
    let state = state.secret().clone();
    let cookie = faucet.cookie(&state, LOGIN_TTL.as_secs());
    faucet
        .logins
        .lock()
        .unwrap()
        .insert(state, login, Instant::now());
    ([(header::SET_COOKIE, cookie)], Redirect::to(url.as_str())).into_response()
}

/// Start a names sign-in with `provider` (X). It names no key: the
/// callback only verifies the account and hands back a one-time code, which
/// a wallet then registers in a call signed by its name key, so a link
/// another site or a message starts binds nothing. The login's state is set
/// as a cookie, as for a campaign sign-in, so its callback finishes only in
/// the browser that started it.
async fn names_login(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    Query(query): Query<NamesLoginQuery>,
) -> Response {
    if faucet.names().is_none() {
        return (StatusCode::NOT_FOUND, "no names service").into_response();
    }
    let Some(provider) = faucet.provider(&provider).filter(|p| p.name == "x") else {
        return (StatusCode::NOT_FOUND, "no such login").into_response();
    };
    let cli = query.cli.as_deref() == Some("1");
    let prefix = if cli { NAMES_CLI_STATE } else { NAMES_STATE };
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = provider.authorize_url(challenge, prefix);
    let login = Login {
        provider: provider.name,
        kind: LoginKind::Names { cli },
        verifier,
        expires: Instant::now() + LOGIN_TTL,
    };
    let state = state.secret().clone();
    let cookie = faucet.cookie(&state, LOGIN_TTL.as_secs());
    faucet
        .logins
        .lock()
        .unwrap()
        .insert(state, login, Instant::now());
    ([(header::SET_COOKIE, cookie)], Redirect::to(url.as_str())).into_response()
}

/// Queue a welcome for the wallet app's server.
async fn welcome(State(faucet): State<Arc<Faucet>>, Json(body): Json<WelcomeBody>) -> Response {
    // Today's window open first: with a repeating schedule welcomes are
    // admitted only against an open window's budget.
    faucet.live(faucet.clock.today()).await;
    let (status, error) = match faucet.queue_welcome_receipt(&body.request, body.level) {
        Ok(receipt) => {
            return (StatusCode::ACCEPTED, Json(receipt)).into_response();
        }
        Err(Unwelcome::RecoveryFull) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "full", "recovery": true })),
            )
                .into_response();
        }
        Err(Unwelcome::Request) => (StatusCode::BAD_REQUEST, "request"),
        Err(Unwelcome::Empty) => (StatusCode::SERVICE_UNAVAILABLE, "empty"),
        Err(Unwelcome::Full) => (StatusCode::SERVICE_UNAVAILABLE, "full"),
    };
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

/// Inspect the sender's known targets without any admission or delivery side
/// effect. Keep requests out of query strings and responses out of caches.
async fn welcome_status(
    State(faucet): State<Arc<Faucet>>,
    Json(body): Json<WelcomeBody>,
) -> Response {
    let response = match faucet.welcome_targets(&body.request) {
        Ok(targets) => (StatusCode::OK, Json(targets)).into_response(),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "request" })),
        )
            .into_response(),
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

async fn callback(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    peer: Peer,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let addr = client_address(peer, &headers);
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='));
    // In a task of its own, so a browser that leaves does not cancel the
    // login halfway through its record.
    let cookie = cookie.map(str::to_owned);
    let started = Started::of(query.state.as_deref());
    let finishing = faucet.clone();
    let back = tokio::spawn(async move {
        finishing
            .finish(&provider, cookie.as_deref(), query, addr)
            .await
    })
    .await
    .unwrap_or_else(|_| faucet.back_unknown(started, NamesOutcome::Failed, Outcome::Failed));
    let clear = faucet.cookie("", 0);
    match back {
        Back::To(back) => ([(header::SET_COOKIE, clear)], Redirect::to(&back)).into_response(),
        // Kept out of caches, sent as no referrer, framed by no other page,
        // and read as nothing but the HTML it is.
        Back::Page(page) => (
            [
                (header::SET_COOKIE, clear),
                (header::CACHE_CONTROL, "no-store".to_owned()),
                (header::REFERRER_POLICY, "no-referrer".to_owned()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
                (
                    header::CONTENT_SECURITY_POLICY,
                    crate::names::CLI_PAGE_POLICY.to_owned(),
                ),
            ],
            axum::response::Html(page),
        )
            .into_response(),
    }
}

/// Answer token requests on record: `{ start, tokens }`, the day of the
/// sign-in and the responses in hex. `404` for requests no sign-in put on
/// record, or once the campaign is over. The responses are of use only to
/// the wallet whose seed blinded the requests.
async fn issue(State(faucet): State<Arc<Faucet>>, Json(body): Json<TokensBody>) -> Response {
    let signed = match (hex::decode(&body.tokens), faucet.live_now().await.1) {
        (Ok(requests), Some(live)) => {
            live.issuer
                .sign(&live.secret, &requests, &live.window)
                .await
        }
        _ => None,
    };
    match signed {
        Some((start, responses)) => {
            Json(serde_json::json!({ "start": start, "tokens": hex::encode(responses) }))
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "unknown" })),
        )
            .into_response(),
    }
}

/// Spend today's token on a claim: `{ outcome }`.
async fn redeem(State(faucet): State<Arc<Faucet>>, Json(body): Json<RedeemBody>) -> Response {
    // In a task of its own, so a client that leaves while the claim waits
    // for a payout does not cancel it halfway, leaving the token held as
    // being paid until a restart.
    let redeeming = faucet.clone();
    let outcome = tokio::spawn(async move { redeeming.redeem(&body.token, &body.request).await })
        .await
        .unwrap_or(Redeemed::Failed);
    (
        outcome.status(),
        Json(serde_json::json!({ "outcome": outcome.code() })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::date::date_of_day as date;
    use glass_wallet::transport::ReqwestTransport;

    #[test]
    fn local_delivery_requires_matching_public_urls_and_an_enabled_loopback_listener() {
        let mut file = Config::default();
        assert_eq!(local_delivery(&file).unwrap(), None);
        file.faucet.local_delivery = Some(true);
        assert!(local_delivery(&file).is_err());
        file.courier.enable = Some(true);
        file.courier.url = Some("https://wallet.example/courier".into());
        file.faucet.courier = file.courier.url.clone();
        for bad in [
            "0.0.0.0:9510",
            "192.0.2.1:9510",
            "localhost:9510",
            "[::1]:0",
        ] {
            file.courier.addr = Some(bad.into());
            assert!(local_delivery(&file).is_err());
        }
        for addr in ["[::1]:9510", "127.0.0.1:9510", "127.0.0.3:9510"] {
            file.courier.addr = Some(addr.into());
            assert_eq!(local_delivery(&file).unwrap(), Some(addr.parse().unwrap()));
        }
        file.courier.enable = Some(false);
        assert!(local_delivery(&file).is_err());
        file.courier.enable = Some(true);
        file.faucet.courier = Some("https://wallet.example/other".into());
        assert!(local_delivery(&file).is_err());
    }

    #[test]
    fn a_failed_user_info_body_is_logged_as_one_short_line() {
        assert_eq!(
            excerpt(br#"{"title":"Forbidden","detail":"suspended"}"#),
            r#"{"title":"Forbidden","detail":"suspended"}"#
        );
        // Newlines, other control characters and runs of whitespace become
        // one space: no second line, real or forged.
        assert_eq!(
            excerpt(b"denied\r\nfaucet: x login ok\x1b[0m\t\x00 end\x7f"),
            "denied faucet: x login ok [0m end"
        );
        assert_eq!(excerpt("a\u{85}b\u{2028}c".as_bytes()), "a b c");
        assert_eq!(excerpt(b""), "no body");
        assert_eq!(excerpt(b" \n\t "), "no body");
        assert_eq!(excerpt(b"\xff\xfeok"), "\u{fffd}\u{fffd}ok");
        // At most ERROR_EXCERPT characters, cut on a character boundary.
        let long = "é".repeat(ERROR_EXCERPT + 50);
        let cut = excerpt(long.as_bytes());
        assert_eq!(cut, format!("{}…", "é".repeat(ERROR_EXCERPT)));
        assert_eq!(
            excerpt("é".repeat(ERROR_EXCERPT).as_bytes()),
            "é".repeat(ERROR_EXCERPT)
        );
    }

    #[test]
    fn activity_minimums_are_read_for_x_and_refused_for_github() {
        let section = ProviderSection {
            client_id: Some("id".into()),
            client_secret: Some("shh".into()),
            min_followers: Some(10),
            min_posts: Some(5),
            ..Default::default()
        };
        let defaults = |name: &str| PROVIDERS.iter().find(|d| d.name == name).unwrap();
        let x = provider(defaults("x"), &section, "https://faucet.test", false)
            .unwrap()
            .unwrap();
        assert!(
            x.userinfo_url
                .ends_with("user.fields=created_at,public_metrics,description,profile_image_url")
        );
        let (followers, posts) = (x.min_followers.unwrap(), x.min_posts.unwrap());
        assert_eq!(
            (followers.at, followers.least, posts.at, posts.least),
            (
                "/data/public_metrics/followers_count",
                10,
                "/data/public_metrics/tweet_count",
                5
            )
        );
        // Unset, nothing is required.
        let plain = ProviderSection {
            min_followers: None,
            min_posts: None,
            ..section
        };
        let x = provider(defaults("x"), &plain, "https://faucet.test", false)
            .unwrap()
            .unwrap();
        assert!(x.min_followers.is_none() && x.min_posts.is_none());
        // GitHub's counts are only recorded, not gated on: a minimum for it is a configuration
        // error, also without a client id.
        for (followers, posts) in [(Some(1), None), (None, Some(1))] {
            let github = ProviderSection {
                client_id: None,
                min_followers: followers,
                min_posts: posts,
                ..Default::default()
            };
            let error = provider(defaults("github"), &github, "https://faucet.test", false)
                .err()
                .unwrap()
                .to_string();
            assert!(error.starts_with("[faucet.github] min_"), "{error}");
        }
    }

    #[test]
    fn contributions_are_read_for_github_with_a_cutoff_and_refused_otherwise() {
        let section = |prior, recent| ProviderSection {
            client_id: Some("id".into()),
            client_secret: Some("shh".into()),
            min_prior_contributions: prior,
            min_recent_contributions: recent,
            ..Default::default()
        };
        let defaults = |name: &str| PROVIDERS.iter().find(|d| d.name == name).unwrap();
        let github = |section: &ProviderSection, has_cutoff| {
            provider(
                defaults("github"),
                section,
                "https://faucet.test",
                has_cutoff,
            )
            .unwrap()
            .unwrap()
        };
        // Either minimum, or both, has the contributions counted.
        for (prior, recent) in [(Some(1), None), (None, Some(2)), (Some(10), Some(1))] {
            assert_eq!(
                github(&section(prior, recent), true).min_contributions,
                Some(ContributionMinimums {
                    url: "https://api.github.com/graphql".into(),
                    prior,
                    recent,
                })
            );
        }
        // The endpoint can be overridden, as the user info's can.
        let mocked = ProviderSection {
            graphql_url: Some("http://127.0.0.1:1/graphql".into()),
            ..section(Some(3), None)
        };
        assert_eq!(
            github(&mocked, true).min_contributions.unwrap().url,
            "http://127.0.0.1:1/graphql"
        );
        // Unset, nothing is required, with or without a cutoff.
        for has_cutoff in [false, true] {
            assert!(
                github(&section(None, None), has_cutoff)
                    .min_contributions
                    .is_none()
            );
        }
        // Without `created_before` there is no date to count before; X's
        // contributions are not counted. Both are configuration errors,
        // also without a client id.
        for (key, prior, recent) in [
            ("min_prior_contributions", Some(1), None),
            ("min_recent_contributions", None, Some(1)),
        ] {
            for (name, has_cutoff, error) in [
                ("github", false, "needs [faucet] created_before"),
                ("x", true, "is not supported"),
                ("x", false, "is not supported"),
            ] {
                let unconfigured = ProviderSection {
                    client_id: None,
                    ..section(prior, recent)
                };
                let refused = provider(
                    defaults(name),
                    &unconfigured,
                    "https://faucet.test",
                    has_cutoff,
                )
                .err()
                .unwrap()
                .to_string();
                assert!(
                    refused.starts_with(&format!("[faucet.{name}] {key} {error}")),
                    "{refused}"
                );
            }
        }
    }

    #[test]
    fn contributions_must_meet_each_minimum_that_is_set() {
        let active = |least: (Option<u64>, Option<u64>), count: Option<(u64, u64)>| {
            let section = ProviderSection {
                client_id: Some("id".into()),
                client_secret: Some("shh".into()),
                min_prior_contributions: least.0,
                min_recent_contributions: least.1,
                ..Default::default()
            };
            let defaults = PROVIDERS.iter().find(|d| d.name == "github").unwrap();
            provider(defaults, &section, "https://faucet.test", true)
                .unwrap()
                .unwrap()
                .prior_active(count.map(|(prior, recent)| Contributed { prior, recent }))
        };
        let both = (Some(10), Some(1));
        assert!(active(both, Some((10, 1))));
        assert!(!active(both, Some((500, 0))));
        assert!(!active(both, Some((9, 9))));
        // Only the minimum that is set gates.
        assert!(active((Some(10), None), Some((10, 0))));
        assert!(!active((Some(10), None), Some((9, 9))));
        assert!(active((None, Some(1)), Some((1, 1))));
        assert!(!active((None, Some(1)), Some((500, 0))));
        // Not counted, as for an account enrolled already.
        assert!(active(both, None));
    }

    #[test]
    fn gate_numbers_fall_in_the_bucket_of_their_range() {
        let label = |scale: &Scale, value: u64| scale.buckets[scale.bucket(value)].1;
        for (value, expected) in [
            (0, "0"),
            (1, "1"),
            (2, "2-4"),
            (4, "2-4"),
            (5, "5-9"),
            (9, "5-9"),
            (10, "10-19"),
            (19, "10-19"),
            (20, "20-29"),
            (29, "20-29"),
            (30, "30-49"),
            (49, "30-49"),
            (50, "50-99"),
            (99, "50-99"),
            (100, "100+"),
            (u64::MAX, "100+"),
        ] {
            assert_eq!(label(&PRIOR_CONTRIBUTIONS, value), expected, "{value}");
        }
        for (value, expected) in [
            (0, "0"),
            (1, "1"),
            (2, "2-4"),
            (4, "2-4"),
            (5, "5-9"),
            (9, "5-9"),
            (10, "10-19"),
            (19, "10-19"),
            (20, "20-49"),
            (49, "20-49"),
            (50, "50+"),
            (u64::MAX, "50+"),
        ] {
            assert_eq!(label(&RECENT_CONTRIBUTIONS, value), expected, "{value}");
        }
        for (value, expected) in [
            (0, "0-9"),
            (9, "0-9"),
            (10, "10-19"),
            (19, "10-19"),
            (20, "20-49"),
            (49, "20-49"),
            (50, "50-99"),
            (99, "50-99"),
            (100, "100-199"),
            (199, "100-199"),
            (200, "200-499"),
            (499, "200-499"),
            (500, "500+"),
            (u64::MAX, "500+"),
        ] {
            assert_eq!(label(&FOLLOWERS, value), expected, "{value}");
        }
        for (value, expected) in [
            (0, "0-4"),
            (4, "0-4"),
            (5, "5-9"),
            (9, "5-9"),
            (10, "10-19"),
            (19, "10-19"),
            (20, "20-49"),
            (49, "20-49"),
            (50, "50-99"),
            (99, "50-99"),
            (100, "100+"),
            (u64::MAX, "100+"),
        ] {
            assert_eq!(label(&POSTS, value), expected, "{value}");
        }
        // Every scale starts at 0 and rises.
        for scale in [
            &PRIOR_CONTRIBUTIONS,
            &RECENT_CONTRIBUTIONS,
            &FOLLOWERS,
            &POSTS,
        ] {
            assert_eq!(scale.buckets[0].0, 0);
            assert!(scale.buckets.windows(2).all(|pair| pair[0].0 < pair[1].0));
        }
    }

    /// The provider `name` with its own defaults and no minimums.
    fn plain_provider(name: &str) -> Provider {
        let section = ProviderSection {
            client_id: Some("id".into()),
            client_secret: Some("shh".into()),
            ..Default::default()
        };
        let defaults = PROVIDERS.iter().find(|d| d.name == name).unwrap();
        provider(defaults, &section, "https://faucet.test", false)
            .unwrap()
            .unwrap()
    }

    /// The record's line of a sign-in at `provider` as the account `info`
    /// describes.
    fn record_line(
        provider: &Provider,
        info: &serde_json::Value,
        prior: Option<Contributed>,
        (gate, new): (Gate, Option<bool>),
        origin: SignInOrigin,
    ) -> String {
        let account = provider.read_account(info).unwrap();
        SignInRecord {
            provider: provider.name,
            id: account.id.clone(),
            gate,
            new,
            created: account.created,
            numbers: provider.gate_numbers(&account, prior),
            seen: account.seen,
            origin,
        }
        .line()
    }

    const NOWHERE: SignInOrigin = SignInOrigin {
        addr: None,
        start_addr: None,
        agent: None,
        lang: None,
        secs: 0,
    };

    /// The sign-in record: provider, gate outcome, whether it enrolled, the
    /// creation day, the gate's numbers, what else the user info counted,
    /// where the sign-in came from and the account's numeric id, but not
    /// its handle or display name.
    #[test]
    fn the_sign_in_record_is_one_line_naming_the_account_by_id_alone() {
        let github = serde_json::json!({
            "id": 987_654_321, "login": "some-handle", "name": "Some Name",
            "created_at": "2023-10-14T09:08:07Z", "updated_at": "2026-12-20T01:02:03Z",
            "followers": 0, "following": 1, "public_repos": 4, "public_gists": 2,
            "company": null, "blog": "", "location": " Somewhere ", "email": null,
            "bio": "Some bio\nfaucet: forged", "twitter_username": "  ",
        });
        let prior = Some(Contributed {
            prior: 21,
            recent: 3,
        });
        let origin = SignInOrigin {
            addr: Some("203.0.113.7".parse().unwrap()),
            start_addr: Some("198.51.100.9".parse().unwrap()),
            agent: Some([0x5f, 0x1c, 0x2a, 0x9e]),
            lang: Some([0x0b, 0x7d, 0x11, 0xc3]),
            secs: 9,
        };
        let line = record_line(
            &plain_provider("github"),
            &github,
            prior,
            (Gate::Passed, Some(true)),
            origin,
        );
        assert_eq!(
            line,
            "sign-in record provider=github outcome=verified new=true created=2023-10-14 \
             prior_contributions=21 recent_contributions=3 updated=2026-12-20 followers=0 \
             following=1 repos=4 gists=2 profile=nlb addr=203.0.113.7 net=203.0.113.0/24 \
             start_net=198.51.100.0/24 agent=5f1c2a9e lang=0b7d11c3 secs=9 id=987654321"
        );
        for named in ["some-handle", "Some Name", "Some", "09:08"] {
            assert!(!line.contains(named), "{named}");
        }

        let x = serde_json::json!({"data": {
            "id": "987654321", "username": "some_handle", "name": "Some Name",
            "created_at": "2021-03-17T09:08:07.000Z",
            "public_metrics": {
                "followers_count": 3, "tweet_count": 1, "following_count": 40,
                "listed_count": 0, "like_count": 12,
            },
        }});
        let addr = Some("2001:db8:1:2::9".parse().unwrap());
        let origin = SignInOrigin {
            addr,
            start_addr: addr,
            secs: 41,
            ..NOWHERE
        };
        let line = record_line(
            &plain_provider("x"),
            &x,
            None,
            (Gate::Inactive, None),
            origin,
        );
        assert_eq!(
            line,
            "sign-in record provider=x outcome=inactive new=- created=2021-03-17 followers=3 \
             posts=1 following=40 listed=0 likes=12 addr=2001:db8:1:2::9 net=2001:db8:1::/48 \
             start_net=2001:db8:1::/48 agent=- lang=- secs=41 id=987654321"
        );
        for named in ["some_handle", "Some Name"] {
            assert!(!line.contains(named), "{named}");
        }
        let gate = (Gate::EnrolledBefore, None);
        let line = record_line(&plain_provider("x"), &x, None, gate, origin);
        assert!(line.starts_with("sign-in record provider=x outcome=enrolled_before new=- "));
    }

    /// Whatever user info lacks, or has as another kind of value, is `-` in
    /// the record and does not fail the sign-in; only the id is needed.
    #[test]
    fn a_sign_in_record_marks_what_the_user_info_lacks() {
        let bare = "sign-in record provider=github outcome=young new=- created=- \
                    prior_contributions=- recent_contributions=- updated=- followers=- \
                    following=- repos=- gists=- profile=none addr=- net=- start_net=- agent=- \
                    lang=- secs=0 id=1";
        for info in [
            serde_json::json!({"id": 1}),
            serde_json::json!({
                "id": 1, "created_at": null, "updated_at": 5, "followers": "7",
                "following": null, "public_repos": -1, "public_gists": 1.5,
                "name": null, "company": 3, "blog": "", "bio": {}, "email": " ",
            }),
        ] {
            let github = plain_provider("github");
            let line = record_line(&github, &info, None, (Gate::Young, None), NOWHERE);
            assert_eq!(line, bare);
        }
        let x = plain_provider("x");
        let info = serde_json::json!({"data": {
            "id": "1", "created_at": "2021-03-17T00:00:00.000Z",
            "public_metrics": {"followers_count": 3, "tweet_count": 1},
        }});
        assert_eq!(
            record_line(&x, &info, None, (Gate::Passed, Some(false)), NOWHERE),
            "sign-in record provider=x outcome=verified new=false created=2021-03-17 \
             followers=3 posts=1 following=- listed=- likes=- addr=- net=- start_net=- \
             agent=- lang=- secs=0 id=1"
        );
        assert!(x.read_account(&serde_json::json!({"data": {}})).is_err());
        // An id that is not a short number is left out of the record.
        for id in ["", "12a", "1 faucet: forged", "123456789012345678901"] {
            assert_eq!(numeric_id(id), None, "{id}");
        }
        assert_eq!(
            numeric_id("12345678901234567890"),
            Some("12345678901234567890")
        );
    }

    #[test]
    fn a_sign_ins_network_is_its_24_or_48() {
        for (addr, network) in [
            ("203.0.113.7", "203.0.113.0/24"),
            ("::ffff:203.0.113.7", "203.0.113.0/24"),
            ("2001:db8:1:2::9", "2001:db8:1::/48"),
            ("2001:db8:ffff:ffff::1", "2001:db8:ffff::/48"),
        ] {
            assert_eq!(network_of(addr.parse().unwrap()), network);
        }
    }

    #[test]
    fn a_fingerprint_is_the_start_of_a_tagged_sha256() {
        let mut headers = HeaderMap::new();
        let start = |headers: &HeaderMap| SignInStart::new(None, headers, Instant::now());
        let none = start(&headers);
        assert_eq!((none.agent, none.lang), (None, None));
        for name in [header::USER_AGENT, header::ACCEPT_LANGUAGE] {
            headers.insert(name, "Mozilla/5.0 (test)".parse().unwrap());
        }
        let start = start(&headers);
        // printf 'agent:%s' 'Mozilla/5.0 (test)' | sha256sum | cut -c1-8
        assert_eq!(hex::encode(start.agent.unwrap()), "e3b45e7d");
        // The same with 'lang:%s'.
        assert_eq!(hex::encode(start.lang.unwrap()), "fb4c0f44");
    }

    #[test]
    fn a_sign_ins_address_is_the_proxys_client_for_a_loopback_peer_only() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "192.0.2.1".parse().unwrap());
        headers.append(
            "x-forwarded-for",
            "192.0.2.2, ::ffff:203.0.113.7".parse().unwrap(),
        );
        let from = |peer: &str| {
            let peer = Extension(ConnectInfo(peer.parse().unwrap()));
            client_address(Some(peer), &headers).unwrap().to_string()
        };
        assert_eq!(from("127.0.0.1:5000"), "203.0.113.7");
        assert_eq!(from("198.51.100.4:5000"), "198.51.100.4");
        assert_eq!(client_address(None, &headers), None);
    }

    #[test]
    fn a_sign_ins_seconds_run_from_its_start_to_its_callback() {
        let at = Instant::now();
        let start = SignInStart::new(None, &HeaderMap::new(), at);
        let secs = |now| start.finished(None, now).secs;
        assert_eq!(secs(at), 0);
        assert_eq!(secs(at + Duration::from_millis(9_999)), 9);
        assert_eq!(secs(at + Duration::from_secs(41)), 41);
    }

    /// A login started through the faucet's own listener, behind a proxy on
    /// this host, keeps the proxy's client and the browser's fingerprints
    /// for its record; one on a router served without peer addresses starts
    /// all the same, with no address.
    #[tokio::test]
    async fn a_login_keeps_where_it_was_started_from() {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        let dir = std::env::temp_dir().join(format!("glass-login-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let today = tokens::day_of(now());
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            campaign_start: Some(date(today - 1)),
            github: ProviderSection {
                client_id: Some("faucet".into()),
                client_secret: Some("shh".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let faucet = Arc::new(Faucet::open(network, prover, &section, None).await.unwrap());
        let live = faucet.live(today).await.unwrap();
        let days: Vec<_> = live
            .keys
            .iter()
            .filter(|key| key.day == 0 || key.day > today)
            .cloned()
            .collect();
        let requests =
            glass_wallet::faucet_tokens::requests(&[7; 32], "faucet", "github", &days).unwrap();
        let path = format!(
            "/login/github?first={today}&tokens={}",
            hex::encode(requests)
        );
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for (proxied, addr) in [(true, Some("203.0.113.7".parse().unwrap())), (false, None)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}{path}", listener.local_addr().unwrap());
            let serving = match proxied {
                true => tokio::spawn(serve(listener, faucet.clone())),
                false => {
                    let router = router(faucet.clone());
                    tokio::spawn(async move { axum::serve(listener, router).await })
                }
            };
            let answer = http
                .get(url)
                .header("x-forwarded-for", "192.0.2.1, 203.0.113.7")
                .header(header::USER_AGENT, "Mozilla/5.0 (test)")
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), StatusCode::SEE_OTHER);
            serving.abort();
            let logins = std::mem::take(&mut faucet.logins.lock().unwrap().0);
            let [login] = <[Login; 1]>::try_from(logins.into_values().collect::<Vec<_>>())
                .unwrap_or_else(|_| panic!("one login under way"));
            let LoginKind::Faucet { start, .. } = login.kind else {
                panic!("a campaign sign-in");
            };
            assert_eq!(start.addr, addr);
            assert_eq!(start.agent.map(hex::encode).as_deref(), Some("e3b45e7d"));
            assert_eq!(start.lang, None);
        }
        drop(live);
        drop(faucet);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/status` gives each provider's buckets in order, for sign-ins past
    /// the gate and turned away as inactive; young ones and numbers not
    /// read are not counted, and a provider whose gate reads none has no
    /// `activity`.
    #[test]
    fn sign_ins_are_bucketed_by_the_numbers_their_gate_read() {
        let sign_ins = SignIns::new([
            ("github", &[PRIOR_CONTRIBUTIONS, RECENT_CONTRIBUTIONS][..]),
            ("x", &[FOLLOWERS, POSTS][..]),
            ("other", &[][..]),
        ]);
        let add = |provider, gate, numbers: &[(&'static Scale, Option<u64>)]| {
            sign_ins.count(provider, |count| count.activity.add(gate, numbers));
        };
        add(
            "github",
            Gate::Passed,
            &[
                (&PRIOR_CONTRIBUTIONS, Some(14)),
                (&RECENT_CONTRIBUTIONS, Some(3)),
            ],
        );
        add(
            "github",
            Gate::Passed,
            &[(&PRIOR_CONTRIBUTIONS, None), (&RECENT_CONTRIBUTIONS, None)],
        );
        add(
            "github",
            Gate::Inactive,
            &[
                (&PRIOR_CONTRIBUTIONS, Some(0)),
                (&RECENT_CONTRIBUTIONS, Some(0)),
            ],
        );
        add(
            "github",
            Gate::Young,
            &[
                (&PRIOR_CONTRIBUTIONS, Some(0)),
                (&RECENT_CONTRIBUTIONS, Some(0)),
            ],
        );
        add(
            "x",
            Gate::Inactive,
            &[(&FOLLOWERS, Some(9)), (&POSTS, Some(300))],
        );
        add(
            "x",
            Gate::Passed,
            &[(&FOLLOWERS, Some(1_000)), (&POSTS, None)],
        );
        let status = serde_json::to_value(sign_ins.status()).unwrap();
        let providers = &status["providers"];
        let github = serde_json::json!({
            "passed": {"prior_contributions": {
                "0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 1,
                "20-29": 0, "30-49": 0, "50-99": 0, "100+": 0,
            }, "recent_contributions": {
                "0": 0, "1": 0, "2-4": 1, "5-9": 0, "10-19": 0, "20-49": 0, "50+": 0,
            }},
            "inactive": {"prior_contributions": {
                "0": 1, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0,
                "20-29": 0, "30-49": 0, "50-99": 0, "100+": 0,
            }, "recent_contributions": {
                "0": 1, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50+": 0,
            }},
        });
        assert_eq!(providers["github"]["activity"], github);
        assert_eq!(
            providers["x"]["activity"],
            serde_json::json!({
                "passed": {
                    "followers": {
                        "0-9": 0, "10-19": 0, "20-49": 0, "50-99": 0,
                        "100-199": 0, "200-499": 0, "500+": 1,
                    },
                    "posts": {"0-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50-99": 0, "100+": 0},
                },
                "inactive": {
                    "followers": {
                        "0-9": 1, "10-19": 0, "20-49": 0, "50-99": 0,
                        "100-199": 0, "200-499": 0, "500+": 0,
                    },
                    "posts": {"0-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50-99": 0, "100+": 1},
                },
            })
        );
        // The buckets are sent in the scale's order, not sorted by label.
        let sent = serde_json::to_string(&sign_ins.status()).unwrap();
        assert!(
            sent.contains(
                r#""passed":{"prior_contributions":{"0":0,"1":0,"2-4":0,"5-9":0,"10-19":1,"20-29":0,"30-49":0,"50-99":0,"100+":0},"recent_contributions":{"0":0,"1":0,"2-4":1,"5-9":0,"10-19":0,"20-49":0,"50+":0}}"#
            ),
            "{sent}"
        );
        // The existing counters are as they were, beside it.
        assert_eq!(providers["github"]["verified"], 0);
        assert!(providers["other"].get("activity").is_none());
        assert_eq!(
            providers["other"],
            serde_json::json!({"verified": 0, "failed": 0, "denied": 0, "inactive": 0, "young": 0, "last_verified": null})
        );
    }

    #[test]
    fn contributions_are_asked_for_in_spans_of_at_most_a_year_before_the_cutoff() {
        let created = day_of_date("2020-01-01").unwrap();
        let cutoff = day_of_date("2023-03-01").unwrap();
        let spans = contribution_spans(created, cutoff);
        assert_eq!(
            spans,
            [
                ("2020-01-01T00:00:00Z", "2020-12-30T23:59:59Z"),
                ("2020-12-31T00:00:00Z", "2021-12-30T23:59:59Z"),
                ("2021-12-31T00:00:00Z", "2022-12-30T23:59:59Z"),
                ("2022-12-31T00:00:00Z", "2023-02-28T23:59:59Z"),
            ]
            .map(|(from, to)| (from.to_owned(), to.to_owned()))
        );
        // Each starts the day after the last ends and spans at most 365
        // days: never more than a year, leap or not.
        for (i, (from, to)) in spans.iter().enumerate() {
            let (start, end) = (day_of_date(from).unwrap(), day_of_date(to).unwrap());
            assert!(end - start < CONTRIBUTION_SPAN_DAYS, "{from} to {to}");
            if let Some((next, _)) = spans.get(i + 1) {
                assert_eq!(day_of_date(next).unwrap(), end + 1);
            }
        }
        // One day before the cutoff is one span of that day; an account
        // not made before it has none.
        assert_eq!(
            contribution_spans(cutoff - 1, cutoff),
            [(
                "2023-02-28T00:00:00Z".to_owned(),
                "2023-02-28T23:59:59Z".to_owned()
            )]
        );
        assert!(contribution_spans(cutoff, cutoff).is_empty());
        // One aliased collection a span and one for the year before the
        // cutoff, the four counts in each and no commits.
        let query = contributions_query(&spans[..2], &recent_span(created, cutoff));
        assert_eq!(
            query,
            "query { viewer { \
             c0: contributionsCollection(from: \"2020-01-01T00:00:00Z\", to: \"2020-12-30T23:59:59Z\") \
             { totalRepositoryContributions totalIssueContributions totalPullRequestContributions \
             totalPullRequestReviewContributions } \
             c1: contributionsCollection(from: \"2020-12-31T00:00:00Z\", to: \"2021-12-30T23:59:59Z\") \
             { totalRepositoryContributions totalIssueContributions totalPullRequestContributions \
             totalPullRequestReviewContributions } \
             recent: contributionsCollection(from: \"2022-03-01T00:00:00Z\", to: \"2023-02-28T23:59:59Z\") \
             { totalRepositoryContributions totalIssueContributions totalPullRequestContributions \
             totalPullRequestReviewContributions } } }"
        );
        assert!(!query.contains("Commit"));
    }

    #[test]
    fn recent_contributions_are_those_of_the_365_days_before_the_cutoff() {
        let day = |date: &str| day_of_date(date).unwrap();
        for (created, cutoff, from, to) in [
            ("2015-06-01", "2026-02-01", "2025-02-01", "2026-01-31"),
            // Across a leap day, still 365 days.
            ("2015-06-01", "2024-03-01", "2023-03-02", "2024-02-29"),
            // Made on or before the first of those days, or after it.
            ("2025-01-31", "2026-02-01", "2025-02-01", "2026-01-31"),
            ("2025-02-01", "2026-02-01", "2025-02-01", "2026-01-31"),
            ("2025-02-02", "2026-02-01", "2025-02-02", "2026-01-31"),
            ("2026-01-31", "2026-02-01", "2026-01-31", "2026-01-31"),
        ] {
            assert_eq!(
                recent_span(day(created), day(cutoff)),
                (format!("{from}T00:00:00Z"), format!("{to}T23:59:59Z")),
                "{created} {cutoff}"
            );
        }
    }

    #[test]
    fn only_github_is_asked_for_its_account_picker() {
        let section = ProviderSection {
            client_id: Some("id".into()),
            client_secret: Some("shh".into()),
            ..Default::default()
        };
        let prompt = |name: &str| {
            let defaults = PROVIDERS.iter().find(|d| d.name == name).unwrap();
            let provider = provider(defaults, &section, "https://faucet.test", false)
                .unwrap()
                .unwrap();
            let (challenge, _) = PkceCodeChallenge::new_random_sha256();
            let (url, _) = provider.authorize_url(challenge, "");
            assert!(url.as_str().starts_with(defaults.auth_url));
            url.query_pairs()
                .filter(|(key, _)| key == "prompt")
                .map(|(_, value)| value.into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(prompt("github"), ["select_account"]);
        assert!(prompt("x").is_empty());
    }

    #[tokio::test]
    async fn a_cleanup_cut_short_is_finished_by_the_next_call() {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        let dir = std::env::temp_dir().join(format!("glass-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let today = tokens::day_of(now());
        assert_eq!(day_of_date(&date(today)), Some(today));
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            welcome_addr: Some("127.0.0.1:0".into()),
            campaign_start: Some(date(today)),
            campaign_days: Some(2),
            ..Default::default()
        };
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let faucet = Faucet::open(network, prover, &section, None).await.unwrap();
        for file in &faucet.token_files[1..] {
            std::fs::write(file, b"{}").unwrap();
        }
        let live = faucet.live(today + 1).await.unwrap();
        let exist = || faucet.token_files.iter().filter(|f| f.exists()).count();
        assert_eq!(exist(), 3);
        // A campaign that does not repeat records no window.
        assert!(!faucet.window_file.exists());

        // The campaign is over while a sign-in is still being recorded:
        // the cleanup waits for it, and the request that began it leaves.
        let after = today + 2;
        let recording = live.issuer.hold().await;
        let cut_short = tokio::time::timeout(Duration::from_millis(50), faucet.live(after)).await;
        assert!(cut_short.is_err());
        assert_eq!(exist(), 3);
        // The secret is out of use all the same.
        assert!(faucet.live.read().unwrap().is_none());
        drop(recording);
        // The next call, a tick or a request, finishes it.
        assert!(faucet.live(after).await.is_none());
        assert_eq!(exist(), 0);
        assert!(faucet.live(after).await.is_none());
        drop(live);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn offline_network() -> Network {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        }
    }

    /// A repeating campaign's window ends as a campaign does, and the next
    /// opens under a new secret: the old window's tokens no longer verify,
    /// an account enrolled in it signs in again, and the cap counts afresh.
    #[tokio::test]
    async fn a_new_window_has_new_keys_and_enrols_afresh() {
        use glass_wallet::faucet_tokens::{requests, tokens as finish};
        let dir = std::env::temp_dir().join(format!("glass-window-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let today = tokens::day_of(now());
        const ISSUER: &str = "http://127.0.0.1:1";
        let section = FaucetSection {
            url: Some(ISSUER.into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            welcome_addr: Some("127.0.0.1:0".into()),
            campaign_start: Some(date(today)),
            campaign_days: Some(2),
            campaign_repeat: Some(true),
            enrolment_cap: Some(1),
            ..Default::default()
        };
        let faucet = Faucet::open(
            offline_network(),
            NetworkProver::new(&offline_network().consensus, None).unwrap(),
            &section,
            None,
        )
        .await
        .unwrap();
        let first = faucet.live(today).await.unwrap();
        assert_eq!(
            first.window,
            Campaign {
                start: today,
                days: 2
            }
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&faucet.window_file).unwrap()
            )
            .unwrap(),
            serde_json::json!({ "start": today, "days": 2, "welcomed": 0 })
        );

        // Alice signs in on the window's first day and fetches her tokens;
        // the one place is taken.
        let wallet = [9u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &first.keys).unwrap();
        let admitted = faucet
            .admit_on(today, "github", "alice", &asked, today)
            .await;
        assert!(matches!(admitted, Outcome::Issued { .. }));
        let bob = faucet.admit_on(today, "github", "bob", b"bob", today).await;
        assert!(matches!(bob, Outcome::Full));
        let (_, responses) = first
            .issuer
            .sign(&first.secret, &asked, &first.window)
            .await
            .unwrap();
        let mine = finish(&wallet, ISSUER, "github", &first.keys, &responses).unwrap();
        let token =
            |day: u32| hex::decode(&mine.iter().find(|t| t.day == day).unwrap().token).unwrap();
        let (nonce, _) = first
            .redeemer
            .reserve(&first.secret, &token(today + 1), &first.window, today + 1)
            .await
            .unwrap();
        first.redeemer.release(&nonce);

        // The next window opens on the day after the last.
        let next = faucet.live(today + 2).await.unwrap();
        assert_eq!(
            next.window,
            Campaign {
                start: today + 2,
                days: 2
            }
        );
        assert_ne!(next.keys[0], first.keys[0], "a new first-token key");
        assert!(next.keys[1..].iter().all(|key| key.day >= today + 3));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&faucet.window_file).unwrap()
            )
            .unwrap(),
            serde_json::json!({ "start": (today + 2), "days": 2, "welcomed": 0 })
        );
        assert!(faucet.running(today + 2).is_some());
        // The old window's tokens: not this window's, and its own records
        // are closed.
        for (live, day) in [(&next, today + 2), (&first, today + 1)] {
            let refused = live
                .redeemer
                .reserve(&live.secret, &token(FIRST_DAY), &live.window, day)
                .await;
            assert_eq!(refused.err(), Some(Rejected::Token));
        }
        assert_eq!(
            first
                .issuer
                .sign(&first.secret, &asked, &first.window)
                .await,
            None
        );
        // The old sign-in is not on record in the new window.
        let again = requests(&wallet, ISSUER, "github", &next.keys).unwrap();
        assert_eq!(
            next.issuer.sign(&next.secret, &again, &next.window).await,
            None
        );
        // A sign-in begun in the old window and answered in the new is
        // turned away, taking no place.
        let late = faucet
            .admit_on(today + 2, "github", "carol", &asked, today + 1)
            .await;
        assert!(matches!(late, Outcome::Closed));
        // Alice signs in again and takes the place afresh; Bob still finds
        // it taken.
        let admitted = faucet
            .admit_on(today + 2, "github", "alice", &again, today + 2)
            .await;
        assert!(matches!(admitted, Outcome::Issued { .. }));
        let bob = faucet
            .admit_on(today + 2, "github", "bob", b"bob", today + 2)
            .await;
        assert!(matches!(bob, Outcome::Full));
        assert!(
            next.issuer
                .sign(&next.secret, &again, &next.window)
                .await
                .is_some()
        );
        drop((first, next, faucet));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A request that read the day just before midnight and asks for its
    /// window after the next has opened gets none, and leaves the next
    /// window's secret, keys, enrolments and spent tokens as they were.
    #[tokio::test]
    async fn a_late_request_for_an_ended_window_leaves_the_next_open() {
        use glass_wallet::faucet_tokens::{requests, tokens as finish};
        let dir = std::env::temp_dir().join(format!("glass-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let today = tokens::day_of(now());
        const ISSUER: &str = "http://127.0.0.1:1";
        let section = FaucetSection {
            url: Some(ISSUER.into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            welcome_addr: Some("127.0.0.1:0".into()),
            campaign_start: Some(date(today)),
            campaign_days: Some(2),
            campaign_repeat: Some(true),
            ..Default::default()
        };
        let faucet = Faucet::open(
            offline_network(),
            NetworkProver::new(&offline_network().consensus, None).unwrap(),
            &section,
            None,
        )
        .await
        .unwrap();
        faucet.live(today).await.unwrap();
        // Window k + 1 opens; Alice enrols in it and spends her first token.
        let next = faucet.live(today + 2).await.unwrap();
        let wallet = [7u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &next.keys).unwrap();
        let admitted = faucet
            .admit_on(today + 2, "github", "alice", &asked, today + 2)
            .await;
        assert!(matches!(admitted, Outcome::Issued { .. }));
        let (_, responses) = next
            .issuer
            .sign(&next.secret, &asked, &next.window)
            .await
            .unwrap();
        let mine = finish(&wallet, ISSUER, "github", &next.keys, &responses).unwrap();
        let first = hex::decode(&mine.iter().find(|t| t.day == FIRST_DAY).unwrap().token).unwrap();
        let (nonce, kind) = next
            .redeemer
            .reserve(&next.secret, &first, &next.window, today + 2)
            .await
            .unwrap();
        next.redeemer.paid(&nonce, kind).await.unwrap();

        // Late requests for window k, at both of the faucet's locks: none.
        assert!(faucet.live(today + 1).await.is_none());
        faucet.live.write().unwrap().take();
        assert!(faucet.live(today + 1).await.is_none());

        // Window k + 1 is as it was: the same secret and keys, its files
        // and record on disk, Alice enrolled and her token spent.
        let after = faucet.live(today + 2).await.unwrap();
        assert!(Arc::ptr_eq(&after, &next));
        assert!(faucet.token_files.iter().all(|file| file.exists()));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&faucet.window_file).unwrap()
            )
            .unwrap(),
            serde_json::json!({ "start": today + 2, "days": 2, "welcomed": 0 })
        );
        assert!(
            after
                .issuer
                .sign(&after.secret, &asked, &after.window)
                .await
                .is_some()
        );
        assert_eq!(
            after
                .redeemer
                .reserve(&after.secret, &first, &after.window, today + 3)
                .await
                .err(),
            Some(Rejected::Spent)
        );
        drop((next, after, faucet));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A repeating faucet with a welcome budget of 100 (20 welcomes of 5),
    /// in 2-day windows from today, on no network.
    async fn welcoming(name: &str) -> (Faucet, PathBuf, u32) {
        let dir = std::env::temp_dir().join(format!("glass-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let today = tokens::day_of(now());
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            welcome_addr: Some("127.0.0.1:0".into()),
            welcome_amount: Some(5),
            welcome_budget: Some(100),
            campaign_start: Some(date(today)),
            campaign_days: Some(2),
            campaign_repeat: Some(true),
            ..Default::default()
        };
        let faucet = Faucet::open(
            offline_network(),
            NetworkProver::new(&offline_network().consensus, None).unwrap(),
            &section,
            None,
        )
        .await
        .unwrap();
        (faucet, dir, today)
    }

    /// A window opening while a welcome batch is counted and not settled
    /// records what was paid before the batch: if the batch then fails, the
    /// window does not get its amount on top of its own budget.
    #[tokio::test]
    async fn a_window_opens_with_the_welcomes_settled_before_it() {
        let (faucet, dir, today) = welcoming("welcome-window").await;
        faucet.live(today).await.unwrap();
        // 20 paid and settled; a batch of two more (10) counted, under way.
        faucet.welcome_settled.store(20, Ordering::Relaxed);
        faucet.welcome_spent.store(30, Ordering::Relaxed);
        let next = faucet.live(today + 2).await.unwrap();
        assert_eq!(next.welcomed, 20);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&faucet.window_file).unwrap()
            )
            .unwrap(),
            serde_json::json!({ "start": today + 2, "days": 2, "welcomed": 20 })
        );
        // The batch made no coin and is given back: the window's first day
        // has room for its own half-budget (50, 10 welcomes) and no more.
        faucet.welcome_spent.store(20, Ordering::Relaxed);
        faucet.welcome_settled.store(20, Ordering::Relaxed);
        assert_eq!(faucet.welcome_room(today + 2), 10);
        // Had the batch been paid, it counts against the window.
        faucet.welcome_spent.store(30, Ordering::Relaxed);
        assert_eq!(faucet.welcome_room(today + 2), 8);
        drop((next, faucet));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With a repeating schedule welcomes pay only from an open window:
    /// none while today's cannot be opened, and once it is, its recorded
    /// baseline and share, which a batch paid does not raise.
    #[tokio::test]
    async fn welcomes_pay_only_from_an_open_window() {
        let (faucet, dir, today) = welcoming("welcome-open").await;
        // Today's window is let go of, and cannot be opened again: its
        // record cannot be written.
        faucet.open.lock().await.live = None;
        faucet.live.write().unwrap().take();
        std::fs::remove_file(&faucet.window_file).unwrap();
        std::fs::create_dir(&faucet.window_file).unwrap();
        assert!(faucet.live(today).await.is_none());
        assert_eq!(faucet.welcome_allowed(today), Some(0));
        assert_eq!(faucet.welcome_room(today), 0);
        assert!(!faucet.welcomes_fit(1));
        // A batch settled meanwhile frees nothing.
        faucet.welcome_settled.store(10, Ordering::Relaxed);
        faucet.welcome_spent.store(10, Ordering::Relaxed);
        assert_eq!(faucet.welcome_room(today), 0);
        // Nothing is paid, and the queue is left as it is.
        let to = PaymentRequest::parse(&faucet.request, faucet.chain, faucet.network_id).unwrap();
        faucet.welcomes.lock().unwrap().queue.push_back((0, 0, to));
        faucet.pay_welcomes().await;
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 1);
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 10);
        // Once it opens: what was paid then, and the first day's half.
        std::fs::remove_dir(&faucet.window_file).unwrap();
        let open = faucet.live(today).await.unwrap();
        assert_eq!(open.welcomed, 10);
        assert_eq!(faucet.welcome_allowed(today), Some(60));
        assert_eq!(faucet.welcome_room(today), 10);
        // A batch paid counts against it and raises nothing.
        faucet.welcome_settled.store(20, Ordering::Relaxed);
        faucet.welcome_spent.store(20, Ordering::Relaxed);
        assert_eq!(faucet.welcome_allowed(today), Some(60));
        assert_eq!(faucet.welcome_room(today), 8);
        drop((open, faucet));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A payout that waited for the wallet across midnight pays nothing
    /// against the day before's allowance, and leaves the queue as it is.
    #[tokio::test]
    async fn a_payout_that_waited_across_midnight_pays_nothing() {
        let (faucet, dir, today) = welcoming("welcome-midnight").await;
        assert_eq!(faucet.welcome_room(today), 10);
        let to = PaymentRequest::parse(&faucet.request, faucet.chain, faucet.network_id).unwrap();
        faucet.welcomes.lock().unwrap().queue.push_back((0, 0, to));
        // The day read before the wallet's lock, and the next one after.
        let reads = std::sync::atomic::AtomicUsize::new(0);
        faucet
            .pay_welcomes_by(|| today + reads.fetch_add(1, Ordering::Relaxed) as u32)
            .await;
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        // Nothing taken: the faucet, holding nothing here, would otherwise
        // have dropped the queue.
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 1);
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 0);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Welcomes queued beyond what today's allowance has room for (a
    /// backlog from the last window's last day, say) wait in the queue:
    /// none is paid against the next day's release, and none is dropped.
    #[tokio::test]
    async fn welcomes_beyond_the_allowance_wait_in_the_queue() {
        let (faucet, dir, today) = welcoming("welcome-cap").await;
        // The first day releases 50: with 40 paid, room for two.
        faucet.welcome_spent.store(40, Ordering::Relaxed);
        faucet.welcome_settled.store(40, Ordering::Relaxed);
        assert_eq!(faucet.welcome_room(today), 2);
        // With all of it paid, none: the queue is left as it is, though the
        // faucet (holding nothing here) could not pay it either.
        faucet.welcome_spent.store(50, Ordering::Relaxed);
        faucet.welcome_settled.store(50, Ordering::Relaxed);
        assert_eq!(faucet.welcome_room(today), 0);
        let to = PaymentRequest::parse(&faucet.request, faucet.chain, faucet.network_id).unwrap();
        faucet.welcomes.lock().unwrap().queue.push_back((0, 0, to));
        faucet.pay_welcomes().await;
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 1);
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 50);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The first tokens' day among the keys.
    const FIRST_DAY: u32 = tokens::FIRST;

    #[test]
    fn a_schedule_names_the_window_of_a_day() {
        let first = Campaign {
            start: 100,
            days: 28,
        };
        let once = Schedule {
            first,
            repeat: false,
        };
        let repeating = Schedule {
            first,
            repeat: true,
        };
        for schedule in [once, repeating] {
            assert_eq!(schedule.window(90), Some(first), "before it starts");
            assert_eq!(schedule.window(100), Some(first));
            assert_eq!(schedule.window(127), Some(first));
        }
        assert_eq!(once.window(128), None);
        let window = |start| Some(Campaign { start, days: 28 });
        assert_eq!(repeating.window(128), window(128));
        assert_eq!(repeating.window(155), window(128));
        assert_eq!(repeating.window(156), window(156));
        // A year on, and as far as days go: never over.
        assert_eq!(repeating.window(100 + 13 * 28 + 5), window(100 + 13 * 28));
        assert!(repeating.window(u32::MAX).is_some());
    }

    #[test]
    fn welcomes_are_released_anew_in_each_window() {
        let first = Campaign { start: 10, days: 4 };
        let once = Some(Schedule {
            first,
            repeat: false,
        });
        let repeating = Some(Schedule {
            first,
            repeat: true,
        });
        let allowed = |schedule, day, welcomed| welcome_allowed(Some(100), schedule, day, welcomed);
        // A campaign: a quarter a day, then all of it, and no more, whatever
        // a window would have recorded.
        for (day, expected) in [(9, 0), (10, 25), (12, 75), (13, 100), (14, 100), (400, 100)] {
            assert_eq!(allowed(once, day, 0), Some(expected), "day {day}");
            assert_eq!(allowed(once, day, 60), Some(expected), "day {day}");
        }
        // Repeating: the same within the first window, opened with nothing
        // paid.
        for (day, expected) in [(9, 0), (10, 25), (13, 100)] {
            assert_eq!(allowed(repeating, day, 0), Some(expected), "day {day}");
        }
        // The first window paid 60 of its 100: the second opens with that,
        // and its own budget on top, with nothing carried over.
        for (day, expected) in [(14, 85), (17, 160)] {
            assert_eq!(allowed(repeating, day, 60), Some(expected), "day {day}");
        }
        // The second paid all of its own: the third opens with 160.
        assert_eq!(allowed(repeating, 18, 160), Some(185));
        // 28-day windows from day 10 become 14-day ones after two of them,
        // with 200 paid: the third window (from day 66 either way) has its
        // own share and no more, not the budgets of the four 14-day windows
        // that would have ended by then.
        let shorter = Some(Schedule {
            first: Campaign {
                start: 10,
                days: 14,
            },
            repeat: true,
        });
        assert_eq!(allowed(shorter, 66, 200), Some(207));
        assert_eq!(allowed(shorter, 79, 200), Some(300));
        assert_eq!(welcome_allowed(None, repeating, 14, 0), None);
        assert_eq!(welcome_allowed(Some(100), None, 14, 0), Some(100));
        assert_eq!(
            welcome_allowed(Some(u64::MAX), repeating, u32::MAX, u64::MAX),
            Some(u64::MAX)
        );
    }

    /// A wallet-launched X sign-in records X's word on the handle once, as
    /// soon as X has verified the account, and releases its names code only
    /// if no newer sign-in has contradicted that word by the time the
    /// campaign admits it: here account 2 signs in as @h while account 1's
    /// earlier sign-in as @h waits for its record. Account 1 gets no code,
    /// and account 2's code is left to register.
    #[tokio::test]
    async fn a_faucet_sign_in_overtaken_while_admitted_releases_no_code() {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        use glass_core::resource::id::IDSeed;
        use glass_wallet::names::{REGISTER_HANDLE, Signed};
        use std::future::Future;
        let dir = std::env::temp_dir().join(format!("glass-overtaken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.join("faucet")),
            campaign_start: Some(date(tokens::day_of(now()) - 1)),
            x: ProviderSection {
                client_id: Some("faucet".into()),
                client_secret: Some("shh".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let names_section = NamesSection {
            enable: Some(true),
            data_dir: Some(dir.join("names")),
            ..Default::default()
        };
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let faucet =
            Faucet::open_with_names(network, prover, &section, None, Some(&names_section), &[])
                .await
                .unwrap();
        let names = faucet.names().unwrap().clone();
        let x = faucet.provider("x").unwrap();
        let account = |id: &str| Account {
            id: id.into(),
            created: Some(0),
            handle: Some("h".into()),
            name: Some(format!("account {id}")),
            followers: None,
            posts: None,
            seen: Vec::new(),
            blank: None,
        };

        // Account 1's sign-in, verified by X, waits for the campaign's
        // record, held as one being written holds it.
        let today = tokens::day_of(now());
        let live = faucet.live(today).await.unwrap();
        let recording = live.issuer.hold().await;
        let older = faucet.finish_faucet_for(
            x,
            account("1"),
            true,
            None,
            b"requests",
            today,
            true,
            NOWHERE,
        );
        let mut older = std::pin::pin!(older);
        let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(older.as_mut().poll(cx)));
        assert!(polled.await.is_pending());
        // Meanwhile X says @h is account 2.
        let newer = names.signed_in("2", "h", "account 2").await.unwrap();
        drop(recording);
        let (outcome, signed_in) = older.await;
        assert!(matches!(outcome, Outcome::Issued { .. }));
        assert_eq!(signed_in, None);

        // Account 2's code still registers; account 1 has none to bind @h.
        let key = IDSeed([2; 32]).name_key("2");
        let signed = Signed::new(
            &key,
            &glass_core::parameters::NetworkId::unbound(),
            "register",
            REGISTER_HANDLE,
            names.now(),
            &[&newer.code, "false", "2"],
        );
        names
            .register(&signed, &newer.code, false, "2")
            .await
            .unwrap();
        assert_eq!(names.key("h").await.unwrap().user_id, "2");
        assert!(!names.holds_code_for("1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the server on `addr` does with `sent`, and how long it took by
    /// the paused clock: the status of its answer, or `None` if it closed
    /// the connection without one.
    ///
    /// The paused clock jumps to the next timer whenever no task is ready,
    /// whatever the sockets are about to deliver. So this side sets no
    /// timer of its own, which the clock would jump to before the server
    /// had the request, and gives the bytes real time to arrive before it
    /// waits: the server's timers are then the only ones, started with the
    /// request in hand.
    async fn answered(addr: SocketAddr, sent: &str) -> (Option<u16>, Duration) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let began = RecoveryInstant::now();
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(sent.as_bytes()).await.unwrap();
        std::thread::sleep(Duration::from_millis(50));
        // A server with no timeout never answers: given up on by a clock
        // of this side's own, in real time.
        let (give_up, gave_up) = tokio::sync::oneshot::channel::<()>();
        let watch = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            let _ = give_up.send(());
        });
        let mut answer = Vec::new();
        tokio::select! {
            read = stream.read_to_end(&mut answer) => { read.unwrap(); }
            _ = gave_up => panic!("the server neither answers nor closes the connection"),
        }
        drop(watch);
        let status = std::str::from_utf8(&answer)
            .unwrap()
            .strip_prefix("HTTP/1.1 ")
            .map(|rest| rest[..3].parse().unwrap());
        (status, began.elapsed())
    }

    /// The head of a JSON `POST` to `path` whose body never arrives.
    fn stalled(path: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: faucet\r\nContent-Type: application/json\r\n\
             Content-Length: 64\r\nConnection: close\r\n\r\n{{"
        )
    }

    #[tokio::test(start_paused = true)]
    async fn slow_connections_and_requests_are_cut_off() {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        let dir = std::env::temp_dir().join(format!("glass-faucet-slow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            welcome_addr: Some("127.0.0.1:0".into()),
            ..Default::default()
        };
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let faucet = Arc::new(Faucet::open(network, prover, &section, None).await.unwrap());
        let listen = || async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            (listener.local_addr().unwrap(), listener)
        };
        let (public, listener) = listen().await;
        let serving = tokio::spawn(serve(listener, faucet.clone()));
        let (welcomes, listener) = listen().await;
        let welcoming = tokio::spawn(serve_welcomes(listener, faucet.clone()));
        let (header, request) = (Duration::from_secs(30), Duration::from_secs(60));

        // A connection that sends nothing is closed, on either listener.
        for addr in [public, welcomes] {
            let (status, took) = answered(addr, "").await;
            assert_eq!(status, None);
            assert!(took >= header && took < request, "{took:?}");
        }
        // A request that never ends is answered 503 after a minute.
        for (addr, path) in [(public, "/tokens"), (welcomes, "/welcome")] {
            let (status, took) = answered(addr, &stalled(path)).await;
            assert_eq!(status, Some(503), "{path}");
            assert!(took >= request && took < REDEEM_TIMEOUT, "{path}: {took:?}");
        }
        // A claim may wait two minutes for the last payout to land, and
        // then be paid: it has longer.
        let (status, took) = answered(public, &stalled("/redeem")).await;
        assert_eq!(status, Some(503));
        assert!(took >= REDEEM_TIMEOUT, "{took:?}");
        assert!(REDEEM_TIMEOUT > WAIT);

        serving.abort();
        welcoming.abort();
        let _ = (serving.await, welcoming.await);
        drop(faucet);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn welcome_receipts_cover_all_payouts_to_only_the_requested_address() {
        let address = [7u8; 32];
        let other = [8u8; 32];
        let mut welcomes = Welcomes::default();
        // Purpose does not alter recovery membership: both a welcome and
        // a later daily claim are exact targets for this address.
        let welcome = [1u8; 32];
        let claim = [2u8; 32];
        welcomes
            .payment_coins
            .insert(address, HashSet::from([claim, welcome]));
        welcomes
            .payment_coins
            .insert(other, HashSet::from([[3u8; 32]]));
        let receipt = welcomes.receipt(address, 0, WelcomeStatus::Redelivering);
        assert_eq!(
            receipt.payment_coins,
            Some(vec![hex::encode(welcome), hex::encode(claim)])
        );
        assert_eq!(
            welcomes
                .receipt([9u8; 32], 1, WelcomeStatus::New)
                .payment_coins,
            Some(Vec::new())
        );
    }

    #[test]
    fn welcomes_queue_lowest_level_first_with_levels_1_to_3_as_one() {
        use glass_core::resource::id::{MailboxOpening, PrivateKey};
        use rand::SeedableRng;
        let key = PrivateKey::random(&mut rand::rngs::StdRng::seed_from_u64(7)).derive_pubkey();
        let mut welcomes = Welcomes::default();
        // Each welcome's binding says when it came.
        for (came, level) in [10, 3, 0, 5, 1, 4, 2, 0, 3].into_iter().enumerate() {
            let opening = MailboxOpening {
                key,
                binding: [came as u8; 32],
            };
            let request = PaymentRequest::new(Chain::Local, NetworkId([0; 32]), opening, [0; 16]);
            welcomes.enqueue(request, level);
        }
        let came: Vec<_> = welcomes
            .queue
            .iter()
            .map(|(_, _, to)| to.opening.binding[0])
            .collect();
        // Level 0, then 1 to 3 in the order they came, then 4, 5 and 10.
        assert_eq!(came, [2, 7, 1, 4, 6, 8, 5, 3, 0]);
        assert_eq!(welcomes.queued.len(), 9);
    }

    #[test]
    fn waiting_claims_reserve_their_amounts_and_mailboxes_until_the_last_one_leaves() {
        use glass_core::resource::id::{MailboxOpening, PrivateKey};
        use rand::SeedableRng;
        let key = PrivateKey::random(&mut rand::rngs::StdRng::seed_from_u64(7)).derive_pubkey();
        let request = |binding| {
            let opening = MailboxOpening { key, binding };
            PaymentRequest::new(Chain::Local, NetworkId([0; 32]), opening, [0; 16])
        };
        let claimed = request([1; 32]);
        let other = request([2; 32]);
        let mailbox = claimed.mailbox().0;
        let mut queue = Welcomes::default();
        queue.enqueue(claimed, 0);
        queue.enqueue(other.clone(), 0);
        let queue = std::sync::Mutex::new(queue);
        let first = ClaimReservation::new(&queue, mailbox, Value(20));
        let second = ClaimReservation::new(&queue, mailbox, Value(30));
        assert_eq!(queue.lock().unwrap().claim_value, 50);
        drop(first);
        {
            let queue = queue.lock().unwrap();
            assert_eq!(queue.claim_value, 30);
            let (selected, _) = queue.take_batch(2);
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].mailbox(), other.mailbox());
        }
        drop(second);
        let queue = queue.lock().unwrap();
        assert_eq!(queue.claim_value, 0);
        assert_eq!(queue.take_batch(2).0.len(), 2);
    }

    #[test]
    fn a_welcome_passed_over_moves_up_until_a_batch_takes_it() {
        use glass_core::resource::id::{MailboxOpening, PrivateKey};
        use rand::SeedableRng;
        let key = PrivateKey::random(&mut rand::rngs::StdRng::seed_from_u64(7)).derive_pubkey();
        let mut came: u16 = 0;
        let mut request = || {
            let mut binding = [0; 32];
            binding[..2].copy_from_slice(&came.to_le_bytes());
            came += 1;
            let opening = MailboxOpening { key, binding };
            PaymentRequest::new(Chain::Local, NetworkId([0; 32]), opening, [0; 16])
        };
        let mut welcomes = Welcomes::default();
        let high = request();
        welcomes.enqueue(high.clone(), 6);
        // More welcomes at level 1 come each time than a batch takes, so
        // without moving up the level-6 welcome would never be taken.
        let mut taken_in = None;
        for batch in 1..=20 {
            for _ in 0..WELCOME_BATCH + WELCOME_BATCH / 2 {
                welcomes.enqueue(request(), 1);
            }
            let order = |welcomes: &Welcomes| -> Vec<_> {
                welcomes.queue.iter().map(|(r, c, _)| (*r, *c)).collect()
            };
            let ranks = order(&welcomes);
            let (taken, before) = welcomes.take_batch(WELCOME_BATCH);
            // Taking a batch alone moves no one up.
            assert_eq!(order(&welcomes), ranks);
            assert_eq!(taken.len(), WELCOME_BATCH);
            let payees: HashSet<_> = taken.iter().map(|to| to.mailbox().0).collect();
            welcomes.age_passed_over(&payees, before);
            welcomes
                .queue
                .retain(|(_, _, to)| !payees.contains(&to.mailbox().0));
            welcomes.queued.retain(|address| !payees.contains(address));
            if payees.contains(&high.mailbox().0) {
                taken_in = Some(batch);
                break;
            }
        }
        // Passed over five times it reaches rank 1, the sixth rank 0, ahead
        // of every welcome that came after it.
        assert_eq!(taken_in, Some(7));
        // The queue stays ordered by rank, then by when each came.
        let order: Vec<_> = welcomes.queue.iter().map(|(r, c, _)| (*r, *c)).collect();
        assert!(order.is_sorted());
    }

    #[test]
    fn a_welcome_behind_a_full_queue_is_taken_within_twenty_batches() {
        use glass_core::resource::id::{MailboxOpening, PrivateKey};
        use rand::SeedableRng;
        let key = PrivateKey::random(&mut rand::rngs::StdRng::seed_from_u64(7)).derive_pubkey();
        let mut came: u16 = 0;
        let mut request = || {
            let mut binding = [0; 32];
            binding[..2].copy_from_slice(&came.to_le_bytes());
            came += 1;
            let opening = MailboxOpening { key, binding };
            PaymentRequest::new(Chain::Local, NetworkId([0; 32]), opening, [0; 16])
        };
        let mut welcomes = Welcomes::default();
        for _ in 0..MAX_WELCOMES - 1 {
            welcomes.enqueue(request(), 0);
        }
        let high = request();
        welcomes.enqueue(high.clone(), 10);
        let mut taken_in = None;
        for batch in 1..=20 {
            let (taken, before) = welcomes.take_batch(WELCOME_BATCH);
            // Level 0 keeps coming as fast as batches are taken; one that
            // comes after the batch was taken was not passed over.
            let late = request();
            welcomes.enqueue(late.clone(), 1);
            let payees: HashSet<_> = taken.iter().map(|to| to.mailbox().0).collect();
            welcomes.age_passed_over(&payees, before);
            let late_rank = welcomes
                .queue
                .iter()
                .find(|(_, _, to)| to.mailbox() == late.mailbox())
                .map(|(rank, _, _)| *rank);
            assert_eq!(late_rank, Some(1));
            welcomes
                .queue
                .retain(|(_, _, to)| !payees.contains(&to.mailbox().0));
            welcomes.queued.retain(|address| !payees.contains(address));
            for _ in 0..WELCOME_BATCH - 1 {
                welcomes.enqueue(request(), 0);
            }
            if payees.contains(&high.mailbox().0) {
                taken_in = Some(batch);
                break;
            }
        }
        // Ten batches take the 999 that came before it while it reaches
        // rank 0; the next takes it, ahead of every welcome that came after.
        assert_eq!(taken_in, Some(11));
    }

    #[test]
    fn oversized_recovery_target_sets_are_omitted_instead_of_truncated() {
        let address = [7u8; 32];
        let mut welcomes = Welcomes::default();
        welcomes.payment_coins.insert(
            address,
            (0..=MAX_PAYMENT_COINS)
                .map(|i| {
                    let mut coin = [0u8; 32];
                    coin[..8].copy_from_slice(&(i as u64).to_le_bytes());
                    coin
                })
                .collect(),
        );
        let receipt = welcomes.receipt(address, 0, WelcomeStatus::Redelivering);
        assert!(receipt.payment_coins.is_none());
        assert!(
            serde_json::to_value(receipt)
                .unwrap()
                .get("payment_coins")
                .is_none()
        );
    }

    #[test]
    fn an_upload_acknowledgement_cannot_erase_a_newer_recovery_request() {
        let mut welcomes = Welcomes::default();
        let address = [7u8; 32];
        welcomes.request_recovery(address).unwrap();
        let uploading = welcomes.redeliver.clone();
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now() - WAIT);
        welcomes.request_recovery(address).unwrap();
        let completed = HashSet::from([address]);
        welcomes.finish_recovery(&uploading, &completed);
        assert!(welcomes.redeliver.contains_key(&address));
        let latest = welcomes.redeliver.clone();
        welcomes.finish_recovery(&latest, &completed);
        assert!(welcomes.redeliver.is_empty());
    }

    #[test]
    fn requests_during_an_upload_coalesce_without_restarting_recovery() {
        let mut welcomes = Welcomes::default();
        let address = [8u8; 32];
        welcomes.request_recovery(address).unwrap();
        let uploading = welcomes.redeliver.clone();
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now());
        let started = welcomes.recovery_started[&address];
        welcomes.request_recovery(address).unwrap();
        assert_eq!(welcomes.redeliver, uploading);
        assert_eq!(welcomes.recovery_started[&address], started);
        welcomes.finish_recovery(&uploading, &HashSet::from([address]));
        assert!(welcomes.redeliver.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_delivery_does_not_accumulate_retry_ticks() {
        let due = Notify::new();
        // A slow pass uses up many polling periods before scheduling its wait.
        tokio::time::advance(POLL * 12).await;
        assert!(
            tokio::time::timeout(POLL - Duration::from_millis(1), wait_for_delivery(&due))
                .await
                .is_err()
        );
        due.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), wait_for_delivery(&due))
                .await
                .is_ok()
        );
    }

    #[test]
    fn expired_recovery_releases_admission_capacity() {
        let mut welcomes = Welcomes::default();
        for n in 0..MAX_WELCOMES {
            let mut address = [0; 32];
            address[..8].copy_from_slice(&(n as u64).to_le_bytes());
            welcomes.request_recovery(address).unwrap();
        }
        assert_eq!(
            welcomes.request_recovery([255; 32]),
            Err(Unwelcome::RecoveryFull)
        );
        for address in welcomes.redeliver.keys() {
            welcomes
                .recovery_started
                .insert(*address, RecoveryInstant::now() - WAIT);
        }
        welcomes.request_recovery([255; 32]).unwrap();
        assert_eq!(welcomes.redeliver.len(), 1);
        assert!(welcomes.recovery_started.is_empty());
        assert_eq!(welcomes.recovery_due.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_recovery_does_not_expire_before_its_first_attempt() {
        let mut welcomes = Welcomes::default();
        let address = [9; 32];
        welcomes.request_recovery(address).unwrap();
        tokio::time::advance(WAIT * 2).await;
        welcomes.expire_recovery();
        assert!(welcomes.redeliver.contains_key(&address));
        assert!(!welcomes.recovery_started.contains_key(&address));
        assert!(welcomes.recovery_due[&address] <= RecoveryInstant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_deadline_releases_a_recovery_without_any_http_attempt() {
        let mut welcomes = Welcomes::default();
        let address = [10; 32];
        welcomes.request_recovery(address).unwrap();
        let mut progress = RecoveryProgress::new(DeliveryBatch::new([0]));
        progress.preparation_failures = 1;
        progress.preparation_failed_at = Some(RecoveryInstant::now());
        welcomes.recovery_progress.insert(address, progress);
        tokio::time::advance(WAIT).await;
        welcomes.expire_recovery();
        assert!(!welcomes.redeliver.contains_key(&address));
        assert!(welcomes.recovery_progress.is_empty());
        assert!(welcomes.recovery_started.is_empty());
        assert!(welcomes.recovery_due.is_empty());
    }

    #[test]
    fn due_uploads_and_fresh_recoveries_can_yield_normal_delivery() {
        let mut welcomes = Welcomes::default();
        let address = [11; 32];
        welcomes.request_recovery(address).unwrap();
        assert!(welcomes.has_ready_recovery());
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now());
        welcomes
            .recovery_due
            .insert(address, RecoveryInstant::now() + POLL);
        assert!(!welcomes.has_ready_recovery());
        welcomes
            .recovery_due
            .insert(address, RecoveryInstant::now());
        assert!(welcomes.has_ready_recovery());
        let mut progress = RecoveryProgress::new(DeliveryBatch::new([0]));
        progress.preparation_failures = 1;
        progress.preparation_failed_at = Some(RecoveryInstant::now());
        welcomes.recovery_progress.insert(address, progress);
        assert!(
            !welcomes.has_ready_recovery(),
            "a later preparation failure must not throttle normal delivery after earlier uploads"
        );
    }

    /// A faucet in a fresh data directory (`dir`, removed by the caller)
    /// whose wallet has paid one welcome request, its coin not yet final.
    /// A faucet on a network no service answers, holding one welcome.
    async fn offline_faucet(dir: &std::path::Path) -> (Faucet, Network) {
        offline_faucet_with(dir, None, 5).await
    }

    /// [`offline_faucet`], with `welcome_sigils_per_day` and `funds` of the
    /// test's own issuance.
    async fn offline_faucet_with(
        dir: &std::path::Path,
        welcome_sigils_per_day: Option<u64>,
        funds: u64,
    ) -> (Faucet, Network) {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        let _ = std::fs::remove_dir_all(dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.to_owned()),
            welcome_addr: Some("127.0.0.1:0".into()),
            welcome_sigils_per_day,
            ..Default::default()
        };
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let faucet = Faucet::open(network.clone(), prover.clone(), &section, None)
            .await
            .unwrap();
        // Funds for the welcomes (by default one): the test's own unbacked
        // issuance, not the faucet's, which a genesis deposit funds.
        faucet.wallet.lock().await.mint(Value(funds)).await.unwrap();
        faucet.balance.store(funds, Ordering::SeqCst);
        (faucet, network)
    }

    /// Payment requests of a wallet of its own, `count` of them, each paying
    /// a fresh address.
    async fn requests_of(network: Network, count: usize) -> Vec<PaymentRequest> {
        use glass_wallet::storage::MemoryStorage;
        let (mut recipient, _) = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let mut requests = Vec::new();
        for _ in 0..count {
            requests.push(recipient.new_request(None, None).await.unwrap());
        }
        requests
    }

    /// The tokens the faucet's sigil budget holds now.
    fn sigils_held(faucet: &Faucet) -> u64 {
        faucet
            .welcome_sigils
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .tokens(RecoveryInstant::now())
    }

    /// Spend every token the faucet's sigil budget holds.
    fn spend_sigils(faucet: &Faucet) {
        let mut bucket = faucet.welcome_sigils.as_ref().unwrap().lock().unwrap();
        while bucket.take(RecoveryInstant::now()) {}
    }

    /// The distinct sigils the faucet's payouts so far are on.
    async fn payout_sigils(faucet: &Faucet) -> usize {
        let wallet = faucet.wallet.lock().await;
        let sigils: HashSet<_> = wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Sent)
            .map(|t| t.nullifier)
            .collect();
        sigils.len()
    }

    /// Standalone welcome sigils: a burst of them at once, then one each
    /// `DAY / per_day`, never more than the burst held, and one given back
    /// is held again.
    #[test]
    fn the_sigil_bucket_refills_evenly_up_to_its_burst() {
        let start = RecoveryInstant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // 100 a day: one every 864 seconds.
        let mut bucket = SigilBucket::new(100, start);
        assert_eq!(bucket.tokens(start), WELCOME_SIGIL_BURST);
        for _ in 0..WELCOME_SIGIL_BURST {
            assert!(bucket.take(start));
        }
        assert!(!bucket.take(start));
        assert!(!bucket.take(at(863)));
        assert!(bucket.take(at(864)));
        assert!(!bucket.take(at(864)));
        // What accrues between whole tokens is kept: 1.5 then 0.5 more.
        assert!(bucket.take(at(864 + 1296)));
        assert!(!bucket.take(at(864 + 1296)));
        assert!(bucket.take(at(864 + 1728)));
        // A token given back is held again, never above the burst.
        bucket.give_back();
        assert_eq!(bucket.tokens(at(864 + 1728)), 1);
        // A long idle time fills it to the burst and no further.
        let later = at(864 + 1728 + 30 * DAY);
        assert_eq!(bucket.tokens(later), WELCOME_SIGIL_BURST);
        bucket.give_back();
        assert_eq!(bucket.tokens(later), WELCOME_SIGIL_BURST);
        for _ in 0..WELCOME_SIGIL_BURST {
            assert!(bucket.take(later));
        }
        assert!(!bucket.take(later));
        // A clock read out of order adds nothing.
        assert!(!bucket.take(start));
        assert!(!bucket.take(later));
        // One a day: one each day.
        let mut daily = SigilBucket::new(1, start);
        while daily.take(start) {}
        assert!(!daily.take(at(DAY - 1)));
        assert!(daily.take(at(DAY)));
    }

    /// Without `welcome_sigils_per_day` welcomes have no sigil budget: a
    /// welcome is paid on a sigil of its own as soon as it comes.
    #[tokio::test]
    async fn without_a_sigil_budget_a_welcome_is_paid_at_once() {
        let dir = std::env::temp_dir().join(format!("glass-sigils-unset-{}", std::process::id()));
        let (faucet, network) = offline_faucet(&dir).await;
        assert!(faucet.welcome_sigils.is_none());
        let [to] = <[_; 1]>::try_from(requests_of(network, 1).await).unwrap();
        faucet
            .queue_welcome_receipt(&to.encode().unwrap(), 0)
            .unwrap();
        faucet.pay_welcomes().await;
        let welcomes = faucet.welcomes.lock().unwrap();
        assert!(welcomes.queue.is_empty());
        assert_eq!(welcomes.paid, HashSet::from([to.mailbox().0]));
        drop(welcomes);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With the sigil budget spent, welcomes wait in the queue; once a
    /// token has accrued (a day over the rate), every welcome queued
    /// meanwhile goes out on the one sigil.
    #[tokio::test(start_paused = true)]
    async fn welcomes_wait_for_a_sigil_and_then_share_one() {
        let dir = std::env::temp_dir().join(format!("glass-sigils-wait-{}", std::process::id()));
        let (faucet, network) = offline_faucet_with(&dir, Some(100), 15).await;
        // The burst is there at the start: ten standalone sigils at once.
        assert_eq!(sigils_held(&faucet), WELCOME_SIGIL_BURST);
        spend_sigils(&faucet);
        let requests = requests_of(network, 3).await;
        for to in &requests {
            faucet
                .queue_welcome_receipt(&to.encode().unwrap(), 0)
                .unwrap();
        }
        faucet.pay_welcomes().await;
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 3);
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 0);
        assert_eq!(payout_sigils(&faucet).await, 0);
        // A second short of the next token: still waiting.
        let every = Duration::from_secs(DAY / 100);
        tokio::time::advance(every - Duration::from_secs(1)).await;
        faucet.pay_welcomes().await;
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 3);
        // The token accrues: all three on one sigil, which spends it.
        tokio::time::advance(Duration::from_secs(1)).await;
        faucet.pay_welcomes().await;
        {
            let welcomes = faucet.welcomes.lock().unwrap();
            assert!(welcomes.queue.is_empty());
            let paid: HashSet<_> = requests.iter().map(|to| to.mailbox().0).collect();
            assert_eq!(welcomes.paid, paid);
        }
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 15);
        assert_eq!(payout_sigils(&faucet).await, 1);
        assert_eq!(sigils_held(&faucet), 0);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A claim's sigil is published anyway: welcomes waiting for the sigil
    /// budget go out on it, spending none of it.
    #[tokio::test(start_paused = true)]
    async fn a_claims_sigil_carries_waiting_welcomes_without_spending_the_budget() {
        let dir = std::env::temp_dir().join(format!("glass-sigils-claim-{}", std::process::id()));
        let (faucet, network) = offline_faucet_with(&dir, Some(100), 20).await;
        spend_sigils(&faucet);
        let requests = requests_of(network, 3).await;
        for to in &requests[..2] {
            faucet
                .queue_welcome_receipt(&to.encode().unwrap(), 0)
                .unwrap();
        }
        let claim = Recipient {
            to: requests[2].clone(),
            amount: Some(Value(10)),
            destination: None,
            tell_sender: false,
            intent: None,
            attach_card: None,
            expect: None,
            require_unpaid: false,
            listed: None,
            note: None,
        };
        {
            let mut wallet = faucet.wallet.lock().await;
            // Made, though no publisher takes its sigil.
            let _ = faucet
                .pay_batch(&mut wallet, faucet.clock.today(), Some(claim))
                .await;
        }
        {
            let welcomes = faucet.welcomes.lock().unwrap();
            assert!(welcomes.queue.is_empty());
            let paid: HashSet<_> = requests.iter().map(|to| to.mailbox().0).collect();
            assert_eq!(welcomes.paid, paid);
        }
        assert_eq!(payout_sigils(&faucet).await, 1);
        assert_eq!(sigils_held(&faucet), 0);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The burst pays welcomes that come one by one each in a batch of its
    /// own, a sigil each on a network that lands them (this offline wallet
    /// keeps them for one), until it is spent; the next waits.
    #[tokio::test(start_paused = true)]
    async fn the_burst_pays_welcomes_at_once_and_the_next_waits() {
        let dir = std::env::temp_dir().join(format!("glass-sigils-burst-{}", std::process::id()));
        let burst = WELCOME_SIGIL_BURST as usize;
        let (faucet, network) = offline_faucet_with(&dir, Some(100), 5 * (burst as u64 + 1)).await;
        let requests = requests_of(network, burst + 1).await;
        for (n, to) in requests.iter().enumerate() {
            faucet
                .queue_welcome_receipt(&to.encode().unwrap(), 0)
                .unwrap();
            let made = faucet.wallet.lock().await.history().len();
            faucet.pay_welcomes().await;
            let paid = faucet.wallet.lock().await.history().len() - made;
            let queued = faucet.welcomes.lock().unwrap().queue.len();
            if n < burst {
                assert_eq!((paid, queued), (1, 0), "welcome {n}");
            } else {
                assert_eq!((paid, queued), (0, 1), "welcome {n}");
            }
        }
        assert_eq!(sigils_held(&faucet), 0);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A standalone welcome batch that makes no coin (here: a request the
    /// wallet refuses to pay) gives its token back.
    #[tokio::test(start_paused = true)]
    async fn a_welcome_batch_that_makes_no_coin_gives_its_sigil_back() {
        use glass_wallet::storage::MemoryStorage;
        let dir = std::env::temp_dir().join(format!("glass-sigils-back-{}", std::process::id()));
        let (faucet, network) = offline_faucet_with(&dir, Some(100), 10).await;
        let (mut recipient, _) = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        // It asks another amount than a welcome's.
        let refused = recipient.new_request(Some(Value(7)), None).await.unwrap();
        faucet
            .welcomes
            .lock()
            .unwrap()
            .queue
            .push_back((0, 0, refused));
        faucet.pay_welcomes().await;
        assert!(faucet.wallet.lock().await.history().is_empty());
        assert_eq!(sigils_held(&faucet), WELCOME_SIGIL_BURST);
        assert_eq!(faucet.welcome_spent.load(Ordering::Relaxed), 0);
        // So does one that cannot record what it pays.
        let to = recipient.new_request(None, None).await.unwrap();
        faucet
            .queue_welcome_receipt(&to.encode().unwrap(), 0)
            .unwrap();
        let welcomed = dir.join("wallet").join("welcomed.json");
        let _ = std::fs::remove_file(&welcomed);
        std::fs::create_dir_all(&welcomed).unwrap();
        faucet.pay_welcomes().await;
        assert!(faucet.wallet.lock().await.history().is_empty());
        assert_eq!(faucet.welcomes.lock().unwrap().queue.len(), 1);
        assert_eq!(sigils_held(&faucet), WELCOME_SIGIL_BURST);
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    async fn paid_welcome(dir: &std::path::Path) -> (Faucet, PaymentRequest) {
        use glass_wallet::storage::MemoryStorage;
        let (faucet, network) = offline_faucet(dir).await;
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        let (mut recipient, _) = WalletService::create_with_prover(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            prover,
        )
        .await
        .unwrap();
        let request = recipient.new_request(None, None).await.unwrap();
        {
            let mut wallet = faucet.wallet.lock().await;
            wallet
                .create_outgoing_coin(&request, Value(5))
                .await
                .unwrap();
            assert!(wallet.record_delivery(0, true).await.is_err());
            faucet.welcomes.lock().unwrap().record_paid(&wallet, 0);
        }
        (faucet, request)
    }

    #[tokio::test]
    async fn the_welcome_asked_the_lowest_level_is_paid_first() {
        use glass_wallet::storage::MemoryStorage;
        let dir = std::env::temp_dir().join(format!("glass-welcome-level-{}", std::process::id()));
        let (faucet, network) = offline_faucet(&dir).await;
        // Its wallet holds one welcome, so a batch pays one; three may queue.
        faucet.balance.store(15, Ordering::SeqCst);
        let (mut recipient, _) = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let mut mailboxes = Vec::new();
        for level in [5, 2, 0] {
            let request = recipient.new_request(None, None).await.unwrap();
            mailboxes.push(request.mailbox().0);
            faucet
                .queue_welcome_receipt(&request.encode().unwrap(), level)
                .unwrap();
        }
        // The payout is made, though no publisher takes its sigil.
        faucet.pay_welcomes().await;
        {
            let welcomes = faucet.welcomes.lock().unwrap();
            assert_eq!(welcomes.paid, HashSet::from([mailboxes[2]]));
            let left: Vec<_> = welcomes
                .queue
                .iter()
                .map(|(_, _, to)| to.mailbox().0)
                .collect();
            assert_eq!(left, [mailboxes[1], mailboxes[0]]);
            assert_eq!(welcomes.queued, HashSet::from([mailboxes[0], mailboxes[1]]));
        }
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn welcome_status_says_whether_a_welcome_is_queued() {
        use glass_wallet::storage::MemoryStorage;
        let dir = std::env::temp_dir().join(format!("glass-welcome-queued-{}", std::process::id()));
        let (faucet, network) = offline_faucet(&dir).await;
        faucet.balance.store(15, Ordering::SeqCst);
        let (mut recipient, _) = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let unknown = recipient.new_request(None, None).await.unwrap();
        let unknown = unknown.encode().unwrap();
        let to = recipient.new_request(None, None).await.unwrap();
        let to = to.encode().unwrap();
        let none = WelcomeTargets {
            payment_coins: Some(Vec::new()),
            queued: false,
        };
        assert_eq!(faucet.welcome_targets(&to), Ok(none.clone()));
        faucet.queue_welcome_receipt(&to, 0).unwrap();
        assert_eq!(
            faucet.welcome_targets(&to),
            Ok(WelcomeTargets {
                payment_coins: Some(Vec::new()),
                queued: true,
            }),
            "a welcome waiting for a batch reads as queued"
        );
        assert_eq!(faucet.welcome_targets(&unknown), Ok(none.clone()));
        faucet.pay_welcomes().await;
        let paid = faucet.welcome_targets(&to).unwrap();
        assert!(!paid.queued, "a paid welcome is no longer queued");
        assert_eq!(paid.payment_coins.map(|coins| coins.len()), Some(1));
        assert_eq!(faucet.welcome_targets(&unknown), Ok(none));
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_request_under_another_key_does_not_reach_a_paid_welcome() {
        use glass_core::resource::id::PrivateKey;
        use rand::SeedableRng;
        let dir = std::env::temp_dir().join(format!("glass-welcome-key-{}", std::process::id()));
        let (faucet, paid) = paid_welcome(&dir).await;
        // Anyone can name the address a coin pays, under a key of their own.
        let key = PrivateKey::random(&mut rand::rngs::StdRng::seed_from_u64(7));
        let mut impostor = paid.clone();
        impostor.opening.key = key.derive_pubkey();
        let impostor = impostor.signed(&key).unwrap().encode().unwrap();
        assert_eq!(
            faucet.welcome_targets(&impostor),
            Ok(WelcomeTargets {
                payment_coins: Some(Vec::new()),
                queued: false,
            }),
            "another key's request must not read the paid welcome's coins"
        );
        assert_eq!(
            faucet.queue_welcome_status(&impostor),
            Ok((1, WelcomeStatus::New)),
            "another key's request is a welcome of its own, not the paid one"
        );
        assert_eq!(
            faucet.queue_welcome_status(&paid.encode().unwrap()),
            Ok((0, WelcomeStatus::Pending))
        );
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn proof_preparation_failures_are_bounded_without_spending_upload_budget() {
        let dir = std::env::temp_dir().join(format!("glass-proof-retry-{}", std::process::id()));
        let (faucet, request) = paid_welcome(&dir).await;
        // The coin exists but cannot be proven until it is finalized. There
        // is no upload to fail and no DeliveryFailed status to rescue it.
        // Its first delivery is still under way, so the retry is pending.
        assert_eq!(
            faucet.queue_welcome_status(&request.encode().unwrap()),
            Ok((0, WelcomeStatus::Pending))
        );
        tokio::time::timeout(Duration::from_millis(100), faucet.delivery_due.notified())
            .await
            .unwrap();
        faucet.welcomes.lock().unwrap().recovery_progress.insert(
            request.mailbox().0,
            RecoveryProgress::new(DeliveryBatch::new([0])),
        );
        faucet.deliver_pending().await;
        assert!(
            faucet
                .welcomes
                .lock()
                .unwrap()
                .redeliver
                .contains_key(&request.mailbox().0)
        );
        for n in 0..16 {
            faucet
                .welcomes
                .lock()
                .unwrap()
                .request_recovery([n; 32])
                .unwrap();
            faucet.deliver_pending().await;
            assert_eq!(
                faucet.welcomes.lock().unwrap().recovery_progress[&request.mailbox().0]
                    .upload_rounds,
                0,
                "unrelated wake-ups must not spend this recovery's attempts"
            );
        }
        tokio::time::advance(POLL).await;
        {
            let mut welcomes = faucet.welcomes.lock().unwrap();
            assert_eq!(
                welcomes.recovery_progress[&request.mailbox().0].preparation_failures,
                1
            );
            assert!(
                !welcomes.has_ready_recovery(),
                "a preparation-only retry must not throttle normal delivery even when due"
            );
        }
        faucet.deliver_pending().await;
        assert!(
            faucet
                .welcomes
                .lock()
                .unwrap()
                .redeliver
                .contains_key(&request.mailbox().0)
        );
        for _ in 2..12 {
            tokio::time::advance(POLL).await;
            faucet.deliver_pending().await;
        }
        let welcomes = faucet.welcomes.lock().unwrap();
        assert!(
            welcomes.redeliver.is_empty(),
            "twelve preparation failures release admission capacity"
        );
        assert!(
            !welcomes
                .recovery_progress
                .contains_key(&request.mailbox().0)
        );
        assert!(!welcomes.recovery_started.contains_key(&request.mailbox().0));
        drop(welcomes);
        assert_eq!(
            faucet.queue_welcome_status(&request.encode().unwrap()),
            Ok((0, WelcomeStatus::Pending)),
            "an undelivered payment stays pending after recovery gives up"
        );
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn campaign_days_and_sign_in_grace_follow_the_configured_hour() {
        use glass_wallet::faucet_tokens::REQUEST_LEN;
        let mut section = FaucetSection {
            campaign_start: Some("2026-12-18".into()),
            ..Default::default()
        };
        let start = day_of_date("2026-12-18").unwrap();
        let midnight = u64::from(start) * DAY;
        assert_eq!(CampaignClock::new(&section).unwrap().at(midnight), midnight);
        section.campaign_start_hour_utc = Some(8);
        let clock = CampaignClock::new(&section).unwrap();
        let campaign = Campaign { start, days: 7 };
        for day in 0..=7 {
            let boundary = midnight + 8 * 3600 + u64::from(day) * DAY;
            let before = tokens::day_of(clock.at(boundary - 1));
            let after = tokens::day_of(clock.at(boundary));
            assert_eq!((before, after), (start + day - 1, start + day));
            assert_eq!(campaign.runs(before), day != 0);
            assert_eq!(campaign.runs(after), day != 7);
        }
        let second = midnight + DAY + 8 * 3600;
        let requests = hex::encode(vec![0; 7 * REQUEST_LEN]);
        let sign_in = |time| Faucet::sign_in(&requests, start, clock.at(time), &campaign);
        assert!(sign_in(second + FIRST_GRACE.as_secs() - 1).is_some());
        assert!(sign_in(second + FIRST_GRACE.as_secs()).is_none());
        section.campaign_start_hour_utc = Some(24);
        assert!(CampaignClock::new(&section).is_err());
    }

    #[test]
    fn a_sign_in_names_today_or_yesterday_only_just_after_midnight() {
        use glass_wallet::faucet_tokens::REQUEST_LEN;
        // 2026-11-14, the campaign's second day.
        let today = 20_771;
        let campaign = Campaign {
            start: today - 1,
            days: 14,
        };
        let midnight = u64::from(today) * DAY;
        // The first token's request and one for each day after `first`.
        let asked = |first: u32| hex::encode(vec![0; (today + 13 - first) as usize * REQUEST_LEN]);
        let taken = |first: u32, now: u64| Faucet::sign_in(&asked(first), first, now, &campaign);
        let grace = FIRST_GRACE.as_secs();
        // Today at any hour.
        for now in [midnight, midnight + DAY / 2, midnight + DAY - 1] {
            assert!(taken(today, now).is_some());
            assert!(taken(today + 1, now).is_none());
            assert!(taken(today - 2, now).is_none());
        }
        // Yesterday while a sign-in begun before midnight can still be
        // under way, and not after: at noon it would be signed today's
        // token along with the first, a day's amount more than a sign-in
        // today gets.
        assert!(taken(today - 1, midnight).is_some());
        assert!(taken(today - 1, midnight + grace - 1).is_some());
        assert!(taken(today - 1, midnight + grace).is_none());
        assert!(taken(today - 1, midnight + DAY / 2).is_none());
        assert!(taken(today - 1, midnight + DAY - 1).is_none());
        // Yesterday is a campaign day or it is no sign-in at all.
        let first_day = u64::from(campaign.start) * DAY;
        assert!(taken(campaign.start - 1, first_day).is_none());
    }

    fn login(provider: &'static str, expires: Instant) -> Login {
        Login {
            provider,
            kind: LoginKind::Faucet {
                requests: Vec::new(),
                first: 0,
                names: false,
                start: SignInStart::new(None, &HeaderMap::new(), Instant::now()),
            },
            verifier: PkceCodeVerifier::new("v".repeat(43)),
            expires,
        }
    }

    #[test]
    fn a_login_is_taken_once_and_not_after_it_expires() {
        let start = Instant::now();
        let mut logins = Logins::default();
        logins.insert("a".into(), login("github", start + LOGIN_TTL), start);
        logins.insert("b".into(), login("github", start + LOGIN_TTL), start);
        assert!(logins.take("unknown", start).is_none());
        assert!(logins.take("a", start).is_some());
        assert!(logins.take("a", start).is_none());
        assert!(logins.take("b", start + LOGIN_TTL).is_none());
    }

    #[test]
    fn logins_are_bounded_by_dropping_the_oldest() {
        let start = Instant::now();
        let mut logins = Logins::default();
        let expires = |i: usize| start + LOGIN_TTL + Duration::from_millis(i as u64);
        for i in 0..MAX_LOGINS {
            logins.insert(i.to_string(), login("x", expires(i)), start);
        }
        logins.insert("one more".into(), login("x", expires(MAX_LOGINS)), start);
        assert_eq!(logins.0.len(), MAX_LOGINS);
        assert!(logins.take("0", start).is_none());
        assert!(logins.take("1", start).is_some());
        assert!(logins.take("one more", start).is_some());
        // Expired ones make room.
        let later = start + LOGIN_TTL * 2;
        logins.insert("later".into(), login("x", later + LOGIN_TTL), later);
        assert_eq!(logins.0.len(), 1);
    }
}
