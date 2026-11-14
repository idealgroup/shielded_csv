//! The private Google sign-in: a way to join that shows the faucet a proof
//! of an account instead of the account.
//!
//! The browser gets a Google ID token for the faucet's OAuth client (the
//! implicit flow, scope `openid`, a nonce the faucet issued), which stays in
//! the browser, and proves in zero knowledge that it holds one
//! (`circuits/google_login`). The proof's public values are the RSA modulus
//! the token's signature verifies under, the token's `aud` and `nonce`, and
//! a nullifier of the account id. This module checks those values and has
//! the proof verified; what comes out is the nullifier, which stands in for
//! the account id in [`super::tokens::nullifier`], under the label
//! [`ACCOUNT`]. The ordinary Google login, which is told the account id,
//! names the account by the same nullifier where this sign-in is offered
//! ([`PrivateGoogle::tag`]), so one account has one period whichever way it
//! signs in. Google sees a sign-in to
//! the faucet's client, as with the OAuth login; the faucet never sees the
//! account id, the token or anything else in it.
//!
//! Checked here, cheapest first: the values' shape; `aud` is this faucet's
//! client id (a token for another app is not accepted); the nonce is the one
//! issued for these token requests and has not expired (the proof is fresh
//! and bound to one wallet's requests); the modulus is one of Google's
//! published signing keys ([`GoogleKeys`]); the proof verifies
//! ([`ProofVerifier`]).
//!
//! The circuit and the libraries under it are unaudited: see
//! `docs/wallet.md`.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use tokio::sync::Mutex;

/// The name this way to join goes by where the faucet lists its sign-ins.
pub const PROVIDER: &str = "google-private";
/// What a Google account is filed under, by this sign-in and by the
/// ordinary Google login alike; the wallet derives its token requests for
/// the same slot either way.
pub const ACCOUNT: &str = "google";
/// How long a sign-in nonce is good for.
pub const NONCE_TTL: u64 = 600;
/// A proof's public values: 18 modulus limbs, `aud` and `nonce` each padded
/// to its limit and followed by its length, and the nullifier.
pub const PUBLIC_INPUTS: usize = 18 + (MAX_AUD + 1) + (MAX_NONCE + 1) + 1;
const MAX_AUD: usize = 80;
const MAX_NONCE: usize = 44;
/// The longest proof taken, in base64.
const MAX_PROOF: usize = 60_000;
const GOOGLE_KEYS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_AUTH: &str = "https://accounts.google.com/o/oauth2/v2/auth";
/// How long a key Google no longer publishes stays accepted: a token signed
/// just before a rotation is still good.
const KEY_HISTORY: u64 = 7 * 24 * 60 * 60;

/// Says whether a proof verifies for its public values under the sign-in
/// circuit, and nothing about what the values mean; and computes the
/// circuit's nullifier of an account id.
#[async_trait]
pub trait ProofVerifier: Send + Sync {
    /// `proof` in base64, `public_inputs` as hex field elements.
    async fn verify(&self, proof: &str, public_inputs: &[String]) -> anyhow::Result<bool>;

    /// The nullifier the circuit shows for the account id `sub`, as a hex
    /// field element `0x…`.
    async fn nullifier(&self, sub: &str) -> anyhow::Result<String>;
}

/// The verifier as a service on this host (`private-login/verifier.mjs`).
pub struct HttpVerifier {
    url: String,
    nullifier_url: String,
    http: reqwest::Client,
}

impl HttpVerifier {
    pub fn new(url: &str) -> anyhow::Result<Self> {
        Ok(HttpVerifier {
            url: format!("{}/verify", url.trim_end_matches('/')),
            nullifier_url: format!("{}/nullifier", url.trim_end_matches('/')),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()?,
        })
    }
}

