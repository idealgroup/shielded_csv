//! The faucet's claim tokens: who may have a month's tokens, signing them,
//! and spending one.
//!
//! Three parts with narrow interfaces, so that a new way to join touches
//! only the first:
//!
//! - **Joining** turns evidence of an account into a [`nullifier`]: a keyed
//!   hash of the provider, the account's id there and the calendar month.
//!   The OAuth logins end here; so will any other proof of an account.
//! - The [`Issuer`] takes a nullifier and a wallet's token requests. It
//!   knows nothing of how the nullifier was earned. It records the requests
//!   against the nullifier, once a month, and signs recorded requests
//!   whenever they are presented again.
//! - The [`Redeemer`] takes a token. It knows nothing of accounts: it checks
//!   the token under today's key and keeps the day's spent nonces.
//!
//! The tokens are Privacy Pass privately verifiable tokens (RFC 9578, token
//! type `0x0001`), through the `privacypass` crate; the wallet's side is
//! [`glass_wallet::faucet_tokens`]. A standard token carries no metadata, so
//! each day has its own signing key, derived from the faucet's token secret
//! and the day.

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
    DAY, DayKey, MAX_TOKENS, REQUEST_LEN, RESPONSE_LEN, Suite, TOKEN_LEN, challenge,
};
use glass_wallet::storage::{FileStorage, Storage};

/// The day `now` (Unix seconds) falls on: days since the epoch, in UTC.
pub fn day_of(now: u64) -> u32 {
    (now / DAY) as u32
}

/// A calendar month, UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Month {
    /// Months since January of year 0: `year * 12 + month - 1`.
    index: u32,
}

impl Month {
    /// The month `day` falls in.
    pub fn of(day: u32) -> Self {
        let (year, month, _) = civil(day);
        Month {
            index: year * 12 + month - 1,
        }
    }

    /// The month's first day.
    pub fn first_day(self) -> u32 {
        days_from_civil(self.index / 12, self.index % 12 + 1, 1)
    }

    /// The month after this one.
    pub fn next(self) -> Self {
        Month {
            index: self.index + 1,
        }
    }

    /// The month's days, in order: 28 to 31 of them.
    pub fn days(self) -> std::ops::Range<u32> {
        self.first_day()..self.next().first_day()
    }
}

/// The civil date `(year, month, day)` of `day` (days since the Unix epoch),
/// in the proleptic Gregorian calendar.
fn civil(day: u32) -> (u32, u32, u32) {
    // Days since 0000-03-01, in 400-year eras of 146 097 days.
    let z = day as u64 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y as u32, m as u32, d as u32)
}

/// [`civil`]'s inverse.
fn days_from_civil(year: u32, month: u32, day: u32) -> u32 {
    let y = year as u64 - u64::from(month <= 2);
    let era = y / 400;
    let yoe = y % 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) as u32
}

/// The faucet's token secret: what its nullifiers are keyed with and its
/// day keys derive from. Kept in `<data_dir>/wallet/tokens.key`, beside the
/// keyfile and set aside with it; whoever reads it can mint tokens and test
/// account ids against the record of issuance. Never logged.
pub struct Secret([u8; 32]);

