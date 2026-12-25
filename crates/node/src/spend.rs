//! Withdrawal tokens spent away from an on-chain claim: the bridge's
//! `POST /tokens/spend`, for the Lightning payout service.
//!
//! A gated bridge ([`crate::gate`]) spends a token in the log record that
//! admits an on-chain claim. The Lightning payout service pays withdrawals
//! too, in a process of its own, and spends their tokens at the bridge, so
//! one record says whether a token is spent whichever way it was used. This
//! module holds what the two share: the key the service proves itself with
//! ([`SpendKey`]), the bridge's record of such spends ([`Spends`]) and the
//! service's client ([`SpendClient`]).
//!
//! A spend names the withdrawal it is for. Asked again for the same one it
//! is answered as the first time, so the service may ask again after a lost
//! answer or a restart; for any other withdrawal the token is spent.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Where the bridge and the Lightning payout service read the spend key
/// when no file is configured.
pub const SPEND_KEY_ENV: &str = "GLASS_BRIDGE_SPEND_KEY";
/// Basename of the record of spends, beside the bridge's claim log.
pub const SPENDS_FILE: &str = "token-spends.jsonl";
/// Fewest characters of a spend key: 32 of hex are 128 bits.
const MIN_KEY_CHARS: usize = 32;
const SPEND_TIMEOUT: Duration = Duration::from_secs(10);

/// The secret the Lightning payout service and the bridge share: whoever
/// holds it can spend tokens it has seen, and nothing else.
#[derive(Clone)]
pub struct SpendKey(String);

impl std::fmt::Debug for SpendKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SpendKey(..)")
    }
}

impl SpendKey {
    /// `secret`, without the white space around it: at least 32 visible
    /// ASCII characters.
    pub fn new(secret: &str) -> anyhow::Result<Self> {
        let secret = secret.trim();
        anyhow::ensure!(
            secret.len() >= MIN_KEY_CHARS && secret.bytes().all(|b| b.is_ascii_graphic()),
            "the bridge's spend key must be at least {MIN_KEY_CHARS} visible ASCII characters \
             (openssl rand -hex 32)"
        );
        Ok(Self(secret.to_owned()))
    }

    /// The key in `file`, or else in [`SPEND_KEY_ENV`]; `None` with neither.
    pub fn load(file: Option<&Path>) -> anyhow::Result<Option<Self>> {
        let secret = match file {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("reading the spend key at {}", path.display()))?,
            None => match std::env::var(SPEND_KEY_ENV) {
                Ok(secret) if !secret.trim().is_empty() => secret,
                _ => return Ok(None),
            },
        };
        Self::new(&secret).map(Some)
    }

    /// Whether `authorization`, a request's header, carries this key as its
    /// bearer token. The comparison takes the same time wherever the two
    /// differ.
    pub(crate) fn authorizes(&self, authorization: Option<&[u8]>) -> bool {
        let Some(given) = authorization.and_then(|value| value.strip_prefix(b"Bearer ")) else {
            return false;
        };
        let mac = |bytes: &[u8]| {
            let mut mac = Hmac::<Sha256>::new_from_slice(b"glass bridge spend key")
                .expect("HMAC takes a key of any length");
            mac.update(bytes);
            mac
        };
        mac(given)
            .verify_slice(&mac(self.0.as_bytes()).finalize().into_bytes())
            .is_ok()
    }
}

/// The body of `POST /tokens/spend`.
#[derive(Serialize, Deserialize)]
pub(crate) struct SpendRequest {
    /// The token, hex.
    pub token: String,
    /// The withdrawal it is spent for: 16 bytes of hex.
    pub withdrawal: String,
}

/// One line of the record.
#[derive(Serialize, Deserialize)]
struct Line {
    nonce: String,
    withdrawal: String,
}

/// The bridge's record of tokens spent for a withdrawal it holds no claim
/// for: each nonce with that withdrawal, both hex.
///
/// An append-only file of its own, so the claim log and its format are as
/// they were: a bridge that never spent a token this way has no such file.
/// It is read and written under the claim log's lock. A spend is appended
/// and synced before it is answered, so every spend answered is found after
/// a crash; a last line cut short was never answered, and is dropped. One
/// written whole but not answered stands: the service asks again for the
/// same withdrawal and is told yes.
#[derive(Default)]
pub(crate) struct Spends {
    by_nonce: HashMap<String, String>,
    path: Option<PathBuf>,
    /// Opened by the first spend of this run.
    file: Option<File>,
}

impl Spends {
    /// The record under `dir`, whose lock the caller holds.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        let path = dir.join(SPENDS_FILE);
        let mut spends = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        let file = match OpenOptions::new().read(true).append(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(spends),
            Err(e) => return Err(e),
        };
        let mut reader = BufReader::new(&file);
        let mut complete = 0u64;
        loop {
            let mut line = Vec::new();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                file.set_len(complete)?;
                break;
            }
            let Line { nonce, withdrawal } = serde_json::from_slice(&line)
                .map_err(|_| invalid("a record of a spent withdrawal token does not parse"))?;
            if spends.by_nonce.insert(nonce, withdrawal).is_some() {
                return Err(invalid("a withdrawal token is recorded as spent twice"));
            }
            complete += read as u64;
        }
        // What a stopped run wrote and did not sync is relied on from here.
        file.sync_data()?;
        spends.file = Some(file);
        Ok(spends)
    }

    /// The withdrawal the token of `nonce` was spent for, if it was.
    pub fn get(&self, nonce: &str) -> Option<&str> {
        self.by_nonce.get(nonce).map(String::as_str)
    }

    /// Record the token of `nonce`, not spent yet, as spent for
    /// `withdrawal`, durably. After a failure what the file holds is not
    /// known: the caller writes nothing more until it is opened again.
    pub fn record(&mut self, nonce: String, withdrawal: String) -> io::Result<()> {
        if self.file.is_none() {
            let path = self
                .path
                .as_ref()
                .ok_or_else(|| io::Error::other("spent tokens need a data directory"))?;
            let mut options = OpenOptions::new();
            options.append(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(path)?;
            // The new file's name must survive a crash as its lines do.
            #[cfg(unix)]
            if let Some(dir) = path.parent() {
                File::open(dir)?.sync_all()?;
            }
            self.file = Some(file);
        }
        let mut line = serde_json::to_string(&Line {
            nonce: nonce.clone(),
            withdrawal: withdrawal.clone(),
        })?;
        line.push('\n');
        let file = self.file.as_mut().expect("opened above");
        file.write_all(line.as_bytes())?;
        file.sync_data()?;
        self.by_nonce.insert(nonce, withdrawal);
        Ok(())
    }
}

