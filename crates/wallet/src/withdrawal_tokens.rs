//! The wallet's side of the bridge's post gate (`glass_node::gate`).
//!
//! A gated bridge admits a coin it holds no claim for only with a
//! **withdrawal token**, and issues a batch of tokens for a public post on
//! X. The post carries a short code only this wallet can claim; the tokens
//! are Privacy Pass privately verifiable tokens ([RFC 9578], token type
//! `0x0001`), issued blind, so a token spent with a withdrawal does not say
//! which post earned it.
//!
//! The post secret and every token's nonce and blind derive from the
//! wallet's seed ([`Wallet::faucet_token_key`](crate::Wallet::faucet_token_key)),
//! the bridge's issuer name, the epoch and the bridge's token key, so the
//! same wallet writes the same code and makes the same requests each time.
//! The bridge answers a repeated request again, which is how a restored
//! wallet gets its tokens back from the post it already made.
//!
//! A bridge may instead ask for a sign-in ([`Gate::signin`]): the wallet's
//! owner signs in with X or GitHub at a sign-in service
//! ([`Gate::sign_in_url`]), which hands back a signed **pass** naming the
//! account. The wallet sends it with its token requests ([`TokenClaim`]) and
//! need not read it. The service and the bridge then know which account
//! earned the tokens; a token spent still does not say whose it is, but with
//! few withdrawals its time can.
//!
//! [RFC 9578]: https://www.rfc-editor.org/rfc/rfc9578

use p384::NistP384;
use privacypass::auth::authenticate::TokenChallenge;
use privacypass::common::private::deserialize_public_key;
use privacypass::private_tokens::{
    CipherSuite, Group, PrivateToken, TokenRequest, TokenResponse, TokenState,
};
use privacypass::{Deserialize as _, Serialize as _, TokenType};
use serde::{Deserialize, Serialize};

use glass_core::hash::{Digest, Untagged, hash};
use glass_core::service_url::is_service_url;

type Suite = NistP384;

/// Bytes of a serialised `TokenRequest`.
pub const REQUEST_LEN: usize = 2 + 1 + 49;
/// Bytes of a serialised `TokenResponse`.
pub const RESPONSE_LEN: usize = 49 + 2 * 48;
/// Bytes of a serialised `Token`.
pub const TOKEN_LEN: usize = 2 + 32 + 32 + 32 + 48;
/// The most tokens a bridge may offer for one post.
pub const MAX_TOKENS: usize = 32;

/// A bridge's post gate, as its `/status` describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    /// The name the tokens are bound to.
    pub issuer: String,
    /// The campaign the tokens belong to.
    pub epoch: String,
    /// The token key's public half: a compressed P-384 point, in hex.
    pub key: String,
    /// Tokens one post earns.
    pub tokens: usize,
    /// Text the post must contain besides this wallet's code.
    #[serde(default)]
    pub require: Vec<String>,
    /// The sign-in service whose pass the tokens need, when they need one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signin: Option<SignIn>,
}

/// The sign-in service of a [`Gate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignIn {
    /// The service's public URL.
    pub issuer: String,
    /// Whether an account of X must also make the post. One of GitHub never
    /// does.
    pub post: bool,
}

/// Who an account a sign-in service takes is with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInProvider {
    X,
    GitHub,
}

impl SignInProvider {
    /// Its name in the service's URLs.
    pub fn name(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::GitHub => "github",
        }
    }
}

impl std::str::FromStr for SignInProvider {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "x" => Ok(Self::X),
            "github" => Ok(Self::GitHub),
            _ => Err("sign in with x or github"),
        }
    }
}

impl Gate {
    /// Where a wallet whose post code is `code` ([`post_code`]) signs in
    /// with `provider` for a pass. `None` at a gate without sign-in, or one
    /// whose service has no usable URL ([`is_service_url`]): a browser is
    /// sent there, so nothing but an http(s) address is given.
    pub fn sign_in_url(&self, provider: SignInProvider, code: &str) -> Option<String> {
        let issuer = &self.signin.as_ref()?.issuer;
        is_service_url(issuer).then(|| {
            format!(
                "{}/withdraw/login/{}?code={code}",
                issuer.trim_end_matches('/'),
                provider.name()
            )
        })
    }

