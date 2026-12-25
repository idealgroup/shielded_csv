//! Accounts the bridge's gate ([`crate::gate`]) holds for its operator, what
//! the operator decided of them, and the brake on how fast new batches of
//! withdrawal tokens are issued.
//!
//! Three JSON files beside the gate's others, each replaced whole and each
//! with one writer, so the running bridge and the operator's commands
//! (`glass node gate …`) never overwrite each other:
//!
//! - `gate-held.json`, by the bridge: the accounts held in the epoch, with
//!   their handles in clear, for the operator to look at.
//! - `gate-brake.json`, by the bridge: when recent batches were issued, and
//!   how often the brake has tripped.
//! - `gate-decisions.json`, by the commands: which accounts are released or
//!   rejected in the epoch, and the last trip that was resumed. The bridge
//!   reads it whenever it needs a decision, so none needs a restart.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::gate::{Limits, save};
use crate::pass::Provider;

const HELD_FILE: &str = "gate-held.json";
const BRAKE_FILE: &str = "gate-brake.json";
const DECISIONS_FILE: &str = "gate-decisions.json";
/// Locked by a command while it changes the decisions.
const LOCK_FILE: &str = "gate-decisions.lock";
/// The rule named for an account held because the brake is tripped.
pub(crate) const RATE_RULE: &str = "rate";

const TEN_MINUTES: u64 = 10 * 60;
const HOUR: u64 = 60 * 60;

/// An account held for review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldAccount {
    pub provider: Provider,
    pub handle: String,
    /// The rules that flagged it, in the order they first did.
    pub rules: Vec<String>,
    /// When it was first held, Unix seconds.
    pub since: u64,
    /// SHA-256 of the token requests it was first held with, hex.
    pub requests: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Held {
    epoch: String,
    accounts: BTreeMap<String, HeldAccount>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Brake {
    /// How often the brake has tripped. It is tripped while this is above
    /// [`Decisions::resumed`].
    trips: u64,
    /// When the batches of the last hour were issued, Unix seconds, oldest
    /// first; emptied by a trip, so the count starts again on resuming.
    issued: VecDeque<u64>,
}

/// What the operator decided of an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Decision {
    Released,
    Rejected,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Decisions {
    /// The epoch `accounts` is of: those of another are set aside.
    epoch: String,
    accounts: BTreeMap<String, Decision>,
    /// The last of the brake's trips the operator resumed from.
    resumed: u64,
}

/// The file at `path`, or its default if there is none.
fn read<T: Default + DeserializeOwned>(path: &Path) -> io::Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is malformed", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    save(path, &serde_json::to_vec(value).map_err(io::Error::other)?)
}

fn read_held(dir: &Path, epoch: &str) -> io::Result<Held> {
    let held: Held = read(&dir.join(HELD_FILE))?;
    Ok(if held.epoch == epoch {
        held
    } else {
        Held {
            epoch: epoch.to_owned(),
            ..Held::default()
        }
    })
}

fn read_decisions(dir: &Path, epoch: &str) -> io::Result<Decisions> {
    let mut decisions: Decisions = read(&dir.join(DECISIONS_FILE))?;
    if decisions.epoch != epoch {
        decisions.epoch = epoch.to_owned();
        decisions.accounts.clear();
    }
    Ok(decisions)
}

/// The bridge's side: whom it holds, and its brake.
pub(crate) struct Review {
    dir: PathBuf,
    held: Held,
    brake: Brake,
}

/// How an account that would be issued a new batch fares.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Issue; the batch counts against the brake.
    Issue,
    /// Issue on the operator's word: neither a flag nor the brake holds it,
    /// and it does not count against the brake.
    Released,
    Held,
}

impl Review {
    pub(crate) fn open(dir: &Path, epoch: &str) -> io::Result<Self> {
        // Read at the start too, so a malformed file is found then.
        read_decisions(dir, epoch)?;
        Ok(Self {
            held: read_held(dir, epoch)?,
            brake: read(&dir.join(BRAKE_FILE))?,
            dir: dir.to_owned(),
        })
    }

    /// What the operator decided of `account`, as the file says now.
    pub(crate) fn decision(&self, account: &str) -> io::Result<Option<Decision>> {
        let decisions = read_decisions(&self.dir, &self.held.epoch)?;
        Ok(decisions.accounts.get(account).copied())
    }

    /// Judge an account that asks for a new batch at `now`: held if `asked`
    /// names a rule that flagged it, if it is held already and not released,
    /// or if the brake is tripped or trips on it.
    pub(crate) fn judge(
        &mut self,
        account: &str,
        asked: HeldAccount,
        limits: &Limits,
    ) -> io::Result<Verdict> {
        let decisions = read_decisions(&self.dir, &self.held.epoch)?;
        if decisions.accounts.get(account) == Some(&Decision::Released) {
            return Ok(Verdict::Released);
        }
        let mut rules = asked.rules.clone();
        if rules.is_empty()
            && !self.held.accounts.contains_key(account)
            && self.braked(limits, decisions.resumed, asked.since)?
        {
            rules.push(RATE_RULE.to_owned());
        }
        if rules.is_empty() && !self.held.accounts.contains_key(account) {
            return Ok(Verdict::Issue);
        }
        self.hold(account, HeldAccount { rules, ..asked })?;
        Ok(Verdict::Held)
    }

