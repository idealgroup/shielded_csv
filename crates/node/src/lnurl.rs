//! Lightning addresses (LUD-16) resolved through LNURL-pay (LUD-06) on a
//! wallet's behalf, for wallets that cannot ask the payee's service
//! themselves: a browser can read a service only when its CORS headers are
//! valid, and lnurl.mutinynet.com sends `Access-Control-Allow-Origin` twice,
//! which every browser rejects.
//!
//! The bridge sees the invoice either way (`POST /lightning/check`, then the
//! claim), so fetching it adds only the address's name and the moment it
//! was asked for. What the bridge fetches is confined so it cannot be used
//! to reach anything else: HTTPS on the default port only, a domain name
//! (never an IP literal) that resolves to public addresses only, no
//! redirects, the pay request at `/.well-known/lnurlp/{name}` and its
//! callback only on that same domain or a subdomain of it, bounded bodies
//! and a short timeout. Credentials are never sent.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bitcoin::Network;
use glass_core::claim::withdrawal::{MIN_INVOICE_LIFETIME_SECS, parse_lightning_invoice};
use glass_core::resource::value::Value as Sats;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

const MAX_BODY: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Longest metadata accepted from a service; LUD-06 metadata is a short
/// JSON array of descriptions and an optional small image.
const MAX_METADATA: usize = 32 * 1024;

/// What an address's service takes, as the bridge relays it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PayRequest {
    /// The address, lower-cased.
    pub address: String,
    pub min_msat: u64,
    pub max_msat: u64,
    /// The service's metadata, verbatim: its SHA-256 is what an invoice's
    /// description hash commits to.
    pub metadata: String,
    #[serde(skip)]
    callback: reqwest::Url,
}

/// An invoice an address's service gave for an amount, checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddressInvoice {
    /// The canonical signed invoice.
    pub invoice: String,
    pub metadata: String,
}

/// LNURL-pay client confined as the module describes.
#[derive(Clone)]
pub struct Lnurl {
    client: reqwest::Client,
    scheme: &'static str,
}

impl Default for Lnurl {
    fn default() -> Self {
        Self::new()
    }
}

impl Lnurl {
    pub fn new() -> Self {
        Self {
            client: client(Arc::new(PublicResolver))
                .https_only(true)
                .build()
                .expect("LNURL client"),
            scheme: "https",
        }
    }

    /// A client that reaches every name at `addr`, over plain HTTP.
    #[cfg(test)]
    pub(crate) fn test_at(addr: SocketAddr) -> Self {
        Self {
            client: client(Arc::new(FixedResolver(addr))).build().unwrap(),
            scheme: "http",
        }
    }

    /// The pay request `address` resolves to.
    pub async fn pay_request(&self, address: &str) -> Result<PayRequest, String> {
        let (name, domain) = parse_address(address).ok_or("not a Lightning address")?;
        let address = format!("{name}@{domain}");
        let url = reqwest::Url::parse(&format!(
            "{}://{domain}/.well-known/lnurlp/{name}",
            self.scheme
        ))
        .map_err(|_| "not a Lightning address")?;
        let body = self.get(url, &address).await?;
        let fail = || format!("{address} is not a Lightning address this bridge can pay");
        if body.get("tag").and_then(Value::as_str) != Some("payRequest") {
            return Err(fail());
        }
        let callback = body
            .get("callback")
            .and_then(Value::as_str)
            .and_then(|c| reqwest::Url::parse(c).ok())
            .filter(|c| self.on_domain(c, &domain))
            .ok_or_else(fail)?;
        let min_msat = body.get("minSendable").and_then(Value::as_u64);
        let max_msat = body.get("maxSendable").and_then(Value::as_u64);
        let metadata = body.get("metadata").and_then(Value::as_str);
        match (min_msat, max_msat, metadata) {
            (Some(min_msat), Some(max_msat), Some(metadata))
                if min_msat >= 1 && max_msat >= min_msat && metadata.len() <= MAX_METADATA =>
            {
                Ok(PayRequest {
                    address,
                    min_msat,
                    max_msat,
                    metadata: metadata.to_owned(),
                    callback,
                })
            }
            _ => Err(fail()),
        }
    }

    /// Ask `address`'s service for an invoice of exactly `sats`, and check
    /// it: signed, of `network`, with ten minutes of lifetime left at `now`,
    /// naming exactly `sats`, and committing (when it does by hash) to the
    /// service's metadata.
    pub async fn invoice(
        &self,
        address: &str,
        sats: u64,
        network: Network,
        now: u64,
    ) -> Result<AddressInvoice, String> {
        self.invoice_lasting(address, sats, network, now, MIN_INVOICE_LIFETIME_SECS)
            .await
    }

