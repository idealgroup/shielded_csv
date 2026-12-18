//! The bridge's post gate: a withdrawal the bridge holds no claim for needs
//! a **withdrawal token**, and tokens are issued for a public post on X.
//!
//! The gate exists for publicity, not as a defence against farming: a token
//! carries no value, it only lets a coin the wallet already holds be claimed.
//! What bounds payouts is the balance of the bridge's payout key and the
//! policy's limits.
//!
//! Three steps, with the bridge unable to connect the first to the last:
//!
//! - The wallet derives a post secret and puts its **post code**
//!   ([`post_code`]) in a public post. Only the holder of the secret can
//!   claim the post, so nobody can take another account's tokens by reading
//!   its post.
//! - `POST /tokens` names the post, reveals the secret and carries blinded
//!   token requests. The gate looks the post up through X's public oEmbed
//!   endpoint, checks the code and the text the operator requires, and files
//!   the requests under a keyed hash of the author's handle. One account has
//!   one batch per epoch; the same requests are signed again whenever they
//!   are presented, which is how a restored wallet gets its tokens back.
//!   Outside the bridge's withdrawal window only such a batch on record is
//!   signed again; no account is issued a new one.
//! - A claim for a new coin carries one token. Issuance is blind (Privacy
//!   Pass privately verifiable tokens, RFC 9578 token type `0x0001`, through
//!   the `privacypass` crate), so the token does not say which post earned
//!   it: the bridge learns that some poster withdrew to a script, not which.
//!
//! X is asked about a post at most once: what it said is remembered, in
//! memory, claims that arrive together for one post share one lookup, and
//! new lookups are capped per minute whoever asks, so claims cannot get
//! the bridge throttled at X. One caller ([`Caller`]) gets a tenth of that
//! cap, so that naming posts nobody has seen, which costs a caller nothing,
//! does not spend the lookups everyone else's posts need. It takes ten
//! addresses to spend them all: the cap by caller raises what a flood
//! costs, it does not rule one out.
//!
//! The gate keeps two things under the bridge's data directory: `gate.key`,
//! the secret its handle hashes are keyed with and its token key derives
//! from, and `gate.json`, the handle hashes with the requests on record.
//! Deleting both when an epoch is over leaves nothing that can be tested
//! against a handle. The posts themselves are public; what the gate keeps
//! private is which payout belongs to which post. Timing can still connect
//! them when a token is redeemed moments after it is issued and few others
//! are withdrawing.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use p384::NistP384;
use privacypass::auth::authenticate::TokenChallenge;
use privacypass::common::private::serialize_public_key;
use privacypass::common::store::PrivateKeyStore;
use privacypass::private_tokens::server::Server;
use privacypass::private_tokens::{PrivateToken, TokenRequest, VoprfServer};
use privacypass::{
    Deserialize as _, Nonce, NonceStore, Serialize as _, TokenType, TruncatedTokenKeyId,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::rpc::Caller;
use shielded_csv_core::hash::{Untagged, hash};

/// The tokens' cipher suite: RFC 9578's token type `0x0001`.
type Suite = NistP384;

/// Bytes of a serialised `TokenRequest`.
pub const REQUEST_LEN: usize = 2 + 1 + 49;
/// Bytes of a serialised `TokenResponse`.
pub const RESPONSE_LEN: usize = 49 + 2 * 48;
/// Bytes of a serialised `Token`.
pub const TOKEN_LEN: usize = 2 + 32 + 32 + 32 + 48;
/// The most tokens one post can be configured to earn.
pub const MAX_TOKENS: usize = 32;
/// Tokens one post earns unless configured otherwise.
pub const DEFAULT_TOKENS: usize = 8;
/// X's public oEmbed endpoint: a post's author and text, without an API key.
pub const OEMBED: &str = "https://publish.x.com/oembed";

const KEY_FILE: &str = "gate.key";
const RECORD_FILE: &str = "gate.json";
/// Most of an oEmbed answer read: a post's markup is a few kilobytes.
const MAX_POST_BYTES: usize = 64 * 1024;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Posts remembered, found or not: the oldest goes when another comes.
const REMEMBERED_POSTS: usize = 10_000;
/// How long "no such post" is remembered: long enough that asking again and
/// again costs X nothing, short enough that a post made a moment after a
/// first try is found on the next.
const NOT_FOUND_FOR: Duration = Duration::from_secs(20);
/// New lookups let through in any [`LOOKUP_WINDOW`], whoever asks: what
/// keeps a flood of claims naming posts never seen before from getting the
/// bridge throttled at X, which would stop everyone unlocking.
const LOOKUPS_PER_WINDOW: usize = 60;
const LOOKUP_WINDOW: Duration = Duration::from_secs(60);
/// New lookups let through for one caller in any [`LOOKUP_WINDOW`]. A wallet
/// claims one post, and asks again only when X did not have it yet, which
/// is remembered for [`NOT_FOUND_FOR`]; a caller that wants more is naming
/// posts to spend the budget, and is kept to a tenth of it.
const LOOKUPS_PER_CALLER: usize = 6;

/// The word a post must carry to be claimed with `secret`:
/// `shielded-` and the first twelve hex digits of
/// `H("shielded_csv withdrawal post" ‖ secret)`. The wallet derives the same word
/// (`shielded_csv_wallet::withdrawal_tokens::post_code`).
pub fn post_code(secret: &[u8; 32]) -> String {
    let mut preimage = b"shielded_csv withdrawal post".to_vec();
    preimage.extend_from_slice(secret);
    format!(
        "shielded-{}",
        &hex::encode(hash(Untagged, &[&preimage]))[..12]
    )
}

/// The challenge every withdrawal token of `issuer` answers, under `epoch`:
/// the issuer is also the origin, since the bridge both issues and redeems,
/// and the hash of the epoch is the challenge's redemption context, so a token of one
/// epoch is not one of another even under a reused key.
pub fn challenge(issuer: &str, epoch: &str) -> TokenChallenge {
    TokenChallenge::new(
        TokenType::PrivateP384,
        issuer,
        Some(hash(Untagged, &[epoch.as_bytes()])),
        &[issuer.to_owned()],
    )
}

/// How the gate runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateConfig {
    /// The bridge's own name for itself, which its tokens are bound to: its
    /// public URL.
    pub issuer: String,
    /// The campaign the tokens belong to. A new epoch has a new token key
    /// and lets every account post again.
    pub epoch: String,
    /// Tokens one post earns: the withdrawals an account can make in the
    /// epoch.
    pub tokens: usize,
    /// Text every post must contain, compared without case: a mention, a
    /// name. Links are not usable here, since X rewrites them.
    pub require: Vec<String>,
    /// The oEmbed endpoint posts are looked up at.
    pub oembed: String,
}