impl Secret {
    /// The secret `file` holds, or a new one written to it.
    pub async fn open(file: &FileStorage) -> anyhow::Result<Self> {
        match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => Ok(Secret(
                bytes
                    .try_into()
                    .ok()
                    .context("the faucet's token secret is not 32 bytes")?,
            )),
            None => {
                let secret: [u8; 32] = rand::rng().random();
                file.save(&secret).await.map_err(|e| anyhow::anyhow!(e))?;
                Ok(Secret(secret))
            }
        }
    }

    #[cfg(test)]
    fn test(byte: u8) -> Self {
        Secret([byte; 32])
    }

    /// `HMAC-SHA256(secret, label ‖ 0x00 ‖ parts…)`, each part behind its
    /// length.
    fn mac(&self, label: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes a key of any length");
        mac.update(label.as_bytes());
        mac.update(&[0]);
        for part in parts {
            mac.update(&(part.len() as u32).to_le_bytes());
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    /// The nonce a private sign-in for `requests` must carry, good until
    /// `expiry` (Unix seconds): 43 base64url characters. Stateless: the
    /// faucet recomputes it when the proof arrives, which shows the proof
    /// was made after the nonce was issued and for these token requests.
    pub fn sign_in_nonce(&self, requests: &[u8], expiry: u64) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.mac(
            "glass faucet sign-in nonce",
            &[&expiry.to_le_bytes(), &Sha256::digest(requests)],
        ))
    }

    /// The key that signs `day`'s tokens.
    fn day_key(&self, day: u32) -> VoprfServer<Suite> {
        let seed = self.mac("glass faucet day key", &[&day.to_le_bytes()]);
        VoprfServer::new_from_seed(&seed, b"PrivacyPass")
            .expect("a day key derives from any 32-byte seed")
    }
}

/// What joining comes to: the account `user` of `provider`, in `month`, as a
/// keyed hash. One account gives one nullifier a month, and without the
/// secret a nullifier cannot be tested against an account id.
pub fn nullifier(secret: &Secret, provider: &str, user: &str, month: Month) -> String {
    hex::encode(secret.mac(
        "glass faucet nullifier",
        &[
            provider.as_bytes(),
            user.as_bytes(),
            &month.index.to_le_bytes(),
        ],
    ))
}

/// The one key a call signs or checks with, as the key store the
/// `privacypass` server reads. Its truncated id is a single byte, so a
/// month's keys may share one; a call never holds more than the key of the
/// day it is about.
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

/// The public keys of `month`'s days, as `/status` publishes them.
pub fn day_keys(secret: &Secret, month: Month) -> Vec<DayKey> {
    month
        .days()
        .map(|day| DayKey {
            day,
            key: hex::encode(OneKey(secret.day_key(day)).public()),
        })
        .collect()
}

/// Whether `requests` is one `TokenRequest` for each day of `month`, in
/// order. The blinded points themselves are checked when signed.
pub fn well_formed(requests: &[u8], month: Month) -> bool {
    requests.len() == month.days().len() * REQUEST_LEN && month.days().len() <= MAX_TOKENS
}

/// The accounts issued a month's tokens: each account's nullifier with the
/// SHA-256 of the token requests it was issued for. This is all the faucet
/// keeps about who signed in, for the current month only.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issued {
    month: Option<Month>,
    accounts: HashMap<String, String>,
}

/// Why an account is not issued tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The account was issued this month's tokens for another wallet's
    /// requests; it may join again from `next` (Unix seconds).
    Issued { next: u64 },
    /// The month the requests are for is over.
    Month,
}

impl Issued {
    /// Record `requests` against `nullifier` for `month`, the current
    /// month or a later one, unless the account already has other requests
    /// on record. Whether the record changed.
    pub fn admit(
        &mut self,
        nullifier: &str,
        requests: &[u8],
        month: Month,
    ) -> Result<bool, Refused> {
        match self.month {
            Some(current) if month < current => return Err(Refused::Month),
            Some(current) if month == current => {}
            _ => {
                self.month = Some(month);
                self.accounts.clear();
            }
        }
        let hash = hex::encode(Sha256::digest(requests));
        match self.accounts.get(nullifier) {
            Some(recorded) if *recorded == hash => Ok(false),
            Some(_) => Err(Refused::Issued {
                next: month.next().first_day() as u64 * DAY,
            }),
            None => {
                self.accounts.insert(nullifier.to_owned(), hash);
                Ok(true)
            }
        }
    }

    /// Take back a record that could not be written out.
    pub fn forget(&mut self, nullifier: &str) {
        self.accounts.remove(nullifier);
    }

