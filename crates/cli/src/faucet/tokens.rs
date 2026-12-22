//! The faucet's claim tokens: who may have a campaign's tokens, signing
//! them, and spending one.
//!
//! The faucet pays claims during one [`Campaign`]: a fixed run of days. An
//! account that signs in on one of them is enrolled for the rest: it gets a
//! *first token*, good on any day of the campaign and paid more, and one
//! token for each day after its sign-in. Someone who joins late has only
//! the days left, and still the first token. A [`Schedule`] that repeats
//! runs one campaign after another, each a *window* with a token secret and
//! records of its own; everything here works on one window at a time.
//!
//! Three parts with narrow interfaces, so that a new way to join touches
//! only the first:
//!
//! - **Joining** turns evidence of an account into a [`nullifier`]: a keyed
//!   hash of the provider and the account's id there. The OAuth logins end
//!   here; so does any other proof of an account.
//! - The [`Issuer`] takes a nullifier and a wallet's token requests. It
//!   knows nothing of how the nullifier was earned. It records the requests
//!   against the nullifier, which then has nothing more coming, while there
//!   are places left ([`Enrolment`]), and signs recorded requests whenever
//!   they are presented again.
//! - The [`Redeemer`] takes a token. It knows nothing of accounts: it checks
//!   the token under the first key or today's and keeps the spent nonces.
//!
//! The day keys also carry a *day-key epoch* (`[faucet] day_key_epoch`,
//! default 0). Raising it on a running campaign voids every day token issued
//! so far, without touching enrolment: the day keys change, the first key
//! does not, and a record of an earlier epoch is no longer signed. Its
//! account keeps its place, and signs in again, under the sign-in rules in
//! force then, to have its record renewed at the new epoch: its requests are
//! replaced, with no place taken. If its first token was signed before, only
//! its day tokens are signed (the renewed record withholds its first, so no
//! one is paid a first token twice); if it never was (its wallet never
//! fetched its tokens), the renewed record's first request is signed as a
//! new one's is. A record is marked, on disk, as having had its first token
//! signed before that token leaves the faucet. This is how accounts that
//! joined before a sign-in rule existed are held to it.
//!
//! The tokens are Privacy Pass privately verifiable tokens (RFC 9578, token
//! type `0x0001`), through the `privacypass` crate; the wallet's side is
//! [`glass_wallet::faucet_tokens`]. A standard token carries no metadata, so
//! what a token is for is carried by its key: one for the first tokens and
//! one for each day, all derived from the faucet's token secret.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use privacypass::common::private::serialize_public_key;
use privacypass::common::store::PrivateKeyStore;
use privacypass::private_tokens::server::Server;
use privacypass::private_tokens::{PrivateToken, TokenRequest, VoprfServer};
use privacypass::{Deserialize as _, Nonce, NonceStore, Serialize as _, TruncatedTokenKeyId};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use glass_wallet::faucet_tokens::{
    DAY, DayKey, REQUEST_LEN, RESPONSE_LEN, Suite, TOKEN_LEN, challenge,
};
use glass_wallet::storage::{FileStorage, Storage};

/// Day number from Unix seconds adjusted for the campaign start hour.
pub fn day_of(now: u64) -> u32 {
    (now / DAY) as u32
}

/// The faucet's token secret: what its nullifiers are keyed with and its
/// token keys derive from. Kept in `<data_dir>/wallet/tokens.key`, beside the
/// keyfile and set aside with it; whoever reads it can mint tokens and test
/// account ids against the record of issuance. Never logged.
///
/// It is held with the day-key epoch its day keys are derived under, so
/// every key published, signed with or checked against ([`keys`],
/// [`Issuer::sign`], [`Redeemer::reserve`]) is the epoch's: none can be
/// derived under another.
pub struct Secret {
    bytes: [u8; 32],
    epoch: u32,
}

impl Secret {
    /// The secret `file` holds, or a new one written to it, with its day
    /// keys under `epoch`.
    pub async fn open(file: &FileStorage, epoch: u32) -> anyhow::Result<Self> {
        let bytes = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => bytes
                .try_into()
                .ok()
                .context("the faucet's token secret is not 32 bytes")?,
            None => {
                let secret: [u8; 32] = rand::rng().random();
                file.save(&secret).await.map_err(|e| anyhow::anyhow!(e))?;
                secret
            }
        };
        Ok(Secret { bytes, epoch })
    }

    #[cfg(test)]
    fn test(byte: u8) -> Self {
        Self::test_at(byte, 0)
    }

    #[cfg(test)]
    fn test_at(byte: u8, epoch: u32) -> Self {
        Secret {
            bytes: [byte; 32],
            epoch,
        }
    }

    /// The day-key epoch the day keys are derived under.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// `HMAC-SHA256(secret, label ‖ 0x00 ‖ parts…)`, each part behind its
    /// length.
    fn mac(&self, label: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.bytes).expect("HMAC takes a key of any length");
        mac.update(label.as_bytes());
        mac.update(&[0]);
        for part in parts {
            mac.update(&(part.len() as u32).to_le_bytes());
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    /// The key that signs the campaign's first tokens.
    fn first_key(&self) -> VoprfServer<Suite> {
        let seed = self.mac("glass faucet first key", &[]);
        VoprfServer::new_from_seed(&seed, b"PrivacyPass")
            .expect("a key derives from any 32-byte seed")
    }

    /// The key that signs `day`'s tokens, under the secret's epoch. Epoch 0
    /// is the derivation from before epochs existed, with no epoch in it,
    /// so a running campaign's keys stay as they were until it is raised.
    fn day_key(&self, day: u32) -> VoprfServer<Suite> {
        let day = day.to_le_bytes();
        let epoch = self.epoch.to_le_bytes();
        let seed = match self.epoch {
            0 => self.mac("glass faucet day key", &[&day]),
            _ => self.mac("glass faucet day key", &[&day, &epoch]),
        };
        VoprfServer::new_from_seed(&seed, b"PrivacyPass")
            .expect("a day key derives from any 32-byte seed")
    }
}

/// What joining comes to: the account `user` of `provider`, as a keyed
/// hash. One account gives one nullifier, and without the secret a nullifier
/// cannot be tested against an account id.
pub fn nullifier(secret: &Secret, provider: &str, user: &str) -> String {
    hex::encode(secret.mac(
        "glass faucet nullifier",
        &[provider.as_bytes(), user.as_bytes()],
    ))
}

/// The one key a call signs or checks with, as the key store the
/// `privacypass` server reads. Its truncated id is a single byte, so a
/// campaign's keys may share one; a call never holds more than the key it
/// is about.
struct OneKey(VoprfServer<Suite>);

impl OneKey {
    fn public(&self) -> Vec<u8> {
        serialize_public_key::<Suite>(self.0.get_public_key())
    }

    fn id(&self) -> [u8; 32] {
        Sha256::digest(self.public()).into()
    }
}

#[async_trait]
impl PrivateKeyStore for OneKey {
    type CS = Suite;

    async fn insert(&self, _: TruncatedTokenKeyId, _: VoprfServer<Suite>) -> bool {
        false
    }

    async fn get(&self, truncated: &TruncatedTokenKeyId) -> Option<VoprfServer<Suite>> {
        (self.id().last() == Some(truncated)).then(|| self.0.clone())
    }

    async fn remove(&self, _: &TruncatedTokenKeyId) -> bool {
        false
    }
}

/// The day the first token's key is listed under, among the day keys: no
/// campaign day.
pub const FIRST: u32 = 0;

/// The days the faucet pays claims on: `days` of them from `start` (days
/// since the Unix epoch, labelled by the UTC date each day starts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Campaign {
    pub start: u32,
    pub days: u32,
}

impl Campaign {
    /// The day after the last.
    pub fn end(&self) -> u32 {
        self.start.saturating_add(self.days)
    }

    /// Whether `day` is one of the campaign's.
    pub fn runs(&self, day: u32) -> bool {
        (self.start..self.end()).contains(&day)
    }

    /// Whether the campaign is over on `day`.
    pub fn over(&self, day: u32) -> bool {
        day >= self.end()
    }

    /// The days a sign-in on `first` has a daily token for: those after it.
    fn dailies(&self, first: u32) -> std::ops::Range<u32> {
        first.saturating_add(1)..self.end()
    }

    /// How many token requests a sign-in on `first` makes: the first token
    /// and one for each day after.
    fn requests(&self, first: u32) -> usize {
        1 + self.dailies(first).len()
    }
}

/// When the faucet pays claims: one campaign, or, repeating, windows of the
/// campaign's length one after another from its start, with no end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// The campaign, or the first window.
    pub first: Campaign,
    pub repeat: bool,
}

impl Schedule {
    /// The campaign or window `day` falls in, or, before the first day, the
    /// first. `None` once a campaign that does not repeat is over.
    pub fn window(&self, day: u32) -> Option<Campaign> {
        let first = self.first;
        if day < first.start {
            return Some(first);
        }
        if !self.repeat {
            return (!first.over(day)).then_some(first);
        }
        // `day` minus its offset in the window: no overflow, and at most
        // `day`.
        let start = day - (day - first.start) % first.days;
        Some(Campaign {
            start,
            days: first.days,
        })
    }
}

/// How many accounts may enrol: `cap` in all, `first_day` of them on the
/// campaign's first day and `per_day` more each day after; in a repeating
/// campaign, in each window, counted from its first day. Places not taken
/// on one day are there the next. `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Enrolment {
    pub cap: Option<u32>,
    pub first_day: Option<u32>,
    pub per_day: Option<u32>,
}

