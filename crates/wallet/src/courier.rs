//! HTTP client for a courier's mailboxes and account backups. Mailbox reads
//! and deletions, and backup reads, carry a signature by the address's mailbox key
//! (or the backup key); everything a mailbox holds is a sealed envelope that
//! the wallet opens ([`crate::message`]), and the courier never sees inside.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::message::{CourierMessage, seal_message_for};
use crate::transport::{Response, SharedTransport, TransportError};
use glass_core::claim::sigil::Signature;
use glass_core::courier::{
    PublicUrl, Purpose, authorization, envelope_info, mailbox_message, open, sign,
};
use glass_core::hash::Digest;
use glass_core::relations::AccountProver;
use glass_core::resource::id::{MailboxId, MailboxOpening, PrivateKey, PublicKey};
use serde::Deserialize;

/// Most of a courier's response the wallet reads: twice the largest entry a
/// courier holds (512 KiB), and its largest backup. A payment request names its payee's courier, so
/// this is a peer the wallet did not choose, and it must not be able to make
/// the wallet buffer an endless body.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// How many mailboxes one batch listing names: few enough that the listings
/// of that many full mailboxes (a default courier holds 64 entries each,
/// about 14 KB sealed and hex-encoded) stay well under
/// [`MAX_RESPONSE_BYTES`], so that filling some mailboxes cannot stop a
/// wallet from listing all of them. A courier lists at most 256 per request.
const LISTS_PER_REQUEST: usize = 32;

/// Unix seconds now, from the platform.
#[cfg(not(target_arch = "wasm32"))]
pub type SharedClock = Arc<dyn Fn() -> u64 + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type SharedClock = Arc<dyn Fn() -> u64>;

/// A mailbox the wallet reads: the mailbox opening of its address, which the courier
/// checks, and the key that signs for it.
#[derive(Clone, Copy)]
pub struct Mailbox {
    pub opening: MailboxOpening,
    pub key: PrivateKey,
}

impl Mailbox {
    pub fn mailbox(&self) -> MailboxId {
        self.opening.mailbox()
    }
}

/// A courier's mailboxes, each named by its [`MailboxId`].
#[derive(Clone)]
pub struct CourierClient {
    transport: SharedTransport,
    url: PublicUrl,
    /// The network's request prefix, which envelopes are bound to.
    hrp: &'static str,
    clock: Option<SharedClock>,
    /// How far the courier's clock is ahead of the local one, in seconds,
    /// as of its last `401`. It is the local clock's error, so clients for
    /// every courier of a wallet share one.
    skew: Arc<AtomicI64>,
}

/// A mailbox entry as listed: content hash, size, posting time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: Digest,
    pub size: u64,
    pub posted_at: u64,
}

/// A delivery's entry id. The courier does not say whether it held the
/// envelope before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub id: Digest,
}

/// A courier request that failed.
#[derive(Debug)]
pub enum ClientError {
    Http(TransportError),
    Rejected {
        status: u16,
        message: String,
    },
    Malformed,
    /// The courier URL is not `http(s)://host[:port][/path]` in lowercase
    /// with no default port, userinfo, query or fragment.
    BadUrl(String),
    /// The message to post carries a card or request that cannot be encoded.
    Unsendable,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "courier request failed: {e}"),
            Self::Rejected { status, message } => write!(f, "courier returned {status}: {message}"),
            Self::Malformed => write!(f, "courier returned a malformed response"),
            Self::BadUrl(e) => write!(f, "{e}"),
            Self::Unsendable => write!(f, "the message cannot be encoded"),
        }
    }
}
impl std::error::Error for ClientError {}
impl ClientError {
    /// Whether the courier refused a post because the mailbox holds all the
    /// entries it takes (`507 mailbox full`) until its owner reads them or
    /// they expire.
    pub fn is_mailbox_full(&self) -> bool {
        matches!(self, Self::Rejected { status: 507, message } if message.starts_with("mailbox full"))
    }

    /// Whether the courier refused the request because this address sent it
    /// too many (`429`); it says when to ask again in `Retry-After`.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Rejected { status: 429, .. })
    }
}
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
            // A courier is any URL a request names.
            message: crate::rpc::service_body(&response.body),
        })
    }
}

