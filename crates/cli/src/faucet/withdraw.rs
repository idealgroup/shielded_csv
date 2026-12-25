//! The withdrawal sign-in: the service whose signed passes
//! ([`glass_node::pass`]) a bridge's gate issues withdrawal tokens for.
//!
//! ```text
//! GET /withdraw/login/{provider}?code=C   to the provider's login; C is the wallet's post code
//! GET /callback/{provider}?code&state     back to the app with #withdraw=<outcome>&provider=..
//! ```
//!
//! It uses the faucet's X and GitHub logins and needs no campaign. A
//! sign-in is judged in order:
//!
//! - an account made on or after the cutoff date, or undated, is `young`;
//! - a GitHub account must be an *existing user*, one enrolled in the ended
//!   campaign whose records the operator kept ([`Prior`]), else `unknown`;
//! - an account that does not meet its provider's minimums is `inactive`,
//!   and one whose counts cannot be read `failed`: unlike a campaign's, a
//!   count that is missing never passes;
//! - an account that is no existing user waits `wait_days` from the first
//!   sign-in that got this far, or from its enrolment in a campaign run
//!   beside the service, if earlier ([`FirstSeen`]);
//! - any other gets a pass.
//!
//! Every sign-in is also scored by rules ([`History::score`]), whatever its
//! outcome. One with `hold_at` points flags its account for good
//! ([`Flagged`]): each pass the account gets from then on names the rules
//! that flagged it, and any that hit this time, and the bridge holds the
//! account for its operator. Signing in again more cleanly clears nothing.
//!
//! The rules are heuristics: they raise what farming costs and pick out
//! sign-ins for a person to look at. They prove nothing about who is behind
//! an account, and a farm that spreads its sign-ins over networks, browsers
//! and time escapes those that compare sign-ins.
//!
//! Under `<data_dir>/withdrawals/`, apart from the campaign's records and
//! never deleted with them: `account.key`, 32 random bytes that key the
//! `account` a pass names, `first-seen.json`, when each waiting account was
//! first seen, and `flagged.json`, which rules flagged an account and since
//! when, both by that key. The history the rules compare with is in memory
//! only, so a restart forgets it.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use oauth2::{AccessToken, PkceCodeChallenge, PkceCodeVerifier};
use serde::{Deserialize, Serialize};

use glass_core::date::{date_of_day, day_of_date};
use glass_core::resource::id::PrivateKey;
use glass_node::config::{FaucetSection, WithdrawalRules, WithdrawalsGithubSection};
use glass_node::pass::{MAX_HOLD_RULES, Pass, Provider as PassProvider};
use glass_wallet::faucet_tokens::DAY;
use glass_wallet::storage::{FileStorage, Storage};

use super::tokens::{self, Issued, Secret};
use super::{
    Account, CallbackQuery, Contributed, Faucet, LOGIN_TTL, Login, LoginKind, PROVIDERS, Peer,
    Provider, SignInOrigin, SignInStart, client_address, key_values, known, network_of, now,
    numeric_id, refuse_other_site,
};

/// What a withdrawal sign-in's OAuth state starts with, before its login's
/// name and a dot: as [`super::NAMES_STATE`], it only chooses how a callback
/// whose login is gone says so.
pub(super) const STATE: &str = "withdraw.";
/// How long a pass is good for, in seconds.
const PASS_TTL: u64 = 600;
const WAIT_DAYS: u32 = 7;
/// The least time a sign-in stays in the history, and the most it holds.
const HISTORY_SECS: u64 = 3600;
const MAX_HISTORY: usize = 10_000;
/// How often the address lists' file is looked at for a change.
const INTEL_RECHECK: Duration = Duration::from_secs(60);

/// How a withdrawal sign-in ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The signed pass.
    Pass(String),
    /// A pass is given from this Unix time on.
    Wait(u64),
    Young,
    Inactive,
    /// A GitHub account the prior campaign did not enrol.
    Unknown,
    Denied,
    Failed,
    Expired,
}

impl Outcome {
    fn code(&self) -> &'static str {
        match self {
            Outcome::Pass(_) => "pass",
            Outcome::Wait(_) => "wait",
            Outcome::Young => "young",
            Outcome::Inactive => "inactive",
            Outcome::Unknown => "unknown",
            Outcome::Denied => "denied",
            Outcome::Failed => "failed",
            Outcome::Expired => "expired",
        }
    }
}

/// `/status`'s `withdrawals`.
#[derive(Serialize)]
pub(super) struct WithdrawalsStatus {
    providers: Vec<&'static str>,
    wait_days: u32,
}

/// Whether X's user info shows the default picture or an empty bio; `None`
/// when it gives neither.
pub(super) fn blank_x_profile(info: &serde_json::Value) -> Option<bool> {
    let text = |at: &str| info.pointer(at).and_then(serde_json::Value::as_str);
    let bio = text("/data/description").map(|bio| bio.trim().is_empty());
    let picture = text("/data/profile_image_url").map(|url| url.contains("default_profile_images"));
    match (bio, picture) {
        (None, None) => None,
        _ => Some(bio == Some(true) || picture == Some(true)),
    }
}

// The service's records.

/// Who enrolled in an ended campaign: the operator's copy of its records,
/// read once at start and never written.
struct Prior {
    secret: Secret,
    issued: Issued,
}

impl Prior {
    fn read(dir: &FilePath) -> anyhow::Result<Self> {
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path).with_context(|| {
                format!(
                    "reading [faucet.withdrawals] prior_records {}",
                    path.display()
                )
            })
        };
        let secret = Secret::from_bytes(read("tokens.key")?)
            .context("reading [faucet.withdrawals] prior_records tokens.key")?;
        let issued = serde_json::from_slice(&read("issued.json")?)
            .context("reading [faucet.withdrawals] prior_records issued.json")?;
        Ok(Self { secret, issued })
    }

    fn enrolled(&self, provider: &str, id: &str) -> bool {
        self.issued
            .enrolled_as(&tokens::nullifier(&self.secret, provider, id))
    }
}

/// What `first-seen.json` holds: each account key's first sign-in, in Unix
/// seconds.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Seen {
    accounts: BTreeMap<String, u64>,
}

/// When each account was first seen, which its wait runs from.
struct FirstSeen {
    file: FileStorage,
    seen: tokio::sync::Mutex<Seen>,
}

impl FirstSeen {
    async fn open(path: PathBuf) -> anyhow::Result<Self> {
        let file = FileStorage::open(path)?;
        let seen = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .context("reading when withdrawal accounts were first seen")?,
            None => {
                let seen = Seen::default();
                Self::save(&file, &seen).await?;
                seen
            }
        };
        Ok(Self {
            file,
            seen: tokio::sync::Mutex::new(seen),
        })
    }

    async fn save(file: &FileStorage, seen: &Seen) -> anyhow::Result<()> {
        file.save(&serde_json::to_vec(seen)?)
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("recording when a withdrawal account was first seen")
    }

    /// Record that `account` was seen at `at`, unless it was before: when it
    /// was first seen. Written out before it counts.
    async fn mark(&self, account: &str, at: u64) -> anyhow::Result<u64> {
        let mut seen = self.seen.lock().await;
        let before = seen.accounts.get(account).copied();
        if let Some(first) = before.filter(|first| *first <= at) {
            return Ok(first);
        }
        seen.accounts.insert(account.to_owned(), at);
        if let Err(e) = Self::save(&self.file, &seen).await {
            match before {
                Some(first) => seen.accounts.insert(account.to_owned(), first),
                None => seen.accounts.remove(account),
            };
            return Err(e);
        }
        Ok(at)
    }
}

