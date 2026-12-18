//! The wallet's side of the bridge's post gate (`shielded_csv_node::gate`).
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
//! [RFC 9578]: https://www.rfc-editor.org/rfc/rfc9578

use p384::NistP384;
use privacypass::auth::authenticate::TokenChallenge;
use privacypass::common::private::deserialize_public_key;
use privacypass::private_tokens::{
    CipherSuite, Group, PrivateToken, TokenRequest, TokenResponse, TokenState,
};
use privacypass::{Deserialize as _, Serialize as _, TokenType};
use serde::{Deserialize, Serialize};

use shielded_csv_core::hash::{Digest, Untagged, hash};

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
    derive(b"shielded_csv withdrawal post secret", key, gate, &[], 0, 0)
}

/// The word a post must carry to be claimed with `secret`: `shielded-` and the
/// first twelve hex digits of `H("shielded_csv withdrawal post" ‖ secret)`.
pub fn post_code(secret: &Digest) -> String {
    let mut preimage = b"shielded_csv withdrawal post".to_vec();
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
    let label = b"shielded_csv withdrawal token";
    let nonce = derive(label, key, gate, &gate_key, index, 0);
    // Hashed to a scalar as the VOPRF itself hashes: uniform over the
    // group's order, from a secret only this wallet's seed gives.
    let blind = <Suite as CipherSuite>::Group::hash_to_scalar::<<Suite as CipherSuite>::Hash>(
        &[&derive(label, key, gate, &gate_key, index, 1)],
        &[b"shielded_csv withdrawal token blind"],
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