#[async_trait]
impl ProofVerifier for HttpVerifier {
    async fn verify(&self, proof: &str, public_inputs: &[String]) -> anyhow::Result<bool> {
        #[derive(Deserialize)]
        struct Verified {
            ok: bool,
        }
        let verified: Verified = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({ "proof": proof, "public_inputs": public_inputs }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(verified.ok)
    }

    async fn nullifier(&self, sub: &str) -> anyhow::Result<String> {
        #[derive(Deserialize)]
        struct Tagged {
            nullifier: String,
        }
        let tagged: Tagged = self
            .http
            .post(&self.nullifier_url)
            .json(&serde_json::json!({ "sub": sub }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(tagged.nullifier)
    }
}

/// What a proof says in public.
#[derive(Debug, PartialEq, Eq)]
pub struct PublicValues {
    /// The RSA modulus, big-endian without leading zeros.
    pub modulus: Vec<u8>,
    pub aud: String,
    pub nonce: String,
    /// The account's nullifier: a field element as 64 hex digits.
    pub nullifier: String,
}

/// A field element `0x…` as 32 big-endian bytes.
fn field(text: &str) -> Option<[u8; 32]> {
    let digits = text.strip_prefix("0x")?;
    if digits.is_empty() || digits.len() > 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(format!("{digits:0>64}"), &mut bytes).ok()?;
    Some(bytes)
}

/// A public byte string: `max` fields of one byte each, zero beyond the
/// length, then the length.
fn text(fields: &[String], max: usize) -> Option<String> {
    let mut bytes = Vec::with_capacity(max);
    for field_text in &fields[..=max] {
        let value = field(field_text)?;
        if value[..31].iter().any(|b| *b != 0) {
            return None;
        }
        bytes.push(value[31]);
    }
    let len = bytes.pop()? as usize;
    if len > max || bytes[len..].iter().any(|b| *b != 0) {
        return None;
    }
    bytes.truncate(len);
    String::from_utf8(bytes).ok()
}

impl PublicValues {
    /// Read a proof's public values; `None` unless they are well formed.
    pub fn read(public_inputs: &[String]) -> Option<Self> {
        if public_inputs.len() != PUBLIC_INPUTS {
            return None;
        }
        // 18 limbs of 120 bits, least significant first.
        let mut modulus = Vec::with_capacity(18 * 15);
        for limb in public_inputs[..18].iter().rev() {
            let value = field(limb)?;
            if value[..17].iter().any(|b| *b != 0) {
                return None;
            }
            modulus.extend_from_slice(&value[17..]);
        }
        let leading = modulus.iter().take_while(|b| **b == 0).count();
        modulus.drain(..leading);
        let aud = text(&public_inputs[18..], MAX_AUD)?;
        let nonce = text(&public_inputs[18 + MAX_AUD + 1..], MAX_NONCE)?;
        let nullifier = hex::encode(field(&public_inputs[PUBLIC_INPUTS - 1])?);
        Some(PublicValues {
            modulus,
            aud,
            nonce,
            nullifier,
        })
    }
}

/// Google's signing keys by modulus, fetched again when the answer's
/// `Cache-Control` lapses; a key no longer published stays known for
/// [`KEY_HISTORY`]. In memory: a restart starts from what Google publishes.
pub struct GoogleKeys {
    url: String,
    http: reqwest::Client,
    state: Mutex<KeyState>,
}

#[derive(Default)]
struct KeyState {
    /// Each modulus with when it was last published (Unix seconds).
    known: HashMap<Vec<u8>, u64>,
    fresh_until: u64,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    e: String,
    #[serde(default)]
    n: String,
}

impl GoogleKeys {
    pub fn new(url: Option<&str>) -> anyhow::Result<Self> {
        Ok(GoogleKeys {
            url: url.unwrap_or(GOOGLE_KEYS).to_owned(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("glass-faucet")
                .timeout(Duration::from_secs(15))
                .build()?,
            state: Mutex::default(),
        })
    }

    async fn fetch(&self, state: &mut KeyState, now: u64) -> anyhow::Result<()> {
        let response = self.http.get(&self.url).send().await?.error_for_status()?;
        let max_age = response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                value
                    .split(',')
                    .find_map(|part| part.trim().strip_prefix("max-age=")?.parse::<u64>().ok())
            })
            .unwrap_or(300);
        let jwks: Jwks = response.json().await.context("reading Google's keys")?;
        for key in jwks.keys {
            // RS256 keys with the usual exponent: the circuit takes no other.
            if key.kty != "RSA" || key.e != "AQAB" {
                continue;
            }
            if let Ok(mut modulus) = URL_SAFE_NO_PAD.decode(&key.n) {
                let leading = modulus.iter().take_while(|b| **b == 0).count();
                modulus.drain(..leading);
                state.known.insert(modulus, now);
            }
        }
        state.known.retain(|_, seen| *seen + KEY_HISTORY >= now);
        state.fresh_until = now + max_age;
        Ok(())
    }

    /// Whether `modulus` is a key Google signs with, or did within
    /// [`KEY_HISTORY`]. An error when the keys cannot be fetched and the
    /// modulus is not already known.
    pub async fn knows(&self, modulus: &[u8], now: u64) -> anyhow::Result<bool> {
        let mut state = self.state.lock().await;
        let fetched = if now >= state.fresh_until {
            self.fetch(&mut state, now).await
        } else {
            Ok(())
        };
        let known = state
            .known
            .get(modulus)
            .is_some_and(|seen| *seen + KEY_HISTORY >= now);
        match fetched {
            // A key seen before stays good while Google cannot be reached.
            Err(e) if !known => Err(e.context("fetching Google's signing keys")),
            _ => Ok(known),
        }
    }
}

/// Why a proof does not stand for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// Malformed proof or public values.
    Shape,
    /// A token for another OAuth client.
    Client,
    /// The nonce is past its expiry.
    Expired,
    /// Not the nonce issued for these token requests and expiry.
    Nonce,
    /// Not signed by one of Google's keys.
    Key,
    /// The proof does not verify.
    Proof,
    /// Google's keys or the verifier could not be reached.
    Unavailable,
}

pub struct PrivateGoogle {
    client_id: String,
    auth_url: String,
    keys: GoogleKeys,
    verifier: Box<dyn ProofVerifier>,
}

impl PrivateGoogle {
    pub fn new(
        client_id: String,
        auth_url: Option<&str>,
        keys: GoogleKeys,
        verifier: Box<dyn ProofVerifier>,
    ) -> Self {
        PrivateGoogle {
            client_id,
            auth_url: auth_url.unwrap_or(GOOGLE_AUTH).to_owned(),
            keys,
            verifier,
        }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Where the browser signs in.
    pub fn auth_url(&self) -> &str {
        &self.auth_url
    }

    /// Where Google's signing keys are read.
    pub fn keys_url(&self) -> &str {
        &self.keys.url
    }

    /// The account with the id `sub`, as the nullifier a proof of it would
    /// show: what the ordinary Google login files the account under, so
    /// that it and this sign-in name one account alike.
    pub async fn tag(&self, sub: &str) -> anyhow::Result<String> {
        let nullifier = self.verifier.nullifier(sub).await?;
        Ok(hex::encode(field(&nullifier).context(
            "the verifier's nullifier is not a field element",
        )?))
    }

    /// The account a proof stands for, as its nullifier. `nonce` is the one
    /// the faucet issues for the sign-in's token requests and `expiry`.
    pub async fn account(
        &self,
        proof: &str,
        public_inputs: &[String],
        nonce: &str,
        expiry: u64,
        now: u64,
    ) -> Result<String, Rejected> {
        if proof.is_empty() || proof.len() > MAX_PROOF {
            return Err(Rejected::Shape);
        }
        let values = PublicValues::read(public_inputs).ok_or(Rejected::Shape)?;
        if values.aud != self.client_id {
            return Err(Rejected::Client);
        }
        if expiry < now || expiry > now + NONCE_TTL {
            return Err(Rejected::Expired);
        }
        // Not secret from whoever sent the proof, who was issued it.
        if values.nonce != nonce {
            return Err(Rejected::Nonce);
        }
        match self.keys.knows(&values.modulus, now).await {
            Ok(true) => {}
            Ok(false) => return Err(Rejected::Key),
            Err(e) => {
                eprintln!("faucet: {e:#}");
                return Err(Rejected::Unavailable);
            }
        }
        match self.verifier.verify(proof, public_inputs).await {
            Ok(true) => Ok(values.nullifier),
            Ok(false) => Err(Rejected::Proof),
            Err(e) => {
                eprintln!("faucet: the proof verifier failed: {e:#}");
                Err(Rejected::Unavailable)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Fixture {
        modulus: String,
        aud: String,
        nonce: String,
        public_inputs: Vec<String>,
    }

    /// The public values of a real proof, written by the Node test that
    /// made and verified it (`private-login/test/verifier.test.mjs`).
    fn fixture() -> Fixture {
        serde_json::from_str(include_str!(
            "../../../../private-login/test/public-inputs.fixture.json"
        ))
        .unwrap()
    }

    #[test]
    fn a_real_proofs_public_values_read_as_the_prover_wrote_them() {
        let fixture = fixture();
        let values = PublicValues::read(&fixture.public_inputs).unwrap();
        assert_eq!(
            values.modulus,
            URL_SAFE_NO_PAD.decode(&fixture.modulus).unwrap()
        );
        assert_eq!(values.modulus.len(), 256);
        assert_eq!(values.aud, fixture.aud);
        assert_eq!(values.nonce, fixture.nonce);
        assert_eq!(
            format!("0x{}", values.nullifier),
            *fixture.public_inputs.last().unwrap()
        );
    }

    #[test]
    fn malformed_public_values_are_refused() {
        let good = fixture().public_inputs;
        let with = |index: usize, value: &str| {
            let mut fields = good.clone();
            fields[index] = value.to_owned();
            PublicValues::read(&fields)
        };
        assert!(PublicValues::read(&good[1..]).is_none());
        assert!(PublicValues::read(&[]).is_none());
        // Not hex fields.
        assert!(with(0, "12").is_none());
        assert!(with(0, "0x").is_none());
        assert!(with(0, "0xzz").is_none());
        assert!(with(0, &format!("0x{}", "1".repeat(65))).is_none());
        // A limb over 120 bits, a byte over 255.
        assert!(with(3, &format!("0x{}", "f".repeat(31))).is_none());
        assert!(with(18, "0x100").is_none());
        // A length past the limit, or bytes past the length.
        assert!(with(18 + MAX_AUD, "0x51").is_none());
        assert!(with(18 + MAX_AUD - 1, "0x41").is_none());
        assert!(with(PUBLIC_INPUTS - 2, "0x2d").is_none());
        // Short forms of the same number read alike.
        assert_eq!(with(18, "0x34").map(|v| v.aud), Some(fixture().aud));
    }

    /// A verifier that answers as told and counts its calls.
    struct Answers(bool, std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl ProofVerifier for Answers {
        async fn verify(&self, _: &str, _: &[String]) -> anyhow::Result<bool> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.0)
        }

        async fn nullifier(&self, sub: &str) -> anyhow::Result<String> {
            Ok(format!("0x{}", hex::encode(sub)))
        }
    }

    /// A Google that publishes `moduli`.
    async fn keys(moduli: &[&str]) -> GoogleKeys {
        use axum::{Json, Router, routing::get};
        let jwks = serde_json::json!({ "keys": moduli.iter().map(|n| serde_json::json!({
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": "k", "e": "AQAB", "n": n,
        })).collect::<Vec<_>>() });
        let router = Router::new().route("/certs", get(move || async move { Json(jwks) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/certs", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        GoogleKeys::new(Some(&url)).unwrap()
    }

    #[tokio::test]
    async fn a_proof_stands_for_an_account_only_if_every_check_holds() {
        let fixture = fixture();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let google = |client: &str, keys, verifies| {
            PrivateGoogle::new(
                client.into(),
                None,
                keys,
                Box::new(Answers(verifies, calls.clone())),
            )
        };
        let (now, expiry) = (1_000_000, 1_000_000 + NONCE_TTL);
        let inputs = &fixture.public_inputs;
        let published = keys(&[&fixture.modulus]).await;
        let good = google(&fixture.aud, published, true);
        // An account id's tag reads as a proof's nullifier does: 64 digits.
        assert_eq!(good.tag("1").await.unwrap(), format!("{:0>64}", "31"));
        let nullifier = good
            .account("proof", inputs, &fixture.nonce, expiry, now)
            .await
            .unwrap();
        assert_eq!(format!("0x{nullifier}"), *inputs.last().unwrap());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Each of these is refused before the proof is looked at.
        let refused = |result| {
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{result:?}"
            )
        };
        let result = good.account("", inputs, &fixture.nonce, expiry, now).await;
        assert_eq!(result, Err(Rejected::Shape));
        refused(result);
        let result = good
            .account("proof", &inputs[1..], &fixture.nonce, expiry, now)
            .await;
        assert_eq!(result, Err(Rejected::Shape));
        refused(result);
        let result = good
            .account("proof", inputs, "another nonce", expiry, now)
            .await;
        assert_eq!(result, Err(Rejected::Nonce));
        refused(result);
        for (expiry, now) in [(expiry, expiry + 1), (now + NONCE_TTL + 1, now)] {
            let result = good
                .account("proof", inputs, &fixture.nonce, expiry, now)
                .await;
            assert_eq!(result, Err(Rejected::Expired));
            refused(result);
        }
        let other_app = google("another-client", keys(&[&fixture.modulus]).await, true);
        let result = other_app
            .account("proof", inputs, &fixture.nonce, expiry, now)
            .await;
        assert_eq!(result, Err(Rejected::Client));
        refused(result);
        // A key Google does not publish: anyone can sign a token with their own.
        let other_key = URL_SAFE_NO_PAD.encode([0xabu8; 256]);
        let not_google = google(&fixture.aud, keys(&[&other_key]).await, true);
        let result = not_google
            .account("proof", inputs, &fixture.nonce, expiry, now)
            .await;
        assert_eq!(result, Err(Rejected::Key));
        refused(result);
        // Google out of reach, with no key known from before.
        let unreachable = google(
            &fixture.aud,
            GoogleKeys::new(Some("http://127.0.0.1:1/certs")).unwrap(),
            true,
        );
        let result = unreachable
            .account("proof", inputs, &fixture.nonce, expiry, now)
            .await;
        assert_eq!(result, Err(Rejected::Unavailable));
        refused(result);

        // Everything else in order, and the proof does not verify.
        let bad_proof = google(&fixture.aud, keys(&[&fixture.modulus]).await, false);
        assert_eq!(
            bad_proof
                .account("proof", inputs, &fixture.nonce, expiry, now)
                .await,
            Err(Rejected::Proof)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_rotated_key_stays_known_for_a_week() {
        let fixture = fixture();
        let modulus = URL_SAFE_NO_PAD.decode(&fixture.modulus).unwrap();
        let google = keys(&[&fixture.modulus]).await;
        assert!(google.knows(&modulus, 1_000).await.unwrap());
        assert!(!google.knows(&[1, 2, 3], 1_000).await.unwrap());
        // Google's answer is kept while it is fresh, then asked for again.
        assert!(google.state.lock().await.fresh_until > 1_000);
        let mut state = google.state.lock().await;
        state.known.insert(vec![9; 256], 1_000);
        drop(state);
        // No longer published: known for a week after it last was.
        assert!(google.knows(&[9; 256], 1_000 + KEY_HISTORY).await.unwrap());
        assert!(!google.knows(&[9; 256], 1_001 + KEY_HISTORY).await.unwrap());
        assert!(google.knows(&modulus, 1_001 + KEY_HISTORY).await.unwrap());
    }
}