    /// Whether the brake holds a new batch at `now`, tripping it if this
    /// batch would be one more than a limit allows.
    fn braked(&mut self, limits: &Limits, resumed: u64, now: u64) -> io::Result<bool> {
        if *limits == Limits::default() {
            return Ok(false);
        }
        if self.brake.trips > resumed {
            return Ok(true);
        }
        let over = [
            (limits.per_10_minutes, TEN_MINUTES, "10 minutes"),
            (limits.per_hour, HOUR, "hour"),
        ]
        .into_iter()
        .find_map(|(limit, window, name)| {
            let recent = (self.brake.issued.iter())
                .filter(|at| now.saturating_sub(**at) < window)
                .count();
            limit
                .filter(|limit| recent >= *limit)
                .map(|limit| (limit, name))
        });
        let Some((limit, name)) = over else {
            return Ok(false);
        };
        let tripped = Brake {
            // Above both, so a brake file that was lost does not leave an
            // old resume standing for this trip.
            trips: self.brake.trips.max(resumed) + 1,
            issued: VecDeque::new(),
        };
        write(&self.dir.join(BRAKE_FILE), &tripped)?;
        self.brake = tripped;
        eprintln!(
            "bridge: the gate's rate brake tripped: more than {limit} new batches in {name}; new \
             accounts are held until `glass node gate resume`"
        );
        Ok(true)
    }

    /// Hold `account`, adding the rules it was not yet held for.
    fn hold(&mut self, account: &str, asked: HeldAccount) -> io::Result<()> {
        let before = self.held.accounts.get(account).cloned();
        let mut entry = before.clone().unwrap_or(HeldAccount {
            rules: Vec::new(),
            ..asked.clone()
        });
        for rule in asked.rules {
            if !entry.rules.contains(&rule) {
                entry.rules.push(rule);
            }
        }
        if before.as_ref() == Some(&entry) {
            return Ok(());
        }
        let line = format!(
            "bridge: held {} account {} ({account}) for review: {}",
            entry.provider,
            entry.handle,
            entry.rules.join(", ")
        );
        self.held.accounts.insert(account.to_owned(), entry);
        if let Err(e) = write(&self.dir.join(HELD_FILE), &self.held) {
            match before {
                Some(before) => self.held.accounts.insert(account.to_owned(), before),
                None => self.held.accounts.remove(account),
            };
            return Err(e);
        }
        if before.is_none() {
            eprintln!("{line}");
        }
        Ok(())
    }

    /// Count a new batch issued at `now` against the brake. Called before
    /// the batch is recorded: a failure in between counts one too many, not
    /// one too few.
    pub(crate) fn count(&mut self, now: u64, limits: &Limits) -> io::Result<()> {
        if *limits == Limits::default() {
            return Ok(());
        }
        let mut brake = self.brake.clone();
        brake.issued.retain(|at| now.saturating_sub(*at) < HOUR);
        brake.issued.push_back(now);
        write(&self.dir.join(BRAKE_FILE), &brake)?;
        self.brake = brake;
        Ok(())
    }
}

/// The operator's side: what `glass node gate held` prints.
pub(crate) struct Overview {
    /// Every account held in the epoch, longest held first, with what was
    /// decided of it.
    pub accounts: Vec<(String, HeldAccount, Option<Decision>)>,
    pub tripped: bool,
}

pub(crate) fn overview(dir: &Path, epoch: &str) -> io::Result<Overview> {
    let decisions = read_decisions(dir, epoch)?;
    let brake: Brake = read(&dir.join(BRAKE_FILE))?;
    let mut accounts: Vec<_> = read_held(dir, epoch)?
        .accounts
        .into_iter()
        .map(|(account, held)| {
            let decision = decisions.accounts.get(&account).copied();
            (account, held, decision)
        })
        .collect();
    accounts.sort_by_key(|(_, held, _)| held.since);
    Ok(Overview {
        accounts,
        tripped: brake.trips > decisions.resumed,
    })
}

/// Change the decisions under a lock, so two commands at once both count.
fn change<R>(
    dir: &Path,
    epoch: &str,
    change: impl FnOnce(&mut Decisions) -> io::Result<R>,
) -> io::Result<R> {
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    lock.lock()?;
    let mut decisions = read_decisions(dir, epoch)?;
    let result = change(&mut decisions)?;
    write(&dir.join(DECISIONS_FILE), &decisions)?;
    Ok(result)
}

/// Decide `accounts`, all of them or, if one was never held, none.
pub(crate) fn decide(
    dir: &Path,
    epoch: &str,
    accounts: &[String],
    decision: Decision,
) -> io::Result<()> {
    let held = read_held(dir, epoch)?;
    if let Some(unknown) = accounts.iter().find(|a| !held.accounts.contains_key(*a)) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no account {unknown} is held in epoch {epoch}"),
        ));
    }
    change(dir, epoch, |decisions| {
        for account in accounts {
            decisions.accounts.insert(account.clone(), decision);
        }
        Ok(())
    })
}

/// Let the brake go after its last trip; `false` if it was not tripped.
pub(crate) fn resume(dir: &Path, epoch: &str) -> io::Result<bool> {
    change(dir, epoch, |decisions| {
        let brake: Brake = read(&dir.join(BRAKE_FILE))?;
        let tripped = brake.trips > decisions.resumed;
        decisions.resumed = decisions.resumed.max(brake.trips);
        Ok(tripped)
    })
}