    /// Whether tokens for an account of `provider` need the post too.
    pub fn needs_post(&self, provider: SignInProvider) -> bool {
        self.signin
            .as_ref()
            .is_none_or(|signin| signin.post && provider == SignInProvider::X)
    }
}

/// What a wallet shows the gate for its tokens. Not `Debug`: a pass is not
/// for logs.
#[derive(Clone, Copy, Default)]
pub struct TokenClaim<'a> {
    /// The post's address, where the gate wants a post.
    pub post: Option<&'a str>,
    /// The sign-in pass as the service gave it, where the gate wants one.
    pub pass: Option<&'a str>,
}

impl<'a> From<&'a str> for TokenClaim<'a> {
    /// The post alone, as at a gate without sign-in.
    fn from(post: &'a str) -> Self {
        Self {
            post: Some(post),
            pass: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The gate offers no tokens, or more than [`MAX_TOKENS`].
    Count,
    /// The gate's key is not a P-384 point.
    Key,
    /// The responses are not one `TokenResponse` per token.
    Response,
    /// A response that is malformed, or whose proof does not verify under
    /// the gate's key: the bridge did not sign with the key it published.
    Proof,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::Count => "the bridge offers no withdrawal tokens, or too many",
            Error::Key => "the bridge published a malformed token key",
            Error::Response => "the bridge's token response is malformed",
            Error::Proof => "the bridge's token response does not verify under its published key",
        })
    }
}

impl std::error::Error for Error {}

/// The challenge every withdrawal token of `issuer` answers under `epoch`,
/// as the bridge forms it.
fn challenge(issuer: &str, epoch: &str) -> TokenChallenge {
    TokenChallenge::new(
        TokenType::PrivateP384,
        issuer,
        Some(hash(Untagged, &[epoch.as_bytes()])),
        &[issuer.to_owned()],
    )
}

/// `H(label ‖ part ‖ key ‖ len(issuer) ‖ issuer ‖ len(epoch) ‖ epoch ‖
/// index_le ‖ gate_key)`.
fn derive(
    label: &[u8],
    key: &Digest,
    gate: &Gate,
    gate_key: &[u8],
    index: u32,
    part: u8,
) -> Digest {
    let mut preimage = label.to_vec();
    preimage.push(part);
    preimage.extend_from_slice(key);
    for text in [&gate.issuer, &gate.epoch] {
        preimage.extend_from_slice(&(text.len() as u32).to_le_bytes());
        preimage.extend_from_slice(text.as_bytes());
    }
    preimage.extend_from_slice(&index.to_le_bytes());
    preimage.extend_from_slice(gate_key);
    hash(Untagged, &[&preimage])
}

/// The secret this wallet's post for `gate` is claimed with. It is revealed
/// to the bridge with the post, and to nobody before.
pub fn post_secret(key: &Digest, gate: &Gate) -> Digest {
    derive(b"glass withdrawal post secret", key, gate, &[], 0, 0)
}

/// The word a post must carry to be claimed with `secret`: `shielded-` and the
/// first twelve hex digits of `H("glass withdrawal post" ‖ secret)`.
pub fn post_code(secret: &Digest) -> String {
    let mut preimage = b"glass withdrawal post".to_vec();
    preimage.extend_from_slice(secret);
    format!(
        "shielded-{}",
        &hex::encode(hash(Untagged, &[&preimage]))[..12]
    )
}

