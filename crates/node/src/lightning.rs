//! LND REST payment transport, used by the Lightning payout service
//! (`shielded_csv lightning`). Payment history is part of recovery state: operators must
//! retain it and use a dedicated node for the service's payments.

use std::path::PathBuf;
use std::time::Duration;

use bitcoin::Network;
use bitcoin::hashes::{Hash, sha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::da::network::BitcoinNetwork;

const MAX_RESPONSE: usize = 256 * 1024;

/// The payments [`Lnd::payments_after`] asks LND for in a page, without
/// route data, and with it (from an LND that cannot leave it out).
const LISTED_PAGE: usize = 100;
const LISTED_PAGE_WITH_HOPS: usize = 10;

/// The LND release that first carries a payment's first-hop custom records
/// (`first_hop_custom_records`, 0.18.4), which tag what a payout is for.
pub const PAYMENT_RECORDS_SINCE: (u64, u64, u64) = (0, 18, 4);

/// Why a page of LND's payment listing was not read.
enum PageError {
    /// LND refused the request as asked (an older LND, a parameter it
    /// does not know).
    Refused,
    Other(anyhow::Error),
}

/// One of LND's payments, as its listing gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its place in LND's payment index.
    pub index: u64,
    pub hash: [u8; 32],
    /// The BOLT11 invoice it paid ("" for one paid without, a keysend).
    pub invoice: String,
    /// `SUCCEEDED`, `IN_FLIGHT`, `FAILED`, `INITIATED`, or whatever LND
    /// names.
    pub status: String,
    /// The value of the first-hop custom record asked for, as LND gives it
    /// (standard base64), if the payment carries one.
    pub record: Option<String>,
}

/// A run of LND's payments after an index: `next` is where to go on from,
/// and `done` says the listing reached its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub payments: Vec<Listed>,
    pub next: u64,
    pub done: bool,
}

/// Configuration for the optional, funded Lightning payout transport.
#[derive(Debug, Clone)]
pub struct LndConfig {
    pub endpoint: String,
    pub macaroon_file: PathBuf,
    pub tls_cert: Option<PathBuf>,
    pub fee_limit_sats: u64,
}

/// The node's network and routing fee limit. Routing fees are paid from the
/// node's own balance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningCapability {
    pub network: Network,
    pub fee_limit_sats: u64,
}

