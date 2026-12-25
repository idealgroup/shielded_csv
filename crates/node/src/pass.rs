//! The **sign-in pass**: what a sign-in service hands a wallet once somebody
//! signed in with X or GitHub, and what the bridge's gate ([`crate::gate`])
//! asks for before it issues withdrawal tokens.
//!
//! The service checks the sign-in and applies its own account rules; the gate
//! takes its word for both. So a pass is only as good as the service's checks
//! and the secrecy of its key: whoever holds the key can sign a pass for any
//! number of accounts.
//!
//! # Format
//!
//! ```text
//! body = the JSON object of a Pass, UTF-8, every field present
//! m    = SHA256(SHA256(tag) ‖ SHA256(tag) ‖ body),  tag = "scsv/withdrawal-pass"
//! σ    = BIP340 signature by the service's key over m
//! pass = hex(σ ‖ body)
//! ```
//!
//! The signature is checked over the body's bytes as they arrive, and only
//! then are they parsed, so neither the order of the fields nor the spacing
//! matters. A body with a field missing, repeated or unknown is refused: a
//! service that needs to say more needs a gate that reads it. A wallet
//! passes the string on as it got it and need not read it.

use glass_core::claim::sigil::Signature;
use glass_core::courier::{sign, tagged_hash, verify};
use glass_core::resource::id::{PrivateKey, PublicKey};
use serde::{Deserialize, Serialize};

/// Tag of the hash a pass is signed over.
pub const TAG_PASS: &str = "scsv/withdrawal-pass";
/// The most bytes a pass's JSON body has.
pub const MAX_BODY_BYTES: usize = 4096;
/// The most rules a pass names in [`Pass::hold`].
pub const MAX_HOLD_RULES: usize = 16;
/// The most characters a handle has: GitHub's limit, above X's 15.
const MAX_HANDLE: usize = 39;
/// The most characters a rule's name has.
const MAX_RULE: usize = 32;
const SIGNATURE_LEN: usize = 64;

/// Who the account signed in with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    X,
    Github,
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::X => "x",
            Self::Github => "github",
        })
    }
}

/// What a sign-in service says of one sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pass {
    /// The sign-in service's public URL, exactly as the gate is configured
    /// with it (`[bridge.gate.signin] issuer`).
    pub issuer: String,
    /// The gate the pass is for: its `issuer`, as the bridge's `/status`
    /// gives it (`gate.issuer`).
    pub audience: String,
    /// The gate's epoch, as the bridge's `/status` gives it (`gate.epoch`).
    pub epoch: String,
    /// `"x"` or `"github"`.
    pub provider: Provider,
    /// The gate's key for the account, 32 bytes as 64 lower-case hex digits:
    /// a hash of the provider and the provider's permanent account ID (not
    /// the handle, which can change) under a key only the service has. It
    /// must be the same at every sign-in of the account: the gate issues one
    /// batch per `account` and epoch, and never sees the ID itself.
    pub account: String,
    /// The account's handle or login, lower case, without an `@`: 1 to 39 of
    /// `a-z`, `0-9`, `_` and `-`. Compared with a post's author when the gate
    /// wants a post, and shown to the operator who reviews a held account.
    pub handle: String,
    /// The wallet's post code ([`crate::gate::post_code`]), which the wallet
    /// gives the service when it signs in. It binds the pass to the wallet
    /// that has the code's secret, so another cannot use it.
    pub code: String,
    /// When the pass stops being taken, Unix seconds; about ten minutes
    /// after the sign-in. The gate sets no limit of its own.
    pub expires: u64,
    /// The names of the service's rules that flagged this sign-in, each 1 to
    /// 32 of `a-z`, `0-9`, `_` and `-`, at most 16; empty when none did. A
    /// flagged account is held for the bridge's operator to review.
    pub hold: Vec<String>,
}

/// What the gate requires of a pass.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'a> {
    /// The sign-in service's key.
    pub key: &'a PublicKey,
    pub issuer: &'a str,
    pub audience: &'a str,
    pub epoch: &'a str,
    /// The post code of the secret presented with the pass.
    pub code: &'a str,
    /// Unix seconds.
    pub now: u64,
}

/// Why a pass is not taken, or not signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassError {
    /// Not a pass, or one with a field outside its limits.
    Malformed,
    /// Not signed by the sign-in service's key.
    Signature,
    /// Names another sign-in service.
    Issuer,
    /// For another gate.
    Audience,
    /// For another epoch.
    Epoch,
    /// Made for another wallet's post secret.
    Code,
    Expired,
}