/// The rules that flagged an account, in the order they first did, and when
/// the first did, in Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Flag {
    first: u64,
    rules: Vec<String>,
}

/// What `flagged.json` holds, by account key.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Flags {
    accounts: BTreeMap<String, Flag>,
    /// A flag is not written out yet: a save failed.
    #[serde(skip)]
    unsaved: bool,
}

/// The accounts a sign-in flagged. Nothing here clears one: the bridge's
/// operator releases or rejects the account there.
struct Flagged {
    file: FileStorage,
    flags: tokio::sync::Mutex<Flags>,
}

impl Flagged {
    async fn open(path: PathBuf) -> anyhow::Result<Self> {
        let file = FileStorage::open(path)?;
        let flags = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => {
                let flags: Flags = serde_json::from_slice(&bytes)
                    .context("reading the flagged withdrawal accounts")?;
                anyhow::ensure!(
                    flags.accounts.values().all(|flag| !flag.rules.is_empty()),
                    "a flagged withdrawal account names no rule"
                );
                flags
            }
            None => {
                let flags = Flags::default();
                Self::save(&file, &flags).await?;
                flags
            }
        };
        Ok(Self {
            file,
            flags: tokio::sync::Mutex::new(flags),
        })
    }

    async fn save(file: &FileStorage, flags: &Flags) -> anyhow::Result<()> {
        file.save(&serde_json::to_vec(flags)?)
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("recording a flagged withdrawal account")
    }

    /// Add `rules` (none, when the sign-in at `at` flags nothing) to those
    /// that flagged `account`: all of them, once written out. A flag that
    /// could not be written stays in memory, and every call fails until it
    /// is, so no pass without it is given meanwhile.
    async fn note(
        &self,
        account: &str,
        rules: &[&'static str],
        at: u64,
    ) -> anyhow::Result<Vec<String>> {
        let mut flags = self.flags.lock().await;
        for rule in rules {
            let flag = flags.accounts.entry(account.to_owned());
            let flag = flag.or_insert_with(|| Flag {
                first: at,
                rules: Vec::new(),
            });
            if !flag.rules.iter().any(|known| known == rule) {
                flag.rules.push(rule.to_string());
                flags.unsaved = true;
            }
        }
        if flags.unsaved {
            Self::save(&self.file, &flags).await?;
            flags.unsaved = false;
        }
        let flag = flags.accounts.get(account);
        Ok(flag.map_or_else(Vec::new, |flag| flag.rules.clone()))
    }
}

/// The `hold` of a pass: nothing for an account never `flagged`, else the
/// rules that flagged it and those that `hit` this time.
fn hold(flagged: &[String], hit: &[&'static str]) -> Vec<String> {
    if flagged.is_empty() {
        return Vec::new();
    }
    let new = hit
        .iter()
        .filter(|rule| !flagged.iter().any(|f| f == *rule));
    let all = flagged.iter().cloned().chain(new.map(|r| r.to_string()));
    all.take(MAX_HOLD_RULES).collect()
}

// The rules.

/// What the rules read of one sign-in. A rule whose input is `None` does
/// not hit.
#[derive(Debug, Clone)]
struct SignIn {
    provider: PassProvider,
    /// The pass's account key.
    account: String,
    /// Unix seconds.
    at: u64,
    network: Option<String>,
    /// The fingerprints of its `User-Agent` and `Accept-Language`.
    browser: Option<([u8; 4], [u8; 4])>,
    /// Whether its address is a hosting provider's, a VPN's or a Tor exit.
    hosting: bool,
    /// Whole seconds from the login's start to its callback.
    secs: u64,
    /// The day the account was made.
    created: Option<u32>,
    handle: Option<String>,
    followers: Option<u64>,
    following: Option<u64>,
    listed: Option<u64>,
    likes: Option<u64>,
    posts: Option<u64>,
    blank: Option<bool>,
}

/// The points a sign-in got and the rules that gave them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Score {
    points: u32,
    rules: Vec<&'static str>,
}

impl Score {
    fn add(&mut self, rule: &'static str, points: u32, hit: bool) {
        if hit {
            self.points += points;
            self.rules.push(rule);
        }
    }

    /// The rules that flag the account: those that hit, once their points
    /// reach `hold_at`.
    fn flags(&self, hold_at: u32) -> &[&'static str] {
        match self.points >= hold_at {
            true => &self.rules,
            false => &[],
        }
    }
}

/// Whether `handle` is ASCII letters followed by at least `digits` digits.
fn generated(handle: &str, digits: usize) -> bool {
    let letters = handle.trim_end_matches(|c: char| c.is_ascii_digit());
    !letters.is_empty()
        && letters.bytes().all(|b| b.is_ascii_alphabetic())
        && handle.len() - letters.len() >= digits
}

/// The withdrawal sign-ins of the last hour or longer
/// ([`History::keep`]), oldest first. In memory only.
#[derive(Default)]
struct History(VecDeque<SignIn>);

impl History {
    /// How long a sign-in is kept: as long as any rule looks back, and at
    /// least an hour.
    fn keep(rules: &WithdrawalRules) -> u64 {
        [
            rules.network_minutes,
            rules.browser_minutes,
            rules.stock_minutes,
        ]
        .into_iter()
        .map(|minutes| minutes.saturating_mul(60))
        .fold(HISTORY_SECS, u64::max)
    }

    /// Score `sign_in` against the sign-ins before it, then remember it.
    fn score(&mut self, sign_in: SignIn, rules: &WithdrawalRules) -> Score {
        let oldest = sign_in.at.saturating_sub(Self::keep(rules));
        self.0.retain(|earlier| earlier.at >= oldest);
        let mut score = self.runs(&sign_in, rules);
        profile(&sign_in, rules, &mut score);
        if self.0.len() >= MAX_HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(sign_in);
        score
    }

    /// The rules on how sign-ins arrive. Only other accounts' count.
    fn runs(&self, new: &SignIn, rules: &WithdrawalRules) -> Score {
        let since = |minutes: u64| new.at.saturating_sub(minutes.saturating_mul(60));
        let others = |minutes: u64, alike: &dyn Fn(&SignIn) -> bool| {
            self.0
                .iter()
                .filter(|s| s.account != new.account && s.at >= since(minutes) && alike(s))
                .map(|s| s.account.as_str())
                .collect::<HashSet<_>>()
                .len()
        };
        let mut score = Score::default();
        score.add(
            "same-network",
            2,
            new.network.is_some()
                && others(rules.network_minutes, &|s| s.network == new.network)
                    >= rules.network_accounts,
        );
        score.add(
            "same-browser",
            2,
            new.browser.is_some()
                && others(rules.browser_minutes, &|s| s.browser == new.browser)
                    >= rules.browser_accounts,
        );
        let last = self.0.iter().rfind(|s| s.account != new.account);
        score.add(
            "sorted-stock",
            2,
            last.is_some_and(|last| {
                last.at >= since(rules.stock_minutes)
                    && matches!((last.created, new.created), (Some(a), Some(b))
                        if a.abs_diff(b) <= rules.stock_days)
            }),
        );
        score.add("hosting-network", 1, new.hosting);
        score.add("too-fast", 1, new.secs < rules.fast_seconds);
        score
    }
}