    /// Whether `requests` are on record for `month`.
    pub fn holds(&self, requests: &[u8], month: Month) -> bool {
        let hash = hex::encode(Sha256::digest(requests));
        self.month == Some(month) && self.accounts.values().any(|recorded| *recorded == hash)
    }
}

/// Signs token requests on record.
pub struct Issuer {
    issued: tokio::sync::Mutex<Issued>,
    file: FileStorage,
}

impl Issuer {
    pub async fn open(file: FileStorage) -> anyhow::Result<Self> {
        let issued = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => {
                serde_json::from_slice(&bytes).context("reading the faucet's record of issuance")?
            }
            None => Issued::default(),
        };
        Ok(Issuer {
            issued: tokio::sync::Mutex::new(issued),
            file,
        })
    }

    /// Put `requests` on record for the account behind `nullifier`: written
    /// out before it counts, so a restart cannot let the account join again
    /// with another wallet.
    pub async fn admit(
        &self,
        nullifier: &str,
        requests: &[u8],
        month: Month,
    ) -> anyhow::Result<Result<(), Refused>> {
        let mut issued = self.issued.lock().await;
        match issued.admit(nullifier, requests, month) {
            Ok(false) => Ok(Ok(())),
            Err(refused) => Ok(Err(refused)),
            Ok(true) => {
                let saved = async {
                    self.file
                        .save(&serde_json::to_vec(&*issued)?)
                        .await
                        .map_err(|e| anyhow::anyhow!(e))
                }
                .await;
                if let Err(e) = saved {
                    issued.forget(nullifier);
                    return Err(e.context("recording an issuance"));
                }
                Ok(Ok(()))
            }
        }
    }

    /// The responses to `requests`, one `TokenResponse` after another, if
    /// they are on record for `month`: each signed with its day's key.
    /// `None` for requests not on record, or holding a point the key cannot
    /// sign.
    pub async fn sign(&self, secret: &Secret, requests: &[u8], month: Month) -> Option<Vec<u8>> {
        if !well_formed(requests, month) || !self.issued.lock().await.holds(requests, month) {
            return None;
        }
        let server = Server::<Suite>::new();
        let mut responses = Vec::with_capacity(month.days().len() * RESPONSE_LEN);
        for (day, mut request) in month.days().zip(requests.chunks_exact(REQUEST_LEN)) {
            let request = TokenRequest::<Suite>::tls_deserialize(&mut request).ok()?;
            let response = server
                .issue_token_response(&OneKey(secret.day_key(day)), request)
                .await
                .ok()?;
            response.tls_serialize(&mut responses).ok()?;
        }
        Some(responses)
    }
}

/// The nonces of the tokens redeemed on one day. A token being paid is held
/// apart and not written out, so a restart before it paid does not count it.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spent {
    day: u32,
    nonces: HashSet<String>,
    #[serde(skip)]
    paying: HashSet<String>,
}

impl Spent {
    /// Start spending `nonce` on `day`, unless it is spent or being spent.
    /// An earlier day's nonces are dropped: its tokens no longer verify.
    pub fn reserve(&mut self, nonce: &Nonce, day: u32) -> bool {
        if self.day != day {
            self.day = day;
            self.nonces.clear();
        }
        let nonce = hex::encode(nonce);
        !self.nonces.contains(&nonce) && self.paying.insert(nonce)
    }

    /// The token was paid: its nonce is spent.
    pub fn paid(&mut self, nonce: &Nonce) {
        let nonce = hex::encode(nonce);
        if self.paying.remove(&nonce) {
            self.nonces.insert(nonce);
        }
    }

    /// Take back a token that failed its check or was not paid.
    pub fn release(&mut self, nonce: &Nonce) {
        self.paying.remove(&hex::encode(nonce));
    }
}