impl std::fmt::Display for PassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "the sign-in pass is malformed",
            Self::Signature => "the sign-in pass is not signed by this bridge's sign-in service",
            Self::Issuer => "the sign-in pass is from another sign-in service",
            Self::Audience => "the sign-in pass is for another bridge",
            Self::Epoch => "the sign-in pass is for another campaign",
            Self::Code => "the sign-in pass was made for another wallet",
            Self::Expired => "the sign-in pass has expired; sign in again",
        })
    }
}

impl std::error::Error for PassError {}

/// Whether `text` is 1 to `max` of the characters handles and rule names
/// have. They reach the operator's log and terminal.
fn is_name(text: &str, max: usize) -> bool {
    (1..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Whether `text` is an account key: 64 lower-case hex digits.
pub fn is_account(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Pass {
    /// Sign the pass with the service's `key`: the string the wallet sends
    /// the bridge. [`PassError::Malformed`] if a field is outside its limits,
    /// which the gate would refuse.
    pub fn sign(&self, key: &PrivateKey) -> Result<String, PassError> {
        let body = serde_json::to_vec(self).map_err(|_| PassError::Malformed)?;
        if !self.well_formed() || body.len() > MAX_BODY_BYTES {
            return Err(PassError::Malformed);
        }
        let mut bytes = sign(key, &tagged_hash(TAG_PASS, &body))
            .0
            .serialize()
            .to_vec();
        bytes.extend_from_slice(&body);
        Ok(hex::encode(bytes))
    }

    /// The pass `text` holds, if it is signed by the expected key and is all
    /// that is `expected`.
    pub fn verify(text: &str, expected: &Expected<'_>) -> Result<Self, PassError> {
        if text.len() > 2 * (SIGNATURE_LEN + MAX_BODY_BYTES) {
            return Err(PassError::Malformed);
        }
        let bytes = hex::decode(text).map_err(|_| PassError::Malformed)?;
        let (signature, body) = bytes
            .split_at_checked(SIGNATURE_LEN)
            .ok_or(PassError::Malformed)?;
        let signature = secp256k1::schnorr::Signature::from_slice(signature)
            .map_err(|_| PassError::Malformed)?;
        if !verify(
            expected.key,
            &tagged_hash(TAG_PASS, body),
            &Signature(signature),
        ) {
            return Err(PassError::Signature);
        }
        let pass: Self = serde_json::from_slice(body).map_err(|_| PassError::Malformed)?;
        if !pass.well_formed() {
            return Err(PassError::Malformed);
        }
        for (given, wanted, error) in [
            (&*pass.issuer, expected.issuer, PassError::Issuer),
            (&*pass.audience, expected.audience, PassError::Audience),
            (&*pass.epoch, expected.epoch, PassError::Epoch),
            (&*pass.code, expected.code, PassError::Code),
        ] {
            if given != wanted {
                return Err(error);
            }
        }
        if expected.now >= pass.expires {
            return Err(PassError::Expired);
        }
        Ok(pass)
    }

    fn well_formed(&self) -> bool {
        is_account(&self.account)
            && is_name(&self.handle, MAX_HANDLE)
            && self.hold.len() <= MAX_HOLD_RULES
            && self.hold.iter().all(|rule| is_name(rule, MAX_RULE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::post_code;
    use secp256k1::SecretKey;

    fn key(byte: u8) -> PrivateKey {
        PrivateKey(SecretKey::from_slice(&[byte; 32]).unwrap())
    }

    fn public(key: &PrivateKey) -> PublicKey {
        PublicKey(key.0.x_only_public_key(secp256k1::SECP256K1).0)
    }

    fn pass() -> Pass {
        Pass {
            issuer: "https://signin.example".into(),
            audience: "https://bridge.example".into(),
            epoch: "test".into(),
            provider: Provider::Github,
            account: "ab".repeat(32),
            handle: "some-one".into(),
            code: post_code(&[7; 32]),
            expires: 1_800_000_600,
            hold: vec!["new-account".into()],
        }
    }

    fn check(text: &str, change: impl FnOnce(&mut Expected<'_>)) -> Result<Pass, PassError> {
        let key = public(&key(5));
        let code = post_code(&[7; 32]);
        let mut expected = Expected {
            key: &key,
            issuer: "https://signin.example",
            audience: "https://bridge.example",
            epoch: "test",
            code: &code,
            now: 1_800_000_000,
        };
        change(&mut expected);
        Pass::verify(text, &expected)
    }

    #[test]
    fn a_pass_is_taken_only_as_what_it_was_signed_for() {
        let text = pass().sign(&key(5)).unwrap();
        assert_eq!(check(&text, |_| {}), Ok(pass()));
        assert_eq!(check(&text, |e| e.now = 1_800_000_599), Ok(pass()));
        let other = public(&key(6));
        // Another key's signature, and each statement that does not match.
        assert_eq!(
            Pass::verify(
                &text,
                &Expected {
                    key: &other,
                    issuer: "https://signin.example",
                    audience: "https://bridge.example",
                    epoch: "test",
                    code: &post_code(&[7; 32]),
                    now: 0,
                }
            ),
            Err(PassError::Signature)
        );
        for (change, error) in [
            (
                (|e| e.issuer = "https://other.example") as fn(&mut Expected<'_>),
                PassError::Issuer,
            ),
            (
                |e| e.audience = "https://other.example",
                PassError::Audience,
            ),
            (|e| e.epoch = "next", PassError::Epoch),
            (|e| e.code = "shielded-000000000000", PassError::Code),
            (|e| e.now = 1_800_000_600, PassError::Expired),
        ] {
            assert_eq!(check(&text, change), Err(error));
        }
        // A changed body is not what was signed.
        let mut bytes = hex::decode(&text).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert_eq!(
            check(&hex::encode(bytes), |_| {}),
            Err(PassError::Signature)
        );
        for bad in ["", "zz", "00", &text[..100]] {
            assert_eq!(check(bad, |_| {}), Err(PassError::Malformed), "{bad}");
        }
        assert_eq!(
            check(&"00".repeat(SIGNATURE_LEN + MAX_BODY_BYTES + 1), |_| {}),
            Err(PassError::Malformed)
        );
    }

    /// The signature is over the bytes sent, so a service may lay its JSON
    /// out as it likes; a field the gate does not know is refused.
    #[test]
    fn a_body_is_read_as_signed_and_not_as_this_crate_writes_it() {
        let signed = |body: &str| {
            let signature = sign(&key(5), &tagged_hash(TAG_PASS, body.as_bytes()));
            hex::encode([&signature.0.serialize()[..], body.as_bytes()].concat())
        };
        let mut value = serde_json::to_value(pass()).unwrap();
        let spaced = serde_json::to_string_pretty(&value).unwrap();
        assert_eq!(check(&signed(&spaced), |_| {}), Ok(pass()));
        value["extra"] = 1.into();
        assert_eq!(
            check(&signed(&value.to_string()), |_| {}),
            Err(PassError::Malformed)
        );
    }

    #[test]
    fn fields_outside_their_limits_are_neither_signed_nor_taken() {
        for change in [
            (|p| p.account = "AB".repeat(32)) as fn(&mut Pass),
            |p| p.account = "ab".into(),
            |p| p.handle = "Some-One".into(),
            |p| p.handle = String::new(),
            |p| p.handle = "a\u{1b}[2j".into(),
            |p| p.hold = vec!["two words".into()],
            |p| p.hold = vec!["r".into(); MAX_HOLD_RULES + 1],
            |p| p.epoch = "e".repeat(MAX_BODY_BYTES),
        ] {
            let mut pass = pass();
            change(&mut pass);
            assert_eq!(pass.sign(&key(5)), Err(PassError::Malformed), "{pass:?}");
        }
    }

    /// The format, fixed: a sign-in service in another language signs the
    /// same bytes for the same body and key (secret `05…05`, BIP340 with no
    /// auxiliary randomness, i.e. 32 zero bytes).
    #[test]
    fn the_format_is_fixed() {
        let body = r#"{"issuer":"https://signin.example","audience":"https://bridge.example","epoch":"test","provider":"github","account":"abababababababababababababababababababababababababababababababab","handle":"some-one","code":"CODE","expires":1800000600,"hold":["new-account"]}"#
            .replace("CODE", "shielded-078e25be8e3c");
        assert_eq!(serde_json::to_string(&pass()).unwrap(), body);
        assert_eq!(
            hex::encode(public(&key(5)).to_bytes()),
            "62c0a046dacce86ddd0343c6d3c7c79c2208ba0d9c9cf24a6d046d21d21f90f7"
        );
        assert_eq!(
            hex::encode(tagged_hash(TAG_PASS, body.as_bytes())),
            "62d9b1ecc0253210871f8483642171cbdc61d96138abb54cfdc0a98ef58ea337"
        );
        assert_eq!(
            pass().sign(&key(5)).unwrap(),
            format!(
                "7fb1afaefa465f8af72fe364f1a78c0e53056af0697173df8493ee65a61b18b71405560ead83cef5cad3018d54a236690079941e09146df6cb1574ce31be84fc{}",
                hex::encode(&body)
            )
        );
    }
}