/// The rules on what the account looks like, one point each.
fn profile(new: &SignIn, rules: &WithdrawalRules, score: &mut Score) {
    let x = new.provider == PassProvider::X;
    let few = match new.provider {
        PassProvider::X => rules.few_followers_x,
        PassProvider::Github => rules.few_followers_github,
    };
    score.add("few-followers", 1, new.followers.is_some_and(|n| n < few));
    score.add(
        "lopsided",
        1,
        x && matches!((new.following, new.followers), (Some(following), Some(followers))
            if following >= rules.lopsided_following
                && following > followers.saturating_mul(rules.lopsided_ratio)),
    );
    score.add(
        "no-engagement",
        1,
        x && new.likes.is_some_and(|n| n < rules.engagement_likes) && new.listed == Some(0),
    );
    let today = tokens::day_of(new.at);
    score.add(
        "dormant",
        1,
        x && new.posts.is_some_and(|n| n < rules.dormant_posts)
            && new
                .created
                .is_some_and(|day| today.saturating_sub(day) > rules.dormant_days),
    );
    score.add("empty-profile", 1, new.blank == Some(true));
    score.add(
        "generated-handle",
        1,
        new.handle
            .as_deref()
            .is_some_and(|handle| generated(handle, rules.handle_digits)),
    );
}

// Address lists.

/// The ranges of one address family in the file `web/ip-intel-update.mjs`
/// writes, each list sorted by start.
#[derive(Default)]
struct Ranges {
    /// Network operators' (`a` lines): start, end, and the mark `1` for a
    /// hosting or VPN provider, `x` for one never flagged, else `0`.
    operators: Vec<(u128, u128, char)>,
    /// VPN ranges and Tor exits (`f` lines).
    flagged: Vec<(u128, u128)>,
}

/// Which addresses are a hosting provider's, a VPN's or a Tor exit, as the
/// web app's `ip-intel.js` reads the same file.
#[derive(Default)]
struct Intel {
    v4: Ranges,
    v6: Ranges,
}

impl Intel {
    /// `a 4|6 start end asn 0|1|x` and `f 4|6 start end` lines, addresses as
    /// decimal numbers for IPv4 and hex ones for IPv6. Other lines are
    /// passed over; one of these two kinds that does not parse is an error.
    fn parse(text: &str) -> anyhow::Result<Self> {
        let mut intel = Self::default();
        for (at, line) in text.lines().enumerate() {
            let fields: Vec<_> = line.split(' ').collect();
            let (kind, family) = (fields[0], fields.get(1).copied());
            let (ranges, radix) = match (kind, family) {
                ("a" | "f", Some("4")) => (&mut intel.v4, 10),
                ("a" | "f", Some("6")) => (&mut intel.v6, 16),
                _ => continue,
            };
            let number = |i: usize| u128::from_str_radix(fields.get(i)?, radix).ok();
            let mark = fields.get(5).and_then(|mark| mark.chars().next());
            match (number(2), number(3), kind, mark) {
                (Some(start), Some(end), "f", _) => ranges.flagged.push((start, end)),
                (Some(start), Some(end), _, Some(mark)) => {
                    ranges.operators.push((start, end, mark))
                }
                _ => anyhow::bail!("line {} is not an address range", at + 1),
            }
        }
        for ranges in [&mut intel.v4, &mut intel.v6] {
            ranges.operators.sort_unstable();
            ranges.flagged.sort_unstable();
        }
        Ok(intel)
    }

    fn flagged(&self, addr: IpAddr) -> bool {
        let (ranges, n) = match addr.to_canonical() {
            IpAddr::V4(v4) => (&self.v4, u128::from(u32::from(v4))),
            IpAddr::V6(v6) => (&self.v6, u128::from(v6)),
        };
        let after = ranges.operators.partition_point(|range| range.0 <= n);
        let mark = after
            .checked_sub(1)
            .map(|i| ranges.operators[i])
            .filter(|range| range.1 >= n)
            .map(|range| range.2);
        let after = ranges.flagged.partition_point(|range| range.0 <= n);
        let listed = after
            .checked_sub(1)
            .is_some_and(|i| ranges.flagged[i].1 >= n);
        mark != Some('x') && (mark == Some('1') || listed)
    }
}

/// The lists in the file at `path`, read again when it changes. While it
/// cannot be read, what was last read stands; nothing at first.
struct IntelFile {
    path: PathBuf,
    state: std::sync::Mutex<IntelState>,
}

#[derive(Default)]
struct IntelState {
    checked: Option<Instant>,
    /// When the file was changed, as last looked at; `None` when it could
    /// not be.
    changed: Option<SystemTime>,
    intel: Intel,
}

impl IntelFile {
    fn open(path: PathBuf) -> Self {
        Self {
            path,
            state: Default::default(),
        }
    }

    fn flagged(&self, addr: IpAddr, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        let first = state.checked.is_none();
        if state
            .checked
            .is_none_or(|checked| now.saturating_duration_since(checked) >= INTEL_RECHECK)
        {
            state.checked = Some(now);
            match std::fs::metadata(&self.path).and_then(|file| file.modified()) {
                Ok(changed) if state.changed == Some(changed) => {}
                Ok(changed) => {
                    state.changed = Some(changed);
                    match std::fs::read_to_string(&self.path)
                        .map_err(anyhow::Error::from)
                        .and_then(|text| Intel::parse(&text))
                    {
                        Ok(intel) => state.intel = intel,
                        Err(e) => eprintln!(
                            "faucet: the address lists {} are left as last read: {e:#}",
                            self.path.display()
                        ),
                    }
                }
                Err(e) => {
                    if first || state.changed.take().is_some() {
                        eprintln!(
                            "faucet: cannot read the address lists {}: {e}",
                            self.path.display()
                        );
                    }
                }
            }
        }
        state.intel.flagged(addr)
    }
}

// The service.

/// The service's configuration, checked, before anything of its is opened.
pub(super) struct Prepared {
    issuer: String,
    audience: String,
    epoch: String,
    key: PrivateKey,
    providers: Vec<&'static str>,
    wait_days: u32,
    /// The day an account must have been made before.
    cutoff: Option<u32>,
    github: WithdrawalsGithubSection,
    graphql_url: String,
    rules: WithdrawalRules,
    intel: Option<IntelFile>,
    prior: Option<Prior>,
}

/// The withdrawal sign-in service.
pub(super) struct Withdrawals {
    config: Prepared,
    /// Keys the `account` a pass names.
    secret: Secret,
    first_seen: FirstSeen,
    flagged: Flagged,
    history: std::sync::Mutex<History>,
}