/// A post as the gate reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    /// The author's handle, lower case, without the `@`.
    pub author: String,
    /// The post's text, markup removed.
    pub text: String,
}

/// Why a post earns no tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueError {
    /// Not the address of a post on X.
    NotAPost,
    /// The token requests are not exactly the configured number.
    Requests,
    /// The post could not be looked up: X did not answer, or not usably,
    /// or the lookups all callers share are spent for now.
    Unavailable,
    /// The caller has had its own share of new lookups for now.
    TooMany,
    /// X has no such public post.
    NotFound,
    /// The post does not carry the code its secret gives.
    MissingCode,
    /// The post lacks text the operator requires.
    MissingText(String),
    /// The account already earned this epoch's tokens for another wallet.
    Issued,
    /// The record of issuance could not be written.
    Storage,
    /// No new batch is issued now (outside the bridge's withdrawal window),
    /// and these requests are not one on record.
    Shut,
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAPost => f.write_str("not the address of a post on X"),
            Self::Requests => f.write_str("the token requests are malformed"),
            Self::Unavailable => f.write_str("the post could not be looked up; try again"),
            Self::TooMany => f.write_str(
                "too many posts were looked up from this address; try again in a minute",
            ),
            Self::NotFound => f.write_str("no public post at that address"),
            Self::MissingCode => f.write_str("the post does not carry this wallet's code"),
            Self::MissingText(text) => write!(f, "the post must mention {text}"),
            Self::Issued => {
                f.write_str("this account's post already unlocked withdrawals for another wallet")
            }
            Self::Storage => f.write_str("cannot record the issuance"),
            Self::Shut => f.write_str("no new withdrawal tokens are issued now"),
        }
    }
}

impl std::error::Error for IssueError {}

/// The gate's one token key, as the key store the `privacypass` server
/// reads.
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

/// Lets every nonce through: the gate only checks a token here, and the
/// bridge's claim log is what says whether its nonce is spent.
struct Unchecked;

#[async_trait]
impl NonceStore for Unchecked {
    async fn reserve(&self, _: &Nonce) -> bool {
        true
    }

    async fn commit(&self, _: &Nonce) {}

    async fn release(&self, _: &Nonce) {}
}

/// The accounts that have this epoch's tokens: a keyed hash of each handle,
/// with the SHA-256 of the token requests it was issued for.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Issued {
    epoch: String,
    accounts: HashMap<String, String>,
}

/// What the gate remembers of its lookups at X, in memory only: each post
/// asked about, with what X said, and when the recent lookups were made.
///
/// A post found is not looked up again: a post's author and number do not
/// change, and its text matters only when it is first claimed. A post X
/// did not have is asked about again only after [`NOT_FOUND_FOR`]. Every
/// lookup that does go to X counts against [`LOOKUPS_PER_WINDOW`], and
/// against its caller's [`LOOKUPS_PER_CALLER`].
#[derive(Default)]
struct Lookups {
    posts: HashMap<String, (Instant, Option<Post>)>,
    order: VecDeque<String>,
    /// The lookups made in the last [`LOOKUP_WINDOW`], oldest first, each
    /// with who it was made for: never more than [`LOOKUPS_PER_WINDOW`].
    recent: VecDeque<(Instant, Caller)>,
    /// The posts being asked about now, each with the turn its askers take
    /// one at a time: the first asks X, and those behind it find the
    /// answer remembered, so claims arriving together for one post make
    /// one lookup and take one from the budget.
    asking: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

/// One asker's place in the turn for a post. Dropping it is how the asker
/// says it is done, whichever way it ends: with an answer, or cancelled
/// while waiting its turn or while X is being asked, when a request is
/// dropped part-way. Without that a cancelled asker would leave its post's
/// turn behind for good.
struct Asking<'a> {
    lookups: &'a std::sync::Mutex<Lookups>,
    id: &'a str,
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        // A poisoned lock still holds the map; the entry goes all the same.
        let mut lookups = self.lookups.lock().unwrap_or_else(|e| e.into_inner());
        lookups.done(self.id, &self.turn);
    }
}

