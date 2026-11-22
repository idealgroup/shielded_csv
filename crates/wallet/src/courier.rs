//! HTTP client for opaque courier mailboxes and account backups; proof
//! decoding and backup encryption belong to the wallet.

use crate::request::PaymentRequest;
use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use glass_core::claim::sigil::Signature;
use glass_core::hash::Digest;
use glass_core::relations::coin::{CoinHandoff, CoinProof, PendingCoin};
use glass_core::resource::id::{Address, PublicKey};
use glass_core::wire;
use serde::Deserialize;

/// Most of a courier's response the wallet reads: twice the largest entry a
/// courier holds (512 KiB), and its largest backup. A payment request names its payee's courier, so
/// this is a peer the wallet did not choose, and it must not be able to make
/// the wallet buffer an endless body.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// The RFC 6454 ASCII origin of the courier at `url`, which signatures bind:
/// lowercase scheme and host, the port only when it is not the scheme's
/// default, and no path. `None` unless `url` is an http(s) URL with a host.
pub fn origin_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let (scheme, host) = (url.scheme(), url.host_str()?);
    Some(match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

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

/// What a mailbox entry holds: a payment's coin proof, the payment pending
/// its sigil's publication, or a payment request someone asks the mailbox's
/// owner to pay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mail {
    Proof(Box<CoinProof>),
    Pending(Box<PendingCoin>),
    Request(Box<PaymentRequest>),
}

impl Mail {
    /// Read an entry. The two coin handoffs share one tagged wire encoding
    /// ([`CoinHandoff`]), so neither reads as the other; a request is its
    /// bech32m text, whose first byte is no handoff tag and whose checksum no
    /// wire encoding passes by chance. `None` for anything else.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        wire::decode_exact(bytes)
            .map(|handoff| match handoff {
                CoinHandoff::Proof(proof) => Mail::Proof(proof),
                CoinHandoff::Pending(pending) => Mail::Pending(pending),
            })
            .or_else(|| {
                let text = std::str::from_utf8(bytes).ok()?;
                PaymentRequest::decode(text)
                    .ok()
                    .map(|r| Mail::Request(Box::new(r)))
            })
    }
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

/// How much of a refusal's body [`ClientError::Rejected`] keeps: a
/// courier's own refusals are a line, and a courier is any URL a request
/// names, so whatever else it answers is not shown whole.
const REJECTION_CHARS: usize = 200;

