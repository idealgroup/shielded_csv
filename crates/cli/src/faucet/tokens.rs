//! The faucet's claim tokens: who may have a period's tokens, signing them,
//! and spending one.
//!
//! Three parts with narrow interfaces, so that a new way to join touches
//! only the first:
//!
//! - **Joining** turns evidence of an account into a [`nullifier`]: a keyed
//!   hash of the provider and the account's id there. The OAuth logins end
//!   here; so does any other proof of an account.
//! - The [`Issuer`] takes a nullifier and a wallet's token requests for the
//!   [`PERIOD`] days from the sign-in. It knows nothing of how the nullifier
//!   was earned. It records the requests against the nullifier, which then
//!   has nothing more coming until those days are over, and signs recorded
//!   requests whenever they are presented again.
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
    DAY, DayKey, MAX_TOKENS, PERIOD, REQUEST_LEN, RESPONSE_LEN, Suite, TOKEN_LEN, challenge,
};
use glass_wallet::storage::{FileStorage, Storage};

/// The day `now` (Unix seconds) falls on: days since the epoch, in UTC.
pub fn day_of(now: u64) -> u32 {
    (now / DAY) as u32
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

    /// The nonce a private sign-in for `requests`, for the days from
    /// `first`, must carry, good until `expiry` (Unix seconds): 43 base64url
    /// characters. Stateless: the
    /// faucet recomputes it when the proof arrives, which shows the proof
    /// was made after the nonce was issued and for these token requests.
    pub fn sign_in_nonce(&self, requests: &[u8], first: u32, expiry: u64) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.mac(
            "glass faucet sign-in nonce",
            &[
                &expiry.to_le_bytes(),
                &first.to_le_bytes(),
                &Sha256::digest(requests),
            ],
        ))
    }

    /// The key that signs `day`'s tokens.
    fn day_key(&self, day: u32) -> VoprfServer<Suite> {
        let seed = self.mac("glass faucet day key", &[&day.to_le_bytes()]);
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
/// period's keys may share one; a call never holds more than the key of the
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

/// The days whose keys `/status` publishes on `today`: the [`PERIOD`] a
/// sign-in made today covers, and the days before it that a sign-in still
/// running may have started on, which a restored wallet needs to ask for
/// its tokens again.
pub fn published(today: u32) -> std::ops::RangeInclusive<u32> {
    today.saturating_sub(PERIOD - 1)..=today + PERIOD - 1
}

/// The public keys of the days [`published`] on `today`.
pub fn day_keys(secret: &Secret, today: u32) -> Vec<DayKey> {
    published(today)
        .map(|day| DayKey {
            day,
            key: hex::encode(OneKey(secret.day_key(day)).public()),
        })
        .collect()
}

/// Whether `requests` is one `TokenRequest` for each day of a period. The
/// blinded points themselves are checked when signed.
pub fn well_formed(requests: &[u8]) -> bool {
    requests.len() == PERIOD as usize * REQUEST_LEN
}

/// One account's period: the day its sign-in started it and the SHA-256 of
/// the token requests it was issued for, one for each of the [`PERIOD`] days
/// from then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Period {
    start: u32,
    requests: String,
}

impl Period {
    fn over(&self, today: u32) -> bool {
        self.start + PERIOD <= today
    }
}

/// The accounts with a period running, each by its nullifier. This is all
/// the faucet keeps about who signed in.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issued {
    accounts: HashMap<String, Period>,
}

/// Why an account is not issued tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The account has a period running for another wallet's requests; it
    /// may join again from `next` (Unix seconds).
    Issued { next: u64 },
}

impl Issued {
    /// Record `requests`, for the days from `start`, against `nullifier`,
    /// unless the account has a period running: then the same requests are
    /// let through and others refused. Periods over by `today` are dropped.
    /// Whether the record changed.
    pub fn admit(
        &mut self,
        nullifier: &str,
        requests: &[u8],
        start: u32,
        today: u32,
    ) -> Result<bool, Refused> {
        self.accounts.retain(|_, period| !period.over(today));
        let hash = hex::encode(Sha256::digest(requests));
        match self.accounts.get(nullifier) {
            Some(period) if period.requests == hash => Ok(false),
            Some(period) => Err(Refused::Issued {
                next: (period.start + PERIOD) as u64 * DAY,
            }),
            None => {
                self.accounts.insert(
                    nullifier.to_owned(),
                    Period {
                        start,
                        requests: hash,
                    },
                );
                Ok(true)
            }
        }
    }

    /// Take back a record that could not be written out.
    pub fn forget(&mut self, nullifier: &str) {
        self.accounts.remove(nullifier);
    }