/// What the gate knows of a post without asking X.
enum Remembered {
    Found(Post),
    NotFound,
    /// Not known: ask X, which the budget allows.
    Ask,
    /// Not known, and the budget for new lookups is spent for now.
    Busy,
    /// Not known, and the caller's own share of the budget is spent for
    /// now.
    CallerBusy,
}

impl Lookups {
    /// What is remembered of post `id` at `now`, if anything: the post, or
    /// that X had none. Takes nothing from the budget.
    fn known(&self, id: &str, now: Instant) -> Option<Option<Post>> {
        match self.posts.get(id) {
            Some((_, Some(post))) => Some(Some(post.clone())),
            Some((at, None)) if now.duration_since(*at) < NOT_FOUND_FOR => Some(None),
            _ => None,
        }
    }

    /// The turn askers about post `id` take one at a time.
    fn turn(&mut self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.asking.entry(id.to_owned()).or_default().clone()
    }

    /// An asker with `turn` for post `id` is done: the turn is dropped once
    /// nobody else has it.
    fn done(&mut self, id: &str, turn: &Arc<tokio::sync::Mutex<()>>) {
        // This asker's handle and the map's are the only two left.
        if Arc::strong_count(turn) <= 2 {
            self.asking.remove(id);
        }
    }

    /// What is known of post `id` at `now`; `Ask` takes one lookup from the
    /// budget, and from `caller`'s share of it. A caller past its share is
    /// told so even when the whole budget is spent too.
    fn recall(&mut self, id: &str, caller: Caller, now: Instant) -> Remembered {
        match self.known(id, now) {
            Some(Some(post)) => return Remembered::Found(post),
            Some(None) => return Remembered::NotFound,
            None => {}
        }
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= LOOKUP_WINDOW)
        {
            self.recent.pop_front();
        }
        let asked = self.recent.iter().filter(|(_, by)| *by == caller).count();
        if asked >= LOOKUPS_PER_CALLER {
            return Remembered::CallerBusy;
        }
        if self.recent.len() >= LOOKUPS_PER_WINDOW {
            return Remembered::Busy;
        }
        self.recent.push_back((now, caller));
        Remembered::Ask
    }

    /// Remember what X said of post `id`: the post, or that it has none.
    fn remember(&mut self, id: &str, post: Option<Post>, now: Instant) {
        if self.posts.insert(id.to_owned(), (now, post)).is_none() {
            self.order.push_back(id.to_owned());
            if self.order.len() > REMEMBERED_POSTS
                && let Some(oldest) = self.order.pop_front()
            {
                self.posts.remove(&oldest);
            }
        }
    }
}