impl Enrolment {
    /// How many accounts may be enrolled by the end of `today`.
    pub fn allowed(&self, campaign: &Campaign, today: u32) -> u32 {
        let cap = self.cap.unwrap_or(u32::MAX);
        let paced = match (self.first_day, self.per_day) {
            (None, None) => u32::MAX,
            (first, per_day) => first.unwrap_or(0).saturating_add(
                per_day
                    .unwrap_or(0)
                    .saturating_mul(today.saturating_sub(campaign.start)),
            ),
        };
        cap.min(paced)
    }
}

/// The keys `/status` publishes: the first token's, listed under [`FIRST`],
/// and that of each day a daily token can be for, the campaign's second on,
/// under the secret's day-key epoch.
pub fn keys(secret: &Secret, campaign: &Campaign) -> Vec<DayKey> {
    let public = |key| hex::encode(OneKey(key).public());
    std::iter::once(DayKey {
        day: FIRST,
        key: public(secret.first_key()),
    })
    .chain(campaign.dailies(campaign.start).map(|day| DayKey {
        day,
        key: public(secret.day_key(day)),
    }))
    .collect()
}

/// Whether `requests` is what a sign-in on `first` makes: a `TokenRequest`
/// for the first token and one for each campaign day after `first`. The
/// blinded points themselves are checked when signed.
pub fn well_formed(requests: &[u8], campaign: &Campaign, first: u32) -> bool {
    campaign.runs(first) && requests.len() == campaign.requests(first) * REQUEST_LEN
}

/// One enrolled account: the day it signed in, the SHA-256 of the token
/// requests it was issued for, the day-key epoch they were recorded under,
/// and where its first token stands.
///
/// A record's first token is in one of three states: not yet signed (a new
/// record, until a wallet fetches its tokens at `/tokens`), signed (and
/// signed again whenever its own requests are presented), or withheld (the
/// record replaced one whose first token was signed or withheld, so its own
/// first request is never signed and no account is paid a first token
/// twice). `unsigned` and `withheld` say which; both false is signed.
///
/// `epoch`, `unsigned` and `withheld` were added to a record that had none
/// of them, and are left out of the file at their defaults, so a record
/// written before them reads as epoch 0 with its first token signed. That
/// is what it was, or may have been: such a record's first token was signed
/// if its wallet ever fetched its tokens, which the file does not say, and
/// reading it as unsigned would let a renewal with another wallet's
/// requests get a second first token. So the field is the inverted one,
/// `unsigned`, written only while true: a faucet at epoch 0 writes the same
/// file as before for every record whose first token has been signed, and
/// adds `"unsigned":true` only to a record between its sign-in and its
/// first fetch. `withheld` also reads the key `renewed`, which earlier
/// builds of the epoch wrote with the same meaning.
///
/// The file has no format number: the change is additive and a newer binary
/// reads an older file as it was meant. The one unsafe direction is an
/// older binary reading a record a newer one renewed: it ignores the
/// fields, so it would sign a withheld record's first request, which may be
/// another wallet's than the first token already paid, and would sign every
/// record whatever its epoch. Do not run an older faucet on records a
/// faucet with `day_key_epoch` above 0 wrote (its config is refused by an
/// older binary, which does not know the key, unless the key is taken out).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Enrolled {
    start: u32,
    requests: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    epoch: u32,
    /// The record's first request has not been signed yet. Marked false,
    /// and written out, before the first response leaves the faucet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsigned: bool,
    /// The record replaced one whose first token was signed, or itself
    /// withheld: its first request is never signed.
    #[serde(default, alias = "renewed", skip_serializing_if = "std::ops::Not::not")]
    withheld: bool,
}

impl Enrolled {
    /// Whether a first token was given out for this account, under this
    /// record or one it replaced, or is withheld: either way none is to be
    /// signed under a record that replaces it.
    fn first_out(&self) -> bool {
        self.withheld || !self.unsigned
    }
}

fn is_zero(epoch: &u32) -> bool {
    *epoch == 0
}

/// The accounts enrolled in the campaign, each by its nullifier. This is
/// all the faucet keeps about who signed in.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issued {
    accounts: HashMap<String, Enrolled>,
    /// The campaign is over: nothing more is recorded or written.
    #[serde(skip)]
    closed: bool,
}

/// Why an account is not issued tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The account is enrolled with another wallet's requests.
    Issued,
    /// Every place in the campaign is taken.
    Full,
    /// Today's places are taken; there are more tomorrow.
    Later,
    /// The campaign is over and its record gone.
    Closed,
}

/// What a sign-in on record is signed: its first day, and whether its first
/// request is (not for a record whose first token is withheld).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub start: u32,
    pub first: bool,
}

impl Issued {
    /// Record `requests`, of a sign-in on `start`, against `nullifier` at
    /// day-key `epoch`. An account with a record at `epoch` is let through
    /// with the same requests and refused with others. One with a record
    /// of another epoch has it replaced, renewed: it keeps its place, so
    /// none is needed and the count does not change, and the new record
    /// withholds its first token if the old one's was signed or withheld
    /// ([`Enrolled::first_out`]); if it never was, the new record's first
    /// request is signed as a new one's is. A new account needs a place:
    /// fewer than `allowed` enrolled so far, of `cap` in all. Whether the
    /// record changed.
    pub fn admit(
        &mut self,
        nullifier: &str,
        requests: &[u8],
        start: u32,
        allowed: u32,
        cap: u32,
        epoch: u32,
    ) -> Result<bool, Refused> {
        if self.closed {
            return Err(Refused::Closed);
        }
        let hash = hex::encode(Sha256::digest(requests));
        let withheld = match self.accounts.get(nullifier) {
            Some(enrolled) if enrolled.epoch == epoch && enrolled.requests == hash => {
                return Ok(false);
            }
            Some(enrolled) if enrolled.epoch == epoch => return Err(Refused::Issued),
            Some(enrolled) => enrolled.first_out(),
            None if self.accounts.len() >= cap as usize => return Err(Refused::Full),
            None if self.accounts.len() >= allowed as usize => return Err(Refused::Later),
            None => false,
        };
        self.accounts.insert(
            nullifier.to_owned(),
            Enrolled {
                start,
                requests: hash,
                epoch,
                unsigned: !withheld,
                withheld,
            },
        );
        Ok(true)
    }

    /// Put back what `nullifier` had on record before a change that could
    /// not be written out: the record it replaced, or none.
    fn restore(&mut self, nullifier: &str, before: Option<Enrolled>) {
        match before {
            Some(before) => self.accounts.insert(nullifier.to_owned(), before),
            None => self.accounts.remove(nullifier),
        };
    }

    /// The sign-in on `start` with `requests` on record at `epoch`, if
    /// there is one. A record of another epoch is never matched: its
    /// requests were made for day keys no longer in use, and signing them
    /// under the new ones would hand its wallet the new epoch's tokens
    /// without a sign-in.
    pub fn holds(&self, requests: &[u8], start: u32, epoch: u32) -> Option<Held> {
        self.holding(requests, start, epoch)
            .map(|(_, held, _)| held)
    }

    /// As [`Self::holds`], with the nullifier the sign-in is on record
    /// against and whether its first request is yet to be signed for the
    /// first time.
    fn holding(&self, requests: &[u8], start: u32, epoch: u32) -> Option<(String, Held, bool)> {
        let hash = hex::encode(Sha256::digest(requests));
        self.accounts
            .iter()
            .find(|(_, enrolled)| {
                enrolled.epoch == epoch && enrolled.start == start && enrolled.requests == hash
            })
            .map(|(nullifier, enrolled)| {
                let first = !enrolled.withheld;
                let held = Held { start, first };
                (nullifier.clone(), held, first && enrolled.unsigned)
            })
    }

    /// Whether the account behind `nullifier` has a record at `epoch`: one
    /// whose sign-in was checked under the rules of that epoch. An account
    /// with a record of an earlier epoch signs in as a new one does.
    pub fn enrolled_as(&self, nullifier: &str, epoch: u32) -> bool {
        self.accounts
            .get(nullifier)
            .is_some_and(|enrolled| enrolled.epoch == epoch)
    }

    /// How many accounts are enrolled.
    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// How many accounts have a record at `epoch`: renewed, or enrolled
    /// since it began.
    pub fn at(&self, epoch: u32) -> usize {
        self.accounts
            .values()
            .filter(|enrolled| enrolled.epoch == epoch)
            .count()
    }

    /// The highest epoch on record, if any account is.
    fn latest(&self) -> Option<u32> {
        self.accounts.values().map(|enrolled| enrolled.epoch).max()
    }
}

/// Signs token requests on record.
pub struct Issuer {
    issued: tokio::sync::Mutex<Issued>,
    /// The record's file, let go of (and its lock with it) once the
    /// record is closed, so the next window's can be opened while a
    /// sign-in of this one still holds it. Taken only under `issued`.
    file: tokio::sync::Mutex<Option<FileStorage>>,
    /// The day-key epoch records are made and signed at.
    epoch: u32,
}

