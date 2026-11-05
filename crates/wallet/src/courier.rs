//! HTTP client for opaque courier mailboxes and account backups; proof
//! decoding and backup encryption belong to the wallet.

use crate::CoinCode;
use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use glass_core::claim::sigil::{Sigil, Signature};
use glass_core::hash::Digest;
use glass_core::relations::coin::CoinProof;
use glass_core::resource::id::{Address, PublicKey};
use glass_core::wire;
use serde::{Deserialize, Serialize};

/// Most of a courier's response the wallet reads: twice the largest entry a
/// courier holds (512 KiB), and its largest backup. A payment request names its payee's courier, so
/// this is a peer the wallet did not choose, and it must not be able to make
/// the wallet buffer an endless body.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// A courier's mailboxes, addressed by recipient address digest.
#[derive(Debug, Clone)]
pub struct CourierClient {
    http: HttpClient,
}

/// A mailbox entry as listed: content hash, size, posting time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: Digest,
    pub size: u64,
    pub posted_at: u64,
}

/// What a mailbox entry holds: a payment's coin proof, or the payer's early
/// notice of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mail {
    Proof(Box<CoinProof>),
    Announcement(Box<Announcement>),
}

/// A payer's notice that a payment is on its way, posted once the publisher
/// has accepted its sigil: the coin's code, the sigil, and the publisher's
/// receipt for it. The receipt shows that an accepted sigil stands behind
/// the notice, not that the coin is in it — the sigil commits to the payer's
/// state through one blinded hash — so the payee credits nothing from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    pub code: CoinCode,
    pub sigil: Sigil,
    pub receipt: Signature,
}

/// A delivery's entry id, and whether the courier lacked it before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub id: Digest,
    pub new: bool,
}

/// A courier request that failed.
#[derive(Debug)]
pub enum ClientError {
    Http(TransportError),
    Rejected { status: u16, message: String },
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "courier request failed: {e}"),
            Self::Rejected { status, message } => write!(f, "courier returned {status}: {message}"),
            Self::Malformed => write!(f, "courier returned a malformed response"),
        }
    }
}
impl std::error::Error for ClientError {}
impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        Self::Http(e)
    }
}

fn digest(s: &str) -> Result<Digest, ClientError> {
    hex::decode(s)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(ClientError::Malformed)
}

fn body(response: Response) -> Result<Vec<u8>, ClientError> {
    if response.is_success() {
        Ok(response.body)
    } else {
        Err(ClientError::Rejected {
            status: response.status,
            message: String::from_utf8_lossy(&response.body).into_owned(),
        })
    }
}