/// The post gate of one bridge.
pub struct Gate {
    config: GateConfig,
    secret: [u8; 32],
    key: OneKey,
    challenge: [u8; 32],
    issued: tokio::sync::Mutex<Issued>,
    record: PathBuf,
    client: reqwest::Client,
    lookups: std::sync::Mutex<Lookups>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secret or the key.
        f.debug_struct("Gate")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn mac(secret: &[u8; 32], label: &str, part: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length");
    mac.update(label.as_bytes());
    mac.update(&[0]);
    mac.update(part);
    mac.finalize().into_bytes().into()
}

/// Write `bytes` to `path` whole: a sibling file, synced, renamed over it.
fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

impl Gate {
    /// The gate whose secret and record live under `dir`, making the secret
    /// on first use. A record of another epoch is set aside: its accounts
    /// may post again.
    pub fn open(config: GateConfig, dir: &Path) -> io::Result<Self> {
        if config.issuer.is_empty() || config.epoch.is_empty() {
            return Err(invalid("the gate needs an issuer and an epoch"));
        }
        if config.tokens == 0 || config.tokens > MAX_TOKENS {
            return Err(invalid(format!(
                "a post earns between 1 and {MAX_TOKENS} tokens"
            )));
        }
        std::fs::create_dir_all(dir)?;
        let key_file = dir.join(KEY_FILE);
        let secret: [u8; 32] = match std::fs::read(&key_file) {
            Ok(bytes) => bytes
                .try_into()
                .map_err(|_| invalid("the gate's secret is not 32 bytes"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let secret: [u8; 32] = rand::rng().random();
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&key_file)?;
                file.write_all(&secret)?;
                file.sync_all()?;
                secret
            }
            Err(e) => return Err(e),
        };
        let record = dir.join(RECORD_FILE);
        let issued = match std::fs::read(&record) {
            Ok(bytes) => {
                let issued: Issued = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("the gate's record of issuance is malformed"))?;
                if issued.epoch == config.epoch {
                    issued
                } else {
                    Issued {
                        epoch: config.epoch.clone(),
                        accounts: HashMap::new(),
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Issued {
                epoch: config.epoch.clone(),
                accounts: HashMap::new(),
            },
            Err(e) => return Err(e),
        };
        let seed = mac(
            &secret,
            "shielded_csv withdrawal token key",
            config.epoch.as_bytes(),
        );
        let key = OneKey(
            VoprfServer::new_from_seed(&seed, b"PrivacyPass")
                .map_err(|_| invalid("cannot derive the gate's token key"))?,
        );
        let challenge = challenge(&config.issuer, &config.epoch)
            .digest()
            .map_err(|e| invalid(format!("the gate's issuer cannot name a token issuer: {e}")))?;
        let client = reqwest::Client::builder()
            .timeout(LOOKUP_TIMEOUT)
            .build()
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Gate {
            config,
            secret,
            key,
            challenge,
            issued: tokio::sync::Mutex::new(issued),
            record,
            client,
            lookups: Default::default(),
        })
    }

    pub fn config(&self) -> &GateConfig {
        &self.config
    }

    /// The token key's public half: a compressed P-384 point.
    pub fn public_key(&self) -> Vec<u8> {
        self.key.public()
    }

    /// Post `id`, from what the gate remembers or from X ([`Lookups`]). X is
    /// asked at most once for a post it has, no more than the budget and
    /// `caller`'s share of it allow for posts it has not been asked about,
    /// and once for any number of claims that arrive for the same post
    /// together.
    async fn post(&self, caller: Caller, handle: &str, id: &str) -> Result<Post, IssueError> {
        // Declared before the turn is taken, so it is let go after it:
        // however this ends, the place in the turn is given up.
        let asking = {
            let mut lookups = self.lookups.lock().unwrap();
            match lookups.known(id, Instant::now()) {
                Some(Some(post)) => return Ok(post),
                Some(None) => return Err(IssueError::NotFound),
                None => Asking {
                    lookups: &self.lookups,
                    id,
                    turn: lookups.turn(id),
                },
            }
        };
        // One asker at a time for this post. Whoever was ahead has asked X
        // by now, so what it learnt is looked for again before asking.
        let _turn = asking.turn.lock().await;
        // The guard is let go before anything is awaited.
        let remembered = self
            .lookups
            .lock()
            .unwrap()
            .recall(id, caller, Instant::now());
        match remembered {
            Remembered::Found(post) => Ok(post),
            Remembered::NotFound => Err(IssueError::NotFound),
            Remembered::Busy => Err(IssueError::Unavailable),
            Remembered::CallerBusy => Err(IssueError::TooMany),
            Remembered::Ask => {
                let found = self.fetch(handle, id).await;
                let mut lookups = self.lookups.lock().unwrap();
                match &found {
                    Ok(post) => lookups.remember(id, Some(post.clone()), Instant::now()),
                    Err(IssueError::NotFound) => lookups.remember(id, None, Instant::now()),
                    // X did not answer usably: nothing is learnt of the post.
                    Err(_) => {}
                }
                found
            }
        }
    }

    /// Look `id` by `handle` up at the oEmbed endpoint. The address asked
    /// for is built here from a checked handle and number, never taken from
    /// the caller.
    async fn fetch(&self, handle: &str, id: &str) -> Result<Post, IssueError> {
        #[derive(Deserialize)]
        struct Oembed {
            author_url: String,
            html: String,
        }
        let url = format!(
            "{}?url=https%3A%2F%2Fx.com%2F{handle}%2Fstatus%2F{id}&omit_script=1",
            self.config.oembed
        );
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| IssueError::Unavailable)?;
        match response.status().as_u16() {
            200 => {}
            403 | 404 => return Err(IssueError::NotFound),
            _ => return Err(IssueError::Unavailable),
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| IssueError::Unavailable)?;
        if body.len() > MAX_POST_BYTES {
            return Err(IssueError::Unavailable);
        }
        let oembed: Oembed = serde_json::from_slice(&body).map_err(|_| IssueError::Unavailable)?;
        // The author is whoever X says wrote the post, not the handle in
        // the address the wallet sent: X serves a post under any handle.
        let author = oembed
            .author_url
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|handle| is_handle(handle))
            .ok_or(IssueError::Unavailable)?
            .to_ascii_lowercase();
        Ok(Post {
            author,
            text: post_text(&oembed.html),
        })
    }

    /// Whether `request` is a `TokenRequest` this gate's key signs: of the
    /// tokens' type, naming this epoch's key, and carrying a point of the
    /// group. These are the checks `issue_token_response` makes before it
    /// signs, made here without signing.
    fn signable(&self, request: &[u8; REQUEST_LEN]) -> bool {
        let (token_type, rest) = request.split_at(2);
        let (key_id, blinded) = rest.split_at(1);
        token_type == (TokenType::PrivateP384 as u16).to_be_bytes()
            && self.key.id().last() == key_id.first()
            && p384::PublicKey::from_sec1_bytes(blinded).is_ok()
    }