    /// [`Self::invoice`], with `min_lifetime` seconds of lifetime required
    /// instead of ten minutes: what a payer that pays at once needs.
    pub async fn invoice_lasting(
        &self,
        address: &str,
        sats: u64,
        network: Network,
        now: u64,
        min_lifetime: u64,
    ) -> Result<AddressInvoice, String> {
        let pay = self.pay_request(address).await?;
        let msat = sats.checked_mul(1_000).ok_or("the amount overflows")?;
        if msat < pay.min_msat {
            return Err(format!(
                "{} takes at least {} sats",
                pay.address,
                pay.min_msat.div_ceil(1_000)
            ));
        }
        if msat > pay.max_msat {
            return Err(format!(
                "{} takes at most {} sats",
                pay.address,
                pay.max_msat / 1_000
            ));
        }
        let mut url = pay.callback.clone();
        url.query_pairs_mut()
            .append_pair("amount", &msat.to_string());
        let body = self.get(url, &pay.address).await?;
        let pr = body
            .get("pr")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{} sent no invoice", pay.address))?;
        let info = parse_lightning_invoice(pr, Some(network), now)
            .map_err(|e| format!("{}: {e}", pay.address))?;
        if info.expires_at.saturating_sub(now) < min_lifetime {
            return Err(format!(
                "{}: the Lightning invoice expires too soon",
                pay.address
            ));
        }
        info.check_amount(Sats(sats))
            .map_err(|_| format!("{} sent an invoice for another amount", pay.address))?;
        if info.amount_msat.is_none() {
            return Err(format!(
                "{} sent an invoice for another amount",
                pay.address
            ));
        }
        if let Some(hash) = info.description_hash
            && hash != <[u8; 32]>::from(Sha256::digest(pay.metadata.as_bytes()))
        {
            return Err(format!("{} sent an invoice for another payee", pay.address));
        }
        Ok(AddressInvoice {
            invoice: info.invoice,
            metadata: pay.metadata,
        })
    }

    fn on_domain(&self, url: &reqwest::Url, domain: &str) -> bool {
        url.scheme() == self.scheme
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url
                .domain()
                .is_some_and(|host| host == domain || host.ends_with(&format!(".{domain}")))
    }

    async fn get(&self, url: reqwest::Url, address: &str) -> Result<Value, String> {
        let unreachable = || format!("Could not reach {address}");
        let mut response = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| unreachable())?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unreachable())? {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(format!("{address} answered too much"));
            }
            body.extend_from_slice(&chunk);
        }
        let json: Option<Value> = serde_json::from_slice(&body).ok();
        // LUD-06: `{ status: "ERROR", reason }`, whatever the HTTP status.
        if let Some(json) = &json
            && json.get("status").and_then(Value::as_str) == Some("ERROR")
        {
            let reason: String = json
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("refused")
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            return Err(format!("{address}: {reason}"));
        }
        match json {
            Some(json @ Value::Object(_)) if response.status().is_success() => Ok(json),
            _ => Err(format!("{address} did not answer")),
        }
    }
}

fn client<R: reqwest::dns::Resolve + 'static>(resolver: Arc<R>) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(TIMEOUT)
        .connect_timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .referer(false)
        .dns_resolver(resolver)
}

/// `name@domain` (with an optional `lightning:`), lower-cased: a LUD-16
/// name other than `.` and `..`, and a domain name whose last label is
/// letters, so never an IP.
pub fn parse_address(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let text = match text.get(..10) {
        Some(prefix) if prefix.eq_ignore_ascii_case("lightning:") => &text[10..],
        _ => text,
    }
    .to_ascii_lowercase();
    let (name, domain) = text.split_once('@')?;
    // The name becomes a path segment, and `.` and `..` are not names: a
    // URL parser resolves them away, to another path. Three dots or more
    // it keeps, and LUD-16 allows them.
    let name_ok = !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.+".contains(&b));
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_lowercase()));
    (name_ok && domain_ok).then(|| (name.to_owned(), domain.to_owned()))
}