impl Issuer {
    /// The record `file` holds, or an empty one written to it at once: a
    /// window's records exist from when it opens, so a check before the
    /// faucet starts (the mainnet unit's) can tell a restore that lost one
    /// from a window nobody has signed in to yet. Records are made and
    /// signed at day-key `epoch`; a record of a later one is refused, since
    /// lowering the epoch would bring back keys whose tokens were voided.
    pub async fn open(file: FileStorage, epoch: u32) -> anyhow::Result<Self> {
        let issued: Issued = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => {
                serde_json::from_slice(&bytes).context("reading the faucet's record of issuance")?
            }
            None => {
                let issued = Issued::default();
                file.save(&serde_json::to_vec(&issued)?)
                    .await
                    .map_err(|e| anyhow::anyhow!(e))
                    .context("writing the faucet's record of issuance")?;
                issued
            }
        };
        if let Some(latest) = issued.latest() {
            anyhow::ensure!(
                latest <= epoch,
                "the faucet's record of issuance holds sign-ins at day_key_epoch {latest}, above \
                 the {epoch} configured: the epoch is only ever raised, since an earlier one's \
                 day keys sign tokens that were voided"
            );
        }
        Ok(Issuer {
            issued: tokio::sync::Mutex::new(issued),
            file: tokio::sync::Mutex::new(Some(file)),
            epoch,
        })
    }

    /// The day-key epoch records are made and signed at.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// Whether no account is on record.
    pub async fn is_empty(&self) -> bool {
        self.issued.lock().await.is_empty()
    }

    /// Put `requests`, of a sign-in on `start`, on record for the account
    /// behind `nullifier`, or renew its record of an earlier epoch
    /// ([`Issued::admit`]): written out before it counts, so a restart
    /// cannot let the account join again with another wallet. A change that
    /// cannot be written is taken back, to the record it replaced.
    pub async fn admit(
        &self,
        nullifier: &str,
        requests: &[u8],
        start: u32,
        allowed: u32,
        cap: u32,
    ) -> anyhow::Result<Result<(), Refused>> {
        let mut issued = self.issued.lock().await;
        let before = issued.accounts.get(nullifier).cloned();
        match issued.admit(nullifier, requests, start, allowed, cap, self.epoch) {
            Ok(false) => Ok(Ok(())),
            Err(refused) => Ok(Err(refused)),
            Ok(true) => {
                let saved = async {
                    let file = self.file.lock().await;
                    file.as_ref()
                        .context("the record of issuance is closed")?
                        .save(&serde_json::to_vec(&*issued)?)
                        .await
                        .map_err(|e| anyhow::anyhow!(e))
                }
                .await;
                if let Err(e) = saved {
                    issued.restore(nullifier, before);
                    return Err(e.context("recording an issuance"));
                }
                Ok(Ok(()))
            }
        }
    }

    /// Hold the record as a sign-in being written does.
    #[cfg(test)]
    pub(super) async fn hold(&self) -> tokio::sync::MutexGuard<'_, Issued> {
        self.issued.lock().await
    }

    /// Whether the account behind `nullifier` has a record at the current
    /// epoch ([`Issued::enrolled_as`]).
    pub async fn enrolled_as(&self, nullifier: &str) -> bool {
        self.issued.lock().await.enrolled_as(nullifier, self.epoch)
    }

    /// How many accounts are enrolled.
    pub async fn enrolled(&self) -> usize {
        self.issued.lock().await.len()
    }

    /// How many accounts are enrolled, and how many of them have a record
    /// at the current epoch, read at once.
    pub async fn counts(&self) -> (usize, usize) {
        let issued = self.issued.lock().await;
        (issued.len(), issued.at(self.epoch))
    }

    /// Forget every enrolment and record no more: the campaign is over.
    /// Waits for a record being written, which holds the same lock, so the
    /// caller can delete the file knowing nothing writes it again.
    pub async fn clear(&self) {
        let mut issued = self.issued.lock().await;
        *issued = Issued {
            closed: true,
            ..Default::default()
        };
        self.file.lock().await.take();
    }

    /// Answer `requests`: the first token's and one for each day a daily
    /// token can be for, as a wallet makes them of every key [`keys`]
    /// lists. A wallet does not say when it signed in (one restored
    /// elsewhere does not know), so each campaign day is tried: if the
    /// first token's request and those for the days after it are a sign-in
    /// on record at the current epoch, the day of that sign-in and the
    /// responses to those, one `TokenResponse` after another, each signed
    /// with its own key. The first request of a record whose first token is
    /// withheld (a renewal of one whose first token was given out) is not
    /// signed: its responses are the day tokens' alone, and [`Held::first`]
    /// is false. A record's first request signed for the first time is
    /// marked signed and written out before the responses are returned.
    /// `None` when no such sign-in is on record at this epoch, a request
    /// holds a point its key cannot sign, or that mark cannot be written
    /// (the wallet asks again).
    pub async fn sign(
        &self,
        secret: &Secret,
        requests: &[u8],
        campaign: &Campaign,
    ) -> Option<(Held, Vec<u8>)> {
        // The day keys signed with are the secret's epoch's: records of
        // that epoch only.
        if secret.epoch() != self.epoch
            || requests.len() != campaign.requests(campaign.start) * REQUEST_LEN
        {
            return None;
        }
        let (first, dailies) = requests.split_at(REQUEST_LEN);
        let issued = self.issued.lock().await;
        let (nullifier, held, unsigned, dailies) =
            (campaign.start..campaign.end()).find_map(|start| {
                let dailies = &dailies[(start - campaign.start) as usize * REQUEST_LEN..];
                issued
                    .holding(&[first, dailies].concat(), start, self.epoch)
                    .map(|(nullifier, held, unsigned)| (nullifier, held, unsigned, dailies))
            })?;
        // A first request signed for the first time is marked so, and the
        // mark written out, before its response leaves the faucet, so that
        // a later renewal, after a restart too, withholds the first token.
        // The record is held until then, so no renewal reads it unmarked.
        // Signing again under a record so marked needs no write.
        let mut marking = unsigned.then_some(issued);
        let server = Server::<Suite>::new();
        let mut responses = Vec::with_capacity(campaign.requests(held.start) * RESPONSE_LEN);
        let days = campaign
            .dailies(held.start)
            .map(|day| secret.day_key(day))
            .zip(
                dailies
                    .as_chunks::<REQUEST_LEN>()
                    .0
                    .iter()
                    .map(|request| &request[..]),
            );
        let signing = held
            .first
            .then(|| (secret.first_key(), first))
            .into_iter()
            .chain(days);
        for (key, mut request) in signing {
            let request = TokenRequest::<Suite>::tls_deserialize(&mut request).ok()?;
            let response = server
                .issue_token_response(&OneKey(key), request)
                .await
                .ok()?;
            response.tls_serialize(&mut responses).ok()?;
        }
        if let Some(issued) = marking.as_mut() {
            issued.accounts.get_mut(&nullifier)?.unsigned = false;
            let saved = async {
                let file = self.file.lock().await;
                file.as_ref()
                    .context("the record of issuance is closed")?
                    .save(&serde_json::to_vec(&**issued)?)
                    .await
                    .map_err(|e| anyhow::anyhow!(e))
            }
            .await;
            if let Err(e) = saved {
                if let Some(enrolled) = issued.accounts.get_mut(&nullifier) {
                    enrolled.unsigned = true;
                }
                eprintln!("faucet: could not record a first token signed: {e:#}");
                return None;
            }
        }
        Some((held, responses))
    }
}

/// Which token one is: the first of an enrolment, or a day's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    First,
    Day,
}

/// A claim about to be paid, as written out before its coin is made: the
/// payment that coin would be in the faucet wallet's history. A restart
/// finds the token spent if that payment was saved and free if it was not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Paying {
    /// The day of a day's token; `None` for a first token.
    day: Option<u32>,
    /// The payment's id in the wallet's history, and its payee in hex.
    transfer: u64,
    to: String,
}

/// The nonces of the tokens redeemed: one day's daily tokens, and the
/// campaign's first tokens. A token held for a claim is in memory only
/// until the claim is about to make its coin: then it is written out as
/// being paid, with the payment it pays for ([`Paying`]), so a restart
/// between the coin and the record of it counts the token once.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spent {
    day: u32,
    nonces: HashSet<String>,
    #[serde(default)]
    first: HashSet<String>,
    /// The claims about to be paid when this was written.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    paying: HashMap<String, Paying>,
    /// The tokens held by claims under way, each with the day it was
    /// checked on.
    #[serde(skip)]
    held: HashMap<String, u32>,
    /// The campaign is over: nothing more is spent or written.
    #[serde(skip)]
    closed: bool,
}

impl Spent {
    /// Start spending `nonce` on `day`, unless it is spent or being spent.
    /// An earlier day's daily nonces are dropped: its tokens no longer
    /// verify. First tokens' nonces are kept for the campaign.
    pub fn reserve(&mut self, nonce: &Nonce, kind: Kind, day: u32) -> Result<(), Rejected> {
        if self.closed {
            return Err(Rejected::Token);
        }
        // The day only moves forward. A claim that read the clock before
        // midnight and gets here after a later one must not bring the day
        // back, which would forget the new day's spent tokens.
        if day > self.day {
            self.day = day;
            self.nonces.clear();
        } else if day < self.day && kind == Kind::Day {
            return Err(Rejected::Token);
        }
        let nonce = hex::encode(nonce);
        let spent = match kind {
            Kind::First => &self.first,
            Kind::Day => &self.nonces,
        };
        if spent.contains(&nonce) {
            return Err(Rejected::Spent);
        }
        // Held by a claim still being paid: it may yet be released.
        if self.held.contains_key(&nonce) {
            return Err(Rejected::Paying);
        }
        self.held.insert(nonce, day);
        Ok(())
    }