fn request(
    key: &Digest,
    gate: &Gate,
    index: u32,
) -> Result<(TokenRequest<Suite>, TokenState<Suite>), Error> {
    let gate_key = hex::decode(&gate.key).map_err(|_| Error::Key)?;
    let public_key = deserialize_public_key::<Suite>(&gate_key).map_err(|_| Error::Key)?;
    let label = b"glass withdrawal token";
    let nonce = derive(label, key, gate, &gate_key, index, 0);
    // Hashed to a scalar as the VOPRF itself hashes: uniform over the
    // group's order, from a secret only this wallet's seed gives.
    let blind = <Suite as CipherSuite>::Group::hash_to_scalar::<<Suite as CipherSuite>::Hash>(
        &[&derive(label, key, gate, &gate_key, index, 1)],
        &[b"glass withdrawal token blind"],
    )
    .map_err(|_| Error::Key)?;
    TokenRequest::issue_token_request_with_params(
        public_key,
        &challenge(&gate.issuer, &gate.epoch),
        nonce,
        blind,
    )
    .map_err(|_| Error::Key)
}

fn counted(gate: &Gate) -> Result<(), Error> {
    if gate.tokens == 0 || gate.tokens > MAX_TOKENS {
        return Err(Error::Count);
    }
    Ok(())
}

/// The token requests a post for `gate` is claimed with, one `TokenRequest`
/// after another.
pub fn requests(key: &Digest, gate: &Gate) -> Result<Vec<u8>, Error> {
    counted(gate)?;
    let mut out = Vec::with_capacity(gate.tokens * REQUEST_LEN);
    for index in 0..gate.tokens as u32 {
        let (request, _) = request(key, gate, index)?;
        request
            .tls_serialize(&mut out)
            .expect("writing to a vector");
    }
    Ok(out)
}

/// The tokens `responses` complete: the bridge's answer to [`requests`] for
/// the same arguments. Each response's proof is checked against the gate's
/// published key. Every token is the RFC's `Token` structure.
pub fn tokens(key: &Digest, gate: &Gate, responses: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    counted(gate)?;
    if responses.len() != gate.tokens * RESPONSE_LEN {
        return Err(Error::Response);
    }
    (0..gate.tokens as u32)
        .zip(responses.as_chunks::<RESPONSE_LEN>().0)
        .map(|(index, response)| {
            let (_, state) = request(key, gate, index)?;
            let response = TokenResponse::<Suite>::tls_deserialize(&mut &response[..])
                .map_err(|_| Error::Response)?;
            let token: PrivateToken<Suite> =
                response.issue_token(&state).map_err(|_| Error::Proof)?;
            Ok(token.tls_serialize_detached().expect("writing to a vector"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(signin: Option<serde_json::Value>) -> Gate {
        let mut gate = serde_json::json!({
            "issuer": "https://bridge.example", "epoch": "one", "key": "02", "tokens": 1,
        });
        if let Some(signin) = signin {
            gate["signin"] = signin;
        }
        serde_json::from_value(gate).unwrap()
    }

    /// A gate that names no sign-in service reads, and is written, as
    /// before there were any, and wants the post whoever asks.
    #[test]
    fn a_gate_without_sign_in_is_as_it_was() {
        let plain = gate(None);
        assert_eq!(plain.signin, None);
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("signin")
                .is_none()
        );
        assert!(plain.needs_post(SignInProvider::X));
        assert_eq!(plain.sign_in_url(SignInProvider::X, "c"), None);
    }

    #[test]
    fn a_sign_in_url_names_the_provider_and_the_code() {
        let signin =
            |issuer: &str, post| gate(Some(serde_json::json!({ "issuer": issuer, "post": post })));
        let with = signin("https://faucet.example/api/", true);
        assert_eq!(
            with.sign_in_url(SignInProvider::GitHub, "shielded-0123456789ab")
                .unwrap(),
            "https://faucet.example/api/withdraw/login/github?code=shielded-0123456789ab"
        );
        assert!(with.needs_post(SignInProvider::X));
        assert!(!with.needs_post(SignInProvider::GitHub));
        assert!(!signin("https://faucet.example", false).needs_post(SignInProvider::X));
        // A browser is sent there: nothing else is an address.
        for issuer in ["javascript:alert(1)", "", "https://x.example/?a=b"] {
            assert_eq!(
                signin(issuer, true).sign_in_url(SignInProvider::X, "c"),
                None,
                "{issuer}"
            );
        }
    }
}
