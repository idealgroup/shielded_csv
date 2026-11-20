//! LND REST payout transport. Payment history is part of recovery state:
//! operators must retain it and use a dedicated node for bridge payments.

use std::path::PathBuf;
use std::time::Duration;

use bitcoin::Network;
use bitcoin::hashes::{Hash, sha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::da::network::BitcoinNetwork;

const MAX_RESPONSE: usize = 256 * 1024;

/// Configuration for the optional, funded Lightning payout transport.
#[derive(Debug, Clone)]
pub struct LndConfig {
    pub endpoint: String,
    pub macaroon_file: PathBuf,
    pub tls_cert: Option<PathBuf>,
    pub fee_limit_sats: u64,
}

/// Public policy: routing fees are paid from the bridge's own balance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LightningCapability {
    pub network: Network,
    pub fee_limit_sats: u64,
    pub fees_paid_by: String,
}

/// LND credentials deliberately have no Debug implementation.
#[derive(Clone)]
pub struct Lnd {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    macaroon: reqwest::header::HeaderValue,
    node_id: String,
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
            capability: LightningCapability {
                network,
                fee_limit_sats: 10,
                fees_paid_by: "bridge".into(),
            },
        }
    }
    /// Check the network and an actual block against the DA backend. The
    /// block check distinguishes Mutinynet from other custom signets.
    pub async fn connect(config: &LndConfig, chain: &BitcoinNetwork) -> anyhow::Result<Self> {
        anyhow::ensure!(
            matches!(chain.network(), Network::Signet | Network::Regtest),
            "Lightning bridge payouts are for test chains only"
        );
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
            capability: LightningCapability {
                network: chain.network(),
                fee_limit_sats: config.fee_limit_sats,
                fees_paid_by: "bridge".into(),
            },
        };
        let response = lnd.get("v1/getinfo").send().await?;
        anyhow::ensure!(response.status().is_success(), "LND getinfo failed");
        let body = bounded_body(response).await?;
        let info: Value = serde_json::from_slice(&body)?;
        let network = info.pointer("/chains/0/network").and_then(Value::as_str);
        anyhow::ensure!(
            network == Some(&chain.network().to_string()),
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
        anyhow::ensure!(
            chain.block_hash(height).await?.to_string() == block_hash,
            "LND and the Glass DA backend are on different chains"
        );
        let node_id = info
            .get("identity_pubkey")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("LND returned no identity"))?;
        anyhow::ensure!(
            hex::decode(node_id).is_ok_and(|bytes| bytes.len() == 33),
            "LND returned an invalid identity"
        );
        lnd.node_id = node_id.into();
        Ok(lnd)
    }

    pub fn capability(&self) -> &LightningCapability {
        &self.capability
    }
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(self.endpoint.join(path).expect("fixed LND path"))
            .header("Grpc-Metadata-macaroon", self.macaroon.clone())
    }

    /// Return the first update; an in-flight update is enough to prevent a
    /// retry. The URI bytes field is padded URL-safe base64: every
    /// grpc-gateway release decodes that, and older ones refuse it unpadded.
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
            return Ok(Payment::Missing);
        }
        anyhow::ensure!(response.status().is_success(), "LND payment lookup failed");
        let update = first_update(response).await?;
        if update.pointer("/error/code").and_then(Value::as_i64) == Some(5) {
            return Ok(Payment::Missing);
        }
        self.parse_payment(&update, hash, amount, fee_limit_sats)
    }

    /// A lost response is unknown, never a definitive payment failure.
    /// The bridge records intent before this method and looks up by hash
    /// on the next pass, including after restart.
    pub async fn send(
        &self,
        invoice: &str,
        hash: &[u8; 32],
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment> {
        let mut request = serde_json::json!({"payment_request":invoice,"fee_limit_sat":fee_limit_sats.to_string(),"timeout_seconds":30,"no_inflight_updates":true});
        // LND refuses an amount alongside an invoice that names its own; the
        // claim admitted only one naming exactly `amount`.
        let named = glass_core::claim::withdrawal::parse_lightning_invoice(invoice, None, 0)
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
            payment
                .get("payment_hash")
                .and_then(Value::as_str)
                .and_then(|s| hex::decode(s).ok())
                .as_deref()
                == Some(hash.as_slice()),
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

fn number(value: &Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(|n| n.as_u64().or_else(|| n.as_str()?.parse().ok()))
}

async fn bounded_body(mut response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len() + chunk.len() <= MAX_RESPONSE,
            "LND response exceeds limit"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn first_update(mut response: reqwest::Response) -> anyhow::Result<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len() + chunk.len() <= MAX_RESPONSE,
            "LND response exceeds limit"
        );
        body.extend_from_slice(&chunk);
        if let Some(end) = body.iter().position(|b| *b == b'\n') {
            return Ok(serde_json::from_slice(&body[..end])?);
        }
        if let Ok(value) = serde_json::from_slice(&body) {
            return Ok(value);
        }
    }
    Ok(serde_json::from_slice(&body)?)
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for shift in [18, 12, 6, 0].into_iter().take(chunk.len() + 1) {
            text.push(ALPHABET[((word >> shift) & 63) as usize] as char);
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
    use axum::{Json, Router, http::StatusCode, routing::get};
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
        let macaroon_file =
            std::env::temp_dir().join(format!("glass-lnd-startup-{}.macaroon", std::process::id()));
        std::fs::write(&macaroon_file, b"test macaroon").unwrap();
        let config = LndConfig {
            endpoint: url.clone(),
            macaroon_file: macaroon_file.clone(),
            tls_cert: None,
            fee_limit_sats: 10,
        };
        let chain = crate::da::network::test_esplora(&url);
        assert!(Lnd::connect(&config, &chain).await.is_ok());
        for invalid in [1, 2, 3] {
            mode.store(invalid, Ordering::SeqCst);
            assert!(Lnd::connect(&config, &chain).await.is_err());
        }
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
            "glass-lnd-redirect-{}.macaroon",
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
        assert!(Lnd::connect(&config, &chain).await.is_err());
        assert!(!reached.load(Ordering::SeqCst));
        std::fs::remove_file(macaroon_file).unwrap();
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
}