impl CourierClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: HttpClient::new(base_url),
        }
    }

    pub fn with_transport(base_url: impl Into<String>, transport: SharedTransport) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
        }
    }

    /// Post `proof` to its recipient's mailbox.
    pub async fn deliver(&self, proof: &CoinProof) -> Result<Delivered, ClientError> {
        self.post(&proof.coin.recipient, wire::encode(proof)).await
    }

    /// Post `announcement` to its payee's mailbox, before the payment's
    /// proof can be made.
    pub async fn announce(&self, announcement: &Announcement) -> Result<Delivered, ClientError> {
        self.post(
            &Address(announcement.code.recipient),
            wire::encode(announcement),
        )
        .await
    }

    async fn post(&self, recipient: &Address, bytes: Vec<u8>) -> Result<Delivered, ClientError> {
        let response = self
            .http
            .transport()
            .post(
                &self.http.url(&hex::encode(recipient.0)),
                "application/octet-stream",
                bytes,
                MAX_RESPONSE_BYTES,
            )
            .await?;
        #[derive(Deserialize)]
        struct Posted {
            id: String,
            new: bool,
        }
        let posted: Posted =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        Ok(Delivered {
            id: digest(&posted.id)?,
            new: posted.new,
        })
    }

    /// The entries in `address`'s mailbox, oldest first.
    pub async fn list(&self, address: &Address) -> Result<Vec<Entry>, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.http.url(&hex::encode(address.0)), MAX_RESPONSE_BYTES)
            .await?;
        #[derive(Deserialize)]
        struct WireEntry {
            id: String,
            size: u64,
            posted_at: u64,
        }
        #[derive(Deserialize)]
        struct Listed {
            entries: Vec<WireEntry>,
        }
        let listed: Listed =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        listed
            .entries
            .into_iter()
            .map(|e| {
                Ok(Entry {
                    id: digest(&e.id)?,
                    size: e.size,
                    posted_at: e.posted_at,
                })
            })
            .collect()
    }

    /// Replace the backup `key` names with `backup`, under `signature` by
    /// that key over it replacing the backup hashing to `previous`. A
    /// courier holding another backup answers `409`.
    pub async fn put_backup(
        &self,
        key: &PublicKey,
        previous: &Digest,
        signature: &Signature,
        backup: &[u8],
    ) -> Result<(), ClientError> {
        let response = self
            .http
            .transport()
            .put(
                &self.backup_url(key),
                "application/octet-stream",
                [&previous[..], &signature.0.serialize(), backup].concat(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        body(response).map(|_| ())
    }

    /// The backup `key` names; `None` if the courier holds none.
    pub async fn backup(&self, key: &PublicKey) -> Result<Option<Vec<u8>>, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.backup_url(key), MAX_RESPONSE_BYTES)
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        body(response).map(Some)
    }

    fn backup_url(&self, key: &PublicKey) -> String {
        self.http
            .url(&format!("backup/{}", hex::encode(key.to_bytes())))
    }

    /// Entry `id`, decoded; `None` if absent or expired. A proof is tried
    /// first: the encodings are not disjoint by construction, and a proof is
    /// verified before anything is credited from it, so a misread entry can
    /// at worst lose an announcement.
    pub async fn fetch(&self, address: &Address, id: &Digest) -> Result<Option<Mail>, ClientError> {
        let response = self
            .http
            .transport()
            .get(
                &self
                    .http
                    .url(&format!("{}/{}", hex::encode(address.0), hex::encode(id))),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        let bytes = body(response)?;
        wire::decode_exact(&bytes)
            .map(|proof| Mail::Proof(Box::new(proof)))
            .or_else(|| wire::decode_exact(&bytes).map(|a| Mail::Announcement(Box::new(a))))
            .map(Some)
            .ok_or(ClientError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::claim::coin::{Coin, CoinAccumulatorRoot};
    use glass_core::ledger::{StateRoot, accumulator::Accumulator, mmr::MmrAccumulator};
    use glass_core::relations::state_transition::{
        AccountValidityProof, RelationProof, ratchet::RatchetProof,
    };
    use glass_core::resource::value::Value;
    use glass_node::courier::{CourierLimits, CourierStore};
    use std::sync::Arc;

    #[tokio::test]
    async fn courier_round_trip() {
        let dir = std::env::temp_dir().join(format!("glass-wallet-courier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let url =
            glass_node::testing::spawn_router(glass_node::courier::router(store.clone())).await;
        let client = CourierClient::new(url);
        let coin = Coin {
            identifier: [1; 32],
            recipient: Address([2; 32]),
            amount: Value(3),
            anchor: StateRoot::empty(),
        };
        let mut mmr = MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        let proof = CoinProof {
            coin,
            index: 0,
            opening: mmr.inclusion_proof_as_of(0, 1).unwrap(),
            account: AccountValidityProof {
                relation: RelationProof::Ratchet(RatchetProof),
                anchor: StateRoot([3; 32]),
                sent_root: CoinAccumulatorRoot(mmr.get_root()),
                finalised_index: 1,
            },
        };
        let delivered = client.deliver(&proof).await.unwrap();
        assert!(delivered.new);
        let again = client.deliver(&proof).await.unwrap();
        assert!(!again.new);
        assert_eq!(again.id, delivered.id);
        let entries = client.list(&coin.recipient).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, delivered.id);
        assert_eq!(entries[0].size, wire::encode(&proof).len() as u64);
        assert_eq!(
            client.fetch(&coin.recipient, &delivered.id).await.unwrap(),
            Some(Mail::Proof(Box::new(proof)))
        );
        assert_eq!(client.fetch(&coin.recipient, &[0; 32]).await.unwrap(), None);
        let sigil = glass_core::testing::sigil(1);
        let announcement = Announcement {
            code: CoinCode::new(&coin),
            sigil,
            receipt: glass_core::testing::test_publisher().receipt(&sigil),
        };
        let announced = client.announce(&announcement).await.unwrap();
        assert_eq!(
            client.fetch(&coin.recipient, &announced.id).await.unwrap(),
            Some(Mail::Announcement(Box::new(announcement)))
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let garbage = store.post(&coin.recipient, b"garbage", now).unwrap();
        assert!(matches!(
            client.fetch(&coin.recipient, &garbage.id).await,
            Err(ClientError::Malformed)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