impl Prepared {
    /// The service `[faucet.withdrawals]` configures, if it is on, for a
    /// faucet at `url` with the logins `configured`. The key of its passes
    /// is only ever shown as the public one.
    pub(super) fn read(
        faucet: &FaucetSection,
        url: &str,
        configured: &[Provider],
        data_dir: &FilePath,
    ) -> anyhow::Result<Option<Self>> {
        let section = &faucet.withdrawals;
        let (audience, epoch) = match (&section.audience, &section.epoch) {
            (Some(audience), Some(epoch)) => (audience.clone(), epoch.clone()),
            (None, None) => return Ok(None),
            _ => anyhow::bail!("[faucet.withdrawals] needs both audience and epoch"),
        };
        const KEY: &str = "GLASS_FAUCET_WITHDRAWALS_KEY";
        let key = section
            .key
            .clone()
            .or_else(|| std::env::var(KEY).ok())
            .with_context(|| format!("[faucet.withdrawals] key, or {KEY}, is required"))?;
        let key = hex::decode(key.trim())
            .ok()
            .and_then(|bytes| secp256k1::SecretKey::from_slice(&bytes).ok())
            .with_context(|| {
                format!("[faucet.withdrawals] key, or {KEY}, is not a private key: 32 bytes of hex")
            })?;
        let prior = match &section.prior_records {
            Some(dir) => {
                // The faucet deletes its own when their campaign ends.
                let live = data_dir.join("wallet").canonicalize().ok();
                anyhow::ensure!(
                    live.is_none() || dir.canonicalize().ok() != live,
                    "[faucet.withdrawals] prior_records must be a copy, not the faucet's own \
                     records, which it deletes when their campaign ends"
                );
                Some(Prior::read(dir)?)
            }
            None => None,
        };
        let name = |provider: PassProvider| match provider {
            PassProvider::X => "x",
            PassProvider::Github => "github",
        };
        let offered = |name: &str| configured.iter().any(|p| p.name == name);
        let providers: Vec<_> = match &section.providers {
            Some(providers) => {
                for provider in providers {
                    anyhow::ensure!(
                        offered(name(*provider)),
                        "[faucet.withdrawals] providers names {provider}, whose login is not \
                         configured in [faucet.{provider}]"
                    );
                }
                anyhow::ensure!(
                    prior.is_some() || !providers.contains(&PassProvider::Github),
                    "[faucet.withdrawals] providers names github, which needs prior_records: \
                     only accounts an earlier campaign enrolled are taken"
                );
                providers.iter().map(|p| name(*p)).collect()
            }
            None => configured
                .iter()
                .map(|p| p.name)
                .filter(|name| *name != "github" || prior.is_some())
                .collect(),
        };
        anyhow::ensure!(
            !providers.is_empty(),
            "[faucet.withdrawals] has no login to offer: configure [faucet.x], or \
             [faucet.github] with prior_records"
        );
        let cutoff = match section
            .created_before
            .as_ref()
            .or(faucet.created_before.as_ref())
        {
            Some(date) => Some(day_of_date(date).with_context(|| {
                format!("[faucet.withdrawals] created_before {date:?} is not a date")
            })?),
            None => None,
        };
        let github = section.github.clone();
        anyhow::ensure!(
            cutoff.is_some()
                || (github.min_prior_contributions.is_none()
                    && github.min_recent_contributions.is_none()),
            "[faucet.withdrawals.github] min_prior_contributions and min_recent_contributions \
             need created_before: they count contributions dated before that day"
        );
        anyhow::ensure!(
            section.rules.hold_at > 0,
            "[faucet.withdrawals.rules] hold_at must be above 0"
        );
        let default_graphql = PROVIDERS.iter().find_map(|p| p.graphql_url);
        Ok(Some(Self {
            issuer: url.to_owned(),
            audience,
            epoch,
            key: PrivateKey(key),
            providers,
            wait_days: section.wait_days.unwrap_or(WAIT_DAYS),
            cutoff,
            github,
            graphql_url: faucet
                .github
                .graphql_url
                .clone()
                .or(default_graphql.map(str::to_owned))
                .context("no GraphQL endpoint")?,
            rules: section.rules.clone(),
            intel: section.ip_intel.clone().map(IntelFile::open),
            prior,
        }))
    }

    /// Whether there are records of an earlier campaign.
    pub(super) fn has_prior(&self) -> bool {
        self.prior.is_some()
    }

    /// Open the service's own records under `data_dir`, making them at the
    /// first start.
    pub(super) async fn open(self, data_dir: &FilePath) -> anyhow::Result<Withdrawals> {
        let dir = data_dir.join("withdrawals");
        let key = dir.join("account.key");
        let seen = dir.join("first-seen.json");
        let flagged = dir.join("flagged.json");
        // The key is made first, so a record without it is one that lost it.
        let exists = |path: &FilePath| {
            path.try_exists()
                .with_context(|| format!("reading {}", path.display()))
        };
        anyhow::ensure!(
            exists(&key)? || !(exists(&seen)? || exists(&flagged)?),
            "{} is missing beside first-seen.json or flagged.json: restore it, since under a new one every \
             account could earn withdrawal tokens again",
            key.display()
        );
        let secret = Secret::open(&FileStorage::open(key)?).await?;
        let first_seen = FirstSeen::open(seen).await?;
        let flagged = Flagged::open(flagged).await?;
        let public = self.key.0.x_only_public_key(secp256k1::SECP256K1).0;
        println!(
            "faucet: withdrawal sign-in with {}, {}; [bridge.gate.signin] issuer = \"{}\", key = \
             \"{}\"",
            self.providers.join(", "),
            match &self.prior {
                Some(prior) => format!("{} accounts enrolled before", prior.issued.len()),
                None => "no prior records".into(),
            },
            self.issuer,
            hex::encode(public.serialize())
        );
        Ok(Withdrawals {
            config: self,
            secret,
            first_seen,
            flagged,
            history: Default::default(),
        })
    }
}

/// A withdrawal sign-in's log record, but for its outcome.
struct Record {
    provider: &'static str,
    existing: bool,
    score: Score,
    /// The rules that flagged the account, at this sign-in or an earlier
    /// one; `None` when they could not be put on record.
    flagged: Option<Vec<String>>,
    /// The contributions and merged pull requests counted, where they were.
    prior: Option<Contributed>,
    merged: Option<u64>,
}

impl Record {
    /// The record as one line, in the campaign's sign-in record's style:
    /// `withdrawal sign-in record provider= outcome= existing= points=
    /// rules= flagged= created=`, the provider's numbers and other counts, GitHub's
    /// `merged_elsewhere=`, and where it came from. No text a client or
    /// provider chose, no pass and no post code.
    fn line(
        &self,
        provider: &Provider,
        account: &Account,
        outcome: &Outcome,
        origin: &SignInOrigin,
    ) -> String {
        let rules = Some(self.score.rules.join(",")).filter(|rules| !rules.is_empty());
        let flagged = self.flagged.as_ref().map(|f| (!f.is_empty()).to_string());
        let mut pairs = vec![
            ("provider", self.provider.to_owned()),
            ("outcome", outcome.code().to_owned()),
            ("existing", self.existing.to_string()),
            ("points", self.score.points.to_string()),
            ("rules", known(rules)),
            ("flagged", known(flagged)),
            ("created", known(account.created.map(date_of_day))),
        ];
        for (scale, value) in provider.gate_numbers(account, self.prior) {
            pairs.push((scale.name, known(value.map(|value| value.to_string()))));
        }
        for (key, value) in &account.seen {
            pairs.push((key, known(value.clone())));
        }
        if self.provider == "github" {
            let merged = self.merged.map(|merged| merged.to_string());
            pairs.push(("merged_elsewhere", known(merged)));
        }
        pairs.extend(origin.pairs(&account.id));
        format!("withdrawal sign-in record {}", key_values(&pairs))
    }
}

impl Withdrawals {
    pub(super) fn status(&self) -> WithdrawalsStatus {
        WithdrawalsStatus {
            providers: self.config.providers.clone(),
            wait_days: self.config.wait_days,
        }
    }

    /// The `account` a pass names for the account `id` of `provider`: the
    /// same at every sign-in, and nothing without the secret.
    fn account_key(&self, provider: &str, id: &str) -> String {
        hex::encode(self.secret.mac(
            "glass faucet withdrawal account",
            &[provider.as_bytes(), id.as_bytes()],
        ))
    }