/// LND credentials deliberately have no Debug implementation.
#[derive(Clone)]
pub struct Lnd {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    macaroon: reqwest::header::HeaderValue,
    node_id: String,
    /// The release LND reports (`getinfo`'s `version`).
    version: String,
    capability: LightningCapability,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payment {
    Missing,
    InFlight,
    Failed(String),
    Succeeded { preimage: String, fee_msat: u64 },
}

impl Lnd {
    #[cfg(test)]
    pub(crate) fn test_at(endpoint: &str, network: Network) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            endpoint: reqwest::Url::parse(&format!("{}/", endpoint.trim_end_matches('/'))).unwrap(),
            macaroon: reqwest::header::HeaderValue::from_static("test"),
            node_id: "02test-node".into(),
            version: "0.21.0-beta".into(),
            capability: LightningCapability {
                network,
                fee_limit_sats: 10,
            },
        }
    }
    /// Connect to LND on `network`, and check it is synced. With `chain`,
    /// LND's tip block is also checked against that backend's block at the
    /// same height, which tells Mutinynet from other custom signets: the
    /// caller passes it when LND is on the chain the Shielded CSV DA layer uses.
    pub async fn connect(
        config: &LndConfig,
        network: Network,
        chain: Option<&BitcoinNetwork>,
    ) -> anyhow::Result<Self> {
        if let Some(chain) = chain {
            anyhow::ensure!(
                chain.network() == network,
                "the block check needs a backend on LND's network"
            );
        }
        let mut endpoint = reqwest::Url::parse(&config.endpoint)?;
        anyhow::ensure!(
            endpoint.username().is_empty() && endpoint.password().is_none(),
            "LND endpoint must not contain credentials"
        );
        let loopback = matches!(
            endpoint.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        );
        anyhow::ensure!(
            endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback),
            "LND endpoint requires HTTPS, except on loopback"
        );
        anyhow::ensure!(
            endpoint.query().is_none() && endpoint.fragment().is_none(),
            "LND endpoint must not contain a query or fragment"
        );
        endpoint.set_path(&format!("{}/", endpoint.path().trim_end_matches('/')));
        anyhow::ensure!(
            config.fee_limit_sats <= i64::MAX as u64 / 1000,
            "LND fee limit is too large"
        );
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(40))
            // This custom credential header is not among reqwest's
            // cross-origin redirect headers automatically stripped.
            .redirect(reqwest::redirect::Policy::none());
        if let Some(path) = &config.tls_cert {
            builder = builder
                .add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(path)?)?);
        }
        let mut macaroon = reqwest::header::HeaderValue::from_str(&hex::encode(std::fs::read(
            &config.macaroon_file,
        )?))?;
        macaroon.set_sensitive(true);
        let mut lnd = Self {
            client: builder.build()?,
            endpoint,
            macaroon,
            node_id: String::new(),
            version: String::new(),
            capability: LightningCapability {
                network,
                fee_limit_sats: config.fee_limit_sats,
            },
        };
        let response = lnd.get("v1/getinfo").send().await?;
        anyhow::ensure!(response.status().is_success(), "LND getinfo failed");
        let body = bounded_body(response).await?;
        let info: Value = serde_json::from_slice(&body)?;
        let info_network = info.pointer("/chains/0/network").and_then(Value::as_str);
        // LND calls Bitcoin itself `mainnet`, and the test chains by the
        // names `bitcoin` gives them.
        let expected = match network {
            Network::Bitcoin => "mainnet".to_owned(),
            other => other.to_string(),
        };
        anyhow::ensure!(
            info_network == Some(expected.as_str()),
            "LND is on another Bitcoin network"
        );
        anyhow::ensure!(
            info.get("synced_to_chain").and_then(Value::as_bool) == Some(true),
            "LND must be synced to its chain"
        );
        let height = info
            .get("block_height")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| anyhow::anyhow!("LND returned no block height"))?;
        let block_hash = info
            .get("block_hash")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("LND returned no block hash"))?;
        if let Some(chain) = chain {
            anyhow::ensure!(
                chain.block_hash(height).await?.to_string() == block_hash,
                "LND and the Shielded CSV DA backend are on different chains"
            );
        }
        let node_id = info
            .get("identity_pubkey")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("LND returned no identity"))?;
        anyhow::ensure!(
            hex::decode(node_id).is_ok_and(|bytes| bytes.len() == 33),
            "LND returned an invalid identity"
        );
        lnd.node_id = node_id.into();
        lnd.version = info
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(lnd)
    }

    pub fn capability(&self) -> &LightningCapability {
        &self.capability
    }
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Whether this LND carries first-hop custom records with a payment
    /// ([`PAYMENT_RECORDS_SINCE`]): its release, as it reports it.
    pub fn carries_payment_records(&self) -> bool {
        release(&self.version).is_some_and(|release| release >= PAYMENT_RECORDS_SINCE)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(self.endpoint.join(path).expect("fixed LND path"))
            .header("Grpc-Metadata-macaroon", self.macaroon.clone())
    }

    /// Return the first update; an in-flight update is enough to prevent a
    /// retry. The URI bytes field is padded URL-safe base64: every
    /// grpc-gateway release decodes that, and older ones refuse it unpadded.
    ///
    /// A failed payment of `hash` for another amount than `amount` is
    /// another payment's (an invoice naming no amount, tried at another
    /// before), not this one's: [`Payment::Missing`], as LND knows no payment
    /// of this one. LND keeps one payment per hash, and a new send of a hash
    /// whose payment failed replaces that record, so the failed one is what
    /// it answers only until this payment reaches it, if ever. A payment of
    /// another amount that succeeded or is under way is an error, as are
    /// every other mismatch and check ([`Self::parse_payment`]).
    pub async fn lookup(
        &self,
        hash: &[u8; 32],
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment> {
        let response = self
            .get(&format!(
                "v2/router/track/{}?no_inflight_updates=false",
                base64url(hash)
            ))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            unknown_payment(response).await?;
            return Ok(Payment::Missing);
        }
        anyhow::ensure!(response.status().is_success(), "LND payment lookup failed");
        let update = first_update(response).await?;
        if is_not_initiated(&update) {
            return Ok(Payment::Missing);
        }
        let payment = update.get("result").unwrap_or(&update);
        if payment.get("status").and_then(Value::as_str) == Some("FAILED")
            && same_hash(payment, hash)
            && number(payment, "value_msat")
                .is_some_and(|value_msat| amount.checked_mul(1000) != Some(value_msat))
        {
            return Ok(Payment::Missing);
        }
        self.parse_payment(&update, hash, amount, fee_limit_sats)
    }

    /// Whether LND holds a payment of `hash` that is paid or under way,
    /// whatever its amount: what decides if an invoice is free for a new
    /// payment. Unlike [`Self::lookup`] it checks no amount or fee, since
    /// an earlier attempt at the invoice may have been for another amount.
    pub async fn holds(&self, hash: &[u8; 32]) -> anyhow::Result<bool> {
        let response = self
            .get(&format!(
                "v2/router/track/{}?no_inflight_updates=false",
                base64url(hash)
            ))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            unknown_payment(response).await?;
            return Ok(false);
        }
        anyhow::ensure!(response.status().is_success(), "LND payment lookup failed");
        let update = first_update(response).await?;
        if is_not_initiated(&update) {
            return Ok(false);
        }
        let payment = update.get("result").unwrap_or(&update);
        match payment.get("status").and_then(Value::as_str) {
            Some("IN_FLIGHT" | "INITIATED" | "SUCCEEDED") => Ok(true),
            Some("FAILED") => Ok(false),
            _ => anyhow::bail!("LND returned an unknown payment status"),
        }
    }

    /// The value of first-hop custom record `record` that LND's payment of
    /// `hash` carries, if LND holds one paid or under way: `None` if it holds
    /// none, or one without the record. Tells a payment of this sender's
    /// (its tag) from one made otherwise.
    pub async fn record_of(&self, hash: &[u8; 32], record: u64) -> anyhow::Result<Option<String>> {
        let response = self
            .get(&format!(
                "v2/router/track/{}?no_inflight_updates=false",
                base64url(hash)
            ))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            unknown_payment(response).await?;
            return Ok(None);
        }
        anyhow::ensure!(response.status().is_success(), "LND payment lookup failed");
        let update = first_update(response).await?;
        if is_not_initiated(&update) {
            return Ok(None);
        }
        let payment = update.get("result").unwrap_or(&update);
        match payment.get("status").and_then(Value::as_str) {
            Some("IN_FLIGHT" | "INITIATED" | "SUCCEEDED") => Ok(payment
                .get("first_hop_custom_records")
                .and_then(|records| records.get(record.to_string()))
                .and_then(Value::as_str)
                .map(str::to_owned)),
            Some("FAILED") => Ok(None),
            _ => anyhow::bail!("LND returned an unknown payment status"),
        }
    }

    /// The index of LND's latest payment (0 with none): where a listing of
    /// the payments made from now on starts.
    pub async fn last_payment_index(&self) -> anyhow::Result<u64> {
        // Without the payment's route data where LND can leave it out, as
        // the listing asks: one payment's attempts can outgrow the limit.
        for omit_hops in [true, false] {
            let response = self
                .get(&format!(
                    "v1/payments?include_incomplete=true&reversed=true&max_payments=1{}",
                    if omit_hops { "&omit_hops=true" } else { "" }
                ))
                .send()
                .await?;
            if omit_hops && response.status() == reqwest::StatusCode::BAD_REQUEST {
                continue;
            }
            anyhow::ensure!(response.status().is_success(), "LND payment listing failed");
            let body = listing_body(response).await?;
            return Ok(number(&body, "last_index_offset").unwrap_or(0));
        }
        anyhow::bail!("LND refused the payment listing")
    }

    /// LND's payments after `index`, in order, up to `pages` pages: each
    /// with its hash, status and the value of its first-hop custom record
    /// `record` (LND 0.18.4). Without route data where LND can leave it out
    /// (`omit_hops`, LND 0.21; an LND that refuses it is asked in smaller
    /// pages with it), and each page read within [`MAX_RESPONSE`]. A page
    /// that is not a listing (an error envelope, `payments` of the wrong
    /// type) is an error, never an empty history.
    pub async fn payments_after(
        &self,
        index: u64,
        pages: usize,
        record: u64,
    ) -> anyhow::Result<Listing> {
        match self.listed(index, pages, record, true).await {
            Err(PageError::Refused) => match self.listed(index, pages, record, false).await {
                Err(PageError::Refused) => anyhow::bail!("LND refused the payment listing"),
                Err(PageError::Other(e)) => Err(e),
                Ok(listing) => Ok(listing),
            },
            Err(PageError::Other(e)) => Err(e),
            Ok(listing) => Ok(listing),
        }
    }

    async fn listed(
        &self,
        index: u64,
        pages: usize,
        record: u64,
        omit_hops: bool,
    ) -> Result<Listing, PageError> {
        let mut page = if omit_hops {
            LISTED_PAGE
        } else {
            LISTED_PAGE_WITH_HOPS
        };
        let mut listing = Listing {
            payments: Vec::new(),
            next: index,
            done: false,
        };
        let mut read = 0;
        while read < pages {
            let response = self
                .get(&format!(
                    "v1/payments?include_incomplete=true&index_offset={}&max_payments={page}{}",
                    listing.next,
                    if omit_hops { "&omit_hops=true" } else { "" }
                ))
                .send()
                .await
                .map_err(|e| PageError::Other(e.into()))?;
            if response.status() == reqwest::StatusCode::BAD_REQUEST {
                return Err(PageError::Refused);
            }
            if !response.status().is_success() {
                return Err(PageError::Other(anyhow::anyhow!(
                    "LND payment listing failed"
                )));
            }
            let body = match listing_body(response).await {
                Ok(body) => body,
                // A page past the response limit (payments with many
                // attempts) is asked again from the same place, smaller,
                // down to a payment at a time.
                Err(e) if e.downcast_ref::<TooLarge>().is_some() && page > 1 => {
                    page /= 2;
                    continue;
                }
                Err(e) => return Err(PageError::Other(e)),
            };
            read += 1;
            // An empty list is left out of grpc-gateway's JSON; anything
            // else where it belongs is not a listing.
            let payments = match body.get("payments") {
                None => &[][..],
                Some(Value::Array(payments)) => payments.as_slice(),
                Some(_) => {
                    return Err(PageError::Other(anyhow::anyhow!(
                        "LND answered the payment listing with no list"
                    )));
                }
            };
            for payment in payments {
                listing
                    .payments
                    .push(listed(payment, record).map_err(PageError::Other)?);
            }
            if payments.len() < page {
                listing.done = true;
                if let Some(last) = listing.payments.last() {
                    listing.next = last.index.max(listing.next);
                }
                return Ok(listing);
            }
            let next = number(&body, "last_index_offset").unwrap_or(0);
            if next <= listing.next {
                return Err(PageError::Other(anyhow::anyhow!(
                    "LND's payment listing does not move on"
                )));
            }
            listing.next = next;
        }
        Ok(listing)
    }

    /// Read-only graph estimate of the routing fee, in millisatoshis, for
    /// `amount` sats to arrive at the node `dest`: LND's pathfinding over its
    /// channel graph, which knows public channels and this node's own, but
    /// no private channel elsewhere. No payment or probe is sent.
    pub async fn estimate_fee_msat(&self, dest: &[u8; 33], amount: u64) -> anyhow::Result<u64> {
        let body = serde_json::json!({"dest": base64_std(dest), "amt_sat": amount.to_string()});
        let response = self
            .client
            .post(self.endpoint.join("v2/router/route/estimatefee")?)
            .header("Grpc-Metadata-macaroon", self.macaroon.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body)?)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "No Lightning route estimate available"
        );
        let answer: Value = serde_json::from_slice(&bounded_body(response).await?)?;
        anyhow::ensure!(
            answer
                .get("failure_reason")
                .and_then(Value::as_str)
                .is_none_or(|r| r == "FAILURE_REASON_NONE"),
            "No Lightning route available"
        );
        number(&answer, "routing_fee_msat")
            .ok_or_else(|| anyhow::anyhow!("Missing Lightning routing fee estimate"))
    }

    /// A lost response is unknown, never a definitive payment failure.
    /// The Lightning payout service records intent before this method and looks up by hash
    /// on the next pass, including after restart.
    pub async fn send(
        &self,
        invoice: &str,
        hash: &[u8; 32],
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment> {
        self.send_tagged(invoice, hash, amount, fee_limit_sats, None)
            .await
    }

    /// [`Self::send`], carrying `record`, a first-hop custom record (an odd
    /// type of 65536 or more, which a peer that does not know it ignores):
    /// LND keeps it with the payment, and lists it
    /// ([`Self::payments_after`]), which is how a payment is told apart
    /// after its sender lost its own record of it. It goes to the first hop
    /// only, which is the payee itself on a direct channel.
    pub async fn send_tagged(
        &self,
        invoice: &str,
        hash: &[u8; 32],
        amount: u64,
        fee_limit_sats: u64,
        record: Option<(u64, &[u8])>,
    ) -> anyhow::Result<Payment> {
        let mut request = serde_json::json!({"payment_request":invoice,"fee_limit_sat":fee_limit_sats.to_string(),"timeout_seconds":30,"no_inflight_updates":true});
        if let Some((key, value)) = record {
            anyhow::ensure!(
                key >= 65_536 && key % 2 == 1,
                "a first-hop custom record is an odd type of 65536 or more"
            );
            request["first_hop_custom_records"] =
                serde_json::json!({ key.to_string(): base64_std(value) });
        }
        // LND refuses an amount alongside an invoice that names its own; the
        // caller checked it names exactly `amount`.
        let named = shielded_csv_core::lightning::parse_lightning_invoice(invoice, None, 0)
            .map_err(|e| anyhow::anyhow!("stored Lightning invoice is invalid: {e}"))?
            .amount_msat;
        match named {
            None => request["amt"] = amount.to_string().into(),
            Some(msat) => anyhow::ensure!(
                amount.checked_mul(1000) == Some(msat),
                "the Lightning invoice names a different amount"
            ),
        }
        let response = self
            .client
            .post(self.endpoint.join("v2/router/send")?)
            .header("Grpc-Metadata-macaroon", self.macaroon.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&request)?)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "LND payment submission failed; lookup required"
        );
        self.parse_payment(&first_update(response).await?, hash, amount, fee_limit_sats)
    }

    fn parse_payment(
        &self,
        update: &Value,
        hash: &[u8; 32],
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment> {
        let payment = update.get("result").unwrap_or(update);
        anyhow::ensure!(
            same_hash(payment, hash),
            "LND returned a different payment hash"
        );
        let value_msat = number(payment, "value_msat")
            .ok_or_else(|| anyhow::anyhow!("LND returned no payment amount"))?;
        anyhow::ensure!(
            amount.checked_mul(1000) == Some(value_msat),
            "LND returned a different payment amount"
        );
        match payment.get("status").and_then(Value::as_str) {
            Some("IN_FLIGHT" | "INITIATED") => Ok(Payment::InFlight),
            Some("FAILED") => Ok(Payment::Failed(
                payment
                    .get("failure_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("payment failed")
                    .to_string(),
            )),
            Some("SUCCEEDED") => {
                let preimage = payment
                    .get("payment_preimage")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("LND returned no payment preimage"))?;
                let bytes = hex::decode(preimage)?;
                anyhow::ensure!(
                    bytes.len() == 32 && sha256::Hash::hash(&bytes).to_byte_array() == *hash,
                    "LND returned an invalid payment preimage"
                );
                let fee_msat = number(payment, "fee_msat")
                    .ok_or_else(|| anyhow::anyhow!("LND returned no routing fee"))?;
                anyhow::ensure!(
                    fee_limit_sats
                        .checked_mul(1000)
                        .is_some_and(|limit| fee_msat <= limit),
                    "LND exceeded the routing fee limit"
                );
                Ok(Payment::Succeeded {
                    preimage: preimage.to_ascii_lowercase(),
                    fee_msat,
                })
            }
            _ => anyhow::bail!("LND returned an unknown payment status"),
        }
    }
}

