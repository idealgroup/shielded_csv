//! The wallet's side of the faucet's claim tokens.
//!
//! The faucet (`glass faucet`) limits claims per account, during a campaign
//! of a fixed run of days. An account signs in once, which issues it a first
//! token, good on any day of the campaign, and one token for each day after
//! the sign-in; a token redeemed with a payment request and no sign-in is a
//! claim. The tokens are Privacy Pass privately verifiable tokens
//! ([RFC 9578], token type `0x0001`: the P-384 VOPRF of [RFC 9497]), through
//! the `privacypass` crate. Issuance is blind, so the faucet cannot tell
//! which sign-in a redeemed token came from.
//!
//! A standard token carries no metadata, so what a token is for is carried
//! by its key: the faucet signs the first tokens with one key and each
//! day's with that day's own, and the list of [`DayKey`]s it publishes says
//! which is which (the first tokens' key is listed under day 0).
//!
//! Every token's nonce and blind derive from the wallet's seed
//! ([`Wallet::faucet_token_key`](crate::Wallet::faucet_token_key)), the
//! issuer, a slot (the sign-in provider) and the token's key, so the same
//! wallet asks for the same tokens with the same requests each time. The
//! faucet answers a repeated request again, which is how a restored wallet
//! gets back the tokens it has not spent. A different wallet makes different
//! requests, which the faucet refuses for an account already enrolled.
//!
//! Requests, responses and tokens cross the HTTP API as the RFC's own
//! structures, concatenated in the order of the day keys. Each token's
//! request and finishing state depend on its own key alone, so [`tokens`]
//! can finish any subset of the keys asked for: a faucet that raised its
//! day-key epoch answers a renewed sign-in whose first token it signed
//! before with its day tokens only, and the wallet finishes those under the
//! day keys, without the first.
//!
//! [RFC 9578]: https://www.rfc-editor.org/rfc/rfc9578
//! [RFC 9497]: https://www.rfc-editor.org/rfc/rfc9497

use p384::NistP384;
use privacypass::auth::authenticate::TokenChallenge;
use privacypass::common::private::deserialize_public_key;
use privacypass::private_tokens::{
    CipherSuite, Group, PrivateToken, TokenRequest, TokenResponse, TokenState,
};
use privacypass::{Deserialize as _, Serialize as _, TokenType};
use serde::{Deserialize, Serialize};

use glass_core::hash::{Digest, Untagged, hash};

/// The tokens' cipher suite: RFC 9578's token type `0x0001`.
pub type Suite = NistP384;

/// Seconds in a campaign day. The faucet supplies the current day number.
pub const DAY: u64 = 24 * 60 * 60;
/// The most requests made at once: one for every key the faucet publishes,
/// by a wallet that does not know when it signed in. A campaign has fewer.
pub const MAX_TOKENS: usize = 64;
/// Bytes of a serialised `TokenRequest`.
pub const REQUEST_LEN: usize = 2 + 1 + 49;
/// Bytes of a serialised `TokenResponse`.
pub const RESPONSE_LEN: usize = 49 + 2 * 48;
/// Bytes of a serialised `Token`.
pub const TOKEN_LEN: usize = 2 + 32 + 32 + 32 + 48;

/// The key the faucet signs one day's tokens with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayKey {
    /// Days since the Unix epoch for the date this campaign day begins.
    pub day: u32,
    /// The key's public half: a compressed P-384 point, in hex.
    pub key: String,
}

/// One day's token, ready to redeem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayToken {
    pub day: u32,
    /// The RFC's `Token` structure, in hex.
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No day keys, or more than [`MAX_TOKENS`].
    Count,
    /// A day key that is not a P-384 point.
    Key,
    /// The responses are not one `TokenResponse` per day key.
    Response,
    /// A response that is malformed, or whose proof does not verify under
    /// its day's key: the faucet did not sign with the key it published.
    Proof,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::Count => "the faucet offers no token keys, or too many",
            Error::Key => "the faucet published a malformed token key",
            Error::Response => "the faucet's token response is malformed",
            Error::Proof => "the faucet's token response does not verify under its published key",
        })
    }
}

impl std::error::Error for Error {}

/// The challenge every token of `issuer` answers. `issuer` is the faucet's
/// own name for itself (its `/status` gives it); it is also the origin, since
/// the faucet both issues and redeems.
pub fn challenge(issuer: &str) -> TokenChallenge {
    TokenChallenge::new(TokenType::PrivateP384, issuer, None, &[issuer.to_owned()])
}