    /// Whether the earlier campaign enrolled the account `id` of `provider`.
    pub(super) fn enrolled_before(&self, provider: &str, id: &str) -> bool {
        let prior = self.config.prior.as_ref();
        prior.is_some_and(|prior| prior.enrolled(provider, id))
    }

    /// Record that the account `id` of `provider` was seen at `at` (Unix
    /// seconds), unless it was before: when it was first seen, which its
    /// wait runs from. Any sign-in of the faucet's may start the wait here.
    pub(super) async fn mark_seen(&self, provider: &str, id: &str, at: u64) -> anyhow::Result<u64> {
        self.first_seen
            .mark(&self.account_key(provider, id), at)
            .await
    }

    /// The account key and score of `account`'s sign-in at `at`.
    fn score(
        &self,
        provider: PassProvider,
        account: &Account,
        key: &str,
        origin: &SignInOrigin,
        at: u64,
    ) -> Score {
        let seen = |key: &str| {
            let value = account.seen.iter().find(|(name, _)| *name == key)?;
            value.1.as_deref()?.parse().ok()
        };
        let sign_in = SignIn {
            provider,
            account: key.to_owned(),
            at,
            network: origin.addr.map(network_of),
            browser: origin.agent.zip(origin.lang),
            hosting: match (&self.config.intel, origin.addr) {
                (Some(intel), Some(addr)) => intel.flagged(addr, Instant::now()),
                _ => false,
            },
            secs: origin.secs,
            created: account.created,
            handle: account.handle.clone(),
            followers: account.followers.or_else(|| seen("followers")),
            following: seen("following"),
            listed: seen("listed"),
            likes: seen("likes"),
            posts: account.posts,
            blank: account.blank,
        };
        self.history
            .lock()
            .unwrap()
            .score(sign_in, &self.config.rules)
    }
}

/// `handle` as a pass has it, if it is one a pass takes: lower case, 1 to 39
/// of `a-z`, `0-9`, `_` and `-`.
fn pass_handle(handle: &str) -> Option<String> {
    let handle = handle.to_ascii_lowercase();
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    ((1..=39).contains(&handle.len()) && handle.bytes().all(plain)).then_some(handle)
}