/// What the bridge said of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spend {
    /// Spent for the withdrawal, now or before.
    Spent,
    /// Spent already, for another withdrawal or an on-chain claim.
    AlreadySpent,
    /// Not a token of the bridge's current epoch.
    Invalid,
}

/// Spends tokens at the bridge at one URL.
pub struct SpendClient {
    url: String,
    key: SpendKey,
    http: reqwest::Client,
}

impl SpendClient {
    /// A client of the bridge at `url`: `https`, or `http` on a loopback
    /// address, since the key goes with every request.
    pub fn new(url: &str, key: SpendKey) -> anyhow::Result<Self> {
        let loopback = reqwest::Url::parse(url).ok().is_some_and(|url| {
            url.host_str().is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
        });
        anyhow::ensure!(
            glass_core::service_url::is_service_url(url)
                && (loopback || url.starts_with("https://")),
            "the bridge's URL must be an https base URL, or http on a loopback address"
        );
        Ok(Self {
            url: format!("{}/tokens/spend", url.trim_end_matches('/')),
            key,
            http: reqwest::Client::builder()
                .timeout(SPEND_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
        })
    }

    /// Spend `token` for `withdrawal` (16 bytes of hex). An error is no
    /// answer: the token may or may not be spent, and asking again for the
    /// same withdrawal settles it.
    pub async fn spend(&self, token: &[u8], withdrawal: &str) -> anyhow::Result<Spend> {
        #[derive(Deserialize)]
        struct Refusal {
            error: String,
        }
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(&self.key.0)
            .json(&SpendRequest {
                token: hex::encode(token),
                withdrawal: withdrawal.to_owned(),
            })
            .send()
            .await
            .context("asking the bridge to spend a withdrawal token")?;
        let status = response.status();
        // A 403 counts only in the bridge's own words: a proxy in front of
        // it answers 403 too.
        match status.as_u16() {
            204 => return Ok(Spend::Spent),
            403 => match response.json::<Refusal>().await.map(|r| r.error).as_deref() {
                Ok("token_spent") => return Ok(Spend::AlreadySpent),
                Ok("token_invalid") => return Ok(Spend::Invalid),
                _ => {}
            },
            _ => {}
        }
        anyhow::bail!("the bridge answered {status} to spending a withdrawal token")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spend_key_is_long_and_never_printed() {
        let secret = "0123456789abcdef0123456789abcdef";
        let key = SpendKey::new(&format!(" {secret}\n")).unwrap();
        assert!(!format!("{key:?}").contains(secret));
        let error = SpendKey::new("short-secret").unwrap_err().to_string();
        assert!(!error.contains("short-secret"), "{error}");
        let header = |text: String| key.authorizes(Some(text.as_bytes()));
        assert!(header(format!("Bearer {secret}")));
        assert!(!header(format!("Bearer {secret}0")));
        assert!(!header(format!("Bearer {}", &secret[1..])));
        assert!(!header(secret.to_owned()));
        assert!(!header("Bearer ".to_owned()));
        assert!(!key.authorizes(None));
    }

    #[test]
    fn the_key_goes_only_over_https_or_loopback() {
        let new = |url| SpendClient::new(url, SpendKey::new(&"k".repeat(32)).unwrap()).is_ok();
        for url in [
            "https://bridge.example/bridge",
            "http://127.0.0.1:8150",
            "http://[::1]:8150",
            "http://localhost:8150",
        ] {
            assert!(new(url), "{url}");
        }
        for url in [
            "http://bridge.example",
            "http://127.0.0.1.example",
            "127.0.0.1:8150",
        ] {
            assert!(!new(url), "{url}");
        }
    }

    /// Spends are found again, a line cut short is dropped and written over,
    /// and any other damage refuses the record.
    #[test]
    fn spends_survive_a_reopen_and_a_torn_line_does_not() {
        let dir = std::env::temp_dir().join(format!("glass-spends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SPENDS_FILE);
        let mut spends = Spends::open(&dir).unwrap();
        assert!(!path.exists(), "no file before the first spend");
        spends.record("aa".into(), "01".into()).unwrap();
        drop(spends);
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, [&whole[..], b"{\"nonce\":\"bb\""].concat()).unwrap();
        let mut spends = Spends::open(&dir).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), whole);
        assert_eq!((spends.get("aa"), spends.get("bb")), (Some("01"), None));
        spends.record("bb".into(), "02".into()).unwrap();
        drop(spends);
        let spends = Spends::open(&dir).unwrap();
        assert_eq!(
            (spends.get("aa"), spends.get("bb")),
            (Some("01"), Some("02"))
        );
        for damaged in [[&whole[..], b"garbage\n"].concat(), whole.repeat(2)] {
            std::fs::write(&path, damaged).unwrap();
            assert!(matches!(Spends::open(&dir), Err(e) if e.kind() == io::ErrorKind::InvalidData));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