/// Whether LND's payment record `payment` is of `hash`.
fn same_hash(payment: &Value, hash: &[u8; 32]) -> bool {
    payment
        .get("payment_hash")
        .and_then(Value::as_str)
        .and_then(|s| hex::decode(s).ok())
        .as_deref()
        == Some(hash.as_slice())
}

fn number(value: &Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(|n| n.as_u64().or_else(|| n.as_str()?.parse().ok()))
}

/// A response from LND past [`MAX_RESPONSE`].
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LND response exceeds limit")
    }
}

impl std::error::Error for TooLarge {}

async fn bounded_body(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return Err(TooLarge.into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The most read of one response that holds payment records, their route
/// histories included. A route history (`htlcs`, every attempt and its
/// hops) is read past but not kept, so it does not count toward
/// [`MAX_RESPONSE`]; this bounds the bytes read for it, so a response that
/// never ends still does. Past it a response is [`TooLarge`], as past
/// [`MAX_RESPONSE`]: a listing page is then asked again smaller, so the
/// limit is in the end one payment's.
///
/// Smaller under test, so that the tests of the limit itself read a few
/// megabytes, not tens: the rule is the same at either size.
const MAX_READ: usize = if cfg!(test) { 4 } else { 32 } * 1024 * 1024;

/// The first update of an LND payment stream (`v2/router/track`,
/// `v2/router/send`), read within [`MAX_RESPONSE`] without the payment's
/// route history ([`RecordReader`]): a payment with many attempts carries
/// more of it than the limit, and nothing read from an update lives in it
/// (the payment's preimage, fee and failure reason are its own fields).
async fn first_update(mut response: reqwest::Response) -> anyhow::Result<Value> {
    let mut reader = RecordReader::new(Shape::Update);
    while !reader.done {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        reader.feed(&chunk)?;
    }
    reader.value()
}

/// A page of LND's payment listing, read within [`MAX_RESPONSE`] without
/// its payments' route histories ([`RecordReader`]), which an LND that
/// cannot leave them out (`omit_hops`) lists: one payment's can outgrow the
/// limit. Refused if it is an error envelope (`{ "error": … }`, as
/// grpc-gateway answers a failed call even with 200), which says nothing of
/// the payments.
async fn listing_body(mut response: reqwest::Response) -> anyhow::Result<Value> {
    let mut reader = RecordReader::new(Shape::Listing);
    while let Some(chunk) = response.chunk().await? {
        reader.feed(&chunk)?;
    }
    let body = reader.value()?;
    anyhow::ensure!(
        body.is_object() && body.get("error").is_none() && body.get("code").is_none(),
        "LND answered the payment listing with an error"
    );
    Ok(body)
}

/// Which objects of a response are payment records.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A payment stream's update: the update itself, or the object under
    /// its `result` (as grpc-gateway wraps a stream's items). Its first
    /// value is read.
    Update,
    /// A page of LND's payment listing: each element of its `payments`. The
    /// whole body is read, as one value.
    Listing,
}

/// A container of JSON the [`RecordReader`] is in: an object or an array,
/// whether it is a payment record, and whether it is a listing's
/// `payments`.
struct Frame {
    object: bool,
    payment: bool,
    payments: bool,
}

/// A key read in a payment record or at top level, as far as it matters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Other,
    Htlcs,
    Result,
    Payments,
}

/// Where the [`RecordReader`] is in a route history it reads past.
#[derive(Clone, Copy)]
enum Skip {
    /// Before the value, after its `:`.
    Start,
    /// In the array, before its first element or its `]`.
    Open,
    /// After an element, before `,` or `]`.
    Next,
    /// After a `,`, before an element.
    Element,
    /// In a value held to be checked: an element of the array, or the
    /// whole history if it is not an array. `depth` counts the containers
    /// open within it; a scalar is a number or literal.
    Value {
        depth: usize,
        scalar: bool,
        whole: bool,
    },
}

/// Reads a JSON response that holds payment records, fed in chunks as they
/// arrive, and keeps it in `out` with each record's `htlcs` value replaced
/// by `[]`. It follows the JSON's structure (strings and their escapes,
/// nesting) a byte at a time, so a chunk may end anywhere, and `htlcs` is
/// matched only as a key of a record itself ([`Shape`]). A skipped history
/// is still checked as JSON: an array's punctuation here, and each of its
/// elements (one attempt) by `serde_json` as it ends, held alone, so what
/// is accepted is what parsing the whole response would accept; a history
/// that is not an array is held and checked whole. `[]` is kept only once
/// the history is checked to its end. What it keeps, and any value it
/// holds, is limited to [`MAX_RESPONSE`], and what it reads to
/// [`MAX_READ`] ([`TooLarge`] past either, never cut short).
struct RecordReader {
    shape: Shape,
    out: Vec<u8>,
    /// A value of a route history being checked.
    held: Vec<u8>,
    read: usize,
    frames: Vec<Frame>,
    in_string: bool,
    escaped: bool,
    /// The next string in the current object is a key.
    expect_key: bool,
    /// Where in `out` a key that matters began.
    key_start: Option<usize>,
    key: Option<Key>,
    skip: Option<Skip>,
    done: bool,
}

/// JSON's whitespace.
fn json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// A byte of a JSON number or literal (`true`, `false`, `null`).
fn scalar_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

fn malformed() -> anyhow::Error {
    anyhow::anyhow!("LND returned a malformed payment record")
}

impl RecordReader {
    fn new(shape: Shape) -> Self {
        Self {
            shape,
            out: Vec::new(),
            held: Vec::new(),
            read: 0,
            frames: Vec::new(),
            in_string: false,
            escaped: false,
            expect_key: false,
            key_start: None,
            key: None,
            skip: None,
            done: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
        for &byte in chunk {
            if self.done {
                match self.shape {
                    // A stream's later updates are not read.
                    Shape::Update => break,
                    // A listing is one value: only whitespace may follow.
                    Shape::Listing => anyhow::ensure!(
                        json_space(byte),
                        "LND's payment listing has more after its value"
                    ),
                }
            }
            self.read += 1;
            // A size error like the other: a listing page past it is asked
            // again smaller, and only a single payment past it is refused.
            if self.read > MAX_READ {
                return Err(TooLarge.into());
            }
            if self.done {
                continue;
            }
            if !self.skipped(byte)? {
                self.keep(byte);
            }
            if self.out.len() > MAX_RESPONSE || self.held.len() > MAX_RESPONSE {
                return Err(TooLarge.into());
            }
        }
        Ok(())
    }

    /// What was kept, parsed: an error if the response ended before its
    /// value, or the value is not JSON.
    fn value(self) -> anyhow::Result<Value> {
        Ok(serde_json::from_slice(&self.out)?)
    }

    /// Read `byte` past, if it is part of a route history being skipped.
    fn skipped(&mut self, byte: u8) -> anyhow::Result<bool> {
        loop {
            let Some(skip) = self.skip else {
                return Ok(false);
            };
            match skip {
                _ if json_space(byte) && !matches!(skip, Skip::Value { .. }) => {}
                Skip::Start if byte == b'[' => self.skip = Some(Skip::Open),
                Skip::Start => self.begin(byte, true)?,
                Skip::Open if byte == b']' => self.skipped_history(),
                Skip::Open | Skip::Element => self.begin(byte, false)?,
                Skip::Next => match byte {
                    b',' => self.skip = Some(Skip::Element),
                    b']' => self.skipped_history(),
                    _ => return Err(malformed()),
                },
                Skip::Value {
                    scalar: true,
                    whole,
                    ..
                } => {
                    if !scalar_byte(byte) {
                        // The value ended before this byte, which is read
                        // again after it.
                        self.check(whole)?;
                        continue;
                    }
                    self.held.push(byte);
                }
                Skip::Value { depth, whole, .. } => {
                    self.held.push(byte);
                    let mut depth = depth;
                    if self.in_string {
                        if self.escaped {
                            self.escaped = false;
                        } else if byte == b'\\' {
                            self.escaped = true;
                        } else if byte == b'"' {
                            self.in_string = false;
                        }
                    } else {
                        match byte {
                            b'"' => self.in_string = true,
                            b'{' | b'[' => depth += 1,
                            b'}' | b']' => depth = depth.saturating_sub(1),
                            _ => {}
                        }
                    }
                    if depth == 0 && !self.in_string {
                        self.check(whole)?;
                    } else {
                        self.skip = Some(Skip::Value {
                            depth,
                            scalar: false,
                            whole,
                        });
                    }
                }
            }
            return Ok(true);
        }
    }

    /// Hold `byte`, the first of a value of a route history.
    fn begin(&mut self, byte: u8, whole: bool) -> anyhow::Result<()> {
        let (depth, scalar) = match byte {
            b'"' => {
                self.in_string = true;
                (0, false)
            }
            b'{' | b'[' => (1, false),
            _ if scalar_byte(byte) => (0, true),
            _ => return Err(malformed()),
        };
        self.held.clear();
        self.held.push(byte);
        self.skip = Some(Skip::Value {
            depth,
            scalar,
            whole,
        });
        Ok(())
    }

    /// Check the value held as JSON, then let it go. It is parsed within as
    /// many containers as hold it in the response, so nesting too deep for
    /// the whole response is too deep here.
    fn check(&mut self, whole: bool) -> anyhow::Result<()> {
        let around = self.frames.len() + usize::from(!whole);
        let mut value = Vec::with_capacity(self.held.len() + 2 * around);
        value.extend(std::iter::repeat_n(b'[', around));
        value.extend_from_slice(&self.held);
        value.extend(std::iter::repeat_n(b']', around));
        serde_json::from_slice::<Value>(&value).map_err(|_| malformed())?;
        self.held.clear();
        if whole {
            self.skipped_history();
        } else {
            self.skip = Some(Skip::Next);
        }
        Ok(())
    }

    /// A route history was read past, and checked to its end.
    fn skipped_history(&mut self) {
        self.out.extend_from_slice(b"[]");
        self.skip = None;
    }

    /// Keep `byte`, following the structure it is part of.
    fn keep(&mut self, byte: u8) {
        if self.in_string {
            self.out.push(byte);
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.in_string = false;
                if let Some(start) = self.key_start.take() {
                    self.key = Some(match &self.out[start..] {
                        b"\"htlcs\"" => Key::Htlcs,
                        b"\"result\"" => Key::Result,
                        b"\"payments\"" => Key::Payments,
                        _ => Key::Other,
                    });
                }
                if self.frames.is_empty() {
                    self.done = true;
                }
            }
            return;
        }
        match byte {
            _ if json_space(byte) && self.frames.is_empty() => {
                // Whitespace before the value is dropped; after a bare
                // number or literal, it ends the value.
                self.done = !self.out.is_empty();
                return;
            }
            b'{' | b'[' => {
                let object = byte == b'{';
                let top = self.frames.len() == 1;
                let payment = object
                    && match self.shape {
                        Shape::Update => {
                            self.frames.is_empty() || (top && self.key == Some(Key::Result))
                        }
                        Shape::Listing => self.frames.last().is_some_and(|frame| frame.payments),
                    };
                let payments = !object
                    && self.shape == Shape::Listing
                    && top
                    && self.key == Some(Key::Payments);
                self.frames.push(Frame {
                    object,
                    payment,
                    payments,
                });
                self.expect_key = object;
                self.key = None;
            }
            b'}' | b']' => {
                self.frames.pop();
                self.expect_key = false;
                self.key = None;
                self.done = self.frames.is_empty();
            }
            b':' => {
                self.expect_key = false;
                if self.key == Some(Key::Htlcs)
                    && self.frames.last().is_some_and(|frame| frame.payment)
                {
                    self.out.push(byte);
                    self.key = None;
                    self.skip = Some(Skip::Start);
                    return;
                }
            }
            b',' => {
                self.expect_key = self.frames.last().is_some_and(|frame| frame.object);
                self.key = None;
            }
            b'"' => {
                self.in_string = true;
                let matters =
                    self.frames.len() == 1 || self.frames.last().is_some_and(|frame| frame.payment);
                if self.expect_key && matters {
                    self.key_start = Some(self.out.len());
                }
            }
            _ => {}
        }
        self.out.push(byte);
    }
}