    /// Issue the tokens the post at `address` earns: the responses to
    /// `requests`, one `TokenResponse` after another. `secret` is the post
    /// secret whose code the post must carry, and `caller` is who a lookup
    /// of the post is counted against.
    ///
    /// With `fresh` false (the bridge's withdrawal window is shut) only a
    /// batch on record is signed again: the account's own requests, as a
    /// restored wallet presents them to get back tokens it was issued, for
    /// coins it made in time. Any other is refused ([`IssueError::Shut`]),
    /// and requests no account has on record before the post is looked up.
    pub async fn issue(
        &self,
        caller: Caller,
        address: &str,
        secret: &[u8; 32],
        requests: &[u8],
        fresh: bool,
    ) -> Result<Vec<u8>, IssueError> {
        // Everything that can be said of the requests without the post is
        // checked before the post is looked up: a claim that could never
        // be signed takes nothing from the budget for lookups.
        if requests.len() != self.config.tokens * REQUEST_LEN
            || !requests
                .as_chunks::<REQUEST_LEN>()
                .0
                .iter()
                .all(|request| self.signable(request))
        {
            return Err(IssueError::Requests);
        }
        let (handle, id) = parse_post(address).ok_or(IssueError::NotAPost)?;
        let hash = hex::encode(Sha256::digest(requests));
        if !fresh
            && !self
                .issued
                .lock()
                .await
                .accounts
                .values()
                .any(|held| *held == hash)
        {
            return Err(IssueError::Shut);
        }
        let post = self.post(caller, handle, id).await?;
        let text = post.text.to_lowercase();
        if !text.contains(&post_code(secret)) {
            return Err(IssueError::MissingCode);
        }
        if let Some(missing) = self
            .config
            .require
            .iter()
            .find(|required| !text.contains(&required.to_lowercase()))
        {
            return Err(IssueError::MissingText(missing.clone()));
        }
        // Sign before recording, so a request this key cannot sign leaves
        // the account free to try again.
        let server = Server::<Suite>::new();
        let mut responses = Vec::with_capacity(self.config.tokens * RESPONSE_LEN);
        for request in requests.as_chunks::<REQUEST_LEN>().0 {
            let request = TokenRequest::<Suite>::tls_deserialize(&mut &request[..])
                .map_err(|_| IssueError::Requests)?;
            let response = server
                .issue_token_response(&self.key, request)
                .await
                .map_err(|_| IssueError::Requests)?;
            response
                .tls_serialize(&mut responses)
                .map_err(|_| IssueError::Requests)?;
        }
        let nullifier = hex::encode(mac(
            &self.secret,
            "shielded_csv withdrawal gate account",
            post.author.as_bytes(),
        ));
        let mut issued = self.issued.lock().await;
        match issued.accounts.get(&nullifier) {
            Some(held) if *held == hash => {}
            Some(_) => return Err(IssueError::Issued),
            None if !fresh => return Err(IssueError::Shut),
            None => {
                issued.accounts.insert(nullifier.clone(), hash);
                let saved = serde_json::to_vec(&*issued)
                    .map_err(io::Error::other)
                    .and_then(|bytes| save(&self.record, &bytes));
                if let Err(e) = saved {
                    eprintln!("bridge: cannot record a token issuance: {e}");
                    issued.accounts.remove(&nullifier);
                    return Err(IssueError::Storage);
                }
            }
        }
        Ok(responses)
    }

    /// The nonce of `token`, if it is a token of this gate's epoch. Whether
    /// the nonce is spent is the bridge's claim log's to say.
    pub async fn verify(&self, token: &[u8]) -> Option<[u8; 32]> {
        if token.len() != TOKEN_LEN {
            return None;
        }
        let token = PrivateToken::<Suite>::tls_deserialize(&mut &token[..]).ok()?;
        // The authenticator covers the challenge digest and the key id only
        // as the token states them: both must be this gate's own.
        if *token.challenge_digest() != self.challenge || *token.token_key_id() != self.key.id() {
            return None;
        }
        let nonce = token.nonce();
        Server::<Suite>::new()
            .redeem_token(&self.key, &Unchecked, token)
            .await
            .ok()?;
        Some(nonce)
    }
}