    /// The claim holding `nonce` is about to make its coin: the payment
    /// `transfer` to `to`.
    fn paying(&mut self, nonce: &Nonce, kind: Kind, transfer: u64, to: &[u8; 32]) {
        let nonce = hex::encode(nonce);
        let Some(&day) = self.held.get(&nonce) else {
            return;
        };
        let paying = Paying {
            day: (kind == Kind::Day).then_some(day),
            transfer,
            to: hex::encode(to),
        };
        self.paying.insert(nonce, paying);
    }

    /// The claim holding `nonce` made no coin: it holds the token still,
    /// with no payment to its name.
    fn unpaid(&mut self, nonce: &Nonce) {
        self.paying.remove(&hex::encode(nonce));
    }

    /// The token was paid: its nonce is spent.
    pub fn paid(&mut self, nonce: &Nonce, kind: Kind) {
        let nonce = hex::encode(nonce);
        self.paying.remove(&nonce);
        if self.held.remove(&nonce).is_some() {
            match kind {
                Kind::First => self.first.insert(nonce),
                Kind::Day => self.nonces.insert(nonce),
            };
        }
    }

    /// Take back a token that failed its check or was not paid.
    pub fn release(&mut self, nonce: &Nonce) {
        let nonce = hex::encode(nonce);
        self.paying.remove(&nonce);
        self.held.remove(&nonce);
    }

    /// Settle the claims a restart cut short: one whose payment `made`
    /// finds in the wallet's history spent its token, and any other left
    /// it free. How many of each.
    fn recover(&mut self, made: impl Fn(u64, &[u8; 32]) -> bool) -> (usize, usize) {
        let (mut paid, mut freed) = (0, 0);
        for (nonce, paying) in std::mem::take(&mut self.paying) {
            let to = hex::decode(&paying.to)
                .ok()
                .and_then(|to| <[u8; 32]>::try_from(to).ok());
            if !to.is_some_and(|to| made(paying.transfer, &to)) {
                freed += 1;
                continue;
            }
            paid += 1;
            match paying.day {
                None => {
                    self.first.insert(nonce);
                }
                // A day's token spent on a day since past needs no record:
                // it no longer verifies.
                Some(day) if day < self.day => {}
                Some(day) => {
                    if day > self.day {
                        self.day = day;
                        self.nonces.clear();
                    }
                    self.nonces.insert(nonce);
                }
            }
        }
        (paid, freed)
    }
}

/// One redemption's view of the spent nonces, as the `privacypass` server
/// asks for it. Its `commit` only says the token verified; the nonce stays
/// held until [`Redeemer::paid`] or [`Redeemer::release`].
struct Reserving<'a> {
    spent: &'a std::sync::Mutex<Spent>,
    kind: Kind,
    day: u32,
    /// Why the nonce was not held, which the server's own error does not
    /// tell apart.
    refused: std::sync::Mutex<Option<Rejected>>,
}

#[async_trait]
impl NonceStore for Reserving<'_> {
    async fn reserve(&self, nonce: &Nonce) -> bool {
        let reserved = self
            .spent
            .lock()
            .unwrap()
            .reserve(nonce, self.kind, self.day);
        *self.refused.lock().unwrap() = reserved.err();
        reserved.is_ok()
    }

    async fn commit(&self, _: &Nonce) {}

    async fn release(&self, nonce: &Nonce) {
        self.spent.lock().unwrap().release(nonce);
    }
}

/// Why a token is not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// Not a token of this faucet's, or not one for today.
    Token,
    /// Redeemed already: paid.
    Spent,
    /// Held by a claim still being paid, which spends it if it pays and
    /// releases it if not.
    Paying,
}

/// Checks tokens and keeps the spent nonces.
pub struct Redeemer {
    /// The digest of the challenge this faucet's tokens answer.
    challenge: [u8; 32],
    spent: std::sync::Mutex<Spent>,
    /// The record's file, held from the snapshot of `spent` to the end of
    /// its write, so two claims paid at once write one after the other and
    /// the later snapshot is the one left on disk. Let go of (and its lock
    /// with it) once the record is closed.
    saving: tokio::sync::Mutex<Option<FileStorage>>,
}