/// Whether `ip` is reachable on the public internet: not loopback, private,
/// link-local, shared, documentation, multicast, reserved or unspecified.
/// IPv6 must be global unicast (`2000::/3`) outside the special-purpose
/// blocks within it, so site-local, unique-local, NAT64 and any range
/// a deployment might route internally are refused by default.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && v4.octets()[2] == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let [first, second, ..] = v6.segments();
            (first & 0xe000) == 0x2000
                // IETF protocol assignments (2001::/23): Teredo, ORCHID,
                // benchmarking and the rest.
                && !(first == 0x2001 && second < 0x0200)
                // Documentation (2001:db8::/32, 3fff::/20).
                && !(first == 0x2001 && second == 0x0db8)
                && !(first == 0x3fff && second < 0x1000)
                // 6to4 (2002::/16), which reaches whatever IPv4 it embeds.
                && first != 0x2002
        }
    }
}

/// Resolves a name only when every address it has is public, so a name
/// pointing at the bridge's own network is refused outright.
struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() || !addrs.iter().all(|a| is_public(a.ip())) {
                return Err("name does not resolve to public addresses only".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[cfg(test)]
struct FixedResolver(SocketAddr);

#[cfg(test)]
impl reqwest::dns::Resolve for FixedResolver {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let addr = self.0;
        Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as reqwest::dns::Addrs) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::RawQuery, routing::get};

    const METADATA: &str =
        r#"[["text/identifier","refund@pay.test"],["text/plain","Sats for refund"]]"#;

    fn invoice(amount_msat: Option<u64>, metadata: &str, expiry: u64) -> String {
        use bitcoin::hashes::{Hash, sha256};
        use secp256k1::{SECP256K1, SecretKey};
        let mut builder =
            lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Signet)
                .description_hash(sha256::Hash::hash(metadata.as_bytes()))
                .payment_hash(sha256::Hash::hash(&[7u8; 32]))
                .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
                .duration_since_epoch(Duration::from_secs(1_700_000_000))
                .expiry_time(Duration::from_secs(expiry))
                .min_final_cltv_expiry_delta(18);
        if let Some(amount) = amount_msat {
            builder = builder.amount_milli_satoshis(amount);
        }
        builder
            .build_signed(|m| {
                SECP256K1.sign_ecdsa_recoverable(m, &SecretKey::from_slice(&[9u8; 32]).unwrap())
            })
            .unwrap()
            .to_string()
    }

    /// A service at `pay.test`: `refund` answers with `callback`, and the
    /// callback with `answer(amount_msat)`.
    async fn service(callback: &'static str, answer: fn(u64) -> serde_json::Value) -> Lnurl {
        let router = Router::new()
            .route(
                "/.well-known/lnurlp/refund",
                get(move || async move {
                    Json(serde_json::json!({"tag":"payRequest","callback":callback,"minSendable":1_000,"maxSendable":50_000,"metadata":METADATA}))
                }),
            )
            .route(
                "/.well-known/lnurlp/ghost",
                get(|| async { (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"status":"ERROR","reason":"Unknown user\n"}))) }),
            )
            .route(
                "/invoice",
                get(move |RawQuery(query): RawQuery| async move {
                    let amount = query
                        .unwrap_or_default()
                        .split('&')
                        .find_map(|p| p.strip_prefix("amount="))
                        .and_then(|a| a.parse().ok())
                        .unwrap_or(0);
                    Json(answer(amount))
                }),
            );
        let url = crate::testing::spawn_router(router).await;
        Lnurl::test_at(url.trim_start_matches("http://").parse().unwrap())
    }

    const NOW: u64 = 1_700_000_100;

    #[tokio::test]
    async fn an_address_resolves_and_gives_a_checked_invoice_for_the_amount() {
        let lnurl = service(
            "http://pay.test/invoice?k=1",
            |msat| serde_json::json!({"pr": invoice(Some(msat), METADATA, 3_600), "routes": []}),
        )
        .await;
        let pay = lnurl
            .pay_request("lightning:Refund@Pay.test")
            .await
            .unwrap();
        assert_eq!(pay.address, "refund@pay.test");
        assert_eq!((pay.min_msat, pay.max_msat), (1_000, 50_000));
        assert_eq!(pay.metadata, METADATA);
        let got = lnurl
            .invoice("refund@pay.test", 21, Network::Signet, NOW)
            .await
            .unwrap();
        let info = parse_lightning_invoice(&got.invoice, None, 0).unwrap();
        assert_eq!(info.amount_msat, Some(21_000));
        assert_eq!(got.metadata, METADATA);
        for (sats, reason) in [(0, "takes at least 1 sats"), (51, "takes at most 50 sats")] {
            assert_eq!(
                lnurl
                    .invoice("refund@pay.test", sats, Network::Signet, NOW)
                    .await,
                Err(format!("refund@pay.test {reason}"))
            );
        }
        assert!(
            lnurl
                .invoice("refund@pay.test", 21, Network::Bitcoin, NOW)
                .await
                .unwrap_err()
                .contains("another network")
        );
        assert!(
            lnurl
                .invoice("refund@pay.test", 21, Network::Signet, NOW + 3_000)
                .await
                .unwrap_err()
                .contains("expires too soon")
        );
        assert_eq!(
            lnurl.pay_request("ghost@pay.test").await,
            Err("ghost@pay.test: Unknown user".into()),
            "the service's reason, without control characters"
        );
    }

    #[tokio::test]
    async fn an_invoice_for_another_amount_or_payee_is_refused() {
        for (answer, reason) in [
            (
                (|msat| serde_json::json!({"pr": invoice(Some(msat + 1_000), METADATA, 3_600)}))
                    as fn(u64) -> serde_json::Value,
                "another amount",
            ),
            (
                |_| serde_json::json!({"pr": invoice(None, METADATA, 3_600)}),
                "another amount",
            ),
            (
                |msat| serde_json::json!({"pr": invoice(Some(msat), "[]", 3_600)}),
                "another payee",
            ),
            (
                |_| serde_json::json!({"status": "ERROR", "reason": "Amount too low"}),
                "Amount too low",
            ),
            (|_| serde_json::json!({"routes": []}), "sent no invoice"),
        ] {
            let lnurl = service("http://pay.test/invoice", answer).await;
            let error = lnurl
                .invoice("refund@pay.test", 21, Network::Signet, NOW)
                .await
                .unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[tokio::test]
    async fn callbacks_off_the_address_domain_are_never_fetched() {
        for callback in [
            "http://elsewhere.test/invoice",
            "http://pay.test.evil.test/invoice",
            "http://127.0.0.1/invoice",
            "http://pay.test:8080/invoice",
            "http://user@pay.test/invoice",
            "https://pay.test/invoice",
        ] {
            let lnurl = service(callback, |_| unreachable!()).await;
            assert_eq!(
                lnurl.pay_request("refund@pay.test").await,
                Err("refund@pay.test is not a Lightning address this bridge can pay".into()),
                "{callback}"
            );
        }
        let lnurl = service(
            "http://sub.pay.test/invoice",
            |msat| serde_json::json!({"pr": invoice(Some(msat), METADATA, 3_600)}),
        )
        .await;
        assert!(
            lnurl
                .invoice("refund@pay.test", 21, Network::Signet, NOW)
                .await
                .is_ok()
        );
    }

    #[test]
    fn only_names_at_domains_are_addresses_and_only_public_ips_are_reached() {
        assert_eq!(
            parse_address(" LIGHTNING:a.b+c_d-e@Ex-ample.co "),
            Some(("a.b+c_d-e".into(), "ex-ample.co".into()))
        );
        assert_eq!(
            parse_address("...@x.com"),
            Some(("...".into(), "x.com".into()))
        );
        for text in [
            "refund@",
            "@x.com",
            "a@localhost",
            "a@127.0.0.1",
            "a@[::1]",
            "a b@x.com",
            "a@x.com/p",
            "a@-x.com",
            "a@x.c0m",
            "a@x.com:443",
            ".@x.com",
            "..@x.com",
        ] {
            assert_eq!(parse_address(text), None, "{text}");
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "fec0::1",
            "fd00::1",
            "100::1",
            "::",
            "::7f00:1",
            "ff02::1",
            "2001::1",
            "2001:2::1",
            "2001:20::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "3fff::1",
            "4000::1",
            "5f00::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "45.79.52.207",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001::1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Against the live Mutinynet service: `cargo test -p glass-node --lib
    /// lnurl -- --ignored`.
    #[tokio::test]
    #[ignore = "reaches lnurl.mutinynet.com"]
    async fn mutinynet_refund_address_gives_an_invoice() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let got = Lnurl::new()
            .invoice("refund@lnurl.mutinynet.com", 21, Network::Signet, now)
            .await
            .unwrap();
        let info = parse_lightning_invoice(&got.invoice, Some(Network::Signet), now).unwrap();
        assert_eq!(info.amount_msat, Some(21_000));
        assert!(info.description_hash.is_some());
    }

    #[tokio::test]
    async fn the_public_resolver_refuses_private_names() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        assert!(PublicResolver.resolve(name).await.is_err());
    }
}