/// Whether `code` is a wallet's post code ([`glass_node::gate::post_code`]).
fn is_post_code(code: &str) -> bool {
    code.strip_prefix("shielded-").is_some_and(|digits| {
        digits.len() == 12
            && digits
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl Faucet {
    /// The app, with a withdrawal sign-in's outcome in the fragment, which
    /// reaches no server.
    pub(super) fn back_withdraw(
        &self,
        provider: Option<&'static str>,
        outcome: &Outcome,
    ) -> String {
        let mut fragment = oauth2::url::form_urlencoded::Serializer::new(String::new());
        fragment.append_pair("withdraw", outcome.code());
        if let Some(provider) = provider {
            fragment.append_pair("provider", provider);
        }
        match outcome {
            Outcome::Pass(pass) => {
                fragment.append_pair("pass", pass);
            }
            Outcome::Wait(at) => {
                fragment.append_pair("at", &at.to_string());
            }
            _ => {}
        }
        let mut url = self.app.clone();
        url.set_fragment(Some(&fragment.finish()));
        url.to_string()
    }

    /// Finish a withdrawal sign-in for a wallet's post `code`: its account
    /// judged and scored, and one line logged.
    pub(super) async fn finish_withdraw(
        &self,
        provider: &Provider,
        verifier: PkceCodeVerifier,
        query: CallbackQuery,
        code: String,
        origin: SignInOrigin,
    ) -> Outcome {
        let Some(answer) = self.callback_code(provider, query) else {
            return Outcome::Denied;
        };
        let Some(service) = &self.withdrawals else {
            return Outcome::Expired;
        };
        let account = self.account(provider, answer, verifier).await;
        let (account, token) = match account.and_then(|(account, token)| {
            numeric_id(&account.id).context("the user info's id is not a number")?;
            Ok((account, token))
        }) {
            Ok(account) => account,
            Err(e) => {
                eprintln!("faucet: {} withdrawal login failed: {e:#}", provider.name);
                self.count_sign_in(provider, false);
                return Outcome::Failed;
            }
        };
        let kind = match provider.name {
            "x" => PassProvider::X,
            _ => PassProvider::Github,
        };
        let at = now();
        let key = service.account_key(provider.name, &account.id);
        let mut record = Record {
            provider: provider.name,
            existing: service.enrolled_before(provider.name, &account.id),
            score: service.score(kind, &account, &key, &origin, at),
            flagged: None,
            prior: None,
            merged: None,
        };
        // Before the account is judged, so whatever the outcome.
        let flags = record.score.flags(service.config.rules.hold_at);
        match service.flagged.note(&key, flags, at).await {
            Ok(flagged) => record.flagged = Some(flagged),
            Err(e) => eprintln!("faucet: {e:#}"),
        }
        let judged = match record.flagged {
            Some(_) => {
                self.judge_withdrawal(service, provider, &account, &token, &mut record, at)
                    .await
            }
            None => Ok(Some(Outcome::Failed)),
        };
        // As a campaign's: a count the provider would not give fails the
        // sign-in there.
        self.count_sign_in(provider, judged.is_ok());
        let outcome = judged
            .and_then(|refused| match refused {
                Some(refused) => Ok(refused),
                None => {
                    let pass = Pass {
                        issuer: service.config.issuer.clone(),
                        audience: service.config.audience.clone(),
                        epoch: service.config.epoch.clone(),
                        provider: kind,
                        account: key,
                        handle: account
                            .handle
                            .as_deref()
                            .and_then(pass_handle)
                            .context("the user info has no handle a pass takes")?,
                        code,
                        expires: now() + PASS_TTL,
                        hold: hold(
                            record.flagged.as_deref().unwrap_or_default(),
                            &record.score.rules,
                        ),
                    };
                    Ok(Outcome::Pass(pass.sign(&service.config.key)?))
                }
            })
            .unwrap_or_else(|e| {
                eprintln!("faucet: {} withdrawal login failed: {e:#}", provider.name);
                Outcome::Failed
            });
        println!(
            "faucet: {}",
            record.line(provider, &account, &outcome, &origin)
        );
        outcome
    }

    /// Why `account` gets no pass, or `None` when it gets one. `Err` when
    /// `provider` did not give what the answer needs. What was counted is
    /// put in `record`.
    async fn judge_withdrawal(
        &self,
        service: &Withdrawals,
        provider: &Provider,
        account: &Account,
        token: &AccessToken,
        record: &mut Record,
        at: u64,
    ) -> anyhow::Result<Option<Outcome>> {
        if let Some(cutoff) = service.config.cutoff
            && account.created.is_none_or(|created| created >= cutoff)
        {
            return Ok(Some(Outcome::Young));
        }
        let handle = account
            .handle
            .as_deref()
            .and_then(pass_handle)
            .context("the user info has no handle a pass takes")?;
        let active = match provider.name {
            "github" => {
                if !record.existing {
                    return Ok(Some(Outcome::Unknown));
                }
                self.github_active(service, account, &handle, token, record)
                    .await?
            }
            _ => provider
                .active(account)
                .map_err(|(what, at)| anyhow::anyhow!("the user info has no {what} at {at}"))?,
        };
        if !active {
            return Ok(Some(Outcome::Inactive));
        }
        if record.existing {
            return Ok(None);
        }
        let first = match service.mark_seen(provider.name, &account.id, at).await {
            Ok(first) => first,
            Err(e) => {
                eprintln!("faucet: {e:#}");
                return Ok(Some(Outcome::Failed));
            }
        };
        let from = first.saturating_add(u64::from(service.config.wait_days) * DAY);
        Ok((at < from).then_some(Outcome::Wait(from)))
    }

    /// Whether the GitHub `account` meets `[faucet.withdrawals.github]`,
    /// asking GitHub only for what is still needed.
    async fn github_active(
        &self,
        service: &Withdrawals,
        account: &Account,
        handle: &str,
        token: &AccessToken,
        record: &mut Record,
    ) -> anyhow::Result<bool> {
        let config = &service.config;
        let least = &config.github;
        if let Some(least) = least.min_followers {
            let followers: u64 = account
                .seen
                .iter()
                .find(|(key, _)| *key == "followers")
                .and_then(|(_, count)| count.as_deref()?.parse().ok())
                .context("the user info has no follower count")?;
            if followers < least {
                return Ok(false);
            }
        }
        if least.min_prior_contributions.is_some() || least.min_recent_contributions.is_some() {
            // Both are known: the cutoff is required with these minimums,
            // and an undated account is young.
            let (created, cutoff) = account
                .created
                .zip(config.cutoff)
                .context("no dates to count contributions between")?;
            let count = self
                .prior_contributions(&config.graphql_url, token, created, cutoff)
                .await?;
            record.prior = Some(count);
            if least
                .min_prior_contributions
                .is_some_and(|n| count.prior < n)
                || least
                    .min_recent_contributions
                    .is_some_and(|n| count.recent < n)
            {
                return Ok(false);
            }
        }
        if let Some(least) = least.min_merged_elsewhere {
            let merged = self
                .merged_elsewhere(&config.graphql_url, token, handle)
                .await?;
            record.merged = Some(merged);
            if merged < least {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// How many pull requests `login` opened were merged into public
    /// repositories it does not own: one GraphQL search, whose count is all
    /// that is read. `login` holds only a handle's characters.
    async fn merged_elsewhere(
        &self,
        url: &str,
        token: &AccessToken,
        login: &str,
    ) -> anyhow::Result<u64> {
        let query = serde_json::json!({
            "query": "query($q: String!) { search(query: $q, type: ISSUE, first: 1) { issueCount } }",
            "variables": { "q": format!("is:pr is:merged is:public author:{login} -user:{login}") },
        });
        let answer = self
            .graphql(url, token, &query, "the merged pull requests")
            .await?;
        let at = "/data/search/issueCount";
        answer
            .pointer(at)
            .and_then(serde_json::Value::as_u64)
            .with_context(|| format!("the merged pull requests have no count at {at}"))
    }
}

/// `GET /withdraw/login/{provider}`'s query.
#[derive(Deserialize)]
pub(super) struct LoginQuery {
    /// The wallet's post code, which the pass is bound to.
    code: String,
}

/// Start a withdrawal sign-in with `provider`. Refused from another site as
/// a campaign's is, though what that could gain is little: the pass comes
/// back to the browser that signed in.
pub(super) async fn login(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    peer: Peer,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    if let Some(refused) = refuse_other_site(&headers) {
        return refused;
    }
    let offered = |name: &str| {
        let service = faucet.withdrawals.as_ref();
        service.is_some_and(|service| service.config.providers.contains(&name))
    };
    let Some(provider) = faucet.provider(&provider).filter(|p| offered(p.name)) else {
        return (StatusCode::NOT_FOUND, "no such login").into_response();
    };
    if !is_post_code(&query.code) {
        return (StatusCode::BAD_REQUEST, "code is not a wallet's post code").into_response();
    }
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = provider.authorize_url(challenge, &format!("{STATE}{}.", provider.name));
    let started = Instant::now();
    let login = Login {
        provider: provider.name,
        kind: LoginKind::Withdraw {
            code: query.code,
            start: SignInStart::new(client_address(peer, &headers), &headers, started),
        },
        verifier,
        expires: started + LOGIN_TTL,
    };
    let state = state.secret().clone();
    let cookie = faucet.cookie(&state, LOGIN_TTL.as_secs());
    faucet.logins.lock().unwrap().insert(state, login, started);
    ([(header::SET_COOKIE, cookie)], Redirect::to(url.as_str())).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: u64 = 1_800_000_000;

    /// A sign-in no rule hits, of the account `n`.
    fn ordinary(n: u32, at: u64) -> SignIn {
        SignIn {
            provider: PassProvider::X,
            account: format!("{n:064x}"),
            at,
            network: Some(format!("203.0.{n}.0/24")),
            browser: Some((n.to_be_bytes(), [1; 4])),
            hosting: false,
            secs: 3,
            created: Some(15_000 + 100 * n),
            handle: Some("some_one12345".into()),
            followers: Some(25),
            following: Some(250),
            listed: Some(0),
            likes: Some(10),
            posts: Some(20),
            blank: Some(false),
        }
    }

    fn alone(change: impl FnOnce(&mut SignIn)) -> Score {
        let mut sign_in = ordinary(1, AT);
        change(&mut sign_in);
        History::default().score(sign_in, &WithdrawalRules::default())
    }

    fn after(earlier: &[SignIn], new: SignIn) -> Score {
        let mut history = History::default();
        let rules = WithdrawalRules::default();
        for sign_in in earlier {
            history.score(sign_in.clone(), &rules);
        }
        history.score(new, &rules)
    }

    fn hit(points: u32, rule: &'static str) -> Score {
        Score {
            points,
            rules: vec![rule],
        }
    }

    #[test]
    fn profile_rules_hit_below_their_thresholds_only() {
        let none = Score::default();
        assert_eq!(alone(|_| {}), none);
        type Change = fn(&mut SignIn);
        for (rule, hits, misses) in [
            (
                "few-followers",
                (|s| {
                    s.followers = Some(24);
                    s.following = Some(0);
                }) as Change,
                &[(|s| s.followers = None) as Change][..],
            ),
            (
                "lopsided",
                |s| s.following = Some(251),
                &[
                    |s| s.following = None,
                    |s| {
                        s.provider = PassProvider::Github;
                        s.following = Some(251);
                    },
                ],
            ),
            (
                "no-engagement",
                |s| s.likes = Some(9),
                &[
                    |s| {
                        s.likes = Some(9);
                        s.listed = Some(1);
                    },
                    |s| {
                        s.likes = Some(9);
                        s.listed = None;
                    },
                    |s| s.likes = None,
                ],
            ),
            (
                "dormant",
                |s| {
                    s.posts = Some(19);
                    s.created = Some(tokens::day_of(AT) - 731);
                },
                &[
                    |s| {
                        s.posts = Some(19);
                        s.created = Some(tokens::day_of(AT) - 730);
                    },
                    |s| {
                        s.posts = Some(19);
                        s.created = None;
                    },
                    |s| s.posts = None,
                ],
            ),
            (
                "empty-profile",
                |s| s.blank = Some(true),
                &[|s| s.blank = None],
            ),
            (
                "generated-handle",
                |s| s.handle = Some("Someone12345".into()),
                &[
                    |s| s.handle = Some("someone1234".into()),
                    |s| s.handle = Some("12345".into()),
                    |s| s.handle = Some("a12345b".into()),
                    |s| s.handle = None,
                ],
            ),
            ("too-fast", |s| s.secs = 2, &[]),
            ("hosting-network", |s| s.hosting = true, &[]),
        ] {
            assert_eq!(alone(hits), hit(1, rule));
            for miss in misses {
                assert_eq!(alone(miss), none, "{rule}");
            }
        }
        // Below 100 followed is never lopsided, whatever the followers.
        let few = |following| {
            alone(|s| {
                s.followers = Some(1);
                s.following = Some(following);
            })
        };
        assert_eq!(few(99).rules, ["few-followers"]);
        assert_eq!(few(100).rules, ["few-followers", "lopsided"]);
        // GitHub: none at all.
        let github = |followers| {
            alone(|s| {
                s.provider = PassProvider::Github;
                s.followers = Some(followers);
            })
        };
        assert_eq!(github(0), hit(1, "few-followers"));
        assert_eq!(github(1), none);
    }

    #[test]
    fn a_network_or_browser_shared_by_two_other_accounts_hits_within_its_window() {
        type Same = fn(SignIn) -> SignIn;
        for (rule, window, same) in [
            (
                "same-network",
                600,
                (|s| SignIn {
                    network: Some("198.51.100.0/24".into()),
                    ..s
                }) as Same,
            ),
            ("same-browser", 3600, |s| SignIn {
                browser: Some(([7; 4], [8; 4])),
                ..s
            }),
        ] {
            let one = same(ordinary(1, AT));
            let two = same(ordinary(2, AT + 1));
            let new = |at| same(ordinary(3, at));
            assert_eq!(
                after(&[one.clone(), two.clone()], new(AT + window)),
                hit(2, rule)
            );
            // One of the two is out of the window.
            assert_eq!(
                after(&[one.clone(), two.clone()], new(AT + window + 1)),
                Score::default()
            );
            // One other account, however often, and the account itself.
            let again = [one.clone(), one.clone(), new(AT), new(AT)];
            assert_eq!(after(&again, new(AT + 1)), Score::default());
            // Nothing to compare.
            let bare = |s| SignIn {
                network: None,
                browser: None,
                ..s
            };
            assert_eq!(
                after(&[bare(one), bare(two)], bare(new(AT + 2))),
                Score::default()
            );
        }
    }

    #[test]
    fn accounts_of_like_age_one_after_the_other_hit() {
        let made = |n, at, created| SignIn {
            created,
            ..ordinary(n, at)
        };
        let first = made(1, AT, Some(15_000));
        for (at, created, points) in [
            (AT + 600, Some(15_061), 2),
            (AT + 600, Some(14_939), 2),
            (AT + 600, Some(15_062), 0),
            (AT + 601, Some(15_000), 0),
            (AT + 1, None, 0),
        ] {
            let score = after(std::slice::from_ref(&first), made(2, at, created));
            assert_eq!(score.points, points, "{at} {created:?}");
        }
        // Not its own earlier sign-in, but the last other account's.
        assert_eq!(
            after(std::slice::from_ref(&first), first.clone()),
            Score::default()
        );
        let own = made(2, AT + 1, Some(16_000));
        assert_eq!(
            after(&[first.clone(), own], made(2, AT + 2, Some(15_000))),
            hit(2, "sorted-stock")
        );
        // Another account in between is the one compared with.
        let between = made(3, AT + 1, Some(17_000));
        assert_eq!(
            after(&[first, between], made(2, AT + 2, Some(15_000))),
            Score::default()
        );
    }

    #[test]
    fn rules_flag_an_account_once_they_reach_hold_at() {
        let score = alone(|s| {
            s.secs = 0;
            s.blank = Some(true);
        });
        assert_eq!(score.points, 2);
        assert_eq!(score.flags(2), ["too-fast", "empty-profile"]);
        assert!(score.flags(3).is_empty());
        assert!(Score::default().flags(1).is_empty());
    }

    #[test]
    fn a_pass_holds_a_flagged_account_for_old_and_new_rules() {
        assert!(hold(&[], &["too-fast"]).is_empty());
        let flagged = ["same-network".to_owned(), "too-fast".to_owned()];
        assert_eq!(hold(&flagged, &[]), flagged);
        assert_eq!(
            hold(&flagged, &["too-fast", "dormant"]),
            ["same-network", "too-fast", "dormant"]
        );
        let many = vec!["old".to_owned(); MAX_HOLD_RULES];
        assert_eq!(hold(&many, &["dormant"]).len(), MAX_HOLD_RULES);
    }

    #[tokio::test]
    async fn a_flag_stays_and_one_not_written_out_lets_nothing_pass() {
        let dir = dir("withdraw-flagged");
        let path = dir.join("flagged.json");
        let flagged = Flagged::open(path.clone()).await.unwrap();
        assert!(flagged.note("a", &[], AT).await.unwrap().is_empty());
        let first = flagged.note("a", &["same-network"], AT + 1).await.unwrap();
        assert_eq!(first, ["same-network"]);
        // A clean sign-in clears nothing; another flag adds its rules.
        assert_eq!(flagged.note("a", &[], AT + 2).await.unwrap(), first);
        let both = ["same-network", "too-fast"];
        let more = flagged.note("a", &["too-fast", "same-network"], AT + 3);
        assert_eq!(more.await.unwrap(), both);
        assert!(flagged.note("b", &[], AT).await.unwrap().is_empty());
        let record = |more: &str| {
            format!(
                r#"{{"accounts":{{"a":{{"first":{},"rules":["same-network","too-fast"]}}{more}}}}}"#,
                AT + 1
            )
        };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), record(""));

        // The temporary file a save writes cannot be made.
        let blocked = dir.join("flagged.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(flagged.note("b", &["dormant"], AT + 4).await.is_err());
        assert!(flagged.note("b", &[], AT + 5).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), record(""));
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(flagged.note("b", &[], AT + 6).await.unwrap(), ["dormant"]);
        drop(flagged);

        let more = format!(r#","b":{{"first":{},"rules":["dormant"]}}"#, AT + 4);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), record(&more));
        let flagged = Flagged::open(path.clone()).await.unwrap();
        assert_eq!(flagged.note("a", &[], AT + 7).await.unwrap(), both);
        drop(flagged);
        std::fs::write(&path, r#"{"accounts":{"a":{"first":1,"rules":[]}}}"#).unwrap();
        assert!(Flagged::open(path).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_history_is_bounded_in_time_and_size() {
        let rules = WithdrawalRules::default();
        let mut history = History::default();
        history.score(ordinary(1, AT), &rules);
        history.score(ordinary(2, AT + HISTORY_SECS), &rules);
        assert_eq!(history.0.len(), 2);
        history.score(ordinary(3, AT + HISTORY_SECS + 1), &rules);
        assert_eq!(history.0.len(), 2);
        history.0 = vec![ordinary(1, AT); MAX_HISTORY].into();
        history.score(ordinary(2, AT), &rules);
        assert_eq!(history.0.len(), MAX_HISTORY);
        // A rule that looks back longer keeps them longer.
        let longer = WithdrawalRules {
            network_minutes: 120,
            ..rules
        };
        assert_eq!(History::keep(&longer), 7200);
    }

    #[test]
    fn blank_x_profiles_are_the_default_picture_or_no_bio() {
        let info = |data| blank_x_profile(&serde_json::json!({ "data": data }));
        let default = "https://abs.twimg.com/sticky/default_profile_images/x_normal.png";
        let own = "https://pbs.twimg.com/profile_images/1/x_normal.jpg";
        for (data, blank) in [
            (
                serde_json::json!({"description": "hi", "profile_image_url": own}),
                Some(false),
            ),
            (
                serde_json::json!({"description": " ", "profile_image_url": own}),
                Some(true),
            ),
            (
                serde_json::json!({"description": "hi", "profile_image_url": default}),
                Some(true),
            ),
            (serde_json::json!({"description": "hi"}), Some(false)),
            (serde_json::json!({}), None),
        ] {
            assert_eq!(info(data), blank);
        }
    }

    /// The file `web/ip-intel.js` writes, read to the same answers
    /// (web/tests/ip-intel.test.js).
    #[test]
    fn hosting_vpn_and_tor_addresses_are_flagged_but_exempt_operators_are_not() {
        let v4 = |text: &str| u32::from(text.parse::<std::net::Ipv4Addr>().unwrap());
        let v6 = |text: &str| u128::from(text.parse::<std::net::Ipv6Addr>().unwrap());
        let text = [
            format!("a 4 {} {} 64500 1", v4("192.0.2.0"), v4("192.0.2.255")),
            format!(
                "a 4 {} {} 64501 0",
                v4("198.51.100.0"),
                v4("198.51.100.255")
            ),
            format!("a 4 {} {} 13335 x", v4("203.0.113.0"), v4("203.0.113.255")),
            format!(
                "a 6 {:x} {:x} 64500 1",
                v6("2001:db8::"),
                v6("2001:db8:0:ffff:ffff:ffff:ffff:ffff")
            ),
            format!("f 4 {} {}", v4("198.51.100.7"), v4("198.51.100.8")),
            format!("f 4 {} {}", v4("203.0.113.7"), v4("203.0.113.7")),
            "# other".into(),
        ]
        .join("\n");
        let intel = Intel::parse(&text).unwrap();
        for (addr, flagged) in [
            ("192.0.2.0", true),
            ("192.0.2.255", true),
            ("192.0.3.0", false),
            ("192.0.1.255", false),
            ("::ffff:192.0.2.9", true),
            ("198.51.100.6", false),
            ("198.51.100.7", true),
            ("198.51.100.8", true),
            ("198.51.100.9", false),
            ("203.0.113.7", false),
            ("2001:db8::1", true),
            ("2001:db9::1", false),
        ] {
            assert_eq!(intel.flagged(addr.parse().unwrap()), flagged, "{addr}");
        }
        assert!(Intel::parse("f 4 12").is_err());
        assert!(Intel::parse("a 4 1 2 64500").is_err());
    }

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glass-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn address_lists_are_read_when_they_appear_and_kept_when_they_break() {
        let dir = dir("withdraw-intel");
        let path = dir.join("ip-intel.txt");
        let file = IntelFile::open(path.clone());
        let addr = "0.0.0.5".parse().unwrap();
        let start = Instant::now();
        assert!(!file.flagged(addr, start));
        std::fs::write(&path, "f 4 5 5\n").unwrap();
        assert!(!file.flagged(addr, start + Duration::from_secs(59)));
        assert!(file.flagged(addr, start + INTEL_RECHECK));
        std::fs::write(&path, "f 4 five 5\n").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(file.flagged(addr, start + 2 * INTEL_RECHECK));
        std::fs::remove_file(&path).unwrap();
        assert!(file.flagged(addr, start + 3 * INTEL_RECHECK));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_first_time_an_account_is_seen_survives_a_restart() {
        let dir = dir("withdraw-seen");
        let path = dir.join("first-seen.json");
        let seen = FirstSeen::open(path.clone()).await.unwrap();
        assert_eq!(seen.mark("a", AT).await.unwrap(), AT);
        assert_eq!(seen.mark("a", AT + 5).await.unwrap(), AT);
        assert_eq!(seen.mark("b", AT + 9).await.unwrap(), AT + 9);
        // An earlier sighting learned of later moves it back.
        assert_eq!(seen.mark("b", AT + 7).await.unwrap(), AT + 7);
        drop(seen);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(r#"{{"accounts":{{"a":{AT},"b":{}}}}}"#, AT + 7)
        );
        let seen = FirstSeen::open(path.clone()).await.unwrap();
        assert_eq!(seen.mark("a", AT + 50).await.unwrap(), AT);
        drop(seen);
        std::fs::write(&path, "{").unwrap();
        assert!(FirstSeen::open(path).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prior_records_say_who_enrolled_and_are_read_whole_or_refused() {
        let dir = dir("withdraw-prior");
        let missing = Prior::read(&dir).err().unwrap();
        assert!(format!("{missing:#}").contains("tokens.key"), "{missing:#}");
        std::fs::write(dir.join("tokens.key"), [3; 32]).unwrap();
        let missing = Prior::read(&dir).err().unwrap();
        assert!(
            format!("{missing:#}").contains("issued.json"),
            "{missing:#}"
        );
        let enrolled = tokens::nullifier(&Secret::test(3), "github", "42");
        let issued = format!(r#"{{"accounts":{{"{enrolled}":{{"start":1,"requests":"00"}}}}}}"#);
        std::fs::write(dir.join("issued.json"), &issued).unwrap();
        let prior = Prior::read(&dir).unwrap();
        assert!(prior.enrolled("github", "42"));
        assert!(!prior.enrolled("x", "42"));
        assert!(!prior.enrolled("github", "43"));
        // Read only: nothing is made beside them.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::write(dir.join("issued.json"), "[]").unwrap();
        assert!(Prior::read(&dir).is_err());
        std::fs::write(dir.join("issued.json"), &issued).unwrap();
        std::fs::write(dir.join("tokens.key"), [3; 31]).unwrap();
        assert!(Prior::read(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn prepared() -> Prepared {
        Prepared {
            issuer: "https://faucet.test".into(),
            audience: "https://bridge.test".into(),
            epoch: "test".into(),
            key: PrivateKey(secp256k1::SecretKey::from_slice(&[5; 32]).unwrap()),
            providers: vec!["x"],
            wait_days: 7,
            cutoff: None,
            github: Default::default(),
            graphql_url: String::new(),
            rules: Default::default(),
            intel: None,
            prior: None,
        }
    }

    #[tokio::test]
    async fn an_account_key_is_stable_and_its_secret_is_never_remade() {
        let dir = dir("withdraw-key");
        let service = prepared().open(&dir).await.unwrap();
        let key = service.account_key("x", "42");
        assert!(glass_node::pass::is_account(&key));
        assert_ne!(key, service.account_key("github", "42"));
        assert_ne!(key, service.account_key("x", "43"));
        drop(service);
        let service = prepared().open(&dir).await.unwrap();
        assert_eq!(service.account_key("x", "42"), key);
        drop(service);
        let secret = dir.join("withdrawals/account.key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&secret).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_file(&secret).unwrap();
        // Either record alone is enough to tell the key is lost.
        assert!(prepared().open(&dir).await.is_err());
        std::fs::remove_file(dir.join("withdrawals/first-seen.json")).unwrap();
        assert!(prepared().open(&dir).await.is_err());
        assert!(!secret.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn handles_and_post_codes_are_checked() {
        assert_eq!(pass_handle("Some-One_1").as_deref(), Some("some-one_1"));
        assert_eq!(pass_handle(""), None);
        assert_eq!(pass_handle("a b"), None);
        assert_eq!(pass_handle(&"a".repeat(40)), None);
        assert!(is_post_code(&glass_node::gate::post_code(&[7; 32])));
        for bad in [
            "",
            "shielded-",
            "shielded-0123456789a",
            "shielded-0123456789abc",
            "shielded-0123456789AB",
            "shielded-0123456789ag",
        ] {
            assert!(!is_post_code(bad), "{bad}");
        }
    }
}