impl Redeemer {
    /// The spent tokens `file` holds, or an empty record written to it at
    /// once, as [`Issuer::open`] does.
    pub async fn open(file: FileStorage, issuer: &str) -> anyhow::Result<Self> {
        let spent = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => {
                serde_json::from_slice(&bytes).context("reading the faucet's spent tokens")?
            }
            None => {
                let spent = Spent::default();
                file.save(&serde_json::to_vec(&spent)?)
                    .await
                    .map_err(|e| anyhow::anyhow!(e))
                    .context("writing the faucet's spent tokens")?;
                spent
            }
        };
        Ok(Redeemer {
            challenge: challenge(issuer)
                .digest()
                .map_err(|e| anyhow::anyhow!("the faucet's url cannot name a token issuer: {e}"))?,
            spent: std::sync::Mutex::new(spent),
            saving: tokio::sync::Mutex::new(Some(file)),
        })
    }

    /// Whether no token is on record as spent or being paid.
    pub fn is_empty(&self) -> bool {
        let spent = self.spent.lock().unwrap();
        spent.nonces.is_empty() && spent.first.is_empty() && spent.paying.is_empty()
    }

    /// Check `token` on `day` of the campaign and hold its nonce: a first
    /// token on any of its days, a daily token on its own, under the day key
    /// of the secret's epoch, so a day token of an earlier epoch is
    /// [`Rejected::Token`]. The caller then
    /// pays what the kind is worth: [`Self::paying`] before it makes the
    /// coin and [`Self::paid`] once it has, or [`Self::release`] if nothing
    /// was paid.
    pub async fn reserve(
        &self,
        secret: &Secret,
        token: &[u8],
        campaign: &Campaign,
        day: u32,
    ) -> Result<(Nonce, Kind), Rejected> {
        if token.len() != TOKEN_LEN || !campaign.runs(day) {
            return Err(Rejected::Token);
        }
        let token =
            PrivateToken::<Suite>::tls_deserialize(&mut &token[..]).map_err(|_| Rejected::Token)?;
        // The authenticator covers the challenge digest and the key id, but
        // only as the token states them: both must be this faucet's own.
        if *token.challenge_digest() != self.challenge {
            return Err(Rejected::Token);
        }
        let first = OneKey(secret.first_key());
        let (key, kind) = if *token.token_key_id() == first.id() {
            (first, Kind::First)
        } else {
            let today = OneKey(secret.day_key(day));
            if !campaign.dailies(campaign.start).contains(&day)
                || *token.token_key_id() != today.id()
            {
                return Err(Rejected::Token);
            }
            (today, Kind::Day)
        };
        let nonce = token.nonce();
        let reserving = Reserving {
            spent: &self.spent,
            kind,
            day,
            refused: std::sync::Mutex::new(None),
        };
        Server::<Suite>::new()
            .redeem_token(&key, &reserving, token)
            .await
            .map_err(|e| match e {
                privacypass::common::errors::RedeemTokenError::DoubleSpending => {
                    reserving.refused.lock().unwrap().unwrap_or(Rejected::Spent)
                }
                _ => Rejected::Token,
            })?;
        Ok((nonce, kind))
    }

    /// Settle the claims a restart cut short, written out as being paid
    /// ([`Self::paying`]) and neither paid nor taken back since: `made`
    /// says whether the faucet's wallet saved the payment with that id to
    /// that payee. The token of one it saved is spent, as the coin is made
    /// and will be published; the token of one it did not is free again.
    /// How many of each. Before the faucet pays anything, so that no later
    /// payment can take the id of one never made.
    pub async fn recover(
        &self,
        made: impl Fn(u64, &[u8; 32]) -> bool,
    ) -> anyhow::Result<(usize, usize)> {
        let saving = self.saving.lock().await;
        let (settled, bytes) = {
            let mut spent = self.spent.lock().unwrap();
            let settled = spent.recover(made);
            (settled, serde_json::to_vec(&*spent)?)
        };
        if settled != (0, 0)
            && let Some(file) = saving.as_ref()
        {
            file.save(&bytes).await.map_err(|e| anyhow::anyhow!(e))?;
        }
        Ok(settled)
    }

    /// The claim holding `nonce` is about to make its coin, the payment
    /// `transfer` to `to` in the faucet wallet's history: written out
    /// before the coin is, so a restart between the two finds the token
    /// with its payment ([`Self::recover`]). The caller holds the wallet
    /// from here until [`Self::paid`] or [`Self::unpaid`], so the id is
    /// this claim's alone. An error means nothing was written, and the
    /// claim must not be paid.
    pub async fn paying(
        &self,
        nonce: &Nonce,
        kind: Kind,
        transfer: u64,
        to: &[u8; 32],
    ) -> anyhow::Result<()> {
        let written = self
            .write(|spent| spent.paying(nonce, kind, transfer, to))
            .await;
        if written.is_err() {
            self.spent.lock().unwrap().unpaid(nonce);
        }
        written
    }

    /// The claim holding `nonce` made no coin: it is written out as paying
    /// for nothing, and holds the token until it tries again or lets go
    /// ([`Self::release`]).
    pub async fn unpaid(&self, nonce: &Nonce) -> anyhow::Result<()> {
        self.write(|spent| spent.unpaid(nonce)).await
    }

    /// The token with `nonce` was paid: spent, and written out.
    pub async fn paid(&self, nonce: &Nonce, kind: Kind) -> anyhow::Result<()> {
        self.write(|spent| spent.paid(nonce, kind)).await
    }

    /// Change the record and write it out, one write at a time. Nothing is
    /// written once the campaign is over.
    async fn write(&self, change: impl FnOnce(&mut Spent)) -> anyhow::Result<()> {
        let saving = self.saving.lock().await;
        let Some(file) = saving.as_ref() else {
            return Ok(());
        };
        let bytes = {
            let mut spent = self.spent.lock().unwrap();
            if spent.closed {
                return Ok(());
            }
            change(&mut spent);
            serde_json::to_vec(&*spent)?
        };
        file.save(&bytes).await.map_err(|e| anyhow::anyhow!(e))
    }

    /// The token with `nonce` was not paid: it may be redeemed again.
    pub fn release(&self, nonce: &Nonce) {
        self.spent.lock().unwrap().release(nonce);
    }

    /// Forget every spent token and record no more: the campaign is over.
    /// Waits for a record being written, so the caller can delete the file
    /// knowing nothing writes it again.
    pub async fn clear(&self) {
        let mut saving = self.saving.lock().await;
        *self.spent.lock().unwrap() = Spent {
            closed: true,
            ..Default::default()
        };
        saving.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_wallet::faucet_tokens::{DayToken, requests, tokens};

    const ISSUER: &str = "https://faucet.example";
    /// 2026-11-14.
    const TODAY: u32 = 20_771;
    /// Fourteen days from today.
    const CAMPAIGN: Campaign = Campaign {
        start: TODAY,
        days: 14,
    };
    const ANYONE: u32 = u32::MAX;

    fn file(name: &str) -> FileStorage {
        let dir = std::env::temp_dir().join(format!(
            "glass-faucet-tokens-{name}-{}-{}",
            std::process::id(),
            rand::rng().random::<u64>()
        ));
        FileStorage::open(dir.join("file.json")).unwrap()
    }

    /// The keys a sign-in on `first` asks for: the first token's and those
    /// of the days after it.
    fn signing_in(secret: &Secret, first: u32) -> Vec<DayKey> {
        keys(secret, &CAMPAIGN)
            .into_iter()
            .filter(|key| key.day == FIRST || key.day > first)
            .collect()
    }

    fn token(mine: &[DayToken], day: u32) -> Vec<u8> {
        hex::decode(&mine.iter().find(|t| t.day == day).unwrap().token).unwrap()
    }

    #[test]
    fn a_campaign_publishes_the_first_key_and_one_for_each_later_day() {
        let secret = Secret::test(1);
        let all = keys(&secret, &CAMPAIGN);
        assert_eq!(all.len(), 14);
        assert_eq!(all[0].day, FIRST);
        assert_eq!((all[1].day, all[13].day), (TODAY + 1, TODAY + 13));
        assert!(CAMPAIGN.runs(TODAY) && CAMPAIGN.runs(TODAY + 13));
        assert!(!CAMPAIGN.runs(TODAY - 1) && !CAMPAIGN.runs(TODAY + 14));
        assert!(CAMPAIGN.over(TODAY + 14) && !CAMPAIGN.over(TODAY + 13));
        // A sign-in on the first day asks for fourteen tokens, one on the
        // eighth for the first token and six days, one on the last for the
        // first token alone.
        for (first, count) in [(TODAY, 14), (TODAY + 7, 7), (TODAY + 13, 1)] {
            assert_eq!(signing_in(&secret, first).len(), count);
            assert!(well_formed(&vec![0; count * REQUEST_LEN], &CAMPAIGN, first));
            assert!(!well_formed(
                &vec![0; (count + 1) * REQUEST_LEN],
                &CAMPAIGN,
                first
            ));
        }
        assert!(!well_formed(&[0; REQUEST_LEN], &CAMPAIGN, TODAY + 14));
        assert!(!well_formed(
            &vec![0; 15 * REQUEST_LEN],
            &CAMPAIGN,
            TODAY - 1
        ));
    }

    #[test]
    fn a_nullifier_names_one_account_under_one_secret() {
        let secret = Secret::test(1);
        let n = nullifier(&secret, "github", "42");
        assert_eq!(n, nullifier(&secret, "github", "42"));
        assert_ne!(n, nullifier(&secret, "x", "42"));
        assert_ne!(n, nullifier(&secret, "github", "43"));
        assert_ne!(n, nullifier(&Secret::test(2), "github", "42"));
        // The provider and the id cannot run into each other.
        assert_ne!(nullifier(&secret, "x", "1"), nullifier(&secret, "x1", ""));
        assert!(!n.contains("42"));
    }

    #[test]
    fn an_account_is_enrolled_once_with_one_wallets_requests() {
        let mut issued = Issued::default();
        let admit = |issued: &mut Issued, account: &str, requests: &[u8], day: u32| {
            issued.admit(account, requests, day, ANYONE, ANYONE, 0)
        };
        assert_eq!(
            admit(&mut issued, "account", b"first wallet", TODAY),
            Ok(true)
        );
        // The same wallet again: nothing new to record, whenever it asks.
        assert_eq!(
            admit(&mut issued, "account", b"first wallet", TODAY),
            Ok(false)
        );
        assert_eq!(
            admit(&mut issued, "account", b"first wallet", TODAY + 5),
            Ok(false)
        );
        // Another wallet is refused for the whole campaign.
        for day in [TODAY, TODAY + 13] {
            assert_eq!(
                admit(&mut issued, "account", b"second wallet", day),
                Err(Refused::Issued)
            );
        }
        assert!(issued.holds(b"first wallet", TODAY, 0).is_some());
        assert!(issued.holds(b"first wallet", TODAY + 1, 0).is_none());
        assert!(issued.holds(b"second wallet", TODAY, 0).is_none());
        // Another account is not held up by it.
        assert_eq!(
            admit(&mut issued, "other", b"second wallet", TODAY + 3),
            Ok(true)
        );
        assert_eq!(issued.len(), 2);
    }

    #[test]
    fn places_open_day_by_day_up_to_the_cap() {
        let limit = Enrolment {
            cap: Some(5),
            first_day: Some(2),
            per_day: Some(1),
        };
        assert_eq!(limit.allowed(&CAMPAIGN, TODAY), 2);
        assert_eq!(limit.allowed(&CAMPAIGN, TODAY + 2), 4);
        assert_eq!(limit.allowed(&CAMPAIGN, TODAY + 9), 5);
        assert_eq!(Enrolment::default().allowed(&CAMPAIGN, TODAY), u32::MAX);
        let capped = Enrolment {
            cap: Some(5),
            ..Default::default()
        };
        assert_eq!(capped.allowed(&CAMPAIGN, TODAY), 5);

        let mut issued = Issued::default();
        let mut admit = |account: &str, day: u32| {
            issued.admit(
                account,
                account.as_bytes(),
                day,
                limit.allowed(&CAMPAIGN, day),
                5,
                0,
            )
        };
        assert_eq!(admit("a", TODAY), Ok(true));
        assert_eq!(admit("b", TODAY), Ok(true));
        assert_eq!(admit("c", TODAY), Err(Refused::Later));
        // One enrolled already is let through all the same.
        assert_eq!(admit("a", TODAY), Ok(false));
        assert_eq!(admit("c", TODAY + 1), Ok(true));
        assert_eq!(admit("d", TODAY + 1), Err(Refused::Later));
        // A day nobody came leaves its place for the next.
        assert_eq!(admit("d", TODAY + 3), Ok(true));
        assert_eq!(admit("e", TODAY + 3), Ok(true));
        assert_eq!(admit("f", TODAY + 3), Err(Refused::Full));
        assert_eq!(admit("f", TODAY + 13), Err(Refused::Full));
    }

    #[tokio::test]
    async fn the_first_token_is_good_any_day_and_a_days_token_only_that_day() {
        let secret = Secret::test(7);
        let wallet = [9u8; 32];
        // Signed in on the campaign's third day.
        let first = TODAY + 2;
        let days = signing_in(&secret, first);
        let asked = requests(&wallet, ISSUER, "github", &days).unwrap();
        assert!(well_formed(&asked, &CAMPAIGN, first));
        // What the wallet presents to fetch them: a request for every key.
        let all = requests(&wallet, ISSUER, "github", &keys(&secret, &CAMPAIGN)).unwrap();

        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        assert_eq!(
            issuer.sign(&secret, &all, &CAMPAIGN).await,
            None,
            "not on record"
        );
        assert_eq!(
            issuer
                .admit("account", &asked, first, ANYONE, ANYONE)
                .await
                .unwrap(),
            Ok(())
        );
        let (held, responses) = issuer.sign(&secret, &all, &CAMPAIGN).await.unwrap();
        assert_eq!(
            held,
            Held {
                start: first,
                first: true
            }
        );
        // Signing is repeatable: a restored wallet asks again.
        let (_, again) = issuer.sign(&secret, &all, &CAMPAIGN).await.unwrap();
        let mine = tokens(&wallet, ISSUER, "github", &days, &responses).unwrap();
        assert_eq!(
            mine,
            tokens(&wallet, ISSUER, "github", &days, &again).unwrap()
        );
        // The first token and the eleven days left.
        assert_eq!(mine.len(), 12);
        assert_eq!(
            (mine[0].day, mine[1].day, mine[11].day),
            (FIRST, first + 1, TODAY + 13)
        );
        // Another wallet's requests find nothing; nor do ragged ones.
        let other = requests(&[1u8; 32], ISSUER, "github", &keys(&secret, &CAMPAIGN)).unwrap();
        assert_eq!(issuer.sign(&secret, &other, &CAMPAIGN).await, None);
        for bad in [&all[REQUEST_LEN..], &all[1..], &asked[..]] {
            assert_eq!(issuer.sign(&secret, bad, &CAMPAIGN).await, None);
        }

        let redeemer = Redeemer::open(file("redeemer"), ISSUER).await.unwrap();
        // A later day's token is not today's, nor is one for another issuer.
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, first + 2), &CAMPAIGN, first + 1)
                .await,
            Err(Rejected::Token)
        );
        let elsewhere = Redeemer::open(file("elsewhere"), "https://other.example")
            .await
            .unwrap();
        assert_eq!(
            elsewhere
                .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, first)
                .await,
            Err(Rejected::Token)
        );
        let mut forged = token(&mine, FIRST);
        *forged.last_mut().unwrap() ^= 1;
        assert_eq!(
            redeemer.reserve(&secret, &forged, &CAMPAIGN, first).await,
            Err(Rejected::Token)
        );

        // The first token, on the day of the sign-in.
        let (nonce, kind) = redeemer
            .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, first)
            .await
            .unwrap();
        assert_eq!(kind, Kind::First);
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, first)
                .await,
            Err(Rejected::Paying),
            "while it is being paid"
        );
        // Not paid: it may be tried again, on a later day too.
        redeemer.release(&nonce);
        let (nonce, _) = redeemer
            .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, first + 4)
            .await
            .unwrap();
        redeemer.paid(&nonce, Kind::First).await.unwrap();
        // Once paid it stays spent for the campaign.
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, first + 9)
                .await,
            Err(Rejected::Spent)
        );
        // A day's token works on its day, once, and not the day after.
        let day = first + 9;
        let (nonce, kind) = redeemer
            .reserve(&secret, &token(&mine, day), &CAMPAIGN, day)
            .await
            .unwrap();
        assert_eq!(kind, Kind::Day);
        redeemer.paid(&nonce, kind).await.unwrap();
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, day), &CAMPAIGN, day)
                .await,
            Err(Rejected::Spent)
        );
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, day), &CAMPAIGN, day + 1)
                .await,
            Err(Rejected::Token)
        );
        // Nothing is redeemed once the campaign is over.
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, TODAY + 13), &CAMPAIGN, TODAY + 14)
                .await,
            Err(Rejected::Token)
        );
    }

    #[tokio::test]
    async fn a_sign_in_on_the_last_day_gets_the_first_token_alone() {
        let secret = Secret::test(7);
        let wallet = [9u8; 32];
        let last = TODAY + 13;
        let days = signing_in(&secret, last);
        let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        assert_eq!(
            issuer
                .admit("account", &asked, last, ANYONE, ANYONE)
                .await
                .unwrap(),
            Ok(())
        );
        let all = requests(&wallet, ISSUER, "x", &keys(&secret, &CAMPAIGN)).unwrap();
        let (held, responses) = issuer.sign(&secret, &all, &CAMPAIGN).await.unwrap();
        assert_eq!(held.start, last);
        let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].day, FIRST);
    }

    #[tokio::test]
    async fn spent_tokens_survive_a_restart_and_tokens_being_paid_do_not() {
        let secret = Secret::test(7);
        let days = signing_in(&secret, TODAY);
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        let mut firsts = Vec::new();
        for wallet in [[1u8; 32], [2u8; 32]] {
            let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
            let account = hex::encode(wallet);
            assert_eq!(
                issuer
                    .admit(&account, &asked, TODAY, ANYONE, ANYONE)
                    .await
                    .unwrap(),
                Ok(())
            );
            let (_, responses) = issuer.sign(&secret, &asked, &CAMPAIGN).await.unwrap();
            let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
            firsts.push(token(&mine, FIRST));
        }
        // One lock on the file at a time: reopened once the first is dropped.
        let path = file("spent").path().to_owned();
        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        let (paid, kind) = redeemer
            .reserve(&secret, &firsts[0], &CAMPAIGN, TODAY)
            .await
            .unwrap();
        redeemer.paid(&paid, kind).await.unwrap();
        redeemer
            .reserve(&secret, &firsts[1], &CAMPAIGN, TODAY)
            .await
            .unwrap();
        drop(redeemer);
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(written.contains(&hex::encode(paid)));

        // A first token stays spent across a restart and into later days.
        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        assert_eq!(
            redeemer
                .reserve(&secret, &firsts[0], &CAMPAIGN, TODAY + 3)
                .await,
            Err(Rejected::Spent)
        );
        redeemer
            .reserve(&secret, &firsts[1], &CAMPAIGN, TODAY + 3)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_claim_cut_short_by_a_restart_spends_its_token_only_if_its_payment_was_made() {
        let secret = Secret::test(7);
        let days = signing_in(&secret, TODAY);
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        let mut mine = Vec::new();
        for wallet in [[1u8; 32], [2u8; 32], [3u8; 32]] {
            let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
            issuer
                .admit(&hex::encode(wallet), &asked, TODAY, ANYONE, ANYONE)
                .await
                .unwrap()
                .unwrap();
            let (_, responses) = issuer.sign(&secret, &asked, &CAMPAIGN).await.unwrap();
            mine.push(tokens(&wallet, ISSUER, "x", &days, &responses).unwrap());
        }
        let day = TODAY + 1;
        let (made, unmade, daily, withdrawn) = (
            token(&mine[0], FIRST),
            token(&mine[1], FIRST),
            token(&mine[2], day),
            token(&mine[2], FIRST),
        );
        let path = file("spent").path().to_owned();
        let open = || async {
            Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
                .await
                .unwrap()
        };
        let (payee, other) = ([8u8; 32], [9u8; 32]);

        // Three claims are stopped between the record of their token and
        // that of its coin; a fourth made no coin and said so.
        let redeemer = open().await;
        for (token, transfer) in [(&made, 4), (&unmade, 5), (&daily, 6)] {
            let (nonce, kind) = redeemer
                .reserve(&secret, token, &CAMPAIGN, day)
                .await
                .unwrap();
            redeemer
                .paying(&nonce, kind, transfer, &payee)
                .await
                .unwrap();
        }
        let (nonce, kind) = redeemer
            .reserve(&secret, &withdrawn, &CAMPAIGN, day)
            .await
            .unwrap();
        redeemer.paying(&nonce, kind, 7, &payee).await.unwrap();
        redeemer.unpaid(&nonce).await.unwrap();
        // It holds its token until it lets go.
        assert_eq!(
            redeemer.reserve(&secret, &withdrawn, &CAMPAIGN, day).await,
            Err(Rejected::Paying)
        );
        drop(redeemer);
        let written: Spent = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written.paying.len(), 3);
        assert!(written.first.is_empty() && written.nonces.is_empty());

        // The wallet saved payments 4 and 6 to the payee, and another's as
        // 5: the id alone does not make a payment this claim's.
        let redeemer = open().await;
        let history = |transfer: u64, to: &[u8; 32]| match transfer {
            4 | 6 => *to == payee,
            5 | 7 => *to == other,
            _ => false,
        };
        assert_eq!(redeemer.recover(history).await.unwrap(), (2, 1));
        for (token, expected) in [
            (&made, Err(Rejected::Spent)),
            (&daily, Err(Rejected::Spent)),
        ] {
            assert_eq!(
                redeemer
                    .reserve(&secret, token, &CAMPAIGN, day)
                    .await
                    .map(|_| ()),
                expected
            );
        }
        for free in [&unmade, &withdrawn] {
            let (nonce, _) = redeemer
                .reserve(&secret, free, &CAMPAIGN, day)
                .await
                .unwrap();
            redeemer.release(&nonce);
        }
        // Settled once, and written out: a second restart has nothing to
        // settle, whatever the wallet's history holds by then.
        drop(redeemer);
        let written: Spent = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(written.paying.is_empty());
        assert_eq!((written.first.len(), written.nonces.len()), (1, 1));
        let redeemer = open().await;
        assert_eq!(redeemer.recover(|_, _| true).await.unwrap(), (0, 0));
        assert!(
            redeemer
                .reserve(&secret, &unmade, &CAMPAIGN, day)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_token_that_cannot_be_written_out_is_not_being_paid() {
        let secret = Secret::test(7);
        let wallet = [1u8; 32];
        let days = signing_in(&secret, TODAY);
        let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        issuer
            .admit("account", &asked, TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        let (_, responses) = issuer.sign(&secret, &asked, &CAMPAIGN).await.unwrap();
        let first = token(
            &tokens(&wallet, ISSUER, "x", &days, &responses).unwrap(),
            FIRST,
        );
        let path = file("spent").path().to_owned();
        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        let (nonce, kind) = redeemer
            .reserve(&secret, &first, &CAMPAIGN, TODAY)
            .await
            .unwrap();
        // A directory where the record's temporary file goes fails the
        // write.
        let blocked = path.with_file_name("file.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(redeemer.paying(&nonce, kind, 0, &[8u8; 32]).await.is_err());
        std::fs::remove_dir(&blocked).unwrap();
        // The next write does not carry it: nothing names payment 0.
        redeemer.unpaid(&nonce).await.unwrap();
        let written: Spent = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(written.paying.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn claims_paid_at_once_all_reach_the_record() {
        let secret = Secret::test(7);
        let days = signing_in(&secret, TODAY);
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        let path = file("spent").path().to_owned();
        let redeemer = std::sync::Arc::new(
            Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
                .await
                .unwrap(),
        );
        let mut held = Vec::new();
        for wallet in 0..24u8 {
            let wallet = [wallet; 32];
            let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
            issuer
                .admit(&hex::encode(wallet), &asked, TODAY, ANYONE, ANYONE)
                .await
                .unwrap()
                .unwrap();
            let (_, responses) = issuer.sign(&secret, &asked, &CAMPAIGN).await.unwrap();
            let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
            held.push(
                redeemer
                    .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, TODAY)
                    .await
                    .unwrap(),
            );
        }
        let paying: Vec<_> = held
            .iter()
            .map(|&(nonce, kind)| {
                let redeemer = redeemer.clone();
                tokio::spawn(async move { redeemer.paid(&nonce, kind).await })
            })
            .collect();
        for paid in paying {
            paid.await.unwrap().unwrap();
        }
        // The file is whole and holds every one of them.
        let written: Spent = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written.first.len(), 24);
        for (nonce, _) in &held {
            assert!(written.first.contains(&hex::encode(nonce)));
        }
    }

    #[tokio::test]
    async fn the_record_of_issuance_survives_a_restart_without_account_ids() {
        let secret = Secret::test(3);
        let account = nullifier(&secret, "github", "octocat-583231");
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        assert_eq!(
            issuer
                .admit(&account, b"requests", TODAY, ANYONE, ANYONE)
                .await
                .unwrap(),
            Ok(())
        );
        drop(issuer);
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(written.contains(&account));
        assert!(!written.contains("583231") && !written.contains("github"));
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        assert_eq!(issuer.enrolled().await, 1);
        assert_eq!(
            issuer
                .admit(&account, b"other requests", TODAY + 1, ANYONE, ANYONE)
                .await
                .unwrap(),
            Err(Refused::Issued)
        );
        // Once the campaign is over nothing is recorded, and the file,
        // which the faucet deletes then, is not written again.
        issuer.clear().await;
        assert_eq!(issuer.enrolled().await, 0);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            issuer
                .admit("late", b"requests", TODAY + 13, ANYONE, ANYONE)
                .await
                .unwrap(),
            Err(Refused::Closed)
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_claim_that_read_the_clock_before_midnight_does_not_forget_the_new_days_tokens() {
        let secret = Secret::test(7);
        let wallet = [9u8; 32];
        let days = signing_in(&secret, TODAY);
        let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
        let issuer = Issuer::open(file("issuer"), 0).await.unwrap();
        issuer
            .admit("account", &asked, TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        let (_, responses) = issuer.sign(&secret, &asked, &CAMPAIGN).await.unwrap();
        let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
        let path = file("spent").path().to_owned();
        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        // The second day's token is paid on the second day.
        let (nonce, kind) = redeemer
            .reserve(&secret, &token(&mine, TODAY + 1), &CAMPAIGN, TODAY + 1)
            .await
            .unwrap();
        redeemer.paid(&nonce, kind).await.unwrap();
        // A claim that took the day before as today arrives late: its own
        // token is the first, which is good any day, and the second day's
        // stays spent. A day's token for a day now past is refused.
        let (first, kind) = redeemer
            .reserve(&secret, &token(&mine, FIRST), &CAMPAIGN, TODAY)
            .await
            .unwrap();
        redeemer.paid(&first, kind).await.unwrap();
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, TODAY + 1), &CAMPAIGN, TODAY + 1)
                .await,
            Err(Rejected::Spent)
        );
        // Over: a claim still being paid records nothing, and the deleted
        // file is not written again.
        let (pending, kind) = redeemer
            .reserve(&secret, &token(&mine, TODAY + 2), &CAMPAIGN, TODAY + 2)
            .await
            .unwrap();
        redeemer.clear().await;
        std::fs::remove_file(&path).unwrap();
        redeemer.paid(&pending, kind).await.unwrap();
        assert!(!path.exists());
        assert_eq!(
            redeemer
                .reserve(&secret, &token(&mine, TODAY + 3), &CAMPAIGN, TODAY + 3)
                .await,
            Err(Rejected::Token)
        );
    }

    #[test]
    fn epoch_0_day_keys_are_those_derived_before_epochs_existed() {
        let secret = Secret::test(5);
        // The derivation as it was: the day alone behind the label.
        let before = |day: u32| {
            let mut mac = Hmac::<Sha256>::new_from_slice(&[5; 32]).unwrap();
            mac.update(b"glass faucet day key");
            mac.update(&[0]);
            mac.update(&4u32.to_le_bytes());
            mac.update(&day.to_le_bytes());
            let seed: [u8; 32] = mac.finalize().into_bytes().into();
            hex::encode(OneKey(VoprfServer::new_from_seed(&seed, b"PrivacyPass").unwrap()).public())
        };
        let published = keys(&secret, &CAMPAIGN);
        for key in &published[1..] {
            assert_eq!(key.key, before(key.day));
        }

        // Another epoch: every day key differs, the first key does not.
        let raised = keys(&Secret::test_at(5, 1), &CAMPAIGN);
        assert_eq!(raised[0], published[0]);
        for (old, new) in published[1..].iter().zip(&raised[1..]) {
            assert_eq!(old.day, new.day);
            assert_ne!(old.key, new.key);
        }
        assert_ne!(raised[1..], keys(&Secret::test_at(5, 2), &CAMPAIGN)[1..]);
    }

    #[test]
    fn a_record_of_an_earlier_epoch_is_renewed_without_a_place() {
        let mut issued = Issued::default();
        assert_eq!(issued.admit("old", b"old wallet", TODAY, 1, 1, 0), Ok(true));
        assert!(issued.accounts["old"].unsigned);
        // Its first token is signed, as a wallet's first fetch does.
        issued.accounts.get_mut("old").unwrap().unsigned = false;
        // At epoch 1 the campaign is full, and the account enrolled at 0
        // is let in all the same, with any wallet's requests, and is
        // still one account.
        assert_eq!(
            issued.admit("new", b"new", TODAY + 2, 1, 1, 1),
            Err(Refused::Full)
        );
        assert!(!issued.enrolled_as("old", 1) && issued.enrolled_as("old", 0));
        assert_eq!(
            issued.admit("old", b"another wallet", TODAY + 2, 1, 1, 1),
            Ok(true)
        );
        assert_eq!(issued.len(), 1);
        assert_eq!((issued.at(0), issued.at(1)), (0, 1));
        assert!(issued.enrolled_as("old", 1) && !issued.enrolled_as("old", 0));
        assert_eq!(
            issued.accounts["old"],
            Enrolled {
                start: TODAY + 2,
                requests: hex::encode(Sha256::digest(b"another wallet")),
                epoch: 1,
                unsigned: false,
                withheld: true,
            }
        );
        // At its own epoch now: the same requests pass, others are refused.
        assert_eq!(
            issued.admit("old", b"another wallet", TODAY + 3, 1, 1, 1),
            Ok(false)
        );
        assert_eq!(
            issued.admit("old", b"old wallet", TODAY + 3, 1, 1, 1),
            Err(Refused::Issued)
        );
        // Only the renewed sign-in is held, at its epoch, without its first.
        assert_eq!(issued.holds(b"old wallet", TODAY, 0), None);
        assert_eq!(issued.holds(b"another wallet", TODAY + 2, 0), None);
        assert_eq!(
            issued.holds(b"another wallet", TODAY + 2, 1),
            Some(Held {
                start: TODAY + 2,
                first: false
            })
        );
        // Renewed again at a later epoch, it stays withheld.
        assert_eq!(issued.admit("old", b"third", TODAY + 4, 0, 0, 2), Ok(true));
        assert!(issued.accounts["old"].withheld);
        // A new account at epoch 1 needs a place, and is not withheld.
        let mut roomy = Issued::default();
        assert_eq!(roomy.admit("new", b"new", TODAY, 5, 5, 1), Ok(true));
        assert_eq!(
            roomy.holds(b"new", TODAY, 1),
            Some(Held {
                start: TODAY,
                first: true
            })
        );
    }

    #[test]
    fn a_record_written_before_epochs_reads_as_epoch_0() {
        let old = r#"{"accounts":{"n":{"start":20771,"requests":"ab"}}}"#;
        let issued: Issued = serde_json::from_str(old).unwrap();
        assert_eq!(
            issued.accounts["n"],
            Enrolled {
                start: 20771,
                requests: "ab".into(),
                epoch: 0,
                unsigned: false,
                withheld: false,
            }
        );
        // Its first token reads as signed: a renewal withholds it.
        assert!(issued.accounts["n"].first_out());
        // And an epoch-0 record is written as it was.
        assert_eq!(serde_json::to_string(&issued).unwrap(), old);
        // A record an earlier build of the epoch renewed reads as withheld.
        let hash = hex::encode(Sha256::digest(b"r"));
        let renewed = format!(
            r#"{{"accounts":{{"n":{{"start":20771,"requests":"{hash}","epoch":1,"renewed":true}}}}}}"#
        );
        let issued: Issued = serde_json::from_str(&renewed).unwrap();
        assert!(issued.accounts["n"].withheld && !issued.accounts["n"].unsigned);
        assert_eq!(
            issued.holds(b"r", 20771, 1),
            Some(Held {
                start: 20771,
                first: false
            })
        );
    }

    #[tokio::test]
    async fn a_renewal_that_cannot_be_written_leaves_the_old_record() {
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        issuer
            .admit("account", b"old", TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        drop(issuer);
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 1)
            .await
            .unwrap();
        let blocked = path.with_file_name("file.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert!(
            issuer
                .admit("account", b"new", TODAY + 1, ANYONE, ANYONE)
                .await
                .is_err()
        );
        std::fs::remove_dir(&blocked).unwrap();
        let held = issuer.hold().await;
        assert_eq!(held.accounts["account"].epoch, 0);
        assert!(held.holds(b"old", TODAY, 0).is_some());
        drop(held);
        // Written once it can be; then the faucet may not go back to an
        // earlier epoch than its records hold.
        issuer
            .admit("account", b"new", TODAY + 1, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        drop(issuer);
        assert!(
            Issuer::open(FileStorage::open(&path).unwrap(), 0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_raised_epoch_voids_day_tokens_and_signs_only_renewed_day_tokens() {
        let (old, new) = (Secret::test_at(7, 0), Secret::test_at(7, 1));
        let wallet = [9u8; 32];
        let first = TODAY + 1;
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        let days = signing_in(&old, first);
        let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
        issuer
            .admit("account", &asked, first, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        let all = requests(&wallet, ISSUER, "x", &keys(&old, &CAMPAIGN)).unwrap();
        let (_, responses) = issuer.sign(&old, &all, &CAMPAIGN).await.unwrap();
        let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
        drop(issuer);

        // The epoch is raised. The old record's requests are not signed,
        // under either epoch's keys, nor are the wallet's requests for the
        // new keys, until it signs in again.
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 1)
            .await
            .unwrap();
        let again = requests(&wallet, ISSUER, "x", &keys(&new, &CAMPAIGN)).unwrap();
        assert_eq!(issuer.sign(&new, &all, &CAMPAIGN).await, None);
        assert_eq!(issuer.sign(&old, &all, &CAMPAIGN).await, None);
        assert_eq!(issuer.sign(&new, &again, &CAMPAIGN).await, None);
        // A sign-in on the last day asks for the first token alone, whose
        // request is the same at every epoch: still not signed.
        let last = TODAY + 13;
        let alone = requests(&[3u8; 32], ISSUER, "x", &signing_in(&old, last)).unwrap();
        let late_path = file("last").path().to_owned();
        let at_0 = Issuer::open(FileStorage::open(&late_path).unwrap(), 0)
            .await
            .unwrap();
        at_0.admit("late", &alone, last, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        drop(at_0);
        let at_1 = Issuer::open(FileStorage::open(&late_path).unwrap(), 1)
            .await
            .unwrap();
        let late = requests(&[3u8; 32], ISSUER, "x", &keys(&new, &CAMPAIGN)).unwrap();
        assert_eq!(&late[..REQUEST_LEN], &alone[..]);
        assert_eq!(at_1.sign(&new, &late, &CAMPAIGN).await, None);

        // Signed in again on a later day: day tokens for the days after it,
        // and no first token.
        let renewal = TODAY + 4;
        let renewed_days = signing_in(&new, renewal);
        let asked = requests(&wallet, ISSUER, "x", &renewed_days).unwrap();
        issuer
            .admit("account", &asked, renewal, 0, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(issuer.counts().await, (1, 1));
        let (held, responses) = issuer.sign(&new, &again, &CAMPAIGN).await.unwrap();
        assert_eq!(
            held,
            Held {
                start: renewal,
                first: false
            }
        );
        let dailies: Vec<_> = renewed_days
            .iter()
            .filter(|key| key.day != FIRST)
            .cloned()
            .collect();
        assert_eq!(responses.len(), dailies.len() * RESPONSE_LEN);
        let renewed = tokens(&wallet, ISSUER, "x", &dailies, &responses).unwrap();
        assert_eq!(renewed[0].day, renewal + 1);

        // The old day tokens are refused; the old first token is paid, once;
        // the new day tokens are paid on their days.
        let redeemer = Redeemer::open(file("redeemer"), ISSUER).await.unwrap();
        let day = renewal + 1;
        assert_eq!(
            redeemer
                .reserve(&new, &token(&mine, day), &CAMPAIGN, day)
                .await,
            Err(Rejected::Token)
        );
        let (nonce, kind) = redeemer
            .reserve(&new, &token(&mine, FIRST), &CAMPAIGN, day)
            .await
            .unwrap();
        assert_eq!(kind, Kind::First);
        redeemer.paid(&nonce, kind).await.unwrap();
        assert_eq!(
            redeemer
                .reserve(&new, &token(&mine, FIRST), &CAMPAIGN, day)
                .await,
            Err(Rejected::Spent)
        );
        let (_, kind) = redeemer
            .reserve(&new, &token(&renewed, day), &CAMPAIGN, day)
            .await
            .unwrap();
        assert_eq!(kind, Kind::Day);
    }

    /// The requests `wallet` signs in with on `day` under `secret`'s keys,
    /// and those it fetches its tokens with.
    fn wallet_asks(secret: &Secret, wallet: u8, day: u32) -> (Vec<u8>, Vec<u8>) {
        let wallet = [wallet; 32];
        (
            requests(&wallet, ISSUER, "x", &signing_in(secret, day)).unwrap(),
            requests(&wallet, ISSUER, "x", &keys(secret, &CAMPAIGN)).unwrap(),
        )
    }

    #[tokio::test]
    async fn a_first_token_never_fetched_is_signed_once_after_a_renewal() {
        let path = file("issued").path().to_owned();
        let open = |epoch| {
            let path = path.clone();
            async move {
                Issuer::open(FileStorage::open(&path).unwrap(), epoch)
                    .await
                    .unwrap()
            }
        };
        // Signed in at epoch 0, and its tokens never fetched.
        let at_0 = Secret::test_at(7, 0);
        let (asked, _) = wallet_asks(&at_0, 1, TODAY);
        let issuer = open(0).await;
        issuer
            .admit("account", &asked, TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        drop(issuer);
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(written.contains(r#""unsigned":true"#));

        // Renewed at epoch 1, with another wallet: its first token is
        // signed, once, as a new account's is.
        let at_1 = Secret::test_at(7, 1);
        let renewal = TODAY + 3;
        let (asked, all) = wallet_asks(&at_1, 2, renewal);
        let issuer = open(1).await;
        issuer
            .admit("account", &asked, renewal, 0, 0)
            .await
            .unwrap()
            .unwrap();
        let (held, responses) = issuer.sign(&at_1, &all, &CAMPAIGN).await.unwrap();
        assert_eq!(
            held,
            Held {
                start: renewal,
                first: true
            }
        );
        let mine = tokens(
            &[2; 32],
            ISSUER,
            "x",
            &signing_in(&at_1, renewal),
            &responses,
        )
        .unwrap();
        assert_eq!((mine[0].day, mine.len()), (FIRST, 11));
        drop(issuer);
        // The mark is on disk, and survives a restart.
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(!written.contains("unsigned"));
        let issuer = open(1).await;
        assert!(!issuer.hold().await.accounts["account"].unsigned);
        drop(issuer);

        // Renewed again at epoch 2, with a third wallet: no second first
        // token.
        let at_2 = Secret::test_at(7, 2);
        let (asked, all) = wallet_asks(&at_2, 3, renewal + 1);
        let issuer = open(2).await;
        issuer
            .admit("account", &asked, renewal + 1, 0, 0)
            .await
            .unwrap()
            .unwrap();
        let (held, responses) = issuer.sign(&at_2, &all, &CAMPAIGN).await.unwrap();
        assert!(!held.first);
        assert_eq!(responses.len(), 9 * RESPONSE_LEN);
    }

    #[tokio::test]
    async fn a_first_signing_that_cannot_be_written_out_is_not_answered() {
        let secret = Secret::test(7);
        let (asked, all) = wallet_asks(&secret, 1, TODAY);
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        issuer
            .admit("account", &asked, TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        let blocked = path.with_file_name("file.json.tmp");
        std::fs::create_dir(&blocked).unwrap();
        assert_eq!(issuer.sign(&secret, &all, &CAMPAIGN).await, None);
        assert!(issuer.hold().await.accounts["account"].unsigned);
        std::fs::remove_dir(&blocked).unwrap();
        // Asked again, it is answered and marked.
        let (held, signed) = issuer.sign(&secret, &all, &CAMPAIGN).await.unwrap();
        assert!(held.first);
        assert!(!issuer.hold().await.accounts["account"].unsigned);
        // Signing again under a marked record writes nothing, so a write
        // that would fail does not stop it.
        std::fs::create_dir(&blocked).unwrap();
        let (_, again) = issuer.sign(&secret, &all, &CAMPAIGN).await.unwrap();
        std::fs::remove_dir(&blocked).unwrap();
        assert_eq!(
            tokens(&[1; 32], ISSUER, "x", &signing_in(&secret, TODAY), &signed).unwrap(),
            tokens(&[1; 32], ISSUER, "x", &signing_in(&secret, TODAY), &again).unwrap()
        );
    }

    #[tokio::test]
    async fn a_renewal_on_the_last_day_after_a_signed_first_token_is_signed_nothing() {
        let path = file("issued").path().to_owned();
        let at_0 = Secret::test_at(7, 0);
        let (asked, all) = wallet_asks(&at_0, 1, TODAY);
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 0)
            .await
            .unwrap();
        issuer
            .admit("account", &asked, TODAY, ANYONE, ANYONE)
            .await
            .unwrap()
            .unwrap();
        issuer.sign(&at_0, &all, &CAMPAIGN).await.unwrap();
        drop(issuer);
        let at_1 = Secret::test_at(7, 1);
        let last = TODAY + 13;
        let (asked, all) = wallet_asks(&at_1, 1, last);
        assert_eq!(asked.len(), REQUEST_LEN);
        let issuer = Issuer::open(FileStorage::open(&path).unwrap(), 1)
            .await
            .unwrap();
        issuer
            .admit("account", &asked, last, 0, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            issuer.sign(&at_1, &all, &CAMPAIGN).await,
            Some((
                Held {
                    start: last,
                    first: false
                },
                vec![]
            ))
        );
    }
}