impl CourierClient {
    /// A client for the courier at `url`, on the network whose request prefix
    /// is `hrp`. Without [`Self::with_clock`] it starts from time 0 and
    /// learns the courier's time from its first refusal.
    pub fn with_transport(
        url: &str,
        transport: SharedTransport,
        hrp: &'static str,
    ) -> Result<Self, ClientError> {
        Ok(Self {
            transport,
            url: PublicUrl::parse(url).map_err(ClientError::BadUrl)?,
            hrp,
            clock: None,
            skew: Arc::default(),
        })
    }

    /// Sign with `clock`'s time plus `skew`, the courier's lead over it,
    /// which this client updates.
    pub fn with_clock(mut self, clock: Option<SharedClock>, skew: Arc<AtomicI64>) -> Self {
        self.clock = clock;
        self.skew = skew;
        self
    }

    /// The origin signatures bind: the courier's, as the wallet reaches it.
    pub fn origin(&self) -> &str {
        &self.url.origin
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}{path}", self.url.origin, self.url.prefix)
    }

    fn time(&self) -> u64 {
        let local = self.clock.as_ref().map_or(0, |clock| clock());
        local.saturating_add_signed(self.skew.load(Ordering::Relaxed))
    }

    /// Send a request signed for `path`, built by `sign_for` from the time
    /// and the signed target (the prefix and path) into an `Authorization`
    /// header and a body. A `401` is retried once at the courier's time, from
    /// its `Date` header, which is kept for the next request.
    async fn signed(
        &self,
        method: &'static str,
        path: &str,
        sign_for: impl Fn(u64, &str) -> (Option<String>, Vec<u8>),
    ) -> Result<Response, ClientError> {
        let target = format!("{}{path}", self.url.prefix);
        let mut retried = false;
        loop {
            let t = self.time();
            let (authorization, request) = sign_for(t, &target);
            let response = self
                .transport
                .request(
                    method,
                    &self.url(path),
                    authorization,
                    request,
                    MAX_RESPONSE_BYTES,
                )
                .await?;
            match response.date {
                Some(date) if response.status == 401 && !retried => {
                    let local = self.clock.as_ref().map_or(0, |clock| clock());
                    self.skew
                        .store(date as i64 - local as i64, Ordering::Relaxed);
                    retried = true;
                }
                _ => return Ok(response),
            }
        }
    }

    /// A signed request on `mailbox`: `GET`, or `DELETE` of an entry.
    async fn authorised(
        &self,
        method: &'static str,
        mailbox: &Mailbox,
        path: &str,
    ) -> Result<Response, ClientError> {
        self.signed(method, path, |t, target| {
            let signature = sign(
                &mailbox.key,
                &mailbox_message(&self.url.origin, method, target, t),
            );
            (
                Some(authorization(&mailbox.opening.to_bytes(), t, &signature)),
                Vec::new(),
            )
        })
        .await
    }

    /// Post a message sealed to the address `to` opens. For a handoff or an
    /// introduction, `sender` adds authenticated attribution inside the base
    /// envelope.
    pub async fn send<P: AccountProver>(
        &self,
        to: &MailboxOpening,
        sender: Option<&PrivateKey>,
        message: &CourierMessage<P>,
    ) -> Result<Delivered, ClientError> {
        let envelope = self.seal(to, sender, message)?;
        self.post(to, &envelope).await
    }

    /// The envelope [`Self::send`] would post: sealing is randomised, so a
    /// caller that may post the same message again keeps these bytes.
    pub fn seal<P: AccountProver>(
        &self,
        to: &MailboxOpening,
        sender: Option<&PrivateKey>,
        message: &CourierMessage<P>,
    ) -> Result<Vec<u8>, ClientError> {
        seal_message_for(self.hrp, to, sender, message).ok_or(ClientError::Unsendable)
    }

    /// Post `envelope` to the mailbox of the address `to` opens; the courier
    /// checks the opening.
    pub async fn post(
        &self,
        to: &MailboxOpening,
        envelope: &[u8],
    ) -> Result<Delivered, ClientError> {
        let response = self
            .transport
            .post(
                &self.url(&format!("/{}", hex::encode(to.mailbox().0))),
                "application/octet-stream",
                [&to.to_bytes()[..], envelope].concat(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        #[derive(Deserialize)]
        struct Posted {
            id: String,
        }
        let posted: Posted =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        Ok(Delivered {
            id: digest(&posted.id)?,
        })
    }

    /// The entries in each of `mailboxes`, oldest first, in order: one
    /// request per [`LISTS_PER_REQUEST`] mailboxes, each listing sealed by
    /// the courier to its address's mailbox key. A request that fails (a
    /// `429` once this address has listed its budget of mailboxes, say)
    /// ends the listing: the lists of the mailboxes before it come back
    /// with the error, so a caller acts on what was listed and asks again
    /// from the first mailbox left unlisted. `None` when every mailbox was
    /// listed.
    pub async fn list(&self, mailboxes: &[Mailbox]) -> (Vec<Vec<Entry>>, Option<ClientError>) {
        let mut lists = Vec::with_capacity(mailboxes.len());
        for chunk in mailboxes.chunks(LISTS_PER_REQUEST) {
            if let Err(e) = self.list_chunk(chunk, &mut lists).await {
                return (lists, Some(e));
            }
        }
        (lists, None)
    }

    /// List the mailboxes of one request, pushing each opened list to
    /// `lists` in order: on a list that does not open, those before it.
    async fn list_chunk(
        &self,
        chunk: &[Mailbox],
        lists: &mut Vec<Vec<Entry>>,
    ) -> Result<(), ClientError> {
        let response = self
            .signed("POST", "/list", |t, target| {
                let message = mailbox_message(&self.url.origin, "POST", target, t);
                let mut request = t.to_be_bytes().to_vec();
                for mailbox in chunk {
                    request.extend_from_slice(&mailbox.opening.to_bytes());
                    request.extend_from_slice(&sign(&mailbox.key, &message).0.serialize());
                }
                (None, request)
            })
            .await?;
        #[derive(Deserialize)]
        struct Listed {
            lists: Vec<String>,
        }
        let listed: Listed =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        if listed.lists.len() != chunk.len() {
            return Err(ClientError::Malformed);
        }
        for (mailbox, sealed) in chunk.iter().zip(listed.lists) {
            lists.push(self.open_list(mailbox, &sealed)?);
        }
        Ok(())
    }

    fn open_list(&self, mailbox: &Mailbox, sealed: &str) -> Result<Vec<Entry>, ClientError> {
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
        let info = envelope_info(self.hrp, Purpose::List, &mailbox.mailbox());
        let listed: Listed = hex::decode(sealed)
            .ok()
            .and_then(|envelope| open(&mailbox.key, None, &info, &envelope))
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or(ClientError::Malformed)?;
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

    /// Entry `id` of `mailbox`, as posted: an envelope for the wallet to
    /// open. `None` if absent or expired.
    pub async fn fetch(
        &self,
        mailbox: &Mailbox,
        id: &Digest,
    ) -> Result<Option<Vec<u8>>, ClientError> {
        let response = self
            .authorised(
                "GET",
                mailbox,
                &format!("/{}/{}", hex::encode(mailbox.mailbox().0), hex::encode(id)),
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        body(response).map(Some)
    }

    /// Delete entry `id` from `mailbox`; deleting an absent entry succeeds.
    pub async fn delete(&self, mailbox: &Mailbox, id: &Digest) -> Result<(), ClientError> {
        let response = self
            .authorised(
                "DELETE",
                mailbox,
                &format!("/{}/{}", hex::encode(mailbox.mailbox().0), hex::encode(id)),
            )
            .await?;
        body(response).map(|_| ())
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
            .transport
            .put(
                &self.backup_url(key),
                "application/octet-stream",
                [&previous[..], &signature.0.serialize(), backup].concat(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        body(response).map(|_| ())
    }

    /// The backup `key` names; `None` if the courier holds none. Only the
    /// key's owner can read it: the request is signed by `key`.
    pub async fn backup(&self, key: &PrivateKey) -> Result<Option<Vec<u8>>, ClientError> {
        let public = key.derive_pubkey();
        let path = format!("/backup/{}", hex::encode(public.to_bytes()));
        let response = self
            .signed("GET", &path, |t, target| {
                let signature = sign(key, &mailbox_message(&self.url.origin, "GET", target, t));
                (
                    Some(authorization(&public.to_bytes(), t, &signature)),
                    Vec::new(),
                )
            })
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        body(response).map(Some)
    }

    fn backup_url(&self, key: &PublicKey) -> String {
        self.url(&format!("/backup/{}", hex::encode(key.to_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::open_message;
    use crate::request::Chain;
    use crate::transport::ReqwestTransport;
    use glass_core::claim::coin::CoinHandoff;
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;
    use glass_node::courier::{CourierLimits, CourierStore};
    use std::sync::atomic::AtomicU64;

    /// The mailbox of address `n`: its opening and the key that signs for it.
    fn mailbox(n: u8) -> Mailbox {
        let key = IDSeed([n; 32]).mailbox_key(0);
        Mailbox {
            opening: MailboxOpening {
                key: key.derive_pubkey(),
                binding: [n; 32],
            },
            key,
        }
    }

    /// A coin as the courier carries it, paying `mailbox`'s address: the
    /// courier reads none of it.
    fn handoff_to(mailbox: &Mailbox) -> CoinHandoff {
        let payment = glass_core::testing::payment(&[(mailbox.opening.address(), Value(3))]);
        CoinHandoff::Coin(Box::new(payment.coin(0)))
    }

    fn courier() -> (Arc<CourierStore>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "glass-wallet-courier-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        (store, dir)
    }

    fn client(url: &str) -> CourierClient {
        CourierClient::with_transport(url, ReqwestTransport::shared(), Chain::Local.hrp()).unwrap()
    }

    /// Every list of `mailboxes`, or the error that stopped the listing.
    async fn list_all(
        client: &CourierClient,
        mailboxes: &[Mailbox],
    ) -> Result<Vec<Vec<Entry>>, ClientError> {
        match client.list(mailboxes).await {
            (lists, None) => Ok(lists),
            (_, Some(e)) => Err(e),
        }
    }

    /// A refusal keeps a short prefix of the body, without control
    /// characters (a terminal escape, say).
    #[test]
    fn a_refusal_keeps_a_short_printable_prefix_of_the_body() {
        let response = Response {
            status: 500,
            body: [b"\x1b[2Jno".as_slice(), &[b'x'; 10_000]].concat(),
            date: None,
        };
        let Err(ClientError::Rejected { status, message }) = body(response) else {
            panic!("a 500 is a refusal");
        };
        assert_eq!(status, 500);
        assert_eq!(message.chars().count(), crate::rpc::SERVICE_TEXT_CHARS);
        assert!(message.starts_with("[2Jnox"));
    }

    #[test]
    fn a_courier_url_is_checked_when_the_client_is_made() {
        for bad in ["c.example", "https://C.example", "https://c.example:443"] {
            assert!(matches!(
                CourierClient::with_transport(bad, ReqwestTransport::shared(), "rscsv"),
                Err(ClientError::BadUrl(_))
            ));
        }
    }

    #[tokio::test]
    async fn courier_round_trip() {
        let (store, dir) = courier();
        let url = glass_node::testing::spawn_courier(store).await;
        let client = client(&url);
        let (owner, other) = (mailbox(1), mailbox(2));
        let handoff = handoff_to(&owner);
        let message = CourierMessage::Handoff {
            handoff: handoff.clone(),
        };

        let delivered = client.send(&owner.opening, None, &message).await.unwrap();
        // Each seal draws a fresh ephemeral key, so a repeat is another entry.
        let second = client.send(&owner.opening, None, &message).await.unwrap();
        assert_ne!(second.id, delivered.id);
        let lists = list_all(&client, &[owner, other]).await.unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].len(), 2);
        assert!(lists[1].is_empty());
        let listed = lists[0].iter().find(|e| e.id == delivered.id).unwrap();

        let envelope = client.fetch(&owner, &delivered.id).await.unwrap().unwrap();
        assert_eq!(envelope.len() as u64, listed.size);
        let open = |key: &PrivateKey, opening: &MailboxOpening| {
            open_message(Chain::Local.hrp(), opening, key, None, &envelope)
        };
        assert_eq!(open(&owner.key, &owner.opening), Some(message));
        // Another address's mailbox key reads nothing, nor does the right key under
        // another network's prefix.
        assert_eq!(open(&other.key, &owner.opening), None);
        assert_eq!(open(&other.key, &other.opening), None);
        assert_eq!(
            open_message("tscsv", &owner.opening, &owner.key, None, &envelope),
            None
        );
        assert_eq!(client.fetch(&owner, &[0; 32]).await.unwrap(), None);

        // Another key cannot read the owner's mailbox, nor delete from it.
        let forger = Mailbox {
            opening: owner.opening,
            key: other.key,
        };
        for refused in [
            list_all(&client, &[forger]).await.map(|_| ()),
            client.fetch(&forger, &delivered.id).await.map(|_| ()),
            client.delete(&forger, &delivered.id).await,
        ] {
            assert!(matches!(
                refused,
                Err(ClientError::Rejected { status: 401, .. })
            ));
        }
        assert_eq!(list_all(&client, &[owner]).await.unwrap()[0].len(), 2);

        client.delete(&owner, &delivered.id).await.unwrap();
        client.delete(&owner, &delivered.id).await.unwrap();
        assert_eq!(client.fetch(&owner, &delivered.id).await.unwrap(), None);
        assert_eq!(list_all(&client, &[owner]).await.unwrap()[0].len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A batch of full mailboxes still fits the response cap: filling a
    /// wallet's mailboxes does not stop it listing them.
    #[tokio::test]
    async fn a_batch_of_full_mailboxes_is_listed() {
        let (store, dir) = courier();
        let mailboxes: Vec<_> = (0..LISTS_PER_REQUEST as u8).map(mailbox).collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for mailbox in &mailboxes {
            for n in 0..CourierLimits::default().mailbox_cap as u32 {
                store
                    .post(&mailbox.mailbox(), &n.to_be_bytes(), now)
                    .unwrap();
            }
        }
        let url = glass_node::testing::spawn_courier(store).await;
        let lists = list_all(&client(&url), &mailboxes).await.unwrap();
        assert!(lists.iter().all(|list| list.len() == 64));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// More mailboxes than one request lists are listed in several, in order.
    #[tokio::test]
    async fn a_long_listing_is_split_and_kept_in_order() {
        let (store, dir) = courier();
        let url = glass_node::testing::spawn_courier(store).await;
        let client = client(&url);
        let mailboxes: Vec<_> = (0..=255).map(mailbox).collect();
        let count = LISTS_PER_REQUEST + 3;
        let mailboxes: Vec<_> = mailboxes.iter().cycle().take(count).copied().collect();
        // Only the last mailbox holds anything.
        let last = mailboxes[count - 1];
        client
            .send(
                &last.opening,
                None,
                &CourierMessage::Handoff {
                    handoff: handoff_to(&last),
                },
            )
            .await
            .unwrap();
        let lists = list_all(&client, &mailboxes).await.unwrap();
        assert_eq!(lists.len(), count);
        let holding: Vec<_> = (0..count).filter(|&i| !lists[i].is_empty()).collect();
        // The cycle repeats a mailbox, so it is listed wherever it appears.
        assert!(holding.contains(&(count - 1)));
        assert!(
            holding
                .iter()
                .all(|&i| mailboxes[i].mailbox() == last.mailbox())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A courier that answers `429` to the first batch listing naming the
    /// mailbox opening `refused`, and passes every other request on.
    struct RefusesListing {
        inner: SharedTransport,
        refused: Vec<u8>,
        /// Whether it has refused, and the listings asked for since.
        refusal: std::sync::Mutex<Option<usize>>,
    }

    impl crate::transport::Transport for RefusesListing {
        fn request<'a>(
            &'a self,
            method: &'static str,
            url: &'a str,
            authorization: Option<String>,
            body: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            if method == "POST" && url.ends_with("/list") {
                let mut refusal = self.refusal.lock().unwrap();
                match refusal.as_mut() {
                    Some(since) => *since += 1,
                    None if body.windows(self.refused.len()).any(|w| w == self.refused) => {
                        *refusal = Some(0);
                        return Box::pin(async {
                            Ok(Response {
                                status: 429,
                                body: b"too many mailboxes listed".to_vec(),
                                date: None,
                            })
                        });
                    }
                    None => {}
                }
            }
            self.inner
                .request(method, url, authorization, body, max_body)
        }

        fn get<'a>(
            &'a self,
            url: &'a str,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.get(url, max_body)
        }

        fn post<'a>(
            &'a self,
            url: &'a str,
            content_type: &'static str,
            body: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.post(url, content_type, body, max_body)
        }

        fn put<'a>(
            &'a self,
            url: &'a str,
            content_type: &'static str,
            body: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.put(url, content_type, body, max_body)
        }
    }

    /// A batch refused for a rate limit ends the listing, but the lists of
    /// the batches before it come back with the refusal; the mailboxes from
    /// the refused batch on are listed by asking again.
    #[tokio::test]
    async fn a_refused_batch_keeps_the_lists_before_it() {
        let (store, dir) = courier();
        let url = glass_node::testing::spawn_courier(store).await;
        let count = 3 * LISTS_PER_REQUEST + 5;
        let mailboxes: Vec<_> = (0..count as u8).map(mailbox).collect();
        // One entry in the first batch, one in the second, one in the
        // refused third.
        let holding = [1, LISTS_PER_REQUEST + 1, 2 * LISTS_PER_REQUEST + 1];
        for &i in &holding {
            client(&url)
                .send(
                    &mailboxes[i].opening,
                    None,
                    &CourierMessage::Handoff {
                        handoff: handoff_to(&mailboxes[i]),
                    },
                )
                .await
                .unwrap();
        }
        let transport = Arc::new(RefusesListing {
            inner: ReqwestTransport::shared(),
            refused: mailboxes[2 * LISTS_PER_REQUEST].opening.to_bytes().to_vec(),
            refusal: Default::default(),
        });
        let refusing =
            CourierClient::with_transport(&url, transport.clone(), Chain::Local.hrp()).unwrap();
        let (lists, error) = refusing.list(&mailboxes).await;
        assert!(error.is_some_and(|e| e.is_rate_limited()));
        assert_eq!(lists.len(), 2 * LISTS_PER_REQUEST);
        let held: Vec<_> = (0..lists.len()).filter(|&i| !lists[i].is_empty()).collect();
        assert_eq!(held, holding[..2]);
        // The refusal stopped the listing: nothing was asked after it.
        assert_eq!(*transport.refusal.lock().unwrap(), Some(0));

        let rest = list_all(&refusing, &mailboxes[lists.len()..])
            .await
            .unwrap();
        assert_eq!(rest.len(), count - 2 * LISTS_PER_REQUEST);
        let held: Vec<_> = (0..rest.len()).filter(|&i| !rest[i].is_empty()).collect();
        assert_eq!(held, [1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A wallet whose clock is hours off signs with the courier's time after
    /// its first refusal, and keeps it.
    #[tokio::test]
    async fn a_skewed_clock_is_corrected_from_the_couriers_date() {
        let (store, dir) = courier();
        let url = glass_node::testing::spawn_courier(store).await;
        let real = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let skew = Arc::new(AtomicI64::new(0));
        let behind = Arc::new(AtomicU64::new(real - 3 * 3600));
        let clock: SharedClock = {
            let behind = behind.clone();
            Arc::new(move || behind.load(Ordering::SeqCst))
        };
        let client = client(&url).with_clock(Some(clock), skew.clone());
        let owner = mailbox(1);
        assert!(list_all(&client, &[owner]).await.unwrap()[0].is_empty());
        let learned = skew.load(Ordering::SeqCst);
        assert!(
            (3 * 3600 - 2..=3 * 3600 + 2).contains(&learned),
            "learned {learned}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