    /// Whether a period that started on `start`, and is not over, has
    /// `requests` on record.
    pub fn holds(&self, requests: &[u8], start: u32, today: u32) -> bool {
        let hash = hex::encode(Sha256::digest(requests));
        self.accounts
            .values()
            .any(|period| period.start == start && period.requests == hash && !period.over(today))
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

    /// Put `requests`, for the days from `start`, on record for the account
    /// behind `nullifier`: written out before it counts, so a restart
    /// cannot let the account join again with another wallet.
    pub async fn admit(
        &self,
        nullifier: &str,
        requests: &[u8],
        start: u32,
        today: u32,
    ) -> anyhow::Result<Result<(), Refused>> {
        let mut issued = self.issued.lock().await;
        match issued.admit(nullifier, requests, start, today) {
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

    /// Answer `requests`, one for each day from `first`: if [`PERIOD`] of
    /// them in a row are a period on record, the day it started and the
    /// responses to those, one `TokenResponse` after another, each signed
    /// with its day's key. A wallet that does not know when its period
    /// started (one restored elsewhere) asks with a request for every
    /// published day. `None` when no run of them is on record, or one holds
    /// a point its key cannot sign.
    pub async fn sign(
        &self,
        secret: &Secret,
        requests: &[u8],
        first: u32,
        today: u32,
    ) -> Option<(u32, Vec<u8>)> {
        let period = PERIOD as usize * REQUEST_LEN;
        if !requests.len().is_multiple_of(REQUEST_LEN)
            || requests.len() < period
            || requests.len() > MAX_TOKENS * REQUEST_LEN
        {
            return None;
        }
        let (start, requests) = {
            let issued = self.issued.lock().await;
            (0..=(requests.len() - period) / REQUEST_LEN).find_map(|offset| {
                let window = &requests[offset * REQUEST_LEN..][..period];
                let start = first.checked_add(offset as u32)?;
                issued
                    .holds(window, start, today)
                    .then_some((start, window))
            })?
        };
        let server = Server::<Suite>::new();
        let mut responses = Vec::with_capacity(PERIOD as usize * RESPONSE_LEN);
        for (day, request) in (start..).zip(requests.as_chunks::<REQUEST_LEN>().0) {
            let mut request = &request[..];
            let request = TokenRequest::<Suite>::tls_deserialize(&mut request).ok()?;
            let response = server
                .issue_token_response(&OneKey(secret.day_key(day)), request)
                .await
                .ok()?;
            response.tls_serialize(&mut responses).ok()?;
        }
        Some((start, responses))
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

    /// The keys of the period a sign-in on `start` covers.
    fn period(secret: &Secret, start: u32) -> Vec<DayKey> {
        day_keys(secret, start)
            .into_iter()
            .filter(|key| key.day >= start)
            .collect()
    }

    #[test]
    fn the_published_days_reach_a_period_back_and_a_period_on() {
        assert_eq!(published(TODAY), TODAY - 29..=TODAY + 29);
        assert_eq!(published(TODAY).count(), MAX_TOKENS);
        let secret = Secret::test(1);
        let keys = day_keys(&secret, TODAY);
        assert_eq!(keys.len(), 59);
        assert_eq!(period(&secret, TODAY).len(), PERIOD as usize);
        // A day keeps its key from one day's list to the next.
        assert_eq!(keys[1..], day_keys(&secret, TODAY + 1)[..58]);
        assert_eq!(published(3), 0..=32);
    }

    #[test]
    fn a_nullifier_names_one_account_under_one_secret() {
        let secret = Secret::test(1);
        let n = nullifier(&secret, "github", "42");
        assert_eq!(n, nullifier(&secret, "github", "42"));
        assert_ne!(n, nullifier(&secret, "google", "42"));
        assert_ne!(n, nullifier(&secret, "github", "43"));
        assert_ne!(n, nullifier(&Secret::test(2), "github", "42"));
        // The provider and the id cannot run into each other.
        assert_ne!(nullifier(&secret, "x", "1"), nullifier(&secret, "x1", ""));
        assert!(!n.contains("42"));
    }

    #[test]
    fn an_account_is_issued_one_wallets_requests_for_thirty_days() {
        let mut issued = Issued::default();
        assert_eq!(
            issued.admit("account", b"first wallet", TODAY, TODAY),
            Ok(true)
        );
        // The same wallet again: nothing new to record, whenever it asks.
        assert_eq!(
            issued.admit("account", b"first wallet", TODAY, TODAY),
            Ok(false)
        );
        assert_eq!(
            issued.admit("account", b"first wallet", TODAY + 5, TODAY + 5),
            Ok(false)
        );
        // Another wallet waits until thirty days from the first sign-in,
        // not from its own try.
        let refused = Err(Refused::Issued {
            next: (TODAY + 30) as u64 * DAY,
        });
        assert_eq!(
            issued.admit("account", b"second wallet", TODAY, TODAY),
            refused
        );
        assert_eq!(
            issued.admit("account", b"second wallet", TODAY + 29, TODAY + 29),
            refused
        );
        assert!(issued.holds(b"first wallet", TODAY, TODAY + 29));
        assert!(!issued.holds(b"first wallet", TODAY + 1, TODAY + 1));
        assert!(!issued.holds(b"second wallet", TODAY, TODAY));
        // Another account is not held up by it.
        assert_eq!(
            issued.admit("other", b"second wallet", TODAY + 3, TODAY + 3),
            Ok(true)
        );
        // Thirty days on, the period is over and the record gone.
        assert!(!issued.holds(b"first wallet", TODAY, TODAY + 30));
        assert_eq!(
            issued.admit("account", b"second wallet", TODAY + 30, TODAY + 30),
            Ok(true)
        );
        assert_eq!(issued.accounts.len(), 2);
        assert_eq!(
            issued.admit("third", b"x", TODAY + 33, TODAY + 33),
            Ok(true)
        );
        assert_eq!(issued.accounts.len(), 2, "the period from day 3 is over");
    }

    #[tokio::test]
    async fn a_days_token_is_redeemed_once_and_only_that_day() {
        let secret = Secret::test(7);
        let days = period(&secret, TODAY);
        let wallet = [9u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &days).unwrap();
        assert!(well_formed(&asked));
        assert!(!well_formed(&asked[REQUEST_LEN..]));

        let issuer = Issuer::open(file("issuer")).await.unwrap();
        assert_eq!(
            issuer.sign(&secret, &asked, TODAY, TODAY).await,
            None,
            "not on record"
        );
        assert_eq!(
            issuer.admit("account", &asked, TODAY, TODAY).await.unwrap(),
            Ok(())
        );
        let (start, responses) = issuer.sign(&secret, &asked, TODAY, TODAY).await.unwrap();
        assert_eq!(start, TODAY);
        // Signing is repeatable: a restored wallet asks again.
        let (_, again) = issuer.sign(&secret, &asked, TODAY, TODAY).await.unwrap();
        let mine = tokens(&wallet, ISSUER, "github", &days, &responses).unwrap();
        assert_eq!(
            mine,
            tokens(&wallet, ISSUER, "github", &days, &again).unwrap()
        );
        assert_eq!(mine.len(), 30);
        // The same requests said to be for other days are not on record.
        assert_eq!(
            issuer.sign(&secret, &asked, TODAY + 1, TODAY + 1).await,
            None
        );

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
    async fn a_restored_wallet_finds_its_period_among_the_published_days() {
        let secret = Secret::test(7);
        let wallet = [9u8; 32];
        let issuer = Issuer::open(file("issuer")).await.unwrap();
        let signed_in = requests(&wallet, ISSUER, "x", &period(&secret, TODAY)).unwrap();
        assert_eq!(
            issuer
                .admit("account", &signed_in, TODAY, TODAY)
                .await
                .unwrap(),
            Ok(())
        );
        // Twelve days later, elsewhere, the wallet knows only its seed: it
        // asks with a request for every day the faucet publishes.
        let later = TODAY + 12;
        let published = day_keys(&secret, later);
        let all = requests(&wallet, ISSUER, "x", &published).unwrap();
        let (start, responses) = issuer
            .sign(&secret, &all, published[0].day, later)
            .await
            .unwrap();
        assert_eq!(start, TODAY);
        let days: Vec<_> = published
            .iter()
            .filter(|key| (start..start + PERIOD).contains(&key.day))
            .cloned()
            .collect();
        let mine = tokens(&wallet, ISSUER, "x", &days, &responses).unwrap();
        assert_eq!(mine.first().unwrap().day, TODAY);
        assert_eq!(mine.last().unwrap().day, TODAY + 29);
        // Another wallet's requests find nothing, nor does this one once
        // its period is over.
        let other = requests(&[1u8; 32], ISSUER, "x", &published).unwrap();
        assert_eq!(
            issuer.sign(&secret, &other, published[0].day, later).await,
            None
        );
        let after = day_keys(&secret, TODAY + 30);
        let all = requests(&wallet, ISSUER, "x", &after).unwrap();
        assert_eq!(
            issuer.sign(&secret, &all, after[0].day, TODAY + 30).await,
            None
        );
        // Too few, too many or ragged requests are not looked at.
        for bad in [
            &all[..REQUEST_LEN],
            &all[1..],
            &[&all[..], &all[..REQUEST_LEN]].concat()[..],
        ] {
            assert_eq!(
                issuer.sign(&secret, bad, after[0].day, TODAY + 30).await,
                None
            );
        }
    }

    #[tokio::test]
    async fn spent_tokens_survive_a_restart_and_tokens_being_paid_do_not() {
        let secret = Secret::test(7);
        let days = period(&secret, TODAY);
        let issuer = Issuer::open(file("issuer")).await.unwrap();
        let mut day_tokens = Vec::new();
        for wallet in [[1u8; 32], [2u8; 32]] {
            let asked = requests(&wallet, ISSUER, "x", &days).unwrap();
            let account = hex::encode(wallet);
            assert_eq!(
                issuer.admit(&account, &asked, TODAY, TODAY).await.unwrap(),
                Ok(())
            );
            let (_, responses) = issuer.sign(&secret, &asked, TODAY, TODAY).await.unwrap();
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
        let account = nullifier(&secret, "github", "octocat-583231");
        let path = file("issued").path().to_owned();
        let issuer = Issuer::open(FileStorage::open(&path).unwrap())
            .await
            .unwrap();
        assert_eq!(
            issuer
                .admit(&account, b"requests", TODAY, TODAY)
                .await
                .unwrap(),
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
                .admit(&account, b"other requests", TODAY + 1, TODAY + 1)
                .await
                .unwrap(),
            Err(Refused::Issued { .. })
        ));
    }
}
