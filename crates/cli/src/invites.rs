//! Verified X signups. This store has no wallet or payment operations.
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::StatusCode;
use glass_wallet::names::{display_name, is_x_id, normalise_handle};
use glass_wallet::service::MAX_TIP_RECIPIENTS;
use glass_wallet::storage::{FileStorage, Storage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::names::Refused;

const OPEN_SECS: u64 = 86_400;
const KEEP_SECS: u64 = 7 * OPEN_SECS;
const VERIFY_SECS: u64 = 600;
const MAX_INVITES: usize = 1_000;
const MAX_VERIFICATIONS: usize = 10_000;

type Answer<T> = Result<T, Refused>;
const MISSING: Refused = Refused(StatusCode::NOT_FOUND, "invite");
const CLOSED: Refused = Refused(StatusCode::CONFLICT, "closed");
const FULL: Refused = Refused(StatusCode::TOO_MANY_REQUESTS, "full");
const STORAGE: Refused = Refused(StatusCode::SERVICE_UNAVAILABLE, "storage");

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Signup {
    pub user_id: String,
    pub handle: String,
    pub name: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Invite {
    host_hash: String,
    created: u64,
    closed: bool,
    signups: BTreeMap<String, Signup>,
}

impl Invite {
    fn closed(&self, now: u64) -> bool {
        self.closed || now >= self.created + OPEN_SECS
    }
}

#[derive(Serialize)]
pub(crate) struct Review {
    closed: bool,
    count: usize,
    signups: Vec<Signup>,
}

struct Verification {
    invite: String,
    signup: Signup,
    expires: u64,
}

pub(crate) struct Invites {
    file: FileStorage,
    invites: Mutex<BTreeMap<String, Invite>>,
    verified: Mutex<HashMap<String, Verification>>,
    write_failed: AtomicBool,
}

pub(crate) fn valid_id(id: &str) -> bool {
    hex_token(id, 32)
}

fn hex_token(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Invites {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let file = FileStorage::open(path)?;
        let invites = match file.load().await.map_err(anyhow::Error::msg)? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            file,
            invites: Mutex::new(invites),
            verified: Mutex::default(),
            write_failed: AtomicBool::new(false),
        })
    }

    async fn save(&self, next: &BTreeMap<String, Invite>) -> Answer<()> {
        self.file
            .save(&serde_json::to_vec(next).expect("invites serialize"))
            .await
            .map_err(|e| {
                // An error syncing the directory can follow the rename.
                // Reopen the store before serving a potentially stale list.
                self.write_failed.store(true, Ordering::Relaxed);
                eprintln!("names: saving invites: {e}");
                STORAGE
            })
    }

    fn available(&self) -> Answer<()> {
        if self.write_failed.load(Ordering::Relaxed) {
            return Err(STORAGE);
        }
        Ok(())
    }

    pub async fn host(
        &self,
        id: &str,
        secret: &str,
        action: HostAction,
        now: u64,
    ) -> Answer<Review> {
        if !valid_id(id) || !hex_token(secret, 64) {
            return Err(MISSING);
        }
        let hash = hex::encode(Sha256::digest(secret.as_bytes()));
        // A public ID alone cannot be used to recreate an expired link.
        if id != &hash[..32] {
            return Err(MISSING);
        }
        let mut invites = self.invites.lock().await;
        self.available()?;
        let previous = invites.get(id).filter(|i| now < i.created + KEEP_SECS);
        if previous.is_some_and(|i| i.host_hash != hash)
            || (previous.is_none() && action != HostAction::Create)
        {
            return Err(MISSING);
        }
        if previous.is_none()
            || (action == HostAction::Close && previous.is_some_and(|i| !i.closed(now)))
        {
            let mut next = invites.clone();
            next.retain(|_, invite| now < invite.created + KEEP_SECS);
            if let Some(invite) = next.get_mut(id) {
                invite.closed = true;
            } else {
                if next.len() >= MAX_INVITES {
                    return Err(FULL);
                }
                next.insert(
                    id.to_owned(),
                    Invite {
                        host_hash: hash,
                        created: now,
                        closed: false,
                        signups: BTreeMap::new(),
                    },
                );
            }
            self.save(&next).await?;
            *invites = next;
        }
        let invite = invites.get(id).expect("created or authenticated");
        let closed = invite.closed(now);
        Ok(Review {
            closed,
            count: invite.signups.len(),
            signups: if closed {
                invite.signups.values().cloned().collect()
            } else {
                Vec::new()
            },
        })
    }

    pub async fn is_open(&self, id: &str, now: u64) -> Answer<()> {
        let invites = self.invites.lock().await;
        self.available()?;
        let invite = invites
            .get(id)
            .filter(|i| now < i.created + KEEP_SECS)
            .ok_or(MISSING)?;
        if invite.closed(now) {
            return Err(CLOSED);
        }
        Ok(())
    }

    pub async fn verify(
        &self,
        invite: &str,
        user_id: &str,
        handle: &str,
        name: &str,
        now: u64,
    ) -> Answer<String> {
        let handle = normalise_handle(handle)
            .filter(|_| is_x_id(user_id))
            .ok_or(Refused(StatusCode::BAD_REQUEST, "account"))?;
        self.is_open(invite, now).await?;
        let code = oauth2::CsrfToken::new_random().secret().clone();
        let mut verified = self.verified.lock().await;
        verified.retain(|_, login| login.expires > now);
        if verified.len() >= MAX_VERIFICATIONS
            && let Some(oldest) = verified
                .iter()
                .min_by_key(|(_, login)| login.expires)
                .map(|(code, _)| code.clone())
        {
            verified.remove(&oldest);
        }
        verified.insert(
            code.clone(),
            Verification {
                invite: invite.to_owned(),
                signup: Signup {
                    user_id: user_id.to_owned(),
                    handle,
                    name: display_name(name),
                },
                expires: now + VERIFY_SECS,
            },
        );
        Ok(code)
    }

    pub async fn join(&self, id: &str, code: &str, now: u64) -> Answer<()> {
        let mut invites = self.invites.lock().await;
        self.available()?;
        let invite = invites
            .get(id)
            .filter(|i| now < i.created + KEEP_SECS)
            .ok_or(MISSING)?;
        if invite.closed(now) {
            return Err(CLOSED);
        }
        let signup = self
            .verified
            .lock()
            .await
            .get(code)
            .filter(|login| login.invite == id && login.expires > now)
            .map(|login| login.signup.clone())
            .ok_or(Refused(StatusCode::UNAUTHORIZED, "sign_in"))?;
        if invite.signups.contains_key(&signup.user_id) {
            return Ok(());
        }
        if invite.signups.len() >= MAX_TIP_RECIPIENTS {
            return Err(FULL);
        }

        let mut next = invites.clone();
        next.get_mut(id)
            .expect("checked")
            .signups
            .insert(signup.user_id.clone(), signup);
        self.save(&next).await?;
        *invites = next;
        Ok(())
    }

    pub async fn prune(&self, now: u64) -> Answer<()> {
        self.verified
            .lock()
            .await
            .retain(|_, login| login.expires > now);
        let mut invites = self.invites.lock().await;
        self.available()?;
        if invites.values().any(|i| now >= i.created + KEEP_SECS) {
            let mut next = invites.clone();
            next.retain(|_, invite| now < invite.created + KEEP_SECS);
            self.save(&next).await?;
            *invites = next;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HostAction {
    Create,
    Review,
    Close,
}

#[derive(Deserialize)]
pub(crate) struct HostBody {
    pub id: String,
    pub secret: String,
    pub action: HostAction,
}

#[derive(Deserialize)]
pub(crate) struct JoinBody {
    pub id: String,
    pub code: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closed_signups_survive_restart_and_expire() {
        let dir = std::env::temp_dir().join(format!("glass-invites-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("invites.json");
        let secret = hex::encode([2; 32]);
        let id = hex::encode(&Sha256::digest(secret.as_bytes())[..16]);
        let now = 10;
        let invites = Invites::open(&path).await.unwrap();
        invites
            .host(&id, &secret, HostAction::Create, now)
            .await
            .unwrap();
        let code = invites
            .verify(&id, "7", "someone", "Someone", now)
            .await
            .unwrap();
        invites.join(&id, &code, now).await.unwrap();
        let other = invites
            .verify(&id, "8", "other", "Other", now)
            .await
            .unwrap();

        let (closed, late) = tokio::join!(
            invites.host(&id, &secret, HostAction::Close, now),
            invites.join(&id, &other, now)
        );
        assert!(closed.unwrap().closed);
        assert_eq!(late.unwrap_err(), CLOSED);
        drop(invites);

        let invites = Invites::open(&path).await.unwrap();
        let review = invites
            .host(&id, &secret, HostAction::Review, now)
            .await
            .unwrap();
        assert!(review.closed);
        assert_eq!(review.count, 1);
        assert_eq!(review.signups[0].user_id, "7");
        assert_eq!(invites.join(&id, &code, now).await.unwrap_err(), CLOSED);
        invites.prune(now + KEEP_SECS).await.unwrap();
        assert!(invites.invites.lock().await.is_empty());
        assert_eq!(
            invites.is_open(&id, now + KEEP_SECS).await.unwrap_err(),
            MISSING
        );
        assert!(matches!(
            invites
                .host(
                    &id,
                    &hex::encode([3; 32]),
                    HostAction::Create,
                    now + KEEP_SECS
                )
                .await,
            Err(MISSING)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