fn is_handle(handle: &str) -> bool {
    (1..=15).contains(&handle.len())
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The handle and post number in the address of a post on X:
/// `https://x.com/<handle>/status/<number>`, on `twitter.com` and their
/// `www.` and `mobile.` hosts too, with any query or fragment.
pub fn parse_post(address: &str) -> Option<(&str, &str)> {
    let rest = address.trim().strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    let host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("mobile."))
        .unwrap_or(host);
    if host != "x.com" && host != "twitter.com" {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/');
    let handle = parts.next().filter(|handle| is_handle(handle))?;
    if parts.next()? != "status" {
        return None;
    }
    let id = parts
        .next()
        .filter(|id| (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()))?;
    Some((handle, id))
}

/// The text of a post in oEmbed markup: the first paragraph, tags removed
/// and the few entities X writes decoded.
pub fn post_text(html: &str) -> String {
    let body = html
        .find("<p")
        .and_then(|start| {
            // The paragraph ends after its opening tag does: in markup
            // like `<p</p>` the first `>` is the closing tag's own.
            let rest = &html[start..];
            let rest = &rest[rest.find('>')? + 1..];
            Some(&rest[..rest.find("</p>")?])
        })
        .unwrap_or("");
    let mut text = String::with_capacity(body.len());
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => {
                in_tag = true;
                // A line break or a link boundary separates words.
                text.push(' ');
            }
            '>' => in_tag = false,
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_address_gives_its_handle_and_number() {
        assert_eq!(
            parse_post("https://x.com/jack/status/20"),
            Some(("jack", "20"))
        );
        assert_eq!(
            parse_post(" https://mobile.twitter.com/Some_One/status/1234567890?s=20#top "),
            Some(("Some_One", "1234567890"))
        );
        for bad in [
            "http://x.com/jack/status/20",
            "https://x.com.evil.example/jack/status/20",
            "https://evil.example/x.com/jack/status/20",
            "https://x.com/jack/likes/20",
            "https://x.com/jack/status/",
            "https://x.com/jack/status/20a",
            "https://x.com/ja%2Fck/status/20",
            "https://x.com/a_handle_that_is_too_long/status/20",
            "x.com/jack/status/20",
        ] {
            assert_eq!(parse_post(bad), None, "{bad}");
        }
    }

    #[test]
    fn post_text_is_the_first_paragraph_without_markup() {
        let html = "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">Withdrew \
                    from <a href=\"https://twitter.com/shielded_csv?ref_src=x\">@shielded_csv</a> &amp; \
                    it worked<br>shielded-0123456789ab <a href=\"https://t.co/abc\">shielded_csv.example/…</a>\
                    </p>&mdash; a (@a) <a href=\"https://x.com/a/status/1\">May 1, 2026</a>\
                    </blockquote>";
        let text = post_text(html);
        assert!(text.contains("@shielded_csv"), "{text}");
        assert!(text.contains("& it worked shielded-0123456789ab"), "{text}");
        assert!(!text.contains("May 1"), "{text}");
        assert!(!text.contains("href"), "{text}");
        assert_eq!(post_text("no paragraph"), "");
        // Markup that is not a paragraph has no text, whatever its order.
        for broken in ["<p</p>", "<p", "<p>", "</p><p", "<p></p>", "</p>"] {
            assert_eq!(post_text(broken), "", "{broken}");
        }
        assert_eq!(post_text("<p>a</p>b</p>"), "a");
    }

    #[test]
    fn a_post_is_looked_up_once_and_new_lookups_are_capped() {
        let mut lookups = Lookups::default();
        let start = Instant::now();
        let post = Post {
            author: "alice".into(),
            text: "hello".into(),
        };
        let me = caller(1);
        // Unknown: ask. Found: never asked again.
        assert!(matches!(lookups.recall("1", me, start), Remembered::Ask));
        lookups.remember("1", Some(post.clone()), start);
        let later = start + Duration::from_secs(3600);
        assert!(matches!(lookups.recall("1", me, later), Remembered::Found(p) if p == post));
        // Not found: remembered for a while, then asked again.
        assert!(matches!(lookups.recall("2", me, start), Remembered::Ask));
        lookups.remember("2", None, start);
        assert!(matches!(
            lookups.recall("2", me, start + NOT_FOUND_FOR - Duration::from_secs(1)),
            Remembered::NotFound
        ));
        assert!(matches!(
            lookups.recall("2", me, start + NOT_FOUND_FOR),
            Remembered::Ask
        ));
        // Posts never seen before draw on one budget, whoever asks; what is
        // remembered is still answered when it is spent.
        let mut lookups = Lookups::default();
        lookups.remember("known", Some(post.clone()), start);
        for n in 0..LOOKUPS_PER_WINDOW {
            assert!(matches!(
                lookups.recall(&format!("new-{n}"), caller(n as u8), start),
                Remembered::Ask
            ));
        }
        assert!(matches!(
            lookups.recall("one-more", caller(200), start),
            Remembered::Busy
        ));
        assert!(matches!(
            lookups.recall("known", caller(200), start),
            Remembered::Found(_)
        ));
        // The budget comes back as the window moves on.
        assert!(matches!(
            lookups.recall("one-more", caller(200), start + LOOKUP_WINDOW),
            Remembered::Ask
        ));
        // Askers about one post share a turn, which goes when the last of
        // them is done; another post has its own.
        let mut lookups = Lookups::default();
        let first = lookups.turn("1");
        let second = lookups.turn("1");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &lookups.turn("2")));
        lookups.done("1", &first);
        assert!(lookups.asking.contains_key("1"), "someone is still waiting");
        drop(second);
        lookups.done("1", &first);
        assert!(!lookups.asking.contains_key("1"));
        // Only so many posts are remembered: the oldest goes first.
        let mut lookups = Lookups::default();
        for n in 0..=REMEMBERED_POSTS {
            lookups.remember(&n.to_string(), Some(post.clone()), start);
        }
        assert_eq!(lookups.posts.len(), REMEMBERED_POSTS);
        assert!(!lookups.posts.contains_key("0"));
        assert!(lookups.posts.contains_key(&REMEMBERED_POSTS.to_string()));
    }

    fn caller(host: u8) -> Caller {
        Caller::at(std::net::Ipv4Addr::new(198, 51, 100, host).into())
    }

    /// One caller naming posts nobody has seen gets its share of the
    /// lookups and no more, so the rest stay for everyone else: the flood
    /// that used to spend all sixty is told it is over its share, and
    /// another caller's post is still looked up.
    #[test]
    fn one_caller_cannot_spend_the_lookups_of_all() {
        let mut lookups = Lookups::default();
        let start = Instant::now();
        let flood = caller(1);
        let mut asked = 0;
        for n in 0..10 * LOOKUPS_PER_WINDOW {
            match lookups.recall(&format!("flood-{n}"), flood, start) {
                Remembered::Ask => asked += 1,
                Remembered::CallerBusy => {}
                _ => panic!("a flood is refused for its caller, not for everyone"),
            }
        }
        assert_eq!(asked, LOOKUPS_PER_CALLER);
        assert_eq!(lookups.recent.len(), LOOKUPS_PER_CALLER);
        // Someone else's post is looked up all the while.
        assert!(matches!(
            lookups.recall("a-real-post", caller(2), start),
            Remembered::Ask
        ));
        // What is remembered costs the flooding caller nothing either.
        lookups.remember("known", None, start);
        assert!(matches!(
            lookups.recall("known", flood, start),
            Remembered::NotFound
        ));
        // Its share comes back as the window moves on.
        assert!(matches!(
            lookups.recall("later", flood, start + LOOKUP_WINDOW),
            Remembered::Ask
        ));
        // Enough callers still spend the whole budget between them, and a
        // caller past its own share hears that first.
        let mut lookups = Lookups::default();
        for n in 0..LOOKUPS_PER_WINDOW {
            let by = caller((n / LOOKUPS_PER_CALLER) as u8);
            assert!(matches!(
                lookups.recall(&format!("post-{n}"), by, start),
                Remembered::Ask
            ));
        }
        assert!(matches!(
            lookups.recall("one-more", caller(0), start),
            Remembered::CallerBusy
        ));
        assert!(matches!(
            lookups.recall("one-more", caller(100), start),
            Remembered::Busy
        ));
    }

    /// A gate for a test, keeping its files in a directory named for `name`
    /// and looking posts up at `oembed`.
    fn test_gate(name: &str, tokens: usize, oembed: String) -> (Gate, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-gate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = GateConfig {
            issuer: "https://bridge.example".into(),
            epoch: "test".into(),
            tokens,
            require: Vec::new(),
            oembed,
        };
        (Gate::open(config, &dir).unwrap(), dir)
    }

    /// An oEmbed address nothing listens at: a lookup there fails at once.
    async fn closed_oembed() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}/oembed", listener.local_addr().unwrap())
    }

    /// The token requests a wallet would send `gate`.
    fn requests(gate: &Gate) -> Vec<u8> {
        let challenge = challenge(&gate.config.issuer, &gate.config.epoch);
        let mut out = Vec::new();
        for _ in 0..gate.config.tokens {
            let (request, _) =
                TokenRequest::<Suite>::new(gate.key.0.get_public_key(), &challenge).unwrap();
            request.tls_serialize(&mut out).unwrap();
        }
        assert_eq!(out.len(), gate.config.tokens * REQUEST_LEN);
        out
    }

    /// Token requests the gate could never sign are refused before the post
    /// is looked up, so they take nothing from the budget for lookups; the
    /// requests a wallet makes go on to the lookup.
    #[tokio::test]
    async fn requests_that_cannot_be_signed_take_no_lookup() {
        let (gate, dir) = test_gate("requests", 2, closed_oembed().await);
        let post = "https://x.com/alice/status/1";
        let good = requests(&gate);
        // In the second request: another token type, another key, and
        // bytes that are no point of the group.
        let second = REQUEST_LEN;
        let mut wrong_type = good.clone();
        wrong_type[second + 1] ^= 0x02;
        let mut wrong_key = good.clone();
        wrong_key[second + 2] ^= 0x01;
        let mut no_point = good.clone();
        no_point[second + 4..].fill(0xff);
        for bad in [&wrong_type, &wrong_key, &no_point, &good[..REQUEST_LEN]] {
            assert_eq!(
                gate.issue(caller(1), post, &[7; 32], bad, true).await,
                Err(IssueError::Requests)
            );
        }
        assert!(gate.lookups.lock().unwrap().recent.is_empty());
        // A wallet's own requests reach the lookup, which finds nobody home.
        assert_eq!(
            gate.issue(caller(1), post, &[7; 32], &good, true).await,
            Err(IssueError::Unavailable)
        );
        assert_eq!(gate.lookups.lock().unwrap().recent.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Over HTTP, behind the proxy: `POST /tokens` from one address is
    /// answered `429` once that address has had its share of lookups, and a
    /// claim from another address is still looked up: `422`, since the
    /// oEmbed endpoint here has no post, where a spent budget is `503`.
    #[tokio::test]
    async fn a_flood_of_claims_from_one_address_leaves_the_lookups_of_others() {
        use crate::bridge::{Bridge, BridgeConfig, router};
        use secp256k1::SecretKey;
        use shielded_csv_core::claim::sigil::PublisherKey;
        use shielded_csv_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};

        // An oEmbed endpoint with no posts, counting what it is asked.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        let oembed = axum::Router::new().route(
            "/oembed",
            axum::routing::get(move || {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::NOT_FOUND }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oembed_url = format!("http://{}/oembed", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, oembed).await });

        let (gate, dir) = test_gate("flood", 1, oembed_url);
        let requests = hex::encode(requests(&gate));
        let key = |byte| SecretKey::from_slice(&[byte; 32]).unwrap();
        let bridge = Bridge::open(
            BridgeConfig {
                key: BridgeKey::new(key(3)),
                receipt_key: shielded_csv_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(key(9)).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
                lightning: "http://127.0.0.1:8160".into(),
            },
            Arc::new(tokio::sync::Mutex::new(
                shielded_csv_core::testing::range_vrpc(),
            )),
            Default::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(gate)
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/tokens", listener.local_addr().unwrap());
        tokio::spawn(crate::rpc::serve(listener, router(Arc::new(bridge))));

        let client = reqwest::Client::new();
        let claim = |from: &'static str, post: usize| {
            let body = serde_json::json!({
                "post": format!("https://x.com/someone/status/{post}"),
                "secret": hex::encode([7; 32]),
                "requests": requests,
            });
            let request = client
                .post(&url)
                .header("content-type", "application/json")
                .header("x-forwarded-for", from)
                .body(body.to_string());
            async move { request.send().await.unwrap().status().as_u16() }
        };
        for post in 0..LOOKUPS_PER_CALLER {
            assert_eq!(claim("198.51.100.1", post).await, 422, "post {post}");
        }
        for post in LOOKUPS_PER_CALLER..LOOKUPS_PER_WINDOW + 5 {
            assert_eq!(claim("198.51.100.1", post).await, 429, "post {post}");
        }
        assert_eq!(claim("198.51.100.2", 1_000).await, 422);
        let asked = asked.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(asked, LOOKUPS_PER_CALLER + 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claim dropped while X is being asked, as when its request is cut
    /// off, leaves nothing behind for its post; nor does one dropped while
    /// waiting its turn behind it.
    #[tokio::test]
    async fn a_cancelled_lookup_gives_up_its_place_in_the_turn() {
        // An endpoint that takes the connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-gate-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gate = Arc::new(
            Gate::open(
                GateConfig {
                    issuer: "https://bridge.example".into(),
                    epoch: "test".into(),
                    tokens: 1,
                    require: Vec::new(),
                    oembed: format!("http://{addr}/oembed"),
                },
                &dir,
            )
            .unwrap(),
        );
        let ask =
            |gate: Arc<Gate>| tokio::spawn(async move { gate.post(caller(1), "alice", "1").await });
        let first = ask(gate.clone());
        let second = ask(gate.clone());
        // Both are in: one asking X, one waiting its turn.
        for _ in 0..200 {
            if gate
                .lookups
                .lock()
                .unwrap()
                .asking
                .get("1")
                .map(Arc::strong_count)
                == Some(3)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            gate.lookups
                .lock()
                .unwrap()
                .asking
                .get("1")
                .map(Arc::strong_count),
            Some(3)
        );
        // The waiting one is cut off: the other still has the turn.
        second.abort();
        let _ = second.await;
        assert_eq!(
            gate.lookups
                .lock()
                .unwrap()
                .asking
                .get("1")
                .map(Arc::strong_count),
            Some(2)
        );
        // The one asking X is cut off: nothing is left for the post.
        first.abort();
        let _ = first.await;
        assert!(gate.lookups.lock().unwrap().asking.is_empty());
        drop(listener);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// After the withdrawal window closes, `POST /tokens` signs again the
    /// batch an account was issued before it, so a restored wallet gets its
    /// tokens back for the coins it made in time, while a new batch, from
    /// another account or not on record, is refused with the window's
    /// reason; requests no account has on record take no lookup.
    #[tokio::test]
    async fn after_the_close_a_batch_on_record_is_signed_again_and_no_new_one() {
        use crate::bridge::{Bridge, BridgeConfig, router};
        use secp256k1::SecretKey;
        use shielded_csv_core::claim::sigil::PublisherKey;
        use shielded_csv_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy, WithdrawalWindow};
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        // X, standing in: post 1 by alice and post 2 by bob, each carrying
        // its own wallet's code.
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let oembed = axum::Router::new().route(
            "/oembed",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    HashMap<String, String>,
                >| {
                    count.fetch_add(1, Ordering::SeqCst);
                    let id = query["url"].rsplit('/').next().unwrap().to_owned();
                    let (author, secret) = if id == "1" { ("alice", 7) } else { ("bob", 8) };
                    async move {
                        axum::Json(serde_json::json!({
                            "author_url": format!("https://x.com/{author}"),
                            "html": format!("<p>{}</p>", post_code(&[secret; 32])),
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let oembed_url = format!("http://{}/oembed", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, oembed).await });

        let (gate, dir) = test_gate("window", 2, oembed_url);
        let (alice, bob, other) = (requests(&gate), requests(&gate), requests(&gate));
        let day = |date| u64::from(shielded_csv_core::date::parse_date(date).unwrap()) * 86_400;
        let clock = Arc::new(AtomicU64::new(day("2026-12-31")));
        let time = clock.clone();
        let key = |byte| SecretKey::from_slice(&[byte; 32]).unwrap();
        let bridge = Bridge::open(
            BridgeConfig {
                key: BridgeKey::new(key(3)),
                receipt_key: shielded_csv_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(key(9)).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
                lightning: "http://127.0.0.1:8160".into(),
            },
            Arc::new(tokio::sync::Mutex::new(
                shielded_csv_core::testing::range_vrpc(),
            )),
            Default::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(gate)
        .unwrap()
        .with_window(WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap())
        .with_clock(move || time.load(Ordering::SeqCst));
        let url = crate::testing::spawn_router(router(Arc::new(bridge))).await;
        let client = reqwest::Client::new();
        let claim = |post: u32, secret: u8, requests: &[u8]| {
            let request = client
                .post(format!("{url}/tokens"))
                .json(&serde_json::json!({
                    "post": format!("https://x.com/someone/status/{post}"),
                    "secret": hex::encode([secret; 32]),
                    "requests": hex::encode(requests),
                }));
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };

        // On the last day alice is issued her batch.
        assert_eq!(claim(1, 7, &alice).await.0, 200);
        // After the close her batch is signed again, a restored wallet's
        // way back to its tokens.
        clock.store(day("2027-01-01") + 3_600, Ordering::SeqCst);
        let (status, body) = claim(1, 7, &alice).await;
        assert_eq!(status, 200, "{body}");
        let responses: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            hex::decode(responses["responses"].as_str().unwrap())
                .unwrap()
                .len(),
            2 * RESPONSE_LEN
        );
        let shut = (422, "withdrawals closed on 2026-12-31 (UTC)".to_string());
        // A new batch is not issued: requests nobody has on record are
        // refused without asking X, alice's or bob's.
        let looked_up = asked.load(Ordering::SeqCst);
        assert_eq!(claim(1, 7, &other).await, shut);
        assert_eq!(claim(2, 8, &bob).await, shut);
        assert_eq!(asked.load(Ordering::SeqCst), looked_up);
        // Nor alice's batch for bob's post: only the account's own.
        assert_eq!(claim(2, 8, &alice).await, shut);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_post_code_is_fixed_by_the_secret() {
        let code = post_code(&[7; 32]);
        assert_eq!(code.len(), "shielded-".len() + 12);
        assert_eq!(code, post_code(&[7; 32]));
        assert_ne!(code, post_code(&[8; 32]));
    }
}