/// One payment of LND's listing, and its first-hop custom record `record`.
fn listed(payment: &Value, record: u64) -> anyhow::Result<Listed> {
    let hash = payment
        .get("payment_hash")
        .and_then(Value::as_str)
        .and_then(|hash| {
            let mut bytes = [0; 32];
            hex::decode_to_slice(hash, &mut bytes).ok().map(|()| bytes)
        })
        .ok_or_else(|| anyhow::anyhow!("LND listed a payment with no hash"))?;
    Ok(Listed {
        index: number(payment, "payment_index")
            .ok_or_else(|| anyhow::anyhow!("LND listed a payment with no index"))?,
        hash,
        invoice: payment
            .get("payment_request")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        status: payment
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        record: payment
            .get("first_hop_custom_records")
            .and_then(|records| records.get(record.to_string()))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The release in LND's `version` ("0.18.4-beta commit=…"), if it reads as
/// one.
fn release(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// Standard base64, padded: how LND's REST gateway reads and writes bytes.
pub fn base64_std(bytes: &[u8]) -> String {
    encode64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
    )
}

/// What LND's router says when it tracks a hash it holds no payment of:
/// gRPC's NOT_FOUND with this message (channeldb's
/// `ErrPaymentNotInitiated`).
const PAYMENT_NOT_INITIATED: &str = "payment isn't initiated";

/// Check that a 404 from LND's payment tracking says LND knows no payment of
/// the hash ([`is_not_initiated`]), its body read within [`MAX_RESPONSE`].
/// Any other 404, a proxy's or one for a route that does not exist (which
/// grpc-gateway answers with NOT_FOUND too, as "Not Found"), says nothing of
/// the payment, and is an error: taken for "never sent", it could have a
/// payment whose answer was lost sent again.
async fn unknown_payment(response: reqwest::Response) -> anyhow::Result<()> {
    let body = bounded_body(response).await?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    anyhow::ensure!(
        is_not_initiated(&body),
        "LND's payment tracking answered 404 without saying it knows no such payment"
    );
    Ok(())
}

/// Whether `body`, as grpc-gateway sends a status (`{ "code", "message" }`,
/// or within `"error"` on a stream), is LND's own word that it holds no
/// payment of the hash: NOT_FOUND (code 5) with [`PAYMENT_NOT_INITIATED`].
fn is_not_initiated(body: &Value) -> bool {
    [Some(body), body.get("error")]
        .into_iter()
        .flatten()
        .any(|status| {
            status.get("code").and_then(Value::as_i64) == Some(5)
                && status
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.contains(PAYMENT_NOT_INITIATED))
        })
}

fn base64url(bytes: &[u8]) -> String {
    encode64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
    )
}

fn encode64(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for shift in [18, 12, 6, 0].into_iter().take(chunk.len() + 1) {
            text.push(alphabet[((word >> shift) & 63) as usize] as char);
        }
    }
    while !text.len().is_multiple_of(4) {
        text.push('=');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn startup_checks_network_sync_and_actual_da_block() {
        let mode = Arc::new(AtomicUsize::new(0));
        let observed = mode.clone();
        let hash = "03".repeat(32);
        let expected_hash = hash.clone();
        let url = crate::testing::spawn_router(Router::new()
            .route("/v1/getinfo", get(move |headers: axum::http::HeaderMap| {
                let mode = observed.load(Ordering::SeqCst);
                let hash = hash.clone();
                async move {
                    assert_eq!(headers["grpc-metadata-macaroon"], hex::encode(b"test macaroon"));
                    Json(serde_json::json!({"chains":[{"chain":"bitcoin","network":if mode == 1 {"mainnet"} else {"signet"}}],"synced_to_chain":mode != 2,"block_height":5,"block_hash":if mode == 3 {"04".repeat(32)} else {hash},"identity_pubkey":format!("02{}", "11".repeat(32))}))
                }
            }))
            .route("/block-height/5", get(move || { let hash = expected_hash.clone(); async move { hash } }))
        ).await;
        let macaroon_file = std::env::temp_dir().join(format!(
            "shielded-csv-lnd-startup-{}.macaroon",
            std::process::id()
        ));
        std::fs::write(&macaroon_file, b"test macaroon").unwrap();
        let config = LndConfig {
            endpoint: url.clone(),
            macaroon_file: macaroon_file.clone(),
            tls_cert: None,
            fee_limit_sats: 10,
        };
        let chain = crate::da::network::test_esplora(&url);
        assert!(
            Lnd::connect(&config, Network::Signet, Some(&chain))
                .await
                .is_ok()
        );
        for invalid in [1, 2, 3] {
            mode.store(invalid, Ordering::SeqCst);
            assert!(
                Lnd::connect(&config, Network::Signet, Some(&chain))
                    .await
                    .is_err()
            );
        }
        // Without a backend, only the block check is skipped.
        mode.store(3, Ordering::SeqCst);
        assert!(Lnd::connect(&config, Network::Signet, None).await.is_ok());
        mode.store(1, Ordering::SeqCst);
        assert!(Lnd::connect(&config, Network::Signet, None).await.is_err());
        assert!(Lnd::connect(&config, Network::Bitcoin, None).await.is_ok());
        mode.store(0, Ordering::SeqCst);
        assert!(Lnd::connect(&config, Network::Bitcoin, None).await.is_err());
        std::fs::remove_file(macaroon_file).unwrap();
    }

    #[tokio::test]
    async fn credentials_are_never_forwarded_to_redirect_targets() {
        let reached = Arc::new(AtomicBool::new(false));
        let captured = reached.clone();
        let target = crate::testing::spawn_router(Router::new().route(
            "/stolen",
            get(move || {
                captured.store(true, Ordering::SeqCst);
                async { "unexpected redirect" }
            }),
        ))
        .await;
        let source = crate::testing::spawn_router(Router::new().route(
            "/v1/getinfo",
            get(move || {
                let location = format!("{target}/stolen");
                async move { (StatusCode::FOUND, [(reqwest::header::LOCATION, location)]) }
            }),
        ))
        .await;
        let macaroon_file = std::env::temp_dir().join(format!(
            "shielded-csv-lnd-redirect-{}.macaroon",
            std::process::id()
        ));
        std::fs::write(&macaroon_file, b"test macaroon").unwrap();
        let config = LndConfig {
            endpoint: source.clone(),
            macaroon_file: macaroon_file.clone(),
            tls_cert: None,
            fee_limit_sats: 10,
        };
        let chain = crate::da::network::test_esplora(&source);
        assert!(
            Lnd::connect(&config, Network::Signet, Some(&chain))
                .await
                .is_err()
        );
        assert!(!reached.load(Ordering::SeqCst));
        std::fs::remove_file(macaroon_file).unwrap();
    }

    #[tokio::test]
    async fn route_estimates_ask_for_the_destination_in_millisatoshis() {
        let url = crate::testing::spawn_router(Router::new().route(
            "/v2/router/route/estimatefee",
            axum::routing::post(|Json(body): Json<Value>| async move {
                assert_eq!(body["dest"], base64_std(&[2; 33]));
                if body["amt_sat"] == "21" {
                    Json(serde_json::json!({"routing_fee_msat":"2001","failure_reason":"FAILURE_REASON_NONE"}))
                } else {
                    Json(serde_json::json!({"routing_fee_msat":"0","failure_reason":"FAILURE_REASON_NO_ROUTE"}))
                }
            }),
        )).await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        assert_eq!(lnd.estimate_fee_msat(&[2; 33], 21).await.unwrap(), 2001);
        assert!(lnd.estimate_fee_msat(&[2; 33], 22).await.is_err());
    }

    #[test]
    fn success_evidence_must_bind_hash_amount_preimage_and_fee() {
        let lnd = Lnd::test_at("http://127.0.0.1", Network::Signet);
        let preimage = [7u8; 32];
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let payment = serde_json::json!({"result":{"payment_hash":hex::encode(hash),"value_msat":"5000000","payment_preimage":hex::encode(preimage),"fee_msat":"1000","status":"SUCCEEDED"}});
        assert_eq!(
            lnd.parse_payment(&payment, &hash, 5_000, 10).unwrap(),
            Payment::Succeeded {
                preimage: hex::encode(preimage),
                fee_msat: 1_000
            }
        );
        assert!(lnd.parse_payment(&payment, &hash, 5_001, 10).is_err());
        assert!(lnd.parse_payment(&payment, &[9u8; 32], 5_000, 10).is_err());
        let mut invalid = payment.clone();
        invalid["result"]["payment_preimage"] = hex::encode([9u8; 32]).into();
        assert!(lnd.parse_payment(&invalid, &hash, 5_000, 10).is_err());
        invalid = payment;
        invalid["result"]["fee_msat"] = "10001".into();
        assert!(lnd.parse_payment(&invalid, &hash, 5_000, 10).is_err());
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[255; 2]), "__8=");
        assert_eq!(base64url(&[0; 32]).len(), 44);
    }

    /// LND's payments after an index are read page by page from there, each
    /// with its hash, status, invoice and the first-hop custom record asked
    /// for; an LND that refuses `omit_hops` is asked again without it; and a
    /// page that is not a listing (an error envelope, even with 200, or a
    /// `payments` of the wrong type) is an error, never an empty history; a
    /// page past the response limit is asked again, smaller.
    #[tokio::test]
    async fn payments_are_listed_page_by_page_after_an_index() {
        use axum::extract::Query;
        use std::collections::HashMap;
        let mode = Arc::new(AtomicUsize::new(0));
        let answer = mode.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v1/payments",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let mode = answer.load(Ordering::SeqCst);
                async move {
                    assert_eq!(query["include_incomplete"], "true");
                    let offset: usize = query["index_offset"].parse().unwrap();
                    let page: usize = query["max_payments"].parse().unwrap();
                    let payment = |index: usize, tagged: bool| {
                        let mut p = serde_json::json!({
                            "payment_hash": hex::encode([index as u8; 32]),
                            "payment_index": index.to_string(),
                            "payment_request": format!("lnbc{index}"),
                            "status": "SUCCEEDED",
                        });
                        if tagged {
                            p["first_hop_custom_records"] = serde_json::json!({"65539": "dGFn"});
                        }
                        p
                    };
                    match mode {
                        // A full page, then the rest, after the index asked.
                        0 => {
                            assert_eq!(query["omit_hops"], "true");
                            let last = if offset == 5 { 5 + page } else { offset + 2 };
                            let payments: Vec<_> =
                                (offset + 1..=last).map(|i| payment(i, i == last)).collect();
                            Json(serde_json::json!({"payments":payments,"last_index_offset":last.to_string()})).into_response()
                        }
                        // An LND that does not know `omit_hops`.
                        1 if query.contains_key("omit_hops") => StatusCode::BAD_REQUEST.into_response(),
                        1 => Json(serde_json::json!({"payments":[payment(offset + 1, false)]})).into_response(),
                        // No payments after it: the list is left out.
                        2 => Json(serde_json::json!({})).into_response(),
                        3 => Json(serde_json::json!({"error":{"code":14,"message":"unavailable"}})).into_response(),
                        // Too large at a full page, read at half of one.
                        5 if page > LISTED_PAGE / 2 => {
                            Json(serde_json::json!({"payments":[], "padding":"x".repeat(MAX_RESPONSE)})).into_response()
                        }
                        5 => Json(serde_json::json!({"payments":[payment(offset + 1, true)]})).into_response(),
                        _ => Json(serde_json::json!({"payments":"temporarily unavailable"})).into_response(),
                    }
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        let listing = lnd.payments_after(5, 5, 65_539).await.unwrap();
        assert!(listing.done);
        assert_eq!(listing.next, 5 + LISTED_PAGE as u64 + 2);
        assert_eq!(listing.payments.len(), LISTED_PAGE + 2);
        assert_eq!(listing.payments[0].index, 6);
        assert_eq!(listing.payments[0].invoice, "lnbc6");
        assert_eq!(listing.payments[0].record, None);
        let tagged: Vec<u64> = listing
            .payments
            .iter()
            .filter(|p| p.record.as_deref() == Some("dGFn"))
            .map(|p| p.index)
            .collect();
        assert_eq!(tagged, [5 + LISTED_PAGE as u64, 5 + LISTED_PAGE as u64 + 2]);
        // One page at a time: not done, and on from where it stopped.
        let first = lnd.payments_after(5, 1, 65_539).await.unwrap();
        assert!(!first.done);
        assert_eq!(first.next, 5 + LISTED_PAGE as u64);
        mode.store(1, Ordering::SeqCst);
        assert_eq!(
            lnd.payments_after(7, 5, 65_539).await.unwrap().payments[0].index,
            8
        );
        mode.store(2, Ordering::SeqCst);
        let none = lnd.payments_after(7, 5, 65_539).await.unwrap();
        assert!(none.done && none.payments.is_empty() && none.next == 7);
        for refused in [3, 4] {
            mode.store(refused, Ordering::SeqCst);
            assert!(lnd.payments_after(7, 5, 65_539).await.is_err(), "{refused}");
        }
        // A page past the response limit is asked again, smaller, from the
        // same place.
        mode.store(5, Ordering::SeqCst);
        let smaller = lnd.payments_after(7, 5, 65_539).await.unwrap();
        assert_eq!(smaller.payments.len(), 1);
        assert_eq!(smaller.payments[0].index, 8);
        assert!(smaller.done);
    }

    /// LND's latest payment index is asked without route data, the latest
    /// payment's attempts outgrowing the response limit otherwise, and
    /// asked again with it from an LND that refuses `omit_hops`.
    #[tokio::test]
    async fn the_last_payment_index_is_asked_without_route_data() {
        use axum::extract::Query;
        use std::collections::HashMap;
        let knows = Arc::new(AtomicUsize::new(1));
        let answer = knows.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v1/payments",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let knows = answer.load(Ordering::SeqCst) == 1;
                async move {
                    assert_eq!(query["reversed"], "true");
                    assert_eq!(query["max_payments"], "1");
                    match query.get("omit_hops") {
                        Some(_) if !knows => StatusCode::BAD_REQUEST.into_response(),
                        Some(omit) => {
                            assert_eq!(omit, "true");
                            Json(serde_json::json!({"payments":[],"last_index_offset":"42"}))
                                .into_response()
                        }
                        None if knows => Json(serde_json::json!({
                            "payments":[],
                            "padding":"x".repeat(MAX_RESPONSE),
                        }))
                        .into_response(),
                        None => Json(serde_json::json!({"payments":[],"last_index_offset":"7"}))
                            .into_response(),
                    }
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        assert_eq!(lnd.last_payment_index().await.unwrap(), 42);
        knows.store(0, Ordering::SeqCst);
        assert_eq!(lnd.last_payment_index().await.unwrap(), 7);
    }

    /// What LND holds of a hash, and with which first-hop record: a payment
    /// paid or under way gives its record (none without one), a failed or
    /// unknown one gives none, and a 404 not LND's own is an error.
    #[tokio::test]
    async fn the_record_of_a_payment_lnd_holds_is_read() {
        let mode = Arc::new(AtomicUsize::new(0));
        let answer = mode.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v2/router/track/{hash}",
            get(move || {
                let mode = answer.load(Ordering::SeqCst);
                async move {
                    let payment = |status: &str, tagged: bool| {
                        let mut p = serde_json::json!({"status": status});
                        if tagged {
                            p["first_hop_custom_records"] = serde_json::json!({"65539": "dGFn"});
                        }
                        Json(serde_json::json!({"result": p})).into_response()
                    };
                    match mode {
                        0 => payment("SUCCEEDED", true),
                        1 => payment("IN_FLIGHT", false),
                        2 => payment("FAILED", true),
                        3 => (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"code":5,"message":"payment isn't initiated"})),
                        )
                            .into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        assert_eq!(
            lnd.record_of(&[1; 32], 65_539).await.unwrap().as_deref(),
            Some("dGFn")
        );
        for none in [1, 2, 3] {
            mode.store(none, Ordering::SeqCst);
            assert_eq!(
                lnd.record_of(&[1; 32], 65_539).await.unwrap(),
                None,
                "{none}"
            );
        }
        mode.store(4, Ordering::SeqCst);
        assert!(lnd.record_of(&[1; 32], 65_539).await.is_err());
    }

    /// A lookup of a payment of 2,000 sats where LND holds a failed payment
    /// of its hash for another amount (an invoice naming none, tried at
    /// 1,000 before): that payment is not this one, which LND does not know
    /// yet, so `Missing`. One of another amount that succeeded or is under
    /// way is still an error, and a failed one of this amount still failed.
    #[tokio::test]
    async fn a_failed_payment_of_another_amount_is_not_the_one_looked_up() {
        let answer = Arc::new(std::sync::Mutex::new(Value::Null));
        let served = answer.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v2/router/track/{hash}",
            get(move || {
                let payment = served.lock().unwrap().clone();
                async move { Json(serde_json::json!({ "result": payment })) }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        let preimage = [4u8; 32];
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let answer_with = |status: &str, sats: u64| {
            *answer.lock().unwrap() = serde_json::json!({
                "payment_hash": hex::encode(hash),
                "value_msat": (sats * 1_000).to_string(),
                "payment_preimage": hex::encode(preimage),
                "fee_msat": "0",
                "status": status,
                "failure_reason": "FAILURE_REASON_NO_ROUTE",
            });
        };
        answer_with("FAILED", 1_000);
        assert_eq!(
            lnd.lookup(&hash, 2_000, 10).await.unwrap(),
            Payment::Missing
        );
        for status in ["SUCCEEDED", "IN_FLIGHT", "INITIATED"] {
            answer_with(status, 1_000);
            let refused = lnd.lookup(&hash, 2_000, 10).await.unwrap_err();
            assert!(
                refused.to_string().contains("different payment amount"),
                "{status}: {refused}"
            );
        }
        answer_with("FAILED", 2_000);
        assert_eq!(
            lnd.lookup(&hash, 2_000, 10).await.unwrap(),
            Payment::Failed("FAILURE_REASON_NO_ROUTE".into())
        );
        // A failed payment of another hash is still LND's error.
        answer_with("FAILED", 1_000);
        assert!(lnd.lookup(&[1; 32], 2_000, 10).await.is_err());
    }

    /// A payout's tag goes as a first-hop custom record, an odd type above
    /// 65535, in standard base64; LND's release says whether it keeps one.
    #[tokio::test]
    async fn a_tagged_send_carries_its_first_hop_record() {
        use axum::routing::post;
        let seen = Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v2/router/send",
            post(move |Json(request): Json<Value>| {
                *record.lock().unwrap() = Some(request);
                async { StatusCode::SERVICE_UNAVAILABLE }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        let invoice =
            shielded_csv_core::testing::lightning_invoice(Network::Signet, [7; 32], 1, 3_600, None);
        let hash = shielded_csv_core::lightning::parse_lightning_invoice(&invoice, None, 0)
            .unwrap()
            .payment_hash;
        assert!(
            lnd.send_tagged(&invoice, &hash, 5, 10, Some((65_539, b"tag")))
                .await
                .is_err()
        );
        let request = seen.lock().unwrap().take().unwrap();
        assert_eq!(
            request["first_hop_custom_records"],
            serde_json::json!({"65539": "dGFn"})
        );
        assert!(
            lnd.send_tagged(&invoice, &hash, 5, 10, Some((65_538, b"tag")))
                .await
                .is_err()
        );
        assert!(seen.lock().unwrap().is_none(), "an even type is never sent");
        assert!(lnd.carries_payment_records());
        assert_eq!(release("0.18.4-beta commit=v0.18.4-beta"), Some((0, 18, 4)));
        assert_eq!(release("0.18.3-beta"), Some((0, 18, 3)));
        assert!(release("0.18.3-beta") < Some(PAYMENT_RECORDS_SINCE));
        assert_eq!(release("unknown"), None);
    }

    /// A payment is taken as unknown to LND only on LND's own word: NOT_FOUND
    /// saying the payment isn't initiated. A bare 404, grpc-gateway's own
    /// NOT_FOUND for a route it does not serve, or a body past the response
    /// limit is an error, never "not sent", in a lookup or a check before a
    /// new send.
    #[tokio::test]
    async fn only_lnds_own_not_found_says_a_payment_is_unknown() {
        let mode = Arc::new(AtomicUsize::new(0));
        let answer = mode.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v2/router/track/{hash}",
            get(move || {
                let mode = answer.load(Ordering::SeqCst);
                async move {
                    let status = |message: &str| {
                        (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"code":5,"message":message})),
                        )
                            .into_response()
                    };
                    match mode {
                        0 => status("payment isn't initiated"),
                        1 => StatusCode::NOT_FOUND.into_response(),
                        2 => status("Not Found"),
                        _ => (StatusCode::NOT_FOUND, "x".repeat(MAX_RESPONSE + 1)).into_response(),
                    }
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        assert_eq!(lnd.lookup(&[1; 32], 5, 10).await.unwrap(), Payment::Missing);
        assert!(!lnd.holds(&[1; 32]).await.unwrap());
        for refused in [1, 2, 3] {
            mode.store(refused, Ordering::SeqCst);
            assert!(lnd.lookup(&[1; 32], 5, 10).await.is_err(), "{refused}");
            assert!(lnd.holds(&[1; 32]).await.is_err(), "{refused}");
        }
    }

    /// Attempts enough for a route history past [`MAX_RESPONSE`], and no
    /// more: the tests that read one stay quick when the whole suite runs.
    const MANY_ATTEMPTS: usize = 700;

    /// A payment's route history: `attempts` failed attempts over three
    /// hops each, as LND lists them under `htlcs`, with strings that look
    /// like JSON structure and like the key itself.
    fn route_history(attempts: usize) -> Value {
        let hop = |i: usize| {
            serde_json::json!({
                "chan_id": (1_000_000 + i).to_string(),
                "pub_key": format!("02{}", "ab".repeat(32)),
                "amt_to_forward_msat": "5000000",
                "custom_records": {"65537": "e30i\"htlcs\":[]}"},
            })
        };
        (0..attempts)
            .map(|i| {
                serde_json::json!({
                    "attempt_id": i.to_string(),
                    "status": "FAILED",
                    "route": {"total_amt_msat": "5001000", "hops": [hop(1), hop(2), hop(3)]},
                    "failure": {"code": "TEMPORARY_CHANNEL_FAILURE", "failure_source_index": 1, "note": "}]\"htlcs\":{"},
                    "preimage": "",
                })
            })
            .collect()
    }

    /// A response body sent in pieces and then left open, as LND leaves
    /// a payment's tracking stream open while it is under way.
    struct OpenStream(std::collections::VecDeque<hyper::body::Bytes>);

    impl hyper::body::Body for OpenStream {
        type Data = hyper::body::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            match self.0.pop_front() {
                Some(piece) => std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(piece)))),
                None => std::task::Poll::Pending,
            }
        }
    }

    /// Serve `payment`, as the payment record of every hash, from LND's
    /// payment tracking (in grpc-gateway's `result` wrapper, and the stream
    /// left open after it, as it is for a payment under way) and from its
    /// router's send.
    async fn serve_payment(payment: Value) -> String {
        use axum::routing::post;
        let line = serde_json::to_vec(&serde_json::json!({ "result": payment })).unwrap();
        let tracked = line.clone();
        crate::testing::spawn_router(
            Router::new()
                .route(
                    "/v2/router/track/{hash}",
                    get(move || {
                        let mut line = tracked.clone();
                        line.push(b'\n');
                        async move {
                            let pieces = line
                                .chunks(4096)
                                .map(hyper::body::Bytes::copy_from_slice)
                                .collect();
                            axum::body::Body::new(OpenStream(pieces)).into_response()
                        }
                    }),
                )
                .route(
                    "/v2/router/send",
                    post(move || {
                        let line = line.clone();
                        async move { line }
                    }),
                ),
        )
        .await
    }

    /// A failed payment whose attempts alone outgrow the response limit is
    /// still read as failed: no record, not held, and the failure it gives
    /// with few attempts.
    #[tokio::test]
    async fn a_failed_payment_with_many_attempts_is_read_without_them() {
        let hash = [3u8; 32];
        let payment = |attempts: usize| {
            serde_json::json!({
                "payment_hash": hex::encode(hash),
                "value_msat": "5000000",
                "status": "FAILED",
                "failure_reason": "FAILURE_REASON_NO_ROUTE",
                "first_hop_custom_records": {"65539": "dGFn"},
                "htlcs": route_history(attempts),
            })
        };
        assert!(
            serde_json::to_vec(&route_history(MANY_ATTEMPTS))
                .unwrap()
                .len()
                > MAX_RESPONSE
        );
        let mut outcomes = Vec::new();
        for attempts in [1, MANY_ATTEMPTS] {
            let lnd = Lnd::test_at(&serve_payment(payment(attempts)).await, Network::Signet);
            assert_eq!(lnd.record_of(&hash, 65_539).await.unwrap(), None);
            assert!(!lnd.holds(&hash).await.unwrap());
            outcomes.push(lnd.lookup(&hash, 5_000, 10).await.unwrap());
        }
        assert_eq!(
            outcomes,
            [
                Payment::Failed("FAILURE_REASON_NO_ROUTE".into()),
                Payment::Failed("FAILURE_REASON_NO_ROUTE".into())
            ]
        );
    }

    /// A paid payment whose attempts outgrow the response limit gives its
    /// tag, its preimage and its fee, looked up and as a send's answer.
    #[tokio::test]
    async fn a_paid_payment_with_many_attempts_is_read_without_them() {
        let preimage = [7u8; 32];
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let url = serve_payment(serde_json::json!({
            "payment_hash": hex::encode(hash),
            "value_msat": "5000000",
            "htlcs": route_history(MANY_ATTEMPTS),
            "payment_preimage": hex::encode(preimage),
            "fee_msat": "1000",
            "status": "SUCCEEDED",
            "first_hop_custom_records": {"65539": "dGFn"},
        }))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        let paid = Payment::Succeeded {
            preimage: hex::encode(preimage),
            fee_msat: 1_000,
        };
        assert_eq!(
            lnd.record_of(&hash, 65_539).await.unwrap().as_deref(),
            Some("dGFn")
        );
        assert!(lnd.holds(&hash).await.unwrap());
        assert_eq!(lnd.lookup(&hash, 5_000, 10).await.unwrap(), paid);
        let invoice = shielded_csv_core::testing::lightning_invoice(
            Network::Signet,
            preimage,
            1,
            3_600,
            Some(5_000_000),
        );
        assert_eq!(
            lnd.send_tagged(&invoice, &hash, 5_000, 10, Some((65_539, b"tag")))
                .await
                .unwrap(),
            paid
        );
    }

    /// A payment record past the response limit without its attempts is
    /// refused, never read cut short.
    #[tokio::test]
    async fn a_record_past_the_limit_without_its_attempts_is_refused() {
        let hash = [3u8; 32];
        let url = serve_payment(serde_json::json!({
            "payment_hash": hex::encode(hash),
            "value_msat": "5000000",
            "status": "FAILED",
            "htlcs": [],
            "payment_request": "x".repeat(MAX_RESPONSE),
        }))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        assert!(lnd.record_of(&hash, 65_539).await.is_err());
        assert!(lnd.holds(&hash).await.is_err());
        assert!(lnd.lookup(&hash, 5_000, 10).await.is_err());
    }

    /// What a [`RecordReader`] of `shape` keeps of the chunks fed it, and
    /// whether it was done before their end.
    fn read(shape: Shape, chunks: &[&[u8]]) -> anyhow::Result<(String, bool)> {
        let mut reader = RecordReader::new(shape);
        for chunk in chunks {
            reader.feed(chunk)?;
        }
        Ok((String::from_utf8(reader.out).unwrap(), reader.done))
    }

    fn reduced(chunks: &[&[u8]]) -> (String, bool) {
        read(Shape::Update, chunks).unwrap()
    }

    /// Whether a [`RecordReader`] of `shape` takes `input` as a value, fed
    /// whole, a byte at a time and split at every place (each the same).
    fn accepts(shape: Shape, input: &[u8]) -> bool {
        let whole = |chunks: &[&[u8]]| {
            let mut reader = RecordReader::new(shape);
            chunks
                .iter()
                .try_for_each(|chunk| reader.feed(chunk))
                .is_ok()
                && reader.value().is_ok()
        };
        let accepted = whole(&[input]);
        let singles: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            whole(&singles),
            accepted,
            "{}",
            String::from_utf8_lossy(input)
        );
        for split in 0..=input.len() {
            let (head, tail) = input.split_at(split);
            assert_eq!(
                whole(&[head, tail]),
                accepted,
                "{} at {split}",
                String::from_utf8_lossy(input)
            );
        }
        accepted
    }

    /// A route history read past is still checked as JSON: whatever
    /// `serde_json` refuses in it (or a history missing, or cut short)
    /// makes the whole update an error, at any chunking.
    #[test]
    fn a_malformed_route_history_is_refused() {
        let histories: &[&[u8]] = &[
            b"",
            b" ",
            b"[1 2]",
            b"[{]",
            b"[,]",
            b"[1,]",
            b"[,1]",
            b"[1,,2]",
            b"tru",
            b"nullx",
            b"\"unterminated",
            b"[\"\\x\"]",
            b"[\"\\u12\"]",
            b"[\"\\u12G4\"]",
            b"[01]",
            b"[1.]",
            b"[-]",
            b"[1e]",
            b"[+1]",
            b"[}]",
            b"[[1]",
            b"[1}",
            b"[1]]",
            b"[1]x",
            b"{\"a\"}",
            b"{\"a\":1,}",
            b"[true false]",
            b"[\"x\" \"y\"]",
            b"[\"a\nb\"]",
            b"\x0c[]",
            b"[1]\x0c",
            b"[\x0c1]",
            b"[\"\xff\"]",
            b"[1",
            b"[",
            b"[{\"a\":[1,{\"b\":}]}]",
            b"'x'",
            b"[NaN]",
            b"[Infinity]",
            b"[1e999]",
        ];
        for history in histories {
            for (head, tail) in [
                (&b"{\"status\":\"FAILED\",\"htlcs\":"[..], &b"}"[..]),
                (b"{\"result\":{\"htlcs\":", b",\"status\":\"FAILED\"}}"),
            ] {
                let input = [head, history, tail].concat();
                assert!(
                    serde_json::from_slice::<Value>(&input).is_err(),
                    "{}",
                    String::from_utf8_lossy(&input)
                );
                assert!(
                    !accepts(Shape::Update, &input),
                    "{}",
                    String::from_utf8_lossy(&input)
                );
            }
        }
        // Cut short anywhere, a valid update is refused.
        let valid = br#"{"result":{"htlcs":[{"a":"x"},2],"status":"FAILED"}}"#;
        for end in 0..valid.len() {
            assert!(!accepts(Shape::Update, &valid[..end]), "{end}");
        }
    }

    /// Odd but valid route histories are read past, and what is kept is the
    /// update with `[]` for them; for every input, valid or not, the reader
    /// takes exactly what `serde_json` takes, nesting depth included.
    #[test]
    fn a_reader_takes_what_serde_json_takes() {
        let histories: Vec<Vec<u8>> = [
            &b"[]"[..], b"[ ]", b" [ 1 , 2 ] ", b"{}", b"{\"a\":[1,{\"b\":\"]\"}]}", b"null",
            b"true", b"-1.5E+3", b"0", b"\"\\ud83d\\ude00\"", b"\"caf\xc3\xa9\"",
            b"[[[]],[{}],{},[],\"\\u00e9\\\"\\\\\\/\\b\\f\\n\\r\\t\",-0.5e+10,1E-3,0,true,false,null]",
            b"[\"htlcs\",{\"htlcs\":[\"]}\"]}]",
        ]
        .iter()
        .map(|history| history.to_vec())
        .chain((120..=130).map(|depth| {
            [b"[".repeat(depth), b"]".repeat(depth)].concat()
        }))
        .collect();
        for history in &histories {
            for (head, tail, pointer) in [
                (
                    &b"{\"status\":\"FAILED\",\"htlcs\":"[..],
                    &b"}"[..],
                    "/htlcs",
                ),
                (
                    b"{\"result\":{\"htlcs\":",
                    b",\"status\":\"FAILED\"}}",
                    "/result/htlcs",
                ),
            ] {
                let input = [head, history, tail].concat();
                let parsed = serde_json::from_slice::<Value>(&input);
                assert_eq!(
                    accepts(Shape::Update, &input),
                    parsed.is_ok(),
                    "{}",
                    String::from_utf8_lossy(&input)
                );
                if let Ok(mut expected) = parsed {
                    *expected.pointer_mut(pointer).unwrap() = serde_json::json!([]);
                    let (kept, done) = reduced(&[&input]);
                    assert!(done);
                    assert_eq!(serde_json::from_str::<Value>(&kept).unwrap(), expected);
                }
            }
        }
        // Nesting both within and past what `serde_json` takes was tried.
        let deep: Vec<bool> = histories
            .iter()
            .filter(|history| history.starts_with(b"[[[["))
            .map(|history| {
                serde_json::from_slice::<Value>(&[b"{\"htlcs\":", &history[..], b"}"].concat())
                    .is_ok()
            })
            .collect();
        assert!(deep.contains(&true) && deep.contains(&false));
        // A listing is one value: whitespace may follow it, nothing else.
        for (input, ok) in [
            (&b"{\"payments\":[]} \n"[..], true),
            (b"{\"payments\":[]}x", false),
            (b"{\"payments\":[]}{}", false),
            (b"{\"payments\":[{\"htlcs\":[1,]}]}", false),
            (b"{\"payments\":[{\"htlcs\":[1]}]}", true),
        ] {
            assert_eq!(
                accepts(Shape::Listing, input),
                ok,
                "{}",
                String::from_utf8_lossy(input)
            );
            assert_eq!(serde_json::from_slice::<Value>(input).is_ok(), ok);
        }
    }

    /// In a listing, the route history read past is each listed payment's
    /// own, and no other `htlcs`.
    #[test]
    fn a_listing_is_read_without_its_payments_route_histories() {
        let input = br#"{"payments":[{"payment_hash":"aa","htlcs":[{"route":{"hops":[]}}],"status":"FAILED"},{"htlcs":"x","payment_index":"2","n":{"htlcs":[1]}}],"htlcs":[1],"x":{"payments":[{"htlcs":[2]}]},"last_index_offset":"2"}"#;
        let expected = r#"{"payments":[{"payment_hash":"aa","htlcs":[],"status":"FAILED"},{"htlcs":[],"payment_index":"2","n":{"htlcs":[1]}}],"htlcs":[1],"x":{"payments":[{"htlcs":[2]}]},"last_index_offset":"2"}"#;
        let singles: Vec<&[u8]> = input.chunks(1).collect();
        for chunks in [vec![&input[..]], singles] {
            assert_eq!(
                read(Shape::Listing, &chunks).unwrap(),
                (expected.into(), true)
            );
        }
        // The payment's own `htlcs` in an update, not a listing's.
        assert_eq!(
            reduced(&[br#"{"payments":[{"htlcs":[1]}],"htlcs":[2]}"#]).0,
            r#"{"payments":[{"htlcs":[1]}],"htlcs":[]}"#
        );
    }

    /// LND's payment listing, from an LND that does not know `omit_hops`,
    /// is read without its payments' route histories, each past the
    /// response limit: as a page of them, as one payment a page (where a
    /// page too large without them halves down to), and for the latest
    /// payment index.
    #[tokio::test]
    async fn a_listing_with_route_histories_is_read_without_them() {
        use axum::extract::Query;
        use std::collections::HashMap;
        let halving = Arc::new(AtomicBool::new(false));
        let answer = halving.clone();
        let history = route_history(MANY_ATTEMPTS);
        assert!(serde_json::to_vec(&history).unwrap().len() > MAX_RESPONSE);
        let url = crate::testing::spawn_router(Router::new().route(
            "/v1/payments",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let halving = answer.load(Ordering::SeqCst);
                let history = history.clone();
                async move {
                    if query.contains_key("omit_hops") {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    let payment = |index: u64| {
                        let mut p = serde_json::json!({
                            "payment_hash": hex::encode([index as u8; 32]),
                            "payment_index": index.to_string(),
                            "payment_request": format!("lnbc{index}"),
                            "status": if index.is_multiple_of(2) { "FAILED" } else { "SUCCEEDED" },
                            "htlcs": history,
                        });
                        if index == 7 {
                            p["first_hop_custom_records"] = serde_json::json!({"65539": "dGFn"});
                        }
                        p
                    };
                    if query.contains_key("reversed") {
                        return Json(serde_json::json!({"payments":[payment(42)],"first_index_offset":"42","last_index_offset":"42"})).into_response();
                    }
                    let offset: u64 = query["index_offset"].parse().unwrap();
                    let page: u64 = query["max_payments"].parse().unwrap();
                    if halving && page > 1 {
                        return Json(serde_json::json!({"payments":[], "padding":"x".repeat(MAX_RESPONSE)})).into_response();
                    }
                    let payments: Vec<_> = (offset + 1..=(offset + page).min(8)).map(payment).collect();
                    let last = payments.len() as u64 + offset;
                    Json(serde_json::json!({"payments":payments,"last_index_offset":last.to_string()})).into_response()
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        for halves in [false, true] {
            halving.store(halves, Ordering::SeqCst);
            let listing = lnd.payments_after(5, 5, 65_539).await.unwrap();
            assert!(listing.done, "{halves}");
            assert_eq!(listing.next, 8);
            let read: Vec<_> = listing
                .payments
                .iter()
                .map(|p| (p.index, p.hash, p.status.as_str(), p.record.as_deref()))
                .collect();
            assert_eq!(
                read,
                [
                    (6, [6; 32], "FAILED", None),
                    (7, [7; 32], "SUCCEEDED", Some("dGFn")),
                    (8, [8; 32], "FAILED", None),
                ],
                "{halves}"
            );
            assert_eq!(listing.payments[1].invoice, "lnbc7");
        }
        assert_eq!(lnd.last_payment_index().await.unwrap(), 42);
    }

    /// The same update, whole, a byte at a time, and split at every place,
    /// is kept the same: without the payment's `htlcs` wherever the key is
    /// (first, between, last; bare or in `result`), and with strings that
    /// hold braces, brackets, escaped quotes and backslashes, `\u` escapes
    /// and the text `"htlcs":` read as strings.
    #[test]
    fn an_update_is_read_without_its_route_history_in_any_chunks() {
        let tricky = r#""a{b}c[d]e\"f\\g\u0022htlcs\u0022:[\"htlcs\":{""#;
        let history = format!(
            r#"[{{"route":{{"hops":[{{"x":{tricky}}}]}},"htlcs":[1,{{"htlcs":[]}}],"s":"]}}\""}}, {{}}]"#
        );
        let cases = [
            (
                format!(r#"{{"htlcs":{history},"status":"FAILED","note":{tricky}}}"#),
                format!(r#"{{"htlcs":[],"status":"FAILED","note":{tricky}}}"#),
            ),
            (
                format!(
                    r#"{{"result":{{"status":"FAILED", "htlcs" : {history} ,"note":{tricky}}}}}"#
                ),
                format!(r#"{{"result":{{"status":"FAILED", "htlcs" :[] ,"note":{tricky}}}}}"#),
            ),
            (
                format!(r#"{{"result":{{"note":{tricky},"status":"FAILED","htlcs":{history}}}}}"#),
                format!(r#"{{"result":{{"note":{tricky},"status":"FAILED","htlcs":[]}}}}"#),
            ),
            // Another scalar or string value is read past as well.
            (
                r#"{"htlcs":null,"a":1}"#.into(),
                r#"{"htlcs":[],"a":1}"#.into(),
            ),
            (
                r#"{"result":{"htlcs":"}]\"x","a":1}}"#.into(),
                r#"{"result":{"htlcs":[],"a":1}}"#.into(),
            ),
        ];
        for (input, expected) in &cases {
            let input = format!("{input}\n{{\"next\":1}}\n");
            let bytes = input.as_bytes();
            assert_eq!(reduced(&[bytes]), (expected.clone(), true), "{input}");
            let singles: Vec<&[u8]> = bytes.chunks(1).collect();
            assert_eq!(reduced(&singles), (expected.clone(), true), "{input}");
            for split in 0..=bytes.len() {
                let (head, tail) = bytes.split_at(split);
                assert_eq!(
                    reduced(&[head, tail]),
                    (expected.clone(), true),
                    "{input} at {split}"
                );
            }
            serde_json::from_str::<Value>(expected).unwrap();
        }
    }

    /// `htlcs` is read past only as a key of the payment itself: as a value,
    /// within a string, as a key deeper down or in a `result` that is not the
    /// update's own, it is kept. An update ends with its value, or at a
    /// newline after a bare literal.
    #[test]
    fn the_route_history_is_skipped_only_as_the_payments_own_key() {
        for kept in [
            r#"{"status":"htlcs","note":"\"htlcs\":[1]"}"#,
            r#"{"error":{"code":2,"htlcs":[1]},"x":[{"htlcs":[2]}]}"#,
            r#"{"result":{"result":{"htlcs":[1]}},"y":{"result":{"htlcs":[2]}}}"#,
            r#"[{"htlcs":[1]}]"#,
            r#"{"htlc\u0073":[1]}"#,
        ] {
            assert_eq!(reduced(&[kept.as_bytes()]), (kept.into(), true), "{kept}");
        }
        assert_eq!(
            reduced(&[b"{\"result\":{\"htlcs\":[1]},\"htlcs\":[2]}"]).0,
            r#"{"result":{"htlcs":[]},"htlcs":[]}"#
        );
        assert_eq!(reduced(&[b"  \n{}  "]), ("{}".into(), true));
        assert_eq!(reduced(&[b"tr", b"ue\n{}"]), ("true".into(), true));
        assert_eq!(reduced(&[b"{\"a\":"]), ("{\"a\":".into(), false));
        // Kept bytes past the limit are refused; route history is not kept.
        let mut reader = RecordReader::new(Shape::Update);
        reader.feed(b"{\"htlcs\":[").unwrap();
        let attempt = format!("\"{}\",", "x".repeat(1024));
        for _ in 0..2 * MAX_RESPONSE / attempt.len() {
            reader.feed(attempt.as_bytes()).unwrap();
        }
        reader.feed(b"1],").unwrap();
        assert!(
            reader
                .feed(format!("\"x\":\"{}\"}}", "x".repeat(MAX_RESPONSE)).as_bytes())
                .unwrap_err()
                .downcast_ref::<TooLarge>()
                .is_some()
        );
        // One attempt past the limit is refused too.
        let mut reader = RecordReader::new(Shape::Update);
        let attempt = format!("{{\"htlcs\":[\"{}\"]}}", "x".repeat(MAX_RESPONSE));
        assert!(
            reader
                .feed(attempt.as_bytes())
                .unwrap_err()
                .downcast_ref::<TooLarge>()
                .is_some()
        );
        // And what is read for route history is bounded too.
        let mut reader = RecordReader::new(Shape::Update);
        reader.feed(b"{\"htlcs\":[").unwrap();
        let chunk = "\"x\",".repeat(256 * 1024);
        let refused = (0..MAX_READ / chunk.len() + 1)
            .find_map(|_| reader.feed(chunk.as_bytes()).err())
            .expect("refused");
        assert!(refused.downcast_ref::<TooLarge>().is_some() && reader.out.len() < 16);
    }

    /// A listing page whose route histories take more than the read limit
    /// is asked again smaller, as one past the response limit is, on an LND
    /// that cannot leave them out; a single payment past it is refused.
    #[tokio::test]
    async fn a_listing_page_past_the_read_limit_is_asked_again_smaller() {
        use axum::extract::Query;
        use std::collections::HashMap;
        // A payment whose route history alone is about a sixth of the read
        // limit: five to a page are read, ten are not.
        let attempt = format!("\"{}\",", "x".repeat(64 * 1024));
        let attempts = attempt.repeat(MAX_READ / 6 / attempt.len());
        let alone = Arc::new(AtomicBool::new(false));
        let answer = alone.clone();
        let url = crate::testing::spawn_router(Router::new().route(
            "/v1/payments",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let alone = answer.load(Ordering::SeqCst);
                let attempts = attempts.clone();
                async move {
                    if query.contains_key("omit_hops") {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    let offset: u64 = query["index_offset"].parse().unwrap();
                    let page: u64 = query["max_payments"].parse().unwrap();
                    // One payment, its history seven times over, when it is
                    // to be past the limit alone, whatever the page.
                    let history = attempts.repeat(if alone { 7 } else { 1 });
                    let page = if alone { 1 } else { page };
                    let payments: Vec<String> = (offset + 1..=offset + page)
                        .map(|index| {
                            format!(
                                "{{\"payment_hash\":\"{}\",\"payment_index\":\"{index}\",\
                                 \"payment_request\":\"lnbc{index}\",\"status\":\"SUCCEEDED\",\
                                 \"htlcs\":[{history}1]}}",
                                hex::encode([index as u8; 32])
                            )
                        })
                        .collect();
                    format!(
                        "{{\"payments\":[{}],\"last_index_offset\":\"{}\"}}",
                        payments.join(","),
                        offset + page
                    )
                    .into_response()
                }
            }),
        ))
        .await;
        let lnd = Lnd::test_at(&url, Network::Signet);
        let listing = lnd.payments_after(0, 1, 65_539).await.unwrap();
        let read: Vec<u64> = listing.payments.iter().map(|p| p.index).collect();
        assert_eq!(read, [1, 2, 3, 4, 5]);
        assert_eq!(listing.next, 5);
        alone.store(true, Ordering::SeqCst);
        let refused = lnd.payments_after(0, 1, 65_539).await.unwrap_err();
        assert!(refused.downcast_ref::<TooLarge>().is_some(), "{refused:#}");
    }
}