fn body(response: Response) -> Result<Vec<u8>, ClientError> {
    if response.is_success() {
        Ok(response.body)
    } else {
        Err(ClientError::Rejected {
            status: response.status,
            message: String::from_utf8_lossy(&response.body)
                .chars()
                .filter(|c| !c.is_control())
                .take(REJECTION_CHARS)
                .collect(),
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

    /// Post `handoff` — a coin's proof, or the coin pending its sigil's
    /// publication — to its recipient's mailbox.
    pub async fn deliver(&self, handoff: &CoinHandoff) -> Result<Delivered, ClientError> {
        self.post(&handoff.coin().recipient, wire::encode(handoff))
            .await
    }

    /// Post `request`, a payment request's bech32m text, to `payer`'s
    /// mailbox: asking that wallet to pay it.
    pub async fn ask(&self, payer: &Address, request: &str) -> Result<Delivered, ClientError> {
        self.post(payer, request.as_bytes().to_vec()).await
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

    /// Entry `id`, decoded ([`Mail::decode`]); `None` if absent or expired.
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
        Mail::decode(&body(response)?)
            .map(Some)
            .ok_or(ClientError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Chain;
    use glass_core::claim::coin::{Coin, CoinAccumulatorRoot};
    use glass_core::ledger::{StateRoot, accumulator::Accumulator, mmr::MmrAccumulator};
    use glass_core::relations::coin::CoinRelationProof;
    use glass_core::relations::prepare_sigil::{PrepareSigilProof, PreparedSigil};
    use glass_core::resource::value::Value;
    use glass_node::courier::{CourierLimits, CourierStore};
    use std::sync::Arc;

    fn coin() -> Coin {
        Coin {
            identifier: [1; 32],
            recipient: Address([2; 32]),
            amount: Value(3),
            anchor: StateRoot::empty(),
        }
    }

    /// A coin proof as the courier carries it: the statement, written
    /// directly, since the courier reads none of it.
    fn proof() -> CoinProof {
        let coin = coin();
        let mut mmr = MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        CoinProof {
            coin,
            index: 0,
            opening: mmr.inclusion_proof_as_of(0, 1).unwrap(),
            sent_root: CoinAccumulatorRoot(mmr.get_root()),
            sent_count: 1,
            anchor: StateRoot([3; 32]),
            proof: CoinRelationProof,
        }
    }

    /// The same coin pending its sigil's publication.
    fn pending() -> PendingCoin {
        let coin = coin();
        let mut mmr = MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        let sigil = glass_core::testing::sigil(1);
        PendingCoin {
            prepared: PreparedSigil {
                sigil,
                end: StateRoot::genesis(),
                end_ordinal: 0,
                sent_root: CoinAccumulatorRoot(mmr.get_root()),
                sent_count: 1,
                proof: PrepareSigilProof,
            },
            coin,
            index: 0,
            opening: mmr.inclusion_proof_as_of(0, 1).unwrap(),
            receipt: glass_core::testing::test_publisher().receipt(&sigil),
        }
    }

    /// A refusal keeps a short prefix of the body, without control
    /// characters (a terminal escape, say).
    #[test]
    fn a_refusal_keeps_a_short_printable_prefix_of_the_body() {
        let response = Response {
            status: 500,
            body: [b"\x1b[2Jno".as_slice(), &[b'x'; 10_000]].concat(),
        };
        let Err(ClientError::Rejected { status, message }) = body(response) else {
            panic!("a 500 is a refusal");
        };
        assert_eq!(status, 500);
        assert_eq!(message.chars().count(), REJECTION_CHARS);
        assert!(message.starts_with("[2Jnox"));
    }

    fn request() -> PaymentRequest {
        let key = glass_core::resource::id::IDSeed([4; 32]).address_key(0);
        let opening = glass_core::resource::id::AddressOpening {
            key: key.derive_pubkey(),
            binding: [5; 32],
        };
        PaymentRequest {
            amount: Some(Value(7)),
            memo: Some("lunch".into()),
            ..PaymentRequest::new(Chain::Local, opening, [6; 16])
        }
        .signed(&key)
        .unwrap()
    }

    #[test]
    fn entries_are_told_apart() {
        let proof = proof();
        let pending = pending();
        let request = request();
        let proof_bytes = wire::encode(&CoinHandoff::Proof(Box::new(proof.clone())));
        assert_eq!(
            Mail::decode(&proof_bytes),
            Some(Mail::Proof(Box::new(proof.clone())))
        );
        assert_eq!(
            Mail::decode(&wire::encode(&CoinHandoff::Pending(Box::new(
                pending.clone()
            )))),
            Some(Mail::Pending(Box::new(pending)))
        );
        assert_eq!(
            Mail::decode(request.encode().unwrap().as_bytes()),
            Some(Mail::Request(Box::new(request.clone())))
        );
        let mut broken = request.encode().unwrap().into_bytes();
        let last = broken.len() - 1;
        broken[last] = if broken[last] == b'q' { b'p' } else { b'q' };
        let mut truncated = proof_bytes.clone();
        truncated.pop();
        // An untagged proof is not a handoff.
        let untagged = wire::encode(&proof);
        for junk in [
            &b"garbage"[..],
            &[],
            &[0xff; 40],
            &broken,
            &truncated,
            &untagged,
            format!("scsv:{}", request.encode().unwrap()).as_bytes(),
        ] {
            assert_eq!(Mail::decode(junk), None);
        }
    }

    #[tokio::test]
    async fn courier_round_trip() {
        let dir = std::env::temp_dir().join(format!("glass-wallet-courier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let url =
            glass_node::testing::spawn_router(glass_node::courier::router(store.clone())).await;
        let client = CourierClient::new(url);
        let proof = CoinHandoff::Proof(Box::new(proof()));
        let coin = *proof.coin();
        let delivered = client.deliver(&proof).await.unwrap();
        assert!(delivered.new);
        let again = client.deliver(&proof).await.unwrap();
        assert!(!again.new);
        assert_eq!(again.id, delivered.id);
        let entries = client.list(&coin.recipient).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, delivered.id);
        assert_eq!(entries[0].size, wire::encode(&proof).len() as u64);
        let CoinHandoff::Proof(inner) = proof else {
            unreachable!()
        };
        assert_eq!(
            client.fetch(&coin.recipient, &delivered.id).await.unwrap(),
            Some(Mail::Proof(inner))
        );
        assert_eq!(client.fetch(&coin.recipient, &[0; 32]).await.unwrap(), None);
        let pending = CoinHandoff::Pending(Box::new(pending()));
        let posted = client.deliver(&pending).await.unwrap();
        let CoinHandoff::Pending(inner) = pending else {
            unreachable!()
        };
        assert_eq!(
            client.fetch(&coin.recipient, &posted.id).await.unwrap(),
            Some(Mail::Pending(inner))
        );
        let asked = client
            .ask(&coin.recipient, &request().encode().unwrap())
            .await
            .unwrap();
        assert_eq!(
            client.fetch(&coin.recipient, &asked.id).await.unwrap(),
            Some(Mail::Request(Box::new(request())))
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