/// One redemption's view of the spent nonces, as the `privacypass` server
/// asks for it. Its `commit` only says the token verified; the nonce stays
/// held until [`Redeemer::paid`] or [`Redeemer::release`].
struct Reserving<'a> {
    spent: &'a std::sync::Mutex<Spent>,
    day: u32,
}

#[async_trait]
impl NonceStore for Reserving<'_> {
    async fn reserve(&self, nonce: &Nonce) -> bool {
        self.spent.lock().unwrap().reserve(nonce, self.day)
    }

    async fn commit(&self, _: &Nonce) {}

    async fn release(&self, nonce: &Nonce) {
        self.spent.lock().unwrap().release(nonce);
    }
}

/// Why a token is not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// Not a token of this faucet's, or not today's.
    Token,
    /// Redeemed already, or being redeemed.
    Spent,
}

/// Checks tokens and keeps the day's spent nonces.
pub struct Redeemer {
    /// The digest of the challenge this faucet's tokens answer.
    challenge: [u8; 32],
    spent: std::sync::Mutex<Spent>,
    file: FileStorage,
}

impl Redeemer {
    pub async fn open(file: FileStorage, issuer: &str) -> anyhow::Result<Self> {
        let spent = match file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => {
                serde_json::from_slice(&bytes).context("reading the faucet's spent tokens")?
            }
            None => Spent::default(),
        };
        Ok(Redeemer {
            challenge: challenge(issuer)
                .digest()
                .map_err(|e| anyhow::anyhow!("the faucet's url cannot name a token issuer: {e}"))?,
            spent: std::sync::Mutex::new(spent),
            file,
        })
    }

    /// Check `token` as `day`'s and hold its nonce: the caller then pays
    /// and calls [`Self::paid`], or [`Self::release`] if nothing was paid.
    pub async fn reserve(
        &self,
        secret: &Secret,
        token: &[u8],
        day: u32,
    ) -> Result<Nonce, Rejected> {
        if token.len() != TOKEN_LEN {
            return Err(Rejected::Token);
        }
        let token =
            PrivateToken::<Suite>::tls_deserialize(&mut &token[..]).map_err(|_| Rejected::Token)?;
        let key = OneKey(secret.day_key(day));
        // The authenticator covers the challenge digest and the key id, but
        // only as the token states them: both must be this faucet's own.
        if *token.challenge_digest() != self.challenge || *token.token_key_id() != key.id() {
            return Err(Rejected::Token);
        }
        let nonce = token.nonce();
        let reserving = Reserving {
            spent: &self.spent,
            day,
        };
        Server::<Suite>::new()
            .redeem_token(&key, &reserving, token)
            .await
            .map_err(|e| match e {
                privacypass::common::errors::RedeemTokenError::DoubleSpending => Rejected::Spent,
                _ => Rejected::Token,
            })?;
        Ok(nonce)
    }

    /// The token with `nonce` was paid: spent, and written out.
    pub async fn paid(&self, nonce: &Nonce) -> anyhow::Result<()> {
        let bytes = {
            let mut spent = self.spent.lock().unwrap();
            spent.paid(nonce);
            serde_json::to_vec(&*spent)?
        };
        self.file.save(&bytes).await.map_err(|e| anyhow::anyhow!(e))
    }

    /// The token with `nonce` was not paid: it may be redeemed again.
    pub fn release(&self, nonce: &Nonce) {
        self.spent.lock().unwrap().release(nonce);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_wallet::faucet_tokens::{requests, tokens};

    const ISSUER: &str = "https://faucet.example";
    /// 2026-11-14.
    const TODAY: u32 = 20_771;

    fn file(name: &str) -> FileStorage {
        let dir = std::env::temp_dir().join(format!(
            "glass-faucet-tokens-{name}-{}-{}",
            std::process::id(),
            rand::rng().random::<u64>()
        ));
        FileStorage::open(dir.join("file.json")).unwrap()
    }

    #[test]
    fn months_follow_the_calendar() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(TODAY), (2026, 11, 14));
        let november = Month::of(TODAY);
        assert_eq!(civil(november.first_day()), (2026, 11, 1));
        assert_eq!(november.days().len(), 30);
        assert_eq!(civil(november.next().first_day()), (2026, 12, 1));
        assert_eq!(november.next().days().len(), 31);
        // Leap years: 2028 has a 29 February, 2100 does not.
        let feb = |year| Month::of(days_from_civil(year, 2, 10)).days().len();
        assert_eq!((feb(2027), feb(2028), feb(2100)), (28, 29, 28));
        for day in (0..60_000).step_by(17) {
            let (y, m, d) = civil(day);
            assert_eq!(days_from_civil(y, m, d), day);
        }
    }

    #[test]
    fn a_nullifier_names_one_account_month_under_one_secret() {
        let (secret, month) = (Secret::test(1), Month::of(TODAY));
        let n = nullifier(&secret, "github", "42", month);
        assert_eq!(n, nullifier(&secret, "github", "42", month));
        assert_ne!(n, nullifier(&secret, "google", "42", month));
        assert_ne!(n, nullifier(&secret, "github", "43", month));
        assert_ne!(n, nullifier(&secret, "github", "42", month.next()));
        assert_ne!(n, nullifier(&Secret::test(2), "github", "42", month));
        // The provider and the id cannot run into each other.
        assert_ne!(
            nullifier(&secret, "x", "1", month),
            nullifier(&secret, "x1", "", month)
        );
        assert!(!n.contains("42"));
    }

    #[test]
    fn an_account_is_issued_one_wallets_requests_a_month() {
        let month = Month::of(TODAY);
        let mut issued = Issued::default();
        assert_eq!(issued.admit("account", b"first wallet", month), Ok(true));
        // The same wallet again: nothing new to record.
        assert_eq!(issued.admit("account", b"first wallet", month), Ok(false));
        assert_eq!(
            issued.admit("account", b"second wallet", month),
            Err(Refused::Issued {
                next: month.next().first_day() as u64 * DAY
            })
        );
        assert!(issued.holds(b"first wallet", month));
        assert!(!issued.holds(b"second wallet", month));
        assert!(!issued.holds(b"first wallet", month.next()));
        // The next month starts the record afresh; the last one is over.
        assert_eq!(
            issued.admit("account", b"second wallet", month.next()),
            Ok(true)
        );
        assert!(!issued.holds(b"first wallet", month));
        assert_eq!(issued.admit("other", b"late", month), Err(Refused::Month));
    }

    #[tokio::test]
    async fn a_days_token_is_redeemed_once_and_only_that_day() {
        let secret = Secret::test(7);
        let month = Month::of(TODAY);
        let days = day_keys(&secret, month);
        let wallet = [9u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &days).unwrap();
        assert!(well_formed(&asked, month));

        let issuer = Issuer::open(file("issuer")).await.unwrap();
        assert_eq!(
            issuer.sign(&secret, &asked, month).await,
            None,
            "not on record"
        );
        assert_eq!(
            issuer.admit("account", &asked, month).await.unwrap(),
            Ok(())
        );
        let responses = issuer.sign(&secret, &asked, month).await.unwrap();
        // Signing is repeatable: a restored wallet asks again.
        let again = issuer.sign(&secret, &asked, month).await.unwrap();
        let mine = tokens(&wallet, ISSUER, "github", &days, &responses).unwrap();
        assert_eq!(
            mine,
            tokens(&wallet, ISSUER, "github", &days, &again).unwrap()
        );
        assert_eq!(mine.len(), 30);

        let redeemer = Redeemer::open(file("redeemer"), ISSUER).await.unwrap();
        let token =
            |day: u32| hex::decode(&mine.iter().find(|t| t.day == day).unwrap().token).unwrap();
        // Tomorrow's token is not today's, nor is one for another issuer.
        assert_eq!(
            redeemer.reserve(&secret, &token(TODAY + 1), TODAY).await,
            Err(Rejected::Token)
        );
        let elsewhere = Redeemer::open(file("elsewhere"), "https://other.example")
            .await
            .unwrap();
        assert_eq!(
            elsewhere.reserve(&secret, &token(TODAY), TODAY).await,
            Err(Rejected::Token)
        );
        let mut forged = token(TODAY);
        *forged.last_mut().unwrap() ^= 1;
        assert_eq!(
            redeemer.reserve(&secret, &forged, TODAY).await,
            Err(Rejected::Token)
        );

        let nonce = redeemer
            .reserve(&secret, &token(TODAY), TODAY)
            .await
            .unwrap();
        assert_eq!(
            redeemer.reserve(&secret, &token(TODAY), TODAY).await,
            Err(Rejected::Spent),
            "while it is being paid"
        );
        // Not paid: it may be tried again.
        redeemer.release(&nonce);
        let nonce = redeemer
            .reserve(&secret, &token(TODAY), TODAY)
            .await
            .unwrap();
        redeemer.paid(&nonce).await.unwrap();
        assert_eq!(
            redeemer.reserve(&secret, &token(TODAY), TODAY).await,
            Err(Rejected::Spent)
        );
        // The next day's token works the next day, and today's no longer.
        redeemer
            .reserve(&secret, &token(TODAY + 1), TODAY + 1)
            .await
            .unwrap();
        assert_eq!(
            redeemer.reserve(&secret, &token(TODAY), TODAY + 1).await,
            Err(Rejected::Token)
        );
    }

    #[tokio::test]
    async fn spent_tokens_survive_a_restart_and_tokens_being_paid_do_not() {
        let secret = Secret::test(7);
        let month = Month::of(TODAY);
        let days = day_keys(&secret, month);
        let issuer = Issuer::open(file("issuer")).await.unwrap();
        let mut day_tokens = Vec::new();
        for wallet in [[1u8; 32], [2u8; 32]] {
            let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
            let account = hex::encode(wallet);
            assert_eq!(issuer.admit(&account, &asked, month).await.unwrap(), Ok(()));
            let responses = issuer.sign(&secret, &asked, month).await.unwrap();
            let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
            let today = mine.into_iter().find(|t| t.day == TODAY).unwrap();
            day_tokens.push(hex::decode(today.token).unwrap());
        }
        // One lock on the file at a time: reopened once the first is dropped.
        let path = file("spent").path().to_owned();
        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        let paid = redeemer
            .reserve(&secret, &day_tokens[0], TODAY)
            .await
            .unwrap();
        redeemer.paid(&paid).await.unwrap();
        redeemer
            .reserve(&secret, &day_tokens[1], TODAY)
            .await
            .unwrap();
        drop(redeemer);
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(written.contains(&hex::encode(paid)));

        let redeemer = Redeemer::open(FileStorage::open(&path).unwrap(), ISSUER)
            .await
            .unwrap();
        assert_eq!(
            redeemer.reserve(&secret, &day_tokens[0], TODAY).await,
            Err(Rejected::Spent)
        );
        redeemer
            .reserve(&secret, &day_tokens[1], TODAY)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_record_of_issuance_survives_a_restart_without_account_ids() {
        let secret = Secret::test(3);
        let month = Month::of(TODAY);
        let account = nullifier(&secret, "github", "octocat-583231", month);
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap())
            .await
            .unwrap();
        assert_eq!(
            issuer.admit(&account, b"requests", month).await.unwrap(),
            Ok(())
        );
        drop(issuer);
        let written = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        assert!(written.contains(&account));
        assert!(!written.contains("583231") && !written.contains("github"));
        let issuer = Issuer::open(FileStorage::open(&path).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            issuer
                .admit(&account, b"other requests", month)
                .await
                .unwrap(),
            Err(Refused::Issued { .. })
        ));
    }
}