/// `H("glass faucet token" ‖ part ‖ key ‖ len(issuer) ‖ issuer ‖ len(slot) ‖
/// slot ‖ day_le ‖ day_key)`: the secret one token's nonce (`part` 0) and
/// blind (`part` 1) come from.
fn derive(key: &Digest, issuer: &str, slot: &str, day: u32, day_key: &[u8], part: u8) -> Digest {
    let mut preimage = b"glass faucet token".to_vec();
    preimage.push(part);
    preimage.extend_from_slice(key);
    for text in [issuer, slot] {
        preimage.extend_from_slice(&(text.len() as u32).to_le_bytes());
        preimage.extend_from_slice(text.as_bytes());
    }
    preimage.extend_from_slice(&day.to_le_bytes());
    preimage.extend_from_slice(day_key);
    hash(Untagged, &[&preimage])
}

/// The request for `day`'s token and the state that finishes it.
fn request(
    key: &Digest,
    issuer: &str,
    slot: &str,
    day: &DayKey,
) -> Result<(TokenRequest<Suite>, TokenState<Suite>), Error> {
    let day_key = hex::decode(&day.key).map_err(|_| Error::Key)?;
    let public_key = deserialize_public_key::<Suite>(&day_key).map_err(|_| Error::Key)?;
    let nonce = derive(key, issuer, slot, day.day, &day_key, 0);
    // The blind is hashed to a scalar as the VOPRF itself hashes: uniform
    // over the group's order, from a secret only this wallet's seed gives.
    let blind = <Suite as CipherSuite>::Group::hash_to_scalar::<<Suite as CipherSuite>::Hash>(
        &[&derive(key, issuer, slot, day.day, &day_key, 1)],
        &[b"glass faucet token blind"],
    )
    .map_err(|_| Error::Key)?;
    TokenRequest::issue_token_request_with_params(public_key, &challenge(issuer), nonce, blind)
        .map_err(|_| Error::Key)
}

fn counted(days: &[DayKey]) -> Result<(), Error> {
    if days.is_empty() || days.len() > MAX_TOKENS {
        return Err(Error::Count);
    }
    Ok(())
}

/// The token requests for `days`, one `TokenRequest` after another in their
/// order: what a sign-in in `slot` sends `issuer`.
pub fn requests(key: &Digest, issuer: &str, slot: &str, days: &[DayKey]) -> Result<Vec<u8>, Error> {
    counted(days)?;
    let mut out = Vec::with_capacity(days.len() * REQUEST_LEN);
    for day in days {
        let (request, _) = request(key, issuer, slot, day)?;
        request
            .tls_serialize(&mut out)
            .expect("writing to a vector");
    }
    Ok(out)
}

/// The tokens `responses` complete: the faucet's answer to [`requests`] for
/// the same arguments, one `TokenResponse` per day key. Each response's
/// proof is checked against its day's published key.
pub fn tokens(
    key: &Digest,
    issuer: &str,
    slot: &str,
    days: &[DayKey],
    responses: &[u8],
) -> Result<Vec<DayToken>, Error> {
    counted(days)?;
    if responses.len() != days.len() * RESPONSE_LEN {
        return Err(Error::Response);
    }
    days.iter()
        .zip(responses.as_chunks::<RESPONSE_LEN>().0)
        .map(|(day, response)| {
            let mut response = &response[..];
            let (_, state) = request(key, issuer, slot, day)?;
            let response = TokenResponse::<Suite>::tls_deserialize(&mut response)
                .map_err(|_| Error::Response)?;
            let token: PrivateToken<Suite> =
                response.issue_token(&state).map_err(|_| Error::Proof)?;
            Ok(DayToken {
                day: day.day,
                token: hex::encode(token.tls_serialize_detached().expect("writing to a vector")),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use privacypass::TruncatedTokenKeyId;
    use privacypass::common::private::serialize_public_key;
    use privacypass::common::store::PrivateKeyStore;
    use privacypass::private_tokens::VoprfServer;
    use privacypass::private_tokens::server::Server;

    const ISSUER: &str = "https://faucet.example";

    /// A faucet's key for one day.
    struct Key(VoprfServer<Suite>);

    impl Key {
        fn new(seed: u8) -> Self {
            Key(VoprfServer::new_from_seed(&[seed; 32], b"PrivacyPass").unwrap())
        }

        fn day(&self, day: u32) -> DayKey {
            DayKey {
                day,
                key: hex::encode(serialize_public_key::<Suite>(self.0.get_public_key())),
            }
        }
    }

    // The crate's key store is async; this one answers at once.
    impl PrivateKeyStore for Key {
        type CS = Suite;

        fn insert<'a: 'f, 'f>(
            &'a self,
            _: TruncatedTokenKeyId,
            _: VoprfServer<Suite>,
        ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + 'f>> {
            Box::pin(async { false })
        }

        fn get<'a: 'f, 'b: 'f, 'f>(
            &'a self,
            _: &'b TruncatedTokenKeyId,
        ) -> std::pin::Pin<Box<dyn Future<Output = Option<VoprfServer<Suite>>> + Send + 'f>>
        {
            Box::pin(async { Some(self.0.clone()) })
        }

        fn remove<'a: 'f, 'b: 'f, 'f>(
            &'a self,
            _: &'b TruncatedTokenKeyId,
        ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + 'f>> {
            Box::pin(async { false })
        }
    }

    /// The faucet's answer to `requests`, each signed with `keys` in turn.
    async fn sign(keys: &[&Key], requests: &[u8]) -> Vec<u8> {
        let mut responses = Vec::new();
        for (key, request) in keys.iter().zip(requests.as_chunks::<REQUEST_LEN>().0) {
            let mut request = &request[..];
            let request = TokenRequest::<Suite>::tls_deserialize(&mut request).unwrap();
            Server::<Suite>::new()
                .issue_token_response(*key, request)
                .await
                .unwrap()
                .tls_serialize(&mut responses)
                .unwrap();
        }
        responses
    }

    #[test]
    fn a_wallets_requests_are_its_own_and_always_the_same() {
        let (a, b) = (Key::new(1), Key::new(2));
        let days = [a.day(100), b.day(101)];
        let wallet = [7u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &days).unwrap();
        assert_eq!(asked.len(), 2 * REQUEST_LEN);
        assert_eq!(asked, requests(&wallet, ISSUER, "github", &days).unwrap());
        // Pinned: a change here would cut restored wallets off from the
        // tokens they were issued.
        assert_eq!(
            hex::encode(&asked[..REQUEST_LEN]),
            "0001f302de24e253a5d8663e42503c89653037a369a22124b64239deb73dd0ec01af298608164c90bf76007667c0311dd2fe1707"
        );
        // Another wallet, issuer, slot, day or key each makes other requests.
        let other = |wallet: &[u8; 32], issuer, slot, days: &[DayKey]| {
            requests(wallet, issuer, slot, days).unwrap()[3..REQUEST_LEN].to_vec()
        };
        let mine = other(&wallet, ISSUER, "github", &days);
        assert_ne!(mine, other(&[8; 32], ISSUER, "github", &days));
        assert_ne!(
            mine,
            other(&wallet, "https://other.example", "github", &days)
        );
        assert_ne!(mine, other(&wallet, ISSUER, "x", &days));
        assert_ne!(mine, other(&wallet, ISSUER, "github", &[a.day(101)]));
        assert_ne!(mine, other(&wallet, ISSUER, "github", &[b.day(100)]));
    }

    #[test]
    fn day_keys_are_counted_and_checked() {
        let key = Key::new(1);
        let wallet = [7u8; 32];
        assert_eq!(requests(&wallet, ISSUER, "x", &[]), Err(Error::Count));
        let many: Vec<_> = (0..=MAX_TOKENS as u32).map(|day| key.day(day)).collect();
        assert_eq!(requests(&wallet, ISSUER, "x", &many), Err(Error::Count));
        assert!(requests(&wallet, ISSUER, "x", &many[1..]).is_ok());
        for bad in ["", "zz", "00", &"02".repeat(49)] {
            let day = DayKey {
                day: 1,
                key: bad.into(),
            };
            assert_eq!(requests(&wallet, ISSUER, "x", &[day]), Err(Error::Key));
        }
    }

    #[tokio::test]
    async fn tokens_complete_only_from_responses_under_the_published_keys() {
        let (a, b) = (Key::new(1), Key::new(2));
        let days = [a.day(100), b.day(101)];
        let wallet = [7u8; 32];
        let asked = requests(&wallet, ISSUER, "github", &days).unwrap();
        let responses = sign(&[&a, &b], &asked).await;
        let mine = tokens(&wallet, ISSUER, "github", &days, &responses).unwrap();
        assert_eq!(mine.iter().map(|t| t.day).collect::<Vec<_>>(), [100, 101]);
        assert!(mine.iter().all(|t| t.token.len() == 2 * TOKEN_LEN));
        // The faucet's proof is randomised; the token it completes is not.
        let again = sign(&[&a, &b], &asked).await;
        assert_ne!(responses, again);
        assert_eq!(
            tokens(&wallet, ISSUER, "github", &days, &again).unwrap(),
            mine
        );

        // Signed with other keys than published, or for another wallet.
        let swapped = sign(&[&b, &a], &asked).await;
        assert_eq!(
            tokens(&wallet, ISSUER, "github", &days, &swapped),
            Err(Error::Proof)
        );
        assert_eq!(
            tokens(&[8; 32], ISSUER, "github", &days, &responses),
            Err(Error::Proof)
        );
        // Not one response per day.
        assert_eq!(
            tokens(&wallet, ISSUER, "github", &days, &responses[..RESPONSE_LEN]),
            Err(Error::Response)
        );
        // Not points at all.
        assert_eq!(
            tokens(&wallet, ISSUER, "github", &days, &[0; 2 * RESPONSE_LEN]),
            Err(Error::Proof)
        );
    }
}
